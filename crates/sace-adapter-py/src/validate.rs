//! Scoped Python validation over the projected snapshot.

use sace_adapter_config::ConfigAdapter;
use sace_engine::LanguageAdapter;
use sace_host::{ProjectBins, plain_path, resolve_program, spawn_bounded, timeout_from_env};
use sace_model::{Diagnostic, Snapshot, SymbolId, SymbolMapEntry};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;
use tempfile::TempDir;

pub(crate) const AUXILIARY_FILES: [&str; 5] = [
    "pyproject.toml",
    "ty.toml",
    "pyrightconfig.json",
    "mypy.ini",
    "setup.cfg",
];

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Checker {
    Ty,
    Pyrefly,
    Pyright,
    Mypy,
}

impl Checker {
    fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Ty => &[
                "check",
                "--output-format=concise",
                "--color=never",
                "--no-progress",
                "--exit-zero-on-warning",
            ],
            Self::Pyrefly => &[
                "check",
                "--output-format=json",
                "--preset=default",
                "--skip-interpreter-query",
            ],
            Self::Pyright => &["--outputjson"],
            Self::Mypy => &["--output=json", "--no-incremental"],
        }
    }

    fn parse(self, text: &str) -> Result<Vec<Finding>, String> {
        match self {
            Self::Ty => Ok(parse_ty(text)),
            Self::Pyrefly => parse_pyrefly(text),
            Self::Pyright => parse_pyright(text),
            Self::Mypy => parse_mypy(text),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Finding {
    path: String,
    line: u32,
    column: usize,
    utf16: bool,
    message: String,
}

struct FileProjection {
    source: String,
    map: Vec<SymbolMapEntry>,
}

pub(crate) fn validate_scoped(
    adapter: &impl LanguageAdapter,
    snapshot: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
) -> Result<(), Vec<Diagnostic>> {
    let scoped: BTreeSet<&str> = to_check
        .iter()
        .filter_map(|id| snapshot.symbols.get(id))
        .filter(|sv| sv.alive && sv.language == adapter.language())
        .map(|sv| sv.symbol_id.as_str())
        .collect();
    let Some(anchor) = scoped.first().copied() else {
        return Ok(());
    };
    let on_error = |message| vec![diagnostic(anchor, 1, message)];
    let targets: BTreeSet<&str> = scoped
        .iter()
        .filter_map(|id| snapshot.symbols.get(*id))
        .map(|sv| sv.container_id.as_str())
        .collect();
    let mut files = BTreeMap::new();
    let mut diagnostics = Vec::new();
    for id in &targets {
        let projected = project(adapter, snapshot, id).map_err(on_error)?;
        for (path, file) in projected {
            let parsed = ruff_python_parser::parse_unchecked(
                &file.source,
                ruff_python_parser::ParseOptions::from(ruff_python_parser::Mode::Module),
            );
            for error in parsed.errors() {
                let offset = usize::from(error.location.start());
                if let Some(diag) = file.syntax_error(offset, error.error.to_string(), &scoped) {
                    diagnostics.push(diag);
                } else if file
                    .map_entry(offset)
                    .is_none_or(|entry| entry.symbol_id.is_none())
                    && let Some(id) = scoped.iter().find(|sid| {
                        snapshot
                            .symbols
                            .get(**sid)
                            .is_some_and(|sv| sv.container_id == *id)
                    })
                {
                    let line = lines_before(&file.source, offset);
                    diagnostics.push(diagnostic(id, 1, format!("{path}:{line}: {}", error.error)));
                }
            }
            files.insert(path, file);
        }
    }
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    let root = std::env::var_os("SACE_REPO_ROOT")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let checks = checkers(root.as_deref().map(ProjectBins::only)).map_err(on_error)?;
    if checks.is_empty() {
        return Ok(());
    }

    let inputs = files.keys().cloned().collect::<Vec<_>>();
    if inputs.is_empty() {
        return Ok(());
    }
    for container in snapshot.containers.values() {
        if container.language == adapter.language()
            && !targets.contains(container.container_id.as_str())
            && container
                .members
                .iter()
                .any(|id| snapshot.symbols.get(id).is_some_and(|sv| sv.alive))
        {
            files.extend(project(adapter, snapshot, &container.container_id).map_err(on_error)?);
        }
    }
    let scratch = tempfile::Builder::new()
        .prefix("sace-py-check-")
        .tempdir()
        .map_err(|error| {
            on_error(format!(
                "could not create Python checker workspace: {error}"
            ))
        })?;
    for (path, file) in &files {
        write_input(&scratch, path, &file.source).map_err(on_error)?;
    }
    let configs = projected_configs(snapshot).map_err(on_error)?;
    for (path, contents) in &configs {
        write_input(&scratch, path, contents).map_err(on_error)?;
    }
    let canonical_root = scratch.path().canonicalize().ok();
    let timeout = timeout_from_env("SACE_PY_EXTERNAL_TIMEOUT_MS", CHECK_TIMEOUT);
    let mut last_failure = None;
    for (checker, program) in checks {
        let result = check_config_safety(checker, &configs)
            .and_then(|()| check_project(&scratch, checker, &program, &inputs, timeout));
        match result {
            Ok((status, findings))
                if status.success() || (status.code() == Some(1) && !findings.is_empty()) =>
            {
                for finding in findings {
                    let path = Path::new(&finding.path);
                    let path = path
                        .strip_prefix(scratch.path())
                        .ok()
                        .or_else(|| {
                            canonical_root
                                .as_ref()
                                .and_then(|root| path.strip_prefix(root).ok())
                        })
                        .unwrap_or(path);
                    let path = path.strip_prefix(".").unwrap_or(path);
                    if path.is_absolute() {
                        continue;
                    }
                    let file = path.to_str().and_then(|path| files.get(path)).or_else(|| {
                        files
                            .iter()
                            .find_map(|(name, file)| (Path::new(name) == path).then_some(file))
                    });
                    if let Some(file) = file {
                        if let Some(diag) = file.checker_error(finding, &scoped) {
                            diagnostics.push(diag);
                        }
                    } else {
                        diagnostics.push(diagnostic(
                            anchor,
                            1,
                            format!("{}:{}: {}", finding.path, finding.line, finding.message),
                        ));
                    }
                }
                return if diagnostics.is_empty() {
                    Ok(())
                } else {
                    Err(diagnostics)
                };
            }
            Ok((status, _)) => {
                last_failure = Some(format!(
                    "Python checker {} exited with {status} without usable diagnostics",
                    Path::new(&program).display(),
                ));
            }
            Err(message) => last_failure = Some(message),
        }
    }
    Err(on_error(
        last_failure.unwrap_or_else(|| "no Python checker completed".into()),
    ))
}

fn project(
    adapter: &impl LanguageAdapter,
    snapshot: &Snapshot,
    id: &str,
) -> Result<BTreeMap<String, FileProjection>, String> {
    let mut projection = adapter.project_container(snapshot, &id.to_owned())?;
    Ok(projection
        .files
        .into_iter()
        .map(|(path, source)| {
            let map = projection.maps.remove(&path).unwrap_or_default();
            (path, FileProjection { source, map })
        })
        .collect())
}

impl FileProjection {
    fn map_entry(&self, offset: usize) -> Option<&SymbolMapEntry> {
        self.map.iter().rev().find(|entry| {
            entry.start_byte <= offset
                && (offset < entry.end_byte
                    || (offset == self.source.len() && offset == entry.end_byte))
        })
    }

    fn syntax_error(
        &self,
        offset: usize,
        message: String,
        scoped: &BTreeSet<&str>,
    ) -> Option<Diagnostic> {
        let entry = self.map_entry(offset)?;
        let id = entry.symbol_id.as_deref()?;
        if !scoped.contains(id) {
            return None;
        }
        let prefix = self
            .source
            .get(entry.start_byte..offset)
            .unwrap_or_default();
        Some(diagnostic(
            id,
            entry
                .line_offset
                .saturating_add(lines_before(prefix, prefix.len()) - 1),
            message,
        ))
    }

    fn checker_error(&self, finding: Finding, scoped: &BTreeSet<&str>) -> Option<Diagnostic> {
        let line = usize::try_from(finding.line).ok()?.checked_sub(1)?;
        let offset = if line == 0 {
            0
        } else {
            self.source.match_indices('\n').nth(line - 1)?.0 + 1
        };
        let line = self.source[offset..].split('\n').next()?;
        let mut units = 0;
        let column = line
            .char_indices()
            .find_map(|(byte, ch)| {
                if units >= finding.column {
                    return Some(byte);
                }
                units += if finding.utf16 { ch.len_utf16() } else { 1 };
                None
            })
            .unwrap_or(line.len());
        self.syntax_error(offset + column, finding.message, scoped)
    }
}

fn diagnostic(id: &str, line: u32, message: String) -> Diagnostic {
    Diagnostic {
        symbol_id: id.into(),
        line,
        message,
        suggestion: None,
    }
}

fn lines_before(source: &str, offset: usize) -> u32 {
    let count = source
        .as_bytes()
        .iter()
        .take(offset)
        .filter(|&&byte| byte == b'\n')
        .count();
    u32::try_from(count).unwrap_or(u32::MAX).saturating_add(1)
}

fn projected_configs(snapshot: &Snapshot) -> Result<BTreeMap<String, String>, String> {
    let config = ConfigAdapter;
    let mut files = BTreeMap::new();
    for container in snapshot.containers.values() {
        let path = Path::new(&container.path_meta);
        if path
            .file_name()
            .and_then(OsStr::to_str)
            .is_none_or(|name| !AUXILIARY_FILES.contains(&name))
            || container
                .members
                .iter()
                .all(|id| snapshot.symbols.get(id).is_none_or(|sv| !sv.alive))
        {
            continue;
        }
        let projection = config.project_container(snapshot, &container.container_id)?;
        files.extend(projection.files);
    }
    Ok(files)
}

fn write_input(scratch: &TempDir, path: &str, source: &str) -> Result<(), String> {
    let relative = Path::new(path);
    if path.is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid Python checker input path {path:?}"));
    }
    let target = scratch.path().join(relative);
    let result = target
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&target, source));
    result.map_err(|error| format!("could not materialize Python checker input {path:?}: {error}"))
}

