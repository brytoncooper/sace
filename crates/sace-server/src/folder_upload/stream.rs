//! Raw binary chunked streaming uploads (#177): no Base64, no per-file size drop, no binary drop.
//!
//! A session lives in `<data_dir>/upload-stream/<upload_id>/`. `session.json` holds the session
//! header ([`StreamUploadSession`] without its `files`); every file keeps its own
//! [`StagedStreamFile`] record in `parts/<key>.json` and its bytes in `parts/<key>.part` (`key` =
//! SHA-256 of the case-folded relative path), so one chunk rewrites O(1) metadata however many
//! files the session holds. Different files stream concurrently (one lock per file); chunks of one
//! file must arrive in order (`offset == received_bytes`). A completed file is streamed into the
//! content-addressed blob store at once and its `.part` deleted, so staging never holds a file
//! twice. Finalizing materializes every blob into the checkout and writes `.sace-blobs.json` for
//! binary and large files.
//!
//! Blob GC (`crate::blob_store::gc`): a completed file record and a checkout's `.sace-blobs.json`
//! are the durable references that keep a blob alive. Every window that creates one (blob put /
//! dedup → `complete` record) or moves one (session records → checkout manifest) holds a
//! [`BlobLease`](crate::blob_store::gc::BlobLease) from the store's GC gate, so a sweep never
//! deletes a blob in between (`models/blob_gc.qnt`, `proofs/SACE/BlobGC.lean`).

use super::sanitize::{validate_rel_path, validate_upload_id};
use super::types::UploadError;
use crate::blob_store::gc::GatedBlobStore;
use crate::blob_store::{
    AnyBlobStore, BLOB_MANIFEST_FILE, BLOB_POINTER_MIN_BYTES, BlobManifest, BlobManifestEntry,
    validate_sha256,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::OwnedMutexGuard;

/// Most files one streaming upload may declare.
pub(crate) const STREAM_MAX_FILES: usize = 200_000;

/// Largest single file a streaming upload accepts (2 GiB).
pub(crate) const STREAM_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Cumulative declared bytes one streaming upload may hold (10 GiB).
pub(crate) const STREAM_MAX_TOTAL_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Streaming sessions idle for this long (server clock) are purged when a new one is created.
pub(crate) const STREAM_STALE_SESSION_MS: u64 = 60 * 60 * 1000;

const STREAM_STAGING_DIR: &str = "upload-stream";
const SESSION_STATE_FILE: &str = "session.json";
const PARTS_DIR: &str = "parts";

/// Leading bytes sniffed for a NUL to classify a completed file as binary.
const SNIFF_BYTES: u64 = 8 * 1024;

/// Caps enforced when a file is first declared in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamLimits {
    /// Largest declared size of one file.
    pub per_file_bytes: u64,
    /// Largest sum of declared sizes across the session.
    pub session_bytes: u64,
    /// Most files one session may declare.
    pub files: usize,
}

impl StreamLimits {
    pub(crate) const DEFAULT: Self = Self {
        per_file_bytes: STREAM_MAX_FILE_BYTES,
        session_bytes: STREAM_MAX_TOTAL_BYTES,
        files: STREAM_MAX_FILES,
    };
}

/// State of one file of a streaming session (`parts/<key>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagedStreamFile {
    /// Normalized `/`-separated relative path inside the checkout.
    pub rel_path: String,
    pub expected_size: u64,
    pub received_bytes: u64,
    /// Content hash of the stored blob, set once the file is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub complete: bool,
    pub is_binary: bool,
    pub content_type: String,
    /// Client-declared SHA-256 (any chunk's `sha256`), verified when the file completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_sha256: Option<String>,
}

/// One streaming upload session. `session.json` stores everything but `files`, which live one
/// record per file under `parts/` and are only assembled by [`load_stream_session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StreamUploadSession {
    pub upload_id: String,
    pub repo_id: String,
    pub init_git: bool,
    #[serde(default)]
    pub auto_sync_interval_seconds: Option<u64>,
    pub sync_deps: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Files declared so far (cap accounting).
    #[serde(default)]
    pub file_count: usize,
    /// Sum of the declared sizes of every file (cap accounting).
    #[serde(default)]
    pub reserved_bytes: u64,
    /// Every file keyed by `rel_path`; empty when only the header was loaded.
    #[serde(skip)]
    pub files: BTreeMap<String, StagedStreamFile>,
}

/// Options of a new streaming session (`POST /v1/repos/uploads`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewStreamSession {
    pub repo_id: String,
    pub init_git: bool,
    pub auto_sync_interval_seconds: Option<u64>,
    pub sync_deps: bool,
}

/// One raw chunk of one file: `bytes` land at `offset` of a file declared `total` bytes long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamChunk<'a> {
    pub path: &'a str,
    pub offset: u64,
    pub total: u64,
    /// The client says this is the file's last chunk (`offset + len` must equal `total`).
    pub final_chunk: bool,
    pub sha256: Option<&'a str>,
    pub bytes: &'a [u8],
}

/// What [`finalize_stream_session`] materialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamFinalizeSummary {
    pub file_count: usize,
    pub total_bytes: u64,
    /// Entries written to `.sace-blobs.json` (binary or `>= BLOB_POINTER_MIN_BYTES` files).
    pub blob_entries: usize,
}

/// Failures of a streaming upload session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamUploadError {
    InvalidUploadId(String),
    InvalidPath(String),
    /// The path collides with a server-written file (`.sace-blobs.json`).
    ReservedPath(String),
    /// Another file of the session has the same case-folded path.
    DuplicatePath(String),
    InvalidChecksum(String),
    SessionNotFound(String),
    EmptyUpload,
    IncompleteFile {
        path: String,
        received: u64,
        expected: u64,
    },
    FileTooLarge {
        path: String,
        bytes: u64,
    },
    TooManyFiles(usize),
    TotalTooLarge(u64),
    /// `offset` is not the file's `received_bytes` (out-of-order or replayed chunk).
    OffsetMismatch {
        path: String,
        expected: u64,
        received: u64,
    },
    /// The chunk would end past the file's declared size.
    SizeOverflow {
        path: String,
        expected_size: u64,
        end: u64,
    },
    /// A later chunk declared a different `total` than the first one.
    TotalChanged {
        path: String,
        declared: u64,
        received: u64,
    },
    SizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    AlreadyComplete(String),
    DestinationExists(String),
    Blob(String),
    Io(String),
    GitInit(String),
}

