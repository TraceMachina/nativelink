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

//! `cdc-bench` compares the `FastCDC` 2020 and `RepMaxCDC` chunking
//! functions on the same corpus. For each target chunk size it reports the chunk size
//! distribution, the share of the corpus that a content addressed store
//! keeps after deduplication, and the chunking throughput.
//!
//! ```text
//! cargo run --release -p nativelink-util --bin cdc-bench -- [OPTIONS] [PATH...]
//! ```
//!
//! Without paths the corpus is synthetic: a random base blob followed by
//! versions that each apply small random edits to the previous version.
//! With paths, every file is one blob of the corpus, and directories are
//! walked recursively.

use core::fmt::Write as _;
use core::time::Duration;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use nativelink_util::fastcdc::FastCDC;
use nativelink_util::rep_max_cdc::RepMaxCdc;
use tokio_util::codec::Decoder;

const USAGE: &str = "\
Usage: cdc-bench [OPTIONS] [PATH...]

Compares FastCDC 2020 and RepMaxCDC on the files under PATH, or on a
synthetic corpus when no paths are given.

Options:
  --target-avg SIZES      Average chunk sizes to compare [default: 64K,256K,512K]
  --horizon-factor LIST   RepMaxCDC horizon as multiples of its minimum size [default: 8]
  --repeat N              Timed runs per configuration, best is reported [default: 3]
  --size SIZE             Synthetic base blob size [default: 64M]
  --versions N            Synthetic edited versions after the base [default: 8]
  --edits N               Random edits applied per synthetic version [default: 16]
  --seed N                Synthetic corpus seed [default: 1]
  -h, --help              Print this help

FastCDC uses min = avg/4 and max = avg*4, as the CAS server does. RepMaxCDC
chunks fall in [min, 2*min) and uses min = avg*3/4, which matches the average
at the default horizon factor of 8. With a horizon factor of 1, chunks average
about 1.5*min instead, so compare rows by their chunk count.
SIZES accept K, M and G suffixes (powers of 1024).";

/// With a horizon of 8 times the minimum size, `RepMaxCDC` chunks average
/// about 4/3 of the minimum, so this ratio lines its average up with
/// `FastCDC`'s for the same target.
const REP_MAX_MIN_NUMERATOR: usize = 3;
const REP_MAX_MIN_DENOMINATOR: usize = 4;

struct Options {
    paths: Vec<PathBuf>,
    target_avgs: Vec<usize>,
    horizon_factors: Vec<usize>,
    repeat: u32,
    synthetic: SyntheticOptions,
}

struct SyntheticOptions {
    size: usize,
    versions: usize,
    edits: usize,
    seed: u64,
}

fn parse_size(value: &str) -> Result<usize, String> {
    let (digits, multiplier) = match value.as_bytes().last() {
        Some(b'K' | b'k') => (&value[..value.len() - 1], 1 << 10),
        Some(b'M' | b'm') => (&value[..value.len() - 1], 1 << 20),
        Some(b'G' | b'g') => (&value[..value.len() - 1], 1 << 30),
        _ => (value, 1),
    };
    digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or_else(|| format!("invalid size '{value}'"))
}

fn parse_list<T>(value: &str, parse: impl Fn(&str) -> Result<T, String>) -> Result<Vec<T>, String> {
    value.split(',').map(|item| parse(item.trim())).collect()
}

fn parse_number<T: core::str::FromStr>(value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid number '{value}'"))
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        paths: Vec::new(),
        target_avgs: vec![64 << 10, 256 << 10, 512 << 10],
        horizon_factors: vec![8],
        repeat: 3,
        synthetic: SyntheticOptions {
            size: 64 << 20,
            versions: 8,
            edits: 16,
            seed: 1,
        },
    };
    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(None);
        }
        if !arg.starts_with("--") {
            options.paths.push(PathBuf::from(arg));
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for '{arg}'"))?;
        match arg.as_str() {
            "--target-avg" => options.target_avgs = parse_list(&value, parse_size)?,
            "--horizon-factor" => options.horizon_factors = parse_list(&value, parse_number)?,
            "--repeat" => options.repeat = parse_number(&value)?,
            "--size" => options.synthetic.size = parse_size(&value)?,
            "--versions" => options.synthetic.versions = parse_number(&value)?,
            "--edits" => options.synthetic.edits = parse_number(&value)?,
            "--seed" => options.synthetic.seed = parse_number(&value)?,
            _ => return Err(format!("unknown option '{arg}'")),
        }
    }
    for &avg in &options.target_avgs {
        // FastCDC needs min < avg, and RepMaxCDC needs a minimum of at least
        // one Gear hash window.
        if avg < 128 || avg.ilog2() >= 31 {
            return Err(format!("--target-avg {avg} must be between 128 and 1G"));
        }
    }
    if options.repeat == 0 {
        return Err("--repeat must be at least 1".to_string());
    }
    if options.paths.is_empty() && options.synthetic.size == 0 {
        return Err("--size must be at least 1".to_string());
    }
    Ok(Some(options))
}

