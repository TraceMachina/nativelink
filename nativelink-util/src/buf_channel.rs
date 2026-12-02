// Copyright 2024 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;
use std::collections::VecDeque;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use futures::task::Context;
use futures::{Future, Stream, TryFutureExt};
use nativelink_error::{Code, Error, ResultExt, error_if, make_err, make_input_err};
use tokio::sync::mpsc;
use tracing::warn;

use crate::common::PackedHash;
use crate::digest_hasher::{DigestHasher, DigestHasherFunc, DigestHasherImpl};

const ZERO_DATA: Bytes = Bytes::new();

/// Create a channel pair that can be used to transport buffer objects around to
/// different components. This wrapper is used because the streams give some
/// utility like managing EOF in a more friendly way, ensure if no EOF is received
/// it will send an error to the receiver channel before shutting down and count
/// the number of bytes sent.
#[must_use]
pub fn make_buf_channel_pair() -> (DropCloserWriteHalf, DropCloserReadHalf) {
    // We allow up to 2 items in the buffer at any given time. There is no major
    // reason behind this magic number other than thinking it will be nice to give
    // a little time for another thread to wake up and consume data if another
    // thread is pumping large amounts of data into the channel.
    let (tx, rx) = mpsc::channel(2);
    let eof_sent = Arc::new(AtomicBool::new(false));
    (
        DropCloserWriteHalf {
            tx: Some(tx),
            bytes_written: 0,
            eof_sent: eof_sent.clone(),
            read_check: ReadCheck::Unset,
            read_check_failure: None,
            hash_check_requested: false,
            read_hash: None,
            source_kept: false,
        },
        DropCloserReadHalf {
            rx,
            queued_data: VecDeque::new(),
            replay_data: VecDeque::new(),
            last_err: None,
            eof_sent,
            bytes_received: 0,
            recent_data: Vec::new(),
            max_recent_data_size: 0,
        },
    )
}

/// What a store read has to deliver through a writer before its EOF is
/// accepted. The store facade sets it; the writer enforces it, because the
/// EOF is the moment a reader starts treating what it got as the whole value.
#[derive(Debug, Clone, Copy)]
enum ReadCheck {
    /// Nobody has said what this read should deliver.
    Unset,
    /// The value is not the blob its key names, so its length is not known.
    Unverified,
    /// EOF is accepted once `bytes_written` is exactly `end`.
    Exact { end: u64 },
}

/// A chunk larger than this is hashed in slices with a yield between them,
/// so a store that sends a whole blob as one chunk does not hold a runtime
/// thread for the length of the blob.
const HASH_SLICE_SIZE: usize = 1024 * 1024;

/// The hash of a read, taken as its bytes are forwarded.
#[derive(Debug)]
struct ReadHash {
    expected: PackedHash,
    hashers: Vec<(DigestHasherFunc, DigestHasherImpl)>,
}

impl ReadHash {
    fn new(expected: PackedHash, function: Option<DigestHasherFunc>) -> Self {
        // A key does not record which function made it, so without the
        // request's function the bytes may match under either.
        let functions = function.map_or_else(
            || vec![DigestHasherFunc::Sha256, DigestHasherFunc::Blake3],
            |function| vec![function],
        );
        Self {
            expected,
            hashers: functions
                .into_iter()
                .map(|function| (function, function.hasher()))
                .collect(),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for (_, hasher) in &mut self.hashers {
            hasher.update(bytes);
        }
    }

    fn matches(&mut self) -> bool {
        self.hashers
            .iter_mut()
            .any(|(_, hasher)| *hasher.finalize_digest().packed_hash() == self.expected)
    }

    fn mismatch_error(&self) -> Error {
        let functions: Vec<String> = self
            .hashers
            .iter()
            .map(|(function, _)| function.to_string())
            .collect();
        make_err!(
            Code::DataLoss,
            "Read has the length its digest names but does not hash to it under {}",
            functions.join(" or ")
        )
    }
}

/// Writer half of the pair.
#[derive(Debug)]
pub struct DropCloserWriteHalf {
    tx: Option<mpsc::Sender<Bytes>>,
    bytes_written: u64,
    eof_sent: Arc<AtomicBool>,
    read_check: ReadCheck,
    read_check_failure: Option<Error>,
    hash_check_requested: bool,
    read_hash: Option<ReadHash>,
    source_kept: bool,
}

impl DropCloserWriteHalf {
    /// Marks reads through this writer as not checked against their key.
    /// For values a digest key does not describe (an action result, an
    /// encoded frame). Does nothing once a check is set: an inner layer
    /// cannot loosen what an outer one asked for.
    pub const fn set_unverified(&mut self) {
        if matches!(self.read_check, ReadCheck::Unset) {
            self.read_check = ReadCheck::Unverified;
        }
    }

