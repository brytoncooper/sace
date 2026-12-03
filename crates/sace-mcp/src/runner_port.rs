//! Shared invocation parsing and runner-specific selection strategies.
use crate::repo_config::{NarrowTemplate, ResolvedSuite};
use crate::runner_impact::{
    ImpactTestPlan, ImpactedTest, SuiteScope, is_js_test_path, regex_escape, runner_filter_args,
};
use crate::test_runner::{ImpactRun, TestRunSpec, child_path_var, program_resolves};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    Names,
    Files,
    Vitest,
    Nx,
    Xcode,
    Gradle,
    Module,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Runner {
    name: &'static str,
    programs: &'static [&'static str],
    action: &'static [&'static str],
    owner: &'static str,
    selection: Selection,
    local_module_ext: Option<&'static str>,
}

const RUNNERS: &[Runner] = &[
    runner(
        "cargo",
        &["cargo"],
        &["test", "t"],
        "cargo",
        Selection::Names,
    ),
    runner(
        "pytest",
        &["pytest", "py.test"],
        &[],
        "pytest",
        Selection::Names,
    ),
    runner("node", &["node"], &["--test"], "node", Selection::Names),
    runner("phpunit", &["phpunit"], &[], "phpunit", Selection::Names),
    runner("go", &["go"], &["test"], "go", Selection::Names),
    runner("swift", &["swift"], &["test"], "swift", Selection::Names),
    runner("swift", &["swift-test"], &[], "swift", Selection::Names),
    runner("quint", &["quint"], &["test"], "quint", Selection::Module),
    runner("vitest", &["vitest"], &[], "node", Selection::Vitest),
    runner("nx", &["nx"], &[], "", Selection::Nx),
    runner("xcode", &["xcodebuild"], &[], "swift", Selection::Xcode),
    runner(
        "gradle",
        &["gradle", "gradlew"],
        &[],
        "gradle",
        Selection::Gradle,
    ),
    runner("bun", &["bun"], &["test"], "node", Selection::Files),
    runner("jest", &["jest"], &[], "node", Selection::Files),
    runner("deno", &["deno"], &["test"], "node", Selection::Files),
    runner(
        "playwright",
        &["playwright"],
        &["test"],
        "node",
        Selection::Files,
    ),
];

const fn runner(
    name: &'static str,
    programs: &'static [&'static str],
    action: &'static [&'static str],
    owner: &'static str,
    selection: Selection,
) -> Runner {
    Runner {
        name,
        programs,
        action,
        owner,
        selection,
        local_module_ext: if matches!(selection, Selection::Module) {
            Some("qnt")
        } else {
            None
        },
    }
}

impl Runner {
    fn recognizes(self, command: &str, args: &[String]) -> bool {
        if !self.programs.contains(&command) {
            return false;
        }
        if self.action.is_empty() {
            return true;
        }
        if self.name == "node" {
            return args
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| self.action.contains(&arg.as_str()));
        }
        args.iter()
            .find(|arg| !arg.starts_with(['-', '+']))
            .is_some_and(|arg| self.action.contains(&arg.as_str()))
    }

    fn global_input(self, path: &str, file: &str) -> bool {
        match self.name {
            "cargo" => {
                matches!(
                    file,
                    "Cargo.toml" | "build.rs" | "rust-toolchain" | "rust-toolchain.toml"
                ) || path == ".cargo/config"
                    || path == ".cargo/config.toml"
                    || path.ends_with("/.cargo/config")
                    || path.ends_with("/.cargo/config.toml")
            }
            "pytest" => {
                matches!(
                    file,
                    "conftest.py"
                        | "pyproject.toml"
                        | "setup.py"
                        | "setup.cfg"
                        | "pytest.ini"
                        | "tox.ini"
                        | "settings.py"
                ) || (file.starts_with("requirements") && has_ext(file, &["txt"]))
            }
            "phpunit" => matches!(file, "composer.json" | "phpunit.xml" | "phpunit.xml.dist"),
            "go" => matches!(file, "go.mod" | "go.sum" | "go.work" | "go.work.sum"),
            "swift" => matches!(file, "Package.swift" | "Package.resolved"),
            "xcode" => file == "project.pbxproj",
            "gradle" => matches!(
                file,
                "build.gradle"
                    | "build.gradle.kts"
                    | "settings.gradle"
                    | "settings.gradle.kts"
                    | "gradle.properties"
                    | "gradle-wrapper.properties"
                    | "libs.versions.toml"
            ),
            "nx" => matches!(file, "nx.json" | "project.json"),
            "vitest" => [
                "vitest.config.",
                "vitest.workspace.",
                "vitest.setup.",
                "vite.config.",
            ]
            .iter()
            .any(|prefix| file.starts_with(prefix)),
            "jest" => file.starts_with("jest.config.") || file.starts_with("jest.setup."),
            "playwright" => {
                file.starts_with("playwright.config.") || file.starts_with("playwright.setup.")
            }
            "deno" => matches!(file, "deno.json" | "deno.jsonc"),
            "bun" => file == "bunfig.toml",
            _ => false,
        }
    }

    fn owns(self, test: &ImpactedTest) -> bool {
        self.owner.is_empty()
            || self.owner == test.runner
            || self.name == test.runner
            || (self.selection == Selection::Xcode && has_ext(&test.path, &["m", "mm"]))
    }
}

/// Shared inputs plus every runner's global inputs. A dependency setup file can affect other
/// runners in the same tree, so these guards are applied before scoping tests to a suite.
pub(super) fn is_global_input(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    matches!(
        file,
        "sace.toml"
            | "package.json"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "pnpm-lock.yaml"
            | "pnpm-workspace.yaml"
            | "bun.lockb"
            | "turbo.json"
            | "tsconfig.json"
    ) || has_ext(file, &["lock"])
        || file.starts_with(".env")
        || file.starts_with(".babelrc")
        || file.starts_with("babel.config.")
        || (file.starts_with("tsconfig.") && has_ext(file, &["json"]))
        || RUNNERS.iter().any(|runner| runner.global_input(path, file))
}

/// Legacy owner for repositories without an explicit suite.
pub(super) fn default_owner(path: &str, language: &str) -> &'static str {
    let candidates = [
        ("cargo", &["rs"][..], "rust"),
        ("pytest", &["py"], "python"),
        ("phpunit", &["php"], "php"),
        ("go", &["go"], "go"),
        ("quint", &["qnt"], "quint"),
        ("swift", &["swift"], "swift"),
        ("gradle", &["java", "kt", "groovy", "scala"], ""),
        ("xcode", &["m", "mm"], ""),
    ];
    candidates
        .iter()
        .find(|(_, exts, lang)| (!lang.is_empty() && *lang == language) || has_ext(path, exts))
        .map_or("node", |(name, _, _)| *name)
}

fn registered(name: &str) -> Option<&'static Runner> {
    RUNNERS
        .iter()
        .find(|runner| runner.name == name || runner.programs.contains(&name))
}

pub(super) fn known_runner(name: &str) -> bool {
    registered(name).is_some()
}

fn suite_runner(suite: &ResolvedSuite, root: Option<&Path>) -> Option<&'static Runner> {
    if let Some(name) = &suite.runner {
        return registered(name);
    }
    let (program, args) = suite.command.split_first()?;
    parse(
        program,
        args,
        suite.cwd.clone().unwrap_or_default(),
        root,
        true,
    )
    .ok()
    .flatten()
    .map(|call| call.runner)
}

pub(super) fn suite_scope(suite: &ResolvedSuite, root: Option<&Path>) -> SuiteScope {
    SuiteScope {
        allow_opaque: suite.narrow.is_some() || suite_runner(suite, root).is_some(),
        cwd: suite.cwd.clone().unwrap_or_default(),
        matches: suite.matches.clone(),
    }
}

pub(super) fn suite_runner_owns(
    suite: &ResolvedSuite,
    test: &ImpactedTest,
    root: Option<&Path>,
) -> bool {
    suite_runner(suite, root).is_some_and(|runner| runner.owns(test))
}

/// Identify the registered runner reached by a command.
pub fn test_runner_kind(spec: &TestRunSpec) -> Option<&'static str> {
    tool_call(spec, None)
        .ok()
        .flatten()
        .map(|call| call.runner.name)
}

fn tool_call(spec: &TestRunSpec, root: Option<&Path>) -> Result<Option<ToolCall>, String> {
    let cwd = spec.cwd.clone().filter(|p| p != ".").unwrap_or_default();
    parse(&spec.command, &spec.args, cwd, root, true)
}

fn normalized_tool(command: &str) -> &str {
    let command = command.strip_prefix("@informalsystems/").unwrap_or(command);
    if command.starts_with('@') {
        return command;
    }
    let command = exe_name(command);
    command.split_once('@').map_or(command, |(tool, _)| tool)
}

