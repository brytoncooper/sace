//! Universal `provides` / `consumes` boundary linker: a symbol in one language that serves a
//! protocol endpoint (an HTTP route, a SQL table, an environment variable, an event topic, a
//! script, a named contract) and every symbol in any language that uses it are linked by
//! [`EdgeKind::CrossLangContract`] edges, so `callers`, `impact` and `slice_pr` follow them.
//!
//! Pure and deterministic like [`crate::cross_lang`] (no I/O, `BTreeMap`/`BTreeSet` only), and
//! language-agnostic: keys are protocol facts, never language syntax.
//!
//! # Boundary keys
//!
//! | key | example | matched |
//! |---|---|---|
//! | `http:<VERB>:<path>` | `http:GET:/api/orders/*` | like [`crate::cross_lang::http`] routes (`*` params, `/api` mounts) |
//! | `sql:table:<table>` | `sql:table:orders` | exact, lowercased, schema dropped |
//! | `sql:col:<table>.<col>` | `sql:col:orders.total` | exact, lowercased |
//! | `env:<NAME>` | `env:STRIPE_KEY` | exact, case-sensitive |
//! | `event:<topic>` | `event:order.created` | exact |
//! | `script:<runner>:<name>` | `script:npm:build` | exact (runner lowercased) |
//! | `contract:<name>` | `contract:Quote` | exact |
//!
//! # Where facts come from
//!
//! 1. Contract surfaces: a `provides <key>` / `consumes <key>` line of a symbol's
//!    `contract.surface` (emitted by the language adapters: SQL `CREATE TABLE`, config `.env` /
//!    compose / workflow `env:` keys, Rust / Python routes, env reads and SQL literals). HTTP
//!    `provides` lines are read by [`crate::cross_lang::http::provider_endpoints`] alongside the
//!    `<VERB> /<uri> -> <action>` route tables.
//! 2. Declarative rules: the built-in TypeScript / JavaScript pack ([`BUILTIN_RULES`]) plus the
//!    repo's own [`RULES_PATH`] (see [`parse_rules`]), applied to symbol bodies with a linear,
//!    backtracking-free prefix matcher.
//! 3. SQL string literals of TypeScript / JavaScript bodies ([`sql_tables_in_text`]).
//!
//! Every live consumer of a key is linked to every live provider of it (never to itself).

use crate::cross_lang::http::{self, Endpoint};
use sace_model::{DependencyEdge, Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Longest accepted prefix, captured value or key.
pub const MAX_TOKEN: usize = 512;

/// Which side of a boundary a fact is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Provides,
    Consumes,
}

impl Role {
    fn word(self) -> &'static str {
        match self {
            Self::Provides => "provides",
            Self::Consumes => "consumes",
        }
    }
}

/// The protocol family of a key / rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Http,
    Sql,
    Env,
    Event,
    Script,
    Contract,
}

impl Kind {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "http" => Self::Http,
            "sql" => Self::Sql,
            "env" => Self::Env,
            "event" => Self::Event,
            "script" => Self::Script,
            "contract" => Self::Contract,
            _ => return None,
        })
    }
}

/// One boundary fact of a symbol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fact {
    pub role: Role,
    /// Canonical key (see the module docs).
    pub key: String,
}

fn bounded(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_TOKEN && !s.contains(char::is_whitespace)
}

fn sql_ident(raw: &str) -> Option<String> {
    let t = raw.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    let ok = !t.is_empty()
        && t.len() <= 128
        && t.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    ok.then(|| t.to_ascii_lowercase())
}

fn env_name(raw: &str) -> Option<String> {
    let ok = raw.len() <= 128
        && raw
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    ok.then(|| raw.to_string())
}

/// The `sql:table:` key of a (possibly schema-qualified / quoted) table name.
pub fn sql_table_key(table: &str) -> Option<String> {
    let last = table.rsplit('.').next().unwrap_or(table);
    sql_ident(last).map(|t| format!("sql:table:{t}"))
}

/// Canonical form of `raw` (see the module docs), `None` when it is not a valid key.
pub fn normalize_key(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if !bounded(raw) {
        return None;
    }
    let (kind, rest) = raw.split_once(':')?;
    match Kind::parse(kind)? {
        Kind::Http => {
            let (verb, path) = rest.split_once(':')?;
            if !path.starts_with('/') {
                return None;
            }
            http::canonical_key(verb, path)
        }
        Kind::Sql => {
            if let Some(t) = rest.strip_prefix("table:") {
                sql_table_key(t)
            } else {
                let (t, c) = rest.strip_prefix("col:")?.split_once('.')?;
                Some(format!("sql:col:{}.{}", sql_ident(t)?, sql_ident(c)?))
            }
        }
        Kind::Env => env_name(rest).map(|n| format!("env:{n}")),
        Kind::Event => Some(format!("event:{rest}")),
        Kind::Script => {
            let (runner, name) = rest.split_once(':')?;
            let runner = runner.to_ascii_lowercase();
            let ok = !runner.is_empty()
                && !name.is_empty()
                && runner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            ok.then(|| format!("script:{runner}:{name}"))
        }
        Kind::Contract => (!rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-')))
        .then(|| format!("contract:{rest}")),
    }
}

/// The `provides` / `consumes` lines of a contract surface, canonicalized (invalid keys
/// dropped). Deterministic and sorted.
pub fn surface_facts(surface: &str) -> BTreeSet<Fact> {
    let mut out = BTreeSet::new();
    if !surface.contains("provides ") && !surface.contains("consumes ") {
        return out;
    }
    for line in surface.lines() {
        let t = line.trim();
        let (role, rest) = if let Some(r) = t.strip_prefix("provides ") {
            (Role::Provides, r)
        } else if let Some(r) = t.strip_prefix("consumes ") {
            (Role::Consumes, r)
        } else {
            continue;
        };
        if let Some(key) = normalize_key(rest) {
            out.insert(Fact { role, key });
        }
    }
    out
}

/// A surface line declaring `role` of `key` (what adapters append to their contracts).
pub fn fact_line(role: Role, key: &str) -> String {
    format!("{} {key}", role.word())
}

/// Repo-relative path of the declarative rules file.
pub const RULES_PATH: &str = ".sace/bridges.toml";

/// Rules files larger than this are rejected.
pub const MAX_RULES_BYTES: usize = 256 * 1024;

/// At most this many rules per file.
pub const MAX_RULES: usize = 256;

/// At most this many prefixes per rule (after `{method}` expansion).
pub const MAX_PREFIXES: usize = 128;

/// How a rule reads the value after its prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// The first string literal (`"x"`, `'x'`, `` `x` ``, optionally `f` / `r` / `b`-prefixed).
    Quoted,
    /// An identifier (`[A-Za-z0-9_$]+`), e.g. `process.env.NAME`.
    Ident,
}

/// One declarative rule (see [`parse_rules`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    /// Languages the rule applies to; empty = every code language.
    pub languages: Vec<String>,
    pub role: Role,
    pub kind: Kind,
    /// `(prefix, HTTP method)` pairs after `{method}` expansion.
    pub prefixes: Vec<(String, String)>,
    pub capture: Capture,
    /// `script` rules: the runner of `script:<runner>:<name>`.
    pub runner: Option<String>,
    /// `http` rules: a prefix whose first string literal mounts every captured path.
    pub mount: Option<String>,
    /// `http` rules: accept paths without a leading `/`.
    pub relative: bool,
    /// 1-based line of the rule's header in its file.
    pub line: u32,
    /// The rules-file symbol declaring a repo rule (`None` for built-in rules): every symbol
    /// the rule matches gets a `CrossLangContract` edge to it, so `callers` on a rule lists what
    /// it binds and the rules file joins every matched symbol's closure slice.
    pub origin: Option<SymbolId>,
}