fn checkers(project: Option<ProjectBins<'_>>) -> Result<Vec<(Checker, OsString)>, String> {
    let mut candidates = vec![
        (Checker::Ty, OsString::from("ty")),
        (Checker::Pyrefly, OsString::from("pyrefly")),
    ];
    if let Some(configured) = std::env::var_os("SACE_PY_CHECKER").filter(|value| !value.is_empty())
    {
        let basename = Path::new(&configured).file_stem().and_then(OsStr::to_str);
        let parser = match basename {
            Some("ty") => Checker::Ty,
            Some("pyrefly") => Checker::Pyrefly,
            Some("mypy") => Checker::Mypy,
            _ => Checker::Pyright,
        };
        if let Some(program) = find_executable(&configured, project) {
            candidates.retain(|(checker, _)| *checker != parser);
            candidates.push((parser, program.into_os_string()));
        } else if !candidates
            .iter()
            .any(|(_, name)| find_executable(name, project).is_some())
        {
            return Err(format!(
                "SACE_PY_CHECKER executable {} was not found",
                Path::new(&configured).display(),
            ));
        }
    } else {
        candidates.extend([
            (Checker::Pyright, OsString::from("pyright")),
            (Checker::Mypy, OsString::from("mypy")),
        ]);
    }
    Ok(candidates
        .into_iter()
        .filter_map(|(checker, name)| {
            find_executable(&name, project).map(|program| (checker, program.into_os_string()))
        })
        .collect())
}

