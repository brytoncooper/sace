//! Regression suite for issue #94: repeated surgical `export_git` into ONE Git checkout must not
//! leave stale SACE output on disk when a file returns to its base (`base_ref`) state.
//!
//! The issue's workflow: every export diffs against the ORIGINAL base snapshot (`base_ref` = the
//! import commit) and uses the checkout itself as both `base_dir` and `out_dir`. Before the fix a
//! container whose target projection equals the base is skipped, so:
//!
//! 1. a file edited in SACE commit 1 and reverted to base in commit 2 stays dirty on disk,
//! 2. a brand-new file created in commit 1 and deleted in commit 2 stays behind untracked,
//! 3. a base file deleted in commit 1 and restored in commit 2 stays deleted on disk,
//!
//! while unrelated human edits (files SACE never changed) must survive every export byte for
//! byte, and the exporter must leave no tracking metadata visible to `git status`.
//!
//! Hermetic: a tiny test-local `WholeFileAdapter` (one whole-file symbol per `.txt` file,
//! byte-exact projection, mirroring the built-in text adapter) stands in for any language, and
//! each "SACE commit" is the snapshot it imports from a scratch tree holding exactly that
//! commit's files: no store, no sidecar, no extra dependency.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_engine::slice::text_changed_containers;
use sace_engine::{CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode};
use sace_git::{SurgicalExportReport, export_surgical};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const A_BASE: &str = "alpha\nshared line\nend of a\n";
const C_BASE: &str = "charlie\nowned by a human\n";
const D_BASE: &str = "delta\nbase file SACE may delete and restore\n";

/// Uncommitted human edit to `c.txt`, a file no SACE commit ever changes.
const C_HUMAN: &str = "charlie\nowned by a human\nUNCOMMITTED HUMAN EDIT\n";

/// Untracked human file the text adapter WOULD select, but that is in no SACE snapshot.
const HUMAN_FILE: &str = "human/untracked.txt";

const HUMAN_UNTRACKED: &str = "scratch notes a human keeps out of SACE\n";

/// Brand-new file (in a brand-new nested directory) that SACE creates and later deletes.
const B_PATH: &str = "notes/new/b.txt";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// The committed base tree (and the SACE base snapshot's files).
fn base_files() -> Vec<(&'static str, &'static str)> {
    vec![("a.txt", A_BASE), ("c.txt", C_BASE), ("d.txt", D_BASE)]
}

/// The base tree with `edits` added or replaced and the `removed` paths dropped.
fn tree<'a>(edits: &[(&'a str, &'a str)], removed: &[&str]) -> Vec<(&'a str, &'a str)> {
    let mut files: BTreeMap<&'a str, &'a str> = base_files().into_iter().collect();
    files.retain(|rel, _| !removed.iter().any(|gone| gone == rel));
    for &(rel, text) in edits {
        files.insert(rel, text);
    }
    files.into_iter().collect()
}

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-94-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace-test",
            "-c",
            "user.email=sace-test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }
}

/// Minimal hermetic stand-in for the built-in text adapter: every `.txt` file is ONE container
/// holding ONE whole-file symbol whose body is the file's exact text (byte-exact projection).
/// Uses only `sace-engine` / `sace-model`, which `sace-git` already depends on.
#[derive(Debug)]
struct WholeFileAdapter;

impl WholeFileAdapter {
    const LANGUAGE: &'static str = "wholefile";

    fn contract() -> Contract {
        Contract::new(Self::LANGUAGE, "text: document")
    }