/// A rules-file error: 1-based line and message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuleError {
    pub line: u32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    Str(String),
    Bool(bool),
    Array(Vec<String>),
}

/// Minimal TOML-subset reader: `[[rule]]` tables of `key = value` pairs whose values are basic /
/// literal strings, booleans or (multi-line) arrays of strings, `#` comments. Single pass,
/// linear in the input, no recursion.
struct Reader<'a> {
    src: &'a [u8],
    pos: usize,
    line: u32,
}

impl Reader<'_> {
    fn err(&self, message: impl Into<String>) -> RuleError {
        RuleError {
            line: self.line,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.pos += 1;
        if c == b'\n' {
            self.line += 1;
        }
        Some(c)
    }

    /// Skip spaces / tabs (and, with `newlines`, line breaks and comments).
    fn skip(&mut self, newlines: bool) {
        while let Some(c) = self.peek() {
            match c {
                b' ' | b'\t' | b'\r' => {
                    self.bump();
                }
                b'\n' if newlines => {
                    self.bump();
                }
                b'#' if newlines => {
                    while self.peek().is_some_and(|c| c != b'\n') {
                        self.bump();
                    }
                }
                _ => break,
            }
        }
    }

    /// The rest of the line must be blank or a comment.
    fn end_of_line(&mut self) -> Result<(), RuleError> {
        self.skip(false);
        match self.peek() {
            None | Some(b'\n') => Ok(()),
            Some(b'#') => {
                while self.peek().is_some_and(|c| c != b'\n') {
                    self.bump();
                }
                Ok(())
            }
            Some(_) => Err(self.err("unexpected text after the value")),
        }
    }

    fn string(&mut self, quote: u8) -> Result<String, RuleError> {
        self.bump();
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(c) = self.bump() else {
                return Err(self.err("unterminated string"));
            };
            match c {
                b'\n' => return Err(self.err("unterminated string (line break)")),
                c if c == quote => break,
                b'\\' if quote == b'"' => {
                    let e = self.bump().ok_or_else(|| self.err("unterminated escape"))?;
                    out.push(match e {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'n' => b'\n',
                        b't' => b'\t',
                        _ => {
                            return Err(self.err(format!(
                                "unsupported escape `\\{}` (use \\\" \\\\ \\n or \\t)",
                                char::from(e)
                            )));
                        }
                    });
                }
                c => out.push(c),
            }
            if out.len() > MAX_TOKEN {
                return Err(self.err(format!("string longer than {MAX_TOKEN} bytes")));
            }
        }
        String::from_utf8(out).map_err(|_| self.err("string is not valid UTF-8"))
    }

    fn value(&mut self) -> Result<Value, RuleError> {
        match self.peek() {
            Some(q @ (b'"' | b'\'')) => {
                if self.src.get(self.pos..self.pos + 3) == Some(&[q, q, q][..]) {
                    return Err(self.err("multi-line strings are not supported"));
                }
                self.string(q).map(Value::Str)
            }
            Some(b't') if self.src[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(Value::Bool(true))
            }
            Some(b'f') if self.src[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(Value::Bool(false))
            }
            Some(b'[') => {
                self.bump();
                let mut items = Vec::new();
                loop {
                    self.skip(true);
                    match self.peek() {
                        Some(b']') => {
                            self.bump();
                            return Ok(Value::Array(items));
                        }
                        Some(q @ (b'"' | b'\'')) => {
                            items.push(self.string(q)?);
                            if items.len() > MAX_PREFIXES {
                                return Err(
                                    self.err(format!("array longer than {MAX_PREFIXES} items"))
                                );
                            }
                            self.skip(true);
                            match self.peek() {
                                Some(b',') => {
                                    self.bump();
                                }
                                Some(b']') => {}
                                _ => return Err(self.err("expected `,` or `]` in array")),
                            }
                        }
                        None => return Err(self.err("unterminated array")),
                        Some(_) => return Err(self.err("arrays may only hold strings")),
                    }
                }
            }
            _ => Err(self.err("expected a string, `true`, `false` or an array of strings")),
        }
    }

    fn key(&mut self) -> Result<String, RuleError> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            self.bump();
        }
        if start == self.pos {
            return Err(self.err("expected a key"));
        }
        Ok(String::from_utf8_lossy(&self.src[start..self.pos]).into_owned())
    }
}

type RawRule = (u32, BTreeMap<String, Value>);

