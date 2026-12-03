//! Fail-closed commit validation for Terraform / `OpenTofu` / HCL symbols (`validate_scoped`).
//!
//! [`validate`] checks only the HCL symbols of `to_check` (and, for reference checks, the other
//! members of the Terraform modules they live in), never the whole repository:
//!
//! * **Syntax** — a pure-stdlib HCL2 native-syntax scanner (strings, `${}` / `%{}` templates,
//!   heredocs, comments, bracket matching, attribute / block structure, attributes defined twice
//!   in one body). The first error of each symbol is reported at its exact body line.
//! * **Duplicate block addresses** across every `.tf` / `.tofu` file of the same module
//!   (directory): `resource.<type>.<name>`, `data.<type>.<name>`, `ephemeral.<type>.<name>`,
//!   `variable.<name>`, `output.<name>`, `module.<name>`, `local.<name>` and un-aliased /
//!   aliased `provider` configurations. Override files (`override.tf`, `*_override.tf`) merge
//!   into their module by design and are exempt.
//! * **Unresolved references** — `var.<name>`, `local.<name>`, `data.<type>.<name>`,
//!   `ephemeral.<type>.<name>`, `module.<name>` and `<type>.<name>` resource references that no
//!   block of the module declares. References recorded at import as `Unresolved` edges (see
//!   [`UNRESOLVED_PREFIX`]) are a tolerated baseline; every newly broken reference fails. Untouched
//!   module members are re-checked when they depend on a checked symbol or reference an address
//!   whose declaration the transaction deleted.
//! * **Optional `terraform validate` / `tofu validate`** behind the opt-in [`VALIDATE_ENV`] flag.
//!   It never fails a commit because the tool is not installed unless explicitly `require`d.

use sace_host::spawn_bounded;
use sace_model::{Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Prefix of the `Unresolved` baseline edge (`hcl-unresolved:var.region`) an importer records for
/// a reference no block of its module declares. Such a reference is accepted while the symbol keeps
/// it; an analyzer must only re-emit the edge when it was already present (import semantics
/// otherwise), so a newly broken reference always fails validation.
pub const UNRESOLVED_PREFIX: &str = "hcl-unresolved:";

/// Opt-in flag for the `terraform validate` / `tofu validate` hook: unset, `0`, `off`, `false`
/// or `no` disable it (default); `1`, `on`, `true`, `yes` or `auto` run the first of `tofu` /
/// `terraform` found on `PATH` (skipped when neither is installed); `require` does the same but
/// fails the commit when no tool can run; any other value names the binary (`require:<bin>` makes
/// it mandatory).
pub const VALIDATE_ENV: &str = "SACE_HCL_VALIDATE";

/// Timeout (milliseconds) of each hook command (`init`, then `validate`).
pub const VALIDATE_TIMEOUT_ENV: &str = "SACE_HCL_VALIDATE_TIMEOUT_MS";

/// Default [`VALIDATE_TIMEOUT_ENV`].
pub const DEFAULT_VALIDATE_TIMEOUT_MS: u64 = 120_000;

/// Deepest bracket / block / template nesting accepted (hostile-input bound).
pub const MAX_NESTING: usize = 256;

/// Roots that are never resource references (`<type>.<name>`).
const NON_RESOURCE_ROOTS: &[&str] = &[
    "var",
    "local",
    "data",
    "module",
    "ephemeral",
    "resource",
    "self",
    "count",
    "each",
    "path",
    "terraform",
    "provider",
    "output",
    "run",
];

/// Attributes whose values name resource attributes / provider configurations, not references.
const NON_REF_ATTRS: &[&str] = &["ignore_changes", "provider", "providers"];

/// Top-level blocks whose bodies name addresses that no longer (or not yet) exist.
const NON_REF_BLOCKS: &[&str] = &["moved", "removed"];

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn has_ext(path: &str, exts: &[&str]) -> bool {
    let f = file_name(path).to_ascii_lowercase();
    exts.iter()
        .any(|ext| f.len() > ext.len() && f.ends_with(ext))
}

/// Whether `path` is an HCL file this module validates (`.tf`, `.tofu`, `.tfvars`, `.hcl`;
/// JSON variants are not HCL native syntax).
pub fn is_hcl_path(path: &str) -> bool {
    has_ext(path, &[".tf", ".tofu", ".tfvars", ".hcl"])
}

/// Whether `path` is a Terraform / `OpenTofu` module configuration file (`.tf`, `.tofu`).
pub fn is_module_path(path: &str) -> bool {
    has_ext(path, &[".tf", ".tofu"])
}

/// Whether `path` is an override file (`override.tf`, `*_override.tf`, `.tofu` alike), whose
/// blocks merge into their module instead of declaring new addresses.
pub fn is_override_path(path: &str) -> bool {
    let f = file_name(path).to_ascii_lowercase();
    f.strip_suffix(".tf")
        .or_else(|| f.strip_suffix(".tofu"))
        .is_some_and(|stem| stem == "override" || stem.ends_with("_override"))
}

/// The module (directory) of `path`: everything before the last `/` (`""` at the root).
pub fn module_dir(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// 1-based line of byte offset `at` in `src`.
pub fn line_of(src: &str, at: usize) -> u32 {
    let nl = src
        .as_bytes()
        .iter()
        .take(at)
        .filter(|b| **b == b'\n')
        .count();
    u32::try_from(nl).unwrap_or(u32::MAX - 1).saturating_add(1)
}

/// Token kind of the HCL2 native-syntax lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    Ident,
    Number,
    /// A complete quoted template `"..."` (its interpolations are lexed into [`Lexed::interps`]).
    Str,
    /// A complete heredoc `<<EOT ... EOT` (interpolations in [`Lexed::interps`]).
    Heredoc,
    Punct,
    Newline,
}

/// One token: `src[start..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tok {
    pub kind: TokKind,
    pub start: usize,
    pub end: usize,
}

/// A syntax error at byte offset `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub at: usize,
    pub message: String,
    pub suggestion: &'static str,
}

/// Lexer output: the top-level token stream, the token stream of every template interpolation /
/// directive (`${...}`, `%{...}`, nested ones included), and the first lexical error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lexed {
    pub toks: Vec<Tok>,
    pub interps: Vec<Vec<Tok>>,
    pub errors: Vec<SyntaxError>,
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    pos: usize,
    depth: usize,
    out: Lexed,
}

const PUNCT3: &[&str] = &["..."];
const PUNCT2: &[&str] = &["==", "!=", "<=", ">=", "&&", "||", "=>", "::"];
const PUNCT1: &[u8] = b"{}[]()=,.:?!+-*/%<>~";

