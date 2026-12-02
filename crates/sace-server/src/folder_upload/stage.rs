use super::sanitize::{ValidatedFile, validate_upload_id};
use super::types::{MAX_SESSION_FILES, MAX_SESSION_TOTAL_BYTES, STALE_SESSION_SECS, UploadError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

pub(crate) fn stage_uploaded_checkout(
    dest_dir: &Path,
    files: &[ValidatedFile],
    init_git: bool,
) -> Result<(), UploadError> {
    claim_destination(dest_dir)?;
    let result = write_uploaded_files(dest_dir, files).and_then(|()| {
        if init_git {
            initialize_git(dest_dir)?;
        }
        Ok(())
    });
    if result.is_err() {
        cleanup_dir(dest_dir);
    }
    result
}

/// Create `dest_dir`, failing when it already exists.
fn claim_destination(dest_dir: &Path) -> Result<(), UploadError> {
    let destination_exists = || UploadError::DestinationExists(dest_dir.display().to_string());
    if dest_dir.exists() {
        return Err(destination_exists());
    }
    // Claim the destination atomically so a concurrent upload cannot be removed by cleanup.
    std::fs::create_dir(dest_dir).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            destination_exists()
        } else {
            UploadError::Io(format!("create {}: {err}", dest_dir.display()))
        }
    })
}

const UPLOAD_STAGING_DIR: &str = "upload-staging";
const SESSION_STATE_FILE: &str = "session.json";
const SESSION_FILES_DIR: &str = "files";

/// Serializes chunked-session bookkeeping so concurrent requests never race a session manifest.
static SESSION_LOCK: Mutex<()> = Mutex::new(());

/// Cumulative caps enforced across every chunk of one upload session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionLimits {
    max_files: usize,
    max_bytes: usize,
}

impl SessionLimits {
    const DEFAULT: Self = Self {
        max_files: MAX_SESSION_FILES,
        max_bytes: MAX_SESSION_TOTAL_BYTES,
    };
}

/// Cumulative totals staged so far by one chunked upload session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionProgress {
    pub staged_files: usize,
    pub staged_bytes: usize,
}

/// On-disk manifest of a chunked upload session.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionState {
    repo_id: String,
    next_chunk: u32,
    file_count: usize,
    total_bytes: usize,
    /// Server clock (ms) of the last accepted chunk; drives stale-session purging.
    updated_ms: u64,
    /// Case-folded relative paths staged so far, for cross-chunk duplicate detection.
    paths: BTreeSet<String>,
}

impl SessionState {
    fn progress(&self) -> SessionProgress {
        SessionProgress {
            staged_files: self.file_count,
            staged_bytes: self.total_bytes,
        }
    }
}

/// Root directory holding every chunked upload session of a server.
pub(crate) fn upload_staging_root(data_dir: &Path) -> PathBuf {
    data_dir.join(UPLOAD_STAGING_DIR)
}

/// Staging directory `<staging_root>/<repo_id>.<upload_id>` of one chunked upload session.
///
/// Both ids are re-validated so no caller can smuggle traversal into the path. The `.`
/// separator keeps names unambiguous: `upload_id` never contains `.`, so distinct
/// (`repo_id`, `upload_id`) pairs can never share a directory.
pub(crate) fn upload_session_dir(
    staging_root: &Path,
    repo_id: &str,
    upload_id: &str,
) -> Result<PathBuf, UploadError> {
    validate_upload_id(upload_id)?;
    let repo_id_ok = !repo_id.is_empty()
        && repo_id.len() <= 128
        && !repo_id.starts_with('.')
        && repo_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !repo_id_ok {
        return Err(UploadError::InvalidPath(repo_id.to_owned()));
    }
    Ok(staging_root.join(format!("{repo_id}.{upload_id}")))
}

