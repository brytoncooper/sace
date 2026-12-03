//! # `sace-adapter-text` — built-in pure-Rust generic text / passthrough adapter
//!
//! Opt-in (`--adapter text=builtin` or `text=builtin:<pattern>,...`) home for plain-text files
//! no dedicated adapter owns: notes, templates, Nix / NSIS scripts, INI-style configs, CSV data.
//! Each selected file becomes ONE container holding ONE whole-file `document` symbol whose body
//! is the file's exact bytes (BOM, CRLF and a missing final newline included), so text files
//! commit and `export_git` atomically alongside code symbols and every untouched file
//! round-trips byte for byte.
//!
//! - Selection: [`DEFAULT_PATTERNS`], or the comma / whitespace separated patterns of
//!   `SACE_TEXT_EXTENSIONS` (replaces the defaults; a leading `+` appends to them). A pattern is
//!   a `.ext` suffix (case-insensitive), an exact file name (`flow.txt`) or a glob
//!   (`templates/*.txt`, `**/ci/*.pipeline`, `*.tmpl`); see [`Pattern`]. `sace-mcp` and
//!   `sace-server` register the adapter as the polyglot router's FALLBACK
//!   (`RouterAdapter::register_fallback`): a file a configured specific adapter (`rust`,
//!   `config`, the Markdown overlay, ...) owns stays with that adapter even when a pattern
//!   also selects it.
//! - Safety: files over [`TextAdapter::MAX_FILE_BYTES`] (8 MiB), non-UTF-8 files and binary
//!   files (any NUL byte) are skipped on import, and [`SKIP_DIRS`] are never descended into.
//! - Validation (fail closed): a text container must sit at a selected path and hold at most one
//!   live symbol; its body must be non-empty, NUL-free and within the size cap. Otherwise the
//!   file would not re-import to the same symbol.
//! - Contract: the constant `text: document` (text has no public face, so body edits never
//!   impact other symbols); `doc`: the first non-blank line (≤ [`DOC_MAX_CHARS`] chars).

pub use pattern::{Pattern, glob_match};
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub mod pattern;

/// Adapter language identifier for `sace-adapter-text`.
pub const LANGUAGE: &str = "text";

/// Environment variable holding custom patterns (see the crate docs).
pub const PATTERNS_ENV: &str = "SACE_TEXT_EXTENSIONS";

/// The `--adapter text=<program>` that selects this in-process adapter (see
/// [`TextAdapter::from_builtin_command`]).
pub const BUILTIN: &str = "builtin";

/// Built-in command for the default fallback route.
pub const CATCH_ALL_BUILTIN: &str = "builtin:**";

/// Patterns selected when no custom ones are configured.
pub const DEFAULT_PATTERNS: [&str; 14] = [
    ".txt",
    ".text",
    ".tmpl",
    ".gotmpl",
    ".tpl",
    ".nix",
    ".nsi",
    ".nsh",
    ".ini",
    ".cfg",
    ".conf",
    ".csv",
    ".tsv",
    ".properties",
];

/// Kind of the single whole-file symbol of a text container.
pub const DOCUMENT_KIND: &str = "document";

/// Display name of the whole-file symbol (path independent, so `create_symbol` and a re-import
/// agree on it).
pub const DOCUMENT_NAME: &str = "(document)";

/// Namespace of the whole-file symbol.
pub const NAMESPACE: &str = "text";

/// Maximum length (in chars) of the `doc` extracted from a body's first non-blank line.
pub const DOC_MAX_CHARS: usize = 120;

/// Directories never descended into by [`TextAdapter::import_repo`].
pub const SKIP_DIRS: [&str; 16] = [
    ".git",
    "target",
    "node_modules",
    "vendor",
    ".lake",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
    ".turbo",
    "coverage",
    ".idea",
];

/// Why a file's bytes cannot be a text symbol body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Larger than the adapter's byte cap.
    TooLarge,
    /// Holds a NUL byte at this offset (binary content).
    Binary(usize),
    /// Not valid UTF-8 (valid up to this offset).
    NotUtf8(usize),
}

/// The generic text / passthrough [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextAdapter {
    patterns: Vec<Pattern>,
    max_file_bytes: u64,
}

impl Default for TextAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl TextAdapter {
    /// Default byte cap: files larger than this are not imported (matches `sace-adapter-config`).
    pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