/// Unwrap launchers while tracking where the tool's arguments begin in the original argv.
fn parse<'a>(
    mut command: &'a str,
    args: &'a [String],
    mut cwd: String,
    root: Option<&Path>,
    scripts: bool,
) -> Result<Option<ToolCall>, String> {
    let mut at = 0;
    while let Some(next) = launcher_target(command, args, at, &mut cwd)? {
        command = next.0;
        at = next.1;
    }
    let tool = normalized_tool(command);
    let own = &args[at..];
    if let Some(runner) = RUNNERS.iter().find(|r| r.recognizes(tool, own)) {
        return Ok(Some(ToolCall {
            runner,
            args_at: at,
            cwd,
            npm_script: false,
            script: false,
            script_args: Vec::new(),
        }));
    }
    let Some((name, offset)) = script_name(tool, own, root, &cwd) else {
        if matches!(tool, "pnpm" | "yarn") {
            let sub = manager_action(own);
            if let Some(i) = sub
                && let Some(mut call) = parse(&own[i], &own[i + 1..], cwd, root, false)?
            {
                call.args_at += at + i + 1;
                return Ok(Some(call));
            }
        }
        return Ok(None);
    };
    if !scripts {
        return Ok(None);
    }
    let Some(body) = package_script(root, &cwd, name) else {
        return Ok(None);
    };
    // Compound scripts may execute another copy of the suite before or after this command.
    // Only the final command receives the caller's extra argv.
    if body.split(['&', '|', ';', '\n']).any(|part| {
        part.split_whitespace()
            .next()
            .is_some_and(|head| matches!(head, "cd" | "pushd" | "popd"))
    }) {
        return Ok(None);
    }
    let body = body
        .rsplit(['&', '|', ';', '\n'])
        .next()
        .unwrap_or(&body)
        .trim();
    if body.contains(['$', '`', '(', '<', '>', '\'', '"']) {
        return Ok(None);
    }
    let words: Vec<String> = body.split_whitespace().map(str::to_owned).collect();
    let mut words = words.as_slice();
    while words
        .first()
        .is_some_and(|word| env_assignment(word) || word == "cross-env")
    {
        words = &words[1..];
    }
    let Some((program, script_args)) = words.split_first() else {
        return Ok(None);
    };
    let Some(mut call) = parse(program, script_args, cwd, root, false)? else {
        return Ok(None);
    };
    call.script_args = script_args[call.args_at..].to_vec();
    call.args_at = at + offset;
    call.npm_script = tool == "npm";
    call.script = true;
    Ok(Some(call))
}

fn env_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn launcher_target<'a>(
    program: &str,
    args: &'a [String],
    at: usize,
    cwd: &mut String,
) -> Result<Option<(&'a str, usize)>, String> {
    let tool = exe_name(program);
    let mut i = at;
    let sub = args.get(i).map(String::as_str);
    let target = match tool {
        "env" | "cross-env" => {
            while args
                .get(i)
                .is_some_and(|a| env_assignment(a) || a == "-i" || a == "--ignore-environment")
            {
                i += 1;
            }
            i + usize::from(args.get(i).is_some_and(|a| a == "--"))
        }
        "uv" | "poetry" | "hatch" if sub == Some("run") => {
            i + 1 + usize::from(args.get(i + 1).is_some_and(|a| a == "--"))
        }
        "php" if sub.is_some_and(|s| exe_name(s) == "phpunit") => i,
        "py" | "python" | "python2" | "python3" if sub == Some("-m") => i + 1,
        "npx" | "bunx" | "pnpx" | "npm" | "pnpm" | "yarn" | "bun" => {
            while let Some(arg) = args.get(i).filter(|a| a.starts_with('-') && *a != "--") {
                if let Some((dir, used)) =
                    flag_value(args, i, &["-C", "--dir", "--prefix", "--cwd"])
                {
                    *cwd = join_rel(cwd, dir)?;
                    i += used;
                } else if matches!(
                    arg.as_str(),
                    "-y" | "--yes" | "-q" | "--quiet" | "-s" | "--silent" | "--no" | "--no-install"
                ) {
                    i += 1;
                } else {
                    return Err(format!(
                        "`{tool}` option `{arg}` (workspace filters need a package scan; pass `-C <dir>` instead)"
                    ));
                }
            }
            let sub = args.get(i).map_or("", String::as_str);
            match (tool, sub) {
                ("npx" | "bunx" | "pnpx", _) => i + usize::from(sub == "--"),
                ("npm", "exec" | "x")
                | ("pnpm", "exec" | "dlx")
                | ("yarn", "exec")
                | ("bun", "x") => i + 1 + usize::from(args.get(i + 1).is_some_and(|a| a == "--")),
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    Ok(args.get(target).map(|arg| (arg.as_str(), target + 1)))
}

fn manager_action(args: &[String]) -> Option<usize> {
    let mut at = 0;
    while let Some(a) = args.get(at) {
        if a == "--" {
            return None;
        }
        if !a.starts_with('-') {
            return Some(at);
        }
        at +=
            flag_value(args, at, &["-C", "--dir", "--prefix", "--cwd"]).map_or(1, |(_, used)| used);
    }
    None
}

fn script_name<'a>(
    manager: &str,
    args: &'a [String],
    root: Option<&Path>,
    cwd: &str,
) -> Option<(&'a str, usize)> {
    let at = manager_action(args)?;
    let sub = args[at].as_str();
    match (manager, sub) {
        ("npm", "test" | "t" | "tst") | ("pnpm" | "yarn", "test" | "t") => Some(("test", at + 1)),
        ("npm" | "pnpm" | "yarn" | "bun", "run" | "run-script") => {
            Some((args.get(at + 1)?.as_str(), at + 2))
        }
        ("pnpm" | "yarn", name) if package_script(root, cwd, name).is_some() => {
            Some((name, at + 1))
        }
        _ => None,
    }
}

fn relative_to<'a>(cwd: &str, path: &'a str) -> Option<&'a str> {
    if cwd.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(cwd)?.strip_prefix('/')
    }
}

pub fn apply_impact_plan(spec: TestRunSpec, plan: &ImpactTestPlan) -> (TestRunSpec, ImpactRun) {
    apply_impact_plan_in(spec, plan, None)
}

pub fn apply_impact_plan_in(
    spec: TestRunSpec,
    plan: &ImpactTestPlan,
    root: Option<&Path>,
) -> (TestRunSpec, ImpactRun) {
    apply_in_suite(spec, plan, root, None)
}

pub(super) fn apply_in_suite(
    spec: TestRunSpec,
    plan: &ImpactTestPlan,
    root: Option<&Path>,
    suite: Option<&ResolvedSuite>,
) -> (TestRunSpec, ImpactRun) {
    if plan.fallback_to_full {
        let reason = plan
            .fallback_reason
            .as_deref()
            .unwrap_or("fallback_to_full");
        return (
            spec,
            full_run(&format!("impact selection fell back ({reason})")),
        );
    }
    let result = narrow(&spec, plan, root, suite);
    match result {
        Ok((key, Narrowed { args, names, how })) => {
            let note = format!(
                "impacted_only: running {} impacted `{key}` {how} ({} symbols visited)",
                names.len(),
                plan.visited_symbols
            );
            (
                TestRunSpec { args, ..spec },
                ImpactRun {
                    tests: Some(names),
                    note: Some(note),
                },
            )
        }
        Err(why) => (spec, full_run(&why)),
    }
}