    /// Snapshot of `files` (repo-relative `/`-separated path, exact text); ids derive from the
    /// path only, so the same file imports to the same symbol in every snapshot.
    fn build(files: &[(String, String)]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (rel, text) in files {
            let slug: String = rel
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let cid = format!("ctr_wf_{slug}");
            let mut sv = SymbolVersion {
                symbol_id: format!("sym_wf_{slug}"),
                alive: true,
                language: Self::LANGUAGE.into(),
                kind: "document".into(),
                display_name: "document".into(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: String::new(),
                body: text.clone(),
                contract: Self::contract(),
                refs: BTreeSet::new(),
                order_rank: 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(1),
            };
            sv.rehash();
            let mut ctr = Container::new(cid, Self::LANGUAGE, Self::LANGUAGE, rel, true);
            ctr.members = vec![sv.symbol_id.clone()];
            ctr.rehash();
            snap.symbols.insert(sv.symbol_id.clone(), sv);
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        snap.compute_id();
        snap
    }

    /// Every `.txt` file under `dir` (skipping `.git`) as `(repo-relative path, text)`.
    fn discover(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) -> Result<(), String> {
        let entries = fs::read_dir(dir).map_err(|e| format!("list {}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                if !path.ends_with(".git") {
                    Self::discover(root, &path, out)?;
                }
            } else if path.extension().is_some_and(|ext| ext == "txt") {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = fs::read_to_string(&path).map_err(|e| format!("read {rel}: {e}"))?;
                out.push((rel, text));
            }
        }
        Ok(())
    }
}

impl LanguageAdapter for WholeFileAdapter {
    fn language(&self) -> &str {
        Self::LANGUAGE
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

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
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

    /// The live member bodies concatenated verbatim (exactly one member per container).
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = String::new();
        let mut map = Vec::new();
        for sv in ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
        {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        _symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((BTreeSet::new(), Self::contract()))
    }

    fn parse_symbol(&self, _body: &str) -> Result<ParsedSymbol, String> {
        Ok(ParsedSymbol {
            ok: true,
            kind: Some("document".into()),
            namespace: Some("value".into()),
            display_name: Some("document".into()),
            visibility: Some("public".into()),
            contract: Some(Self::contract()),
            ..ParsedSymbol::default()
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let mut files = Vec::new();
        Self::discover(root, root, &mut files)?;
        files.sort();
        Ok(Self::build(&files))
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let files = rel_paths
            .iter()
            .filter_map(|path| {
                fs::read_to_string(Path::new(repo_root).join(path))
                    .ok()
                    .map(|text| (path.clone(), text))
            })
            .collect::<Vec<_>>();
        Ok(Self::build(&files))
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        Path::new(path)
            .extension()
            .is_some_and(|ext| ext == "txt")
            .then(|| Self::LANGUAGE.to_owned())
    }
}

/// One Git checkout that every surgical export of a test writes into, plus the SACE base snapshot
/// imported from its committed files.
struct Checkout {
    root: PathBuf,
    repo: PathBuf,
    adapter: WholeFileAdapter,
    base: Snapshot,
    commits: u32,
}

impl Checkout {
    /// A fresh Git checkout holding the committed base files, and the base snapshot imported from it.
    fn new(tag: &str) -> Self {
        let root = scratch(tag);
        let repo = root.join("checkout");
        write_files(&repo, &base_files());
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "--no-verify", "-m", "base"]);
        let adapter = WholeFileAdapter;
        let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();
        assert_eq!(
            base.containers.len(),
            base_files().len(),
            "every base file must be one text container"
        );
        Self {
            root,
            repo,
            adapter,
            base,
            commits: 0,
        }
    }

    /// The snapshot of a SACE commit whose tree is exactly `files`.
    fn sace_commit(&mut self, files: &[(&str, &str)]) -> Snapshot {
        self.commits += 1;
        let dir = self.root.join(format!("sace-commit-{}", self.commits));
        write_files(&dir, files);
        self.adapter.import_repo(dir.to_str().unwrap()).unwrap()
    }

    /// #94's flow: surgical export of `target` against the ORIGINAL base, into the checkout itself.
    fn export(&self, target: &Snapshot) -> SurgicalExportReport {
        self.export_from(&self.base, target)
    }

    fn export_from(&self, base: &Snapshot, target: &Snapshot) -> SurgicalExportReport {
        export_surgical(&self.adapter, base, target, &self.repo, &self.repo)
            .unwrap_or_else(|e| panic!("surgical export failed: {e}"))
    }

    /// Sorted `git status --porcelain` lines, untracked files listed individually.
    fn status(&self) -> Vec<String> {
        let mut lines: Vec<String> = git(
            &self.repo,
            &["status", "--porcelain", "--untracked-files=all"],
        )
        .lines()
        .map(str::to_owned)
        .collect();
        lines.sort();
        lines
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.repo.join(rel)).unwrap_or_else(|e| panic!("read `{rel}`: {e}"))
    }

    fn exists(&self, rel: &str) -> bool {
        self.repo.join(rel).exists()
    }

    /// Precondition of every revert step: the SACE commit really matches base in SACE.
    fn assert_equals_base_in_sace(&self, snap: &Snapshot, ctx: &str) {
        let changed = text_changed_containers(&self.base, snap);
        assert!(
            changed.is_empty(),
            "{ctx}: the SACE commit must match base, changed: {changed:?}"
        );
    }

    /// The checkout is byte-identical to the base commit: clean status, base bytes, no `b.txt`.
    fn assert_matches_base(&self, ctx: &str) {
        assert_eq!(
            self.status(),
            Vec::<String>::new(),
            "{ctx}: `git status --porcelain` must be empty"
        );
        for (rel, text) in base_files() {
            assert_eq!(
                self.read(rel),
                text,
                "{ctx}: `{rel}` must match base byte for byte"
            );
        }
        assert!(!self.exists(B_PATH), "{ctx}: `{B_PATH}` must be gone");
    }