/// Validate and append one decoded chunk to a chunked upload session.
///
/// Chunk `0` (re)creates the session and later chunks must arrive strictly in order. Sessions
/// idle for 30 minutes (per `now_ms`, the server clock) are purged first, and any failure deletes
/// this session so no partial upload lingers.
pub(crate) fn stage_upload_chunk(
    staging_root: &Path,
    repo_id: &str,
    upload_id: &str,
    chunk_index: u32,
    files: &[ValidatedFile],
    now_ms: u64,
) -> Result<SessionProgress, UploadError> {
    stage_chunk_with_limits(
        staging_root,
        repo_id,
        upload_id,
        chunk_index,
        files,
        now_ms,
        SessionLimits::DEFAULT,
    )
}

fn stage_chunk_with_limits(
    staging_root: &Path,
    repo_id: &str,
    upload_id: &str,
    chunk_index: u32,
    files: &[ValidatedFile],
    now_ms: u64,
    limits: SessionLimits,
) -> Result<SessionProgress, UploadError> {
    let session = upload_session_dir(staging_root, repo_id, upload_id)?;
    let _guard = SESSION_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    purge_stale_sessions(
        staging_root,
        now_ms,
        STALE_SESSION_SECS.saturating_mul(1000),
        Some(session.as_path()),
    );
    let result = append_chunk(&session, repo_id, upload_id, chunk_index, files, limits).and_then(
        |mut state| {
            state.updated_ms = now_ms;
            save_state(&session, &state)?;
            Ok(state.progress())
        },
    );
    if result.is_err() {
        cleanup_dir(&session);
    }
    result
}

/// Check one chunk against the session manifest and write its files; the caller saves the
/// returned manifest.
fn append_chunk(
    session: &Path,
    repo_id: &str,
    upload_id: &str,
    chunk_index: u32,
    files: &[ValidatedFile],
    limits: SessionLimits,
) -> Result<SessionState, UploadError> {
    let files_dir = session.join(SESSION_FILES_DIR);
    let mut state = if chunk_index == 0 {
        cleanup_dir(session);
        std::fs::create_dir_all(&files_dir)
            .map_err(|err| UploadError::Io(format!("create {}: {err}", files_dir.display())))?;
        SessionState {
            repo_id: repo_id.to_owned(),
            ..SessionState::default()
        }
    } else {
        load_state(session, repo_id, upload_id)?
    };
    if state.next_chunk != chunk_index {
        return Err(UploadError::ChunkOutOfOrder {
            expected: state.next_chunk,
            received: chunk_index,
        });
    }
    for file in files {
        if !state
            .paths
            .insert(file.rel_path.to_string_lossy().to_ascii_lowercase())
        {
            return Err(UploadError::DuplicatePath(
                file.rel_path.display().to_string(),
            ));
        }
        state.file_count = state.file_count.saturating_add(1);
        state.total_bytes = state.total_bytes.saturating_add(file.bytes.len());
    }
    if state.file_count > limits.max_files {
        return Err(UploadError::SessionTooManyFiles(state.file_count));
    }
    if state.total_bytes > limits.max_bytes {
        return Err(UploadError::SessionTooLarge(state.total_bytes));
    }
    write_uploaded_files(&files_dir, files)?;
    state.next_chunk = chunk_index.saturating_add(1);
    Ok(state)
}

/// Promote a completed session into `dest_dir`, optionally `git init` it, and drop the session.
///
/// The session directory is always removed. `dest_dir` is claimed atomically and removed again
/// when promotion fails.
pub(crate) fn finalize_upload_session(
    staging_root: &Path,
    repo_id: &str,
    upload_id: &str,
    dest_dir: &Path,
    init_git: bool,
) -> Result<SessionProgress, UploadError> {
    let session = upload_session_dir(staging_root, repo_id, upload_id)?;
    let _guard = SESSION_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let result = promote_session(&session, repo_id, upload_id, dest_dir, init_git);
    cleanup_dir(&session);
    result
}