    /// Whether [`Self::set_unverified`] applies to this writer.
    #[must_use]
    pub const fn is_unverified(&self) -> bool {
        matches!(self.read_check, ReadCheck::Unverified)
    }

    /// Requires exactly `expected` more bytes before the EOF. Returns whether
    /// this call set the check; `false` means an outer caller already decided
    /// for this writer and that decision stands.
    pub const fn expect_exact(&mut self, expected: u64) -> bool {
        if !matches!(self.read_check, ReadCheck::Unset) {
            return false;
        }
        self.read_check = ReadCheck::Exact {
            end: self.bytes_written.saturating_add(expected),
        };
        true
    }

    /// Asks for the next whole read of a digest key through this writer to
    /// be hashed against the key as well. A cache fill asks: what it stores
    /// is served to every later reader.
    pub const fn request_hash_check(&mut self) {
        self.hash_check_requested = true;
    }

    /// Whether [`Self::request_hash_check`] was called for this writer.
    #[must_use]
    pub const fn hash_check_requested(&self) -> bool {
        self.hash_check_requested
    }

    /// Keeps a read through this writer that fails its check from deleting
    /// the copy it came from; only cache copies inside that store are
    /// dropped. For a store read by one that must not write to it.
    pub const fn keep_source(&mut self) {
        self.source_kept = true;
    }

    /// Whether [`Self::keep_source`] was called for this writer.
    #[must_use]
    pub const fn source_kept(&self) -> bool {
        self.source_kept
    }

    /// Adds the key's hash to a check set by [`Self::expect_exact`]: the
    /// bytes must hash to `expected` under `function`, or under either
    /// supported function when the read's function is not known.
    pub fn expect_hash(&mut self, expected: PackedHash, function: Option<DigestHasherFunc>) {
        if matches!(self.read_check, ReadCheck::Exact { .. }) {
            self.read_hash = Some(ReadHash::new(expected, function));
        }
    }

    /// Ends the check set by [`Self::expect_exact`] and returns its verdict.
    /// `read_ok` is whether the read itself reported success: a read that
    /// failed for another reason is not also a short read.
    pub fn finish_read_check(&mut self, read_ok: bool) -> Result<(), Error> {
        let check = core::mem::replace(&mut self.read_check, ReadCheck::Unset);
        let read_hash = self.read_hash.take();
        self.hash_check_requested = false;
        if let Some(err) = self.read_check_failure.take() {
            return Err(err);
        }
        let ReadCheck::Exact { end } = check else {
            return Ok(());
        };
        if !read_ok {
            return Ok(());
        }
        if self.bytes_written != end {
            return Err(Self::short_read_error(
                end.saturating_sub(self.bytes_written),
            ));
        }
        // Still here when the store returned without sending an EOF.
        if let Some(mut read_hash) = read_hash
            && !read_hash.matches()
        {
            return Err(read_hash.mismatch_error());
        }
        Ok(())
    }