    fn assert_human_edits_intact(&self, ctx: &str) {
        assert_eq!(
            self.read("c.txt"),
            C_HUMAN,
            "{ctx}: the human edit to `c.txt` was clobbered"
        );
        assert_eq!(
            self.read(HUMAN_FILE),
            HUMAN_UNTRACKED,
            "{ctx}: the untracked human file was clobbered"
        );
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// (1) Edit `a.txt` in SACE commit 1 -> export -> revert it to base in commit 2 -> export: the
/// checkout is clean and `a.txt` holds the base bytes again (the exact #94 repro).
#[test]
fn edited_file_reverted_to_base_is_restored_on_disk() {
    let mut co = Checkout::new("revert-edit");
    let a_edit = "alpha\nshared line EDITED IN SACE\nend of a\n";
    let edited = co.sace_commit(&tree(&[("a.txt", a_edit)], &[]));
    let report = co.export(&edited);
    assert_eq!(report.files_written, ["a.txt"], "{report:?}");
    assert_eq!(co.status(), [" M a.txt"]);
    assert_eq!(co.read("a.txt"), a_edit);

    // Re-exporting the same commit changes nothing.
    co.export(&edited);
    assert_eq!(co.status(), [" M a.txt"]);
    assert_eq!(co.read("a.txt"), a_edit);

    let reverted = co.sace_commit(&base_files());
    co.assert_equals_base_in_sace(&reverted, "revert");
    co.export(&reverted);
    co.assert_matches_base("export of the revert");

    // Exporting the revert again stays clean.
    co.export(&reverted);
    co.assert_matches_base("re-export of the revert");
}

/// (2) Create `notes/new/b.txt` in SACE commit 1 -> export -> delete it in commit 2 -> export: the
/// file is removed and `git status` is clean.
#[test]
fn new_file_deleted_in_a_later_commit_is_removed_from_disk() {
    let mut co = Checkout::new("delete-new");
    let b_text = "bravo\nbrand-new file created in SACE\n";
    let created = co.sace_commit(&tree(&[(B_PATH, b_text)], &[]));
    let report = co.export(&created);
    assert_eq!(report.files_written, [B_PATH], "{report:?}");
    assert_eq!(co.status(), ["?? notes/new/b.txt"]);
    assert_eq!(co.read(B_PATH), b_text);

    let deleted = co.sace_commit(&base_files());
    co.assert_equals_base_in_sace(&deleted, "delete");
    co.export(&deleted);
    co.assert_matches_base("export of the delete");
}

/// (2b) Delete base file `d.txt` in SACE commit 1 -> export -> restore it to base in commit 2 ->
/// export: `d.txt` is back with its base bytes and `git status` is clean.
#[test]
fn base_file_deleted_then_restored_in_sace_is_restored_on_disk() {
    let mut co = Checkout::new("restore-deleted");
    let removed = co.sace_commit(&tree(&[], &["d.txt"]));
    let report = co.export(&removed);
    assert_eq!(report.files_deleted, ["d.txt"], "{report:?}");
    assert_eq!(co.status(), [" D d.txt"]);
    assert!(!co.exists("d.txt"));

    let restored = co.sace_commit(&base_files());
    co.assert_equals_base_in_sace(&restored, "restore");
    co.export(&restored);
    co.assert_matches_base("export of the restore");
}

/// (3) An uncommitted human edit to `c.txt` and an untracked human `.txt` file, neither ever
/// touched by SACE, survive repeated surgical export + revert of `a.txt` byte for byte.
#[test]
fn unrelated_human_edits_survive_repeated_export_and_revert() {
    let mut co = Checkout::new("human-edits");
    write_files(
        &co.repo,
        &[("c.txt", C_HUMAN), (HUMAN_FILE, HUMAN_UNTRACKED)],
    );
    co.assert_human_edits_intact("before any export");
    for round in 1..=3 {
        let ctx = format!("round {round}");
        let a_edit = format!("alpha\nshared line, round {round}\nend of a\n");
        let edited = co.sace_commit(&tree(&[("a.txt", a_edit.as_str())], &[]));
        co.export(&edited);
        assert_eq!(
            co.status(),
            [" M a.txt", " M c.txt", "?? human/untracked.txt"],
            "{ctx}: edit"
        );
        assert_eq!(co.read("a.txt"), a_edit, "{ctx}: edit");
        co.assert_human_edits_intact(&ctx);

        let reverted = co.sace_commit(&base_files());
        co.assert_equals_base_in_sace(&reverted, &ctx);
        co.export(&reverted);
        assert_eq!(
            co.status(),
            [" M c.txt", "?? human/untracked.txt"],
            "{ctx}: only the human edits may remain after the revert"
        );
        assert_eq!(co.read("a.txt"), A_BASE, "{ctx}: revert");
        assert_eq!(co.read("d.txt"), D_BASE, "{ctx}: revert");
        co.assert_human_edits_intact(&ctx);
    }
}

/// (4) Several edit -> export -> re-edit -> export -> revert -> export cycles (edits, a new file
/// and a deleted base file together) stay consistent and leave no untracked metadata behind.
#[test]
fn edit_reedit_revert_cycles_stay_consistent_and_leave_no_metadata() {
    let mut co = Checkout::new("cycles");
    for round in 1..=4 {
        let ctx = format!("round {round}");
        let a_first = format!("alpha\nround {round} first edit\nend of a\n");
        let b_text = format!("bravo, round {round}\n");
        let first = co.sace_commit(&tree(
            &[("a.txt", a_first.as_str()), (B_PATH, b_text.as_str())],
            &["d.txt"],
        ));
        co.export(&first);
        assert_eq!(
            co.status(),
            [" D d.txt", " M a.txt", "?? notes/new/b.txt"],
            "{ctx}: first edit"
        );
        assert_eq!(co.read("a.txt"), a_first, "{ctx}: first edit");
        assert_eq!(co.read(B_PATH), b_text, "{ctx}: first edit");
        assert!(!co.exists("d.txt"), "{ctx}: first edit");

        // Re-edit on top, no revert in between: new `a.txt`, `b.txt` kept, `d.txt` back to base.
        let a_second = format!("alpha\nround {round} SECOND edit\nend of a\n");
        let second = co.sace_commit(&tree(
            &[("a.txt", a_second.as_str()), (B_PATH, b_text.as_str())],
            &[],
        ));
        co.export(&second);
        assert_eq!(
            co.status(),
            [" M a.txt", "?? notes/new/b.txt"],
            "{ctx}: second edit"
        );
        assert_eq!(co.read("a.txt"), a_second, "{ctx}: second edit");
        assert_eq!(co.read(B_PATH), b_text, "{ctx}: second edit");
        assert_eq!(co.read("d.txt"), D_BASE, "{ctx}: second edit");

        // Full revert to base.
        let reverted = co.sace_commit(&base_files());
        co.assert_equals_base_in_sace(&reverted, &ctx);
        co.export(&reverted);
        co.assert_matches_base(&format!("{ctx}: revert"));
    }
}

/// Guard for the documented contract: advancing `base_ref` to the last exported commit (so
/// `base_dir` matches it) already restored reverts before #94 and must keep doing so.
#[test]
fn advancing_base_to_the_last_exported_commit_still_restores_reverts() {
    let mut co = Checkout::new("advancing-base");
    let a_edit = "alpha\nedited, then exported with an advancing base\nend of a\n";
    let edited = co.sace_commit(&tree(&[("a.txt", a_edit), (B_PATH, "bravo\n")], &["d.txt"]));
    co.export(&edited);
    assert_eq!(co.status(), [" D d.txt", " M a.txt", "?? notes/new/b.txt"]);

    let reverted = co.sace_commit(&base_files());
    co.export_from(&edited, &reverted);
    co.assert_matches_base("advancing-base revert");
}

#[test]
fn pull_only_advances_the_configured_git_checkout() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::{PullOptions, WorktreeSync, pull_from_git_advancing_worktree};

    let co = Checkout::new("pull-branch");
    git(&co.repo, &["branch", "-M", "main"]);
    git(
        &co.repo,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    git(&co.repo, &["commit", "--allow-empty", "-qm", "upstream"]);
    let upstream = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &["update-ref", "refs/remotes/origin/main", upstream.trim()],
    );
    git(&co.repo, &["reset", "--hard", base.trim()]);
    git(&co.repo, &["switch", "-qc", "feature"]);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(sace_model::Commit::new(
            vec![],
            snapshot,
            "import",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let opts = PullOptions {
        from: Some(base.trim()),
        fetch: false,
        ..PullOptions::default()
    };
    let pull =
        pull_from_git_advancing_worktree(&mut store, &co.adapter, &co.repo, &opts, "main").unwrap();
    assert!(pull.merged);
    assert!(matches!(pull.worktree, Some(WorktreeSync::Skipped { .. })));
    assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]), base);

