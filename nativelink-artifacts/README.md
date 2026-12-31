# `nativelink-artifacts`

Checksum-addressed storage, worker-local disk caching, and explicit retention
control for large artifacts (multi-gigabyte regression baselines, datasets,
and reference outputs) built on top of NativeLink's REAPI v2 CAS and Remote
Asset services — with zero impact on NativeLink's core build cache hot path.

## Why mixed-mode NativeLink CAS works for large regression baselines

A common regression-testing workflow generates a large artifact (for example,
~5 GiB) on every merge to `main`, records only its checksum in the repository,
and compares a freshly generated artifact against that baseline using a
proximity metric during remote test execution.

Regular remote build caches optimize for high-churn intermediate outputs using
an aggressive LRU eviction window (typically 7–14 days). Storing long-lived
test baselines in the exact same LRU pool risks silent eviction during busy
build periods.

NativeLink solves this cleanly in **mixed mode** on a single deployment using
REAPI `instance_name` isolation:

| REAPI `instance_name` | Purpose                          | Eviction / Retention Policy                                                       | Store Pipeline                                                                                                 |
| --------------------- | -------------------------------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `"main"`              | Ephemeral build cache (CAS + AC) | Automatic LRU (e.g. `max_seconds: "14d"`)                                         | `verify` → `fast_slow` / S3 prefix `cas/` (14-day lifecycle rule)                                              |
| `"artifacts"`         | Long-lived test baselines        | Explicit retention (`permanent`, `90d`, `180d`, `keep-last N`, explicit unpin/GC) | `verify` → `dedup` (`FastCDC`) → `compression` (`lz4`) → `fast_slow` / S3 prefix `artifacts/` (no auto-expiry) |

Because `"main"` and `"artifacts"` map to separate stores (or separate cloud
object-store prefixes/buckets), regular build traffic can **never** evict a
retained baseline artifact, and NativeLink's core server requires **no code
changes**.

See [`nativelink-config/examples/mixed_mode_artifacts_cas.json5`](../nativelink-config/examples/mixed_mode_artifacts_cas.json5)
for a complete, validated mixed-mode configuration with read/write listener
separation.

---

## Key Capabilities

- **Checksum-first addressing**:
  - Pass a full CAS digest (`sha256:<64-hex>/<size>` or `blake3:<64-hex>/<size>`)
    for direct `ByteStream.Read` streaming with zero extra RPCs.
  - Or pass a **pure checksum** (`sha256:<64-hex>` or `<64-hex>`): resolved via
    NativeLink's Remote Asset `Fetch` service (`urn:nativelink:artifact:<algo>:<hash>`),
    which returns the exact byte length and enforces explicit expiration.
- **Constant-memory streaming for multi-gigabyte blobs**:
  - Uploads (`FindMissingBlobs` + `ByteStream.Write`), downloads
    (`ByteStream.Read`), hashing, and HTTP migration all stream in fixed-size
    chunks (`O(256 KiB–1 MiB)` RAM regardless of whether the file is 5 MiB or
    50 GiB).
  - Optional `zstd` wire compression (`--zstd`) reduces network transfer time.
- **Worker-local disk cache (`DiskCache`)**:
  - Sharded layout (`blobs/<algo>/<h0..2>/<h2..4>/<hash>`), per-user mode-`0700`
    default directory (refusing symlinks, world-writable directories, or roots owned by
    another user), crash-safe staging into `tmp/` with on-the-fly checksum
    verification and `sync_all`, read-only permissions (`0444`), and atomic
    `rename`.
  - **Cross-process and in-process single-flight locking**: if 8 parallel test
    actions on the same worker request the same 5 GiB baseline at once, only
    one downloads it while the other 7 wait on the per-digest lock and reuse
    the warm file.
  - **Zero-copy materialization**: expose cached files via direct read-only
    `path` (protected by a shared OS `BlobLease` and CLI `--lease` TTL),
    `hardlink` (default when `--output` is specified, with automatic
    cross-device fallback), `symlink`, or `copy`.
  - **Pin- and lease-aware local LRU GC**: explicitly pinned entries and
    actively leased blobs are protected from local worker disk eviction, and
    orphaned `.part` files left by killed downloads are swept automatically.
- **Explicit retention & eviction control**:
  - Attach `permanent`, TTL (`90d`, `180d`, `1y`), or explicit UNIX timestamps
    via Remote Asset `PushBlob` (`expire_at`) and an optional `PinManifest`
    JSON ledger.
  - `nativelink-artifacts gc --manifest pins.json --keep-last 20 --admin-endpoint http://127.0.0.1:50052/admin --gc-dedup --sweep-expired-assets --apply`
    deletes expired/rolled-off top-level artifacts from `CAS_ARTIFACTS_STORE`,
    runs chunk-aware mark-and-sweep GC against `dedup` `content_store`, sweeps
    expired and dangling records from `ASSET_ARTIFACTS_STORE`, and prunes the
    manifest only after server-side deletions succeed (or omit
    `--admin-endpoint` to print object-store keys for out-of-band cleanup).