fn narrow(
    spec: &TestRunSpec,
    plan: &ImpactTestPlan,
    root: Option<&Path>,
    suite: Option<&ResolvedSuite>,
) -> Result<(String, Narrowed), String> {
    let declared = suite.and_then(|s| s.runner.as_deref());
    let template = suite.and_then(|s| s.narrow.as_ref());
    let parsed = match tool_call(spec, root) {
        Ok(parsed) => parsed,
        Err(_) if template.is_some() && declared.is_some() => None,
        Err(reason) => return Err(reason),
    };
    let runner = match declared {
        Some(name) => registered(name),
        None => parsed.as_ref().map(|c| c.runner),
    };
    if let (Some(declared), Some(call)) = (declared, &parsed)
        && runner.is_some_and(|runner| runner.name != call.runner.name)
    {
        return Err(format!(
            "declared runner `{declared}` does not match parsed runner `{}`",
            call.runner.name
        ));
    }
    let cwd = parsed
        .as_ref()
        .map(|c| c.cwd.clone())
        .or_else(|| spec.cwd.clone())
        .filter(|p| p != ".")
        .unwrap_or_default();
    let scope = SuiteScope {
        allow_opaque: false,
        cwd,
        matches: suite.map_or_else(Vec::new, |s| s.matches.clone()),
    };
    if runner.is_none() && template.is_none() {
        return Err(format!(
            "`{}` is not a recognized test runner",
            declared.unwrap_or(&spec.command)
        ));
    }
    if scope.matches.is_empty()
        && let (Some(root), Some(runner)) = (root, runner)
        && custom_discovery(root, &scope.cwd, runner.name)
    {
        return Err(
            "runner configuration can change test discovery; declare complete suite match globs"
                .into(),
        );
    }
    let key = runner.map_or_else(|| declared.unwrap_or("configured"), |r| r.name);
    let selected = ImpactTestPlan {
        tests: plan
            .tests
            .iter()
            .filter(|t| {
                let owned = runner.is_some_and(|r| r.owns(t));
                (scope.contains(&t.path)
                    && (!scope.matches.is_empty() || owned || runner.is_none()))
                    || (template.is_none()
                        && owned
                        && runner.is_some_and(|r| {
                            matches!(r.selection, Selection::Names | Selection::Module)
                        }))
            })
            .cloned()
            .collect(),
        visited_symbols: plan.visited_symbols,
        ..ImpactTestPlan::default()
    };
    let call = parsed.filter(|call| runner.is_some_and(|r| call.runner.name == r.name));
    if let Some(template) = template {
        return template_selection(spec, &scope, &selected.tests, template, call.as_ref())
            .map(|n| (key.to_string(), n));
    }
    let runner = runner.ok_or("missing runner")?;
    let call = call.unwrap_or_else(|| ToolCall {
        runner,
        args_at: 0,
        cwd: scope.cwd,
        npm_script: false,
        script: false,
        script_args: Vec::new(),
    });
    let narrowed = runner.narrow(spec, &call, &selected, root, !scope.matches.is_empty())?;
    narrowed.map(|n| (key.to_string(), n)).ok_or_else(|| {
        format!(
            "no impacted `{key}` tests ({} impacted test(s) in total, {} symbols visited)",
            plan.tests.len(),
            plan.visited_symbols
        )
    })
}

impl Runner {
    fn narrow(
        self,
        spec: &TestRunSpec,
        call: &ToolCall,
        plan: &ImpactTestPlan,
        root: Option<&Path>,
        matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        match self.selection {
            Selection::Names => name_selection(spec, call, &plan.tests),
            Selection::Files => file_selection(spec, call, &plan.tests, matched),
            Selection::Vitest => {
                if !matched
                    && let Some(test) = plan.tests.iter().find(|t| {
                        let file = t.path.rsplit('/').next().unwrap_or(&t.path);
                        !(file.contains(".test.") || file.contains(".spec."))
                    })
                {
                    return Err(format!(
                        "impacted test `{}` is not a Vitest test file",
                        test.path
                    ));
                }
                vitest_selection(spec, call, plan)
            }
            Selection::Nx if !call.script => nx_selection(spec, call, plan, root),
            Selection::Xcode if !call.script => xcode_selection(spec, plan),
            Selection::Gradle if !call.script => gradle_selection(spec, plan, root),
            Selection::Module if !call.script => module_selection(spec, call, plan),
            _ => Err("this package script cannot forward a narrowed command safely".into()),
        }
    }
}

fn name_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    tests: &[ImpactedTest],
) -> Result<Option<Narrowed>, String> {
    let names: BTreeSet<String> = tests
        .iter()
        .flat_map(|t| t.filters.iter().cloned())
        .collect();
    if names.is_empty() {
        return Ok(None);
    }
    if tests.iter().any(|t| t.filters.is_empty()) {
        return Err("cannot derive filters for every impacted test in this suite".into());
    }
    let runner = call.runner.name;
    if call.script {
        return Err("cannot forward test-name filters safely through the package script".into());
    }
    if !matches!(runner, "cargo" | "go") && spec.args[call.args_at..].iter().any(|arg| arg == "--")
    {
        return Err("the invocation uses an end-of-options separator".into());
    }
    let mut filters = runner_filter_args(runner, &names);
    let mut args = spec.args.clone();
    let own = &args[call.args_at..];
    let flags: &[&str] = match runner {
        "pytest" => &["-k"],
        "node" => &["--test-name-pattern", "--testNamePatterns"],
        "phpunit" => &["--filter"],
        "swift" => &["--filter", "-s", "--specifier"],
        "go" => &["-run", "--run", "-test.run"],
        _ => &[],
    };
    let end = if runner == "go" {
        own.iter()
            .position(|a| a == "-args" || a == "--args")
            .map_or(args.len(), |i| i + call.args_at)
    } else {
        args.len()
    };
    let existing = |arg: &str| {
        flags.iter().any(|flag| {
            arg == *flag
                || arg.strip_prefix(flag).is_some_and(|s| s.starts_with('='))
                || (*flag == "-k" && arg.starts_with("-k"))
        })
    };
    if call.script_args.iter().any(|a| existing(a)) {
        return Err("the package script already selects tests with its own filter".into());
    }
    let given: Vec<_> = (call.args_at..end)
        .filter(|i| existing(&args[*i]))
        .collect();
    if let [i] = given.as_slice()
        && runner == "pytest"
    {
        let arg = &args[*i];
        let (prior, used) = flag_value(&args, *i, flags)
            .or_else(|| {
                arg.strip_prefix("-k")
                    .filter(|v| !v.is_empty())
                    .map(|v| (v, 1))
            })
            .ok_or("missing pytest -k value")?;
        let merged = format!("({prior}) and ({})", filters[1]);
        args.splice(*i..*i + used, ["-k".into(), merged]);
    } else if let [i] = given.as_slice()
        && runner == "phpunit"
    {
        let (prior, used) = flag_value(&args, *i, flags).ok_or("missing phpunit --filter value")?;
        if prior.is_empty()
            || !prior
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_:".contains(c))
        {
            return Err("PHPUnit already has a filter whose regex semantics are ambiguous".into());
        }
        // PHPUnit treats a plain filter as a case-insensitive substring.
        let merged = format!("/^(?=.*{}).*(?:{})/i", regex_escape(prior), filters[1]);
        args.splice(*i..*i + used, ["--filter".into(), merged]);
    } else if !given.is_empty() {
        return Err(format!(
            "`{runner}` already selects tests with its own `{}`",
            flags[0]
        ));
    } else {
        if runner == "cargo" {
            if let Some(split) = own.iter().position(|a| a == "--") {
                if cargo_harness_has_selection(&own[split + 1..]) {
                    return Err("cargo already selects tests with positional filters".into());
                }
                filters.remove(0);
            }
            // Plain cargo accepts one positional filter before libtest's separator.
            let anchor = own
                .iter()
                .position(|a| a == "test" || a == "t")
                .map_or(0, |i| i + 1);
            if cargo_positional(&own[anchor..]) {
                return Err("cargo already selects tests with a positional filter".into());
            }
        }
        if call.npm_script && !own.iter().any(|a| a == "--") {
            filters.insert(0, "--".into());
        }
        args.splice(end..end, filters);
    }
    Ok(Some(Narrowed {
        args,
        names: names.into_iter().collect(),
        how: "test filter(s)".into(),
    }))
}

fn cargo_harness_has_selection(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--test-threads" | "--format" | "--color" | "--logfile" => {
                if args.next().is_none() {
                    return true;
                }
            }
            "--" => return true,
            value if !value.starts_with('-') => return true,
            _ => {}
        }
    }
    false
}

fn cargo_positional(args: &[String]) -> bool {
    let mut value = false;
    for arg in args.iter().take_while(|a| *a != "--") {
        if value {
            value = false;
            continue;
        }
        if !arg.starts_with('-') {
            return true;
        }
        value = matches!(
            arg.as_str(),
            "-p" | "--package"
                | "--exclude"
                | "--features"
                | "-F"
                | "--test"
                | "--bin"
                | "--example"
                | "--bench"
                | "--manifest-path"
                | "--target"
                | "--target-dir"
                | "-j"
                | "--jobs"
                | "--profile"
                | "--color"
                | "--config"
        );
    }
    false
}

fn test_files(cwd: &str, tests: &[ImpactedTest]) -> Result<Vec<String>, String> {
    tests
        .iter()
        .filter_map(|t| relative_to(cwd, &t.path))
        .map(|path| {
            if safe_arg(path) {
                Ok(format!("./{path}"))
            } else {
                Err(format!("unsafe characters in test path `{path}`"))
            }
        })
        .collect::<Result<BTreeSet<_>, _>>()
        .map(|files| files.into_iter().collect())
}

