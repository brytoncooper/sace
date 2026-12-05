//! The native `sgp` terminal CLI (#293): plain-text verbs over the canonical `sgp` MCP tool.
//!
//! `sgp grep foo`, `sgp read @s1`, `sgp edit @s1 <<'EOF'`, `sgp diff`, `sgp commit -m msg` each
//! build one SGP pipeline, so a shell user never hand-escapes JSON. Three pieces make that work:
//!
//! - a dedicated std-only argument parser ([`parse`]) that supports `--` passthrough
//!   (`sgp test -- cargo test -p foo`), short options (`-m`), `--flag=value`, repeatable options
//!   and values that start with a dash (`sgp edit @s1 --old --flag --new --other`);
//! - a sticky MCP session: the `Mcp-Session-Id` and the open `tx_id` persist per
//!   `(origin, repo, session key)` under `<sace home>/sgp-sessions/`, so `@sN` handles and
//!   transaction ownership survive across invocations, and a `SESSION_NOT_FOUND` (`-32002`)
//!   re-initializes once transparently;
//! - compact plain-text renderers (`path:line  @sN  name  detail`, raw source, unified diffs, test
//!   pass/fail with an output tail); `--json` prints the raw tool reply instead.

use super::Result;
use super::client::{self, LocalDaemonClient};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// `--session` fallback: an explicit per-shell session key.
const SESSION_ENV: &str = "SACE_SGP_SESSION";

/// `--session` fallback after [`SESSION_ENV`]: the Claude Code session running this shell.
const CLAUDE_SESSION_ENV: &str = "CLAUDE_SESSION_ID";

/// Directory (under the sace home) holding one sticky-session file per session key.
const SESSIONS_DIR: &str = "sgp-sessions";

/// Lines of test output shown after a pass/fail verdict.
const TEST_TAIL_LINES: usize = 40;

/// Exit code of a usage error (bad flags or arguments).
const USAGE_EXIT: u8 = 2;

const USAGE: &str = "\
sgp <command> [options]   Plain-text Symbol Graph Protocol client for a SACE daemon

Workflow (main-first + slice_pr):
  Work directly on SACE `main` (zero-config default; no Git worktrees or routine feature branches).
  Read only needed symbols, edit, run affected tests, commit small compiling slices to `main`,
  then cut clean, compiling PRs off `main` with `sgp pr` / `slice_pr`.
  Only branch (`--ref`) for 4 rare cases: (1) throwaway experiments / A/B bake-offs,
  (2) multi-step breaking migrations, (3) shipped release maintenance (`release/v0.1`), or
  (4) quarantined / untrusted runs.

Read:
  grep <pattern> [--prefix <p>] [--limit <n>]      Find text in symbol bodies
  search <query> [--prefix <p>] [--kind <k>] [--limit <n>]
  list [--prefix <p>] [--paths-only] [--limit <n>]  List files (containers)
  callers <target>                                  Who references a symbol
  read <target>... [--no-bodies] [--scope file|symbol]
Write (staged in the sticky transaction on `main` by default):
  edit <target> [--old <s> --new <s> | --body <s> | --file <p> | stdin]
  write-file <path> [--file <p> | stdin] [--overwrite]
  move <from> <to> [--dry-run]
Review and land:
  diff [<from>..<to> | <commit>] [--seam-signals] [--prefix <p>]
  preview                                           Diff + full pre-commit validation
  test [--suite <s> | -- <cmd>...] [--impacted-only]
  commit [-m <msg>]
  pr [--stack] [--draft] [--dry-run] [--title <t>]  Slice & export clean PRs off `main` (`slice_pr`)
  export-git --out <dir> [--branch <b>] [--surgical]
Other:
  run [--file <p> | --json <pipeline> | stdin]      Raw JSON SGP pipeline
  tx [status | abort | rebase]                      The sticky transaction
  hook-guard                                        PreToolUse guard (reads the hook on stdin)

Global options:
  --json              Print the raw JSON reply (hoists top-level `seam_signals` on `diff`)
  --ref <branch>      Target SACE ref (default: `main`; sticky; use only for the 4 rare branch cases)
  --tx <id>           Use this transaction instead of the sticky one
  --no-tx             Ignore (and do not record) the sticky transaction
  --repo <id>         Repository (default: the one containing the current directory)
  --server <url>      Remote SACE server (origin or repository MCP URL)
  --token <t> | --token-file <p>   Bearer token (else $SACE_TOKEN, else the local admin token)
  --session <key>     Sticky-session key (else $SACE_SGP_SESSION, $CLAUDE_SESSION_ID, default)

Targets are @sN handles, path::Name selectors, symbol ids or file paths. Bodies and file content
can come from a heredoc: sgp edit @s1 <<'EOF' ... EOF";

/// One option a command accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Opt {
    long: &'static str,
    short: Option<char>,
    takes_value: bool,
    repeatable: bool,
}

impl Opt {
    const fn flag(long: &'static str) -> Self {
        Self {
            long,
            short: None,
            takes_value: false,
            repeatable: false,
        }
    }

    const fn value(long: &'static str) -> Self {
        Self {
            long,
            short: None,
            takes_value: true,
            repeatable: false,
        }
    }

    const fn short(mut self, short: char) -> Self {
        self.short = Some(short);
        self
    }

    const fn repeatable(mut self) -> Self {
        self.repeatable = true;
        self
    }
}

/// Options every command accepts (a command's own option of the same name wins).
const GLOBAL_OPTS: &[Opt] = &[
    Opt::flag("json"),
    Opt::flag("help").short('h'),
    Opt::flag("no-tx"),
    Opt::value("tx"),
    Opt::value("ref").short('r'),
    Opt::value("repo"),
    Opt::value("server"),
    Opt::value("token"),
    Opt::value("token-file"),
    Opt::value("session"),
];

/// One `sgp` subcommand: its options and positional arity.
#[derive(Debug)]
struct Command {
    name: &'static str,
    opts: &'static [Opt],
    min_positional: usize,
    max_positional: usize,
    /// Whether arguments after `--` are a passthrough argv (else they are positional).
    passthrough: bool,
}

const fn command(
    name: &'static str,
    opts: &'static [Opt],
    min_positional: usize,
    max_positional: usize,
) -> Command {
    Command {
        name,
        opts,
        min_positional,
        max_positional,
        passthrough: false,
    }
}

const PREFIX: Opt = Opt::value("prefix");
const NO_OPTS: &[Opt] = &[];
const GREP_OPTS: &[Opt] = &[PREFIX, Opt::value("limit").short('n')];
const SEARCH_OPTS: &[Opt] = &[PREFIX, Opt::value("kind"), Opt::value("limit").short('n')];

const LIST_OPTS: &[Opt] = &[
    PREFIX,
    Opt::flag("paths-only"),
    Opt::value("limit").short('n'),
];

const READ_OPTS: &[Opt] = &[
    Opt::flag("no-bodies"),
    Opt::value("scope"),
    Opt::value("target").repeatable(),
];

const EDIT_OPTS: &[Opt] = &[
    Opt::value("old"),
    Opt::value("new"),
    Opt::value("body"),
    Opt::value("file").short('f'),
    Opt::flag("validate"),
];

const WRITE_FILE_OPTS: &[Opt] = &[
    Opt::value("file").short('f'),
    Opt::flag("overwrite"),
    Opt::flag("validate"),
];

const MOVE_OPTS: &[Opt] = &[Opt::flag("dry-run")];
const DIFF_OPTS: &[Opt] = &[Opt::flag("seam-signals"), PREFIX];
const TEST_OPTS: &[Opt] = &[Opt::value("suite"), Opt::flag("impacted-only")];
const COMMIT_OPTS: &[Opt] = &[Opt::value("message").short('m')];

const PR_OPTS: &[Opt] = &[
    Opt::flag("stack"),
    Opt::flag("draft"),
    Opt::flag("dry-run"),
    Opt::value("title"),
];

const EXPORT_OPTS: &[Opt] = &[
    Opt::value("out").short('o'),
    Opt::value("branch"),
    Opt::flag("surgical"),
];

const RUN_OPTS: &[Opt] = &[
    Opt::value("file").short('f'),
    Opt::value("json"),
    Opt::flag("validate"),
];

const COMMANDS: &[Command] = &[
    command("grep", GREP_OPTS, 1, 1),
    command("search", SEARCH_OPTS, 1, 1),
    command("list", LIST_OPTS, 0, 0),
    command("callers", NO_OPTS, 1, 1),
    command("read", READ_OPTS, 0, usize::MAX),
    command("edit", EDIT_OPTS, 1, 1),
    command("write-file", WRITE_FILE_OPTS, 1, 1),
    command("move", MOVE_OPTS, 2, 2),
    command("diff", DIFF_OPTS, 0, 1),
    command("preview", NO_OPTS, 0, 0),
    Command {
        name: "test",
        opts: TEST_OPTS,
        min_positional: 0,
        max_positional: 0,
        passthrough: true,
    },
    command("commit", COMMIT_OPTS, 0, 0),
    command("pr", PR_OPTS, 0, 0),
    command("export-git", EXPORT_OPTS, 0, 0),
    command("run", RUN_OPTS, 0, 0),
    command("tx", NO_OPTS, 0, 1),
];

/// A parsed command line.
#[derive(Debug, Default, PartialEq, Eq)]
struct Parsed {
    command: &'static str,
    positional: Vec<String>,
    values: BTreeMap<&'static str, Vec<String>>,
    flags: BTreeSet<&'static str>,
    /// The argv after `--`, for commands that run one (`sgp test -- cargo test`).
    passthrough: Option<Vec<String>>,
}

impl Parsed {
    fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    /// The value of a non-repeatable option (the parser rejects a repeat).
    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    /// Every value of a repeatable option, in order.
    fn values(&self, name: &str) -> &[String] {
        self.values.get(name).map_or(&[], Vec::as_slice)
    }
}

/// A usage error: printed with a pointer to `sgp --help`, exit code 2.
#[derive(Debug)]
struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (see `sgp --help`)", self.0)
    }
}

impl std::error::Error for UsageError {}

fn usage(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(UsageError(message.into()))
}

fn find_opt<'a>(command: Option<&'a Command>, long: &str) -> Option<&'a Opt> {
    command
        .into_iter()
        .flat_map(|command| command.opts)
        .chain(GLOBAL_OPTS)
        .find(|opt| opt.long == long)
}

fn find_short(command: Option<&Command>, short: char) -> Option<&Opt> {
    command
        .into_iter()
        .flat_map(|command| command.opts)
        .chain(GLOBAL_OPTS)
        .find(|opt| opt.short == Some(short))
}

/// The index of the subcommand word: the first argument that is neither an option nor the value
/// of a global option. `None` when there is none (e.g. `sgp --help`).
fn command_index(raw: &[String]) -> Option<usize> {
    let mut index = 0;
    while index < raw.len() {
        let arg = raw[index].as_str();
        if arg == "--" {
            return None;
        }
        let takes_value = if let Some(long) = arg.strip_prefix("--") {
            !long.contains('=') && find_opt(None, long).is_some_and(|opt| opt.takes_value)
        } else if let Some(short) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            let mut chars = short.chars();
            let first = chars.next();
            chars.as_str().is_empty()
                && first
                    .and_then(|short| find_short(None, short))
                    .is_some_and(|opt| opt.takes_value)
        } else {
            return Some(index);
        };
        index += if takes_value { 2 } else { 1 };
    }
    None
}