    git(&co.repo, &["tag", "main", base.trim()]);
    git(&co.repo, &["switch", "-q", "main"]);
    let pull =
        pull_from_git_advancing_worktree(&mut store, &co.adapter, &co.repo, &opts, "main").unwrap();
    assert!(matches!(pull.worktree, Some(WorktreeSync::Advanced { .. })));
    assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]), upstream);
}

#[test]
fn local_pr_reexport_replaces_only_its_own_branch() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut co = Checkout::new("local-pr");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(&co.repo, &["branch", "-M", "main"]);
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    let branch = "sace/test-pr";
    let request = ExportPrRequest {
        branch_prefix: Some(branch.into()),
        ..ExportPrRequest::default()
    };

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let mut last = root;
    let mut default_branches = BTreeSet::new();
    for (sequence, text) in ["first export\n", "second export\n"]
        .into_iter()
        .enumerate()
    {
        let selected = co.sace_commit(&tree(&[("a.txt", text)], &[]));
        let symbol = selected.symbols.get("sym_wf_a_txt").unwrap().clone();
        let snapshot = store.put_snapshot(selected).unwrap();
        let next = store
            .put_commit(Commit::new(
                vec![last.clone()],
                snapshot,
                "agent",
                u64::try_from(sequence).unwrap() + 1,
                BTreeSet::from([symbol.symbol_id.clone()]),
            ))
            .unwrap();
        store.cas_ref("main", Some(&last), next.clone()).unwrap();
        last = next;
        if sequence == 0 {
            git(&co.repo, &["switch", "-qc", branch]);
            git(
                &co.repo,
                &["commit", "--allow-empty", "-qm", "foreign branch"],
            );
            let foreign = git(&co.repo, &["rev-parse", "HEAD"]);
            git(&co.repo, &["switch", "-q", "main"]);
            assert!(
                export_pr(
                    &mut store,
                    &co.adapter,
                    &co.repo,
                    &request,
                    &GitTarget::default()
                )
                .is_err()
            );
            assert!(
                store
                    .lookup_export_provenance(&symbol.symbol_id, &symbol.version_hash)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(git(&co.repo, &["rev-parse", branch]), foreign);
            git(&co.repo, &["branch", "-D", branch]);
        }
        let report = export_pr(
            &mut store,
            &co.adapter,
            &co.repo,
            &request,
            &GitTarget::default(),
        )
        .unwrap();
        assert_eq!(report.slices.len(), 1);
        let dry_run = ExportPrRequest {
            dry_run: true,
            ..ExportPrRequest::default()
        };
        let default = export_pr(
            &mut store,
            &co.adapter,
            &co.repo,
            &dry_run,
            &GitTarget::default(),
        )
        .unwrap();
        assert!(default_branches.insert(default.slices[0].branch.clone()));
        assert_eq!(git(&co.repo, &["show", &format!("{branch}:a.txt")]), text);
        assert!(report.receipts_recorded > 0);
        assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]), base);
    }
}