---

## Quick Usage

### 1. Publish a baseline on merge to `main` (CI)

```bash
nativelink-artifacts push ./generated_baseline.bin \
  --endpoint grpc://ci-nativelink.internal:50052 \
  --instance-name artifacts \
  --retention 180d \
  --zstd \
  --meta git_commit="$(git rev-parse HEAD)" \
  --manifest ./ci/baseline_pins.json
```

This prints the content-addressed reference (e.g.
`sha256:<64-hex>/5368709120`), skips upload automatically if the exact blob is
already in CAS (`FindMissingBlobs`), registers the checksum-to-digest +
expiration mapping in NativeLink's `Push` service (preserving any existing
active longer or `permanent` retention), and records `--meta` labels in the
retention manifest without requiring consumers to pass those labels when
fetching by checksum.

### 2. Fetch inside a remote test action (worker)

```bash
BASELINE_PATH="$(nativelink-artifacts fetch sha256:<64-hex> \
  --endpoint grpc://nativelink.internal:50051 \
  --instance-name artifacts \
  --cache-dir /var/cache/nativelink-artifacts \
  --max-cache-bytes 107374182400 \
  --materialize path \
  --zstd)"

./proximity_test --baseline "${BASELINE_PATH}" --max-distance 0.005
```

- On a warm worker, this returns immediately from `/var/cache/nativelink-artifacts`
  with **zero network traffic**.
- Developer workstations never download the 5 GiB artifact because only the
  checksum string is referenced in the `BUILD` file.
- See [`examples/bazel/artifact_proximity_test.bzl`](examples/bazel/artifact_proximity_test.bzl)
  and [`examples/bazel/BUILD.example`](examples/bazel/BUILD.example) for a
  ready-to-use Bazel rule.

### 3. Explicit retention, unpinning, and garbage collection

```bash
# Inspect local cache, remote CAS, and Remote Asset expiration status
nativelink-artifacts status sha256:<64-hex> --json

# Extend or make a specific baseline permanent
nativelink-artifacts pin sha256:<64-hex>/5368709120 \
  --retention permanent \
  --manifest ./ci/baseline_pins.json \
  --remote \
  --endpoint grpc://ci-nativelink.internal:50052

# Explicitly retire a baseline (unpins locally, marks expired in manifest for gc, and expires remote asset lookup)
nativelink-artifacts unpin sha256:<64-hex> \
  --cache-dir /var/cache/nativelink-artifacts \
  --manifest ./ci/baseline_pins.json \
  --remote \
  --endpoint grpc://ci-nativelink.internal:50052

# Preview server-side cleanup (dry-run by default: deletes nothing)
nativelink-artifacts gc \
  --manifest ./ci/baseline_pins.json \
  --keep-last 30 \
  --admin-endpoint http://127.0.0.1:50052/admin \
  --store CAS_ARTIFACTS_STORE \
  --instance-name artifacts \
  --gc-dedup \
  --dedup-min-age 1h \
  --sweep-expired-assets \
  --json

# Execute server-side deletion, chunk-aware dedup GC, Remote Asset sweep, and
# manifest pruning in one step
nativelink-artifacts gc \
  --manifest ./ci/baseline_pins.json \
  --keep-last 30 \
  --admin-endpoint http://127.0.0.1:50052/admin \
  --store CAS_ARTIFACTS_STORE \
  --instance-name artifacts \
  --gc-dedup \
  --dedup-min-age 1h \
  --sweep-expired-assets \
  --apply \
  --json
```

When `--admin-endpoint` is passed with `--apply`, `nativelink-artifacts gc`
executes server-side eviction against NativeLink's internal `/admin` listener
in safe order:

1. `POST /admin/store/{store}/remove` deletes expired/rolled-off top-level
   digests from `CAS_ARTIFACTS_STORE` (for `dedup` stores, this removes only
   the `index_store` entries without touching chunks shared by retained
   baselines).
2. `POST /admin/store/{store}/gc_dedup` runs fail-closed mark-and-sweep GC
   across `index_store` and `content_store`, skipping chunks touched by
   in-flight uploads or younger than `--dedup-min-age` (default `1h` to protect
   concurrent multi-replica uploads).
3. `POST /admin/fetch/{instance}/sweep_expired` removes expired Remote Asset
   records (including `unpin --remote` tombstones) and dangling entries whose
   CAS blobs were removed.
