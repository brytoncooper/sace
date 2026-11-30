//! Statement classifier: symbol kind, name, contract surface, header errors and cross-symbol
//! name references of ONE SQL statement.

use crate::lexer::{Dialect, TokKind, lex};
use crate::split::is_object_word;

/// A code token (no whitespace / comments) of a statement; `start` is a byte offset into the
/// text handed to [`analyze`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tok<'a> {
    pub kind: TokKind,
    pub text: &'a str,
    pub start: usize,
}

/// Normalized (possibly schema-qualified) object name: unquoted parts lowercased, quoted parts
/// verbatim.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct QName(pub Vec<String>);

impl QName {
    /// Last part (the object's own name).
    pub fn last(&self) -> &str {
        self.0.last().map_or("", String::as_str)
    }

    /// Schema qualifier (`a.b` of `a.b.c`), `""` when unqualified.
    pub fn qualifier(&self) -> String {
        let n = self.0.len().saturating_sub(1);
        self.0[..n].join(".")
    }

    /// Dotted form.
    pub fn dotted(&self) -> String {
        self.0.join(".")
    }
}

/// How a statement uses a referenced name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefRole {
    /// `REFERENCES t` (column / table `FOREIGN KEY` constraint). Validated.
    ForeignKey,
    /// `ON t` of `CREATE INDEX` / `TRIGGER` / `POLICY`. Validated.
    On,
    /// `FROM` / `JOIN` / `INHERITS` / `GRANT ... ON` relation reads.
    Read,
    /// `INSERT INTO` / `UPDATE` / `DELETE FROM` / `ALTER` / `DROP` / `TRUNCATE` targets.
    Write,
    /// `EXECUTE FUNCTION f` / `CALL p`.
    Exec,
}

/// One name reference at byte `offset` of the analysed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRef {
    pub role: RefRole,
    pub name: QName,
    pub offset: usize,
}

/// Columns of `table` that one statement names: the `(x, y)` list of `REFERENCES t (x, y)` (a
/// column or table `FOREIGN KEY` constraint, also inside `ALTER TABLE`) or the plain column items
/// of `CREATE INDEX ... ON t (...)` (expression items such as `(lower(email))` are skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColRef {
    /// [`RefRole::ForeignKey`] or [`RefRole::On`] (`CREATE INDEX`).
    pub role: RefRole,
    pub table: QName,
    /// `(lowercased column name, byte offset)` of each named column.
    pub columns: Vec<(String, usize)>,
}

/// Everything extracted from one statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stmt {
    /// `table`, `view`, `materialized_view`, `index`, `function`, `procedure`, `trigger`,
    /// `type`, `enum`, `domain`, `policy`, `sequence` or `statement`.
    pub kind: &'static str,
    /// Statement verb (`create_table`, `alter_table`, `insert`, `delimiter`, ...).
    pub verb: String,
    /// Defined object (DDL kinds) or target object (statements).
    pub name: Option<QName>,
    /// Display name before de-duplication (`users`, `insert users`).
    pub display: String,
    /// Schema qualifier of a defined object (`""` when unqualified / for statements).
    pub namespace: String,
    /// `CREATE OR REPLACE` / `CREATE ... IF NOT EXISTS` (re-definition is intended).
    pub soft_create: bool,
    /// The name was derived (unnamed `CREATE INDEX ON t (c)` -> `t_c_idx`), not written.
    pub synthesized_name: bool,
    pub refs: Vec<NameRef>,
    /// Contract surface (see the crate docs).
    pub contract: String,
    /// Malformed-header errors: `(byte offset, message)`.
    pub errors: Vec<(usize, String)>,
    /// Columns this statement names on a table (see [`ColRef`]).
    pub col_refs: Vec<ColRef>,
    /// Lowercased column names: of a `CREATE TABLE`, or those an `ALTER TABLE` adds / renames to.
    pub columns: Vec<String>,
    /// A `CREATE TABLE` that does not list every column (`AS <query>`, `LIKE`, `INHERITS`,
    /// `PARTITION OF`, `OF type`, `USING module(...)`): its columns are never validated.
    pub columns_open: bool,
}

/// Normalized identifier text of a `Word` / `QuotedIdent` token.
pub fn ident(t: &Tok<'_>) -> String {
    match t.kind {
        TokKind::QuotedIdent if !t.text.is_empty() => {
            let (q, rest) = t.text.split_at(1);
            let inner = rest.strip_suffix(q).unwrap_or(rest);
            inner.replace(&format!("{q}{q}"), q)
        }
        _ => t.text.to_ascii_lowercase(),
    }
}

/// Code tokens of `text` (comments and whitespace dropped).
pub fn code_tokens(text: &str, dialect: Dialect) -> Vec<Tok<'_>> {
    lex(text, dialect)
        .into_iter()
        .filter(|t| {
            !matches!(
                t.kind,
                TokKind::Space | TokKind::LineComment | TokKind::BlockComment
            )
        })
        .map(|t| Tok {
            kind: t.kind,
            text: &text[t.start..t.end],
            start: t.start,
        })
        .collect()
}

