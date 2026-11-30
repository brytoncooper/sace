//! HCL declaration model: kinds, names, docs and contracts (owner: HCL agent 34).
//!
//! Seam contract used by `lib.rs`, `project`, `refs` and `check`:
//! - [`describe`] turns one chunk body into a [`Decl`] (kind, namespace, display name, labels,
//!   doc, declaration line). Display names are the Terraform address a reference uses:
//!   `aws_instance.web`, `data.aws_ami.ubuntu`, `module.vpc`, `var.region`, `output.id`,
//!   `provider.aws` / `provider.aws.west` (aliased), `locals`, `terraform`, `moved`, `import`; a
//!   top-level `.tfvars` attribute `region = ...` is `region`.
//! - [`contract_of`] is the symbol's canonical public face: a `<kind> <display>` header plus
//!   `key: value` lines that ignore layout and comments (variable `type` / `default` /
//!   `nullable` / `sensitive`, output `sensitive`, resource / data `address` / `expansion`,
//!   module `address` / `source` / `version` / `expansion` / `inputs`, locals `defines`, ...).
//!   Blocks without a known Terraform meaning keep the conservative normalized `body` line.
//! - [`classify_compat`] reads those lines back (`Identical` / `Compatible` / `Breaking`).
//! - [`members`] lists a container's live members in projection order.

use crate::LANGUAGE;
use crate::parse::code_mask;
use sace_engine::CompatClass;
use sace_model::{Contract, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Kind of the trailing comment-only chunk of a file.
pub const TRIVIA_KIND: &str = "trivia";

/// Kind of a top-level `name = value` attribute (`.tfvars` files).
pub const ATTRIBUTE_KIND: &str = "attribute";

/// One described top-level HCL chunk.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decl {
    /// Block type (`resource`, `data`, `module`, `variable`, ...), [`ATTRIBUTE_KIND`] or
    /// [`TRIVIA_KIND`].
    pub kind: String,
    /// Scope namespace (the kind), so `var.x` and `output.x` never collide.
    pub namespace: String,
    /// Terraform address (see the module docs).
    pub display: String,
    /// Block labels, unquoted, in source order.
    pub labels: Vec<String>,
    /// Leading `#` / `//` / `/* */` comment text, markers stripped, one line per line.
    pub doc: String,
    /// 1-based line of the declaration's first code token inside the chunk body (1 for trivia).
    pub line: u32,
}

/// `true` for paths the HCL adapter owns: `*.tf` and `*.tfvars`.
pub fn is_hcl_path(path: &str) -> bool {
    let p = std::path::Path::new(path);
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tf") || e.eq_ignore_ascii_case("tfvars"))
}

/// `true` for `*.tfvars` paths (variable value files, attribute-only).
pub fn is_tfvars_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tfvars"))
}

/// The Terraform module a file belongs to: its directory (`""` for the repo root).
pub fn module_dir(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// Lower-case ASCII identifier slug (`x` when empty).
pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let t = out.trim_matches('_');
    if t.is_empty() { "x".into() } else { t.into() }
}

/// Live members of container `cid` in projection order `(order_rank, symbol_id)`.
pub fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
    let Some(ctr) = snap.containers.get(cid) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out: Vec<&SymbolVersion> = ctr
        .members
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .filter_map(|id| snap.symbols.get(id))
        .filter(|sv| sv.alive && sv.container_id == cid)
        .collect();
    out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    out
}

/// Comment-free text of `body` (comments replaced by nothing).
pub fn strip_comments(body: &str) -> String {
    let mask = code_mask(body);
    body.char_indices()
        .filter(|(i, _)| mask.get(*i).copied().unwrap_or(true))
        .map(|(_, c)| c)
        .collect()
}

fn doc_of(body: &str) -> String {
    let mut lines = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() {
            lines.clear();
            continue;
        }
        let stripped = t
            .strip_prefix("//")
            .or_else(|| t.strip_prefix('#'))
            .or_else(|| t.strip_prefix("/*").map(|r| r.trim_end_matches("*/")))
            .or_else(|| t.strip_prefix('*').map(|r| r.trim_end_matches("*/")));
        match stripped {
            Some(s) => lines.push(s.trim().to_string()),
            None => break,
        }
    }
    lines.join("\n")
}

/// Header tokens of a code line: identifiers and quoted labels up to `{` or `=`.
fn header_tokens(code: &str) -> (Vec<String>, Option<char>) {
    let mut toks = Vec::new();
    let mut chars = code.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '{' | '=' => return (toks, Some(c)),
            '"' => {
                let mut s = String::new();
                for (_, d) in chars.by_ref() {
                    if d == '"' {
                        break;
                    }
                    s.push(d);
                }
                toks.push(s);
            }
            _ if c.is_alphanumeric() || c == '_' || c == '-' => {
                let mut end = i + c.len_utf8();
                while let Some(&(j, d)) = chars.peek() {
                    if d.is_alphanumeric() || d == '_' || d == '-' {
                        end = j + d.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                toks.push(code[i..end].to_string());
            }
            _ => {}
        }
    }
    (toks, None)
}