impl Lexer<'_> {
    fn peek(&self, k: usize) -> Option<u8> {
        self.b.get(self.pos + k).copied()
    }

    fn fail(&mut self, at: usize, message: String, suggestion: &'static str) {
        if self.out.errors.is_empty() {
            self.out.errors.push(SyntaxError {
                at,
                message,
                suggestion,
            });
        }
    }

    fn failed(&self) -> bool {
        !self.out.errors.is_empty()
    }

    fn skip_line(&mut self) {
        while let Some(c) = self.peek(0) {
            if c == b'\n' {
                break;
            }
            self.pos += 1;
        }
    }

    fn block_comment(&mut self) {
        let start = self.pos;
        if let Some(i) = self.src.get(start + 2..).and_then(|rest| rest.find("*/")) {
            self.pos = start + 2 + i + 2;
        } else {
            self.pos = self.b.len();
            self.fail(
                start,
                "unterminated block comment: `/*` is never closed".into(),
                "close the comment with `*/`",
            );
        }
    }

    /// Lex tokens until `limit`, or (when `interp`) until the `}` closing the interpolation.
    /// Returns the tokens and whether the closing `}` was found.
    fn tokens(&mut self, interp: bool, limit: usize) -> (Vec<Tok>, bool) {
        let mut toks = Vec::new();
        let mut braces = 0usize;
        while self.pos < limit && !self.failed() {
            let s = self.pos;
            let Some(c) = self.peek(0) else { break };
            let push = |toks: &mut Vec<Tok>, kind, end| {
                toks.push(Tok {
                    kind,
                    start: s,
                    end,
                });
            };
            match c {
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    push(&mut toks, TokKind::Newline, self.pos);
                }
                b'#' => self.skip_line(),
                b'/' if self.peek(1) == Some(b'/') => self.skip_line(),
                b'/' if self.peek(1) == Some(b'*') => self.block_comment(),
                b'"' => {
                    self.quoted();
                    push(&mut toks, TokKind::Str, self.pos);
                }
                b'<' if self.peek(1) == Some(b'<') => {
                    self.heredoc();
                    push(&mut toks, TokKind::Heredoc, self.pos);
                }
                b'{' => {
                    braces += 1;
                    self.pos += 1;
                    push(&mut toks, TokKind::Punct, self.pos);
                }
                b'}' if interp && braces == 0 => {
                    self.pos += 1;
                    return (toks, true);
                }
                b'}' => {
                    braces = braces.saturating_sub(1);
                    self.pos += 1;
                    push(&mut toks, TokKind::Punct, self.pos);
                }
                b'0'..=b'9' => {
                    self.number();
                    push(&mut toks, TokKind::Number, self.pos);
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    self.ident();
                    push(&mut toks, TokKind::Ident, self.pos);
                }
                _ if c >= 0x80 => {
                    let ch = self.src.get(s..).and_then(|r| r.chars().next());
                    match ch {
                        Some(ch) if ch.is_alphabetic() => {
                            self.ident();
                            push(&mut toks, TokKind::Ident, self.pos);
                        }
                        Some(ch) if ch.is_whitespace() => self.pos += ch.len_utf8(),
                        _ => {
                            self.fail(
                                s,
                                format!("unexpected character `{}`", ch.unwrap_or('?')),
                                "remove the character (HCL identifiers start with a letter or `_`)",
                            );
                        }
                    }
                }
                _ => {
                    if let Some(p) = self.punct() {
                        self.pos += p;
                        push(&mut toks, TokKind::Punct, self.pos);
                    } else {
                        let shown = self
                            .src
                            .get(s..)
                            .and_then(|r| r.chars().next())
                            .unwrap_or('?');
                        self.fail(
                            s,
                            format!("unexpected character `{shown}`"),
                            "remove it: HCL has no `;`, `@`, `$`, `&`, `|` or backtick tokens (use `&&` / `||`, and `${...}` only inside strings)",
                        );
                    }
                }
            }
        }
        (toks, false)
    }

    /// Length of the punctuation token at `pos`, if any.
    fn punct(&self) -> Option<usize> {
        let rest = self.src.get(self.pos..)?;
        if PUNCT3.iter().any(|p| rest.starts_with(p)) {
            return Some(3);
        }
        if PUNCT2.iter().any(|p| rest.starts_with(p)) {
            return Some(2);
        }
        self.peek(0).filter(|c| PUNCT1.contains(c)).map(|_| 1)
    }

    fn number(&mut self) {
        let digits = |lx: &mut Self| {
            while lx.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                lx.pos += 1;
            }
        };
        digits(self);
        if self.peek(0) == Some(b'.') && self.peek(1).is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
            digits(self);
        }
        if matches!(self.peek(0), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.peek(1), Some(b'+' | b'-')));
            if self.peek(1 + sign).is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1 + sign;
                digits(self);
            }
        }
    }

    fn ident(&mut self) {
        while let Some(ch) = self.src.get(self.pos..).and_then(|r| r.chars().next()) {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    /// Lex the interpolation / directive starting at `pos` (just after `${` / `%{`).
    fn interpolation(&mut self, opener_at: usize, limit: usize) {
        if self.depth >= MAX_NESTING {
            self.fail(
                opener_at,
                "template interpolations are nested too deeply".into(),
                "flatten the expression into locals",
            );
            return;
        }
        self.depth += 1;
        let (toks, closed) = self.tokens(true, limit);
        self.depth -= 1;
        self.out.interps.push(toks);
        if !closed {
            self.fail(
                opener_at,
                "template interpolation is never closed: missing `}`".into(),
                "close the `${...}` / `%{...}` sequence with `}`",
            );
        }
    }

    /// Scan template text from `pos` to `limit` (heredoc content), or to the closing `"` (quoted).
    fn template(&mut self, quoted: bool, limit: usize, start: usize) {
        while !self.failed() {
            let Some(c) = self.peek(0).filter(|_| self.pos < limit) else {
                if quoted {
                    self.fail(
                        start,
                        "unterminated string literal".into(),
                        "close the string with `\"` on the same line",
                    );
                }
                return;
            };
            match c {
                b'"' if quoted => {
                    self.pos += 1;
                    return;
                }
                b'\\' if quoted => self.pos += 2,
                b'\n' if quoted => {
                    self.fail(
                        start,
                        "unterminated string literal: a quoted string cannot span lines".into(),
                        "close the string with `\"` on the same line, or use a heredoc (`<<-EOT`)",
                    );
                    return;
                }
                b'$' | b'%' if self.peek(1) == Some(c) && self.peek(2) == Some(b'{') => {
                    self.pos += 3;
                }
                b'$' | b'%' if self.peek(1) == Some(b'{') => {
                    let at = self.pos;
                    self.pos += 2;
                    self.interpolation(at, limit);
                }
                _ => self.pos += 1,
            }
        }
    }

    fn quoted(&mut self) {
        let start = self.pos;
        self.pos += 1;
        self.template(true, self.b.len(), start);
    }

    fn heredoc(&mut self) {
        let start = self.pos;
        let mut p = start + 2;
        if self.b.get(p) == Some(&b'-') {
            p += 1;
        }
        let id_start = p;
        while self
            .b
            .get(p)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
        {
            p += 1;
        }
        let id = self.src.get(id_start..p).unwrap_or_default();
        if self.b.get(p) == Some(&b'\r') {
            p += 1;
        }
        if id.is_empty() || !id.as_bytes()[0].is_ascii_alphabetic() || self.b.get(p) != Some(&b'\n')
        {
            self.pos = p;
            self.fail(
                start,
                "malformed heredoc: expected `<<ID` or `<<-ID` followed by a newline".into(),
                "write the heredoc marker alone at the end of the line, e.g. `<<-EOT`",
            );
            return;
        }
        let content = p + 1;
        let mut line = content;
        let mut close = None;
        while line < self.b.len() {
            let end = self
                .src
                .get(line..)
                .and_then(|r| r.find('\n'))
                .map_or(self.b.len(), |i| line + i);
            if self.src.get(line..end).is_some_and(|l| l.trim() == id) {
                close = Some((line, end));
                break;
            }
            line = end + 1;
        }
        let Some((content_end, marker_end)) = close else {
            self.pos = self.b.len();
            self.fail(
                start,
                format!("heredoc `<<{id}` is never closed: no line holds only `{id}`"),
                "end the heredoc with a line containing only its marker",
            );
            return;
        };
        self.pos = content;
        self.template(false, content_end, start);
        self.pos = marker_end;
    }
}

/// Lex `src` (stops at the first lexical error).
pub fn lex(src: &str) -> Lexed {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        pos: 0,
        depth: 0,
        out: Lexed::default(),
    };
    let (toks, _) = lx.tokens(false, src.len());
    lx.out.toks = toks;
    lx.out
}

/// One block (`type "label" ... { ... }`) at body nesting `depth` (0 = top level).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: String,
    pub labels: Vec<String>,
    /// Byte offset of the block type.
    pub at: usize,
    /// Byte offset just past the closing `}`.
    pub end: usize,
    pub depth: usize,
    /// Index (in [`Parsed::blocks`]) of the enclosing block.
    pub parent: Option<usize>,
}

/// One attribute (`name = expr`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    pub at: usize,
    pub depth: usize,
    pub parent: Option<usize>,
    /// Byte range of the value expression.
    pub value: (usize, usize),
    /// Token index range of the value in [`Lexed::toks`].
    pub value_toks: (usize, usize),
}

/// A structurally parsed HCL body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub lexed: Lexed,
    pub blocks: Vec<Block>,
    pub attrs: Vec<Attr>,
    /// First lexical or structural error (empty when the body is valid HCL).
    pub errors: Vec<SyntaxError>,
}

fn is_punct(src: &str, t: &Tok, p: &str) -> bool {
    t.kind == TokKind::Punct && src.get(t.start..t.end) == Some(p)
}

fn text<'a>(src: &'a str, t: &Tok) -> &'a str {
    src.get(t.start..t.end).unwrap_or_default()
}

fn closer_of(open: &str) -> &'static str {
    match open {
        "{" => "}",
        "[" => "]",
        _ => ")",
    }
}

fn is_operand(src: &str, t: &Tok) -> bool {
    match t.kind {
        TokKind::Ident => !matches!(text(src, t), "for" | "in" | "if"),
        TokKind::Number | TokKind::Str | TokKind::Heredoc => true,
        TokKind::Punct | TokKind::Newline => false,
    }
}

fn ends_operand(src: &str, t: &Tok) -> bool {
    is_operand(src, t) || (t.kind == TokKind::Punct && matches!(text(src, t), ")" | "]" | "}"))
}

/// Scan one expression starting at `*i`. Single-line mode stops (without consuming) at a newline
/// outside brackets or at a `}` closing the enclosing body; multi-line mode (template
/// interpolations) runs to the end of `toks`.
fn scan_expr(src: &str, toks: &[Tok], i: &mut usize, multiline: bool) -> Result<(), SyntaxError> {
    let mut stack: Vec<(&str, usize)> = Vec::new();
    let mut prev: Option<Tok> = None;
    while let Some(t) = toks.get(*i) {
        match t.kind {
            TokKind::Newline if stack.is_empty() && !multiline => return Ok(()),
            TokKind::Newline => {
                prev = None;
                *i += 1;
                continue;
            }
            TokKind::Punct => match text(src, t) {
                open @ ("{" | "[" | "(") => {
                    if stack.len() >= MAX_NESTING {
                        return Err(SyntaxError {
                            at: t.start,
                            message: "expression is nested too deeply".into(),
                            suggestion: "flatten the expression into locals",
                        });
                    }
                    stack.push((open, t.start));
                }
                close @ ("}" | "]" | ")") => match stack.pop() {
                    Some((open, _)) if closer_of(open) == close => {}
                    Some((open, at)) => {
                        return Err(SyntaxError {
                            at: t.start,
                            message: format!(
                                "mismatched `{close}`: expected `{}` to close the `{open}` opened at line {}",
                                closer_of(open),
                                line_of(src, at)
                            ),
                            suggestion: "balance the brackets",
                        });
                    }
                    None if close == "}" && !multiline => return Ok(()),
                    None => {
                        return Err(SyntaxError {
                            at: t.start,
                            message: format!("unexpected `{close}` with no matching opener"),
                            suggestion: "remove the stray bracket or add its opener",
                        });
                    }
                },
                _ => {}
            },
            _ => {}
        }
        if let Some(p) = prev
            && ends_operand(src, &p)
            && is_operand(src, t)
        {
            return Err(SyntaxError {
                at: t.start,
                message: format!(
                    "unexpected `{}` after `{}`: expected an operator, `,` or a newline",
                    text(src, t),
                    text(src, &p)
                ),
                suggestion: "put each attribute on its own line, and separate list / argument items with `,`",
            });
        }
        prev = Some(*t);
        *i += 1;
    }
    if let Some((open, at)) = stack.last() {
        return Err(SyntaxError {
            at: *at,
            message: format!(
                "`{open}` opened at line {} is never closed: missing `{}`",
                line_of(src, *at),
                closer_of(open)
            ),
            suggestion: "add the missing closing bracket",
        });
    }
    Ok(())
}

fn label_of(src: &str, t: &Tok) -> Result<String, SyntaxError> {
    let raw = text(src, t);
    if t.kind == TokKind::Ident {
        return Ok(raw.to_string());
    }
    let inner = raw
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(raw);
    if inner.contains("${") || inner.contains("%{") {
        return Err(SyntaxError {
            at: t.start,
            message: "block labels cannot contain template interpolations".into(),
            suggestion: "use a literal label",
        });
    }
    Ok(inner.to_string())
}

struct BodyFrame {
    block: Option<usize>,
    names: BTreeSet<String>,
}