fn file_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    tests: &[ImpactedTest],
    matched: bool,
) -> Result<Option<Narrowed>, String> {
    // File selectors are additive for these runners. An existing positional filter cannot be
    // merged without evaluating the runner's own discovery and pattern rules.
    let own = &spec.args[call.args_at..];
    let given: Vec<_> = call.script_args.iter().chain(own).cloned().collect();
    let name_flags = match call.runner.name {
        "bun" => &["-t", "--test-name-pattern"][..],
        "jest" => &["-t", "--testNamePattern"][..],
        "playwright" => &["-g", "--grep", "--grep-invert"][..],
        "deno" => &["--filter"][..],
        _ => &[][..],
    };
    let (mut index, mut own_names) = (0, false);
    while let Some(arg) = given.get(index) {
        if let Some((_, used)) = flag_value(&given, index, name_flags) {
            own_names = true;
            index += used;
            continue;
        }
        let bun_execution_flag = call.runner.name == "bun"
            && matches!(
                arg.as_str(),
                "--isolate" | "--coverage" | "--bail" | "--concurrent"
            );
        if !bun_execution_flag
            && !matches!(
                arg.as_str(),
                "test" | "--" | "--ci" | "--runInBand" | "--no-watch" | "--silent"
            )
        {
            return Err("the command already has options or file selectors with unknown selection semantics".into());
        }
        index += 1;
    }
    if !matched && tests.iter().any(|t| !is_js_test_path(&t.path)) {
        return Err(
            "an impacted test uses custom discovery; declare the suite's match globs".into(),
        );
    }
    let names = test_files(&call.cwd, tests)?;
    if names.is_empty() {
        return Ok(None);
    }
    let mut args = spec.args.clone();
    if call.npm_script && !args[call.args_at..].iter().any(|a| a == "--") {
        args.push("--".into());
    }
    match call.runner.name {
        "jest" => args.push("--runTestsByPath".into()),
        "bun" | "deno" | "playwright" => {}
        _ => return Err("unknown file selection strategy".into()),
    }
    if call.runner.name == "playwright" {
        args.extend(
            names
                .iter()
                .map(|path| regex_escape(path.trim_start_matches("./"))),
        );
    } else {
        args.extend(names.iter().cloned());
    }
    if call.runner.name == "bun" && !call.script && !own_names {
        let patterns: BTreeSet<_> = tests
            .iter()
            .flat_map(|t| t.filters.iter())
            .map(|name| regex_escape(name))
            .collect();
        if !patterns.is_empty() && tests.iter().all(|t| !t.filters.is_empty()) {
            args.extend([
                "-t".into(),
                patterns.into_iter().collect::<Vec<_>>().join("|"),
            ]);
        }
    }
    Ok(Some(Narrowed {
        args,
        names,
        how: "test file(s)".into(),
    }))
}

/// Configuration can redefine test discovery. Without explicit match globs, an opaque
/// project config is a reason to keep the original command.
fn custom_discovery(root: &Path, cwd: &str, runner: &str) -> bool {
    Path::new(cwd).ancestors().any(|dir| {
        fs::read_dir(root.join(dir))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                match runner {
                    "pytest"
                        if matches!(
                            name.as_ref(),
                            "pytest.ini" | "setup.cfg" | "tox.ini" | "pyproject.toml"
                        ) =>
                    {
                        fs::read_to_string(entry.path()).map_or(true, |text| {
                            ["python_files", "python_functions", "python_classes"]
                                .iter()
                                .any(|key| text.contains(key))
                        })
                    }
                    "vitest" => {
                        name.starts_with("vitest.workspace.")
                            || ((name.starts_with("vitest.config.")
                                || name.starts_with("vite.config."))
                                && file_changes_discovery(
                                    &entry.path(),
                                    &["include", "projects", "workspace", "root", "dir"],
                                ))
                    }
                    "jest" if name == "package.json" => fs::read_to_string(entry.path())
                        .ok()
                        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                        .and_then(|json| json.get("jest").cloned())
                        .is_some_and(|jest| {
                            JEST_DISCOVERY.iter().any(|key| jest.get(key).is_some())
                        }),
                    "jest" => {
                        name.starts_with("jest.config.")
                            && file_changes_discovery(&entry.path(), JEST_DISCOVERY)
                    }
                    "deno" => matches!(name.as_ref(), "deno.json" | "deno.jsonc"),
                    "playwright" => name.starts_with("playwright.config."),
                    "bun" => name == "bunfig.toml",
                    _ => false,
                }
            })
    })
}

const JEST_DISCOVERY: &[&str] = &[
    "testMatch",
    "testRegex",
    "projects",
    "rootDir",
    "roots",
    "preset",
];

fn file_changes_discovery(path: &Path, keys: &[&str]) -> bool {
    fs::read_to_string(path).map_or(true, |text| {
        text.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .any(|word| keys.contains(&word))
    })
}

fn template_selection(
    spec: &TestRunSpec,
    scope: &SuiteScope,
    tests: &[ImpactedTest],
    template: &NarrowTemplate,
    call: Option<&ToolCall>,
) -> Result<Narrowed, String> {
    if scope.matches.is_empty() {
        return Err("a configured narrowing template requires suite match globs".into());
    }
    let files = test_files(&scope.cwd, tests)?;
    if files.is_empty() {
        return Err("no impacted tests in the configured suite".into());
    }
    if call.is_some_and(|c| c.script) {
        return Err(
            "configured templates require an argv-forwarding wrapper or direct command".into(),
        );
    }
    let mut args = spec.args.clone();
    if template
        .names
        .iter()
        .filter(|a| a.starts_with('-'))
        .any(|flag| {
            args.iter().any(|arg| {
                arg == flag || arg.strip_prefix(flag).is_some_and(|s| s.starts_with('='))
            })
        })
    {
        return Err("the configured name filter is already present".into());
    }
    args.extend(files.iter().cloned());
    if tests.iter().all(|t| !t.filters.is_empty()) {
        let names: BTreeSet<_> = tests
            .iter()
            .flat_map(|t| t.filters.iter())
            .map(|n| regex_escape(n))
            .collect();
        let pattern = names.into_iter().collect::<Vec<_>>().join("|");
        args.extend(template.names.iter().map(|arg| {
            if arg == "{names_regex}" {
                pattern.clone()
            } else {
                arg.clone()
            }
        }));
    }
    Ok(Narrowed {
        args,
        names: files,
        how: "test file(s)".into(),
    })
}

#[cfg(test)]
pub(super) fn quint_test_call(spec: &TestRunSpec) -> Option<ModuleCall> {
    let call = tool_call(spec, None).ok().flatten()?;
    module_call(spec, &call)
}

fn module_call(spec: &TestRunSpec, call: &ToolCall) -> Option<ModuleCall> {
    let ext = call.runner.local_module_ext?;
    if call.script {
        return None;
    }
    let test_at = call.args_at + spec.args[call.args_at..].iter().position(|a| a == "test")?;
    let file = spec.args[test_at + 1..]
        .iter()
        .find(|arg| !arg.starts_with('-') && has_ext(arg, &[ext]))
        .cloned();
    Some(ModuleCall { test_at, file })
}

/// The FULL-command outcome of an `impacted_only` run that could not be narrowed.
pub(super) fn full_run(why: &str) -> ImpactRun {
    ImpactRun {
        tests: None,
        note: Some(format!("impacted_only: ran the FULL command: {why}")),
    }
}

/// A runner invocation that accepts one test module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModuleCall {
    /// Index in `spec.args` of the `test` subcommand (`0` when `quint` is the program itself).
    pub(super) test_at: usize,
    /// The input module: the first `*.qnt` argument after `test` (as written, e.g. `./m.qnt`).
    pub(super) file: Option<String>,
}

/// Narrow a `quint test <module>.qnt` command to the impacted `run` definitions of THAT module by
/// appending an anchored `--match ^(a|b)$`. `quint test` takes ONE input module, so impacted runs
/// of other modules never narrow it; with none in this module, a caller's own `--match` (a second
/// one would silently replace it) or no `.qnt` input, the FULL command runs (a sound superset) and
/// the note says why.
fn module_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    plan: &ImpactTestPlan,
) -> Result<Option<Narrowed>, String> {
    let parsed = module_call(spec, call).ok_or("cannot locate the test action")?;
    let key = call.runner.name;
    if spec
        .args
        .iter()
        .skip(parsed.test_at + 1)
        .any(|a| a == "--match" || a.starts_with("--match="))
    {
        return Err(format!("`{key} test` already selects runs with `--match`"));
    }
    let file = parsed
        .file
        .ok_or("the command names no `.qnt` input module")?;
    let module = join_rel(&call.cwd, &file)?;
    let tests: Vec<_> = plan.tests.iter().filter(|t| t.path == module).collect();
    if tests.iter().any(|test| test.filters.is_empty()) {
        return Err(format!(
            "cannot derive filters for every test in `{module}`"
        ));
    }
    let names: BTreeSet<_> = tests
        .into_iter()
        .flat_map(|t| t.filters.iter().cloned())
        .collect();
    if names.is_empty() {
        return Err(format!("no impacted `{key}` runs in `{module}`"));
    }
    let mut args = spec.args.clone();
    args.extend(runner_filter_args(key, &names));
    Ok(Some(Narrowed {
        args,
        names: names.into_iter().collect(),
        how: format!("run(s) of `{module}`"),
    }))
}

