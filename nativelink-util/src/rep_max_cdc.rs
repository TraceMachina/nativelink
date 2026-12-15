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

//! The `RepMaxCDC` content-defined chunking algorithm, one of the two
//! chunking functions standardized by the REAPI (`RepMaxCdcParams`). It
//! produces the cutting points of the REAPI test vectors.
//!
//! `MaxCDC` places a cut where the Gear rolling hash is largest within a
//! window. `RepMaxCDC` applies it repeatedly: of all cutting points
//! that are local maxima over a span of `min_size` bytes, it selects the
//! leftmost one that has no larger point within `min_size` bytes to its
//! right. Every chunk except the last chunk of a short input is in the
//! range `[min_size, 2 * min_size)`.

use bytes::{Bytes, BytesMut};
use tokio_util::codec::Decoder;

/// Number of bytes that contribute to the Gear rolling hash.
pub const GEAR_HASH_WINDOW_SIZE_BYTES: usize = 64;

/// The Gear table shared by `FastCDC` 2020 and `RepMaxCDC`, identical to the
/// table used by `fastcdc-rs`. The REAPI test vectors for both functions
/// depend on it.
#[expect(
    clippy::unreadable_literal,
    reason = "kept in the same format as the upstream tables for comparison"
)]
#[rustfmt::skip]
pub const GEAR: [u64; 256] = [
    0x3b5d3c7d207e37dc, 0x784d68ba91123086, 0xcd52880f882e7298, 0xeacf8e4e19fdcca7,
    0xc31f385dfbd1632b, 0x1d5f27001e25abe6, 0x83130bde3c9ad991, 0xc4b225676e9b7649,
    0xaa329b29e08eb499, 0xb67fcbd21e577d58, 0x0027baaada2acf6b, 0xe3ef2d5ac73c2226,
    0x0890f24d6ed312b7, 0xa809e036851d7c7e, 0xf0a6fe5e0013d81b, 0x1d026304452cec14,
    0x03864632648e248f, 0xcdaacf3dcd92b9b4, 0xf5e012e63c187856, 0x8862f9d3821c00b6,
    0xa82f7338750f6f8a, 0x1e583dc6c1cb0b6f, 0x7a3145b69743a7f1, 0xabb20fee404807eb,
    0xb14b3cfe07b83a5d, 0xb9dc27898adb9a0f, 0x3703f5e91baa62be, 0xcf0bb866815f7d98,
    0x3d9867c41ea9dcd3, 0x1be1fa65442bf22c, 0x14300da4c55631d9, 0xe698e9cbc6545c99,
    0x4763107ec64e92a5, 0xc65821fc65696a24, 0x76196c064822f0b7, 0x485be841f3525e01,
    0xf652bc9c85974ff5, 0xcad8352face9e3e9, 0x2a6ed1dceb35e98e, 0xc6f483badc11680f,
    0x3cfd8c17e9cf12f1, 0x89b83c5e2ea56471, 0xae665cfd24e392a9, 0xec33c4e504cb8915,
    0x3fb9b15fc9fe7451, 0xd7fd1fd1945f2195, 0x31ade0853443efd8, 0x255efc9863e1e2d2,
    0x10eab6008d5642cf, 0x46f04863257ac804, 0xa52dc42a789a27d3, 0xdaaadf9ce77af565,
    0x6b479cd53d87febb, 0x6309e2d3f93db72f, 0xc5738ffbaa1ff9d6, 0x6bd57f3f25af7968,
    0x67605486d90d0a4a, 0xe14d0b9663bfbdae, 0xb7bbd8d816eb0414, 0xdef8a4f16b35a116,
    0xe7932d85aaaffed6, 0x08161cbae90cfd48, 0x855507beb294f08b, 0x91234ea6ffd399b2,
    0xad70cf4b2435f302, 0xd289a97565bc2d27, 0x8e558437ffca99de, 0x96d2704b7115c040,
    0x0889bbcdfc660e41, 0x5e0d4e67dc92128d, 0x72a9f8917063ed97, 0x438b69d409e016e3,
    0xdf4fed8a5d8a4397, 0x00f41dcf41d403f7, 0x4814eb038e52603f, 0x9dafbacc58e2d651,
    0xfe2f458e4be170af, 0x4457ec414df6a940, 0x06e62f1451123314, 0xbd1014d173ba92cc,
    0xdef318e25ed57760, 0x9fea0de9dfca8525, 0x459de1e76c20624b, 0xaeec189617e2d666,
    0x126a2c06ab5a83cb, 0xb1321532360f6132, 0x65421503dbb40123, 0x2d67c287ea089ab3,
    0x6c93bff5a56bd6b6, 0x4ffb2036cab6d98d, 0xce7b785b1be7ad4f, 0xedb42ef6189fd163,
    0xdc905288703988f6, 0x365f9c1d2c691884, 0xc640583680d99bfe, 0x3cd4624c07593ec6,
    0x7f1ea8d85d7c5805, 0x014842d480b57149, 0x0b649bcb5a828688, 0xbcd5708ed79b18f0,
    0xe987c862fbd2f2f0, 0x982731671f0cd82c, 0xbaf13e8b16d8c063, 0x8ea3109cbd951bba,
    0xd141045bfb385cad, 0x2acbc1a0af1f7d30, 0xe6444d89df03bfdf, 0xa18cc771b8188ff9,
    0x9834429db01c39bb, 0x214add07fe086a1f, 0x8f07c19b1f6b3ff9, 0x56a297b1bf4ffe55,
    0x94d558e493c54fc7, 0x40bfc24c764552cb, 0x931a706f8a8520cb, 0x32229d322935bd52,
    0x2560d0f5dc4fefaf, 0x9dbcc48355969bb6, 0x0fd81c3985c0b56a, 0xe03817e1560f2bda,
    0xc1bb4f81d892b2d5, 0xb0c4864f4e28d2d7, 0x3ecc49f9d9d6c263, 0x51307e99b52ba65e,
    0x8af2b688da84a752, 0xf5d72523b91b20b6, 0x6d95ff1ff4634806, 0x562f21555458339a,
    0xc0ce47f889336346, 0x487823e5089b40d8, 0xe4727c7ebc6d9592, 0x5a8f7277e94970ba,
    0xfca2f406b1c8bb50, 0x5b1f8a95f1791070, 0xd304af9fc9028605, 0x5440ab7fc930e748,
    0x312d25fbca2ab5a1, 0x10f4a4b234a4d575, 0x90301d55047e7473, 0x3b6372886c61591e,
    0x293402b77c444e06, 0x451f34a4d3e97dd7, 0x3158d814d81bc57b, 0x034942425b9bda69,
    0xe2032ff9e532d9bb, 0x62ae066b8b2179e5, 0x9545e10c2f8d71d8, 0x7ff7483eb2d23fc0,
    0x00945fcebdc98d86, 0x8764bbbe99b26ca2, 0x1b1ec62284c0bfc3, 0x58e0fcc4f0aa362b,
    0x5f4abefa878d458d, 0xfd74ac2f9607c519, 0xa4e3fb37df8cbfa9, 0xbf697e43cac574e5,
    0x86f14a3f68f4cd53, 0x24a23d076f1ce522, 0xe725cd8048868cc8, 0xbf3c729eb2464362,
    0xd8f6cd57b3cc1ed8, 0x6329e52425541577, 0x62aa688ad5ae1ac0, 0x0a242566269bf845,
    0x168b1a4753aca74b, 0xf789afefff2e7e3c, 0x6c3362093b6fccdb, 0x4ce8f50bd28c09b2,
    0x006a2db95ae8aa93, 0x975b0d623c3d1a8c, 0x18605d3935338c5b, 0x5bb6f6136cad3c71,
    0x0f53a20701f8d8a6, 0xab8c5ad2e7e93c67, 0x40b5ac5127acaa29, 0x8c7bf63c2075895f,
    0x78bd9f7e014a805c, 0xb2c9e9f4f9c8c032, 0xefd6049827eb91f3, 0x2be459f482c16fbd,
    0xd92ce0c5745aaa8c, 0x0aaa8fb298d965b9, 0x2b37f92c6c803b15, 0x8c54a5e94e0f0e78,
    0x95f9b6e90c0a3032, 0xe7939faa436c7874, 0xd16bfe8f6a8a40c9, 0x44982b86263fd2fa,
    0xe285fb39f984e583, 0x779a8df72d7619d3, 0xf2d79a8de8d5dd1e, 0xd1037354d66684e2,
    0x004c82a4e668a8e5, 0x31d40a7668b044e6, 0xd70578538bd02c11, 0xdb45431078c5f482,
    0x977121bb7f6a51ad, 0x73d5ccbd34eff8dd, 0xe437a07d356e17cd, 0x47b2782043c95627,
    0x9fb251413e41d49a, 0xccd70b60652513d3, 0x1c95b31e8a1b49b2, 0xcae73dfd1bcb4c1b,
    0x34d98331b1f5b70f, 0x784e39f22338d92f, 0x18613d4a064df420, 0xf1d8dae25f0bcebe,
    0x33f77c15ae855efc, 0x3c88b3b912eb109c, 0x956a2ec96bafeea5, 0x1aa005b5e0ad0e87,
    0x5500d70527c4bb8e, 0xe36c57196421cc44, 0x13c4d286cc36ee39, 0x5654a23d818b2a81,
    0x77b1dc13d161abdc, 0x734f44de5f8d5eb5, 0x60717e174a6c89a2, 0xd47d9649266a211e,
    0x5b13a4322bb69e90, 0xf7669609f8b5fc3c, 0x21e6ac55bedcdac9, 0x9b56b62b61166dea,
    0xf48f66b939797e9c, 0x35f332f9c0e6ae9a, 0xcc733f6a9a878db0, 0x3da161e41cc108c2,
    0xb7d74ae535914d51, 0x4d493b0b11d36469, 0xce264d1dfba9741a, 0xa9d1f2dc7436dc06,
    0x70738016604c2a27, 0x231d36e96e93f3d5, 0x7666881197838d19, 0x4a2a83090aaad40c,
    0xf1e761591668b35d, 0x7363236497f730a7, 0x301080e37379dd4d, 0x502dea2971827042,
    0xc2c5eb858f32625f, 0x786afb9edfafbdff, 0xdaee0d868490b2a4, 0x617366b3268609f6,
    0xae0e35a0fe46173e, 0xd1a07de93e824f11, 0x079b8b115ea4cca8, 0x93a99274558faebb,
    0xfb1e6e22e08a03b3, 0xea635fdba3698dd0, 0xcf53659328503a5c, 0xcde3b31e6fd5d780,
    0x8e3e4221d3614413, 0xef14d0d86bf1a22c, 0xe1d830d3f16c5ddb, 0xaabd2b2a451504e1,
];

