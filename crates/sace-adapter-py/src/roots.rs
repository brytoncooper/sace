//! Python source roots declared in `pyproject.toml` files: setuptools `package-dir` and
//! `packages.find.where`, Poetry `packages`, Hatch wheel `packages` and pytest `pythonpath`.

use sace_adapter_config::ConfigAdapter;
use sace_adapter_config::toml::{Value as TomlValue, parse_table};
use sace_engine::LanguageAdapter;
use sace_model::Snapshot;
use std::collections::BTreeSet;
use std::path::Path;

const PYPROJECT: &str = "pyproject.toml";

/// A directory whose Python files import as `prefix` followed by their dotted path below it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SourceRoot {
    /// Repo-relative directory components.
    dir: Vec<String>,
    /// Package components the directory maps to (empty for a plain source root).
    prefix: Vec<String>,
}

/// The module name of a file whose repo-relative dotted module path is `parts` (`__init__`
/// dropped) when it lies below `root`.
pub(crate) fn module_name(root: &SourceRoot, parts: &[String]) -> Option<String> {
    let rest = parts.strip_prefix(root.dir.as_slice())?;
    let name: Vec<&str> = root.prefix.iter().chain(rest).map(String::as_str).collect();
    (!name.is_empty()).then(|| name.join("."))
}

/// Source roots the `pyproject.toml` at repo-relative `path` declares; invalid TOML declares none.
pub(crate) fn parse(path: &str, contents: &str) -> Vec<SourceRoot> {
    let Ok(project) = parse_table(contents) else {
        return Vec::new();
    };
    let base = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let tool = project.get("tool");
    let mut declared: Vec<(&str, &str)> = Vec::new();
    if let Some(dirs) = lookup(tool, &["setuptools", "package-dir"]).and_then(TomlValue::as_table) {
        declared.extend(
            dirs.iter()
                .filter_map(|(package, dir)| Some((dir.as_str()?, package.as_str()))),
        );
    }
    declared.extend(
        strings(lookup(tool, &["setuptools", "packages", "find", "where"])).map(|dir| (dir, "")),
    );
    if let Some(packages) = lookup(tool, &["poetry", "packages"]).and_then(TomlValue::as_array) {
        declared.extend(
            packages
                .iter()
                .filter(|package| package.get("include").is_some())
                .map(|package| {
                    let from = package.get("from").and_then(TomlValue::as_str);
                    (from.unwrap_or("."), "")
                }),
        );
    }
    declared.extend(
        strings(lookup(
            tool,
            &["hatch", "build", "targets", "wheel", "packages"],
        ))
        .map(|package| {
            (
                package.rsplit_once('/').map_or(".", |(parent, _)| parent),
                "",
            )
        }),
    );
    declared.extend(
        strings(lookup(tool, &["pytest", "ini_options", "pythonpath"])).map(|dir| (dir, "")),
    );
    declared
        .into_iter()
        .filter_map(|(dir, prefix)| {
            Some(SourceRoot {
                dir: join(base, dir)?,
                prefix: prefix
                    .split('.')
                    .filter(|part| !part.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
            })
        })
        .collect()
}

/// The TOML value at `keys` below `value`.
fn lookup<'a>(value: Option<&'a TomlValue>, keys: &[&str]) -> Option<&'a TomlValue> {
    keys.iter().try_fold(value?, |value, key| value.get(key))
}

/// The string entries of a TOML array, or the whitespace-separated words of a string (pytest
/// also accepts the ini-style `pythonpath = "src lib"`).
fn strings(value: Option<&TomlValue>) -> impl Iterator<Item = &str> {
    let (list, words) = match value {
        Some(TomlValue::Array(items)) => (items.as_slice(), ""),
        Some(TomlValue::String(text)) => (&[][..], text.as_str()),
        _ => (&[][..], ""),
    };
    list.iter()
        .filter_map(TomlValue::as_str)
        .chain(words.split_whitespace())
}

/// `base/relative` as normalized repo-relative components; `None` for an absolute path or one
/// that escapes the repository.
fn join(base: &str, relative: &str) -> Option<Vec<String>> {
    if relative.starts_with(['/', '\\']) || relative.contains(':') {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for part in base.split('/').chain(relative.split(['/', '\\'])) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part.to_owned()),
        }
    }
    Some(parts)
}

/// Roots declared by the live `pyproject.toml` config containers of `snapshot` (a router
/// snapshot holds them next to the Python containers).
pub(crate) fn from_snapshot(snapshot: &Snapshot) -> BTreeSet<SourceRoot> {
    snapshot
        .containers
        .values()
        .filter(|container| {
            container.language == sace_adapter_config::LANGUAGE
                && container.path_meta.rsplit('/').next() == Some(PYPROJECT)
                && container
                    .members
                    .iter()
                    .any(|id| snapshot.symbols.get(id).is_some_and(|symbol| symbol.alive))
        })
        .filter_map(|container| {
            let projected = ConfigAdapter
                .project_container(snapshot, &container.container_id)
                .ok()?;
            let contents = projected.files.get(&container.path_meta)?;
            Some(parse(&container.path_meta, contents))
        })
        .flatten()
        .collect()
}

/// Roots declared by the regular `pyproject.toml` files in the repository root and in every
/// directory above one of the imported Python `paths` (whose directories are already known to
/// be real, non-symlinked directories).
pub(crate) fn from_disk<'p>(
    root: &Path,
    paths: impl IntoIterator<Item = &'p str>,
) -> BTreeSet<SourceRoot> {
    let mut dirs = BTreeSet::from([""]);
    for path in paths {
        let mut dir = path;
        while let Some((parent, _)) = dir.rsplit_once('/') {
            dirs.insert(parent);
            dir = parent;
        }
    }
    dirs.into_iter()
        .flat_map(|dir| {
            let path = if dir.is_empty() {
                PYPROJECT.to_owned()
            } else {
                format!("{dir}/{PYPROJECT}")
            };
            let file = root.join(&path);
            std::fs::symlink_metadata(&file)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .and_then(|_| std::fs::read_to_string(&file).ok())
                .map_or_else(Vec::new, |contents| parse(&path, &contents))
        })
        .collect()
}