fn find_executable(name: &OsStr, project: Option<ProjectBins<'_>>) -> Option<PathBuf> {
    let path = if let Some(name) = name.to_str() {
        resolve_program(name, project)
    } else {
        let path = Path::new(name);
        if path.components().count() > 1 || path.is_absolute() {
            path.is_file().then(|| path.to_path_buf())
        } else {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join(path))
                .find(|candidate| candidate.is_file())
        }
    }?;
    std::path::absolute(path).ok()
}

fn check_project(
    scratch: &TempDir,
    checker: Checker,
    program: &OsStr,
    targets: &[String],
    timeout: Duration,
) -> Result<(ExitStatus, Vec<Finding>), String> {
    let program_name = Path::new(program).display();
    let run = || -> io::Result<_> {
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let workdir = plain_path(scratch.path());
        let mut command = Command::new(program);
        command
            .current_dir(&workdir)
            .args(checker.flags())
            .args(targets.iter().map(|path| workdir.join(path)))
            .env("TY_UV", "off")
            .env("PYTHONSAFEPATH", "1")
            .env_remove("PYTHONPATH")
            .env_remove("PYTHONHOME")
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        let exit = spawn_bounded(&mut command, timeout)?;
        if exit.timed_out {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "checker timed out"));
        }
        Ok((
            exit.status,
            read_output(&mut stdout)?,
            read_output(&mut stderr)?,
        ))
    };
    let (status, stdout, stderr) =
        run().map_err(|error| format!("Python checker {program_name}: {error}"))?;
    let findings = checker.parse(&stdout).map_err(|error| {
        format!(
            "Python checker {program_name} output: {error}; {}",
            stderr.lines().next().unwrap_or_default()
        )
    })?;
    if !status.success() && findings.is_empty() && !stderr.trim().is_empty() {
        return Err(format!(
            "Python checker {program_name} exited with {status}: {}",
            stderr.lines().next().unwrap_or_default()
        ));
    }
    Ok((status, findings))
}

