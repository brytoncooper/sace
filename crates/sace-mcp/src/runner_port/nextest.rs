//! cargo-nextest: `cargo nextest run` narrowed to the impacted Rust tests with ONE anchored
//! `-E 'test(/^(.*::)?(a|b)$/)'` filterset, and (with a repo root) `--workspace` replaced by the
//! `-p <pkg>` packages that own them, so Cargo never builds or links untouched workspace crates.
//!
//! A narrowed run that matches no test FAILS (nextest's `--no-tests=fail` default): a filter
//! naming tests that do not exist must never pass silently. The one legitimate empty run — every
//! impacted test is excluded by the profile's `default-filter` (benchmarks the full command skips
//! too) — is recognized by evaluating that filter and is the only case given `--no-tests=warn`.
//! Above [`MAX_FILTER_TESTS`] names or [`MAX_FILTER_BYTES`] bytes the filterset is replaced by the
//! `-p <pkg>` packages alone, so argv (32 KiB on Windows) and regex limits never break a run.
use super::{Narrowed, RunnerBackend, ToolCall, flag_value, names::Cargo, normalized_tool};
use crate::cargo_manifest::CargoManifest;
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::{ImpactTestPlan, ImpactedTest, runner_filter_args};
use crate::test_runner::TestRunSpec;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

pub(super) struct CargoNextest;

/// Most impacted test names one `-E` filterset carries; above it the run is scoped to packages.
pub(crate) const MAX_FILTER_TESTS: usize = 200;

/// Most bytes of the `-E` filterset argument; above it the run is scoped to packages.
pub(crate) const MAX_FILTER_BYTES: usize = 8 * 1024;

/// The nextest file every profile (and its `default-filter`) is read from.
const NEXTEST_CONFIG: &str = ".config/nextest.toml";

/// `cargo nextest run` / `cargo-nextest` options taking a separate value (`--opt <value>`).
const VALUE_OPTIONS: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--bin",
    "--test",
    "--example",
    "--bench",
    "-F",
    "--features",
    "--target",
    "--target-dir",
    "--manifest-path",
    "-P",
    "--profile",
    "--cargo-profile",
    "-j",
    "--jobs",
    "--build-jobs",
    "--test-threads",
    "--threads",
    "--retries",
    "--partition",
    "--run-ignored",
    "--platform-filter",
    "--color",
    "--config",
    "--config-file",
    "--tool-config-file",
    "--message-format",
    "--message-format-version",
    "--failure-output",
    "--success-output",
    "--status-level",
    "--final-status-level",
    "--show-progress",
    "--max-fail",
    "--archive-file",
    "--archive-format",
    "--extract-to",
    "--workspace-remap",
    "--binaries-metadata",
    "--cargo-metadata",
    "--target-dir-remap",
    "--stress-count",
    "--stress-duration",
    "--no-tests",
    "-Z",
    "-E",
    "--filterset",
    "--filter-expr",
];

/// Options that already select packages or targets: `--workspace` is then not replaced.
const TARGET_SELECTION: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--bin",
    "--bins",
    "--test",
    "--tests",
    "--example",
    "--examples",
    "--bench",
    "--benches",
    "--lib",
    "--all-targets",
    "--manifest-path",
];

impl RunnerBackend for CargoNextest {
    fn name(&self) -> &'static str {
        "nextest"
    }

    fn programs(&self) -> &'static [&'static str] {
        &["cargo", "cargo-nextest"]
    }

    fn action(&self) -> &'static [&'static str] {
        &["run", "r"]
    }

    /// Rust tests are classified for the `cargo` convention; nextest runs the same tests.
    fn owner(&self) -> &'static str {
        "cargo"
    }

    /// `cargo nextest run|r`, `cargo-nextest nextest run|r` or `cargo-nextest run|r`.
    fn recognizes(&self, command: &str, args: &[String]) -> bool {
        action_at(command, args).is_some()
    }

    fn global_input(&self, path: &str, file: &str) -> bool {
        Cargo.global_input(path, file)
            || path == NEXTEST_CONFIG
            || path.ends_with(&format!("/{NEXTEST_CONFIG}"))
    }

    fn selects_by_name(&self) -> bool {
        true
    }

    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::cargo(root, true)
    }

    fn narrow(
        &self,
        spec: &TestRunSpec,
        call: &ToolCall,
        plan: &ImpactTestPlan,
        root: Option<&Path>,
        _matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        filterset_selection(spec, call, &plan.tests, root)
    }
}

/// Index (in the tool's own `args`) of the `run` / `r` action of a nextest invocation.
fn action_at(command: &str, args: &[String]) -> Option<usize> {
    let mut words = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| !arg.starts_with(['-', '+']));
    let (first_at, first) = words.next()?;
    let (at, action) = match (command, first.as_str()) {
        ("cargo" | "cargo-nextest", "nextest") => words.next()?,
        ("cargo-nextest", _) => (first_at, first),
        _ => return None,
    };
    matches!(action.as_str(), "run" | "r").then_some(at)
}

/// Index in `spec.args` of the `run` / `r` action of the nextest invocation `call`.
fn run_action(spec: &TestRunSpec, call: &ToolCall) -> Option<usize> {
    let program = match call.args_at {
        0 => spec.command.as_str(),
        at => spec.args.get(at - 1)?.as_str(),
    };
    action_at(normalized_tool(program), &spec.args[call.args_at..]).map(|i| call.args_at + i)
}

