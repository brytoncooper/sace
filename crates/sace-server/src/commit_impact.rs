use sace_engine::ObjectStore;
use sace_model::{Commit, Snapshot, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Review-priority taxonomy of one changed symbol: variant order is the review order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeCategory {
    /// A publicly exported symbol whose surface, existence or `pub` visibility changed.
    PublicApi,
    /// A non-public symbol whose existing signature or contract changed.
    InternalContract,
    /// A move, file relocation, rename or scope move without a material body change.
    Move,
    /// UI, CSS, HTML, JSX / TSX, SFC or dashboard view code.
    Ui,
    /// A real implementation change.
    Logic,
    /// Test code.
    Test,
    /// Imports, doc- or comment-only edits and `order_rank`-only reorders.
    Chore,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct CommitImpactSummary {
    pub contracts_changed: usize,
    pub callers_impacted: usize,
    pub symbols_added: usize,
    pub symbols_modified: usize,
    pub symbols_removed: usize,
    pub public_api_changed: usize,
    pub internal_contracts_changed: usize,
    pub callers_adapted: usize,
    pub callers_unchanged: usize,
    pub moves_pure: usize,
    pub moves_edited: usize,
    pub ui_changed: usize,
    pub logic_changed: usize,
    pub tests_changed: usize,
    pub chores_changed: usize,
}

/// Impact metadata merged onto one `diff["symbols"]` / `diff["changes"]` row.
#[derive(Debug, Serialize)]
pub(crate) struct SymbolImpactMeta {
    pub category: ChangeCategory,
    pub visibility: String,
    /// Set only when both versions exist and the signature changed.
    pub old_signature: Option<String>,
    pub new_signature: Option<String>,
    pub callers: Vec<String>,
    pub caller_count: usize,
    pub adapted_callers: Vec<AdaptedCaller>,
    pub unchanged_callers: Vec<CallerRef>,
    pub move_info: Option<MoveInfo>,
    pub diff_lines: Vec<DiffLine>,
    /// Row identity for a metadata-only change that `diff_refs` leaves out.
    #[serde(skip)]
    pub entry: Option<EntryHint>,
}

pub(crate) fn classify_symbol(input: &ClassifyInput<'_>) -> ChangeCategory {
    if is_import(input.kind, input.display_name) {
        return ChangeCategory::Chore;
    }
    if input.pure_move {
        return ChangeCategory::Move;
    }
    if is_test(input.display_name, input.path) {
        return ChangeCategory::Test;
    }
    let api_changed = match (input.old_public, input.new_public) {
        (Some(old), Some(new)) => (old || new) && (old != new || input.contract_changed),
        (Some(public), None) | (None, Some(public)) => public,
        (None, None) => false,
    };
    let both_exist = input.old_public.is_some() && input.new_public.is_some();
    if api_changed {
        ChangeCategory::PublicApi
    } else if both_exist && input.contract_changed {
        ChangeCategory::InternalContract
    } else if input.chore_only {
        ChangeCategory::Chore
    } else if is_ui(input.display_name, input.path) {
        ChangeCategory::Ui
    } else {
        ChangeCategory::Logic
    }
}

/// Analyze one commit against its first parent (an empty snapshot for a root commit).
pub(crate) fn analyze_commit_impact(
    store: &SqliteStore,
    commit: &Commit,
    changed_symbol_ids: &[String],
) -> CommitImpact {
    if changed_symbol_ids.is_empty() {
        return CommitImpact::default();
    }
    let Ok(current) = store.get_snapshot(&commit.snapshot_id) else {
        return CommitImpact::default();
    };
    let previous = if let Some(parent_id) = commit.parents.first() {
        let Ok(snapshot) = store
            .get_commit(parent_id)
            .and_then(|parent| store.get_snapshot(&parent.snapshot_id))
        else {
            return CommitImpact::default();
        };
        snapshot
    } else {
        Snapshot::default()
    };
    analyze_snapshots(&previous, &current, changed_symbol_ids)
}

const CONTEXT_LINES: usize = 2;
const MAX_DIFF_LINES: usize = 400;
const WHOLE_BODY_LINES: usize = 200;
const CALLER_SNIPPET_LINES: usize = 12;
const MAX_CALLER_NAMES: usize = 8;
const MAX_ADAPTED_CALLERS: usize = 24;
const MAX_UNCHANGED_CALLERS: usize = 16;
const LINE_CELL_LIMIT: usize = 1_000_000;
const TOKEN_CELL_LIMIT: usize = 40_000;

/// How a symbol travelled in a commit (`move_info.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MoveKind {
    PureMove,
    MovedEdited,
    FileRelocated,
    SymbolRenamed,
    ScopeMoved,
    ExtractedHelper,
    InlinedHelper,
    Reordered,
}

impl MoveKind {
    /// The symbol itself travelled (not a helper extraction or a reorder).
    const fn relocates(self) -> bool {
        matches!(
            self,
            Self::PureMove
                | Self::MovedEdited
                | Self::FileRelocated
                | Self::SymbolRenamed
                | Self::ScopeMoved
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiffLineKind {
    Ctx,
    Del,
    Add,
    Gap,
}

/// One line of a SACE-native body diff; `highlights` are `[start, end)` char offsets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    pub highlights: Vec<[usize; 2]>,
}

impl DiffLine {
    fn new(kind: DiffLineKind, text: &str) -> Self {
        Self {
            kind,
            text: text.to_owned(),
            highlights: Vec::new(),
        }
    }

    fn gap(count: usize, what: &str) -> Self {
        let plural = if count == 1 { "" } else { "s" };
        Self {
            kind: DiffLineKind::Gap,
            text: format!("⋯ {count} {what} line{plural} ⋯"),
            highlights: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CallerRef {
    pub symbol_id: String,
    pub name: String,
    pub path: String,
}

/// A caller modified in the same commit, with a compact diff of how its call site adapted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AdaptedCaller {
    pub symbol_id: String,
    pub name: String,
    pub path: String,
    pub diff_lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MoveInfo {
    pub kind: MoveKind,
    pub from_path: String,
    pub to_path: String,
    pub old_name: String,
    pub new_name: String,
    pub old_parent: Option<String>,
    pub new_parent: Option<String>,
    pub old_visibility: String,
    pub new_visibility: String,
    pub body_changed: bool,
    pub related_symbol_id: Option<String>,
    pub related_symbol_name: Option<String>,
    pub lines_delta: i64,
}

/// Row fields of a change whose body and contract are unchanged (`diff_refs` omits it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EntryHint {
    pub name: String,
    pub kind: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct SplitTarget {
    pub to_path: String,
    pub symbol_count: usize,
    pub pure_count: usize,
    pub edited_count: usize,
}

/// One file whose symbols moved out to two or more files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileSplit {
    pub from_path: String,
    pub targets: Vec<SplitTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MergeSource {
    pub from_path: String,
    pub symbol_count: usize,
    pub file_removed: bool,
}

/// One file that received moved symbols from two or more files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileMerge {
    pub to_path: String,
    pub sources: Vec<MergeSource>,
    pub pure_count: usize,
    pub edited_count: usize,
}

/// Every live symbol of `from_path` moved to `to_path` and `from_path` is now empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileRelocation {
    pub from_path: String,
    pub to_path: String,
    pub symbol_count: usize,
    pub body_edits: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RenameRecord {
    pub symbol_id: String,
    pub old_name: String,
    pub new_name: String,
    pub path: String,
    pub adapted_caller_count: usize,
}

/// A helper extracted out of (or inlined into) a caller modified in the same commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ExtractionRecord {
    pub from_symbol: String,
    pub to_symbol: String,
    pub from_symbol_id: String,
    pub to_symbol_id: String,
    pub kind: MoveKind,
    pub path: String,
    pub net_lines: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ScopeMoveRecord {
    pub symbol_id: String,
    pub name: String,
    pub path: String,
    pub old_parent: Option<String>,
    pub new_parent: Option<String>,
    pub old_visibility: String,
    pub new_visibility: String,
}

/// Commit-level refactor overview (`diff["refactors"]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct RefactorSummary {
    pub file_splits: Vec<FileSplit>,
    pub file_merges: Vec<FileMerge>,
    pub file_relocations: Vec<FileRelocation>,
    pub renames: Vec<RenameRecord>,
    pub extractions: Vec<ExtractionRecord>,
    pub scope_moves: Vec<ScopeMoveRecord>,
    pub pure_move_count: usize,
    pub reordered_count: usize,
}

/// Everything the Diff Inspector needs about one commit.
#[derive(Debug, Default)]
pub(crate) struct CommitImpact {
    pub summary: CommitImpactSummary,
    pub symbols: BTreeMap<String, SymbolImpactMeta>,
    pub refactors: RefactorSummary,
}

impl SymbolImpactMeta {
    /// Best-effort metadata for a diff row the commit analysis could not resolve.
    pub(crate) fn fallback(
        name: &str,
        kind: &str,
        path: &str,
        status: &str,
        contract_changed: bool,
    ) -> Self {
        let side = |absent_when: &str| (status != absent_when).then_some(false);
        let category = classify_symbol(&ClassifyInput {
            display_name: name,
            kind,
            path,
            old_public: side("created"),
            new_public: side("deleted"),
            contract_changed,
            ..ClassifyInput::default()
        });
        Self {
            category,
            visibility: visibility_label(""),
            old_signature: None,
            new_signature: None,
            callers: Vec::new(),
            caller_count: 0,
            adapted_callers: Vec::new(),
            unchanged_callers: Vec::new(),
            move_info: None,
            diff_lines: Vec::new(),
            entry: None,
        }
    }
}

/// Classification facts about one changed symbol.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClassifyInput<'a> {
    pub display_name: &'a str,
    pub kind: &'a str,
    pub path: &'a str,
    /// Whether the old version is publicly exported (`None`: no old version).
    pub old_public: Option<bool>,
    /// Whether the new version is publicly exported (`None`: no new version).
    pub new_public: Option<bool>,
    /// The signature / contract changed beyond a rename or a visibility edit.
    pub contract_changed: bool,
    /// A move, rename or scope move without a material body or exported-surface change.
    pub pure_move: bool,
    /// Only comments, docs, whitespace or `order_rank` changed.
    pub chore_only: bool,
}

fn is_import(kind: &str, display_name: &str) -> bool {
    let kind = kind.to_ascii_lowercase();
    kind.contains("import")
        || kind
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|word| word == "use")
        || ["use ", "import ", "import{", "import("]
            .iter()
            .any(|prefix| display_name.starts_with(prefix))
        || matches!(display_name, "import" | "imports")
}

fn is_test(display_name: &str, path: &str) -> bool {
    ["tests/", "_test.", ".test.", ".spec."]
        .iter()
        .any(|marker| path.contains(marker))
        || display_name.starts_with("test_")
        || display_name == "tests"
}

fn is_ui(display_name: &str, path: &str) -> bool {
    let ui_extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            ["css", "scss", "html", "htm", "tsx", "jsx", "vue", "svelte"]
                .iter()
                .any(|ui| extension.eq_ignore_ascii_case(ui))
        });
    ui_extension
        || path.contains("ui_v3/")
        || ["_css.rs", "_html.rs", "_js.rs"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
        || ["render", "CSS", "HTML"]
            .iter()
            .any(|prefix| display_name.starts_with(prefix))
}

/// Whether a symbol is publicly exported: an explicit `pub` / `export` visibility, else a
/// `pub` / `export` keyword leading its contract surface.
pub(crate) fn is_public(visibility: &str, surface: &str) -> bool {
    let visibility = visibility.trim();
    if matches!(visibility, "pub" | "public" | "export" | "exported") {
        return true;
    }
    if visibility.starts_with("pub(")
        || matches!(
            visibility,
            "private" | "crate" | "internal" | "protected" | "local" | "module" | "package"
        )
    {
        return false;
    }
    surface_is_public(surface)
}

fn surface_is_public(surface: &str) -> bool {
    let mut rest = surface.trim_start();
    loop {
        if rest.starts_with("#[") {
            let mut depth = 0_usize;
            let mut end = None;
            for (index, ch) in rest.char_indices() {
                if ch == '[' {
                    depth += 1;
                } else if ch == ']' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(index + 1);
                        break;
                    }
                }
            }
            let Some(end) = end else {
                return false;
            };
            rest = rest.get(end..).unwrap_or_default().trim_start();
        } else if rest.starts_with("//") {
            rest = rest
                .split_once('\n')
                .map_or("", |(_, tail)| tail)
                .trim_start();
        } else {
            break;
        }
    }
    ["pub ", "export "]
        .iter()
        .any(|keyword| rest.starts_with(keyword))
}

