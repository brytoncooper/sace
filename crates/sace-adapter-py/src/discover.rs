use crate::extract;
use sace_model::Snapshot;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};

const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    "venv",
    "node_modules",
    "site-packages",
    "dist",
    "target",
    "cdk.out",
    "coverage",
];

pub(crate) fn is_python(path: &str) -> bool {
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part.starts_with('.') || part.contains(['\\', '\0', ':']) {
            return false;
        }
        if parts.peek().is_none() {
            return Path::new(part)
                .extension()
                .is_some_and(|extension| extension == "py");
        }
        if SKIP_DIRS.contains(&part) {
            return false;
        }
    }
    false
}

pub(crate) fn discover(root: &Path) -> Result<Vec<String>, String> {
    let excluded = std::env::var("SACE_EXCLUDE").unwrap_or_default();
    let excluded: BTreeSet<_> = excluded.split(',').map(str::trim).collect();
    if !std::env::var("SACE_RESPECT_GITIGNORE").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    }) && let Ok(result) = Command::new("git")
        .args(["-C"])
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stderr(Stdio::null())
        .output()
        && result.status.success()
        && !result.stdout.is_empty()
    {
        let paths: BTreeSet<_> = result
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| is_python(path) && !path.split('/').any(|part| excluded.contains(part)))
            .map(ToOwned::to_owned)
            .collect();
        return Ok(paths.into_iter().collect());
    }
    let mut pending = vec![root.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).map_err(|error| format!("read {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("read {}: {error}", dir.display()))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("read {}: {error}", entry.path().display()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || excluded.contains(name) {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() && !SKIP_DIRS.contains(&name) {
                pending.push(path);
            } else if kind.is_file()
                && let Ok(relative) = path.strip_prefix(root)
                && let Some(relative) = relative.to_str()
            {
                let relative = relative.replace(std::path::MAIN_SEPARATOR, "/");
                if is_python(&relative) {
                    paths.push(relative);
                }
            }
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

pub(crate) fn read(root: &Path, paths: &[String]) -> Result<Vec<(String, String)>, String> {
    let paths: BTreeSet<_> = paths
        .iter()
        .map(|path| normalize(path))
        .filter(|path| is_python(path))
        .collect();
    let mut files = Vec::new();
    for path in paths {
        let relative = Path::new(&path);
        if relative
            .ancestors()
            .skip(1)
            .filter(|parent| !parent.as_os_str().is_empty())
            .any(|parent| {
                !std::fs::symlink_metadata(root.join(parent)).is_ok_and(|meta| meta.is_dir())
            })
        {
            continue;
        }
        let absolute = root.join(relative);
        if !std::fs::symlink_metadata(&absolute).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let raw = std::fs::read(absolute).map_err(|error| format!("read {path}: {error}"))?;
        if let Ok(source) = String::from_utf8(raw) {
            files.push((path, source));
        }
    }
    Ok(files)
}

pub(crate) fn normalize(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

pub(crate) fn read_snapshot(root: &Path, paths: &[String]) -> Result<Snapshot, String> {
    let files = read(root, paths)?;
    Ok(extract::import_texts(
        files
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str())),
    ))
}
