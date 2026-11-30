//! Validation: per-symbol syntax checks, container structure (the projection must re-import
//! to exactly the same statements) and snapshot-wide schema checks (duplicate definitions,
//! unknown `REFERENCES` / `ON` targets and columns their known tables do not define).

use crate::lexer::{TokKind, line_of};
use crate::model::{
    ColumnIndex, MemberCtx, NameIndex, RELATION_KINDS, TRIVIA_KIND, base_display, baseline_keys,
    describe, is_migration_path, member_ctxs, members, missing_columns, unknown_column_key,
    unknown_key, validated,
};
use crate::split::partition;
use crate::stmt::{RefRole, code_tokens};
use sace_model::{Diagnostic, Snapshot, SymbolId, SymbolVersion};
use std::cell::OnceCell;
use std::collections::BTreeSet;

/// A diagnostic on `sv` at body line `line` (clamped to 1).
pub fn diag(sv: &SymbolVersion, line: u32, message: String, suggestion: &str) -> Diagnostic {
    Diagnostic {
        symbol_id: sv.symbol_id.clone(),
        line: line.max(1),
        message,
        suggestion: Some(suggestion.to_string()),
    }
}

/// Unbalanced parentheses in `body[s..e]`.
pub fn paren_diags(
    sv: &SymbolVersion,
    s: usize,
    e: usize,
    ctx: &MemberCtx,
    out: &mut Vec<Diagnostic>,
) {
    let body = sv.body.as_str();
    let mut open: Vec<usize> = Vec::new();
    for t in code_tokens(&body[s..e], ctx.dialect) {
        if t.kind != TokKind::Punct {
            continue;
        }
        match t.text {
            "(" => open.push(s + t.start),
            ")" if open.pop().is_none() => {
                out.push(diag(
                    sv,
                    line_of(body, s + t.start),
                    "unbalanced parentheses: unexpected `)`".into(),
                    "remove the stray `)` or add the matching `(`",
                ));
                return;
            }
            _ => {}
        }
    }
    if let Some(&at) = open.first() {
        out.push(diag(
            sv,
            line_of(body, at),
            format!(
                "unbalanced parentheses: `(` opened at line {} is never closed",
                line_of(body, at)
            ),
            "add the missing `)`",
        ));
    }
}

/// Syntax diagnostics of ONE symbol body under `ctx` (1-based lines within the body).
pub fn syntax_diags(sv: &SymbolVersion, ctx: &MemberCtx) -> Vec<Diagnostic> {
    let body = sv.body.as_str();
    let mut out = Vec::new();
    if body.is_empty() {
        out.push(diag(
            sv,
            1,
            "empty SQL symbol body".into(),
            "delete the symbol instead of emptying it",
        ));
        return out;
    }
    let part = partition(body, ctx.dialect, &ctx.delimiter);
    for t in &part.unclosed {
        let what = match t.kind {
            TokKind::Str => "unterminated string literal",
            TokKind::QuotedIdent => "unterminated quoted identifier",
            TokKind::DollarStr => "unterminated dollar-quoted string",
            _ => "unterminated block comment",
        };
        let opener: String = body[t.start..].chars().take(12).collect();
        out.push(diag(
            sv,
            line_of(body, t.start),
            format!(
                "{what} starting with `{}`",
                opener.lines().next().unwrap_or_default()
            ),
            "close it with the matching quote / `$tag$` / `*/`",
        ));
    }
    let code: Vec<_> = part.chunks.iter().filter(|c| c.code.is_some()).collect();
    if code.is_empty() && sv.kind != TRIVIA_KIND {
        out.push(diag(
            sv,
            1,
            "body holds no SQL statement (only comments / whitespace)".into(),
            "write the statement, or delete the symbol",
        ));
    }
    if let Some(second) = code.get(1)
        && let Some((s, _)) = second.code
    {
        let line = line_of(body, s);
        out.push(diag(
            sv,
            line,
            format!("body holds more than one SQL statement (another starts at line {line})"),
            "keep one statement per symbol: move the extra statement into a new symbol (create_symbol with after_symbol_id)",
        ));
    }
    if sv.kind == TRIVIA_KIND && !code.is_empty() {
        out.push(diag(
            sv,
            code.first().map_or(1, |c| c.lines(body).0),
            "a trivia symbol must hold only comments / blank lines".into(),
            "put the statement in its own symbol",
        ));
    }
    if sv.kind == TRIVIA_KIND && !ctx.last {
        out.push(diag(
            sv,
            1,
            "a trivia symbol (trailing comments) must be the last member of its file".into(),
            "move the comments into the leading lines of the next statement's body",
        ));
    }
    if !ctx.last {
        if let Some(first) = code.first()
            && !first.terminated
            && out.is_empty()
        {
            let (_, last) = first.lines(body);
            out.push(diag(
                sv,
                last,
                format!(
                    "statement is missing its terminating `{}` (it would merge with the next statement)",
                    ctx.delimiter
                ),
                "end the statement with the delimiter",
            ));
        }
        if code.len() == 1
            && let Some(trailing) = part.chunks.iter().find(|c| c.code.is_none())
        {
            out.push(diag(
                sv,
                line_of(body, trailing.start),
                "comments / blank lines after the statement terminator belong to the NEXT statement's body".into(),
                "move them to the start of the next symbol's body (or end the body right after the terminator line)",
            ));
        }
    }
    if let Some(first) = code.first()
        && let Some((s, e)) = first.code
        && !first.directive
    {
        paren_diags(sv, s, e, ctx, &mut out);
        let d = describe(body, ctx);
        for (at, msg) in &d.stmt.errors {
            out.push(diag(
                sv,
                line_of(body, *at),
                msg.clone(),
                "complete the statement header",
            ));
        }
        let renamed = (d.stmt.namespace.as_str(), d.stmt.display.as_str())
            != (sv.namespace.as_str(), base_display(&sv.display_name));
        if code.len() == 1
            && d.stmt.kind == sv.kind
            && !matches!(sv.kind.as_str(), "statement" | TRIVIA_KIND)
            && !d.stmt.synthesized_name
            && renamed
        {
            let shown = |ns: &str, n: &str| {
                if ns.is_empty() {
                    n.to_string()
                } else {
                    format!("{ns}.{n}")
                }
            };
            out.push(diag(
                sv,
                line_of(body, s),
                format!(
                    "the body defines `{}` but the symbol is named `{}`: renaming through a body edit would leave every reference to the old name dangling",
                    shown(&d.stmt.namespace, &d.stmt.display),
                    shown(&sv.namespace, base_display(&sv.display_name))
                ),
                "rename the symbol itself (rename_symbol, which also rewrites its references), or delete it and create a new one",
            ));
        }
        if code.len() == 1 && d.stmt.kind != sv.kind && sv.kind != TRIVIA_KIND {
            out.push(diag(
                sv,
                line_of(body, s),
                format!(
                    "statement kind changed from `{}` to `{}`: a re-import would give it a different symbol",
                    sv.kind, d.stmt.kind
                ),
                "delete this symbol and create a new one for the new statement",
            ));
        }
    }
    out
}