/// Lex and structurally parse an HCL body (a whole file or one symbol of it).
pub fn parse(src: &str) -> Parsed {
    let lexed = lex(src);
    let mut p = Parsed {
        errors: lexed.errors.clone(),
        lexed,
        ..Parsed::default()
    };
    if !p.errors.is_empty() {
        return p;
    }
    if let Err(e) = parse_structure(src, &mut p) {
        p.errors.push(e);
        return p;
    }
    for stream in &p.lexed.interps {
        let mut i = 0;
        if let Err(e) = scan_expr(src, stream, &mut i, true) {
            p.errors.push(e);
            return p;
        }
    }
    p
}

fn parse_structure(src: &str, p: &mut Parsed) -> Result<(), SyntaxError> {
    let toks = p.lexed.toks.clone();
    let err = |at: usize, message: String, suggestion: &'static str| SyntaxError {
        at,
        message,
        suggestion,
    };
    let mut bodies = vec![BodyFrame {
        block: None,
        names: BTreeSet::new(),
    }];
    let mut i = 0;
    loop {
        while toks.get(i).is_some_and(|t| t.kind == TokKind::Newline) {
            i += 1;
        }
        let Some(t) = toks.get(i).copied() else { break };
        if is_punct(src, &t, "}") {
            let Some(frame) = bodies.pop().filter(|f| f.block.is_some()) else {
                return Err(err(
                    t.start,
                    "unexpected `}`: no block is open here".into(),
                    "remove the stray `}`",
                ));
            };
            if let Some(b) = frame.block.and_then(|b| p.blocks.get_mut(b)) {
                b.end = t.end;
            }
            i += 1;
            if let Some(nx) = toks.get(i)
                && nx.kind != TokKind::Newline
                && !is_punct(src, nx, "}")
            {
                return Err(err(
                    nx.start,
                    format!(
                        "unexpected `{}` after a block's closing `}}`: a block must end its line",
                        text(src, nx)
                    ),
                    "start the next attribute or block on a new line",
                ));
            }
            continue;
        }
        if t.kind != TokKind::Ident {
            return Err(err(
                t.start,
                format!(
                    "expected an attribute name or block type, found `{}`",
                    text(src, &t)
                ),
                "start each body item with an identifier (`name = value` or `type \"label\" { ... }`)",
            ));
        }
        let name = text(src, &t).to_string();
        let depth = bodies.len() - 1;
        let parent = bodies.last().and_then(|f| f.block);
        i += 1;
        if toks.get(i).is_some_and(|eq| is_punct(src, eq, "=")) {
            if let Some(frame) = bodies.last_mut()
                && !frame.names.insert(name.clone())
            {
                return Err(err(
                    t.start,
                    format!("attribute `{name}` is defined more than once in the same body"),
                    "keep a single definition of the attribute",
                ));
            }
            i += 1;
            let vstart = i;
            scan_expr(src, &toks, &mut i, false)?;
            let (Some(first), Some(last)) = (
                toks.get(vstart).filter(|_| i > vstart),
                i.checked_sub(1).and_then(|l| toks.get(l)),
            ) else {
                return Err(err(
                    t.start,
                    format!("attribute `{name}` has no value"),
                    "write an expression after `=`",
                ));
            };
            p.attrs.push(Attr {
                name,
                at: t.start,
                depth,
                parent,
                value: (first.start, last.end),
                value_toks: (vstart, i),
            });
            continue;
        }
        let mut labels = Vec::new();
        while let Some(l) = toks
            .get(i)
            .filter(|l| matches!(l.kind, TokKind::Str | TokKind::Ident))
        {
            labels.push(label_of(src, l)?);
            i += 1;
        }
        match toks.get(i) {
            Some(o) if is_punct(src, o, "{") => {
                if bodies.len() >= MAX_NESTING {
                    return Err(err(
                        o.start,
                        "blocks are nested too deeply".into(),
                        "flatten the configuration",
                    ));
                }
                p.blocks.push(Block {
                    kind: name,
                    labels,
                    at: t.start,
                    end: o.end,
                    depth,
                    parent,
                });
                bodies.push(BodyFrame {
                    block: Some(p.blocks.len() - 1),
                    names: BTreeSet::new(),
                });
                i += 1;
            }
            Some(o) if o.kind == TokKind::Newline && labels.is_empty() => {
                return Err(err(
                    t.start,
                    format!(
                        "`{name}` is neither an attribute (`{name} = ...`) nor a block (`{name} {{ ... }}`)"
                    ),
                    "add `= value` or a `{ ... }` body",
                ));
            }
            Some(o) => {
                return Err(err(
                    o.start,
                    format!(
                        "expected `=` or `{{` after `{name}`, found `{}`",
                        if o.kind == TokKind::Newline {
                            "newline"
                        } else {
                            text(src, o)
                        }
                    ),
                    "write `name = value` for an attribute or `type \"label\" { ... }` for a block",
                ));
            }
            None => {
                return Err(err(
                    t.start,
                    format!("`{name}` is incomplete: expected `=` or a `{{ ... }}` body"),
                    "complete the attribute or block",
                ));
            }
        }
    }
    if let Some(b) = bodies
        .last()
        .and_then(|f| f.block)
        .and_then(|b| p.blocks.get(b))
    {
        return Err(err(
            b.at,
            format!(
                "block `{}` opened at line {} is never closed: missing `}}`",
                block_title(b),
                line_of(src, b.at)
            ),
            "add the closing `}`",
        ));
    }
    Ok(())
}

fn block_title(b: &Block) -> String {
    std::iter::once(b.kind.clone())
        .chain(b.labels.iter().map(|l| format!("\"{l}\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// An address one symbol declares (`resource.aws_instance.web`, `variable.region`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub address: String,
    pub at: usize,
    /// Declared inside another block (e.g. a scoped `data` source of a `check` block): it resolves
    /// references but is exempt from duplicate detection.
    pub nested: bool,
}

/// Every address `parsed` declares.
pub fn definitions(src: &str, parsed: &Parsed) -> Vec<Def> {
    let mut out = Vec::new();
    for (idx, b) in parsed.blocks.iter().enumerate() {
        let top = b.depth == 0;
        let in_check = b
            .parent
            .and_then(|pi| parsed.blocks.get(pi))
            .is_some_and(|pb| pb.depth == 0 && pb.kind == "check");
        let address = match (b.kind.as_str(), b.labels.as_slice()) {
            ("resource" | "data" | "ephemeral", [t, n])
                if top || (in_check && b.kind == "data") =>
            {
                Some(format!("{}.{t}.{n}", b.kind))
            }
            ("variable" | "output" | "module", [n]) if top => Some(format!("{}.{n}", b.kind)),
            ("provider", [n]) if top => {
                let alias = parsed
                    .attrs
                    .iter()
                    .find(|a| a.parent == Some(idx) && a.name == "alias")
                    .and_then(|a| {
                        let (s, e) = a.value_toks;
                        match parsed.lexed.toks.get(s..e) {
                            Some([t]) if t.kind == TokKind::Str => label_of(src, t).ok(),
                            _ => None,
                        }
                    });
                Some(alias.map_or_else(|| format!("provider.{n}"), |a| format!("provider.{n}.{a}")))
            }
            ("locals", []) if top => {
                for a in parsed.attrs.iter().filter(|a| a.parent == Some(idx)) {
                    out.push(Def {
                        address: format!("local.{}", a.name),
                        at: a.at,
                        nested: false,
                    });
                }
                None
            }
            _ => None,
        };
        if let Some(address) = address {
            out.push(Def {
                address,
                at: b.at,
                nested: !top,
            });
        }
    }
    out
}

/// A module-level reference a traversal expression makes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ref {
    Var(String),
    Local(String),
    Data(String, String),
    Ephemeral(String, String),
    Module(String),
    Resource(String, String),
}

impl Ref {
    /// The declaration address that resolves this reference (see [`Def::address`]).
    pub fn address(&self) -> String {
        match self {
            Self::Var(n) => format!("variable.{n}"),
            Self::Local(n) => format!("local.{n}"),
            Self::Data(t, n) => format!("data.{t}.{n}"),
            Self::Ephemeral(t, n) => format!("ephemeral.{t}.{n}"),
            Self::Module(n) => format!("module.{n}"),
            Self::Resource(t, n) => format!("resource.{t}.{n}"),
        }
    }

    /// The reference as written in HCL (`var.region`, `aws_instance.web`, ...).
    pub fn display(&self) -> String {
        match self {
            Self::Var(n) => format!("var.{n}"),
            Self::Local(n) => format!("local.{n}"),
            Self::Data(t, n) => format!("data.{t}.{n}"),
            Self::Ephemeral(t, n) => format!("ephemeral.{t}.{n}"),
            Self::Module(n) => format!("module.{n}"),
            Self::Resource(t, n) => format!("{t}.{n}"),
        }
    }

    /// Key of the `Unresolved` baseline edge tolerating this reference.
    pub fn baseline_key(&self) -> String {
        format!("{UNRESOLVED_PREFIX}{}", self.display())
    }

    fn declaration(&self) -> String {
        match self {
            Self::Var(n) => format!("`variable \"{n}\"` block"),
            Self::Local(n) => format!("`locals` entry `{n}`"),
            Self::Data(t, n) => format!("`data \"{t}\" \"{n}\"` block"),
            Self::Ephemeral(t, n) => format!("`ephemeral \"{t}\" \"{n}\"` block"),
            Self::Module(n) => format!("`module \"{n}\"` block"),
            Self::Resource(t, n) => format!("`resource \"{t}\" \"{n}\"` block"),
        }
    }
}

/// One reference and the byte offset of its root identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefSite {
    pub reference: Ref,
    pub at: usize,
}

/// Names bound by `for` expressions / directives, `dynamic` block labels and their `iterator`s.
fn bound_names(src: &str, parsed: &Parsed) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for stream in std::iter::once(&parsed.lexed.toks).chain(&parsed.lexed.interps) {
        let mut binding = false;
        for t in stream {
            match (t.kind, text(src, t)) {
                (TokKind::Ident, "for") => binding = true,
                (TokKind::Ident, "in") => binding = false,
                (TokKind::Ident, name) if binding => {
                    out.insert(name.to_string());
                }
                (TokKind::Punct, ",") => {}
                _ => binding = false,
            }
        }
    }
    for (idx, b) in parsed.blocks.iter().enumerate() {
        if b.kind != "dynamic" {
            continue;
        }
        out.extend(b.labels.first().cloned());
        for a in parsed
            .attrs
            .iter()
            .filter(|a| a.parent == Some(idx) && a.name == "iterator")
        {
            if let Some([t]) = parsed.lexed.toks.get(a.value_toks.0..a.value_toks.1)
                && t.kind == TokKind::Ident
            {
                out.insert(text(src, t).to_string());
            }
        }
    }
    out
}

