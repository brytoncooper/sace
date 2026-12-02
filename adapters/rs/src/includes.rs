//! Compile-time file inputs of Rust code (`include_str!` / `include_bytes!` / `include!`) for
//! the `validation_referenced_paths` RPC (#188): the polyglot router projects every SACE-tracked
//! target into the validation snapshot, so an asset created or edited only in SACE validates
//! before it is exported to Git.

use crate::model::Snapshot;
use std::collections::BTreeSet;
use std::path::Path;

/// One include macro argument this scanner understands.
enum Target {
    /// A literal path, relative to the including file's directory.
    File(String),
    /// The suffix of `concat!(env!("CARGO_MANIFEST_DIR"), "<suffix>")`.
    Manifest(String),
}

/// Minimal token cursor over Rust source text.
struct Cursor<'a> {
    rest: &'a str,
}

impl<'a> Cursor<'a> {
    fn eat(&mut self, token: &str) -> bool {
        match self.rest.trim_start().strip_prefix(token) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn open(&mut self) -> bool {
        self.eat("(") || self.eat("[") || self.eat("{")
    }

    fn close(&mut self) -> bool {
        self.eat(")") || self.eat("]") || self.eat("}")
    }

    /// A plain (common escapes only) or raw string literal.
    fn string(&mut self) -> Option<String> {
        let text: &'a str = self.rest.trim_start();
        if let Some(body) = text.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = body.char_indices();
            loop {
                let (at, ch) = chars.next()?;
                match ch {
                    '"' => {
                        self.rest = body.get(at + 1..)?;
                        return Some(out);
                    }
                    '\\' => {
                        let (_, escaped) = chars.next()?;
                        out.push(match escaped {
                            '\\' => '\\',
                            '"' => '"',
                            '\'' => '\'',
                            'n' => '\n',
                            't' => '\t',
                            '0' => '\0',
                            _ => return None,
                        });
                    }
                    other => out.push(other),
                }
            }
        }
        let raw = text.strip_prefix('r')?;
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        let body = raw.get(hashes..)?.strip_prefix('"')?;
        let close = format!("\"{}", "#".repeat(hashes));
        let end = body.find(&close)?;
        self.rest = body.get(end + close.len()..)?;
        Some(body.get(..end)?.to_string())
    }

    /// `concat!(env!("CARGO_MANIFEST_DIR"), "<suffix>")` -> `<suffix>`.
    fn manifest_suffix(&mut self) -> Option<String> {
        if !(self.eat("concat!") && self.open() && self.eat("env!") && self.open()) {
            return None;
        }
        if self.string()? != "CARGO_MANIFEST_DIR" {
            return None;
        }
        self.eat(",");
        if !(self.close() && self.eat(",")) {
            return None;
        }
        self.string()
    }
}

/// Every `include_str!` / `include_bytes!` / `include!` argument in `text` that is a string
/// literal or a `CARGO_MANIFEST_DIR` concatenation (anything else, e.g. `env!("OUT_DIR")`, is
/// skipped). Over-approximate: a macro inside a comment or a string counts too.
fn include_targets(text: &str) -> Vec<Target> {
    let mut out = Vec::new();
    for name in ["include_str!", "include_bytes!", "include!"] {
        for (at, _) in text.match_indices(name) {
            let glued = text
                .get(..at)
                .and_then(|before| before.chars().next_back())
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
            if glued {
                continue;
            }
            let mut cursor = Cursor {
                rest: text.get(at + name.len()..).unwrap_or_default(),
            };
            if !cursor.open() {
                continue;
            }
            let mut literal = Cursor { rest: cursor.rest };
            if let Some(path) = literal.string() {
                out.push(Target::File(path));
            } else if let Some(suffix) = cursor.manifest_suffix() {
                out.push(Target::Manifest(suffix));
            }
        }
    }
    out
}

/// `base/rel`, normalized (`.` dropped, `..` pops one component). `None` when `rel` is absolute
/// or the result escapes the repository root: such a target is never resolved.
fn resolve(base: &str, rel: &str) -> Option<String> {
    let rel = rel.replace('\\', "/");
    if rel.starts_with('/') || rel.as_bytes().get(1) == Some(&b':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(rel.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The package directory (`CARGO_MANIFEST_DIR`, repo-relative) of a file in `dir`: the nearest
/// ancestor, `dir` included, whose `Cargo.toml` the snapshot or the checkout at `repo_root` holds.
fn package_dir(dir: &str, manifests: &BTreeSet<&str>, repo_root: Option<&Path>) -> Option<String> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let manifest = if d.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{d}/Cargo.toml")
        };
        if manifests.contains(manifest.as_str())
            || repo_root.is_some_and(|root| root.join(&manifest).is_file())
        {
            return Some(d.to_string());
        }
        cur = (!d.is_empty()).then(|| d.rsplit_once('/').map_or("", |(parent, _)| parent));
    }
    None
}