    /// Adapter selecting [`DEFAULT_PATTERNS`].
    pub fn new() -> Self {
        Self {
            patterns: DEFAULT_PATTERNS
                .iter()
                .filter_map(|p| Pattern::parse(p).ok())
                .collect(),
            max_file_bytes: Self::MAX_FILE_BYTES,
        }
    }

    /// Adapter selecting exactly `specs` (each parsed with [`Pattern::parse`]; duplicates
    /// dropped). Fails on an invalid spec or an empty list.
    pub fn with_patterns<I, S>(specs: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut patterns = Vec::new();
        for spec in specs {
            let p = Pattern::parse(spec.as_ref())?;
            if !patterns.contains(&p) {
                patterns.push(p);
            }
        }
        if patterns.is_empty() {
            return Err("no text patterns given".into());
        }
        Ok(Self {
            patterns,
            max_file_bytes: Self::MAX_FILE_BYTES,
        })
    }

    /// Adapter from a `SACE_TEXT_EXTENSIONS`-style spec: comma / whitespace separated patterns
    /// replacing the defaults, or appended to them when the spec starts with `+`. A blank spec
    /// keeps the defaults.
    pub fn from_spec(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (append, list) = raw
            .strip_prefix('+')
            .map_or((false, raw), |rest| (true, rest));
        let specs: Vec<&str> = list
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        if specs.is_empty() {
            return Ok(Self::new());
        }
        if append {
            Self::with_patterns(DEFAULT_PATTERNS.iter().copied().chain(specs))
        } else {
            Self::with_patterns(specs)
        }
    }

