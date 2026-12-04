//! Repository walk for stylesheet files (`.css`, `.scss`, `.sass`, `.less`): dependency / build
//! directories skipped, simple root `.gitignore` patterns respected, symlinks never followed,
//! sorted output (the shared [`sace_host::WorkspaceDiscovery`]).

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
    ".next",
    "storage",
    ".lake",
    ".venv",
    "__pycache__",
];

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for stylesheets under
/// `root`.
pub(crate) fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root)
        .select(crate::is_stylesheet_path)
        .skip_dirs(SKIP_DIRS)
}

/// Every stylesheet under `root`, as sorted `/`-separated relative paths: Git's view of the work
/// tree (tracked and untracked files minus every exclude rule) inside one, else a walk that
/// honours the root `.gitignore`.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}
