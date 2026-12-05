//! Regression suite for #302: `advance_worktree` and `pull_from_git_advancing_worktree` must never
//! advance a detached `HEAD`, never advance during an in-progress Git operation, and never mutate
//! the live checkout before `sync_from_git` succeeds in the SACE store.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_adapter_md::MarkdownAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
use sace_git::{
    GitBridgeError, PullOptions, WorktreeSync, advance_worktree, pull_from_git_advancing_worktree,
    sync_from_git,
};
use sace_model::{Commit, Snapshot};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sace-git-302-{tag}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_commit(dir: &Path, msg: &str) -> String {
    git(
        dir,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            msg,
        ],
    );
    git(dir, &["rev-parse", "HEAD"])
}

fn is_detached_head(dir: &Path) -> bool {
    !sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()
        .unwrap()
        .status
        .success()
}

struct FailingImportAdapter {
    inner: MarkdownAdapter,
    error: String,
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for FailingImportAdapter => |this| &this.inner;
    fn import_files(&self, _repo_root: &str, _rel_paths: &[String]) -> Result<Snapshot, String> {
        Err(self.error.clone())
    }
}

struct PullFixture {
    _scratch: Scratch,
    work: PathBuf,
    base_sha: String,
    tip_sha: String,
    store: MemoryStore,
    root_commit: String,
}

/// Bare `origin.git` with `base_sha` (`a.md`) and upstream `tip_sha` (`a.md` + `b.md`), a clone
/// `work` still at `base_sha`, and a SACE `MemoryStore` imported at `base_sha`.
fn setup_fixture(tag: &str) -> PullFixture {
    let scratch = Scratch::new(tag);
    let origin = scratch.0.join("origin.git");
    let origin_str = origin.to_str().unwrap();
    git(
        &scratch.0,
        &["init", "-q", "--bare", "-b", "main", origin_str],
    );

    let seed = scratch.0.join("seed");
    git(&scratch.0, &["init", "-q", "-b", "main", "seed"]);
    git(&seed, &["config", "core.autocrlf", "false"]);
    fs::write(seed.join("a.md"), "# Alpha\n\ninitial body\n").unwrap();
    git(&seed, &["add", "a.md"]);
    let base_sha = git_commit(&seed, "base");
    git(&seed, &["push", "-q", origin_str, "main"]);

    let work = scratch.0.join("work");
    git(
        &scratch.0,
        &[
            "clone",
            "-q",
            "--config",
            "core.autocrlf=false",
            origin_str,
            "work",
        ],
    );
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), base_sha);

    // Import the baseline checkout into SACE before upstream advances.
    let adapter = MarkdownAdapter::new();
    let base_snap = adapter.import_repo(work.to_str().unwrap()).unwrap();
    let mut store = MemoryStore::default();
    let snap_id = store.put_snapshot(base_snap).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snap_id, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.cas_ref("origin-main", None, root.clone()).unwrap();
    store.record_git_sha(&base_sha, &root).unwrap();
    store
        .record_git_ref_cursor("origin-main", &base_sha, &root)
        .unwrap();

    // Advance upstream `origin/main` with a second commit that `work` does not have yet.
    fs::write(seed.join("a.md"), "# Alpha\n\nupdated body\n").unwrap();
    fs::write(seed.join("b.md"), "# Beta\n\nnew file\n").unwrap();
    git(&seed, &["add", "a.md", "b.md"]);
    let tip_sha = git_commit(&seed, "upstream");
    git(&seed, &["push", "-q", origin_str, "main"]);

    PullFixture {
        _scratch: scratch,
        work,
        base_sha,
        tip_sha,
        store,
        root_commit: root,
    }
}

#[test]
fn detached_head_is_never_advanced_by_advance_worktree_or_pull() {
    let mut fx = setup_fixture("detached");
    git(&fx.work, &["checkout", "--quiet", "--detach", "HEAD"]);
    assert!(is_detached_head(&fx.work));

    // Direct `advance_worktree` call on a detached HEAD checkout must skip without moving HEAD.
    git(&fx.work, &["fetch", "--quiet", "origin", "main"]);
    let direct = advance_worktree(&fx.work, &fx.tip_sha, "origin", "main");
    assert!(
        matches!(direct, WorktreeSync::Skipped { ref reason } if reason.contains("local branch")),
        "expected Skipped on detached HEAD, got {direct:?}"
    );
    assert!(is_detached_head(&fx.work));
    assert_eq!(git(&fx.work, &["rev-parse", "HEAD"]), fx.base_sha);
    assert!(!fx.work.join("b.md").exists());

    // `pull_from_git_advancing_worktree` lands the SACE merge cleanly while leaving detached HEAD
    // strictly untouched on disk.
    let adapter = MarkdownAdapter::new();
    let opts = PullOptions::default();
    let report =
        pull_from_git_advancing_worktree(&mut fx.store, &adapter, &fx.work, &opts, "main").unwrap();
    assert!(report.merged);
    assert!(
        matches!(report.worktree, Some(WorktreeSync::Skipped { ref reason }) if reason.contains("local branch")),
        "expected worktree Skipped on detached HEAD, got {:?}",
        report.worktree
    );
    assert!(is_detached_head(&fx.work));
    assert_eq!(git(&fx.work, &["rev-parse", "HEAD"]), fx.base_sha);
    assert_eq!(
        fs::read_to_string(fx.work.join("a.md")).unwrap(),
        "# Alpha\n\ninitial body\n"
    );
    assert!(!fx.work.join("b.md").exists());
}