fn visibility_label(visibility: &str) -> String {
    let visibility = visibility.trim();
    if visibility.is_empty() {
        "private".to_owned()
    } else {
        visibility.to_owned()
    }
}

fn public_symbol(symbol: &SymbolVersion) -> bool {
    is_public(&symbol.visibility, &symbol.contract.surface)
}

/// `old` and `new` are equal once `old_name` is renamed to `new_name`.
fn rename_equivalent(old: &str, new: &str, old_name: &str, new_name: &str) -> bool {
    old == new
        || (!old_name.is_empty() && old_name != new_name && old.replace(old_name, new_name) == new)
}

fn is_comment_line(line: &str) -> bool {
    ["//", "/*", "*/", "* ", "# ", "<!--", "-- "]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        || matches!(line, "*" | "#")
}

/// Trimmed, non-blank, non-comment lines: what a body computes, ignoring docs and layout.
fn code_lines(body: &str) -> Vec<&str> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_comment_line(line))
        .collect()
}

/// The bodies compute the same thing modulo a rename, comments, docs and whitespace.
fn material_body_same(old: &SymbolVersion, new: &SymbolVersion) -> bool {
    let renamed: std::borrow::Cow<'_, str> =
        if old.display_name.is_empty() || old.display_name == new.display_name {
            std::borrow::Cow::Borrowed(old.body.as_str())
        } else {
            std::borrow::Cow::Owned(old.body.replace(&old.display_name, &new.display_name))
        };
    code_lines(&renamed) == code_lines(&new.body)
}

/// Contract surfaces match modulo a rename, the visibility keyword and whitespace.
fn surface_equivalent(old: &SymbolVersion, new: &SymbolVersion) -> bool {
    normalized_surface(old, &new.display_name) == normalized_surface(new, &new.display_name)
}

fn normalized_surface(symbol: &SymbolVersion, target_name: &str) -> String {
    let mut surface = symbol.contract.surface.clone();
    if !symbol.display_name.is_empty() && symbol.display_name != target_name {
        surface = surface.replace(&symbol.display_name, target_name);
    }
    let visibility = symbol.visibility.trim();
    if !visibility.is_empty() && visibility != "private" {
        surface = surface.replacen(visibility, "", 1);
    }
    surface.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At least half of the distinct code lines are shared (Jaccard >= 0.5).
fn similar_bodies(old: &str, new: &str) -> bool {
    let old_lines: BTreeSet<&str> = code_lines(old).into_iter().collect();
    let new_lines: BTreeSet<&str> = code_lines(new).into_iter().collect();
    let shared = old_lines.intersection(&new_lines).count();
    let total = old_lines.union(&new_lines).count();
    total > 0 && shared * 2 >= total
}

fn line_count(body: &str) -> usize {
    body.lines().count()
}

fn signed_delta(old: usize, new: usize) -> i64 {
    let magnitude = i64::try_from(old.abs_diff(new)).unwrap_or(i64::MAX);
    if new >= old { magnitude } else { -magnitude }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOp {
    Keep,
    Delete,
    Insert,
}

/// Longest-common-subsequence edit script of `old -> new`. The common prefix and suffix are
/// trimmed first; a middle larger than `cell_limit` cells degrades to delete-all + insert-all.
fn lcs_ops<T: PartialEq>(old: &[T], new: &[T], cell_limit: usize) -> Vec<EditOp> {
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(left, right)| left == right)
        .count();
    let old_rest = old.get(prefix..).unwrap_or_default();
    let new_rest = new.get(prefix..).unwrap_or_default();
    let suffix = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_mid = old_rest
        .get(..old_rest.len().saturating_sub(suffix))
        .unwrap_or_default();
    let new_mid = new_rest
        .get(..new_rest.len().saturating_sub(suffix))
        .unwrap_or_default();
    let mut ops = vec![EditOp::Keep; prefix];
    if old_mid.len().saturating_mul(new_mid.len()) > cell_limit {
        ops.resize(ops.len() + old_mid.len(), EditOp::Delete);
        ops.resize(ops.len() + new_mid.len(), EditOp::Insert);
    } else {
        ops.extend(lcs_table_ops(old_mid, new_mid));
    }
    ops.resize(ops.len() + suffix, EditOp::Keep);
    ops
}

fn table_at(table: &[u32], index: usize) -> u32 {
    table.get(index).copied().unwrap_or_default()
}

/// Exact LCS edit script via a suffix dynamic-programming table.
fn lcs_table_ops<T: PartialEq>(old: &[T], new: &[T]) -> Vec<EditOp> {
    let width = new.len() + 1;
    let mut table = vec![0_u32; (old.len() + 1) * width];
    for (row, left) in old.iter().enumerate().rev() {
        for (column, right) in new.iter().enumerate().rev() {
            let value = if left == right {
                table_at(&table, (row + 1) * width + column + 1).saturating_add(1)
            } else {
                table_at(&table, (row + 1) * width + column)
                    .max(table_at(&table, row * width + column + 1))
            };
            if let Some(slot) = table.get_mut(row * width + column) {
                *slot = value;
            }
        }
    }
    let mut ops = Vec::with_capacity(old.len() + new.len());
    let (mut row, mut column) = (0, 0);
    while row < old.len() && column < new.len() {
        if old.get(row) == new.get(column) {
            ops.push(EditOp::Keep);
            row += 1;
            column += 1;
        } else if table_at(&table, (row + 1) * width + column)
            >= table_at(&table, row * width + column + 1)
        {
            ops.push(EditOp::Delete);
            row += 1;
        } else {
            ops.push(EditOp::Insert);
            column += 1;
        }
    }
    ops.resize(ops.len() + (old.len() - row), EditOp::Delete);
    ops.resize(ops.len() + (new.len() - column), EditOp::Insert);
    ops
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punct,
}

fn char_class(ch: char) -> CharClass {
    if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else if ch.is_whitespace() {
        CharClass::Space
    } else {
        CharClass::Punct
    }
}

/// A word, whitespace run or punctuation char of a line, with `[start, end)` char offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Token<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

fn tokenize(line: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut open: Option<(CharClass, usize, usize)> = None;
    let mut chars = 0;
    for (offset, (byte, ch)) in line.char_indices().enumerate() {
        chars = offset + 1;
        let class = char_class(ch);
        if let Some((open_class, start_byte, start_char)) = open {
            if open_class == class && class != CharClass::Punct {
                continue;
            }
            tokens.push(Token {
                start: start_char,
                end: offset,
                text: line.get(start_byte..byte).unwrap_or_default(),
            });
        }
        open = Some((class, byte, offset));
    }
    if let Some((_, start_byte, start_char)) = open {
        tokens.push(Token {
            start: start_char,
            end: chars,
            text: line.get(start_byte..).unwrap_or_default(),
        });
    }
    tokens
}

fn push_mark(marks: &mut Vec<[usize; 2]>, token: &Token<'_>) {
    if token.text.trim().is_empty() {
        return;
    }
    if let Some(last) = marks.last_mut().filter(|last| token.start <= last[1] + 1) {
        last[1] = token.end;
        return;
    }
    marks.push([token.start, token.end]);
}

fn whole_line_mark(line: &str) -> Vec<[usize; 2]> {
    let lead = line.chars().take_while(|ch| ch.is_whitespace()).count();
    let len = line.chars().count();
    if lead < len {
        vec![[lead, len]]
    } else {
        Vec::new()
    }
}

/// Char-offset ranges of the tokens that differ between a paired `del` / `add` line.
fn token_highlights(old: &str, new: &str) -> (Vec<[usize; 2]>, Vec<[usize; 2]>) {
    let old_tokens = tokenize(old);
    let new_tokens = tokenize(new);
    if old_tokens.len().saturating_mul(new_tokens.len()) > TOKEN_CELL_LIMIT {
        return (whole_line_mark(old), whole_line_mark(new));
    }
    let old_texts: Vec<&str> = old_tokens.iter().map(|token| token.text).collect();
    let new_texts: Vec<&str> = new_tokens.iter().map(|token| token.text).collect();
    let (mut old_marks, mut new_marks) = (Vec::new(), Vec::new());
    let (mut old_iter, mut new_iter) = (old_tokens.iter(), new_tokens.iter());
    for op in lcs_ops(&old_texts, &new_texts, TOKEN_CELL_LIMIT) {
        match op {
            EditOp::Keep => {
                old_iter.next();
                new_iter.next();
            }
            EditOp::Delete => {
                if let Some(token) = old_iter.next() {
                    push_mark(&mut old_marks, token);
                }
            }
            EditOp::Insert => {
                if let Some(token) = new_iter.next() {
                    push_mark(&mut new_marks, token);
                }
            }
        }
    }
    (old_marks, new_marks)
}

/// Pair the k-th `del` with the k-th `add` of each replace block and highlight their tokens.
fn highlight_pairs(lines: &mut [DiffLine]) {
    let mut start = 0;
    while start < lines.len() {
        let dels = lines
            .iter()
            .skip(start)
            .take_while(|line| line.kind == DiffLineKind::Del)
            .count();
        if dels == 0 {
            start += 1;
            continue;
        }
        let adds = lines
            .iter()
            .skip(start + dels)
            .take_while(|line| line.kind == DiffLineKind::Add)
            .count();
        for offset in 0..dels.min(adds) {
            let (old_index, new_index) = (start + offset, start + dels + offset);
            let Some(old_text) = lines.get(old_index).map(|line| line.text.clone()) else {
                continue;
            };
            let Some(new_text) = lines.get(new_index).map(|line| line.text.clone()) else {
                continue;
            };
            let (old_marks, new_marks) = token_highlights(&old_text, &new_text);
            if let Some(line) = lines.get_mut(old_index) {
                line.highlights = old_marks;
            }
            if let Some(line) = lines.get_mut(new_index) {
                line.highlights = new_marks;
            }
        }
        start += dels + adds;
    }
}

/// Full line-level LCS diff of two bodies (every line, no context collapsing yet).
fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut lines = Vec::with_capacity(old_lines.len().max(new_lines.len()));
    let (mut old_iter, mut new_iter) = (old_lines.iter(), new_lines.iter());
    for op in lcs_ops(&old_lines, &new_lines, LINE_CELL_LIMIT) {
        let (kind, text) = match op {
            EditOp::Keep => {
                old_iter.next();
                (DiffLineKind::Ctx, new_iter.next())
            }
            EditOp::Delete => (DiffLineKind::Del, old_iter.next()),
            EditOp::Insert => (DiffLineKind::Add, new_iter.next()),
        };
        lines.push(DiffLine::new(kind, text.copied().unwrap_or_default()));
    }
    highlight_pairs(&mut lines);
    lines
}

