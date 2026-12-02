//! `import_repo` / `import_files`: walk `.rs` files, extract symbols, resolve refs, hash.

use crate::extract::{extract_file, sanitize, surface_for};
use crate::model::{Container, Contract, Snapshot, SymbolVersion, sha256_hex};
use crate::resolve::CrateIndex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

pub const LANGUAGE: &str = "rust";

/// Directory names skipped when they are NOT known to git: build output and vendored trees.
/// `target` is only skipped when it really is Cargo build output ([`is_build_output_dir`]), so a
/// source module directory such as `src/input/target/` is still imported.
const DEFAULT_SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "cdk.out",
    "coverage",
    "__pycache__",
];

/// `SACE_EXCLUDE`: comma-separated directory names the user excludes everywhere, tracked or not.
fn user_excluded_dirs() -> BTreeSet<String> {
    std::env::var("SACE_EXCLUDE")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(String::from)
        .collect()
}

/// Is `dir` (a directory named `target`, or any directory) Cargo build output rather than source?
/// Cargo writes `CACHEDIR.TAG` and `.rustc_info.json` into every target dir it creates; `debug/`
/// / `release/` profiles and a sibling `Cargo.toml` identify older or partial ones.
pub fn is_build_output_dir(dir: &Path) -> bool {
    dir.join("CACHEDIR.TAG").is_file()
        || dir.join(".rustc_info.json").is_file()
        || dir.join("debug").is_dir()
        || dir.join("release").is_dir()
        || dir.parent().is_some_and(|p| p.join("Cargo.toml").is_file())
}

/// Should a directory found by a filesystem walk (no git information) be skipped? Dot-dirs,
/// `SACE_EXCLUDE`, the default skip names, and `target` only when it is build output.
pub fn skip_walked_dir(dir: &Path, name: &str, user: &BTreeSet<String>) -> bool {
    if name.starts_with('.') || user.contains(name) {
        return true;
    }
    if name == "target" {
        return is_build_output_dir(dir);
    }
    DEFAULT_SKIP_DIRS.contains(&name)
}