4. `PinManifest` is pruned only after the server-side operations succeed,
   matching exact planned timestamps so a concurrent `push` or `pin` is never
   dropped.

If you prefer out-of-band object-store cleanup without exposing `/admin`, omit
`--admin-endpoint` to emit `{key_prefix}{hash}-{size}` keys and pass `--apply`
once your external bucket cleanup job finishes.

### 4. Embedding as a Rust library

```rust,no_run
use std::path::PathBuf;
use nativelink_artifacts::{
    ArtifactClient, ArtifactRef, CasClientConfig, DiskCacheConfig, FetchOptions, MaterializeMode,
};

async fn fetch_baseline(checksum: &str) -> Result<PathBuf, nativelink_error::Error> {
    let mut cas = CasClientConfig::new("grpc://nativelink.internal:50051", "artifacts");
    cas.wire_compression_zstd = true;
    let cache = DiskCacheConfig::new(PathBuf::from("/var/cache/nativelink-artifacts"), 100 * 1024 * 1024 * 1024);

    let client = ArtifactClient::connect(cas, cache).await?;
    let artifact: ArtifactRef = checksum.parse()?;
    let result = client
        .fetch(
            &artifact,
            &FetchOptions {
                materialize: MaterializeMode::Path,
                ..FetchOptions::default()
            },
        )
        .await?;
    Ok(result.materialized_path)
}
```

---

## Migrating from Artifactory to NativeLink CAS (for Higher Performance)

Replacing an Artifactory repository plus a bespoke worker download script with
mixed-mode NativeLink CAS (`instance_name = "artifacts"`) typically delivers a
markedly faster and simpler pipeline for multi-gigabyte baselines:

### Why NativeLink CAS is faster than Artifactory for large test baselines

1. **Sub-file deduplication (`FastCDC` `dedup` + `lz4`)**: Artifactory treats
   each 5 GiB merge artifact as an opaque binary object. Wrapping
   `CAS_ARTIFACTS_STORE` in NativeLink's `dedup` + `compression` stores only
   the changed content-defined chunks across consecutive merges to `main`,
   cutting both backend storage and regional replication overhead.
2. **Co-located `fast_slow` NVMe tiered storage + multiplexed HTTP/2 gRPC**: Artifactory
   deployments frequently sit behind corporate reverse proxies, TLS
   terminators, and auth middleware that bottleneck concurrent multi-GiB HTTP
   streams. NativeLink's `fast_slow` tier serves hot baselines from local NVMe
   on the same cluster network over multiplexed `ByteStream` gRPC streams with
   optional `zstd` wire compression.
3. **Zero-copy worker disk cache with single-flight locking**: Prevents
   thundering-herd 5 GiB fetches when multiple test shards on the same worker
   target the same baseline, and avoids copying 5 GiB into each action sandbox
   by exposing read-only cached paths or hardlinks.
4. **Content-addressed integrity by construction**: `verify_hash: true` on the
   server and streaming verification on every client write eliminate silent
   truncation or mutable tag drift.
5. **Single infrastructure plane**: One NativeLink deployment serves both the
   2-week ephemeral build cache (`"main"`) and explicitly retained baselines
   (`"artifacts"`) with independent eviction guarantees.

### Zero-Downtime 4-Phase Migration Path

#### Phase 1 — Deploy the `"artifacts"` instance alongside `"main"`

Add `CAS_ARTIFACTS_STORE` and `ASSET_ARTIFACTS_STORE` to your existing
NativeLink configuration (see
[`mixed_mode_artifacts_cas.json5`](../nativelink-config/examples/mixed_mode_artifacts_cas.json5)):

- Back `CAS_ARTIFACTS_STORE` with a dedicated cloud object-store prefix
  (e.g. `artifacts/`) that does **not** inherit the 14-day build cache
  lifecycle rule.
- Enable `dedup` + `compression` (`lz4`) + `fast_slow` NVMe hot tier for
  multi-gigabyte baselines.
- Expose `"artifacts"` read-only (`CAS_ARTIFACTS_READ_ONLY` + `push.read_only: true`)
  on the worker listener and read-write on the internal CI publisher listener.

Existing builds on `"main"` are completely unaffected.

#### Phase 2 — Turn on lazy read-through + automatic CAS backfill

Switch test actions to fetch via `nativelink-artifacts fetch` while keeping
Artifactory as an automatic fallback during the transition. You have two
zero-downtime options:

