//! Snapshot-level model: SQL paths, container members, per-symbol statement context and the
//! name index that resolves references to defining symbols.

use crate::LANGUAGE;
use crate::lexer::{Dialect, detect_dialect};
use crate::split::{Chunk, partition};
use crate::stmt::{ColRef, QName, RefRole, Stmt, analyze, doc_of};
use sace_engine::bridges::{self, Role};
use sace_model::{Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Prefix of the `Unresolved` baseline edge recorded at import for a `REFERENCES` / `ON`
/// target that no table in the snapshot defines (accepted until the statement is edited).
pub const UNKNOWN_TABLE_PREFIX: &str = "sql-unknown-table:";

/// Prefix of the `Unresolved` baseline edge recorded at import for a column that `REFERENCES t
/// (c)` / `CREATE INDEX ... ON t (c)` names but the known table `t` does not define (accepted while
/// the statement keeps it, like [`UNKNOWN_TABLE_PREFIX`]).
pub const UNKNOWN_COLUMN_PREFIX: &str = "sql-unknown-column:";

/// Kind of the trailing trivia symbol (comments / blank lines after the last statement).
pub const TRIVIA_KIND: &str = "trivia";

/// Whether `path` is a `.sql` file.
pub fn is_sql_path(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|f| f.len() > 4 && f.to_ascii_lowercase().ends_with(".sql"))
}

/// Whether `path` is part of an ordered migration set (`migrations/`, `db/migrate/`, `Flyway`
/// `V1__x.sql`, numbered `001_x.sql`, `*.up.sql` / `*.down.sql`): re-defining an object there is
/// normal, so the duplicate-definition check skips it.
pub fn is_migration_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut segs: Vec<&str> = lower.split('/').collect();
    let file = segs.pop().unwrap_or_default();
    if segs.iter().any(|s| {
        s.contains("migrat")
            || matches!(
                *s,
                "migrate" | "changelog" | "changesets" | "versions" | "deltas" | "patches"
            )
    }) {
        return true;
    }
    let b = file.as_bytes();
    let flyway = b.len() > 2
        && matches!(b[0], b'v' | b'u' | b'r')
        && (b[1].is_ascii_digit() || (b[0] == b'r' && b[1] == b'_'));
    b.first().is_some_and(u8::is_ascii_digit)
        || flyway
        || file.ends_with(".up.sql")
        || file.ends_with(".down.sql")
}

/// Id-safe slug: ASCII alphanumerics kept (lowercased), every other run becomes one `_`.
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

/// Lexing context of one member: the file's dialect and the delimiter in effect at its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberCtx {
    pub dialect: Dialect,
    pub delimiter: String,
    /// Last member of its container.
    pub last: bool,
}

/// [`MemberCtx`] of every member of `mems` (same order).
pub fn member_ctxs(mems: &[&SymbolVersion]) -> Vec<MemberCtx> {
    let text: String = mems.iter().map(|sv| sv.body.as_str()).collect();
    let dialect = detect_dialect(&text);
    let mut delim = ";".to_string();
    let mut out = Vec::with_capacity(mems.len());
    for (i, sv) in mems.iter().enumerate() {
        out.push(MemberCtx {
            dialect,
            delimiter: delim.clone(),
            last: i + 1 == mems.len(),
        });
        delim = partition(&sv.body, dialect, &delim).final_delimiter;
    }
    out
}

/// Context of `symbol` placed in its container of `snap` (the stored body is replaced by the
/// given one). Falls back to the body's own dialect and `;` when it is not a member.
pub fn ctx_in(snap: &Snapshot, symbol: &SymbolVersion) -> MemberCtx {
    let mut mems = members(snap, &symbol.container_id);
    if let Some(slot) = mems.iter_mut().find(|m| m.symbol_id == symbol.symbol_id) {
        *slot = symbol;
    } else {
        return MemberCtx {
            dialect: detect_dialect(&symbol.body),
            delimiter: ";".into(),
            last: true,
        };
    }
    let k = mems
        .iter()
        .position(|m| m.symbol_id == symbol.symbol_id)
        .unwrap_or(0);
    member_ctxs(&mems).swap_remove(k)
}

