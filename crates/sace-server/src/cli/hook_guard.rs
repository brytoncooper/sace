//! `sgp hook-guard`: a zero-idle-RAM Claude Code `PreToolUse` guardrail for SACE repositories.
//!
//! The hook is a short-lived process. It reads one tool-call payload from stdin, decides from
//! files on disk only (no network, no daemon, no child processes), prints a decision and exits.
//! Outside a SACE-managed repository it allows every call. Inside one it steers raw file writes,
//! raw source reads and searches, `git worktree`, and Git history commands that would bypass an
//! open SACE transaction towards the matching `sgp` verb.
//!
//! Malformed or unexpected input fails open (allow plus a stderr warning), so a hook payload
//! change never wedges an agent session. `SACE_BYPASS_GUARD=1` disables the guard entirely.

use serde_json::{Value, json};
use std::cell::OnceCell;
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
sgp hook-guard [--exit-code] [--mutations-only]\n\n\
  Claude Code PreToolUse hook. Reads the hook JSON payload on stdin. Inside SACE-managed\n\
  repositories it denies raw file writes, raw reads/searches of tracked source, `git worktree`,\n\
  and `git commit`/`rebase`/`push` while an `sgp` session holds an open SACE transaction.\n\
  Everywhere else it allows immediately.\n\n\
  --exit-code       Deny with exit status 2 and the reason on stderr instead of hook JSON\n\
  --mutations-only  Allow Read/Grep/Glob and shell searches (same as SACE_GUARD_READS=0)\n\n\
  SACE_BYPASS_GUARD=1 allows every call.";

/// Largest hook payload the guard reads; the rest of a bigger payload is ignored.
const MAX_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

/// Directory names whose contents are never SACE-tracked source.
const EXEMPT_DIRS: &[&str] = &[".git", ".sace", "target", "node_modules"];

/// File extensions that stay readable even inside a SACE repository.
const READABLE_EXTENSIONS: &[&str] = &["log"];

const MUTATION_HINT: &str = "Use `sgp edit` / `sgp write-file` instead of raw file writes in this SACE repo (set SACE_BYPASS_GUARD=1 to bypass).";
const SHELL_WRITE_HINT: &str = "Use `sgp edit` / `sgp write-file` instead of shell writes (`sed -i`, `tee`, `>` redirects) to SACE-tracked files in this SACE repo (set SACE_BYPASS_GUARD=1 to bypass).";
const READ_HINT: &str = "Use `sgp read` / `sgp grep` / `sgp list` instead of raw reads and searches of SACE-tracked source in this SACE repo (set SACE_GUARD_READS=0 or pass --mutations-only to allow reads, SACE_BYPASS_GUARD=1 to bypass).";
const WORKTREE_HINT: &str = "Use a SACE branch (the SGP `branch` op, e.g. `{\"op\":\"branch\",\"action\":\"create\",\"name\":\"<name>\",\"from_ref\":\"origin-main\"}`) instead of `git worktree` in this SACE repo; parallel agents can share one SACE branch (set SACE_BYPASS_GUARD=1 to bypass).";
const OPEN_TX_HINT: &str = "An `sgp` session holds an open SACE transaction for this repo: run `sgp commit -m \"...\"` and then `sgp export-git` / `sgp pr` before `git commit` / `git rebase` / `git push`, so staged SACE work is not bypassed or lost (set SACE_BYPASS_GUARD=1 to bypass).";

/// Flags parsed from the hook command line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GuardOptions {
    /// Deny with exit status 2 and a stderr reason instead of `PreToolUse` deny JSON.
    pub(crate) exit_code: bool,
    /// Only guard mutations; raw reads and searches are allowed.
    pub(crate) mutations_only: bool,
}

/// Everything the guard takes from the process environment, injected so tests stay hermetic.
#[derive(Debug, Clone, Default)]
pub(crate) struct GuardEnv {
    /// `SACE_BYPASS_GUARD` is set: allow everything.
    pub(crate) bypass: bool,
    /// Raw reads and searches of tracked source are denied (`SACE_GUARD_READS`, default on).
    pub(crate) guard_reads: bool,
    /// SACE home directories holding `data/registry.json` and `sgp-sessions/`, in priority order.
    pub(crate) homes: Vec<PathBuf>,
    /// Working directory used when the payload carries no `cwd`.
    pub(crate) cwd: Option<PathBuf>,
}

impl GuardEnv {
    fn from_process() -> Self {
        let mut homes = Vec::new();
        if let Some(home) = std::env::var_os("SACE_HOME").filter(|home| !home.is_empty())
            && let Ok(path) = std::path::absolute(home)
        {
            homes.push(path);
        }
        let user_home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        if let Some(home) = user_home.filter(|home| !home.is_empty()) {
            let path = PathBuf::from(home).join(".sace");
            if !homes.contains(&path) {
                homes.push(path);
            }
        }
        Self {
            bypass: env_flag("SACE_BYPASS_GUARD").unwrap_or(false),
            guard_reads: env_flag("SACE_GUARD_READS").unwrap_or(true),
            homes,
            cwd: std::env::current_dir().ok(),
        }
    }
}

fn env_flag(name: &str) -> Option<bool> {
    parse_flag(&std::env::var(name).ok()?)
}

fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The guard's verdict for one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Allow,
    /// Deny with the reason shown to the agent.
    Deny(String),
}

impl Decision {
    fn deny(reason: &str) -> Self {
        Self::Deny(reason.to_string())
    }
}