/// Describe one chunk body (see the module docs).
pub fn describe(body: &str) -> Decl {
    let doc = doc_of(body);
    let line = decl_line(body);
    let code = strip_comments(body);
    let (toks, opener) = header_tokens(&code);
    let Some((head, labels)) = toks.split_first() else {
        return Decl {
            kind: TRIVIA_KIND.into(),
            namespace: TRIVIA_KIND.into(),
            display: TRIVIA_KIND.into(),
            labels: Vec::new(),
            doc,
            line,
        };
    };
    if opener == Some('=') {
        return Decl {
            kind: ATTRIBUTE_KIND.into(),
            namespace: ATTRIBUTE_KIND.into(),
            display: head.clone(),
            labels: Vec::new(),
            doc,
            line,
        };
    }
    let joined = labels.join(".");
    let display = match head.as_str() {
        "resource" => joined,
        "variable" => format!("var.{joined}"),
        "provider" => match TopDecl::of(body).and_then(|t| t.attr("alias").map(unquote)) {
            Some(alias) if !alias.is_empty() => format!("provider.{joined}.{alias}"),
            _ => format!("provider.{joined}"),
        },
        _ if labels.is_empty() => head.clone(),
        _ => format!("{head}.{joined}"),
    };
    Decl {
        kind: head.clone(),
        namespace: head.clone(),
        display,
        labels: labels.to_vec(),
        doc,
        line,
    }
}

/// Canonical public face of a described chunk (see the module docs).
pub fn contract_of(decl: &Decl, body: &str) -> Contract {
    let mut lines = vec![format!("{} {}", decl.kind, decl.display)];
    match TopDecl::of(body) {
        Some(top) => top.surface(decl, &mut lines),
        None if decl.kind == TRIVIA_KIND => {}
        None => lines.push(format!("body: {}", normalized_code(body))),
    }
    Contract::new(LANGUAGE, lines.join("\n"))
}

/// Maximum nesting of brackets and template interpolations the contract scanner follows
/// (deeper input falls back to the conservative contract instead of recursing further).
pub const MAX_NESTING: usize = 64;

/// 1-based line of byte `offset` in `text`.
pub fn line_at(text: &str, offset: usize) -> u32 {
    let end = offset.min(text.len());
    let lines = text.as_bytes()[..end].split(|b| *b == b'\n').count();
    u32::try_from(lines).unwrap_or(u32::MAX)
}

/// 1-based line of the first code (non-comment, non-blank) byte of `body`; 1 when none.
fn decl_line(body: &str) -> u32 {
    let mask = code_mask(body);
    body.char_indices()
        .find(|(i, c)| !c.is_whitespace() && mask.get(*i).copied().unwrap_or(true))
        .map_or(1, |(i, _)| line_at(body, i))
}