    /// Adapter configured from `SACE_TEXT_EXTENSIONS` ([`Self::from_spec`]); defaults when unset.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(PATTERNS_ENV) {
            Ok(raw) => Self::from_spec(&raw).map_err(|e| format!("{PATTERNS_ENV}=`{raw}`: {e}")),
            Err(std::env::VarError::NotPresent) => Ok(Self::new()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(format!("{PATTERNS_ENV} is not valid UTF-8"))
            }
        }
    }

    /// The built-in adapter an `--adapter text=<program>[,<arg>...]` route selects, or `None` when
    /// the route is a sidecar command (shared by `sace-mcp` and `sace-server`):
    /// - `builtin` (no args): [`Self::from_env`] (`SACE_TEXT_EXTENSIONS`, else the defaults);
    /// - `builtin:<pattern>[,<pattern>...]` (the CLI splits on `,`, so the first pattern rides in
    ///   `program`): [`Self::from_spec`] of exactly that list (`+` first appends to the defaults).
    ///
    /// `Some(Err)` for arguments after a bare `builtin`, an empty list or an invalid pattern.
    pub fn from_builtin_command(program: &str, args: &[String]) -> Option<Result<Self, String>> {
        if program == BUILTIN {
            return Some(if args.is_empty() {
                Self::from_env()
            } else {
                Err(format!(
                    "`{BUILTIN}` takes no arguments; list patterns as `{BUILTIN}:.ext1,.ext2`"
                ))
            });
        }
        let first = program.strip_prefix(BUILTIN)?.strip_prefix(':')?;
        let spec = std::iter::once(first)
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(",");
        Some(if spec.trim_matches([',', '+', ' ']).is_empty() {
            Err(format!(
                "`{BUILTIN}:` needs at least one pattern (e.g. `{BUILTIN}:.lean,.qnt,flake.nix`)"
            ))
        } else {
            Self::from_spec(&spec).map_err(|e| format!("`{program}`: {e}"))
        })
    }

    /// Same adapter with another byte cap (`0` rejects every non-empty file).
    pub fn with_max_file_bytes(mut self, max: u64) -> Self {
        self.max_file_bytes = max;
        self
    }

    /// The active byte cap.
    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes
    }

    /// The active patterns, in configuration order.
    pub fn patterns(&self) -> &[Pattern] {
        &self.patterns
    }

    /// Whether repo-relative `rel` is a file this adapter imports.
    pub fn matches(&self, rel: &str) -> bool {
        let rel = rel.replace('\\', "/");
        let rel = rel.trim_start_matches("./");
        let mut components = rel.split('/').peekable();
        while let Some(component) = components.next() {
            if matches!(component, "" | "." | "..")
                || component.eq_ignore_ascii_case(".git")
                || component.contains('\0')
                || (components.peek().is_some() && SKIP_DIRS.contains(&component))
            {
                return false;
            }
        }
        !Path::new(rel).is_absolute() && self.patterns.iter().any(|p| p.matches(rel))
    }

    /// Check `bytes` against the byte cap, binary (NUL) content and UTF-8.
    pub fn check_bytes(&self, bytes: &[u8]) -> Result<(), Rejection> {
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > self.max_file_bytes {
            return Err(Rejection::TooLarge);
        }
        if let Some(at) = bytes.iter().position(|b| *b == 0) {
            return Err(Rejection::Binary(at));
        }
        std::str::from_utf8(bytes)
            .map(|_| ())
            .map_err(|e| Rejection::NotUtf8(e.valid_up_to()))
    }

    /// `bytes` as a text body, or why it cannot be one.
    pub fn decode(&self, bytes: Vec<u8>) -> Result<String, Rejection> {
        self.check_bytes(&bytes)?;
        String::from_utf8(bytes).map_err(|e| Rejection::NotUtf8(e.utf8_error().valid_up_to()))
    }

    /// `sym_txt_` / `ctr_txt_` id slug of a path: lowercase ASCII alphanumerics, `_` elsewhere.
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

    /// The constant contract of every text symbol.
    pub fn contract() -> Contract {
        Contract::new(LANGUAGE, "text: document")
    }

    /// First non-blank line of `body`, trimmed, at most [`DOC_MAX_CHARS`] chars.
    pub fn doc_of(body: &str) -> String {
        body.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches('\u{feff}').trim())
            .map(|l| l.chars().take(DOC_MAX_CHARS).collect())
            .unwrap_or_default()
    }

    /// Container + (zero or one) member symbol of file `rel` holding `text`, with id slug
    /// `path_slug`. An empty file yields an empty container.
    pub fn build_file(rel: &str, text: &str, path_slug: &str) -> (Container, Vec<SymbolVersion>) {
        let cid = format!("ctr_txt_{path_slug}");
        let mut syms = Vec::new();
        if !text.is_empty() {
            let mut sv = SymbolVersion {
                symbol_id: format!("sym_txt_{path_slug}"),
                alive: true,
                language: LANGUAGE.into(),
                kind: DOCUMENT_KIND.into(),
                display_name: DOCUMENT_NAME.into(),
                namespace: NAMESPACE.into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: Self::doc_of(text),
                body: text.to_string(),
                contract: Self::contract(),
                refs: BTreeSet::new(),
                order_rank: 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(1),
            };
            sv.rehash();
            syms.push(sv);
        }
        let mut ctr = Container::new(cid, LANGUAGE, LANGUAGE, rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// Every selected file under `root` (repo-relative, `/`-separated, sorted), skipping
    /// [`SKIP_DIRS`], symlinks and untracked Git-ignored files.
    pub fn discover(&self, root: &Path) -> Result<Vec<String>, String> {
        if let Some(paths) = git_visible_paths(root) {
            return Ok(paths
                .into_iter()
                .filter(|rel| self.matches(rel))
                .filter(|rel| {
                    std::fs::symlink_metadata(root.join(rel)).is_ok_and(|meta| meta.is_file())
                })
                .collect());
        }
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir)
                .map_err(|e| format!("cannot list `{}`: {e}", dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("cannot list `{}`: {e}", dir.display()))?;
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().to_string();
                if meta.is_dir() {
                    if !SKIP_DIRS.contains(&name.as_str()) {
                        stack.push(path);
                    }
                } else if meta.is_file()
                    && let Ok(rel) = path.strip_prefix(root)
                    && let Some(rel) = rel.to_str()
                {
                    let rel = rel.replace(std::path::MAIN_SEPARATOR, "/");
                    if !rel.contains('\\') && self.matches(&rel) {
                        out.push(rel);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn import_paths(&self, root: &Path, rels: &[String]) -> Result<Snapshot, String> {
        let mut snap = Snapshot::default();
        let mut sorted: Vec<String> = rels
            .iter()
            .map(|r| r.trim_start_matches("./").replace('\\', "/"))
            .filter(|r| self.matches(r))
            .collect();
        sorted.sort();
        sorted.dedup();
        let mut seen = BTreeMap::new();
        for rel in sorted {
            let file = root.join(&rel);
            let Ok(meta) = std::fs::symlink_metadata(&file) else {
                continue;
            };
            if !meta.is_file()
                || meta.len() > self.max_file_bytes
                || Path::new(&rel)
                    .ancestors()
                    .skip(1)
                    .take_while(|parent| !parent.as_os_str().is_empty())
                    .any(|parent| {
                        !std::fs::symlink_metadata(root.join(parent))
                            .is_ok_and(|meta| meta.is_dir())
                    })
            {
                continue;
            }
            if is_case_alias(root, &rel, &mut seen) {
                continue;
            }
            let bytes = std::fs::read(&file).map_err(|e| format!("cannot read `{rel}`: {e}"))?;
            // Binary or non-UTF-8 content cannot round-trip through a `String` body.
            let Ok(text) = self.decode(bytes) else {
                continue;
            };
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            let (ctr, syms) = Self::build_file(&rel, &text, &path_slug);
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        snap.compute_id();
        Ok(snap)
    }

    /// Live members of container `cid` in projection order `(order_rank, symbol_id)`.
    fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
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

    fn line_of(body: &str, offset: usize) -> u32 {
        let before = body.as_bytes().get(..offset).unwrap_or(body.as_bytes());
        // `n` newlines split the prefix into `n + 1` pieces: the 1-based line of `offset`.
        let line = before.split(|b| *b == b'\n').count();
        u32::try_from(line).unwrap_or(u32::MAX)
    }

    fn diag(symbol_id: &str, line: u32, message: String, suggestion: &str) -> Diagnostic {
        Diagnostic {
            symbol_id: symbol_id.to_string(),
            line: line.max(1),
            message,
            suggestion: Some(suggestion.to_string()),
        }
    }

    /// Body-level problems of one symbol (`None` when it is a valid whole-file body).
    fn body_issue(&self, body: &str) -> Option<(u32, String, &'static str)> {
        if body.is_empty() {
            return Some((
                1,
                "empty body: an empty text file re-imports with no symbol".into(),
                "delete_symbol to empty the file, or write some content",
            ));
        }
        match self.check_bytes(body.as_bytes()) {
            Ok(()) => None,
            Err(Rejection::TooLarge) => Some((
                1,
                format!(
                    "body is {} bytes, over the text adapter's {}-byte cap (the file would not re-import)",
                    body.len(),
                    self.max_file_bytes
                ),
                "split the content across several files",
            )),
            Err(Rejection::Binary(at)) => Some((
                Self::line_of(body, at),
                "binary content: body holds a NUL byte (binary files are not imported)".into(),
                "remove the NUL byte; keep binary files out of text containers",
            )),
            // Unreachable for a `&str`, kept for exhaustiveness.
            Err(Rejection::NotUtf8(at)) => Some((
                Self::line_of(body, at),
                "body is not valid UTF-8".into(),
                "re-encode the content as UTF-8",
            )),
        }
    }

    /// Validate one text container: selected path, at most one live symbol, valid body.
    fn validate_container(
        &self,
        snap: &Snapshot,
        cid: &str,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let mems = Self::members(snap, cid);
        let path = snap
            .containers
            .get(cid)
            .map_or(cid, |c| c.path_meta.as_str());
        let mut out = Vec::new();
        if !self.matches(path) {
            let patterns: Vec<String> = self.patterns.iter().map(ToString::to_string).collect();
            for sv in mems.iter().filter(|sv| to_check.contains(&sv.symbol_id)) {
                out.push(Self::diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` is not a file the text adapter imports (patterns: {})",
                        patterns.join(", ")
                    ),
                    "move the container to a matching path or add a pattern to SACE_TEXT_EXTENSIONS",
                ));
            }
        }
        if let Some((first, extra)) = mems.split_first() {
            for sv in extra {
                out.push(Self::diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` already holds whole-file symbol `{}`: a text file is exactly one symbol, so `{}` would merge into it on re-import",
                        first.symbol_id, sv.symbol_id
                    ),
                    "edit the existing document symbol (write_symbol / replace_in_symbol) instead of creating another",
                ));
            }
        }
        for sv in mems.iter().filter(|sv| to_check.contains(&sv.symbol_id)) {
            if let Some((line, message, suggestion)) = self.body_issue(&sv.body) {
                out.push(Self::diag(
                    &sv.symbol_id,
                    line,
                    format!("`{path}`: {message}"),
                    suggestion,
                ));
            }
        }
        out
    }

    fn analyze(symbol: &SymbolVersion) -> SymbolAnalysis {
        SymbolAnalysis {
            refs: BTreeSet::new(),
            contract: Self::contract(),
            doc: Some(Self::doc_of(&symbol.body)),
        }
    }
}

/// List tracked and unignored files in a Git worktree, or fall back to walking a plain directory.
fn git_visible_paths(root: &Path) -> Option<Vec<String>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let (mut paths, skipped) = partition_utf8_paths(&output.stdout);
    if skipped > 0 {
        eprintln!(
            "sace-adapter-text: warning: skipped {skipped} non-UTF-8 paths from git ls-files"
        );
    }
    paths.retain(|path| !path.contains('\\'));
    paths.sort();
    paths.dedup();
    Some(paths)
}

impl LanguageAdapter for TextAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    /// Every write re-validates its whole file; text symbols have no edges.
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    /// Live symbols with a resolved edge to `target` (text symbols themselves have none).
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| {
                sv.refs
                    .iter()
                    .any(|e| &e.to == target && e.kind != EdgeKind::Unresolved)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let containers: BTreeSet<&ContainerId> = to_check
            .iter()
            .filter_map(|sid| overlay_snapshot.symbols.get(sid))
            .filter(|sv| {
                sv.alive
                    && sv.language == LANGUAGE
                    && overlay_snapshot.containers.contains_key(&sv.container_id)
            })
            .map(|sv| &sv.container_id)
            .collect();
        let diags: Vec<Diagnostic> = containers
            .into_iter()
            .flat_map(|cid| self.validate_container(overlay_snapshot, cid, to_check))
            .collect();
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    /// The live member bodies concatenated verbatim (one member for a valid container).
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mems = Self::members(snapshot, container_id);
        let mut text = String::new();
        let mut map = Vec::with_capacity(mems.len());
        for sv in mems {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let a = Self::analyze(symbol);
        Ok((a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(Self::analyze(symbol))
    }

    /// Any non-empty, NUL-free body within the byte cap is one whole-file `document`.
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        if let Some((line, message, _)) = self.body_issue(body) {
            return Ok(ParsedSymbol {
                ok: false,
                syntax_error: Some(SyntaxError { line, message }),
                ..ParsedSymbol::default()
            });
        }
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(DOCUMENT_KIND.into()),
            namespace: Some(NAMESPACE.into()),
            display_name: Some(DOCUMENT_NAME.into()),
            visibility: Some("public".into()),
            contract: Some(Self::contract()),
            doc: Some(Self::doc_of(body)),
            syntax_error: None,
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let files = self.discover(root)?;
        self.import_paths(root, &files)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        self.import_paths(Path::new(repo_root), rel_paths)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.matches(path).then(|| LANGUAGE.to_string())
    }
}

#[cfg(test)]
mod tests;

fn partition_utf8_paths(raw: &[u8]) -> (Vec<String>, usize) {
    let mut paths = Vec::new();
    let mut skipped = 0;
    for bytes in raw
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
    {
        match std::str::from_utf8(bytes) {
            Ok(path) => paths.push(path.to_owned()),
            Err(_) => skipped += 1,
        }
    }
    (paths, skipped)
}

fn same_physical_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let (Ok(left), Ok(right)) = (
            std::fs::symlink_metadata(left),
            std::fs::symlink_metadata(right),
        ) else {
            return false;
        };
        (left.dev(), left.ino()) == (right.dev(), right.ino())
    }
    #[cfg(not(unix))]
    {
        let (Ok(left), Ok(right)) = (left.canonicalize(), right.canonicalize()) else {
            return false;
        };
        left == right
    }
}

fn is_case_alias(root: &Path, relative: &str, seen: &mut BTreeMap<String, Vec<String>>) -> bool {
    let spellings = seen.entry(relative.to_ascii_lowercase()).or_default();
    if let Some(first) = spellings
        .iter()
        .find(|first| same_physical_file(&root.join(first), &root.join(relative)))
    {
        eprintln!(
            "sace-adapter-text: warning: skipping case alias {relative:?}; it resolves to the same file as {first:?}"
        );
        return true;
    }
    spellings.push(relative.to_owned());
    false
}