#[inline]
const fn gear_step(hash: u64, byte: u8) -> u64 {
    (hash << 1).wrapping_add(GEAR[byte as usize])
}

fn gear_hash(data: &[u8]) -> u64 {
    data.iter().fold(0, |hash, &byte| gear_step(hash, byte))
}

/// Streaming `RepMaxCDC` chunker, usable as a `tokio_util` [`Decoder`]
/// (for example through `FramedRead`) or directly through
/// [`RepMaxCdc::next_chunk_len`].
///
/// At most `2 * min_size + horizon_size` bytes need to be buffered to
/// produce a chunk. Chunks are computed lazily: the expensive pass over
/// the look-ahead window frequently yields several complete chunks at once,
/// which are returned by subsequent calls without hashing again.
#[derive(Debug)]
pub struct RepMaxCdc {
    min_size: usize,
    peek_size: usize,

    /// Sizes of chunks that are already known, in reverse order.
    complete_chunks: Vec<usize>,
    /// Candidate cutting points of the chunks after `complete_chunks`,
    /// relative to the end of the last complete chunk plus `min_size`.
    /// The first entry is always zero; the last one is the offset up to
    /// which data has been hashed.
    incomplete_chunks: Vec<usize>,
    current_hash: u64,
    best_hash: u64,
}

