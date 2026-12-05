//! Warm workspace slot delta-sync, manifest tracking, tracked build-input copies, and dead-slot
//! target reaping.

use super::overlay::{GhostCandidate, WalkScope, walk_overlay};
use super::{
    BUILD_OUTPUT_DIRS, COPY_MAX_BYTES, Materialization, Overlay, PACKAGE_MANIFESTS, SKIP_DIRS,
    SLOT_STAGING_PREFIX, ScaffoldCaps, ScratchDir, SlotSync, WarmSlot, is_store_file, package_root,
    path_error, target_dir_outside_repo, write_new_file,
};
use sace_engine::{LanguageAdapter, validate_container_path};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Mirror package paths with existing build outputs so the sandbox never exposes those
/// outputs through a package symlink. Only packages with no projected or deleted files
/// anywhere beneath them are eligible to reuse the output.
pub(super) fn prebuilt_package_roots(
    root: &Path,
    sources: &BTreeSet<String>,
    owned: &BTreeSet<&str>,
    touched: &mut BTreeSet<String>,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut prebuilt = BTreeSet::new();
    for source in sources {
        for dir in Path::new(source).ancestors().skip(1) {
            if !seen.insert(dir) {
                break;
            }
            let package = root.join(dir);
            if !PACKAGE_MANIFESTS.iter().any(|m| package.join(m).is_file())
                || !BUILD_OUTPUT_DIRS.iter().any(|name| {
                    fs::symlink_metadata(package.join(name))
                        .is_ok_and(|meta| meta.is_dir() || meta.file_type().is_symlink())
                })
            {
                continue;
            }
            touched.extend(
                dir.ancestors()
                    .take_while(|dir| !dir.as_os_str().is_empty())
                    .map(|dir| dir.to_string_lossy().replace('\\', "/")),
            );
            if !owned.iter().any(|path| Path::new(path).starts_with(dir)) {
                prebuilt.insert(dir.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    prebuilt
}

/// Projected snapshot inputs passed to [`materialize_with_adapter`].
pub(super) struct Projection<'a> {
    pub(super) plan: &'a Materialization,
    pub(super) files: &'a BTreeMap<String, String>,
    pub(super) deleted: &'a BTreeSet<&'a str>,
    /// Active language adapter used to prune tracked source files deleted in earlier commits.
    /// `None` disables ghost-file pruning.
    pub(super) adapter: Option<&'a dyn LanguageAdapter>,
}

/// Maximum file size built-in adapters import (`sace-adapter-config`, `text`, `ts`).
/// Disk files larger than this were never imported into a snapshot and must never be pruned
/// as deleted tracked sources.
pub(super) const GHOST_MAX_FILE_BYTES: u64 = sace_adapter_config::ConfigAdapter::MAX_FILE_BYTES;

/// Whether any parent directory component of repo-relative `rel` is hidden (starts with `.`),
/// such as `.claude/settings.json` or `.vscode/settings.json`.
fn has_hidden_dir_component(rel: &str) -> bool {
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() && part.starts_with('.') {
            return true;
        }
    }
    false
}

/// Fast O(1) pre-filter for regular disk files that *may* be deleted tracked sources.
///
/// Never flags:
/// - runs without an adapter or with empty `plan.source_paths` (`Snapshot::default()` in tests),
/// - live snapshot containers (`plan.source_paths`) or projected `files`,
/// - files larger than `max_file_bytes` (never imported by adapters),
/// - files under hidden dot-directories (e.g. `.claude/settings.json`),
/// - files skipped by `ConfigAdapter`'s own [`sace_adapter_config::Format::for_path`] (such as
///   generated lockfiles) even when a router's extension table routes `.json` to `config`.
fn is_ghost_candidate(
    adapter: Option<&dyn LanguageAdapter>,
    plan: &Materialization,
    files: &BTreeMap<String, String>,
    rel: &str,
    len: u64,
    max_file_bytes: u64,
) -> bool {
    let Some(adapter) = adapter else {
        return false;
    };
    if plan.source_paths.is_empty()
        || len > max_file_bytes
        || plan.source_paths.contains(rel)
        || files.contains_key(rel)
        || has_hidden_dir_component(rel)
    {
        return false;
    }
    let Some(lang) = adapter.language_for_path(rel) else {
        return false;
    };
    if lang == sace_adapter_config::LANGUAGE && sace_adapter_config::Format::for_path(rel).is_none()
    {
        return false;
    }
    true
}

/// Resolve ghost candidates in ONE batched [`sace_host::WorkspaceDiscovery::check`]:
/// candidates that discovery would NOT import (gitignored files, nested repos, skipped or
/// hidden dirs, files behind symlinked ancestors) are legitimate scaffold files and get
/// placed via [`Overlay::place_file`]; candidates discovery WOULD import are pruned.
fn place_non_ghost_candidates(
    root: &Path,
    candidates: Vec<GhostCandidate>,
    overlay: &mut Overlay,
) -> Result<(), String> {
    if candidates.is_empty() {
        return Ok(());
    }
    let paths: Vec<String> = candidates.iter().map(|c| c.rel.clone()).collect();
    let importable: BTreeSet<String> = sace_host::WorkspaceDiscovery::new(root)
        .skip_dirs(SKIP_DIRS)
        .skip_hidden_dirs(true)
        .root_gitignore(true)
        .check(&paths)
        .paths
        .into_iter()
        .collect();
    for cand in candidates {
        if !importable.contains(&cand.rel) {
            overlay.place_file(&cand.src, &cand.dst, &cand.meta, false)?;
        }
    }
    Ok(())
}

/// Materialize a run with `overlay` (its caps, and the [`SlotRecorder`] of a workspace slot)
/// into `ws` without adapter-based ghost-file pruning (test helper wrapper around
/// [`materialize_with_adapter`]).
#[cfg(test)]
pub(super) fn materialize(
    repo_root: Option<&Path>,
    plan: &Materialization,
    files: &BTreeMap<String, String>,
    deleted: &BTreeSet<&str>,
    ws: &Path,
    keep_real: &BTreeSet<String>,
    overlay: Overlay,
) -> Result<Overlay, String> {
    materialize_with_adapter(
        repo_root,
        &Projection {
            plan,
            files,
            deleted,
            adapter: None,
        },
        ws,
        keep_real,
        overlay,
    )
}

/// Materialize `projection` with `overlay` (its caps, and the [`SlotRecorder`] of a workspace
/// slot) into `ws`: an empty dir, or a warm slot's workspace applied in place. When
/// `projection.adapter` is `Some` and `plan.source_paths` is non-empty, tracked source files on
/// disk in `repo_root` absent from `plan.source_paths` are skipped just like `deleted`.
pub(super) fn materialize_with_adapter(
    repo_root: Option<&Path>,
    projection: &Projection<'_>,
    ws: &Path,
    keep_real: &BTreeSet<String>,
    mut overlay: Overlay,
) -> Result<Overlay, String> {
    let Projection {
        plan,
        files,
        deleted,
        adapter,
    } = *projection;
    if let Some(root) = repo_root {
        // Package roots of every projected / deleted file: their source dirs are mirrored so a
        // realpath-resolving module loader never escapes into repo_root.
        let roots: BTreeSet<String> = files
            .keys()
            .map(String::as_str)
            .chain(deleted.iter().copied())
            .map(|rel| package_root(root, rel))
            .collect();
        let mirrored: BTreeSet<&str> = plan
            .source_paths
            .iter()
            .map(String::as_str)
            .filter(|p| {
                roots.iter().any(|r| {
                    r.is_empty()
                        || p.strip_prefix(r.as_str())
                            .is_some_and(|t| t.starts_with('/'))
                })
            })
            .collect();
        let mut touched: BTreeSet<String> = keep_real.clone();
        touched.insert(String::new());
        for rel in files
            .keys()
            .map(String::as_str)
            .chain(deleted.iter().copied())
            .chain(mirrored.iter().copied())
        {
            let mut acc = String::new();
            for seg in rel
                .split('/')
                .collect::<Vec<_>>()
                .iter()
                .rev()
                .skip(1)
                .rev()
            {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(seg);
                touched.insert(acc.clone());
            }
        }
        let owned: BTreeSet<&str> = files
            .keys()
            .map(String::as_str)
            .chain(deleted.iter().copied())
            .collect();
        if plan.delta {
            overlay.prebuilt_packages =
                prebuilt_package_roots(root, &plan.source_paths, &owned, &mut touched);
        }
        let tracked_inputs = tracked_build_inputs(root);
        for input in &tracked_inputs {
            overlay.tracked_build_dirs.insert(input.output_dir.clone());
            touched.extend(
                input
                    .output_dir
                    .match_indices('/')
                    .map(|(end, _)| input.output_dir[..end].to_owned()),
            );
        }
        for path in overlay
            .isolated_paths
            .iter()
            .chain(overlay.reuse_paths.iter())
        {
            touched.extend(
                path.match_indices('/')
                    .map(|(end, _)| path[..end].to_owned()),
            );
        }
        if overlay.final_ws.is_none() {
            overlay.final_ws = Some(ws.to_path_buf());
        }
        let mut ghost_candidates = Vec::new();
        let is_ghost_candidate = |rel: &str, len: u64| {
            is_ghost_candidate(adapter, plan, files, rel, len, GHOST_MAX_FILE_BYTES)
        };
        walk_overlay(
            &mut overlay,
            root,
            "",
            ws,
            &WalkScope {
                touched: &touched,
                owned: &owned,
                sources: &mirrored,
                is_ghost_candidate: &is_ghost_candidate,
            },
            &mut ghost_candidates,
        )?;
        place_non_ghost_candidates(root, ghost_candidates, &mut overlay)?;
        copy_tracked_build_inputs(root, ws, &tracked_inputs, &owned, &mut overlay)?;
        overlay.copy_prebuilt_dirs()?;
    } else if let Some(deps_ws) = overlay.deps_workspace.clone() {
        if overlay.final_ws.is_none() {
            overlay.final_ws = Some(ws.to_path_buf());
        }
        for dep_name in ["node_modules", ".venv", "venv"] {
            let dep_src = deps_ws.join(dep_name);
            if fs::symlink_metadata(&dep_src).is_ok_and(|m| m.is_dir()) {
                overlay.link_or_mirror_dep_dir(
                    &deps_ws,
                    dep_name,
                    dep_name,
                    &dep_src,
                    &ws.join(dep_name),
                    ws,
                )?;
            }
        }
    }
    for (rel, text) in files {
        overlay.write_projected(ws, rel, text)?;
    }
    overlay.apply_deferred_links()?;
    overlay.sweep_warm_slot(ws)?;
    Ok(overlay)
}

/// A Cargo test slot's stable workspace, delta-synced for one run ([`materialize_slot`]).
pub(super) struct SlotWorkspace {
    pub(super) overlay: Overlay,
    /// The canonical workspace path the command runs in.
    pub(super) workspace: PathBuf,
    pub(super) sync: SlotSync,
}

/// Materialize a run into the STABLE workspace `slot` (issue #93), so every absolute path a build
/// sees (the workspace itself, its path dependencies) is identical across runs and Cargo keeps
/// its incremental fingerprints.
///
/// **Cold** (no recorded `warm` manifest): the run is staged exactly like an ephemeral one
/// ([`materialize_with_adapter`]) in a sibling dir of `slot` (same filesystem), then delta-synced into it
/// ([`SlotSync::sync_dir`]):
///
/// - a file byte-identical to the slot's copy is left alone (same inode, same mtime);
/// - a new or changed file becomes a NEW inode with a fresh mtime ([`place_fresh`]), so Cargo
///   always rebuilds what changed, even when its `repo_root` source is older than the last build;
/// - everything else in the slot (files of earlier runs, whatever the last command created) is
///   removed, never following links;
/// - a directory that is already real in the slot stays real (it is mirrored again instead of
///   becoming one symlink into `repo_root`), so reverting a file there to its `repo_root` version
///   is a rewrite with a fresh mtime, never an old-mtime file behind a symlink.
///
/// **Warm** (`warm` holds the manifest of the slot's last successful run, issue #216): the run is
/// applied IN PLACE ([`SlotRecorder`]) with the same outcome, but without staging a second copy
/// of the overlay or reading any file's bytes. An entry whose source is unchanged (a `repo_root`
/// file's stamp, a projected file's hash, a link's target) AND that is still exactly as the last
/// run left it (its stamp, its link target) is kept as it is: no copy, no `mklink /J`. Whatever
/// the last command changed, created or deleted is restored fresh or removed, and every dir the
/// last run mirrored stays real. The manifest is taken before the slot is touched and recorded
/// again only once the run is fully applied, so a run that fails part-way leaves the next cold.
///
/// `repo_root` is never written: replaced entries are unlinked first, never written through. The
/// caller must hold `slot` (and `warm`) exclusively for the whole run.
pub(super) fn materialize_slot(
    slot: &Path,
    repo_root: Option<&Path>,
    plan: &Materialization,
    files: &BTreeMap<String, String>,
    deleted: &BTreeSet<&str>,
    opts: OverlayOpts<'_>,
    warm: Option<&WarmSlot>,
) -> Result<SlotWorkspace, String> {
    let caps = opts.caps;
    let sandbox = opts.sandbox;
    let deps_workspace = opts.deps_workspace.map(Path::to_path_buf);
    if !target_dir_outside_repo(slot, repo_root) {
        return Err(format!(
            "workspace slot {} must be absolute and outside repo_root",
            slot.display()
        ));
    }
    fs::create_dir_all(slot).map_err(|e| path_error("mkdir", slot, &e))?;
    let workspace = sace_host::canonical_plain(slot)
        .map_err(|e| format!("canonicalize {}: {e}", slot.display()))?;
    let (Some(parent), Some(name)) = (workspace.parent(), workspace.file_name()) else {
        return Err(format!(
            "workspace slot {} has no parent dir",
            workspace.display()
        ));
    };
    if let Some(prev) = warm.and_then(WarmSlot::take) {
        let keep_real: BTreeSet<String> = prev
            .entries
            .iter()
            .filter(|(rel, entry)| entry.want == SlotWant::Dir(true) && !rel.as_os_str().is_empty())
            .map(|(rel, _)| rel.to_string_lossy().replace('\\', "/"))
            .collect();
        let recorder = SlotRecorder {
            ws: workspace.clone(),
            prev: Some(prev.entries),
            racy_from: prev.racy_from,
            ..SlotRecorder::default()
        };
        let overlay = Overlay {
            caps,
            slot: Some(recorder),
            final_ws: Some(workspace.clone()),
            deps_workspace: deps_workspace.clone(),
            ..Overlay::default()
        }
        .with_sandbox(sandbox);
        let projection = Projection {
            plan,
            files,
            deleted,
            adapter: opts.adapter,
        };
        let mut overlay =
            materialize_with_adapter(repo_root, &projection, &workspace, &keep_real, overlay)?;
        let recorder = overlay.slot.take().unwrap_or_default();
        if let Some(handle) = warm {
            handle.store(SlotManifest {
                entries: recorder.next,
                racy_from: applied_at(parent, name),
            });
        }
        let sync = SlotSync {
            state: "warm",
            reused_files: overlay.reused_files,
            reused_bytes: overlay.reused_bytes,
            reused_links: overlay.reused_links,
            ..recorder.sync
        };
        return Ok(SlotWorkspace {
            overlay,
            workspace,
            sync,
        });
    }
    // Cold slot init: reap stale `sace-t/*-p<dead_pid>` dirs belonging to dead PIDs (#301).
    reap_dead_slot_targets_for(&workspace);
    // A compact sibling (`.st-<pid>-<seq>`), never `.<slot name>.staging-<pid>-<seq>`: the
    // staging copy holds the whole projection, so every char of its name counts against
    // Windows' `MAX_PATH` on deep repositories (issue #282).
    let staging = ScratchDir::create_in(parent, SLOT_STAGING_PREFIX)?;
    let mut keep_real = BTreeSet::new();
    slot_real_dirs(&workspace, "", &mut keep_real);
    let overlay = Overlay {
        caps,
        slot: warm.map(|_| SlotRecorder {
            ws: staging.path().to_path_buf(),
            ..SlotRecorder::default()
        }),
        final_ws: Some(workspace.clone()),
        deps_workspace,
        ..Overlay::default()
    }
    .with_sandbox(sandbox);
    let projection = Projection {
        plan,
        files,
        deleted,
        adapter: opts.adapter,
    };
    let mut overlay =
        materialize_with_adapter(repo_root, &projection, staging.path(), &keep_real, overlay)?;
    let mut sync = SlotSync {
        state: "cold",
        ..SlotSync::default()
    };
    sync.sync_dir(staging.path(), &workspace)?;
    drop(staging);
    if let (Some(handle), Some(recorder)) = (warm, overlay.slot.take()) {
        // Stamp what the sync left in the slot: the next run on it is warm.
        let manifest = recorder
            .next
            .into_iter()
            .map(|(rel, mut entry)| {
                entry.placed = placed_state(&workspace.join(&rel));
                (rel, entry)
            })
            .collect();
        handle.store(SlotManifest {
            entries: manifest,
            racy_from: applied_at(parent, name),
        });
    }
    Ok(SlotWorkspace {
        overlay,
        workspace,
        sync,
    })
}

/// Collect (relative to `root`) every REAL directory under `root/rel`, never descending through a
/// link; [`SKIP_DIRS`] and [`BUILD_OUTPUT_DIRS`] are left out (they are never mirrored from
/// `repo_root`).
pub(super) fn slot_real_dirs(root: &Path, rel: &str, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(root.join(rel)) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if SKIP_DIRS.contains(&name.as_str()) || BUILD_OUTPUT_DIRS.contains(&name.as_str()) {
            continue;
        }
        if fs::symlink_metadata(ent.path()).is_ok_and(|meta| meta.is_dir()) {
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            slot_real_dirs(root, &child, out);
            out.insert(child);
        }
    }
}

/// Place the staged file `src` (`meta`) at the free path `dst` as a NEW inode whose mtime is now
/// (a plain byte copy, never a clone, which could carry `repo_root`'s older mtime), so Cargo
/// re-fingerprints it. A file above [`COPY_MAX_BYTES`] (possibly hard-linked to `repo_root`, see
/// [`Overlay::place_file`]) is moved as it is instead and never written.
pub(super) fn place_fresh(src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<(), String> {
    if meta.len() > COPY_MAX_BYTES {
        return fs::rename(src, dst).map_err(|e| format!("rename {}: {e}", dst.display()));
    }
    copy_fresh(src, dst, meta)
}

/// Remove `path` WITHOUT following links: a real directory with its whole tree, anything else
/// (a file, a symlink, a junction) as the entry itself.
pub(super) fn remove_entry(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let removed = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    };
    removed.map_err(|e| format!("remove {}: {e}", path.display()))
}

/// Whether the regular files `left` (`left_meta`) and `right` (`right_meta`) hold the same bytes
/// with the same permissions (the same inode trivially does). Any read error counts as a
/// difference, so the caller rewrites the file.
pub(super) fn same_file_bytes(
    left: &Path,
    left_meta: &fs::Metadata,
    right: &Path,
    right_meta: &fs::Metadata,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (left_meta.dev(), left_meta.ino()) == (right_meta.dev(), right_meta.ino()) {
            return true;
        }
    }
    if left_meta.len() != right_meta.len() || left_meta.permissions() != right_meta.permissions() {
        return false;
    }
    let (Ok(mut left_file), Ok(mut right_file)) = (fs::File::open(left), fs::File::open(right))
    else {
        return false;
    };
    let mut left_buf = vec![0_u8; 64 * 1024];
    let mut right_buf = vec![0_u8; 64 * 1024];
    loop {
        let (Ok(left_len), Ok(right_len)) = (
            read_full(&mut left_file, &mut left_buf),
            read_full(&mut right_file, &mut right_buf),
        ) else {
            return false;
        };
        if left_len != right_len || left_buf.get(..left_len) != right_buf.get(..right_len) {
            return false;
        }
        if left_len == 0 {
            return true;
        }
    }
}