#[test]
fn bridge_git_ignores_inherited_checkout_environment() {
    const TEST_ROOT: &str = "SACE_TEST_219_GIT_ENV_ROOT";
    if let Some(root) = std::env::var_os(TEST_ROOT) {
        let changes = sace_git::git_changed_files(Path::new(&root), "HEAD", None).unwrap();
        assert_eq!(changes.modified, ["a.txt"]);
        return;
    }

    let co = Checkout::new("hostile-git-env");
    write_files(&co.repo, &[("a.txt", "modified\n")]);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bridge_git_ignores_inherited_checkout_environment",
            "--nocapture",
        ])
        .env(TEST_ROOT, &co.repo)
        .env("GIT_DIR", co.root.join("missing-git-dir"))
        .env("GIT_WORK_TREE", &co.root)
        .env("GIT_INDEX_FILE", co.root.join("outer-index"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn export_honors_the_source_identity_and_signing_config() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut co = Checkout::new("source-config");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(&co.repo, &["config", "user.name", "Source Identity"]);
    git(
        &co.repo,
        &["config", "user.email", "source@example.invalid"],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let snapshot = co.sace_commit(&tree(&[("a.txt", "exported change\n")], &[]));
    let id = store.put_snapshot(snapshot).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let request = ExportPrRequest::default();
    let target = GitTarget::default();
    let export = export_pr(&mut store, &co.adapter, &co.repo, &request, &target).unwrap();
    assert_eq!(
        git(
            &co.repo,
            &[
                "show",
                "-s",
                "--format=%an <%ae>",
                &export.slices[0].git_sha
            ]
        )
        .trim(),
        "Source Identity <source@example.invalid>"
    );

    git(&co.repo, &["config", "commit.gpgSign", "true"]);
    git(
        &co.repo,
        &["config", "gpg.program", "nonexistent-test-signer"],
    );
    let error = export_pr(&mut store, &co.adapter, &co.repo, &request, &target)
        .expect_err("the configured signer could not sign");
    assert!(
        error.to_string().contains("nonexistent-test-signer"),
        "{error}"
    );
}

#[test]
fn pull_fetches_the_exact_branch_without_rewriting_remote_tracking_refs() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::{PullOptions, pull_from_git};

    let co = Checkout::new("narrow-fetch");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(
        &co.repo,
        &[
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/main",
            "HEAD:refs/heads/other",
        ],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/other:refs/remotes/origin/other",
        ],
    );
    git(&co.repo, &["commit", "--allow-empty", "-qm", "teammate"]);
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let upstream = git(&co.repo, &["rev-parse", "HEAD"]);
    assert_eq!(git(&co.repo, &["rev-parse", "origin/main"]), base);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(sace_model::Commit::new(
            vec![],
            snapshot,
            "import",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let opts = PullOptions {
        from: Some(base.trim()),
        ..PullOptions::default()
    };

    let report = pull_from_git(&mut store, &co.adapter, &co.repo, &opts).unwrap();
    assert_eq!(report.sync.git_to, upstream.trim());
    assert_eq!(git(&co.repo, &["rev-parse", "origin/main"]), base);

    let stale = PullOptions {
        from: None,
        fetch: false,
        ..opts
    };
    let error = pull_from_git(&mut store, &co.adapter, &co.repo, &stale).unwrap_err();
    assert!(
        error.to_string().contains("older than the cursor"),
        "{error}"
    );
}

#[test]
fn git_changes_exclude_submodule_pointers_and_tombstone_replaced_files() {
    let co = Checkout::new("gitlink-diff");
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    for path in ["submodule", "a.txt"] {
        git(
            &co.repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},{}", base.trim(), path),
            ],
        );
    }
    git(&co.repo, &["commit", "-qm", "record gitlinks"]);
    let changes = sace_git::git_changed_files(&co.repo, base.trim(), Some("HEAD")).unwrap();
    assert!(changes.added.is_empty());
    assert!(changes.modified.is_empty());
    assert_eq!(changes.deleted, ["a.txt"]);
}

