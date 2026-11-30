//! VM-local `run_tests` delta bundles: ship ONLY the `O(k)` changed / added / deleted projected
//! files between two snapshots (or a tx base and its staged overlay) to a VM, and apply them there
//! safely (`GET /v1/repos/{repo}/snapshots/{target}/delta?base={base}`,
//! `GET /v1/repos/{repo}/tx/{tx_id}/delta`).

use crate::AppState;
use crate::auth::{AgentClaims, AuthAgent, Role, TokenStore};
use axum::extract::{Extension, FromRef, Path as UrlPath, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use sace_engine::slice::{MemberIndex, text_changed_indexed};
use sace_engine::{ContainerOps, LanguageAdapter, ObjectStore, StoreError, apply_overlay_full};
use sace_model::{ContainerId, SymbolId, SymbolVersion, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// One projected file in a delta bundle shipped to a VM for local test execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaFile {
    /// Repo-relative path (`/`-separated, never absolute, never containing `..`).
    pub path: String,
    /// Lowercase hex SHA-256 of `content`'s UTF-8 bytes.
    pub sha256: String,
    /// Full projected file text.
    pub content: String,
}

/// Minimal `O(k)` delta payload for a transaction or snapshot pair.
///
/// `files_written` and `files_deleted` are sorted by path and disjoint; `etag` is the SHA-256 of
/// every other field (see [`DeltaBundle::compute_etag`]) and doubles as the HTTP `ETag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaBundle {
    pub base_snapshot_id: String,
    pub target_snapshot_id: String,
    pub files_written: Vec<DeltaFile>,
    pub files_deleted: Vec<String>,
    pub etag: String,
}

/// Mount VM delta bundle routes.
///
/// Empty until `AppState` can resolve a [`DeltaBackend`] (repo stores + adapters in `registry`,
/// staged txs in `tx_store`; authentication already comes from `auth::AuthAgent`);
/// `build_router` then merges [`routes_with`]. Mounting it earlier would answer every request
/// with a 500.
pub fn routes() -> Router<AppState> {
    Router::new()
}

impl DeltaBundle {
    /// Build a bundle and stamp its `etag`.
    pub fn new(
        base_snapshot_id: impl Into<String>,
        target_snapshot_id: impl Into<String>,
        files_written: Vec<DeltaFile>,
        files_deleted: Vec<String>,
    ) -> Self {
        let mut bundle = Self {
            base_snapshot_id: base_snapshot_id.into(),
            target_snapshot_id: target_snapshot_id.into(),
            files_written,
            files_deleted,
            etag: String::new(),
        };
        bundle.etag = bundle.compute_etag();
        bundle
    }

    /// SHA-256 over a length-prefixed canonical encoding of every field except `etag` (file
    /// contents are covered through their `sha256`, which `apply_delta_to_dir` re-verifies).
    pub fn compute_etag(&self) -> String {
        fn field(buf: &mut String, value: &str) {
            buf.push_str(&value.len().to_string());
            buf.push(':');
            buf.push_str(value);
        }
        let mut buf = String::from("sace-delta-v1\n");
        field(&mut buf, &self.base_snapshot_id);
        field(&mut buf, &self.target_snapshot_id);
        for f in &self.files_written {
            buf.push('W');
            field(&mut buf, &f.path);
            field(&mut buf, &f.sha256);
        }
        for path in &self.files_deleted {
            buf.push('D');
            field(&mut buf, path);
        }
        sha256_hex(buf.as_bytes())
    }

    /// No file to write or delete.
    pub fn is_empty(&self) -> bool {
        self.files_written.is_empty() && self.files_deleted.is_empty()
    }
}

/// What [`apply_delta_to_dir`] did to the VM-side directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyDeltaReport {
    pub etag: String,
    pub files_written: usize,
    pub files_deleted: usize,
    /// `files_deleted` entries that were already absent (re-applying a bundle is idempotent).
    pub files_already_absent: usize,
    pub bytes_written: u64,
}

/// Failure computing, serving or applying a delta bundle.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeltaError {
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("repository not found: {0}")]
    RepoNotFound(String),
    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),
    #[error("transaction not found: {0}")]
    TxNotFound(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("projection of container `{container}` failed: {message}")]
    Projection { container: String, message: String },
    #[error("unsafe delta path `{path}`: {reason}")]
    UnsafePath { path: String, reason: String },
    #[error("delta path `{0}` is listed more than once")]
    DuplicatePath(String),
    #[error("sha256 mismatch for `{path}`: expected {expected}, got {actual}")]
    DigestMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("bundle etag mismatch: bundle says {expected}, content hashes to {actual}")]
    EtagMismatch { expected: String, actual: String },
    #[error("i/o error on `{path}`: {message}")]
    Io { path: String, message: String },
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<StoreError> for DeltaError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::SnapshotNotFound(id) => Self::SnapshotNotFound(id),
            other => Self::Store(other.to_string()),
        }
    }
}

impl DeltaError {
    /// HTTP status this error maps to.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::BadRequest(_)
            | Self::UnsafePath { .. }
            | Self::DuplicatePath(_)
            | Self::DigestMismatch { .. }
            | Self::EtagMismatch { .. } => StatusCode::BAD_REQUEST,
            Self::RepoNotFound(_) | Self::SnapshotNotFound(_) | Self::TxNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            Self::Store(_) | Self::Projection { .. } | Self::Io { .. } | Self::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    /// Stable machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Forbidden(_) => "forbidden",
            Self::BadRequest(_) => "bad_request",
            Self::RepoNotFound(_) => "repo_not_found",
            Self::SnapshotNotFound(_) => "snapshot_not_found",
            Self::TxNotFound(_) => "tx_not_found",
            Self::Store(_) => "store_error",
            Self::Projection { .. } => "projection_failed",
            Self::UnsafePath { .. } => "unsafe_path",
            Self::DuplicatePath(_) => "duplicate_path",
            Self::DigestMismatch { .. } => "digest_mismatch",
            Self::EtagMismatch { .. } => "etag_mismatch",
            Self::Io { .. } => "io_error",
            Self::Internal(_) => "internal",
        }
    }
}

impl IntoResponse for DeltaError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = serde_json::json!({
            "ok": false,
            "error": { "code": self.code(), "message": self.to_string() },
        });
        (status, Json(body)).into_response()
    }
}

