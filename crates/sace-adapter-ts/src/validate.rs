pub(crate) use self::pipeline::{ValidationWorkspace, auxiliary_files, validate};

mod pipeline {
    //! Ephemeral TypeScript validation over the projected dependency closure.
    use self::compiler::{
        collect_compiler_diagnostics, collect_lint_diagnostics, compiler_config, run_oxlint,
        run_type_checker,
    };
    use self::workspace::{
        ScratchDirectory, group_targets, load_checkout_configs, materialize_overlay,
        safe_relative_path,
    };
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;
    use sace_adapter_config::ConfigAdapter;
    use sace_engine::LanguageAdapter;
    use sace_engine::adapter::{VALIDATION_INPUT_KIND, matches_validation_auxiliary_file};
    use sace_model::{Diagnostic, Snapshot, SymbolId, SymbolMapEntry};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;

    pub(crate) fn auxiliary_files(project: Option<&Path>) -> Vec<String> {
        let mut patterns = [
            "tsconfig.json",
            "tsconfig.*.json",
            "package.json",
            "jsconfig.json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        if let Some(project) = project.filter(|path| safe_relative_path(path)) {
            let project = project.to_string_lossy().to_string();
            if !matches_validation_auxiliary_file(&project, &patterns) {
                patterns.push(project);
            }
        }
        patterns
    }