fn read_tables(text: &str) -> Result<Vec<RawRule>, RuleError> {
    let mut r = Reader {
        src: text.as_bytes(),
        pos: 0,
        line: 1,
    };
    let mut tables: Vec<RawRule> = Vec::new();
    loop {
        r.skip(true);
        let Some(c) = r.peek() else {
            return Ok(tables);
        };
        if c == b'[' {
            let line = r.line;
            let end = r.src[r.pos..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(r.src.len(), |n| r.pos + n);
            let header = String::from_utf8_lossy(&r.src[r.pos..end]);
            let header = header.split('#').next().unwrap_or_default().trim();
            let inner = header
                .strip_prefix("[[")
                .and_then(|h| h.strip_suffix("]]"))
                .map(str::trim);
            if inner != Some("rule") {
                return Err(r.err(format!(
                    "unsupported table `{header}` (only `[[rule]]` tables are allowed)"
                )));
            }
            if tables.len() == MAX_RULES {
                return Err(r.err(format!("more than {MAX_RULES} rules")));
            }
            r.pos = end;
            tables.push((line, BTreeMap::new()));
            continue;
        }
        let Some((_, table)) = tables.last_mut() else {
            return Err(r.err("keys must follow a `[[rule]]` header"));
        };
        let key = r.key()?;
        r.skip(false);
        if r.bump() != Some(b'=') {
            return Err(r.err(format!("expected `=` after `{key}`")));
        }
        r.skip(false);
        let value = r.value()?;
        r.end_of_line()?;
        if table.insert(key.clone(), value).is_some() {
            return Err(r.err(format!("duplicate key `{key}`")));
        }
    }
}

fn take_str(t: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    match t.remove(key) {
        None => Ok(None),
        Some(Value::Str(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn take_list(t: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<Vec<String>>, String> {
    match t.remove(key) {
        None => Ok(None),
        Some(Value::Array(a)) => Ok(Some(a)),
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

fn take_bool(t: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match t.remove(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(_) => Err(format!("`{key}` must be `true` or `false`")),
    }
}

fn build_rule(line: u32, mut t: BTreeMap<String, Value>) -> Result<Rule, String> {
    let name = take_str(&mut t, "name")?.ok_or("missing `name`")?;
    if name.is_empty() || name.len() > 64 {
        return Err("`name` must be 1-64 characters".into());
    }
    let role = match take_str(&mut t, "role")?.as_deref() {
        Some("provides") => Role::Provides,
        Some("consumes") => Role::Consumes,
        Some(other) => return Err(format!("unknown role `{other}` (provides or consumes)")),
        None => return Err("missing `role` (provides or consumes)".into()),
    };
    let kind_word = take_str(&mut t, "kind")?.ok_or("missing `kind`")?;
    let kind = Kind::parse(&kind_word).ok_or_else(|| {
        format!("unknown kind `{kind_word}` (http, sql, env, event, script or contract)")
    })?;
    let mut prefixes = take_list(&mut t, "prefixes")?.unwrap_or_default();
    if let Some(p) = take_str(&mut t, "prefix")? {
        prefixes.insert(0, p);
    }
    if prefixes.is_empty() {
        return Err("missing `prefix` / `prefixes`".into());
    }
    let methods = take_list(&mut t, "methods")?;
    let method = take_str(&mut t, "method")?;
    if method.is_some() && kind != Kind::Http {
        return Err("`method` is only allowed on `http` rules".into());
    }
    let templated = prefixes.iter().any(|p| p.contains("{method}"));
    let mut expanded = Vec::new();
    match (&methods, templated) {
        (Some(ms), true) if !ms.is_empty() => {
            if method.is_some() {
                return Err("`method` and `methods` are mutually exclusive".into());
            }
            for m in ms {
                if m.is_empty() || m.len() > 16 || !m.chars().all(|c| c.is_ascii_alphabetic()) {
                    return Err(format!("invalid method `{m}`"));
                }
                for p in &prefixes {
                    expanded.push((p.replace("{method}", m), http::normalize_method(m)));
                }
            }
        }
        (_, true) => return Err("`{method}` in a prefix needs a non-empty `methods`".into()),
        (Some(_), false) => {
            return Err("`methods` needs a `{method}` placeholder in a prefix".into());
        }
        (None, false) => {
            let m = http::normalize_method(method.as_deref().unwrap_or("*"));
            expanded.extend(prefixes.into_iter().map(|p| (p, m.clone())));
        }
    }
    if expanded.len() > MAX_PREFIXES {
        return Err(format!("more than {MAX_PREFIXES} prefixes"));
    }
    if let Some((p, _)) = expanded
        .iter()
        .find(|(p, _)| p.is_empty() || p.len() > 128 || p.contains('\n'))
    {
        return Err(format!("invalid prefix `{p}` (1-128 bytes, one line)"));
    }
    let capture = if take_bool(&mut t, "quote")?.unwrap_or(true) {
        Capture::Quoted
    } else {
        Capture::Ident
    };
    let runner = take_str(&mut t, "runner")?;
    match (kind, &runner) {
        (Kind::Script, None) => return Err("`script` rules need a `runner`".into()),
        (Kind::Script, Some(r)) if normalize_key(&format!("script:{r}:x")).is_none() => {
            return Err(format!("invalid runner `{r}`"));
        }
        (Kind::Script, Some(_)) | (_, None) => {}
        (_, Some(_)) => return Err("`runner` is only allowed on `script` rules".into()),
    }
    let mount = take_str(&mut t, "mount")?;
    let relative = take_bool(&mut t, "relative")?.unwrap_or(false);
    if kind != Kind::Http && (mount.is_some() || relative) {
        return Err("`mount` / `relative` are only allowed on `http` rules".into());
    }
    let languages = take_list(&mut t, "languages")?.unwrap_or_default();
    if let Some(unknown) = t.keys().next() {
        return Err(format!(
            "unknown key `{unknown}` (name, languages, role, kind, prefix, prefixes, method, methods, quote, runner, mount, relative)"
        ));
    }
    Ok(Rule {
        name,
        languages,
        role,
        kind,
        prefixes: expanded,
        capture,
        runner,
        mount,
        relative,
        line,
        origin: None,
    })
}

/// Parse a rules file (the [`RULES_PATH`] format):
///
/// ```toml
/// [[rule]]
/// name = "bus-publish"                   # required, unique
/// languages = ["typescript", "python"]  # optional filter (default: every code language)
/// role = "consumes"                     # or "provides"
/// kind = "event"                        # http | sql | env | event | script | contract
/// prefix = "eventBus.publish("          # or prefixes = [...]; `{method}` expands `methods`
/// quote = true                          # first string literal (default); false = identifier
/// ```
///
/// `http` rules also take `method` (default any), `methods` (with `{method}` prefixes), `mount`
/// (a prefix whose first string literal is prepended to every path, e.g. `@Controller(`) and
/// `relative` (accept paths without a leading `/`); `script` rules need `runner`. Anything else
/// (unknown keys or tables, duplicate names, a file over [`MAX_RULES_BYTES`]) is an error: the
/// whole file is rejected, never partially applied.
pub fn parse_rules(text: &str) -> Result<Vec<Rule>, Vec<RuleError>> {
    if text.len() > MAX_RULES_BYTES {
        return Err(vec![RuleError {
            line: 1,
            message: format!("rules file larger than {MAX_RULES_BYTES} bytes"),
        }]);
    }
    let tables = read_tables(text).map_err(|e| vec![e])?;
    let mut rules: Vec<Rule> = Vec::new();
    let mut errors = Vec::new();
    for (line, table) in tables {
        match build_rule(line, table) {
            Ok(rule) if rules.iter().any(|r| r.name == rule.name) => errors.push(RuleError {
                line,
                message: format!("duplicate rule name `{}`", rule.name),
            }),
            Ok(rule) => rules.push(rule),
            Err(message) => errors.push(RuleError {
                line,
                message: format!("invalid rule: {message}"),
            }),
        }
    }
    if errors.is_empty() {
        Ok(rules)
    } else {
        Err(errors)
    }
}

/// Built-in TypeScript / JavaScript rules (Express / Fastify / Hono / `NestJS` routes,
/// `process.env` / `import.meta.env` reads), in the [`RULES_PATH`] format.
pub const BUILTIN_RULES: &str = r#"
[[rule]]
name = "ts-env-member"
languages = ["typescript", "javascript"]
role = "consumes"
kind = "env"
prefixes = ["process.env.", "import.meta.env.", "Bun.env."]
quote = false

[[rule]]
name = "ts-env-index"
languages = ["typescript", "javascript"]
role = "consumes"
kind = "env"
prefixes = ["process.env[", "import.meta.env[", "Bun.env[", "Deno.env.get("]

[[rule]]
name = "ts-http-routes"
languages = ["typescript", "javascript"]
role = "provides"
kind = "http"
prefixes = ["app.{method}(", "router.{method}(", "server.{method}(", "fastify.{method}("]
methods = ["get", "post", "put", "patch", "delete", "head", "options", "all"]

[[rule]]
name = "ts-nest-routes"
languages = ["typescript", "javascript"]
role = "provides"
kind = "http"
prefixes = ["@{method}("]
methods = ["Get", "Post", "Put", "Patch", "Delete", "Head", "Options", "All"]
mount = "@Controller("
relative = true
"#;

/// The parsed [`BUILTIN_RULES`] (a parse failure is a bug caught by the unit tests; it yields
/// no rules rather than a panic).
pub fn builtin_rules() -> Vec<Rule> {
    parse_rules(BUILTIN_RULES).unwrap_or_default()
}

/// Live members of the [`RULES_PATH`] container of `snapshot`, in file order.
fn rules_members(snapshot: &Snapshot) -> Option<Vec<&SymbolVersion>> {
    let ctr = snapshot
        .containers
        .values()
        .find(|c| c.path_meta == RULES_PATH)?;
    let mut mems: Vec<&SymbolVersion> = snapshot
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == ctr.container_id)
        .map(|(_, sv)| sv)
        .collect();
    mems.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    Some(mems)
}

fn file_text(mems: &[&SymbolVersion]) -> String {
    let mut text = String::new();
    for sv in mems {
        text.push_str(&sv.body);
        if !sv.body.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

/// `(first file line, symbol)` of each member, in file order.
fn line_starts<'a>(mems: &[&'a SymbolVersion]) -> Vec<(u32, &'a SymbolId)> {
    let mut starts = Vec::new();
    let mut line = 1u32;
    for sv in mems {
        starts.push((line, &sv.symbol_id));
        let n = sv.body.lines().count().max(1);
        line = line.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
    }
    starts
}

/// The member holding file line `line`, and the line within it.
fn line_owner<'a>(starts: &[(u32, &'a SymbolId)], line: u32) -> Option<(&'a SymbolId, u32)> {
    starts
        .iter()
        .rev()
        .find(|(s, _)| *s <= line)
        .map(|(s, sid)| (*sid, line - s + 1))
}

/// The repo's [`RULES_PATH`] rules in `snapshot`, each with its declaring symbol as `origin`
/// (none when absent or malformed: a malformed file is reported by [`validate_rules`], never
/// partially applied).
pub fn repo_rules(snapshot: &Snapshot) -> Vec<Rule> {
    let Some(mems) = rules_members(snapshot) else {
        return Vec::new();
    };
    let Ok(mut rules) = parse_rules(&file_text(&mems)) else {
        return Vec::new();
    };
    let starts = line_starts(&mems);
    for r in &mut rules {
        r.origin = line_owner(&starts, r.line).map(|(sid, _)| sid.clone());
    }
    rules
}

/// Built-in plus repo rules active in `snapshot`.
pub fn active_rules(snapshot: &Snapshot) -> Vec<Rule> {
    let mut rules = builtin_rules();
    rules.extend(repo_rules(snapshot));
    rules
}

/// Diagnostics for a malformed [`RULES_PATH`] when one of its symbols is in `to_check`, each
/// anchored to the member symbol (and line within it) the error falls in.
pub fn validate_rules(snapshot: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Vec<Diagnostic> {
    let Some(mems) = rules_members(snapshot) else {
        return Vec::new();
    };
    if !mems.iter().any(|sv| to_check.contains(&sv.symbol_id)) {
        return Vec::new();
    }
    let Err(errors) = parse_rules(&file_text(&mems)) else {
        return Vec::new();
    };
    let starts = line_starts(&mems);
    errors
        .into_iter()
        .map(|e| {
            let (sid, line) = line_owner(&starts, e.line).unwrap_or((&mems[0].symbol_id, 1));
            Diagnostic {
                symbol_id: sid.clone(),
                line,
                message: format!("{RULES_PATH}: {}", e.message),
                suggestion: Some(
                    "fix the rule (see sace_engine::bridges::parse_rules); a malformed rules file applies no repo rules".into(),
                ),
            }
        })
        .collect()
}

/// Languages whose bodies are prose or data: no rule applies unless it names them.
const NON_CODE_LANGUAGES: &[&str] = &["markdown", "config", "html", "css", "sql"];

/// Languages the SQL string-literal scanner reads.
const SQL_LITERAL_LANGUAGES: &[&str] = &["typescript", "javascript"];

impl Rule {
    fn applies_to(&self, language: &str) -> bool {
        if self.languages.is_empty() {
            !NON_CODE_LANGUAGES.contains(&language)
        } else {
            self.languages.iter().any(|l| l == language)
        }
    }
}

/// The string literal starting at `at` (after whitespace and an optional `f` / `r` / `b` / `u`
/// / `r#` prefix), or `None`. Bounded by [`MAX_TOKEN`].
fn literal_at(text: &str, at: usize) -> Option<String> {
    let rest = text.get(at..)?;
    let rest = rest.trim_start();
    let rest = rest.trim_start_matches(['f', 'F', 'r', 'R', 'b', 'B', 'u', 'U', '#']);
    let mut chars = rest.chars();
    let quote = chars.next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let mut out = String::new();
    let mut escaped = false;
    for c in chars {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return Some(out);
        } else if c == '\n' && quote != '`' {
            return None;
        } else {
            out.push(c);
        }
        if out.len() > MAX_TOKEN {
            return None;
        }
    }
    None
}

fn ident_at(text: &str, at: usize) -> Option<String> {
    let id: String = text
        .get(at..)?
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .take(MAX_TOKEN + 1)
        .collect();
    (!id.is_empty() && id.len() <= MAX_TOKEN).then_some(id)
}

/// Whether the call whose prefix ends at `at` has no arguments (`@Get()`).
fn empty_call_at(text: &str, at: usize) -> bool {
    text.get(at..)
        .is_some_and(|r| r.trim_start().starts_with(')'))
}

fn rule_key(rule: &Rule, method: &str, value: &str, mount: Option<&str>) -> Option<String> {
    match rule.kind {
        Kind::Http => {
            let path = match mount {
                Some(m) if !m.is_empty() => {
                    format!("/{}/{}", m.trim_matches('/'), value.trim_start_matches('/'))
                }
                _ if value.starts_with('/') => value.to_string(),
                _ if rule.relative => format!("/{value}"),
                _ => return None,
            };
            if path.contains(char::is_whitespace) {
                return None;
            }
            http::canonical_key(method, &path)
        }
        Kind::Sql => sql_table_key(value),
        Kind::Env => normalize_key(&format!("env:{value}")),
        Kind::Event => normalize_key(&format!("event:{value}")),
        Kind::Contract => normalize_key(&format!("contract:{value}")),
        Kind::Script => normalize_key(&format!(
            "script:{}:{value}",
            rule.runner.as_deref().unwrap_or_default()
        )),
    }
}

/// The facts `rule` derives from `body` (linear: one substring search per prefix, each match
/// reading at most [`MAX_TOKEN`] bytes).
pub fn rule_facts(rule: &Rule, body: &str) -> BTreeSet<Fact> {
    let mut out = BTreeSet::new();
    let mount = rule.mount.as_deref().and_then(|m| {
        body.find(m).map(|at| {
            let end = at + m.len();
            literal_at(body, end).unwrap_or_default()
        })
    });
    for (prefix, method) in &rule.prefixes {
        for (at, _) in body.match_indices(prefix.as_str()) {
            let end = at + prefix.len();
            let value = match rule.capture {
                Capture::Ident => ident_at(body, end),
                Capture::Quoted => literal_at(body, end).or_else(|| {
                    (rule.kind == Kind::Http && mount.is_some() && empty_call_at(body, end))
                        .then(String::new)
                }),
            };
            let Some(value) = value else {
                continue;
            };
            if let Some(key) = rule_key(rule, method, &value, mount.as_deref()) {
                out.insert(Fact {
                    role: rule.role,
                    key,
                });
            }
        }
    }
    out
}

/// Every boundary fact of `sv` under `rules`: its contract-surface lines, the rule matches of
/// its body and (TypeScript / JavaScript) its SQL string literals.
pub fn facts(sv: &SymbolVersion, rules: &[Rule]) -> BTreeSet<Fact> {
    let mut out = BTreeSet::new();
    if !sv.alive {
        return out;
    }
    out.extend(surface_facts(&sv.contract.surface));
    out.extend(body_facts(sv, rules).0);
    out
}

/// The facts of `sv`'s body only (rules + SQL literals, no surface lines), plus the `origin`
/// of every repo rule that matched it.
fn body_facts(sv: &SymbolVersion, rules: &[Rule]) -> (BTreeSet<Fact>, BTreeSet<SymbolId>) {
    let mut out = BTreeSet::new();
    let mut origins = BTreeSet::new();
    if !sv.alive {
        return (out, origins);
    }
    for rule in rules.iter().filter(|r| r.applies_to(&sv.language)) {
        let found = rule_facts(rule, &sv.body);
        if !found.is_empty()
            && let Some(o) = &rule.origin
        {
            origins.insert(o.clone());
        }
        out.extend(found);
    }
    if SQL_LITERAL_LANGUAGES.contains(&sv.language.as_str()) {
        out.extend(sql_tables_in_text(&sv.body).into_iter().map(|key| Fact {
            role: Role::Consumes,
            key,
        }));
    }
    (out, origins)
}

/// Statement words a SQL string literal starts with.
const SQL_START: &[&str] = &[
    "select", "insert", "update", "delete", "with", "merge", "replace", "upsert",
];

/// The string literals of `text` (`"`, `'`, `` ` ``, triple quotes; `//`, `/* */` and `# `
/// comments skipped). Linear and deterministic; meant for SQL detection only.
pub fn string_literals(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line_blank = true;
    while i < b.len() {
        let c = b[i];
        let hash_comment = c == b'#' && b.get(i + 1) == Some(&b' ') && line_blank;
        if c == b'\n' {
            line_blank = true;
        } else if !c.is_ascii_whitespace() {
            line_blank = false;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') || hash_comment {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i += 2;
        } else if matches!(c, b'"' | b'\'' | b'`') {
            let triple = b.get(i..i + 3) == Some(&[c, c, c][..]);
            let open = if triple { 3 } else { 1 };
            let start = i + open;
            let mut j = start;
            let mut end = None;
            while j < b.len() {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if triple {
                    if b.get(j..j + 3) == Some(&[c, c, c][..]) {
                        end = Some((j, j + 3));
                        break;
                    }
                } else if b[j] == c {
                    end = Some((j, j + 1));
                    break;
                } else if b[j] == b'\n' && c == b'\'' {
                    break;
                }
                j += 1;
            }
            match end {
                Some((close, next)) => {
                    out.push(text.get(start..close).unwrap_or_default().to_string());
                    i = next;
                }
                None => i = j.max(i + 1),
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The `sql:table:` keys a SQL statement text reads or writes (`FROM` / `JOIN` / `INTO` /
/// `UPDATE` targets; `FROM a, b` lists; function calls and sub-queries skipped). `None`-safe on
/// any input; only texts starting with a statement word are read.
pub fn sql_tables_of_statement(sql: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let words: Vec<&str> = sql
        .split(|c: char| c.is_whitespace() || c == ';' || c == '(' || c == ')' || c == ',')
        .collect();
    let first = words.iter().find(|w| !w.is_empty());
    if !first.is_some_and(|w| SQL_START.contains(&w.to_ascii_lowercase().as_str())) {
        return out;
    }
    // Byte-level pass for `FROM a, b` lists and `name(` calls.
    let lower = sql.to_ascii_lowercase();
    for kw in ["from", "join", "into", "update"] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(kw) {
            let at = from + pos;
            from = at + kw.len();
            let before_ok = at == 0
                || !lower.as_bytes()[at - 1].is_ascii_alphanumeric()
                    && lower.as_bytes()[at - 1] != b'_';
            let after = lower.as_bytes().get(from).copied();
            if !before_ok || !after.is_some_and(|c| c.is_ascii_whitespace()) {
                continue;
            }
            let mut rest = &sql[from..];
            loop {
                let t = rest.trim_start();
                let len = t
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric()
                            || matches!(c, '_' | '$' | '.' | '"' | '`' | '[' | ']'))
                    })
                    .unwrap_or(t.len());
                let name = &t[..len];
                let after_name = t[len..].trim_start();
                if name.is_empty() || (kw != "into" && after_name.starts_with('(')) {
                    break;
                }
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "select" | "lateral" | "only"
                ) {
                    break;
                }
                if let Some(key) = sql_table_key(name) {
                    out.insert(key);
                }
                if kw != "from" {
                    break;
                }
                // `FROM a [AS] x, b`: continue after the next top-level comma of this clause.
                let clause_end = after_name
                    .find([',', '(', ')', ';'])
                    .unwrap_or(after_name.len());
                let between = after_name[..clause_end].split_whitespace().count();
                if after_name[clause_end..].starts_with(',') && between <= 2 {
                    rest = &after_name[clause_end + 1..];
                } else {
                    break;
                }
            }
        }
    }
    out
}

/// The `sql:table:` keys of every SQL string literal in `text`.
pub fn sql_tables_in_text(text: &str) -> BTreeSet<String> {
    let lower_hit = ["select", "insert", "update", "delete"]
        .iter()
        .any(|w| text.contains(w) || text.contains(&w.to_ascii_uppercase()));
    if !lower_hit {
        return BTreeSet::new();
    }
    string_literals(text)
        .iter()
        .flat_map(|s| sql_tables_of_statement(s))
        .collect()
}

/// The endpoint of an `http:` key.
fn endpoint_of(key: &str) -> Option<Endpoint> {
    let (method, path) = key.strip_prefix("http:")?.split_once(':')?;
    Some(Endpoint {
        method: method.to_string(),
        path: path.to_string(),
    })
}

fn edge(to: &SymbolId) -> DependencyEdge {
    DependencyEdge {
        to: to.clone(),
        kind: EdgeKind::CrossLangContract,
    }
}

/// What one symbol contributes: the HTTP requests it makes (TypeScript client calls included),
/// the other keys it consumes, and the repo rules that matched it.
#[derive(Debug, Default)]
struct Usage {
    calls: Vec<Endpoint>,
    keys: BTreeSet<String>,
    origins: BTreeSet<SymbolId>,
}

fn usage(sv: &SymbolVersion, rules: &[Rule]) -> Usage {
    let (body, origins) = body_facts(sv, rules);
    let mut calls: BTreeSet<Endpoint> = http::consumer_endpoints(sv).into_iter().collect();
    let mut keys = BTreeSet::new();
    let consumed = surface_facts(&sv.contract.surface)
        .into_iter()
        .chain(body)
        .filter(|f| f.role == Role::Consumes);
    for f in consumed {
        match endpoint_of(&f.key) {
            Some(ep) => {
                calls.insert(ep);
            }
            None => {
                keys.insert(f.key);
            }
        }
    }
    Usage {
        calls: calls.into_iter().collect(),
        keys,
        origins,
    }
}

/// Edges of one consumer: its calls resolved against `routes` (never against its own routes),
/// its keys against `providers`, and its matched repo rules.
fn usage_edges(
    sid: &SymbolId,
    u: &Usage,
    routes: &[(SymbolId, Endpoint)],
    providers: &BTreeMap<String, BTreeSet<SymbolId>>,
) -> BTreeSet<DependencyEdge> {
    let mut edges: BTreeSet<DependencyEdge> = u.origins.iter().map(edge).collect();
    if !u.calls.is_empty() {
        let others: Vec<(SymbolId, Endpoint)> =
            routes.iter().filter(|(p, _)| p != sid).cloned().collect();
        for c in &u.calls {
            edges.extend(http::resolve(&others, c).iter().map(edge));
        }
    }
    for k in &u.keys {
        if let Some(ps) = providers.get(k) {
            edges.extend(ps.iter().map(edge));
        }
    }
    edges.retain(|e| &e.to != sid);
    edges
}

/// Add the boundary edges of every live symbol of `snapshot` to `updates` (one index for the
/// whole snapshot; replaces [`http::link_all`], whose behaviour it keeps when no fact exists).
pub fn link_all(snapshot: &Snapshot, updates: &mut BTreeMap<SymbolId, BTreeSet<DependencyEdge>>) {
    let rules = active_rules(snapshot);
    let mut routes = http::provider_index(snapshot);
    let mut providers: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
    for (sid, sv) in snapshot.live_symbols() {
        let provided = surface_facts(&sv.contract.surface)
            .into_iter()
            .filter(|f| !f.key.starts_with("http:"))
            .chain(body_facts(sv, &rules).0)
            .filter(|f| f.role == Role::Provides);
        for f in provided {
            match endpoint_of(&f.key) {
                Some(ep) => routes.push((sid.clone(), ep)),
                None => {
                    providers.entry(f.key).or_default().insert(sid.clone());
                }
            }
        }
    }
    let has_repo_rules = rules.iter().any(|r| r.origin.is_some());
    if routes.is_empty() && providers.is_empty() && !has_repo_rules {
        return;
    }
    for (sid, sv) in snapshot.live_symbols() {
        let edges = usage_edges(sid, &usage(sv, &rules), &routes, &providers);
        if !edges.is_empty() {
            updates.entry(sid.clone()).or_default().extend(edges);
        }
    }
}

/// The body substring a provider of `key` must contain (case-insensitive for SQL keys).
fn needle(key: &str) -> Option<(String, bool)> {
    let (kind, rest) = key.split_once(':')?;
    Some(match kind {
        "sql" => {
            let rest = rest
                .strip_prefix("table:")
                .or_else(|| rest.strip_prefix("col:"))?;
            (rest.rsplit('.').next().unwrap_or(rest).to_string(), true)
        }
        "script" => (rest.split_once(':')?.1.to_string(), false),
        _ => (rest.to_string(), false),
    })
}

fn contains_ci(hay: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    !n.is_empty()
        && hay
            .as_bytes()
            .windows(n.len())
            .any(|w| w.eq_ignore_ascii_case(n))
}

/// The `CrossLangContract` edges `symbol` should carry in `snapshot`: one to every live provider
/// of each key it consumes, its HTTP calls resolved against every live route (adapter route
/// tables, `provides http:` lines, rule-derived routes), and one to each repo rule matching it.
/// Returns at once for a symbol that uses nothing, so it is cheap against a full snapshot.
pub fn consumer_edges(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    if !symbol.alive {
        return BTreeSet::new();
    }
    let rules = active_rules(snapshot);
    let u = usage(symbol, &rules);
    if u.calls.is_empty() && u.keys.is_empty() {
        return u.origins.iter().map(edge).collect();
    }
    let lasts: BTreeSet<&str> = u
        .calls
        .iter()
        .filter_map(|c| c.path.rsplit('/').find(|s| !s.is_empty() && *s != "*"))
        .collect();
    let mut routes = if u.calls.is_empty() {
        Vec::new()
    } else {
        http::provider_index(snapshot)
    };
    let mut providers: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
    let needles: Vec<(String, bool)> = u.keys.iter().filter_map(|k| needle(k)).collect();
    for (sid, sv) in snapshot.live_symbols() {
        if sid == &symbol.symbol_id {
            continue;
        }
        let route_hit = lasts.iter().any(|l| sv.body.contains(l));
        let key_hit = needles.iter().any(|(n, ci)| {
            if *ci {
                contains_ci(&sv.body, n)
            } else {
                sv.body.contains(n.as_str())
            }
        }) || (!u.keys.is_empty() && sv.contract.surface.contains("provides "));
        if !route_hit && !key_hit {
            continue;
        }
        let provided = surface_facts(&sv.contract.surface)
            .into_iter()
            .filter(|f| !f.key.starts_with("http:"))
            .chain(body_facts(sv, &rules).0)
            .filter(|f| f.role == Role::Provides);
        for f in provided {
            match endpoint_of(&f.key) {
                Some(ep) if route_hit => routes.push((sid.clone(), ep)),
                None if u.keys.contains(&f.key) => {
                    providers.entry(f.key).or_default().insert(sid.clone());
                }
                _ => {}
            }
        }
    }
    usage_edges(&symbol.symbol_id, &u, &routes, &providers)
}

/// Body substrings locating the providers of every key `sv` consumes under its contract surface
/// and the built-in rules (repo rules need the snapshot; their matches reach the rules file
/// through the rule edge instead).
pub fn seed_patterns(sv: &SymbolVersion) -> Vec<String> {
    let mut out = BTreeSet::new();
    for f in facts(sv, &builtin_rules()) {
        if f.role != Role::Consumes {
            continue;
        }
        let Some((kind, rest)) = f.key.split_once(':') else {
            continue;
        };
        match kind {
            "http" => {
                if let Some(ep) = endpoint_of(&f.key) {
                    out.extend(http::path_seeds(&ep.path));
                }
            }
            "env" => {
                out.insert(format!("{rest}="));
                out.insert(format!("{rest}:"));
            }
            "sql" => {
                let t = rest.rsplit(['.', ':']).next().unwrap_or(rest);
                for name in [t.to_string(), t.to_ascii_uppercase()] {
                    for kw in ["TABLE", "table", "EXISTS", "exists", "VIEW", "view"] {
                        out.insert(format!("{kw} {name}"));
                    }
                }
            }
            "script" => {
                if let Some((_, name)) = rest.split_once(':') {
                    out.insert(name.to_string());
                }
            }
            _ => {
                out.insert(format!("\"{rest}\""));
                out.insert(format!("'{rest}'"));
            }
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests_keys {
    use super::{Fact, MAX_TOKEN, Role, fact_line, normalize_key, surface_facts};
    use std::collections::BTreeSet;

    #[test]
    fn keys_normalize_per_kind() {
        let cases = [
            ("http:get:/api/orders/{id}", Some("http:GET:/api/orders/*")),
            ("http:POST:/orders/<int:id>/", Some("http:POST:/orders/*")),
            ("http:ANY:/x/:id", Some("http:*:/x/*")),
            ("http:GET:orders", None),
            ("sql:table:Public.Orders", Some("sql:table:orders")),
            ("sql:table:\"Orders\"", Some("sql:table:orders")),
            ("sql:col:Orders.Total", Some("sql:col:orders.total")),
            ("sql:table:1bad", None),
            ("sql:view:x", None),
            ("env:STRIPE_KEY", Some("env:STRIPE_KEY")),
            ("env:bad-name", None),
            ("event:order.created", Some("event:order.created")),
            ("script:NPM:build", Some("script:npm:build")),
            ("contract:Quote", Some("contract:Quote")),
            ("contract:bad name", None),
            ("nope:x", None),
            ("env:", None),
            ("", None),
        ];
        for (raw, want) in cases {
            assert_eq!(normalize_key(raw).as_deref(), want, "{raw}");
        }
        let long = format!("event:{}", "x".repeat(MAX_TOKEN));
        assert_eq!(normalize_key(&long), None);
    }

    #[test]
    fn surface_lines_become_facts() {
        let f = surface_facts(
            "table orders(id int)\nprovides sql:table:Orders\nconsumes env:STRIPE_KEY\nprovides bogus\nconsumes  env:A B",
        );
        let want: BTreeSet<Fact> = [
            Fact {
                role: Role::Provides,
                key: "sql:table:orders".into(),
            },
            Fact {
                role: Role::Consumes,
                key: "env:STRIPE_KEY".into(),
            },
        ]
        .into_iter()
        .collect();
        assert_eq!(f, want);
        assert_eq!(fact_line(Role::Provides, "env:X"), "provides env:X");
    }
}

#[cfg(test)]
mod fixtures {
    use sace_model::{Container, Contract, Snapshot, SymbolId, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    pub(super) fn sym(id: &str, language: &str, body: &str, surface: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: format!("ctr_{id}"),
            parent_id: None,
            visibility: "public".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, surface),
            refs: BTreeSet::new(),
            order_rank: 1024,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    pub(super) fn snap(syms: Vec<SymbolVersion>, paths: &[(&str, &str)]) -> Snapshot {
        let mut containers = BTreeMap::new();
        for sv in &syms {
            let path = paths
                .iter()
                .find(|(id, _)| *id == sv.symbol_id)
                .map_or_else(
                    || format!("{}.src", sv.symbol_id),
                    |(_, p)| (*p).to_string(),
                );
            let c: &mut Container =
                containers
                    .entry(sv.container_id.clone())
                    .or_insert_with(|| {
                        let mut c = Container::new(
                            sv.container_id.clone(),
                            sv.language.clone(),
                            "module",
                            path,
                            false,
                        );
                        c.members.clear();
                        c
                    });
            c.members.push(sv.symbol_id.clone());
        }
        let symbols = syms.into_iter().map(|s| (s.symbol_id.clone(), s)).collect();
        Snapshot::from_maps(symbols, containers)
    }

    pub(super) fn ids(list: &[&str]) -> BTreeSet<SymbolId> {
        list.iter().map(|s| (*s).to_string()).collect()
    }
}

#[cfg(test)]
mod tests_rules {
    use super::{MAX_RULES, MAX_RULES_BYTES, builtin_rules, parse_rules};

    #[test]
    fn builtin_rules_parse() {
        let rules = builtin_rules();
        assert_eq!(rules.len(), 4);
        assert!(
            rules
                .iter()
                .all(|r| r.origin.is_none() && !r.prefixes.is_empty())
        );
    }

    #[test]
    fn malformed_rules_fail_closed_with_diagnostics() {
        let bad = [
            ("[server]\nport = 1\n", "only `[[rule]]`"),
            ("name = \"x\"\n", "must follow"),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"event\"\n",
                "missing `prefix`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"eats\"\nkind = \"event\"\nprefix = \"a(\"\n",
                "unknown role",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"queue\"\nprefix = \"a(\"\n",
                "unknown kind",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"a(\"\nregex = \".*\"\n",
                "unknown key `regex`",
            ),
            ("[[rule]]\nname = \"x\"\nname = \"y\"\n", "duplicate key"),
            ("[[rule]]\nname = \"x\nrole = 1\n", "unterminated string"),
            (
                "[[rule]]\nname = \"x\"\nprefixes = [\"a\", 1]\n",
                "only hold strings",
            ),
            (
                "[[rule]]\nname = \"x\"\nprefixes = [\"a\"\n",
                "expected `,` or `]`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"http\"\nprefix = \"x.{method}(\"\n",
                "needs a non-empty `methods`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"script\"\nprefix = \"run(\"\n",
                "need a `runner`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"a(\"\nmount = \"b(\"\n",
                "only allowed on `http`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"a(\" junk\n",
                "unexpected text",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"a(\"\n[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"b(\"\n",
                "duplicate rule name",
            ),
            ("[[rule]]\nname = \"\"\"x\"\"\"\n", "multi-line strings"),
            ("[[rule]]\nname = \"a\\qb\"\n", "unsupported escape"),
        ];
        for (text, want) in bad {
            let errs = parse_rules(text).expect_err(text);
            assert!(
                errs.iter().any(|e| e.message.contains(want)),
                "{text:?}: {errs:?}"
            );
        }
        let huge = "#".repeat(MAX_RULES_BYTES + 1);
        assert!(parse_rules(&huge).is_err());
        let many = "[[rule]]\n".repeat(MAX_RULES + 1);
        assert!(parse_rules(&many).is_err());
    }
}

#[cfg(test)]
mod tests_repo {
    use super::fixtures::{ids, snap, sym};
    use super::{RULES_PATH, repo_rules, validate_rules};

    #[test]
    fn malformed_file_is_reported_on_the_symbol_holding_the_error() {
        // A malformed file applies NO repo rules and is reported on the symbol holding the error.
        let mut head = sym(
            "cfg_a",
            "config",
            "[[rule]]\nname = \"a\"\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"pub(\"\n",
            "t",
        );
        head.container_id = "ctr_rules".into();
        let mut tail = sym(
            "cfg_b",
            "config",
            "[[rule]]\nname = \"b\"\nrole = \"provides\"\nkind = \"event\"\nprefix = \"sub(\"\ncolor = \"red\"\n",
            "t",
        );
        tail.container_id = "ctr_rules".into();
        tail.order_rank = 2048;
        let s = snap(
            vec![
                head,
                tail,
                sym("p", "typescript", "pub('t')", "p"),
                sym("q", "typescript", "sub('t')", "q"),
            ],
            &[("cfg_a", RULES_PATH)],
        );
        assert!(repo_rules(&s).is_empty());
        let d = validate_rules(&s, &ids(&["cfg_a"]));
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].symbol_id, "cfg_b");
        assert_eq!(d[0].line, 1);
        assert!(d[0].message.contains("unknown key `color`"), "{d:?}");
        assert!(
            validate_rules(&s, &ids(&["p"])).is_empty(),
            "only when the file is checked"
        );
    }
}

#[cfg(test)]
mod tests_match {
    use super::fixtures::sym;
    use super::{builtin_rules, facts, parse_rules, sql_tables_in_text, sql_tables_of_statement};
    use std::collections::BTreeSet;

    #[test]
    fn nest_and_express_routes_with_mounts() {
        let rules = builtin_rules();
        assert_eq!(rules.len(), 4);
        let nest = sym(
            "nest",
            "typescript",
            "@Controller('orders')\nexport class OrdersController {\n  @Get()\n  list() {}\n  @Get(':id')\n  one() {}\n  @Post()\n  create() {}\n}",
            "class",
        );
        let keys: BTreeSet<String> = facts(&nest, &rules).into_iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            [
                "http:GET:/orders",
                "http:GET:/orders/*",
                "http:POST:/orders"
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        let express = sym(
            "ex",
            "javascript",
            "router.get(\"/users/:id\", show);\napp.all('/health', ok);\napp.get('port');",
            "init",
        );
        let keys: BTreeSet<String> = facts(&express, &rules).into_iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            ["http:*:/health", "http:GET:/users/*"]
                .into_iter()
                .map(String::from)
                .collect()
        );
        // Rules are language-filtered: the same text in Python derives nothing.
        let py = sym("py", "python", "app.get('/users')\nprocess.env.X", "x");
        assert!(facts(&py, &rules).is_empty());
    }

    #[test]
    fn hostile_inputs_stay_linear_and_bounded() {
        let rules = builtin_rules();
        // A huge run of prefixes with unterminated literals: no panic, no facts, linear time.
        let body = "process.env[\"".repeat(20_000) + &"app.get(`".repeat(20_000);
        let sv = sym("h", "typescript", &body, "h");
        assert!(facts(&sv, &rules).is_empty());
        // Deep / unbalanced quoting and multi-byte text never panics on char boundaries.
        let odd = "é'\"`\\".repeat(5_000) + "SELECT * FROM ünï; app.get('/ü/é')";
        let sv = sym("o", "typescript", &odd, "o");
        let _ = facts(&sv, &rules);
        assert!(parse_rules(&"[[rule]]\nprefixes = [".repeat(5_000)).is_err());
        assert!(parse_rules("\u{0}\u{1}[[").is_err());
    }

    #[test]
    fn sql_literals_yield_table_keys() {
        let cases: [(&str, &[&str]); 8] = [
            ("SELECT * FROM orders WHERE id = $1", &["sql:table:orders"]),
            (
                "select a.x from Orders a, line_items b where a.id = b.oid",
                &["sql:table:line_items", "sql:table:orders"],
            ),
            (
                "INSERT INTO audit_log (a, b) VALUES (1, 2)",
                &["sql:table:audit_log"],
            ),
            ("UPDATE \"Users\" SET name = $1", &["sql:table:users"]),
            ("DELETE FROM sessions", &["sql:table:sessions"]),
            (
                "SELECT * FROM unnest($1) JOIN tags ON true",
                &["sql:table:tags"],
            ),
            ("SELECT * FROM (SELECT 1) t", &[]),
            ("Updated from the server", &[]),
        ];
        for (sql, want) in cases {
            let got = sql_tables_of_statement(sql);
            let want: BTreeSet<String> = want.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(got, want, "{sql}");
        }
        let ts = "// SELECT * FROM commented\nconst q = `\n  SELECT id\n  FROM orders\n`;\nconst m = 'from where';\n/* DELETE FROM gone */\nconst u = \"UPDATE carts SET x = 1\";";
        assert_eq!(
            sql_tables_in_text(ts),
            ["sql:table:carts", "sql:table:orders"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }
}

#[cfg(test)]
mod tests_link {
    use super::fixtures::{ids, snap, sym};
    use super::{RULES_PATH, consumer_edges, link_all, repo_rules, seed_patterns, validate_rules};
    use sace_model::{Snapshot, SymbolId};
    use std::collections::{BTreeMap, BTreeSet};

    fn linked(s: &Snapshot) -> BTreeMap<SymbolId, BTreeSet<SymbolId>> {
        let mut updates = BTreeMap::new();
        link_all(s, &mut updates);
        updates
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().map(|e| e.to).collect()))
            .collect()
    }

    #[test]
    fn sql_env_event_and_http_keys_link_consumers_to_providers() {
        let s = snap(
            vec![
                sym(
                    "sql_orders",
                    "sql",
                    "CREATE TABLE orders (id int);",
                    "table orders(id int)\nprovides sql:table:orders\nprovides sql:col:orders.id",
                ),
                sym(
                    "sql_orders_alter",
                    "sql",
                    "ALTER TABLE orders ADD total int;",
                    "alter orders\nprovides sql:table:orders",
                ),
                sym(
                    "rs_list",
                    "rust",
                    "fn list() {}",
                    "fn list()\nconsumes sql:table:orders",
                ),
                sym(
                    "py_report",
                    "python",
                    "def report(): ...",
                    "def report()\nconsumes sql:table:ORDERS",
                ),
                sym(
                    "ts_query",
                    "typescript",
                    "export async function q() { return db.query(`SELECT o.id FROM public.orders o JOIN customers c ON c.id = o.cid`); }",
                    "q",
                ),
                sym(
                    "env_example",
                    "config",
                    "STRIPE_KEY=sk_test\n",
                    "dotenv STRIPE_KEY: string\nprovides env:STRIPE_KEY",
                ),
                sym(
                    "ts_env",
                    "typescript",
                    "const k = process.env.STRIPE_KEY ?? '';",
                    "k",
                ),
                sym(
                    "ts_env_idx",
                    "typescript",
                    "const k = import.meta.env['STRIPE_KEY'];",
                    "k2",
                ),
                sym("py_env", "python", "x", "x\nconsumes env:STRIPE_KEY"),
                sym(
                    "ts_other_env",
                    "typescript",
                    "const k = process.env.UNKNOWN;",
                    "k3",
                ),
                sym(
                    "rs_route",
                    "rust",
                    "fn app() {}",
                    "fn app()\nprovides http:GET:/api/orders/:id",
                ),
                sym(
                    "ts_client",
                    "typescript",
                    "export const get = (id: string) => fetch(`/api/orders/${id}`);",
                    "get",
                ),
                sym(
                    "ts_express",
                    "typescript",
                    "app.post('/api/orders', create);",
                    "init",
                ),
                sym(
                    "ts_client_post",
                    "typescript",
                    "export const add = () => axios.post('/api/orders', {});",
                    "add",
                ),
                sym("py_pub", "python", "x", "x\nconsumes event:order.created"),
                sym(
                    "ts_sub",
                    "typescript",
                    "x",
                    "x\nprovides event:order.created",
                ),
            ],
            &[],
        );
        let l = linked(&s);
        let both_tables = ids(&["sql_orders", "sql_orders_alter"]);
        assert_eq!(l["rs_list"], both_tables);
        assert_eq!(l["py_report"], both_tables);
        assert_eq!(l["ts_query"], both_tables, "customers has no provider");
        assert_eq!(l["ts_env"], ids(&["env_example"]));
        assert_eq!(l["ts_env_idx"], ids(&["env_example"]));
        assert_eq!(l["py_env"], ids(&["env_example"]));
        assert!(!l.contains_key("ts_other_env"));
        assert_eq!(l["ts_client"], ids(&["rs_route"]));
        assert_eq!(l["ts_client_post"], ids(&["ts_express"]));
        assert_eq!(l["py_pub"], ids(&["ts_sub"]));
        assert!(!l.contains_key("sql_orders"), "providers carry no edges");

        // Incremental extraction agrees with the whole-snapshot pass for every consumer.
        for (sid, want) in &l {
            let got: BTreeSet<SymbolId> = consumer_edges(&s, &s.symbols[sid])
                .into_iter()
                .map(|e| e.to)
                .collect();
            assert_eq!(&got, want, "{sid}");
        }
        assert!(consumer_edges(&s, &s.symbols["sql_orders"]).is_empty());
    }

    #[test]
    fn repo_rules_link_a_custom_event_bus_across_languages() {
        let rules_toml = "# custom bus\n[[rule]]\nname = \"bus-pub\"\nlanguages = [\"typescript\"]\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"eventBus.publish(\"\n\n[[rule]]\nname = \"bus-sub\"\nlanguages = [\n  \"python\", # handlers\n]\nrole = \"provides\"\nkind = \"event\"\nprefixes = ['@bus.subscribe(']\nquote = true\n";
        let mut cfg = sym("cfg_rules", "config", rules_toml, "toml rule: array");
        cfg.container_id = "ctr_rules".into();
        let s = snap(
            vec![
                cfg,
                sym(
                    "ts_pub",
                    "typescript",
                    "export function checkout() { eventBus.publish(\"order.created\", o); }",
                    "checkout",
                ),
                sym(
                    "py_sub",
                    "python",
                    "@bus.subscribe(\"order.created\")\ndef on_created(e): ...",
                    "on_created",
                ),
                sym(
                    "py_other",
                    "python",
                    "@bus.subscribe('order.paid')\ndef on_paid(e): ...",
                    "on_paid",
                ),
            ],
            &[("cfg_rules", RULES_PATH)],
        );
        let rules = repo_rules(&s);
        assert_eq!(rules.len(), 2);
        assert!(
            rules
                .iter()
                .all(|r| r.origin.as_deref() == Some("cfg_rules"))
        );
        let l = linked(&s);
        // The publisher reaches the subscriber; every matched symbol also points at its rule.
        assert_eq!(l["ts_pub"], ids(&["py_sub", "cfg_rules"]));
        assert_eq!(l["py_sub"], ids(&["cfg_rules"]));
        assert_eq!(l["py_other"], ids(&["cfg_rules"]));
        assert_eq!(l.len(), 3);
        for sid in ["ts_pub", "py_sub", "py_other"] {
            let inc: BTreeSet<SymbolId> = consumer_edges(&s, &s.symbols[sid])
                .into_iter()
                .map(|e| e.to)
                .collect();
            assert_eq!(inc, l[sid], "{sid}");
        }
        assert!(validate_rules(&s, &ids(&["cfg_rules"])).is_empty());
    }

    #[test]
    fn malformed_rules_link_nothing() {
        let mut cfg = sym(
            "cfg",
            "config",
            "[[rule]]\nname = \"a\"\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"pub(\"\ncolor = 1\n",
            "t",
        );
        cfg.container_id = "ctr_rules".into();
        let s = snap(
            vec![cfg, sym("p", "typescript", "pub('t')", "p")],
            &[("cfg", RULES_PATH)],
        );
        assert!(repo_rules(&s).is_empty());
        assert!(linked(&s).is_empty());
    }

    #[test]
    fn seeds_cover_providers() {
        let ts = sym(
            "s",
            "typescript",
            "const k = process.env.STRIPE_KEY; db.query('SELECT 1 FROM orders');",
            "s",
        );
        let seeds = seed_patterns(&ts);
        for want in [
            "STRIPE_KEY=",
            "STRIPE_KEY:",
            "TABLE orders",
            "EXISTS ORDERS",
        ] {
            assert!(seeds.iter().any(|s| s == want), "{want}: {seeds:?}");
        }
        let md = sym("d", "markdown", "process.env.X", "d");
        assert!(seed_patterns(&md).is_empty());
        let py = sym("p", "python", "x", "x\nconsumes http:GET:/api/orders/<id>");
        assert!(seed_patterns(&py).iter().any(|s| s == "/orders/<"));
        assert!(seed_patterns(&sym("n", "typescript", "return 1;", "n")).is_empty());
    }
}