/// The projection of a container must re-partition into exactly its members' bodies.
pub fn structure_diags(
    path: &str,
    mems: &[&SymbolVersion],
    to_check: &BTreeSet<SymbolId>,
) -> Vec<Diagnostic> {
    if mems.is_empty() {
        return Vec::new();
    }
    let ctxs = member_ctxs(mems);
    let text: String = mems.iter().map(|sv| sv.body.as_str()).collect();
    let dialect = ctxs.first().map(|c| c.dialect).unwrap_or_default();
    let part = partition(&text, dialect, ";");
    let same = part.chunks.len() == mems.len()
        && part
            .chunks
            .iter()
            .zip(mems)
            .all(|(c, sv)| text[c.start..c.end] == *sv.body);
    if same {
        return Vec::new();
    }
    let first_bad = part
        .chunks
        .iter()
        .zip(mems)
        .position(|(c, sv)| text[c.start..c.end] != *sv.body)
        .unwrap_or_else(|| mems.len().min(part.chunks.len()).saturating_sub(1));
    // Prefer blaming a member this tx checks, at or after the first mismatch.
    let blame = mems
        .iter()
        .skip(first_bad.saturating_sub(1))
        .find(|sv| to_check.contains(&sv.symbol_id))
        .or_else(|| mems.get(first_bad))
        .or(mems.last());
    blame
        .map(|sv| {
            vec![diag(
                sv,
                1,
                format!(
                    "`{path}` no longer re-imports to the same SQL statements at `{}` (the projection would split or merge statements)",
                    sv.display_name
                ),
                "keep exactly one terminated statement per symbol body, with its leading comments; trailing comments go to the next statement",
            )]
        })
        .unwrap_or_default()
}

