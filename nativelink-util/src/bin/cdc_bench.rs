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
//! walked recursively. Use `--baseline` to measure the new bytes in a rebuild
//! after deduplicating against an earlier build.

use core::fmt::Write as _;
use core::time::Duration;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use fastcdc::v2020::{FastCDC, Normalization};
use nativelink_util::rep_max_cdc::RepMaxCdc;

const USAGE: &str = "\
Usage: cdc-bench [OPTIONS] [PATH...]

Compares FastCDC 2020 and RepMaxCDC on the files under PATH, or on a
synthetic corpus when no paths are given.

Options:
  --target-avg SIZES      FastCDC target chunk sizes [default: 64K,256K,512K]
  --rep-min SIZES         RepMaxCDC minimum sizes, one per FastCDC target
  --horizon-factor LIST   RepMaxCDC horizon as multiples of its minimum size [default: 8]
  --baseline PATH         Prior build's file or directory; repeat for more paths
  --repeat N              Timed runs per configuration, best is reported [default: 3]
  --size SIZE             Synthetic base blob size [default: 64M]
  --versions N            Synthetic edited versions after the base [default: 8]
  --edits N               Random edits applied per synthetic version [default: 16]
  --seed N                Synthetic corpus seed [default: 1]
  -h, --help              Print this help

With --baseline, positional paths are the rebuilt outputs and the report
includes bytes not already present in the baseline. Nested symlinks are skipped.
FastCDC uses min = avg/4 and max = avg*4, as the CAS server does. RepMaxCDC
defaults to min = avg*3/4 (at least 1 KiB) and looks ahead eight times that
minimum. Use --rep-min to compare at similar measured chunk counts.
K, M and G are powers of 1024. Timing covers in-memory chunk boundary
computation, not network, hashing or CAS I/O.";

// Keep benchmark parameters deployable on NativeLink with Bazel clients.
const MIN_CHUNK_SETTING: usize = 1024;
const MAX_CHUNK_SETTING: usize = 1024 * 1024;
const MAX_HORIZON: usize = 8 * MAX_CHUNK_SETTING;