/// Fill `buf` from `file` as far as it goes; returns the bytes read (`< buf.len()` only at EOF).
pub(super) fn read_full(file: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while let Some(rest) = buf.get_mut(filled..) {
        if rest.is_empty() {
            break;
        }
        match file.read(rest)? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Copy `src` (`meta`) to the free path `dst` as a NEW inode whose mtime is now (a plain byte
/// copy, never a clone, which could carry the source's older mtime) with `src`'s permissions, so
/// Cargo re-fingerprints it.
pub(super) fn copy_fresh(src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<(), String> {
    let mut from = fs::File::open(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let mut to = fs::File::create_new(dst).map_err(|e| format!("write {}: {e}", dst.display()))?;
    std::io::copy(&mut from, &mut to).map_err(|e| format!("write {}: {e}", dst.display()))?;
    drop(to);
    fs::set_permissions(dst, meta.permissions())
        .map_err(|e| format!("chmod {}: {e}", dst.display()))
}

/// What `symlink_metadata` says about a file, enough to tell that it was rewritten, replaced or
/// truncated since it was recorded: length and mtime everywhere, plus inode and ctime on unix
/// (which no unprivileged process can set back). A same-length rewrite within one timestamp tick
/// of the stamp keeps every field equal: [`SlotManifest::racy_from`] re-checks such entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileStamp {
    pub(super) len: u64,
    pub(super) modified: Option<std::time::SystemTime>,
    pub(super) inode: u64,
    pub(super) changed: (i64, i64),
}

impl FileStamp {
    pub(super) fn of(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let (inode, changed) = {
            use std::os::unix::fs::MetadataExt as _;
            (meta.ino(), (meta.ctime(), meta.ctime_nsec()))
        };
        #[cfg(not(unix))]
        let (inode, changed) = (0, (0, 0));
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            inode,
            changed,
        }
    }
}

/// What a workspace-slot entry is on disk, never following links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Placed {
    Dir,
    /// A link (a symlink, or an NTFS junction) and its target as read back.
    Link(PathBuf),
    File(FileStamp),
    /// Anything that cannot be read back (an unreadable link, a socket): never reused.
    Unknown,
}

/// The [`Placed`] state of `path` (`None`: nothing is there).
pub(super) fn placed_state(path: &Path) -> Option<Placed> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(if meta.file_type().is_symlink() {
        fs::read_link(path).map_or(Placed::Unknown, Placed::Link)
    } else if meta.is_dir() {
        Placed::Dir
    } else if meta.is_file() {
        Placed::File(FileStamp::of(&meta))
    } else {
        Placed::Unknown
    })
}

/// What the overlay placed at a workspace-slot path, and from what. An entry of the previous run
/// is reused only when this run wants exactly the same thing AND the entry is still as placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlotWant {
    /// A real directory; `true`: mirrored from `repo_root` by the walk (it stays real next run).
    Dir(bool),
    /// ONE link to the untouched `repo_root` directory at this source path.
    DirLink(PathBuf),
    /// A `repo_root` symlink, recreated with this verbatim target.
    Link(PathBuf),
    /// An untouched `repo_root` file with this source stamp; `true`: hard-linked to it.
    Scaffold(FileStamp, bool),
    /// A projected file with this sha256 of its text.
    Projected(String),
    /// A Git build input identified by blob object ID and executable mode.
    BuildInput(String, bool),
    /// A small prebuilt output tree copied whole: re-copied every run, never swept into.
    Prebuilt,
}