/// Delta between two committed snapshots: ONLY the files whose projected text differs.
///
/// `O(k)`: when the store bounds the changed containers from its delta chain
/// (`ObjectStore::changed_containers_between`), only those `k` containers (plus their dependency
/// closure) are loaded, re-checked with `text_changed_indexed` (the bound is a superset) and
/// projected; otherwise both snapshots are diffed in full.
pub fn compute_snapshot_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_snapshot_id: &str,
    target_snapshot_id: &str,
) -> Result<DeltaBundle, DeltaError> {
    for id in [base_snapshot_id, target_snapshot_id] {
        if !store.has_snapshot(id) {
            return Err(DeltaError::SnapshotNotFound(id.to_string()));
        }
    }
    if base_snapshot_id == target_snapshot_id {
        return Ok(DeltaBundle::new(
            base_snapshot_id,
            target_snapshot_id,
            Vec::new(),
            Vec::new(),
        ));
    }
    let candidates = store.changed_containers_between(base_snapshot_id, target_snapshot_id)?;
    let (base, target) = match &candidates {
        Some(c) => (
            store.get_closure_snapshot(base_snapshot_id, c)?,
            store.get_closure_snapshot(target_snapshot_id, c)?,
        ),
        None => (
            store.get_snapshot(base_snapshot_id)?,
            store.get_snapshot(target_snapshot_id)?,
        ),
    };
    let base_idx = MemberIndex::new(&base);
    let target_idx = MemberIndex::new(&target);
    let changed = text_changed_indexed(&base_idx, &target_idx, candidates.as_ref());
    let (written, deleted) = diff_projections(adapter, &base_idx, &target_idx, &changed)?;
    Ok(DeltaBundle::new(
        base_snapshot_id,
        target_snapshot_id,
        written,
        deleted,
    ))
}

/// Delta between an open transaction's base snapshot and its staged overlay: ONLY the files of
/// containers the tx touches (staged symbols at both their base and staged container, created /
/// updated / deleted containers) or whose rendered references it changes (containers of the
/// base-snapshot callers of every staged symbol and of every member of a touched container),
/// built on the `O(k)` closure of those containers.
///
/// `target_snapshot_id` is `tx-overlay:<id>`, the content id of the staged closure overlay (equal
/// staged states yield equal ids, hence equal `etag`s).
pub fn compute_tx_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx_base_snapshot_id: &str,
    staged_writes: &BTreeMap<SymbolId, SymbolVersion>,
    staged_containers: ContainerOps<'_>,
) -> Result<DeltaBundle, DeltaError> {
    if !store.has_snapshot(tx_base_snapshot_id) {
        return Err(DeltaError::SnapshotNotFound(
            tx_base_snapshot_id.to_string(),
        ));
    }
    let op_touched = staged_containers.touched();
    let mut seeds: BTreeSet<ContainerId> = op_touched.clone();
    seeds.extend(staged_writes.values().map(|sv| sv.container_id.clone()));
    let written_ids: BTreeSet<SymbolId> = staged_writes.keys().cloned().collect();
    for sv in store
        .get_symbols_in_snapshot(tx_base_snapshot_id, &written_ids)?
        .values()
    {
        seeds.insert(sv.container_id.clone());
    }
    // A projection also renders what its members reference elsewhere (name, namespace,
    // liveness, container path), so containers calling a staged symbol, or any member of a
    // created / updated / deleted container, can change text without being written. Seed their
    // containers too (the same caller closure the staged `run_tests` delta projects).
    let mut referenced = written_ids;
    for ctr in store
        .get_containers_in_snapshot(tx_base_snapshot_id, &op_touched)?
        .values()
    {
        referenced.extend(ctr.members.iter().cloned());
    }
    let mut callers: BTreeSet<SymbolId> = BTreeSet::new();
    for sid in &referenced {
        callers.extend(store.reverse_callers_in_snapshot(tx_base_snapshot_id, sid)?);
    }
    for sv in store
        .get_symbols_in_snapshot(tx_base_snapshot_id, &callers)?
        .values()
    {
        seeds.insert(sv.container_id.clone());
    }
    if seeds.is_empty() {
        return Ok(DeltaBundle::new(
            tx_base_snapshot_id,
            tx_base_snapshot_id,
            Vec::new(),
            Vec::new(),
        ));
    }
    let base = store.get_closure_snapshot(tx_base_snapshot_id, &seeds)?;
    let overlay = apply_overlay_full(
        &base,
        staged_writes,
        &BTreeMap::new(),
        staged_containers,
        &BTreeSet::new(),
        0,
        None,
    );
    let base_idx = MemberIndex::new(&base);
    let overlay_idx = MemberIndex::new(&overlay);
    let changed = text_changed_indexed(&base_idx, &overlay_idx, Some(&seeds));
    let (written, deleted) = diff_projections(adapter, &base_idx, &overlay_idx, &changed)?;
    Ok(DeltaBundle::new(
        tx_base_snapshot_id,
        format!("tx-overlay:{}", overlay.snapshot_id),
        written,
        deleted,
    ))
}

/// Project `changed` on both sides: a target file is written unless its text is identical at
/// base; a base file is deleted only when no target file of the same path exists (so a moved
/// container's old path survives when another container now writes it, and no path is ever both
/// written and deleted).
fn diff_projections(
    adapter: &dyn LanguageAdapter,
    base: &MemberIndex<'_>,
    target: &MemberIndex<'_>,
    changed: &BTreeSet<ContainerId>,
) -> Result<(Vec<DeltaFile>, Vec<String>), DeltaError> {
    let mut old: BTreeMap<String, String> = BTreeMap::new();
    let mut new: BTreeMap<String, String> = BTreeMap::new();
    for cid in changed {
        project_files(adapter, base, cid, &mut old)?;
        project_files(adapter, target, cid, &mut new)?;
    }
    let deleted: Vec<String> = old
        .keys()
        .filter(|path| !new.contains_key(*path))
        .cloned()
        .collect();
    let written: Vec<DeltaFile> = new
        .into_iter()
        .filter(|(path, content)| old.get(path) != Some(content))
        .map(|(path, content)| DeltaFile {
            sha256: sha256_hex(content.as_bytes()),
            path,
            content,
        })
        .collect();
    Ok((written, deleted))
}

/// Add `cid`'s projected files to `out` (nothing when `cid` is absent from `index`).
fn project_files(
    adapter: &dyn LanguageAdapter,
    index: &MemberIndex<'_>,
    cid: &ContainerId,
    out: &mut BTreeMap<String, String>,
) -> Result<(), DeltaError> {
    if !index.snapshot.containers.contains_key(cid) {
        return Ok(());
    }
    let projected = index
        .project(adapter, cid)
        .map_err(|message| DeltaError::Projection {
            container: cid.clone(),
            message,
        })?;
    out.extend(projected.files);
    Ok(())
}