/// Every module-level reference of a (syntactically valid) `parsed` body. References inside
/// `moved` / `removed` blocks and `ignore_changes` / `provider` / `providers` values, and roots
/// bound by `for` / `dynamic`, are not references.
pub fn references(src: &str, parsed: &Parsed) -> Vec<RefSite> {
    let mut excluded: Vec<(usize, usize)> = parsed
        .blocks
        .iter()
        .filter(|b| b.depth == 0 && NON_REF_BLOCKS.contains(&b.kind.as_str()))
        .map(|b| (b.at, b.end))
        .collect();
    excluded.extend(
        parsed
            .attrs
            .iter()
            .filter(|a| NON_REF_ATTRS.contains(&a.name.as_str()))
            .map(|a| a.value),
    );
    let bound = bound_names(src, parsed);
    let mut out = Vec::new();
    for stream in std::iter::once(&parsed.lexed.toks).chain(&parsed.lexed.interps) {
        for (idx, t) in stream.iter().enumerate() {
            if t.kind != TokKind::Ident
                || idx
                    .checked_sub(1)
                    .and_then(|p| stream.get(p))
                    .is_some_and(|p| is_punct(src, p, ".") || is_punct(src, p, "::"))
                || excluded.iter().any(|(s, e)| *s <= t.start && t.start < *e)
            {
                continue;
            }
            let mut parts = vec![text(src, t)];
            let mut j = idx + 1;
            while parts.len() < 3 {
                match (stream.get(j), stream.get(j + 1)) {
                    (Some(dot), Some(name))
                        if is_punct(src, dot, ".") && name.kind == TokKind::Ident =>
                    {
                        parts.push(text(src, name));
                        j += 2;
                    }
                    _ => break,
                }
            }
            let s = |k: usize| parts.get(k).map(|p| (*p).to_string());
            let root = parts.first().copied().unwrap_or_default();
            let reference = match (root, s(1), s(2)) {
                ("var", Some(n), _) => Some(Ref::Var(n)),
                ("local", Some(n), _) => Some(Ref::Local(n)),
                ("data", Some(ty), Some(n)) => Some(Ref::Data(ty, n)),
                ("ephemeral", Some(ty), Some(n)) => Some(Ref::Ephemeral(ty, n)),
                ("module", Some(n), _) => Some(Ref::Module(n)),
                (ty, Some(n), _)
                    if ty.contains('_')
                        && !NON_RESOURCE_ROOTS.contains(&ty)
                        && !bound.contains(ty) =>
                {
                    Some(Ref::Resource(ty.to_string(), n))
                }
                _ => None,
            };
            if let Some(reference) = reference
                && !bound.contains(root)
            {
                out.push(RefSite {
                    reference,
                    at: t.start,
                });
            }
        }
    }
    out.sort_by_key(|r| r.at);
    out
}

/// Where an address is declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefSite {
    pub symbol_id: SymbolId,
    pub display_name: String,
    pub path: String,
    pub at: usize,
    pub line: u32,
    pub nested: bool,
    pub overrides: bool,
}

/// Every live member of one module: `(container path, members in order)`.
type ModuleFiles<'a> = Vec<(&'a str, Vec<&'a SymbolVersion>)>;

/// Live members of container `cid` in projection order.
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

/// The `.tf` / `.tofu` files of module `dir` (a `name.tf` shadowed by `name.tofu` is skipped, as
/// `OpenTofu` does).
fn module_files<'a>(snap: &'a Snapshot, dir: &str) -> ModuleFiles<'a> {
    let ctrs: Vec<(&str, &str)> = snap
        .containers
        .values()
        .filter(|c| is_module_path(&c.path_meta) && module_dir(&c.path_meta) == dir)
        .map(|c| (c.path_meta.as_str(), c.container_id.as_str()))
        .collect();
    let paths: BTreeSet<String> = ctrs.iter().map(|(p, _)| p.to_ascii_lowercase()).collect();
    let mut out: ModuleFiles<'a> = ctrs
        .into_iter()
        .filter(|(p, _)| {
            let lower = p.to_ascii_lowercase();
            lower
                .strip_suffix(".tf")
                .is_none_or(|stem| !paths.contains(&format!("{stem}.tofu")))
        })
        .map(|(p, cid)| (p, members(snap, cid)))
        .collect();
    out.sort_by(|a, b| a.0.cmp(b.0));
    out
}

/// Accepted unresolved references (`var.x`, `aws_instance.y`, ...) recorded on `sv`.
pub fn baseline(sv: &SymbolVersion) -> BTreeSet<String> {
    sv.refs
        .iter()
        .filter(|e| e.kind == EdgeKind::Unresolved)
        .map(|e| {
            e.to.strip_prefix(UNRESOLVED_PREFIX)
                .unwrap_or(&e.to)
                .to_string()
        })
        .collect()
}

fn index_module(
    files: &ModuleFiles<'_>,
    parsed: &BTreeMap<&str, Parsed>,
) -> BTreeMap<String, Vec<DefSite>> {
    let mut index: BTreeMap<String, Vec<DefSite>> = BTreeMap::new();
    for (path, mems) in files {
        for sv in mems {
            let Some(p) = parsed
                .get(sv.symbol_id.as_str())
                .filter(|p| p.errors.is_empty())
            else {
                continue;
            };
            for d in definitions(&sv.body, p) {
                index.entry(d.address).or_default().push(DefSite {
                    symbol_id: sv.symbol_id.clone(),
                    display_name: sv.display_name.clone(),
                    path: (*path).to_string(),
                    at: d.at,
                    line: line_of(&sv.body, d.at),
                    nested: d.nested,
                    overrides: is_override_path(path),
                });
            }
        }
    }
    index
}

/// References of `sv` (a live member of a module `.tf` file) that no block of its module declares,
/// ignoring the baseline: what an importer records as `Unresolved` edges ([`Ref::baseline_key`]).
pub fn unresolved_in_module(snap: &Snapshot, sv: &SymbolVersion) -> Vec<Ref> {
    let Some(path) = snap
        .containers
        .get(&sv.container_id)
        .map(|c| c.path_meta.as_str())
        .filter(|p| is_module_path(p))
    else {
        return Vec::new();
    };
    let files = module_files(snap, module_dir(path));
    let parsed: BTreeMap<&str, Parsed> = files
        .iter()
        .flat_map(|(_, m)| m.iter())
        .map(|m| (m.symbol_id.as_str(), parse(&m.body)))
        .collect();
    let index = index_module(&files, &parsed);
    let own = parse(&sv.body);
    if !own.errors.is_empty() {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    references(&sv.body, &own)
        .into_iter()
        .map(|r| r.reference)
        .filter(|r| !index.contains_key(&r.address()) && seen.insert(r.clone()))
        .collect()
}

fn diag(sid: &SymbolId, line: u32, message: String, suggestion: &str) -> Diagnostic {
    Diagnostic {
        symbol_id: sid.clone(),
        line: line.max(1),
        message,
        suggestion: Some(suggestion.to_string()),
    }
}

fn module_name(dir: &str) -> &str {
    if dir.is_empty() { "." } else { dir }
}

/// Validate the HCL symbols of `to_check` (hook configured from the environment).
pub fn validate(snap: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Vec<Diagnostic> {
    validate_with(snap, to_check, &ValidateHook::from_env())
}

/// Validate the HCL symbols of `to_check` with an explicit `hook` configuration.
pub fn validate_with(
    snap: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
    hook: &ValidateHook,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    let mut broken: BTreeSet<&str> = BTreeSet::new();
    let mut file_keys: BTreeMap<&str, FileKeys<'_>> = BTreeMap::new();
    for sid in to_check {
        let Some(sv) = snap.symbols.get(sid) else {
            continue;
        };
        let Some(path) = snap
            .containers
            .get(&sv.container_id)
            .map(|c| c.path_meta.as_str())
            .filter(|p| is_hcl_path(p))
        else {
            continue;
        };
        let module = is_module_path(path);
        if module {
            dirs.insert(module_dir(path));
        }
        if !sv.alive {
            continue;
        }
        if let Some(e) = parse(&sv.body).errors.first() {
            out.push(diag(
                sid,
                line_of(&sv.body, e.at),
                format!("HCL syntax error: {}", e.message),
                e.suggestion,
            ));
            if module {
                broken.insert(module_dir(path));
            }
        } else if !module {
            let keys = file_keys
                .entry(sv.container_id.as_str())
                .or_insert_with(|| top_level_keys(snap, &sv.container_id));
            out.extend(redefined_key_diags(sv, path, keys));
        }
    }
    for dir in dirs.difference(&broken) {
        out.extend(check_module(snap, dir, to_check, hook));
    }
    out
}

/// Top-level attribute names of one file: `name -> [(symbol, byte offset)]`.
type FileKeys<'a> = BTreeMap<String, Vec<(&'a SymbolId, usize)>>;

/// Top-level attribute names of every member of container `cid`.
fn top_level_keys<'a>(snap: &'a Snapshot, cid: &str) -> FileKeys<'a> {
    let mut keys: FileKeys<'a> = BTreeMap::new();
    for sv in members(snap, cid) {
        let p = parse(&sv.body);
        for a in p.attrs.iter().filter(|a| a.depth == 0) {
            keys.entry(a.name.clone())
                .or_default()
                .push((&sv.symbol_id, a.at));
        }
    }
    keys
}