/// Parse `raw` (the arguments after the program name). `hook-guard` is not parsed here: its
/// arguments are forwarded verbatim (see [`sgp_entry`]).
fn parse(raw: &[String]) -> Result<Parsed> {
    let command_at = command_index(raw);
    let command = match command_at {
        Some(at) => {
            let name = raw[at].as_str();
            let found = COMMANDS
                .iter()
                .find(|command| command.name == name)
                .ok_or_else(|| usage(format!("unknown command `{name}`")))?;
            Some(found)
        }
        None => None,
    };
    let mut parsed = Parsed {
        command: command.map_or("help", |command| command.name),
        ..Parsed::default()
    };
    let mut args = raw
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != command_at)
        .map(|(_, arg)| arg);
    let context = command.map_or_else(|| "sgp".to_string(), |c| format!("sgp {}", c.name));
    while let Some(arg) = args.next() {
        if arg == "--" {
            let rest: Vec<String> = args.by_ref().cloned().collect();
            if command.is_some_and(|command| command.passthrough) {
                parsed.passthrough = Some(rest);
            } else {
                parsed.positional.extend(rest);
            }
            break;
        }
        let (opt, inline, spelled) = if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            let opt = find_opt(command, name)
                .ok_or_else(|| usage(format!("unknown option --{name} for `{context}`")))?;
            (opt, inline, format!("--{name}"))
        } else if let Some(short) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            let mut chars = short.chars();
            let letter = chars.next().unwrap_or('-');
            let opt = find_short(command, letter)
                .ok_or_else(|| usage(format!("unknown option -{letter} for `{context}`")))?;
            let attached = chars.as_str();
            let inline = (!attached.is_empty())
                .then(|| attached.strip_prefix('=').unwrap_or(attached).to_string());
            (opt, inline, format!("-{letter}"))
        } else {
            parsed.positional.push(arg.clone());
            continue;
        };
        if opt.takes_value {
            // The next argument is the value even when it starts with a dash.
            let value = match inline {
                Some(value) => value,
                None => args
                    .next()
                    .cloned()
                    .ok_or_else(|| usage(format!("{spelled} needs a value")))?,
            };
            let values = parsed.values.entry(opt.long).or_default();
            if !values.is_empty() && !opt.repeatable {
                return Err(usage(format!("{spelled} given more than once")));
            }
            values.push(value);
        } else if inline.is_some() {
            return Err(usage(format!("{spelled} takes no value")));
        } else {
            parsed.flags.insert(opt.long);
        }
    }
    if let Some(command) = command {
        let count = parsed.positional.len();
        if count < command.min_positional {
            return Err(usage(format!("`{context}` is missing an argument")));
        }
        if count > command.max_positional {
            let extra = &parsed.positional[command.max_positional];
            return Err(usage(format!(
                "unexpected argument `{extra}` for `{context}`"
            )));
        }
    }
    Ok(parsed)
}

/// The global options of one invocation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Global {
    json: bool,
    no_tx: bool,
    tx: Option<u64>,
    ref_name: Option<String>,
    repo: Option<String>,
    server: Option<String>,
    token: Option<String>,
    token_file: Option<String>,
    session: Option<String>,
}

impl Global {
    fn from_parsed(parsed: &Parsed) -> Result<Self> {
        let tx = parsed
            .value("tx")
            .map(|id| {
                id.parse::<u64>()
                    .map_err(|_| usage(format!("--tx must be a transaction number, not `{id}`")))
            })
            .transpose()?;
        if tx.is_some() && parsed.flag("no-tx") {
            return Err(usage("choose one of --tx and --no-tx"));
        }
        if parsed.value("token").is_some() && parsed.value("token-file").is_some() {
            return Err(usage("choose one of --token and --token-file"));
        }
        let owned = |name: &str| parsed.value(name).map(str::to_string);
        Ok(Self {
            // `sgp run --json <pipeline>` takes a value: raw output is implied there.
            json: parsed.flag("json") || parsed.command == "run",
            no_tx: parsed.flag("no-tx"),
            tx,
            ref_name: owned("ref"),
            repo: owned("repo"),
            server: owned("server"),
            token: owned("token"),
            token_file: owned("token-file"),
            session: owned("session"),
        })
    }
}

/// `--session` > `$SACE_SGP_SESSION` > `$CLAUDE_SESSION_ID` > `default` (empty values skipped).
fn session_key(explicit: Option<&str>, env: impl Fn(&str) -> Option<String>) -> String {
    explicit
        .map(str::to_string)
        .into_iter()
        .chain(env(SESSION_ENV))
        .chain(env(CLAUDE_SESSION_ENV))
        .map(|key| key.trim().to_string())
        .find(|key| !key.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

/// Lowercase hex SHA-256 of `origin \0 repo \0 session_key`: the sticky-session file stem.
fn session_digest(origin: &str, repo: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(origin.as_bytes());
    hasher.update([0]);
    hasher.update(repo.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    let mut hex = String::with_capacity(64);
    let digest = hasher.finalize();
    for byte in digest.as_slice() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// `<home>/sgp-sessions/<sha256(origin \0 repo \0 key)>.json`.
fn session_path(home: &Path, origin: &str, repo: &str, key: &str) -> PathBuf {
    home.join(SESSIONS_DIR)
        .join(format!("{}.json", session_digest(origin, repo, key)))
}

/// What one sticky session remembers between invocations. `tx_id` and `repo_id` are read by
/// `sgp hook-guard` to detect an open transaction for the hook's repository.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SessionState {
    session_id: Option<String>,
    protocol_version: Option<String>,
    tx_id: Option<u64>,
    ref_name: Option<String>,
    repo_id: String,
    origin: String,
    session_key: String,
    updated_at_ms: u64,
}

impl SessionState {
    /// The state saved at `path`; a missing or unreadable file starts a fresh session.
    fn load(path: &Path) -> Option<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                eprintln!("sgp: warning: ignoring {}: {error}", path.display());
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(state) => Some(state),
            Err(error) => {
                eprintln!("sgp: warning: ignoring corrupt {}: {error}", path.display());
                None
            }
        }
    }

    /// Write the state atomically, owner-only (`0600`).
    fn save(&mut self, path: &Path) -> Result<()> {
        self.updated_at_ms = now_ms();
        super::write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Record what a pipeline reply says about the transaction and branch. A reply only clears
    /// the saved `tx_id` when the request ran in that transaction.
    fn absorb(&mut self, payload: &Value, body: &Value, record_ref: bool) {
        let result = &body["result"];
        match result["tx_alive"].as_bool() {
            Some(true) => {
                if let Some(id) = result["tx_id"].as_u64() {
                    self.tx_id = Some(id);
                }
            }
            Some(false) => {
                let sent = payload.pointer("/tx/tx_id").and_then(Value::as_u64);
                if sent.is_some() && sent == self.tx_id {
                    self.tx_id = None;
                }
            }
            None => {}
        }
        if record_ref && let Some(ref_name) = payload.pointer("/tx/ref").and_then(Value::as_str) {
            self.ref_name = Some(ref_name.to_string());
        }
    }
}

fn now_ms() -> u64 {
    use sace_engine::Clock as _;
    sace_mcp::SystemClock.now_ms()
}

/// Starting JSON-RPC request id for this CLI process.
///
/// The HTTP proxy hashes `(session_id, id, params)` into `Idempotency-Key`, so resetting `id` to
/// `1` on every `sgp` invocation would cause the server to replay stale responses for repeated
/// commands (`sgp diff`, `sgp test`, `sgp read`) within a sticky session. Seeding from wall time,
/// process id, and an atomic counter keeps sequential and concurrent invocations distinct while
/// staying inside IEEE-754 safe integer range (`1..=2^53-1`).
fn fresh_request_id() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    const MAX_SAFE_ID: u64 = (1u64 << 53) - 1;

    let mut hasher = Sha256::new();
    hasher.update(now_ms().to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_le_bytes(),
    );
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    (u64::from_le_bytes(bytes) & MAX_SAFE_ID).max(1)
}

/// How to (re)build a client for the repository's MCP endpoint.
#[derive(Debug, Clone)]
enum Endpoint {
    Local {
        token: String,
        repo: String,
    },
    Remote {
        url: String,
        token: String,
        ca: Option<PathBuf>,
    },
}

impl Endpoint {
    fn client(&self) -> Result<LocalDaemonClient> {
        match self {
            Self::Local { token, repo } => LocalDaemonClient::local_with_token(token, Some(repo)),
            Self::Remote { url, token, ca } => {
                Ok(LocalDaemonClient::remote(url, token, ca.clone())?.with_token_file_hint())
            }
        }
    }
}

/// The resolved server, repository and endpoint of one invocation.
#[derive(Debug)]
struct Target {
    endpoint: Endpoint,
    origin: String,
    repo: String,
}

/// `--token`, else `--token-file`, else a non-empty `$SACE_TOKEN`.
fn explicit_token(global: &Global) -> Result<Option<String>> {
    if let Some(token) = &global.token {
        let token = token.trim();
        if token.is_empty() {
            return Err(usage("--token is empty"));
        }
        return Ok(Some(token.to_string()));
    }
    if let Some(path) = &global.token_file {
        return Ok(Some(client::read_token_file(Path::new(path))?));
    }
    Ok(std::env::var(client::TOKEN_ENV)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty()))
}

/// `scheme://authority` of `server`, and the repository named by a `/v1/repos/<id>/sgp` path.
fn split_server(server: &str) -> Result<(String, Option<String>)> {
    let uri: http::Uri = server
        .parse()
        .map_err(|_| usage(format!("--server `{server}` is not a URL")))?;
    let scheme = uri
        .scheme_str()
        .filter(|scheme| matches!(*scheme, "http" | "https"))
        .ok_or_else(|| usage("--server must start with http:// or https://"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| usage("--server needs a host"))?;
    let origin = format!("{scheme}://{authority}");
    if let Some(id) = uri
        .path()
        .strip_prefix("/v1/repos/")
        .and_then(|path| path.strip_suffix("/sgp"))
    {
        return Ok((origin, Some(id.to_string())));
    }
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err(usage(
            "--server must be a server origin or a repository SGP URL",
        ));
    }
    Ok((origin, None))
}

/// Resolve where this invocation goes. Without `--server`, the local daemon is started first
/// when it is down; a remote `--server` is never started.
async fn resolve_target(home: &Path, global: &Global) -> Result<Target> {
    let token = explicit_token(global)?;
    if let Some(server) = &global.server {
        let token =
            token.ok_or_else(|| usage("--server needs --token, --token-file or $SACE_TOKEN"))?;
        let (origin, url_repo) = split_server(server)?;
        let ca = std::env::var_os("SACE_CA_PEM").map(PathBuf::from);
        if let (Some(url_repo), Some(repo)) = (&url_repo, &global.repo)
            && url_repo != repo
        {
            return Err(usage("--repo must match the repository in --server"));
        }
        let repo = match url_repo.or_else(|| global.repo.clone()) {
            Some(repo) => repo,
            None => {
                LocalDaemonClient::remote(&origin, &token, ca.clone())?
                    .with_token_file_hint()
                    .repo(None)
                    .await?
            }
        };
        crate::registry::validate_repo_id(&repo)?;
        return Ok(Target {
            endpoint: Endpoint::Remote {
                url: format!("{origin}/v1/repos/{repo}/sgp"),
                token,
                ca,
            },
            origin,
            repo,
        });
    }
    let api = super::daemon::ensure_local_started(home).await?;
    let repo = match &global.repo {
        Some(repo) => repo.clone(),
        None => api.repo(None).await?,
    };
    crate::registry::validate_repo_id(&repo)?;
    let token = match token {
        Some(token) => token,
        None => client::read_admin_token(home)?,
    };
    Ok(Target {
        endpoint: Endpoint::Local {
            token,
            repo: repo.clone(),
        },
        origin: format!("http://{}", client::bind()?),
        repo,
    })
}

/// A sticky MCP session on one repository endpoint.
#[derive(Debug)]
struct McpSession {
    endpoint: Endpoint,
    client: LocalDaemonClient,
    state: SessionState,
    path: PathBuf,
    next_id: u64,
}

impl McpSession {
    /// Load the saved sticky session state for `(origin, repo, key)` with zero handshake.
    fn open(home: &Path, target: Target, key: &str) -> Result<Self> {
        let path = session_path(home, &target.origin, &target.repo, key);
        let mut state = SessionState::load(&path).unwrap_or_else(|| SessionState {
            repo_id: target.repo.clone(),
            origin: target.origin.clone(),
            session_key: key.to_string(),
            ..SessionState::default()
        });
        if state.session_id.as_deref().is_none_or(str::is_empty) {
            state.session_id = Some(key.to_string());
        }
        Ok(Self {
            client: target.endpoint.client()?,
            endpoint: target.endpoint,
            state,
            path,
            next_id: fresh_request_id(),
        })
    }

    fn next_id(&mut self) -> u64 {
        const MAX_SAFE_ID: u64 = (1u64 << 53) - 1;
        let id = self.next_id;
        self.next_id = if id >= MAX_SAFE_ID { 1 } else { id + 1 };
        id
    }

