use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const BUILT_INS: [&str; 7] = [
    "markdown=builtin",
    "html=builtin",
    "css=builtin",
    "config=builtin",
    "sql=builtin",
    "hcl=builtin",
    "text=builtin:**",
];

#[derive(Debug, serde::Serialize)]
pub(super) struct Detection {
    adapters: Vec<String>,
    missing_adapters: Vec<String>,
    project_roots: BTreeSet<PathBuf>,
}

impl Detection {
    pub(super) fn adapters(self) -> Vec<String> {
        self.adapters
    }

    pub(super) fn show_missing(&self) {
        for language in &self.missing_adapters {
            eprintln!("sace: {language} adapter unavailable, using text fallback");
        }
    }
}

pub(super) fn detect(root: &Path, home: &Path) -> super::Result<Detection> {
    let output = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("git ls-files failed while detecting adapters".into());
    }
    let mut languages = BTreeSet::new();
    let mut project_roots = BTreeSet::new();
    let mut enable_typescript = false;
    let mut enable_sfc = false;
    let mut enable_python = false;
    let paths = String::from_utf8_lossy(&output.stdout);
    for path in paths.split_terminator('\0').map(Path::new) {
        match path.extension().and_then(|value| value.to_str()) {
            Some("rs") => {
                languages.insert(("rust", "sace-adapter-rs", "", ""));
            }
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs") => {
                enable_typescript = true;
            }
            Some("vue" | "svelte" | "astro") => {
                enable_sfc = true;
            }
            Some("py" | "pyi") => enable_python = true,
            Some("qnt") => {
                languages.insert((
                    "quint",
                    "sace-adapter-quint",
                    "node",
                    "sace-adapter-quint.js",
                ));
            }
            Some("lean") => {
                languages.insert(("lean", "sace-adapter-lean", "", ""));
            }
            _ => {}
        }
        if matches!(
            path.file_name().and_then(|value| value.to_str()),
            Some(
                "Cargo.toml"
                    | "package.json"
                    | "tsconfig.json"
                    | "pyproject.toml"
                    | "lakefile.lean"
            )
        ) && let Some(parent) = path.parent()
        {
            project_roots.insert(if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.into()
            });
        }
    }
    let bin = home.join("bin");
    let mut adapters = BUILT_INS
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if enable_typescript {
        adapters.push("typescript=builtin".into());
    }
    if enable_sfc {
        adapters.push("sfc=builtin".into());
    }
    if enable_python {
        adapters.push("python=builtin".into());
    }
    let mut missing_adapters = Vec::new();
    for (language, executable, runtime, script) in languages {
        let command = if let Some(executable) = program(&bin, executable) {
            Some(json!([executable]))
        } else if !script.is_empty() && bin.join(script).is_file() {
            program(&bin, runtime).map(|runtime| json!([runtime, bin.join(script)]))
        } else {
            None
        };
        if let Some(command) = command {
            adapters.push(format!("{language}={command}"));
        } else {
            missing_adapters.push(language.into());
        }
    }
    Ok(Detection {
        adapters,
        missing_adapters,
        project_roots,
    })
}

/// `name` in `bin`, else on `PATH`, as the absolute path it was FOUND at: never canonicalized,
/// so the stored adapter command keeps working across a `brew upgrade` (Homebrew's
/// `/opt/homebrew/bin/node` is a symlink into a versioned `Cellar` dir that cleanup deletes),
/// keeps a Volta shim's name (the shim picks the tool by the name it was invoked by), and is
/// never a verbatim `\\?\` path on Windows.
fn program(bin: &Path, name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    program_in(bin, name, &path)
}

/// [`program`] over an explicit `PATH` value.
fn program_in(bin: &Path, name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::iter::once(bin.to_path_buf())
        .chain(std::env::split_paths(path))
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
        .and_then(|path| std::path::absolute(path).ok())
}

#[cfg(test)]
mod tests {
    use super::detect;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn git_init_with_files(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("sace-detect-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(init.status.success());
        for &(rel, body) in files {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, body).unwrap();
        }
        let add = Command::new("git")
            .args(["add", "--all"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(add.status.success());
        root
    }

    fn detect_with_empty_home(root: &Path) -> super::Detection {
        let home = root.join(".empty-sace-home");
        fs::create_dir_all(home.join("bin")).unwrap();
        detect(root, &home).unwrap()
    }

    #[test]
    fn enables_builtin_ts_sfc_and_python_only_when_matching_files_exist() {
        let ts_repo = git_init_with_files(
            "ts-only",
            &[
                ("src/app.ts", "export const x = 1;\n"),
                ("src/mod.mjs", "export default 1;\n"),
            ],
        );
        let ts = detect_with_empty_home(&ts_repo);
        assert!(ts.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!ts.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(!ts.adapters.iter().any(|a| a == "python=builtin"));
        assert!(ts.missing_adapters.is_empty(), "{:?}", ts.missing_adapters);
        fs::remove_dir_all(&ts_repo).unwrap();

        let sfc_repo = git_init_with_files(
            "sfc-only",
            &[("src/App.vue", "<template><div/></template>\n")],
        );
        let sfc = detect_with_empty_home(&sfc_repo);
        assert!(sfc.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(!sfc.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!sfc.adapters.iter().any(|a| a == "python=builtin"));
        assert!(
            sfc.missing_adapters.is_empty(),
            "{:?}",
            sfc.missing_adapters
        );
        fs::remove_dir_all(&sfc_repo).unwrap();

        let py_repo = git_init_with_files("py-only", &[("app/main.py", "x = 1\n")]);
        let py = detect_with_empty_home(&py_repo);
        assert!(py.adapters.iter().any(|a| a == "python=builtin"));
        assert!(!py.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!py.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(py.missing_adapters.is_empty(), "{:?}", py.missing_adapters);
        fs::remove_dir_all(&py_repo).unwrap();

        let docs_repo = git_init_with_files("docs-only", &[("README.md", "# Hi\n")]);
        let docs = detect_with_empty_home(&docs_repo);
        assert!(!docs.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!docs.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(!docs.adapters.iter().any(|a| a == "python=builtin"));
        assert!(docs.missing_adapters.is_empty());
        fs::remove_dir_all(&docs_repo).unwrap();
    }

    /// #221: a PATH hit is stored as found (the Homebrew / Volta symlink), not its target.
    #[cfg(unix)]
    #[test]
    fn detected_programs_keep_the_path_entry_they_were_found_at() {
        use super::program_in;

        let root = std::env::temp_dir().join(format!("sace-detect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cellar = root.join("Cellar/node/23.1.0/bin");
        let bin = root.join("bin");
        fs::create_dir_all(&cellar).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(cellar.join("node"), "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(cellar.join("node"), bin.join("node")).unwrap();
        let path = std::env::join_paths([bin.as_path()]).unwrap();
        let found = program_in(&root.join("sace-bin"), "node", &path).unwrap();
        assert_eq!(found, bin.join("node"));
        assert!(
            fs::symlink_metadata(&found)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(program_in(&root.join("sace-bin"), "absent", &path), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