/// `SACE_RESPECT_GITIGNORE` (default ON; `0` / `false` / `no` / `off` disable it).
fn respect_gitignore() -> bool {
    !matches!(
        std::env::var("SACE_RESPECT_GITIGNORE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

pub fn git_ls(root: &Path, args: &[&str]) -> Option<BTreeSet<String>> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .collect(),
    )
}

/// What git knows under `root`, as `root`-relative `/` paths.
#[derive(Debug, Default)]
pub struct GitFiles {
    /// `git ls-files --cached`: tracked (including tracked files a `.gitignore` re-includes or
    /// that were force-added under an ignored directory such as `**/target/`). May list files
    /// deleted from the working tree.
    pub tracked: BTreeSet<String>,
    /// `git ls-files --others --exclude-standard`: untracked and not ignored.
    pub untracked: BTreeSet<String>,
}

/// [`GitFiles`] of `root`, or `None` when `root` is not in a git worktree, git fails, gitignore
/// support is off, or git lists nothing (e.g. `root` itself is ignored by an enclosing repo).
pub fn git_files(root: &Path) -> Option<GitFiles> {
    if !respect_gitignore() {
        return None;
    }
    let tracked = git_ls(root, &["--cached"])?;
    let untracked = git_ls(root, &["--others", "--exclude-standard"])?;
    if tracked.is_empty() && untracked.is_empty() {
        return None;
    }
    Some(GitFiles { tracked, untracked })
}

/// Should an UNTRACKED (but not ignored) `rel` path be skipped by the default name rules? Git
/// has not ignored it, but a repo without a `target/` ignore rule would otherwise flood us with
/// build output.
pub fn untracked_in_skipped_dir(root: &Path, rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let Some((_, dirs)) = parts.split_last() else {
        return true;
    };
    let mut cur = root.to_path_buf();
    for d in dirs {
        cur.push(d);
        if *d == "target" {
            if is_build_output_dir(&cur) {
                return true;
            }
        } else if DEFAULT_SKIP_DIRS.contains(d) {
            return true;
        }
    }
    false
}

/// Sorted repo-relative (`/`-separated) paths of every `.rs` file under `root`.
///
/// Inside a git worktree the list comes from git, which has already applied every `.gitignore`
/// (including `!…/target/…` re-includes): tracked files are always kept (only dot-dirs and
/// `SACE_EXCLUDE` apply), untracked-but-not-ignored files additionally skip the default build /
/// vendor directories. Outside git, a recursive walk skips dot-dirs, `SACE_EXCLUDE`, the default
/// names, and `target/` directories that are Cargo build output.
pub fn walk_rs_files(root: &Path) -> Result<Vec<String>, String> {
    let user = user_excluded_dirs();
    if let Some(git) = git_files(root) {
        let keep = |rel: &String, tracked: bool| {
            let parts: Vec<&str> = rel.split('/').collect();
            let Some((file, dirs)) = parts.split_last() else {
                return false;
            };
            file.ends_with(".rs")
                && !dirs.iter().any(|d| d.starts_with('.') || user.contains(*d))
                && (tracked || !untracked_in_skipped_dir(root, rel))
                // `--cached` also lists files deleted from the working tree.
                && fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.is_file())
        };
        let mut out: BTreeSet<String> = git
            .tracked
            .iter()
            .filter(|rel| keep(rel, true))
            .cloned()
            .collect();
        out.extend(git.untracked.iter().filter(|rel| keep(rel, false)).cloned());
        return Ok(out.into_iter().collect());
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = fs::read_dir(&dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let ft = match ent.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let path = ent.path();
            if ft.is_dir() {
                if skip_walked_dir(&path, &name, &user) {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() && name.ends_with(".rs") {
                let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn unique_id(taken: &mut BTreeSet<String>, candidates: &[String], salt: &str) -> String {
    for c in candidates {
        if taken.insert(c.clone()) {
            return c.clone();
        }
    }
    let mut n = 0u32;
    loop {
        let c = format!(
            "{}_{}",
            candidates[0],
            &sha256_hex(format!("{salt}#{n}").as_bytes())[..8]
        );
        if taken.insert(c.clone()) {
            return c;
        }
        n += 1;
    }
}

/// Build a full snapshot from in-memory `(path_meta, source)` files.
#[cfg(test)]
pub fn build_snapshot(files: &[(String, String)]) -> Snapshot {
    build_snapshot_in(files, None)
}

pub fn read_files(root: &Path, rels: &[String]) -> Result<Vec<(String, String)>, String> {
    rels.iter()
        .map(|rel| {
            let p = root.join(rel);
            let bytes = fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
            let src = String::from_utf8(bytes).map_err(|_| format!("{rel}: not valid UTF-8"))?;
            Ok((rel.clone(), src))
        })
        .collect()
}

pub fn import_repo(root: &Path) -> Result<Snapshot, String> {
    let rels = walk_rs_files(root)?;
    Ok(build_snapshot_in(&read_files(root, &rels)?, Some(root)))
}

/// Incremental import for `sync_from_git`: ids are identical to a full import because they are
/// derived from paths and names only; refs resolve against the whole crate on disk.
pub fn import_files(root: &Path, wanted: &[String]) -> Result<Snapshot, String> {
    let full = import_repo(root)?;
    let wanted: BTreeSet<String> = wanted
        .iter()
        .map(|p| p.trim_start_matches("./").replace('\\', "/"))
        .collect();
    let containers: BTreeMap<_, _> = full
        .containers
        .into_iter()
        .filter(|(_, c)| wanted.contains(&c.path_meta))
        .collect();
    let symbols = full
        .symbols
        .into_iter()
        .filter(|(_, s)| containers.contains_key(&s.container_id))
        .collect();
    let mut snap = Snapshot {
        snapshot_id: String::new(),
        symbols,
        containers,
    };
    snap.compute_id();
    Ok(snap)
}

/// Keep inter-item trivia in the parent, with stable ID slots for its children.
fn impl_children(parent: &mut SymbolVersion, taken: &mut BTreeSet<String>) -> Vec<SymbolVersion> {
    let extracted = crate::extract::extract_impl_members(&parent.body);
    if extracted.is_empty() {
        return Vec::new();
    }
    let prefix = crate::project::IMPL_LAYOUT_PREFIX;
    let mut trivia = Vec::with_capacity(extracted.len() + 1);
    let mut end = 0;
    for member in &extracted {
        trivia.push(&parent.body[end..member.range.start]);
        end = member.range.end;
    }
    trivia.push(&parent.body[end..]);
    let mut key = 0u64;
    let marker = loop {
        let candidate = format!("/*sace-rs-impl-slot-{key}:");
        if !trivia.iter().any(|gap| gap.contains(&candidate)) {
            break candidate;
        }
        key += 1;
    };
    let mut shell = format!("{prefix}{key}*/");
    let mut previous_end = 0;
    let mut names = BTreeMap::new();
    let mut children = Vec::with_capacity(extracted.len());
    for (index, member) in extracted.into_iter().enumerate() {
        let info = member.info;
        let count = names
            .entry((info.namespace, info.name.clone()))
            .or_insert(0);
        let name = if *count == 0 {
            info.name
        } else {
            format!("{}#{}", info.name, count)
        };
        *count += 1;
        let slug = sanitize(&name.replace('#', "_"));
        let id = unique_id(
            taken,
            &[
                format!("{}__{slug}", parent.symbol_id),
                format!("{}__{}_{slug}", parent.symbol_id, info.namespace),
            ],
            &format!("{}:{}:{name}", parent.symbol_id, info.namespace),
        );
        shell.push_str(&parent.body[previous_end..member.range.start]);
        shell.push_str(&format!("{marker}{id}*/"));
        previous_end = member.range.end;
        let mut child = parent.clone();
        child.symbol_id = id;
        child.parent_id = Some(parent.symbol_id.clone());
        child.kind = info.kind.into();
        child.namespace = info.namespace.into();
        child.display_name = name;
        child.visibility = info.visibility;
        child.body = parent.body[member.range].to_string();
        child.doc = member.doc;
        child.contract = Contract::new(LANGUAGE, &member.surface);
        child.order_rank = index as u64;
        children.push(child);
    }
    shell.push_str(&parent.body[previous_end..]);
    parent.body = shell;
    parent.contract = Contract::new(LANGUAGE, &surface_for(&parent.body));
    children
}

/// [`build_snapshot`] with the import root, whose `Cargo.toml`s name the library crates that
/// integration tests, examples, benches and binaries refer to (see `CrateIndex::build_in`).
pub fn build_snapshot_in(files: &[(String, String)], root: Option<&Path>) -> Snapshot {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    let mut taken_ctr = BTreeSet::new();
    let mut taken_sym = BTreeSet::new();

    for (rel, src) in files {
        let raw = extract_file(src);
        if let Some(err) = &raw.parse_error {
            eprintln!(
                "[sace-adapter-rs] {rel}: not parseable by syn ({err}); imported as one verbatim symbol"
            );
        }
        let stem = rel.strip_suffix(".rs").unwrap_or(rel);
        let fslug = sanitize(stem);
        let cid = unique_id(&mut taken_ctr, &[format!("ctr_{fslug}")], rel);
        let mut name_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut members = Vec::new();
        let mut ordering_sensitive = false;
        for it in &raw.items {
            let n = name_counts
                .entry((it.namespace.clone(), it.name.clone()))
                .or_insert(0);
            let display = if *n == 0 {
                it.name.clone()
            } else {
                format!("{}#{}", it.name, n)
            };
            *n += 1;
            let dslug = sanitize(&display.replace('#', "_"));
            let sid = unique_id(
                &mut taken_sym,
                &[
                    format!("sym_{fslug}__{dslug}"),
                    format!("sym_{fslug}__{}_{dslug}", it.namespace),
                ],
                &format!("{rel}:{}:{display}", it.namespace),
            );
            if it.kind == "macro" {
                ordering_sensitive = true;
            }
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: true,
                language: LANGUAGE.into(),
                kind: it.kind.clone(),
                display_name: display,
                namespace: it.namespace.clone(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: it.visibility.clone(),
                body: it.text.clone(),
                doc: it.doc.clone(),
                contract: Contract::new(LANGUAGE, &surface_for(&it.text)),
                refs: BTreeSet::new(),
                order_rank: it.order_rank,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
            };
            members.push(sid.clone());
            if sv.kind == "impl" {
                for child in impl_children(&mut sv, &mut taken_sym) {
                    members.push(child.symbol_id.clone());
                    symbols.insert(child.symbol_id.clone(), child);
                }
            }
            symbols.insert(sid, sv);
        }
        let file_name = rel.rsplit('/').next().unwrap_or(rel);
        let kind = if matches!(file_name, "lib.rs" | "main.rs") {
            "crate_root"
        } else {
            "module"
        };
        containers.insert(
            cid.clone(),
            Container {
                container_id: cid,
                language: LANGUAGE.into(),
                kind: kind.into(),
                path_meta: rel.clone(),
                members,
                dep_order: Vec::new(),
                external_imports: raw.external_imports,
                ordering_sensitive,
                order_ver: 0,
                container_hash: String::new(),
            },
        );
    }

    let mut snap = Snapshot {
        snapshot_id: String::new(),
        symbols,
        containers,
    };
    let idx = CrateIndex::build_in(&snap, root);
    let refs: BTreeMap<String, _> = snap
        .symbols
        .values()
        .map(|sv| (sv.symbol_id.clone(), idx.refs_for(sv).0))
        .collect();
    for (sid, edges) in refs {
        if let Some(sv) = snap.symbols.get_mut(&sid) {
            sv.refs = edges.into_iter().collect();
            sv.rehash();
        }
    }
    let deps: BTreeMap<String, _> = snap
        .containers
        .keys()
        .map(|cid| (cid.clone(), idx.dep_order(&snap, cid)))
        .collect();
    for (cid, d) in deps {
        if let Some(c) = snap.containers.get_mut(&cid) {
            c.dep_order = d;
            c.rehash();
        }
    }
    snap.compute_id();
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sace-rs-walk-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn walk_respects_gitignore_and_skips_deleted_tracked_files() {
        let root = scratch("gitignore");
        write(&root, "src/lib.rs", "pub fn a() {}\n");
        write(&root, "src/gone.rs", "pub fn g() {}\n");
        write(&root, "generated/out.rs", "pub fn gen() {}\n");
        write(&root, "src/nested/.gitignore", "local_*.rs\n");
        write(&root, "src/nested/keep.rs", "pub fn k() {}\n");
        write(&root, "src/nested/local_tmp.rs", "pub fn t() {}\n");
        write(&root, "target/debug/build.rs", "fn main() {}\n");
        write(&root, ".gitignore", "generated/\n");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            return; // git unavailable: the walk fallback is covered by every other import test
        }
        git(&["add", "src/gone.rs"]);
        fs::remove_file(root.join("src/gone.rs")).unwrap();

        assert_eq!(
            walk_rs_files(&root).unwrap(),
            vec!["src/lib.rs".to_string(), "src/nested/keep.rs".to_string()]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Worth-style layout: `**/target/` is ignored, but tracked source lives in a module dir
    /// named `target` (force-added / re-included). Git already applied `.gitignore`, so the
    /// tracked file must be imported while real build output stays out.
    #[test]
    fn walk_keeps_tracked_source_under_target_dirs() {
        let root = scratch("tracked-target");
        write(&root, "Cargo.toml", "[package]\nname = \"x\"\n");
        write(&root, "src/lib.rs", "pub mod target;\n");
        write(&root, "src/target/mod.rs", "pub fn native_basis() {}\n");
        write(&root, "target/debug/junk.rs", "fn junk() {}\n");
        write(
            &root,
            "target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        write(&root, ".gitignore", "**/target/\n!src/target/mod.rs\n");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            return;
        }
        // A `!` rule cannot re-include a file under an ignored directory: git does not list it
        // until it is tracked, which is exactly the Worth case (`git add -f`).
        assert!(
            !walk_rs_files(&root)
                .unwrap()
                .contains(&"src/target/mod.rs".to_string())
        );
        assert!(git(&["add", "-f", "src/target/mod.rs"]).status.success());
        assert_eq!(
            walk_rs_files(&root).unwrap(),
            vec!["src/lib.rs".to_string(), "src/target/mod.rs".to_string()]
        );
        let g = git_files(&root).unwrap();
        assert!(g.tracked.contains("src/target/mod.rs"));
        assert!(!g.untracked.iter().any(|f| f.starts_with("target/")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_fallback_skips_only_build_output_target_dirs() {
        let root = scratch("plain-target");
        write(&root, "Cargo.toml", "[package]\nname = \"x\"\n");
        write(&root, "src/lib.rs", "pub mod target;\n");
        write(&root, "src/target/mod.rs", "pub fn native_basis() {}\n");
        write(&root, "target/debug/junk.rs", "fn junk() {}\n");
        write(
            &root,
            "sub/target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        write(&root, "sub/target/x.rs", "fn x() {}\n");
        assert_eq!(
            walk_rs_files(&root).unwrap(),
            vec!["src/lib.rs".to_string(), "src/target/mod.rs".to_string()]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_falls_back_outside_git() {
        let root = scratch("plain");
        write(&root, "a.rs", "fn a() {}\n");
        write(&root, "node_modules/x.rs", "fn x() {}\n");
        write(&root, "cdk.out/y.rs", "fn y() {}\n");
        write(&root, ".hidden/z.rs", "fn z() {}\n");
        // A dir outside any git worktree (temp dir): git ls-files fails -> recursive walk.
        assert_eq!(walk_rs_files(&root).unwrap(), vec!["a.rs".to_string()]);
        let _ = fs::remove_dir_all(&root);
    }
}