    /// POST the pipeline `build` makes from the current state directly to `/v1/repos/{repo}/sgp`.
    async fn call(
        &mut self,
        build: &dyn Fn(&SessionState) -> Result<Value>,
        record_tx: bool,
        record_ref: bool,
        allow_retry_without_tx: bool,
        command: &str,
    ) -> Result<(Value, bool)> {
        let _ = &self.endpoint;
        for attempt in 0..2 {
            let payload = build(&self.state)?;
            let req_id = self.next_id();
            let idem_key = format!("sgp-{command}-{req_id}");
            let session_header = self
                .state
                .session_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.state.session_key)
                .to_owned();
            let (status, _headers, reply) =
                send_with_progress(&self.client, &payload, &session_header, &idem_key, command)
                    .await?;
            if reply.get("error").is_some_and(Value::is_object) && reply.get("result").is_none() {
                let error = &reply["error"];
                let code = error.get("code").and_then(Value::as_str).unwrap_or("");
                let sent_tx = payload.pointer("/tx/tx_id").and_then(Value::as_u64);
                let stale_tx = sent_tx.is_some()
                    && matches!(status, http::StatusCode::GONE | http::StatusCode::FORBIDDEN)
                    && matches!(code, "lease_expired" | "forbidden");
                if stale_tx && attempt == 0 {
                    let old_tx = self.state.tx_id.take().or(sent_tx);
                    let _ = self.state.save(&self.path);
                    if let Some(old_tx) = old_tx {
                        if !allow_retry_without_tx {
                            return Err(format!(
                                "tx {old_tx} was discarded (expired or unknown); re-stage your edits before running `sgp {command}`"
                            )
                            .into());
                        }
                        eprintln!("sgp: tx {old_tx} expired; retrying without transaction");
                        continue;
                    }
                }
                if record_tx
                    && (error.pointer("/data/tx_alive") == Some(&json!(true))
                        || error.get("tx_alive") == Some(&json!(true)))
                    && let Some(id) = error
                        .pointer("/data/tx_id")
                        .or_else(|| error.get("tx_id"))
                        .and_then(Value::as_u64)
                {
                    self.state.tx_id = Some(id);
                    let _ = self.state.save(&self.path);
                }
                return Err(format_rpc_error(error, self.state.tx_id).into());
            }
            let (body, passed) = super::sgp_cmd::decode_reply(&reply)?;
            if record_tx {
                self.state.absorb(&payload, &body, record_ref);
            }
            self.state.save(&self.path)?;
            return Ok((body, passed));
        }
        Err("SGP request failed after retrying".into())
    }
}

/// The `tx` block of a pipeline: the sticky (or `--tx`) transaction and branch. Failed steps
/// keep the transaction open so one typo never discards staged work (`sgp tx abort` does).
fn tx_block(global: &Global, state: &SessionState, ref_override: Option<&str>) -> Value {
    let mut tx = Map::new();
    tx.insert("auto_rebase".into(), json!(true));
    tx.insert("auto_abort_on_error".into(), json!(false));
    if !global.no_tx
        && let Some(id) = global.tx.or(state.tx_id)
    {
        tx.insert("tx_id".into(), json!(id));
    }
    if let Some(ref_name) = ref_override
        .or(global.ref_name.as_deref())
        .or(state.ref_name.as_deref())
    {
        tx.insert("ref".into(), json!(ref_name));
    }
    Value::Object(tx)
}

/// Commands that do not depend on a discarded transaction and can safely retry on a fresh session.
fn can_retry_after_tx_loss(parsed: &Parsed) -> bool {
    match parsed.command {
        "list" | "grep" | "search" | "callers" | "export-git" => true,
        "read" => parsed.positional.iter().all(|arg| !arg.starts_with('@')),
        "diff" => !parsed.positional.is_empty(),
        _ => false,
    }
}

/// Read a body / file content: `--body` / `--json` inline, else `--file`, else piped stdin.
/// An interactive terminal on stdin fails fast instead of waiting for input forever.
fn read_input(
    what: &str,
    inline: Option<&str>,
    file: Option<&str>,
    stdin_is_terminal: bool,
    stdin: &mut dyn Read,
) -> Result<String> {
    if let Some(inline) = inline {
        return Ok(inline.to_string());
    }
    if let Some(file) = file {
        return std::fs::read_to_string(file)
            .map_err(|error| format!("cannot read {file}: {error}").into());
    }
    if stdin_is_terminal {
        return Err(usage(format!(
            "{what}: stdin is a terminal; pass the content with --file <path> or pipe it in, \
             e.g. sgp {what} ... <<'EOF'"
        )));
    }
    let mut input = String::new();
    stdin.read_to_string(&mut input)?;
    Ok(input)
}

fn read_stdin_input(what: &str, inline: Option<&str>, file: Option<&str>) -> Result<String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    read_input(what, inline, file, terminal, &mut stdin.lock())
}

/// Whether `target` names a file rather than a symbol (`@sN`, `path::Name`, `sym_…`).
fn is_file_target(target: &str) -> bool {
    !(target.starts_with("@s") || target.starts_with("sym_") || target.contains("::"))
}

/// An absolute `out_dir` for `export_git` (the daemon resolves paths from its own cwd).
fn absolute(path: &str) -> Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// What one plain-text command sends.
#[derive(Debug, PartialEq)]
enum Plan {
    /// SGP steps under the sticky `tx` block.
    Steps(Vec<Value>),
    /// A raw pipeline (`sgp run`); a missing `tx` block gets the sticky one.
    Raw(Value),
    /// Print the saved session (`sgp tx status`); no server call.
    TxStatus,
}

/// Where a command's body or file content comes from: `(command, inline, file) -> content`.
type InputSource<'a> = dyn Fn(&str, Option<&str>, Option<&str>) -> Result<String> + 'a;

/// Translate a parsed command into SGP steps. `input` supplies piped/heredoc content.
fn plan(parsed: &Parsed, has_tx: bool, input: &InputSource<'_>) -> Result<Plan> {
    let pos = |index: usize| parsed.positional.get(index).map_or("", String::as_str);
    let mut step = Map::new();
    let mut put = |key: &str, value: Value| {
        step.insert(key.to_string(), value);
    };
    let prefix = parsed.value("prefix");
    match parsed.command {
        "grep" => {
            put("op", json!("grep"));
            put("pattern", json!(pos(0)));
            if let Some(prefix) = prefix {
                put("prefix", json!(prefix));
            }
        }
        "search" => {
            put("op", json!("search"));
            put("query", json!(pos(0)));
            if let Some(prefix) = prefix {
                put("prefix", json!(prefix));
            }
            if let Some(kind) = parsed.value("kind") {
                put("kind", json!(kind));
            }
        }
        "list" => {
            put("op", json!("list"));
            if let Some(prefix) = prefix {
                put("prefix", json!(prefix));
            }
            if parsed.flag("paths-only") {
                put("paths_only", json!(true));
            }
        }
        "callers" => {
            put("op", json!("callers"));
            put("target", json!(pos(0)));
        }
        "read" => {
            let targets: Vec<&String> = parsed
                .positional
                .iter()
                .chain(parsed.values("target"))
                .collect();
            let Some(first) = targets.first() else {
                return Err(usage("`sgp read` needs a target"));
            };
            let scope = match parsed.value("scope") {
                Some(scope @ ("file" | "symbol")) => scope,
                Some(other) => {
                    return Err(usage(format!(
                        "--scope must be file or symbol, not `{other}`"
                    )));
                }
                None if targets.iter().all(|target| is_file_target(target)) => "file",
                None => "symbol",
            };
            put("op", json!("read"));
            put("scope", json!(scope));
            if targets.len() == 1 {
                put("target", json!(first));
            } else {
                put("targets", json!(targets));
            }
            if parsed.flag("no-bodies") {
                put("bodies", json!(false));
            } else if parsed.value("scope") == Some("file") {
                put("bodies", json!(true));
            }
        }
        "edit" => {
            let target = pos(0);
            put("op", json!("edit"));
            match (parsed.value("old"), parsed.value("new")) {
                (Some(old), Some(new)) => {
                    if parsed.value("body").is_some() || parsed.value("file").is_some() {
                        return Err(usage("--old/--new cannot be combined with a body"));
                    }
                    let key = if is_file_target(target) {
                        "path"
                    } else {
                        "target"
                    };
                    put(key, json!(target));
                    put("old", json!(old));
                    put("new", json!(new));
                }
                (None, None) => {
                    if is_file_target(target) {
                        return Err(usage(
                            "a file takes --old/--new; use `sgp write-file` to replace it whole",
                        ));
                    }
                    if parsed.value("body").is_some() && parsed.value("file").is_some() {
                        return Err(usage("choose one of --body and --file"));
                    }
                    let body = input("edit", parsed.value("body"), parsed.value("file"))?;
                    put("target", json!(target));
                    put("body", json!(body));
                }
                _ => return Err(usage("--old and --new go together")),
            }
            if parsed.flag("validate") {
                put("validate", json!(true));
            }
        }
        "write-file" => {
            let content = input("write-file", None, parsed.value("file"))?;
            put("op", json!("write_file"));
            put("path", json!(pos(0)));
            put("content", json!(content));
            if parsed.flag("overwrite") {
                put("overwrite", json!(true));
            }
            if parsed.flag("validate") {
                put("validate", json!(true));
            }
        }
        "move" => {
            put("op", json!("move"));
            put("moves", json!([{"from_path": pos(0), "to_path": pos(1)}]));
            if parsed.flag("dry-run") {
                put("dry_run", json!(true));
            }
        }
        "diff" => {
            put("op", json!("diff"));
            let range = parsed.positional.first();
            match range.map(|range| range.split_once("..")) {
                Some(Some((from, to))) => {
                    if !from.is_empty() {
                        put("from", json!(from));
                    }
                    if !to.is_empty() {
                        put("to", json!(to));
                    }
                }
                Some(None) => put("commit_id", json!(pos(0))),
                None => {}
            }
            let tx_diff = range.is_none() && has_tx;
            if let Some(prefix) = prefix {
                put(if tx_diff { "path" } else { "path_prefix" }, json!(prefix));
            }
            if parsed.flag("seam-signals") {
                if tx_diff {
                    return Err(usage(
                        "--seam-signals needs a <from>..<to> range or a commit",
                    ));
                }
                put("seam_signals", json!(true));
            }
        }
        "preview" => {
            return Ok(Plan::Steps(vec![
                json!({"op": "diff"}),
                json!({"op": "preview"}),
            ]));
        }
        "test" => {
            put("op", json!("test"));
            match (parsed.value("suite"), &parsed.passthrough) {
                (Some(_), Some(_)) => return Err(usage("choose one of --suite and -- <cmd>")),
                (Some(suite), None) => put("suite", json!(suite)),
                (None, Some(argv)) if !argv.is_empty() => put("command", json!(argv)),
                _ => return Err(usage("`sgp test` needs --suite <s> or -- <cmd>...")),
            }
            if parsed.flag("impacted-only") {
                put("impacted_only", json!(true));
            }
        }
        "commit" => {
            if !has_tx {
                return Err("no open transaction to commit; stage an edit first".into());
            }
            put("op", json!("commit"));
            if let Some(message) = parsed.value("message") {
                put("message", json!(message));
            }
        }
        "pr" => {
            put("op", json!("pr"));
            for (flag, key) in [
                ("stack", "stack"),
                ("draft", "draft"),
                ("dry-run", "dry_run"),
            ] {
                if parsed.flag(flag) {
                    put(key, json!(true));
                }
            }
            if let Some(title) = parsed.value("title") {
                put("title", json!(title));
            }
        }
        "export-git" => {
            let out = parsed
                .value("out")
                .ok_or_else(|| usage("`sgp export-git` needs --out <dir>"))?;
            put("op", json!("export_git"));
            put("out_dir", json!(absolute(out)?));
            if parsed.flag("surgical") {
                put("surgical", json!(true));
            }
        }
        "run" => {
            if parsed.value("file").is_some() && parsed.value("json").is_some() {
                return Err(usage("choose one of --file, --json and stdin"));
            }
            let text = input("run", parsed.value("json"), parsed.value("file"))?;
            let mut payload: Value = serde_json::from_str(&text)
                .map_err(|error| format!("the pipeline is not valid JSON: {error}"))?;
            let Some(obj) = payload.as_object_mut() else {
                return Err("the pipeline must be a JSON object".into());
            };
            if parsed.flag("validate") {
                obj.insert("validate".into(), json!(true));
            }
            return Ok(Plan::Raw(payload));
        }
        "tx" => match parsed.positional.first().map_or("status", String::as_str) {
            "status" => return Ok(Plan::TxStatus),
            action @ ("abort" | "rebase") => {
                if !has_tx {
                    return Err(format!("no open transaction to {action}").into());
                }
                put("op", json!(action));
            }
            other => {
                return Err(usage(format!(
                    "`sgp tx` takes status, abort or rebase, not `{other}`"
                )));
            }
        },
        other => return Err(usage(format!("unknown command `{other}`"))),
    }
    if let Some(limit) = parsed.value("limit") {
        let limit: u64 = limit
            .parse()
            .ok()
            .filter(|limit| *limit > 0)
            .ok_or_else(|| usage(format!("--limit must be a positive integer, got `{limit}`")))?;
        put("limit", json!(limit));
    }
    Ok(Plan::Steps(vec![Value::Object(step)]))
}

