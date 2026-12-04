//! Repository walk for `.html` / `.htm` / `.svg` / `.blade.php` files: dependency, build and
//! framework cache directories skipped, simple root `.gitignore` patterns respected, symlinks
//! never followed, sorted output (the shared [`sace_host::WorkspaceDiscovery`]).

use crate::dialect::is_html_path;
use sace_host::WorkspaceDiscovery;
use std::path::Path;

/// Directories never scanned (VCS metadata, dependencies, build output, framework caches).
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    "coverage",
    ".next",
    ".nuxt",
    "storage",
    "bootstrap/cache",
    "public/build",
    "public/vendor",
    ".lake",
    ".venv",
    "__pycache__",
];

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for markup under `root`.
pub(crate) fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root)
        .select(is_html_path)
        .skip_dirs(SKIP_DIRS)
        .filter_ignored(false)
}

/// Every markup file under `root`, as sorted `/`-separated relative paths: Git's view of the
/// work tree (tracked and untracked files minus every exclude rule) inside one, else a walk that
/// honours the root `.gitignore`.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

#[cfg(test)]
mod tests {
    use super::discover;
    use std::fs;

    #[test]
    fn walks_markup_files_skipping_vendor_and_gitignored() {
        let base = std::env::temp_dir().join(format!("sace-html-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in [
            "resources/views/layouts",
            "vendor/x",
            "node_modules/y",
            "public/build",
            "tmp",
        ] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in [
            "index.html",
            "logo.svg",
            "resources/views/layouts/app.blade.php",
            "resources/views/skip.blade.php",
            "app.php",
            "vendor/x/a.html",
            "node_modules/y/b.html",
            "public/build/c.html",
            "tmp/t.html",
            "notes.md",
        ] {
            fs::write(base.join(f), "<p></p>\n").unwrap();
        }
        fs::write(
            base.join(".gitignore"),
            "# c\ntmp/\nskip.blade.php\n!keep.html\n",
        )
        .unwrap();
        let found = discover(&base).unwrap();
        assert_eq!(
            found,
            [
                "index.html",
                "logo.svg",
                "resources/views/layouts/app.blade.php"
            ]
        );
        assert!(discover(&base.join("index.html")).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