/// Runs `sgp hook-guard`. `args` are the arguments after `hook-guard`.
pub(crate) fn entry(args: &[String]) -> ExitCode {
    let mut options = GuardOptions::default();
    for arg in args {
        match arg.as_str() {
            "--exit-code" => options.exit_code = true,
            "--mutations-only" => options.mutations_only = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            other => eprintln!("sgp hook-guard: ignoring unknown argument `{other}`"),
        }
    }
    let env = GuardEnv::from_process();
    if env.bypass {
        return ExitCode::SUCCESS;
    }
    let mut input = String::new();
    if let Err(error) = std::io::stdin()
        .take(MAX_PAYLOAD_BYTES)
        .read_to_string(&mut input)
    {
        eprintln!("sgp hook-guard: cannot read the hook payload ({error}); allowing");
        return ExitCode::SUCCESS;
    }
    let payload = match parse_payload(&input) {
        Ok(payload) => payload,
        Err(reason) => {
            eprintln!("sgp hook-guard: {reason}; allowing");
            return ExitCode::SUCCESS;
        }
    };
    match evaluate_hook(&payload, options, &env) {
        Decision::Allow => ExitCode::SUCCESS,
        Decision::Deny(reason) => emit_denial(&reason, options),
    }
}

/// Parses a hook payload. Empty, non-JSON and non-object input is an error the caller allows.
pub(crate) fn parse_payload(input: &str) -> Result<Value, String> {
    if input.trim().is_empty() {
        return Err("empty hook payload".to_string());
    }
    let value: Value =
        serde_json::from_str(input).map_err(|error| format!("malformed hook payload ({error})"))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("hook payload is not a JSON object".to_string())
    }
}

/// The Claude Code `PreToolUse` deny output for `reason`.
pub(crate) fn denial_json(reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
}

fn emit_denial(reason: &str, options: GuardOptions) -> ExitCode {
    if !options.exit_code {
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{}", denial_json(reason)).is_ok() && stdout.flush().is_ok() {
            return ExitCode::SUCCESS;
        }
    }
    // Exit status 2 blocks the call and feeds stderr to the agent.
    eprintln!("{reason}");
    ExitCode::from(2)
}

/// Decides one `PreToolUse` payload (`{tool_name, tool_input, cwd?}`) using files on disk only.
pub(crate) fn evaluate_hook(payload: &Value, options: GuardOptions, env: &GuardEnv) -> Decision {
    if env.bypass {
        return Decision::Allow;
    }
    let Some(tool) = payload.get("tool_name").and_then(Value::as_str) else {
        return Decision::Allow;
    };
    let input = payload.get("tool_input").unwrap_or(&Value::Null);
    let payload_cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty());
    let cwd = match (payload_cwd, env.cwd.as_deref()) {
        (Some(cwd), base) => resolve(base.unwrap_or(Path::new("")), cwd),
        (None, Some(base)) => canonical_best_effort(&lexical(base)),
        (None, None) => return Decision::Allow,
    };
    let guard = Guard {
        env,
        cwd,
        reads: !options.mutations_only && env.guard_reads,
        registry: OnceCell::new(),
    };
    match tool {
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            match input_str(input, &["file_path", "notebook_path", "path"]) {
                Some(path) if guard.is_tracked(&resolve(&guard.cwd, path)) => {
                    Decision::deny(MUTATION_HINT)
                }
                _ => Decision::Allow,
            }
        }
        "Read" if guard.reads => match input_str(input, &["file_path", "path"]) {
            Some(path) if guard.is_tracked_source(&resolve(&guard.cwd, path)) => {
                Decision::deny(READ_HINT)
            }
            _ => Decision::Allow,
        },
        "Grep" | "Glob" if guard.reads => {
            let target = input_str(input, &["path"])
                .map_or_else(|| guard.cwd.clone(), |path| resolve(&guard.cwd, path));
            if guard.is_tracked_source(&target) {
                Decision::deny(READ_HINT)
            } else {
                Decision::Allow
            }
        }
        "Bash" => {
            input_str(input, &["command"]).map_or(Decision::Allow, |command| guard.bash(command))
        }
        _ => Decision::Allow,
    }
}

fn input_str<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

/// A SACE-managed repository found on disk.
#[derive(Debug, Clone)]
struct SaceRepo {
    root: PathBuf,
    /// Registry id; `None` for a repository recognized only by its MCP config.
    repo_id: Option<String>,
}

#[derive(Debug)]
struct Guard<'a> {
    env: &'a GuardEnv,
    cwd: PathBuf,
    reads: bool,
    registry: OnceCell<Vec<SaceRepo>>,
}