/// One entry of a warm slot's manifest ([`WarmSlot`]): what was wanted there and how it was left
/// once placed (`None`: nothing, e.g. a link to a dangling target that was skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SlotEntry {
    pub(super) want: SlotWant,
    pub(super) placed: Option<Placed>,
}

/// What an [`Overlay`] places into a workspace slot ([`WarmSlot`]). With the previous run's
/// manifest (`prev`, a WARM run) it applies the run IN PLACE: an entry is kept when this run wants
/// exactly what was placed there and it is still as placed; anything else at its path is removed
/// (never followed) and placed fresh; and [`SlotRecorder::sweep`] then removes every entry this
/// run did not place. Without one (a cold run into a fresh staging dir) it only records.
#[derive(Debug, Default)]
pub(super) struct SlotRecorder {
    /// The directory the overlay is written into.
    pub(super) ws: PathBuf,
    pub(super) prev: Option<BTreeMap<PathBuf, SlotEntry>>,
    /// `prev`'s [`SlotManifest::racy_from`].
    pub(super) racy_from: Option<std::time::SystemTime>,
    /// This run's manifest, keyed by path relative to `ws`.
    pub(super) next: BTreeMap<PathBuf, SlotEntry>,
    /// What applying the run in place did (warm runs only).
    pub(super) sync: SlotSync,
}

