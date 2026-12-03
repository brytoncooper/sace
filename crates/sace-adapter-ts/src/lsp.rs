//! A warm `tsgo --lsp --stdio` session that checks staged TypeScript in place (#247, #137).
//!
//! The scratch-tree checker rebuilds the project in a temporary directory, which misses ambient
//! `.d.ts` files reached through `include`, JSON imports, `extends` from packages, untracked
//! generated files and Windows junction / Bun symlink layouts. This session instead roots the
//! TypeScript language server at the real checkout and overlays only the staged bytes as open
//! documents, so every other file resolves exactly as the project's own editor sees it.
//!
//! Empirically (`tsgo` 7.0.0-dev.20260707): the server offers pull diagnostics
//! (`textDocument/diagnostic`), an open document overrides the file on disk, a document that does
//! not exist on disk joins its directory's project, `didClose` restores the disk version, and
//! with no client file watcher it caches disk files until `workspace/didChangeWatchedFiles`
//! names them. Older `tsgo` builds without pull diagnostics are reported [`Failure::Unsupported`].

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

/// Default deadline of one request; `SACE_TS_EXTERNAL_TIMEOUT_MS` overrides it.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

/// Deadline of `initialize`: a server that cannot even start in this time (e.g. an old `tsgo`
/// that never answers) is not used again by this adapter.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(20);

/// Deadline of the `shutdown` / exit handshake before the process tree is killed.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest single wait for a message; see [`Session::request`].
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Time charged per received message against a request's deadline.
const MESSAGE_COST: Duration = Duration::from_millis(1);

/// Largest accepted message from the server.
const MESSAGE_LIMIT: usize = 64 * 1024 * 1024;

/// LSP `DiagnosticSeverity.Error`; warnings and hints (e.g. TS6133 unused) are not failures.
const SEVERITY_ERROR: u64 = 1;

/// The warm sessions of one adapter: at most one live server, keyed by executable and root.
#[derive(Debug, Default)]
pub(crate) struct LspPool {
    state: Mutex<PoolState>,
}

#[derive(Debug, Default)]
struct PoolState {
    session: Option<Session>,
    /// Executables that could not start a usable server; the CLI checker is used instead.
    unsupported: BTreeSet<PathBuf>,
}

/// One validation against the checkout at `root`.
#[derive(Debug)]
pub(crate) struct Request<'a> {
    /// The `tsgo` to run (project-local first, then `PATH`).
    pub(crate) executable: PathBuf,
    /// Canonical repository root the server is rooted at.
    pub(crate) root: PathBuf,
    /// Absolute paths overlaid with these exact bytes for this call only.
    pub(crate) open: Vec<(PathBuf, &'a str)>,
    /// Absolute paths whose diagnostics are collected (each is also in `open`).
    pub(crate) targets: Vec<PathBuf>,
    /// Absolute paths whose on-disk changes since the previous call must reach the server.
    pub(crate) watched: Vec<PathBuf>,
    /// `node_modules` directories: when one changes (an install), the server restarts.
    pub(crate) modules: Vec<PathBuf>,
}

/// One error-severity diagnostic, at a 0-based line and UTF-16 character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LspDiagnostic {
    pub(crate) line: usize,
    pub(crate) character: usize,
    pub(crate) code: String,
    pub(crate) message: String,
}

impl LspPool {
    /// Error diagnostics of every target in `request`, from the warm server for its executable
    /// and root (started, or restarted after an exit, a failure or an install, as needed). Every
    /// document opened for the call is closed again before this returns. On `Err` the caller
    /// falls back to the CLI checker.
    pub(crate) fn diagnose(
        &self,
        request: &Request<'_>,
    ) -> Result<BTreeMap<PathBuf, Vec<LspDiagnostic>>, String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.unsupported.contains(&request.executable) {
            return Err(format!(
                "{} has no usable language server",
                request.executable.display()
            ));
        }
        let modules = fingerprint_modules(&request.modules);
        let reusable = state.session.as_mut().is_some_and(|session| {
            session.executable == request.executable
                && session.root == request.root
                && session.modules == modules
                && matches!(session.child.try_wait(), Ok(None))
        });
        if !reusable {
            state.session = None;
            match Session::start(&request.executable, &request.root, modules) {
                Ok(session) => state.session = Some(session),
                Err(Failure::Unsupported(error)) => {
                    state.unsupported.insert(request.executable.clone());
                    return Err(error);
                }
                Err(Failure::Failed(error)) => return Err(error),
            }
        }
        let Some(session) = state.session.as_mut() else {
            return Err("tsgo --lsp session is unavailable".into());
        };
        let result = session.diagnose(request);
        if result.is_err() {
            state.session = None;
        }
        result
    }
}