impl Guard<'_> {
    /// Repositories from every `data/registry.json`, loaded once per hook run.
    fn registry(&self) -> &[SaceRepo] {
        self.registry.get_or_init(|| {
            let mut repos = Vec::new();
            for home in &self.env.homes {
                let path = home.join("data").join("registry.json");
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(registry) = serde_json::from_str::<Value>(&text) else {
                    eprintln!("sgp hook-guard: ignoring unreadable {}", path.display());
                    continue;
                };
                let entries = registry.get("repos").and_then(Value::as_array);
                for entry in entries.into_iter().flatten() {
                    let Some(root) = entry.get("repo_root").and_then(Value::as_str) else {
                        continue;
                    };
                    repos.push(SaceRepo {
                        root: canonical_best_effort(&lexical(Path::new(root))),
                        repo_id: entry
                            .get("repo_id")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            repos
        })
    }

    /// The SACE repository containing `path`: the deepest registered root, else the nearest
    /// ancestor whose `.mcp.json` / `.cursor/mcp.json` configures a SACE server.
    fn repo_for(&self, path: &Path) -> Option<SaceRepo> {
        let registered = self
            .registry()
            .iter()
            .filter(|repo| path.starts_with(&repo.root))
            .max_by_key(|repo| repo.root.components().count());
        if let Some(repo) = registered {
            return Some(repo.clone());
        }
        path.ancestors()
            .find(|dir| mcp_config_mentions_sace(dir))
            .map(|root| SaceRepo {
                root: root.to_path_buf(),
                repo_id: None,
            })
    }

    /// Whether `path` is SACE-tracked: inside a SACE repository, outside the exempt
    /// directories, and not matched by `.gitignore` / `.sace/ignore`.
    fn is_tracked(&self, path: &Path) -> bool {
        let Some(repo) = self.repo_for(path) else {
            return false;
        };
        let Ok(relative) = path.strip_prefix(&repo.root) else {
            return false;
        };
        let parts: Vec<String> = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if parts
            .iter()
            .any(|part| EXEMPT_DIRS.contains(&part.as_str()))
        {
            return false;
        }
        !IgnoreRules::load(&repo.root).matches(&parts)
    }

    /// [`Self::is_tracked`] minus files that stay readable, such as logs.
    fn is_tracked_source(&self, path: &Path) -> bool {
        let readable = path.extension().is_some_and(|extension| {
            READABLE_EXTENSIONS
                .iter()
                .any(|readable| extension.eq_ignore_ascii_case(readable))
        });
        !readable && self.is_tracked(path)
    }

    /// Whether an `sgp` sticky session holds an open transaction for `repo`.
    fn has_open_tx(&self, repo: &SaceRepo) -> bool {
        self.env.homes.iter().any(|home| {
            let Ok(entries) = std::fs::read_dir(home.join("sgp-sessions")) else {
                return false;
            };
            entries.flatten().any(|entry| {
                let path = entry.path();
                path.extension()
                    .is_some_and(|extension| extension == "json")
                    && session_has_open_tx(&path, repo)
            })
        })
    }

    fn bash(&self, command: &str) -> Decision {
        let mut cwd = self.cwd.clone();
        for segment in split_command(command) {
            for target in &segment.redirects {
                if !is_device(target) && self.is_tracked(&resolve(&cwd, target)) {
                    return Decision::deny(SHELL_WRITE_HINT);
                }
            }
            let words = strip_command_prefixes(&segment.words);
            let Some((program, args)) = words.split_first() else {
                continue;
            };
            let decision = match program_name(program) {
                "cd" => {
                    if let Some(dir) = args.first() {
                        cwd = resolve(&cwd, dir);
                    }
                    Decision::Allow
                }
                "git" => self.git(&cwd, args),
                "rg" | "ag" | "ack" if self.reads => self.search(&cwd, args, segment.piped, true),
                "grep" | "egrep" | "fgrep" if self.reads => {
                    self.search(&cwd, args, segment.piped, false)
                }
                "sed" => self.sed(&cwd, args),
                "tee" => self.any_tracked(&cwd, args.iter().filter(|arg| !arg.starts_with('-'))),
                _ => Decision::Allow,
            };
            if decision != Decision::Allow {
                return decision;
            }
        }
        Decision::Allow
    }

    fn any_tracked<'a>(&self, cwd: &Path, mut paths: impl Iterator<Item = &'a String>) -> Decision {
        if paths.any(|path| !is_device(path) && self.is_tracked(&resolve(cwd, path))) {
            Decision::deny(SHELL_WRITE_HINT)
        } else {
            Decision::Allow
        }
    }

    fn git(&self, cwd: &Path, args: &[String]) -> Decision {
        let mut dir = cwd.to_path_buf();
        let mut args = args.iter();
        let subcommand = loop {
            let Some(arg) = args.next() else {
                return Decision::Allow;
            };
            match arg.as_str() {
                "-C" => {
                    if let Some(path) = args.next() {
                        dir = resolve(&dir, path);
                    }
                }
                "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
                | "--config-env" => {
                    args.next();
                }
                flag if flag.starts_with('-') => {}
                subcommand => break subcommand,
            }
        };
        let rest: Vec<&str> = args.map(String::as_str).collect();
        let Some(repo) = self.repo_for(&dir) else {
            return Decision::Allow;
        };
        let rewrites_history = match subcommand {
            "worktree" => return Decision::deny(WORKTREE_HINT),
            "commit" | "rebase" | "push" => true,
            "merge" => rest.contains(&"--squash"),
            _ => false,
        };
        if rewrites_history && self.has_open_tx(&repo) {
            Decision::deny(OPEN_TX_HINT)
        } else {
            Decision::Allow
        }
    }

    /// `rg`/`grep`-style searches: the first positional is the pattern unless `-e`/`-f` gave it.
    fn search(&self, cwd: &Path, args: &[String], piped: bool, defaults_to_cwd: bool) -> Decision {
        let parsed = parse_tool_args(
            args,
            SEARCH_VALUE_FLAGS,
            &["-e", "-f", "--regexp", "--file"],
        );
        let mut paths: Vec<PathBuf> = parsed
            .operands(parsed.pattern_from_flag)
            .iter()
            .map(|path| resolve(cwd, path))
            .collect();
        if paths.is_empty() {
            let recursive = args.iter().any(|arg| {
                arg == "--recursive"
                    || arg == "--dereference-recursive"
                    || (arg.starts_with('-')
                        && !arg.starts_with("--")
                        && (arg.contains('r') || arg.contains('R')))
            });
            // Without paths, piped input and non-recursive `grep` search stdin, not the tree.
            if piped || !(defaults_to_cwd || recursive) {
                return Decision::Allow;
            }
            paths.push(cwd.to_path_buf());
        }
        if paths.iter().any(|path| self.is_tracked_source(path)) {
            Decision::deny(READ_HINT)
        } else {
            Decision::Allow
        }
    }

    /// `sed -i` writes its file operands; other `sed` runs only print.
    fn sed(&self, cwd: &Path, args: &[String]) -> Decision {
        let in_place = args.iter().any(|arg| {
            arg == "--in-place"
                || arg.starts_with("--in-place=")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('i'))
        });
        if !in_place {
            return Decision::Allow;
        }
        let parsed = parse_tool_args(
            args,
            &["-e", "-f", "--expression", "--file", "-l", "--line-length"],
            &["-e", "-f", "--expression", "--file"],
        );
        self.any_tracked(
            cwd,
            parsed.operands(parsed.pattern_from_flag).iter().copied(),
        )
    }
}

/// Flags of `rg` / `grep` / `ag` that take a separate value argument.
const SEARCH_VALUE_FLAGS: &[&str] = &[
    "-e",
    "-f",
    "-g",
    "-t",
    "-T",
    "-m",
    "-A",
    "-B",
    "-C",
    "-j",
    "-M",
    "--regexp",
    "--file",
    "--glob",
    "--iglob",
    "--type",
    "--type-not",
    "--max-count",
    "--context",
    "--after-context",
    "--before-context",
    "--max-depth",
    "--include",
    "--exclude",
    "--exclude-dir",
];

#[derive(Debug, Default)]
struct ToolArgs<'a> {
    positionals: Vec<&'a String>,
    pattern_from_flag: bool,
}