impl SlotRecorder {
    pub(super) fn rel(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.ws).unwrap_or(path).to_path_buf()
    }

    pub(super) fn warm(&self) -> bool {
        self.prev.is_some()
    }

    /// Warm runs: `true` when the previous run placed exactly `want` at `dst` and it is still as
    /// placed (it joins this run's manifest as it is); otherwise whatever is at `dst` is removed,
    /// never followed, so the caller places it fresh. A file stamped no earlier than the last
    /// apply finished is racy (a same-length rewrite in that tick leaves its stamp equal): it is
    /// reused only when `same_bytes` confirms its content. Cold runs: always `false`.
    pub(super) fn reuse(
        &mut self,
        dst: &Path,
        want: &SlotWant,
        same_bytes: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        let rel = self.rel(dst);
        let racy_from = self.racy_from;
        let Some(prev) = self.prev.as_mut() else {
            return Ok(false);
        };
        let now = placed_state(dst);
        if let Some(entry) = prev.remove(&rel)
            && entry.want == *want
            && entry.placed == now
            && now != Some(Placed::Unknown)
            && !matches!(&entry.placed, Some(Placed::File(stamp)) if racy_from
                .is_none_or(|from| stamp.modified.is_none_or(|at| at >= from)) && !same_bytes())
        {
            if matches!(
                want,
                SlotWant::Scaffold(..) | SlotWant::Projected(_) | SlotWant::BuildInput(..)
            ) {
                self.sync.unchanged_files += 1;
            }
            self.next.insert(rel, entry);
            return Ok(true);
        }
        if now.is_some() {
            remove_entry(dst)?;
        }
        Ok(false)
    }

    /// Record that `want` was just placed at `dst`: stamped now on a warm run, after the sync
    /// into the slot on a cold one.
    pub(super) fn placed(&mut self, dst: &Path, want: SlotWant) {
        let rel = self.rel(dst);
        let placed = if self.warm() {
            match want {
                SlotWant::Link(_) | SlotWant::DirLink(_) => self.sync.relinked += 1,
                SlotWant::Scaffold(..) | SlotWant::Projected(_) | SlotWant::BuildInput(..) => {
                    self.sync.written_files += 1;
                }
                SlotWant::Dir(_) | SlotWant::Prebuilt => {}
            }
            placed_state(dst)
        } else {
            None
        };
        self.next.insert(rel, SlotEntry { want, placed });
    }

    /// Warm runs: remove, never following links, every entry under `dir` this run did not place:
    /// whatever the previous command created, and whatever this run no longer wants (files of
    /// deleted containers, dirs that became links, stale build outputs).
    pub(super) fn sweep(&mut self, dir: &Path) -> Result<(), String> {
        let entries = fs::read_dir(dir)
            .map_err(|e| format!("readdir {}: {e}", dir.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("readdir {}: {e}", dir.display()))?;
        for ent in entries {
            let path = ent.path();
            let placed_dir = self
                .next
                .get(&self.rel(&path))
                .map(|entry| matches!(entry.want, SlotWant::Dir(_)));
            match placed_dir {
                Some(true) => {
                    if ent.file_type().is_ok_and(|kind| kind.is_dir()) {
                        self.sweep(&path)?;
                    }
                }
                Some(false) => {}
                None => {
                    remove_entry(&path)?;
                    self.sync.removed_entries += 1;
                }
            }
        }
        Ok(())
    }
}