/// The statement of one symbol body plus its first statement chunk.
#[derive(Debug, Clone)]
pub struct Described {
    pub stmt: Stmt,
    pub chunk: Option<Chunk>,
    pub doc: String,
}

/// Analyse `body` (first statement chunk) under `ctx`.
pub fn describe(body: &str, ctx: &MemberCtx) -> Described {
    let part = partition(body, ctx.dialect, &ctx.delimiter);
    let chunk = part.chunks.iter().find(|c| c.code.is_some()).cloned();
    match &chunk {
        Some(c) => {
            let code = c.code.unwrap_or((c.start, c.start));
            let mut stmt = analyze(body, code, ctx.dialect);
            if c.directive {
                stmt.verb = "delimiter".into();
            }
            Described {
                stmt,
                doc: doc_of(&body[c.start..code.0], ctx.dialect),
                chunk,
            }
        }
        None => Described {
            stmt: Stmt {
                kind: TRIVIA_KIND,
                display: TRIVIA_KIND.into(),
                contract: TRIVIA_KIND.into(),
                ..Stmt::default()
            },
            doc: doc_of(body, ctx.dialect),
            chunk: None,
        },
    }
}

/// Contract of a described statement: its surface plus its boundary lines (see
/// [`boundary_lines`]).
pub fn contract_of(d: &Described) -> Contract {
    let mut surface = d.stmt.contract.clone();
    for line in boundary_lines(&d.stmt) {
        surface.push('\n');
        surface.push_str(&line);
    }
    Contract::new(LANGUAGE, surface)
}

/// `provides sql:table:<table>` (and one `provides sql:col:<table>.<column>` per listed column)
/// of a `CREATE TABLE` / `CREATE [MATERIALIZED] VIEW` definition or an `ALTER TABLE`, so
/// `sace_engine::bridges` links every query of that table in any language to it.
pub fn boundary_lines(st: &Stmt) -> Vec<String> {
    let relation = RELATION_KINDS.contains(&st.kind) || st.verb == "alter_table";
    let Some(name) = st.name.as_ref().filter(|_| relation) else {
        return Vec::new();
    };
    let Some(table_key) = bridges::sql_table_key(name.last()) else {
        return Vec::new();
    };
    let table = table_key.trim_start_matches("sql:table:").to_string();
    let mut out = vec![bridges::fact_line(Role::Provides, &table_key)];
    let mut columns: Vec<String> = st
        .columns
        .iter()
        .filter_map(|c| bridges::normalize_key(&format!("sql:col:{table}.{c}")))
        .collect();
    columns.sort();
    columns.dedup();
    out.extend(
        columns
            .iter()
            .map(|k| bridges::fact_line(Role::Provides, k)),
    );
    out
}

/// One defining symbol in the [`NameIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub symbol_id: SymbolId,
    pub kind: String,
    pub qualifier: String,
    pub container_id: String,
}

/// Defined object names of a snapshot (`last name -> definitions`), built from the
/// `display_name` (without its `#n` de-duplication suffix) and `namespace` of DDL symbols.
#[derive(Debug, Clone, Default)]
pub struct NameIndex {
    pub by_name: BTreeMap<String, Vec<Def>>,
    /// Schema qualifiers that at least one definition uses.
    pub schemas: BTreeSet<String>,
    /// Any table / view is defined (otherwise reference targets are not validated).
    pub has_relations: bool,
}

/// Kinds a `REFERENCES` / `ON` / `FROM` name resolves to.
pub const RELATION_KINDS: &[&str] = &["table", "view", "materialized_view"];

/// Kinds an `EXECUTE FUNCTION` / `CALL` name resolves to.
pub const ROUTINE_KINDS: &[&str] = &["function", "procedure"];

/// `display_name` without the `#n` suffix.
pub fn base_display(display: &str) -> &str {
    match display.rsplit_once('#') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => display,
    }
}