/// `SplitMix64`, so the synthetic corpus is reproducible from its seed.
struct Rng(u64);

impl Rng {
    const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the result is below n, which is a usize"
    )]
    const fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

/// Inserts, deletes or overwrites 1 to 64 bytes at a random offset.
fn apply_random_edit(rng: &mut Rng, data: &mut Vec<u8>) {
    let len = 1 + rng.below(64);
    let at = rng.below(data.len());
    let end = (at + len).min(data.len());
    match rng.below(3) {
        0 => {
            let mut inserted = vec![0; len];
            rng.fill(&mut inserted);
            data.splice(at..at, inserted);
        }
        1 if end - at < data.len() => {
            data.drain(at..end);
        }
        _ => rng.fill(&mut data[at..end]),
    }
}

fn synthetic_corpus(options: &SyntheticOptions) -> Vec<Vec<u8>> {
    let mut rng = Rng(options.seed);
    let mut base = vec![0; options.size];
    rng.fill(&mut base);
    let mut corpus = vec![base];
    for _ in 0..options.versions {
        let mut next = corpus.last().cloned().unwrap_or_default();
        for _ in 0..options.edits {
            apply_random_edit(&mut rng, &mut next);
        }
        corpus.push(next);
    }
    corpus
}

fn read_corpus(paths: &[PathBuf]) -> Result<Vec<Vec<u8>>, String> {
    let mut files = Vec::new();
    let mut pending: Vec<PathBuf> = paths.to_vec();
    while let Some(path) = pending.pop() {
        let metadata = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if metadata.is_dir() {
            let entries =
                std::fs::read_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            for entry in entries {
                pending.push(
                    entry
                        .map_err(|e| format!("{}: {e}", path.display()))?
                        .path(),
                );
            }
        } else if metadata.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files
        .iter()
        .map(|path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display())))
        .filter(|blob| blob.as_ref().map_or(true, |blob| !blob.is_empty()))
        .collect()
}

#[derive(Clone, Copy)]
enum Chunker {
    FastCdc2020 {
        avg_size: usize,
    },
    RepMaxCdc {
        min_size: usize,
        horizon_size: usize,
    },
}

impl Chunker {
    fn label(self) -> (&'static str, String) {
        match self {
            Self::FastCdc2020 { avg_size } => (
                "fast_cdc_2020",
                format!(
                    "avg={} ({}..{})",
                    format_size(avg_size),
                    format_size(avg_size / 4),
                    format_size(avg_size * 4)
                ),
            ),
            Self::RepMaxCdc {
                min_size,
                horizon_size,
            } => (
                "rep_max_cdc",
                format!(
                    "min={} horizon={}",
                    format_size(min_size),
                    format_size(horizon_size)
                ),
            ),
        }
    }

    /// Returns the length of every chunk of `blob`, and the time spent
    /// chunking it.
    fn chunk(self, blob: &[u8]) -> (Vec<usize>, Duration) {
        match self {
            Self::FastCdc2020 { avg_size } => {
                chunk_with(FastCDC::new(avg_size / 4, avg_size, avg_size * 4), blob)
            }
            Self::RepMaxCdc {
                min_size,
                horizon_size,
            } => chunk_with(RepMaxCdc::new(min_size, horizon_size), blob),
        }
    }
}

fn chunk_with<D>(mut decoder: D, blob: &[u8]) -> (Vec<usize>, Duration)
where
    D: Decoder<Item = Bytes, Error = std::io::Error>,
{
    let mut buf = BytesMut::from(blob);
    let mut lengths = Vec::new();
    let start = Instant::now();
    while let Some(chunk) = decoder.decode(&mut buf).expect("in-memory decoding") {
        lengths.push(chunk.len());
    }
    while let Some(chunk) = decoder.decode_eof(&mut buf).expect("in-memory decoding") {
        lengths.push(chunk.len());
    }
    (lengths, start.elapsed())
}

struct Report {
    chunks: usize,
    /// Sorted sizes of every chunk except each blob's last one, which is
    /// whatever remains at the end of the blob.
    sizes: Vec<usize>,
    stored_bytes: usize,
    best_duration: Duration,
}