/// Why a server could not be started.
#[derive(Debug)]
enum Failure {
    /// This executable cannot serve pull diagnostics (missing, too old, or hung on start).
    Unsupported(String),
    /// A transient failure; the next call tries again.
    Failed(String),
}

/// A running `tsgo --lsp --stdio`, in its own process group.
#[derive(Debug)]
struct Session {
    executable: PathBuf,
    root: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    next_id: u64,
    next_version: u64,
    timeout: Duration,
    /// Size and modification time of each watched file when the server last saw it.
    files: BTreeMap<PathBuf, Option<(u64, Option<SystemTime>)>>,
    /// Modification times of the `node_modules` directories when the server started.
    modules: BTreeMap<PathBuf, Option<SystemTime>>,
    /// Whether the server has already read the checkout (its disk cache may be stale).
    used: bool,
}

impl Session {
    fn start(
        executable: &Path,
        root: &Path,
        modules: BTreeMap<PathBuf, Option<SystemTime>>,
    ) -> Result<Self, Failure> {
        let mut command = Command::new(executable);
        command
            .args(["--lsp", "--stdio"])
            .current_dir(root)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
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
        let mut child = sace_host::spawn_in_group_with_stdin(&mut command, Stdio::piped())
            .map_err(|error| {
                let message = format!("could not start {} --lsp: {error}", executable.display());
                if error.kind() == io::ErrorKind::NotFound {
                    Failure::Unsupported(message)
                } else {
                    Failure::Failed(message)
                }
            })?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            sace_host::kill_tree(&mut child);
            let _ = child.wait();
            return Err(Failure::Failed("tsgo --lsp has no stdio pipes".into()));
        };
        let (sender, messages) = mpsc::channel();
        if let Err(error) = thread::Builder::new()
            .name("sace-tsgo-lsp".into())
            .spawn(move || read_messages(stdout, &sender))
        {
            sace_host::kill_tree(&mut child);
            let _ = child.wait();
            return Err(Failure::Failed(format!(
                "could not read tsgo --lsp output: {error}"
            )));
        }
        let mut session = Self {
            executable: executable.to_path_buf(),
            root: root.to_path_buf(),
            child,
            stdin: Some(stdin),
            messages,
            next_id: 1,
            next_version: 1,
            timeout: sace_host::timeout_from_env("SACE_TS_EXTERNAL_TIMEOUT_MS", REQUEST_TIMEOUT),
            files: BTreeMap::new(),
            modules,
            used: false,
        };
        let uri = file_uri(root);
        let params = json!({
            "processId": std::process::id(),
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": "sace"}],
            "capabilities": {
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false},
                    "diagnostic": {"dynamicRegistration": false},
                },
            },
        });
        let initialized = session
            .request(
                "initialize",
                &params,
                session.timeout.min(INITIALIZE_TIMEOUT),
            )
            .map_err(Failure::Unsupported)?;
        if initialized
            .pointer("/capabilities/diagnosticProvider")
            .is_none_or(Value::is_null)
        {
            return Err(Failure::Unsupported(format!(
                "{} --lsp does not offer pull diagnostics",
                executable.display()
            )));
        }
        session
            .notify("initialized", &json!({}))
            .map_err(Failure::Failed)?;
        Ok(session)
    }

    fn diagnose(
        &mut self,
        request: &Request<'_>,
    ) -> Result<BTreeMap<PathBuf, Vec<LspDiagnostic>>, String> {
        self.refresh(&request.watched)?;
        self.used = true;
        let mut documents = OpenDocuments {
            session: self,
            uris: BTreeSet::new(),
        };
        for (path, text) in &request.open {
            documents.open(path, text)?;
        }
        let mut diagnostics = BTreeMap::new();
        for target in &request.targets {
            let timeout = documents.session.timeout;
            let report = documents.session.request(
                "textDocument/diagnostic",
                &json!({"textDocument": {"uri": file_uri(target)}}),
                timeout,
            )?;
            diagnostics.insert(target.clone(), parse_report(&report)?);
        }
        Ok(diagnostics)
    }

    /// Tell the server which watched files changed on disk since it last saw them: it has no
    /// file watcher of its own here, so it would otherwise keep checking against stale bytes.
    fn refresh(&mut self, watched: &[PathBuf]) -> Result<(), String> {
        let mut changes = Vec::new();
        for path in watched {
            let current = fs::metadata(path)
                .ok()
                .map(|metadata| (metadata.len(), metadata.modified().ok()));
            let kind = match self.files.insert(path.clone(), current) {
                Some(previous) if previous == current => continue,
                None if !self.used => continue,
                Some(None) => 1,
                Some(Some(_)) | None if current.is_none() => 3,
                Some(Some(_)) | None => 2,
            };
            changes.push(json!({"uri": file_uri(path), "type": kind}));
        }
        if changes.is_empty() {
            return Ok(());
        }
        self.notify(
            "workspace/didChangeWatchedFiles",
            &json!({"changes": changes}),
        )
    }

    fn notify(&mut self, method: &str, params: &Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "tsgo --lsp input is closed".to_owned())?;
        write_frame(stdin, message).map_err(|error| format!("tsgo --lsp write failed: {error}"))
    }

    /// Send request `method` and wait for its answer, serving the server's own requests
    /// meanwhile. The deadline is measured by the waits themselves (no clock is read, like
    /// [`sace_host::wait_bounded`]): each idle poll counts in full and each message
    /// [`MESSAGE_COST`], so a chatty server cannot hold the call open forever.
    fn request(
        &mut self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let mut waited = Duration::ZERO;
        loop {
            let step = POLL_INTERVAL.min(timeout.saturating_sub(waited));
            let message = match self.messages.recv_timeout(step) {
                Ok(message) => {
                    waited += MESSAGE_COST;
                    message
                }
                Err(RecvTimeoutError::Timeout) if waited < timeout => {
                    waited += step.max(MESSAGE_COST);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "tsgo --lsp did not answer {method} within {} ms \
                         (SACE_TS_EXTERNAL_TIMEOUT_MS)",
                        timeout.as_millis()
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("tsgo --lsp exited during {method}"));
                }
            };
            if let Some(server_method) = message.get("method").and_then(Value::as_str) {
                if let Some(request_id) = message.get("id") {
                    let result = server_request_result(server_method, &message);
                    self.send(&json!({"jsonrpc": "2.0", "id": request_id, "result": result}))?;
                }
                continue;
            }
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(format!("tsgo --lsp {method} failed: {error}"));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.request("shutdown", &Value::Null, SHUTDOWN_TIMEOUT);
            let _ = self.notify("exit", &Value::Null);
        }
        // Closing stdin ends the server's read loop; past the deadline its tree is killed.
        self.stdin = None;
        let _ = sace_host::wait_bounded(&mut self.child, SHUTDOWN_TIMEOUT);
    }
}