fn promote_session(
    session: &Path,
    repo_id: &str,
    upload_id: &str,
    dest_dir: &Path,
    init_git: bool,
) -> Result<SessionProgress, UploadError> {
    let state = load_state(session, repo_id, upload_id)?;
    if state.file_count == 0 {
        return Err(UploadError::EmptyUpload);
    }
    claim_destination(dest_dir)?;
    let result = move_entries(&session.join(SESSION_FILES_DIR), dest_dir).and_then(|()| {
        if init_git {
            initialize_git(dest_dir)?;
        }
        Ok(())
    });
    if result.is_err() {
        cleanup_dir(dest_dir);
    }
    result.map(|()| state.progress())
}

/// Move every top-level entry of `from` into the (already claimed) directory `to`.
fn move_entries(from: &Path, to: &Path) -> Result<(), UploadError> {
    let read_error =
        |err: std::io::Error| UploadError::Io(format!("read {}: {err}", from.display()));
    for entry in std::fs::read_dir(from).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let target = to.join(entry.file_name());
        std::fs::rename(entry.path(), &target)
            .map_err(|err| UploadError::Io(format!("move {}: {err}", target.display())))?;
    }
    Ok(())
}

/// Delete a chunked upload session; returns whether one existed.
pub(crate) fn cancel_upload_session(
    staging_root: &Path,
    repo_id: &str,
    upload_id: &str,
) -> Result<bool, UploadError> {
    let session = upload_session_dir(staging_root, repo_id, upload_id)?;
    let _guard = SESSION_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let existed = session.symlink_metadata().is_ok();
    cleanup_dir(&session);
    Ok(existed)
}

/// Best-effort removal of sessions whose last chunk is at least `max_age_ms` older than
/// `now_ms` (orphans without a readable manifest count as stale), sparing `keep`. Only
/// directories named like sessions (`<repo_id>.<upload_id>`) are touched. Callers must hold
/// `SESSION_LOCK`, so no in-flight chunk can lose its directory.
fn purge_stale_sessions(
    staging_root: &Path,
    now_ms: u64,
    max_age_ms: u64,
    keep: Option<&Path>,
) -> usize {
    let Ok(entries) = std::fs::read_dir(staging_root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_session = entry
            .file_name()
            .to_str()
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(_, upload_id)| validate_upload_id(upload_id).is_ok());
        if keep == Some(path.as_path())
            || !is_session
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let updated_ms = std::fs::read(path.join(SESSION_STATE_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SessionState>(&bytes).ok())
            .map_or(0, |state| state.updated_ms);
        if now_ms.saturating_sub(updated_ms) >= max_age_ms {
            cleanup_dir(&path);
            removed += 1;
        }
    }
    removed
}

fn load_state(session: &Path, repo_id: &str, upload_id: &str) -> Result<SessionState, UploadError> {
    let path = session.join(SESSION_STATE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(UploadError::SessionNotFound(upload_id.to_owned()));
        }
        Err(err) => return Err(UploadError::Io(format!("read {}: {err}", path.display()))),
    };
    let state: SessionState = serde_json::from_slice(&bytes)
        .map_err(|err| UploadError::Io(format!("parse {}: {err}", path.display())))?;
    if state.repo_id != repo_id {
        return Err(UploadError::SessionNotFound(upload_id.to_owned()));
    }
    Ok(state)
}

/// Persist the manifest via write-then-rename so a crash never leaves a torn file.
fn save_state(session: &Path, state: &SessionState) -> Result<(), UploadError> {
    let bytes = serde_json::to_vec(state)
        .map_err(|err| UploadError::Io(format!("encode session manifest: {err}")))?;
    let path = session.join(SESSION_STATE_FILE);
    let staged = session.join(format!("{SESSION_STATE_FILE}.tmp"));
    std::fs::write(&staged, bytes)
        .map_err(|err| UploadError::Io(format!("write {}: {err}", staged.display())))?;
    std::fs::rename(&staged, &path)
        .map_err(|err| UploadError::Io(format!("write {}: {err}", path.display())))
}