/// `spec` narrowed to the impacted tests with one `-E` filterset and, when every impacted test
/// maps to a Cargo package under `root`, `--workspace` replaced by those packages.
fn filterset_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    tests: &[ImpactedTest],
    root: Option<&Path>,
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
    if call.script {
        return Err("cannot forward a nextest filterset safely through the package script".into());
    }
    let start = run_action(spec, call).ok_or("cannot locate the `nextest run` action")? + 1;
    let separator = spec.args[start..]
        .iter()
        .position(|a| a == "--")
        .map(|i| start + i);
    let end = separator.unwrap_or(spec.args.len());
    let run = &spec.args[start..end];
    check_no_selection(run)?;
    if let Some(at) = separator {
        check_harness_args(&spec.args[at + 1..])?;
    }
    let packages = root.and_then(|root| owning_packages(root, tests));
    let filter = runner_filter_args("nextest", &names);
    if names.len() > MAX_FILTER_TESTS
        || filter.iter().map(String::len).sum::<usize>() > MAX_FILTER_BYTES
    {
        // One giant filterset can overflow argv (Windows) or nextest's regex limits: run the
        // owning packages whole instead, or the full command when they are unknown.
        let scoped = packages
            .as_ref()
            .and_then(|packages| {
                Some((
                    packages,
                    replace_workspace(&spec.args, start, end, packages)?,
                ))
            })
            .ok_or_else(|| {
                format!(
                    "{} impacted tests exceed one nextest filterset ({MAX_FILTER_TESTS} names / \
                     {MAX_FILTER_BYTES} bytes) and their packages cannot replace `--workspace`",
                    names.len()
                )
            })?;
        return Ok(Some(Narrowed {
            how: format!(
                "packages ({} package(s); {} impacted tests exceed one filterset)",
                scoped.0.len(),
                names.len()
            ),
            args: scoped.1,
            names: names.into_iter().collect(),
        }));
    }
    let mut args = spec.args.clone();
    let mut filter = filter;
    let mut how = "test filterset".to_string();
    let explicit_no_tests = run
        .iter()
        .any(|a| a == "--no-tests" || a.starts_with("--no-tests="));
    let workspace = root.map(|root| root.join(&call.cwd));
    if let Some(default) = workspace.and_then(|dir| DefaultFilter::of_profile(&dir, run)) {
        let kept: BTreeSet<String> = names
            .iter()
            .filter(|n| !default.excludes(n))
            .cloned()
            .collect();
        if kept.is_empty() {
            // Every impacted test is one the profile never runs (benchmarks): the full
            // command would not run them either, so an empty run is the honest answer.
            if !explicit_no_tests {
                filter.insert(0, "--no-tests=warn".into());
            }
            how = format!(
                "test filterset (all excluded by the `{}` profile's default-filter)",
                default.profile
            );
        } else if kept.len() < names.len() {
            filter = runner_filter_args("nextest", &kept);
            how = format!(
                "test filterset ({} excluded by the `{}` profile's default-filter)",
                names.len() - kept.len(),
                default.profile
            );
        }
    }
    args.splice(end..end, filter);
    if let Some(packages) = packages
        && let Some(scoped) = replace_workspace(&args, start, end, &packages)
    {
        how = format!("{how} in {} package(s)", packages.len());
        args = scoped;
    }
    Ok(Some(Narrowed {
        args,
        names: names.into_iter().collect(),
        how,
    }))
}

/// The `default-filter` of the nextest profile a `nextest run` (its `run` arguments) uses, when
/// it is a negated name filter SACE can evaluate: `not test(M)` / `not (test(M) | …)`, where each
/// `M` is a substring, `~substring` or an unanchored-at-start `/regex/` (evaluated against the
/// bare test name, of which nextest's full `module::name` only adds a prefix). Any other filter
/// (package / binary / kind predicates, `=exact`, `^` anchors, globs, unsupported regex syntax)
/// is opaque: nothing is assumed excluded, so an empty narrowed run still fails.
struct DefaultFilter {
    profile: String,
    /// Any of these matching a test name excludes the test.
    excluded: Vec<NameMatcher>,
}

enum NameMatcher {
    Contains(String),
    Regex(Vec<mini_regex::Node>),
}

impl DefaultFilter {
    fn of_profile(workspace: &Path, run: &[String]) -> Option<Self> {
        let mut profile = "default".to_owned();
        let mut i = 0;
        while let Some(arg) = run.get(i) {
            if arg == "--config-file" || arg.starts_with("--config-file=") {
                return None;
            }
            if let Some((value, used)) = flag_value(run, i, &["-P", "--profile"]) {
                value.clone_into(&mut profile);
                i += used;
                continue;
            }
            i += 1;
        }
        let text = fs::read_to_string(workspace.join(NEXTEST_CONFIG)).ok()?;
        let config: toml::Table = text.parse().ok()?;
        let profiles = config.get("profile")?.as_table()?;
        // Walk the `inherits` chain (`profile` -> `inherits` -> ... -> `default`) with a cycle
        // bound so inherited profiles never silently fall back to `default` and skip real tests.
        let mut current = profile.as_str();
        let mut seen = BTreeSet::new();
        let mut filter = None;
        while seen.insert(current) {
            if let Some(table) = profiles.get(current).and_then(toml::Value::as_table) {
                if let Some(df) = table.get("default-filter") {
                    filter = df.as_str();
                    break;
                }
                if let Some(parent) = table.get("inherits").and_then(toml::Value::as_str) {
                    current = parent;
                    continue;
                }
            }
            if current != "default" {
                current = "default";
                continue;
            }
            break;
        }
        let filter = filter?;
        Some(Self {
            excluded: parse_negated_names(filter)?,
            profile,
        })
    }

    fn excludes(&self, name: &str) -> bool {
        self.excluded.iter().any(|m| match m {
            NameMatcher::Contains(text) => name.contains(text.as_str()),
            NameMatcher::Regex(re) => mini_regex::is_match(re, name),
        })
    }
}