fn run(chunker: Chunker, corpus: &[Vec<u8>], repeat: u32) -> Report {
    let mut best_duration = Duration::MAX;
    let mut lengths_per_blob = Vec::new();
    for _ in 0..repeat {
        let mut total = Duration::ZERO;
        lengths_per_blob.clear();
        for blob in corpus {
            let (lengths, duration) = chunker.chunk(blob);
            total += duration;
            lengths_per_blob.push(lengths);
        }
        best_duration = best_duration.min(total);
    }

    let mut seen = HashSet::new();
    let mut stored_bytes = 0;
    let mut chunks = 0;
    let mut sizes = Vec::new();
    for (blob, lengths) in corpus.iter().zip(&lengths_per_blob) {
        let mut offset = 0;
        for &len in lengths {
            if seen.insert(*blake3::hash(&blob[offset..offset + len]).as_bytes()) {
                stored_bytes += len;
            }
            offset += len;
        }
        chunks += lengths.len();
        sizes.extend_from_slice(&lengths[..lengths.len().saturating_sub(1)]);
    }
    sizes.sort_unstable();
    Report {
        chunks,
        sizes,
        stored_bytes,
        best_duration,
    }
}

fn format_size(bytes: usize) -> String {
    const UNITS: [(usize, &str); 3] = [(1 << 30, "G"), (1 << 20, "M"), (1 << 10, "K")];
    for (unit, suffix) in UNITS {
        if bytes >= unit {
            return if bytes.is_multiple_of(unit) {
                format!("{}{suffix}", bytes / unit)
            } else {
                format!("{:.1}{suffix}", ratio(bytes, unit))
            };
        }
    }
    format!("{bytes}")
}

#[expect(clippy::cast_precision_loss, reason = "the values are only displayed")]
fn ratio(numerator: usize, denominator: usize) -> f64 {
    numerator as f64 / denominator as f64
}

const fn percentile(sorted: &[usize], percent: usize) -> usize {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(sorted.len() - 1) * percent / 100]
}

fn print_report(options: &Options, corpus: &[Vec<u8>]) -> std::io::Result<()> {
    let total_bytes: usize = corpus.iter().map(Vec::len).sum();
    let mut out = std::io::stdout().lock();
    let mut description = format!(
        "corpus: {} blobs, {}",
        corpus.len(),
        format_size(total_bytes)
    );
    if options.paths.is_empty() {
        let synthetic = &options.synthetic;
        // Writing to a String cannot fail.
        let _ = write!(
            description,
            " (synthetic: {} base, {} versions x {} edits, seed {})",
            format_size(synthetic.size),
            synthetic.versions,
            synthetic.edits,
            synthetic.seed
        );
    }
    writeln!(out, "{description}")?;
    writeln!(
        out,
        "sizes exclude each blob's last chunk; stored is the share of the corpus kept after deduplication\n"
    )?;
    writeln!(
        out,
        "{:<14} {:<26} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "algorithm", "params", "chunks", "mean", "p1", "p50", "p99", "max", "stored", "MiB/s"
    )?;

    for &avg in &options.target_avgs {
        let min_size = avg * REP_MAX_MIN_NUMERATOR / REP_MAX_MIN_DENOMINATOR;
        let chunkers = core::iter::once(Chunker::FastCdc2020 { avg_size: avg }).chain(
            options
                .horizon_factors
                .iter()
                .map(move |&factor| Chunker::RepMaxCdc {
                    min_size,
                    horizon_size: min_size * factor,
                }),
        );
        for chunker in chunkers {
            let report = run(chunker, corpus, options.repeat);
            let (name, params) = chunker.label();
            let mean = if report.sizes.is_empty() {
                0
            } else {
                report.sizes.iter().sum::<usize>() / report.sizes.len()
            };
            writeln!(
                out,
                "{name:<14} {params:<26} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7.1}% {:>8.0}",
                report.chunks,
                format_size(mean),
                format_size(percentile(&report.sizes, 1)),
                format_size(percentile(&report.sizes, 50)),
                format_size(percentile(&report.sizes, 99)),
                format_size(report.sizes.last().copied().unwrap_or(0)),
                100.0 * ratio(report.stored_bytes, total_bytes),
                ratio(total_bytes, 1 << 20) / report.best_duration.as_secs_f64(),
            )?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => {
            eprintln!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("cdc-bench: {message}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let corpus = if options.paths.is_empty() {
        synthetic_corpus(&options.synthetic)
    } else {
        match read_corpus(&options.paths) {
            Ok(corpus) if !corpus.is_empty() => corpus,
            Ok(_) => {
                eprintln!("cdc-bench: no non-empty files found");
                return ExitCode::FAILURE;
            }
            Err(message) => {
                eprintln!("cdc-bench: {message}");
                return ExitCode::FAILURE;
            }
        }
    };
    if let Err(error) = print_report(&options, &corpus) {
        eprintln!("cdc-bench: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
