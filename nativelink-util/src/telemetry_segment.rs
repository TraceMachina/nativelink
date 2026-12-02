// Copyright 2026 Trace Machina, Inc. All rights reserved.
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

//! The file a telemetry spool is sealed into.
//!
//! A segment is written once, under a key no other writer can produce, and
//! is never changed. All integers are little endian.
//!
//! ```text
//! offset   size  field
//! 0        4     magic, the bytes "NLTS"
//! 4        4     format version, u32 (1)
//! 8        4     header length H, u32: the offset the frame starts at
//! 12       8     boot id, u64: random per start of the writer
//! 20       8     segment number, u64: from 0, in order, per boot id
//! 28       2     length P of the writer's name, u16
//! 30       P     the writer's name (its pod), UTF-8
//! 30+P     H-30-P  nothing today; header fields added later go here
//! H        ...   one zstd frame. Its content is the records, each a
//!                protobuf varint length followed by a `SegmentRecord`
//! end-28   8     record count, u64
//! end-20   8     receive time of the first record, Unix nanoseconds, u64
//! end-12   8     receive time of the last record, Unix nanoseconds, u64
//! end-4    4     CRC-32C (Castagnoli) of every byte before it, u32
//! ```
//!
//! A reader checks, in this order: the magic and the version, so a file of
//! a later version is refused as unsupported rather than as damaged,
//! whatever that version does with the rest; then the checksum, which a
//! file cut short by a partial upload fails wherever it was cut. It finds
//! the frame by the header length and skips header bytes it does not know,
//! so a field can be added to the header without a new version.

use std::io::Read;

use bytes::{BufMut, Bytes, BytesMut};
use jiff::Timestamp;
use jiff::tz::Offset;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_proto::com::github::trace_machina::nativelink::events::SegmentRecord;
use prost::Message;

use crate::wire_compression::ZSTD_COMPRESSION_LEVEL;

pub const SEGMENT_MAGIC: [u8; 4] = *b"NLTS";
pub const SEGMENT_VERSION: u32 = 1;

const FIXED_HEADER_LEN: usize = 30;
const FOOTER_LEN: usize = 28;

/// What a segment says about itself, outside its records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentInfo {
    /// The writer's name. In a key it is followed by the boot id and the
    /// number, so a reader splits a key from the right.
    pub pod: String,
    pub boot_id: u64,
    pub number: u64,
    pub records: u64,
    pub first_received_unix_nanos: u64,
    pub last_received_unix_nanos: u64,
}

impl SegmentInfo {
    /// The object key: `telemetry/v1/<UTC date>/<pod>-<boot id>-<number>.seg`.
    /// The date is the last record's, so one day is one listable prefix; pod,
    /// boot id and number make the key unique without coordination.
    pub fn key(&self) -> String {
        let seconds = i64::try_from(self.last_received_unix_nanos / 1_000_000_000).unwrap_or(0);
        let date = Offset::UTC
            .to_datetime(Timestamp::from_second(seconds).unwrap_or(Timestamp::UNIX_EPOCH))
            .date();
        format!(
            "telemetry/v1/{:04}-{:02}-{:02}/{}-{:016x}-{:010}.seg",
            date.year(),
            date.month(),
            date.day(),
            self.pod,
            self.boot_id,
            self.number,
        )
    }
}

/// Builds the file for `records`, which is the records already encoded one
/// after another, each with its varint length. Compresses, so call it off
/// the async runtime.
pub fn encode_segment(info: &SegmentInfo, records: &[u8]) -> Result<Bytes, Error> {
    let pod_len =
        u16::try_from(info.pod.len()).err_tip(|| "Telemetry segment writer name is too long")?;
    let header_len = u32::try_from(FIXED_HEADER_LEN + info.pod.len())
        .err_tip(|| "Telemetry segment header is too long")?;
    let frame = zstd::bulk::compress(records, ZSTD_COMPRESSION_LEVEL).map_err(|e| {
        make_err!(
            Code::Internal,
            "Could not compress a telemetry segment: {e}"
        )
    })?;
    let mut out =
        BytesMut::with_capacity(FIXED_HEADER_LEN + info.pod.len() + frame.len() + FOOTER_LEN);
    out.put_slice(&SEGMENT_MAGIC);
    out.put_u32_le(SEGMENT_VERSION);
    out.put_u32_le(header_len);
    out.put_u64_le(info.boot_id);
    out.put_u64_le(info.number);
    out.put_u16_le(pod_len);
    out.put_slice(info.pod.as_bytes());
    out.put_slice(&frame);
    out.put_u64_le(info.records);
    out.put_u64_le(info.first_received_unix_nanos);
    out.put_u64_le(info.last_received_unix_nanos);
    let checksum = crc32c(&out);
    out.put_u32_le(checksum);
    Ok(out.freeze())
}