impl<'a> ToolArgs<'a> {
    /// Path operands: every positional, or all but the leading pattern/script.
    fn operands(&self, all: bool) -> &[&'a String] {
        if all {
            &self.positionals
        } else {
            self.positionals.get(1..).unwrap_or_default()
        }
    }
}

fn parse_tool_args<'a>(
    args: &'a [String],
    value_flags: &[&str],
    pattern_flags: &[&str],
) -> ToolArgs<'a> {
    let mut parsed = ToolArgs::default();
    let mut args = args.iter();
    let mut options_done = false;
    while let Some(arg) = args.next() {
        if options_done || arg == "-" || !arg.starts_with('-') {
            parsed.positionals.push(arg);
            continue;
        }
        if arg == "--" {
            options_done = true;
            continue;
        }
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        let attached_short_value = !arg.starts_with("--") && arg.len() > 2;
        let flag = if attached_short_value {
            arg.get(..2).unwrap_or(arg)
        } else {
            name
        };
        if pattern_flags.contains(&flag) {
            parsed.pattern_from_flag = true;
        }
        if value_flags.contains(&flag) && !attached_short_value && !arg.contains('=') {
            args.next();
        }
    }
    parsed
}

fn program_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn is_device(path: &str) -> bool {
    path.starts_with("/dev/") || path.eq_ignore_ascii_case("nul")
}

/// Drops leading `VAR=value` assignments and transparent wrappers such as `env` or `sudo`.
fn strip_command_prefixes(words: &[String]) -> &[String] {
    let mut rest = words;
    while let Some((first, tail)) = rest.split_first() {
        let assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && !name.starts_with('-'));
        let wrapper = matches!(
            first.as_str(),
            "env" | "sudo" | "time" | "nohup" | "command" | "exec" | "builtin" | "nice"
        );
        if assignment || wrapper {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

/// One simple command of a shell line.
#[derive(Debug, Default, PartialEq, Eq)]
struct Segment {
    words: Vec<String>,
    /// Output redirect targets (`>`, `>>`, `&>`).
    redirects: Vec<String>,
    /// Standard input comes from a pipe.
    piped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordRole {
    Argument,
    OutputTarget,
    InputSource,
}

#[derive(Debug, Default)]
struct Splitter {
    segments: Vec<Segment>,
    current: Segment,
    word: String,
    in_word: bool,
    role: Option<WordRole>,
    /// Here-document delimiters whose bodies start after the current line.
    heredocs: Vec<String>,
}

impl Splitter {
    fn finish_word(&mut self) {
        if !self.in_word {
            return;
        }
        let word = std::mem::take(&mut self.word);
        self.in_word = false;
        match self.role.take().unwrap_or(WordRole::Argument) {
            WordRole::Argument => self.current.words.push(word),
            WordRole::OutputTarget => self.current.redirects.push(word),
            WordRole::InputSource => {}
        }
    }

    fn finish_segment(&mut self, next_piped: bool) {
        self.finish_word();
        self.role = None;
        let segment = std::mem::take(&mut self.current);
        if !segment.words.is_empty() || !segment.redirects.is_empty() {
            self.segments.push(segment);
        }
        self.current.piped = next_piped;
    }
}

/// Splits a shell command line into simple commands with quote-aware words and redirects.
/// It is a heuristic for the guard, not a shell: expansions stay literal text.
fn split_command(command: &str) -> Vec<Segment> {
    let mut state = Splitter::default();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                state.finish_segment(false);
                // Here-document bodies are data (often code piped to `sgp edit`), not commands.
                for delimiter in std::mem::take(&mut state.heredocs) {
                    loop {
                        let mut line = String::new();
                        let mut ended = true;
                        for c in chars.by_ref() {
                            if c == '\n' {
                                ended = false;
                                break;
                            }
                            line.push(c);
                        }
                        if ended || line.trim() == delimiter {
                            break;
                        }
                    }
                }
            }
            ';' => state.finish_segment(false),
            '|' => {
                let piped = !matches!(chars.peek(), Some('|'));
                if !piped {
                    chars.next();
                }
                state.finish_segment(piped);
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                state.finish_word();
                state.role = Some(WordRole::OutputTarget);
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                state.finish_segment(false);
            }
            '>' => {
                // A bare file-descriptor number before `>` is not an argument.
                if state.in_word && state.word.chars().all(|c| c.is_ascii_digit()) {
                    state.word.clear();
                    state.in_word = false;
                }
                state.finish_word();
                if matches!(chars.peek(), Some('>' | '|')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    // `>&2`: duplicates a descriptor, no file.
                    chars.next();
                    while chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '-')
                    {
                        chars.next();
                    }
                } else {
                    state.role = Some(WordRole::OutputTarget);
                }
            }
            '<' => {
                state.finish_word();
                state.role = Some(WordRole::InputSource);
                if chars.peek() == Some(&'<') {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        // `<<<` here-string: the next word is the input.
                        chars.next();
                    } else {
                        state.role = None;
                        if chars.peek() == Some(&'-') {
                            chars.next();
                        }
                        state.heredocs.push(read_heredoc_delimiter(&mut chars));
                    }
                }
            }
            '\'' => {
                state.in_word = true;
                for quoted in chars.by_ref() {
                    if quoted == '\'' {
                        break;
                    }
                    state.word.push(quoted);
                }
            }
            '"' => {
                state.in_word = true;
                while let Some(quoted) = chars.next() {
                    match quoted {
                        '"' => break,
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                            if let Some(escaped) = chars.next() {
                                state.word.push(escaped);
                            }
                        }
                        other => state.word.push(other),
                    }
                }
            }
            '\\' => {
                state.in_word = true;
                if let Some(escaped) = chars.next()
                    && escaped != '\n'
                {
                    state.word.push(escaped);
                }
            }
            '#' if !state.in_word => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
            }
            c if c.is_whitespace() => state.finish_word(),
            c => {
                state.in_word = true;
                state.word.push(c);
            }
        }
    }
    state.finish_segment(false);
    state.segments
}