fn write_uploaded_files(dest_dir: &Path, files: &[ValidatedFile]) -> Result<(), UploadError> {
    for file in files {
        let path = dest_dir.join(&file.rel_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| UploadError::Io(format!("create {}: {err}", parent.display())))?;
        }
        std::fs::write(&path, &file.bytes)
            .map_err(|err| UploadError::Io(format!("write {}: {err}", path.display())))?;
    }
    Ok(())
}

fn initialize_git(dest_dir: &Path) -> Result<(), UploadError> {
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
            "Initial import from local folder",
        ],
    )
}

fn run_git(dest_dir: &Path, args: &[&str]) -> Result<(), UploadError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dest_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .map_err(|err| UploadError::GitInit(format!("git {}: {err}", args.join(" "))))?;
    if output.status.success() {
        return Ok(());
    }
    Err(UploadError::GitInit(format!(
        "git {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn cleanup_dir(dest_dir: &Path) {
    let _ = std::fs::remove_dir_all(dest_dir);
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        SessionLimits, SessionProgress, UploadError, ValidatedFile, cancel_upload_session,
        cleanup_dir, finalize_upload_session, purge_stale_sessions, stage_chunk_with_limits,
        stage_upload_chunk, stage_uploaded_checkout, upload_session_dir,
    };

    const REPO: &str = "sample";
    const UPLOAD: &str = "0123abcd";
    const NOW_MS: u64 = 1_700_000_000_000;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> std::io::Result<Self> {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let parent = std::env::temp_dir();
            loop {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = parent.join(format!("sace-upload-stage-{}-{id}", std::process::id()));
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
            cleanup_dir(&self.0);
        }
    }

    fn file(path: &str) -> ValidatedFile {
        ValidatedFile {
            rel_path: PathBuf::from(path),
            bytes: b"uploaded content".to_vec(),
        }
    }

    fn progress(staged_files: usize, staged_bytes: usize) -> SessionProgress {
        SessionProgress {
            staged_files,
            staged_bytes,
        }
    }

    fn chunk(
        staging: &Path,
        upload_id: &str,
        index: u32,
        files: &[ValidatedFile],
    ) -> Result<SessionProgress, UploadError> {
        stage_upload_chunk(staging, REPO, upload_id, index, files, NOW_MS)
    }

    #[test]
    fn stages_checkout_with_git() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        let files = [file("src/lib.rs"), file("README.md")];

        stage_uploaded_checkout(&destination, &files, true)?;

        for file in &files {
            assert_eq!(std::fs::read(destination.join(&file.rel_path))?, file.bytes);
        }
        assert!(destination.join(".git/HEAD").is_file());
        Ok(())
    }

    #[test]
    fn stages_checkout_without_git() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        let file = file("src/lib.rs");

        stage_uploaded_checkout(&destination, std::slice::from_ref(&file), false)?;

        assert_eq!(std::fs::read(destination.join(&file.rel_path))?, file.bytes);
        assert!(!destination.join(".git").exists());
        Ok(())
    }

    #[test]
    fn rejects_existing_destination() -> std::io::Result<()> {
        let root = TestDir::new()?;
        let sentinel = root.0.join("existing.txt");
        std::fs::write(&sentinel, b"original")?;

        assert_eq!(
            stage_uploaded_checkout(&root.0, &[file("existing.txt")], false),
            Err(UploadError::DestinationExists(root.0.display().to_string()))
        );
        assert_eq!(std::fs::read(sentinel)?, b"original");
        Ok(())
    }

    #[test]
    fn cleans_up_after_a_write_failure() -> std::io::Result<()> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        let files = [file("src"), file("src/lib.rs")];

        assert!(matches!(
            stage_uploaded_checkout(&destination, &files, false),
            Err(UploadError::Io(_))
        ));
        assert!(!destination.exists());
        Ok(())
    }

    #[test]
    fn stages_multiple_chunks_and_finalizes_checkout() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let staging = root.0.join("staging");
        let destination = root.0.join("checkout");
        let first = [file("src/lib.rs"), file("README.md")];
        let second = [file("src/main.rs")];

        assert_eq!(chunk(&staging, UPLOAD, 0, &first)?, progress(2, 32));
        assert_eq!(chunk(&staging, UPLOAD, 1, &second)?, progress(3, 48));
        let session = upload_session_dir(&staging, REPO, UPLOAD)?;
        assert!(session.join("files").join("src").join("main.rs").is_file());
        assert!(!destination.exists());

        assert_eq!(
            finalize_upload_session(&staging, REPO, UPLOAD, &destination, true)?,
            progress(3, 48)
        );
        for file in first.iter().chain(&second) {
            assert_eq!(std::fs::read(destination.join(&file.rel_path))?, file.bytes);
        }
        assert!(destination.join(".git/HEAD").is_file());
        assert!(!session.exists());
        Ok(())
    }

    #[test]
    fn enforces_cumulative_byte_limit_across_chunks() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let limits = SessionLimits {
            max_files: 10,
            max_bytes: 20,
        };
        let stage = |index, files: &[ValidatedFile]| {
            stage_chunk_with_limits(&root.0, REPO, UPLOAD, index, files, NOW_MS, limits)
        };
        stage(0, &[file("a.txt")])?;
        assert_eq!(
            stage(1, &[file("b.txt")]),
            Err(UploadError::SessionTooLarge(32))
        );
        assert!(!upload_session_dir(&root.0, REPO, UPLOAD)?.exists());
        Ok(())
    }

    #[test]
    fn enforces_cumulative_file_limit_across_chunks() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let limits = SessionLimits {
            max_files: 2,
            max_bytes: 1024,
        };
        let stage = |index, files: &[ValidatedFile]| {
            stage_chunk_with_limits(&root.0, REPO, UPLOAD, index, files, NOW_MS, limits)
        };
        stage(0, &[file("a.txt"), file("b.txt")])?;
        assert_eq!(
            stage(1, &[file("c.txt")]),
            Err(UploadError::SessionTooManyFiles(3))
        );
        assert!(!upload_session_dir(&root.0, REPO, UPLOAD)?.exists());
        Ok(())
    }

    #[test]
    fn rejects_unknown_and_out_of_order_chunks() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        assert_eq!(
            chunk(&root.0, UPLOAD, 1, &[file("a.txt")]),
            Err(UploadError::SessionNotFound(UPLOAD.to_owned()))
        );
        chunk(&root.0, UPLOAD, 0, &[file("a.txt")])?;
        assert_eq!(
            chunk(&root.0, UPLOAD, 2, &[file("b.txt")]),
            Err(UploadError::ChunkOutOfOrder {
                expected: 1,
                received: 2
            })
        );
        assert!(!upload_session_dir(&root.0, REPO, UPLOAD)?.exists());
        Ok(())
    }

    #[test]
    fn rejects_case_folded_duplicates_across_chunks() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        chunk(&root.0, UPLOAD, 0, &[file("Src/Lib.rs")])?;
        assert_eq!(
            chunk(&root.0, UPLOAD, 1, &[file("src/lib.rs")]),
            Err(UploadError::DuplicatePath("src/lib.rs".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn rejects_traversal_ids_without_touching_disk() -> std::io::Result<()> {
        let root = TestDir::new()?;
        let staging = root.0.join("staging");
        let destination = root.0.join("checkout");
        for id in [
            "../../../etc",
            "..",
            "abcd/../../x",
            "abcdefgh/..",
            "abcdefgh\\..",
        ] {
            assert!(
                matches!(
                    chunk(&staging, id, 0, &[file("a.txt")]),
                    Err(UploadError::InvalidUploadId(_))
                ),
                "{id}"
            );
            assert!(matches!(
                cancel_upload_session(&staging, REPO, id),
                Err(UploadError::InvalidUploadId(_))
            ));
            assert!(matches!(
                finalize_upload_session(&staging, REPO, id, &destination, false),
                Err(UploadError::InvalidUploadId(_))
            ));
        }
        for repo_id in ["../evil", ".hidden", "a/b", ""] {
            assert!(matches!(
                upload_session_dir(&staging, repo_id, UPLOAD),
                Err(UploadError::InvalidPath(_))
            ));
        }
        assert!(!staging.exists());
        assert!(!destination.exists());
        Ok(())
    }

    #[test]
    fn session_directories_never_collide() -> Result<(), UploadError> {
        let root = PathBuf::from("staging");
        assert_ne!(
            upload_session_dir(&root, "a-b", "cdefghij")?,
            upload_session_dir(&root, "a", "b-cdefghij")?
        );
        assert_eq!(
            upload_session_dir(&root, REPO, UPLOAD)?,
            root.join("sample.0123abcd")
        );
        Ok(())
    }

    #[test]
    fn cancel_removes_partial_session() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        chunk(&root.0, UPLOAD, 0, &[file("a.txt")])?;
        let session = upload_session_dir(&root.0, REPO, UPLOAD)?;
        assert!(session.is_dir());

        assert!(cancel_upload_session(&root.0, REPO, UPLOAD)?);
        assert!(!session.exists());
        assert!(!cancel_upload_session(&root.0, REPO, UPLOAD)?);
        assert_eq!(
            finalize_upload_session(&root.0, REPO, UPLOAD, &root.0.join("checkout"), false),
            Err(UploadError::SessionNotFound(UPLOAD.to_owned()))
        );
        Ok(())
    }

    #[test]
    fn finalize_keeps_existing_destination_and_drops_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        std::fs::create_dir(&destination)?;
        std::fs::write(destination.join("keep.txt"), b"original")?;
        chunk(&root.0, UPLOAD, 0, &[file("a.txt")])?;

        assert_eq!(
            finalize_upload_session(&root.0, REPO, UPLOAD, &destination, false),
            Err(UploadError::DestinationExists(
                destination.display().to_string()
            ))
        );
        assert_eq!(std::fs::read(destination.join("keep.txt"))?, b"original");
        assert!(!upload_session_dir(&root.0, REPO, UPLOAD)?.exists());
        Ok(())
    }

    #[test]
    fn purges_only_stale_sessions() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        chunk(&root.0, UPLOAD, 0, &[file("a.txt")])?;
        let session = upload_session_dir(&root.0, REPO, UPLOAD)?;
        let orphan = root.0.join("orphan.abcdefgh");
        std::fs::create_dir(&orphan)?;
        let unrelated = root.0.join("checkout");
        std::fs::create_dir(&unrelated)?;
        let thirty_minutes = 30 * 60 * 1000;

        assert_eq!(
            purge_stale_sessions(
                &root.0,
                NOW_MS + 60_000,
                thirty_minutes,
                Some(session.as_path())
            ),
            1
        );
        assert!(!orphan.exists());
        assert!(unrelated.is_dir());
        assert_eq!(
            purge_stale_sessions(&root.0, NOW_MS + 60_000, thirty_minutes, None),
            0
        );
        assert!(session.is_dir());
        assert_eq!(
            purge_stale_sessions(&root.0, NOW_MS + thirty_minutes, thirty_minutes, None),
            1
        );
        assert!(!session.exists());
        Ok(())
    }

    #[test]
    fn new_chunk_purges_abandoned_sessions() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        chunk(&root.0, "abandoned", 0, &[file("a.txt")])?;
        let abandoned = upload_session_dir(&root.0, REPO, "abandoned")?;
        let later = NOW_MS + 31 * 60 * 1000;
        stage_upload_chunk(&root.0, REPO, UPLOAD, 0, &[file("a.txt")], later)?;
        assert!(!abandoned.exists());
        assert!(upload_session_dir(&root.0, REPO, UPLOAD)?.is_dir());
        Ok(())
    }
}