    fn short_read_error(short_by: u64) -> Error {
        make_err!(
            Code::DataLoss,
            "Read ended {short_by} bytes short of the length its digest names"
        )
    }

    /// Closes the channel without an EOF, so the reader gets an error
    /// instead of a clean end, and keeps `err` as the check's verdict. The
    /// store writing here is not told: it would retry a read that cannot
    /// succeed, and the facade that set the check reports the failure.
    fn fail_read_check(&mut self, err: Error) {
        self.tx = None;
        self.read_check_failure = Some(err);
    }

    /// Whether `buf_len` more bytes may be forwarded. A chunk that takes the
    /// read past its expected length fails the check; everything after a
    /// failed check is counted and dropped.
    fn read_check_allows(&mut self, buf_len: u64) -> bool {
        let total = self.bytes_written.saturating_add(buf_len);
        if self.read_check_failure.is_none() {
            match self.read_check {
                ReadCheck::Exact { end } if total > end => self.fail_read_check(make_err!(
                    Code::DataLoss,
                    "Read ran at least {} bytes past the length its digest names",
                    total - end
                )),
                _ => return true,
            }
        }
        self.bytes_written = total;
        false
    }

    /// Sends data over the channel to the receiver.
    pub fn send(&mut self, buf: Bytes) -> impl Future<Output = Result<(), Error>> + '_ {
        self.send_get_bytes_on_error(buf).map_err(|err| err.0)
    }

    /// Sends data over the channel to the receiver from a blocking thread.
    pub fn blocking_send(&mut self, buf: Bytes) -> Result<(), Error> {
        let buf_len = u64::try_from(buf.len()).err_tip(|| "Could not convert usize to u64")?;
        if buf_len == 0 {
            return Err(make_input_err!(
                "Cannot send EOF in blocking_send(). Instead use send_eof()"
            ));
        }
        if !self.read_check_allows(buf_len) {
            return Ok(());
        }
        if let Some(read_hash) = self.read_hash.as_mut() {
            read_hash.update(&buf);
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| make_err!(Code::Internal, "Tried to send while stream is closed"))?;
        if let Err(err) = tx.blocking_send(buf) {
            self.tx = None;
            return Err(make_err!(
                Code::Internal,
                "Failed to write to data, receiver disconnected: {} bytes",
                err.0.len()
            ));
        }
        self.bytes_written += buf_len;
        Ok(())
    }

    /// Sends data over the channel to the receiver.
    #[inline]
    async fn send_get_bytes_on_error(&mut self, buf: Bytes) -> Result<(), (Error, Bytes)> {
        let Ok(buf_len) = u64::try_from(buf.len()) else {
            return Err((
                make_err!(Code::Internal, "Could not convert usize to u64"),
                buf,
            ));
        };
        if buf_len != 0 && !self.read_check_allows(buf_len) {
            return Ok(());
        }
        if let Some(read_hash) = self.read_hash.as_mut() {
            let mut slices = buf.chunks(HASH_SLICE_SIZE).peekable();
            while let Some(slice) = slices.next() {
                read_hash.update(slice);
                if slices.peek().is_some() {
                    tokio::task::yield_now().await;
                }
            }
        }
        let Some(tx) = self.tx.as_ref() else {
            return Err((
                make_err!(Code::Internal, "Tried to send while stream is closed"),
                buf,
            ));
        };
        if buf_len == 0 {
            return Err((
                make_input_err!("Cannot send EOF in send(). Instead use send_eof()"),
                buf,
            ));
        }
        if let Err(err) = tx.send(buf).await {
            // Close our channel.
            self.tx = None;
            return Err((
                make_err!(
                    Code::Internal,
                    "Failed to write to data, receiver disconnected"
                ),
                err.0,
            ));
        }
        self.bytes_written += buf_len;
        Ok(())
    }