#[test]
fn pr_reexport_checks_the_push_url_when_it_differs_from_fetch() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::GitBridgeError;
    use sace_git::pr::{ExportPrRequest, GitTarget, PrExportHost, export_pr_with_host};
    use std::cell::RefCell;

    struct Host {
        store: MemoryStore,
        in_store: bool,
        credentials_requested: RefCell<Vec<String>>,
    }
    impl PrExportHost for Host {
        fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
            assert!(!self.in_store);
            self.in_store = true;
            let result = operation(&mut self.store);
            self.in_store = false;
            result
        }

        fn configure_git(&self, url: &str, _command: &mut Command) -> Result<(), GitBridgeError> {
            assert!(
                !self.in_store,
                "transport for {url} ran while the store was held"
            );
            self.credentials_requested.borrow_mut().push(url.to_owned());
            Ok(())
        }
    }
    use sace_model::Commit;

    let mut co = Checkout::new("triangular-export");
    let remote = co.root.join("remote.git");
    let fork = co.root.join("fork.git");
    for bare in [&remote, &fork] {
        fs::create_dir(bare).unwrap();
        git(bare, &["init", "-q", "--bare"]);
    }
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(
        &co.repo,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            fork.to_str().unwrap(),
        ],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let snapshot = co.sace_commit(&tree(&[("a.txt", "exported change\n")], &[]));
    let id = store.put_snapshot(snapshot).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let request = ExportPrRequest {
        push: true,
        ..ExportPrRequest::default()
    };
    let target = GitTarget::default();
    let mut host = Host {
        store,
        in_store: false,
        credentials_requested: RefCell::new(Vec::new()),
    };
    let (first, ()) = export_pr_with_host(
        &mut host,
        &co.adapter,
        &co.repo,
        &request,
        &target,
        None,
        |_, _| Ok(((), None)),
    )
    .unwrap();
    let update = ExportPrRequest {
        title: Some("Updated export".into()),
        ..request
    };
    let (second, ()) = export_pr_with_host(
        &mut host,
        &co.adapter,
        &co.repo,
        &update,
        &target,
        None,
        |_, _| Ok(((), None)),
    )
    .unwrap();
    let urls = host.credentials_requested.into_inner();
    assert!(urls.iter().any(|url| Path::new(url) == remote));
    assert!(urls.iter().any(|url| Path::new(url) == fork));
    let branch = &second.slices[0].branch;
    assert_eq!(&first.slices[0].branch, branch);
    assert_ne!(first.slices[0].git_sha, second.slices[0].git_sha);
    assert_eq!(
        git(&fork, &["rev-parse", branch]).trim(),
        second.slices[0].git_sha
    );
    assert!(!git(&remote, &["show-ref", "--heads"]).contains(branch));
}

#[test]
fn git_normalized_pr_export_reports_no_slices_or_receipts() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut co = Checkout::new("normalized-export");
    write_files(
        &co.repo,
        &[(".gitattributes", "a.txt ident\n"), ("a.txt", "$Id$\n")],
    );
    git(&co.repo, &["add", "-A"]);
    git(&co.repo, &["commit", "-qm", "set ident attributes"]);
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let base = git(&co.repo, &["rev-parse", "HEAD"]);

    let mut store = MemoryStore::default();
    let imported = co.adapter.import_repo(co.repo.to_str().unwrap()).unwrap();
    let snapshot = store.put_snapshot(imported).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let snapshot = co.sace_commit(&tree(&[("a.txt", "$Id: exported $\n")], &[]));
    let id = store.put_snapshot(snapshot).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let export = export_pr(
        &mut store,
        &co.adapter,
        &co.repo,
        &ExportPrRequest::default(),
        &GitTarget::default(),
    )
    .unwrap();
    assert!(export.slices.is_empty());
    assert_eq!(export.receipts_recorded, 0);
}