/// What a command prints and whether it succeeded.
#[derive(Debug, Default, PartialEq, Eq)]
struct Rendered {
    stdout: String,
    stderr: String,
    ok: bool,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Collapse runs of whitespace (multi-line contracts) onto one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `path:line  @sN  name  detail`.
fn row(out: &mut String, item: &Value, line: Option<u64>, detail: &str) {
    let path = item["path"].as_str().unwrap_or("?");
    let handle = item["handle"].as_str().unwrap_or("-");
    let name = item["name"]
        .as_str()
        .or_else(|| item["display_name"].as_str())
        .unwrap_or_default();
    let line = line
        .or_else(|| item["source_line"].as_u64())
        .map_or_else(String::new, |line| format!(":{line}"));
    let _ = writeln!(out, "{path}{line}  {handle}  {name}  {}", one_line(detail));
}

fn render_grep(result: &Value, out: &mut String) {
    for hit in result["hits"].as_array().into_iter().flatten() {
        let lines: Vec<&Value> = hit["lines"].as_array().into_iter().flatten().collect();
        if lines.is_empty() {
            row(out, hit, None, "");
        }
        for line in lines {
            row(out, hit, line["file_line"].as_u64(), text(line, "text"));
        }
    }
}

fn render_search(result: &Value, out: &mut String) {
    for item in result["matches"].as_array().into_iter().flatten() {
        row(out, item, None, text(item, "contract"));
    }
}

fn render_callers(result: &Value, out: &mut String) {
    for item in result["callers"].as_array().into_iter().flatten() {
        let site = &item["call_site"];
        let detail = site["text"]
            .as_str()
            .unwrap_or_else(|| text(item, "contract"));
        row(out, item, site["file_line"].as_u64(), detail);
    }
}

fn render_list(result: &Value, out: &mut String) {
    for item in result["containers"].as_array().into_iter().flatten() {
        if let Some(path) = item.as_str() {
            let _ = writeln!(out, "{path}");
        } else {
            let path = text(item, "path");
            let language = text(item, "language");
            if let (Some(declarations), Some(synthetic)) =
                (item["declarations"].as_u64(), item["synthetic"].as_u64())
            {
                let _ = write!(
                    out,
                    "{path}  {language}  {declarations} declarations, {synthetic} synthetic"
                );
                if let Some(lines) = item["physical_lines"].as_u64() {
                    let _ = write!(out, ", {lines} lines");
                }
                out.push('\n');
            } else {
                let members = item["member_count"].as_u64().unwrap_or_default();
                let _ = writeln!(out, "{path}  {language}  {members} entries");
            }
        }
    }
}

fn render_outline(container: &Value, out: &mut String) {
    if let Some(files) = container["files"].as_object() {
        for source in files.values().filter_map(Value::as_str) {
            out.push_str(source);
            if !source.ends_with('\n') {
                out.push('\n');
            }
        }
        return;
    }
    let path = text(container, "path");
    let _ = writeln!(out, "// {path}");
    let _ = writeln!(
        out,
        "// Body: sgp read '{path}::Symbol' | Full source: sgp read '{path}' --scope file"
    );
    for import in container["external_imports"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let _ = writeln!(out, "{}", import.as_str().unwrap_or_default());
    }
    for item in container["outline"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "{}  {}  {}",
            item["handle"].as_str().unwrap_or("-"),
            text(item, "name"),
            one_line(text(item, "contract"))
        );
    }
}

