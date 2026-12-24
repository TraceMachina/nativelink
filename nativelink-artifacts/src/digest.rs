// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Business Source License, Version 1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may request a copy of the License by emailing contact@nativelink.com.
//
// Use of this module requires an enterprise license agreement, which can be
// attained by emailing contact@nativelink.com or signing up for Nativelink
// Cloud at app.nativelink.com.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Checksum-first artifact addressing and streaming digest utilities.

use core::fmt::{self, Display, Formatter};
use core::str::FromStr;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use nativelink_error::{Code, Error, ResultExt, make_err, make_input_err};
use nativelink_proto::build::bazel::remote::execution::v2::Digest;
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

/// Buffer size used when hashing files from disk (1 MiB).
const HASH_BUFFER_SIZE: usize = 1024 * 1024;

/// Supported cryptographic hash algorithms for artifact addressing.
#[derive(
    Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgorithm {
    /// SHA-256 (default REAPI digest function).
    #[default]
    Sha256,
    /// BLAKE3 (faster hashing for multi-gigabyte artifacts).
    Blake3,
}

impl HashAlgorithm {
    /// Lowercase algorithm name used in URIs, cache paths, and SRI strings.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Blake3 => "blake3",
        }
    }

    /// Converts into `NativeLink`'s `DigestHasherFunc`.
    #[must_use]
    pub const fn to_hasher_func(self) -> DigestHasherFunc {
        match self {
            Self::Sha256 => DigestHasherFunc::Sha256,
            Self::Blake3 => DigestHasherFunc::Blake3,
        }
    }

    /// Creates a `HashAlgorithm` from `NativeLink`'s `DigestHasherFunc`.
    #[must_use]
    pub const fn from_hasher_func(func: DigestHasherFunc) -> Self {
        match func {
            DigestHasherFunc::Sha256 => Self::Sha256,
            DigestHasherFunc::Blake3 => Self::Blake3,
        }
    }
}

impl Display for HashAlgorithm {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HashAlgorithm {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "sha256" | "sha-256" => Ok(Self::Sha256),
            "blake3" => Ok(Self::Blake3),
            other => Err(make_input_err!(
                "Unsupported hash algorithm '{other}'; expected 'sha256' or 'blake3'"
            )),
        }
    }
}

/// Content-addressed reference to a pinned artifact.
///
/// Supports both:
/// - **Checksum-only** references (`sha256:<hex>` or bare `<64-hex>`), which
///   resolve their exact byte length via the Remote Asset `Fetch` service when
///   `size_bytes` is omitted.
/// - **Full CAS digests** (`sha256:<hex>/<size>`, `sha256:<hex>:<size>`, or
///   `<64-hex>/<size>`), which stream directly from REAPI `ByteStream` with
///   zero extra resolution RPCs.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ArtifactRef {
    /// Hash algorithm (`sha256` or `blake3`).
    pub algorithm: HashAlgorithm,
    /// Lowercase 64-character hex digest.
    pub hash: String,
    /// Exact payload length in bytes, if known up front.
    pub size_bytes: Option<u64>,
}