fn is_change(line: &DiffLine) -> bool {
    matches!(line.kind, DiffLineKind::Del | DiffLineKind::Add)
}

/// Keep `context` lines around each change and fold every other unchanged run into a `gap`
/// line. Identical bodies yield no lines at all.
fn collapse_context(lines: Vec<DiffLine>, context: usize) -> Vec<DiffLine> {
    if !lines.iter().any(is_change) {
        return Vec::new();
    }
    let mut keep = vec![false; lines.len()];
    for (index, line) in lines.iter().enumerate() {
        if is_change(line) {
            let low = index.saturating_sub(context);
            let high = (index + context + 1).min(lines.len());
            for flag in keep.iter_mut().take(high).skip(low) {
                *flag = true;
            }
        }
    }
    let mut collapsed = Vec::new();
    let mut hidden = 0;
    for (line, kept) in lines.into_iter().zip(keep) {
        if kept {
            if hidden > 0 {
                collapsed.push(DiffLine::gap(hidden, "unchanged"));
                hidden = 0;
            }
            collapsed.push(line);
        } else {
            hidden += 1;
        }
    }
    if hidden > 0 {
        collapsed.push(DiffLine::gap(hidden, "unchanged"));
    }
    collapsed
}

fn cap_lines(mut lines: Vec<DiffLine>, max: usize) -> Vec<DiffLine> {
    if lines.len() > max {
        let rest = lines.len() - max;
        lines.truncate(max);
        lines.push(DiffLine::gap(rest, "more"));
    }
    lines
}

/// A whole added / removed body as clean `add` / `del` lines, capped at `WHOLE_BODY_LINES`.
fn whole_body(kind: DiffLineKind, body: &str) -> Vec<DiffLine> {
    let total = line_count(body);
    let mut lines: Vec<DiffLine> = body
        .lines()
        .take(WHOLE_BODY_LINES)
        .map(|text| DiffLine::new(kind, text))
        .collect();
    if total > WHOLE_BODY_LINES {
        lines.push(DiffLine::gap(total - WHOLE_BODY_LINES, "more"));
    }
    lines
}

/// SACE-native `diff_lines` of one symbol body: real LCS hunks with context and gaps, or the
/// whole body for an added / removed symbol. Never emits Git `@@` headers.
pub(crate) fn symbol_diff_lines(old: Option<&str>, new: Option<&str>) -> Vec<DiffLine> {
    match (old, new) {
        (Some(old), Some(new)) => cap_lines(
            collapse_context(line_diff(old, new), CONTEXT_LINES),
            MAX_DIFF_LINES,
        ),
        (None, Some(new)) => whole_body(DiffLineKind::Add, new),
        (Some(old), None) => whole_body(DiffLineKind::Del, old),
        (None, None) => Vec::new(),
    }
}

/// At most `CALLER_SNIPPET_LINES` diff lines of a caller, centred on the first changed line
/// that mentions one of the `focus` names (else on the first change).
fn caller_snippet(old: &str, new: &str, focus: &[&str]) -> Vec<DiffLine> {
    let lines = collapse_context(line_diff(old, new), CONTEXT_LINES);
    if lines.len() <= CALLER_SNIPPET_LINES {
        return lines;
    }
    let anchor = lines
        .iter()
        .position(|line| {
            is_change(line)
                && focus
                    .iter()
                    .any(|name| !name.is_empty() && line.text.contains(name))
        })
        .or_else(|| lines.iter().position(is_change))
        .unwrap_or_default();
    let start = anchor
        .saturating_sub(CALLER_SNIPPET_LINES / 3)
        .min(lines.len().saturating_sub(CALLER_SNIPPET_LINES));
    lines
        .into_iter()
        .skip(start)
        .take(CALLER_SNIPPET_LINES)
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct Versions<'a> {
    old: Option<&'a SymbolVersion>,
    new: Option<&'a SymbolVersion>,
    old_path: &'a str,
    new_path: &'a str,
}

/// One symbol written by the commit with a live version on at least one side.
#[derive(Debug)]
struct Change<'a> {
    id: &'a str,
    symbol: &'a SymbolVersion,
    versions: Versions<'a>,
}

type Changes<'a> = BTreeMap<&'a str, Change<'a>>;
type Pairs<'a> = BTreeMap<&'a str, &'a str>;
type CallerMap<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;
type FileMoveGroups = BTreeMap<String, BTreeMap<String, MoveGroup>>;

fn path_in<'a>(snapshot: &'a Snapshot, symbol: Option<&SymbolVersion>) -> &'a str {
    symbol
        .and_then(|symbol| snapshot.containers.get(&symbol.container_id))
        .map_or("", |container| container.path_meta.as_str())
}

fn same_version(old: &SymbolVersion, new: &SymbolVersion) -> bool {
    old.body == new.body
        && old.contract.contract_hash == new.contract.contract_hash
        && old.container_id == new.container_id
        && old.display_name == new.display_name
        && old.parent_id == new.parent_id
        && old.visibility == new.visibility
        && old.order_rank == new.order_rank
        && old.doc == new.doc
        && old.kind == new.kind
        && old.namespace == new.namespace
}

fn collect_changes<'a>(
    previous: &'a Snapshot,
    current: &'a Snapshot,
    ids: &[String],
) -> Changes<'a> {
    let mut changes = Changes::new();
    for id in ids {
        let old = previous
            .symbols
            .get_key_value(id.as_str())
            .filter(|(_, symbol)| symbol.alive);
        let new = current
            .symbols
            .get_key_value(id.as_str())
            .filter(|(_, symbol)| symbol.alive);
        let Some((key, symbol)) = new.or(old) else {
            continue;
        };
        let (old, new) = (old.map(|(_, symbol)| symbol), new.map(|(_, symbol)| symbol));
        if old
            .zip(new)
            .is_some_and(|(old, new)| same_version(old, new))
        {
            continue;
        }
        let versions = Versions {
            old,
            new,
            old_path: path_in(previous, old),
            new_path: path_in(current, new),
        };
        changes.insert(
            key.as_str(),
            Change {
                id: key.as_str(),
                symbol,
                versions,
            },
        );
    }
    changes
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairPass {
    Identical,
    Edited,
}

impl PairPass {
    /// `gone` (a removed id) and `added` (a new id) are one symbol relocated across files.
    fn matches(self, gone: &Change<'_>, added: &Change<'_>) -> bool {
        let (Some(old), Some(new)) = (gone.versions.old, added.versions.new) else {
            return false;
        };
        let comparable = old.kind == new.kind
            && old.namespace == new.namespace
            && old.display_name == new.display_name
            && gone.versions.old_path != added.versions.new_path
            && !old.body.trim().is_empty();
        comparable
            && match self {
                Self::Identical => old.body == new.body,
                Self::Edited => similar_bodies(&old.body, &new.body),
            }
    }
}

/// Pair removed and added ids that are one symbol moved to another file (path-derived ids
/// change on such a move): identical bodies first, then similar bodies of the same name.
fn pair_cross_id_moves<'a>(changes: &Changes<'a>) -> Pairs<'a> {
    let mut added_by_name: BTreeMap<(&str, &str, &str), Vec<&Change<'a>>> = BTreeMap::new();
    for added in changes
        .values()
        .filter(|change| change.versions.old.is_none())
    {
        let symbol = added.symbol;
        added_by_name
            .entry((
                symbol.kind.as_str(),
                symbol.namespace.as_str(),
                symbol.display_name.as_str(),
            ))
            .or_default()
            .push(added);
    }
    let mut pairs = Pairs::new();
    if added_by_name.is_empty() {
        return pairs;
    }
    for pass in [PairPass::Identical, PairPass::Edited] {
        for gone in changes
            .values()
            .filter(|change| change.versions.new.is_none())
        {
            if pairs.contains_key(gone.id) {
                continue;
            }
            let symbol = gone.symbol;
            let key = (
                symbol.kind.as_str(),
                symbol.namespace.as_str(),
                symbol.display_name.as_str(),
            );
            let found = added_by_name
                .get(&key)
                .into_iter()
                .flatten()
                .find(|added| !pairs.contains_key(added.id) && pass.matches(gone, added));
            if let Some(added) = found {
                pairs.insert(gone.id, added.id);
                pairs.insert(added.id, gone.id);
            }
        }
    }
    pairs
}

/// The old / new versions a change is reviewed with: a cross-file move pairs the removed id's
/// old version with the added id's new version.
fn effective<'a>(change: &Change<'a>, partner: Option<&Change<'a>>) -> Versions<'a> {
    match partner {
        Some(partner) if change.versions.new.is_none() => Versions {
            old: change.versions.old,
            new: partner.versions.new,
            old_path: change.versions.old_path,
            new_path: partner.versions.new_path,
        },
        Some(partner) => Versions {
            old: partner.versions.old,
            new: change.versions.new,
            old_path: partner.versions.old_path,
            new_path: change.versions.new_path,
        },
        None => change.versions,
    }
}

fn relocation_kind(
    old: &SymbolVersion,
    new: &SymbolVersion,
    versions: Versions<'_>,
) -> Option<MoveKind> {
    if versions.old_path != versions.new_path || old.container_id != new.container_id {
        let same_body =
            rename_equivalent(&old.body, &new.body, &old.display_name, &new.display_name);
        Some(if same_body {
            MoveKind::PureMove
        } else {
            MoveKind::MovedEdited
        })
    } else if old.display_name != new.display_name {
        Some(MoveKind::SymbolRenamed)
    } else if old.parent_id != new.parent_id || old.visibility != new.visibility {
        Some(MoveKind::ScopeMoved)
    } else if old.order_rank != new.order_rank
        && old.body == new.body
        && old.contract.contract_hash == new.contract.contract_hash
        && old.doc == new.doc
    {
        Some(MoveKind::Reordered)
    } else {
        None
    }
}