/// The name matchers of a `not test(M)` / `not (test(M) | test(M) …)` filter, else `None`.
fn parse_negated_names(filter: &str) -> Option<Vec<NameMatcher>> {
    let filter = filter.trim();
    let rest = filter
        .strip_prefix("not ")
        .or_else(|| filter.strip_prefix('!'))?
        .trim();
    // `not (a | b)`: strip the group only when its `(` closes at the very end. Without one,
    // `not` binds tighter than `|` (`not a | b` is `(not a) | b`): only one term is accepted.
    let group = rest
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .filter(|group| split_or(group).is_some());
    let terms = split_or(group.unwrap_or(rest))?;
    if group.is_none() && terms.len() != 1 {
        return None;
    }
    let mut out = Vec::new();
    for term in terms {
        let arg = term.trim().strip_prefix("test(")?.strip_suffix(')')?;
        out.push(name_matcher(arg)?);
    }
    (!out.is_empty()).then_some(out)
}

/// `a | b or c` split at top-level `|` / ` or ` (never inside `/regex/` or parentheses).
fn split_or(text: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let (mut depth, mut in_regex, mut start) = (0usize, false, 0);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_regex => i += 1,
            b'/' => in_regex = !in_regex,
            b'(' if !in_regex => depth += 1,
            b')' if !in_regex => depth = depth.checked_sub(1)?,
            b'|' if !in_regex && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            b' ' if !in_regex && depth == 0 && text[i..].starts_with(" or ") => {
                parts.push(&text[start..i]);
                start = i + 4;
                i += 3;
            }
            _ => {}
        }
        i += 1;
    }
    (depth == 0 && !in_regex).then_some(())?;
    parts.push(&text[start..]);
    Some(parts)
}

fn has_unescaped_caret(re: &str) -> bool {
    let mut escaped = false;
    for ch in re.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '^' {
            return true;
        }
    }
    false
}

fn name_matcher(arg: &str) -> Option<NameMatcher> {
    let arg = arg.trim();
    if let Some(re) = arg.strip_prefix('/').and_then(|r| r.strip_suffix('/')) {
        // Any unescaped `^` (even inside a group like `(^slow_|_bench$)`) anchors the full
        // `module::test` path in nextest, never the bare test name we check here.
        if has_unescaped_caret(re) {
            return None;
        }
        return mini_regex::parse(re).map(NameMatcher::Regex);
    }
    // Operators inside the argument mean the term was not one `test(…)` call after all.
    if arg.starts_with(['=', '#']) || arg.is_empty() || arg.contains(['(', ')', '&', '|', '/']) {
        return None;
    }
    Some(NameMatcher::Contains(
        arg.strip_prefix('~').unwrap_or(arg).to_owned(),
    ))
}

/// A small backtracking matcher for the regex subset nextest filters typically use: literals,
/// `.`, `\d` / `\w` / `\s` and escaped punctuation, `^` / `$`, groups with `|` (`(?:` too) and the
/// `*` / `+` / `?` quantifiers. `parse` returns `None` for anything else (classes, counted
/// repetition, look-around), which callers treat as opaque.
mod mini_regex {
    pub(super) enum Node {
        Lit(char),
        Any,
        Digit,
        Word,
        Space,
        Start,
        End,
        Alt(Vec<Vec<Node>>),
        Rep(Box<Node>, usize, Option<usize>),
    }

    pub(super) fn parse(re: &str) -> Option<Vec<Node>> {
        let chars: Vec<char> = re.chars().collect();
        let mut at = 0;
        let alts = alternatives(&chars, &mut at, 0)?;
        (at == chars.len()).then_some(vec![Node::Alt(alts)])
    }

    fn alternatives(chars: &[char], at: &mut usize, depth: usize) -> Option<Vec<Vec<Node>>> {
        if depth > 32 {
            return None;
        }
        let mut alts = vec![Vec::new()];
        while let Some(&c) = chars.get(*at) {
            match c {
                ')' => break,
                '|' => {
                    *at += 1;
                    alts.push(Vec::new());
                }
                _ => {
                    let atom = atom(chars, at, depth)?;
                    let node = quantified(chars, at, atom)?;
                    alts.last_mut()?.push(node);
                }
            }
        }
        Some(alts)
    }

    fn atom(chars: &[char], at: &mut usize, depth: usize) -> Option<Node> {
        let c = *chars.get(*at)?;
        *at += 1;
        Some(match c {
            '(' => {
                if chars.get(*at) == Some(&'?') {
                    (chars.get(*at + 1) == Some(&':')).then_some(())?;
                    *at += 2;
                }
                let alts = alternatives(chars, at, depth + 1)?;
                (chars.get(*at) == Some(&')')).then_some(())?;
                *at += 1;
                Node::Alt(alts)
            }
            '.' => Node::Any,
            '$' => Node::End,
            '\\' => {
                let e = *chars.get(*at)?;
                *at += 1;
                match e {
                    'd' => Node::Digit,
                    'w' => Node::Word,
                    's' => Node::Space,
                    e if e.is_ascii_punctuation() => Node::Lit(e),
                    _ => return None,
                }
            }
            '^' => Node::Start,
            '[' | '{' | '*' | '+' | '?' => return None,
            c => Node::Lit(c),
        })
    }

    fn quantified(chars: &[char], at: &mut usize, atom: Node) -> Option<Node> {
        let (min, max) = match chars.get(*at) {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') => return None,
            _ => return Some(atom),
        };
        *at += 1;
        // A lazy quantifier matches the same names as its greedy form.
        if chars.get(*at) == Some(&'?') {
            *at += 1;
        }
        Some(Node::Rep(Box::new(atom), min, max))
    }

    /// Whether `re` matches anywhere in `text`.
    pub(super) fn is_match(re: &[Node], text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        (0..=chars.len()).any(|start| seq(re, &chars, start, &|_| true))
    }