fn read_output(file: &mut File) -> io::Result<String> {
    if file.metadata()?.len() > MAX_OUTPUT_BYTES {
        return Err(io::Error::other("checker output exceeds the size limit"));
    }
    file.rewind()?;
    let mut output = String::new();
    file.take(MAX_OUTPUT_BYTES).read_to_string(&mut output)?;
    Ok(output)
}

fn parse_ty(text: &str) -> Vec<Finding> {
    text.lines()
        .filter_map(|line| {
            let (location, details) = line.split_once(": error")?;
            let (path_line, column) = location.rsplit_once(':')?;
            let (path, line) = path_line.rsplit_once(':')?;
            Some(Finding {
                path: path.into(),
                line: line.parse().ok()?,
                column: column.parse::<usize>().ok()?.saturating_sub(1),
                utf16: false,
                message: format!("error{details}"),
            })
        })
        .collect()
}

fn parse_pyrefly(text: &str) -> Result<Vec<Finding>, String> {
    let root: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let errors = root
        .get("errors")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing Pyrefly errors array".to_owned())?;
    errors
        .iter()
        .filter(|item| {
            item.get("severity")
                .and_then(Value::as_str)
                .is_none_or(|value| value.eq_ignore_ascii_case("error"))
        })
        .map(|item| finding(item, "path", "description", 1))
        .collect()
}

fn parse_pyright(text: &str) -> Result<Vec<Finding>, String> {
    let root: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let errors = root
        .get("generalDiagnostics")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing Pyright generalDiagnostics array".to_owned())?;
    errors
        .iter()
        .filter(|item| item["severity"] == "error")
        .map(|item| {
            let path = json_string(item, "file")?;
            let message = json_string(item, "message")?;
            let start = &item["range"]["start"];
            let line = json_line(start)?.saturating_add(1);
            let column = json_column(start, "character");
            Ok(Finding {
                path,
                line,
                column,
                utf16: true,
                message,
            })
        })
        .collect()
}

fn parse_mypy(text: &str) -> Result<Vec<Finding>, String> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).map_err(|error| error.to_string()))
        .filter(|item| {
            item.as_ref()
                .map_or_else(|_| true, |item| item["severity"] == "error")
        })
        .map(|item| finding(&item?, "file", "message", 0))
        .collect()
}

fn finding(
    item: &Value,
    path: &str,
    message: &str,
    first_column: usize,
) -> Result<Finding, String> {
    Ok(Finding {
        path: json_string(item, path)?,
        line: json_line(item)?,
        column: json_column(item, "column").saturating_sub(first_column),
        utf16: false,
        message: json_string(item, message)?,
    })
}

fn json_string(item: &Value, key: &str) -> Result<String, String> {
    item[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("missing diagnostic {key}"))
}