impl NameIndex {
    pub fn build(snap: &Snapshot) -> Self {
        let mut out = Self::default();
        for (sid, sv) in snap.live_symbols() {
            if sv.language != LANGUAGE || sv.kind == "statement" || sv.kind == TRIVIA_KIND {
                continue;
            }
            if !snap.containers.contains_key(&sv.container_id) {
                continue;
            }
            if RELATION_KINDS.contains(&sv.kind.as_str()) {
                out.has_relations = true;
            }
            if !sv.namespace.is_empty() {
                out.schemas.insert(sv.namespace.clone());
            }
            out.by_name
                .entry(base_display(&sv.display_name).to_string())
                .or_default()
                .push(Def {
                    symbol_id: sid.clone(),
                    kind: sv.kind.clone(),
                    qualifier: sv.namespace.clone(),
                    container_id: sv.container_id.clone(),
                });
        }
        out
    }

    /// Definitions of `name` among `kinds` (a qualified name only matches the same qualifier
    /// or an unqualified definition).
    pub fn lookup(&self, name: &QName, kinds: &[&str]) -> Vec<&Def> {
        let q = name.qualifier();
        self.by_name
            .get(name.last())
            .map(|defs| {
                defs.iter()
                    .filter(|d| kinds.contains(&d.kind.as_str()))
                    .filter(|d| q.is_empty() || d.qualifier.is_empty() || d.qualifier == q)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A qualified name in a schema nothing in the snapshot defines (e.g. `Supabase`
    /// `auth.users`): an external object, never validated.
    pub fn is_external(&self, name: &QName) -> bool {
        let q = name.qualifier();
        !q.is_empty() && !self.schemas.contains(&q)
    }
}

/// Columns of one `CREATE TABLE`, or the columns one `ALTER TABLE` adds, in a [`ColumnIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableColumns {
    pub qualifier: String,
    /// Lowercased column names.
    pub columns: BTreeSet<String>,
    /// A `CREATE TABLE` (otherwise an `ALTER TABLE` addition).
    pub defines: bool,
    /// The `CREATE TABLE` does not list every column (see [`Stmt::columns_open`]).
    pub open: bool,
}

/// Known columns of the tables of a snapshot, keyed by the table's last name: `CREATE TABLE`
/// column lists plus the columns `ALTER TABLE ... ADD [COLUMN]` / `RENAME` adds in any SQL file
/// (statement order is ignored, so a later migration's addition counts too).
#[derive(Debug, Clone, Default)]
pub struct ColumnIndex {
    pub by_table: BTreeMap<String, Vec<TableColumns>>,
}

impl ColumnIndex {
    pub fn build(snap: &Snapshot) -> Self {
        let relevant = |sv: &SymbolVersion| {
            sv.kind == "table"
                || (sv.kind == "statement"
                    && base_display(&sv.display_name).starts_with("alter_table"))
        };
        let mut out = Self::default();
        for (cid, ctr) in &snap.containers {
            if ctr.language != LANGUAGE {
                continue;
            }
            let mems = members(snap, cid);
            if !mems.iter().any(|sv| relevant(sv)) {
                continue;
            }
            for (sv, ctx) in mems.iter().zip(member_ctxs(&mems)) {
                if !relevant(sv) {
                    continue;
                }
                let d = describe(&sv.body, &ctx);
                let defines = d.stmt.kind == "table";
                if !defines && d.stmt.verb != "alter_table" {
                    continue;
                }
                let Some(name) = d.stmt.name else { continue };
                out.by_table
                    .entry(name.last().to_string())
                    .or_default()
                    .push(TableColumns {
                        qualifier: name.qualifier(),
                        columns: d.stmt.columns.into_iter().collect(),
                        defines,
                        open: defines && d.stmt.columns_open,
                    });
            }
        }
        out
    }

    /// Known lowercased columns of table `name` (qualifiers match as in [`NameIndex::lookup`]);
    /// `None` when no `CREATE TABLE` in the snapshot defines it or one of its definitions does
    /// not list every column (its columns are not validated then).
    pub fn columns_of(&self, name: &QName) -> Option<BTreeSet<&str>> {
        let q = name.qualifier();
        let entries: Vec<&TableColumns> = self
            .by_table
            .get(name.last())?
            .iter()
            .filter(|t| q.is_empty() || t.qualifier.is_empty() || t.qualifier == q)
            .collect();
        if !entries.iter().any(|t| t.defines) || entries.iter().any(|t| t.open) {
            return None;
        }
        Some(
            entries
                .iter()
                .flat_map(|t| t.columns.iter().map(String::as_str))
                .collect(),
        )
    }
}

/// Baseline key of a `column` that `table` does not define.
pub fn unknown_column_key(table: &QName, column: &str) -> String {
    format!("{UNKNOWN_COLUMN_PREFIX}{}.{column}", table.dotted())
}

/// Columns `stmt` names that their known, non-external table does not define, as
/// `(column ref, column, byte offset)`. Tables the snapshot does not define (external or unknown
/// ones) and tables with an open column set are skipped.
pub fn missing_columns<'s>(
    index: &NameIndex,
    columns: &ColumnIndex,
    stmt: &'s Stmt,
) -> Vec<(&'s ColRef, &'s str, usize)> {
    let mut out = Vec::new();
    for cr in &stmt.col_refs {
        if index.is_external(&cr.table) {
            continue;
        }
        let Some(known) = columns.columns_of(&cr.table) else {
            continue;
        };
        for (col, at) in &cr.columns {
            if !known.contains(col.as_str()) {
                out.push((cr, col.as_str(), *at));
            }
        }
    }
    out
}

/// Whether references of `role` must resolve to a known table.
pub fn validated(role: RefRole) -> bool {
    matches!(role, RefRole::ForeignKey | RefRole::On)
}

/// Baseline key of an unknown validated target.
pub fn unknown_key(name: &QName) -> String {
    format!("{UNKNOWN_TABLE_PREFIX}{}", name.dotted())
}

/// Accepted unknown-target (table and column) keys stored on `refs`.
pub fn baseline_keys(refs: &BTreeSet<DependencyEdge>) -> BTreeSet<String> {
    refs.iter()
        .filter(|e| {
            e.kind == EdgeKind::Unresolved
                && (e.to.starts_with(UNKNOWN_TABLE_PREFIX)
                    || e.to.starts_with(UNKNOWN_COLUMN_PREFIX))
        })
        .map(|e| e.to.clone())
        .collect()
}

/// Resolved edges of `stmt` (defined by `self_id`). Unknown validated targets and missing
/// columns (see [`missing_columns`]) become `Unresolved` baseline edges when `baseline` is `None`
/// (import) or already lists them.
pub fn resolve_refs(
    index: &NameIndex,
    columns: &ColumnIndex,
    self_id: &str,
    stmt: &Stmt,
    baseline: Option<&BTreeSet<String>>,
) -> BTreeSet<DependencyEdge> {
    let mut out = BTreeSet::new();
    for r in &stmt.refs {
        let kinds = if r.role == RefRole::Exec {
            ROUTINE_KINDS
        } else {
            RELATION_KINDS
        };
        let defs: Vec<&Def> = index
            .lookup(&r.name, kinds)
            .into_iter()
            .filter(|d| d.symbol_id != self_id)
            .collect();
        let self_ref = index
            .lookup(&r.name, kinds)
            .iter()
            .any(|d| d.symbol_id == self_id)
            || (kinds.contains(&stmt.kind)
                && stmt.name.as_ref().is_some_and(|n| {
                    n.last() == r.name.last()
                        && (r.name.qualifier().is_empty() || n.qualifier() == r.name.qualifier())
                }));
        for d in &defs {
            out.insert(DependencyEdge {
                to: d.symbol_id.clone(),
                kind: if r.role == RefRole::Exec {
                    EdgeKind::Calls
                } else {
                    EdgeKind::References
                },
            });
        }
        if defs.is_empty() && !self_ref && validated(r.role) && !index.is_external(&r.name) {
            let key = unknown_key(&r.name);
            if baseline.is_none_or(|b| b.contains(&key)) {
                out.insert(DependencyEdge {
                    to: key,
                    kind: EdgeKind::Unresolved,
                });
            }
        }
    }
    for (cr, col, _) in missing_columns(index, columns, stmt) {
        let key = unknown_column_key(&cr.table, col);
        if baseline.is_none_or(|b| b.contains(&key)) {
            out.insert(DependencyEdge {
                to: key,
                kind: EdgeKind::Unresolved,
            });
        }
    }
    out
}
