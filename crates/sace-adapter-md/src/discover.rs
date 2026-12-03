//! Repository walk for `.md` / `.mdc` files: standard build / dependency directories skipped,
//! simple root `.gitignore` patterns respected, symlinks never followed, sorted output.

use crate::frontmatter::glob_matches;
use crate::model::is_markdown_path;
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
    "bootstrap/cache",
    ".lake",
    ".venv",
    "__pycache__",
];

#[derive(Debug, Default)]
struct GitIgnore {
    /// `(pattern, anchored, dir_only)`
    rules: Vec<(String, bool, bool)>,
}

impl GitIgnore {
    fn load(root: &Path) -> Self {
        let Ok(text) = fs::read_to_string(root.join(".gitignore")) else {
            return Self::default();
        };
        let mut rules = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            // Negations are not supported: never let them hide a file by accident.
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let dir_only = line.ends_with('/');
            let pat = line.trim_end_matches('/');
            let anchored = pat.starts_with('/') || pat.trim_start_matches('/').contains('/');
            let pat = pat.trim_start_matches('/').to_string();
            if !pat.is_empty() {
                rules.push((pat, anchored, dir_only));
            }
        }
        Self { rules }
    }

    fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        self.rules.iter().any(|(pat, anchored, dir_only)| {
            if *dir_only && !is_dir {
                return false;
            }
            if *anchored {
                glob_matches(pat, rel)
            } else {
                let name = rel.rsplit('/').next().unwrap_or(rel);
                glob_matches(pat, name)
            }
        })
    }
}

/// Whether [`discover`] under `root` would import repo-relative `rel`: a Markdown regular file
/// (no symlink on the way, exact-case names), outside skipped and root-`.gitignore`d paths.
pub(crate) fn importable(root: &Path, rel: &str) -> bool {
    if !is_markdown_path(rel) || skipped_path(rel) {
        return false;
    }
    let ignore = GitIgnore::load(root);
    let segs: Vec<&str> = rel.split('/').collect();
    let mut dir = root.to_path_buf();
    let mut prefix = String::new();
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        if seg.is_empty() || *seg == "." || *seg == ".." {
            return false;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        let found = entries
            .flatten()
            .find(|e| e.file_name().to_str() == Some(seg));
        let Some(ft) = found.and_then(|e| e.file_type().ok()) else {
            return false;
        };
        let ok = if last { ft.is_file() } else { ft.is_dir() };
        if !ok || ignore.ignored(&prefix, !last) {
            return false;
        }
        dir.push(seg);
    }
    true
}

/// Whether repo-relative `path` lies under a directory [`discover`] never scans.
pub(crate) fn skipped_path(path: &str) -> bool {
    let mut prefix = String::new();
    let mut segs = path.split('/').peekable();
    while let Some(seg) = segs.next() {
        if segs.peek().is_none() {
            break;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if seg == ".." || skipped_dir(&prefix) {
            return true;
        }
    }
    false
}

fn skipped_dir(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    SKIP_DIRS.iter().any(|d| {
        if d.contains('/') {
            rel == *d || rel.ends_with(&format!("/{d}"))
        } else {
            name == *d
        }
    })
}

/// Every Markdown / Cursor rule file under `root`, as sorted `/`-separated relative paths.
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
            .filter(|path| is_markdown_path(path))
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
    let ignore = GitIgnore::load(root);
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
                name
            } else {
                format!("{dir}/{name}")
            };
            if ft.is_dir() {
                if !skipped_dir(&rel)
                    && !ignore.ignored(&rel, true)
                    && fs::symlink_metadata(entry.path().join(".git")).is_err()
                {
                    stack.push(rel);
                }
            } else if ft.is_file() && is_markdown_path(&rel) && !ignore.ignored(&rel, false) {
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
    let ignore = GitIgnore::load(root);
    paths.retain(|path| {
        let mut prefix = String::new();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if ignore.ignored(&prefix, parts.peek().is_some()) {
                return false;
            }
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_standard_dirs_and_gitignored_paths() {
        let base = std::env::temp_dir().join(format!("sace-md-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in [
            "docs/a",
            "node_modules/x",
            ".cursor/rules",
            "bootstrap/cache",
            "tmp",
            "target",
        ] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in [
            "README.md",
            "docs/a/b.md",
            "docs/a/skip.md",
            "node_modules/x/r.md",
            ".cursor/rules/rust.mdc",
            "bootstrap/cache/c.md",
            "tmp/t.md",
            "target/t.md",
            "notes.txt",
        ] {
            fs::write(base.join(f), "# x\n").unwrap();
        }
        fs::write(base.join(".gitignore"), "# c\ntmp/\nskip.md\n!keep.md\n").unwrap();
        let found = discover(&base).unwrap();
        assert_eq!(
            found,
            [".cursor/rules/rust.mdc", "README.md", "docs/a/b.md"]
        );
        let _ = fs::remove_dir_all(&base);
    }
}
