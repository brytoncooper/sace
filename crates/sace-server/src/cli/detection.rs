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
    let mut enable_python = false;
    let paths = String::from_utf8_lossy(&output.stdout);
    for path in paths.split_terminator('\0').map(Path::new) {
        match path.extension().and_then(|value| value.to_str()) {
            Some("rs") => {
                languages.insert(("rust", "sace-adapter-rs", "", ""));
            }
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx") => {
                languages.insert((
                    "typescript",
                    "sace-adapter-ts",
                    "node",
                    "sace-adapter-ts.js",
                ));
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

fn program(bin: &Path, name: &str) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(bin.to_path_buf())
        .chain(std::env::split_paths(&path))
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
        .and_then(|path| path.canonicalize().ok())
}