fn json_line(item: &Value) -> Result<u32, String> {
    item["line"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| "missing or invalid diagnostic line".into())
}

fn json_column(item: &Value, key: &str) -> usize {
    item[key]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_default()
}

fn check_config_safety(checker: Checker, configs: &BTreeMap<String, String>) -> Result<(), String> {
    for (path, contents) in configs {
        let name = Path::new(path).file_name().and_then(OsStr::to_str);
        let has_execution_options = match (checker, name) {
            (Checker::Mypy, Some("mypy.ini" | "setup.cfg")) => contents.lines().any(|line| {
                line.trim_start()
                    .split([':', '='])
                    .next()
                    .is_some_and(|key| {
                        let key = key.trim().replace('-', "_");
                        key.eq_ignore_ascii_case("plugins")
                            || key.eq_ignore_ascii_case("python_executable")
                    })
            }),
            (Checker::Mypy | Checker::Pyrefly, Some("pyproject.toml")) => {
                let project = contents
                    .parse::<toml::Table>()
                    .map_err(|error| format!("invalid Python checker config {path:?}: {error}"))?;
                let tool = if checker == Checker::Mypy {
                    "mypy"
                } else {
                    "pyrefly"
                };
                let options = project
                    .get("tool")
                    .and_then(|tools| tools.get(tool))
                    .and_then(toml::Value::as_table);
                options.is_some_and(|options| match checker {
                    Checker::Mypy => ["plugins", "python_executable"]
                        .iter()
                        .any(|key| options.contains_key(*key)),
                    Checker::Pyrefly => ["script-command", "build-system", "extends"]
                        .iter()
                        .any(|key| options.contains_key(*key)),
                    Checker::Ty | Checker::Pyright => false,
                })
            }
            _ => false,
        };
        if has_execution_options {
            return Err(format!(
                "{path:?} requests executable Python checker configuration"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {

    #[test]
    fn resolves_a_project_pyright_shim() {
        use super::{ProjectBins, find_executable};
        use std::ffi::OsStr;

        let repo = tempfile::tempdir().expect("scratch project");
        let bin = if cfg!(windows) { "Scripts" } else { "bin" };
        let venv = repo.path().join(".venv").join(bin);
        std::fs::create_dir_all(&venv).expect("venv bin directory");
        let name = if cfg!(windows) {
            "pyright.cmd"
        } else {
            "pyright"
        };
        let shim = venv.join(name);
        std::fs::write(&shim, "").expect("write checker shim");
        assert_eq!(
            find_executable(OsStr::new("pyright"), Some(ProjectBins::only(repo.path()))),
            Some(shim)
        );
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_checker_cannot_leave_a_grandchild_running() {
        use super::{Checker, check_project};
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let scratch = tempfile::tempdir().expect("scratch project");
        let script = scratch.path().join("checker");
        std::fs::write(
            &script,
            "#!/bin/sh\n(sleep 1; touch leaked) &\necho ready > started\nwait\n",
        )
        .expect("write checker");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("make checker executable");
        let failure = check_project(
            &scratch,
            Checker::Pyright,
            script.as_os_str(),
            &[],
            Duration::from_millis(400),
        )
        .expect_err("checker should time out");
        assert!(failure.contains("checker timed out"), "{failure}");
        assert!(scratch.path().join("started").is_file());
        std::thread::sleep(Duration::from_secs(1));
        assert!(!scratch.path().join("leaked").exists());
    }

    use super::{
        Checker, FileProjection, Finding, check_config_safety, parse_mypy, parse_pyrefly,
        parse_pyright, parse_ty, write_input,
    };
    use sace_model::SymbolMapEntry;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn ty_parses_concise_diagnostics() {
        let findings = parse_ty(
            "pkg/bad.py:2:12: error[invalid-return] bad: return type\n\
             pkg/bad.py:4:1: warning[rule] informational\nFound 2 diagnostics\n",
        );
        assert_eq!(
            findings,
            [Finding {
                path: "pkg/bad.py".into(),
                line: 2,
                column: 11,
                utf16: false,
                message: "error[invalid-return] bad: return type".into(),
            }]
        );
        assert_eq!(
            parse_ty(r"C:\work\bad.py:42:4: error[rule] message")[0].line,
            42
        );
    }

    #[test]
    fn pyrefly_parses_json_diagnostics() {
        let findings = parse_pyrefly(r#"{"errors":[
            {"path":"pkg/bad.py","line":2,"column":12,"description":"bad return","name":"bad-return"},
            {"path":"pkg/bad.py","line":7,"description":"warning","severity":"warn"}
        ]}"#).unwrap();
        assert_eq!(
            findings,
            [Finding {
                path: "pkg/bad.py".into(),
                line: 2,
                column: 11,
                utf16: false,
                message: "bad return".into(),
            }]
        );
        assert!(parse_pyrefly("{}").is_err());
    }

    #[test]
    fn pyright_parses_zero_based_json_diagnostics() {
        let findings = parse_pyright(r#"{"generalDiagnostics":[
            {"file":"/tmp/bad.py","severity":"error","message":"invalid type","range":{"start":{"line":0,"character":4}}},
            {"file":"/tmp/bad.py","severity":"warning","message":"ignored"}
        ]}"#).unwrap();
        assert_eq!(
            findings,
            [Finding {
                path: "/tmp/bad.py".into(),
                line: 1,
                column: 4,
                utf16: true,
                message: "invalid type".into(),
            }]
        );
        assert!(parse_pyright(r#"{"generalDiagnostics":[{"severity":"error"}]}"#).is_err());
    }

    #[test]
    fn mypy_parses_json_lines() {
        let findings = parse_mypy(concat!(
            r#"{"file":"pkg/bad.py","line":2,"column":11,"message":"bad return","severity":"error"}"#,
            "\n",
            r#"{"file":"pkg/bad.py","line":4,"message":"a note","severity":"note"}"#,
            "\n",
        )).unwrap();
        assert_eq!(
            findings,
            [Finding {
                path: "pkg/bad.py".into(),
                line: 2,
                column: 11,
                utf16: false,
                message: "bad return".into(),
            }]
        );
        assert!(parse_mypy("unexpected text").is_err());
    }

    #[test]
    fn checker_diagnostics_use_symbol_relative_lines_and_respect_scope() {
        let before = "import math\r\n\r\ndef first():\r\n    pass\r\n";
        let body = "def second():\r\n    return missing\r\n";
        let source = format!("{before}{body}");
        let header = before.find("def first").unwrap();
        let file = FileProjection {
            map: vec![
                SymbolMapEntry {
                    start_byte: 0,
                    end_byte: header,
                    symbol_id: None,
                    line_offset: 0,
                },
                SymbolMapEntry {
                    start_byte: header,
                    end_byte: before.len(),
                    symbol_id: Some("first".into()),
                    line_offset: 1,
                },
                SymbolMapEntry {
                    start_byte: before.len(),
                    end_byte: source.len(),
                    symbol_id: Some("second".into()),
                    line_offset: 1,
                },
            ],
            source,
        };
        let scoped = BTreeSet::from(["second"]);
        let finding = |line| Finding {
            path: "sample.py".into(),
            line,
            column: 0,
            utf16: false,
            message: "unknown name".into(),
        };
        assert!(file.checker_error(finding(3), &scoped).is_none());
        let diagnostic = file.checker_error(finding(6), &scoped).unwrap();
        assert_eq!(
            (diagnostic.symbol_id.as_str(), diagnostic.line),
            ("second", 2)
        );
    }

    #[test]
    fn checker_mirror_rejects_unsafe_paths_and_executable_config() {
        let temp = tempfile::tempdir().unwrap();
        for path in [
            "",
            "../outside.py",
            "/absolute.py",
            "nested/../../escape.py",
        ] {
            assert!(write_input(&temp, path, "pass\n").is_err(), "{path:?}");
        }
        let configs = BTreeMap::from([(
            "pyproject.toml".into(),
            r#"[tool.mypy]
"plug\u0069ns" = ["local.py"]"#
                .into(),
        )]);
        assert!(check_config_safety(Checker::Mypy, &configs).is_err());
    }
}