/// `<dir>/node_modules/.bin/quint` (relative to `root`) of the nearest ancestor `dir` of
/// `module` holding an installed Quint CLI under `root` (`models/commit.qnt` ->
/// `models/node_modules/.bin/quint`, then `node_modules/.bin/quint`). `None` for absolute or
/// `..` module paths.
fn local_runner_bin(root: &Path, module: &str, tool: &str) -> Option<String> {
    let module = module.trim_start_matches("./");
    if module.starts_with('/') || module.split('/').any(|s| s == "..") {
        return None;
    }
    Path::new(module).ancestors().skip(1).find_map(|dir| {
        let bin = dir.join("node_modules").join(".bin").join(tool);
        let candidates = if cfg!(windows) {
            vec![bin.with_extension("cmd"), bin.with_extension("exe")]
        } else {
            vec![bin]
        };
        candidates
            .into_iter()
            .find(|candidate| root.join(candidate).is_file())
            .and_then(|candidate| candidate.to_str().map(str::to_owned))
    })
}

/// `run_tests` of a `quint test <module>.qnt` command whose program is a bare `quint` missing
/// from `PATH`, or an `npx` / `bunx` / `pnpx` launch of it: Quint is normally a `devDependency`
/// of the models package (`models/node_modules/.bin/quint`), and `npx quint` at the sandbox root
/// resolves no local install (it would fetch an unrelated registry package). Such a command runs
/// the module's nearest installed `<dir>/node_modules/.bin/quint` ([`local_runner_bin`]) instead,
/// with the launcher arguments dropped. The sparse overlay mirrors that `node_modules` as ONE
/// symlink into `repo_root` (nothing copied, never written), so the relative program resolves
/// inside the sandbox. Every other command (and any run without `repo_root`) is unchanged.
pub(super) fn with_local_runner(mut spec: TestRunSpec, repo_root: Option<&Path>) -> TestRunSpec {
    let (Some(root), Some(invocation)) = (repo_root, tool_call(&spec, repo_root).ok().flatten())
    else {
        return spec;
    };
    let Some(call) = module_call(&spec, &invocation) else {
        return spec;
    };
    let tool = invocation.runner.name;
    let launched = matches!(
        exe_name(&spec.command),
        "npx" | "bunx" | "pnpx" | "npm" | "pnpm" | "yarn" | "bun"
    ) && call.test_at > 0;
    let missing =
        spec.command == tool && !program_resolves(tool, root, child_path_var(&spec).as_deref());
    if !launched && !missing {
        return spec;
    }
    let Some(bin) = call
        .file
        .as_deref()
        .and_then(|f| join_rel(&invocation.cwd, f).ok())
        .and_then(|f| local_runner_bin(root, &f, tool))
    else {
        return spec;
    };
    let cwd = &invocation.cwd;
    let Ok(relative) = Path::new(&bin).strip_prefix(cwd) else {
        return spec;
    };
    spec.cwd = (!cwd.is_empty()).then(|| cwd.clone());
    spec.command = relative.to_string_lossy().into_owned();
    spec.args = spec.args.split_off(call.test_at);
    spec
}

/// A narrowed `impacted_only` command: its new `args`, the selected test names (files, projects
/// or classes) and how to describe them in the note.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Narrowed {
    args: Vec<String>,
    names: Vec<String>,
    how: String,
}

/// Whether `path` has one of `exts` (ASCII case-insensitive, without the dot).
pub(super) fn is_js_source(path: &str) -> bool {
    has_ext(
        path,
        &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"],
    )
}

pub(super) fn has_ext(path: &str, exts: &[&str]) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// A recognized test tool inside a (possibly package-manager-wrapped) command.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolCall {
    runner: &'static Runner,
    /// Index in `spec.args` of the first argument the tool itself receives.
    args_at: usize,
    /// Directory the tool runs in, relative to `repo_root` (`""`: the root).
    cwd: String,
    /// `npm run <script>`: appended arguments need a `--` separator to reach the script.
    npm_script: bool,
    script: bool,
    /// Arguments a `package.json` script body itself passes the tool (empty when invoked
    /// directly): checked like the caller's own arguments before narrowing.
    script_args: Vec<String>,
}

/// File name of executable `path` without `.exe` / `.cmd` / `.bat`.
pub(super) fn exe_name(path: &str) -> &str {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    file.rsplit_once('.')
        .filter(|(_, ext)| {
            ["exe", "cmd", "bat"]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
        .map_or(file, |(base, _)| base)
}

/// `(value, tokens consumed)` when `args[i]` is one of `names` (`--flag v`, `--flag=v`, `-f v`).
pub(super) fn flag_value<'a>(
    args: &'a [String],
    i: usize,
    names: &[&str],
) -> Option<(&'a str, usize)> {
    let arg = args.get(i)?.as_str();
    for name in names {
        if arg == *name {
            return args.get(i + 1).map(|v| (v.as_str(), 2));
        }
        if let Some(v) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return Some((v, 1));
        }
    }
    None
}

/// `dir` joined to the package-relative `sub` (`""` = the repo root); refuses absolute paths and
/// `..`.
fn join_rel(dir: &str, sub: &str) -> Result<String, String> {
    let sub = sub.trim_start_matches("./").trim_end_matches('/');
    if sub.starts_with('/') || sub.contains(['\\', ':']) || sub.split('/').any(|s| s == "..") {
        return Err(format!("directory `{sub}` leaves the repository"));
    }
    Ok(match (dir.is_empty(), sub.is_empty() || sub == ".") {
        (_, true) => dir.to_string(),
        (true, false) => sub.to_string(),
        (false, false) => format!("{dir}/{sub}"),
    })
}

/// `package.json` `scripts[name]` of `cwd` (relative to `repo_root`).
fn package_script(repo_root: Option<&Path>, cwd: &str, name: &str) -> Option<String> {
    let text = fs::read_to_string(repo_root?.join(cwd).join("package.json")).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    json.get("scripts")?
        .get(name)?
        .as_str()
        .map(ToString::to_string)
}

/// Whether `value` may be appended as ONE argument: package-manager scripts and Nx
/// `run-commands` targets pass appended arguments through a shell, so only a conservative
/// character set is allowed, and never a leading `-` (it would be read as an option).
fn safe_arg(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '@' | '+' | '-'))
}

/// Default Vitest test-file names (`*.test.*` / `*.spec.*` with a JS / TS extension).
/// Vitest options taking a separate value (so it is never mistaken for a file filter).
const VITEST_VALUE_FLAGS: &[&str] = &[
    "-c",
    "--config",
    "-t",
    "--testNamePattern",
    "--project",
    "--reporter",
    "--outputFile",
    "--environment",
    "--pool",
    "--shard",
    "--mode",
    "--maxWorkers",
    "--minWorkers",
    "--testTimeout",
    "--hookTimeout",
    "--retry",
    "--bail",
];

/// Why Vitest arguments `args` cannot be narrowed by appending file filters (`None`: they can).
fn vitest_refusal(args: &[&str]) -> Option<String> {
    let mut i = 0;
    while let Some(arg) = args.get(i).copied() {
        if matches!(arg, "-r" | "--root" | "--dir")
            || arg.starts_with("--root=")
            || arg.starts_with("--dir=")
        {
            return Some(format!("`{arg}` moves the Vitest root"));
        }
        if arg == "--passWithNoTests" || arg.starts_with("--passWithNoTests=") {
            return Some(
                "`--passWithNoTests` would turn a filter matching nothing into a pass".into(),
            );
        }
        if VITEST_VALUE_FLAGS.contains(&arg) {
            i += 2;
            continue;
        }
        if matches!(
            arg,
            "related" | "watch" | "dev" | "bench" | "list" | "typecheck" | "init"
        ) {
            return Some(format!("`vitest {arg}` is not narrowed"));
        }
        if !arg.starts_with('-') && arg != "run" && arg != "--" {
            return Some(format!(
                "the command already selects `{arg}`; ran it as given"
            ));
        }
        i += 1;
    }
    None
}