impl RepMaxCdc {
    /// Creates a chunker that produces chunks of at least `min_size` bytes
    /// and fewer than `2 * min_size` bytes, looking `horizon_size` bytes
    /// ahead to select cutting points. A `horizon_size` of zero produces
    /// fixed-size chunks of `min_size` bytes.
    ///
    /// # Panics
    ///
    /// Panics if `min_size` is smaller than [`GEAR_HASH_WINDOW_SIZE_BYTES`].
    #[must_use]
    pub fn new(min_size: usize, horizon_size: usize) -> Self {
        assert!(
            min_size >= GEAR_HASH_WINDOW_SIZE_BYTES,
            "Expected min_size {min_size} >= {GEAR_HASH_WINDOW_SIZE_BYTES}"
        );
        Self {
            min_size,
            peek_size: 2 * min_size + horizon_size,
            complete_chunks: Vec::new(),
            incomplete_chunks: Vec::new(),
            current_hash: 0,
            best_hash: 0,
        }
    }

    /// Number of bytes that must be buffered to produce the next chunk,
    /// unless the end of the input has been reached.
    #[must_use]
    pub const fn peek_size(&self) -> usize {
        self.peek_size
    }

    /// Returns the length of the next chunk at the front of `buf`, or `None`
    /// if more data is needed (or the input is exhausted, when `eof`).
    ///
    /// Unless `eof` is set, `buf` must hold at least [`Self::peek_size`]
    /// bytes for a chunk to be produced. After a chunk is returned the
    /// caller must discard exactly that many bytes from the front of the
    /// buffer before the next call, keeping the remainder.
    pub fn next_chunk_len(&mut self, buf: &[u8], eof: bool) -> Option<usize> {
        if let Some(first_chunk) = self.complete_chunks.pop() {
            return Some(first_chunk);
        }
        if buf.len() < self.peek_size && !eof {
            return None;
        }
        let min_size = self.min_size;
        let d = &buf[..buf.len().min(self.peek_size)];
        if d.len() < 2 * min_size {
            // The remainder of the input is too small to be split.
            return (!d.is_empty()).then_some(d.len());
        }
        // Any cutting point must leave at least min_size bytes.
        let d = &d[..d.len() - min_size];

        // Resume from the cutting points and hash state left by the
        // previous call, provided they apply to the start of this chunk.
        let mut old_chunks = core::mem::take(&mut self.incomplete_chunks);
        let (mut current_chunk, mut current_hash, mut best_hash) = if old_chunks.len() >= 2 {
            let current_chunk = old_chunks.pop().unwrap_or_default();
            (current_chunk, self.current_hash, self.best_hash)
        } else {
            old_chunks.clear();
            old_chunks.push(0);
            let hash = gear_hash(&d[min_size - GEAR_HASH_WINDOW_SIZE_BYTES..min_size]);
            (0, hash, hash)
        };

        let mut complete_chunks = core::mem::take(&mut self.complete_chunks);
        let mut uncompleted_start = min_size + current_chunk;
        loop {
            // Hash until the next cutting point would leave a gap of
            // min_size bytes after the last one, at which point all
            // cutting points so far can be turned into complete chunks.
            let mut hash_len = d.len() - uncompleted_start;
            let mut original_old_chunks_count = None;
            let bytes_before_min_chunk_size =
                old_chunks[old_chunks.len() - 1] + min_size - 1 - current_chunk;
            if hash_len > bytes_before_min_chunk_size {
                hash_len = bytes_before_min_chunk_size;
                original_old_chunks_count = Some(old_chunks.len());
            } else if hash_len == 0 {
                break;
            }

            let hash_region = &d[uncompleted_start..uncompleted_start + hash_len];
            for (i, &byte) in hash_region.iter().enumerate() {
                current_hash = gear_step(current_hash, byte);
                if best_hash < current_hash {
                    best_hash = current_hash;
                    old_chunks.push(current_chunk + i + 1);
                }
            }

            if original_old_chunks_count == Some(old_chunks.len()) {
                // No new cutting point within min_size bytes of the last
                // one, so the cutting points can be finalized. Walk them
                // from right to left, picking every one that is at least
                // min_size bytes before the previously picked one.
                // Adjacent cutting points are fewer than min_size bytes
                // apart, so the neighbour of a picked one is skipped.
                let previous_complete_chunks_count = complete_chunks.len();
                let mut next_chunk = old_chunks[old_chunks.len() - 1];
                let mut skip = true;
                for &chunk in old_chunks.iter().rev().skip(1) {
                    if next_chunk < min_size {
                        break;
                    }
                    if skip {
                        skip = false;
                    } else if next_chunk - chunk >= min_size {
                        complete_chunks.push(next_chunk - chunk);
                        next_chunk = chunk;
                        skip = true;
                    }
                }
                complete_chunks.push(min_size + next_chunk);
                complete_chunks[previous_complete_chunks_count..].reverse();

                old_chunks.truncate(1);
                current_chunk = 0;
                current_hash = gear_step(current_hash, d[uncompleted_start + hash_len]);
                best_hash = current_hash;
                uncompleted_start += hash_len + 1;
            } else {
                current_chunk += hash_len;
                uncompleted_start += hash_len;
            }
        }

        let mut incomplete_chunks = old_chunks;
        incomplete_chunks.push(current_chunk);
        let first_chunk = if complete_chunks.is_empty() {
            // Out of data before any chunk could be completed. Pick the
            // first chunk out of the cutting points found so far.
            let mut first_chunk_index = incomplete_chunks.len() - 2;
            let mut max_chunk = incomplete_chunks[first_chunk_index].checked_sub(min_size);
            let mut skip = true;
            for (index, &chunk) in incomplete_chunks[..first_chunk_index]
                .iter()
                .enumerate()
                .rev()
            {
                let Some(max) = max_chunk else {
                    break;
                };
                if skip {
                    skip = false;
                } else if chunk <= max {
                    first_chunk_index = index;
                    max_chunk = chunk.checked_sub(min_size);
                    skip = true;
                }
            }
            let first_chunk = min_size + incomplete_chunks[first_chunk_index];
            self.rebase_after_first_chunk(
                &mut incomplete_chunks,
                first_chunk_index,
                first_chunk,
                d,
            );
            first_chunk
        } else {
            complete_chunks.reverse();
            complete_chunks.pop().unwrap_or_default()
        };

        self.complete_chunks = complete_chunks;
        self.incomplete_chunks = incomplete_chunks;
        self.current_hash = current_hash;
        self.best_hash = best_hash;
        Some(first_chunk)
    }