/// Whether `path` is a plain repo-relative path (no absolute prefix, drive, empty, `.` or `..`
/// component) that may be written into a scratch mirror.
pub fn is_safe_relative(path: &str) -> bool {
    !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains(':'))
}

/// Repo-relative targets of every include macro in the live Rust code of `snap`: symbol bodies
/// and container headers (a crate's `#![doc = include_str!("../README.md")]`). All of `snap` is
/// scanned, not only the symbols under check, because the whole crate is compiled. Literal paths
/// resolve against the including file's directory, `concat!(env!("CARGO_MANIFEST_DIR"), "/..")`
/// against its package directory; absolute targets and targets escaping the repository root are
/// dropped.
pub fn referenced_paths(snap: &Snapshot, repo_root: Option<&Path>) -> BTreeSet<String> {
    let manifests: BTreeSet<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .filter(|p| p.rsplit('/').next() == Some("Cargo.toml"))
        .collect();
    let by_container = snap.symbols_by_container();
    let mut out = BTreeSet::new();
    for c in snap.containers.values().filter(|c| c.language == "rust") {
        let file = c.path_meta.replace('\\', "/");
        let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
        let bodies = by_container
            .get(c.container_id.as_str())
            .into_iter()
            .flatten()
            .map(|sv| sv.body.as_str());
        for text in c.external_imports.iter().map(String::as_str).chain(bodies) {
            for target in include_targets(text) {
                let resolved = match target {
                    Target::File(rel) => resolve(dir, &rel),
                    Target::Manifest(suffix) => suffix
                        .strip_prefix(['/', '\\'])
                        .and_then(|rel| resolve(&package_dir(dir, &manifests, repo_root)?, rel)),
                };
                out.extend(resolved);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(files: &[(&str, &str)]) -> Snapshot {
        let list: Vec<(String, String)> = files
            .iter()
            .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
            .collect();
        crate::import::build_snapshot(&list)
    }

    fn set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn include_targets_resolve_against_the_file_and_the_package_dir() {
        let mut snap = snapshot(&[
            (
                "crates/a/src/lib.rs",
                "#![doc = include_str!(\"../README.md\")]\n\npub const B: &str = include_str!(\"../assets/banner.txt\");\npub const I: &[u8] = include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/assets/info.txt\"));\npub const R: &str = include_str!(r#\"raw/../data.json\"#);\npub const O: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\npub const E: &str = include_str!(\"../../../../outside.txt\");\npub const A: &str = include_str!(\"/etc/passwd\");\npub const N: &str = my_include_str!(\"not/a/target.txt\");\n",
            ),
            ("crates/a/src/gen.rs", "include!(\"parts/one.rs\");\n"),
        ]);
        let want_without_manifest = set(&[
            "crates/a/README.md",
            "crates/a/assets/banner.txt",
            "crates/a/src/data.json",
            "crates/a/src/parts/one.rs",
        ]);
        assert_eq!(
            referenced_paths(&snap, None),
            want_without_manifest,
            "`CARGO_MANIFEST_DIR` is never guessed; `..` past the root and absolute paths are dropped"
        );
        let Some(mut manifest) = snap.containers.values().next().cloned() else {
            panic!("the fixture has containers");
        };
        manifest.container_id = "ctr_manifest".into();
        manifest.path_meta = "crates/a/Cargo.toml".into();
        manifest.language = "config".into();
        manifest.members.clear();
        manifest.external_imports.clear();
        snap.containers
            .insert(manifest.container_id.clone(), manifest);
        let mut want = want_without_manifest;
        want.insert("crates/a/assets/info.txt".into());
        assert_eq!(referenced_paths(&snap, None), want);
    }

    #[test]
    fn only_plain_relative_paths_are_safe() {
        assert!(is_safe_relative("crates/a/assets/x.txt"));
        for bad in ["/etc/passwd", "a/../b", "./a", "a//b", "C:/x", ""] {
            assert!(!is_safe_relative(bad), "{bad}");
        }
    }
}