    fn seq(nodes: &[Node], text: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
        match nodes.split_first() {
            None => k(pos),
            Some((first, rest)) => one(first, text, pos, &|p| seq(rest, text, p, k)),
        }
    }

    fn one(node: &Node, text: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
        let class = |f: fn(char) -> bool| text.get(pos).is_some_and(|c| f(*c)) && k(pos + 1);
        match node {
            Node::Lit(c) => text.get(pos) == Some(c) && k(pos + 1),
            Node::Any => class(|c| c != '\n'),
            Node::Digit => class(|c| c.is_ascii_digit()),
            Node::Word => class(|c| c.is_alphanumeric() || c == '_'),
            Node::Space => class(char::is_whitespace),
            Node::Start => pos == 0 && k(pos),
            Node::End => pos == text.len() && k(pos),
            Node::Alt(alts) => alts.iter().any(|alt| seq(alt, text, pos, k)),
            Node::Rep(inner, min, max) => repeat(inner, *min, *max, text, pos, 0, k),
        }
    }

    fn repeat(
        node: &Node,
        min: usize,
        max: Option<usize>,
        text: &[char],
        pos: usize,
        count: usize,
        k: &dyn Fn(usize) -> bool,
    ) -> bool {
        let more = max.is_none_or(|max| count < max)
            && one(node, text, pos, &|p| {
                p != pos && repeat(node, min, max, text, p, count + 1, k)
            });
        more || (count >= min && k(pos))
    }
}

/// Refuse a `nextest run` argument list that already selects tests by filterset or name.
fn check_no_selection(run: &[String]) -> Result<(), String> {
    let mut i = 0;
    while let Some(arg) = run.get(i) {
        if arg == "-E"
            || arg.starts_with("-E")
            || arg == "--filterset"
            || arg.starts_with("--filterset=")
            || arg == "--filter-expr"
            || arg.starts_with("--filter-expr=")
        {
            return Err("`cargo nextest run` already selects tests with a filterset".into());
        }
        if !arg.starts_with('-') {
            return Err("`cargo nextest run` already selects tests with a name filter".into());
        }
        i += if VALUE_OPTIONS.contains(&arg.as_str()) {
            2
        } else {
            1
        };
    }
    Ok(())
}

/// Refuse emulated libtest arguments after `--` that select tests by name (`--skip <p>` and
/// plain flags still intersect safely with the filterset).
fn check_harness_args(harness: &[String]) -> Result<(), String> {
    let mut i = 0;
    while let Some(arg) = harness.get(i) {
        if arg == "--skip" {
            i += 2;
            continue;
        }
        if !arg.starts_with('-') || arg == "--exact" {
            return Err("`cargo nextest run` already selects tests after `--`".into());
        }
        i += 1;
    }
    Ok(())
}

/// The Cargo packages (under `root`) owning every one of `tests`, or `None` when one of them
/// maps to none.
fn owning_packages(root: &Path, tests: &[ImpactedTest]) -> Option<BTreeSet<String>> {
    tests
        .iter()
        .map(|t| cargo_package_of(root, &t.path))
        .collect()
}

/// Name of the Cargo package owning repo-relative `path`: the `[package] name` of the nearest
/// `Cargo.toml` from `path`'s directory up to (and including) `root`. `None` for paths leaving
/// the repository, or when the nearest manifest has no `[package]` (a virtual workspace).
pub fn cargo_package_of(root: &Path, path: &str) -> Option<String> {
    let rel = Path::new(path);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    rel.ancestors().skip(1).find_map(|dir| {
        let path = root.join(dir).join("Cargo.toml");
        if !path.is_file() {
            return None;
        }
        // An unreadable nearest manifest owns the file all the same: no package is known.
        let Some(manifest) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| CargoManifest::parse(&text).ok())
        else {
            return Some(None);
        };
        // A nested manifest with its own `[workspace]` is not a member of `root`'s workspace.
        let nested = !dir.as_os_str().is_empty() && manifest.workspace;
        Some((!nested).then(|| package_name(&manifest)).flatten())
    })?
}

/// The `[package] name` of `manifest`, when it is a valid Cargo package name (safe as an argv
/// word: ASCII alphanumerics, `-` and `_`).
fn package_name(manifest: &CargoManifest) -> Option<String> {
    let name = manifest.package.as_deref().filter(|n| !n.is_empty())?;
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        .then(|| name.to_string())
}

/// `args` with the `--workspace` / `--all` of `args[start..end]` replaced by `-p <pkg>` per
/// package; `None` when the run does not select the workspace, or already selects packages or
/// targets itself.
fn replace_workspace(
    args: &[String],
    start: usize,
    end: usize,
    packages: &BTreeSet<String>,
) -> Option<Vec<String>> {
    if packages.is_empty() {
        return None;
    }
    let run = &args[start..end];
    let mut workspace = Vec::new();
    let mut i = 0;
    while let Some(arg) = run.get(i) {
        if TARGET_SELECTION
            .iter()
            .any(|flag| flag_value(run, i, &[flag]).is_some() || arg == flag)
            || (arg.starts_with("-p") && arg.len() > 2)
        {
            return None;
        }
        if arg == "--workspace" || arg == "--all" {
            workspace.push(start + i);
        }
        i += if VALUE_OPTIONS.contains(&arg.as_str()) {
            2
        } else {
            1
        };
    }
    let first = *workspace.first()?;
    let mut out = Vec::with_capacity(args.len() + packages.len() * 2);
    for (i, arg) in args.iter().enumerate() {
        if i == first {
            for package in packages {
                out.push("-p".to_string());
                out.push(package.clone());
            }
        }
        if !workspace.contains(&i) {
            out.push(arg.clone());
        }
    }
    Some(out)
}