/// Comment-free `body` with every whitespace run collapsed to one space.
fn normalized_code(body: &str) -> String {
    strip_comments(body)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Classify a contract change: `Identical` for equal contracts; `Breaking` when the header
/// (kind / address), a variable's type, requiredness (default removed), nullability
/// (`true` -> `false`) or sensitivity (`false` -> `true`), an output's sensitivity, a module's
/// source / version / expansion, a resource's or data source's address / expansion, a provider
/// alias, a `moved` / `import` target changes, or a local / required provider is removed, or
/// any line of an unknown block changes; `Compatible` for additive or value-only changes;
/// `Unknown` across languages.
pub fn classify_compat(old: &Contract, new: &Contract) -> CompatClass {
    if old.contract_hash == new.contract_hash {
        return CompatClass::Identical;
    }
    if old.language != new.language {
        return CompatClass::Unknown;
    }
    let (old_header, old_kv) = surface_lines(&old.surface);
    let (new_header, new_kv) = surface_lines(&new.surface);
    if old_header != new_header {
        return CompatClass::Breaking;
    }
    let kind = old_header.split_whitespace().next().unwrap_or("");
    let keys: BTreeSet<&str> = old_kv.keys().chain(new_kv.keys()).copied().collect();
    let mut worst = CompatClass::Compatible;
    for key in keys {
        let (o, n) = (old_kv.get(key).copied(), new_kv.get(key).copied());
        if o == n {
            continue;
        }
        let class = match (kind, key) {
            ("variable", "default") if n.is_none() => CompatClass::Breaking,
            ("variable", "nullable") => tightened(o, n, true, false),
            ("variable" | "output", "sensitive") => tightened(o, n, false, true),
            ("module", "inputs")
            | ("variable", "default")
            | ("terraform", "required_version" | "backend" | "cloud") => CompatClass::Compatible,
            ("locals", "defines") | ("terraform", "required_providers") => list_compat(o, n),
            _ => CompatClass::Breaking,
        };
        if class == CompatClass::Breaking {
            worst = CompatClass::Breaking;
        }
    }
    worst
}

/// Header line and `key -> value` lines of a contract surface.
fn surface_lines(surface: &str) -> (&str, BTreeMap<&str, &str>) {
    let mut lines = surface.lines();
    let header = lines.next().unwrap_or("");
    let map = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    (header, map)
}

fn list(v: Option<&str>) -> BTreeSet<&str> {
    v.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// `Compatible` when `new` only adds entries to the list `old`, else `Breaking`.
fn list_compat(old: Option<&str>, new: Option<&str>) -> CompatClass {
    if list(old).is_subset(&list(new)) {
        CompatClass::Compatible
    } else {
        CompatClass::Breaking
    }
}

/// `Breaking` when a boolean flag (absent = `default`) moves to the stricter value
/// `tighten_to`, else `Compatible`.
fn tightened(old: Option<&str>, new: Option<&str>, default: bool, tighten_to: bool) -> CompatClass {
    let parse = |v: Option<&str>| v.map_or(default, |s| s == "true");
    if parse(old) != tighten_to && parse(new) == tighten_to {
        CompatClass::Breaking
    } else {
        CompatClass::Compatible
    }
}

// ─── Contract scanner ──────────────────────────────────────────────────────────────────────

/// Module meta-arguments that are not inputs of the called module.
const MODULE_META: [&str; 6] = [
    "source",
    "version",
    "count",
    "for_each",
    "providers",
    "depends_on",
];

/// The single top-level declaration of a chunk body and the declarations directly inside it.
#[derive(Debug, Clone)]
struct TopDecl<'b> {
    /// The block's inner text (between its braces), or the attribute's expression.
    value: &'b str,
    /// Attributes and nested blocks of `value` (empty for an attribute).
    inner: Vec<Entry>,
}

impl<'b> TopDecl<'b> {
    /// `None` when `body` does not hold exactly one well-formed top-level declaration.
    fn of(body: &'b str) -> Option<Self> {
        let entries = split_entries(body).ok()?;
        let [top] = entries.as_slice() else {
            return None;
        };
        let value = top.value(body);
        let inner = if top.block {
            split_entries(value).ok()?
        } else {
            Vec::new()
        };
        Some(Self { value, inner })
    }

    /// Raw expression of the attribute `name` directly inside the block.
    fn attr(&self, name: &str) -> Option<&'b str> {
        let value = self.value;
        self.inner
            .iter()
            .find(|e| !e.block && e.name == name)
            .map(|e| e.value(value))
    }

    /// Normalized expression of the attribute `name`.
    fn norm(&self, name: &str) -> Option<String> {
        self.attr(name).map(normalize_expr)
    }

    fn nested(&self, name: &str) -> Option<&Entry> {
        self.inner.iter().find(|e| e.block && e.name == name)
    }

    /// `count` / `for_each` meta-argument of a resource, data source or module.
    fn expansion(&self) -> &'static str {
        if self.attr("for_each").is_some() {
            "for_each"
        } else if self.attr("count").is_some() {
            "count"
        } else {
            "single"
        }
    }

    fn flag(&self, name: &str, default: bool) -> String {
        self.norm(name).unwrap_or_else(|| default.to_string())
    }

    /// Append the canonical `key: value` lines of `decl` (see the module docs).
    fn surface(&self, decl: &Decl, lines: &mut Vec<String>) {
        let mut kv = |k: &str, v: &str| {
            if v.is_empty() {
                lines.push(format!("{k}:"));
            } else {
                lines.push(format!("{k}: {v}"));
            }
        };
        match decl.kind.as_str() {
            "terraform" => {
                if let Some(v) = self.norm("required_version") {
                    kv("required_version", &v);
                }
                if let Some(rp) = self.nested("required_providers") {
                    let providers = split_entries(rp.value(self.value)).unwrap_or_default();
                    kv("required_providers", &names(&providers, false));
                }
                if let Some(b) = self.nested("backend") {
                    kv("backend", &b.labels.join("."));
                }
                if self.nested("cloud").is_some() {
                    kv("cloud", "true");
                }
            }
            "variable" => {
                kv("type", &self.norm("type").unwrap_or_else(|| "any".into()));
                if let Some(d) = self.norm("default") {
                    kv("default", &d);
                }
                kv("nullable", &self.flag("nullable", true));
                kv("sensitive", &self.flag("sensitive", false));
            }
            "output" => kv("sensitive", &self.flag("sensitive", false)),
            "resource" | "data" => {
                kv("address", &decl.display);
                kv("expansion", self.expansion());
            }
            "module" => {
                kv("address", &decl.display);
                kv("source", &self.norm("source").unwrap_or_default());
                if let Some(v) = self.norm("version") {
                    kv("version", &v);
                }
                kv("expansion", self.expansion());
                let inputs: BTreeSet<&str> = self
                    .inner
                    .iter()
                    .filter(|e| !e.block && !MODULE_META.contains(&e.name.as_str()))
                    .map(|e| e.name.as_str())
                    .collect();
                kv("inputs", &inputs.into_iter().collect::<Vec<_>>().join(", "));
            }
            "locals" => {
                let defs: BTreeSet<String> = self
                    .inner
                    .iter()
                    .filter(|e| !e.block)
                    .map(|e| format!("local.{}", e.name))
                    .collect();
                kv("defines", &defs.into_iter().collect::<Vec<_>>().join(", "));
            }
            "provider" => {
                if let Some(a) = self.attr("alias") {
                    kv("alias", &unquote(a));
                }
            }
            "moved" => {
                kv("from", &self.norm("from").unwrap_or_default());
                kv("to", &self.norm("to").unwrap_or_default());
            }
            "import" => {
                kv("to", &self.norm("to").unwrap_or_default());
                kv("id", &self.norm("id").unwrap_or_default());
            }
            k if k == ATTRIBUTE_KIND || k == TRIVIA_KIND => {}
            _ => kv("body", &normalize_expr(self.value)),
        }
    }
}