/// Deterministic normalized text of `toks`: words lowercased, single spaces between adjacent
/// words / literals, no spaces around punctuation.
pub fn normalize(toks: &[Tok<'_>]) -> String {
    let mut out = String::new();
    let mut prev_wordish = false;
    let mut prev_close = false;
    for t in toks {
        let wordish = matches!(
            t.kind,
            TokKind::Word
                | TokKind::QuotedIdent
                | TokKind::Number
                | TokKind::Str
                | TokKind::DollarStr
                | TokKind::Param
        );
        if wordish && (prev_wordish || prev_close) {
            out.push(' ');
        }
        prev_close = t.kind == TokKind::Punct && t.text == ")";
        match t.kind {
            TokKind::Word => out.push_str(&t.text.to_ascii_lowercase()),
            TokKind::QuotedIdent => out.push_str(&ident(t)),
            _ => out.push_str(t.text),
        }
        prev_wordish = wordish;
    }
    out
}

/// Canonical spelling of a column / parameter type (`INT4` -> `integer`, `character varying(9)`
/// -> `varchar(9)`, `timestamp with time zone` -> `timestamptz`).
pub fn normalize_type(toks: &[Tok<'_>]) -> String {
    let raw = normalize(toks);
    let split = raw.find(['(', '[']).unwrap_or(raw.len());
    let (base, suffix) = raw.split_at(split);
    let base = base.trim();
    let multi = [
        ("double precision", "double precision"),
        ("character varying", "varchar"),
        ("timestamp with time zone", "timestamptz"),
        ("timestamp without time zone", "timestamp"),
        ("time with time zone", "timetz"),
        ("time without time zone", "time"),
    ];
    if let Some((_, to)) = multi.iter().find(|(from, _)| base == *from) {
        return format!("{to}{suffix}");
    }
    let (first, rest) = base.split_once(' ').unwrap_or((base, ""));
    let mapped = match first {
        "int" | "int4" | "integer" => "integer",
        "int8" | "bigint" => "bigint",
        "int2" | "smallint" => "smallint",
        "bool" | "boolean" => "boolean",
        "float8" => "double precision",
        "float4" | "real" => "real",
        "varchar" => "varchar",
        "character" | "char" => "char",
        "decimal" | "numeric" => "numeric",
        "timestamptz" => "timestamptz",
        "serial4" => "serial",
        "serial8" => "bigserial",
        other => other,
    };
    if rest.is_empty() {
        format!("{mapped}{suffix}")
    } else {
        format!("{mapped} {rest}{suffix}")
    }
}

/// Plain text of the comments in `trivia` (a statement's leading lines): `--` / `/* */` markers
/// stripped, lines joined with single spaces.
pub fn doc_of(trivia: &str, dialect: Dialect) -> String {
    let mut words: Vec<String> = Vec::new();
    for t in lex(trivia, dialect) {
        let raw = &trivia[t.start..t.end];
        let text = match t.kind {
            TokKind::LineComment => raw.trim_start_matches(['-', '#']),
            TokKind::BlockComment => raw
                .trim_start_matches("/*")
                .trim_end_matches("*/")
                .trim_matches('*'),
            _ => continue,
        };
        for line in text.lines() {
            let line = line.trim().trim_start_matches('*').trim();
            if !line.is_empty() {
                words.push(line.to_string());
            }
        }
    }
    words.join(" ")
}

/// Keywords that never start an object name.
pub fn is_clause_word(w: &str) -> bool {
    const CLAUSE: &[&str] = &[
        "select",
        "from",
        "where",
        "join",
        "inner",
        "left",
        "right",
        "full",
        "cross",
        "natural",
        "on",
        "using",
        "group",
        "order",
        "limit",
        "having",
        "window",
        "union",
        "except",
        "intersect",
        "returning",
        "set",
        "values",
        "lateral",
        "offset",
        "fetch",
        "for",
        "with",
        "when",
        "then",
        "else",
        "end",
        "and",
        "or",
        "not",
        "as",
        "into",
        "to",
        "is",
        "in",
        "begin",
        "do",
        "default",
        "only",
        "if",
        "exists",
        "outer",
    ];
    CLAUSE.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// Whether `t` can be (part of) an object name.
pub fn is_name_token(t: &Tok<'_>) -> bool {
    t.kind == TokKind::QuotedIdent || (t.kind == TokKind::Word && !is_clause_word(t.text))
}

/// Parser cursor over the code tokens of one statement.
#[derive(Debug)]
pub struct Cursor<'t, 'a> {
    t: &'t [Tok<'a>],
    i: usize,
}

impl<'a> Cursor<'_, 'a> {
    pub fn get(&self, k: usize) -> Option<Tok<'a>> {
        self.t.get(k).copied()
    }

    pub fn peek(&self) -> Option<Tok<'a>> {
        self.get(self.i)
    }

    pub fn is_kw_at(&self, k: usize, w: &str) -> bool {
        self.get(k)
            .is_some_and(|t| t.kind == TokKind::Word && t.text.eq_ignore_ascii_case(w))
    }

    pub fn is_kw(&self, w: &str) -> bool {
        self.is_kw_at(self.i, w)
    }

    pub fn is_punct(&self, c: &str) -> bool {
        self.peek()
            .is_some_and(|t| t.kind == TokKind::Punct && t.text == c)
    }

    pub fn eat_kw(&mut self, w: &str) -> bool {
        let hit = self.is_kw(w);
        if hit {
            self.i += 1;
        }
        hit
    }

    /// `IF [NOT] EXISTS`.
    pub fn eat_if_exists(&mut self) -> bool {
        if self.is_kw("if")
            && (self.is_kw_at(self.i + 1, "exists")
                || (self.is_kw_at(self.i + 1, "not") && self.is_kw_at(self.i + 2, "exists")))
        {
            self.i += if self.is_kw_at(self.i + 1, "not") {
                3
            } else {
                2
            };
            return true;
        }
        false
    }

    /// Offset of the current token (or the end of the last one).
    pub fn offset(&self) -> usize {
        self.peek()
            .map(|t| t.start)
            .or_else(|| self.t.last().map(|t| t.start + t.text.len()))
            .unwrap_or(0)
    }

    /// Qualified name `a.b.c` (identifier parts only).
    pub fn qname(&mut self) -> Option<QName> {
        let first = self.peek()?;
        if !is_name_token(&first) {
            return None;
        }
        let mut parts = vec![ident(&first)];
        self.i += 1;
        while self.is_punct(".") && self.get(self.i + 1).is_some_and(|t| is_name_token(&t)) {
            if let Some(t) = self.get(self.i + 1) {
                parts.push(ident(&t));
            }
            self.i += 2;
        }
        Some(QName(parts))
    }

    /// Index of the `)` matching the `(` at `open` (or `t.len()` when unbalanced).
    pub fn close_of(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for (k, t) in self.t.iter().enumerate().skip(open) {
            if t.kind == TokKind::Punct {
                match t.text {
                    "(" => depth += 1,
                    ")" => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return k;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.t.len()
    }

    /// Index of the first top-level keyword `w` at or after `from`.
    pub fn find_kw(&self, from: usize, w: &str) -> Option<usize> {
        let mut depth = 0usize;
        for (k, t) in self.t.iter().enumerate().skip(from) {
            match (t.kind, t.text) {
                (TokKind::Punct, "(") => depth += 1,
                (TokKind::Punct, ")") => depth = depth.saturating_sub(1),
                (TokKind::Word, x) if depth == 0 && x.eq_ignore_ascii_case(w) => return Some(k),
                _ => {}
            }
        }
        None
    }
}

/// Split `t[from..to]` at top-level commas.
pub fn split_commas<'t, 'a>(t: &'t [Tok<'a>], from: usize, to: usize) -> Vec<&'t [Tok<'a>]> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    let to = to.min(t.len());
    for k in from..to {
        match (t[k].kind, t[k].text) {
            (TokKind::Punct, "(" | "[") => depth += 1,
            (TokKind::Punct, ")" | "]") => depth = depth.saturating_sub(1),
            (TokKind::Punct, ",") if depth == 0 => {
                out.push(&t[start..k]);
                start = k + 1;
            }
            _ => {}
        }
    }
    if start < to || !out.is_empty() {
        out.push(&t[start.min(to)..to]);
    }
    out
}