    /// Binds a reader and a writer together. This will send all the data from the reader
    /// to the writer until an EOF is received.
    /// This will always read one message ahead to ensure that if an error happens
    /// on the EOF message it will not forward on the last payload message and instead
    /// forward on the error.
    pub async fn bind_buffered(&mut self, reader: &mut DropCloserReadHalf) -> Result<(), Error> {
        loop {
            let chunk = reader
                .recv()
                .await
                .err_tip(|| "In DropCloserWriteHalf::bind_buffered::recv")?;
            if chunk.is_empty() {
                self.send_eof()
                    .err_tip(|| "In DropCloserWriteHalf::bind_buffered::send_eof")?;
                break; // EOF.
            }
            // Always read one message ahead so if we get an error on our EOF
            // we forward it on to the reader.
            if reader.peek().await.is_err() {
                // Read our next message for good book keeping.
                drop(
                    reader
                        .recv()
                        .await
                        .err_tip(|| "In DropCloserWriteHalf::bind_buffered::peek::eof")?,
                );
                return Err(make_err!(
                    Code::Internal,
                    "DropCloserReadHalf::peek() said error, but when data received said Ok. This should never happen."
                ));
            }
            match self.send_get_bytes_on_error(chunk).await {
                Ok(()) => {}
                Err(e) => {
                    reader.queued_data.push_front(e.1);
                    return Err(e.0).err_tip(|| "In DropCloserWriteHalf::bind_buffered::send");
                }
            }
        }
        Ok(())
    }

    /// Sends an EOF (End of File) message to the receiver which will gracefully let the
    /// stream know it has no more data. This will close the stream.
    pub fn send_eof(&mut self) -> Result<(), Error> {
        if self.read_check_failure.is_some() {
            return Ok(());
        }
        if let ReadCheck::Exact { end } = self.read_check
            && self.bytes_written != end
            && !self.eof_sent.load(Ordering::Acquire)
        {
            self.fail_read_check(Self::short_read_error(end - self.bytes_written));
            return Ok(());
        }
        if let Some(mut read_hash) = self.read_hash.take()
            && !self.eof_sent.load(Ordering::Acquire)
            && !read_hash.matches()
        {
            self.fail_read_check(read_hash.mismatch_error());
            return Ok(());
        }
        // Flag that we have sent the EOF.
        let eof_was_sent = self.eof_sent.swap(true, Ordering::Release);
        if eof_was_sent {
            warn!(
                "Stream already closed when eof already was sent. This is often ok for retry was triggered, but should not happen on happy path."
            );
            return Ok(());
        }

        // Now close our stream.
        self.tx = None;
        Ok(())
    }

    /// Returns the number of bytes written so far. This does not mean the receiver received
    /// all of the bytes written to the stream so far.
    #[must_use]
    pub const fn get_bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns if the pipe was broken. This is good for determining if the reader broke the
    /// pipe or the writer broke the pipe, since this will only return true if the pipe was
    /// broken by the writer.
    #[must_use]
    pub const fn is_pipe_broken(&self) -> bool {
        self.tx.is_none()
    }
}

/// Reader half of the pair.
#[derive(Debug)]
pub struct DropCloserReadHalf {
    rx: mpsc::Receiver<Bytes>,
    /// Number of bytes received over the stream.
    bytes_received: u64,
    eof_sent: Arc<AtomicBool>,
    /// If there was an error in the stream, this will be set to the last error.
    last_err: Option<Error>,
    /// If not empty, this is the data that needs to be sent out before
    /// data from the underlying channel can should be sent. Already counted
    /// in `bytes_received`.
    queued_data: VecDeque<Bytes>,
    /// Data put back by `try_reset_stream`; counted again as it is read.
    replay_data: VecDeque<Bytes>,
    /// As data is being read from the stream, this buffer will be filled
    /// with the most recent data. Once `max_recent_data_size` is reached
    /// this buffer will be cleared and no longer be populated.
    /// This is useful if the caller wants to reset the the reader to before
    /// any of the data was received if possible (eg: something failed and
    /// we want to retry).
    recent_data: Vec<Bytes>,
    /// Amount of data to keep in the `recent_data` buffer before clearing it
    /// and no longer populating it.
    max_recent_data_size: u64,
}