/// Safe VM-side applicator.
///
/// Validates EVERYTHING before touching disk: the `etag`, every path (relative, no `..` / `.` /
/// absolute / backslash / NUL components, listed once), every `sha256`, and that no existing
/// ancestor directory is a symlink (writing through one would mutate the base checkout). Then it
/// removes `files_deleted` (missing ones are counted, not errors) and writes each file as a fresh
/// inode: a same-directory temp file renamed over the destination, so a hard-linked or symlinked
/// base file is unlinked and never mutated. Each written file is read back and re-verified.
pub fn apply_delta_to_dir(
    bundle: &DeltaBundle,
    target_dir: &Path,
) -> Result<ApplyDeltaReport, DeltaError> {
    let actual = bundle.compute_etag();
    if actual != bundle.etag {
        return Err(DeltaError::EtagMismatch {
            expected: bundle.etag.clone(),
            actual,
        });
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut writes: Vec<(&DeltaFile, PathBuf)> = Vec::with_capacity(bundle.files_written.len());
    for file in &bundle.files_written {
        let rel = validate_relative_path(&file.path)?;
        if !seen.insert(file.path.as_str()) {
            return Err(DeltaError::DuplicatePath(file.path.clone()));
        }
        let digest = sha256_hex(file.content.as_bytes());
        if digest != file.sha256 {
            return Err(DeltaError::DigestMismatch {
                path: file.path.clone(),
                expected: file.sha256.clone(),
                actual: digest,
            });
        }
        ensure_no_symlink_ancestor(target_dir, &rel, &file.path)?;
        writes.push((file, target_dir.join(rel)));
    }
    let mut deletes: Vec<(&str, PathBuf)> = Vec::with_capacity(bundle.files_deleted.len());
    for path in &bundle.files_deleted {
        let rel = validate_relative_path(path)?;
        if !seen.insert(path.as_str()) {
            return Err(DeltaError::DuplicatePath(path.clone()));
        }
        ensure_no_symlink_ancestor(target_dir, &rel, path)?;
        deletes.push((path.as_str(), target_dir.join(rel)));
    }

    let mut report = ApplyDeltaReport {
        etag: bundle.etag.clone(),
        ..ApplyDeltaReport::default()
    };
    for (path, abs) in &deletes {
        match fs::symlink_metadata(abs) {
            Err(e) if e.kind() == ErrorKind::NotFound => report.files_already_absent += 1,
            Err(e) => return Err(io_error(path, &e)),
            Ok(meta) if meta.is_dir() => {
                return Err(DeltaError::Io {
                    path: (*path).to_string(),
                    message: "refusing to delete a directory".to_string(),
                });
            }
            Ok(_) => {
                fs::remove_file(abs).map_err(|e| io_error(path, &e))?;
                report.files_deleted += 1;
            }
        }
    }
    for (file, abs) in &writes {
        write_file_atomically(abs, file)?;
        report.files_written += 1;
        report.bytes_written = report
            .bytes_written
            .saturating_add(u64::try_from(file.content.len()).unwrap_or(u64::MAX));
    }
    Ok(report)
}

/// Parse a bundle path into a strictly relative, `..`-free path.
fn validate_relative_path(path: &str) -> Result<PathBuf, DeltaError> {
    let unsafe_path = |reason: &str| DeltaError::UnsafePath {
        path: path.to_string(),
        reason: reason.to_string(),
    };
    if path.is_empty() {
        return Err(unsafe_path("empty path"));
    }
    if path.contains('\0') || path.contains('\\') {
        return Err(unsafe_path("NUL or backslash in path"));
    }
    let parsed = Path::new(path);
    if path.starts_with('/') || parsed.is_absolute() || parsed.has_root() {
        return Err(unsafe_path("absolute path"));
    }
    for component in parsed.components() {
        match component {
            Component::Normal(_) => {}
            Component::ParentDir => return Err(unsafe_path("parent-directory (`..`) component")),
            Component::CurDir => return Err(unsafe_path("current-directory (`.`) component")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(unsafe_path("absolute path"));
            }
        }
    }
    Ok(parsed.to_path_buf())
}

/// Refuse `rel` when an EXISTING ancestor directory under `root` is a symlink or not a directory.
fn ensure_no_symlink_ancestor(root: &Path, rel: &Path, path: &str) -> Result<(), DeltaError> {
    let components: Vec<Component<'_>> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        cur.push(component);
        match fs::symlink_metadata(&cur) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(path, &e)),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(DeltaError::UnsafePath {
                    path: path.to_string(),
                    reason: "an ancestor directory is a symlink".to_string(),
                });
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(DeltaError::UnsafePath {
                    path: path.to_string(),
                    reason: "an ancestor path is not a directory".to_string(),
                });
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Write `file` to `dest` as a brand-new inode (temp file + rename), then re-verify its digest.
fn write_file_atomically(dest: &Path, file: &DeltaFile) -> Result<(), DeltaError> {
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(DeltaError::UnsafePath {
            path: file.path.clone(),
            reason: "path has no file name".to_string(),
        });
    };
    fs::create_dir_all(parent).map_err(|e| io_error(&file.path, &e))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(".sace-delta.tmp");
    let tmp = parent.join(tmp_name);
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(&file.path, &e)),
        _ => {}
    }
    let staged =
        write_new_file(&tmp, file.content.as_bytes()).and_then(|()| fs::rename(&tmp, dest));
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(io_error(&file.path, &e));
    }
    let on_disk = fs::read(dest).map_err(|e| io_error(&file.path, &e))?;
    let actual = sha256_hex(&on_disk);
    if actual != file.sha256 {
        return Err(DeltaError::DigestMismatch {
            path: file.path.clone(),
            expected: file.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

/// Create `path` (which must not exist), write `bytes` and fsync it.
fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// [`DeltaError::Io`] for bundle path `path`.
fn io_error(path: &str, e: &std::io::Error) -> DeltaError {
    DeltaError::Io {
        path: path.to_string(),
        message: e.to_string(),
    }
}

/// Server-side seam the delta routes call through: repo → store / adapter and tx → staged-state
/// resolution (authentication is `auth::AuthAgent`'s job and has already passed, together with
/// `Role::Read` on `repo_id`). The production implementation wraps `registry::RepoRegistry` and
/// `tx_store::DurableTxStore`; implementations typically delegate to [`compute_snapshot_delta`] /
/// [`compute_tx_delta`]. Called on a blocking worker thread (`spawn_blocking`), never on the
/// async executor.
pub trait DeltaBackend: Send + Sync + fmt::Debug {
    /// Snapshot delta for `repo_id`.
    fn snapshot_delta(
        &self,
        claims: &AgentClaims,
        repo_id: &str,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<DeltaBundle, DeltaError>;

    /// Delta of open transaction `tx_id` in `repo_id`.
    fn tx_delta(
        &self,
        claims: &AgentClaims,
        repo_id: &str,
        tx_id: &str,
    ) -> Result<DeltaBundle, DeltaError>;
}

/// Query string of `GET /v1/repos/{repo}/snapshots/{target}/delta`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SnapshotDeltaQuery {
    pub base: Option<String>,
}

/// `GET /v1/repos/{repo}/snapshots/{target}/delta?base={base}` (`Role::Read` + repo ACL).
async fn snapshot_delta_handler(
    auth: AuthAgent,
    Extension(backend): Extension<Arc<dyn DeltaBackend>>,
    UrlPath((repo, target)): UrlPath<(String, String)>,
    Query(query): Query<SnapshotDeltaQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(rejection) = auth.require(&repo, Role::Read) {
        return rejection.into_response();
    }
    let Some(base) = query.base.filter(|b| !b.is_empty()) else {
        return DeltaError::BadRequest("missing `base` query parameter".to_string())
            .into_response();
    };
    let AuthAgent(claims) = auth;
    let job = move || backend.snapshot_delta(&claims, &repo, &base, &target);
    bundle_response(tokio::task::spawn_blocking(job).await, &headers, true)
}

/// `GET /v1/repos/{repo}/tx/{tx_id}/delta` (`Role::Read` + repo ACL).
async fn tx_delta_handler(
    auth: AuthAgent,
    Extension(backend): Extension<Arc<dyn DeltaBackend>>,
    UrlPath((repo, tx_id)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(rejection) = auth.require(&repo, Role::Read) {
        return rejection.into_response();
    }
    let AuthAgent(claims) = auth;
    let job = move || backend.tx_delta(&claims, &repo, &tx_id);
    bundle_response(tokio::task::spawn_blocking(job).await, &headers, false)
}

/// JSON `DeltaBundle` with a strong `ETag` (`304 Not Modified` on a matching `If-None-Match`).
/// Snapshot deltas are content-addressed, hence `immutable`; tx deltas must be revalidated.
fn bundle_response(
    joined: Result<Result<DeltaBundle, DeltaError>, tokio::task::JoinError>,
    headers: &HeaderMap,
    immutable: bool,
) -> Response {
    let bundle = match joined {
        Ok(Ok(bundle)) => bundle,
        Ok(Err(e)) => return e.into_response(),
        Err(e) => return DeltaError::Internal(format!("delta worker failed: {e}")).into_response(),
    };
    let etag = format!("\"{}\"", bundle.etag);
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .map(|t| t.trim().trim_start_matches("W/"))
                .any(|t| t == "*" || t == etag)
        });
    let mut resp = if matches {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (StatusCode::OK, Json(bundle)).into_response()
    };
    let cache = if immutable {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    if let Ok(v) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    resp
}

/// Mount the authenticated delta routes over `backend` (bearer token verified by
/// `auth::AuthAgent` against the state's `TokenStore`, then `Role::Read` + repo ACL):
/// `GET /v1/repos/{repo}/snapshots/{target}/delta?base={base}` and
/// `GET /v1/repos/{repo}/tx/{tx_id}/delta`.
pub fn routes_with<S>(backend: Arc<dyn DeltaBackend>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Arc<TokenStore>: FromRef<S>,
{
    Router::new()
        .route(
            "/v1/repos/{repo}/snapshots/{target}/delta",
            get(snapshot_delta_handler),
        )
        .route("/v1/repos/{repo}/tx/{tx_id}/delta", get(tx_delta_handler))
        .layer(Extension(backend))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt as _;
    use sace_engine::MemoryStore;
    use sace_engine::{CompatClass, SoundnessMode};
    use sace_model::{
        Commit, CommitId, Container, Contract, DependencyEdge, Diagnostic, EdgeKind,
        ProjectedContainer, RefName, Snapshot, SnapshotId,
    };
    use std::fmt::Write as _;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt as _;

    /// Projects a container as `// <path>`, one `// uses <path>::<name>` line per cross-container
    /// reference of its members (like import lines), then its live member bodies in
    /// `(order_rank, id)` order, recording every container it is asked to project.
    #[derive(Debug, Default)]
    struct RecordingAdapter {
        projected: Mutex<Vec<ContainerId>>,
    }

    impl RecordingAdapter {
        fn projected(&self) -> BTreeSet<ContainerId> {
            self.projected.lock().unwrap().iter().cloned().collect()
        }
    }

    impl LanguageAdapter for RecordingAdapter {
        #[expect(
            clippy::unnecessary_literal_bound,
            reason = "signature fixed by LanguageAdapter"
        )]
        fn language(&self) -> &str {
            "plain"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::StaticSound
        }
        fn compute_derived_writes(
            &self,
            _snapshot: &Snapshot,
            _writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
            CompatClass::Identical
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _snapshot: &Snapshot,
            _to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            snapshot: &Snapshot,
            container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            self.projected.lock().unwrap().push(container_id.clone());
            let ctr = snapshot
                .containers
                .get(container_id)
                .ok_or_else(|| format!("no container {container_id}"))?;
            let mut members: Vec<&SymbolVersion> = snapshot
                .symbols
                .values()
                .filter(|sv| sv.alive && &sv.container_id == container_id)
                .collect();
            members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
            let mut text = format!("// {}\n", ctr.path_meta);
            for sv in &members {
                for edge in &sv.refs {
                    let Some(target) = snapshot.symbols.get(&edge.to) else {
                        continue;
                    };
                    if &target.container_id != container_id {
                        let tpath = snapshot
                            .containers
                            .get(&target.container_id)
                            .map_or("<gone>", |c| c.path_meta.as_str());
                        writeln!(text, "// uses {tpath}::{}", target.display_name).unwrap();
                    }
                }
            }
            for sv in members {
                text.push_str(&sv.body);
                text.push('\n');
            }
            Ok(ProjectedContainer {
                files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
                maps: BTreeMap::from([(ctr.path_meta.clone(), Vec::new())]),
            })
        }
    }

    /// `MemoryStore` that answers `changed_containers_between` like `SqliteStore` (a configurable
    /// superset), serves real `O(k)` closures, and counts full-snapshot loads.
    #[derive(Debug)]
    struct ChainStore {
        inner: MemoryStore,
        changed: Option<BTreeSet<ContainerId>>,
        full_loads: AtomicUsize,
        closure_seeds: Mutex<Vec<BTreeSet<ContainerId>>>,
    }

    impl ChainStore {
        fn new(inner: MemoryStore, changed: Option<BTreeSet<ContainerId>>) -> Self {
            Self {
                inner,
                changed,
                full_loads: AtomicUsize::new(0),
                closure_seeds: Mutex::new(Vec::new()),
            }
        }
    }

    impl ObjectStore for ChainStore {
        fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
            self.inner.put_snapshot(snapshot)
        }
        fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
            self.full_loads.fetch_add(1, Ordering::SeqCst);
            self.inner.get_snapshot(id)
        }
        fn has_snapshot(&self, id: &str) -> bool {
            self.inner.has_snapshot(id)
        }
        fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
            self.inner.put_commit(commit)
        }
        fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
            self.inner.get_commit(id)
        }
        fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
            self.inner.get_ref(name)
        }
        fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
            self.inner.list_refs()
        }
        fn cas_ref(
            &mut self,
            name: &str,
            expected: Option<&str>,
            new_commit: CommitId,
        ) -> Result<(), StoreError> {
            self.inner.cas_ref(name, expected, new_commit)
        }
        fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
            self.inner.ancestors(commit_id)
        }
        fn pin_snapshot(
            &mut self,
            pin_id: &str,
            snapshot_id: SnapshotId,
        ) -> Result<(), StoreError> {
            self.inner.pin_snapshot(pin_id, snapshot_id)
        }
        fn narrow_pin(
            &mut self,
            pin_id: &str,
            keep_snapshot: SnapshotId,
        ) -> Result<(), StoreError> {
            self.inner.narrow_pin(pin_id, keep_snapshot)
        }
        fn unpin(&mut self, pin_id: &str) {
            self.inner.unpin(pin_id);
        }
        fn gc_sweep(&mut self) -> usize {
            self.inner.gc_sweep()
        }
        fn get_symbols_in_snapshot(
            &self,
            snapshot_id: &str,
            symbol_ids: &BTreeSet<SymbolId>,
        ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
            self.inner.get_symbols_in_snapshot(snapshot_id, symbol_ids)
        }
        fn get_containers_in_snapshot(
            &self,
            snapshot_id: &str,
            container_ids: &BTreeSet<ContainerId>,
        ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
            self.inner
                .get_containers_in_snapshot(snapshot_id, container_ids)
        }
        fn reverse_callers_in_snapshot(
            &self,
            snapshot_id: &str,
            target_id: &str,
        ) -> Result<BTreeSet<SymbolId>, StoreError> {
            self.inner
                .reverse_callers_in_snapshot(snapshot_id, target_id)
        }
        fn changed_containers_between(
            &self,
            _base_snapshot_id: &str,
            _target_snapshot_id: &str,
        ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
            Ok(self.changed.clone())
        }
        fn get_closure_snapshot(
            &self,
            snapshot_id: &str,
            seed_containers: &BTreeSet<ContainerId>,
        ) -> Result<Snapshot, StoreError> {
            self.closure_seeds
                .lock()
                .unwrap()
                .push(seed_containers.clone());
            let full = self.inner.get_snapshot(snapshot_id)?;
            let containers = full
                .containers
                .into_iter()
                .filter(|(cid, _)| seed_containers.contains(cid))
                .collect();
            let symbols = full
                .symbols
                .into_iter()
                .filter(|(_, sv)| seed_containers.contains(&sv.container_id))
                .collect();
            Ok(Snapshot::from_maps(symbols, containers))
        }
    }

    fn sym(id: &str, container: &str, rank: u64, body: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.to_string(),
            alive: true,
            language: "plain".to_string(),
            kind: "function".to_string(),
            display_name: id.to_string(),
            namespace: "value".to_string(),
            container_id: container.to_string(),
            parent_id: None,
            visibility: "pub".to_string(),
            body: body.to_string(),
            doc: String::new(),
            contract: Contract::new("plain", body),
            refs: BTreeSet::new(),
            order_rank: rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    type Fixture<'a> = &'a [(&'a str, &'a str, &'a [(&'a str, &'a str)])];

    /// `(container_id, path, [(symbol_id, body)])` → snapshot.
    fn snapshot(files: Fixture<'_>) -> Snapshot {
        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        for (cid, path, members) in files {
            let mut ctr = Container::new(*cid, "plain", "file", *path, false);
            for (rank, (sid, body)) in members.iter().enumerate() {
                let rank = u64::try_from(rank).unwrap();
                symbols.insert((*sid).to_string(), sym(sid, cid, rank, body));
                ctr.members.push((*sid).to_string());
            }
            ctr.rehash();
            containers.insert((*cid).to_string(), ctr);
        }
        Snapshot::from_maps(symbols, containers)
    }

    const BASE: Fixture<'static> = &[
        ("a", "src/a.rs", &[("a1", "fn a() {}")]),
        ("b", "src/b.rs", &[("b1", "fn b() {}")]),
        ("c", "src/c.rs", &[("c1", "fn c() {}")]),
        (
            "d",
            "src/d/mod.rs",
            &[("d1", "fn d1() {}"), ("d2", "fn d2() {}")],
        ),
        ("g", "src/g.rs", &[("g1", "fn g() {}")]),
    ];

    const TARGET: Fixture<'static> = &[
        ("a", "src/a.rs", &[("a1", "fn a() {}")]),
        ("b", "src/b.rs", &[("b1", "fn b() { 2 }")]),
        (
            "d",
            "src/d/mod.rs",
            &[("d1", "fn d1() {}"), ("d2", "fn d2() {}")],
        ),
        ("e", "src/e/new.rs", &[("e1", "fn e() {}")]),
        ("g", "src/g.rs", &[("g1", "fn g() {}")]),
    ];

    fn ids(items: &[&str]) -> BTreeSet<ContainerId> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    /// Store holding `BASE` and `TARGET`; returns `(store, base_id, target_id)`.
    fn two_snapshot_store(changed: Option<BTreeSet<ContainerId>>) -> (ChainStore, String, String) {
        let mut inner = MemoryStore::new();
        let base = inner.put_snapshot(snapshot(BASE)).unwrap();
        let target = inner.put_snapshot(snapshot(TARGET)).unwrap();
        (ChainStore::new(inner, changed), base, target)
    }

    fn file(path: &str, content: &str) -> DeltaFile {
        DeltaFile {
            path: path.to_string(),
            sha256: sha256_hex(content.as_bytes()),
            content: content.to_string(),
        }
    }

    fn expected_snapshot_files() -> (Vec<DeltaFile>, Vec<String>) {
        (
            vec![
                file("src/b.rs", "// src/b.rs\nfn b() { 2 }\n"),
                file("src/e/new.rs", "// src/e/new.rs\nfn e() {}\n"),
            ],
            vec!["src/c.rs".to_string()],
        )
    }

    #[test]
    fn snapshot_delta_is_o_k_and_ships_only_changed_files_with_exact_digests() {
        // `a` is superset noise from the delta chain: it must be re-checked and dropped.
        let (store, base, target) = two_snapshot_store(Some(ids(&["a", "b", "c", "e"])));
        let adapter = RecordingAdapter::default();
        let bundle = compute_snapshot_delta(&store, &adapter, &base, &target).unwrap();

        let (written, deleted) = expected_snapshot_files();
        assert_eq!(bundle.files_written, written);
        assert_eq!(bundle.files_deleted, deleted);
        for f in &bundle.files_written {
            assert_eq!(f.sha256, sha256_hex(f.content.as_bytes()));
        }
        assert_eq!(bundle.base_snapshot_id, base);
        assert_eq!(bundle.target_snapshot_id, target);
        assert_eq!(bundle.etag, bundle.compute_etag());
        // O(k): no full snapshot load, closures seeded ONLY by the chain's candidates, and only
        // the genuinely changed containers projected (never `a`, `d` or `g`).
        assert_eq!(store.full_loads.load(Ordering::SeqCst), 0);
        assert_eq!(
            *store.closure_seeds.lock().unwrap(),
            vec![ids(&["a", "b", "c", "e"]), ids(&["a", "b", "c", "e"])]
        );
        assert_eq!(adapter.projected(), ids(&["b", "c", "e"]));
        // Deterministic: same inputs, same bundle and etag.
        let again = compute_snapshot_delta(&store, &adapter, &base, &target).unwrap();
        assert_eq!(again, bundle);
    }

    #[test]
    fn snapshot_delta_falls_back_to_full_diff_when_the_store_cannot_bound_it() {
        let (store, base, target) = two_snapshot_store(None);
        let adapter = RecordingAdapter::default();
        let bundle = compute_snapshot_delta(&store, &adapter, &base, &target).unwrap();
        let (written, deleted) = expected_snapshot_files();
        assert_eq!(bundle.files_written, written);
        assert_eq!(bundle.files_deleted, deleted);
        assert_eq!(store.full_loads.load(Ordering::SeqCst), 2);
        assert_eq!(adapter.projected(), ids(&["b", "c", "e"]));
    }

    #[test]
    fn identical_and_missing_snapshots() {
        let (store, base, _target) = two_snapshot_store(None);
        let adapter = RecordingAdapter::default();
        let same = compute_snapshot_delta(&store, &adapter, &base, &base).unwrap();
        assert!(same.is_empty());
        assert_eq!(same.etag, same.compute_etag());
        assert_eq!(
            compute_snapshot_delta(&store, &adapter, &base, "nope"),
            Err(DeltaError::SnapshotNotFound("nope".to_string()))
        );
        assert!(adapter.projected().is_empty());
    }

    #[test]
    fn moved_container_deletes_its_old_path_unless_another_container_now_writes_it() {
        let mut inner = MemoryStore::new();
        let base = inner
            .put_snapshot(snapshot(&[
                ("a", "src/a.rs", &[("a1", "fn a() {}")]),
                ("b", "src/b.rs", &[("b1", "fn b() {}")]),
            ]))
            .unwrap();
        // `a` moves to `src/a2.rs` and new container `n` takes over `src/a.rs` (rewritten, NOT
        // deleted); `b` moves to `src/b2.rs` and nothing reuses `src/b.rs` (deleted).
        let target = inner
            .put_snapshot(snapshot(&[
                ("a", "src/a2.rs", &[("a1", "fn a() {}")]),
                ("b", "src/b2.rs", &[("b1", "fn b() {}")]),
                ("n", "src/a.rs", &[("n1", "fn n() {}")]),
            ]))
            .unwrap();
        let store = ChainStore::new(inner, Some(ids(&["a", "b", "n"])));
        let bundle =
            compute_snapshot_delta(&store, &RecordingAdapter::default(), &base, &target).unwrap();
        let written: Vec<&str> = bundle
            .files_written
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(written, vec!["src/a.rs", "src/a2.rs", "src/b2.rs"]);
        assert_eq!(bundle.files_deleted, vec!["src/b.rs".to_string()]);
    }

    #[test]
    fn tx_delta_returns_only_files_the_transaction_touches() {
        let mut inner = MemoryStore::new();
        let base = inner.put_snapshot(snapshot(BASE)).unwrap();
        let store = ChainStore::new(inner, None);
        let adapter = RecordingAdapter::default();

        let base_snap = store.inner.get_snapshot(&base).unwrap();
        let mut writes = BTreeMap::new();
        // Edit `b1`; move `d2` from `d` into `a` (its base container `d` must be re-projected);
        // create `f1` in a new container `f`; delete container `c`.
        writes.insert("b1".to_string(), sym("b1", "b", 0, "fn b() { tx }"));
        let mut moved = base_snap.symbols["d2"].moved("a");
        moved.order_rank = 5;
        moved.rehash();
        writes.insert("d2".to_string(), moved);
        writes.insert("f1".to_string(), sym("f1", "f", 0, "fn f() {}"));
        let container_writes = BTreeMap::from([(
            "f".to_string(),
            Container::new("f", "plain", "file", "src/f.rs", false),
        )]);
        let deleted = ids(&["c"]);
        let ops = ContainerOps {
            writes: &container_writes,
            deleted: &deleted,
        };

        let bundle = compute_tx_delta(&store, &adapter, &base, &writes, ops).unwrap();
        assert_eq!(
            bundle.files_written,
            vec![
                file("src/a.rs", "// src/a.rs\nfn a() {}\nfn d2() {}\n"),
                file("src/b.rs", "// src/b.rs\nfn b() { tx }\n"),
                file("src/d/mod.rs", "// src/d/mod.rs\nfn d1() {}\n"),
                file("src/f.rs", "// src/f.rs\nfn f() {}\n"),
            ]
        );
        assert_eq!(bundle.files_deleted, vec!["src/c.rs".to_string()]);
        assert_eq!(bundle.base_snapshot_id, base);
        assert!(bundle.target_snapshot_id.starts_with("tx-overlay:"));
        assert_eq!(store.full_loads.load(Ordering::SeqCst), 0);
        assert_eq!(
            *store.closure_seeds.lock().unwrap(),
            vec![ids(&["a", "b", "c", "d", "f"])]
        );
        assert!(!adapter.projected().contains("g"));
        // Same staged state → same bundle; empty staged state → empty bundle.
        let ops = ContainerOps {
            writes: &container_writes,
            deleted: &deleted,
        };
        assert_eq!(
            compute_tx_delta(&store, &adapter, &base, &writes, ops).unwrap(),
            bundle
        );
        let empty = compute_tx_delta(
            &store,
            &adapter,
            &base,
            &BTreeMap::new(),
            ContainerOps::none(),
        )
        .unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn tx_delta_reprojects_containers_whose_references_the_transaction_changes() {
        // `u1` (in `u`) calls `b1`; `v1` (in `v`) calls `c1`; `z` is unrelated.
        let mut base_snap = snapshot(&[
            ("b", "src/b.rs", &[("b1", "fn b() {}")]),
            ("c", "src/c.rs", &[("c1", "fn c() {}")]),
            ("u", "src/u.rs", &[("u1", "fn u() { b() }")]),
            ("v", "src/v.rs", &[("v1", "fn v() { c() }")]),
            ("z", "src/z.rs", &[("z1", "fn z() {}")]),
        ]);
        for (caller, callee) in [("u1", "b1"), ("v1", "c1")] {
            let mut sv = base_snap.symbols[caller].clone();
            sv.refs.insert(DependencyEdge {
                to: callee.to_string(),
                kind: EdgeKind::Calls,
            });
            sv.rehash();
            base_snap.symbols.insert(caller.to_string(), sv);
        }
        base_snap.compute_id();
        let mut inner = MemoryStore::new();
        let base = inner.put_snapshot(base_snap.clone()).unwrap();
        let store = ChainStore::new(inner, None);
        let adapter = RecordingAdapter::default();

        // Rename `b1` (its own file's text is unchanged, so `src/b.rs` is NOT shipped) and delete
        // container `c`: neither `u` nor `v` is written, yet both files change.
        let writes = BTreeMap::from([("b1".to_string(), base_snap.symbols["b1"].renamed("b_new"))]);
        let deleted = ids(&["c"]);
        let no_writes = BTreeMap::new();
        let ops = ContainerOps {
            writes: &no_writes,
            deleted: &deleted,
        };
        let bundle = compute_tx_delta(&store, &adapter, &base, &writes, ops).unwrap();
        assert_eq!(
            bundle.files_written,
            vec![
                file(
                    "src/u.rs",
                    "// src/u.rs\n// uses src/b.rs::b_new\nfn u() { b() }\n"
                ),
                file(
                    "src/v.rs",
                    "// src/v.rs\n// uses <gone>::c1\nfn v() { c() }\n"
                ),
            ]
        );
        assert_eq!(bundle.files_deleted, vec!["src/c.rs".to_string()]);
        assert!(!adapter.projected().contains("z"));
        assert_eq!(store.full_loads.load(Ordering::SeqCst), 0);
        assert_eq!(
            *store.closure_seeds.lock().unwrap(),
            vec![ids(&["b", "c", "u", "v"])]
        );
    }

    static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

    /// Fresh directory under the OS temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "sace-delta-{tag}-{}-{}",
                std::process::id(),
                TEMP_SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel)).unwrap()
    }

    #[test]
    fn apply_writes_fresh_files_removes_deleted_ones_and_is_idempotent() {
        let dir = TempDir::new("apply");
        put(&dir.0, "src/b.rs", "// old b\n");
        put(&dir.0, "src/c.rs", "// doomed\n");
        put(&dir.0, "src/keep.rs", "// untouched\n");
        let (written, deleted) = expected_snapshot_files();
        let bundle = DeltaBundle::new("base", "target", written, deleted);

        let report = apply_delta_to_dir(&bundle, &dir.0).unwrap();
        assert_eq!(report.etag, bundle.etag);
        assert_eq!(report.files_written, 2);
        assert_eq!(report.files_deleted, 1);
        assert_eq!(report.files_already_absent, 0);
        assert_eq!(
            report.bytes_written,
            u64::try_from(
                bundle
                    .files_written
                    .iter()
                    .map(|f| f.content.len())
                    .sum::<usize>()
            )
            .unwrap()
        );
        assert_eq!(read(&dir.0, "src/b.rs"), "// src/b.rs\nfn b() { 2 }\n");
        assert_eq!(read(&dir.0, "src/e/new.rs"), "// src/e/new.rs\nfn e() {}\n");
        assert_eq!(read(&dir.0, "src/keep.rs"), "// untouched\n");
        assert!(!dir.0.join("src/c.rs").exists());
        // No temp files left behind.
        let leftovers: Vec<String> = fs::read_dir(dir.0.join("src"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".sace-delta.tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        let again = apply_delta_to_dir(&bundle, &dir.0).unwrap();
        assert_eq!(again.files_written, 2);
        assert_eq!(again.files_deleted, 0);
        assert_eq!(again.files_already_absent, 1);
        assert_eq!(read(&dir.0, "src/b.rs"), "// src/b.rs\nfn b() { 2 }\n");
    }

    #[test]
    fn apply_breaks_hardlinks_so_base_files_are_never_mutated() {
        let base = TempDir::new("base");
        let vm = TempDir::new("vm");
        put(&base.0, "src/b.rs", "// base b\n");
        fs::create_dir_all(vm.0.join("src")).unwrap();
        fs::hard_link(base.0.join("src/b.rs"), vm.0.join("src/b.rs")).unwrap();
        let bundle = DeltaBundle::new(
            "base",
            "target",
            vec![file("src/b.rs", "// new b\n")],
            vec![],
        );

        apply_delta_to_dir(&bundle, &vm.0).unwrap();
        assert_eq!(read(&vm.0, "src/b.rs"), "// new b\n");
        assert_eq!(read(&base.0, "src/b.rs"), "// base b\n");
    }

    #[test]
    fn apply_rejects_path_traversal_before_touching_disk() {
        let outer = TempDir::new("outer");
        let vm = outer.0.join("vm");
        fs::create_dir_all(&vm).unwrap();
        let cases: Vec<(Vec<DeltaFile>, Vec<String>)> = vec![
            (
                vec![file("src/ok.rs", "ok"), file("../evil.rs", "evil")],
                vec![],
            ),
            (
                vec![file("src/ok.rs", "ok"), file("src/../../evil.rs", "evil")],
                vec![],
            ),
            (
                vec![file("src/ok.rs", "ok"), file("/tmp/evil.rs", "evil")],
                vec![],
            ),
            (
                vec![file("src/ok.rs", "ok"), file("src\\..\\evil.rs", "evil")],
                vec![],
            ),
            (
                vec![file("src/ok.rs", "ok"), file("./evil.rs", "evil")],
                vec![],
            ),
            (vec![file("src/ok.rs", "ok"), file("", "evil")], vec![]),
            (
                vec![file("src/ok.rs", "ok")],
                vec!["../evil.rs".to_string()],
            ),
        ];
        for (written, deleted) in cases {
            let bundle = DeltaBundle::new("b", "t", written, deleted);
            let err = apply_delta_to_dir(&bundle, &vm).unwrap_err();
            assert!(matches!(err, DeltaError::UnsafePath { .. }), "{err:?}");
            assert_eq!(err.status(), StatusCode::BAD_REQUEST);
            assert!(
                !vm.join("src").exists(),
                "nothing may be written before rejection"
            );
            assert!(!outer.0.join("evil.rs").exists());
        }
    }

    #[test]
    fn apply_rejects_tampered_digests_etags_and_duplicates() {
        let vm = TempDir::new("tamper");
        let mut bundle = DeltaBundle::new("b", "t", vec![file("src/a.rs", "real")], vec![]);
        bundle.files_written[0].content = "tampered".to_string();
        assert!(matches!(
            apply_delta_to_dir(&bundle, &vm.0),
            Err(DeltaError::DigestMismatch { .. })
        ));

        let mut bundle = DeltaBundle::new("b", "t", vec![file("src/a.rs", "real")], vec![]);
        bundle.files_deleted.push("src/x.rs".to_string());
        assert!(matches!(
            apply_delta_to_dir(&bundle, &vm.0),
            Err(DeltaError::EtagMismatch { .. })
        ));

        let bundle = DeltaBundle::new(
            "b",
            "t",
            vec![file("src/a.rs", "real")],
            vec!["src/a.rs".to_string()],
        );
        assert_eq!(
            apply_delta_to_dir(&bundle, &vm.0),
            Err(DeltaError::DuplicatePath("src/a.rs".to_string()))
        );
        assert!(!vm.0.join("src").exists());
    }

    #[cfg(unix)]
    #[test]
    fn apply_refuses_to_write_through_a_symlinked_directory() {
        let base = TempDir::new("symbase");
        let vm = TempDir::new("symvm");
        put(&base.0, "src/b.rs", "// base b\n");
        std::os::unix::fs::symlink(base.0.join("src"), vm.0.join("src")).unwrap();
        let bundle = DeltaBundle::new("b", "t", vec![file("src/b.rs", "// new b\n")], vec![]);
        assert!(matches!(
            apply_delta_to_dir(&bundle, &vm.0),
            Err(DeltaError::UnsafePath { .. })
        ));
        assert_eq!(read(&base.0, "src/b.rs"), "// base b\n");
    }

    /// Staged state of one open test transaction.
    #[derive(Debug)]
    struct StagedTx {
        base: String,
        writes: BTreeMap<SymbolId, SymbolVersion>,
        container_writes: BTreeMap<ContainerId, Container>,
        deleted: BTreeSet<ContainerId>,
    }

    /// In-memory [`DeltaBackend`] over one repository `demo`.
    #[derive(Debug)]
    struct TestBackend {
        store: ChainStore,
        adapter: RecordingAdapter,
        txs: BTreeMap<String, StagedTx>,
    }

    impl DeltaBackend for TestBackend {
        fn snapshot_delta(
            &self,
            _claims: &AgentClaims,
            repo_id: &str,
            base_snapshot_id: &str,
            target_snapshot_id: &str,
        ) -> Result<DeltaBundle, DeltaError> {
            if repo_id != "demo" {
                return Err(DeltaError::RepoNotFound(repo_id.to_string()));
            }
            compute_snapshot_delta(
                &self.store,
                &self.adapter,
                base_snapshot_id,
                target_snapshot_id,
            )
        }
        fn tx_delta(
            &self,
            _claims: &AgentClaims,
            repo_id: &str,
            tx_id: &str,
        ) -> Result<DeltaBundle, DeltaError> {
            if repo_id != "demo" {
                return Err(DeltaError::RepoNotFound(repo_id.to_string()));
            }
            let tx = self
                .txs
                .get(tx_id)
                .ok_or_else(|| DeltaError::TxNotFound(tx_id.to_string()))?;
            compute_tx_delta(
                &self.store,
                &self.adapter,
                &tx.base,
                &tx.writes,
                ContainerOps {
                    writes: &tx.container_writes,
                    deleted: &tx.deleted,
                },
            )
        }
    }

    /// Backend + a real `auth::TokenStore` with minted bearer tokens.
    #[derive(Debug)]
    struct Harness {
        backend: Arc<TestBackend>,
        auth: Arc<TokenStore>,
        base: String,
        target: String,
        reader: String,
        admin: String,
        outsider: String,
        revoked: String,
    }

    fn harness() -> Harness {
        let (store, base, target) = two_snapshot_store(Some(ids(&["a", "b", "c", "e"])));
        let tx = StagedTx {
            base: base.clone(),
            writes: BTreeMap::from([("b1".to_string(), sym("b1", "b", 0, "fn b() { tx }"))]),
            container_writes: BTreeMap::new(),
            deleted: ids(&["c"]),
        };
        let backend = TestBackend {
            store,
            adapter: RecordingAdapter::default(),
            txs: BTreeMap::from([("7".to_string(), tx)]),
        };
        let auth = TokenStore::new();
        let mint = |agent: &str, role: Role, repo: &str| {
            auth.mint_token(agent, role, vec![repo.to_string()])
                .unwrap()
        };
        let reader = mint("vm-1", Role::Read, "demo").token;
        let admin = mint("ops", Role::Admin, "*").token;
        let outsider = mint("vm-2", Role::Commit, "other").token;
        let gone = mint("vm-3", Role::Read, "demo");
        assert!(auth.revoke_token(&gone.token_id).unwrap());
        Harness {
            backend: Arc::new(backend),
            auth: Arc::new(auth),
            base,
            target,
            reader,
            admin,
            outsider,
            revoked: gone.token,
        }
    }

    async fn get_req(
        h: &Harness,
        uri: &str,
        token: Option<&str>,
        if_none_match: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let backend: Arc<dyn DeltaBackend> = h.backend.clone();
        let app: Router = routes_with(backend).with_state(Arc::clone(&h.auth));
        let mut req = Request::builder().uri(uri);
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(e) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, e);
        }
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, headers, body)
    }

    fn json(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).unwrap()
    }

    #[tokio::test]
    async fn snapshot_route_enforces_auth_and_returns_the_exact_bundle_json() {
        let h = harness();
        let (base, target) = (&h.base, &h.target);
        let uri = format!("/v1/repos/demo/snapshots/{target}/delta?base={base}");
        let expected =
            compute_snapshot_delta(&h.backend.store, &h.backend.adapter, base, target).unwrap();
        assert_eq!(expected.files_written, expected_snapshot_files().0);

        for token in [&h.reader, &h.admin] {
            let (status, headers, body) = get_req(&h, &uri, Some(token), None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(json(&body), serde_json::to_value(&expected).unwrap());
            assert_eq!(
                serde_json::from_slice::<DeltaBundle>(&body).unwrap(),
                expected
            );
            assert_eq!(headers[header::ETAG], format!("\"{}\"", expected.etag));
            assert!(
                headers[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("immutable")
            );
        }

        let etag = format!("\"{}\"", expected.etag);
        let (status, headers, body) = get_req(&h, &uri, Some(&h.reader), Some(&etag)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert_eq!(headers[header::ETAG], etag);
        assert!(body.is_empty());

        let (status, headers, body) = get_req(&h, &uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.contains_key(header::WWW_AUTHENTICATE));
        assert_eq!(json(&body)["error"], "unauthorized");

        for bad in ["sace_tok_forged", h.revoked.as_str()] {
            let (status, _, _) = get_req(&h, &uri, Some(bad), None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{bad}");
        }

        let (status, _, body) = get_req(&h, &uri, Some(&h.outsider), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json(&body)["error"], "forbidden");

        let no_base = format!("/v1/repos/demo/snapshots/{target}/delta");
        let (status, _, body) = get_req(&h, &no_base, Some(&h.reader), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&body)["error"]["code"], "bad_request");

        let missing = format!("/v1/repos/demo/snapshots/deadbeef/delta?base={base}");
        let (status, _, body) = get_req(&h, &missing, Some(&h.reader), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"]["code"], "snapshot_not_found");

        // The repo ACL is checked before the backend runs: a reader of `demo` gets 403 for `nope`,
        // while a `*` admin reaches the backend's 404.
        let other_repo = format!("/v1/repos/nope/snapshots/{target}/delta?base={base}");
        let (status, _, _) = get_req(&h, &other_repo, Some(&h.reader), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, body) = get_req(&h, &other_repo, Some(&h.admin), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"]["code"], "repo_not_found");
    }

    #[tokio::test]
    async fn tx_route_enforces_auth_and_returns_the_exact_bundle_json() {
        let h = harness();
        let tx = &h.backend.txs["7"];
        let expected = compute_tx_delta(
            &h.backend.store,
            &h.backend.adapter,
            &tx.base,
            &tx.writes,
            ContainerOps {
                writes: &tx.container_writes,
                deleted: &tx.deleted,
            },
        )
        .unwrap();
        assert_eq!(
            expected.files_written,
            vec![file("src/b.rs", "// src/b.rs\nfn b() { tx }\n")]
        );
        assert_eq!(expected.files_deleted, vec!["src/c.rs".to_string()]);

        let uri = "/v1/repos/demo/tx/7/delta";
        let (status, headers, body) = get_req(&h, uri, Some(&h.reader), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body), serde_json::to_value(&expected).unwrap());
        assert_eq!(headers[header::ETAG], format!("\"{}\"", expected.etag));
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");

        let (status, _, _) = get_req(&h, uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = get_req(&h, uri, Some(&h.revoked), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = get_req(&h, uri, Some(&h.outsider), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, body) =
            get_req(&h, "/v1/repos/demo/tx/99/delta", Some(&h.reader), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"]["code"], "tx_not_found");
    }
}