- **Option A — Client-side fallback with automatic backfill** (works even when
  Artifactory requires per-request API keys or custom headers; note that custom
  headers are automatically stripped on cross-origin redirects such as 302s to
  S3/CloudFront):

  ```bash
  nativelink-artifacts fetch sha256:<64-hex> \
    --endpoint grpc://nativelink.internal:50051 \
    --backfill-endpoint grpc://ci-nativelink.internal:50052 \
    --instance-name artifacts \
    --cache-dir /var/cache/nativelink-artifacts \
    --fallback-url "https://artifactory.internal/artifactory/baselines/<name>.bin" \
    --fallback-header "X-JFrog-Art-Api: ${ARTIFACTORY_TOKEN}" \
    --backfill-cas \
    --backfill-retention 180d \
    --zstd
  ```

  Because port `50051` is read-only for `"artifacts"`, pass
  `--backfill-endpoint` (or set `NATIVELINK_ARTIFACTS_BACKFILL_ENDPOINT`)
  pointing at the writable listener (`50052`, or a dedicated migration-phase
  backfill listener). On the first miss, the worker streams from Artifactory,
  verifies the checksum, populates its local disk cache, and uploads +
  registers the baseline via the backfill endpoint. Every subsequent worker
  hits NativeLink CAS on port `50051` directly — Artifactory traffic drops to
  near zero immediately.

- **Option B — Server-side NativeLink `Fetch` downloader** (for unauthenticated
  or proxy-authenticated Artifactory mirrors): configure `downloader` on the
  `"artifacts"` `fetch` service in `mixed_mode_artifacts_cas.json5` with
  `require_checksum: true`, and pass `--origin-url` to `fetch`:

  ```bash
  nativelink-artifacts fetch sha256:<64-hex> \
    --endpoint grpc://nativelink.internal:50051 \
    --instance-name artifacts \
    --cache-dir /var/cache/nativelink-artifacts \
    --origin-url "https://artifactory.internal/artifactory/baselines/<name>.bin" \
    --zstd
  ```

  `nativelink-artifacts` automatically attaches the canonical `checksum.sri`
  qualifier on all `FetchBlob` and `PushBlob` requests so NativeLink's
  downloader verifies `checksum.sri`, publishes into `CAS_ARTIFACTS_STORE`
  centrally, and serves subsequent checksum-only lookups from CAS.

#### Phase 3 — Cut over CI publishers and bulk-migrate active baselines

1. Update your `main`-merge generator pipeline to publish via
   `nativelink-artifacts push` (writing to the `"artifacts"` instance with an
   explicit `--retention` and `--manifest`).
2. Migrate any remaining pinned historical baselines out of Artifactory in bulk
   so no test ever depends on Artifactory again:

   ```bash
   nativelink-artifacts migrate \
     --url "https://artifactory.internal/artifactory/baselines/<name>.bin" \
     --checksum "sha256:<64-hex>" \
     --http-header "X-JFrog-Art-Api: ${ARTIFACTORY_TOKEN}" \
     --endpoint grpc://ci-nativelink.internal:50052 \
     --instance-name artifacts \
     --retention 180d \
     --alias-source-url \
     --manifest ./ci/baseline_pins.json \
     --zstd
   ```

   `migrate` checks `FindMissingBlobs` first (skipping already-migrated blobs),
   verifies the checksum while streaming in constant memory into a temporary
   spool that is discarded immediately after upload (pass `--keep-local-cache`
   to retain locally), uploads to `CAS_ARTIFACTS_STORE` without shortening any
   existing retention, and records the pin in your manifest.

#### Phase 4 — Remove Artifactory fallback and tune for peak throughput

Once `status` confirms all active baselines live in `"artifacts"` and
Artifactory fallback metrics drop to zero:

1. Remove `--fallback-url` / `fallback_url` from your Bazel rules and test
   wrappers (and disable `fetch.downloader` if enabled).
2. Store full `sha256:<64-hex>/<size>` digests in `BUILD` files for new merges
   so workers skip the Remote Asset `FetchBlob` round-trip and go straight to
   `ByteStream.Read`.
3. Provision a persistent NVMe cache volume on workers
   (`NATIVELINK_ARTIFACTS_CACHE_DIR`) sized to hold the active working set of
   baselines, and schedule periodic `nativelink-artifacts gc` runs for both
   worker caches and backend object-store cleanup.
4. Retire the old Artifactory baseline repository and its custom retention
   scripts.

---

## License

The `nativelink-artifacts` module is licensed under the **Business Source
License, Version 1.1** (`BUSL-1.1`), not the repository's default
`FSL-1.1-Apache-2.0` license. Shared, production, or commercial use of this
module requires an enterprise license agreement; email
`contact@nativelink.com` for terms, or see
[Open source and Enterprise](https://docs.nativelink.com/reference/oss-and-enterprise).