impl DropCloserReadHalf {
    /// Returns if the stream has data ready.
    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    fn recv_inner(&mut self, chunk: Bytes) -> Result<Bytes, Error> {
        // `queued_data` is allowed to have empty bytes that represent EOF
        if chunk.is_empty() && !self.eof_sent.load(Ordering::Acquire) {
            let err = make_err!(Code::Internal, "Sender dropped before sending EOF");
            self.queued_data.clear();
            self.replay_data.clear();
            self.recent_data.clear();
            self.bytes_received = 0;
            self.last_err = Some(err.clone());
            return Err(err);
        }
        Ok(self.count_received(chunk))
    }

    /// Counts a chunk handed out for the first time since the last reset.
    fn count_received(&mut self, chunk: Bytes) -> Bytes {
        if chunk.is_empty() {
            self.maybe_populate_recent_data(&ZERO_DATA);
            return ZERO_DATA;
        }
        self.bytes_received += chunk.len() as u64;
        self.maybe_populate_recent_data(&chunk);
        chunk
    }

    /// Try to receive a chunk of data, returning `None` if none is available.
    pub fn try_recv(&mut self) -> Option<Result<Bytes, Error>> {
        if let Some(err) = &self.last_err {
            return Some(Err(err.clone()));
        }
        if let Some(chunk) = self.queued_data.pop_front() {
            return Some(Ok(chunk));
        }
        let chunk = self.replay_data.pop_front()?;
        Some(Ok(self.count_received(chunk)))
    }

    /// Receive a chunk of data, waiting asynchronously until some is available.
    pub async fn recv(&mut self) -> Result<Bytes, Error> {
        if let Some(result) = self.try_recv() {
            result
        } else {
            // `None` here indicates EOF, which we represent as Zero data
            let data = self.rx.recv().await.unwrap_or(ZERO_DATA);
            self.recv_inner(data)
        }
    }

    /// Receive a chunk of data from a blocking thread.
    pub fn blocking_recv(&mut self) -> Result<Bytes, Error> {
        if let Some(result) = self.try_recv() {
            result
        } else {
            // `None` here indicates EOF, which we represent as Zero data
            let data = self.rx.blocking_recv().unwrap_or(ZERO_DATA);
            self.recv_inner(data)
        }
    }

    fn maybe_populate_recent_data(&mut self, chunk: &Bytes) {
        if self.max_recent_data_size == 0 {
            return; // Fast path.
        }
        if self.bytes_received > self.max_recent_data_size {
            if !self.recent_data.is_empty() {
                self.recent_data.clear();
            }
            return;
        }
        self.recent_data.push(chunk.clone());
    }

    /// Sets the maximum size of the `recent_data` buffer. If the number of bytes
    /// received exceeds this size, the `recent_data` buffer will be cleared and
    /// no longer populated.
    pub const fn set_max_recent_data_size(&mut self, size: u64) {
        self.max_recent_data_size = size;
    }

    /// Attempts to reset the stream to before any data was received. This will
    /// only work if the number of bytes received is less than `max_recent_data_size`.
    ///
    /// On error the state of the stream is undefined and the caller should not
    /// attempt to use the stream again.
    pub fn try_reset_stream(&mut self) -> Result<(), Error> {
        if self.bytes_received > self.max_recent_data_size {
            return Err(make_err!(
                Code::Internal,
                "Cannot reset stream, max_recent_data_size exceeded"
            ));
        }
        let data_sum: u64 = self
            .recent_data
            .iter()
            .map(|chunk| chunk.len() as u64)
            .sum();
        // Ensure the sum of the bytes in recent_data is equal to the bytes_received.
        error_if!(
            data_sum != self.bytes_received,
            "Sum of recent_data bytes does not equal bytes_received"
        );
        // `queued_data` only holds chunks already in `recent_data`.
        self.queued_data.clear();
        for chunk in self.recent_data.drain(..).rev() {
            self.replay_data.push_front(chunk);
        }
        self.bytes_received = 0;
        Ok(())
    }