impl fmt::Display for StreamUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUploadId(id) => write!(
                f,
                "Invalid upload_id {id:?}: expected 8-64 characters of [A-Za-z0-9_-]"
            ),
            Self::InvalidPath(path) => write!(f, "Invalid upload path: {path:?}"),
            Self::ReservedPath(path) => {
                write!(f, "Upload path {path:?} is reserved for the server")
            }
            Self::DuplicatePath(path) => write!(f, "Duplicate upload path: {path:?}"),
            Self::InvalidChecksum(hash) => {
                write!(f, "Invalid sha256 {hash:?}: expected 64 hex characters")
            }
            Self::SessionNotFound(id) => {
                write!(f, "Upload session {id:?} was not found or has expired")
            }
            Self::EmptyUpload => f.write_str("Upload contains no files"),
            Self::IncompleteFile {
                path,
                received,
                expected,
            } => write!(
                f,
                "File {path:?} is incomplete ({received} of {expected} bytes received)"
            ),
            Self::FileTooLarge { path, bytes } => write!(
                f,
                "File {path:?} is {bytes} bytes (limit: {STREAM_MAX_FILE_BYTES})"
            ),
            Self::TooManyFiles(count) => write!(
                f,
                "Upload contains {count} files (limit: {STREAM_MAX_FILES})"
            ),
            Self::TotalTooLarge(bytes) => write!(
                f,
                "Upload totals {bytes} bytes (limit: {STREAM_MAX_TOTAL_BYTES})"
            ),
            Self::OffsetMismatch {
                path,
                expected,
                received,
            } => write!(
                f,
                "Chunk of {path:?} starts at offset {received}, expected {expected}"
            ),
            Self::SizeOverflow {
                path,
                expected_size,
                end,
            } => write!(
                f,
                "Chunk of {path:?} ends at byte {end}, past its declared size {expected_size}"
            ),
            Self::TotalChanged {
                path,
                declared,
                received,
            } => write!(
                f,
                "File {path:?} was declared {declared} bytes, chunk says {received}"
            ),
            Self::SizeMismatch {
                path,
                expected,
                actual,
            } => write!(f, "File {path:?} has {actual} bytes, expected {expected}"),
            Self::ChecksumMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "File {path:?} has sha256 {actual}, client declared {expected}"
            ),
            Self::AlreadyComplete(path) => write!(f, "File {path:?} is already complete"),
            Self::DestinationExists(path) => {
                write!(f, "Upload destination already exists: {path:?}")
            }
            Self::Blob(message) => write!(f, "Blob store error: {message}"),
            Self::Io(message) => write!(f, "Upload I/O error: {message}"),
            Self::GitInit(message) => write!(f, "Git initialization failed: {message}"),
        }
    }
}

impl std::error::Error for StreamUploadError {}

fn from_upload_error(error: &UploadError) -> StreamUploadError {
    match error {
        UploadError::InvalidUploadId(id) => StreamUploadError::InvalidUploadId(id.clone()),
        UploadError::InvalidPath(path) => StreamUploadError::InvalidPath(path.clone()),
    }
}

fn io_error(action: &str, path: &Path, error: &std::io::Error) -> StreamUploadError {
    StreamUploadError::Io(format!("{action} {}: {error}", path.display()))
}

/// In-process async locks keyed by session / file, dropped from the table once unused.
static KEYED_LOCKS: LazyLock<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Held [`KEYED_LOCKS`] entry; dropping it releases the lock and prunes an idle entry.
#[derive(Debug)]
struct KeyedGuard {
    key: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for KeyedGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = KEYED_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        // Only the table still references the lock: nobody holds or waits for it.
        if locks
            .get(&self.key)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.key);
        }
    }
}

async fn lock_key(key: String) -> KeyedGuard {
    let lock = {
        let mut locks = KEYED_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(key.clone()).or_default())
    };
    let guard = lock.lock_owned().await;
    KeyedGuard {
        key,
        guard: Some(guard),
    }
}

fn session_lock_key(session: &Path) -> String {
    format!("stream-session:{}", session.display())
}

/// Root directory holding every streaming upload session of a server.
pub(crate) fn stream_staging_root(data_dir: &Path) -> PathBuf {
    data_dir.join(STREAM_STAGING_DIR)
}

/// Every blob hash named by a completed file record of a session under `staging_root`: the
/// references staging holds until a session is finalized, aborted or purged. A session or record
/// that vanishes while being read references nothing; an unreadable or corrupt record is an
/// error, so blob GC fails closed. Callers hold the GC gate's exclusive side, under which no
/// record gains a hash.
pub(crate) async fn stream_session_references(
    staging_root: &Path,
) -> Result<BTreeSet<String>, StreamUploadError> {
    let mut live = BTreeSet::new();
    let mut sessions = match tokio::fs::read_dir(staging_root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(live),
        Err(error) => return Err(io_error("read", staging_root, &error)),
    };
    while let Some(entry) = sessions
        .next_entry()
        .await
        .map_err(|error| io_error("read", staging_root, &error))?
    {
        let parts = entry.path().join(PARTS_DIR);
        let mut records = match tokio::fs::read_dir(&parts).await {
            Ok(records) => records,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error("read", &parts, &error)),
        };
        while let Some(record) = records
            .next_entry()
            .await
            .map_err(|error| io_error("read", &parts, &error))?
        {
            let path = record.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            if let Some(file) = read_json::<StagedStreamFile>(&path).await?
                && file.complete
                && let Some(sha256) = file.sha256
            {
                validate_sha256(&sha256).map_err(|error| {
                    StreamUploadError::Io(format!("{}: {error}", path.display()))
                })?;
                live.insert(sha256);
            }
        }
    }
    Ok(live)
}

/// `<staging_root>/<upload_id>`, with `upload_id` re-validated against traversal.
fn session_dir(staging_root: &Path, upload_id: &str) -> Result<PathBuf, StreamUploadError> {
    validate_upload_id(upload_id).map_err(|error| from_upload_error(&error))?;
    Ok(staging_root.join(upload_id))
}

/// Validate a client path (no traversal, absolute paths, `.git`, control characters, ...) and
/// normalize it to `/`-separated components. The root `.sace-blobs.json` is reserved.
pub(crate) fn normalize_stream_path(raw: &str) -> Result<String, StreamUploadError> {
    validate_rel_path(raw).map_err(|error| from_upload_error(&error))?;
    let normalized = raw
        .replace('\\', "/")
        .split('/')
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if normalized.is_empty() {
        return Err(StreamUploadError::InvalidPath(raw.to_owned()));
    }
    if normalized.eq_ignore_ascii_case(BLOB_MANIFEST_FILE) {
        return Err(StreamUploadError::ReservedPath(raw.to_owned()));
    }
    Ok(normalized)
}

/// File key: SHA-256 of the case-folded path, so case variants collide on one record.
fn path_key(rel_path: &str) -> String {
    to_hex(&Sha256::digest(rel_path.to_ascii_lowercase().as_bytes()))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _infallible = write!(out, "{byte:02x}");
            out
        })
}

/// Lower-case and validate a client-declared SHA-256.
fn normalize_sha256(raw: &str) -> Result<String, StreamUploadError> {
    let lower = raw.to_ascii_lowercase();
    validate_sha256(&lower)
        .map_err(|_| StreamUploadError::InvalidChecksum(raw.chars().take(80).collect()))?;
    Ok(lower)
}

/// Fresh 128-bit upload id (32 hex characters) from the OS CSPRNG via `rustls`' `aws-lc-rs` provider.
fn new_upload_id() -> Result<String, StreamUploadError> {
    let mut buf = [0u8; 16];
    crate::tls::default_crypto_provider()
        .secure_random
        .fill(&mut buf)
        .map_err(|_| {
            StreamUploadError::Io("the OS random number generator is unavailable".to_owned())
        })?;
    Ok(to_hex(&buf))
}

async fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StreamUploadError> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| StreamUploadError::Io(format!("parse {}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error("read", path, &error)),
    }
}

/// Write-then-rename so a crash never leaves a torn record.
async fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), StreamUploadError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| StreamUploadError::Io(format!("encode {}: {error}", path.display())))?;
    let staged = path.with_extension("json.tmp");
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|error| io_error("write", &staged, &error))?;
    tokio::fs::rename(&staged, path)
        .await
        .map_err(|error| io_error("write", path, &error))
}