/// Top-level attributes of `sv` (a `.tfvars` / `.hcl` member) that another member of the same
/// file assigns too (Terraform rejects a redefined attribute).
fn redefined_key_diags(sv: &SymbolVersion, path: &str, keys: &FileKeys<'_>) -> Vec<Diagnostic> {
    let p = parse(&sv.body);
    p.attrs
        .iter()
        .filter(|a| a.depth == 0)
        .filter(|a| {
            keys.get(&a.name)
                .is_some_and(|sites| sites.iter().any(|(sid, _)| **sid != sv.symbol_id))
        })
        .map(|a| {
            diag(
                &sv.symbol_id,
                line_of(&sv.body, a.at),
                format!(
                    "attribute `{}` is assigned more than once in `{path}`",
                    a.name
                ),
                "keep a single assignment of each top-level attribute per file",
            )
        })
        .collect()
}

/// Duplicate-address, unresolved-reference and (opt-in) external-validator checks of module `dir`.
fn check_module(
    snap: &Snapshot,
    dir: &str,
    to_check: &BTreeSet<SymbolId>,
    hook: &ValidateHook,
) -> Vec<Diagnostic> {
    let files = module_files(snap, dir);
    let parsed: BTreeMap<&str, Parsed> = files
        .iter()
        .flat_map(|(_, m)| m.iter())
        .map(|m| (m.symbol_id.as_str(), parse(&m.body)))
        .collect();
    let index = index_module(&files, &parsed);
    // Addresses declared by symbols this transaction deleted from the module.
    let module_paths: BTreeSet<&str> = files.iter().map(|(p, _)| *p).collect();
    let vacated: BTreeSet<String> = to_check
        .iter()
        .filter_map(|sid| snap.symbols.get(sid))
        .filter(|sv| !sv.alive)
        .filter(|sv| {
            snap.containers
                .get(&sv.container_id)
                .is_some_and(|c| module_paths.contains(c.path_meta.as_str()))
        })
        .flat_map(|sv| {
            let p = parse(&sv.body);
            definitions(&sv.body, &p)
                .into_iter()
                .map(|d| d.address)
                .collect::<Vec<_>>()
        })
        .filter(|a| !index.contains_key(a))
        .collect();
    let mut out = Vec::new();
    for (path, mems) in &files {
        for sv in mems {
            let Some(p) = parsed
                .get(sv.symbol_id.as_str())
                .filter(|p| p.errors.is_empty())
            else {
                continue;
            };
            let checked = to_check.contains(&sv.symbol_id);
            if checked && !is_override_path(path) {
                out.extend(duplicate_diags(sv, p, &index));
            }
            let dependent = sv
                .refs
                .iter()
                .any(|e| e.kind != EdgeKind::Unresolved && to_check.contains(&e.to));
            if checked || dependent || !vacated.is_empty() {
                out.extend(unresolved_diags(
                    sv,
                    p,
                    &index,
                    &vacated,
                    checked || dependent,
                    dir,
                ));
            }
        }
    }
    if out.is_empty() && hook.is_enabled() {
        let fallback = files
            .iter()
            .flat_map(|(_, m)| m.iter())
            .find(|sv| to_check.contains(&sv.symbol_id))
            .or_else(|| files.iter().flat_map(|(_, m)| m.iter()).next());
        if let Some(fallback) = fallback {
            out.extend(run_hook(hook, &files, &fallback.symbol_id, dir));
        }
    }
    out
}

fn duplicate_diags(
    sv: &SymbolVersion,
    p: &Parsed,
    index: &BTreeMap<String, Vec<DefSite>>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for d in definitions(&sv.body, p).into_iter().filter(|d| !d.nested) {
        let other = index.get(&d.address).and_then(|sites| {
            sites.iter().find(|s| {
                !(s.nested || s.overrides || (s.symbol_id == sv.symbol_id && s.at == d.at))
            })
        });
        if let Some(o) = other {
            let place = if o.symbol_id == sv.symbol_id {
                format!("at line {} of this same symbol", o.line)
            } else {
                format!("by `{}` in `{}` (line {})", o.display_name, o.path, o.line)
            };
            out.push(diag(
                &sv.symbol_id,
                line_of(&sv.body, d.at),
                format!("duplicate block address `{}`: also declared {place}", d.address),
                "rename one of the blocks (and its references) or delete the duplicate; every address must be unique within its module",
            ));
        }
    }
    out
}

fn unresolved_diags(
    sv: &SymbolVersion,
    p: &Parsed,
    index: &BTreeMap<String, Vec<DefSite>>,
    vacated: &BTreeSet<String>,
    full: bool,
    dir: &str,
) -> Vec<Diagnostic> {
    let base = baseline(sv);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for site in references(&sv.body, p) {
        let r = &site.reference;
        let address = r.address();
        let removed = vacated.contains(&address);
        if index.contains_key(&address)
            || base.contains(&r.display())
            || !(full || removed)
            || !seen.insert(r.clone())
        {
            continue;
        }
        let why = if removed {
            " (its declaration was deleted in this transaction)"
        } else {
            ""
        };
        out.push(diag(
            &sv.symbol_id,
            line_of(&sv.body, site.at),
            format!(
                "unresolved reference `{}`: no {} is declared in module `{}`{why}",
                r.display(),
                r.declaration(),
                module_name(dir)
            ),
            "declare it in a `.tf` file of the same module (in the same transaction), or fix the reference",
        ));
    }
    out
}

/// Configuration of the opt-in external validator (see [`VALIDATE_ENV`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidateHook {
    /// Candidate binaries, tried in order; empty disables the hook.
    pub binaries: Vec<String>,
    /// Timeout of each command in milliseconds.
    pub timeout_ms: u64,
    /// Fail the commit when no candidate can run (or `init` / the output fails).
    pub required: bool,
}

impl Default for ValidateHook {
    fn default() -> Self {
        Self::disabled()
    }
}

impl ValidateHook {
    /// The hook switched off (the default).
    pub fn disabled() -> Self {
        Self {
            binaries: Vec::new(),
            timeout_ms: DEFAULT_VALIDATE_TIMEOUT_MS,
            required: false,
        }
    }

    /// Configuration from [`VALIDATE_ENV`] / [`VALIDATE_TIMEOUT_ENV`].
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Configuration from an environment lookup function.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let raw = get(VALIDATE_ENV).unwrap_or_default();
        let value = raw.trim();
        let auto = || vec!["tofu".to_string(), "terraform".to_string()];
        let (binaries, required) = match value.to_ascii_lowercase().as_str() {
            "" | "0" | "off" | "false" | "no" => (Vec::new(), false),
            "1" | "on" | "true" | "yes" | "auto" => (auto(), false),
            "require" | "required" | "strict" => (auto(), true),
            _ => match value.strip_prefix("require:") {
                Some(bin) if !bin.trim().is_empty() => (vec![bin.trim().to_string()], true),
                _ => (vec![value.to_string()], false),
            },
        };
        let timeout_ms = get(VALIDATE_TIMEOUT_ENV)
            .and_then(|t| t.trim().parse::<u64>().ok())
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_VALIDATE_TIMEOUT_MS);
        Self {
            binaries,
            timeout_ms,
            required,
        }
    }

    /// Whether the hook runs at all.
    pub fn is_enabled(&self) -> bool {
        !self.binaries.is_empty()
    }
}

/// One projected module file and the 1-based line span `[start, end)` of each member.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HookFile {
    name: String,
    text: String,
    spans: Vec<(SymbolId, u32, u32)>,
}

fn project(files: &ModuleFiles<'_>) -> Vec<HookFile> {
    files
        .iter()
        .map(|(path, mems)| {
            let mut text = String::new();
            let mut spans = Vec::new();
            let mut line = 1u32;
            for sv in mems {
                let start = line;
                text.push_str(&sv.body);
                let mut nl = u32::try_from(sv.body.matches('\n').count()).unwrap_or(u32::MAX);
                if !sv.body.is_empty() && !sv.body.ends_with('\n') {
                    text.push('\n');
                    nl = nl.saturating_add(1);
                }
                line = line.saturating_add(nl);
                spans.push((sv.symbol_id.clone(), start, line.max(start + 1)));
            }
            HookFile {
                name: file_name(path).to_string(),
                text,
                spans,
            }
        })
        .collect()
}

/// One error diagnostic of `validate -json`: `(summary, detail, file name, start line)`.
type ToolDiag = (String, String, Option<String>, Option<u32>);

/// Error diagnostics of `validate -json` output (`None` when it is not a JSON verdict).
fn parse_validate_json(out: &str) -> Option<Vec<ToolDiag>> {
    let v: serde_json::Value = serde_json::from_str(out.trim()).ok()?;
    let diags = v.get("diagnostics")?.as_array()?;
    Some(
        diags
            .iter()
            .filter(|d| d.get("severity").and_then(serde_json::Value::as_str) == Some("error"))
            .map(|d| {
                let s = |k: &str| {
                    d.get(k)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                let range = d.get("range");
                let file = range
                    .and_then(|r| r.get("filename"))
                    .and_then(serde_json::Value::as_str)
                    .map(|f| file_name(f).to_string());
                let line = range
                    .and_then(|r| r.get("start"))
                    .and_then(|r| r.get("line"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|l| u32::try_from(l).ok());
                (s("summary"), s("detail"), file, line)
            })
            .collect(),
    )
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch_dir() -> io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "sace-hcl-validate-{}-{}",
        std::process::id(),
        SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(dir.join("module"))?;
    Ok(dir)
}

/// Run `bin args` in `cwd` with output captured to files in `scratch` (no pipe deadlocks) and a
/// timeout that kills the child process tree, including provider plugins.
fn run_cmd(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    scratch: &Path,
    timeout_ms: u64,
) -> io::Result<(ExitStatus, String, String)> {
    let out_p = scratch.join("stdout.txt");
    let err_p = scratch.join("stderr.txt");
    let mut command = Command::new(bin);
    command
        .args(args)
        .current_dir(cwd)
        .env("TF_IN_AUTOMATION", "1")
        .env("TF_INPUT", "0")
        .stdout(fs::File::create(&out_p)?)
        .stderr(fs::File::create(&err_p)?);
    let exit = spawn_bounded(&mut command, Duration::from_millis(timeout_ms))?;
    if exit.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("timed out after {timeout_ms} ms"),
        ));
    }
    Ok((
        exit.status,
        fs::read_to_string(&out_p).unwrap_or_default(),
        fs::read_to_string(&err_p).unwrap_or_default(),
    ))
}

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" | ")
}