impl ArtifactRef {
    /// Creates a new `ArtifactRef`, validating that `hash` is a valid 32-byte
    /// (64-hex-character) digest.
    pub fn new(
        algorithm: HashAlgorithm,
        hash: impl AsRef<str>,
        size_bytes: Option<u64>,
    ) -> Result<Self, Error> {
        let normalized = hash.as_ref().trim().to_ascii_lowercase();
        if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(make_input_err!(
                "Invalid {} hex digest '{}': expected 64 hexadecimal characters",
                algorithm.as_str(),
                hash.as_ref()
            ));
        }
        Ok(Self {
            algorithm,
            hash: normalized,
            size_bytes,
        })
    }

    /// Canonical Remote Asset URN used to index checksum-only lookups in
    /// `NativeLink`'s `Push` and `Fetch` services.
    #[must_use]
    pub fn asset_uri(&self) -> String {
        format!("urn:nativelink:artifact:{}:{}", self.algorithm, self.hash)
    }

    /// Subresource Integrity (`checksum.sri`) string used by the Remote Asset
    /// `Fetch` downloader (`sha256-<base64>` or `blake3-<base64>`).
    pub fn sri_checksum(&self) -> Result<String, Error> {
        let raw = hex::decode(&self.hash)
            .map_err(|err| make_input_err!("Failed to decode hex hash '{}': {err}", self.hash))?;
        Ok(format!("{}-{}", self.algorithm, BASE64.encode(raw)))
    }

    /// Converts this reference into a REAPI `Digest` if `size_bytes` is known.
    pub fn to_proto_digest(&self) -> Result<Digest, Error> {
        let size_bytes = self.size_bytes.ok_or_else(|| {
            make_input_err!(
                "Artifact reference '{}' does not include size_bytes; resolve via Fetch first",
                self
            )
        })?;
        let size_bytes = i64::try_from(size_bytes).map_err(|_| {
            make_input_err!("Artifact size {size_bytes} exceeds REAPI i64 Digest limit")
        })?;
        Ok(Digest {
            hash: self.hash.clone(),
            size_bytes,
        })
    }

    /// Converts this reference into `NativeLink`'s `DigestInfo` if `size_bytes` is
    /// known.
    pub fn to_digest_info(&self) -> Result<DigestInfo, Error> {
        let proto = self.to_proto_digest()?;
        DigestInfo::try_from(proto).err_tip(|| "Invalid digest info")
    }

    /// Returns a copy of this reference with `size_bytes` populated.
    #[must_use]
    pub fn with_size(&self, size_bytes: u64) -> Self {
        Self {
            algorithm: self.algorithm,
            hash: self.hash.clone(),
            size_bytes: Some(size_bytes),
        }
    }

    /// Builds a REAPI `ByteStream` read resource name for this digest.
    pub fn bytestream_read_resource(
        &self,
        instance_name: &str,
        use_zstd: bool,
    ) -> Result<String, Error> {
        let size_bytes = self.size_bytes.ok_or_else(|| {
            make_input_err!("Cannot build ByteStream read resource without size_bytes")
        })?;
        let mut parts: Vec<String> = Vec::with_capacity(6);
        let trimmed_instance = instance_name.trim_matches('/');
        if !trimmed_instance.is_empty() {
            parts.push(trimmed_instance.to_owned());
        }
        if use_zstd {
            parts.push("compressed-blobs".to_owned());
            parts.push("zstd".to_owned());
        } else {
            parts.push("blobs".to_owned());
        }
        if let Some(seg) = self.algorithm.to_hasher_func().resource_name_segment() {
            parts.push(seg.to_owned());
        }
        parts.push(self.hash.clone());
        parts.push(size_bytes.to_string());
        Ok(parts.join("/"))
    }

    /// Builds a REAPI `ByteStream` upload resource name for this digest.
    pub fn bytestream_write_resource(
        &self,
        instance_name: &str,
        upload_uuid: &str,
        use_zstd: bool,
    ) -> Result<String, Error> {
        let size_bytes = self.size_bytes.ok_or_else(|| {
            make_input_err!("Cannot build ByteStream write resource without size_bytes")
        })?;
        let mut parts: Vec<String> = Vec::with_capacity(8);
        let trimmed_instance = instance_name.trim_matches('/');
        if !trimmed_instance.is_empty() {
            parts.push(trimmed_instance.to_owned());
        }
        parts.push("uploads".to_owned());
        parts.push(upload_uuid.to_owned());
        if use_zstd {
            parts.push("compressed-blobs".to_owned());
            parts.push("zstd".to_owned());
        } else {
            parts.push("blobs".to_owned());
        }
        if let Some(seg) = self.algorithm.to_hasher_func().resource_name_segment() {
            parts.push(seg.to_owned());
        }
        parts.push(self.hash.clone());
        parts.push(size_bytes.to_string());
        Ok(parts.join("/"))
    }
}

impl Display for ArtifactRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.size_bytes {
            Some(size) => write!(f, "{}:{}/{size}", self.algorithm, self.hash),
            None => write!(f, "{}:{}", self.algorithm, self.hash),
        }
    }
}

impl FromStr for ArtifactRef {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(make_input_err!("Artifact reference cannot be empty"));
        }

        // Strip optional URN prefix if passed directly.
        let s = s.strip_prefix("urn:nativelink:artifact:").unwrap_or(s);

        // Parse optional algorithm prefix: `sha256:...` or `blake3:...`.
        let (algorithm, rest) = if let Some((prefix, remainder)) = s.split_once(':') {
            if let Ok(algo) = HashAlgorithm::from_str(prefix) {
                (algo, remainder)
            } else {
                // Might be `<hash>:<size>` without an algorithm prefix.
                (HashAlgorithm::Sha256, s)
            }
        } else {
            (HashAlgorithm::Sha256, s)
        };

        // Parse optional `/<size>` or `:<size>` suffix.
        let (hash, size_str) = if let Some((h, sz)) = rest.split_once('/') {
            (h, Some(sz))
        } else if let Some((h, sz)) = rest.split_once(':') {
            (h, Some(sz))
        } else {
            (rest, None)
        };

        let size_bytes = match size_str {
            Some(sz) => Some(sz.parse::<u64>().map_err(|err| {
                make_input_err!("Invalid artifact size '{sz}' in '{raw}': {err}")
            })?),
            None => None,
        };

        Self::new(algorithm, hash, size_bytes)
    }
}