fn move_info(
    kind: MoveKind,
    old: &SymbolVersion,
    new: &SymbolVersion,
    versions: Versions<'_>,
    related: Option<&SymbolVersion>,
) -> MoveInfo {
    MoveInfo {
        kind,
        from_path: versions.old_path.to_owned(),
        to_path: versions.new_path.to_owned(),
        old_name: old.display_name.clone(),
        new_name: new.display_name.clone(),
        old_parent: old.parent_id.clone(),
        new_parent: new.parent_id.clone(),
        old_visibility: visibility_label(&old.visibility),
        new_visibility: visibility_label(&new.visibility),
        body_changed: !rename_equivalent(
            &old.body,
            &new.body,
            &old.display_name,
            &new.display_name,
        ),
        related_symbol_id: related.map(|symbol| symbol.symbol_id.clone()),
        related_symbol_name: related.map(|symbol| symbol.display_name.clone()),
        lines_delta: signed_delta(line_count(&old.body), line_count(&new.body)),
    }
}

fn caller_line_delta(caller: &Change<'_>) -> i64 {
    let lines =
        |symbol: Option<&SymbolVersion>| symbol.map_or(0, |symbol| line_count(&symbol.body));
    signed_delta(lines(caller.versions.old), lines(caller.versions.new))
}

/// Move info of a helper: code went from `source` to `target`; `lines_delta` is the caller's.
fn helper_move(
    kind: MoveKind,
    source: (&SymbolVersion, &str),
    target: (&SymbolVersion, &str),
    caller: &Change<'_>,
) -> MoveInfo {
    let paths = Versions {
        old: None,
        new: None,
        old_path: source.1,
        new_path: target.1,
    };
    let mut info = move_info(kind, source.0, target.0, paths, Some(caller.symbol));
    info.body_changed = true;
    info.lines_delta = caller_line_delta(caller);
    info
}

fn edge_targets(symbol: &SymbolVersion) -> BTreeSet<&str> {
    symbol
        .refs
        .iter()
        .filter(|edge| edge.to != symbol.symbol_id)
        .map(|edge| edge.to.as_str())
        .collect()
}

/// A new helper that a shrinking caller started calling in the same commit.
fn extracted_from(
    callers: Option<&[&Change<'_>]>,
    helper: &SymbolVersion,
    helper_path: &str,
) -> Option<MoveInfo> {
    let caller = callers?
        .iter()
        .find(|caller| caller_line_delta(caller) < 0)?;
    let source = caller.versions.new?;
    Some(helper_move(
        MoveKind::ExtractedHelper,
        (source, caller.versions.new_path),
        (helper, helper_path),
        caller,
    ))
}

/// A removed helper that a growing caller stopped calling in the same commit.
fn inlined_into(
    callers: Option<&[&Change<'_>]>,
    helper: &SymbolVersion,
    helper_path: &str,
) -> Option<MoveInfo> {
    let caller = callers?
        .iter()
        .find(|caller| caller_line_delta(caller) > 0)?;
    let target = caller.versions.new?;
    Some(helper_move(
        MoveKind::InlinedHelper,
        (helper, helper_path),
        (target, caller.versions.new_path),
        caller,
    ))
}

fn detect_moves<'a>(changes: &Changes<'a>, pairs: &Pairs<'a>) -> BTreeMap<&'a str, MoveInfo> {
    let mut moves = BTreeMap::new();
    for change in changes.values() {
        let partner = pairs.get(change.id).and_then(|id| changes.get(*id));
        let versions = effective(change, partner);
        let (Some(old), Some(new)) = (versions.old, versions.new) else {
            continue;
        };
        if let Some(kind) = relocation_kind(old, new, versions) {
            let related = partner.map(|partner| partner.symbol);
            moves.insert(change.id, move_info(kind, old, new, versions, related));
        }
    }
    moves
}

/// Helpers extracted out of (or inlined into) a caller modified in the same commit.
fn detect_helpers<'a>(
    changes: &Changes<'a>,
    pairs: &Pairs<'a>,
    moves: &mut BTreeMap<&'a str, MoveInfo>,
) {
    let mut gained: BTreeMap<&str, Vec<&Change<'a>>> = BTreeMap::new();
    let mut lost: BTreeMap<&str, Vec<&Change<'a>>> = BTreeMap::new();
    for change in changes.values() {
        let (Some(old), Some(new)) = (change.versions.old, change.versions.new) else {
            continue;
        };
        let (before, after) = (edge_targets(old), edge_targets(new));
        for target in after.difference(&before) {
            gained.entry(*target).or_default().push(change);
        }
        for target in before.difference(&after) {
            lost.entry(*target).or_default().push(change);
        }
    }
    for change in changes.values() {
        if pairs.contains_key(change.id) || moves.contains_key(change.id) {
            continue;
        }
        let versions = change.versions;
        let info = match (versions.old, versions.new) {
            (None, Some(helper)) => extracted_from(
                gained.get(change.id).map(Vec::as_slice),
                helper,
                versions.new_path,
            ),
            (Some(helper), None) => inlined_into(
                lost.get(change.id).map(Vec::as_slice),
                helper,
                versions.old_path,
            ),
            _ => None,
        };
        if let Some(info) = info {
            moves.insert(change.id, info);
        }
    }
}

/// Cross-file moves from one source file to one target file.
#[derive(Debug, Default)]
struct MoveGroup {
    pure: usize,
    edited: usize,
    /// Both ids of every move (a cross-file move has a removed and an added id).
    ids: Vec<String>,
}

impl MoveGroup {
    const fn total(&self) -> usize {
        self.pure + self.edited
    }
}

fn group_file_moves(changes: &Changes<'_>, moves: &BTreeMap<&str, MoveInfo>) -> FileMoveGroups {
    let mut groups = FileMoveGroups::new();
    for (id, info) in moves {
        let destination = changes
            .get(*id)
            .is_some_and(|change| change.versions.new.is_some());
        let file_move = matches!(info.kind, MoveKind::PureMove | MoveKind::MovedEdited);
        if !destination || !file_move || info.from_path == info.to_path {
            continue;
        }
        let group = groups
            .entry(info.from_path.clone())
            .or_default()
            .entry(info.to_path.clone())
            .or_default();
        if info.kind == MoveKind::PureMove {
            group.pure += 1;
        } else {
            group.edited += 1;
        }
        group.ids.push((*id).to_owned());
        group.ids.extend(info.related_symbol_id.clone());
    }
    groups
}

/// Live symbols per path, for the `paths` of interest only.
fn live_counts<'p>(snapshot: &Snapshot, paths: &BTreeSet<&'p str>) -> BTreeMap<&'p str, usize> {
    let mut counts = BTreeMap::new();
    for (_, symbol) in snapshot.live_symbols() {
        if let Some(path) = paths.get(path_in(snapshot, Some(symbol))) {
            *counts.entry(*path).or_insert(0) += 1;
        }
    }
    counts
}

/// Record file splits and merges; returns how many source files fed each target file.
fn record_splits_and_merges(
    groups: &FileMoveGroups,
    after: &BTreeMap<&str, usize>,
    refactors: &mut RefactorSummary,
) -> BTreeMap<String, usize> {
    let mut sources_by_target: BTreeMap<&str, Vec<(&str, &MoveGroup)>> = BTreeMap::new();
    for (from, targets) in groups {
        for (to, group) in targets {
            sources_by_target
                .entry(to.as_str())
                .or_default()
                .push((from.as_str(), group));
        }
        if targets.len() > 1 {
            refactors.file_splits.push(FileSplit {
                from_path: from.clone(),
                targets: targets
                    .iter()
                    .map(|(to, group)| SplitTarget {
                        to_path: to.clone(),
                        symbol_count: group.total(),
                        pure_count: group.pure,
                        edited_count: group.edited,
                    })
                    .collect(),
            });
        }
    }
    for (to, sources) in &sources_by_target {
        if sources.len() > 1 {
            refactors.file_merges.push(FileMerge {
                to_path: (*to).to_owned(),
                sources: sources
                    .iter()
                    .map(|(from, group)| MergeSource {
                        from_path: (*from).to_owned(),
                        symbol_count: group.total(),
                        file_removed: after.get(*from).copied().unwrap_or_default() == 0,
                    })
                    .collect(),
                pure_count: sources.iter().map(|(_, group)| group.pure).sum(),
                edited_count: sources.iter().map(|(_, group)| group.edited).sum(),
            });
        }
    }
    sources_by_target
        .into_iter()
        .map(|(to, sources)| (to.to_owned(), sources.len()))
        .collect()
}

/// File splits, merges and relocations. A relocation (one source, one target, source emptied,
/// no other source feeding the target) with zero body edits upgrades its moves to
/// `file_relocated`.
fn detect_file_moves(
    previous: &Snapshot,
    current: &Snapshot,
    changes: &Changes<'_>,
    moves: &mut BTreeMap<&str, MoveInfo>,
    refactors: &mut RefactorSummary,
) {
    let groups = group_file_moves(changes, moves);
    if groups.is_empty() {
        return;
    }
    let from_paths: BTreeSet<&str> = groups.keys().map(String::as_str).collect();
    let before = live_counts(previous, &from_paths);
    let after = live_counts(current, &from_paths);
    let source_counts = record_splits_and_merges(&groups, &after, refactors);
    for (from, targets) in &groups {
        let mut target_iter = targets.iter();
        let (Some((to, group)), None) = (target_iter.next(), target_iter.next()) else {
            continue;
        };
        let emptied = after.get(from.as_str()).copied().unwrap_or_default() == 0;
        let sole_source = source_counts.get(to).copied().unwrap_or_default() == 1;
        let all_moved = before.get(from.as_str()).copied().unwrap_or_default() == group.total();
        if !emptied || !sole_source || !all_moved {
            continue;
        }
        refactors.file_relocations.push(FileRelocation {
            from_path: from.clone(),
            to_path: to.clone(),
            symbol_count: group.total(),
            body_edits: group.edited,
        });
        if group.edited == 0 {
            for id in &group.ids {
                if let Some(info) = moves.get_mut(id.as_str()) {
                    info.kind = MoveKind::FileRelocated;
                }
            }
        }
    }
}

/// Live callers of each target id in `snapshot` (self edges excluded).
fn callers_of<'a>(snapshot: &'a Snapshot, targets: &BTreeSet<&str>) -> CallerMap<'a> {
    let mut callers = CallerMap::new();
    for (caller_id, caller) in snapshot.live_symbols() {
        for edge in &caller.refs {
            if edge.to != *caller_id && targets.contains(edge.to.as_str()) {
                callers
                    .entry(edge.to.as_str())
                    .or_default()
                    .insert(caller_id.as_str());
            }
        }
    }
    callers
}

/// Callers of one changed symbol (and of its cross-file move partner).
struct CallerSets<'a> {
    now: BTreeSet<&'a str>,
    adapted: Vec<&'a str>,
    unchanged: Vec<&'a str>,
}

struct Analysis<'a> {
    current: &'a Snapshot,
    changes: Changes<'a>,
    pairs: Pairs<'a>,
    moves: BTreeMap<&'a str, MoveInfo>,
    callers_now: CallerMap<'a>,
    callers_before: CallerMap<'a>,
}