/// Reads a segment back. Refuses, with `DataLoss`, a file whose checksum,
/// magic or record count is off, and with `Unimplemented` a version it does
/// not know.
///
/// A segment's figures are its writer's claim, and a small file can claim
/// much: `max_records_len` bounds what the frame may decompress to, and
/// `max_records` how many records are taken from it (an empty record is one
/// byte in the frame and a whole `SegmentRecord` in memory). Past either the
/// answer is `ResourceExhausted`.
pub fn decode_segment(
    data: &[u8],
    max_records_len: usize,
    max_records: u64,
) -> Result<(SegmentInfo, Vec<SegmentRecord>), Error> {
    let cut = || make_err!(Code::DataLoss, "Telemetry segment is cut short or corrupt");
    let u32_at = |at: usize| -> Result<u32, Error> {
        let bytes = data.get(at..at + 4).ok_or_else(cut)?;
        Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| cut())?))
    };
    let u64_at = |at: usize| -> Result<u64, Error> {
        let bytes = data.get(at..at + 8).ok_or_else(cut)?;
        Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| cut())?))
    };
    // The version before the checksum: a later version may lay out, or
    // check, the rest of the file another way, and is not a damaged file.
    if data.len() < 8 {
        return Err(cut());
    }
    if data.get(..4) != Some(&SEGMENT_MAGIC[..]) {
        return Err(make_err!(Code::DataLoss, "Not a telemetry segment"));
    }
    let version = u32_at(4)?;
    if version != SEGMENT_VERSION {
        return Err(make_err!(
            Code::Unimplemented,
            "Telemetry segment version {version} is not supported, this reader knows {SEGMENT_VERSION}"
        ));
    }
    if data.len() < FIXED_HEADER_LEN + FOOTER_LEN {
        return Err(cut());
    }
    let checksum_at = data.len() - 4;
    if crc32c(data.get(..checksum_at).ok_or_else(cut)?) != u32_at(checksum_at)? {
        return Err(cut());
    }
    // The checksum held, so the offsets below are the writer's. They are
    // still checked: a writer can be wrong.
    let pod_len = usize::from(u16::from_le_bytes(
        data.get(28..30)
            .ok_or_else(cut)?
            .try_into()
            .map_err(|_| cut())?,
    ));
    let pod_end = FIXED_HEADER_LEN + pod_len;
    let frame_start = usize::try_from(u32_at(8)?).map_err(|_| cut())?;
    let frame_end = data.len() - FOOTER_LEN;
    // Between the name and the frame are header fields of a later writer.
    if frame_start < pod_end || frame_start > frame_end {
        return Err(cut());
    }
    let pod = data.get(FIXED_HEADER_LEN..pod_end).ok_or_else(cut)?;
    let frame = data.get(frame_start..frame_end).ok_or_else(cut)?;
    let info = SegmentInfo {
        pod: String::from_utf8(pod.to_vec()).map_err(|_| cut())?,
        boot_id: u64_at(12)?,
        number: u64_at(20)?,
        records: u64_at(frame_end)?,
        first_received_unix_nanos: u64_at(frame_end + 8)?,
        last_received_unix_nanos: u64_at(frame_end + 16)?,
    };
    // Before anything is expanded.
    if info.records > max_records {
        return Err(make_err!(
            Code::ResourceExhausted,
            "Telemetry segment says it holds {} records, past the {max_records} a reader takes",
            info.records
        ));
    }

    // One byte past the bound, so a frame that expands further is refused
    // instead of silently shortened.
    let limit = u64::try_from(max_records_len)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut raw = Vec::new();
    zstd::stream::read::Decoder::new(frame)
        .and_then(|decoder| decoder.take(limit).read_to_end(&mut raw))
        .map_err(|e| make_err!(Code::DataLoss, "Telemetry segment does not decompress: {e}"))?;
    if raw.len() > max_records_len {
        return Err(make_err!(
            Code::ResourceExhausted,
            "Telemetry segment expands past {max_records_len} bytes"
        ));
    }
    let mut records = Vec::new();
    let mut rest = raw.as_slice();
    while !rest.is_empty() {
        // Never more than the count that was just checked against the bound.
        if u64::try_from(records.len()).unwrap_or(u64::MAX) >= info.records {
            return Err(make_err!(
                Code::DataLoss,
                "Telemetry segment holds more records than the {} it says",
                info.records
            ));
        }
        records.push(
            SegmentRecord::decode_length_delimited(&mut rest)
                .map_err(|e| make_err!(Code::DataLoss, "Telemetry segment record: {e}"))?,
        );
    }
    if u64::try_from(records.len()).ok() != Some(info.records) {
        return Err(make_err!(
            Code::DataLoss,
            "Telemetry segment holds {} records and says {}",
            records.len(),
            info.records
        ));
    }
    Ok((info, records))
}

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut index = 0;
    // The same number as `index`, as the table's value type.
    let mut value = 0u32;
    while index < 256 {
        let mut crc = value;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
        value += 1;
    }
    table
};

/// CRC-32C (Castagnoli), the checksum object stores and iSCSI use. A table
/// walk is enough here: it runs once per segment, beside its compression.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc = CRC32C_TABLE[usize::from(crc.to_le_bytes()[0] ^ byte)] ^ (crc >> 8);
    }
    !crc
}