/// Reads a here-document delimiter word, dropping its quotes.
fn read_heredoc_delimiter(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
        chars.next();
    }
    let mut delimiter = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
            break;
        }
        chars.next();
        if !matches!(c, '\'' | '"' | '\\') {
            delimiter.push(c);
        }
    }
    delimiter
}

/// Basic `.gitignore` / `.sace/ignore` rules: `*`, `?` and `**` globs, anchoring by `/`.
/// Negations are ignored, which only ever keeps a path guarded.
#[derive(Debug, Default)]
struct IgnoreRules {
    patterns: Vec<(String, bool)>,
}

impl IgnoreRules {
    fn load(root: &Path) -> Self {
        let mut rules = Self::default();
        for file in [root.join(".gitignore"), root.join(".sace").join("ignore")] {
            if let Ok(text) = std::fs::read_to_string(file) {
                rules.add(&text);
            }
        }
        rules
    }

    fn add(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let line = line.trim_end_matches('/');
            let line = line.strip_prefix("**/").unwrap_or(line);
            let (pattern, anchored) = match line.strip_prefix('/') {
                Some(pattern) => (pattern, true),
                None => (line, line.contains('/')),
            };
            if !pattern.is_empty() {
                self.patterns.push((pattern.to_string(), anchored));
            }
        }
    }

    /// Whether the repo-relative path `parts` (or one of its parent directories) is ignored.
    fn matches(&self, parts: &[String]) -> bool {
        self.patterns.iter().any(|(pattern, anchored)| {
            if *anchored {
                (1..=parts.len()).any(|depth| {
                    glob_match(pattern.as_bytes(), parts[..depth].join("/").as_bytes())
                })
            } else {
                parts
                    .iter()
                    .any(|part| glob_match(pattern.as_bytes(), part.as_bytes()))
            }
        })
    }
}

/// Glob match where `*` and `?` stay within one path segment and `**` crosses segments.
fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => {
            let (crosses, rest) = match rest.split_first() {
                Some((b'*', rest)) => (true, rest),
                _ => (false, rest),
            };
            for start in 0..=text.len() {
                if glob_match(rest, &text[start..]) {
                    return true;
                }
                if !crosses && text.get(start) == Some(&b'/') {
                    return false;
                }
            }
            false
        }
        Some((b'?', rest)) => {
            matches!(text.split_first(), Some((first, tail)) if *first != b'/' && glob_match(rest, tail))
        }
        Some((expected, rest)) => {
            matches!(text.split_first(), Some((first, tail)) if first == expected && glob_match(rest, tail))
        }
    }
}

/// Whether `dir/.mcp.json` or `dir/.cursor/mcp.json` configures a SACE MCP server.
fn mcp_config_mentions_sace(dir: &Path) -> bool {
    [dir.join(".mcp.json"), dir.join(".cursor").join("mcp.json")]
        .iter()
        .any(|file| {
            let Ok(text) = std::fs::read_to_string(file) else {
                return false;
            };
            let Ok(config) = serde_json::from_str::<Value>(&text) else {
                return false;
            };
            let servers = config.get("mcpServers").and_then(Value::as_object);
            servers.into_iter().flatten().any(|(name, server)| {
                let command = server.get("command").and_then(Value::as_str).unwrap_or("");
                let url = server.get("url").and_then(Value::as_str).unwrap_or("");
                name.to_ascii_lowercase().contains("sace")
                    || program_name(command).starts_with("sace")
                    || url.contains("/v1/repos/")
            })
        })
}

/// Whether the sticky `sgp` session file at `path` holds an open transaction for `repo`.
fn session_has_open_tx(path: &Path, repo: &SaceRepo) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(session) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    if session.get("tx_id").is_none_or(Value::is_null) {
        return false;
    }
    let field = |keys: &[&str]| -> Vec<String> {
        keys.iter()
            .filter_map(|key| session.get(key).and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    };
    let ids = field(&["repo_id", "repo"]);
    let roots = field(&["repo_root", "root", "cwd"]);
    if roots
        .iter()
        .any(|root| canonical_best_effort(&lexical(Path::new(root))).starts_with(&repo.root))
    {
        return true;
    }
    match &repo.repo_id {
        Some(id) => {
            ids.iter().any(|session_id| session_id == id) || (ids.is_empty() && roots.is_empty())
        }
        // A repository found only through its MCP config has no id to compare: assume the
        // open transaction may belong to it rather than risk losing staged work.
        None => roots.is_empty(),
    }
}

/// `raw` resolved against `base`, normalized, and canonicalized as far as it exists.
fn resolve(base: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    canonical_best_effort(&lexical(&joined))
}