    /// Drains the reader until an EOF is received, but sends data to the void.
    pub async fn drain(&mut self) -> Result<u64, Error> {
        let mut total_bytes: u64 = 0;
        loop {
            let bytes = self
                .recv()
                .await
                .err_tip(|| "Failed to drain in buf_channel::drain")?;
            if bytes.is_empty() {
                break; // EOF.
            }
            total_bytes += bytes.len().try_into().unwrap_or(0);
        }
        Ok(total_bytes)
    }

    /// Peek the next set of bytes in the stream without consuming them.
    pub async fn peek(&mut self) -> Result<&Bytes, Error> {
        if self.queued_data.is_empty() {
            let chunk = self.recv().await.err_tip(|| "In buf_channel::peek")?;
            self.queued_data.push_front(chunk);
        }
        Ok(self
            .queued_data
            .front()
            .expect("Should have data in the queue"))
    }

    /// The number of bytes received over this stream so far.
    pub const fn get_bytes_received(&self) -> u64 {
        self.bytes_received
    }

    /// Takes exactly `size` number of bytes from the stream and returns them.
    /// This means the stream will keep polling until either an EOF is received or
    /// `size` bytes are received and concat them all together then return them.
    /// This method is optimized to reduce copies when possible.
    /// If `size` is None, it will take all the bytes in the stream.
    pub async fn consume(&mut self, size: Option<usize>) -> Result<Bytes, Error> {
        let size = size.unwrap_or(usize::MAX);
        let first_chunk = {
            let mut chunk = self
                .recv()
                .await
                .err_tip(|| "During first read of buf_channel::take()")?;
            if chunk.is_empty() {
                return Ok(chunk); // EOF.
            }
            if chunk.len() > size {
                let remaining = chunk.split_off(size);
                self.queued_data.push_front(remaining);
                // No need to read EOF if we are a partial chunk.
                return Ok(chunk);
            }
            // Try to read our EOF to ensure our sender did not error out.
            match self.peek().await {
                Ok(peeked_chunk) => {
                    if peeked_chunk.is_empty() || chunk.len() == size {
                        return Ok(chunk);
                    }
                }
                Err(e) => {
                    return Err(e).err_tip(|| "Failed to check if next chunk is EOF")?;
                }
            }
            chunk
        };
        let mut output = BytesMut::new();
        output.extend_from_slice(&first_chunk);

        loop {
            let mut chunk = self
                .recv()
                .await
                .err_tip(|| "During next read of buf_channel::take()")?;
            if chunk.is_empty() {
                break; // EOF.
            }
            if output.len() + chunk.len() > size {
                // Slice off the extra data and put it back into the queue. We are done.
                let remaining = chunk.split_off(size - output.len());
                self.queued_data.push_front(remaining);
            }
            output.extend_from_slice(&chunk);
            if output.len() == size {
                break; // We are done.
            }
        }
        Ok(output.freeze())
    }
}

impl Stream for DropCloserReadHalf {
    type Item = Result<Bytes, std::io::Error>;

    // TODO(palfrey) This is not very efficient as we are creating a new future on every
    // poll() call. It might be better to use a waker.
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Box::pin(self.recv())
            .as_mut()
            .poll(cx)
            .map(|result| match result {
                Ok(bytes) => {
                    if bytes.is_empty() {
                        return None;
                    }
                    Some(Ok(bytes))
                }
                Err(e) => Some(Err(e.to_std_err())),
            })
    }
}