/// Documents opened for one call; each is closed again when this guard drops, even on an error,
/// so no staged buffer outlives its validation.
struct OpenDocuments<'a> {
    session: &'a mut Session,
    uris: BTreeSet<String>,
}

impl OpenDocuments<'_> {
    fn open(&mut self, path: &Path, text: &str) -> Result<(), String> {
        let uri = file_uri(path);
        if self.uris.contains(&uri) {
            return Ok(());
        }
        let version = self.session.next_version;
        self.session.next_version += 1;
        self.session.notify(
            "textDocument/didOpen",
            &json!({"textDocument": {
                "uri": uri,
                "languageId": language_id(path),
                "version": version,
                "text": text,
            }}),
        )?;
        self.uris.insert(uri);
        Ok(())
    }
}

impl Drop for OpenDocuments<'_> {
    fn drop(&mut self) {
        for uri in std::mem::take(&mut self.uris) {
            let _ = self.session.notify(
                "textDocument/didClose",
                &json!({"textDocument": {"uri": uri}}),
            );
        }
    }
}

impl std::fmt::Debug for OpenDocuments<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenDocuments")
            .field("uris", &self.uris)
            .finish_non_exhaustive()
    }
}

/// The answer to a request the server sends the client: no settings, no-op registrations.
fn server_request_result(method: &str, message: &Value) -> Value {
    if method == "workspace/configuration" {
        let items = message
            .pointer("/params/items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        return Value::Array(vec![Value::Null; items]);
    }
    Value::Null
}

fn fingerprint_modules(modules: &[PathBuf]) -> BTreeMap<PathBuf, Option<SystemTime>> {
    modules
        .iter()
        .map(|path| {
            let modified = fs::metadata(path).and_then(|metadata| metadata.modified());
            (path.clone(), modified.ok())
        })
        .collect()
}

fn language_id(path: &Path) -> &'static str {
    match path.extension().and_then(std::ffi::OsStr::to_str) {
        Some("tsx") => "typescriptreact",
        Some("jsx") => "javascriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        _ => "typescript",
    }
}

