//! Repository walk for stylesheet files (`.css`, `.scss`, `.sass`, `.less`): dependency / build
//! directories skipped, simple root `.gitignore` patterns respected, symlinks never followed,
//! sorted output.

use crate::scan::Dialect;
use std::fs;
use std::path::Path;

/// Directories never scanned (VCS metadata, dependencies, build output, framework caches).
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    ".next",
    "storage",
    ".lake",
    ".venv",
    "__pycache__",
];

/// `*` (no `/`), `**` (anything), `?` (one char) glob match of `pat` against `s`.
fn glob(pat: &[u8], s: &[u8]) -> bool {
    let Some((&p, rest)) = pat.split_first() else {
        return s.is_empty();
    };
    match p {
        b'*' if rest.first() == Some(&b'*') => {
            let rest = rest.get(1..).unwrap_or_default();
            let rest = rest.strip_prefix(b"/").unwrap_or(rest);
            (0..=s.len()).any(|k| glob(rest, s.get(k..).unwrap_or_default()))
        }
        b'*' => (0..=s.len())
            .take_while(|&k| k == 0 || s.get(k - 1) != Some(&b'/'))
            .any(|k| glob(rest, s.get(k..).unwrap_or_default())),
        b'?' => s
            .split_first()
            .is_some_and(|(&c, tail)| c != b'/' && glob(rest, tail)),
        _ => s
            .split_first()
            .is_some_and(|(&c, tail)| c == p && glob(rest, tail)),
    }
}

/// Root `.gitignore` rules: `(pattern, anchored, dir_only)`; negations are ignored so they can
/// never hide a file by accident.
fn gitignore(root: &Path) -> Vec<(String, bool, bool)> {
    let Ok(text) = fs::read_to_string(root.join(".gitignore")) else {
        return Vec::new();
    };
    let mut rules = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let dir_only = line.ends_with('/');
        let pat = line.trim_end_matches('/');
        let anchored = pat.trim_start_matches('/').contains('/') || pat.starts_with('/');
        let pat = pat.trim_start_matches('/').to_string();
        if !pat.is_empty() {
            rules.push((pat, anchored, dir_only));
        }
    }
    rules
}

fn ignored(rules: &[(String, bool, bool)], rel: &str, is_dir: bool) -> bool {
    rules.iter().any(|(pat, anchored, dir_only)| {
        if *dir_only && !is_dir {
            return false;
        }
        let subject = if *anchored {
            rel
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        };
        glob(pat.as_bytes(), subject.as_bytes())
    })
}

/// Every stylesheet under `root`, as sorted `/`-separated relative paths: Git's view of the work
/// tree (tracked and untracked files minus every exclude rule) inside one, else a walk that
/// honours the root `.gitignore`.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    if !root.is_dir() {
        return Err(format!(
            "import root `{}` is not a directory",
            root.display()
        ));
    }
    if let Ok(listed) = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        && listed.status.success()
    {
        let mut paths: Vec<_> = listed
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| Dialect::from_path(path).is_some())
            .filter(|relative| {
                sace_engine::adapter::check_import_path(relative, SKIP_DIRS, |path, directory| {
                    let path = root.join(path);
                    fs::symlink_metadata(&path).is_ok_and(|meta| {
                        if directory {
                            meta.is_dir() && fs::symlink_metadata(path.join(".git")).is_err()
                        } else {
                            meta.is_file()
                        }
                    })
                })
            })
            .map(str::to_owned)
            .collect();
        paths.sort_unstable();
        paths.dedup();
        return Ok(paths);
    }
    let rules = gitignore(root);
    let mut out = Vec::new();
    let mut stack = vec![String::new()];
    while let Some(dir) = stack.pop() {
        let abs = if dir.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&dir)
        };
        let entries =
            fs::read_dir(&abs).map_err(|e| format!("cannot read `{}`: {e}", abs.display()))?;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            let rel = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) && !ignored(&rules, &rel, true) {
                    stack.push(rel);
                }
            } else if ft.is_file()
                && Dialect::from_path(&rel).is_some()
                && !ignored(&rules, &rel, false)
            {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The `paths` Git's exclude rules hide (nested `.gitignore` files with `!` negations,
/// `.git/info/exclude`, `core.excludesFile`) exactly as `git ls-files --exclude-standard` omits
/// them from [`discover`]; tracked files are never ignored. `None` outside a Git work tree.
pub(crate) fn git_ignored(
    root: &Path,
    paths: &[String],
) -> Option<std::collections::BTreeSet<String>> {
    if paths.is_empty() {
        return Some(std::collections::BTreeSet::new());
    }
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|path| path.bytes().chain([0]))
        .collect();
    // Feed stdin from another thread so a large answer cannot fill the pipe and deadlock.
    let writer = child
        .stdin
        .take()
        .map(|mut stdin| std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input)));
    let output = child.wait_with_output().ok()?;
    writer?.join().ok()?.ok()?;
    // 0: some paths are ignored, 1: none are; anything else is not a usable work tree.
    matches!(output.status.code(), Some(0 | 1)).then(|| {
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| !path.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
}

/// Drops the `paths` [`discover`] would never list: those Git's exclude rules hide or, outside a
/// Git work tree, those the root `.gitignore` matches (the file or one of its directories).
pub(crate) fn retain_unignored(root: &Path, paths: &mut Vec<String>) {
    if let Some(ignored) = git_ignored(root, paths) {
        paths.retain(|path| !ignored.contains(path));
        return;
    }
    let rules = gitignore(root);
    paths.retain(|path| {
        let mut prefix = String::new();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if ignored(&rules, &prefix, parts.peek().is_some()) {
                return false;
            }
        }
        true
    });
}