async fn remove_dir_quietly(path: &Path) {
    let _removed = tokio::fs::remove_dir_all(path).await;
}

async fn load_header(
    session: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    read_json::<StreamUploadSession>(&session.join(SESSION_STATE_FILE))
        .await?
        .filter(|header| header.upload_id == upload_id)
        .ok_or_else(|| StreamUploadError::SessionNotFound(upload_id.to_owned()))
}

async fn load_full(
    session: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    let mut header = load_header(session, upload_id).await?;
    let parts = session.join(PARTS_DIR);
    let mut entries = tokio::fs::read_dir(&parts)
        .await
        .map_err(|error| io_error("read", &parts, &error))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| io_error("read", &parts, &error))?
    {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some(file) = read_json::<StagedStreamFile>(&path).await?
        {
            header.files.insert(file.rel_path.clone(), file);
        }
    }
    Ok(header)
}

/// Session header only (`files` empty): enough for ACL checks on every request.
pub(crate) async fn load_stream_session_header(
    staging_root: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    load_header(&session, upload_id).await
}

/// Session header plus every file record.
pub(crate) async fn load_stream_session(
    staging_root: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let _guard = lock_key(session_lock_key(&session)).await;
    load_full(&session, upload_id).await
}

/// A session is ready to finalize once it has at least one file and every file is complete.
pub(crate) fn ensure_stream_session_complete(
    session: &StreamUploadSession,
) -> Result<(), StreamUploadError> {
    if session.files.is_empty() {
        return Err(StreamUploadError::EmptyUpload);
    }
    match session.files.values().find(|file| !file.complete) {
        Some(file) => Err(StreamUploadError::IncompleteFile {
            path: file.rel_path.clone(),
            received: file.received_bytes,
            expected: file.expected_size,
        }),
        None => Ok(()),
    }
}

/// Create a streaming session with a fresh `upload_id`, purging sessions idle for over an hour.
///
/// The session is assembled under a dot-prefixed temporary name (never a valid `upload_id`, so
/// purging ignores it) and renamed into place, so it never appears without its header.
pub(crate) async fn create_stream_session(
    staging_root: &Path,
    request: NewStreamSession,
    now_ms: u64,
) -> Result<StreamUploadSession, StreamUploadError> {
    purge_stale_stream_sessions(staging_root, now_ms, STREAM_STALE_SESSION_MS).await;
    let upload_id = new_upload_id()?;
    let session = session_dir(staging_root, &upload_id)?;
    let building = staging_root.join(format!(".new-{upload_id}"));
    let header = StreamUploadSession {
        upload_id,
        repo_id: request.repo_id,
        init_git: request.init_git,
        auto_sync_interval_seconds: request.auto_sync_interval_seconds,
        sync_deps: request.sync_deps,
        created_ms: now_ms,
        updated_ms: now_ms,
        file_count: 0,
        reserved_bytes: 0,
        files: BTreeMap::new(),
    };
    let parts = building.join(PARTS_DIR);
    let built = async {
        tokio::fs::create_dir_all(&parts)
            .await
            .map_err(|error| io_error("create", &parts, &error))?;
        write_json(&building.join(SESSION_STATE_FILE), &header).await?;
        tokio::fs::rename(&building, &session)
            .await
            .map_err(|error| io_error("create", &session, &error))
    }
    .await;
    if let Err(error) = built {
        remove_dir_quietly(&building).await;
        return Err(error);
    }
    Ok(header)
}

/// Best-effort removal of sessions whose header is at least `max_age_ms` older than `now_ms`
/// (a session directory without a readable header counts as stale). Only directories named like
/// an `upload_id` are touched.
pub(crate) async fn purge_stale_stream_sessions(
    staging_root: &Path,
    now_ms: u64,
    max_age_ms: u64,
) -> usize {
    let Ok(mut entries) = tokio::fs::read_dir(staging_root).await else {
        return 0;
    };
    let mut removed = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let is_session = entry
            .file_name()
            .to_str()
            .is_some_and(|name| validate_upload_id(name).is_ok());
        if !is_session || !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let updated_ms = read_json::<StreamUploadSession>(&path.join(SESSION_STATE_FILE))
            .await
            .ok()
            .flatten()
            .map_or(0, |header| header.updated_ms);
        if now_ms.saturating_sub(updated_ms) >= max_age_ms {
            let _guard = lock_key(session_lock_key(&path)).await;
            remove_dir_quietly(&path).await;
            removed += 1;
        }
    }
    removed
}

/// Delete a streaming session and every staged part; returns whether it existed.
pub(crate) async fn abort_stream_session(
    staging_root: &Path,
    upload_id: &str,
) -> Result<bool, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let _guard = lock_key(session_lock_key(&session)).await;
    let existed = tokio::fs::symlink_metadata(&session).await.is_ok();
    remove_dir_quietly(&session).await;
    Ok(existed)
}

/// Append one raw chunk to a file of a streaming session and return the file's new state.
///
/// Chunks of one file are serialized and must arrive in order (`offset == received_bytes`);
/// chunks of different files proceed concurrently. When the file reaches its declared size it is
/// streamed into `blobs`, classified (binary sniff, MIME type) and its `.part` deleted.
pub(crate) async fn append_stream_chunk(
    staging_root: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    chunk: StreamChunk<'_>,
    now_ms: u64,
) -> Result<StagedStreamFile, StreamUploadError> {
    append_chunk_with_limits(
        staging_root,
        blobs,
        upload_id,
        chunk,
        now_ms,
        StreamLimits::DEFAULT,
    )
    .await
}

async fn append_chunk_with_limits(
    staging_root: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    chunk: StreamChunk<'_>,
    now_ms: u64,
    limits: StreamLimits,
) -> Result<StagedStreamFile, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let rel_path = normalize_stream_path(chunk.path)?;
    let declared_sha256 = chunk.sha256.map(normalize_sha256).transpose()?;
    let chunk_len = u64::try_from(chunk.bytes.len())
        .map_err(|_| StreamUploadError::Io("chunk length exceeds u64".to_owned()))?;
    let key = path_key(&rel_path);
    let _file_guard = lock_key(format!("stream-file:{}#{key}", session.display())).await;

    let declaration = FileDeclaration {
        rel_path: &rel_path,
        key: &key,
        total: chunk.total,
    };
    let mut file = declare_file(&session, upload_id, declaration, now_ms, limits).await?;
    if file.complete {
        return Err(StreamUploadError::AlreadyComplete(rel_path));
    }
    if chunk.offset != file.received_bytes {
        return Err(StreamUploadError::OffsetMismatch {
            path: rel_path,
            expected: file.received_bytes,
            received: chunk.offset,
        });
    }
    let end = chunk.offset.saturating_add(chunk_len);
    if end > file.expected_size {
        return Err(StreamUploadError::SizeOverflow {
            path: rel_path,
            expected_size: file.expected_size,
            end,
        });
    }
    if chunk.final_chunk && end != file.expected_size {
        return Err(StreamUploadError::SizeMismatch {
            path: rel_path,
            expected: file.expected_size,
            actual: end,
        });
    }
    if declared_sha256.is_some() {
        file.declared_sha256 = declared_sha256;
    }

    let parts = session.join(PARTS_DIR);
    let part = parts.join(format!("{key}.part"));
    let record = parts.join(format!("{key}.json"));
    write_part(&part, chunk.offset, chunk.bytes).await?;
    file.received_bytes = end;
    // The last chunk creates a blob reference: put / dedup the blob and record it under a GC
    // lease, so no sweep runs between the store answering and the `complete` record landing.
    let lease = if end == file.expected_size {
        Some(blobs.gate.lease().await)
    } else {
        None
    };
    let completed = if lease.is_some() {
        complete_file(&blobs.store, &part, &mut file).await
    } else {
        Ok(())
    };
    if matches!(completed, Err(StreamUploadError::ChecksumMismatch { .. })) {
        // The staged bytes are corrupt: restart this file from offset 0.
        file.received_bytes = 0;
        file.declared_sha256 = None;
        let _removed = tokio::fs::remove_file(&part).await;
    }
    write_json(&record, &file).await?;
    drop(lease);
    completed?;
    if file.complete {
        // Only after the record says `complete`: a crash in between can never resurrect an
        // empty `.part` for a file that still needs its bytes.
        let _removed = tokio::fs::remove_file(&part).await;
    }
    Ok(file)
}