/// Outcome of one hook run.
enum HookOutcome {
    /// The validator ran; its error diagnostics.
    Ran(Vec<Diagnostic>),
    /// The validator could not produce a verdict (not installed, `init` failed, ...).
    Unavailable(String),
}

fn run_hook(
    hook: &ValidateHook,
    files: &ModuleFiles<'_>,
    fallback: &SymbolId,
    dir: &str,
) -> Vec<Diagnostic> {
    let projected = project(files);
    let outcome = match scratch_dir() {
        Ok(scratch) => {
            let outcome = run_hook_in(hook, &projected, &scratch, fallback);
            let _ = fs::remove_dir_all(&scratch);
            outcome
        }
        Err(e) => HookOutcome::Unavailable(format!("could not create a scratch directory: {e}")),
    };
    match outcome {
        HookOutcome::Ran(diags) => diags,
        HookOutcome::Unavailable(why) if hook.required => vec![diag(
            fallback,
            1,
            format!(
                "external validation of module `{}` is required ({VALIDATE_ENV}) but could not run: {why}",
                module_name(dir)
            ),
            "install `tofu` / `terraform` (or fix `init`), or relax the hook to SACE_HCL_VALIDATE=auto",
        )],
        HookOutcome::Unavailable(_) => Vec::new(),
    }
}

fn run_hook_in(
    hook: &ValidateHook,
    projected: &[HookFile],
    scratch: &Path,
    fallback: &SymbolId,
) -> HookOutcome {
    let module = scratch.join("module");
    for f in projected {
        if let Err(e) = fs::write(module.join(&f.name), &f.text) {
            return HookOutcome::Unavailable(format!("could not write `{}`: {e}", f.name));
        }
    }
    let init = ["init", "-backend=false", "-input=false", "-no-color"];
    let validate = ["validate", "-json", "-no-color"];
    for bin in &hook.binaries {
        let tool = Path::new(bin)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or(bin);
        match run_cmd(bin, &init, &module, scratch, hook.timeout_ms) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return HookOutcome::Unavailable(format!("`{bin} init` could not run: {e}")),
            Ok((st, _, err)) if !st.success() => {
                return HookOutcome::Unavailable(format!(
                    "`{bin} init -backend=false` failed: {}",
                    tail(&err)
                ));
            }
            Ok(_) => {}
        }
        let (stdout, stderr) = match run_cmd(bin, &validate, &module, scratch, hook.timeout_ms) {
            Ok((_, out, err)) => (out, err),
            Err(e) => {
                return HookOutcome::Unavailable(format!("`{bin} validate` could not run: {e}"));
            }
        };
        let Some(found) = parse_validate_json(&stdout) else {
            return HookOutcome::Unavailable(format!(
                "`{bin} validate -json` printed no JSON verdict: {}",
                tail(&stderr)
            ));
        };
        return HookOutcome::Ran(
            found
                .into_iter()
                .map(|(summary, detail, file, line)| {
                    let at = file
                        .as_deref()
                        .and_then(|f| projected.iter().find(|p| p.name == f))
                        .zip(line)
                        .and_then(|(p, l)| {
                            p.spans
                                .iter()
                                .find(|(_, s, e)| *s <= l && l < *e)
                                .map(|(sid, s, _)| (sid.clone(), l - s + 1))
                        });
                    let (sid, rel) = at.unwrap_or_else(|| (fallback.clone(), 1));
                    let detail = detail.trim();
                    let message = if detail.is_empty() {
                        format!("{tool} validate: {summary}")
                    } else {
                        format!("{tool} validate: {summary}: {detail}")
                    };
                    diag(
                        &sid,
                        rel,
                        message,
                        "fix the configuration so `validate` passes (the hook is opt-in via SACE_HCL_VALIDATE)",
                    )
                })
                .collect(),
        );
    }
    HookOutcome::Unavailable(format!(
        "none of {} is installed",
        hook.binaries
            .iter()
            .map(|b| format!("`{b}`"))
            .collect::<Vec<_>>()
            .join(" / ")
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        Ref, UNRESOLVED_PREFIX, VALIDATE_ENV, VALIDATE_TIMEOUT_ENV, ValidateHook, definitions,
        is_hcl_path, is_module_path, is_override_path, lex, line_of, module_dir, parse,
        parse_validate_json, references, unresolved_in_module, validate_with,
    };
    use sace_model::{Container, DependencyEdge, Diagnostic, EdgeKind, Snapshot, SymbolVersion};
    use std::collections::BTreeSet;

    #[cfg(unix)]
    #[test]
    fn timed_out_validator_cannot_leave_a_plugin_running() {
        use super::{run_cmd, scratch_dir};
        use std::io;
        use std::time::Duration;

        let scratch = scratch_dir().expect("scratch directory");
        let result = run_cmd(
            "sh",
            &["-c", "(sleep 1; touch leaked) & echo ready > started; wait"],
            &scratch,
            &scratch,
            400,
        );
        let started = scratch.join("started").is_file();
        std::thread::sleep(Duration::from_secs(1));
        let leaked = scratch.join("leaked").exists();
        std::fs::remove_dir_all(scratch).expect("remove scratch directory");
        assert_eq!(
            result.expect_err("validator should time out").kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started);
        assert!(!leaked);
    }

    const MAIN: &str = r#"terraform {
  required_version = ">= 1.6"
  required_providers {
    aws = { source = "hashicorp/aws", version = "~> 5.0" }
  }
  backend "s3" {}
}

provider "aws" {
  region = var.region
}

provider "aws" {
  alias  = "east"
  region = "us-east-1"
}

/* Inputs. */
variable "region" {
  type    = string
  default = "us-west-2"
  validation {
    condition     = can(regex("^[a-z]+-[a-z]+-[0-9]$", var.region))
    error_message = "Bad region: ${var.region}."
  }
}

variable "rules" {
  type = map(object({
    port = number
    cidr = optional(list(string), ["0.0.0.0/0"])
  }))
  default = {}
}

locals {
  name   = "app-${var.region}" # trailing comment
  tags   = merge({ Name = local.name }, { "Env" = "prod" })
  ports  = [for k, r in var.rules : r.port if r.port > 0]
  lookup = { for k, v in var.rules : k => v.cidr... }
  doc    = <<-EOT
    Region: ${var.region}
    %{ for p in local.ports ~}
    port ${p}
    %{ endfor ~}
    Literal: $${not_a_ref.value}
  EOT
  arn    = provider::aws::arn_parse("arn:aws:iam::123:role/x").account_id
  neg    = -1.5e3 * 2
}

data "aws_ami" "base" {
  most_recent = true
  owners      = ["amazon"]
}

resource "aws_security_group" "web" {
  name = local.name
  dynamic "ingress" {
    for_each = var.rules
    iterator = rule_item
    content {
      from_port   = rule_item.value.port
      cidr_blocks = ingress.value.cidr
    }
  }
}

resource "aws_instance" "web" {
  count                  = 2
  ami                    = data.aws_ami.base.id
  vpc_security_group_ids = [aws_security_group.web.id]
  provider               = aws.east
  tags                   = local.tags
  lifecycle {
    ignore_changes       = [metadata_options.http_tokens, tags]
    replace_triggered_by = [aws_security_group.web.id]
  }
}

module "network" {
  source    = "./modules/network"
  providers = { aws = aws.east }
  name      = local.name
}

output "ip" {
  value = aws_instance.web[0].private_ip
}

output "vpc" { value = module.network.vpc_id }

moved {
  from = aws_instance.old
  to   = aws_instance.web
}