/// The error-severity diagnostics of a full `textDocument/diagnostic` report.
fn parse_report(report: &Value) -> Result<Vec<LspDiagnostic>, String> {
    let items = report
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("unexpected tsgo --lsp diagnostic report: {report}"))?;
    let mut diagnostics = Vec::new();
    for item in items {
        if item
            .get("severity")
            .and_then(Value::as_u64)
            .is_some_and(|severity| severity != SEVERITY_ERROR)
        {
            continue;
        }
        let position = |field: &str| {
            item.pointer(&format!("/range/start/{field}"))
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
        };
        let (Some(line), Some(character)) = (position("line"), position("character")) else {
            return Err(format!("tsgo --lsp diagnostic has no position: {item}"));
        };
        let code = match item.get("code") {
            Some(Value::Number(code)) => code.to_string(),
            Some(Value::String(code)) => code.trim_start_matches("TS").to_owned(),
            _ => "0".to_owned(),
        };
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        diagnostics.push(LspDiagnostic {
            line,
            character,
            code,
            message,
        });
    }
    Ok(diagnostics)
}

fn read_messages(stdout: ChildStdout, sender: &Sender<Value>) {
    let mut reader = BufReader::new(stdout);
    while let Ok(Some(message)) = read_frame(&mut reader) {
        if sender.send(message).is_err() {
            return;
        }
    }
}