/// Sorted, de-duplicated names of the attributes (`block == false`) or blocks of `entries`.
fn names(entries: &[Entry], block: bool) -> String {
    let set: BTreeSet<&str> = entries
        .iter()
        .filter(|e| e.block == block)
        .map(|e| e.name.as_str())
        .collect();
    set.into_iter().collect::<Vec<_>>().join(", ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Newline,
    Comment,
    Ident,
    Str,
    Heredoc,
    Open(u8),
    Close(u8),
    Eq,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
}

/// Scanner failure: byte offset + message.
type Fail = (usize, String);

fn at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn closer(open: u8) -> u8 {
    match open {
        b'{' => b'}',
        b'[' => b']',
        _ => b')',
    }
}

/// Coarse lossless tokenizer: strings (with nested `${...}` / `%{...}` templates), heredocs and
/// comments are single tokens, so brackets inside them never count.
fn tokenize(text: &str) -> Result<Vec<Token>, Fail> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let start = i;
        let tok = match c {
            b'\n' => {
                i += 1;
                Tok::Newline
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
                continue;
            }
            b'#' => {
                i = line_comment_end(b, i);
                Tok::Comment
            }
            b'/' if at(b, i + 1) == b'/' => {
                i = line_comment_end(b, i);
                Tok::Comment
            }
            b'/' if at(b, i + 1) == b'*' => {
                let Some(p) = text[i + 2..].find("*/") else {
                    return Err((i, "unterminated `/*` comment".into()));
                };
                i = i + 2 + p + 2;
                Tok::Comment
            }
            b'"' => {
                i = skip_string(b, i, 0)?;
                Tok::Str
            }
            b'<' if at(b, i + 1) == b'<' => {
                if let Some(end) = heredoc_end(text, i)? {
                    i = end;
                    Tok::Heredoc
                } else {
                    i += 2;
                    Tok::Other
                }
            }
            b'{' | b'[' | b'(' => {
                i += 1;
                Tok::Open(c)
            }
            b'}' | b']' | b')' => {
                i += 1;
                Tok::Close(c)
            }
            b'=' if matches!(at(b, i + 1), b'=' | b'>') => {
                i += 2;
                Tok::Other
            }
            b'=' => {
                i += 1;
                Tok::Eq
            }
            b'!' | b'<' | b'>' if at(b, i + 1) == b'=' => {
                i += 2;
                Tok::Other
            }
            _ if is_ident_start(c) => {
                while i < b.len() && is_ident_char(b[i]) {
                    i += 1;
                }
                Tok::Ident
            }
            _ => {
                i += 1;
                while i < b.len() && !text.is_char_boundary(i) {
                    i += 1;
                }
                Tok::Other
            }
        };
        out.push(Token { tok, start, end: i });
    }
    Ok(out)
}

fn line_comment_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i] != b'\n' {
        i += 1;
    }
    i
}

/// End (one past the closing quote) of the quoted template string starting at `b[i] == '"'`.
fn skip_string(b: &[u8], i: usize, nest: usize) -> Result<usize, Fail> {
    if nest > MAX_NESTING {
        return Err((i, "template nesting is too deep".into()));
    }
    let mut j = i + 1;
    loop {
        if j >= b.len() {
            return Err((i, "unterminated string".into()));
        }
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Ok(j + 1),
            b'\n' => return Err((i, "unterminated string (newline inside quotes)".into())),
            c @ (b'$' | b'%') if at(b, j + 1) == c && at(b, j + 2) == b'{' => j += 3,
            b'$' | b'%' if at(b, j + 1) == b'{' => j = skip_template(b, j, nest + 1)?,
            _ => j += 1,
        }
    }
}

/// End (one past the closing `}`) of the `${` / `%{` template sequence starting at `b[i]`.
fn skip_template(b: &[u8], i: usize, nest: usize) -> Result<usize, Fail> {
    if nest > MAX_NESTING {
        return Err((i, "template nesting is too deep".into()));
    }
    let mut depth = 0usize;
    let mut j = i + 2;
    loop {
        if j >= b.len() {
            return Err((i, "unterminated template interpolation".into()));
        }
        match b[j] {
            b'"' => j = skip_string(b, j, nest + 1)?,
            b'{' => {
                depth += 1;
                j += 1;
            }
            b'}' if depth == 0 => return Ok(j + 1),
            b'}' => {
                depth -= 1;
                j += 1;
            }
            _ => j += 1,
        }
    }
}

/// End of the heredoc starting at `text[i..]` (`<<MARKER` / `<<-MARKER` + newline): one past
/// the closing marker on its own line. `Ok(None)` when `<<` does not open a heredoc.
fn heredoc_end(text: &str, i: usize) -> Result<Option<usize>, Fail> {
    let b = text.as_bytes();
    let mut j = i + 2;
    if at(b, j) == b'-' {
        j += 1;
    }
    if !is_ident_start(at(b, j)) {
        return Ok(None);
    }
    let marker_start = j;
    while j < b.len() && is_ident_char(b[j]) {
        j += 1;
    }
    let marker = &text[marker_start..j];
    if at(b, j) == b'\r' {
        j += 1;
    }
    if at(b, j) != b'\n' {
        return Ok(None);
    }
    let mut line_start = j + 1;
    while line_start < text.len() {
        let rest = &text[line_start..];
        let line_len = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_len];
        if line.trim() == marker {
            return Ok(Some(line_start + line.trim_end().len()));
        }
        line_start += line_len + 1;
    }
    Err((i, format!("unterminated heredoc `<<{marker}`")))
}