#[test]
fn failed_import_in_sync_from_git_never_mutates_live_checkout() {
    let mut fx = setup_fixture("failed-import");
    let failing = FailingImportAdapter {
        inner: MarkdownAdapter::new(),
        error: "lean import_files failed: missing rel_paths".to_string(),
    };

    let opts = PullOptions::default();
    let err = pull_from_git_advancing_worktree(&mut fx.store, &failing, &fx.work, &opts, "main")
        .unwrap_err();
    assert!(
        matches!(&err, GitBridgeError::Adapter(msg) if msg.contains("missing rel_paths")),
        "expected adapter error, got {err:?}"
    );

    // Live checkout HEAD, branch, and working tree must be completely untouched.
    assert_eq!(git(&fx.work, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&fx.work, &["rev-parse", "HEAD"]), fx.base_sha);
    assert_eq!(
        fs::read_to_string(fx.work.join("a.md")).unwrap(),
        "# Alpha\n\ninitial body\n"
    );
    assert!(!fx.work.join("b.md").exists());
    // SACE store refs and cursor remain strictly at the pre-sync baseline.
    assert_eq!(fx.store.get_ref("main").unwrap(), fx.root_commit);
    assert_eq!(fx.store.get_ref("origin-main").unwrap(), fx.root_commit);
    assert_eq!(
        fx.store.get_git_ref_cursor("origin-main").unwrap(),
        Some((fx.base_sha.clone(), fx.root_commit.clone()))
    );

    // Direct `sync_from_git` failure also leaves the live checkout untouched.
    let direct_err = sync_from_git(
        &mut fx.store,
        &failing,
        &fx.work,
        &fx.base_sha,
        Some(&fx.tip_sha),
        "origin-main",
        None,
    )
    .unwrap_err();
    assert!(
        matches!(&direct_err, GitBridgeError::Adapter(msg) if msg.contains("missing rel_paths")),
        "expected adapter error from sync_from_git, got {direct_err:?}"
    );
    assert_eq!(git(&fx.work, &["rev-parse", "HEAD"]), fx.base_sha);
    assert!(!fx.work.join("b.md").exists());
}

#[test]
fn successful_pull_advances_normal_branch_checkout_after_sync() {
    let mut fx = setup_fixture("success");
    let adapter = MarkdownAdapter::new();
    let opts = PullOptions::default();

    let report =
        pull_from_git_advancing_worktree(&mut fx.store, &adapter, &fx.work, &opts, "main").unwrap();
    assert!(report.merged);
    assert_eq!(report.sync.git_to, fx.tip_sha);
    assert_eq!(
        report.worktree,
        Some(WorktreeSync::Advanced {
            from: fx.base_sha.clone(),
            to: fx.tip_sha.clone(),
        })
    );

    // Live checkout advanced cleanly to `tip_sha` on branch `main`.
    assert_eq!(git(&fx.work, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&fx.work, &["rev-parse", "HEAD"]), fx.tip_sha);
    assert_eq!(
        fs::read_to_string(fx.work.join("a.md")).unwrap(),
        "# Alpha\n\nupdated body\n"
    );
    assert_eq!(
        fs::read_to_string(fx.work.join("b.md")).unwrap(),
        "# Beta\n\nnew file\n"
    );
    // SACE store has already landed the synced commit on both `origin-main` and `main`.
    assert_ne!(fx.store.get_ref("main").unwrap(), fx.root_commit);
    assert_eq!(
        fx.store.get_ref("main").unwrap(),
        fx.store.get_ref("origin-main").unwrap()
    );
    assert_eq!(
        fx.store.get_git_ref_cursor("origin-main").unwrap(),
        Some((fx.tip_sha, fx.store.get_ref("origin-main").unwrap()))
    );
}

#[test]
fn in_progress_merge_is_skipped_by_advance_worktree() {
    let fx = setup_fixture("in-progress-merge");
    git(&fx.work, &["fetch", "--quiet", "origin", "main"]);

    // Create an unrelated side commit and start a `--no-commit -s ours` merge so `MERGE_HEAD`
    // exists while `git status --porcelain --untracked-files=no` is empty.
    git(&fx.work, &["switch", "-qc", "side"]);
    fs::write(fx.work.join("side.txt"), "side\n").unwrap();
    git(&fx.work, &["add", "side.txt"]);
    let side_sha = git_commit(&fx.work, "side");
    git(&fx.work, &["switch", "-q", "main"]);
    git(
        &fx.work,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "merge",
            "--no-commit",
            "--no-ff",
            "-s",
            "ours",
            &side_sha,
        ],
    );
    assert_eq!(
        git(&fx.work, &["status", "--porcelain", "--untracked-files=no"]),
        ""
    );

    let outcome = advance_worktree(&fx.work, &fx.tip_sha, "origin", "main");
    assert!(
        matches!(
            outcome,
            WorktreeSync::Skipped { ref reason }
                if reason.contains("Git operation in progress (MERGE_HEAD)")
        ),
        "expected Skipped citing Git operation in progress (MERGE_HEAD), got {outcome:?}"
    );
    assert_eq!(git(&fx.work, &["rev-parse", "HEAD"]), fx.base_sha);
    assert!(!fx.work.join("b.md").exists());
}