/// [`Overlay`] seen through its workspace-slot placement methods (issue #216).
pub(super) type SlotPlacement = Overlay;

/// Workspace-slot placement ([`SlotRecorder`]): every entry the overlay places goes through these,
/// so a warm slot keeps what it already holds and an ephemeral workspace is built as before.
impl SlotPlacement {
    pub(super) fn warm(&self) -> bool {
        self.slot.as_ref().is_some_and(SlotRecorder::warm)
    }

    /// [`SlotRecorder::reuse`]; `same_bytes` confirms a racy entry's content.
    pub(super) fn reuse_slot_entry(
        &mut self,
        dst: &Path,
        want: &SlotWant,
        same_bytes: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        match self.slot.as_mut() {
            Some(slot) => slot.reuse(dst, want, same_bytes),
            None => Ok(false),
        }
    }

    pub(super) fn record_slot_entry(&mut self, dst: &Path, want: SlotWant) {
        if let Some(slot) = self.slot.as_mut() {
            slot.placed(dst, want);
        }
    }

    /// Make `dst` a REAL directory (`mirrored`: one the walk mirrors from `repo_root`). A warm
    /// slot keeps a real directory already there and removes anything else first, never
    /// following it (a link a test left there must not redirect writes into `repo_root`); a
    /// fresh workspace creates it with its parents.
    pub(super) fn real_dir(&mut self, dst: &Path, mirrored: bool) -> Result<(), String> {
        if self.warm() {
            let found = fs::symlink_metadata(dst);
            if !found.as_ref().is_ok_and(fs::Metadata::is_dir) {
                if found.is_ok() {
                    remove_entry(dst)?;
                }
                fs::create_dir(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
            }
        } else {
            fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        }
        if let Some(slot) = self.slot.as_mut() {
            let rel = slot.rel(dst);
            let mirrored = mirrored
                || slot
                    .next
                    .get(&rel)
                    .is_some_and(|entry| entry.want == SlotWant::Dir(true));
            let entry = SlotEntry {
                want: SlotWant::Dir(mirrored),
                placed: Some(Placed::Dir),
            };
            slot.next.insert(rel, entry);
        }
        Ok(())
    }

    /// Place the link `want` at `dst` with `make` unless a warm slot already holds it; `true`
    /// when a link was created (`false`: kept, counted in `reused_links`).
    pub(super) fn link_entry(
        &mut self,
        dst: &Path,
        want: SlotWant,
        make: impl FnOnce() -> Result<(), String>,
    ) -> Result<bool, String> {
        // A link is only ever reused with the exact target it was read back with.
        if self.reuse_slot_entry(dst, &want, || true)? {
            self.reused_links += 1;
            return Ok(false);
        }
        make()?;
        self.record_slot_entry(dst, want);
        Ok(true)
    }

    /// Copy `src` to the free path `dst`: `fs::copy` (a clone where supported) into a fresh
    /// workspace, a fresh-mtime byte copy ([`copy_fresh`]) into a warm slot, so Cargo
    /// re-fingerprints a file restored after a test changed it.
    pub(super) fn copy_file(
        &self,
        src: &Path,
        dst: &Path,
        meta: &fs::Metadata,
    ) -> Result<(), String> {
        if self.warm() {
            copy_fresh(src, dst, meta)
        } else {
            fs::copy(src, dst)
                .map(drop)
                .map_err(|e| format!("copy {}: {e}", src.display()))
        }
    }

    /// Place a small untouched metadata file (Composer's `vendor/autoload.php` and
    /// `vendor/composer/`) as a `copied` file, or keep a warm slot's unchanged copy.
    pub(super) fn copy_scaffold(
        &mut self,
        src: &Path,
        dst: &Path,
        meta: &fs::Metadata,
    ) -> Result<(), String> {
        let len = meta.len();
        self.admit(len)?;
        let want = SlotWant::Scaffold(FileStamp::of(meta), false);
        let same_bytes =
            || fs::symlink_metadata(dst).is_ok_and(|now| same_file_bytes(src, meta, dst, &now));
        if self.reuse_slot_entry(dst, &want, same_bytes)? {
            self.reused_files += 1;
            self.reused_bytes += len;
            return Ok(());
        }
        self.copy_file(src, dst, meta)?;
        self.copied_files += 1;
        self.copied_bytes += len;
        self.record_slot_entry(dst, want);
        Ok(())
    }

    /// Write the projected `text` at `ws/rel` as a brand-new file ([`write_new_file`]). A warm
    /// slot first makes every parent a real directory, and keeps its copy of a byte-identical
    /// file as it is (inode and mtime: Cargo sees no change).
    pub(super) fn write_projected(
        &mut self,
        ws: &Path,
        rel: &str,
        text: &str,
    ) -> Result<(), String> {
        if self.slot.is_none() {
            return write_new_file(ws, rel, text);
        }
        if self.warm() {
            let parents: Vec<&Path> = Path::new(rel)
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect();
            for dir in parents.into_iter().rev() {
                let known = self.slot.as_ref().is_some_and(|slot| {
                    slot.next
                        .get(dir)
                        .is_some_and(|entry| matches!(entry.want, SlotWant::Dir(_)))
                });
                if !known {
                    self.real_dir(&ws.join(dir), false)?;
                }
            }
        }
        let dst = ws.join(rel);
        let hash = sace_model::sha256_hex(text.as_bytes());
        let same_bytes =
            || fs::read(&dst).is_ok_and(|bytes| sace_model::sha256_hex(&bytes) == hash);
        let want = SlotWant::Projected(hash.clone());
        if self.reuse_slot_entry(&dst, &want, same_bytes)? {
            return Ok(());
        }
        write_new_file(ws, rel, text)?;
        self.record_slot_entry(&dst, want);
        Ok(())
    }

    /// Warm slot only: remove every entry of the workspace `ws` this run did not place
    /// ([`SlotRecorder::sweep`]).
    pub(super) fn sweep_warm_slot(&mut self, ws: &Path) -> Result<(), String> {
        match self.slot.as_mut() {
            Some(slot) if slot.warm() => slot.sweep(ws),
            _ => Ok(()),
        }
    }
}

/// What a warm slot's last successful run placed ([`WarmSlot`]), and the filesystem time its
/// apply finished ([`applied_at`]). An entry stamped at or after `racy_from` may have been
/// rewritten within the same timestamp tick, leaving every stamp field equal (like git's "racy"
/// index entries), so its bytes are compared before it is reused.
#[derive(Debug, Clone, Default)]
pub(super) struct SlotManifest {
    pub(super) entries: BTreeMap<PathBuf, SlotEntry>,
    pub(super) racy_from: Option<std::time::SystemTime>,
}

/// The filesystem's "now" once a slot run is fully applied: the mtime of a fresh marker file next
/// to the slot `parent/name` (`None` when it cannot be written: every file then counts as racy).
pub(super) fn applied_at(parent: &Path, name: &std::ffi::OsStr) -> Option<std::time::SystemTime> {
    let marker = parent.join(format!(".{}.applied", name.to_string_lossy()));
    fs::remove_file(&marker).ok();
    fs::File::create_new(&marker)
        .and_then(|file| file.metadata())
        .and_then(|meta| meta.modified())
        .ok()
}

/// A committed Git artifact below an otherwise isolated build-output directory.
pub(super) struct TrackedBuildInput {
    pub(super) path: String,
    pub(super) output_dir: String,
    pub(super) oid: String,
    pub(super) executable: bool,
}

/// Read the backing checkout's committed tree and objects without inheriting a client Git override.
pub(super) fn build_input_git(root: &Path) -> Command {
    let mut git = sace_host::command("git");
    git.arg("-C").arg(root);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        git.env_remove(key);
    }
    git.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    git
}