/// One attribute (`name = expr`) or block (`type "label" ... { ... }`) of an HCL body. Offsets
/// are relative to the text passed to [`split_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Attribute name or block type.
    name: String,
    /// Block labels, unquoted (always empty for attributes).
    labels: Vec<String>,
    /// `true` for a block, `false` for an attribute.
    block: bool,
    /// Expression of an attribute, or the text between a block's braces.
    value_start: usize,
    value_end: usize,
}

impl Entry {
    fn value<'t>(&self, text: &'t str) -> &'t str {
        text.get(self.value_start..self.value_end).unwrap_or("")
    }
}

fn unquote(raw: &str) -> String {
    let raw = raw.trim();
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn skip_comments(toks: &[Token], mut k: usize) -> usize {
    while toks.get(k).is_some_and(|t| t.tok == Tok::Comment) {
        k += 1;
    }
    k
}

/// Index one past the `Newline` token that ends the line of token `k - 1` (only comments may
/// precede it), or an error when other tokens follow on that line.
fn finish_line(toks: &[Token], k: usize, after: &str) -> Result<usize, Fail> {
    let k = skip_comments(toks, k);
    match toks.get(k) {
        None => Ok(k),
        Some(t) if t.tok == Tok::Newline => Ok(k + 1),
        Some(t) => Err((t.start, format!("expected a newline after {after}"))),
    }
}

/// Split an HCL body (a chunk, or the text between a block's braces) into its attributes and
/// blocks (the inside of nested blocks is not split).
fn split_entries(text: &str) -> Result<Vec<Entry>, Fail> {
    let toks = tokenize(text)?;
    let mut out = Vec::new();
    let mut k = 0;
    loop {
        while toks
            .get(k)
            .is_some_and(|t| matches!(t.tok, Tok::Newline | Tok::Comment))
        {
            k += 1;
        }
        let Some(head) = toks.get(k) else {
            break;
        };
        if head.tok != Tok::Ident {
            return Err((
                head.start,
                "expected an attribute name or block type".into(),
            ));
        }
        let name = text[head.start..head.end].to_string();
        k = skip_comments(&toks, k + 1);
        let mut labels = Vec::new();
        while let Some(t) = toks
            .get(k)
            .filter(|t| matches!(t.tok, Tok::Ident | Tok::Str))
        {
            labels.push(unquote(&text[t.start..t.end]));
            k = skip_comments(&toks, k + 1);
        }
        let Some(next) = toks.get(k).copied() else {
            return Err((head.end, format!("expected `=` or `{{` after `{name}`")));
        };
        match next.tok {
            Tok::Eq if labels.is_empty() => {
                let (value_start, value_end, after) = scan_expression(&toks, k + 1, next)?;
                k = finish_line(&toks, after, "an attribute")?;
                out.push(Entry {
                    name,
                    labels,
                    block: false,
                    value_start,
                    value_end,
                });
            }
            Tok::Open(b'{') => {
                let close = matching_close(&toks, k)?;
                let close_start = toks.get(close).map_or(text.len(), |t| t.start);
                k = finish_line(&toks, close + 1, "a block's `}`")?;
                out.push(Entry {
                    name,
                    labels,
                    block: true,
                    value_start: next.end,
                    value_end: close_start,
                });
            }
            _ => return Err((next.start, format!("expected `=` or `{{` after `{name}`"))),
        }
    }
    Ok(out)
}

/// Scan an attribute expression starting at token `k` (just after `=`) up to the newline at
/// bracket depth 0: `(value_start, value_end, index of the first token after it)`.
fn scan_expression(toks: &[Token], mut k: usize, eq: Token) -> Result<(usize, usize, usize), Fail> {
    let mut stack: Vec<u8> = Vec::new();
    let mut first: Option<usize> = None;
    let mut last = eq.end;
    while let Some(t) = toks.get(k) {
        match t.tok {
            Tok::Newline if stack.is_empty() => break,
            Tok::Open(c) => {
                if stack.len() >= MAX_NESTING {
                    return Err((t.start, "brackets are nested too deeply".into()));
                }
                stack.push(c);
            }
            Tok::Close(c) => match stack.pop() {
                Some(open) if closer(open) == c => {}
                _ => return Err((t.start, format!("unexpected `{}`", char::from(c)))),
            },
            _ => {}
        }
        if !matches!(t.tok, Tok::Newline | Tok::Comment) {
            first.get_or_insert(t.start);
            last = t.end;
        }
        k += 1;
    }
    if let Some(open) = stack.last() {
        return Err((eq.start, format!("unclosed `{}`", char::from(*open))));
    }
    let Some(value_start) = first else {
        return Err((eq.start, "missing value after `=`".into()));
    };
    Ok((value_start, last, k))
}

/// Index of the token closing the `{` at token `k`.
fn matching_close(toks: &[Token], k: usize) -> Result<usize, Fail> {
    let mut stack: Vec<u8> = Vec::new();
    let mut j = k;
    while let Some(t) = toks.get(j) {
        match t.tok {
            Tok::Open(c) => {
                if stack.len() >= MAX_NESTING {
                    return Err((t.start, "blocks are nested too deeply".into()));
                }
                stack.push(c);
            }
            Tok::Close(c) => match stack.pop() {
                Some(open) if closer(open) == c => {
                    if stack.is_empty() {
                        return Ok(j);
                    }
                }
                _ => return Err((t.start, format!("unexpected `{}`", char::from(c)))),
            },
            _ => {}
        }
        j += 1;
    }
    let start = toks.get(k).map_or(0, |t| t.start);
    Err((start, "unclosed `{`".into()))
}

/// Canonical form of an expression: comments dropped, whitespace collapsed to one space (none
/// just inside brackets or around `.` / before `,`, always one around `=` and after `,`),
/// string literals kept verbatim. Unscannable input falls back to whitespace collapsing.
pub fn normalize_expr(expr: &str) -> String {
    let Ok(toks) = tokenize(expr) else {
        return expr.split_whitespace().collect::<Vec<_>>().join(" ");
    };
    let mut out = String::with_capacity(expr.len());
    let mut prev: Option<Token> = None;
    for t in toks
        .iter()
        .filter(|t| !matches!(t.tok, Tok::Comment | Tok::Newline))
    {
        let raw = &expr[t.start..t.end];
        if let Some(p) = prev {
            let gap = p.end < t.start;
            let tight = matches!(p.tok, Tok::Open(_))
                || matches!(t.tok, Tok::Close(_))
                || raw == ","
                || raw == "."
                || expr[p.start..p.end].ends_with('.');
            let assign = p.tok == Tok::Eq || t.tok == Tok::Eq;
            let after_comma = &expr[p.start..p.end] == "," && !matches!(t.tok, Tok::Close(_));
            if assign || after_comma || (gap && !tight) {
                out.push(' ');
            }
        }
        if t.tok == Tok::Heredoc {
            out.push_str(&raw.split_whitespace().collect::<Vec<_>>().join(" "));
        } else {
            out.push_str(raw);
        }
        prev = Some(*t);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HclAdapter;
    use crate::project::build_file;
    use sace_engine::LanguageAdapter;

    const MAIN_TF: &str = r#"# Root module of the demo stack.
terraform {
  required_version = ">= 1.6"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
  backend "s3" {}
}

provider "aws" {
  region = var.region
}

provider "aws" {
  alias  = "west"
  region = "us-west-2"
}

# Deployment region.
// Must be a valid AWS region.
variable "region" {
  type     = string
  default  = "us-east-1"
  nullable = false
}

locals {
  name = "demo-${var.region}"
  tags = { Name = local.name } # inline comment
}

data "aws_ami" "ubuntu" {
  most_recent = true
}

resource "aws_instance" "web" {
  count         = 2
  ami           = data.aws_ami.ubuntu.id
  user_data     = <<-EOT
    #!/bin/sh
    echo "}"
  EOT
  tags          = local.tags
}

module "vpc" {
  source  = "terraform-aws-modules/vpc/aws"
  version = "5.1.0"
  cidr    = "10.0.0.0/16"
  name    = local.name
}

output "ip" {
  value     = aws_instance.web[0].public_ip
  sensitive = true
}

moved {
  from = aws_instance.old
  to   = aws_instance.web
}

import {
  to = aws_instance.web[0]
  id = "i-123"
}

moved {
  from = module.a
  to   = module.vpc
}

# trailing notes
"#;

    fn build(text: &str) -> Vec<SymbolVersion> {
        build_file("infra/main.tf", text, "main_tf").1
    }

    fn by_name<'a>(syms: &'a [SymbolVersion], name: &str) -> &'a SymbolVersion {
        syms.iter()
            .find(|s| s.display_name == name)
            .unwrap_or_else(|| panic!("no symbol `{name}`"))
    }

    fn contract(body: &str) -> Contract {
        contract_of(&describe(body), body)
    }

    #[test]
    fn display_names_are_unique_terraform_addresses() {
        let syms = build(MAIN_TF);
        let names: Vec<(&str, &str)> = syms
            .iter()
            .map(|s| (s.kind.as_str(), s.display_name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("terraform", "terraform"),
                ("provider", "provider.aws"),
                ("provider", "provider.aws.west"),
                ("variable", "var.region"),
                ("locals", "locals"),
                ("data", "data.aws_ami.ubuntu"),
                ("resource", "aws_instance.web"),
                ("module", "module.vpc"),
                ("output", "output.ip"),
                ("moved", "moved"),
                ("import", "import"),
                ("moved", "moved#2"),
                (TRIVIA_KIND, TRIVIA_KIND),
            ]
        );
        let keys: BTreeSet<(&str, &str)> = syms
            .iter()
            .map(|s| (s.namespace.as_str(), s.display_name.as_str()))
            .collect();
        assert_eq!(keys.len(), syms.len());
        assert_eq!(
            syms.iter().map(|s| s.body.as_str()).collect::<String>(),
            MAIN_TF
        );
        let attr = describe("# r\nregion = \"eu-west-1\"\n");
        assert_eq!(
            (attr.kind.as_str(), attr.display.as_str(), attr.line),
            (ATTRIBUTE_KIND, "region", 2)
        );
    }

    #[test]
    fn decl_lines_and_docs_are_exact() {
        let syms = build(MAIN_TF);
        let mut line = 1;
        for s in &syms {
            let d = describe(&s.body);
            let decl = MAIN_TF.lines().nth((line + d.line - 2) as usize).unwrap();
            if s.kind != TRIVIA_KIND {
                assert!(decl.starts_with(&s.kind), "{decl:?} for {}", s.display_name);
            }
            assert_eq!(s.source_line, Some(line + d.line - 1), "{}", s.display_name);
            line += u32::try_from(s.body.matches('\n').count()).unwrap();
        }
        let region = describe(&by_name(&syms, "var.region").body);
        assert_eq!(
            region.doc,
            "Deployment region.\nMust be a valid AWS region."
        );
        assert_eq!(region.line, 4);
        assert_eq!(
            describe(&by_name(&syms, "terraform").body).doc,
            "Root module of the demo stack."
        );
        assert_eq!(by_name(&syms, "locals").doc, "");
        assert_eq!(describe("# only a note\n").line, 1);
    }

    #[test]
    fn contracts_are_canonical() {
        let syms = build(MAIN_TF);
        let surface = |n: &str| by_name(&syms, n).contract.surface.clone();
        assert_eq!(
            surface("var.region"),
            "variable var.region\ntype: string\ndefault: \"us-east-1\"\nnullable: false\n\
             sensitive: false"
        );
        assert_eq!(surface("output.ip"), "output output.ip\nsensitive: true");
        assert_eq!(
            surface("aws_instance.web"),
            "resource aws_instance.web\naddress: aws_instance.web\nexpansion: count"
        );
        assert_eq!(
            surface("data.aws_ami.ubuntu"),
            "data data.aws_ami.ubuntu\naddress: data.aws_ami.ubuntu\nexpansion: single"
        );
        assert_eq!(
            surface("module.vpc"),
            "module module.vpc\naddress: module.vpc\nsource: \"terraform-aws-modules/vpc/aws\"\n\
             version: \"5.1.0\"\nexpansion: single\ninputs: cidr, name"
        );
        assert_eq!(
            surface("terraform"),
            "terraform terraform\nrequired_version: \">= 1.6\"\nrequired_providers: aws\n\
             backend: s3"
        );
        assert_eq!(
            surface("locals"),
            "locals locals\ndefines: local.name, local.tags"
        );
        assert_eq!(surface("provider.aws"), "provider provider.aws");
        assert_eq!(
            surface("provider.aws.west"),
            "provider provider.aws.west\nalias: west"
        );
        assert_eq!(
            surface("moved"),
            "moved moved\nfrom: aws_instance.old\nto: aws_instance.web"
        );
        assert_eq!(
            surface("import"),
            "import import\nto: aws_instance.web[0]\nid: \"i-123\""
        );
        assert_eq!(surface(TRIVIA_KIND), "trivia trivia");
        assert_eq!(contract("region = \"x\"\n").surface, "attribute region");
        assert!(syms.iter().all(|s| s.contract.language == LANGUAGE));
    }

    #[test]
    fn contracts_ignore_layout_comments_and_bodies() {
        let a = contract("variable \"x\" {\n  type = map(object({ a = string }))\n}\n");
        let b = contract(
            "# doc\nvariable \"x\" {\n  type = map(\n    object({a=string}) # c\n  )\n  \
             description = \"d\"\n}\n\n",
        );
        assert_eq!(a, b);
        let r1 = contract("resource \"t\" \"n\" {\n  a = 1\n}\n");
        let r2 = contract("resource \"t\" \"n\" {\n  a = 2\n  b {}\n}\n");
        assert_eq!(r1, r2);
    }

    #[test]
    fn unknown_or_malformed_blocks_keep_a_conservative_contract() {
        let c1 = contract("check \"health\" {\n  a = 1\n}\n");
        let c2 = contract("check \"health\" {\n  a = 2\n}\n");
        assert_eq!(c1.surface, "check check.health\nbody: a = 1");
        assert_eq!(classify_compat(&c1, &c2), CompatClass::Breaking);
        let broken = contract("variable \"x\" {\n  type = [\n}\n");
        assert!(broken.surface.starts_with("variable var.x\nbody: "));
        let deep = format!(
            "variable \"x\" {{\n  default = {}1{}\n}}\n",
            "[".repeat(10_000),
            "]".repeat(10_000)
        );
        assert!(
            contract(&deep)
                .surface
                .starts_with("variable var.x\nbody: ")
        );
        let template = format!(
            "locals {{\n  a = {}x{}\n}}\n",
            "\"${".repeat(5_000),
            "}\"".repeat(5_000)
        );
        assert!(
            contract(&template)
                .surface
                .starts_with("locals locals\nbody: ")
        );
    }

    fn var(attrs: &str) -> Contract {
        contract(&format!("variable \"v\" {{\n{attrs}\n}}\n"))
    }

    #[test]
    fn compat_variables() {
        let base = var("type = string\ndefault = \"a\"");
        assert_eq!(classify_compat(&base, &base), CompatClass::Identical);
        for (attrs, want) in [
            ("type = number\ndefault = \"a\"", CompatClass::Breaking),
            ("type = string", CompatClass::Breaking),
            ("type = string\ndefault = \"b\"", CompatClass::Compatible),
            (
                "type = string\ndefault = \"a\"\nnullable = false",
                CompatClass::Breaking,
            ),
            (
                "type = string\ndefault = \"a\"\nsensitive = true",
                CompatClass::Breaking,
            ),
            (
                "type    = string # same\ndefault = \"a\"\ndescription = \"d\"",
                CompatClass::Identical,
            ),
        ] {
            assert_eq!(classify_compat(&base, &var(attrs)), want, "{attrs}");
        }
        let required = var("type = string");
        assert_eq!(classify_compat(&required, &base), CompatClass::Compatible);
        let strict = var("type = string\nnullable = false");
        assert_eq!(classify_compat(&strict, &required), CompatClass::Compatible);
    }

    #[test]
    fn compat_outputs_resources_modules_locals_terraform() {
        let out = |s: &str| contract(&format!("output \"o\" {{\n  value = 1\n{s}}}\n"));
        assert_eq!(
            classify_compat(&out(""), &out("  sensitive = true\n")),
            CompatClass::Breaking
        );
        assert_eq!(
            classify_compat(&out("  sensitive = true\n"), &out("")),
            CompatClass::Compatible
        );
        let res = |s: &str| contract(&format!("resource \"t\" \"n\" {{\n{s}}}\n"));
        assert_eq!(
            classify_compat(&res(""), &res("  for_each = toset([])\n")),
            CompatClass::Breaking
        );
        let renamed = contract("resource \"t\" \"m\" {}\n");
        assert_eq!(classify_compat(&res(""), &renamed), CompatClass::Breaking);
        let module = |s: &str| contract(&format!("module \"m\" {{\n  source = \"./m\"\n{s}}}\n"));
        assert_eq!(
            classify_compat(&module(""), &module("  x = 1\n")),
            CompatClass::Compatible
        );
        assert_eq!(
            classify_compat(&module(""), &module("  version = \"2\"\n")),
            CompatClass::Breaking
        );
        let moved_src = contract("module \"m\" {\n  source = \"./n\"\n}\n");
        assert_eq!(
            classify_compat(&module(""), &moved_src),
            CompatClass::Breaking
        );
        let locals = |s: &str| contract(&format!("locals {{\n{s}}}\n"));
        assert_eq!(
            classify_compat(&locals("  a = 1\n"), &locals("  a = 1\n  b = 2\n")),
            CompatClass::Compatible
        );
        assert_eq!(
            classify_compat(&locals("  a = 1\n  b = 2\n"), &locals("  b = 2\n")),
            CompatClass::Breaking
        );
        let tf = |s: &str| {
            contract(&format!(
                "terraform {{\n  required_providers {{\n{s}  }}\n}}\n"
            ))
        };
        assert_eq!(
            classify_compat(&tf("    a = {}\n"), &tf("    a = {}\n    b = {}\n")),
            CompatClass::Compatible
        );
        assert_eq!(
            classify_compat(&tf("    a = {}\n    b = {}\n"), &tf("    b = {}\n")),
            CompatClass::Breaking
        );
        let other = Contract::new("config", "locals locals\ndefines: local.a");
        assert_eq!(
            classify_compat(&locals("  a = 1\n"), &other),
            CompatClass::Unknown
        );
    }

    #[test]
    fn adapter_parse_symbol_and_compat_use_the_model() {
        let adapter = HclAdapter::new();
        let syms = build(MAIN_TF);
        for s in syms.iter().filter(|s| s.kind != TRIVIA_KIND) {
            let Ok(p) = adapter.parse_symbol(&s.body) else {
                panic!("parse_symbol failed for {}", s.display_name);
            };
            assert!(p.ok, "{}: {:?}", s.display_name, p.syntax_error);
            assert_eq!(p.kind.as_deref(), Some(s.kind.as_str()));
            assert_eq!(p.namespace.as_deref(), Some(s.namespace.as_str()));
            assert_eq!(p.contract.as_ref(), Some(&s.contract));
            assert_eq!(p.doc.as_deref(), Some(s.doc.as_str()));
            let base = s.display_name.split('#').next().unwrap_or_default();
            assert_eq!(p.display_name.as_deref(), Some(base));
        }
        let old = var("type = string");
        let new = var("type = number");
        assert_eq!(adapter.classify_compat(&old, &new), CompatClass::Breaking);
        assert_eq!(
            adapter.classify_compat(&old, &var("type = string\ndefault = 1")),
            CompatClass::Compatible
        );
    }

    #[test]
    fn normalize_expr_is_canonical() {
        assert_eq!(
            normalize_expr("map( object( {a=string} ) )"),
            "map(object({a = string}))"
        );
        assert_eq!(normalize_expr("var . x  # c"), "var.x");
        assert_eq!(normalize_expr("[1 ,2]"), "[1, 2]");
        assert_eq!(normalize_expr("\"a  b\""), "\"a  b\"");
        assert_eq!(normalize_expr("\"unterminated  x"), "\"unterminated x");
    }
}