/// Folds `.` and `..` components without touching the file system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Canonicalizes the longest existing ancestor of `path` and re-appends the rest, so paths
/// through a symlinked temp directory compare equal to registry entries.
fn canonical_best_effort(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut missing = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            missing.push(name);
        }
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            canonical.extend(missing.iter().rev());
            return canonical;
        }
        current = parent;
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::{
        Decision, GuardEnv, GuardOptions, MUTATION_HINT, OPEN_TX_HINT, READ_HINT, SHELL_WRITE_HINT,
        WORKTREE_HINT, denial_json, evaluate_hook, glob_match, parse_payload, split_command,
    };
    use serde_json::{Value, json};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct Fixture {
        base: PathBuf,
        repo: PathBuf,
        home: PathBuf,
        outside: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("sace-hook-guard-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let repo = base.join("repo");
            let home = base.join("home");
            let outside = base.join("elsewhere");
            for dir in [
                repo.join("src"),
                repo.join(".sace"),
                repo.join(".git"),
                home.join("data"),
                outside.clone(),
            ] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(repo.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
            fs::write(repo.join(".gitignore"), "/scratch/\n*.tmp\n").unwrap();
            fs::write(outside.join("notes.rs"), "fn main() {}\n").unwrap();
            let registry = json!({
                "version": 1,
                "repos": [{"repo_id": "demo", "repo_root": repo, "adapters": []}],
            });
            fs::write(home.join("data/registry.json"), registry.to_string()).unwrap();
            Self {
                base,
                repo,
                home,
                outside,
            }
        }

        fn env(&self) -> GuardEnv {
            GuardEnv {
                bypass: false,
                guard_reads: true,
                homes: vec![self.home.clone()],
                cwd: None,
            }
        }

        fn decide(&self, tool: &str, input: Value) -> Decision {
            self.decide_with(tool, input, GuardOptions::default(), &self.env())
        }

        fn decide_with(
            &self,
            tool: &str,
            input: Value,
            options: GuardOptions,
            env: &GuardEnv,
        ) -> Decision {
            let mut payload = json!({"tool_name": tool, "cwd": self.repo});
            payload["tool_input"] = input;
            evaluate_hook(&payload, options, env)
        }

        fn bash(&self, command: &str) -> Decision {
            self.decide("Bash", json!({"command": command}))
        }

        fn write_session(&self, name: &str, session: &Value) {
            let dir = self.home.join("sgp-sessions");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{name}.json")), session.to_string()).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn denied_with(decision: &Decision, hint: &str) -> bool {
        decision == &Decision::Deny(hint.to_string())
    }

    fn path(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn hook_guard_allows_everything_outside_sace_repos() {
        let fixture = Fixture::new("outside");
        let payload = |tool: &str, input: Value| json!({"tool_name": tool, "tool_input": input, "cwd": fixture.outside});
        let env = fixture.env();
        for (tool, input) in [
            (
                "Edit",
                json!({"file_path": "notes.rs", "old_string": "a", "new_string": "b"}),
            ),
            (
                "Write",
                json!({"file_path": path(&fixture.outside.join("new.rs"))}),
            ),
            ("Read", json!({"file_path": "notes.rs"})),
            ("Grep", json!({"pattern": "main"})),
            (
                "Bash",
                json!({"command": "git worktree add ../wt && rg main ."}),
            ),
        ] {
            let decision = evaluate_hook(&payload(tool, input), GuardOptions::default(), &env);
            assert_eq!(decision, Decision::Allow, "{tool}");
        }
        // Writing an outside path from inside the repository is allowed too.
        let outside = path(&fixture.outside.join("notes.rs"));
        assert_eq!(
            fixture.decide("Write", json!({"file_path": outside})),
            Decision::Allow
        );
        assert_eq!(
            fixture.decide("Write", json!({"file_path": "../elsewhere/x.rs"})),
            Decision::Allow
        );
    }

    #[test]
    fn hook_guard_bypass_env_allows_everything() {
        let fixture = Fixture::new("bypass");
        let env = GuardEnv {
            bypass: true,
            ..fixture.env()
        };
        let options = GuardOptions::default();
        for (tool, input) in [
            ("Edit", json!({"file_path": "src/lib.rs"})),
            ("Read", json!({"file_path": "src/lib.rs"})),
            ("Bash", json!({"command": "git worktree add ../wt"})),
        ] {
            assert_eq!(
                fixture.decide_with(tool, input, options, &env),
                Decision::Allow
            );
        }
    }

    #[test]
    fn hook_guard_denies_raw_mutations_of_tracked_paths() {
        let fixture = Fixture::new("mutations");
        let lib = path(&fixture.repo.join("src/lib.rs"));
        for (tool, input) in [
            (
                "Edit",
                json!({"file_path": lib, "old_string": "demo", "new_string": "x"}),
            ),
            ("Edit", json!({"file_path": "src/lib.rs"})),
            (
                "Write",
                json!({"file_path": "src/new_module.rs", "content": "fn x() {}"}),
            ),
            (
                "MultiEdit",
                json!({"file_path": "./src/../src/lib.rs", "edits": []}),
            ),
            (
                "NotebookEdit",
                json!({"notebook_path": "src/analysis.ipynb"}),
            ),
        ] {
            let decision = fixture.decide(tool, input);
            assert!(
                denied_with(&decision, MUTATION_HINT),
                "{tool}: {decision:?}"
            );
        }
        let Decision::Deny(reason) = fixture.decide("Write", json!({"file_path": lib})) else {
            panic!("tracked write must be denied");
        };
        assert!(reason.contains("sgp edit") && reason.contains("SACE_BYPASS_GUARD=1"));
    }

    #[test]
    fn hook_guard_allows_mutations_of_exempt_and_ignored_paths() {
        let fixture = Fixture::new("exempt");
        fs::write(
            fixture.repo.join(".sace/ignore"),
            "# local notes\ndocs/drafts/\n",
        )
        .unwrap();
        for file in [
            ".sace/session.json",
            ".git/config",
            "target/debug/build.rs",
            "node_modules/pkg/index.js",
            "crates/x/target/out.rs",
            "scratch/notes.md",
            "src/cache.tmp",
            "docs/drafts/plan.md",
            "../elsewhere/notes.rs",
        ] {
            let decision = fixture.decide("Write", json!({"file_path": file}));
            assert_eq!(decision, Decision::Allow, "{file}");
        }
        // Anchored patterns only match at the root.
        let decision = fixture.decide("Write", json!({"file_path": "src/scratch/keep.rs"}));
        assert!(denied_with(&decision, MUTATION_HINT));
        assert_eq!(fixture.decide("Edit", json!({})), Decision::Allow);
    }

    #[test]
    fn hook_guard_denies_raw_reads_unless_mutations_only() {
        let fixture = Fixture::new("reads");
        for (tool, input) in [
            ("Read", json!({"file_path": "src/lib.rs"})),
            ("Grep", json!({"pattern": "demo", "path": "src"})),
            ("Grep", json!({"pattern": "demo"})),
            ("Glob", json!({"pattern": "**/*.rs"})),
        ] {
            let decision = fixture.decide(tool, input);
            assert!(denied_with(&decision, READ_HINT), "{tool}: {decision:?}");
        }
        let mutations_only = GuardOptions {
            mutations_only: true,
            ..GuardOptions::default()
        };
        let reads_off = GuardEnv {
            guard_reads: false,
            ..fixture.env()
        };
        for (options, env) in [
            (mutations_only, fixture.env()),
            (GuardOptions::default(), reads_off),
        ] {
            let read = json!({"file_path": "src/lib.rs"});
            assert_eq!(
                fixture.decide_with("Read", read, options, &env),
                Decision::Allow
            );
            let grep = json!({"pattern": "demo"});
            assert_eq!(
                fixture.decide_with("Grep", grep, options, &env),
                Decision::Allow
            );
            let decision =
                fixture.decide_with("Bash", json!({"command": "rg demo src/"}), options, &env);
            assert_eq!(decision, Decision::Allow);
            // Writes stay guarded.
            let write = json!({"file_path": "src/lib.rs"});
            let decision = fixture.decide_with("Write", write, options, &env);
            assert!(denied_with(&decision, MUTATION_HINT));
        }
        for file in [
            ".git/HEAD",
            ".sace/ignore",
            "server.log",
            "../elsewhere/notes.rs",
        ] {
            assert_eq!(
                fixture.decide("Read", json!({"file_path": file})),
                Decision::Allow,
                "{file}"
            );
        }
        assert_eq!(
            fixture.decide("Grep", json!({"pattern": "x", "path": ".git"})),
            Decision::Allow
        );
    }

    #[test]
    fn hook_guard_bash_steers_worktrees_searches_and_shell_writes() {
        let fixture = Fixture::new("bash");
        let outside = path(&fixture.outside);
        let denied = [
            ("git worktree add ../wt -b topic", WORKTREE_HINT),
            ("git -C src worktree list", WORKTREE_HINT),
            ("rg foo src/", READ_HINT),
            ("rg foo", READ_HINT),
            ("grep -rn foo .", READ_HINT),
            ("cd src && grep -R demo", READ_HINT),
            ("FOO=1 sudo rg -t rust demo", READ_HINT),
            ("sed -i 's/demo/x/' src/lib.rs", SHELL_WRITE_HINT),
            ("sed -i.bak -e 's/a/b/' src/lib.rs", SHELL_WRITE_HINT),
            ("echo hi > src/lib.rs", SHELL_WRITE_HINT),
            ("echo hi >>src/new.rs", SHELL_WRITE_HINT),
            ("cat <<'EOF' > src/gen.rs\nfn x() {}\nEOF", SHELL_WRITE_HINT),
            ("cat <<EOF\nx > y\nEOF\nrg demo src", READ_HINT),
            ("printf x | tee -a src/lib.rs", SHELL_WRITE_HINT),
        ];
        for (command, hint) in denied {
            let decision = fixture.bash(command);
            assert!(denied_with(&decision, hint), "{command}: {decision:?}");
        }
        let allowed = [
            "sgp grep foo".to_string(),
            "sgp edit src/lib.rs::demo < /dev/stdin".to_string(),
            "sgp edit src/lib.rs::demo <<'EOF'\npub fn demo() -> bool { 1 > 0 } // rg x src\nEOF"
                .to_string(),
            "sgp edit src/lib.rs::demo <<-\"END\" && git status\n\tlet a = b >> c;\n\tEND"
                .to_string(),
            "sgp write-file src/new.rs <<< 'fn x() {}'".to_string(),
            "sace sgp --json '{\"steps\":[]}'".to_string(),
            "git status".to_string(),
            "git diff && git log --oneline -5".to_string(),
            "git fetch origin".to_string(),
            "cargo nextest run -p sace-server 2>&1 | grep -E 'FAIL|PASS'".to_string(),
            "cargo test > /dev/null 2>&1".to_string(),
            "npm test; pytest -q".to_string(),
            "sed -n 1,20p src/lib.rs".to_string(),
            "echo hi > scratch/out.txt".to_string(),
            "echo '> src/lib.rs' # quoted".to_string(),
            "grep demo".to_string(),
            format!("rg demo {outside}"),
            format!("cd {outside} && rg demo && echo x > notes.rs"),
            "git rebase origin/main".to_string(),
            "git commit -am wip && git push".to_string(),
        ];
        for command in &allowed {
            assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
        }
    }

    #[test]
    fn hook_guard_git_history_commands_respect_open_sticky_tx() {
        let fixture = Fixture::new("sticky");
        let history = [
            "git rebase origin/main",
            "git commit -m wip",
            "git push origin HEAD",
            "git merge --squash topic",
            "git -c user.name=x commit --amend",
        ];
        for command in history {
            assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
        }
        fixture.write_session(
            "closed",
            &json!({"session_id": "a", "repo_id": "demo", "tx_id": null}),
        );
        fixture.write_session(
            "other",
            &json!({"session_id": "b", "repo_id": "other", "tx_id": 9}),
        );
        fs::write(fixture.home.join("sgp-sessions/garbage.json"), "{not json").unwrap();
        for command in history {
            assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
        }
        fixture.write_session(
            "open",
            &json!({"session_id": "c", "repo_id": "demo", "tx_id": 42, "ref_name": "feat"}),
        );
        for command in history {
            let decision = fixture.bash(command);
            assert!(
                denied_with(&decision, OPEN_TX_HINT),
                "{command}: {decision:?}"
            );
        }
        let Decision::Deny(reason) = fixture.bash("git rebase -i HEAD~3") else {
            panic!("rebase with an open tx must be denied");
        };
        assert!(reason.contains("sgp commit") && reason.contains("sgp export-git"));
        // Read-only Git stays allowed, and other repositories are unaffected.
        assert_eq!(fixture.bash("git status && git log"), Decision::Allow);
        let outside = path(&fixture.outside);
        assert_eq!(
            fixture.bash(&format!("git -C {outside} commit -m x")),
            Decision::Allow
        );
    }

    #[test]
    fn hook_guard_recognizes_repos_by_mcp_config() {
        let fixture = Fixture::new("mcp");
        let project = fixture.base.join("project");
        fs::create_dir_all(project.join("src")).unwrap();
        let file = path(&project.join("src/main.rs"));
        let decide = |env: &GuardEnv| {
            let payload = json!({"tool_name": "Edit", "tool_input": {"file_path": file}, "cwd": fixture.outside});
            evaluate_hook(&payload, GuardOptions::default(), env)
        };
        let config = json!({"mcpServers": {"other": {"command": "node", "args": ["server.js"]}}});
        fs::write(project.join(".mcp.json"), config.to_string()).unwrap();
        assert_eq!(decide(&fixture.env()), Decision::Allow);
        let config = json!({"mcpServers": {"sace": {"command": "sace-server", "args": ["proxy", "--auto-repo"]}}});
        fs::write(project.join(".mcp.json"), config.to_string()).unwrap();
        assert!(denied_with(&decide(&fixture.env()), MUTATION_HINT));
        // Unregistered repositories without SACE config stay unguarded, even without a home.
        fs::remove_file(project.join(".mcp.json")).unwrap();
        fs::create_dir_all(project.join(".cursor")).unwrap();
        fs::write(project.join(".cursor/mcp.json"), "not json").unwrap();
        let env = GuardEnv {
            homes: Vec::new(),
            ..fixture.env()
        };
        assert_eq!(decide(&env), Decision::Allow);
    }

    #[test]
    fn hook_guard_fails_open_on_malformed_payloads() {
        for input in ["", "   \n", "not json", "[1,2]", "42", "{\"tool_name\":"] {
            assert!(parse_payload(input).is_err(), "{input:?}");
        }
        let fixture = Fixture::new("malformed");
        let env = fixture.env();
        let options = GuardOptions::default();
        let repo = path(&fixture.repo);
        for payload in [
            json!({}),
            json!({"tool_name": 7}),
            json!({"tool_name": "Edit"}),
            json!({"tool_name": "Edit", "tool_input": "src/lib.rs", "cwd": repo}),
            json!({"tool_name": "Edit", "tool_input": {"file_path": 3}, "cwd": repo}),
            json!({"tool_name": "Bash", "tool_input": {"command": ["rg"]}, "cwd": repo}),
            json!({"tool_name": "Bash", "tool_input": {"command": "'unterminated \\"}, "cwd": repo}),
            json!({"tool_name": "Write", "tool_input": {"file_path": "x"}, "cwd": ""}),
        ] {
            assert_eq!(
                evaluate_hook(&payload, options, &env),
                Decision::Allow,
                "{payload}"
            );
        }
        assert!(parse_payload("{\"tool_name\":\"Read\"}").is_ok());
    }

    #[test]
    fn hook_guard_denial_json_matches_claude_code_protocol() {
        let output = denial_json(MUTATION_HINT);
        assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            output["hookSpecificOutput"]["permissionDecisionReason"],
            "Use `sgp edit` / `sgp write-file` instead of raw file writes in this SACE repo (set SACE_BYPASS_GUARD=1 to bypass)."
        );
    }

    #[test]
    fn hook_guard_shell_splitter_handles_quotes_pipes_and_redirects() {
        let segments = split_command(
            "A=1 echo \"a b\" 'c;d' 2>&1 >> out.txt | grep -v x && cat < in.txt; ls &> all.log",
        );
        let words: Vec<Vec<&str>> = segments
            .iter()
            .map(|segment| segment.words.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            words,
            [
                vec!["A=1", "echo", "a b", "c;d"],
                vec!["grep", "-v", "x"],
                vec!["cat"],
                vec!["ls"],
            ]
        );
        assert_eq!(segments[0].redirects, ["out.txt"]);
        assert!(segments[1].piped && !segments[2].piped);
        assert_eq!(segments[3].redirects, ["all.log"]);
        assert!(glob_match(b"*.tmp", b"cache.tmp"));
        assert!(!glob_match(b"*.tmp", b"dir/cache.tmp"));
        assert!(glob_match(b"docs/**/*.md", b"docs/a/b/c.md"));
        assert!(glob_match(b"build?", b"build1"));
    }
}