/// The file a chunk addresses.
#[derive(Debug, Clone, Copy)]
struct FileDeclaration<'a> {
    rel_path: &'a str,
    key: &'a str,
    total: u64,
}

/// Under the session lock: load (or declare, enforcing every cap) the file record and bump the
/// session's `updated_ms`. The caller holds the file's lock.
async fn declare_file(
    session: &Path,
    upload_id: &str,
    declaration: FileDeclaration<'_>,
    now_ms: u64,
    limits: StreamLimits,
) -> Result<StagedStreamFile, StreamUploadError> {
    let FileDeclaration {
        rel_path,
        key,
        total,
    } = declaration;
    let _guard = lock_key(session_lock_key(session)).await;
    let mut header = load_header(session, upload_id).await?;
    let record = session.join(PARTS_DIR).join(format!("{key}.json"));
    let file = match read_json::<StagedStreamFile>(&record).await? {
        Some(file) if file.rel_path != rel_path => {
            return Err(StreamUploadError::DuplicatePath(rel_path.to_owned()));
        }
        Some(file) if file.expected_size != total => {
            return Err(StreamUploadError::TotalChanged {
                path: rel_path.to_owned(),
                declared: file.expected_size,
                received: total,
            });
        }
        Some(file) => file,
        None => {
            if total > limits.per_file_bytes {
                return Err(StreamUploadError::FileTooLarge {
                    path: rel_path.to_owned(),
                    bytes: total,
                });
            }
            let file_count = header.file_count.saturating_add(1);
            if file_count > limits.files {
                return Err(StreamUploadError::TooManyFiles(file_count));
            }
            let reserved_bytes = header.reserved_bytes.saturating_add(total);
            if reserved_bytes > limits.session_bytes {
                return Err(StreamUploadError::TotalTooLarge(reserved_bytes));
            }
            header.file_count = file_count;
            header.reserved_bytes = reserved_bytes;
            let file = StagedStreamFile {
                rel_path: rel_path.to_owned(),
                expected_size: total,
                received_bytes: 0,
                sha256: None,
                complete: false,
                is_binary: false,
                content_type: String::new(),
                declared_sha256: None,
            };
            write_json(&record, &file).await?;
            file
        }
    };
    header.updated_ms = header.updated_ms.max(now_ms);
    write_json(&session.join(SESSION_STATE_FILE), &header).await?;
    Ok(file)
}

/// Write `bytes` at `offset` of `part` (created when missing), dropping any torn tail past
/// `offset` left by an interrupted earlier write. A part shorter than `offset` is never padded.
async fn write_part(part: &Path, offset: u64, bytes: &[u8]) -> Result<(), StreamUploadError> {
    let io = |error: std::io::Error| io_error("write", part, &error);
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(part)
        .await
        .map_err(io)?;
    let len = file.metadata().await.map_err(io)?.len();
    if len < offset {
        return Err(StreamUploadError::Io(format!(
            "staged part {} holds {len} bytes, chunk starts at {offset}",
            part.display()
        )));
    }
    file.set_len(offset).await.map_err(io)?;
    file.seek(SeekFrom::Start(offset)).await.map_err(io)?;
    file.write_all(bytes).await.map_err(io)?;
    file.flush().await.map_err(io)
}

/// Stream a fully received `.part` into the blob store and record its hash, binary flag and MIME
/// type. The caller deletes the `.part` once the record is saved.
async fn complete_file(
    blobs: &AnyBlobStore,
    part: &Path,
    file: &mut StagedStreamFile,
) -> Result<(), StreamUploadError> {
    let is_binary = sniff_binary(part).await?;
    let meta = blobs
        .put_file_from_path(part)
        .await
        .map_err(|error| StreamUploadError::Blob(error.to_string()))?;
    if meta.size_bytes != file.expected_size {
        return Err(StreamUploadError::SizeMismatch {
            path: file.rel_path.clone(),
            expected: file.expected_size,
            actual: meta.size_bytes,
        });
    }
    if let Some(expected) = &file.declared_sha256
        && *expected != meta.sha256
    {
        return Err(StreamUploadError::ChecksumMismatch {
            path: file.rel_path.clone(),
            expected: expected.clone(),
            actual: meta.sha256,
        });
    }
    content_type_for(&file.rel_path, is_binary).clone_into(&mut file.content_type);
    file.is_binary = is_binary;
    file.sha256 = Some(meta.sha256);
    file.complete = true;
    Ok(())
}

/// `true` when the first [`SNIFF_BYTES`] of `path` contain a NUL byte.
async fn sniff_binary(path: &Path) -> Result<bool, StreamUploadError> {
    let io = |error: std::io::Error| io_error("read", path, &error);
    let file = tokio::fs::File::open(path).await.map_err(io)?;
    let mut head = Vec::new();
    file.take(SNIFF_BYTES)
        .read_to_end(&mut head)
        .await
        .map_err(io)?;
    Ok(head.contains(&0))
}

/// MIME type inferred from the file extension (`application/octet-stream` / `text/plain` when
/// unknown, by the binary sniff).
pub(crate) fn content_type_for(rel_path: &str, is_binary: bool) -> &'static str {
    let extension = rel_path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let known = match extension.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("avif") => Some("image/avif"),
        Some("bmp") => Some("image/bmp"),
        Some("ico") => Some("image/x-icon"),
        Some("svg") => Some("image/svg+xml"),
        Some("pdf") => Some("application/pdf"),
        Some("wasm") => Some("application/wasm"),
        Some("zip") => Some("application/zip"),
        Some("gz" | "tgz") => Some("application/gzip"),
        Some("tar") => Some("application/x-tar"),
        Some("json") => Some("application/json"),
        Some("js" | "mjs" | "cjs") => Some("text/javascript"),
        Some("html" | "htm") => Some("text/html"),
        Some("css") => Some("text/css"),
        Some("md") => Some("text/markdown"),
        Some("csv") => Some("text/csv"),
        Some("xml") => Some("application/xml"),
        Some("yaml" | "yml") => Some("application/yaml"),
        Some("toml") => Some("application/toml"),
        Some("mp3") => Some("audio/mpeg"),
        Some("wav") => Some("audio/wav"),
        Some("ogg") => Some("audio/ogg"),
        Some("mp4") => Some("video/mp4"),
        Some("webm") => Some("video/webm"),
        Some("woff") => Some("font/woff"),
        Some("woff2") => Some("font/woff2"),
        Some("ttf") => Some("font/ttf"),
        Some("otf") => Some("font/otf"),
        _ => None,
    };
    known.unwrap_or(if is_binary {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    })
}