/// Computes the cryptographic digest and exact byte length of a file on disk
/// using constant memory (streaming 1 MiB chunks).
pub async fn hash_file(path: &Path, algorithm: HashAlgorithm) -> Result<ArtifactRef, Error> {
    let mut file = tokio::fs::File::open(path).await.map_err(|err| {
        make_err!(
            Code::NotFound,
            "Failed to open '{}' for hashing: {err}",
            path.display()
        )
    })?;
    let mut hasher = algorithm.to_hasher_func().hasher();
    let mut buf = vec![0_u8; HASH_BUFFER_SIZE];
    let mut total_bytes = 0_u64;

    loop {
        let read = file.read(&mut buf).await.map_err(|err| {
            make_err!(
                Code::Internal,
                "Failed to read '{}' while hashing: {err}",
                path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total_bytes = total_bytes
            .checked_add(read as u64)
            .ok_or_else(|| make_err!(Code::OutOfRange, "File size overflow"))?;
    }

    let digest_info = hasher.finalize_digest();
    ArtifactRef::new(
        algorithm,
        hex::encode(digest_info.packed_hash().as_slice()),
        Some(total_bytes),
    )
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    const SAMPLE_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn parses_all_supported_reference_formats() {
        let bare: ArtifactRef = SAMPLE_HASH.parse().unwrap();
        assert_eq!(bare.algorithm, HashAlgorithm::Sha256);
        assert_eq!(bare.hash, SAMPLE_HASH);
        assert_eq!(bare.size_bytes, None);

        let with_algo: ArtifactRef = format!("sha256:{SAMPLE_HASH}").parse().unwrap();
        assert_eq!(with_algo, bare);

        let with_slash_size: ArtifactRef =
            format!("sha256:{SAMPLE_HASH}/5368709120").parse().unwrap();
        assert_eq!(with_slash_size.size_bytes, Some(5_368_709_120));

        let with_colon_size: ArtifactRef = format!("{SAMPLE_HASH}:12345").parse().unwrap();
        assert_eq!(with_colon_size.algorithm, HashAlgorithm::Sha256);
        assert_eq!(with_colon_size.size_bytes, Some(12345));

        let blake3_ref: ArtifactRef = format!("blake3:{SAMPLE_HASH}/42").parse().unwrap();
        assert_eq!(blake3_ref.algorithm, HashAlgorithm::Blake3);
        assert_eq!(blake3_ref.size_bytes, Some(42));

        let urn_ref: ArtifactRef = format!("urn:nativelink:artifact:sha256:{SAMPLE_HASH}")
            .parse()
            .unwrap();
        assert_eq!(urn_ref, bare);
    }

    #[test]
    fn builds_spec_compliant_bytestream_resource_names() {
        let sha_ref = ArtifactRef::new(HashAlgorithm::Sha256, SAMPLE_HASH, Some(1024)).unwrap();
        assert_eq!(
            sha_ref
                .bytestream_read_resource("artifacts", false)
                .unwrap(),
            format!("artifacts/blobs/{SAMPLE_HASH}/1024")
        );
        assert_eq!(
            sha_ref.bytestream_read_resource("artifacts", true).unwrap(),
            format!("artifacts/compressed-blobs/zstd/{SAMPLE_HASH}/1024")
        );
        assert_eq!(
            sha_ref
                .bytestream_write_resource("artifacts", "uuid-1", false)
                .unwrap(),
            format!("artifacts/uploads/uuid-1/blobs/{SAMPLE_HASH}/1024")
        );

        let blake3_ref = ArtifactRef::new(HashAlgorithm::Blake3, SAMPLE_HASH, Some(1024)).unwrap();
        assert_eq!(
            blake3_ref
                .bytestream_read_resource("artifacts", false)
                .unwrap(),
            format!("artifacts/blobs/blake3/{SAMPLE_HASH}/1024")
        );
    }

    #[test]
    fn computes_sri_checksum() {
        let sha_ref = ArtifactRef::new(HashAlgorithm::Sha256, SAMPLE_HASH, Some(0)).unwrap();
        assert_eq!(
            sha_ref.sri_checksum().unwrap(),
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
    }
}