/// Find regular assets committed below build-output paths. Read HEAD, rather than the index
/// or checkout, so staged and local generated artifacts do not become test inputs.
pub(super) fn tracked_build_inputs(root: &Path) -> Vec<TrackedBuildInput> {
    let Ok(output) = build_input_git(root)
        .args(["ls-tree", "-rz", "HEAD", "--", "."])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
            if validate_container_path(path).is_err()
                || path.split('/').any(|name| SKIP_DIRS.contains(&name))
                || path.rsplit('/').next().is_some_and(is_store_file)
            {
                return None;
            }
            let mut fields = meta.split_ascii_whitespace();
            let (mode, kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
            if !matches!(mode, "100644" | "100755")
                || kind != "blob"
                || !matches!(oid.len(), 40 | 64)
                || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            let output_dir = Path::new(path)
                .ancestors()
                .skip(1)
                .filter(|dir| {
                    dir.file_name()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|name| BUILD_OUTPUT_DIRS.contains(&name))
                })
                .last()?;
            Some(TrackedBuildInput {
                path: path.to_owned(),
                output_dir: output_dir.to_str()?.to_owned(),
                oid: oid.to_owned(),
                executable: mode == "100755",
            })
        })
        .collect()
}

/// Record committed inputs in the slot manifest and stream only the blobs that need copying.
/// Every copy is independent of the checkout and consumes the normal scaffold budget.
pub(super) fn copy_tracked_build_inputs(
    root: &Path,
    ws: &Path,
    inputs: &[TrackedBuildInput],
    owned: &BTreeSet<&str>,
    overlay: &mut Overlay,
) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Read as _};
    use std::process::Stdio;

    let mut missing = Vec::new();
    for input in inputs
        .iter()
        .filter(|input| !owned.contains(input.path.as_str()))
    {
        let parents: Vec<&Path> = Path::new(&input.path)
            .ancestors()
            .skip(1)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        for dir in parents.into_iter().rev() {
            let known = overlay.slot.as_ref().is_some_and(|slot| {
                slot.next
                    .get(dir)
                    .is_some_and(|entry| matches!(entry.want, SlotWant::Dir(_)))
            });
            if !known {
                overlay.real_dir(&ws.join(dir), false)?;
            }
        }
        let dest = ws.join(&input.path);
        let want = SlotWant::BuildInput(input.oid.clone(), input.executable);
        // A timestamp-racy copy is refreshed from the blob instead of trusting its stamp.
        if overlay.reuse_slot_entry(&dest, &want, || false)? {
            let len = fs::symlink_metadata(&dest)
                .map_err(|e| format!("stat tracked build input {}: {e}", input.path))?
                .len();
            overlay.admit(len)?;
            overlay.reused_files += 1;
            overlay.reused_bytes += len;
        } else {
            missing.push((input, dest, want));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let mut git = build_input_git(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("read tracked build inputs: {e}"))?;
    let mut input_pipe = git.stdin.take().ok_or("missing Git input pipe")?;
    let mut output = BufReader::new(git.stdout.take().ok_or("missing Git output pipe")?);
    let result: Result<(), String> = (|| {
        for (input, dest, want) in missing {
            let copy = || -> Result<(), String> {
                writeln!(input_pipe, "{}", input.oid).map_err(|e| e.to_string())?;
                let mut header = String::new();
                output.read_line(&mut header).map_err(|e| e.to_string())?;
                let mut fields = header.split_ascii_whitespace();
                if fields.next() != Some(input.oid.as_str()) || fields.next() != Some("blob") {
                    return Err("Git did not return the committed blob".into());
                }
                let len = fields
                    .next()
                    .and_then(|field| field.parse::<u64>().ok())
                    .ok_or("Git did not return a valid blob size")?;
                overlay.admit(len)?;

                let mut file = fs::File::create_new(&dest).map_err(|e| e.to_string())?;
                let copied = std::io::copy(&mut output.by_ref().take(len), &mut file)
                    .map_err(|e| e.to_string())?;
                let mut separator = [0];
                if copied != len
                    || output.read_exact(&mut separator).is_err()
                    || separator != [b'\n']
                {
                    return Err("Git returned an incomplete blob".into());
                }
                #[cfg(unix)]
                if input.executable {
                    use std::os::unix::fs::PermissionsExt as _;
                    file.set_permissions(fs::Permissions::from_mode(0o755))
                        .map_err(|e| e.to_string())?;
                }
                overlay.copied_files += 1;
                overlay.copied_bytes += len;
                overlay.record_slot_entry(&dest, want);
                Ok(())
            };
            copy().map_err(|e| format!("copy tracked build input {}: {e}", input.path))?;
        }
        Ok(())
    })();
    drop(input_pipe);
    if result.is_err() {
        let _ = git.kill();
    }
    let status = git
        .wait()
        .map_err(|e| format!("wait for Git build inputs: {e}"));
    result?;
    if !status?.success() {
        return Err("Git failed while reading tracked build inputs".into());
    }
    Ok(())
}

/// Children of a target directory that belong to SACE slot workspaces/staging or sibling slots
/// and must never be counted toward or removed by a single slot's artifact prune.
pub(super) fn is_preserved_slot_child(name: &str) -> bool {
    crate::scratch_gc::parse_slot_workspace_pid(name).is_some()
        || crate::scratch_gc::parse_slot_staging_pid(name).is_some()
        || name.starts_with("slot-")
}

/// If `path` lives inside a SACE `sace-t/<hash>-p<pid>` (or legacy `sace-test-target/...`)
/// directory tree, return the scratch base directory above `sace-t` so dead sibling PID target
/// directories can be reaped on cold slot init (issue #301).
pub(super) fn slot_target_base_for(path: &Path) -> Option<&Path> {
    let mut cur = path.parent();
    for _ in 0..3 {
        let dir = cur?;
        if dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| crate::scratch_gc::TARGET_ROOTS.contains(&name))
        {
            return dir.parent();
        }
        cur = dir.parent();
    }
    None
}

/// Reap dead-PID `sace-t/*-p<dead_pid>` orphan target directories in the scratch base owning
/// `slot_path`, delegating to [`crate::scratch_gc::reap_dead_targets_in`].
pub(super) fn reap_dead_slot_targets_for(slot_path: &Path) {
    if let Some(base) = slot_target_base_for(slot_path) {
        let _ = crate::scratch_gc::reap_dead_targets_in(base);
    }
}

/// Overlay policy knobs shared by ephemeral and slotted materialization.
#[derive(Clone, Copy)]
pub(super) struct OverlayOpts<'a> {
    pub(super) caps: ScaffoldCaps,
    pub(super) sandbox: &'a crate::repo_config::SandboxSection,
    pub(super) deps_workspace: Option<&'a Path>,
    /// Active language adapter used to prune tracked source files deleted in earlier commits.
    pub(super) adapter: Option<&'a dyn LanguageAdapter>,
}
