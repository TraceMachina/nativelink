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

//! Conformance tests for the `RepMaxCDC` chunker against the official REAPI
//! test vectors from the remote-apis repository:
//! <https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/repmaxcdc_test_vectors.txt>
//!
//! Chunk boundaries MUST match byte for byte, otherwise chunks produced by
//! the server never deduplicate against chunks produced by clients.

use core::pin::Pin;
use core::task::{Context, Poll};

use futures::StreamExt;
use nativelink_macro::nativelink_test;
use nativelink_util::rep_max_cdc::{GEAR, GEAR_HASH_WINDOW_SIZE_BYTES, RepMaxCdc};
use pretty_assertions::assert_eq;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::codec::FramedRead;

const TEST_INPUT: &[u8] = include_bytes!("data/SekienAkashita.jpg");
const TEST_VECTORS: &str = include_str!("data/repmaxcdc_test_vectors.txt");

struct ExpectedChunk {
    offset: usize,
    length: usize,
    sha256_hex: String,
}

struct VectorSection {
    min_size: usize,
    horizon_size: usize,
    chunks: Vec<ExpectedChunk>,
}

/// Parses the `# MinSize=<n> HorizonSize=<n>` sections of the vectors file.
fn parse_test_vectors() -> Vec<VectorSection> {
    let mut sections: Vec<VectorSection> = Vec::new();
    for line in TEST_VECTORS.lines() {
        let line = line.trim();
        if let Some(params) = line.strip_prefix("# MinSize=") {
            let (min_size, horizon_size) = params
                .split_once(" HorizonSize=")
                .expect("malformed section header");
            sections.push(VectorSection {
                min_size: min_size.parse().unwrap(),
                horizon_size: horizon_size.parse().unwrap(),
                chunks: Vec::new(),
            });
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let chunk = ExpectedChunk {
            offset: fields.next().unwrap().parse().unwrap(),
            length: fields.next().unwrap().parse().unwrap(),
            sha256_hex: fields.next().unwrap().to_string(),
        };
        sections
            .last_mut()
            .expect("chunk line before any section header")
            .chunks
            .push(chunk);
    }
    assert!(!sections.is_empty(), "no sections parsed");
    sections
}

/// Chunks `data` held entirely in memory, returning the chunk lengths.
fn chunk_lengths(data: &[u8], min_size: usize, horizon_size: usize) -> Vec<usize> {
    let mut chunker = RepMaxCdc::new(min_size, horizon_size);
    let mut lengths = Vec::new();
    let mut offset = 0;
    while let Some(length) = chunker.next_chunk_len(&data[offset..], true) {
        lengths.push(length);
        offset += length;
    }
    assert_eq!(offset, data.len(), "chunks do not cover the input");
    lengths
}

fn gear_hash(data: &[u8]) -> u64 {
    data.iter().fold(0u64, |hash, &byte| {
        (hash << 1).wrapping_add(GEAR[byte as usize])
    })
}

/// A direct implementation of the REAPI `RepMaxCDC` definition, which hashes
/// the input repeatedly and serves as the oracle for the optimized chunker.
fn simple_chunk_lengths(data: &[u8], min_size: usize, horizon_size: usize) -> Vec<usize> {
    let peek_size = 2 * min_size + horizon_size;
    let mut lengths = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let d = &data[offset..data.len().min(offset + peek_size)];
        let length = if d.len() < 2 * min_size {
            d.len()
        } else {
            let mut d = &d[..d.len() - min_size];
            let initial_hash = gear_hash(&d[min_size - GEAR_HASH_WINDOW_SIZE_BYTES..min_size]);
            loop {
                let mut hash = initial_hash;
                let mut best_hash = hash;
                let mut best_cut_offset = 0;
                for (i, &byte) in d[min_size..].iter().enumerate() {
                    if i >= best_cut_offset + min_size {
                        break;
                    }
                    hash = (hash << 1).wrapping_add(GEAR[byte as usize]);
                    if best_hash < hash {
                        best_hash = hash;
                        best_cut_offset = i + 1;
                    }
                }
                if best_cut_offset < min_size {
                    break min_size + best_cut_offset;
                }
                d = &d[..best_cut_offset];
            }
        };
        lengths.push(length);
        offset += length;
    }
    lengths
}

/// Yields at most `max_read` bytes per read, with sizes varying from read
/// to read, so the chunker is exercised across buffer refills.
struct SmallReads<'a> {
    data: &'a [u8],
    rng: SmallRng,
    max_read: usize,
}

impl AsyncRead for SmallReads<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let max_read = self.max_read;
        let len = self
            .rng
            .random_range(1..=max_read)
            .min(self.data.len())
            .min(buf.remaining());
        let (head, tail) = self.data.split_at(len);
        buf.put_slice(head);
        self.data = tail;
        Poll::Ready(Ok(()))
    }
}