/// Vitest: the impacted test files under the tool's working dir, appended
/// relative to it (Vitest keeps every test file whose path contains a filter: a superset).
fn vitest_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    plan: &ImpactTestPlan,
) -> Result<Option<Narrowed>, String> {
    let own = &spec.args[call.args_at.min(spec.args.len())..];
    // The script body's own vitest arguments, then the caller's.
    let given: Vec<&str> = call
        .script_args
        .iter()
        .chain(own)
        .map(String::as_str)
        .collect();
    if let Some(why) = vitest_refusal(&given) {
        return Err(why);
    }
    let mut files: BTreeSet<String> = BTreeSet::new();
    for t in &plan.tests {
        let Some(rel) = relative_to(&call.cwd, &t.path) else {
            continue;
        };
        if !safe_arg(rel) {
            return Err(format!("unsafe characters in test path `{}`", t.path));
        }
        files.insert(rel.to_string());
    }
    if files.is_empty() {
        return Ok(None);
    }
    let mut args = spec.args.clone();
    if call.npm_script && !own.iter().any(|a| a == "--") {
        args.push("--".to_string());
    }
    let names: Vec<String> = files.into_iter().collect();
    args.extend(names.iter().cloned());
    Ok(Some(Narrowed {
        args,
        names,
        how: "test file(s)".into(),
    }))
}

/// Nx project `(name, root dir)` owning `path`: the nearest `project.json` (its `name`), else
/// the nearest non-root `package.json` with a `name`.
fn nx_project_of(root: &Path, path: &str) -> Result<(String, String), String> {
    let mut dir = Path::new(path).parent();
    while let Some(d) = dir {
        let rel = d.to_string_lossy().replace('\\', "/");
        for (manifest, root_ok) in [("project.json", true), ("package.json", false)] {
            if rel.is_empty() && !root_ok {
                continue;
            }
            let Ok(text) = fs::read_to_string(root.join(d).join(manifest)) else {
                continue;
            };
            let json: Value = serde_json::from_str(&text)
                .map_err(|e| format!("{rel}/{manifest} is not JSON: {e}"))?;
            if let Some(name) = json.get("name").and_then(Value::as_str) {
                return Ok((name.to_string(), rel));
            }
            if manifest == "project.json" {
                return Err(format!("`{rel}/project.json` has no `name`"));
            }
        }
        dir = d.parent();
    }
    Err(format!("no Nx project owns `{path}`"))
}

/// Nx options of `nx affected` that only drive its git diff (dropped by the rewrite).
const NX_AFFECTED_ONLY: &[&str] = &["--base", "--head", "--files"];

/// Nx: impacted projects (`affected` -> `run-many --projects`, `run-many` gets `--projects`) or,
/// for one project (`run <p>:<target>` / `<target> <p>`), its impacted test files after `--`.
fn nx_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    plan: &ImpactTestPlan,
    repo_root: Option<&Path>,
) -> Result<Option<Narrowed>, String> {
    let root = repo_root.ok_or("no repo_root to read the Nx workspace from")?;
    if !root.join(&call.cwd).join("nx.json").is_file() {
        return Err("no `nx.json` in the Nx working directory".into());
    }
    if !call.cwd.is_empty() {
        return Err("Nx must run from the repository root".into());
    }
    // Project -> its root and impacted test files (relative to the project root).
    let mut projects: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for t in &plan.tests {
        let (name, dir) = nx_project_of(root, &t.path)?;
        if !safe_arg(&name) {
            return Err(format!("unsafe characters in Nx project name `{name}`"));
        }
        let rel = if dir.is_empty() {
            t.path.clone()
        } else {
            t.path
                .strip_prefix(&format!("{dir}/"))
                .unwrap_or(&t.path)
                .to_string()
        };
        let entry = projects
            .entry(name)
            .or_insert_with(|| (dir, BTreeSet::new()));
        entry.1.insert(rel);
    }
    if projects.is_empty() {
        return Ok(None);
    }
    let prefix = &spec.args[..call.args_at.min(spec.args.len())];
    let own = &spec.args[call.args_at.min(spec.args.len())..];
    let Some(sub_at) = own.iter().position(|a| !a.starts_with('-')) else {
        return Err("no Nx command".into());
    };
    let sub = own[sub_at].as_str();
    let rebuild = |tail: Vec<String>| -> Vec<String> {
        prefix
            .iter()
            .chain(own[..sub_at].iter())
            .cloned()
            .chain(tail)
            .collect()
    };
    let rest = &own[sub_at + 1..];
    if sub == "affected" || sub.starts_with("affected:") || sub == "run-many" {
        let mut tail = vec!["run-many".to_string()];
        if let Some(target) = sub.strip_prefix("affected:") {
            tail.extend(["-t".to_string(), target.to_string()]);
        }
        let mut targets: Vec<&str> = sub.strip_prefix("affected:").into_iter().collect();
        let mut wanted: Option<BTreeSet<String>> = None;
        let mut i = 0;
        while i < rest.len() {
            if let Some((list, used)) = flag_value(rest, i, &["--targets", "--target", "-t"]) {
                targets.extend(list.split(',').map(str::trim));
                tail.extend(rest[i..i + used].iter().cloned());
                i += used;
            } else if let Some((list, used)) = flag_value(rest, i, &["--projects", "-p"]) {
                wanted = Some(list.split(',').map(str::trim).map(String::from).collect());
                i += used;
            } else if let Some((_, used)) = flag_value(rest, i, NX_AFFECTED_ONLY) {
                i += used;
            } else if matches!(rest[i].as_str(), "--all" | "--uncommitted" | "--untracked") {
                i += 1;
            } else {
                tail.push(rest[i].clone());
                i += 1;
            }
        }
        // Other targets (build, lint, e2e) must still run for every affected project.
        if targets != ["test"] {
            return Err(format!(
                "target(s) `{}` are not exactly `test`",
                targets.join(",")
            ));
        }
        let names: Vec<String> = projects
            .keys()
            .filter(|p| wanted.as_ref().is_none_or(|w| w.contains(*p)))
            .cloned()
            .collect();
        if names.is_empty() {
            return Ok(None);
        }
        tail.push(format!("--projects={}", names.join(",")));
        let how = if sub == "run-many" {
            "project(s)"
        } else {
            "project(s) (`nx affected` rewritten to `nx run-many`: the sandbox has no `.git` to diff)"
        };
        return Ok(Some(Narrowed {
            args: rebuild(tail),
            names,
            how: how.into(),
        }));
    }
    let split = |s: &str| {
        let mut parts = s.split(':').map(ToString::to_string);
        (parts.next(), parts.next())
    };
    let (project, target) = if sub == "run" {
        rest.first().map(String::as_str).map_or((None, None), split)
    } else if sub.contains(':') {
        split(sub)
    } else {
        (
            rest.iter().find(|a| !a.starts_with('-')).cloned(),
            Some(sub.to_string()),
        )
    };
    if target.as_deref() != Some("test") {
        return Err(format!(
            "target `{}` is not `test`",
            target.unwrap_or_default()
        ));
    }
    let Some(project) = project else {
        return Err(format!("unsupported Nx command `{sub}`"));
    };
    let Some((_, files)) = projects.get(&project) else {
        return Ok(None);
    };
    if let Some(bad) = files.iter().find(|f| !safe_arg(f)) {
        return Err(format!("unsafe characters in test path `{bad}`"));
    }
    let mut args = spec.args.clone();
    if !own.iter().any(|a| a == "--") {
        args.push("--".to_string());
    }
    let names: Vec<String> = files.iter().cloned().collect();
    args.extend(names.iter().cloned());
    Ok(Some(Narrowed {
        args,
        names,
        how: "test file(s)".into(),
    }))
}

/// Whether `s` is a Swift / Java / Kotlin identifier (ASCII).
fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `(class, method)` of an impacted test symbol: a class / struct is `(name, None)`; a method
/// is `(Class, Some(method))` only when its name is qualified (`Class.method` / `Class::method`
/// / `Class/method`). An unqualified method's class is NOT guessed from its file name.
fn test_class_of(t: &ImpactedTest) -> Option<(String, Option<String>)> {
    let name = t.name.as_str();
    if matches!(t.kind.as_str(), "class" | "struct" | "object") {
        return is_ident(name).then(|| (name.to_string(), None));
    }
    let (class, method) = name
        .rsplit_once("::")
        .or_else(|| name.rsplit_once('.'))
        .or_else(|| name.rsplit_once('/'))?;
    let class = class.rsplit(['.', ':', '/']).next().unwrap_or(class);
    (is_ident(class) && is_ident(method)).then(|| (class.to_string(), Some(method.to_string())))
}

