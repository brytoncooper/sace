//! Repository walk for `.md` / `.mdc` files: standard build / dependency directories skipped,
//! simple root `.gitignore` patterns respected, symlinks never followed, sorted output (the
//! shared [`sace_host::WorkspaceDiscovery`]).

use crate::model::is_markdown_path;
use sace_host::{RootGitignore, WorkspaceDiscovery, under_skipped_dir};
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

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for Markdown under `root`.
pub(crate) fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root)
        .select(is_markdown_path)
        .skip_dirs(SKIP_DIRS)
}

/// Whether [`discover`] under `root` would import repo-relative `rel`: a Markdown regular file
/// (no symlink on the way, exact-case names), outside skipped and root-`.gitignore`d paths.
pub(crate) fn importable(root: &Path, rel: &str) -> bool {
    if !is_markdown_path(rel) || skipped_path(rel) || discovery(root).check_path(rel).is_err() {
        return false;
    }
    let ignore = RootGitignore::load(root);
    let segs: Vec<&str> = rel.split('/').collect();
    let mut dir = root.to_path_buf();
    let mut prefix = String::new();
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        // Exact-case spelling (a case-insensitive filesystem resolves any spelling).
        if !entries
            .flatten()
            .any(|e| e.file_name().to_str() == Some(seg))
            || ignore.ignored(&prefix, !last)
        {
            return false;
        }
        dir.push(seg);
    }
    true
}

/// Whether repo-relative `path` lies under a directory [`discover`] never scans.
pub(crate) fn skipped_path(path: &str) -> bool {
    under_skipped_dir(path, SKIP_DIRS)
}

/// Every Markdown / Cursor rule file under `root`, as sorted `/`-separated relative paths: Git's
/// view of the work tree inside one, else a walk honouring the root `.gitignore`.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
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
