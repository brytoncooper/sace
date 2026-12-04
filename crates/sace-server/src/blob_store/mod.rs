use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub mod gc;
pub mod local;
pub mod s3;
pub mod sigv4;

/// Default chunk size for raw binary streaming uploads (5 MiB, matching S3 multipart minimum).
pub const DEFAULT_STREAM_CHUNK_BYTES: usize = 5 * 1024 * 1024;

/// Maximum bytes accepted in one raw binary chunk `PUT` request (16 MiB).
pub const MAX_STREAM_CHUNK_BYTES: usize = 16 * 1024 * 1024;

/// Manifest filename recording content-addressed blob pointers in an uploaded checkout.
pub const BLOB_MANIFEST_FILE: &str = ".sace-blobs.json";

/// Threshold above which text/data files are also recorded in `.sace-blobs.json` alongside binaries.
pub const BLOB_POINTER_MIN_BYTES: u64 = 2 * 1024 * 1024;

/// Storage backend kind for content-addressed repository blobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlobStoreKind {
    Local,
    S3,
}

impl BlobStoreKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::S3 => "s3",
        }
    }
}

/// Configuration for an S3-compatible object store (`RustFS`, `SeaweedFS`, Garage, AWS S3, R2).
#[derive(Clone, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: String,
    pub public_endpoint: Option<String>,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub create_bucket: bool,
    pub prefix: String,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("public_endpoint", &self.public_endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key", &self.access_key)
            .field("secret_key", &"[REDACTED]")
            .field("create_bucket", &self.create_bucket)
            .field("prefix", &self.prefix)
            .finish()
    }
}

/// Top-level blob store configuration for `sace-server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobStoreConfig {
    Local { root: PathBuf },
    S3(S3Config),
}

impl BlobStoreConfig {
    pub fn default_local(data_dir: &Path) -> Self {
        Self::Local {
            root: data_dir.join("blobs"),
        }
    }

    pub const fn kind(&self) -> BlobStoreKind {
        match self {
            Self::Local { .. } => BlobStoreKind::Local,
            Self::S3(_) => BlobStoreKind::S3,
        }
    }
}

/// Metadata of a stored content-addressed blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobMeta {
    pub sha256: String,
    pub size_bytes: u64,
}

/// One stored content-addressed blob as reported by a backend listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredBlob {
    pub sha256: String,
    pub size_bytes: u64,
    /// Last-modified time (Unix seconds): file mtime locally, `LastModified` on S3.
    pub modified_unix_secs: u64,
}

/// Public status summary reported by `GET /v1/blobs/status` (never includes credentials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobStoreStatus {
    pub kind: String,
    pub healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    pub chunk_size_bytes: usize,
    pub max_chunk_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One content-addressed blob pointer recorded in `.sace-blobs.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobManifestEntry {
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub is_binary: bool,
    pub content_type: String,
}

/// Manifest written into a repo checkout recording large/binary assets backed by the blob store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobManifest {
    pub version: u32,
    pub backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    pub entries: Vec<BlobManifestEntry>,
}

/// Errors produced by content-addressed blob storage operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BlobError {
    #[error("invalid sha256 hash: {0}")]
    InvalidHash(String),
    #[error("invalid object key: {0}")]
    InvalidKey(String),
    #[error("blob not found: {0}")]
    NotFound(String),
    #[error("blob checksum mismatch: expected {expected}, got {actual}")]
    Corrupt { expected: String, actual: String },
    #[error("blob I/O error: {0}")]
    Io(String),
    #[error("S3 error (HTTP {status}): {message}")]
    S3 { status: u16, message: String },
    #[error("blob store configuration error: {0}")]
    Config(String),
}

/// Validate that `hash` is 64 lowercase ASCII hex characters.
pub fn validate_sha256(hash: &str) -> Result<(), BlobError> {
    if hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Ok(());
    }
    Err(BlobError::InvalidHash(hash.chars().take(80).collect()))
}

/// Canonical content-addressed object key `[<prefix>/]blobs/sha256/<ab>/<sha256>`.
pub fn object_key(prefix: &str, sha256: &str) -> Result<String, BlobError> {
    validate_sha256(sha256)?;
    let trimmed = prefix.trim_matches('/');
    let shard = &sha256[..2];
    if trimmed.is_empty() {
        Ok(format!("blobs/sha256/{shard}/{sha256}"))
    } else {
        Ok(format!("{trimmed}/blobs/sha256/{shard}/{sha256}"))
    }
}

/// Active blob store backend (either zero-daemon local disk or S3-compatible object store).
#[derive(Debug, Clone)]
pub enum AnyBlobStore {
    Local(local::LocalBlobStore),
    S3(s3::S3BlobStore),
}

impl AnyBlobStore {
    pub fn from_config(config: &BlobStoreConfig) -> Result<Self, BlobError> {
        match config {
            BlobStoreConfig::Local { root } => Ok(Self::Local(local::LocalBlobStore::new(root))),
            BlobStoreConfig::S3(cfg) => Ok(Self::S3(s3::S3BlobStore::new(cfg.clone())?)),
        }
    }

    pub fn default_local(data_dir: &Path) -> Self {
        Self::Local(local::LocalBlobStore::new(&data_dir.join("blobs")))
    }

    pub const fn kind(&self) -> BlobStoreKind {
        match self {
            Self::Local(_) => BlobStoreKind::Local,
            Self::S3(_) => BlobStoreKind::S3,
        }
    }

    pub fn bucket(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::S3(store) => Some(store.bucket()),
        }
    }

    pub fn endpoint(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::S3(store) => Some(store.public_or_endpoint()),
        }
    }

    pub async fn ensure_ready(&self) -> Result<(), BlobError> {
        match self {
            Self::Local(store) => store.ensure_ready().await,
            Self::S3(store) => store.ensure_ready().await,
        }
    }

    pub async fn put_bytes(&self, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
        match self {
            Self::Local(store) => store.put_bytes(bytes).await,
            Self::S3(store) => store.put_bytes(bytes).await,
        }
    }

    pub async fn put_file_from_path(&self, src: &Path) -> Result<BlobMeta, BlobError> {
        match self {
            Self::Local(store) => store.put_file_from_path(src).await,
            Self::S3(store) => store.put_file_from_path(src).await,
        }
    }

    pub async fn materialize_to_path(&self, sha256: &str, dest: &Path) -> Result<u64, BlobError> {
        match self {
            Self::Local(store) => store.materialize_to_path(sha256, dest).await,
            Self::S3(store) => store.materialize_to_path(sha256, dest).await,
        }
    }

    pub async fn head(&self, sha256: &str) -> Result<Option<BlobMeta>, BlobError> {
        match self {
            Self::Local(store) => store.head(sha256).await,
            Self::S3(store) => store.head(sha256).await,
        }
    }

    pub async fn delete(&self, sha256: &str) -> Result<(), BlobError> {
        match self {
            Self::Local(store) => store.delete(sha256).await,
            Self::S3(store) => store.delete(sha256).await,
        }
    }

    /// Every stored blob with a canonical content address (sorted by hash).
    pub async fn list_blobs(&self) -> Result<Vec<StoredBlob>, BlobError> {
        match self {
            Self::Local(store) => store.list_blobs().await,
            Self::S3(store) => store.list_blobs().await,
        }
    }

    pub async fn status(&self) -> BlobStoreStatus {
        match self {
            Self::Local(store) => store.status().await,
            Self::S3(store) => store.status().await,
        }
    }
}