#[test]
fn sync_rejects_an_id_already_owned_by_another_path() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-collision");
    let mut store = MemoryStore::new();
    let baseline = WholeFileAdapter::build(&[("a/b.txt".into(), "original\n".into())]);
    let snapshot = store.put_snapshot(baseline).unwrap();
    let commit = sace_model::Commit::new(vec![], snapshot, "seed", 0, BTreeSet::new());
    let commit_id = store.put_commit(commit).unwrap();
    store.cas_ref("main", None, commit_id).unwrap();
    let original = store.get_ref("main").unwrap();
    write_files(&checkout.repo, &[("a_b.txt", "collides with a/b.txt\n")]);
    let error = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        "HEAD",
        None,
        "main",
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("already belongs to `a/b.txt`"));
    assert_eq!(store.get_ref("main").unwrap(), original);
}

#[test]
fn sync_preserves_skipped_files_but_retires_git_deletions() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-skipped");
    let mut store = MemoryStore::new();
    let snapshot = store.put_snapshot(checkout.base.clone()).unwrap();
    let commit = sace_model::Commit::new(vec![], snapshot, "seed", 0, BTreeSet::new());
    let commit_id = store.put_commit(commit).unwrap();
    store.cas_ref("main", None, commit_id).unwrap();
    fs::write(checkout.repo.join("a.txt"), [0xff]).unwrap();
    git(&checkout.repo, &["rm", "-q", "d.txt"]);

    let report = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        "HEAD",
        None,
        "main",
        None,
    )
    .unwrap();
    let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let synced = store.get_snapshot(&commit.snapshot_id).unwrap();
    assert_eq!(report.changes.modified, ["a.txt"]);
    assert_eq!(report.changes.deleted, ["d.txt"]);
    assert_eq!(
        synced.containers["ctr_wf_a_txt"],
        checkout.base.containers["ctr_wf_a_txt"]
    );
    assert_eq!(
        synced.symbols["sym_wf_a_txt"],
        checkout.base.symbols["sym_wf_a_txt"]
    );
    assert!(!synced.containers.contains_key("ctr_wf_d_txt"));
    assert!(!synced.symbols["sym_wf_d_txt"].alive);
}

#[test]
fn clean_head_ignores_untracked_files_outside_registration_only() {
    let checkout = Checkout::new("clean-head");
    let registered = checkout.repo.join("project");
    fs::create_dir(&registered).unwrap();
    write_files(
        &checkout.repo,
        &[("scratch.txt", "outside the registration\n")],
    );

    assert!(sace_git::clean_head_sha(&checkout.repo).is_none());
    assert!(sace_git::clean_head_sha(&registered).is_some());
    write_files(&registered, &[("notes.txt", "would be imported\n")]);
    assert!(sace_git::clean_head_sha(&registered).is_none());
}

#[test]
fn subdirectory_slices_and_revert_ledger_use_the_registration_prefix() {
    let checkout = Checkout::new("subdir");
    let registered = checkout.repo.join("project");
    write_files(&registered, &[("a.txt", A_BASE)]);
    git(&checkout.repo, &["add", "project/a.txt"]);
    git(&checkout.repo, &["commit", "-qm", "subdirectory fixture"]);
    let base = WholeFileAdapter::build(&[("a.txt".into(), A_BASE.into())]);
    let target = WholeFileAdapter::build(&[("a.txt".into(), "changed\n".into())]);
    let plan = sace_engine::slice::plan_slices(&checkout.adapter, &base, &target, None).unwrap();

    let slices = sace_git::materialize_slices_git(
        &checkout.adapter,
        &plan,
        &base,
        &registered,
        "HEAD",
        "test-slice",
        "Subdirectory",
    )
    .unwrap();
    assert_eq!(slices.len(), 1);
    assert_eq!(
        git(&checkout.repo, &["show", "test-slice/1:project/a.txt"]),
        "changed\n"
    );
    assert_eq!(git(&checkout.repo, &["show", "test-slice/1:a.txt"]), A_BASE);

    export_surgical(&checkout.adapter, &base, &target, &registered, &registered).unwrap();
    let reverted =
        export_surgical(&checkout.adapter, &base, &base, &registered, &registered).unwrap();
    assert_eq!(reverted.files_restored, ["a.txt"]);
    assert_eq!(
        fs::read_to_string(registered.join("a.txt")).unwrap(),
        A_BASE
    );
}

#[test]
fn sync_uses_registration_line_endings_for_detached_commits() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-crlf");
    git(&checkout.repo, &["config", "core.autocrlf", "true"]);
    for text in ["first\r\n", "second\r\n"] {
        write_files(&checkout.repo, &[("a.txt", text)]);
        git(
            &checkout.repo,
            &["-c", "core.autocrlf=true", "add", "a.txt"],
        );
        git(&checkout.repo, &["commit", "-qm", "update CRLF file"]);
    }
    let (mut store, _) = MemoryStore::init_with_root(checkout.base.clone(), "main");
    for (from, to, body) in [
        ("HEAD~2", "HEAD~1", "first\r\n"),
        ("HEAD~1", "HEAD", "second\r\n"),
    ] {
        sace_git::sync_from_git(
            &mut store,
            &checkout.adapter,
            &checkout.repo,
            from,
            Some(to),
            "main",
            None,
        )
        .unwrap();
        let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
        let imported = store.get_snapshot(&commit.snapshot_id).unwrap();
        assert_eq!(imported.symbols["sym_wf_a_txt"].body, body);
    }
}

