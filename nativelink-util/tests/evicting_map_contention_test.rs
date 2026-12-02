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

//! Ignored by default; run with
//! `cargo test --release -p nativelink-util --test evicting_map_contention_test -- --ignored --nocapture`.
//! The gate for sharding the map: 64 tasks on 64 threads run a CAS's mix of
//! presence batches, reads that fill on a miss and uploads against the map
//! with one shard and with 64. Two key spaces: a million keys from 4 KiB to
//! 64 MiB in 500 GiB, and 2,000 blobs of 16 to 64 MiB in 16 GiB, which leaves
//! about six entries in each of 64 shards.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use nativelink_config::stores::EvictionPolicy;
use nativelink_util::common::DigestInfo;
use nativelink_util::evicting_map::{EvictingMap, LenEntry};

const TASKS: usize = 64;
const OPS_PER_TASK: usize = 4_000;

/// A key space, its sizes, its presence batches and the budget it runs in.
struct Mix {
    name: &'static str,
    keys: u64,
    hot_keys: u64,
    batch: usize,
    budget: u64,
    size: fn(u64) -> u64,
}

const CAS: Mix = Mix {
    name: "CAS",
    keys: 1_000_000,
    hot_keys: 200_000,
    batch: 10_000,
    budget: 500 << 30,
    size: cas_size,
};

const LARGE: Mix = Mix {
    name: "large",
    keys: 2_000,
    hot_keys: 400,
    batch: 100,
    budget: 16 << 30,
    size: large_size,
};

#[derive(Clone, Debug)]
struct Blob(u64);

impl LenEntry for Blob {
    fn len(&self) -> u64 {
        self.0
    }

    fn is_empty(&self) -> bool {
        self.0 == 0
    }
}

type Map = EvictingMap<DigestInfo, DigestInfo, Blob, SystemTime>;

const fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn key(n: u64, size: u64) -> DigestInfo {
    let mut hash = [0u8; 32];
    for (i, chunk) in hash.chunks_mut(8).enumerate() {
        chunk.copy_from_slice(&mix(n ^ (i as u64) << 56).to_le_bytes());
    }
    DigestInfo::new(hash, size)
}

/// 70 percent 4 to 64 KiB, 25 percent up to 1 MiB, 5 percent up to 64 MiB.
const fn cas_size(n: u64) -> u64 {
    let x = mix(n.wrapping_mul(31));
    match x % 100 {
        0..70 => 4096 + (x >> 8) % (60 << 10),
        70..95 => (64 << 10) + (x >> 8) % (960 << 10),
        _ => (1 << 20) + (x >> 8) % (63 << 20),
    }
}

/// 16 to 64 MiB.
const fn large_size(n: u64) -> u64 {
    (16 << 20) + (mix(n.wrapping_mul(31)) >> 8) % (48 << 20)
}

struct Pick(u64);

impl Pick {
    /// Four in five picks from the hot fifth of the keys.
    const fn next(&mut self, shape: &Mix) -> u64 {
        self.0 = mix(self.0);
        if self.0.is_multiple_of(5) {
            (self.0 >> 8) % shape.keys
        } else {
            (self.0 >> 8) % shape.hot_keys
        }
    }
}

struct Cache {
    map: Map,
    size: fn(u64) -> u64,
}

impl Cache {
    fn new(shape: &Mix, shards: usize) -> Self {
        Self {
            map: Map::with_shards(
                &EvictionPolicy {
                    max_bytes: usize::try_from(shape.budget).unwrap(),
                    evict_bytes: usize::try_from(shape.budget / 10).unwrap(),
                    ..Default::default()
                },
                SystemTime::now(),
                shards,
            ),
            size: shape.size,
        }
    }

    fn key(&self, n: u64) -> DigestInfo {
        key(n, (self.size)(n))
    }

    async fn insert(&self, n: u64) {
        self.map.insert(self.key(n), Blob((self.size)(n))).await;
    }

    async fn get(&self, n: u64) -> bool {
        self.map.get(&self.key(n)).await.is_some()
    }

    async fn has_many(&self, keys: &[DigestInfo]) -> usize {
        let mut results = vec![None; keys.len()];
        self.map
            .sizes_for_keys(keys.iter(), &mut results, false)
            .await;
        results.iter().filter(|size| size.is_some()).count()
    }
}

struct Run {
    ops_per_second: f64,
    p99_us: f64,
    batch_p99_us: f64,
    hit_rate: f64,
}

async fn run(shape: &'static Mix, shards: usize) -> Run {
    let cache = Arc::new(Cache::new(shape, shards));
    let mut filled = 0;
    let mut n = 0;
    while filled < shape.budget * 9 / 10 {
        cache.insert(n).await;
        filled += (shape.size)(n);
        n += 1;
    }
    let start = Instant::now();
    let tasks: Vec<_> = (0..TASKS)
        .map(|task| {
            let cache = cache.clone();
            nativelink_util::background_spawn!("contention_task", async move {
                let mut pick = Pick(task as u64 + 1);
                let (mut lookups, mut hits) = (0usize, 0usize);
                let (mut latencies, mut batch_latencies) = (Vec::new(), Vec::new());
                for op in 0..OPS_PER_TASK {
                    let began = Instant::now();
                    if op % 100 == 0 {
                        let keys: Vec<_> = (0..shape.batch)
                            .map(|_| cache.key(pick.next(shape)))
                            .collect();
                        hits += cache.has_many(&keys).await;
                        lookups += shape.batch;
                        batch_latencies.push(began.elapsed().as_nanos());
                    } else if op % 5 == 0 {
                        cache.insert(pick.next(shape)).await;
                    } else {
                        let n = pick.next(shape);
                        lookups += 1;
                        if cache.get(n).await {
                            hits += 1;
                        } else {
                            cache.insert(n).await;
                        }
                    }
                    latencies.push(began.elapsed().as_nanos());
                }
                (lookups, hits, latencies, batch_latencies)
            })
        })
        .collect();
    let (mut lookups, mut hits) = (0, 0);
    let (mut latencies, mut batch_latencies) = (Vec::new(), Vec::new());
    for task in tasks {
        let (task_lookups, task_hits, task_latencies, task_batches) = task.await.unwrap();
        lookups += task_lookups;
        hits += task_hits;
        latencies.extend(task_latencies);
        batch_latencies.extend(task_batches);
    }
    let elapsed = start.elapsed();
    let p99 = |values: &mut Vec<u128>| {
        values.sort_unstable();
        values[values.len() * 99 / 100] as f64 / 1000.0
    };
    Run {
        ops_per_second: latencies.len() as f64 / elapsed.as_secs_f64(),
        p99_us: p99(&mut latencies),
        batch_p99_us: p99(&mut batch_latencies),
        hit_rate: hits as f64 / lookups as f64,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 64)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test harness's log capture would slow every eviction it measures"
)]
#[ignore = "a measurement, not a check"]
async fn evicting_map_contention() {
    for shape in [&CAS, &LARGE] {
        for shards in [1, 64, 1, 64] {
            let run = run(shape, shards).await;
            eprintln!(
                "{:<5} shards {shards:>2}: {:>9.0} ops/s, p99 {:>9.1} us, batch p99 {:>9.1} us, hit rate {:.4}",
                shape.name, run.ops_per_second, run.p99_us, run.batch_p99_us, run.hit_rate
            );
        }
    }
}