/// One `Content-Length`-framed JSON-RPC message, or `None` at the end of the stream.
fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let header = line.trim_end();
        if header.is_empty() {
            if length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let length = length
        .filter(|length| *length <= MESSAGE_LIMIT)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length"))?;
    let mut body = Vec::new();
    reader.take(length as u64).read_to_end(&mut body)?;
    if body.len() != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_frame(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = message.to_string();
    write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    writer.flush()
}

/// The `file://` URI of absolute `path`, on any platform: `\` separators become `/`, a
/// verbatim `\\?\` prefix is dropped, a drive path gains a leading `/` (`file:///C:/...`), a
/// UNC path keeps its host (`file://server/share/...`), and every byte outside the RFC 3986
/// unreserved set, `/` and a drive's `:` is percent-encoded (UTF-8).
pub(crate) fn file_uri(path: &Path) -> String {
    file_uri_from(&path.to_string_lossy())
}

fn file_uri_from(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = if let Some(unc) = path.strip_prefix("//?/UNC/") {
        format!("//{unc}")
    } else {
        path.strip_prefix("//?/").unwrap_or(&path).to_owned()
    };
    let (prefix, rest) = match path.strip_prefix("//") {
        Some(unc) => ("file://", unc),
        None if path.starts_with('/') => ("file://", path.as_str()),
        None => ("file:///", path.as_str()),
    };
    let drive = rest.len() >= 2
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && prefix == "file:///";
    let mut uri = String::from(prefix);
    for (index, byte) in rest.bytes().enumerate() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/')
            || (drive && index == 1);
        if keep {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::{LspDiagnostic, file_uri_from, parse_report, read_frame, write_frame};
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn unix_paths_become_file_uris() {
        assert_eq!(
            file_uri_from("/home/dev/repo/src/a.ts"),
            "file:///home/dev/repo/src/a.ts"
        );
        assert_eq!(
            file_uri_from("/home/dev/my repo/src/ünï code#1.tsx"),
            "file:///home/dev/my%20repo/src/%C3%BCn%C3%AF%20code%231.tsx"
        );
        assert_eq!(file_uri_from("/a/b%c.ts"), "file:///a/b%25c.ts");
    }

    #[test]
    fn windows_drive_verbatim_and_unc_paths_become_file_uris() {
        assert_eq!(
            file_uri_from(r"C:\Users\Dev\repo\src\App.tsx"),
            "file:///C:/Users/Dev/repo/src/App.tsx"
        );
        assert_eq!(
            file_uri_from(r"\\?\D:\work\my app\x.ts"),
            "file:///D:/work/my%20app/x.ts"
        );
        assert_eq!(
            file_uri_from("C:/a:b/x.ts"),
            "file:///C:/a%3Ab/x.ts",
            "only the drive colon stays literal"
        );
        assert_eq!(
            file_uri_from(r"\\server\share\x.ts"),
            "file://server/share/x.ts"
        );
        assert_eq!(
            file_uri_from(r"\\?\UNC\server\share\x.ts"),
            "file://server/share/x.ts"
        );
    }

    #[test]
    fn frames_round_trip_and_reject_oversized_or_truncated_input() {
        let mut buffer = Vec::new();
        let message = json!({"jsonrpc": "2.0", "id": 1, "result": {"text": "🦀"}});
        write_frame(&mut buffer, &message).unwrap();
        write_frame(&mut buffer, &json!({"jsonrpc": "2.0", "method": "x"})).unwrap();
        let mut reader = Cursor::new(buffer);
        assert_eq!(read_frame(&mut reader).unwrap(), Some(message));
        assert!(read_frame(&mut reader).unwrap().is_some());
        assert_eq!(read_frame(&mut reader).unwrap(), None);
        let mut huge = Cursor::new(b"Content-Length: 999999999999\r\n\r\n{}".to_vec());
        assert!(read_frame(&mut huge).is_err());
        let mut short = Cursor::new(b"Content-Length: 10\r\n\r\n{}".to_vec());
        assert!(read_frame(&mut short).is_err());
    }

    #[test]
    fn reports_keep_only_errors_with_their_codes() {
        let report = json!({"kind": "full", "items": [
            {"range": {"start": {"line": 2, "character": 18}}, "severity": 1, "code": 7006,
             "message": "Parameter 'p' implicitly has an 'any' type."},
            {"range": {"start": {"line": 1, "character": 4}}, "severity": 4, "code": 6133,
             "message": "'u' is declared but its value is never read."},
            {"range": {"start": {"line": 0, "character": 0}}, "code": "TS2307",
             "message": "Cannot find module 'nope'."},
        ]});
        assert_eq!(
            parse_report(&report).unwrap(),
            [
                LspDiagnostic {
                    line: 2,
                    character: 18,
                    code: "7006".into(),
                    message: "Parameter 'p' implicitly has an 'any' type.".into(),
                },
                LspDiagnostic {
                    line: 0,
                    character: 0,
                    code: "2307".into(),
                    message: "Cannot find module 'nope'.".into(),
                },
            ]
        );
        assert!(parse_report(&json!({"kind": "unchanged"})).is_err());
    }
}
