//! Repository walk for `.html` / `.htm` / `.svg` / `.blade.php` files: dependency, build and
//! framework cache directories skipped, simple root `.gitignore` patterns respected, symlinks
//! never followed, sorted output.

use crate::dialect::is_html_path;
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

/// Root `.gitignore` rules `(pattern, anchored, dir_only)` plus the walk built on them.
#[derive(Debug, Default)]
pub struct Discovery {
    rules: Vec<(String, bool, bool)>,
}

impl Discovery {
    /// Load the root `.gitignore` of `root` (negations are ignored: they never hide a file).
    pub fn load(root: &Path) -> Self {
        let Ok(text) = fs::read_to_string(root.join(".gitignore")) else {
            return Self::default();
        };
        let mut rules = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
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

    /// Whether repo-relative `rel` is ignored.
    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        self.rules.iter().any(|(pat, anchored, dir_only)| {
            if *dir_only && !is_dir {
                return false;
            }
            if *anchored {
                Self::glob(pat.as_bytes(), rel.as_bytes())
            } else {
                let name = rel.rsplit('/').next().unwrap_or(rel);
                Self::glob(pat.as_bytes(), name.as_bytes())
            }
        })
    }

    /// `*` (within a segment), `**` (across segments) and `?` glob match.
    pub fn glob(p: &[u8], s: &[u8]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') if p.get(1) == Some(&b'*') => {
                let slash = p.get(2) == Some(&b'/');
                let rest = if slash { &p[3..] } else { &p[2..] };
                (0..=s.len())
                    .any(|k| (k == 0 || s[k - 1] == b'/' || !slash) && Self::glob(rest, &s[k..]))
            }
            Some(b'*') => (0..=s.len())
                .take_while(|k| *k == 0 || s[k - 1] != b'/')
                .any(|k| Self::glob(&p[1..], &s[k..])),
            Some(b'?') => !s.is_empty() && s[0] != b'/' && Self::glob(&p[1..], &s[1..]),
            Some(c) => s.first() == Some(c) && Self::glob(&p[1..], &s[1..]),
        }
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

    /// Every markup file under `root`, as sorted `/`-separated relative paths.
    pub fn files(root: &Path) -> Result<Vec<String>, String> {
        if !root.is_dir() {
            return Err(format!(
                "import root `{}` is not a directory",
                root.display()
            ));
        }
        let ignore = Self::load(root);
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
                    if !Self::skipped_dir(&rel) && !ignore.ignored(&rel, true) {
                        stack.push(rel);
                    }
                } else if ft.is_file() && is_html_path(&rel) && !ignore.ignored(&rel, false) {
                    out.push(rel);
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let found = Discovery::files(&base).unwrap();
        assert_eq!(
            found,
            [
                "index.html",
                "logo.svg",
                "resources/views/layouts/app.blade.php"
            ]
        );
        assert!(Discovery::files(&base.join("index.html")).is_err());
        let _ = fs::remove_dir_all(&base);
        assert!(Discovery::glob(b"**/x/*.html", b"a/b/x/y.html"));
        assert!(!Discovery::glob(b"*.html", b"a/y.html"));
    }
}