struct Options {
    paths: Vec<PathBuf>,
    baseline_paths: Vec<PathBuf>,
    target_avgs: Vec<usize>,
    rep_min_sizes: Vec<usize>,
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
        baseline_paths: Vec::new(),
        target_avgs: vec![64 << 10, 256 << 10, 512 << 10],
        rep_min_sizes: Vec::new(),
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
        if arg == "--" {
            options.paths.extend(args.map(PathBuf::from));
            break;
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
            "--rep-min" => options.rep_min_sizes = parse_list(&value, parse_size)?,
            "--horizon-factor" => options.horizon_factors = parse_list(&value, parse_number)?,
            "--baseline" => options.baseline_paths.push(PathBuf::from(value)),
            "--repeat" => options.repeat = parse_number(&value)?,
            "--size" => options.synthetic.size = parse_size(&value)?,
            "--versions" => options.synthetic.versions = parse_number(&value)?,
            "--edits" => options.synthetic.edits = parse_number(&value)?,
            "--seed" => options.synthetic.seed = parse_number(&value)?,
            _ => return Err(format!("unknown option '{arg}'")),
        }
    }
    for &avg in &options.target_avgs {
        if !(MIN_CHUNK_SETTING..=MAX_CHUNK_SETTING).contains(&avg) {
            return Err(format!("--target-avg {avg} must be between 1K and 1M"));
        }
    }
    if options.rep_min_sizes.is_empty() {
        options.rep_min_sizes = options
            .target_avgs
            .iter()
            .map(|&avg| (avg * 3 / 4).max(MIN_CHUNK_SETTING))
            .collect();
    } else if options.rep_min_sizes.len() != options.target_avgs.len() {
        return Err("--rep-min requires one size per --target-avg".to_string());
    }
    for &min in &options.rep_min_sizes {
        if !(MIN_CHUNK_SETTING..=MAX_CHUNK_SETTING).contains(&min) {
            return Err(format!("--rep-min {min} must be between 1K and 1M"));
        }
        for &factor in &options.horizon_factors {
            if factor > MAX_HORIZON / min {
                return Err(format!(
                    "--horizon-factor {factor} with RepMaxCDC minimum {min} exceeds an 8M horizon"
                ));
            }
        }
    }
    if options.repeat == 0 {
        return Err("--repeat must be at least 1".to_string());
    }
    if !options.baseline_paths.is_empty() && options.paths.is_empty() {
        return Err("--baseline requires at least one rebuilt output path".to_string());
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
                let entry = entry.map_err(|e| format!("{}: {e}", path.display()))?;
                let kind = entry
                    .file_type()
                    .map_err(|e| format!("{}: {e}", entry.path().display()))?;
                if kind.is_file() || kind.is_dir() {
                    pending.push(entry.path());
                }
            }
        } else if metadata.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    let blobs: Vec<_> = files
        .iter()
        .map(|path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display())))
        .filter(|blob| blob.as_ref().map_or(true, |blob| !blob.is_empty()))
        .collect::<Result<_, _>>()?;
    if blobs.is_empty() {
        return Err("no non-empty files found".to_string());
    }
    Ok(blobs)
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
        let mut lengths = Vec::new();
        let start = Instant::now();
        match self {
            Self::FastCdc2020 { avg_size } => {
                let avg = u32::try_from(avg_size).expect("validated FastCDC average");
                lengths.extend(
                    FastCDC::with_level(blob, avg / 4, avg, avg * 4, Normalization::Level2)
                        .map(|chunk| chunk.length),
                );
            }
            Self::RepMaxCdc {
                min_size,
                horizon_size,
            } => {
                let mut chunker = RepMaxCdc::new(min_size, horizon_size);
                let mut remaining = blob;
                while let Some(len) = chunker.next_chunk_len(remaining, true) {
                    lengths.push(len);
                    remaining = &remaining[len..];
                }
            }
        }
        (lengths, start.elapsed())
    }
}

struct Report {
    chunks: usize,
    /// Sorted sizes of every chunk except each blob's last one, which is
    /// whatever remains at the end of the blob.
    sizes: Vec<usize>,
    stored_bytes: usize,
    new_bytes: usize,
    best_duration: Duration,
}