/// `xcodebuild test`: one `-only-testing:<Target>/<Class>[/<method>]` per impacted Swift /
/// Objective-C test; `<Target>` is the nearest enclosing `*Tests` directory.
fn xcode_selection(spec: &TestRunSpec, plan: &ImpactTestPlan) -> Result<Option<Narrowed>, String> {
    if !spec
        .args
        .iter()
        .any(|a| a == "test" || a == "test-without-building")
    {
        return Err("no `test` / `test-without-building` action".into());
    }
    if spec.args.iter().any(|a| a.starts_with("-only-testing")) {
        return Err("the command already selects tests with -only-testing; ran it as given".into());
    }
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for t in &plan.tests {
        if !has_ext(&t.path, &["swift", "m", "mm"]) {
            continue;
        }
        let target = t
            .path
            .split('/')
            .rev()
            .skip(1)
            .find(|d| d.ends_with("Tests") && is_ident(d))
            .ok_or_else(|| format!("no `*Tests` target directory above `{}`", t.path))?;
        let (class, method) = test_class_of(t).ok_or_else(|| {
            format!(
                "cannot derive the XCTest class of `{}` in `{}`",
                t.name, t.path
            )
        })?;
        ids.insert(match method {
            Some(m) => format!("{target}/{class}/{m}"),
            None => format!("{target}/{class}"),
        });
    }
    if ids.is_empty() {
        return Ok(None);
    }
    let mut args = spec.args.clone();
    args.extend(ids.iter().map(|id| format!("-only-testing:{id}")));
    Ok(Some(Narrowed {
        args,
        names: ids.into_iter().collect(),
        how: "test class(es) / method(s)".into(),
    }))
}

/// Gradle project path (`:`, `:app`, `:libs:core`) and fully-qualified test class of the JVM
/// test file `path` (`<module>/src/<sourceSet>/<java|kotlin|groovy|scala>/<pkg>/<File>`).
fn gradle_test_of(t: &ImpactedTest, repo_root: Option<&Path>) -> Result<(String, String), String> {
    let path = t.path.as_str();
    let (module, in_src) = if let Some(rest) = path.strip_prefix("src/") {
        ("", rest)
    } else {
        let at = path
            .find("/src/")
            .ok_or_else(|| format!("`{path}` is not under a Gradle `src/` dir"))?;
        (&path[..at], &path[at + 5..])
    };
    let mut parts = in_src.splitn(3, '/');
    let (_set, lang, file) = (parts.next(), parts.next(), parts.next());
    let (Some(lang), Some(file)) = (lang, file) else {
        return Err(format!(
            "`{path}` is not under `src/<sourceSet>/<language>/`"
        ));
    };
    if !matches!(lang, "java" | "kotlin" | "groovy" | "scala") {
        return Err(format!("`{path}` is not under a JVM source root"));
    }
    let (pkg_path, file_name) = file.rsplit_once('/').unwrap_or(("", file));
    let stem = file_name.split('.').next().unwrap_or(file_name);
    let class = match test_class_of(t) {
        Some((class, _)) => class,
        // Java requires a public top-level class to match its file name.
        None if has_ext(path, &["java"]) && is_ident(stem) => stem.to_string(),
        None => {
            return Err(format!(
                "cannot derive the test class of `{}` in `{path}`",
                t.name
            ));
        }
    };
    if !pkg_path
        .split('/')
        .all(|p| pkg_path.is_empty() || is_ident(p))
    {
        return Err(format!("`{path}` has a non-identifier package directory"));
    }
    let fqcn = if pkg_path.is_empty() {
        class
    } else {
        format!("{}.{class}", pkg_path.replace('/', "."))
    };
    if let Some(root) = repo_root {
        let dir = root.join(module);
        if !dir.join("build.gradle").is_file() && !dir.join("build.gradle.kts").is_file() {
            return Err(format!("no build.gradle(.kts) in `{module}` for `{path}`"));
        }
    }
    if !module
        .split('/')
        .all(|s| module.is_empty() || (safe_arg(s) && !s.contains('.')))
    {
        return Err(format!("unsupported Gradle module dir `{module}`"));
    }
    let project = if module.is_empty() {
        String::new()
    } else {
        format!(":{}", module.replace('/', ":"))
    };
    Ok((project, fqcn))
}