/// `spec` (a `cargo nextest run --workspace` or `cargo test --workspace` command without its own
/// package or target selection) restricted to `packages`; `None` when it cannot be.
pub fn scope_to_packages(spec: &TestRunSpec, packages: &BTreeSet<String>) -> Option<TestRunSpec> {
    let call = super::tool_call(spec, None).ok().flatten()?;
    let start = match call.runner.name() {
        "nextest" => run_action(spec, &call)?,
        "cargo" => {
            call.args_at
                + spec.args[call.args_at..]
                    .iter()
                    .position(|a| a == "test" || a == "t")?
        }
        _ => return None,
    } + 1;
    let end = spec.args[start..]
        .iter()
        .position(|a| a == "--")
        .map_or(spec.args.len(), |i| start + i);
    let args = replace_workspace(&spec.args, start, end, packages)?;
    Some(TestRunSpec {
        args,
        ..spec.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DefaultFilter, MAX_FILTER_BYTES, MAX_FILTER_TESTS, cargo_package_of, mini_regex,
        package_name, parse_negated_names, scope_to_packages,
    };
    use crate::cargo_manifest::CargoManifest;
    use crate::runner_impact::{
        ImpactTestPlan, ImpactedTest, is_fallback_path, runner_filter_args,
    };
    use crate::runner_port::{apply_impact_plan, apply_impact_plan_in, test_runner_kind};
    use crate::test_runner::{ScratchDir, TestRunSpec};
    use std::collections::BTreeSet;
    use std::fs;

    fn spec(command: &str, args: &[&str]) -> TestRunSpec {
        TestRunSpec::new(
            command,
            args.iter().map(|arg| (*arg).into()).collect(),
            None,
            None,
        )
    }

    fn test(path: &str, name: &str) -> ImpactedTest {
        ImpactedTest {
            path: path.into(),
            runner: "cargo".into(),
            name: name.into(),
            filters: vec![name.into()],
            symbol_id: name.into(),
            container_id: path.into(),
            kind: "function".into(),
            language: "rust".into(),
            depth: 1,
        }
    }

    fn plan(tests: Vec<ImpactedTest>) -> ImpactTestPlan {
        ImpactTestPlan {
            tests,
            ..ImpactTestPlan::default()
        }
    }

    /// A two-crate workspace: `crates/a` (package `alpha`) and `crates/b` (package `beta`).
    fn workspace() -> ScratchDir {
        let dir = ScratchDir::create().unwrap();
        let root = dir.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        for (dir, name) in [("crates/a", "alpha"), ("crates/b", "beta")] {
            fs::create_dir_all(root.join(dir).join("src")).unwrap();
            fs::create_dir_all(root.join(dir).join("tests")).unwrap();
            fs::write(
                root.join(dir).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\" # the crate\nversion.workspace = true\n\n\
                     [dependencies]\nname = {{ path = \"x\" }}\n"
                ),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn recognizes_cargo_nextest_run_and_its_aliases() {
        for (program, args) in [
            ("cargo", &["nextest", "run"][..]),
            ("cargo", &["nextest", "r", "--workspace"][..]),
            ("cargo", &["+nightly", "--locked", "nextest", "run"][..]),
            ("cargo-nextest", &["nextest", "run"][..]),
            ("cargo-nextest", &["run"][..]),
            ("cargo-nextest.exe", &["r"][..]),
        ] {
            assert_eq!(
                test_runner_kind(&spec(program, args)),
                Some("nextest"),
                "{program} {args:?}"
            );
        }
        assert_eq!(test_runner_kind(&spec("cargo", &["test"])), Some("cargo"));
        assert_eq!(
            test_runner_kind(&spec("cargo", &["nextest", "list"])),
            None,
            "`nextest list` runs no tests"
        );
        assert_eq!(test_runner_kind(&spec("cargo", &["build"])), None);
    }

    #[test]
    fn filterset_matches_whole_names_at_any_module_depth() {
        let names: BTreeSet<String> = ["merges_clean", "a.b"].map(String::from).into();
        assert_eq!(
            runner_filter_args("nextest", &names),
            ["-E", r"test(/^(.*::)?(a\.b|merges_clean)$/)"]
        );
    }

    #[test]
    fn narrows_with_one_anchored_filterset_and_keeps_harness_flags() {
        let plan = plan(vec![
            test("crates/a/src/lib.rs", "parses"),
            test("crates/a/tests/it.rs", "round_trips"),
        ]);
        let (narrowed, impact) = apply_impact_plan(
            spec(
                "cargo",
                &["nextest", "run", "--profile", "fast", "--", "--nocapture"],
            ),
            &plan,
        );
        assert_eq!(
            narrowed.args,
            [
                "nextest",
                "run",
                "--profile",
                "fast",
                "-E",
                r"test(/^(.*::)?(parses|round_trips)$/)",
                "--",
                "--nocapture"
            ],
            "{impact:?}"
        );
        assert_eq!(
            impact.tests,
            Some(vec!["parses".to_string(), "round_trips".to_string()])
        );
        assert!(impact.note.unwrap().contains("impacted `nextest`"));
    }

    #[test]
    fn workspace_runs_are_replaced_by_the_owning_packages() {
        let dir = workspace();
        let plan = plan(vec![
            test("crates/b/tests/it.rs", "beta_works"),
            test("crates/a/src/deep/mod.rs", "alpha_works"),
            test("crates/b/src/lib.rs", "beta_unit"),
        ]);
        let (narrowed, impact) = apply_impact_plan_in(
            spec("cargo", &["nextest", "run", "--workspace", "--locked"]),
            &plan,
            Some(dir.path()),
        );
        assert_eq!(
            narrowed.args,
            [
                "nextest",
                "run",
                "-p",
                "alpha",
                "-p",
                "beta",
                "--locked",
                "-E",
                r"test(/^(.*::)?(alpha_works|beta_unit|beta_works)$/)"
            ],
            "{impact:?}"
        );
        assert!(impact.note.unwrap().contains("in 2 package(s)"));
        let (all, _) = apply_impact_plan_in(
            spec("cargo", &["nextest", "r", "--all"]),
            &plan,
            Some(dir.path()),
        );
        assert_eq!(&all.args[2..6], ["-p", "alpha", "-p", "beta"]);
    }

    #[test]
    fn unmapped_tests_or_explicit_selection_keep_the_workspace() {
        let dir = workspace();
        // `tests/top.rs` sits under the virtual workspace manifest: no package owns it.
        let unmapped = plan(vec![
            test("crates/a/src/lib.rs", "alpha_works"),
            test("tests/top.rs", "top_level"),
        ]);
        let (narrowed, _) = apply_impact_plan_in(
            spec("cargo", &["nextest", "run", "--workspace"]),
            &unmapped,
            Some(dir.path()),
        );
        assert_eq!(&narrowed.args[..3], ["nextest", "run", "--workspace"]);
        assert_eq!(narrowed.args[3], "-E");
        let mapped = plan(vec![test("crates/a/src/lib.rs", "alpha_works")]);
        for selection in [
            &["--workspace", "--exclude", "beta"][..],
            &["--workspace", "--lib"][..],
            &["--workspace", "--package=alpha"][..],
        ] {
            let mut args = vec!["nextest", "run"];
            args.extend(selection);
            let (narrowed, _) =
                apply_impact_plan_in(spec("cargo", &args), &mapped, Some(dir.path()));
            assert!(
                narrowed.args.iter().any(|a| a == "--workspace"),
                "{selection:?}: {:?}",
                narrowed.args
            );
            assert!(narrowed.args.iter().any(|a| a == "-E"));
        }
        // Without a root, nothing is resolved: only the filterset is added.
        let (rootless, _) =
            apply_impact_plan(spec("cargo", &["nextest", "run", "--workspace"]), &mapped);
        assert_eq!(&rootless.args[..3], ["nextest", "run", "--workspace"]);
    }

    #[test]
    fn existing_filters_and_underivable_names_fall_back_to_the_full_command() {
        let plan_ok = plan(vec![test("crates/a/src/lib.rs", "works")]);
        for args in [
            &["nextest", "run", "-E", "test(=x)"][..],
            &["nextest", "run", "-Etest(=x)"][..],
            &["nextest", "run", "--filterset=test(=x)"][..],
            &["nextest", "run", "some_name"][..],
            &["nextest", "run", "--", "some_name"][..],
            &["nextest", "run", "--", "--exact", "x"][..],
        ] {
            let original = spec("cargo", args);
            let (narrowed, impact) = apply_impact_plan(original.clone(), &plan_ok);
            assert_eq!(narrowed.args, original.args, "{args:?}");
            assert!(impact.tests.is_none(), "{args:?}");
            assert!(impact.note.unwrap().contains("FULL command"));
        }
        // Option values and `--skip <pattern>` are not name filters.
        let (narrowed, impact) = apply_impact_plan(
            spec(
                "cargo",
                &["nextest", "run", "-p", "alpha", "--", "--skip", "slow"],
            ),
            &plan_ok,
        );
        assert!(impact.tests.is_some(), "{impact:?}");
        assert_eq!(narrowed.args[4], "-E");
        assert!(
            !narrowed.args.iter().any(|a| a.starts_with("--no-tests")),
            "a narrowed run that matches nothing must fail, never warn: {:?}",
            narrowed.args
        );
        let (narrowed, _) = apply_impact_plan(
            spec("cargo", &["nextest", "run", "--no-tests", "fail"]),
            &plan_ok,
        );
        assert_eq!(
            narrowed.args[..5],
            ["nextest", "run", "--no-tests", "fail", "-E"]
        );
        let mut nameless = test("crates/a/src/lib.rs", "macro_tests");
        nameless.filters.clear();
        let (narrowed, impact) = apply_impact_plan(
            spec("cargo", &["nextest", "run"]),
            &plan(vec![plan_ok.tests[0].clone(), nameless]),
        );
        assert_eq!(narrowed.args, ["nextest", "run"]);
        assert!(impact.note.unwrap().contains("cannot derive filters"));
    }

    #[test]
    fn empty_impact_and_fallback_plans_run_the_full_command() {
        let (narrowed, impact) =
            apply_impact_plan(spec("cargo", &["nextest", "run"]), &plan(Vec::new()));
        assert_eq!(narrowed.args, ["nextest", "run"]);
        assert!(impact.note.unwrap().contains("no impacted `nextest` tests"));
        let fallback = ImpactTestPlan {
            fallback_to_full: true,
            fallback_reason: Some("`Cargo.toml` changed".into()),
            ..plan(vec![test("crates/a/src/lib.rs", "works")])
        };
        let (narrowed, impact) = apply_impact_plan(spec("cargo", &["nextest", "run"]), &fallback);
        assert_eq!(narrowed.args, ["nextest", "run"]);
        assert!(impact.note.unwrap().contains("`Cargo.toml` changed"));
    }

    #[test]
    fn nextest_config_is_a_global_input() {
        assert!(is_fallback_path(".config/nextest.toml"));
        assert!(is_fallback_path("sub/.config/nextest.toml"));
        assert!(is_fallback_path("crates/a/Cargo.toml"));
        assert!(is_fallback_path("rust-toolchain.toml"));
        assert!(!is_fallback_path(".config/other.toml"));
        assert!(!is_fallback_path("crates/a/src/lib.rs"));
    }

    #[test]
    fn package_names_come_from_the_nearest_manifest() {
        let dir = workspace();
        let root = dir.path();
        assert_eq!(
            cargo_package_of(root, "crates/a/src/x/y.rs").as_deref(),
            Some("alpha")
        );
        assert_eq!(
            cargo_package_of(root, "crates/b/tests/it.rs").as_deref(),
            Some("beta")
        );
        assert_eq!(cargo_package_of(root, "tests/top.rs"), None);
        // A nested, separate workspace (its own `[workspace]`) is not a member.
        fs::create_dir_all(root.join("tools/own/src")).unwrap();
        fs::write(
            root.join("tools/own/Cargo.toml"),
            "[package]\nname = \"own\"\n\n[workspace]\n",
        )
        .unwrap();
        assert_eq!(cargo_package_of(root, "tools/own/src/lib.rs"), None);
        assert_eq!(cargo_package_of(root, "../crates/a/src/lib.rs"), None);
        assert_eq!(cargo_package_of(root, "/crates/a/src/lib.rs"), None);
        let name = |text: &str| package_name(&CargoManifest::parse(text).unwrap());
        assert_eq!(
            name("[package]\nname = 'single'\n").as_deref(),
            Some("single"),
            "literal strings are TOML strings too"
        );
        assert_eq!(
            name("[lib]\nname = \"lib\"\n[package]\nname=\"p-1_x\"\n").as_deref(),
            Some("p-1_x")
        );
        assert_eq!(
            name("[package]\n# name = \"commented\"\nname = \"\"\"real\"\"\"\n").as_deref(),
            Some("real"),
            "comments and multi-line strings are parsed, not line-split"
        );
        assert_eq!(name("[package]\nname = \"bad name\"\n"), None);
        assert_eq!(name("[workspace]\nmembers = []\n"), None);
        // A manifest that is not valid TOML owns its files but names no package.
        fs::create_dir_all(root.join("crates/broken/src")).unwrap();
        fs::write(
            root.join("crates/broken/Cargo.toml"),
            "[package\nname = \"x\"",
        )
        .unwrap();
        assert_eq!(cargo_package_of(root, "crates/broken/src/lib.rs"), None);
    }

    #[test]
    fn scope_to_packages_replaces_only_unscoped_workspace_runs() {
        let packages: BTreeSet<String> = ["beta", "alpha"].map(String::from).into();
        let scoped = scope_to_packages(
            &spec(
                "cargo",
                &["nextest", "run", "--workspace", "--", "--nocapture"],
            ),
            &packages,
        )
        .unwrap();
        assert_eq!(
            scoped.args,
            [
                "nextest",
                "run",
                "-p",
                "alpha",
                "-p",
                "beta",
                "--",
                "--nocapture"
            ]
        );
        let cargo = scope_to_packages(&spec("cargo", &["test", "--all"]), &packages).unwrap();
        assert_eq!(cargo.args, ["test", "-p", "alpha", "-p", "beta"]);
        assert!(scope_to_packages(&spec("cargo", &["nextest", "run"]), &packages).is_none());
        assert!(
            scope_to_packages(
                &spec("cargo", &["nextest", "run", "--workspace", "-p", "x"]),
                &packages
            )
            .is_none()
        );
        assert!(scope_to_packages(&spec("npm", &["test"]), &packages).is_none());
        assert!(
            scope_to_packages(
                &spec("cargo", &["nextest", "run", "--workspace"]),
                &BTreeSet::new()
            )
            .is_none()
        );
    }

    /// `[profile.default] default-filter = "not test(/_benchmark($|_on_)/)"` (SACE's own) plus a
    /// `ci` profile without one and an `opaque` profile SACE cannot evaluate.
    fn workspace_with_profiles() -> ScratchDir {
        let dir = workspace();
        fs::create_dir_all(dir.path().join(".config")).unwrap();
        fs::write(
            dir.path().join(".config/nextest.toml"),
            "[profile.default]\ndefault-filter = \"not test(/_benchmark($|_on_)/)\"\n\
             [profile.ci]\ndefault-filter = \"all()\"\n\
             [profile.opaque]\ndefault-filter = \"not package(beta)\"\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn only_tests_the_profile_excludes_may_make_an_empty_run() {
        let dir = workspace_with_profiles();
        let root = Some(dir.path());
        let mixed = plan(vec![
            test("crates/a/src/lib.rs", "merge_benchmark"),
            test("crates/a/src/lib.rs", "works"),
        ]);
        let (narrowed, impact) =
            apply_impact_plan_in(spec("cargo", &["nextest", "run"]), &mixed, root);
        assert_eq!(
            narrowed.args,
            ["nextest", "run", "-E", r"test(/^(.*::)?(works)$/)"],
            "{impact:?}"
        );
        assert!(
            impact
                .note
                .unwrap()
                .contains("1 excluded by the `default` profile")
        );
        let benches = plan(vec![
            test("crates/a/src/lib.rs", "merge_benchmark"),
            test("crates/a/src/lib.rs", "load_benchmark_on_big_repo"),
        ]);
        let (narrowed, impact) =
            apply_impact_plan_in(spec("cargo", &["nextest", "run"]), &benches, root);
        assert_eq!(&narrowed.args[..3], ["nextest", "run", "--no-tests=warn"]);
        assert!(
            impact
                .note
                .unwrap()
                .contains("all excluded by the `default` profile")
        );
        // A profile running everything, or a filter SACE cannot evaluate: nothing is assumed
        // excluded, and an empty run fails.
        for profile in ["ci", "opaque"] {
            let (narrowed, _) = apply_impact_plan_in(
                spec("cargo", &["nextest", "run", "--profile", profile]),
                &benches,
                root,
            );
            assert!(
                !narrowed.args.iter().any(|a| a.starts_with("--no-tests")),
                "{profile}: {:?}",
                narrowed.args
            );
            assert!(
                narrowed
                    .args
                    .last()
                    .unwrap()
                    .contains("load_benchmark_on_big_repo"),
                "{profile}"
            );
        }
        // An explicit `--config-file` may define other profiles: opaque too.
        let (narrowed, _) = apply_impact_plan_in(
            spec("cargo", &["nextest", "run", "--config-file", "x.toml"]),
            &benches,
            root,
        );
        assert!(!narrowed.args.iter().any(|a| a.starts_with("--no-tests")));
    }

    #[test]
    fn default_filters_parse_only_negated_name_matchers() {
        let excludes = |filter: &str, name: &str| {
            let filter = DefaultFilter {
                profile: "p".into(),
                excluded: parse_negated_names(filter).unwrap(),
            };
            filter.excludes(name)
        };
        assert!(excludes("not test(/_benchmark($|_on_)/)", "x_benchmark"));
        assert!(excludes(
            "not test(/_benchmark($|_on_)/)",
            "x_benchmark_on_y"
        ));
        assert!(!excludes("not test(/_benchmark($|_on_)/)", "x_benchmarks"));
        assert!(excludes("!test(slow)", "very_slow_one"));
        assert!(excludes("not (test(~slow) | test(e2e))", "x_e2e"));
        assert!(!excludes("not (test(~slow) | test(e2e))", "fast"));
        for opaque in [
            "all()",
            "test(x)",
            "not test(=exact)",
            "not test(/^anchored/)",
            "not test(#glob*)",
            "not package(p)",
            "not test(a) | test(b)",
            "not (test(a) & test(b))",
            "not test(/[ab]/)",
            "not test(/a{2}/)",
            "not (test(a)",
        ] {
            assert!(parse_negated_names(opaque).is_none(), "{opaque}");
        }
    }

    #[test]
    fn mini_regex_matches_the_supported_subset() {
        let m = |re: &str, text: &str| mini_regex::is_match(&mini_regex::parse(re).unwrap(), text);
        assert!(m("a.c", "xabcx"));
        assert!(m("^ab+c?$", "abbb"));
        assert!(!m("^ab+c?$", "ac"));
        assert!(m(r"v\d+\.\d", "v12.3"));
        assert!(m("(?:foo|bar)_\\w*$", "x_bar_baz"));
        assert!(m("a*?b", "b"));
        assert!(!m("(x|y)z", "xy"));
        assert!(mini_regex::parse("(unclosed").is_none());
        assert!(mini_regex::parse("closed)").is_none());
        assert!(mini_regex::parse("*lead").is_none());
        assert!(mini_regex::parse(r"\q").is_none());
    }

    #[test]
    fn oversized_filtersets_fall_back_to_the_owning_packages() {
        let dir = workspace();
        let many: Vec<ImpactedTest> = (0..=MAX_FILTER_TESTS)
            .map(|i| test("crates/b/tests/it.rs", &format!("case_{i}")))
            .collect();
        let (narrowed, impact) = apply_impact_plan_in(
            spec("cargo", &["nextest", "run", "--workspace"]),
            &plan(many.clone()),
            Some(dir.path()),
        );
        assert_eq!(
            narrowed.args,
            ["nextest", "run", "-p", "beta"],
            "{impact:?}"
        );
        assert_eq!(
            impact.tests.as_ref().map(Vec::len),
            Some(MAX_FILTER_TESTS + 1)
        );
        assert!(impact.note.unwrap().contains("exceed one filterset"));
        // Few names but one huge filterset: the byte cap applies too.
        let long: Vec<ImpactedTest> = (0..3)
            .map(|i| {
                test(
                    "crates/a/src/lib.rs",
                    &format!("{}{i}", "n".repeat(MAX_FILTER_BYTES / 2)),
                )
            })
            .collect();
        let (narrowed, _) = apply_impact_plan_in(
            spec("cargo", &["nextest", "run", "--workspace"]),
            &plan(long),
            Some(dir.path()),
        );
        assert_eq!(narrowed.args, ["nextest", "run", "-p", "alpha"]);
        // Without packages to scope to, the FULL command runs.
        let (narrowed, impact) = apply_impact_plan(
            spec("cargo", &["nextest", "run", "--workspace"]),
            &plan(many),
        );
        assert_eq!(narrowed.args, ["nextest", "run", "--workspace"]);
        assert!(impact.tests.is_none());
        assert!(
            impact
                .note
                .unwrap()
                .contains("exceed one nextest filterset")
        );
    }
}

#[cfg(test)]
mod red_team_regressions {
    use super::*;

    #[test]
    fn profile_inherits_ci_does_not_fall_back_to_default_filter() {
        let tmp =
            std::env::temp_dir().join(format!("sace-nextest-inherits-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".config")).unwrap();
        fs::write(
            tmp.join(".config/nextest.toml"),
            r#"[profile.default]
default-filter = "not test(/_benchmark/)"

[profile.ci]
default-filter = "all()"

[profile.ci-fast]
inherits = "ci"
"#,
        )
        .unwrap();
        let run = vec![
            "cargo".to_owned(),
            "nextest".to_owned(),
            "run".to_owned(),
            "--profile".to_owned(),
            "ci-fast".to_owned(),
        ];
        // `ci-fast` inherits `ci`'s `all()`, which is not a negated filter, so `of_profile`
        // must return `None` instead of falling back to `default` and excluding `_benchmark`.
        assert!(DefaultFilter::of_profile(&tmp, &run).is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn inner_caret_anchor_in_regex_is_treated_as_opaque() {
        assert!(parse_negated_names("not test(/(^slow_|_bench$)/)").is_none());
    }
}