/// Materialize a complete session into `checkout_dir`, write `.sace-blobs.json` and optionally
/// `git init` it.
///
/// The session directory is always removed. `checkout_dir` is claimed atomically (failing when it
/// exists) and removed again when materialization fails.
///
/// The whole move of references from the session records to the checkout manifest (including the
/// session's removal) holds a GC lease.
pub(crate) async fn finalize_stream_session(
    staging_root: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    checkout_dir: &Path,
) -> Result<StreamFinalizeSummary, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let guard = lock_key(session_lock_key(&session)).await;
    let lease = blobs.gate.lease().await;
    let result = promote_stream_session(&session, &blobs.store, upload_id, checkout_dir).await;
    remove_dir_quietly(&session).await;
    drop(lease);
    drop(guard);
    result
}

async fn promote_stream_session(
    session: &Path,
    blobs: &AnyBlobStore,
    upload_id: &str,
    checkout_dir: &Path,
) -> Result<StreamFinalizeSummary, StreamUploadError> {
    let loaded = load_full(session, upload_id).await?;
    ensure_stream_session_complete(&loaded)?;
    claim_checkout(checkout_dir).await?;
    let result = materialize_checkout(&loaded, blobs, checkout_dir).await;
    if result.is_err() {
        remove_dir_quietly(checkout_dir).await;
    }
    result
}

/// Create `checkout_dir` (and its parents), failing when it already exists.
async fn claim_checkout(checkout_dir: &Path) -> Result<(), StreamUploadError> {
    if let Some(parent) = checkout_dir.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| io_error("create", parent, &error))?;
    }
    match tokio::fs::create_dir(checkout_dir).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(
            StreamUploadError::DestinationExists(checkout_dir.display().to_string()),
        ),
        Err(error) => Err(io_error("create", checkout_dir, &error)),
    }
}

async fn materialize_checkout(
    session: &StreamUploadSession,
    blobs: &AnyBlobStore,
    checkout_dir: &Path,
) -> Result<StreamFinalizeSummary, StreamUploadError> {
    let mut entries = Vec::new();
    let mut total_bytes: u64 = 0;
    for file in session.files.values() {
        let Some(sha256) = file.sha256.as_deref() else {
            return Err(StreamUploadError::IncompleteFile {
                path: file.rel_path.clone(),
                received: file.received_bytes,
                expected: file.expected_size,
            });
        };
        let rel_path =
            validate_rel_path(&file.rel_path).map_err(|error| from_upload_error(&error))?;
        let dest = checkout_dir.join(rel_path);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| io_error("create", parent, &error))?;
        }
        let written = blobs
            .materialize_to_path(sha256, &dest)
            .await
            .map_err(|error| StreamUploadError::Blob(error.to_string()))?;
        if written != file.expected_size {
            return Err(StreamUploadError::SizeMismatch {
                path: file.rel_path.clone(),
                expected: file.expected_size,
                actual: written,
            });
        }
        total_bytes = total_bytes.saturating_add(written);
        if file.is_binary || file.expected_size >= BLOB_POINTER_MIN_BYTES {
            entries.push(BlobManifestEntry {
                path: file.rel_path.clone(),
                sha256: sha256.to_owned(),
                size_bytes: file.expected_size,
                is_binary: file.is_binary,
                content_type: file.content_type.clone(),
            });
        }
    }
    let blob_entries = entries.len();
    if !entries.is_empty() {
        write_manifest(blobs, entries, checkout_dir).await?;
    }
    if session.init_git {
        let dir = checkout_dir.to_path_buf();
        tokio::task::spawn_blocking(move || initialize_git(&dir))
            .await
            .map_err(|error| StreamUploadError::GitInit(format!("git task stopped: {error}")))??;
    }
    Ok(StreamFinalizeSummary {
        file_count: session.files.len(),
        total_bytes,
        blob_entries,
    })
}

/// Write `.sace-blobs.json` at the checkout root.
async fn write_manifest(
    blobs: &AnyBlobStore,
    entries: Vec<BlobManifestEntry>,
    checkout_dir: &Path,
) -> Result<(), StreamUploadError> {
    let manifest = BlobManifest {
        version: 1,
        backend: blobs.kind().as_str().to_owned(),
        bucket: blobs.bucket().map(str::to_owned),
        entries,
    };
    let path = checkout_dir.join(BLOB_MANIFEST_FILE);
    let mut bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| StreamUploadError::Io(format!("encode {}: {error}", path.display())))?;
    bytes.push(b'\n');
    tokio::fs::write(&path, bytes)
        .await
        .map_err(|error| io_error("write", &path, &error))
}

fn initialize_git(dest_dir: &Path) -> Result<(), StreamUploadError> {
    if run_git(dest_dir, &["init", "-b", "main", "--template="]).is_err() {
        run_git(dest_dir, &["init", "--template="])?;
    }
    run_git(dest_dir, &["add", "-A"])?;
    run_git(
        dest_dir,
        &[
            "-c",
            "user.name=SACE",
            "-c",
            "user.email=sace@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "Initial import from streamed upload",
        ],
    )
}