fn run(chunker: Chunker, corpus: &[Vec<u8>], baseline_count: usize, repeat: u32) -> Report {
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
    let mut new_bytes = 0;
    let mut chunks = 0;
    let mut sizes = Vec::new();
    for (index, (blob, lengths)) in corpus.iter().zip(&lengths_per_blob).enumerate() {
        let mut offset = 0;
        for &len in lengths {
            if seen.insert(*blake3::hash(&blob[offset..offset + len]).as_bytes()) {
                stored_bytes += len;
                if index >= baseline_count {
                    new_bytes += len;
                }
            }
            offset += len;
        }
        assert_eq!(offset, blob.len(), "chunks must cover the entire blob");
        chunks += lengths.len();
        sizes.extend_from_slice(&lengths[..lengths.len().saturating_sub(1)]);
    }
    sizes.sort_unstable();
    Report {
        chunks,
        sizes,
        stored_bytes,
        new_bytes,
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

fn print_report(
    options: &Options,
    corpus: &[Vec<u8>],
    baseline_count: usize,
) -> std::io::Result<()> {
    let total_bytes: usize = corpus.iter().map(Vec::len).sum();
    let (baseline, rebuilt) = corpus.split_at(baseline_count);
    let rebuilt_bytes: usize = rebuilt.iter().map(Vec::len).sum();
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
    if !baseline.is_empty() {
        let mut seen: HashSet<_> = baseline.iter().map(|blob| blake3::hash(blob)).collect();
        let whole_blob_new_bytes: usize = rebuilt
            .iter()
            .filter(|blob| seen.insert(blake3::hash(blob)))
            .map(Vec::len)
            .sum();
        writeln!(
            out,
            "rebuilt: {} blobs, {rebuilt_bytes} bytes; whole-blob CAS would store {whole_blob_new_bytes} new bytes ({:.1}%)",
            rebuilt.len(),
            100.0 * ratio(whole_blob_new_bytes, rebuilt_bytes)
        )?;
    }
    write!(
        out,
        "{:<14} {:<26} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "algorithm", "params", "chunks", "mean", "p1", "p50", "p99", "max", "stored", "MiB/s"
    )?;
    if !baseline.is_empty() {
        write!(out, " {:>15} {:>9}", "new bytes", "rebuilt %")?;
    }
    writeln!(out)?;

    for (&avg, &min_size) in options.target_avgs.iter().zip(&options.rep_min_sizes) {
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
            let report = run(chunker, corpus, baseline_count, options.repeat);
            let (name, params) = chunker.label();
            let mean = if report.sizes.is_empty() {
                0
            } else {
                report.sizes.iter().sum::<usize>() / report.sizes.len()
            };
            write!(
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
            if !baseline.is_empty() {
                write!(
                    out,
                    " {:>15} {:>8.1}%",
                    report.new_bytes,
                    100.0 * ratio(report.new_bytes, rebuilt_bytes)
                )?;
            }
            writeln!(out)?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn load_corpus(options: &Options) -> Result<(Vec<Vec<u8>>, usize), String> {
    if options.paths.is_empty() {
        return Ok((synthetic_corpus(&options.synthetic), 0));
    }
    let mut corpus = if options.baseline_paths.is_empty() {
        Vec::new()
    } else {
        read_corpus(&options.baseline_paths).map_err(|error| format!("baseline: {error}"))?
    };
    let baseline_count = corpus.len();
    corpus.extend(read_corpus(&options.paths)?);
    Ok((corpus, baseline_count))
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
    let (corpus, baseline_count) = match load_corpus(&options) {
        Ok(corpus) => corpus,
        Err(message) => {
            eprintln!("cdc-bench: {message}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = print_report(&options, &corpus, baseline_count) {
        eprintln!("cdc-bench: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::{Chunker, parse_args, run};

    #[test]
    fn fastcdc_2020_matches_cas_fixture() {
        // The CAS's FastCDC 2020 stream cuts this fixture at 5063 bytes with
        // these parameters. The legacy NativeLink decoder cuts at 3406.
        let image = include_bytes!("../../tests/data/SekienAkashita.jpg");
        let (lengths, _) = Chunker::FastCdc2020 { avg_size: 4096 }.chunk(image);
        assert_eq!(lengths.first(), Some(&5063));
        assert_eq!(lengths.iter().sum::<usize>(), image.len());
    }

    #[test]
    fn incremental_bytes_exclude_baseline_and_duplicates() {
        let blobs = [vec![0; 2048], vec![0; 2048], vec![1; 2048], vec![1; 2048]];
        let chunker = Chunker::RepMaxCdc {
            min_size: 1024,
            horizon_size: 0,
        };
        let report = run(chunker, &blobs, 1, 1);
        assert_eq!(report.stored_bytes, 2048);
        assert_eq!(report.new_bytes, 1024);
    }

    #[test]
    fn rejects_invalid_and_overflowing_parameters() {
        let parse = |args: &[&str]| parse_args(args.iter().map(ToString::to_string));
        assert!(parse(&["--target-avg", "128"]).is_err());
        assert!(parse(&["--rep-min", "64K"]).is_err());
        assert!(
            parse(&[
                "--target-avg",
                "64K",
                "--rep-min",
                "1M",
                "--horizon-factor",
                "9"
            ])
            .is_err()
        );
        assert!(parse(&["--horizon-factor", &usize::MAX.to_string()]).is_err());
        assert!(parse(&["--baseline", "before"]).is_err());
        assert!(parse(&["--target-avg", "1K,1M", "--horizon-factor", "0,8"]).is_ok());
    }
}
