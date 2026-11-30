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

/// Every stylesheet under `root`, as sorted `/`-separated relative paths.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    if !root.is_dir() {
        return Err(format!(
            "import root `{}` is not a directory",
            root.display()
        ));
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