    #[derive(Debug)]
    pub(crate) struct ValidationWorkspace<'a> {
        pub(crate) repo_root: Option<&'a Path>,
        pub(crate) project: Option<&'a Path>,
    }

    #[derive(Debug, Default)]
    struct ValidationSource {
        text: String,
        map: Vec<SymbolMapEntry>,
        checked: Option<SymbolId>,
    }

    #[derive(Debug, Default)]
    struct ValidationOverlay {
        sources: BTreeMap<String, ValidationSource>,
        configs: BTreeMap<String, String>,
        known_configs: BTreeSet<String>,
    }

    pub(crate) fn validate(
        adapter: &dyn LanguageAdapter,
        workspace: &ValidationWorkspace<'_>,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let auxiliary = auxiliary_files(workspace.project);
        let mut checked = BTreeMap::new();
        let mut checked_config = None;
        for id in to_check {
            let Some(symbol) = snapshot.symbols.get(id).filter(|symbol| symbol.alive) else {
                continue;
            };
            let Some(container) = snapshot.containers.get(&symbol.container_id) else {
                continue;
            };
            if is_source(&container.path_meta) && container.language == adapter.language() {
                checked.entry(container.container_id.as_str()).or_insert(id);
            } else if matches_validation_auxiliary_file(&container.path_meta, &auxiliary) {
                checked_config = Some(id);
            }
        }
        let Some(fallback) = checked.values().next().copied().or(checked_config) else {
            return Ok(());
        };
        let fail = |message| vec![diagnostic(fallback, 1, message)];
        let mut overlay = collect_overlay(adapter, snapshot, &checked, &auxiliary).map_err(fail)?;
        let check_all = checked_config.is_some();
        let targets: Vec<&str> = overlay
            .sources
            .iter()
            .filter(|(_, file)| check_all || file.checked.is_some())
            .map(|(path, _)| path.as_str())
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        let mut diagnostics = Vec::new();
        for path in &targets {
            let file = &overlay.sources[*path];
            syntax_diagnostics(path, file, to_check, fallback, check_all, &mut diagnostics);
        }
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        load_checkout_configs(
            workspace,
            &overlay.sources,
            &mut overlay.configs,
            &overlay.known_configs,
            &auxiliary,
        )
        .map_err(|error| fail(format!("cannot load TypeScript configuration: {error}")))?;
        let scratch = ScratchDirectory::new().map_err(|error| {
            fail(format!(
                "cannot create TypeScript validation workspace: {error}"
            ))
        })?;
        let root = scratch.0.join("sources");
        materialize_overlay(workspace, &root, &overlay).map_err(|error| {
            fail(format!(
                "cannot materialize TypeScript validation workspace: {error}"
            ))
        })?;
        let projects = group_targets(workspace, &overlay.configs, &targets).map_err(fail)?;
        for (project, paths) in projects {
            let config = compiler_config(project.as_deref(), &paths);
            let config_path = scratch.0.join("tsconfig.json");
            fs::write(&config_path, config.to_string()).map_err(|error| {
                fail(format!(
                    "cannot write TypeScript validation config: {error}"
                ))
            })?;
            let project_dir = project
                .as_deref()
                .and_then(|config| Path::new(config).parent())
                .map_or_else(|| root.clone(), |dir| root.join(dir));
            let output =
                run_type_checker(&root, &project_dir, &scratch.0, &config_path).map_err(fail)?;
            collect_compiler_diagnostics(
                &output,
                &root,
                &overlay,
                to_check,
                fallback,
                check_all,
                &mut diagnostics,
            )
            .map_err(fail)?;
        }
        if std::env::var_os("SACE_TS_OXLINT").is_some_and(|value| value == "1") {
            let output = run_oxlint(&root, &scratch.0, &targets).map_err(fail)?;
            collect_lint_diagnostics(
                &output,
                &root,
                &overlay.sources,
                to_check,
                fallback,
                check_all,
                &mut diagnostics,
            )
            .map_err(fail)?;
        }
        diagnostics.sort_by(|a, b| {
            (&a.symbol_id, a.line, &a.message).cmp(&(&b.symbol_id, b.line, &b.message))
        });
        diagnostics.dedup();
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(diagnostics)
        }
    }

    fn collect_overlay(
        adapter: &dyn LanguageAdapter,
        snapshot: &Snapshot,
        checked: &BTreeMap<&str, &SymbolId>,
        auxiliary: &[String],
    ) -> Result<ValidationOverlay, String> {
        let mut overlay = ValidationOverlay::default();
        let live_containers: BTreeSet<&str> = snapshot
            .live_symbols()
            .map(|(_, symbol)| symbol.container_id.as_str())
            .collect();
        for (id, container) in &snapshot.containers {
            let path = &container.path_meta;
            if matches_validation_auxiliary_file(path, auxiliary) {
                overlay.known_configs.insert(path.clone());
                if live_containers.contains(id.as_str()) {
                    let text = if container.kind == VALIDATION_INPUT_KIND
                        || container.language == "text"
                    {
                        snapshot
                            .live_symbols()
                            .find(|(_, symbol)| symbol.container_id == *id)
                            .map(|(_, symbol)| symbol.body.clone())
                            .ok_or_else(|| format!("validation input {path:?} has no body"))?
                    } else {
                        ConfigAdapter::new()
                            .project_container(snapshot, id)?
                            .files
                            .remove(path)
                            .ok_or_else(|| format!("validation input {path:?} was not projected"))?
                    };
                    overlay.configs.insert(path.clone(), text);
                }
            } else if container.language == adapter.language()
                && is_source(path)
                && live_containers.contains(id.as_str())
            {
                let projected = adapter.project_container(snapshot, id)?;
                let fallback = checked.get(id.as_str()).map(|symbol| (*symbol).clone());
                let mut maps = projected.maps;
                if !projected.files.contains_key(path) {
                    return Err(format!("TypeScript source {path:?} was not projected"));
                }
                for (path, text) in projected.files {
                    let map = maps.remove(&path).ok_or_else(|| {
                        format!("TypeScript projection {path:?} has no symbol map")
                    })?;
                    let file = ValidationSource {
                        text,
                        map,
                        checked: fallback.clone(),
                    };
                    if overlay.sources.insert(path.clone(), file).is_some() {
                        return Err(format!("duplicate TypeScript projection {path:?}"));
                    }
                }
            }
        }
        Ok(overlay)
    }

    fn is_source(path: &str) -> bool {
        matches!(
            Path::new(path)
                .extension()
                .and_then(std::ffi::OsStr::to_str),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
        )
    }

    fn syntax_diagnostics(
        path: &str,
        file: &ValidationSource,
        to_check: &BTreeSet<SymbolId>,
        fallback: &SymbolId,
        check_all: bool,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Ok(source_type) = SourceType::from_path(path) else {
            diagnostics.push(diagnostic(
                fallback,
                1,
                format!("unsupported TypeScript source {path:?}"),
            ));
            return;
        };
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &file.text, source_type).parse();
        let initial_count = diagnostics.len();
        let fatal = parsed.fatal_error;
        for error in parsed.diagnostics {
            let byte = error
                .labels
                .first()
                .and_then(|label| usize::try_from(label.offset()).ok())
                .unwrap_or(0);
            if let Some(diagnostic) = map_diagnostic(
                file,
                byte,
                format!("TypeScript syntax: {error}"),
                to_check,
                fallback,
                check_all,
            ) {
                diagnostics.push(diagnostic);
            }
        }
        if fatal && diagnostics.len() == initial_count {
            let symbol = file.checked.as_ref().unwrap_or(fallback);
            diagnostics.push(diagnostic(
                symbol,
                1,
                format!("TypeScript syntax: could not parse {path:?}"),
            ));
        }
    }

    fn diagnostic(symbol: &SymbolId, line: u32, message: String) -> Diagnostic {
        Diagnostic {
            symbol_id: symbol.clone(),
            line,
            message,
            suggestion: None,
        }
    }

    fn map_diagnostic(
        file: &ValidationSource,
        byte: usize,
        message: String,
        to_check: &BTreeSet<SymbolId>,
        fallback: &SymbolId,
        check_all: bool,
    ) -> Option<Diagnostic> {
        // At EOF the parser can report a zero-width span at the end of the final entry.
        let mapped_byte = if byte == file.text.len() {
            byte.saturating_sub(1)
        } else {
            byte
        };
        let Some((entry, symbol)) = file
            .map
            .iter()
            .find(|entry| (entry.start_byte..entry.end_byte).contains(&mapped_byte))
            .and_then(|entry| Some((entry, entry.symbol_id.as_ref()?)))
        else {
            return file
                .checked
                .as_ref()
                .or(check_all.then_some(fallback))
                .map(|id| diagnostic(id, 1, message));
        };
        if !check_all && !to_check.contains(symbol) {
            return None;
        }
        let before = file
            .text
            .as_bytes()
            .get(entry.start_byte..byte)
            .unwrap_or_default();
        let line = u32::try_from(source_line_breaks(before))
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        Some(diagnostic(symbol, line, message))
    }

    fn source_line_breaks(text: &[u8]) -> usize {
        let mut text = text;
        let mut count = 0;
        while let Some((&byte, rest)) = text.split_first() {
            text = match (byte, rest) {
                (b'\r', [b'\n', tail @ ..]) | (0xe2, [0x80, 0xa8 | 0xa9, tail @ ..]) => tail,
                _ => rest,
            };
            count += usize::from(text.len() != rest.len() || matches!(byte, b'\r' | b'\n'));
        }
        count
    }

    fn compiler_byte(text: &str, line: usize, column: usize) -> Option<usize> {
        let mut lines = text.split_inclusive(['\r', '\n', '\u{2028}', '\u{2029}']);
        let mut offset = 0;
        for _ in 0..line.checked_sub(1)? {
            let segment = lines.next()?;
            offset += segment.len();
            if segment.ends_with('\r') && text.as_bytes().get(offset) == Some(&b'\n') {
                offset += lines.next()?.len();
            }
        }
        let column = column.checked_sub(1)?;
        let source_line = lines
            .next()
            .unwrap_or_default()
            .trim_end_matches(['\r', '\n', '\u{2028}', '\u{2029}']);
        let mut utf16 = 0;
        for (index, ch) in source_line.char_indices() {
            if utf16 == column {
                return Some(offset + index);
            }
            utf16 += ch.len_utf16();
        }
        (utf16 == column).then_some(offset + source_line.len())
    }

    mod workspace {
        use super::{ValidationOverlay, ValidationSource, ValidationWorkspace};
        use sace_engine::adapter::matches_validation_auxiliary_file;
        use std::collections::{BTreeMap, BTreeSet};
        use std::fs;
        use std::io;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        fn source_directories(sources: &BTreeMap<String, ValidationSource>) -> BTreeSet<&Path> {
            sources
                .keys()
                .map(Path::new)
                .flat_map(|path| path.ancestors().skip(1))
                .collect()
        }

        pub(super) fn safe_relative_path(path: &Path) -> bool {
            let Some(text) = path.to_str() else {
                return false;
            };
            !text.is_empty()
                && !text.contains(['\\', ':', '\r', '\n', '\0'])
                && text
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".." | "node_modules"))
        }

        pub(super) fn load_checkout_configs(
            workspace: &ValidationWorkspace<'_>,
            sources: &BTreeMap<String, ValidationSource>,
            configs: &mut BTreeMap<String, String>,
            known_configs: &BTreeSet<String>,
            auxiliary: &[String],
        ) -> io::Result<()> {
            let Some(root) = workspace.repo_root.filter(|root| root.is_dir()) else {
                return Ok(());
            };
            let root = root.canonicalize()?;
            for directory in source_directories(sources) {
                if !directory.as_os_str().is_empty() && !safe_relative_path(directory) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unsafe TypeScript source directory",
                    ));
                }
                let entries = match fs::read_dir(root.join(directory)) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                for entry in entries {
                    let entry = entry?;
                    let path = directory.join(entry.file_name());
                    let Some(name) = path.to_str().map(|p| p.replace('\\', "/")) else {
                        continue;
                    };
                    if safe_relative_path(Path::new(&name))
                        && matches_validation_auxiliary_file(&name, auxiliary)
                        && !known_configs.contains(&name)
                        && !configs.contains_key(&name)
                        && entry.file_type()?.is_file()
                    {
                        let canonical = entry.path().canonicalize()?;
                        if canonical.starts_with(&root) {
                            configs.insert(name, fs::read_to_string(canonical)?);
                        }
                    }
                }
            }
            if let Some(project) = workspace.project.filter(|p| safe_relative_path(p)) {
                let name = project.to_string_lossy().replace('\\', "/");
                if !known_configs.contains(&name) && !configs.contains_key(&name) {
                    let candidate = root.join(project);
                    if candidate.is_file() {
                        let canonical = candidate.canonicalize()?;
                        if canonical.starts_with(&root) {
                            configs.insert(name, fs::read_to_string(canonical)?);
                        }
                    }
                }
            }
            Ok(())
        }

        pub(super) fn materialize_overlay(
            workspace: &ValidationWorkspace<'_>,
            root: &Path,
            overlay: &ValidationOverlay,
        ) -> io::Result<()> {
            for (path, text) in overlay
                .sources
                .iter()
                .map(|(path, file)| (path, &file.text))
                .chain(overlay.configs.iter())
            {
                let relative = Path::new(path);
                if !safe_relative_path(relative) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unsafe TypeScript projection path {path:?}"),
                    ));
                }
                let target = root.join(relative);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(target, text)?;
            }
            if let Some(checkout) = workspace.repo_root {
                for directory in source_directories(&overlay.sources) {
                    let dependencies = checkout.join(directory).join("node_modules");
                    if dependencies.is_dir() {
                        let target = root.join(directory).join("node_modules");
                        sace_host::link_any(&sace_host::canonical_plain(&dependencies)?, &target)?;
                    }
                }
            }
            Ok(())
        }

        pub(super) fn group_targets<'a>(
            workspace: &ValidationWorkspace<'_>,
            configs: &BTreeMap<String, String>,
            targets: &[&'a str],
        ) -> Result<BTreeMap<Option<String>, Vec<&'a str>>, String> {
            let explicit_project = workspace
                .project
                .map(|path| {
                    if !safe_relative_path(path) {
                        return Err("invalid repository-relative TypeScript project path".into());
                    }
                    let key = path.to_string_lossy().replace('\\', "/");
                    if !configs.contains_key(&key) {
                        return Err(format!(
                            "TypeScript project {key:?} is missing from validation"
                        ));
                    }
                    Ok(key)
                })
                .transpose()?;
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for path in targets {
                let project = explicit_project.clone().or_else(|| {
                    Path::new(path).ancestors().skip(1).find_map(|directory| {
                        ["tsconfig.json", "jsconfig.json"]
                            .into_iter()
                            .find_map(|name| {
                                let candidate =
                                    directory.join(name).to_string_lossy().replace('\\', "/");
                                configs.contains_key(&candidate).then_some(candidate)
                            })
                    })
                });
                groups.entry(project).or_default().push(*path);
            }
            Ok(groups)
        }

        #[derive(Debug)]
        pub(super) struct ScratchDirectory(pub(super) PathBuf);

        impl ScratchDirectory {
            pub(super) fn new() -> io::Result<Self> {
                static NEXT_ID: AtomicU64 = AtomicU64::new(0);
                let base = sace_host::canonical_plain(&std::env::temp_dir())?;
                for _ in 0..128 {
                    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                    let path = base.join(format!("sace-ts-{}-{id}", std::process::id()));
                    #[cfg_attr(
                        not(unix),
                        expect(unused_mut, reason = "only Unix sets the 0o700 mode")
                    )]
                    let mut builder = fs::DirBuilder::new();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        builder.mode(0o700);
                    }
                    match builder.create(&path) {
                        Ok(()) => return Ok(Self(path)),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "could not allocate a unique TypeScript workspace",
                ))
            }
        }

        impl Drop for ScratchDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    mod compiler {
        use super::{
            ValidationOverlay, ValidationSource, compiler_byte, diagnostic, map_diagnostic,
        };
        use sace_model::{Diagnostic, SymbolId};
        use serde_json::{Value, json};
        use std::collections::{BTreeMap, BTreeSet};
        use std::ffi::OsString;
        use std::fs::File;
        use std::io::{self, Read};
        use std::path::{Component, Path, PathBuf};
        use std::process::{Command, ExitStatus};
        use std::time::Duration;

        pub(super) fn compiler_config(project: Option<&str>, paths: &[&str]) -> Value {
            let mut options = json!({
                "allowJs": true,
                "noCheck": false,
                "skipLibCheck": true,
                "emitDeclarationOnly": false,
                "tsBuildInfoFile": "./tsbuildinfo",
                "incremental": true,
            });
            if project.is_none() {
                options["target"] = json!("ES2022");
                options["module"] = json!("ESNext");
                options["moduleResolution"] = json!("Bundler");
                options["jsx"] = json!("react-jsx");
                options["strict"] = json!(true);
                options["allowImportingTsExtensions"] = json!(true);
            }
            let files: Vec<_> = paths
                .iter()
                .map(|path| format!("./sources/{path}"))
                .collect();
            let mut config =
                json!({"compilerOptions": options, "files": files, "include": [], "exclude": []});
            if let Some(project) = project {
                config["extends"] = json!(format!("./sources/{project}"));
            }
            config
        }

        #[derive(Debug)]
        pub(super) struct ToolOutput {
            pub(super) status: ExitStatus,
            pub(super) stdout: String,
            pub(super) stderr: String,
        }

        pub(super) fn run_type_checker(
            root: &Path,
            project_dir: &Path,
            scratch: &Path,
            config_path: &Path,
        ) -> Result<ToolOutput, String> {
            let args = [
                OsString::from("--noEmit"),
                OsString::from("--pretty"),
                OsString::from("false"),
                OsString::from("--project"),
                config_path.as_os_str().to_owned(),
            ];
            // The project's own compiler (pinned in its `node_modules`) wins over any global one,
            // so a project on TypeScript 5.4 is checked by 5.4.
            let bins = sace_host::ProjectBins {
                start: project_dir,
                root,
            };
            if let Some((tool, executable)) = ["tsgo", "tsc"]
                .into_iter()
                .find_map(|tool| project_tool(tool, bins).map(|executable| (tool, executable)))
            {
                return run_tool(tool, Some(executable), &args, root, scratch)
                    .map_err(|error| format!("could not run project {tool}: {error}"));
            }
            select_checker(|tool| {
                run_tool(
                    tool,
                    sace_host::resolve_program(tool, None),
                    &args,
                    root,
                    scratch,
                )
            })
        }

        /// `program` in the project's own `node_modules/.bin` (from `bins.start` up to the
        /// scratch root), through `PATHEXT` on Windows where npm tools are `.cmd` shims.
        fn project_tool(program: &str, bins: sace_host::ProjectBins<'_>) -> Option<PathBuf> {
            sace_host::find_program(
                program,
                Some(bins),
                None,
                std::env::var("PATHEXT").ok().as_deref(),
                cfg!(windows),
                Path::is_file,
            )
            .map(|path| sace_host::plain_path(&path))
        }

        pub(super) fn select_checker(
            mut run: impl FnMut(&str) -> io::Result<ToolOutput>,
        ) -> Result<ToolOutput, String> {
            match run("tsgo") {
                Ok(output) => Ok(output),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    run("tsc").map_err(|error| {
                        format!("could not run TypeScript checker (tsgo unavailable, tsc: {error})")
                    })
                }
                Err(error) => Err(format!("could not run tsgo: {error}")),
            }
        }

        pub(super) fn run_oxlint(
            root: &Path,
            scratch: &Path,
            targets: &[&str],
        ) -> Result<ToolOutput, String> {
            let mut args = vec![OsString::from("--format=json"), OsString::from("--")];
            args.extend(
                targets
                    .iter()
                    .map(|path| OsString::from(format!("./{path}"))),
            );
            let executable =
                sace_host::resolve_program("oxlint", Some(sace_host::ProjectBins::only(root)));
            run_tool("oxlint", executable, &args, root, scratch)
                .map_err(|error| format!("could not run enabled TypeScript linter oxlint: {error}"))
        }

        /// Default deadline of one external TypeScript tool run; `SACE_TS_EXTERNAL_TIMEOUT_MS`
        /// overrides it (a cold `tsc` on a large monorepo can need longer).
        const TOOL_TIMEOUT: Duration = Duration::from_mins(1);

        /// Run `program` from `executable` (resolved through `PATHEXT` by the caller) in the
        /// plain scratch `root`. A tool found nowhere (`None`) is `NotFound`, so
        /// [`select_checker`] still falls back from `tsgo` to `tsc`. Past its deadline the tool's
        /// whole process tree is killed (an npm shim starts the compiler as a separate process).
        fn run_tool(
            program: &str,
            executable: Option<PathBuf>,
            args: &[OsString],
            root: &Path,
            scratch: &Path,
        ) -> io::Result<ToolOutput> {
            let Some(executable) = executable else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{program} is not in node_modules/.bin or PATH"),
                ));
            };
            let out = scratch.join("tool.stdout");
            let err = scratch.join("tool.stderr");
            let mut command = Command::new(executable);
            command
                .args(args)
                .current_dir(sace_host::plain_path(root))
                .env_clear()
                .stdout(File::create(&out)?)
                .stderr(File::create(&err)?);
            for key in [
                "PATH",
                "HOME",
                "USERPROFILE",
                "SYSTEMROOT",
                "WINDIR",
                "COMSPEC",
                "PATHEXT",
                "TEMP",
                "TMP",
                "TMPDIR",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let timeout = sace_host::timeout_from_env("SACE_TS_EXTERNAL_TIMEOUT_MS", TOOL_TIMEOUT);
            let mut child = sace_host::spawn_in_group(&mut command)?;
            let exit = sace_host::wait_bounded(&mut child, timeout)?;
            if exit.timed_out {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{program} exceeded its {} ms timeout (SACE_TS_EXTERNAL_TIMEOUT_MS)",
                        timeout.as_millis()
                    ),
                ));
            }
            Ok(ToolOutput {
                status: exit.status,
                stdout: read_tool_output(&out).map_err(io::Error::other)?,
                stderr: read_tool_output(&err).map_err(io::Error::other)?,
            })
        }

        fn read_tool_output(path: &Path) -> io::Result<String> {
            const OUTPUT_LIMIT: u64 = 1_048_576;
            let mut text = String::new();
            File::open(path)?
                .take(OUTPUT_LIMIT + 1)
                .read_to_string(&mut text)?;
            if text.len() as u64 > OUTPUT_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TypeScript tool output exceeded 1 MiB",
                ));
            }
            Ok(text)
        }

        #[derive(Debug)]
        pub(super) struct CompilerDiagnostic<'a> {
            pub(super) location: Option<(&'a str, usize, usize)>,
            pub(super) code: &'a str,
            message: String,
        }

        pub(super) fn parse_compiler_diagnostic(line: &str) -> Option<CompilerDiagnostic<'_>> {
            let (location, detail) = if let Some(detail) = line.strip_prefix("error TS") {
                (None, detail)
            } else {
                let (head, detail) = line.split_once("): error TS")?;
                let (path, coordinates) = head.rsplit_once('(')?;
                let (source_line, column) = coordinates.split_once(',')?;
                (
                    Some((path, source_line.parse().ok()?, column.parse().ok()?)),
                    detail,
                )
            };
            let (code, message) = detail.split_once(": ")?;
            if code.is_empty() || !code.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some(CompilerDiagnostic {
                location,
                code,
                message: message.to_owned(),
            })
        }

        fn diagnostic_path(raw: &str, root: &Path) -> Option<String> {
            let normalized = raw.replace('\\', "/");
            let path = Path::new(normalized.strip_prefix("//?/").unwrap_or(&normalized));
            if path.is_absolute() {
                let root = root.to_string_lossy().replace('\\', "/");
                let root = root.strip_prefix("//?/").unwrap_or(&root);
                return path
                    .strip_prefix(root)
                    .ok()
                    .map(|relative| relative.to_string_lossy().replace('\\', "/"));
            }
            if path.components().any(|part| part == Component::ParentDir) {
                return None;
            }
            Some(normalized.trim_start_matches("./").to_owned())
        }

        pub(super) fn collect_compiler_diagnostics(
            output: &ToolOutput,
            root: &Path,
            overlay: &ValidationOverlay,
            to_check: &BTreeSet<SymbolId>,
            fallback: &SymbolId,
            check_all: bool,
            diagnostics: &mut Vec<Diagnostic>,
        ) -> Result<(), String> {
            if !matches!(output.status.code(), Some(0..=2)) {
                return Err(tool_failure("TypeScript checker", output));
            }
            let mut records: Vec<CompilerDiagnostic<'_>> = Vec::new();
            for line in output
                .stdout
                .lines()
                .chain(output.stderr.lines())
                .filter(|line| !line.trim().is_empty())
            {
                if let Some(record) = parse_compiler_diagnostic(line) {
                    records.push(record);
                } else if line.starts_with(char::is_whitespace)
                    && let Some(previous) = records.last_mut()
                {
                    previous.message.push('\n');
                    previous.message.push_str(line);
                } else {
                    return Err(tool_failure("TypeScript checker", output));
                }
            }
            if records.is_empty() && !output.status.success() {
                return Err(tool_failure("TypeScript checker", output));
            }
            for record in records {
                let message = format!("TS{}: {}", record.code, record.message);
                let Some((path, line, column)) = record.location else {
                    diagnostics.push(diagnostic(fallback, 1, message));
                    continue;
                };
                let relative = diagnostic_path(path, root);
                if let Some(file) = relative.as_ref().and_then(|path| overlay.sources.get(path)) {
                    let byte = compiler_byte(&file.text, line, column).ok_or_else(|| {
                        format!("invalid TypeScript checker location {path}({line},{column})")
                    })?;
                    if let Some(diagnostic) =
                        map_diagnostic(file, byte, message, to_check, fallback, check_all)
                    {
                        diagnostics.push(diagnostic);
                    }
                } else if relative
                    .as_ref()
                    .is_some_and(|path| overlay.configs.contains_key(path))
                {
                    diagnostics.push(diagnostic(fallback, 1, message));
                } else {
                    return Err(format!(
                        "TypeScript checker reported an unprojected file {path:?}: {message}"
                    ));
                }
            }
            Ok(())
        }

        pub(super) fn collect_lint_diagnostics(
            output: &ToolOutput,
            root: &Path,
            sources: &BTreeMap<String, ValidationSource>,
            to_check: &BTreeSet<SymbolId>,
            fallback: &SymbolId,
            check_all: bool,
            diagnostics: &mut Vec<Diagnostic>,
        ) -> Result<(), String> {
            if !matches!(output.status.code(), Some(0 | 1)) || !output.stderr.trim().is_empty() {
                return Err(tool_failure("oxlint", output));
            }
            let parsed: Value =
                serde_json::from_str(&output.stdout).map_err(|_| tool_failure("oxlint", output))?;
            let records = parsed["diagnostics"]
                .as_array()
                .ok_or_else(|| tool_failure("oxlint", output))?;
            if records.is_empty() && !output.status.success() {
                return Err(tool_failure("oxlint", output));
            }
            for record in records {
                let message = record["message"]
                    .as_str()
                    .ok_or_else(|| tool_failure("oxlint", output))?;
                let path = record["filename"]
                    .as_str()
                    .and_then(|path| diagnostic_path(path, root))
                    .ok_or_else(|| tool_failure("oxlint", output))?;
                let file = sources
                    .get(&path)
                    .ok_or_else(|| format!("oxlint reported an unprojected file {path:?}"))?;
                let byte = record["labels"][0]["span"]["offset"]
                    .as_u64()
                    .and_then(|offset| usize::try_from(offset).ok())
                    .filter(|offset| *offset <= file.text.len())
                    .ok_or_else(|| tool_failure("oxlint", output))?;
                let description = record["code"].as_str().unwrap_or("diagnostic");
                if let Some(diagnostic) = map_diagnostic(
                    file,
                    byte,
                    format!("oxlint {description}: {message}"),
                    to_check,
                    fallback,
                    check_all,
                ) {
                    diagnostics.push(diagnostic);
                }
            }
            Ok(())
        }

        fn tool_failure(program: &str, output: &ToolOutput) -> String {
            let detail: String = output
                .stderr
                .trim()
                .chars()
                .chain(output.stdout.trim().chars())
                .take(400)
                .collect();
            format!("{program} failed ({}): {detail}", output.status)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::compiler::{
            ToolOutput, collect_compiler_diagnostics, collect_lint_diagnostics,
            parse_compiler_diagnostic, select_checker,
        };
        use super::{
            ValidationOverlay, ValidationSource, auxiliary_files, compiler_byte, map_diagnostic,
            safe_relative_path, syntax_diagnostics,
        };
        use sace_engine::adapter::matches_validation_auxiliary_file;
        use sace_model::SymbolMapEntry;
        use std::collections::BTreeSet;
        use std::io;
        use std::path::Path;
        use std::process::ExitStatus;

        fn status(code: i32) -> ExitStatus {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                ExitStatus::from_raw(code << 8)
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::ExitStatusExt;
                ExitStatus::from_raw(u32::try_from(code).unwrap())
            }
        }

        #[test]
        fn maps_utf16_columns_to_the_exact_body_and_line() {
            let text = "// header\r\nexport function first() {\r\n    return '🦀';\r\n}\r\nexport const second = '🦀' + nope;\n";
            let start = text.find("export function").unwrap();
            let second = text.find("export const").unwrap();
            let checked = String::from("first");
            let file = ValidationSource {
                text: text.to_owned(),
                map: vec![
                    SymbolMapEntry {
                        start_byte: start,
                        end_byte: second,
                        symbol_id: Some(checked.clone()),
                        line_offset: 1,
                    },
                    SymbolMapEntry {
                        start_byte: second,
                        end_byte: text.len(),
                        symbol_id: Some("second".to_owned()),
                        line_offset: 1,
                    },
                ],
                checked: Some(checked.clone()),
            };
            let ids = BTreeSet::from([checked.clone()]);
            assert!(compiler_byte(text, 3, 14).is_none());
            let byte = compiler_byte(text, 3, 13).unwrap();
            let diagnostic =
                map_diagnostic(&file, byte, "error".into(), &ids, &checked, false).unwrap();
            assert_eq!(
                (diagnostic.symbol_id.as_str(), diagnostic.line),
                ("first", 2)
            );
            let column = text[second..text.find("nope").unwrap()]
                .encode_utf16()
                .count()
                + 1;
            let byte = compiler_byte(text, 5, column).unwrap();
            assert_eq!(&text[byte..byte + 4], "nope");
            assert!(map_diagnostic(&file, byte, "error".into(), &ids, &checked, false).is_none());
        }

        #[test]
        fn the_syntax_gate_rejects_unterminated_tsx_and_hostile_projection_paths() {
            let symbol = String::from("broken");
            let checked = BTreeSet::from([symbol.clone()]);
            let text = "export const Broken = <div>{";
            let file = ValidationSource {
                text: text.to_owned(),
                map: vec![SymbolMapEntry {
                    start_byte: 0,
                    end_byte: text.len(),
                    symbol_id: Some(symbol.clone()),
                    line_offset: 1,
                }],
                checked: Some(symbol.clone()),
            };
            let mut diagnostics = Vec::new();
            syntax_diagnostics(
                "src/broken.tsx",
                &file,
                &checked,
                &symbol,
                false,
                &mut diagnostics,
            );
            assert!(!diagnostics.is_empty());
            assert_eq!(
                (diagnostics[0].symbol_id.as_str(), diagnostics[0].line),
                ("broken", 1)
            );
            for path in [
                "../escape.ts",
                "/tmp/escape.ts",
                "src/../escape.ts",
                "C:/escape.ts",
                "a\\evil.ts",
                "a\nb.ts",
                "node_modules/escape.ts",
            ] {
                assert!(!safe_relative_path(Path::new(path)), "accepted {path:?}");
            }
        }

        #[test]
        fn auxiliary_patterns_match_only_on_component_boundaries() {
            let patterns = auxiliary_files(None);
            for path in [
                "package.json",
                "frontend/jsconfig.json",
                "frontend/tsconfig.json",
                "config/tsconfig.build.json",
            ] {
                assert!(
                    matches_validation_auxiliary_file(path, &patterns),
                    "missed {path}"
                );
            }
            for path in [
                "frontend/nottsconfig.json",
                "tsconfig.foo/bar.json",
                "package.json.bak",
            ] {
                assert!(
                    !matches_validation_auxiliary_file(path, &patterns),
                    "matched {path}"
                );
            }
        }

        #[test]
        fn checker_selection_falls_back_only_when_tsgo_is_missing() {
            let mut invoked = Vec::new();
            let result = select_checker(|tool| {
                invoked.push(tool.to_owned());
                if tool == "tsgo" {
                    Err(io::ErrorKind::NotFound.into())
                } else {
                    Ok(ToolOutput {
                        status: status(0),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
            });
            assert!(result.unwrap().status.success());
            assert_eq!(invoked, ["tsgo", "tsc"]);
            let unavailable = select_checker(|_| Err(io::ErrorKind::NotFound.into())).unwrap_err();
            assert!(unavailable.contains("tsgo unavailable, tsc"));
            let crashed = select_checker(|tool| {
                assert_eq!(tool, "tsgo");
                Ok(ToolOutput {
                    status: status(2),
                    stdout: String::new(),
                    stderr: "panic: compiler crash".into(),
                })
            })
            .unwrap();
            assert!(!crashed.status.success());
            assert!(
                collect_compiler_diagnostics(
                    &crashed,
                    Path::new("."),
                    &ValidationOverlay::default(),
                    &BTreeSet::new(),
                    &"checked".to_owned(),
                    false,
                    &mut Vec::new(),
                )
                .unwrap_err()
                .contains("compiler crash")
            );
        }

        #[test]
        fn compiler_parser_accepts_parentheses_in_paths_and_rejects_unrecognized_output() {
            let diagnostic =
                parse_compiler_diagnostic("src/(main).ts(2,14): error TS2322: Type mismatch.")
                    .unwrap();
            assert_eq!(diagnostic.location, Some(("src/(main).ts", 2, 14)));
            assert_eq!(diagnostic.code, "2322");
            assert!(parse_compiler_diagnostic("abort without a diagnostic").is_none());
        }

        #[test]
        fn oxlint_uses_its_byte_span_for_symbol_mapping() {
            let symbol = String::from("linted");
            let text = "// 🦀\nexport function run() {\n  debugger;\n}\n";
            let start = text.find("export").unwrap();
            let offset = text.find("debugger").unwrap();
            let mut overlay = ValidationOverlay::default();
            overlay.sources.insert(
                "src/run.ts".to_owned(),
                ValidationSource {
                    text: text.to_owned(),
                    map: vec![SymbolMapEntry {
                        start_byte: start,
                        end_byte: text.len(),
                        symbol_id: Some(symbol.clone()),
                        line_offset: 1,
                    }],
                    checked: Some(symbol.clone()),
                },
            );
            let output = ToolOutput {
                status: status(1),
                stdout: serde_json::json!({"diagnostics": [{
                    "filename": "src/run.ts",
                    "message": "debugger is not allowed",
                    "code": "eslint(no-debugger)",
                    "labels": [{"span":{"offset": offset}}]
                }]})
                .to_string(),
                stderr: String::new(),
            };
            let mut diagnostics = Vec::new();
            collect_lint_diagnostics(
                &output,
                Path::new("."),
                &overlay.sources,
                &BTreeSet::from([symbol.clone()]),
                &symbol,
                false,
                &mut diagnostics,
            )
            .unwrap();
            assert_eq!(
                (diagnostics[0].symbol_id.as_str(), diagnostics[0].line),
                ("linted", 2)
            );
        }
    }
}