fn render_read(result: &Value, out: &mut String) {
    if result.get("outline").is_some() || result.get("files").is_some() {
        render_outline(result, out);
        return;
    }
    if let Some(containers) = result["containers"].as_array() {
        for container in containers {
            render_outline(container, out);
        }
        return;
    }
    for (index, entry) in result["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let symbol = &entry["symbol"];
        if index > 0 {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "// {}:{}  {}  {}",
            text(entry, "path"),
            entry["source_line"].as_u64().unwrap_or_default(),
            symbol["handle"].as_str().unwrap_or("-"),
            text(symbol, "display_name")
        );
        if let Some(body) = symbol["body"].as_str() {
            out.push_str(body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        } else {
            let surface = symbol
                .pointer("/contract/surface")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let _ = writeln!(out, "{}", one_line(surface));
        }
    }
}

/// The unified diff of a `diff_tx` / `diff_refs` result; `None` when nothing changed.
fn render_diff(result: &Value, out: &mut String) -> bool {
    let start = out.len();
    if let Some(unified) = result["unified_diff"]
        .as_str()
        .filter(|diff| !diff.is_empty())
    {
        out.push_str(unified);
    } else {
        for key in ["symbols", "imports", "files"] {
            for entry in result[key].as_array().into_iter().flatten() {
                if let Some(diff) = entry["diff"].as_str().filter(|diff| !diff.is_empty()) {
                    out.push_str(diff);
                    if !diff.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
        }
    }
    if let Some(signals) = result
        .get("seam_signals")
        .or_else(|| result.pointer("/value/seam_signals"))
        .filter(|signals| !signals.is_null())
    {
        let _ = writeln!(
            out,
            "# seam signals\n{}",
            serde_json::to_string_pretty(signals).unwrap_or_default()
        );
    }
    out.len() > start
}

fn render_diagnostics(result: &Value, err: &mut String) {
    for key in ["diagnostics", "head_diagnostics", "advisory_diagnostics"] {
        for item in result[key].as_array().into_iter().flatten() {
            let message = item["message"]
                .as_str()
                .map_or_else(|| item.to_string(), str::to_string);
            let severity = item["severity"].as_str().unwrap_or("diagnostic");
            let place = match (item["path"].as_str(), item["line"].as_u64()) {
                (Some(path), Some(line)) => format!("{path}:{line}: "),
                (Some(path), None) => format!("{path}: "),
                _ => String::new(),
            };
            let _ = writeln!(err, "{severity}: {place}{message}");
        }
    }
}

/// The last `lines` lines of `text`.
fn tail(text: &str, lines: usize) -> &str {
    let body = text.trim_end_matches('\n');
    match body.rmatch_indices('\n').nth(lines.saturating_sub(1)) {
        Some((index, _)) => &text[index + 1..],
        None => text,
    }
}

/// `test passed` / `test failed` and the tail of each command's output.
fn render_test(result: &Value, out: &mut String) -> bool {
    if matches!(result["status"].as_str(), Some("queued" | "running")) {
        let _ = writeln!(
            out,
            "test {}: job {}",
            text(result, "status"),
            result["job_id"].as_str().unwrap_or("?")
        );
        return true;
    }
    let passed = result["passed"] == true;
    let commands: Vec<&Value> = match result["commands"].as_array() {
        Some(commands) => commands.iter().collect(),
        None => vec![result],
    };
    for command in commands {
        if let Some(argv) = command["argv"]
            .as_array()
            .or_else(|| command["command"].as_array())
        {
            let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
            let _ = writeln!(out, "$ {}", words.join(" "));
        }
        for stream in ["stdout", "stderr"] {
            let output = text(command, stream);
            if !output.trim().is_empty() {
                out.push_str(tail(output, TEST_TAIL_LINES));
                if !output.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    let _ = writeln!(out, "test {}", if passed { "passed" } else { "failed" });
    passed
}

/// The commit id a `commit` result names.
fn commit_id(result: &Value) -> Option<&str> {
    ["commit_id", "commit", "head", "new_head"]
        .iter()
        .find_map(|key| result[*key].as_str())
}

fn render_warnings(body: &Value, err: &mut String) {
    let warnings = &body["warnings"];
    for key in [
        "shown",
        "sibling_additions",
        "branch_additions",
        "in_flight_overlap",
    ] {
        for item in warnings[key].as_array().into_iter().flatten() {
            let _ = writeln!(
                err,
                "warning: {}",
                item.as_str()
                    .map_or_else(|| item.to_string(), str::to_string)
            );
        }
    }
    if let Some(more) = warnings["overflow_count"].as_u64().filter(|more| *more > 0) {
        let _ = writeln!(err, "warning: {more} more not shown");
    }
}

/// Render one pipeline reply for `command`.
fn render(command: &str, body: &Value, passed: bool, json_output: bool) -> Rendered {
    let mut rendered = Rendered {
        ok: passed,
        ..Rendered::default()
    };
    render_warnings(body, &mut rendered.stderr);
    if json_output {
        let mut owned = None;
        if command == "diff"
            && body.is_object()
            && body.get("seam_signals").is_none()
            && let Some(signals) = body
                .pointer("/result/steps")
                .and_then(Value::as_array)
                .and_then(|steps| {
                    steps.iter().rev().find_map(|step| {
                        let res = &step["result"];
                        res.get("seam_signals")
                            .or_else(|| res.pointer("/value/seam_signals"))
                            .filter(|signals| !signals.is_null())
                    })
                })
        {
            let mut top = body.clone();
            if let Some(map) = top.as_object_mut() {
                map.insert("seam_signals".into(), signals.clone());
            }
            owned = Some(top);
        }
        let printed = owned.as_ref().unwrap_or(body);
        rendered.stdout = format!("{printed}\n");
        if !passed {
            render_error(command, &body["result"], &mut rendered);
        }
        return rendered;
    }
    let result = &body["result"];
    if !passed {
        render_error(command, result, &mut rendered);
        return rendered;
    }
    let steps: Vec<&Value> = result["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| &step["result"])
        .collect();
    let last = steps.last().copied().unwrap_or(&Value::Null);
    let out = &mut rendered.stdout;
    match command {
        "grep" => render_grep(last, out),
        "search" => render_search(last, out),
        "callers" => render_callers(last, out),
        "list" => render_list(last, out),
        "read" => render_read(last, out),
        "diff" => {
            if !render_diff(last, out) {
                rendered.stderr.push_str("no changes\n");
            }
        }
        "preview" => {
            if let Some(diff) = steps.first().filter(|_| steps.len() > 1) {
                render_diff(diff, out);
            }
            render_diagnostics(last, &mut rendered.stderr);
            let would_commit = last["would_commit"] == true;
            let _ = writeln!(out, "would_commit: {would_commit}");
            if last["base_stale"] == true {
                let _ = writeln!(out, "base_stale: true (sgp tx rebase)");
            }
            rendered.ok = would_commit;
        }
        "test" => rendered.ok = render_test(last, out),
        "commit" => {
            let _ = writeln!(out, "{}", commit_id(last).unwrap_or("committed"));
        }
        "edit" | "write-file" | "move" | "tx" => {
            if command == "move" {
                // The move plan (new paths, rewritten callers, advisory warnings) is the review.
                let plan = serde_json::to_string_pretty(last).unwrap_or_default();
                let _ = writeln!(out, "{plan}");
            }
            render_diagnostics(last, &mut rendered.stderr);
            if let Some(handle) = last["handle"].as_str() {
                let _ = writeln!(out, "{handle}");
            }
            match result["tx_id"].as_u64() {
                Some(id) if result["tx_alive"] == true => {
                    let _ = writeln!(out, "tx {id} open");
                }
                _ => {
                    let _ = writeln!(out, "ok");
                }
            }
        }
        _ => {
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(last).unwrap_or_default()
            );
        }
    }
    if matches!(command, "list" | "search" | "grep")
        && last["truncated"] == true
        && let (Some(returned), Some(total)) = (last["returned"].as_u64(), last["total"].as_u64())
    {
        let capped = last["total_capped"] == true;
        let plus = if capped { "+" } else { "" };
        let _ = write!(out, "... showing {returned} of {total}{plus} total");
        if last.get("continuation_hint").is_some() {
            let _ = writeln!(out, " (response budget; narrow with --prefix <dir>)");
        } else if capped {
            let _ = writeln!(out, " (narrow with --prefix <dir>)");
        } else {
            let _ = writeln!(out, " (pass --limit {total} or narrow with --prefix <dir>)");
        }
    }
    rendered
}

/// `sgp: <op> failed (<code>): <reason>` + hint; a failed test also shows its output tail.
fn render_error(command: &str, result: &Value, rendered: &mut Rendered) {
    let error = &result["error"];
    let err = &mut rendered.stderr;
    if command == "test" && error["code"] == "test_failed" {
        let mut out = String::new();
        render_test(&error["detail"], &mut out);
        err.push_str(&out);
    }
    let _ = writeln!(
        err,
        "sgp: {} failed ({}): {}",
        error["op"].as_str().unwrap_or(command),
        error["code"].as_str().unwrap_or("error"),
        error["reason"].as_str().unwrap_or("the pipeline failed")
    );
    if let Some(retry_ms) = error["retry_after_ms"].as_u64() {
        let _ = writeln!(
            err,
            "retryable: wait {retry_ms}ms and retry (retry_after_ms={retry_ms})"
        );
    }
    if let Some(hint) = error["fix_hint"].as_str() {
        let _ = writeln!(err, "hint: {hint}");
    }
    if error["code"] == "conflict" {
        let detail = error["detail"].to_string();
        let shown: String = detail.chars().take(2000).collect();
        let _ = writeln!(err, "detail: {shown}");
    }
    if let Some(id) = result["tx_id"]
        .as_u64()
        .filter(|_| result["tx_alive"] == true)
    {
        let _ = writeln!(err, "tx {id} is still open (sgp tx abort discards it)");
    }
}

fn render_tx_status(state: Option<&SessionState>, key: &str) -> String {
    let Some(state) = state else {
        return format!("session {key}: not started\nno open transaction\n");
    };
    let mut out = format!(
        "session {key}: {} on {} ({})\n",
        state.session_id.as_deref().unwrap_or("-"),
        state.repo_id,
        state.origin
    );
    match state.tx_id {
        Some(id) => {
            let _ = writeln!(out, "tx {id} open");
        }
        None => out.push_str("no open transaction\n"),
    }
    if let Some(ref_name) = &state.ref_name {
        let _ = writeln!(out, "ref {ref_name}");
    }
    out
}

async fn run(parsed: &Parsed) -> Result<bool> {
    let global = Global::from_parsed(parsed)?;
    let home = super::home()?;
    let key = session_key(global.session.as_deref(), |name| std::env::var(name).ok());
    let target = resolve_target(&home, &global).await?;
    if parsed.command == "tx"
        && parsed
            .positional
            .first()
            .is_none_or(|action| action == "status")
    {
        let path = session_path(&home, &target.origin, &target.repo, &key);
        let state = SessionState::load(&path);
        if global.json {
            println!("{}", serde_json::to_string(&state)?);
        } else {
            print!("{}", render_tx_status(state.as_ref(), &key));
        }
        return Ok(true);
    }
    let export_branch = if parsed.command == "export-git" {
        parsed.value("branch")
    } else {
        None
    };
    if export_branch.is_some() && global.ref_name.is_some() {
        return Err(usage(
            "use either --branch or --ref with `sgp export-git`, not both",
        ));
    }
    let mut session = McpSession::open(&home, target, &key)?;
    let has_tx = !global.no_tx && (global.tx.is_some() || session.state.tx_id.is_some());
    let plan = plan(parsed, has_tx, &read_stdin_input)?;
    let build = |state: &SessionState| -> Result<Value> {
        let tx = tx_block(&global, state, export_branch);
        Ok(match &plan {
            Plan::Steps(steps) => json!({"tx": tx, "steps": steps}),
            Plan::Raw(payload) => {
                let mut payload = payload.clone();
                if let Some(fields) = payload.as_object_mut() {
                    fields.entry("tx").or_insert(tx);
                }
                payload
            }
            Plan::TxStatus => json!({"tx": tx, "steps": []}),
        })
    };
    let allow_retry_without_tx = can_retry_after_tx_loss(parsed);
    let record_ref = export_branch.is_none();
    let (body, pipeline_ok) = session
        .call(
            &build,
            !global.no_tx,
            record_ref,
            allow_retry_without_tx,
            parsed.command,
        )
        .await?;
    let rendered = render(parsed.command, &body, pipeline_ok, global.json);
    print!("{}", rendered.stdout);
    eprint!("{}", rendered.stderr);
    Ok(rendered.ok)
}

/// `sgp [options] <command> [args]`: the native SGP terminal client.
pub fn sgp_entry(args: &[String]) -> ExitCode {
    if let Some(at) = command_index(args)
        && args[at] == "hook-guard"
    {
        return super::hook_guard::entry(&args[at + 1..]);
    }
    if args.iter().any(|arg| arg == "-V" || arg == "--version") && command_index(args).is_none() {
        println!("sgp {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let parsed = match parse(args) {
        Ok(parsed) if parsed.command == "help" || parsed.flag("help") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("sgp: {error}");
            return ExitCode::from(USAGE_EXIT);
        }
    };
    crate::tls::install_crypto_provider();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("sgp: cannot start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(&parsed)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("sgp: {error}");
            if error.is::<UsageError>() {
                ExitCode::from(USAGE_EXIT)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn format_rpc_error(error: &Value, active_tx_id: Option<u64>) -> String {
    const DEFAULT_MS: u64 = 1_000;
    const PRESSURE_RED_MS: u64 = 5_000;
    let message = error["message"]
        .as_str()
        .unwrap_or("server returned an MCP error");
    let retry_after_ms = ["/retry_after_ms", "/data/retry_after_ms"]
        .into_iter()
        .find_map(|ptr| error.pointer(ptr).and_then(Value::as_u64))
        .or_else(|| {
            ["/retry_after_secs", "/data/retry_after_secs"]
                .into_iter()
                .find_map(|ptr| error.pointer(ptr).and_then(Value::as_u64))
                .map(|secs| secs.saturating_mul(1_000))
        });
    let reason = error
        .pointer("/data/reason")
        .and_then(Value::as_str)
        .or_else(|| error["code"].as_str());
    let http_status = error.pointer("/data/http_status").and_then(Value::as_u64);
    let lower = message.to_ascii_lowercase();
    let is_transient = retry_after_ms.is_some()
        || matches!(http_status, Some(429 | 503))
        || reason.is_some_and(|tag| {
            tag.eq_ignore_ascii_case("budget_full")
                || tag.eq_ignore_ascii_case("pressure_red")
                || tag.eq_ignore_ascii_case("no_free_compile_slot")
                || tag.eq_ignore_ascii_case("test_shed_under_pressure")
                || tag.eq_ignore_ascii_case("sqlite_busy")
                || tag.eq_ignore_ascii_case("sqlite_locked")
                || tag.eq_ignore_ascii_case("overloaded")
                || tag.eq_ignore_ascii_case("rate_limited")
                || tag.eq_ignore_ascii_case("unavailable")
                || tag.eq_ignore_ascii_case("transient_backpressure")
        })
        || lower.contains("sqlite_busy")
        || lower.contains("sqlite_locked")
        || lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("database is busy")
        || lower.contains("budget_full")
        || lower.contains("pressure_red")
        || lower.contains("http 429")
        || lower.contains("http 503")
        || lower.contains("too many requests")
        || lower.contains("service unavailable")
        || lower.contains("compiler pool overloaded");
    if is_transient {
        let retry_ms = retry_after_ms.unwrap_or_else(|| {
            if reason.is_some_and(|tag| tag.eq_ignore_ascii_case("pressure_red")) {
                PRESSURE_RED_MS
            } else {
                DEFAULT_MS
            }
        });
        let tx_id = error
            .pointer("/data/tx_id")
            .and_then(Value::as_u64)
            .or(active_tx_id);
        let tx_note = match tx_id {
            Some(id) => format!("; tx {id} is still open"),
            None => "; staged transaction kept alive".to_owned(),
        };
        return format!("transient backpressure (retry_after_ms={retry_ms}{tx_note}): {message}");
    }
    message.to_owned()
}

fn should_emit_heartbeat(command: &str) -> bool {
    matches!(command, "test" | "preview" | "commit" | "run")
}

fn progress_notification_detail(notification: &Value) -> Option<String> {
    if notification["method"].as_str() != Some("notifications/progress") {
        return None;
    }
    let params = notification.get("params")?;
    if let Some(message) = params["message"].as_str() {
        let trimmed = one_line(message);
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    match (params["progress"].as_u64(), params["total"].as_u64()) {
        (Some(progress), Some(total)) if total > 0 => Some(format!("progress {progress}/{total}")),
        (Some(progress), _) => Some(format!("progress {progress}")),
        _ => None,
    }
}

fn format_heartbeat_line(
    command: &str,
    elapsed: std::time::Duration,
    detail: Option<&str>,
) -> String {
    let secs = elapsed.as_secs();
    match detail.map(str::trim).filter(|text| !text.is_empty()) {
        Some(detail) => format!("sgp: still waiting on {command} ({secs}s elapsed): {detail}"),
        None => format!("sgp: still waiting on {command} ({secs}s elapsed)..."),
    }
}

async fn await_with_heartbeats<F, T, E>(
    fut: F,
    mut notifications: tokio::sync::mpsc::UnboundedReceiver<Value>,
    command: &str,
    initial_delay: std::time::Duration,
    interval: std::time::Duration,
    mut emit: E,
) -> T
where
    F: Future<Output = T>,
    E: FnMut(String),
{
    let start = tokio::time::Instant::now();
    let mut next_tick = tokio::time::interval_at(start + initial_delay, interval);
    next_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_detail: Option<String> = None;
    let mut channel_open = true;
    tokio::pin!(fut);
    loop {
        tokio::select! {
            result = &mut fut => return result,
            maybe_note = notifications.recv(), if channel_open => {
                if let Some(note) = maybe_note {
                    if let Some(detail) = progress_notification_detail(&note) {
                        last_detail = Some(detail);
                        if start.elapsed() >= initial_delay {
                            emit(format_heartbeat_line(command, start.elapsed(), last_detail.as_deref()));
                            next_tick.reset();
                        }
                    }
                } else {
                    channel_open = false;
                }
            }
            _ = next_tick.tick() => {
                emit(format_heartbeat_line(command, start.elapsed(), last_detail.as_deref()));
            }
        }
    }
}

async fn send_with_progress(
    client: &LocalDaemonClient,
    payload: &Value,
    session_id: &str,
    idempotency_key: &str,
    command: &str,
) -> Result<(http::StatusCode, http::HeaderMap, Value)> {
    const HEARTBEAT_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_secs(4);
    const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);
    let explicit_validate = payload.get("validate") == Some(&json!(true))
        || payload.pointer("/tx/validate") == Some(&json!(true))
        || payload
            .get("steps")
            .and_then(Value::as_array)
            .is_some_and(|steps| {
                steps
                    .iter()
                    .any(|s| s.get("validate") == Some(&json!(true)))
            });
    let fut = client.post_sgp(
        payload,
        Some(session_id),
        Some(idempotency_key),
        Some("sgp"),
    );
    if !should_emit_heartbeat(command) && !explicit_validate {
        return fut.await;
    }
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    await_with_heartbeats(
        fut,
        rx,
        command,
        HEARTBEAT_INITIAL_DELAY,
        HEARTBEAT_INTERVAL,
        |line| eprintln!("{line}"),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        Global, Parsed, Plan, SessionState, UsageError, await_with_heartbeats,
        can_retry_after_tx_loss, command_index, format_heartbeat_line, format_rpc_error,
        fresh_request_id, is_file_target, parse, plan, progress_notification_detail, read_input,
        render, render_tx_status, session_digest, session_key, session_path, should_emit_heartbeat,
        split_server, tail, tx_block,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    fn parsed(args: &[&str]) -> Result<Parsed, Box<dyn std::error::Error + Send + Sync>> {
        parse(&argv(args))
    }

    /// Inline content, else `piped body`; a `--file missing` fails like an unreadable file.
    fn no_input(
        _: &str,
        inline: Option<&str>,
        file: Option<&str>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        if file == Some("missing") {
            return Err("cannot read missing".into());
        }
        Ok(inline.unwrap_or("piped body\n").to_string())
    }

    fn steps(plan: Plan) -> Result<Vec<Value>, Box<dyn std::error::Error + Send + Sync>> {
        match plan {
            Plan::Steps(steps) => Ok(steps),
            other => Err(format!("expected steps, got {other:?}").into()),
        }
    }

    fn plan_of(
        args: &[&str],
        has_tx: bool,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let steps = steps(plan(&parsed(args)?, has_tx, &no_input)?)?;
        Ok(json!(steps))
    }

    #[test]
    fn sgp_parser_splits_passthrough_after_double_dash() -> TestResult {
        let args = parsed(&[
            "test",
            "--impacted-only",
            "--",
            "cargo",
            "test",
            "-p",
            "foo",
            "--",
            "x",
        ])?;
        assert_eq!(args.command, "test");
        assert!(args.flag("impacted-only"));
        assert_eq!(
            args.passthrough,
            Some(argv(&["cargo", "test", "-p", "foo", "--", "x"]))
        );
        // Commands without a passthrough argv take `--` as "the rest is positional".
        let args = parsed(&["grep", "--", "--not-a-flag"])?;
        assert_eq!(args.positional, argv(&["--not-a-flag"]));
        assert_eq!(args.passthrough, None);
        Ok(())
    }

    #[test]
    fn sgp_parser_reads_short_and_inline_values() -> TestResult {
        let args = parsed(&["commit", "-m", "land the slice"])?;
        assert_eq!(args.value("message"), Some("land the slice"));
        assert_eq!(parsed(&["commit", "-mfix"])?.value("message"), Some("fix"));
        assert_eq!(parsed(&["commit", "-m=fix"])?.value("message"), Some("fix"));
        assert_eq!(
            parsed(&["commit", "--message=a=b"])?.value("message"),
            Some("a=b")
        );
        let args = parsed(&["list", "--prefix=crates/", "-n", "5", "--paths-only"])?;
        assert_eq!(args.value("prefix"), Some("crates/"));
        assert_eq!(args.value("limit"), Some("5"));
        assert!(args.flag("paths-only"));
        Ok(())
    }

    #[test]
    fn sgp_parser_takes_dash_leading_values_verbatim() -> TestResult {
        let args = parsed(&["edit", "@s1", "--old", "--flag", "--new", "--other"])?;
        assert_eq!(args.positional, argv(&["@s1"]));
        assert_eq!(args.value("old"), Some("--flag"));
        assert_eq!(args.value("new"), Some("--other"));
        let args = parsed(&["edit", "@s1", "--old", "-x", "--new", "-"])?;
        assert_eq!(args.value("old"), Some("-x"));
        assert_eq!(args.value("new"), Some("-"));
        Ok(())
    }

    #[test]
    fn sgp_parser_accepts_globals_anywhere_and_repeatable_options() -> TestResult {
        let args = parsed(&[
            "--repo",
            "demo",
            "--json",
            "read",
            "a.rs",
            "--target",
            "b.rs",
            "--target=c.rs",
            "--tx",
            "7",
        ])?;
        assert_eq!(args.command, "read");
        assert!(args.flag("json"));
        assert_eq!(args.value("repo"), Some("demo"));
        assert_eq!(args.value("tx"), Some("7"));
        assert_eq!(args.positional, argv(&["a.rs"]));
        assert_eq!(args.values("target"), argv(&["b.rs", "c.rs"]).as_slice());
        assert_eq!(command_index(&argv(&["-r", "feature", "diff"])), Some(2));
        assert_eq!(command_index(&argv(&["--ref=feature", "diff"])), Some(1));
        assert_eq!(command_index(&argv(&["--json"])), None);
        // `run --json` is the inline pipeline, not the raw-output flag.
        let args = parsed(&["run", "--json", "{\"steps\":[]}"])?;
        assert_eq!(args.value("json"), Some("{\"steps\":[]}"));
        assert!(Global::from_parsed(&args)?.json);
        Ok(())
    }

    #[test]
    fn sgp_parser_rejects_unknown_and_malformed_options() {
        for args in [
            &["grep"][..],
            &["grep", "a", "b"],
            &["grep", "x", "--bogus"],
            &["grep", "x", "-z"],
            &["list", "--paths-only=yes"],
            &["edit", "@s1", "--old"],
            &["commit", "-m", "a", "-m", "b"],
            &["frobnicate"],
            &["read", "a", "--repo", "x", "--repo", "y"],
            &["move", "a"],
        ] {
            let error = parse(&argv(args)).err();
            assert!(
                error.as_ref().is_some_and(|error| error.is::<UsageError>()),
                "{args:?}: {error:?}"
            );
        }
    }

    #[test]
    fn sgp_global_options_validate_tx_and_tokens() -> TestResult {
        let global = Global::from_parsed(&parsed(&[
            "diff",
            "--tx",
            "12",
            "--ref",
            "feat",
            "--session",
            "s",
        ])?)?;
        assert_eq!(global.tx, Some(12));
        assert_eq!(global.ref_name.as_deref(), Some("feat"));
        assert_eq!(global.session.as_deref(), Some("s"));
        for args in [
            &["diff", "--tx", "twelve"][..],
            &["diff", "--tx", "1", "--no-tx"],
            &["diff", "--token", "a", "--token-file", "b"],
        ] {
            assert!(Global::from_parsed(&parsed(args)?).is_err(), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn sgp_session_key_precedence() {
        let env: BTreeMap<&str, &str> = [
            ("SACE_SGP_SESSION", "shell"),
            ("CLAUDE_SESSION_ID", "claude"),
        ]
        .into();
        let lookup = |name: &str| env.get(name).map(|value| (*value).to_string());
        assert_eq!(session_key(Some("flag"), lookup), "flag");
        assert_eq!(session_key(None, lookup), "shell");
        assert_eq!(session_key(Some("  "), lookup), "shell");
        let claude_only = |name: &str| (name == "CLAUDE_SESSION_ID").then(|| "claude".to_string());
        assert_eq!(session_key(None, claude_only), "claude");
        assert_eq!(session_key(None, |_| None), "default");
    }

    #[test]
    fn sgp_session_files_are_keyed_by_hashed_origin_repo_and_key() {
        let digest = session_digest("http://127.0.0.1:8442", "demo", "default");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        // The NUL separators keep ("ab", "c") and ("a", "bc") apart.
        assert_ne!(
            session_digest("o", "ab", "c"),
            session_digest("o", "a", "bc")
        );
        assert_ne!(
            digest,
            session_digest("http://127.0.0.1:8442", "demo", "other")
        );
        let path = session_path(std::path::Path::new("/h"), "o", "r", "k");
        assert_eq!(
            path,
            std::path::Path::new("/h/sgp-sessions")
                .join(format!("{}.json", session_digest("o", "r", "k")))
        );
    }

    #[test]
    fn sgp_session_state_persists_atomically_and_privately() -> TestResult {
        let dir = std::env::temp_dir().join(format!("sgp-cli-state-{}", std::process::id()));
        let path = session_path(&dir, "http://h", "demo", "default");
        assert_eq!(SessionState::load(&path), None);
        let mut state = SessionState {
            session_id: Some("sid".into()),
            protocol_version: Some("2025-03-26".into()),
            tx_id: Some(4),
            ref_name: Some("feat".into()),
            repo_id: "demo".into(),
            origin: "http://h".into(),
            session_key: "default".into(),
            updated_at_ms: 0,
        };
        state.save(&path)?;
        assert!(state.updated_at_ms > 0);
        assert_eq!(SessionState::load(&path), Some(state.clone()));
        let saved: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(saved["tx_id"], 4);
        assert_eq!(saved["repo_id"], "demo");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let leftovers = std::fs::read_dir(path.parent().ok_or("no parent")?)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        std::fs::write(&path, b"{not json")?;
        assert_eq!(SessionState::load(&path), None);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn sgp_session_state_tracks_tx_alive() {
        let mut state = SessionState::default();
        let sticky = json!({"tx": {"tx_id": 9, "ref": "feat"}, "steps": []});
        state.absorb(
            &json!({"tx": {}}),
            &json!({"result": {"tx_alive": true, "tx_id": 9}}),
            true,
        );
        assert_eq!(state.tx_id, Some(9));
        // A read with --no-tx says nothing about the sticky transaction.
        state.absorb(
            &json!({"tx": {}}),
            &json!({"result": {"tx_alive": false}}),
            true,
        );
        assert_eq!(state.tx_id, Some(9));
        state.absorb(&sticky, &json!({"result": {"tx_alive": false}}), true);
        assert_eq!(state.tx_id, None);
        assert_eq!(state.ref_name.as_deref(), Some("feat"));
    }

    #[test]
    fn sgp_tx_block_uses_the_sticky_tx_unless_overridden() {
        let state = SessionState {
            tx_id: Some(3),
            ref_name: Some("feat".into()),
            ..SessionState::default()
        };
        let global = Global::default();
        let tx = tx_block(&global, &state, None);
        assert_eq!(tx["tx_id"], 3);
        assert_eq!(tx["ref"], "feat");
        assert_eq!(tx["auto_rebase"], true);
        assert_eq!(tx["auto_abort_on_error"], false);
        let tx = tx_block(
            &Global {
                tx: Some(8),
                ref_name: Some("main".into()),
                ..Global::default()
            },
            &state,
            None,
        );
        assert_eq!(
            (tx["tx_id"].clone(), tx["ref"].clone()),
            (json!(8), json!("main"))
        );
        let tx = tx_block(
            &Global {
                no_tx: true,
                ..Global::default()
            },
            &state,
            None,
        );
        assert!(tx.get("tx_id").is_none());
    }

    #[test]
    fn sgp_input_refuses_an_interactive_terminal() -> TestResult {
        let mut empty: &[u8] = b"";
        let error = read_input("edit", None, None, true, &mut empty)
            .err()
            .ok_or("a terminal must not block")?;
        assert!(error.is::<UsageError>());
        assert!(error.to_string().contains("--file"), "{error}");
        let mut piped: &[u8] = b"fn body() {}\n";
        assert_eq!(
            read_input("edit", None, None, false, &mut piped)?,
            "fn body() {}\n"
        );
        // Inline content wins without touching stdin, even on a terminal.
        assert_eq!(read_input("edit", Some("x"), None, true, &mut empty)?, "x");
        assert!(
            read_input(
                "edit",
                None,
                Some("/nonexistent/sgp-body"),
                true,
                &mut empty
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn sgp_verbs_build_canonical_steps() -> TestResult {
        assert_eq!(
            plan_of(&["grep", "fn main", "--prefix", "src/"], false)?,
            json!([{"op": "grep", "pattern": "fn main", "prefix": "src/"}])
        );
        assert_eq!(
            plan_of(&["search", "Options", "--kind", "struct"], false)?,
            json!([{"op": "search", "query": "Options", "kind": "struct"}])
        );
        assert_eq!(
            plan_of(&["list", "--paths-only", "--limit", "3"], false)?,
            json!([{"op": "list", "paths_only": true, "limit": 3}])
        );
        assert_eq!(
            plan_of(&["read", "src/lib.rs"], false)?,
            json!([{"op": "read", "scope": "file", "target": "src/lib.rs"}])
        );
        assert_eq!(
            plan_of(&["read", "@s1", "src/a.rs::f", "--no-bodies"], false)?,
            json!([{"op": "read", "scope": "symbol", "targets": ["@s1", "src/a.rs::f"], "bodies": false}])
        );
        assert_eq!(
            plan_of(&["edit", "@s2", "--old", "--a", "--new", "--b"], true)?,
            json!([{"op": "edit", "target": "@s2", "old": "--a", "new": "--b"}])
        );
        assert_eq!(
            plan_of(&["edit", "src/a.rs", "--old", "x", "--new", "y"], true)?,
            json!([{"op": "edit", "path": "src/a.rs", "old": "x", "new": "y"}])
        );
        assert_eq!(
            plan_of(&["edit", "@s2"], true)?,
            json!([{"op": "edit", "target": "@s2", "body": "piped body\n"}])
        );
        assert_eq!(
            plan_of(&["write-file", "notes/a.txt", "--overwrite"], true)?,
            json!([{"op": "write_file", "path": "notes/a.txt", "content": "piped body\n", "overwrite": true}])
        );
        assert_eq!(
            plan_of(&["move", "a.rs", "b.rs", "--dry-run"], false)?,
            json!([{"op": "move", "moves": [{"from_path": "a.rs", "to_path": "b.rs"}], "dry_run": true}])
        );
        assert_eq!(
            plan_of(&["diff", "--prefix", "src/"], true)?,
            json!([{"op": "diff", "path": "src/"}])
        );
        assert_eq!(
            plan_of(
                &[
                    "diff",
                    "origin-main..feat",
                    "--seam-signals",
                    "--prefix",
                    "src/"
                ],
                true
            )?,
            json!([{"op": "diff", "from": "origin-main", "to": "feat", "path_prefix": "src/", "seam_signals": true}])
        );
        assert_eq!(
            plan_of(&["diff", "abc123"], false)?,
            json!([{"op": "diff", "commit_id": "abc123"}])
        );
        assert_eq!(
            plan_of(&["preview"], true)?,
            json!([{"op": "diff"}, {"op": "preview"}])
        );
        assert_eq!(
            plan_of(
                &[
                    "test",
                    "--impacted-only",
                    "--",
                    "cargo",
                    "test",
                    "-p",
                    "foo"
                ],
                true
            )?,
            json!([{"op": "test", "command": ["cargo", "test", "-p", "foo"], "impacted_only": true}])
        );
        assert_eq!(
            plan_of(&["test", "--suite", "rust"], false)?,
            json!([{"op": "test", "suite": "rust"}])
        );
        assert_eq!(
            plan_of(&["commit", "-m", "msg"], true)?,
            json!([{"op": "commit", "message": "msg"}])
        );
        assert_eq!(
            plan_of(&["pr", "--stack", "--dry-run", "--title", "T"], false)?,
            json!([{"op": "pr", "stack": true, "dry_run": true, "title": "T"}])
        );
        assert_eq!(plan_of(&["tx", "abort"], true)?, json!([{"op": "abort"}]));
        assert_eq!(plan_of(&["tx", "rebase"], true)?, json!([{"op": "rebase"}]));
        assert_eq!(plan(&parsed(&["tx"])?, false, &no_input)?, Plan::TxStatus);
        assert_eq!(
            plan(
                &parsed(&["run", "--json", "{\"steps\":[{\"op\":\"head\"}]}"])?,
                false,
                &no_input
            )?,
            Plan::Raw(json!({"steps": [{"op": "head"}]}))
        );
        Ok(())
    }

    #[test]
    fn sgp_verbs_reject_incomplete_requests() -> TestResult {
        for (args, has_tx) in [
            (&["commit"][..], false),
            (&["tx", "abort"], false),
            (&["tx", "explode"], true),
            (&["test"], true),
            (&["test", "--suite", "a", "--", "cargo"], true),
            (&["edit", "@s1", "--old", "x"], true),
            (&["edit", "src/a.rs"], true),
            (&["edit", "@s1", "--body", "a", "--file", "b"], true),
            (&["read", "x", "--scope", "galaxy"], false),
            (&["diff", "--seam-signals"], true),
            (&["export-git"], false),
            (&["edit", "@s1", "--file", "missing"], true),
            (&["run", "--json", "[1]"], false),
            (&["run", "--json", "{", "--file", "x"], false),
        ] {
            assert!(plan(&parsed(args)?, has_tx, &no_input).is_err(), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn sgp_targets_and_servers_are_classified() -> TestResult {
        assert!(is_file_target("crates/a/src/lib.rs"));
        assert!(is_file_target("ctr_crates_a"));
        assert!(!is_file_target("@s12"));
        assert!(!is_file_target("src/lib.rs::main"));
        assert!(!is_file_target("sym_x"));
        assert_eq!(
            split_server("http://127.0.0.1:9/")?,
            ("http://127.0.0.1:9".into(), None)
        );
        assert_eq!(
            split_server("https://sace.example:8443/v1/repos/demo/sgp")?,
            ("https://sace.example:8443".into(), Some("demo".into()))
        );
        for bad in ["ftp://x", "http://x/other", "not a url", "http://x/?q=1"] {
            assert!(split_server(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    fn reply(steps: &[Value], tx_alive: bool) -> Value {
        let steps: Vec<Value> = steps
            .iter()
            .map(|result| json!({"result": result}))
            .collect();
        let mut result = json!({"steps": steps, "tx_alive": tx_alive});
        if tx_alive {
            result["tx_id"] = json!(5);
        }
        json!({"ok": true, "result": result})
    }

    #[test]
    fn sgp_plain_text_formatters() {
        let grep = reply(
            &[
                json!({"hits": [{"path": "src/a.rs", "handle": "@s1", "name": "parse",
            "lines": [{"file_line": 12, "text": "pub fn parse("}]}]}),
            ],
            false,
        );
        assert_eq!(
            render("grep", &grep, true, false).stdout,
            "src/a.rs:12  @s1  parse  pub fn parse(\n"
        );
        let search = reply(
            &[
                json!({"matches": [{"path": "src/a.rs", "source_line": 4, "handle": "@s2",
            "name": "Options", "contract": "pub struct Options {\n  a: u8,\n}"}]}),
            ],
            false,
        );
        assert_eq!(
            render("search", &search, true, false).stdout,
            "src/a.rs:4  @s2  Options  pub struct Options { a: u8, }\n"
        );
        let callers = reply(
            &[
                json!({"callers": [{"path": "src/b.rs", "source_line": 40, "handle": "@s3",
            "name": "run", "call_site": {"file_line": 42, "text": "Options::parse(args)"}}]}),
            ],
            false,
        );
        assert_eq!(
            render("callers", &callers, true, false).stdout,
            "src/b.rs:42  @s3  run  Options::parse(args)\n"
        );
        let list = reply(
            &[
                json!({"containers": ["a.rs", {"path": "b.rs", "language": "rust", "member_count": 2}]}),
            ],
            false,
        );
        assert_eq!(
            render("list", &list, true, false).stdout,
            "a.rs\nb.rs  rust  2 entries\n"
        );
        let read = reply(
            &[json!({"symbols": [{"path": "src/a.rs", "source_line": 3,
            "symbol": {"handle": "@s1", "display_name": "f", "body": "fn f() {}"}}]})],
            false,
        );
        assert_eq!(
            render("read", &read, true, false).stdout,
            "// src/a.rs:3  @s1  f\nfn f() {}\n"
        );
        let outline = reply(
            &[
                json!({"path": "src/a.rs", "external_imports": ["use std::fmt;"],
            "outline": [{"handle": "@s1", "name": "f", "contract": "fn f();"}]}),
            ],
            false,
        );
        assert_eq!(
            render("read", &outline, true, false).stdout,
            "// src/a.rs\n// Body: sgp read 'src/a.rs::Symbol' | Full source: sgp read 'src/a.rs' --scope file\nuse std::fmt;\n@s1  f  fn f();\n"
        );
        let diff = reply(&[json!({"unified_diff": "--- a\n+++ b\n"})], true);
        assert_eq!(render("diff", &diff, true, false).stdout, "--- a\n+++ b\n");
        let empty = render("diff", &reply(&[json!({})], false), true, false);
        assert_eq!(
            (empty.stdout.as_str(), empty.stderr.as_str()),
            ("", "no changes\n")
        );
        let edit = reply(&[json!({"handle": "@s1"})], true);
        assert_eq!(
            render("edit", &edit, true, false).stdout,
            "@s1\ntx 5 open\n"
        );
        let commit = reply(&[json!({"commit_id": "abc123"})], false);
        assert_eq!(render("commit", &commit, true, false).stdout, "abc123\n");
        let preview = render(
            "preview",
            &reply(
                &[
                    json!({"unified_diff": "+x\n"}),
                    json!({"would_commit": false,
            "diagnostics": [{"severity": "error", "path": "a.rs", "line": 2, "message": "E0425"}]}),
                ],
                true,
            ),
            true,
            false,
        );
        assert_eq!(preview.stdout, "+x\nwould_commit: false\n");
        assert_eq!(preview.stderr, "error: a.rs:2: E0425\n");
        assert!(!preview.ok);
    }

    #[test]
    fn sgp_test_output_shows_verdict_and_tail() {
        let mut long = String::new();
        for line in 1..=100 {
            let _ = writeln!(long, "line {line}");
        }
        assert_eq!(tail(&long, 2), "line 99\nline 100\n");
        assert_eq!(tail("a\nb", 5), "a\nb");
        let passed = reply(
            &[json!({"passed": true, "commands": [{"argv": ["cargo", "test"], "stdout": long}]})],
            true,
        );
        let rendered = render("test", &passed, true, false);
        assert!(rendered.ok);
        assert!(
            rendered.stdout.starts_with("$ cargo test\nline 61\n"),
            "{}",
            rendered.stdout
        );
        assert!(rendered.stdout.ends_with("line 100\ntest passed\n"));
        let failed = json!({"ok": false, "result": {"tx_alive": true, "tx_id": 5, "error": {
            "code": "test_failed", "op": "test", "reason": "tests failed", "fix_hint": "fix it",
            "detail": {"passed": false, "stderr": "boom\n"}}}});
        let rendered = render("test", &failed, false, false);
        assert!(!rendered.ok);
        assert_eq!(rendered.stdout, "");
        assert_eq!(
            rendered.stderr,
            "boom\ntest failed\nsgp: test failed (test_failed): tests failed\nhint: fix it\n\
             tx 5 is still open (sgp tx abort discards it)\n"
        );
    }

    #[test]
    fn sgp_json_mode_prints_the_raw_reply_and_warnings_go_to_stderr() {
        let body = json!({"ok": true, "result": {"steps": [], "tx_alive": false},
            "warnings": {"shown": ["stale contract a::b"], "overflow_count": 2}});
        let rendered = render("list", &body, true, true);
        assert_eq!(rendered.stdout, format!("{body}\n"));
        assert_eq!(
            rendered.stderr,
            "warning: stale contract a::b\nwarning: 2 more not shown\n"
        );
    }

    #[test]
    fn sgp_tx_status_renders_saved_state() {
        assert_eq!(
            render_tx_status(None, "k"),
            "session k: not started\nno open transaction\n"
        );
        let state = SessionState {
            session_id: Some("sid".into()),
            tx_id: Some(7),
            ref_name: Some("feat".into()),
            repo_id: "demo".into(),
            origin: "http://h".into(),
            ..SessionState::default()
        };
        assert_eq!(
            render_tx_status(Some(&state), "k"),
            "session k: sid on demo (http://h)\ntx 7 open\nref feat\n"
        );
    }
    #[test]
    fn fresh_request_ids_are_distinct_and_safe_integers() {
        let a = fresh_request_id();
        let b = fresh_request_id();
        let c = fresh_request_id();
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
        let max_safe = (1u64 << 53) - 1;
        assert!((1..=max_safe).contains(&a));
        assert!((1..=max_safe).contains(&b));
        assert!((1..=max_safe).contains(&c));
    }

    #[test]
    fn export_git_branch_overrides_ref_without_mutating_sticky_ref() {
        let global = Global::default();
        let mut state = SessionState {
            ref_name: Some("main".into()),
            ..SessionState::default()
        };
        let tx = tx_block(&global, &state, Some("release-1.0"));
        assert_eq!(tx["ref"], "release-1.0");
        let payload = json!({"tx": tx, "steps": []});
        let body = json!({"ok": true, "result": {"tx_alive": false}});
        state.absorb(&payload, &body, false);
        assert_eq!(state.ref_name.as_deref(), Some("main"));
    }

    #[test]
    fn stale_session_retry_policy_blocks_tx_dependent_commands() -> TestResult {
        let parse_one = |argv: &[&str]| -> super::Result<Parsed> {
            let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            parse(&owned)
        };
        assert!(can_retry_after_tx_loss(&parse_one(&["list"])?));
        assert!(can_retry_after_tx_loss(&parse_one(&[
            "read",
            "src/lib.rs"
        ])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&["read", "@s1"])?));
        assert!(can_retry_after_tx_loss(&parse_one(&[
            "diff",
            "main..feat"
        ])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&["diff"])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&[
            "diff", "--prefix", "src/"
        ])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&[
            "commit", "-m", "msg"
        ])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&[
            "test", "--", "true"
        ])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&["tx", "rebase"])?));
        assert!(!can_retry_after_tx_loss(&parse_one(&["preview"])?));
        Ok(())
    }

    #[test]
    fn transient_rpc_backpressure_error_reports_retry_after_ms_and_keeps_tx() {
        let budget_err = json!({
            "code": -32004,
            "message": "heavy lane memory budget exhausted",
            "data": {
                "reason": "budget_full",
                "retry_after_secs": 3,
                "http_status": 429,
                "tx_id": 17,
                "tx_alive": true,
            }
        });
        let formatted = format_rpc_error(&budget_err, Some(17));
        assert!(formatted.contains("retry_after_ms=3000"), "{formatted}");
        assert!(formatted.contains("tx 17 is still open"), "{formatted}");

        let busy_err = json!({"message": "SQLITE_BUSY: database is locked"});
        let busy_formatted = format_rpc_error(&busy_err, Some(17));
        assert!(
            busy_formatted.contains("retry_after_ms=1000"),
            "{busy_formatted}"
        );
        assert!(
            busy_formatted.contains("tx 17 is still open"),
            "{busy_formatted}"
        );

        let non_transient = json!({"message": "unknown symbol"});
        assert_eq!(format_rpc_error(&non_transient, Some(17)), "unknown symbol");
    }

    #[test]
    fn render_error_surfaces_retry_after_ms_and_open_tx_on_backpressure() {
        let body = json!({
            "ok": false,
            "result": {
                "tx_id": 42,
                "tx_alive": true,
                "error": {
                    "op": "commit",
                    "code": "budget_full",
                    "reason": "transient backpressure (budget_full): budget full; staged transaction kept alive, retry after 2000ms",
                    "retryable": true,
                    "retry_after_ms": 2_000,
                    "fix_hint": "Wait retry_after_ms and retry.",
                }
            }
        });
        let rendered = render("commit", &body, false, false);
        assert!(!rendered.ok);
        assert!(rendered.stdout.is_empty(), "stdout must stay clean");
        assert!(
            rendered.stderr.contains("retry_after_ms=2000"),
            "{}",
            rendered.stderr
        );
        assert!(
            rendered.stderr.contains("tx 42 is still open"),
            "{}",
            rendered.stderr
        );
    }

    #[test]
    fn validate_flag_plans_for_edit_write_file_and_run() {
        let no_input = |_: &str, inline: Option<&str>, _: Option<&str>| {
            Ok(inline.unwrap_or("body").to_string())
        };
        let edit_parsed = parse(&[
            "edit".into(),
            "@s1".into(),
            "--old".into(),
            "a".into(),
            "--new".into(),
            "b".into(),
            "--validate".into(),
        ])
        .unwrap();
        assert_eq!(
            plan(&edit_parsed, true, &no_input).unwrap(),
            Plan::Steps(vec![json!({
                "op": "edit",
                "target": "@s1",
                "old": "a",
                "new": "b",
                "validate": true
            })])
        );

        let wf_parsed = parse(&[
            "write-file".into(),
            "src/a.rs".into(),
            "--overwrite".into(),
            "--validate".into(),
        ])
        .unwrap();
        assert_eq!(
            plan(&wf_parsed, true, &no_input).unwrap(),
            Plan::Steps(vec![json!({
                "op": "write_file",
                "path": "src/a.rs",
                "content": "body",
                "overwrite": true,
                "validate": true
            })])
        );

        let run_parsed = parse(&[
            "run".into(),
            "--json".into(),
            "{\"steps\":[{\"op\":\"head\"}]}".into(),
            "--validate".into(),
        ])
        .unwrap();
        assert_eq!(
            plan(&run_parsed, false, &no_input).unwrap(),
            Plan::Raw(json!({
                "steps": [{"op": "head"}],
                "validate": true
            }))
        );
    }

    #[test]
    fn heartbeat_formatting_scope_and_json_stdout_purity() {
        assert!(should_emit_heartbeat("test"));
        assert!(should_emit_heartbeat("preview"));
        assert!(should_emit_heartbeat("commit"));
        assert!(should_emit_heartbeat("run"));
        assert!(!should_emit_heartbeat("read"));
        assert!(!should_emit_heartbeat("grep"));
        assert!(!should_emit_heartbeat("edit"));

        assert_eq!(
            format_heartbeat_line("test", std::time::Duration::from_secs(16), None),
            "sgp: still waiting on test (16s elapsed)..."
        );
        assert_eq!(
            format_heartbeat_line(
                "test",
                std::time::Duration::from_secs(14),
                Some("run_tests running (14s)")
            ),
            "sgp: still waiting on test (14s elapsed): run_tests running (14s)"
        );

        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {"progressToken": "tok", "progress": 2, "message": "compiling\nsace-server"}
        });
        assert_eq!(
            progress_notification_detail(&note).as_deref(),
            Some("compiling sace-server")
        );
        let numeric = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {"progressToken": "tok", "progress": 3, "total": 10}
        });
        assert_eq!(
            progress_notification_detail(&numeric).as_deref(),
            Some("progress 3/10")
        );
        let non_progress = json!({"jsonrpc": "2.0", "method": "notifications/message"});
        assert!(progress_notification_detail(&non_progress).is_none());

        // --json stdout must stay strictly valid JSON with no heartbeat noise.
        let body = reply(&[json!({"passed": true, "stdout": "ok\n"})], false);
        let rendered = render("test", &body, true, true);
        assert!(rendered.ok);
        let parsed_stdout: Value = serde_json::from_str(&rendered.stdout).unwrap();
        assert_eq!(parsed_stdout, body);
        assert!(!rendered.stdout.contains("still waiting"));
    }

    #[tokio::test]
    async fn heartbeats_emit_for_slow_calls_and_stay_silent_for_fast_calls() {
        let (_tx_fast, rx_fast) = tokio::sync::mpsc::unbounded_channel();
        let mut fast_lines = Vec::new();
        let fast_val = await_with_heartbeats(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                42_u64
            },
            rx_fast,
            "commit",
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(200),
            |line| fast_lines.push(line),
        )
        .await;
        assert_eq!(fast_val, 42);
        assert!(fast_lines.is_empty(), "fast call should emit no heartbeats");

        let (tx_slow, rx_slow) = tokio::sync::mpsc::unbounded_channel();
        let mut slow_lines = Vec::new();
        let slow_val = await_with_heartbeats(
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(45)).await;
                let _ = tx_slow.send(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {"progress": 1, "message": "cargo nextest running"}
                }));
                tokio::time::sleep(std::time::Duration::from_millis(65)).await;
                "done"
            },
            rx_slow,
            "test",
            std::time::Duration::from_millis(25),
            std::time::Duration::from_millis(35),
            |line| slow_lines.push(line),
        )
        .await;
        assert_eq!(slow_val, "done");
        assert!(
            slow_lines.len() >= 2,
            "expected periodic heartbeats, got: {slow_lines:?}"
        );
        assert!(
            slow_lines[0].starts_with("sgp: still waiting on test ("),
            "{slow_lines:?}"
        );
        assert!(
            slow_lines
                .iter()
                .any(|line| line.contains("cargo nextest running")),
            "expected server progress notification in heartbeats: {slow_lines:?}"
        );
    }
}

#[cfg(test)]
mod ux_307_tests {
    use super::{Plan, USAGE, parse, plan, render};

    #[test]
    fn shorthand_limits_reach_the_pipeline() -> super::Result<()> {
        for (args, expected) in [
            (vec!["list", "-n", "3"], json!({"op": "list", "limit": 3})),
            (
                vec!["search", "needle", "--limit", "3"],
                json!({"op": "search", "query": "needle", "limit": 3}),
            ),
            (
                vec!["grep", "needle", "-n", "3"],
                json!({"op": "grep", "pattern": "needle", "limit": 3}),
            ),
        ] {
            let parsed = parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())?;
            assert_eq!(
                plan(&parsed, false, &|_, _, _| unreachable!())?,
                Plan::Steps(vec![expected])
            );
        }
        Ok(())
    }
    use serde_json::{Value, json};

    #[test]
    fn diff_json_hoists_seam_signals_from_direct_and_truncated_value_envelopes() {
        let signals = json!({
            "needs_consolidation": true,
            "symbol_ids": ["sym_a"],
            "container_paths": ["src/lib.rs"]
        });
        let direct = json!({
            "ok": true,
            "result": {
                "steps": [{"op": "diff", "result": {"unified_diff": "+x\n", "seam_signals": signals}}]
            }
        });
        let rendered = render("diff", &direct, true, true);
        let parsed: Value = serde_json::from_str(&rendered.stdout).unwrap();
        assert_eq!(parsed["seam_signals"]["needs_consolidation"], true);

        let wrapped = json!({
            "ok": true,
            "result": {
                "steps": [{"op": "diff", "result": {"_truncated": true, "value": {"seam_signals": signals}}}]
            }
        });
        let rendered_wrapped = render("diff", &wrapped, true, true);
        let parsed_wrapped: Value = serde_json::from_str(&rendered_wrapped.stdout).unwrap();
        assert_eq!(parsed_wrapped["seam_signals"]["needs_consolidation"], true);
        assert_eq!(
            parsed_wrapped["seam_signals"]["symbol_ids"],
            json!(["sym_a"])
        );

        let plain = render("diff", &wrapped, true, false);
        assert!(plain.stdout.contains("# seam signals"), "{}", plain.stdout);
        assert!(
            plain.stdout.contains("needs_consolidation"),
            "{}",
            plain.stdout
        );
    }

    #[test]
    fn inventory_and_truncation_are_visible_in_plain_output() {
        let reply = json!({"result": {"steps": [{"result": {
            "containers": [{"path": "src/lib.rs", "language": "rust", "entries": 4,
                "declarations": 3, "synthetic": 1, "physical_lines": 22}],
            "returned": 1, "total": 3, "truncated": true
        }}]}});
        let rendered = render("list", &reply, true, false);
        assert!(
            rendered
                .stdout
                .contains("3 declarations, 1 synthetic, 22 lines")
        );
        assert!(
            rendered
                .stdout
                .contains("showing 1 of 3 total (pass --limit 3")
        );

        let capped = json!({"result": {"steps": [{"result": {
            "matches": [{"name": "a", "kind": "fn", "path": "src/lib.rs"}],
            "returned": 1, "total": 500, "total_capped": true, "truncated": true
        }}]}});
        let rendered_capped = render("search", &capped, true, false);
        assert!(
            rendered_capped
                .stdout
                .contains("showing 1 of 500+ total (narrow with --prefix <dir>)"),
            "{}",
            rendered_capped.stdout
        );
    }

    #[test]
    fn explicit_file_scope_requests_source_and_default_file_read_stays_an_outline() {
        for (args, bodies) in [
            (vec!["read", "src/lib.rs"], Value::Null),
            (vec!["read", "src/lib.rs", "--scope", "file"], json!(true)),
            (
                vec!["read", "src/lib.rs", "--scope", "file", "--no-bodies"],
                json!(false),
            ),
        ] {
            let parsed = parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).unwrap();
            let Plan::Steps(steps) = plan(&parsed, false, &|_, _, _| unreachable!()).unwrap()
            else {
                unreachable!();
            };
            assert_eq!(steps[0]["scope"], "file");
            assert_eq!(steps[0]["bodies"], bodies);
        }
        let outline = json!({"result": {"steps": [{"result": {
            "path": "src/lib.rs", "outline": []
        }}]}});
        let rendered = render("read", &outline, true, false);
        assert!(rendered.stdout.contains("src/lib.rs::Symbol"));
        assert!(rendered.stdout.contains("--scope file"));

        let source = json!({"result": {"steps": [{"result": {"path": "src/lib.rs",
            "files": {"src/lib.rs": "fn example() {}\n"}
        }}]}});
        assert_eq!(
            render("read", &source, true, false).stdout,
            "fn example() {}\n"
        );
    }

    #[test]
    fn usage_teaches_main_first_slice_pr_and_four_rare_branch_cases() {
        assert!(USAGE.contains("main-first + slice_pr"));
        assert!(USAGE.contains("slice_pr"));
        assert!(USAGE.contains("throwaway experiments"));
        assert!(USAGE.contains("multi-step breaking migrations"));
        assert!(USAGE.contains("release/v0.1"));
        assert!(USAGE.contains("quarantined"));
    }
}