/// Snapshot-wide schema diagnostics of one checked symbol: unknown `REFERENCES` / `ON`
/// targets (outside the baseline) and duplicate definitions outside migration directories.
pub fn schema_diags(
    snap: &Snapshot,
    index: &NameIndex,
    sv: &SymbolVersion,
    ctx: &MemberCtx,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let d = describe(&sv.body, ctx);
    let baseline = baseline_keys(&sv.refs);
    if index.has_relations {
        for r in d.stmt.refs.iter().filter(|r| validated(r.role)) {
            let own = RELATION_KINDS.contains(&d.stmt.kind)
                && d.stmt
                    .name
                    .as_ref()
                    .is_some_and(|n| n.last() == r.name.last());
            if own
                || index.is_external(&r.name)
                || !index.lookup(&r.name, RELATION_KINDS).is_empty()
                || baseline.contains(&unknown_key(&r.name))
            {
                continue;
            }
            let what = match (r.role, d.stmt.kind) {
                (RefRole::ForeignKey, _) => "FOREIGN KEY ... REFERENCES",
                (_, "index") => "CREATE INDEX ... ON",
                (_, "trigger") => "CREATE TRIGGER ... ON",
                _ => "CREATE POLICY ... ON",
            };
            out.push(diag(
                sv,
                line_of(&sv.body, r.offset),
                format!(
                    "{what} unknown table `{}`: no CREATE TABLE / VIEW defines it in the snapshot",
                    r.name.dotted()
                ),
                "fix the table name, or create the table in the same transaction",
            ));
        }
    }
    let family: &[&str] = match d.stmt.kind {
        "table" | "view" | "materialized_view" => RELATION_KINDS,
        "index" => &["index"],
        _ => &[],
    };
    let path_of = |cid: &str| snap.containers.get(cid).map(|c| c.path_meta.clone());
    let own_path = path_of(&sv.container_id).unwrap_or_default();
    if !family.is_empty()
        && !d.stmt.soft_create
        && !is_migration_path(&own_path)
        && let Some(name) = &d.stmt.name
    {
        let q = name.qualifier();
        let clash = index
            .by_name
            .get(name.last())
            .into_iter()
            .flatten()
            .filter(|def| def.symbol_id != sv.symbol_id && family.contains(&def.kind.as_str()))
            .filter(|def| def.qualifier == q)
            .find(|def| {
                let other_path = path_of(&def.container_id).unwrap_or_default();
                !is_migration_path(&other_path)
                    && snap.symbols.get(&def.symbol_id).is_some_and(|o| {
                        let octx = MemberCtx {
                            dialect: ctx.dialect,
                            delimiter: ";".into(),
                            last: true,
                        };
                        !describe(&o.body, &octx).stmt.soft_create
                    })
            });
        if let Some(def) = clash {
            let other = snap.symbols.get(&def.symbol_id);
            out.push(diag(
                sv,
                d.chunk
                    .as_ref()
                    .and_then(|c| c.code)
                    .map_or(1, |(s, _)| line_of(&sv.body, s)),
                format!(
                    "duplicate definition: `{}` ({}) is already defined by `{}` in `{}`",
                    name.dotted(),
                    d.stmt.kind,
                    other.map_or(def.symbol_id.as_str(), |o| base_display(&o.display_name)),
                    path_of(&def.container_id).unwrap_or_default()
                ),
                "rename one of them, drop the old definition in the same transaction, or use CREATE ... IF NOT EXISTS / OR REPLACE (migration directories are exempt)",
            ));
        }
    }
    out
}

/// Missing-column diagnostics of one checked symbol: every column its `REFERENCES t (c)` /
/// `CREATE INDEX ... ON t (c)` names that the known table `t` does not define (outside the
/// baseline). `columns` is built on first use.
pub fn column_diags(
    snap: &Snapshot,
    index: &NameIndex,
    columns: &OnceCell<ColumnIndex>,
    sv: &SymbolVersion,
    ctx: &MemberCtx,
) -> Vec<Diagnostic> {
    let d = describe(&sv.body, ctx);
    if d.stmt.col_refs.is_empty() {
        return Vec::new();
    }
    let columns = columns.get_or_init(|| ColumnIndex::build(snap));
    let baseline = baseline_keys(&sv.refs);
    missing_columns(index, columns, &d.stmt)
        .into_iter()
        .filter(|(cr, col, _)| !baseline.contains(&unknown_column_key(&cr.table, col)))
        .map(|(cr, col, at)| {
            let table = cr.table.dotted();
            let what = if cr.role == RefRole::ForeignKey {
                "FOREIGN KEY ... REFERENCES"
            } else {
                "CREATE INDEX ... ON"
            };
            diag(
                sv,
                line_of(&sv.body, at),
                format!("{what} `{table}` (`{col}`): table `{table}` has no column `{col}`"),
                "fix the column name, or add the column to the table (CREATE TABLE / ALTER TABLE ... ADD COLUMN) in the same transaction",
            )
        })
        .collect()
}

/// Every diagnostic of the SQL containers holding `to_check`.
pub fn validate(snap: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Vec<Diagnostic> {
    let mut containers: BTreeSet<&str> = BTreeSet::new();
    for sid in to_check {
        if let Some(sv) = snap.symbols.get(sid)
            && sv.alive
            && sv.language == crate::LANGUAGE
            && snap.containers.contains_key(&sv.container_id)
        {
            containers.insert(sv.container_id.as_str());
        }
    }
    let index = NameIndex::build(snap);
    let columns = OnceCell::new();
    let mut out = Vec::new();
    for cid in containers {
        let mems = members(snap, cid);
        let path = snap
            .containers
            .get(cid)
            .map_or(cid, |c| c.path_meta.as_str());
        let ctxs = member_ctxs(&mems);
        let mut local = Vec::new();
        for (sv, ctx) in mems.iter().zip(&ctxs) {
            if to_check.contains(&sv.symbol_id) {
                local.extend(syntax_diags(sv, ctx));
            }
        }
        if local.is_empty() {
            local.extend(structure_diags(path, &mems, to_check));
        }
        if local.is_empty() {
            for (sv, ctx) in mems.iter().zip(&ctxs) {
                if to_check.contains(&sv.symbol_id) {
                    local.extend(schema_diags(snap, &index, sv, ctx));
                    local.extend(column_diags(snap, &index, &columns, sv, ctx));
                }
            }
        }
        out.extend(local);
    }
    out
}