check "health" {
  data "http" "probe" {
    url = "https://${aws_instance.web[0].public_dns}"
  }
  assert {
    condition     = data.http.probe.status_code == 200
    error_message = "unhealthy"
  }
}
"#;

    /// One snapshot: `files` are `(path, member bodies)`; ids are `s<file>_<member>`.
    fn snapshot(files: &[(&str, &[&str])]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (fi, (path, bodies)) in files.iter().enumerate() {
            let cid = format!("ctr_{fi}");
            let mut ctr = Container::new(cid.clone(), "hcl", "module", *path, true);
            for (mi, body) in bodies.iter().enumerate() {
                let sid = format!("s{fi}_{mi}");
                let mut sv = SymbolVersion {
                    symbol_id: sid.clone(),
                    alive: true,
                    language: "hcl".into(),
                    kind: "block".into(),
                    display_name: format!("block{fi}_{mi}"),
                    namespace: String::new(),
                    container_id: cid.clone(),
                    parent_id: None,
                    visibility: "public".into(),
                    body: (*body).to_string(),
                    doc: String::new(),
                    contract: sace_model::Contract::new("hcl", ""),
                    refs: BTreeSet::new(),
                    order_rank: u64::try_from(mi + 1).unwrap() * 1024,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: None,
                };
                sv.rehash();
                ctr.members.push(sid.clone());
                snap.symbols.insert(sid, sv);
            }
            ctr.rehash();
            snap.containers.insert(cid, ctr);
        }
        snap
    }

    fn ids(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn check(snap: &Snapshot, list: &[&str]) -> Vec<Diagnostic> {
        validate_with(snap, &ids(list), &ValidateHook::disabled())
    }

    fn syntax_error(src: &str) -> (u32, String) {
        let p = parse(src);
        let e = p
            .errors
            .first()
            .unwrap_or_else(|| panic!("no error in {src:?}"));
        (line_of(src, e.at), e.message.clone())
    }

    #[test]
    fn paths_and_modules() {
        assert!(is_hcl_path("infra/main.tf"));
        assert!(is_hcl_path("prod.tfvars"));
        assert!(is_hcl_path("x/main.tofu"));
        assert!(is_hcl_path("tests/a.tftest.hcl"));
        assert!(!is_hcl_path("main.tf.json"));
        assert!(!is_hcl_path(".tf"));
        assert!(is_module_path("a/b.TF"));
        assert!(!is_module_path("a/b.tfvars"));
        assert!(is_override_path("a/override.tf"));
        assert!(is_override_path("a/dns_override.tofu"));
        assert!(!is_override_path("a/overrides.tf"));
        assert_eq!(module_dir("infra/net/main.tf"), "infra/net");
        assert_eq!(module_dir("main.tf"), "");
    }

    #[test]
    fn realistic_module_is_valid_hcl() {
        let p = parse(MAIN);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(p.lexed.interps.len() >= 6, "{}", p.lexed.interps.len());
    }

    #[test]
    fn definitions_cover_every_addressable_block() {
        let p = parse(MAIN);
        let defs: BTreeSet<String> = definitions(MAIN, &p)
            .into_iter()
            .map(|d| d.address)
            .collect();
        for want in [
            "provider.aws",
            "provider.aws.east",
            "variable.region",
            "variable.rules",
            "local.name",
            "local.tags",
            "local.doc",
            "data.aws_ami.base",
            "resource.aws_security_group.web",
            "resource.aws_instance.web",
            "module.network",
            "output.ip",
            "output.vpc",
            "data.http.probe",
        ] {
            assert!(defs.contains(want), "missing {want}: {defs:?}");
        }
        assert!(!defs.iter().any(|d| d.starts_with("terraform")));
        let nested = definitions(MAIN, &p)
            .into_iter()
            .find(|d| d.address == "data.http.probe")
            .unwrap();
        assert!(nested.nested);
    }

    #[test]
    fn references_skip_iterators_moved_and_non_reference_attributes() {
        let p = parse(MAIN);
        let refs: BTreeSet<String> = references(MAIN, &p)
            .into_iter()
            .map(|r| r.reference.display())
            .collect();
        for want in [
            "var.region",
            "var.rules",
            "local.name",
            "local.tags",
            "local.ports",
            "data.aws_ami.base",
            "aws_security_group.web",
            "aws_instance.web",
            "module.network",
            "data.http.probe",
        ] {
            assert!(refs.contains(want), "missing {want}: {refs:?}");
        }
        for not in [
            "aws_instance.old",
            "metadata_options.http_tokens",
            "rule_item.value",
            "ingress.value",
            "not_a_ref.value",
            "aws.east",
        ] {
            assert!(!refs.contains(not), "unexpected {not}: {refs:?}");
        }
        assert!(
            !refs
                .iter()
                .any(|r| r.starts_with("r.") || r.starts_with("v."))
        );
    }

    #[test]
    fn syntax_errors_are_anchored_to_their_line() {
        let cases: &[(&str, u32, &str)] = &[
            ("a = \"open\nb = 1\n", 1, "unterminated string"),
            (
                "x = 1\nresource \"a\" \"b\" {\n  c = 1\n",
                2,
                "never closed",
            ),
            ("x = [1,\n  2)\n", 2, "mismatched `)`"),
            ("x = (1\n", 1, "never closed"),
            ("a = 1\nb =\n", 2, "has no value"),
            ("block {\n  a = 1\n  a = 2\n}\n", 3, "more than once"),
            ("a = 1\n}\n", 2, "unexpected `}`"),
            ("a {} b = 1\n", 1, "closing `}`"),
            ("a = 1;\n", 1, "unexpected character `;`"),
            ("a = 1 2\n", 1, "expected an operator"),
            ("\n\nbare\n", 3, "neither an attribute"),
            ("r \"x\" = 1\n", 1, "expected `=` or `{`"),
            ("x = <<EOT\nhello\n", 1, "heredoc `<<EOT` is never closed"),
            ("x = <<EOT oops\nEOT\n", 1, "malformed heredoc"),
            ("x = \"${var.a\n", 1, "interpolation is never closed"),
            ("x = \"${var.a\"\n", 1, "unterminated string"),
            ("/* open\n\na = 1\n", 1, "block comment"),
            ("res \"${x}\" {\n}\n", 1, "labels cannot contain"),
            (
                "a = \"${ (1 }\"\n",
                1,
                "`(` opened at line 1 is never closed",
            ),
            ("a = \"${ [1 ) }\"\n", 1, "mismatched `)`"),
        ];
        for (src, line, msg) in cases {
            let (got_line, got) = syntax_error(src);
            assert!(got.contains(msg), "{src:?}: {got}");
            assert_eq!(got_line, *line, "{src:?}: {got}");
        }
    }

    #[test]
    fn valid_edge_syntax_is_accepted() {
        for src in [
            "",
            "# only a comment\n",
            "a = 1\n",
            "a = 1",
            "b { c = 1 }\n",
            "b {}\n",
            "x = {\n  a = 1\n  b = [\n    1,\n    2,\n  ]\n}\n",
            "x = a ? b : c\n",
            "x = jsonencode(<<EOT\n{\"a\": 1}\nEOT\n)\n",
            "x = \"a\\\"b${\"q\"}\"\n",
            "x = \"${~ var.a ~}\"\n",
            "x = \"%%{ not a directive } $${nor.this}\"\n",
            "x = \"héllo\"\nnaïve = 1\n",
            "x = [for s in var.l : upper(s)]\r\n",
            "x = { for k, v in var.m : k => v... if v != null }\n",
        ] {
            let p = parse(src);
            assert!(p.errors.is_empty(), "{src:?}: {:?}", p.errors);
        }
    }

    #[test]
    fn hostile_input_never_overflows() {
        let deep_blocks = "a {\n".repeat(10_000);
        assert!(!parse(&deep_blocks).errors.is_empty());
        let deep_expr = format!("x = {}\n", "[".repeat(100_000));
        assert!(!parse(&deep_expr).errors.is_empty());
        let deep_tpl = format!("x = {}\n", "\"${".repeat(10_000));
        assert!(!parse(&deep_tpl).errors.is_empty());
        let garbage: String = (0u8..=255).map(char::from).collect();
        let _ = parse(&garbage);
        assert!(lex("x = \"\\").errors.len() == 1);
        let _ = parse("<<");
        let _ = parse("<<-\n");
        let _ = parse("x = 1e+\n");
    }

    #[test]
    fn syntax_error_fails_commit_on_the_exact_symbol_and_line() {
        let snap = snapshot(&[(
            "infra/main.tf",
            &[
                "variable \"a\" {}\n",
                "\nresource \"null_resource\" \"x\" {\n  triggers = { a = var.a\n}\n",
            ],
        )]);
        let d = check(&snap, &["s0_1"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].symbol_id, "s0_1");
        assert!(d[0].message.contains("never closed"), "{}", d[0].message);
        assert_eq!(d[0].line, 2, "{d:?}");
        assert!(check(&snap, &["s0_0"]).is_empty());
    }

    #[test]
    fn tfvars_and_hcl_files_get_syntax_checks_only() {
        let snap = snapshot(&[
            ("env/prod.tfvars", &["region = var.missing\n", "x = [\n"]),
            (
                "tests/a.tftest.hcl",
                &["run \"r\" {\n  assert {\n    condition = output.x == run.y.z\n  }\n}\n"],
            ),
            ("README.md", &["# not hcl {{{\n"]),
        ]);
        assert!(check(&snap, &["s0_0", "s1_0", "s2_0"]).is_empty());
        let d = check(&snap, &["s0_1"]);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].symbol_id, "s0_1");
    }

    #[test]
    fn tfvars_keys_assigned_twice_in_one_file_fail() {
        let snap = snapshot(&[
            (
                "env/prod.tfvars",
                &[
                    "region = \"a\"\n",
                    "\n# again\nregion = \"b\"\n",
                    "zone = 1\n",
                ],
            ),
            ("env/dev.tfvars", &["region = \"c\"\n"]),
        ]);
        let d = check(&snap, &["s0_1"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!((d[0].symbol_id.as_str(), d[0].line), ("s0_1", 3));
        assert!(d[0].message.contains("`region`"), "{}", d[0].message);
        assert!(check(&snap, &["s0_2", "s1_0"]).is_empty());
    }

    #[test]
    fn duplicate_addresses_across_files_of_one_module_fail() {
        let web = "resource \"aws_instance\" \"web\" {\n  ami = \"x\"\n}\n";
        let snap = snapshot(&[
            ("infra/a.tf", &[web, "variable \"v\" {}\n"]),
            ("infra/b.tf", &["\n# again\n", web]),
            ("other/c.tf", &[web, "variable \"v\" {}\n"]),
        ]);
        let d = check(&snap, &["s1_1"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(
            d[0].message
                .contains("duplicate block address `resource.aws_instance.web`")
        );
        assert!(d[0].message.contains("infra/a.tf"), "{}", d[0].message);
        assert_eq!(d[0].line, 1);
        // Another module may reuse the same addresses.
        assert!(check(&snap, &["s2_0", "s2_1"]).is_empty());
    }

    #[test]
    fn every_duplicate_kind_is_detected() {
        let cases: &[(&str, &str)] = &[
            ("data \"aws_ami\" \"a\" {}\n", "data.aws_ami.a"),
            ("variable \"v\" {}\n", "variable.v"),
            ("output \"o\" { value = 1 }\n", "output.o"),
            ("module \"m\" { source = \"./m\" }\n", "module.m"),
            ("locals {\n  k = 1\n}\n", "local.k"),
            ("provider \"aws\" {}\n", "provider.aws"),
            ("provider \"aws\" {\n  alias = \"e\"\n}\n", "provider.aws.e"),
            (
                "ephemeral \"random_password\" \"p\" {}\n",
                "ephemeral.random_password.p",
            ),
        ];
        for (body, addr) in cases {
            let snap = snapshot(&[("m/a.tf", &[body]), ("m/b.tf", &[body])]);
            let d = check(&snap, &["s1_0"]);
            assert_eq!(d.len(), 1, "{addr}: {d:?}");
            assert!(
                d[0].message.contains(&format!("`{addr}`")),
                "{}",
                d[0].message
            );
        }
        // Distinct aliases and `terraform` blocks are not duplicates.
        let snap = snapshot(&[(
            "m/a.tf",
            &[
                "provider \"aws\" {}\n",
                "provider \"aws\" {\n  alias = \"e\"\n}\n",
                "terraform {}\n",
                "terraform {}\n",
            ],
        )]);
        assert!(check(&snap, &["s0_0", "s0_1", "s0_2", "s0_3"]).is_empty());
    }

    #[test]
    fn duplicate_local_keys_across_locals_blocks_and_within_one_symbol() {
        let snap = snapshot(&[(
            "m/main.tf",
            &[
                "locals {\n  a = 1\n  b = 2\n}\n",
                "\nlocals {\n  b = 3\n}\n",
                "variable \"x\" {}\nvariable \"x\" {}\n",
            ],
        )]);
        let d = check(&snap, &["s0_1"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.contains("`local.b`"));
        assert_eq!(d[0].line, 3);
        let d = check(&snap, &["s0_2"]);
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(
            d.iter()
                .any(|x| x.line == 2 && x.message.contains("this same symbol"))
        );
    }

    #[test]
    fn override_files_and_tofu_shadowed_files_are_not_duplicates() {
        let body = "resource \"aws_instance\" \"web\" {}\n";
        let snap = snapshot(&[
            ("m/main.tf", &[body]),
            ("m/override.tf", &[body]),
            ("m/web_override.tf", &[body]),
            ("n/main.tf", &[body]),
            ("n/main.tofu", &[body]),
        ]);
        assert!(check(&snap, &["s0_0", "s1_0", "s2_0"]).is_empty());
        assert!(check(&snap, &["s4_0"]).is_empty());
    }

    #[test]
    fn unresolved_references_fail_and_resolve_across_files() {
        let snap = snapshot(&[
            ("m/variables.tf", &["variable \"region\" {}\n"]),
            (
                "m/main.tf",
                &[
                    "locals {\n  r = var.region\n}\n",
                    "resource \"aws_instance\" \"a\" {\n  ami  = data.aws_ami.x.id\n  zone = var.zone\n  name = local.nope\n  subnet = aws_subnet.s.id\n  mod = module.net.id\n  e = ephemeral.random_password.p.result\n  ok = local.r\n}\n",
                ],
            ),
        ]);
        assert!(check(&snap, &["s1_0"]).is_empty());
        let d = check(&snap, &["s1_1"]);
        let msgs: Vec<&str> = d.iter().map(|x| x.message.as_str()).collect();
        assert_eq!(d.len(), 6, "{msgs:#?}");
        for (want, line) in [
            ("`data.aws_ami.x`", 2),
            ("`var.zone`", 3),
            ("`local.nope`", 4),
            ("`aws_subnet.s`", 5),
            ("`module.net`", 6),
            ("`ephemeral.random_password.p`", 7),
        ] {
            let hit = d.iter().find(|x| x.message.contains(want)).unwrap();
            assert_eq!(hit.line, line, "{want}");
            assert_eq!(hit.symbol_id, "s1_1");
            assert!(hit.message.contains("module `m`"), "{}", hit.message);
        }
    }

    #[test]
    fn baseline_tolerates_recorded_refs_but_not_new_breakage() {
        let mut snap = snapshot(&[(
            "main.tf",
            &["output \"o\" {\n  value = [var.external, var.fresh]\n}\n"],
        )]);
        let sv = snap.symbols.get_mut("s0_0").unwrap();
        sv.refs.insert(DependencyEdge {
            to: format!("{UNRESOLVED_PREFIX}var.external"),
            kind: EdgeKind::Unresolved,
        });
        let d = check(&snap, &["s0_0"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.contains("`var.fresh`"));
        assert!(d[0].message.contains("module `.`"));
        let sv = snap.symbols.get_mut("s0_0").unwrap();
        sv.refs.insert(DependencyEdge {
            to: "var.fresh".into(),
            kind: EdgeKind::Unresolved,
        });
        assert!(check(&snap, &["s0_0"]).is_empty());
    }

    #[test]
    fn deleting_a_declaration_breaks_untouched_users() {
        let mut snap = snapshot(&[
            ("m/vars.tf", &["variable \"a\" {}\n", "variable \"b\" {}\n"]),
            (
                "m/main.tf",
                &[
                    "output \"x\" {\n  value = var.a\n}\n",
                    "output \"y\" {\n  value = var.b\n}\n",
                    "output \"z\" {\n  value = var.legacy\n}\n",
                ],
            ),
        ]);
        snap.symbols.get_mut("s0_0").unwrap().alive = false;
        let d = check(&snap, &["s0_0"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].symbol_id, "s1_0");
        assert_eq!(d[0].line, 2);
        assert!(d[0].message.contains("deleted in this transaction"));
        // Re-declaring it elsewhere in the same transaction resolves it.
        let mut snap2 = snap.clone();
        snap2.symbols.get_mut("s0_1").unwrap().body =
            "variable \"b\" {}\nvariable \"a\" {}\n".into();
        assert!(check(&snap2, &["s0_0", "s0_1"]).is_empty());
    }

    #[test]
    fn dependents_of_a_rewritten_symbol_are_rechecked() {
        let mut snap = snapshot(&[(
            "m/main.tf",
            &[
                "variable \"renamed\" {}\n",
                "output \"x\" {\n  value = var.a\n}\n",
            ],
        )]);
        snap.symbols
            .get_mut("s0_1")
            .unwrap()
            .refs
            .insert(DependencyEdge {
                to: "s0_0".into(),
                kind: EdgeKind::References,
            });
        let d = check(&snap, &["s0_0"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].symbol_id, "s0_1");
        assert!(d[0].message.contains("`var.a`"));
    }

    #[test]
    fn syntax_errors_suppress_module_checks() {
        let snap = snapshot(&[(
            "m/main.tf",
            &[
                "output \"x\" {\n  value = var.nope\n",
                "variable \"v\" {}\n",
            ],
        )]);
        let d = check(&snap, &["s0_0", "s0_1"]);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.starts_with("HCL syntax error"));
    }

    #[test]
    fn unresolved_in_module_lists_import_baseline() {
        let snap = snapshot(&[(
            "m/main.tf",
            &[
                "variable \"a\" {}\n",
                "output \"x\" {\n  value = [var.a, var.b, var.b, aws_vpc.main.id]\n}\n",
            ],
        )]);
        let sv = snap.symbols.get("s0_1").unwrap();
        let got = unresolved_in_module(&snap, sv);
        assert_eq!(
            got,
            vec![
                Ref::Var("b".into()),
                Ref::Resource("aws_vpc".into(), "main".into())
            ]
        );
        assert_eq!(got[1].baseline_key(), "hcl-unresolved:aws_vpc.main");
    }

    #[test]
    fn hook_config_parsing() {
        let env = |v: &'static str| {
            ValidateHook::from_lookup(move |k| (k == VALIDATE_ENV).then(|| v.to_string()))
        };
        assert!(!ValidateHook::from_lookup(|_| None).is_enabled());
        assert!(!env("0").is_enabled());
        assert!(!env(" off ").is_enabled());
        let auto = env("auto");
        assert_eq!(auto.binaries, vec!["tofu", "terraform"]);
        assert!(!auto.required);
        assert!(env("require").required);
        let custom = env("/opt/tf/terraform");
        assert_eq!(custom.binaries, vec!["/opt/tf/terraform"]);
        assert!(!custom.required);
        let req = env("require:tofu");
        assert_eq!(
            (req.binaries.clone(), req.required),
            (vec!["tofu".to_string()], true)
        );
        let t =
            ValidateHook::from_lookup(|k| (k == VALIDATE_TIMEOUT_ENV).then(|| "1500".to_string()));
        assert_eq!(t.timeout_ms, 1500);
    }

    #[test]
    fn validate_json_errors_are_extracted() {
        let out = r#"{"format_version":"1.0","valid":false,"error_count":1,"warning_count":1,"diagnostics":[
            {"severity":"warning","summary":"w","detail":""},
            {"severity":"error","summary":"Unsupported argument","detail":"An argument named \"amix\" is not expected here.","range":{"filename":"main.tf","start":{"line":5,"column":3}}}]}"#;
        let got = parse_validate_json(out).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Unsupported argument");
        assert_eq!(got[0].2.as_deref(), Some("main.tf"));
        assert_eq!(got[0].3, Some(5));
        assert!(parse_validate_json("Error: not json").is_none());
    }

    #[test]
    fn hook_missing_binary_is_skipped_unless_required() {
        let snap = snapshot(&[("m/main.tf", &["variable \"a\" {}\n"])]);
        let missing = ValidateHook {
            binaries: vec!["sace-definitely-not-installed-terraform".into()],
            timeout_ms: 5_000,
            required: false,
        };
        assert!(validate_with(&snap, &ids(&["s0_0"]), &missing).is_empty());
        let required = ValidateHook {
            required: true,
            ..missing
        };
        let d = validate_with(&snap, &ids(&["s0_0"]), &required);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.contains("could not run"), "{}", d[0].message);
    }

    #[cfg(unix)]
    #[test]
    fn hook_maps_validator_errors_to_symbols() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sace-hcl-fake-tf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("terraform");
        std::fs::write(
            &bin,
            "#!/bin/sh\nif [ \"$1\" = init ]; then exit 0; fi\n[ -f main.tf ] || exit 3\nprintf '%s' '{\"valid\":false,\"diagnostics\":[{\"severity\":\"error\",\"summary\":\"Unsupported argument\",\"detail\":\"amix\",\"range\":{\"filename\":\"main.tf\",\"start\":{\"line\":4}}},{\"severity\":\"error\",\"summary\":\"Global\",\"detail\":\"\"}]}'\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let snap = snapshot(&[(
            "m/main.tf",
            &[
                "variable \"a\" {}\n\n",
                "resource \"aws_instance\" \"x\" {\n  amix = var.a\n}",
            ],
        )]);
        let hook = ValidateHook {
            binaries: vec![
                "sace-definitely-not-installed-tofu".into(),
                bin.display().to_string(),
            ],
            timeout_ms: 20_000,
            required: false,
        };
        let d = validate_with(&snap, &ids(&["s0_1"]), &hook);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(d[0].symbol_id, "s0_1");
        assert_eq!(d[0].line, 2, "{d:?}");
        assert_eq!(
            d[0].message,
            "terraform validate: Unsupported argument: amix"
        );
        assert_eq!((d[1].symbol_id.as_str(), d[1].line), ("s0_1", 1));
    }
}
