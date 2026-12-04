//! Regression suite for #223: `pull_from_git` must never hand a caller-supplied (or
//! `[bridges.git]`-supplied) remote, branch or tracking ref to `git` as an option, a URL or an
//! unconfigured remote. Every hostile value is refused before `git fetch` runs, so an
//! `--upload-pack=<cmd>` payload never executes, whether or not the pull fetches.
//!
//! Hermetic: a bare local `origin` with one commit and a clone of it; the store and adapter are
//! empty because every refusal happens before the first store read.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_engine::{MemoryStore, RouterAdapter};
use sace_git::{GitBridgeError, PullOptions, PullReport, pull_from_git};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-223-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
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
}

/// A scratch dir holding a bare `origin.git` with one commit on `main` and its clone `work`.
fn fixture(tag: &str) -> (PathBuf, PathBuf) {
    let base = scratch(tag);
    let origin = base.join("origin.git");
    let origin_str = origin.to_str().unwrap();
    git(&base, &["init", "-q", "--bare", "-b", "main", origin_str]);
    git(&base, &["init", "-q", "-b", "main", "seed"]);
    let seed = base.join("seed");
    fs::write(seed.join("a.txt"), "a\n").unwrap();
    git(&seed, &["add", "a.txt"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "a",
        ],
    );
    git(&seed, &["push", "-q", origin_str, "main"]);
    git(&base, &["clone", "-q", origin_str, "work"]);
    let work = base.join("work");
    (base, work)
}

fn pull(repo: &Path, opts: &PullOptions<'_>) -> Result<PullReport, GitBridgeError> {
    let mut store = MemoryStore::new();
    let adapter = RouterAdapter::new();
    pull_from_git(&mut store, &adapter, repo, opts)
}

fn assert_refused(result: Result<PullReport, GitBridgeError>, needle: &str) {
    match result {
        Err(GitBridgeError::Invalid(msg)) => {
            assert!(
                msg.contains(needle),
                "refusal `{msg}` does not name `{needle}`"
            );
        }
        other => panic!("expected an `invalid input` refusal naming `{needle}`, got {other:?}"),
    }
}

#[test]
fn upload_pack_remote_is_refused_and_never_executed() {
    let (base, work) = fixture("upload-pack");
    let marker = base.join("pwned");
    let remote = format!("--upload-pack=touch {}", marker.display());
    for fetch in [true, false] {
        let opts = PullOptions {
            remote: &remote,
            fetch,
            ..PullOptions::default()
        };
        assert_refused(pull(&work, &opts), "invalid remote");
        assert!(
            !marker.exists(),
            "the --upload-pack payload ran (fetch: {fetch})"
        );
    }
}

#[test]
fn option_like_and_url_like_remotes_are_refused() {
    let (base, work) = fixture("option-like");
    let marker = base.join("ext-pwned");
    let ext = format!("ext::sh -c touch% {}", marker.display());
    for remote in [
        "-v",
        "--all",
        "--upload-pack=sh",
        ext.as_str(),
        "ext::sh",
        "file:///nonexistent/repo.git",
        "origin main",
        "",
    ] {
        let opts = PullOptions {
            remote,
            ..PullOptions::default()
        };
        assert_refused(pull(&work, &opts), "invalid remote");
    }
    assert!(!marker.exists(), "the ext:: payload ran");
}

#[test]
fn unconfigured_remotes_are_refused_even_when_plain() {
    let (base, work) = fixture("unconfigured");
    let origin_path = base.join("origin.git");
    for remote in ["upstream", origin_path.to_str().unwrap(), "../origin.git"] {
        for fetch in [true, false] {
            let opts = PullOptions {
                remote,
                fetch,
                ..PullOptions::default()
            };
            assert_refused(pull(&work, &opts), "remote `");
        }
    }
}

#[test]
fn hostile_branch_and_tracking_ref_names_are_refused() {
    let (_base, work) = fixture("names");
    for remote_branch in [
        "-v",
        "--upload-pack=sh",
        "main:refs/heads/x",
        "main^{tree}",
        "@{-1}",
        "a..b",
    ] {
        let opts = PullOptions {
            remote_branch,
            ..PullOptions::default()
        };
        assert_refused(pull(&work, &opts), "invalid branch");
    }
    for tracking_ref in ["--x", "main", "a b", "x@{1}", ""] {
        let opts = PullOptions {
            tracking_ref,
            fetch: false,
            ..PullOptions::default()
        };
        assert_refused(pull(&work, &opts), "invalid tracking_ref");
    }
}

#[test]
fn configured_plain_names_pass_validation_and_fetch() {
    let (_base, work) = fixture("control");
    // Validation lets the configured `origin` through: the fetch runs and the pull stops at
    // the next step (no recorded cursor), not at a name check.
    assert_refused(
        pull(&work, &PullOptions::default()),
        "no Git cursor recorded",
    );
}

/// #234: `opts.from` reaches `git rev-parse`; an option-like value (`--all`, `-q`,
/// `--git-dir=...`) is refused as an invalid revision before any `git` runs, whether or not the
/// pull fetches, and never reaches `rev-parse` as an option.
#[test]
fn option_like_from_revisions_are_refused() {
    let (base, work) = fixture("from");
    let git_dir = format!("--git-dir={}", base.join("origin.git").display());
    for from in [
        "--all",
        "-q",
        git_dir.as_str(),
        "--output=/tmp/x",
        "-",
        "a b",
    ] {
        for fetch in [true, false] {
            let opts = PullOptions {
                from: Some(from),
                fetch,
                ..PullOptions::default()
            };
            assert_refused(pull(&work, &opts), "invalid Git revision");
        }
    }
}

/// #234: `sync_from_git` validates `from` and `to` the same way.
#[test]
fn sync_from_git_refuses_option_like_revisions() {
    let (_base, work) = fixture("sync-from");
    let mut store = MemoryStore::new();
    let adapter = RouterAdapter::new();
    for (from, to) in [
        ("--all", None),
        ("-q", None),
        ("HEAD", Some("--all")),
        ("HEAD", Some("--git-dir=/")),
    ] {
        let result =
            sace_git::sync_from_git(&mut store, &adapter, &work, from, to, "main", Some("main"));
        match result {
            Err(GitBridgeError::Invalid(msg)) => {
                assert!(msg.contains("invalid Git revision"), "{from} {to:?}: {msg}");
            }
            other => panic!("{from} {to:?}: expected a refusal, got {other:?}"),
        }
    }
}