/// Words that start a type name (to tell `name type` parameters from bare `type` ones).
pub fn is_type_word(w: &str) -> bool {
    const TYPES: &[&str] = &[
        "int",
        "integer",
        "bigint",
        "smallint",
        "tinyint",
        "mediumint",
        "int2",
        "int4",
        "int8",
        "serial",
        "bigserial",
        "smallserial",
        "text",
        "varchar",
        "char",
        "character",
        "nchar",
        "boolean",
        "bool",
        "numeric",
        "decimal",
        "real",
        "double",
        "float",
        "float4",
        "float8",
        "date",
        "time",
        "timestamp",
        "timestamptz",
        "timetz",
        "interval",
        "uuid",
        "json",
        "jsonb",
        "bytea",
        "money",
        "inet",
        "cidr",
        "macaddr",
        "xml",
        "setof",
        "record",
        "void",
        "trigger",
        "anyelement",
        "anyarray",
        "blob",
        "longtext",
        "mediumtext",
        "tinytext",
        "datetime",
        "year",
        "bit",
        "varbinary",
        "binary",
        "regclass",
        "oid",
        "name",
        "citext",
        "point",
        "geometry",
        "tsvector",
        "tsquery",
        "hstore",
        "enum",
        "unsigned",
    ];
    TYPES.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// Type of one function parameter (mode, name and default stripped).
pub fn param_type(toks: &[Tok<'_>]) -> String {
    let mut t = toks;
    if let Some(first) = t.first()
        && first.kind == TokKind::Word
        && ["in", "out", "inout", "variadic"]
            .iter()
            .any(|m| first.text.eq_ignore_ascii_case(m))
        && t.len() > 1
    {
        t = &t[1..];
    }
    let cut = t
        .iter()
        .position(|x| {
            (x.kind == TokKind::Word && x.text.eq_ignore_ascii_case("default"))
                || (x.kind == TokKind::Punct && x.text == "=")
        })
        .unwrap_or(t.len());
    t = &t[..cut];
    if t.len() >= 2 {
        let first = t[0];
        let second = t[1];
        let type_pair = first.kind == TokKind::Word
            && is_type_word(first.text)
            && ((second.kind == TokKind::Punct && (second.text == "(" || second.text == "["))
                || (second.kind == TokKind::Word
                    && [
                        "precision",
                        "varying",
                        "with",
                        "without",
                        "unsigned",
                        "signed",
                        "zerofill",
                    ]
                    .iter()
                    .any(|k| second.text.eq_ignore_ascii_case(k))));
        if !type_pair {
            t = &t[1..];
        }
    }
    normalize_type(t)
}

/// Output column name of one SELECT-list item.
pub fn select_item_name(item: &[Tok<'_>]) -> String {
    let n = item.len();
    let Some(last) = item.last() else {
        return String::new();
    };
    if is_name_token(last) {
        let prev = n.checked_sub(2).and_then(|k| item.get(k));
        match prev {
            None => return ident(last),
            Some(p) if p.kind == TokKind::Punct && p.text == "." => return ident(last),
            Some(p) if p.kind == TokKind::Word && p.text.eq_ignore_ascii_case("as") => {
                return ident(last);
            }
            Some(p)
                if matches!(
                    p.kind,
                    TokKind::Word | TokKind::QuotedIdent | TokKind::Number | TokKind::Str
                ) || (p.kind == TokKind::Punct && p.text == ")") =>
            {
                return ident(last);
            }
            Some(_) => {}
        }
    }
    normalize(item)
}

/// Output column names of the first top-level SELECT list at or after token `from`.
pub fn select_list(p: &Cursor<'_, '_>, from: usize) -> Vec<String> {
    let Some(sel) = p.find_kw(from, "select") else {
        return Vec::new();
    };
    let mut start = sel + 1;
    if p.is_kw_at(start, "distinct") {
        start += 1;
        if p.is_kw_at(start, "on") && p.get(start + 1).is_some_and(|t| t.text == "(") {
            start = p.close_of(start + 1) + 1;
        }
    } else if p.is_kw_at(start, "all") {
        start += 1;
    }
    let end = [
        "from",
        "where",
        "union",
        "except",
        "intersect",
        "group",
        "order",
        "limit",
    ]
    .iter()
    .filter_map(|w| p.find_kw(start, w))
    .min()
    .unwrap_or(p.t.len());
    split_commas(p.t, start, end)
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| select_item_name(c))
        .collect()
}

/// Whether a `CREATE TABLE` element is a table constraint / index / `LIKE` clause, not a column.
pub fn is_constraint_element(el: &[Tok<'_>]) -> bool {
    let Some(first) = el.first() else {
        return false;
    };
    let w = first.text.to_ascii_lowercase();
    first.kind == TokKind::Word
        && (matches!(
            w.as_str(),
            "constraint"
                | "primary"
                | "unique"
                | "foreign"
                | "check"
                | "exclude"
                | "like"
                | "period"
        ) || (matches!(w.as_str(), "key" | "index" | "fulltext" | "spatial")
            && el.get(1).is_some_and(|t| {
                (t.kind == TokKind::Punct && t.text == "(")
                    || (is_name_token(t)
                        && el
                            .get(2)
                            .is_some_and(|u| u.kind == TokKind::Punct && u.text == "("))
            })))
}

/// Contract line of one `CREATE TABLE` element (column or table constraint).
pub fn table_element(el: &[Tok<'_>]) -> String {
    const STOPS: &[&str] = &[
        "constraint",
        "not",
        "null",
        "primary",
        "unique",
        "references",
        "default",
        "check",
        "collate",
        "generated",
        "auto_increment",
        "autoincrement",
        "comment",
        "on",
        "as",
        "identity",
        "key",
        "charset",
    ];
    if is_constraint_element(el) {
        return normalize(el);
    }
    let first = el[0];
    let col = ident(&first);
    let mut depth = 0usize;
    let mut k = 1;
    while let Some(t) = el.get(k) {
        match (t.kind, t.text) {
            (TokKind::Punct, "(") => depth += 1,
            (TokKind::Punct, ")") => depth = depth.saturating_sub(1),
            (TokKind::Word, x) if depth == 0 => {
                let lw = x.to_ascii_lowercase();
                if STOPS.contains(&lw.as_str())
                    || (lw == "character"
                        && el
                            .get(k + 1)
                            .is_some_and(|n| n.text.eq_ignore_ascii_case("set")))
                {
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let ty = normalize_type(&el[1..k]);
    let mut flags = String::new();
    let mut j = k;
    while let Some(t) = el.get(j) {
        let kw = |n: usize, w: &str| {
            el.get(n)
                .is_some_and(|x| x.kind == TokKind::Word && x.text.eq_ignore_ascii_case(w))
        };
        if kw(j, "not") && kw(j + 1, "null") {
            flags.push_str(" not null");
            j += 2;
            continue;
        }
        if kw(j, "primary") && kw(j + 1, "key") {
            flags.push_str(" primary key");
            j += 2;
            continue;
        }
        if kw(j, "unique") {
            flags.push_str(" unique");
        }
        if kw(j, "references") {
            let mut q = Cursor { t: el, i: j + 1 };
            if let Some(target) = q.qname() {
                flags.push_str(" references ");
                flags.push_str(&target.dotted());
                if q.is_punct("(") {
                    let close = q.close_of(q.i);
                    flags.push_str(&normalize(&el[q.i..(close + 1).min(el.len())]));
                    q.i = close + 1;
                }
            }
            j = q.i.max(j + 1);
            continue;
        }
        if t.kind == TokKind::Punct && t.text == "(" {
            j = Cursor { t: el, i: j }.close_of(j) + 1;
            continue;
        }
        j += 1;
    }
    if ty.is_empty() {
        format!("{col}{flags}")
    } else {
        format!("{col} {ty}{flags}")
    }
}

/// Column list / `AS query` / `PARTITION OF` / `USING module(...)` after `CREATE TABLE name`.
pub fn parse_table_body(p: &mut Cursor<'_, '_>, st: &mut Stmt, name: &QName) {
    let mut lines = vec![format!("table {}", name.dotted())];
    if p.is_punct("(") {
        let open = p.i;
        let close = p.close_of(open);
        let elems = split_commas(p.t, open + 1, close);
        let count = elems.len();
        for (k, el) in elems.iter().enumerate() {
            if el.is_empty() {
                if count > 1 {
                    let at = if k == 0 {
                        p.t.get(open + 1).map_or(0, |t| t.start)
                    } else {
                        // The comma that precedes an empty element.
                        elems[k - 1]
                            .last()
                            .and_then(|t| p.t.iter().find(|x| x.start > t.start))
                            .map_or(0, |t| t.start)
                    };
                    st.errors.push((
                        at,
                        format!(
                            "malformed CREATE TABLE `{}`: empty column definition (stray comma)",
                            name.dotted()
                        ),
                    ));
                }
                continue;
            }
            if is_constraint_element(el) {
                st.columns_open |= el[0].text.eq_ignore_ascii_case("like");
            } else {
                st.columns.push(ident(&el[0]).to_lowercase());
            }
            lines.push(format!("  {}", table_element(el)));
        }
        p.i = close + 1;
        st.columns_open |= p.find_kw(p.i, "inherits").is_some();
    } else if p.is_kw("as") {
        p.i += 1;
        st.columns_open = true;
        lines[0].push_str(" as query");
    } else if p.is_kw("partition") && p.is_kw_at(p.i + 1, "of") {
        p.i += 2;
        st.columns_open = true;
        if let Some(parent) = p.qname() {
            lines[0].push_str(" partition of ");
            lines[0].push_str(&parent.dotted());
        }
    } else if p.is_kw("using") || p.is_kw("like") || p.is_kw("of") || p.is_kw("clone") {
        st.columns_open = true;
        lines[0].push(' ');
        lines[0].push_str(&normalize(&p.t[p.i..]));
    } else {
        st.columns_open = true;
        st.errors.push((
            p.offset(),
            format!(
                "malformed CREATE TABLE `{}`: missing column list `( ... )` or `AS <query>`",
                name.dotted()
            ),
        ));
    }
    st.contract = lines.join("\n");
}

/// Lowercased columns an `ALTER TABLE` action list (`t[from..]`) adds or renames to: `ADD
/// [COLUMN] [IF NOT EXISTS] c ...`, `MySQL` `ADD (c ..., d ...)`, `RENAME [COLUMN] a TO c` and
/// `MySQL` `CHANGE [COLUMN] a c ...`.
pub fn alter_added_columns(t: &[Tok<'_>], from: usize) -> Vec<String> {
    const NOT_COLUMN: &[&str] = &[
        "constraint",
        "primary",
        "unique",
        "foreign",
        "check",
        "exclude",
        "index",
        "key",
        "fulltext",
        "spatial",
        "partition",
        "to",
    ];
    let kw = |a: &[Tok<'_>], k: usize, w: &str| {
        a.get(k)
            .is_some_and(|x| x.kind == TokKind::Word && x.text.eq_ignore_ascii_case(w))
    };
    let mut out = Vec::new();
    for a in split_commas(t, from, t.len()) {
        let (add, rename, change) = (kw(a, 0, "add"), kw(a, 0, "rename"), kw(a, 0, "change"));
        if !(add || rename || change) {
            continue;
        }
        let mut k = 1;
        if kw(a, k, "column") {
            k += 1;
        }
        if add && kw(a, k, "if") {
            k += if kw(a, k + 1, "not") { 3 } else { 2 };
        }
        let Some(name) = a.get(k) else { continue };
        if add && name.kind == TokKind::Punct && name.text == "(" {
            let close = Cursor { t: a, i: k }.close_of(k);
            for el in split_commas(a, k + 1, close) {
                if let Some(first) = el.first()
                    && !is_constraint_element(el)
                    && is_name_token(first)
                {
                    out.push(ident(first).to_lowercase());
                }
            }
            continue;
        }
        let column = is_name_token(name)
            && !(name.kind == TokKind::Word
                && NOT_COLUMN.iter().any(|w| name.text.eq_ignore_ascii_case(w)));
        if !column {
            continue;
        }
        let new = if add {
            Some(name)
        } else if rename {
            a.get(k + 2).filter(|_| kw(a, k + 1, "to"))
        } else {
            a.get(k + 1)
        };
        if let Some(n) = new.filter(|n| is_name_token(n)) {
            out.push(ident(n).to_lowercase());
        }
    }
    out
}

/// Plain column items of the list `t[from..to]` as `(lowercased name, byte offset)`: a lone
/// identifier, or (with `modifiers`) one followed only by words such as `DESC`, `NULLS LAST`,
/// `COLLATE "C"` or an operator class. Expression items (`lower(email)`, `(a + b)`, `a::text`,
/// `t.a`) are skipped.
pub fn plain_columns(
    t: &[Tok<'_>],
    from: usize,
    to: usize,
    modifiers: bool,
) -> Vec<(String, usize)> {
    split_commas(t, from, to)
        .iter()
        .filter_map(|item| {
            let first = item.first()?;
            let plain = is_name_token(first)
                && item.get(1).is_none_or(|second| {
                    modifiers
                        && item[1..]
                            .iter()
                            .all(|x| matches!(x.kind, TokKind::Word | TokKind::QuotedIdent))
                        && second.kind == TokKind::Word
                });
            plain.then(|| (ident(first).to_lowercase(), first.start))
        })
        .collect()
}

/// Top-level `REFERENCES t (x, y)` column lists of `toks` (`REFERENCES t` without a list names
/// the primary key and is not column-checked).
pub fn reference_columns(toks: &[Tok<'_>], out: &mut Vec<ColRef>) {
    for (k, t) in toks.iter().enumerate() {
        if t.kind != TokKind::Word || !t.text.eq_ignore_ascii_case("references") {
            continue;
        }
        let mut cur = Cursor { t: toks, i: k + 1 };
        let Some(table) = cur.qname() else { continue };
        if !cur.is_punct("(") {
            continue;
        }
        let columns = plain_columns(toks, cur.i + 1, cur.close_of(cur.i), false);
        if !columns.is_empty() {
            out.push(ColRef {
                role: RefRole::ForeignKey,
                table,
                columns,
            });
        }
    }
}

/// Non-`CREATE` statements: verb + target object.
pub fn parse_other(p: &mut Cursor<'_, '_>, st: &mut Stmt, first: Tok<'_>) {
    let w0 = first.text.to_ascii_lowercase();
    if first.kind != TokKind::Word {
        st.verb = normalize(&[first]);
        return;
    }
    let mut verb = vec![w0.clone()];
    match w0.as_str() {
        "alter" | "drop" | "truncate" | "refresh" | "lock" | "reindex" | "cluster" | "vacuum"
        | "analyze" | "copy" => {
            let mut n = 0;
            while let Some(t) = p.peek() {
                if t.kind != TokKind::Word || n >= 3 {
                    break;
                }
                let w = t.text.to_ascii_lowercase();
                if is_object_word(&w) || matches!(w.as_str(), "materialized" | "foreign") {
                    verb.push(w);
                    p.i += 1;
                    n += 1;
                } else if matches!(w.as_str(), "concurrently" | "only" | "verbose" | "full") {
                    p.i += 1;
                } else {
                    break;
                }
            }
            p.eat_if_exists();
            p.eat_kw("concurrently");
            p.eat_kw("only");
            let at = p.offset();
            if let Some(target) = p.qname() {
                let relation = verb.len() == 1
                    || verb[1..]
                        .iter()
                        .any(|w| matches!(w.as_str(), "table" | "view" | "materialized"));
                if relation {
                    st.refs.push(NameRef {
                        role: RefRole::Write,
                        name: target.clone(),
                        offset: at,
                    });
                }
                if w0 == "alter" && verb.len() == 2 && verb[1] == "table" {
                    st.columns = alter_added_columns(p.t, p.i);
                }
                st.name = Some(target);
            }
        }
        "comment" => {
            if p.eat_kw("on") {
                verb.push("on".into());
                while let Some(t) = p.peek() {
                    let w = t.text.to_ascii_lowercase();
                    if t.kind == TokKind::Word
                        && (is_object_word(&w)
                            || matches!(w.as_str(), "column" | "materialized" | "constraint"))
                    {
                        verb.push(w);
                        p.i += 1;
                    } else {
                        break;
                    }
                }
                st.name = p.qname();
            }
        }
        "grant" | "revoke" => {
            if let Some(on) = p.find_kw(1, "on") {
                p.i = on + 1;
                while p.peek().is_some_and(|t| {
                    t.kind == TokKind::Word
                        && (is_object_word(t.text)
                            || ["all", "tables", "sequences", "functions", "in"]
                                .iter()
                                .any(|k| t.text.eq_ignore_ascii_case(k)))
                }) {
                    p.i += 1;
                }
                let at = p.offset();
                if let Some(target) = p.qname() {
                    st.refs.push(NameRef {
                        role: RefRole::Read,
                        name: target.clone(),
                        offset: at,
                    });
                    st.name = Some(target);
                }
            }
        }
        "update" => {
            p.eat_kw("only");
            if p.eat_kw("or") {
                p.i += 1;
            }
            let at = p.offset();
            if let Some(target) = p.qname() {
                st.refs.push(NameRef {
                    role: RefRole::Write,
                    name: target.clone(),
                    offset: at,
                });
                st.name = Some(target);
            }
        }
        "call" => {
            let at = p.offset();
            if let Some(target) = p.qname() {
                st.refs.push(NameRef {
                    role: RefRole::Exec,
                    name: target.clone(),
                    offset: at,
                });
                st.name = Some(target);
            }
        }
        "insert" | "replace" | "delete" | "select" | "with" | "values" | "merge" | "begin"
        | "commit" | "rollback" | "start" | "end" | "savepoint" | "release" | "do" | "explain" => {}
        _ => {
            p.eat_kw("local");
            p.eat_kw("session");
            if let Some(t) = p.peek()
                && is_name_token(&t)
            {
                st.name = p.qname();
            }
        }
    }
    st.verb = verb.join("_");
}

/// `CREATE ...` statements.
pub fn parse_create(p: &mut Cursor<'_, '_>, st: &mut Stmt) {
    let create_at = p.t.first().map_or(0, |t| t.start);
    let mut materialized = false;
    let mut obj: Option<String> = None;
    while let Some(t) = p.peek() {
        if t.kind == TokKind::Punct && t.text == "(" {
            break;
        }
        p.i += 1;
        if t.kind != TokKind::Word {
            continue;
        }
        let w = t.text.to_ascii_lowercase();
        match w.as_str() {
            "materialized" => materialized = true,
            "replace" | "alter" => st.soft_create = true,
            _ if is_object_word(&w) => {
                obj = Some(w);
                break;
            }
            _ => {}
        }
    }
    let Some(obj) = obj else {
        st.verb = "create".into();
        st.errors.push((
            create_at,
            "malformed CREATE statement: missing object type (TABLE, VIEW, INDEX, FUNCTION, ...)"
                .into(),
        ));
        st.contract = normalize(p.t);
        return;
    };
    st.verb = format!("create_{obj}");
    if obj == "index" {
        p.eat_kw("concurrently");
    }
    if p.eat_if_exists() {
        st.soft_create = true;
    }
    let upper = obj.to_ascii_uppercase();
    let missing_name = |p: &Cursor<'_, '_>, st: &mut Stmt| {
        st.errors.push((
            p.offset(),
            format!("malformed CREATE {upper}: missing {obj} name"),
        ));
    };
    match obj.as_str() {
        "table" => {
            st.kind = "table";
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            parse_table_body(p, st, &name);
        }
        "view" => {
            st.kind = if materialized {
                "materialized_view"
            } else {
                "view"
            };
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            let mut cols: Vec<String> = Vec::new();
            if p.is_punct("(") {
                let close = p.close_of(p.i);
                cols = split_commas(p.t, p.i + 1, close)
                    .iter()
                    .map(|c| normalize(c))
                    .collect();
                p.i = close + 1;
            }
            match p.find_kw(p.i, "as") {
                None => st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE VIEW `{}`: missing `AS <query>`",
                        name.dotted()
                    ),
                )),
                Some(as_at) => {
                    if cols.is_empty() {
                        cols = select_list(p, as_at + 1);
                    }
                }
            }
            let label = if materialized {
                "materialized view"
            } else {
                "view"
            };
            st.contract = format!("{label} {}({})", name.dotted(), cols.join(", "));
        }
        "index" => {
            st.kind = "index";
            let unique =
                p.t.iter()
                    .take(4)
                    .any(|t| t.kind == TokKind::Word && t.text.eq_ignore_ascii_case("unique"));
            let name = if p.is_kw("on") { None } else { p.qname() };
            if !p.eat_kw("on") {
                st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE INDEX{}: missing `ON <table>`",
                        name.as_ref()
                            .map(|n| format!(" `{}`", n.dotted()))
                            .unwrap_or_default()
                    ),
                ));
                st.name = name;
                st.contract = normalize(p.t);
                return;
            }
            p.eat_kw("only");
            let at = p.offset();
            let Some(table) = p.qname() else {
                st.errors.push((
                    at,
                    "malformed CREATE INDEX: missing table name after `ON`".into(),
                ));
                st.name = name;
                st.contract = normalize(p.t);
                return;
            };
            st.refs.push(NameRef {
                role: RefRole::On,
                name: table.clone(),
                offset: at,
            });
            let rest_from = p.i;
            let col_list = (rest_from..p.t.len())
                .find(|&k| p.t[k].kind == TokKind::Punct && p.t[k].text == "(");
            if let Some(open) = col_list {
                let columns = plain_columns(p.t, open + 1, p.close_of(open), true);
                if !columns.is_empty() {
                    st.col_refs.push(ColRef {
                        role: RefRole::On,
                        table: table.clone(),
                        columns,
                    });
                }
            }
            let cols: Vec<String> = col_list
                .map(|open| {
                    let close = p.close_of(open);
                    split_commas(p.t, open + 1, close)
                        .iter()
                        .filter(|c| c.len() == 1 && is_name_token(&c[0]))
                        .map(|c| ident(&c[0]))
                        .collect()
                })
                .unwrap_or_default();
            st.synthesized_name = name.is_none();
            let name = name.unwrap_or_else(|| {
                let tail = if cols.is_empty() {
                    "expr".to_string()
                } else {
                    cols.join("_")
                };
                let mut parts = table.0.clone();
                let last = parts.pop().unwrap_or_default();
                parts.push(format!("{last}_{tail}_idx"));
                QName(parts)
            });
            st.contract = format!(
                "{}index {} on {} {}",
                if unique { "unique " } else { "" },
                name.dotted(),
                table.dotted(),
                normalize(&p.t[rest_from.min(p.t.len())..])
            )
            .trim_end()
            .to_string();
            st.name = Some(name);
        }
        "function" | "procedure" => {
            st.kind = if obj == "function" {
                "function"
            } else {
                "procedure"
            };
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            if !p.is_punct("(") {
                st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE {upper} `{}`: missing parameter list `( ... )`",
                        name.dotted()
                    ),
                ));
                st.contract = format!("{obj} {}()", name.dotted());
                return;
            }
            let close = p.close_of(p.i);
            let params: Vec<String> = split_commas(p.t, p.i + 1, close)
                .iter()
                .filter(|c| !c.is_empty())
                .map(|c| param_type(c))
                .collect();
            p.i = close + 1;
            let mut contract = format!("{obj} {}({})", name.dotted(), params.join(", "));
            if let Some(r) = p.find_kw(p.i, "returns") {
                const STOP: &[&str] = &[
                    "language",
                    "as",
                    "immutable",
                    "stable",
                    "volatile",
                    "strict",
                    "security",
                    "cost",
                    "rows",
                    "parallel",
                    "set",
                    "called",
                    "begin",
                    "return",
                    "leakproof",
                    "window",
                    "support",
                    "transform",
                    "not",
                    "deterministic",
                    "reads",
                    "modifies",
                    "no",
                    "contains",
                    "comment",
                    "sql",
                ];
                let mut k = r + 1;
                let mut depth = 0usize;
                while let Some(t) = p.get(k) {
                    match (t.kind, t.text) {
                        (TokKind::Punct, "(") => depth += 1,
                        (TokKind::Punct, ")") => depth = depth.saturating_sub(1),
                        (TokKind::Str | TokKind::DollarStr, _) if depth == 0 => break,
                        (TokKind::Word, w)
                            if depth == 0 && STOP.iter().any(|s| w.eq_ignore_ascii_case(s)) =>
                        {
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                let ret = &p.t[(r + 1).min(k)..k];
                contract.push_str(" returns ");
                contract.push_str(&normalize_type(ret));
            }
            st.contract = contract;
        }
        "trigger" => {
            st.kind = "trigger";
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            let stop = [p.find_kw(p.i, "begin"), p.find_kw(p.i, "execute")]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(p.t.len());
            match p.find_kw(p.i, "on").filter(|k| *k < stop) {
                None => st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE TRIGGER `{}`: missing `ON <table>`",
                        name.dotted()
                    ),
                )),
                Some(on) => {
                    p.i = on + 1;
                    let at = p.offset();
                    match p.qname() {
                        Some(table) => st.refs.push(NameRef {
                            role: RefRole::On,
                            name: table,
                            offset: at,
                        }),
                        None => st.errors.push((
                            at,
                            "malformed CREATE TRIGGER: missing table name after `ON`".into(),
                        )),
                    }
                }
            }
            st.contract = normalize(&p.t[..stop.min(p.t.len())]);
        }
        "type" => {
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            st.kind = if p.is_kw("as") && p.is_kw_at(p.i + 1, "enum") {
                "enum"
            } else {
                "type"
            };
            st.contract = normalize(p.t);
        }
        "domain" | "policy" | "sequence" => {
            st.kind = match obj.as_str() {
                "domain" => "domain",
                "policy" => "policy",
                _ => "sequence",
            };
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            if obj == "policy" {
                if p.eat_kw("on") {
                    let at = p.offset();
                    match p.qname() {
                        Some(table) => st.refs.push(NameRef {
                            role: RefRole::On,
                            name: table,
                            offset: at,
                        }),
                        None => st.errors.push((
                            at,
                            "malformed CREATE POLICY: missing table name after `ON`".into(),
                        )),
                    }
                } else {
                    st.errors.push((
                        p.offset(),
                        format!(
                            "malformed CREATE POLICY `{}`: missing `ON <table>`",
                            name.dotted()
                        ),
                    ));
                }
            }
            st.contract = normalize(p.t);
        }
        _ => {
            st.kind = "statement";
            st.name = p.qname();
            st.contract = normalize(p.t);
        }
    }
}

/// Collect `REFERENCES` / `FROM` / `JOIN` / `INTO` / `UPDATE` / `EXECUTE FUNCTION` names of
/// `toks`, descending into dollar-quoted (and, for routines, `'...'`) bodies.
pub fn scan_refs(toks: &[Tok<'_>], routine: bool, dialect: Dialect, out: &mut Vec<NameRef>) {
    let mut ctes: Vec<String> = Vec::new();
    for (k, t) in toks.iter().enumerate() {
        if t.kind == TokKind::Word
            && toks
                .get(k + 1)
                .is_some_and(|a| a.kind == TokKind::Word && a.text.eq_ignore_ascii_case("as"))
            && toks
                .get(k + 2)
                .is_some_and(|o| o.text == "(" || o.text.eq_ignore_ascii_case("materialized"))
        {
            ctes.push(ident(t));
        }
    }
    let mut found = Vec::new();
    // `true` for parens of EXTRACT(.. FROM ..)-style calls.
    let mut parens: Vec<bool> = Vec::new();
    let mut k = 0;
    while k < toks.len() {
        let t = toks[k];
        let prev = k.checked_sub(1).map(|j| toks[j]);
        let prev_word = prev
            .filter(|x| x.kind == TokKind::Word)
            .map(|x| x.text.to_ascii_lowercase())
            .unwrap_or_default();
        match t.kind {
            TokKind::Punct if t.text == "(" => {
                parens.push(matches!(
                    prev_word.as_str(),
                    "extract" | "substring" | "trim" | "overlay" | "position"
                ));
            }
            TokKind::Punct if t.text == ")" => {
                parens.pop();
            }
            TokKind::DollarStr => {
                if routine {
                    nested_refs(t, dialect, out);
                }
            }
            TokKind::Str => {
                if routine && prev_word == "as" {
                    nested_refs(t, dialect, out);
                }
            }
            TokKind::Word => {
                let word = t.text.to_ascii_lowercase();
                let mut cur = Cursor { t: toks, i: k + 1 };
                match word.as_str() {
                    "references" => {
                        let at = cur.offset();
                        if let Some(n) = cur.qname() {
                            found.push((RefRole::ForeignKey, n, at));
                        }
                    }
                    "from" | "join" => {
                        if parens.last().copied().unwrap_or(false) || prev_word == "distinct" {
                            k += 1;
                            continue;
                        }
                        let role = if prev_word == "delete" {
                            RefRole::Write
                        } else {
                            RefRole::Read
                        };
                        loop {
                            cur.eat_kw("only");
                            cur.eat_kw("lateral");
                            let at = cur.offset();
                            let Some(n) = cur.qname() else { break };
                            if cur.is_punct("(") {
                                break;
                            }
                            found.push((role, n, at));
                            if word != "from" {
                                break;
                            }
                            cur.eat_kw("as");
                            if cur.peek().is_some_and(|x| is_name_token(&x)) {
                                cur.i += 1;
                            }
                            if !cur.is_punct(",") {
                                break;
                            }
                            cur.i += 1;
                        }
                    }
                    "into" => {
                        let back = toks[k.saturating_sub(3)..k].iter().any(|b| {
                            b.kind == TokKind::Word
                                && ["insert", "replace", "merge", "ignore"]
                                    .iter()
                                    .any(|x| b.text.eq_ignore_ascii_case(x))
                        });
                        if back {
                            let at = cur.offset();
                            if let Some(n) = cur.qname() {
                                found.push((RefRole::Write, n, at));
                            }
                        }
                    }
                    "update" if k > 0 => {
                        let starts = prev.is_some_and(|x| {
                            (x.kind == TokKind::Punct && (x.text == "(" || x.text == ";"))
                                || (x.kind == TokKind::Word
                                    && ["begin", "then", "else", "loop", "as"]
                                        .iter()
                                        .any(|b| x.text.eq_ignore_ascii_case(b)))
                        });
                        if starts {
                            cur.eat_kw("only");
                            if cur.eat_kw("or") {
                                cur.i += 1;
                            }
                            let at = cur.offset();
                            if let Some(n) = cur.qname() {
                                found.push((RefRole::Write, n, at));
                            }
                        }
                    }
                    "execute" if cur.is_kw("function") || cur.is_kw("procedure") => {
                        cur.i += 1;
                        let at = cur.offset();
                        if let Some(n) = cur.qname() {
                            found.push((RefRole::Exec, n, at));
                        }
                    }
                    "inherits" if cur.is_punct("(") => {
                        cur.i += 1;
                        loop {
                            let at = cur.offset();
                            let Some(n) = cur.qname() else { break };
                            found.push((RefRole::Read, n, at));
                            if !cur.is_punct(",") {
                                break;
                            }
                            cur.i += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        k += 1;
    }
    for (role, name, offset) in found {
        if role == RefRole::Read && name.0.len() == 1 && ctes.contains(&name.0[0]) {
            continue;
        }
        out.push(NameRef { role, name, offset });
    }
}

/// References inside a dollar-quoted / string routine body (offsets point at the body token).
pub fn nested_refs(t: Tok<'_>, dialect: Dialect, out: &mut Vec<NameRef>) {
    let inner = match t.kind {
        TokKind::DollarStr => {
            let tag_len = t.text[1..].find('$').map_or(t.text.len(), |k| k + 2);
            if t.text.len() >= 2 * tag_len && t.text.ends_with(&t.text[..tag_len]) {
                t.text[tag_len..t.text.len() - tag_len].to_string()
            } else {
                return;
            }
        }
        _ if t.text.len() >= 2 && t.text.ends_with('\'') => {
            let open = t.text.find('\'').map_or(0, |k| k + 1);
            t.text[open..t.text.len() - 1].replace("''", "'")
        }
        _ => return,
    };
    let toks = code_tokens(&inner, dialect);
    let mut nested = Vec::new();
    scan_refs(&toks, true, dialect, &mut nested);
    for mut r in nested {
        r.offset = t.start;
        out.push(r);
    }
}

/// Analyse the statement whose code is `text[code.0..code.1]`.
pub fn analyze(text: &str, code: (usize, usize), dialect: Dialect) -> Stmt {
    let (s, e) = (code.0.min(text.len()), code.1.min(text.len()));
    let slice = &text[s..e];
    let mut toks = code_tokens(slice, dialect);
    for t in &mut toks {
        t.start += s;
    }
    // A terminator is not part of the statement's shape.
    while toks
        .last()
        .is_some_and(|t| t.kind == TokKind::Punct && t.text == ";")
    {
        toks.pop();
    }
    let mut st = Stmt {
        kind: "statement",
        ..Stmt::default()
    };
    let Some(first) = toks.first().copied() else {
        return st;
    };
    if first.kind == TokKind::Word && first.text.eq_ignore_ascii_case("delimiter") {
        let rest = slice
            .get(first.start - s + first.text.len()..)
            .unwrap_or("");
        let d = rest.trim();
        st.verb = "delimiter".into();
        st.display = format!("delimiter {d}");
        st.contract = st.display.clone();
        return st;
    }
    let mut p = Cursor { t: &toks, i: 1 };
    if first.kind == TokKind::Word && first.text.eq_ignore_ascii_case("create") {
        parse_create(&mut p, &mut st);
    } else {
        parse_other(&mut p, &mut st, first);
    }
    let routine = matches!(st.kind, "function" | "procedure" | "trigger") || st.verb == "do";
    scan_refs(&toks, routine, dialect, &mut st.refs);
    reference_columns(&toks, &mut st.col_refs);
    if st.kind == "statement" {
        if st.name.is_none()
            && let Some(r) = st
                .refs
                .iter()
                .find(|r| matches!(r.role, RefRole::Write | RefRole::Exec))
                .or_else(|| st.refs.iter().find(|r| r.role == RefRole::Read))
        {
            st.name = Some(r.name.clone());
        }
        st.display = match &st.name {
            Some(n) if !st.verb.is_empty() => format!("{} {}", st.verb, n.dotted()),
            _ => st.verb.clone(),
        };
        if st.contract.is_empty() {
            st.contract = normalize(&toks);
        }
    } else if let Some(n) = &st.name {
        st.namespace = n.qualifier();
        if st.display.is_empty() {
            st.display = n.last().to_string();
        }
    }
    st.refs.sort_by_key(|r| (r.offset, r.role));
    st.refs.dedup();
    st
}