#[nativelink_test]
async fn matches_reapi_test_vectors() -> Result<(), Box<dyn core::error::Error>> {
    assert_eq!(
        hex::encode(Sha256::digest(TEST_INPUT)),
        "d9e749d9367fc908876749d6502eb212fee88c9a94892fb07da5ef3ba8bc39ed",
        "test fixture does not match the input named in the vectors file"
    );
    let sections = parse_test_vectors();
    assert_eq!(sections.len(), 3, "expected three parameter sets");
    for section in sections {
        let (min, horizon) = (section.min_size, section.horizon_size);
        let lengths = chunk_lengths(TEST_INPUT, min, horizon);
        assert_eq!(
            lengths.len(),
            section.chunks.len(),
            "chunk count, min {min} horizon {horizon}"
        );
        let mut offset = 0;
        for (length, expected) in lengths.iter().zip(&section.chunks) {
            assert_eq!(
                offset, expected.offset,
                "offset, min {min} horizon {horizon}"
            );
            assert_eq!(
                *length, expected.length,
                "length, min {min} horizon {horizon}"
            );
            assert_eq!(
                hex::encode(Sha256::digest(&TEST_INPUT[offset..offset + length])),
                expected.sha256_hex,
                "sha256, min {min} horizon {horizon}"
            );
            offset += length;
        }
    }
    Ok(())
}

/// The `Decoder` path used by `SplitBlob` must produce the same chunks as
/// the vectors regardless of how the input is split into reads.
#[nativelink_test]
async fn streaming_matches_reapi_test_vectors() -> Result<(), Box<dyn core::error::Error>> {
    for section in parse_test_vectors() {
        for max_read in [1, 63, 4096, 100_000] {
            let reader = SmallReads {
                data: TEST_INPUT,
                rng: SmallRng::seed_from_u64(max_read as u64),
                max_read,
            };
            let chunks: Vec<_> = FramedRead::new(
                reader,
                RepMaxCdc::new(section.min_size, section.horizon_size),
            )
            .map(|chunk| chunk.expect("chunking failed"))
            .collect()
            .await;
            let got: Vec<_> = chunks
                .iter()
                .map(|chunk| (chunk.len(), hex::encode(Sha256::digest(chunk))))
                .collect();
            let expected: Vec<_> = section
                .chunks
                .iter()
                .map(|chunk| (chunk.length, chunk.sha256_hex.clone()))
                .collect();
            assert_eq!(
                got, expected,
                "min {} horizon {} max_read {max_read}",
                section.min_size, section.horizon_size
            );
        }
    }
    Ok(())
}

/// Compares the optimized chunker against the simple one, over random and
/// low-entropy inputs and edge-case parameters.
#[nativelink_test]
async fn matches_simple_reference() -> Result<(), Box<dyn core::error::Error>> {
    let mut rng = SmallRng::seed_from_u64(0x7265_706d_6178);
    for min_size in [64, 65, 100, 128, 1000] {
        for horizon_size in [
            0,
            1,
            63,
            64,
            min_size - 1,
            min_size,
            2 * (min_size - 1),
            2 * min_size,
            3 * min_size + 7,
            8 * min_size,
        ] {
            for round in 0..20 {
                let size = rng.random_range(0..40 * min_size);
                let data: Vec<u8> = match round % 4 {
                    0 | 1 => (0..size).map(|_| rng.random()).collect(),
                    // Few distinct bytes produce long runs of equal hashes.
                    2 => (0..size).map(|_| rng.random_range(0..3)).collect(),
                    _ => {
                        let period = rng.random_range(1..3 * min_size);
                        let pattern: Vec<u8> = (0..period).map(|_| rng.random()).collect();
                        pattern.iter().copied().cycle().take(size).collect()
                    }
                };
                assert_eq!(
                    chunk_lengths(&data, min_size, horizon_size),
                    simple_chunk_lengths(&data, min_size, horizon_size),
                    "min {min_size} horizon {horizon_size} round {round} size {size}"
                );
            }
        }
    }
    Ok(())
}

#[nativelink_test]
async fn chunk_sizes_within_bounds() -> Result<(), Box<dyn core::error::Error>> {
    let mut rng = SmallRng::seed_from_u64(42);
    let data: Vec<u8> = (0..4 * 1024 * 1024).map(|_| rng.random()).collect();
    let min_size = 16 * 1024;
    let lengths = chunk_lengths(&data, min_size, 8 * min_size);
    let (last, rest) = lengths.split_last().unwrap();
    for length in rest {
        assert!(
            (min_size..2 * min_size).contains(length),
            "chunk of {length} bytes"
        );
    }
    assert!(
        *last >= min_size && *last < 2 * min_size,
        "last chunk {last}"
    );
    Ok(())
}

#[nativelink_test]
async fn zero_horizon_is_fixed_size() -> Result<(), Box<dyn core::error::Error>> {
    let data = vec![7u8; 10_000];
    assert_eq!(chunk_lengths(&data, 1000, 0), vec![1000; 10]);
    assert_eq!(chunk_lengths(&data[..2500], 1000, 0), vec![1000, 1500]);
    assert_eq!(chunk_lengths(&data[..999], 1000, 0), vec![999]);
    assert_eq!(chunk_lengths(&[], 1000, 0), Vec::<usize>::new());
    Ok(())
}