/// Gradle: exactly one `test` task (`test` -> one `<project>:test --tests <fqcn>...` group per
/// project owning an impacted JVM test; `:p:test` keeps only that project's classes).
fn gradle_selection(
    spec: &TestRunSpec,
    plan: &ImpactTestPlan,
    repo_root: Option<&Path>,
) -> Result<Option<Narrowed>, String> {
    if spec
        .args
        .iter()
        .any(|a| a == "--tests" || a.starts_with("--tests="))
    {
        return Err("the command already selects tests with --tests; ran it as given".into());
    }
    let tasks: Vec<usize> = spec
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "test" || (a.ends_with(":test") && !a.starts_with('-')))
        .map(|(i, _)| i)
        .collect();
    let [task_at] = tasks[..] else {
        return Err(format!(
            "expected exactly one `test` task, found {}",
            tasks.len()
        ));
    };
    let mut by_project: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in &plan.tests {
        if !has_ext(&t.path, &["java", "kt", "groovy", "scala"]) {
            continue;
        }
        let (project, fqcn) = gradle_test_of(t, repo_root)?;
        by_project.entry(project).or_default().insert(fqcn);
    }
    let task = spec.args[task_at].as_str();
    if let Some(project) = task.strip_suffix(":test").filter(|_| task != "test") {
        by_project.retain(|p, _| p == project);
    }
    if by_project.is_empty() {
        return Ok(None);
    }
    let mut group: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for (project, classes) in &by_project {
        group.push(if task == "test" {
            format!("{project}:test")
        } else {
            task.to_string()
        });
        for fqcn in classes {
            group.extend(["--tests".to_string(), fqcn.clone()]);
            names.push(fqcn.clone());
        }
    }
    let mut args: Vec<String> = spec.args[..task_at].to_vec();
    args.extend(group);
    args.extend(spec.args[task_at + 1..].iter().cloned());
    Ok(Some(Narrowed {
        args,
        names,
        how: "test class(es)".into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::{apply_impact_plan, apply_in_suite, test_runner_kind};
    use crate::repo_config::{LocalConfig, RepoConfig};
    use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
    use crate::test_runner::{ScratchDir, TestRunSpec};
    use std::fs;

    fn spec(command: &str, args: &[&str]) -> TestRunSpec {
        TestRunSpec::new(
            command,
            args.iter().map(|arg| (*arg).into()).collect(),
            None,
            None,
        )
    }

    fn test(path: &str, runner: &str, name: &str) -> ImpactedTest {
        ImpactedTest {
            path: path.into(),
            runner: runner.into(),
            name: name.into(),
            filters: vec![name.into()],
            symbol_id: name.into(),
            container_id: path.into(),
            kind: "test".into(),
            language: String::new(),
            depth: 1,
        }
    }

    #[test]
    fn launcher_parser_locates_the_runner_under_nested_wrappers() {
        for (program, args, expected) in [
            (
                "env.exe",
                &["CI=1", "uv", "run", "py.exe", "-m", "pytest"][..],
                "pytest",
            ),
            ("poetry", &["run", "pytest"][..], "pytest"),
            ("hatch", &["run", "pytest"][..], "pytest"),
            (
                "npx.cmd",
                &["--yes", "playwright", "test"][..],
                "playwright",
            ),
            ("pnpm.cmd", &["exec", "jest"][..], "jest"),
            ("bun.exe", &["x", "vitest", "run"][..], "vitest"),
            ("cargo.exe", &["+stable", "--locked", "t"][..], "cargo"),
            ("vendor\\bin\\phpunit.bat", &[][..], "phpunit"),
        ] {
            assert_eq!(test_runner_kind(&spec(program, args)), Some(expected));
        }
    }

    #[test]
    fn pytest_intersects_the_callers_keyword_expression_with_impact() {
        let plan = ImpactTestPlan {
            tests: vec![test("backend/tests.py", "pytest", "test_happy")],
            ..ImpactTestPlan::default()
        };
        let (narrowed, impact) =
            apply_impact_plan(spec("uv", &["run", "pytest", "-k", "not slow"]), &plan);
        assert_eq!(
            narrowed.args,
            ["run", "pytest", "-k", "(not slow) and (test_happy)"]
        );
        assert!(impact.tests.is_some());
    }

    #[test]
    fn suite_resolves_the_package_script_in_its_cwd_and_scopes_test_files() {
        let root = ScratchDir::create().unwrap();
        let root = root.path();
        fs::create_dir(root.join("frontend")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"eslint"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("frontend/package.json"),
            r#"{"scripts":{"test":"vitest run"}}"#,
        )
        .unwrap();
        let config = RepoConfig::parse(
            r#"
            [tests.web]
            command = ["npm", "test"]
            cwd = "frontend"
            match = ["frontend/unit/**/*.ts"]
        "#,
        )
        .unwrap();
        let suite = config.resolve_suite("web", None).unwrap();
        let mut command = spec("npm", &["test"]);
        command.cwd.clone_from(&suite.cwd);
        let plan = ImpactTestPlan {
            tests: vec![
                test("frontend/unit/custom.ts", "node", "kept"),
                test("frontend/e2e/browser.spec.ts", "node", "excluded"),
                test("other/unit/custom.ts", "node", "elsewhere"),
            ],
            ..ImpactTestPlan::default()
        };
        let (narrowed, impact) = apply_in_suite(command, &plan, Some(root), Some(&suite));
        assert_eq!(
            narrowed.args,
            ["test", "--", "unit/custom.ts"],
            "{impact:?}"
        );
    }

    #[test]
    fn local_config_can_replace_the_suite_runner_and_argument_template() {
        let config = RepoConfig::parse(
            r#"
            [tests.unit]
            command = ["wrapper"]
            match = ["test/**/*.ts"]
            runner = "vitest"
            narrow = { files = "{files}", names = ["-t", "{names_regex}"] }
        "#,
        )
        .unwrap();
        let local = LocalConfig::parse(
            r#"
            [tests.unit]
            runner = "bun"
            narrow = { files = "{files}", names = ["--name", "{names_regex}"] }
        "#,
        )
        .unwrap();
        let suite = config.resolve_suite("unit", Some(&local)).unwrap();
        assert_eq!(suite.runner.as_deref(), Some("bun"));
        let plan = ImpactTestPlan {
            tests: vec![test("test/math.ts", "node", "add (fast)")],
            ..ImpactTestPlan::default()
        };
        let (narrowed, impact) = apply_in_suite(spec("wrapper", &[]), &plan, None, Some(&suite));
        assert_eq!(narrowed.args, ["./test/math.ts", "--name", r"add \(fast\)"]);
        assert!(impact.tests.is_some());
    }

    #[test]
    fn bun_keeps_an_existing_name_filter_while_narrowing_files() {
        let plan = ImpactTestPlan {
            tests: vec![test("src/math.test.ts", "node", "2+2")],
            ..ImpactTestPlan::default()
        };
        let (narrowed, impact) = apply_impact_plan(spec("bun", &["test", "-t", "fast"]), &plan);
        assert_eq!(narrowed.args, ["test", "-t", "fast", "./src/math.test.ts"]);
        assert!(impact.tests.is_some());
    }

    #[test]
    fn phpunit_intersection_matches_a_namespaced_test_after_the_prefix() {
        let plan = ImpactTestPlan {
            tests: vec![test(
                "tests/Unit/FooTest.php",
                "phpunit",
                r"Tests\Unit\FooTest::testBar",
            )],
            ..ImpactTestPlan::default()
        };
        let (narrowed, _) = apply_impact_plan(spec("phpunit", &["--filter", "Unit"]), &plan);
        assert_eq!(
            narrowed.args,
            [
                "--filter",
                r"/^(?=.*Unit).*(?:Tests\\Unit\\FooTest::testBar)/i"
            ]
        );
    }

    #[test]
    fn name_filters_keep_impacted_tests_outside_suite_cwd_and_match() {
        let config = RepoConfig::parse(
            r#"
            [tests.workspace]
            command = ["cargo", "test", "--workspace", "--", "--test-threads", "1"]
            cwd = "crates/x"
            match = ["crates/x/**/*.rs"]
        "#,
        )
        .unwrap();
        let suite = config.resolve_suite("workspace", None).unwrap();
        let mut command = spec(
            "cargo",
            &["test", "--workspace", "--", "--test-threads", "1"],
        );
        command.cwd.clone_from(&suite.cwd);
        let plan = ImpactTestPlan {
            tests: vec![
                test("crates/x/src/lib.rs", "cargo", "test_x"),
                test("crates/y/src/lib.rs", "cargo", "test_y"),
            ],
            ..ImpactTestPlan::default()
        };
        let (result, impact) = apply_in_suite(command, &plan, None, Some(&suite));
        assert_eq!(
            result.args,
            [
                "test",
                "--workspace",
                "--",
                "--test-threads",
                "1",
                "test_x",
                "test_y"
            ],
            "{impact:?}"
        );

        let mut pytest = spec("pytest", &["../shared/tests"]);
        pytest.cwd = Some("app".into());
        let plan = ImpactTestPlan {
            tests: vec![test("shared/tests/test_common.py", "pytest", "test_common")],
            ..ImpactTestPlan::default()
        };
        let (result, impact) = apply_impact_plan(pytest, &plan);
        assert_eq!(
            result.args,
            ["../shared/tests", "-k", "test_common"],
            "{impact:?}"
        );
    }

    #[test]
    fn configured_bun_isolate_suite_narrows() {
        let config = RepoConfig::parse(
            r#"
            [tests.frontend]
            command = ["bun", "test", "--isolate"]
        "#,
        )
        .unwrap();
        let suite = config.resolve_suite("frontend", None).unwrap();
        let plan = ImpactTestPlan {
            tests: vec![test("src/math_spec.ts", "node", "adds")],
            ..ImpactTestPlan::default()
        };
        let (narrowed, impact) = apply_in_suite(
            spec("bun", &["test", "--isolate"]),
            &plan,
            None,
            Some(&suite),
        );
        assert_eq!(
            narrowed.args,
            ["test", "--isolate", "./src/math_spec.ts", "-t", "adds"],
            "{impact:?}"
        );
    }

    #[test]
    fn jest_deno_and_playwright_use_their_own_file_arguments() {
        for (runner, file, expected) in [
            (
                "jest",
                "qa/spec.js",
                &["--runTestsByPath", "./qa/spec.js"][..],
            ),
            ("deno", "qa/test.ts", &["test", "./qa/test.ts"]),
            ("playwright", "qa/a.spec.ts", &["test", r"qa\/a\.spec\.ts"]),
        ] {
            let plan = ImpactTestPlan {
                tests: vec![test(file, "node", "works")],
                ..ImpactTestPlan::default()
            };
            let args = if runner == "jest" {
                &[][..]
            } else {
                &["test"][..]
            };
            let (narrowed, impact) = apply_impact_plan(spec(runner, args), &plan);
            assert_eq!(narrowed.args, expected, "{impact:?}");
        }
    }

    #[test]
    fn discovery_overrides_fall_back_and_standard_vitest_config_still_narrows() {
        let fixture = ScratchDir::create().unwrap();
        let root = fixture.path();
        let plan = ImpactTestPlan {
            tests: vec![test("qa/a.test.ts", "node", "works")],
            ..ImpactTestPlan::default()
        };
        let run = |command| apply_in_suite(spec(command, &[]), &plan, Some(root), None).1;
        let config = root.join("vite.config.ts");
        fs::write(&config, "export default { test: { globals: true } }").unwrap();
        assert!(run("vitest").tests.is_some());
        fs::write(
            &config,
            "export default { test: { include: ['qa/**/*.ts'] } }",
        )
        .unwrap();
        assert!(
            run("vitest")
                .note
                .unwrap()
                .contains("change test discovery")
        );
        fs::write(
            root.join("jest.config.js"),
            "module.exports = { testMatch: ['qa/**'] }",
        )
        .unwrap();
        assert!(run("jest").note.unwrap().contains("change test discovery"));
        fs::write(
            root.join("pytest.ini"),
            "[pytest]\npython_files = specs_*.py",
        )
        .unwrap();
        assert!(
            run("pytest")
                .note
                .unwrap()
                .contains("change test discovery")
        );
    }

    #[test]
    fn package_scripts_can_invoke_a_runner_through_pnpm_or_yarn() {
        let fixture = ScratchDir::create().unwrap();
        let root = fixture.path();
        let plan = ImpactTestPlan {
            tests: vec![test("qa/a.test.ts", "node", "works")],
            ..ImpactTestPlan::default()
        };
        for manager in ["pnpm", "yarn"] {
            fs::write(
                root.join("package.json"),
                format!(r#"{{"scripts":{{"test":"{manager} vitest"}}}}"#),
            )
            .unwrap();
            let (result, impact) = apply_in_suite(spec("npm", &["test"]), &plan, Some(root), None);
            assert_eq!(result.args, ["test", "--", "qa/a.test.ts"], "{impact:?}");
        }
    }

    #[test]
    fn unknown_runner_names_are_rejected_in_committed_and_local_config() {
        let config = r#"[tests.unit]
            command = ["wrapper"]
            runner = "typo"
            narrow = { files = "{files}" }
        "#;
        assert!(RepoConfig::parse(config).is_err());
        assert!(LocalConfig::parse(config).is_err());
    }

    #[test]
    fn bun_selects_files_and_escapes_test_names() {
        let plan = ImpactTestPlan {
            tests: vec![test("src/math.test.ts", "node", "2+2")],
            ..ImpactTestPlan::default()
        };
        let (narrowed, impact) = apply_impact_plan(spec("bun", &["test"]), &plan);
        assert_eq!(narrowed.args, ["test", "./src/math.test.ts", "-t", r"2\+2"]);
        assert!(impact.tests.is_some());
    }
}