#[test]
fn full_projection_keeps_the_base_checkout_line_endings() {
    let checkout = Checkout::new("projection-eol");
    let target = WholeFileAdapter::build(&[("a.txt".into(), "changed\r\nlast\r\n".into())]);
    let base = WholeFileAdapter::build(&[("a.txt".into(), "different snapshot\r\n".into())]);

    let report = checkout.export_from(&base, &target);
    assert_eq!(report.full_projection, ["a.txt"]);
    assert_eq!(checkout.read("a.txt"), "changed\nlast\n");
}

#[test]
fn worktree_file_list_obeys_nested_ignore_exclude_and_repo_boundaries() {
    let checkout = Checkout::new("file-list");
    write_files(
        &checkout.repo,
        &[
            ("pkg/.gitignore", "*.css\n!keep.css\n"),
            ("pkg/discard.css", "ignored\n"),
            ("pkg/keep.css", "listed\n"),
            ("pkg/private.json", "ignored\n"),
            ("pkg/nested/untouched.md", "# Nested\n"),
        ],
    );
    fs::write(checkout.repo.join(".git/info/exclude"), "private.json\n").unwrap();
    git(&checkout.repo.join("pkg/nested"), &["init", "-q"]);
    let paths = sace_git::worktree_file_list(&checkout.repo.join("pkg"))
        .unwrap()
        .unwrap();
    assert_eq!(paths, [".gitignore", "keep.css"]);
}

#[cfg(unix)]
#[test]
fn network_git_enforces_the_configured_deadline() {
    const TEST_ROOT: &str = "SACE_TEST_219_GIT_TIMEOUT_ROOT";
    if let Some(root) = std::env::var_os(TEST_ROOT) {
        let error = sace_git::pr::fetch_branch(Path::new(&root), "origin", "main", |_, _| Ok(()))
            .expect_err("the test SSH process does not finish by the deadline");
        assert!(
            error.to_string().contains("timed out after 35 ms"),
            "{error}"
        );
        return;
    }

    let co = Checkout::new("git-timeout");
    git(
        &co.repo,
        &["remote", "add", "origin", "ssh://example.invalid/repo"],
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "network_git_enforces_the_configured_deadline",
            "--nocapture",
        ])
        .env(TEST_ROOT, &co.repo)
        .env("SACE_GIT_TIMEOUT_MS", "35")
        .env("GIT_SSH_COMMAND", "sleep 2 #")
        .env("GIT_SSH_VARIANT", "simple")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn surgical_export_refuses_symlinks_in_the_destination() {
    let checkout = Checkout::new("export-symlink");
    let outside = checkout.root.join("outside.txt");
    fs::write(&outside, A_BASE).unwrap();
    let link = checkout.repo.join("a.txt");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let mut target = checkout.base.clone();
    let changed = target.symbols.get_mut("sym_wf_a_txt").unwrap();
    changed.body = "changed\n".into();
    changed.rehash();
    target.compute_id();

    let result = export_surgical(
        &checkout.adapter,
        &checkout.base,
        &target,
        &checkout.repo,
        &checkout.repo,
    );
    assert!(result.unwrap_err().to_string().contains("symlink"));
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), A_BASE);
}

#[cfg(windows)]
#[test]
fn windows_slice_materialization_accepts_long_paths() {
    let checkout = Checkout::new("long-path");
    let path = format!("{}a.txt", "directory-with-a-long-name-segment/".repeat(8));
    write_files(&checkout.repo, &[(&path, A_BASE)]);
    git(
        &checkout.repo,
        &["-c", "core.longpaths=true", "add", "--", &path],
    );
    git(
        &checkout.repo,
        &[
            "-c",
            "core.longpaths=true",
            "commit",
            "-qm",
            "long path fixture",
        ],
    );
    let base = WholeFileAdapter::build(&[(path.clone(), A_BASE.into())]);
    let target = WholeFileAdapter::build(&[(path.clone(), "changed\n".into())]);
    let plan = sace_engine::slice::plan_slices(&checkout.adapter, &base, &target, None).unwrap();

    let slices = sace_git::materialize_slices_git(
        &checkout.adapter,
        &plan,
        &base,
        &checkout.repo,
        "HEAD",
        "test-longpath",
        "Long path",
    )
    .unwrap();
    assert_eq!(slices[0].files_written, [path]);
}