    /// Rewrites the cutting points so they are relative to the chunk after
    /// `first_chunk`. Cutting points of the second chunk that lie within
    /// `min_size` bytes of its start were found with a window reaching into
    /// the first chunk and are recomputed.
    fn rebase_after_first_chunk(
        &self,
        incomplete_chunks: &mut Vec<usize>,
        first_chunk_index: usize,
        first_chunk: usize,
        d: &[u8],
    ) {
        let min_size = self.min_size;
        let mut reusable_chunk_index = first_chunk_index + 1;
        loop {
            let chunk = incomplete_chunks[reusable_chunk_index];
            if chunk >= first_chunk {
                for chunk in &mut incomplete_chunks[reusable_chunk_index..] {
                    *chunk -= first_chunk;
                }
                let offset_in_second_chunk = chunk - first_chunk;
                if offset_in_second_chunk == 0 {
                    incomplete_chunks.drain(..reusable_chunk_index);
                    return;
                }

                let region = &d[first_chunk..first_chunk + min_size + offset_in_second_chunk - 1];
                let mut hash = gear_hash(&region[min_size - GEAR_HASH_WINDOW_SIZE_BYTES..min_size]);
                incomplete_chunks[0] = 0;
                let mut best_hash = hash;
                let mut recomputed_chunk_index = 1;
                let original_chunks_count = incomplete_chunks.len();
                for (i, &byte) in region[min_size..].iter().enumerate() {
                    hash = gear_step(hash, byte);
                    if best_hash < hash {
                        best_hash = hash;
                        let recomputed_chunk = i + 1;
                        if recomputed_chunk_index < reusable_chunk_index {
                            incomplete_chunks[recomputed_chunk_index] = recomputed_chunk;
                            recomputed_chunk_index += 1;
                        } else {
                            incomplete_chunks.push(recomputed_chunk);
                        }
                    }
                }

                if recomputed_chunk_index < reusable_chunk_index {
                    incomplete_chunks.drain(recomputed_chunk_index..reusable_chunk_index);
                } else if incomplete_chunks.len() > original_chunks_count {
                    // More cutting points were recomputed than fitted in
                    // front of the reusable ones, so the overflow was
                    // appended. Rotate it into place.
                    incomplete_chunks[reusable_chunk_index..original_chunks_count].reverse();
                    incomplete_chunks[original_chunks_count..].reverse();
                    incomplete_chunks[reusable_chunk_index..].reverse();
                }
                return;
            }
            reusable_chunk_index += 1;
            if reusable_chunk_index == incomplete_chunks.len() {
                // None of the cutting points can be reused.
                incomplete_chunks.truncate(1);
                return;
            }
        }
    }
}

impl Decoder for RepMaxCdc {
    type Item = Bytes;
    type Error = std::io::Error;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self
            .next_chunk_len(buf, false)
            .map(|len| buf.split_to(len).freeze()))
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self
            .next_chunk_len(buf, true)
            .map(|len| buf.split_to(len).freeze()))
    }
}