impl<'a> Analysis<'a> {
    fn partner(&self, change: &Change<'a>) -> Option<&Change<'a>> {
        self.pairs
            .get(change.id)
            .and_then(|id| self.changes.get(*id))
    }

    fn caller_sets(&self, change: &Change<'a>) -> CallerSets<'a> {
        let mut identity = vec![change.id];
        identity.extend(self.pairs.get(change.id).copied());
        let gather = |map: &CallerMap<'a>| -> BTreeSet<&'a str> {
            identity
                .iter()
                .filter_map(|id| map.get(*id))
                .flatten()
                .copied()
                .filter(|caller| !identity.contains(caller))
                .collect()
        };
        let now = gather(&self.callers_now);
        let before = gather(&self.callers_before);
        let adapted = now
            .union(&before)
            .copied()
            .filter(|id| {
                self.changes
                    .get(*id)
                    .is_some_and(|caller| caller.versions.new.is_some())
            })
            .collect();
        let unchanged = now
            .iter()
            .copied()
            .filter(|id| !self.changes.contains_key(*id))
            .collect();
        CallerSets {
            now,
            adapted,
            unchanged,
        }
    }

    fn meta(&self, change: &Change<'a>, callers: &CallerSets<'a>) -> SymbolImpactMeta {
        let versions = effective(change, self.partner(change));
        let both = versions.old.zip(versions.new);
        let contract_changed = both.is_some_and(|(old, new)| !surface_equivalent(old, new));
        let material_same = both.is_some_and(|(old, new)| material_body_same(old, new));
        let old_public = versions.old.map(public_symbol);
        let new_public = versions.new.map(public_symbol);
        let move_info = self.moves.get(change.id).cloned();
        let relocated = move_info.as_ref().is_some_and(|info| info.kind.relocates());
        let path = if versions.new.is_some() {
            versions.new_path
        } else {
            versions.old_path
        };
        let category = classify_symbol(&ClassifyInput {
            display_name: &change.symbol.display_name,
            kind: &change.symbol.kind,
            path,
            old_public,
            new_public,
            contract_changed,
            pure_move: relocated && material_same && !contract_changed && old_public == new_public,
            chore_only: material_same && !contract_changed,
        });
        // Signatures only for one id present on both sides (never for an added symbol).
        let signatures = change
            .versions
            .old
            .zip(change.versions.new)
            .filter(|(old, new)| old.contract.surface != new.contract.surface);
        SymbolImpactMeta {
            category,
            visibility: visibility_label(&change.symbol.visibility),
            old_signature: signatures.map(|(old, _)| old.contract.surface.clone()),
            new_signature: signatures.map(|(_, new)| new.contract.surface.clone()),
            callers: callers
                .now
                .iter()
                .take(MAX_CALLER_NAMES)
                .filter_map(|id| self.current.symbols.get(*id))
                .map(|caller| caller.display_name.clone())
                .collect(),
            caller_count: callers.now.len(),
            adapted_callers: callers
                .adapted
                .iter()
                .take(MAX_ADAPTED_CALLERS)
                .filter_map(|id| self.adapted_caller(id, versions))
                .collect(),
            unchanged_callers: callers
                .unchanged
                .iter()
                .take(MAX_UNCHANGED_CALLERS)
                .filter_map(|id| self.caller_ref(id))
                .collect(),
            move_info,
            diff_lines: symbol_diff_lines(
                versions.old.map(|symbol| symbol.body.as_str()),
                versions.new.map(|symbol| symbol.body.as_str()),
            ),
            entry: entry_hint(change),
        }
    }

    /// A caller modified in this commit, with the diff of its (adapted) call site.
    fn adapted_caller(&self, id: &str, target: Versions<'a>) -> Option<AdaptedCaller> {
        let caller = self.changes.get(id)?;
        let versions = effective(caller, self.partner(caller));
        let new = versions.new?;
        let focus: Vec<&str> = [target.old, target.new]
            .into_iter()
            .flatten()
            .map(|symbol| symbol.display_name.as_str())
            .collect();
        Some(AdaptedCaller {
            symbol_id: caller.id.to_owned(),
            name: new.display_name.clone(),
            path: versions.new_path.to_owned(),
            diff_lines: caller_snippet(
                versions.old.map_or("", |symbol| symbol.body.as_str()),
                &new.body,
                &focus,
            ),
        })
    }

    fn caller_ref(&self, id: &str) -> Option<CallerRef> {
        let symbol = self.current.symbols.get(id)?;
        Some(CallerRef {
            symbol_id: id.to_owned(),
            name: symbol.display_name.clone(),
            path: path_in(self.current, Some(symbol)).to_owned(),
        })
    }

    fn populate(&self, impact: &mut CommitImpact) {
        let mut impacted = BTreeSet::new();
        let mut adapted = BTreeSet::new();
        let mut unchanged = BTreeSet::new();
        for change in self.changes.values() {
            let callers = self.caller_sets(change);
            let meta = self.meta(change, &callers);
            tally(&mut impact.summary, change, &meta);
            record_refactor(&mut impact.refactors, change, &meta);
            impacted.extend(callers.now);
            adapted.extend(callers.adapted);
            unchanged.extend(callers.unchanged);
            impact.symbols.insert(change.id.to_owned(), meta);
        }
        impact.summary.callers_impacted = impacted.len();
        impact.summary.callers_adapted = adapted.len();
        impact.summary.callers_unchanged = unchanged.len();
    }
}

/// Row identity of a change whose body and contract are unchanged: `diff_refs` omits it.
fn entry_hint(change: &Change<'_>) -> Option<EntryHint> {
    let (old, new) = change.versions.old.zip(change.versions.new)?;
    (old.body == new.body && old.contract.contract_hash == new.contract.contract_hash).then(|| {
        EntryHint {
            name: new.display_name.clone(),
            kind: new.kind.clone(),
            path: change.versions.new_path.to_owned(),
        }
    })
}

fn tally(summary: &mut CommitImpactSummary, change: &Change<'_>, meta: &SymbolImpactMeta) {
    let Versions { old, new, .. } = change.versions;
    match (old, new) {
        (None, Some(_)) => summary.symbols_added += 1,
        (Some(_), Some(_)) => summary.symbols_modified += 1,
        (Some(_), None) => summary.symbols_removed += 1,
        (None, None) => {}
    }
    summary.contracts_changed += usize::from(
        old.map(|symbol| &symbol.contract.surface) != new.map(|symbol| &symbol.contract.surface),
    );
    match meta.category {
        ChangeCategory::PublicApi => summary.public_api_changed += 1,
        ChangeCategory::InternalContract => summary.internal_contracts_changed += 1,
        ChangeCategory::Move => {}
        ChangeCategory::Ui => summary.ui_changed += 1,
        ChangeCategory::Logic => summary.logic_changed += 1,
        ChangeCategory::Test => summary.tests_changed += 1,
        ChangeCategory::Chore => summary.chores_changed += 1,
    }
    if new.is_some() {
        match meta.move_info.as_ref().map(|info| info.kind) {
            Some(MoveKind::PureMove | MoveKind::FileRelocated) => summary.moves_pure += 1,
            Some(MoveKind::MovedEdited) => summary.moves_edited += 1,
            _ => {}
        }
    }
}

fn record_refactor(refactors: &mut RefactorSummary, change: &Change<'_>, meta: &SymbolImpactMeta) {
    let Some(info) = meta.move_info.as_ref() else {
        return;
    };
    // A cross-file move is recorded once, on its added id; an inlined helper is removed.
    if change.versions.new.is_none() && info.kind != MoveKind::InlinedHelper {
        return;
    }
    match info.kind {
        MoveKind::PureMove | MoveKind::FileRelocated => refactors.pure_move_count += 1,
        MoveKind::Reordered => refactors.reordered_count += 1,
        MoveKind::SymbolRenamed => refactors.renames.push(RenameRecord {
            symbol_id: change.id.to_owned(),
            old_name: info.old_name.clone(),
            new_name: info.new_name.clone(),
            path: info.to_path.clone(),
            adapted_caller_count: meta.adapted_callers.len(),
        }),
        MoveKind::ScopeMoved => refactors.scope_moves.push(ScopeMoveRecord {
            symbol_id: change.id.to_owned(),
            name: info.new_name.clone(),
            path: info.to_path.clone(),
            old_parent: info.old_parent.clone(),
            new_parent: info.new_parent.clone(),
            old_visibility: info.old_visibility.clone(),
            new_visibility: info.new_visibility.clone(),
        }),
        MoveKind::ExtractedHelper | MoveKind::InlinedHelper => {
            refactors.extractions.push(extraction_record(change, info));
        }
        MoveKind::MovedEdited => {}
    }
}

/// `net_lines`: total line change of caller plus helper across the extraction / inlining.
fn extraction_record(change: &Change<'_>, info: &MoveInfo) -> ExtractionRecord {
    let helper_lines = i64::try_from(line_count(&change.symbol.body)).unwrap_or(i64::MAX);
    let caller_id = info.related_symbol_id.clone().unwrap_or_default();
    let extracted = info.kind == MoveKind::ExtractedHelper;
    let (from_symbol_id, to_symbol_id, net_lines) = if extracted {
        (
            caller_id,
            change.id.to_owned(),
            info.lines_delta.saturating_add(helper_lines),
        )
    } else {
        (
            change.id.to_owned(),
            caller_id,
            info.lines_delta.saturating_sub(helper_lines),
        )
    };
    ExtractionRecord {
        from_symbol: info.old_name.clone(),
        to_symbol: info.new_name.clone(),
        from_symbol_id,
        to_symbol_id,
        kind: info.kind,
        path: info.to_path.clone(),
        net_lines,
    }
}

/// Classify, pair, diff and caller-map every changed symbol between two snapshots.
pub(crate) fn analyze_snapshots(
    previous: &Snapshot,
    current: &Snapshot,
    changed_symbol_ids: &[String],
) -> CommitImpact {
    let mut impact = CommitImpact::default();
    let changes = collect_changes(previous, current, changed_symbol_ids);
    if changes.is_empty() {
        return impact;
    }
    let pairs = pair_cross_id_moves(&changes);
    let mut moves = detect_moves(&changes, &pairs);
    detect_helpers(&changes, &pairs, &mut moves);
    detect_file_moves(
        previous,
        current,
        &changes,
        &mut moves,
        &mut impact.refactors,
    );
    let targets: BTreeSet<&str> = changes.keys().copied().collect();
    let callers_now = callers_of(current, &targets);
    let callers_before = callers_of(previous, &targets);
    let analysis = Analysis {
        current,
        changes,
        pairs,
        moves,
        callers_now,
        callers_before,
    };
    analysis.populate(&mut impact);
    impact
}

#[cfg(test)]
mod tests {
    use super::DiffLineKind::{Add, Ctx, Del, Gap};
    use super::{
        CallerRef, ChangeCategory, ClassifyInput, CommitImpact, DiffLine, DiffLineKind,
        ExtractionRecord, FileMerge, FileRelocation, FileSplit, MergeSource, MoveKind,
        RenameRecord, ScopeMoveRecord, SplitTarget, analyze_commit_impact, analyze_snapshots,
        caller_snippet, classify_symbol, is_public, symbol_diff_lines,
    };
    use sace_engine::ObjectStore;
    use sace_model::{
        Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion,
    };
    use sace_store_sqlite::SqliteStore;
    use std::collections::BTreeSet;

    fn symbol(id: &str, signature: &str, targets: &[&str]) -> SymbolVersion {
        let mut version = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: "fixture".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("{signature} {{}}"),
            doc: String::new(),
            contract: Contract::new("rust", signature),
            refs: targets
                .iter()
                .map(|target| DependencyEdge {
                    to: (*target).into(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        version.rehash();
        version
    }

    /// A fixture symbol with an explicit name, container, visibility and body; its contract
    /// is the first non-comment body line.
    fn version(
        id: &str,
        name: &str,
        container: &str,
        visibility: &str,
        body: &str,
    ) -> SymbolVersion {
        let signature = body
            .lines()
            .find(|line| !line.trim_start().starts_with("//"))
            .unwrap_or_default()
            .trim_end_matches(" {");
        let mut version = symbol(id, signature, &[]);
        version.display_name = name.into();
        version.container_id = container.into();
        version.visibility = visibility.into();
        version.body = body.into();
        version.rehash();
        version
    }

    fn calling(mut version: SymbolVersion, targets: &[&str]) -> SymbolVersion {
        version.refs = targets
            .iter()
            .map(|target| DependencyEdge {
                to: (*target).into(),
                kind: EdgeKind::Calls,
            })
            .collect();
        version.rehash();
        version
    }

    fn work_body(name: &str) -> String {
        format!("fn {name}() {{\n    work();\n}}")
    }

    fn snapshot(files: &[(&str, &str)], symbols: Vec<SymbolVersion>) -> Snapshot {
        let mut snapshot = Snapshot::default();
        for (container_id, path) in files {
            let container = Container {
                container_id: (*container_id).into(),
                language: "rust".into(),
                kind: "file".into(),
                path_meta: (*path).into(),
                members: Vec::new(),
                dep_order: Vec::new(),
                external_imports: Vec::new(),
                ordering_sensitive: false,
                order_ver: 0,
                container_hash: String::new(),
            };
            snapshot
                .containers
                .insert((*container_id).into(), container);
        }
        for version in symbols {
            snapshot.symbols.insert(version.symbol_id.clone(), version);
        }
        snapshot
    }

    fn analyze(previous: &Snapshot, current: &Snapshot, ids: &[&str]) -> CommitImpact {
        let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        analyze_snapshots(previous, current, &ids)
    }

    fn kinds(lines: &[DiffLine]) -> Vec<DiffLineKind> {
        lines.iter().map(|line| line.kind).collect()
    }

    fn category(impact: &CommitImpact, id: &str) -> Option<ChangeCategory> {
        impact.symbols.get(id).map(|meta| meta.category)
    }

    fn move_kind(impact: &CommitImpact, id: &str) -> Option<MoveKind> {
        impact
            .symbols
            .get(id)
            .and_then(|meta| meta.move_info.as_ref())
            .map(|info| info.kind)
    }

    #[test]
    fn classifies_every_category_in_review_priority() {
        let base = ClassifyInput {
            display_name: "helper",
            kind: "function",
            path: "src/lib.rs",
            old_public: Some(false),
            new_public: Some(false),
            ..ClassifyInput::default()
        };
        let public = ClassifyInput {
            old_public: Some(true),
            new_public: Some(true),
            ..base
        };
        let changed = |input: ClassifyInput<'static>| ClassifyInput {
            contract_changed: true,
            ..input
        };
        assert_eq!(classify_symbol(&base), ChangeCategory::Logic);
        assert_eq!(classify_symbol(&public), ChangeCategory::Logic);
        assert_eq!(classify_symbol(&changed(public)), ChangeCategory::PublicApi);
        for (old_public, new_public) in [
            (None, Some(true)),
            (Some(true), None),
            (Some(false), Some(true)),
            (Some(true), Some(false)),
        ] {
            let input = ClassifyInput {
                old_public,
                new_public,
                ..base
            };
            assert_eq!(classify_symbol(&input), ChangeCategory::PublicApi);
        }
        assert_eq!(
            classify_symbol(&changed(base)),
            ChangeCategory::InternalContract
        );
        let added = ClassifyInput {
            old_public: None,
            ..changed(base)
        };
        assert_eq!(classify_symbol(&added), ChangeCategory::Logic);
        let moved = ClassifyInput {
            pure_move: true,
            ..changed(public)
        };
        assert_eq!(classify_symbol(&moved), ChangeCategory::Move);
        let chore = ClassifyInput {
            chore_only: true,
            ..base
        };
        assert_eq!(classify_symbol(&chore), ChangeCategory::Chore);
        let ui_chore = ClassifyInput {
            path: "web/App.tsx",
            ..chore
        };
        assert_eq!(classify_symbol(&ui_chore), ChangeCategory::Chore);
    }

    #[test]
    fn classifies_ui_test_and_import_symbols_by_path_name_and_kind() {
        let base = ClassifyInput {
            display_name: "helper",
            kind: "function",
            path: "src/lib.rs",
            old_public: Some(true),
            new_public: Some(true),
            contract_changed: true,
            ..ClassifyInput::default()
        };
        let logic = ClassifyInput {
            contract_changed: false,
            ..base
        };
        for path in [
            "crates/sace-server/src/ui_v3/app.rs",
            "src/theme_css.rs",
            "src/page_html.rs",
            "src/app_js.rs",
            "web/app.css",
            "web/index.HTML",
            "web/App.tsx",
            "web/App.jsx",
            "web/App.vue",
            "web/App.svelte",
        ] {
            let input = ClassifyInput { path, ..logic };
            assert_eq!(classify_symbol(&input), ChangeCategory::Ui, "{path}");
        }
        for display_name in ["render_table", "CSS", "HTML_SHELL"] {
            let input = ClassifyInput {
                display_name,
                ..logic
            };
            assert_eq!(
                classify_symbol(&input),
                ChangeCategory::Ui,
                "{display_name}"
            );
        }
        for path in [
            "src/tests/helpers.rs",
            "tests/helpers.rs",
            "src/helper_test.go",
            "src/helper.test.ts",
            "src/helper.spec.ts",
        ] {
            let input = ClassifyInput { path, ..base };
            assert_eq!(classify_symbol(&input), ChangeCategory::Test, "{path}");
        }
        for display_name in ["tests", "test_helper"] {
            let input = ClassifyInput {
                display_name,
                ..base
            };
            assert_eq!(
                classify_symbol(&input),
                ChangeCategory::Test,
                "{display_name}"
            );
        }
        for (kind, display_name) in [
            ("use", "use std::fmt"),
            ("use_declaration", "fmt"),
            ("import_statement", "react"),
            ("function", "imports"),
            ("function", "import React"),
        ] {
            let input = ClassifyInput {
                display_name,
                kind,
                ..base
            };
            assert_eq!(
                classify_symbol(&input),
                ChangeCategory::Chore,
                "{kind} {display_name}"
            );
        }
        for (kind, display_name) in [("function", "important"), ("clause", "helper")] {
            let input = ClassifyInput {
                display_name,
                kind,
                ..logic
            };
            assert_eq!(
                classify_symbol(&input),
                ChangeCategory::Logic,
                "{kind} {display_name}"
            );
        }
    }

    #[test]
    fn categories_and_move_kinds_serialize_in_snake_case_review_order() {
        let ordered = [
            ChangeCategory::PublicApi,
            ChangeCategory::InternalContract,
            ChangeCategory::Move,
            ChangeCategory::Ui,
            ChangeCategory::Logic,
            ChangeCategory::Test,
            ChangeCategory::Chore,
        ];
        assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));
        let names: Vec<_> = ordered
            .iter()
            .map(|category| serde_json::to_value(category).ok())
            .collect();
        let expected = [
            "public_api",
            "internal_contract",
            "move",
            "ui",
            "logic",
            "test",
            "chore",
        ]
        .map(|name| Some(serde_json::json!(name)));
        assert_eq!(names, expected);
        let kinds = [
            MoveKind::PureMove,
            MoveKind::MovedEdited,
            MoveKind::FileRelocated,
            MoveKind::SymbolRenamed,
            MoveKind::ScopeMoved,
            MoveKind::ExtractedHelper,
            MoveKind::InlinedHelper,
            MoveKind::Reordered,
        ]
        .map(|kind| serde_json::to_value(kind).ok());
        let expected = [
            "pure_move",
            "moved_edited",
            "file_relocated",
            "symbol_renamed",
            "scope_moved",
            "extracted_helper",
            "inlined_helper",
            "reordered",
        ]
        .map(|name| Some(serde_json::json!(name)));
        assert_eq!(kinds, expected);
        let lines = [Ctx, Del, Add, Gap].map(|kind| serde_json::to_value(kind).ok());
        let expected = ["ctx", "del", "add", "gap"].map(|name| Some(serde_json::json!(name)));
        assert_eq!(lines, expected);
    }

    #[test]
    fn detects_public_exports_from_visibility_or_surface() {
        assert!(is_public("pub", "fn x()"));
        assert!(is_public("export", ""));
        assert!(!is_public("pub(crate)", "pub(crate) fn x()"));
        assert!(!is_public("private", "fn x()"));
        assert!(is_public(
            "",
            "#[derive(Debug, Clone)] #[serde(rename_all = \"snake_case\")] pub struct X;"
        ));
        assert!(is_public("", "/// Docs.\npub fn x()"));
        assert!(is_public("", "export function x(): void"));
        assert!(!is_public("", "fn x()"));
        assert!(!is_public("", "#[derive(Debug)] struct X { pub a: u32 }"));
    }

    #[test]
    fn diff_lines_are_lcs_hunks_with_context_gaps_and_token_highlights() {
        let step_line = |step: usize| format!("    step({step});");
        let old_lines = (0..10).map(step_line).collect::<Vec<_>>().join("\n");
        let new_lines = [0, 1, 2, 3, 4, 50, 6, 7, 8, 9].map(step_line).join("\n");
        let old = format!("fn run() {{\n{old_lines}\n}}");
        let new = format!("fn run() {{\n{new_lines}\n    done();\n}}");
        let lines = symbol_diff_lines(Some(&old), Some(&new));
        assert_eq!(
            kinds(&lines),
            [Gap, Ctx, Ctx, Del, Add, Ctx, Ctx, Ctx, Ctx, Add, Ctx]
        );
        assert_eq!(lines[0].text, "⋯ 4 unchanged lines ⋯");
        assert_eq!(lines[3].text, "    step(5);");
        assert_eq!(lines[3].highlights, [[9, 10]]);
        assert_eq!(lines[4].text, "    step(50);");
        assert_eq!(lines[4].highlights, [[9, 11]]);
        assert_eq!(lines[9].text, "    done();");
        assert!(lines[9].highlights.is_empty());
        assert!(lines.iter().all(|line| !line.text.starts_with("@@")));

        let long = (0..250)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let added = symbol_diff_lines(None, Some(&long));
        assert_eq!(added.len(), 201);
        assert!(added.iter().take(200).all(|line| line.kind == Add));
        assert_eq!(
            added.last().map(|line| (line.kind, line.text.as_str())),
            Some((Gap, "⋯ 50 more lines ⋯"))
        );
        assert_eq!(kinds(&symbol_diff_lines(Some("a\nb"), None)), [Del, Del]);
        assert!(symbol_diff_lines(Some("same"), Some("same")).is_empty());
        assert!(symbol_diff_lines(None, None).is_empty());
    }

    #[test]
    fn caller_snippets_stay_compact_around_the_call_site() {
        let site = |line: usize, unrelated: &str, call: &str| match line {
            3 => format!("    let a = {unrelated};"),
            30 => format!("    {call}(30);"),
            _ => format!("    step({line});"),
        };
        let old: Vec<String> = (0..40).map(|line| site(line, "1", "old_name")).collect();
        let new: Vec<String> = (0..40).map(|line| site(line, "2", "new_name")).collect();
        let snippet = caller_snippet(&old.join("\n"), &new.join("\n"), &["old_name", "new_name"]);
        assert_eq!(snippet.len(), 12);
        assert!(
            snippet
                .iter()
                .any(|line| line.kind == Del && line.text == "    old_name(30);")
        );
        assert!(
            snippet
                .iter()
                .any(|line| line.kind == Add && line.text == "    new_name(30);")
        );
        let short = caller_snippet("a\nb", "a\nc", &[]);
        assert_eq!(kinds(&short), [Ctx, Del, Add]);
    }

    #[test]
    fn same_id_container_moves_are_pure_or_edited() {
        let files = [("ctr_a", "src/a.rs"), ("ctr_b", "src/b.rs")];
        let mover = version(
            "mover",
            "mover",
            "ctr_a",
            "pub(crate)",
            "fn mover() {\n    one();\n}",
        );
        let editor = version(
            "editor",
            "editor",
            "ctr_a",
            "pub(crate)",
            "fn editor() {\n    two();\n}",
        );
        let stay = version("stay", "stay", "ctr_a", "pub(crate)", "fn stay() {}");
        let previous = snapshot(&files, vec![mover.clone(), editor, stay.clone()]);
        let edited_body = "fn editor() {\n    two();\n    three();\n}";
        let edited = version("editor", "editor", "ctr_b", "pub(crate)", edited_body);
        let current = snapshot(&files, vec![mover.moved("ctr_b"), edited, stay]);
        let impact = analyze(&previous, &current, &["mover", "editor"]);

        let mover_meta = &impact.symbols["mover"];
        assert_eq!(mover_meta.category, ChangeCategory::Move);
        assert_eq!(
            mover_meta.move_info.as_ref().map(|info| (
                info.kind,
                info.from_path.as_str(),
                info.to_path.as_str(),
                info.body_changed
            )),
            Some((MoveKind::PureMove, "src/a.rs", "src/b.rs", false))
        );
        assert!(mover_meta.diff_lines.is_empty());
        assert!(mover_meta.entry.is_some());
        let editor_meta = &impact.symbols["editor"];
        assert_eq!(editor_meta.category, ChangeCategory::Logic);
        assert_eq!(
            editor_meta.move_info.as_ref().map(|info| (
                info.kind,
                info.body_changed,
                info.lines_delta
            )),
            Some((MoveKind::MovedEdited, true, 1))
        );
        assert_eq!(kinds(&editor_meta.diff_lines), [Ctx, Ctx, Add, Ctx]);
        assert_eq!(editor_meta.entry, None);
        assert_eq!(editor_meta.old_signature, None);
        assert_eq!(
            (impact.summary.moves_pure, impact.summary.moves_edited),
            (1, 1)
        );
        assert_eq!(impact.refactors.pure_move_count, 1);
        assert!(impact.refactors.file_relocations.is_empty());
        assert!(impact.refactors.file_splits.is_empty());
        assert!(impact.refactors.file_merges.is_empty());
    }

    #[test]
    fn cross_id_file_relocation_pairs_removed_and_added_ids() {
        let files = [("ctr_old", "src/old.rs"), ("ctr_new", "src/new.rs")];
        let old_alpha = version(
            "old_alpha",
            "alpha",
            "ctr_old",
            "pub",
            "pub fn alpha() {\n    1\n}",
        );
        let old_beta = version(
            "old_beta",
            "beta",
            "ctr_old",
            "pub",
            "pub fn beta() {\n    2\n}",
        );
        let previous = snapshot(&files, vec![old_alpha.clone(), old_beta.clone()]);
        let relocated = |old: &SymbolVersion, id: &str| {
            let mut new = old.moved("ctr_new");
            new.symbol_id = id.into();
            new.rehash();
            new
        };
        let current = snapshot(
            &files,
            vec![
                old_alpha.deleted(),
                old_beta.deleted(),
                relocated(&old_alpha, "new_alpha"),
                relocated(&old_beta, "new_beta"),
            ],
        );
        let ids = ["old_alpha", "old_beta", "new_alpha", "new_beta"];
        let impact = analyze(&previous, &current, &ids);

        for id in ids {
            assert_eq!(category(&impact, id), Some(ChangeCategory::Move), "{id}");
            assert_eq!(
                move_kind(&impact, id),
                Some(MoveKind::FileRelocated),
                "{id}"
            );
        }
        let alpha = &impact.symbols["new_alpha"];
        assert_eq!(
            alpha
                .move_info
                .as_ref()
                .and_then(|info| info.related_symbol_id.as_deref()),
            Some("old_alpha")
        );
        assert_eq!(alpha.old_signature, None);
        assert_eq!(
            impact.refactors.file_relocations,
            [FileRelocation {
                from_path: "src/old.rs".into(),
                to_path: "src/new.rs".into(),
                symbol_count: 2,
                body_edits: 0,
            }]
        );
        assert_eq!(impact.refactors.pure_move_count, 2);
        assert_eq!(impact.summary.moves_pure, 2);
        assert_eq!(impact.summary.public_api_changed, 0);
        assert_eq!(
            (impact.summary.symbols_added, impact.summary.symbols_removed),
            (2, 2)
        );
    }

    #[test]
    fn file_splits_and_merges_group_cross_file_moves() {
        let files = [
            ("ctr_big", "src/big.rs"),
            ("ctr_x", "src/x.rs"),
            ("ctr_y", "src/y.rs"),
            ("ctr_m1", "src/m1.rs"),
            ("ctr_m2", "src/m2.rs"),
            ("ctr_merged", "src/merged.rs"),
        ];
        let sources = [
            ("s_one", "one", "ctr_big"),
            ("s_two", "two", "ctr_big"),
            ("s_three", "three", "ctr_m1"),
            ("s_four", "four", "ctr_m2"),
        ];
        let targets = [
            ("t_one", "one", "ctr_x"),
            ("t_two", "two", "ctr_y"),
            ("t_three", "three", "ctr_merged"),
            ("t_four", "four", "ctr_merged"),
        ];
        let build = |(id, name, container): &(&str, &str, &str)| {
            version(id, name, container, "pub(crate)", &work_body(name))
        };
        let old: Vec<_> = sources.iter().map(build).collect();
        let mut now: Vec<_> = old.iter().map(SymbolVersion::deleted).collect();
        now.extend(targets.iter().map(build));
        let ids: Vec<&str> = sources
            .iter()
            .chain(&targets)
            .map(|(id, _, _)| *id)
            .collect();
        let impact = analyze(&snapshot(&files, old), &snapshot(&files, now), &ids);

        let target = |to_path: &str| SplitTarget {
            to_path: to_path.into(),
            symbol_count: 1,
            pure_count: 1,
            edited_count: 0,
        };
        assert_eq!(
            impact.refactors.file_splits,
            [FileSplit {
                from_path: "src/big.rs".into(),
                targets: vec![target("src/x.rs"), target("src/y.rs")],
            }]
        );
        let source = |from_path: &str| MergeSource {
            from_path: from_path.into(),
            symbol_count: 1,
            file_removed: true,
        };
        assert_eq!(
            impact.refactors.file_merges,
            [FileMerge {
                to_path: "src/merged.rs".into(),
                sources: vec![source("src/m1.rs"), source("src/m2.rs")],
                pure_count: 2,
                edited_count: 0,
            }]
        );
        assert!(impact.refactors.file_relocations.is_empty());
        assert_eq!(move_kind(&impact, "t_three"), Some(MoveKind::PureMove));
        assert_eq!(impact.refactors.pure_move_count, 4);
    }

    #[test]
    fn renames_report_adapted_and_unchanged_callers() {
        let files = [("ctr_lib", "src/lib.rs")];
        let site = |id: &str, body: &str| {
            calling(version(id, id, "ctr_lib", "pub(crate)", body), &["target"])
        };
        let stale_site = site("stale_site", "fn stale_site() -> u32 {\n    old_name()\n}");
        let previous = snapshot(
            &files,
            vec![
                version(
                    "target",
                    "old_name",
                    "ctr_lib",
                    "pub",
                    "pub fn old_name() -> u32 {\n    7\n}",
                ),
                site(
                    "adapted_site",
                    "fn adapted_site() -> u32 {\n    let base = 1;\n    old_name() + base\n}",
                ),
                stale_site.clone(),
            ],
        );
        let current = snapshot(
            &files,
            vec![
                version(
                    "target",
                    "new_name",
                    "ctr_lib",
                    "pub",
                    "pub fn new_name() -> u32 {\n    7\n}",
                ),
                site(
                    "adapted_site",
                    "fn adapted_site() -> u32 {\n    let base = 1;\n    new_name() + base\n}",
                ),
                stale_site,
            ],
        );
        let impact = analyze(&previous, &current, &["target", "adapted_site"]);

        let meta = &impact.symbols["target"];
        assert_eq!(meta.category, ChangeCategory::Move);
        assert_eq!(
            meta.move_info.as_ref().map(|info| (
                info.kind,
                info.old_name.as_str(),
                info.new_name.as_str(),
                info.body_changed
            )),
            Some((MoveKind::SymbolRenamed, "old_name", "new_name", false))
        );
        assert_eq!(
            meta.old_signature.as_deref(),
            Some("pub fn old_name() -> u32")
        );
        assert_eq!(
            meta.new_signature.as_deref(),
            Some("pub fn new_name() -> u32")
        );
        assert_eq!(meta.caller_count, 2);
        assert_eq!(
            meta.unchanged_callers,
            [CallerRef {
                symbol_id: "stale_site".into(),
                name: "stale_site".into(),
                path: "src/lib.rs".into(),
            }]
        );
        assert_eq!(meta.adapted_callers.len(), 1);
        let adapted = &meta.adapted_callers[0];
        assert_eq!(adapted.symbol_id, "adapted_site");
        assert_eq!(kinds(&adapted.diff_lines), [Ctx, Ctx, Del, Add, Ctx]);
        assert_eq!(adapted.diff_lines[2].text, "    old_name() + base");
        assert_eq!(adapted.diff_lines[2].highlights, [[4, 12]]);
        assert_eq!(adapted.diff_lines[3].highlights, [[4, 12]]);
        assert_eq!(
            impact.refactors.renames,
            [RenameRecord {
                symbol_id: "target".into(),
                old_name: "old_name".into(),
                new_name: "new_name".into(),
                path: "src/lib.rs".into(),
                adapted_caller_count: 1,
            }]
        );
        assert_eq!(
            (
                impact.summary.callers_adapted,
                impact.summary.callers_unchanged
            ),
            (1, 1)
        );
        assert_eq!(
            category(&impact, "adapted_site"),
            Some(ChangeCategory::Logic)
        );
    }

    #[test]
    fn scope_moves_and_visibility_promotion() {
        let files = [("ctr_lib", "src/lib.rs")];
        let body = "pub(crate) fn method() {\n    run();\n}";
        let method = version("method", "method", "ctr_lib", "pub(crate)", body);
        let body = "pub(crate) fn promoted() {\n    run();\n}";
        let promoted = version("promoted", "promoted", "ctr_lib", "pub(crate)", body);
        let previous = snapshot(&files, vec![method.clone(), promoted]);
        let mut nested = method;
        nested.parent_id = Some("impl_Engine".into());
        nested.rehash();
        let body = "pub fn promoted() {\n    run();\n}";
        let exported = version("promoted", "promoted", "ctr_lib", "pub", body);
        let current = snapshot(&files, vec![nested, exported]);
        let impact = analyze(&previous, &current, &["method", "promoted"]);

        assert_eq!(category(&impact, "method"), Some(ChangeCategory::Move));
        assert_eq!(move_kind(&impact, "method"), Some(MoveKind::ScopeMoved));
        assert!(impact.symbols["method"].entry.is_some());
        assert_eq!(
            category(&impact, "promoted"),
            Some(ChangeCategory::PublicApi)
        );
        assert_eq!(move_kind(&impact, "promoted"), Some(MoveKind::ScopeMoved));
        let record =
            |symbol_id: &str, new_parent: Option<&str>, new_visibility: &str| ScopeMoveRecord {
                symbol_id: symbol_id.into(),
                name: symbol_id.into(),
                path: "src/lib.rs".into(),
                old_parent: None,
                new_parent: new_parent.map(str::to_owned),
                old_visibility: "pub(crate)".into(),
                new_visibility: new_visibility.into(),
            };
        assert_eq!(
            impact.refactors.scope_moves,
            [
                record("method", Some("impl_Engine"), "pub(crate)"),
                record("promoted", None, "pub"),
            ]
        );
        assert_eq!(impact.summary.public_api_changed, 1);
    }

    #[test]
    fn extracted_and_inlined_helpers_link_to_their_caller() {
        let files = [("ctr_lib", "src/lib.rs")];
        let long =
            "fn big() {\n    let a = 1;\n    let b = 2;\n    let c = a + b;\n    report(c);\n}";
        let short = "fn big() {\n    let c = helper();\n    report(c);\n}";
        let helper = "fn helper() -> u32 {\n    let a = 1;\n    let b = 2;\n    a + b\n}";
        let inline = snapshot(
            &files,
            vec![version("big", "big", "ctr_lib", "pub(crate)", long)],
        );
        let extracted = snapshot(
            &files,
            vec![
                calling(
                    version("big", "big", "ctr_lib", "pub(crate)", short),
                    &["helper"],
                ),
                version("helper", "helper", "ctr_lib", "pub(crate)", helper),
            ],
        );
        let record = |kind, from: &str, to: &str, net_lines| ExtractionRecord {
            from_symbol: from.into(),
            to_symbol: to.into(),
            from_symbol_id: from.into(),
            to_symbol_id: to.into(),
            kind,
            path: "src/lib.rs".into(),
            net_lines,
        };
        let adapted = |impact: &CommitImpact| -> Vec<String> {
            impact.symbols["helper"]
                .adapted_callers
                .iter()
                .map(|caller| caller.symbol_id.clone())
                .collect()
        };

        let impact = analyze(&inline, &extracted, &["big", "helper"]);
        let info = impact.symbols["helper"].move_info.as_ref();
        assert_eq!(
            info.map(|info| (
                info.kind,
                info.related_symbol_id.as_deref(),
                info.lines_delta
            )),
            Some((MoveKind::ExtractedHelper, Some("big"), -2))
        );
        let expected = record(MoveKind::ExtractedHelper, "big", "helper", 3);
        assert_eq!(impact.refactors.extractions, [expected]);
        assert_eq!(category(&impact, "helper"), Some(ChangeCategory::Logic));
        assert_eq!(adapted(&impact), ["big"]);
        assert_eq!(kinds(&impact.symbols["helper"].diff_lines), [Add; 5]);

        let impact = analyze(&extracted, &inline, &["big", "helper"]);
        let info = impact.symbols["helper"].move_info.as_ref();
        assert_eq!(
            info.map(|info| (
                info.kind,
                info.related_symbol_id.as_deref(),
                info.lines_delta
            )),
            Some((MoveKind::InlinedHelper, Some("big"), 2))
        );
        let expected = record(MoveKind::InlinedHelper, "helper", "big", -3);
        assert_eq!(impact.refactors.extractions, [expected]);
        assert_eq!(adapted(&impact), ["big"]);
        assert_eq!(kinds(&impact.symbols["helper"].diff_lines), [Del; 5]);
    }

    #[test]
    fn reorders_doc_edits_and_imports_are_chores() {
        let files = [("ctr_lib", "src/lib.rs")];
        let ranked = version(
            "ranked",
            "ranked",
            "ctr_lib",
            "pub(crate)",
            "fn ranked() {}",
        );
        let body = "fn documented() {\n    run();\n}";
        let documented = version("documented", "documented", "ctr_lib", "pub(crate)", body);
        let mut import = version(
            "imports",
            "use std::fmt",
            "ctr_lib",
            "private",
            "use std::fmt;",
        );
        import.kind = "use".into();
        import.rehash();
        let previous = snapshot(&files, vec![ranked.clone(), documented, import.clone()]);
        let mut reranked = ranked;
        reranked.order_rank = 5;
        reranked.rehash();
        let body = "/// Runs it.\nfn documented() {\n    // Why: it matters.\n    run();\n}";
        let redocumented = version("documented", "documented", "ctr_lib", "pub(crate)", body);
        let mut reimport = import;
        reimport.body = "use std::fmt::{self, Write};".into();
        reimport.rehash();
        let current = snapshot(&files, vec![reranked, redocumented, reimport]);
        let impact = analyze(&previous, &current, &["ranked", "documented", "imports"]);

        for id in ["ranked", "documented", "imports"] {
            assert_eq!(category(&impact, id), Some(ChangeCategory::Chore), "{id}");
        }
        assert_eq!(move_kind(&impact, "ranked"), Some(MoveKind::Reordered));
        assert!(impact.symbols["ranked"].diff_lines.is_empty());
        assert!(impact.symbols["ranked"].entry.is_some());
        assert_eq!(
            kinds(&impact.symbols["documented"].diff_lines),
            [Add, Ctx, Add, Ctx, Ctx]
        );
        assert_eq!(impact.refactors.reordered_count, 1);
        assert_eq!(impact.summary.chores_changed, 3);
    }

    fn store_fixture_impact() -> Result<CommitImpact, sace_engine::StoreError> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let old_api = symbol("api", "fn api()", &[]);
        let old_test = symbol("test_logic", "fn test_logic()", &[]);
        let removed = symbol("removed", "fn removed()", &[]);
        let mut previous = Snapshot::default();
        for version in [old_api, old_test.clone(), removed.clone()] {
            previous.symbols.insert(version.symbol_id.clone(), version);
        }
        let previous_id = store.put_snapshot(previous)?;
        let parent = store.put_commit(Commit::new(
            vec![],
            previous_id,
            "fixture",
            0,
            BTreeSet::new(),
        ))?;

        let mut changed_test = old_test;
        changed_test.body = "fn test_logic() { assert!(true); }".into();
        changed_test.rehash();
        let mut current = Snapshot::default();
        for version in [
            symbol("api", "fn api(input: u32)", &["api"]),
            changed_test,
            removed.deleted(),
            symbol("added", "fn added()", &[]),
            symbol("dead_caller", "fn dead_caller()", &["api"]).deleted(),
        ] {
            current.symbols.insert(version.symbol_id.clone(), version);
        }
        for index in 0..10 {
            let id = format!("caller_{index}");
            let caller = symbol(&id, "fn caller()", &["api", "test_logic", "removed"]);
            current.symbols.insert(id, caller);
        }

        let changed = ["api", "test_logic", "removed", "added", "api"].map(str::to_owned);
        let commit = Commit::new(
            vec![parent],
            store.put_snapshot(current)?,
            "fixture",
            1,
            changed.iter().cloned().collect(),
        );
        Ok(analyze_commit_impact(&store, &commit, &changed))
    }

    #[test]
    fn analyzes_contract_changes_and_counts_unique_live_callers()
    -> Result<(), sace_engine::StoreError> {
        let impact = store_fixture_impact()?;
        let (summary, impacts) = (&impact.summary, &impact.symbols);

        assert_eq!(summary.contracts_changed, 3);
        assert_eq!(summary.callers_impacted, 10);
        assert_eq!(summary.symbols_added, 1);
        assert_eq!(summary.symbols_modified, 2);
        assert_eq!(summary.symbols_removed, 1);

        let api = &impacts["api"];
        assert_eq!(api.category, ChangeCategory::PublicApi);
        assert_eq!(api.old_signature.as_deref(), Some("fn api()"));
        assert_eq!(api.new_signature.as_deref(), Some("fn api(input: u32)"));
        assert_eq!(api.caller_count, 10);
        assert_eq!(
            api.callers,
            [
                "caller_0", "caller_1", "caller_2", "caller_3", "caller_4", "caller_5", "caller_6",
                "caller_7",
            ]
        );
        let test_logic = &impacts["test_logic"];
        assert_eq!(test_logic.category, ChangeCategory::Test);
        assert_eq!(test_logic.old_signature, None);
        assert_eq!(test_logic.new_signature, None);
        assert_eq!(test_logic.caller_count, 10);
        assert_eq!(impacts["removed"].new_signature, None);
        assert_eq!(impacts["removed"].caller_count, 10);
        assert_eq!(impacts["added"].old_signature, None);
        Ok(())
    }

    #[test]
    fn store_commit_reports_taxonomy_caller_matrix_and_body_diffs()
    -> Result<(), sace_engine::StoreError> {
        let impact = store_fixture_impact()?;
        let summary = &impact.summary;
        assert_eq!(summary.public_api_changed, 3);
        assert_eq!(summary.tests_changed, 1);
        assert_eq!(summary.internal_contracts_changed, 0);
        assert_eq!(summary.callers_adapted, 0);
        assert_eq!(summary.callers_unchanged, 10);
        assert_eq!((summary.moves_pure, summary.moves_edited), (0, 0));

        let api = &impact.symbols["api"];
        assert_eq!(api.visibility, "pub");
        assert_eq!(api.unchanged_callers.len(), 10);
        assert!(api.adapted_callers.is_empty());
        assert_eq!(api.move_info, None);
        assert_eq!(kinds(&api.diff_lines), [Del, Add]);
        assert_eq!(api.diff_lines[1].text, "fn api(input: u32) {}");
        let removed = &impact.symbols["removed"];
        assert_eq!(removed.category, ChangeCategory::PublicApi);
        assert_eq!(kinds(&removed.diff_lines), [Del]);
        let added = &impact.symbols["added"];
        assert_eq!(added.category, ChangeCategory::PublicApi);
        assert_eq!(added.new_signature, None);
        assert_eq!(kinds(&added.diff_lines), [Add]);
        assert_eq!(impact.refactors.pure_move_count, 0);
        Ok(())
    }
}