fn run_git(dest_dir: &Path, args: &[&str]) -> Result<(), StreamUploadError> {
    let output = sace_host::command("git")
        .args(args)
        .current_dir(dest_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .map_err(|error| StreamUploadError::GitInit(format!("git {}: {error}", args.join(" "))))?;
    if output.status.success() {
        return Ok(());
    }
    Err(StreamUploadError::GitInit(format!(
        "git {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use sha2::{Digest, Sha256};

    use super::{
        AnyBlobStore, BLOB_MANIFEST_FILE, BlobManifest, GatedBlobStore, NewStreamSession,
        PARTS_DIR, StagedStreamFile, StreamChunk, StreamLimits, StreamUploadError,
        abort_stream_session, append_chunk_with_limits, append_stream_chunk, content_type_for,
        create_stream_session, finalize_stream_session, load_stream_session,
        load_stream_session_header, normalize_stream_path, purge_stale_stream_sessions,
        stream_session_references, to_hex,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const NOW_MS: u64 = 1_700_000_000_000;
    const MIB: usize = 1024 * 1024;

    fn len(n: usize) -> u64 {
        u64::try_from(n).unwrap_or(u64::MAX)
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> std::io::Result<Self> {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let parent = std::env::temp_dir();
            loop {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = parent.join(format!("sace-upload-stream-{}-{id}", std::process::id()));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Ok(Self(path)),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _removed = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        dir: TestDir,
        staging: PathBuf,
        blobs: GatedBlobStore,
    }

    impl Fixture {
        fn new() -> std::io::Result<Self> {
            let dir = TestDir::new()?;
            let staging = dir.0.join("upload-stream");
            let blobs = GatedBlobStore::new(AnyBlobStore::default_local(&dir.0));
            Ok(Self {
                dir,
                staging,
                blobs,
            })
        }

        fn checkout(&self) -> PathBuf {
            self.dir.0.join("checkouts").join("sample")
        }

        async fn session(&self, init_git: bool) -> Result<String, StreamUploadError> {
            let request = NewStreamSession {
                repo_id: "sample".to_owned(),
                init_git,
                auto_sync_interval_seconds: None,
                sync_deps: false,
            };
            create_stream_session(&self.staging, request, NOW_MS)
                .await
                .map(|session| session.upload_id)
        }

        async fn put(
            &self,
            upload_id: &str,
            path: &str,
            offset: u64,
            total: u64,
            bytes: &[u8],
            final_chunk: bool,
        ) -> Result<StagedStreamFile, StreamUploadError> {
            let chunk = StreamChunk {
                path,
                offset,
                total,
                final_chunk,
                sha256: None,
                bytes,
            };
            append_stream_chunk(&self.staging, &self.blobs, upload_id, chunk, NOW_MS).await
        }

        async fn upload(
            &self,
            upload_id: &str,
            path: &str,
            data: &[u8],
            chunk_size: usize,
        ) -> Result<StagedStreamFile, StreamUploadError> {
            upload_file(
                &self.staging,
                &self.blobs,
                upload_id,
                path,
                data,
                chunk_size,
            )
            .await
        }

        async fn finalize(
            &self,
            upload_id: &str,
        ) -> Result<super::StreamFinalizeSummary, StreamUploadError> {
            finalize_stream_session(&self.staging, &self.blobs, upload_id, &self.checkout()).await
        }

        fn session_dir(&self, upload_id: &str) -> PathBuf {
            self.staging.join(upload_id)
        }
    }

    async fn upload_file(
        staging: &Path,
        blobs: &GatedBlobStore,
        upload_id: &str,
        path: &str,
        data: &[u8],
        chunk_size: usize,
    ) -> Result<StagedStreamFile, StreamUploadError> {
        let total = len(data.len());
        let mut pieces: Vec<&[u8]> = data.chunks(chunk_size).collect();
        if pieces.is_empty() {
            pieces.push(&[]);
        }
        let mut offset = 0;
        let mut last = None;
        for piece in pieces {
            let end = offset + len(piece.len());
            let chunk = StreamChunk {
                path,
                offset,
                total,
                final_chunk: end == total,
                sha256: None,
                bytes: piece,
            };
            last = Some(append_stream_chunk(staging, blobs, upload_id, chunk, NOW_MS).await?);
            offset = end;
        }
        last.ok_or(StreamUploadError::EmptyUpload)
    }

    /// Deterministic printable ASCII (never NUL).
    fn text_bytes(size: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..size)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b'a' + u8::try_from(state % 26).unwrap_or(0)
            })
            .collect()
    }

    fn png_bytes() -> Vec<u8> {
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
        ];
        png.extend((0..=255_u8).cycle().take(4096));
        png
    }

    fn wasm_bytes() -> Vec<u8> {
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        wasm.extend((0..=255_u8).rev().cycle().take(3000));
        wasm
    }

    fn read_manifest(checkout: &Path) -> Result<BlobManifest, Box<dyn std::error::Error>> {
        let bytes = std::fs::read(checkout.join(BLOB_MANIFEST_FILE))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn part_files(session: &Path) -> std::io::Result<usize> {
        Ok(std::fs::read_dir(session.join(PARTS_DIR))?
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "part"))
            .count())
    }

    #[tokio::test]
    async fn streams_multi_chunk_text_file_over_six_mib() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let data = text_bytes(6 * MIB + 12_345, 7);
        let file = fx.upload(&id, "data/big.txt", &data, 2 * MIB).await?;
        assert!(file.complete);
        assert!(!file.is_binary);
        assert_eq!(file.received_bytes, len(data.len()));
        assert_eq!(
            file.sha256.as_deref(),
            Some(to_hex(&Sha256::digest(&data)).as_str())
        );
        assert_eq!(file.content_type, "text/plain; charset=utf-8");
        assert_eq!(
            part_files(&fx.session_dir(&id))?,
            0,
            "completed parts are deleted"
        );

        let summary = fx.finalize(&id).await?;
        assert_eq!(summary.file_count, 1);
        assert_eq!(summary.total_bytes, len(data.len()));
        assert_eq!(summary.blob_entries, 1);
        assert_eq!(std::fs::read(fx.checkout().join("data/big.txt"))?, data);
        let manifest = read_manifest(&fx.checkout())?;
        assert_eq!(manifest.backend, "local");
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].path, "data/big.txt");
        assert!(!manifest.entries[0].is_binary);
        assert!(!fx.session_dir(&id).exists());
        Ok(())
    }

    #[tokio::test]
    async fn preserves_binary_png_and_wasm_and_writes_manifest() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(true).await?;
        let png = png_bytes();
        let wasm = wasm_bytes();
        let source = b"fn main() {}\n".to_vec();
        let logo = fx.upload(&id, "assets/logo.png", &png, 1000).await?;
        assert!(logo.is_binary);
        assert_eq!(logo.content_type, "image/png");
        let module = fx.upload(&id, "pkg\\app.wasm", &wasm, 4096).await?;
        assert!(module.is_binary);
        assert_eq!(module.content_type, "application/wasm");
        fx.upload(&id, "src/main.rs", &source, 4096).await?;

        let summary = fx.finalize(&id).await?;
        assert_eq!(summary.file_count, 3);
        assert_eq!(summary.blob_entries, 2);
        let checkout = fx.checkout();
        assert_eq!(std::fs::read(checkout.join("assets/logo.png"))?, png);
        assert_eq!(std::fs::read(checkout.join("pkg/app.wasm"))?, wasm);
        assert_eq!(std::fs::read(checkout.join("src/main.rs"))?, source);
        let manifest = read_manifest(&checkout)?;
        let entries: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.is_binary,
                    entry.content_type.as_str(),
                )
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("assets/logo.png", true, "image/png"),
                ("pkg/app.wasm", true, "application/wasm"),
            ]
        );
        assert_eq!(manifest.entries[0].sha256, to_hex(&Sha256::digest(&png)));
        assert_eq!(manifest.bucket, None);
        assert!(checkout.join(".git/HEAD").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn records_large_lockfile_over_three_mib_in_manifest() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let lockfile = text_bytes(3 * MIB + 512, 11);
        fx.upload(&id, "package-lock.json", &lockfile, 2 * MIB)
            .await?;
        fx.upload(&id, "package.json", b"{\"name\":\"demo\"}", 1024)
            .await?;

        let summary = fx.finalize(&id).await?;
        assert_eq!(summary.blob_entries, 1);
        assert_eq!(
            std::fs::read(fx.checkout().join("package-lock.json"))?,
            lockfile
        );
        let manifest = read_manifest(&fx.checkout())?;
        assert_eq!(manifest.entries.len(), 1);
        let entry = &manifest.entries[0];
        assert_eq!(entry.path, "package-lock.json");
        assert_eq!(entry.size_bytes, len(lockfile.len()));
        assert!(!entry.is_binary);
        assert_eq!(entry.content_type, "application/json");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn streams_different_files_concurrently() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let files: Vec<(String, Vec<u8>)> = (0..8_u64)
            .map(|index| {
                let size = 200_000 + usize::try_from(index).unwrap_or(0) * 7_919;
                (
                    format!("dir{index}/file{index}.txt"),
                    text_bytes(size, index + 1),
                )
            })
            .collect();
        let mut tasks = Vec::new();
        for (path, data) in files.clone() {
            let staging = fx.staging.clone();
            let blobs = fx.blobs.clone();
            let upload_id = id.clone();
            tasks.push(tokio::spawn(async move {
                upload_file(&staging, &blobs, &upload_id, &path, &data, 64 * 1024).await
            }));
        }
        for task in tasks {
            assert!(task.await??.complete);
        }
        let session = load_stream_session(&fx.staging, &id).await?;
        assert_eq!(session.files.len(), files.len());
        assert!(session.files.values().all(|file| file.complete));

        let summary = fx.finalize(&id).await?;
        assert_eq!(summary.file_count, files.len());
        for (path, data) in &files {
            assert_eq!(&std::fs::read(fx.checkout().join(path))?, data, "{path}");
        }
        assert!(!fx.checkout().join(BLOB_MANIFEST_FILE).exists());
        Ok(())
    }

    #[tokio::test]
    async fn zero_byte_files_complete_and_materialize() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let file = fx.put(&id, "empty/.gitkeep", 0, 0, &[], true).await?;
        assert!(file.complete);
        assert!(!file.is_binary);
        fx.finalize(&id).await?;
        assert_eq!(std::fs::read(fx.checkout().join("empty/.gitkeep"))?, b"");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_traversal_and_reserved_paths() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        for path in [
            "../etc/passwd",
            "/abs/file",
            "\\\\host\\share",
            "a/../b",
            "./x",
            ".git/config",
            "dir/.GIT/HEAD",
            "C:\\evil",
            "",
            "bad\u{0}name",
        ] {
            assert!(
                matches!(
                    fx.put(&id, path, 0, 1, b"x", true).await,
                    Err(StreamUploadError::InvalidPath(_))
                ),
                "{path:?}"
            );
        }
        for path in [".sace-blobs.json", ".SACE-BLOBS.JSON"] {
            assert!(matches!(
                fx.put(&id, path, 0, 1, b"x", true).await,
                Err(StreamUploadError::ReservedPath(_))
            ));
        }
        assert!(
            load_stream_session(&fx.staging, &id)
                .await?
                .files
                .is_empty()
        );
        assert_eq!(part_files(&fx.session_dir(&id))?, 0);
        assert_eq!(normalize_stream_path("src\\\\lib.rs")?, "src/lib.rs");
        assert_eq!(
            normalize_stream_path("nested/.sace-blobs.json")?,
            "nested/.sace-blobs.json"
        );
        Ok(())
    }

    #[tokio::test]
    async fn enforces_offsets_sizes_and_totals() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let path = "a.bin";
        assert_eq!(
            fx.put(&id, path, 5, 10, b"x", false).await,
            Err(StreamUploadError::OffsetMismatch {
                path: path.to_owned(),
                expected: 0,
                received: 5
            })
        );
        assert_eq!(
            fx.put(&id, path, 0, 10, b"0123", false)
                .await?
                .received_bytes,
            4
        );
        assert_eq!(
            fx.put(&id, path, 0, 10, b"0123", false).await,
            Err(StreamUploadError::OffsetMismatch {
                path: path.to_owned(),
                expected: 4,
                received: 0
            })
        );
        assert_eq!(
            fx.put(&id, path, 4, 12, b"45", false).await,
            Err(StreamUploadError::TotalChanged {
                path: path.to_owned(),
                declared: 10,
                received: 12
            })
        );
        assert_eq!(
            fx.put(&id, path, 4, 10, b"4567890", false).await,
            Err(StreamUploadError::SizeOverflow {
                path: path.to_owned(),
                expected_size: 10,
                end: 11
            })
        );
        assert_eq!(
            fx.put(&id, path, 4, 10, b"456", true).await,
            Err(StreamUploadError::SizeMismatch {
                path: path.to_owned(),
                expected: 10,
                actual: 7
            })
        );
        assert_eq!(
            fx.put(&id, "A.BIN", 0, 10, b"x", false).await,
            Err(StreamUploadError::DuplicatePath("A.BIN".to_owned()))
        );
        let session = load_stream_session(&fx.staging, &id).await?;
        assert_eq!(session.files.len(), 1);
        assert_eq!(
            session.files[path].received_bytes, 4,
            "rejected chunks wrote nothing"
        );
        assert_eq!(session.file_count, 1);
        assert_eq!(session.reserved_bytes, 10);
        Ok(())
    }

    #[tokio::test]
    async fn completes_file_and_refuses_further_chunks() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        fx.put(&id, "a.bin", 0, 10, b"0123", false).await?;
        let file = fx.put(&id, "a.bin", 4, 10, b"456789", true).await?;
        assert!(file.complete);
        assert_eq!(
            file.sha256.as_deref(),
            Some(to_hex(&Sha256::digest(b"0123456789")).as_str())
        );
        assert_eq!(
            fx.put(&id, "a.bin", 10, 10, b"", true).await,
            Err(StreamUploadError::AlreadyComplete("a.bin".to_owned()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn verifies_client_checksum_and_restarts_corrupt_file() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let data = b"hello streamed world";
        let total = len(data.len());
        let wrong = "0".repeat(64);
        let put = |sha256: Option<String>| {
            let staging = fx.staging.clone();
            let blobs = fx.blobs.clone();
            let id = id.clone();
            async move {
                let chunk = StreamChunk {
                    path: "greeting.txt",
                    offset: 0,
                    total,
                    final_chunk: true,
                    sha256: sha256.as_deref(),
                    bytes: data,
                };
                append_stream_chunk(&staging, &blobs, &id, chunk, NOW_MS).await
            }
        };
        assert!(matches!(
            put(Some("xyz".to_owned())).await,
            Err(StreamUploadError::InvalidChecksum(_))
        ));
        assert!(matches!(
            put(Some(wrong)).await,
            Err(StreamUploadError::ChecksumMismatch { .. })
        ));
        let session = load_stream_session(&fx.staging, &id).await?;
        assert_eq!(
            session.files["greeting.txt"].received_bytes, 0,
            "corrupt file restarts"
        );
        assert!(!session.files["greeting.txt"].complete);

        let expected = to_hex(&Sha256::digest(data));
        let file = put(Some(expected.to_ascii_uppercase())).await?;
        assert!(file.complete);
        assert_eq!(file.sha256, Some(expected));
        Ok(())
    }

    #[tokio::test]
    async fn enforces_declaration_limits() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let limits = StreamLimits {
            per_file_bytes: 8,
            session_bytes: 12,
            files: 2,
        };
        let declare = |path: &'static str, total: u64| {
            let staging = fx.staging.clone();
            let blobs = fx.blobs.clone();
            let id = id.clone();
            async move {
                let chunk = StreamChunk {
                    path,
                    offset: 0,
                    total,
                    final_chunk: false,
                    sha256: None,
                    bytes: &[],
                };
                append_chunk_with_limits(&staging, &blobs, &id, chunk, NOW_MS, limits).await
            }
        };
        assert_eq!(
            declare("a.bin", 9).await,
            Err(StreamUploadError::FileTooLarge {
                path: "a.bin".to_owned(),
                bytes: 9
            })
        );
        declare("a.bin", 8).await?;
        assert_eq!(
            declare("b.bin", 5).await,
            Err(StreamUploadError::TotalTooLarge(13))
        );
        declare("b.bin", 4).await?;
        assert_eq!(
            declare("c.bin", 0).await,
            Err(StreamUploadError::TooManyFiles(3))
        );
        let header = load_stream_session_header(&fx.staging, &id).await?;
        assert_eq!((header.file_count, header.reserved_bytes), (2, 12));
        Ok(())
    }

    #[tokio::test]
    async fn abort_removes_session_and_staged_parts() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        fx.put(&id, "big.bin", 0, 100, &[0; 40], false).await?;
        assert_eq!(part_files(&fx.session_dir(&id))?, 1);

        assert!(abort_stream_session(&fx.staging, &id).await?);
        assert!(!fx.session_dir(&id).exists());
        assert!(!abort_stream_session(&fx.staging, &id).await?);
        assert_eq!(
            fx.put(&id, "big.bin", 40, 100, &[0; 60], true).await,
            Err(StreamUploadError::SessionNotFound(id.clone()))
        );
        assert_eq!(
            fx.finalize(&id).await,
            Err(StreamUploadError::SessionNotFound(id.clone()))
        );
        assert!(!fx.checkout().exists());
        Ok(())
    }

    #[tokio::test]
    async fn finalize_rejects_empty_and_incomplete_sessions() -> TestResult {
        let fx = Fixture::new()?;
        let empty = fx.session(false).await?;
        assert_eq!(
            fx.finalize(&empty).await,
            Err(StreamUploadError::EmptyUpload)
        );
        assert!(
            !fx.session_dir(&empty).exists(),
            "failed finalize drops the session"
        );

        let partial = fx.session(false).await?;
        fx.put(&partial, "a.txt", 0, 10, b"abc", false).await?;
        assert_eq!(
            fx.finalize(&partial).await,
            Err(StreamUploadError::IncompleteFile {
                path: "a.txt".to_owned(),
                received: 3,
                expected: 10
            })
        );
        assert!(!fx.checkout().exists());
        assert!(!fx.session_dir(&partial).exists());
        Ok(())
    }

    #[tokio::test]
    async fn finalize_keeps_an_existing_destination() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        fx.upload(&id, "a.txt", b"abc", 16).await?;
        std::fs::create_dir_all(fx.checkout())?;
        std::fs::write(fx.checkout().join("keep.txt"), b"original")?;
        assert_eq!(
            fx.finalize(&id).await,
            Err(StreamUploadError::DestinationExists(
                fx.checkout().display().to_string()
            ))
        );
        assert_eq!(std::fs::read(fx.checkout().join("keep.txt"))?, b"original");
        assert!(!fx.checkout().join("a.txt").exists());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_invalid_upload_ids_without_touching_disk() -> TestResult {
        let fx = Fixture::new()?;
        for id in ["../../etc", "..", "abcdefgh/..", "short"] {
            assert!(matches!(
                fx.put(id, "a.txt", 0, 1, b"x", true).await,
                Err(StreamUploadError::InvalidUploadId(_))
            ));
            assert!(matches!(
                abort_stream_session(&fx.staging, id).await,
                Err(StreamUploadError::InvalidUploadId(_))
            ));
            assert!(matches!(
                fx.finalize(id).await,
                Err(StreamUploadError::InvalidUploadId(_))
            ));
        }
        assert!(!fx.staging.exists());
        assert!(!fx.checkout().exists());
        Ok(())
    }

    #[tokio::test]
    async fn purges_only_stale_sessions() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        let unrelated = fx.staging.join(".new-inflight");
        std::fs::create_dir_all(&unrelated)?;
        let hour = 60 * 60 * 1000;
        assert_eq!(
            purge_stale_stream_sessions(&fx.staging, NOW_MS + hour / 2, hour).await,
            0
        );
        assert!(fx.session_dir(&id).is_dir());
        assert_eq!(
            purge_stale_stream_sessions(&fx.staging, NOW_MS + hour, hour).await,
            1
        );
        assert!(!fx.session_dir(&id).exists());
        assert!(unrelated.is_dir());
        Ok(())
    }

    #[test]
    fn infers_content_types() {
        assert_eq!(content_type_for("a/b/Logo.PNG", true), "image/png");
        assert_eq!(content_type_for("app.wasm", true), "application/wasm");
        assert_eq!(
            content_type_for("package-lock.json", false),
            "application/json"
        );
        assert_eq!(content_type_for("blob", true), "application/octet-stream");
        assert_eq!(
            content_type_for("src/lib.rs", false),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            content_type_for(".dir.d/Makefile", false),
            "text/plain; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn completed_records_are_blob_references_until_the_session_ends() -> TestResult {
        let fx = Fixture::new()?;
        assert!(stream_session_references(&fx.staging).await?.is_empty());
        let id = fx.session(false).await?;
        fx.put(&id, "assets/partial.bin", 0, 8, b"\0\x01", false)
            .await?;
        assert!(
            stream_session_references(&fx.staging).await?.is_empty(),
            "an incomplete file references nothing"
        );
        let done = fx.upload(&id, "assets/done.bin", b"\0done", 4).await?;
        let sha = done.sha256.clone().ok_or("completed file has a hash")?;
        assert_eq!(
            stream_session_references(&fx.staging).await?,
            std::collections::BTreeSet::from([sha.clone()])
        );

        // A corrupt record fails closed.
        let bad = fx.session_dir(&id).join(PARTS_DIR).join("corrupt.json");
        std::fs::write(&bad, b"{ not json")?;
        assert!(stream_session_references(&fx.staging).await.is_err());
        std::fs::remove_file(&bad)?;

        abort_stream_session(&fx.staging, &id).await?;
        assert!(stream_session_references(&fx.staging).await?.is_empty());
        Ok(())
    }

    /// The final chunk (blob put/dedup + `complete` record) and finalization wait for a running
    /// sweep: they lease the GC gate.
    #[tokio::test]
    async fn completing_and_finalizing_wait_for_a_running_sweep() -> TestResult {
        let fx = Fixture::new()?;
        let id = fx.session(false).await?;
        fx.put(&id, "a.bin", 0, 4, b"\0a", false).await?;

        let exclusive = fx.blobs.gate.exclusive().await;
        // A non-final chunk needs no lease.
        fx.put(&id, "a.bin", 2, 4, b"b", false).await?;
        let finishing = {
            let (staging, blobs, id) = (fx.staging.clone(), fx.blobs.clone(), id.clone());
            tokio::spawn(async move {
                let chunk = StreamChunk {
                    path: "a.bin",
                    offset: 3,
                    total: 4,
                    final_chunk: true,
                    sha256: None,
                    bytes: b"c",
                };
                append_stream_chunk(&staging, &blobs, &id, chunk, NOW_MS).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!finishing.is_finished(), "final chunk ran during a sweep");
        assert!(stream_session_references(&fx.staging).await?.is_empty());
        drop(exclusive);
        let file = finishing.await??;
        assert!(file.complete);

        let exclusive = fx.blobs.gate.exclusive().await;
        let finalizing = {
            let (staging, blobs, id, checkout) = (
                fx.staging.clone(),
                fx.blobs.clone(),
                id.clone(),
                fx.checkout(),
            );
            tokio::spawn(
                async move { finalize_stream_session(&staging, &blobs, &id, &checkout).await },
            )
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!finalizing.is_finished(), "finalize ran during a sweep");
        assert!(!fx.checkout().exists());
        drop(exclusive);
        finalizing.await??;
        assert_eq!(std::fs::read(fx.checkout().join("a.bin"))?, b"\0abc");
        Ok(())
    }
}
