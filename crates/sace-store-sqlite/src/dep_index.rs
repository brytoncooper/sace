//! Read-only, lockfile-keyed index of EXTERNAL dependency symbols (`vendor/`, `node_modules/`,
//! `.venv/`), kept in its own `SQLite` cache database, apart from the repository store.
//!
//! - **Key:** SHA-256 over every present lockfile (`composer.lock`, `package-lock.json`,
//!   `pnpm-lock.yaml`, `yarn.lock`, `Cargo.lock`, `poetry.lock`, `uv.lock`, `requirements.txt`)
//!   tagged with its ecosystem and [`DEP_INDEX_FORMAT`]. The cache file is
//!   `<cache_dir>/deps-<sha256 prefix>.sace-deps.db`.
//! - **Isolation:** the cache never lives in the repo store's snapshot tables, so `commit`,
//!   `export_git`, `gc_sweep` and snapshots cannot see it. Every query handle is opened with
//!   `SQLITE_OPEN_READ_ONLY`, so no transaction can mutate a dependency symbol.
//! - **Cache hit:** an existing file whose `dep_meta.lockfile_hash` matches the key is opened
//!   read-only without re-indexing. A miss builds into a temp file and renames it into place.
//! - **Extractors:** small, panic-free, line-oriented scanners (no subprocess). Comments and
//!   string literals are masked first, so braces and keywords inside them never count:
//!   - PHP `vendor/<vendor>/<pkg>/src/**/*.php`: classes, interfaces, traits, enums, functions,
//!     public and protected methods, and their `PHPDoc`.
//!   - TypeScript `node_modules/**/*.d.ts`: exported or ambient functions, classes,
//!     interfaces, type aliases, enums and `const` / `let` / `var`, and their `JSDoc`. Files
//!     are read package-fair (round-robin across packages, shallowest first), so the file
//!     budget never starves packages late in the alphabet.
//!   - Python `.venv/**/site-packages/**/*.pyi|*.py` (a `.pyi` stub shadows its `.py`):
//!     top-level classes and functions, and their docstrings.
//!
//! Walks are bounded by [`DepLimits`] (files, bytes per file, total bytes and body size), so a
//! huge monorepo stays fast and bounded in RAM.

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sace_engine::search::{
    BM25_WEIGHTS, contract_tokens, doc_tokens, fts5_match_query, name_tokens, path_tokens,
    reciprocal_rank_fusion,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// On-disk format version. It is part of the cache key, so changing an extractor or the schema
/// invalidates every older cache file.
pub const DEP_INDEX_FORMAT: u32 = 2;

/// Every dependency symbol id starts with this prefix (`dep:<ecosystem>:<package>:<path>#<name>`).
pub const DEP_SYMBOL_PREFIX: &str = "dep:";

/// Whether `symbol_id` names a dependency-index symbol rather than a repository symbol.
pub fn is_dep_symbol_id(symbol_id: &str) -> bool {
    symbol_id.starts_with(DEP_SYMBOL_PREFIX)
}

/// A dependency-index failure (I/O or `SQLite`), as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepIndexError(pub String);

impl fmt::Display for DepIndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dependency index: {}", self.0)
    }
}

impl std::error::Error for DepIndexError {}

impl From<rusqlite::Error> for DepIndexError {
    fn from(e: rusqlite::Error) -> Self {
        Self(format!("sqlite: {e}"))
    }
}

/// An I/O failure as a [`DepIndexError`].
fn io_error(e: &std::io::Error) -> DepIndexError {
    DepIndexError(format!("io: {e}"))
}

/// A package ecosystem whose lockfile keys the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    /// Composer (`composer.lock`, `vendor/`).
    Php,
    /// npm / pnpm / yarn (`node_modules/`).
    Node,
    /// Poetry / uv / pip (`.venv/`).
    Python,
    /// Cargo (`Cargo.lock`). Part of the key only; registry sources are not indexed.
    Rust,
}

impl Ecosystem {
    /// Every ecosystem, in key order.
    pub const ALL: [Self; 4] = [Self::Php, Self::Node, Self::Python, Self::Rust];

    /// Stable tag stored in `dep_meta.ecosystem` and in symbol ids.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Php => "php",
            Self::Node => "node",
            Self::Python => "python",
            Self::Rust => "rust",
        }
    }

    /// Lockfile names of this ecosystem, in key order.
    pub fn lockfiles(self) -> &'static [&'static str] {
        match self {
            Self::Php => &["composer.lock"],
            Self::Node => &["package-lock.json", "pnpm-lock.yaml", "yarn.lock"],
            Self::Python => &["poetry.lock", "uv.lock", "requirements.txt"],
            Self::Rust => &["Cargo.lock"],
        }
    }
}

/// One present lockfile: its ecosystem, file name and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lockfile {
    pub ecosystem: Ecosystem,
    pub file: String,
    pub sha256: String,
}

/// The cache key of one repository's dependency set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LockfileKey {
    /// SHA-256 over [`DEP_INDEX_FORMAT`] and every `(ecosystem, file, sha256)` triple.
    pub hash: String,
    pub lockfiles: Vec<Lockfile>,
}

impl LockfileKey {
    /// Ecosystems with at least one present lockfile (sorted, distinct).
    pub fn ecosystems(&self) -> Vec<Ecosystem> {
        let set: BTreeSet<Ecosystem> = self.lockfiles.iter().map(|l| l.ecosystem).collect();
        set.into_iter().collect()
    }

    /// Cache database file name: `deps-<first 16 hex digits of the key>.sace-deps.db`.
    pub fn db_file_name(&self) -> String {
        let prefix: String = self.hash.chars().take(16).collect();
        format!("deps-{prefix}.sace-deps.db")
    }
}

/// Compute the lockfile cache key of `repo_root`. `None` when no known lockfile is present.
pub fn lockfile_key(repo_root: &Path) -> Result<Option<LockfileKey>, DepIndexError> {
    let mut lockfiles = Vec::new();
    for eco in Ecosystem::ALL {
        for name in eco.lockfiles() {
            let path = repo_root.join(name);
            if !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path).map_err(|e| io_error(&e))?;
            lockfiles.push(Lockfile {
                ecosystem: eco,
                file: (*name).to_string(),
                sha256: sace_model::sha256_hex(&bytes),
            });
        }
    }
    if lockfiles.is_empty() {
        return Ok(None);
    }
    let mut material = format!("sace-deps-v{DEP_INDEX_FORMAT}\n");
    for l in &lockfiles {
        let _ = writeln!(material, "{}:{}:{}", l.ecosystem.tag(), l.file, l.sha256);
    }
    Ok(Some(LockfileKey {
        hash: sace_model::sha256_hex(material.as_bytes()),
        lockfiles,
    }))
}

/// Walk and size bounds of one index build (per ecosystem).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepLimits {
    /// Maximum source files parsed per ecosystem.
    pub max_files: usize,
    /// Files larger than this are skipped.
    pub max_file_bytes: u64,
    /// Maximum source bytes read per ecosystem.
    pub max_total_bytes: u64,
    /// Longer symbol bodies are truncated (on a char boundary) to this many bytes.
    pub max_body_bytes: usize,
    /// Maximum directory depth below an ecosystem root.
    pub max_depth: usize,
}

impl Default for DepLimits {
    fn default() -> Self {
        Self {
            max_files: 20_000,
            max_file_bytes: 512 * 1024,
            max_total_bytes: 128 * 1024 * 1024,
            max_body_bytes: 64 * 1024,
            max_depth: 32,
        }
    }
}

/// One indexed dependency symbol (a row of `dep_symbols`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DepSymbol {
    pub symbol_id: String,
    /// Ecosystem package (`laravel/framework`, `@types/demo`, `requests`).
    pub package: String,
    /// Repo-relative source path (`vendor/laravel/framework/src/Eloquent/Model.php`).
    pub path: String,
    pub language: String,
    pub kind: String,
    pub display_name: String,
    pub namespace: String,
    /// Normalized declaration signature.
    pub contract: String,
    pub doc: String,
    /// Exact source text of the declaration (possibly truncated, see [`DepLimits`]).
    pub body: String,
}

/// One `dep_meta` row: per ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DepMeta {
    pub lockfile_hash: String,
    pub ecosystem: String,
    pub indexed_at_seq: u64,
    pub symbol_count: u64,
}

/// Search mode of [`DepIndex::search`] (mirrors `search_symbols`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepSearchMode {
    /// Case-insensitive display-name substring.
    Exact,
    /// FTS5 BM25 over identifier-split names, paths, contracts and docs.
    Semantic,
    /// Exact and semantic fused by Reciprocal Rank Fusion.
    Hybrid,
}

/// Filters of [`DepIndex::search`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepFilter {
    /// Only symbols whose `path` starts with this.
    pub path_prefix: Option<String>,
    pub kind: Option<String>,
    pub limit: usize,
}

/// One search hit with its score (semantic / hybrid only).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DepHit {
    pub symbol: DepSymbol,
    pub score: Option<f64>,
}

/// An open, read-only dependency index.
#[derive(Debug)]
pub struct DepIndex {
    conn: Connection,
    path: PathBuf,
    key: LockfileKey,
    cache_hit: bool,
}

impl DepIndex {
    /// Open the cached index of `repo_root`'s current lockfiles in `cache_dir`, building it
    /// first on a cache miss (`indexed_at_seq` is recorded in `dep_meta`). `None` when the repo
    /// has no known lockfile.
    pub fn open_or_build(
        repo_root: &Path,
        cache_dir: &Path,
        limits: &DepLimits,
        indexed_at_seq: u64,
    ) -> Result<Option<Self>, DepIndexError> {
        let Some(key) = lockfile_key(repo_root)? else {
            return Ok(None);
        };
        Self::open_or_build_keyed(repo_root, cache_dir, key, limits, indexed_at_seq).map(Some)
    }

    /// [`Self::open_or_build`] for an already computed `key`.
    pub fn open_or_build_keyed(
        repo_root: &Path,
        cache_dir: &Path,
        key: LockfileKey,
        limits: &DepLimits,
        indexed_at_seq: u64,
    ) -> Result<Self, DepIndexError> {
        let path = cache_dir.join(key.db_file_name());
        if path.is_file()
            && let Ok(conn) = open_read_only(&path)
            && cache_matches(&conn, &key)
        {
            return Ok(Self {
                conn,
                path,
                key,
                cache_hit: true,
            });
        }
        fs::create_dir_all(cache_dir).map_err(|e| io_error(&e))?;
        let symbols = collect_symbols(repo_root, &key, limits);
        let tmp = cache_dir.join(format!("{}.tmp-{}", key.db_file_name(), std::process::id()));
        if tmp.exists() {
            fs::remove_file(&tmp).map_err(|e| io_error(&e))?;
        }
        if let Err(e) = write_index_db(&tmp, &key, &symbols, indexed_at_seq) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, &path).map_err(|e| io_error(&e))?;
        let conn = open_read_only(&path)?;
        Ok(Self {
            conn,
            path,
            key,
            cache_hit: false,
        })
    }

    /// Whether this handle reused an existing cache file (no re-indexing happened).
    pub fn cache_hit(&self) -> bool {
        self.cache_hit
    }

    /// The cache database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn key(&self) -> &LockfileKey {
        &self.key
    }

    /// The `dep_meta` rows (one per ecosystem with a lockfile).
    pub fn meta(&self) -> Result<Vec<DepMeta>, DepIndexError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT lockfile_hash, ecosystem, indexed_at_seq, symbol_count FROM dep_meta \
             ORDER BY ecosystem",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DepMeta {
                lockfile_hash: r.get(0)?,
                ecosystem: r.get(1)?,
                indexed_at_seq: r.get::<_, i64>(2)?.try_into().unwrap_or(0),
                symbol_count: r.get::<_, i64>(3)?.try_into().unwrap_or(0),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Total number of indexed symbols.
    pub fn symbol_count(&self) -> Result<u64, DepIndexError> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM dep_symbols", [], |r| r.get(0))?;
        Ok(n.try_into().unwrap_or(0))
    }

    /// One symbol by id.
    pub fn get(&self, symbol_id: &str) -> Result<Option<DepSymbol>, DepIndexError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLUMNS} FROM dep_symbols WHERE symbol_id = ?1"
        ))?;
        Ok(stmt.query_row(params![symbol_id], row_symbol).optional()?)
    }

    /// Search the index (see [`DepSearchMode`]); at most `filter.limit` hits, best first.
    ///
    /// Every mode ranks display-name matches first ([`name_tier`]): the exact name (same case,
    /// then ignoring case; always surfaced, even when BM25 would not retrieve it), then names
    /// starting with the query, then the mode's own order. Searching `ZodError` thus ranks
    /// `ZodError` ahead of `isZodError` / `formatZodError` / `applyZodErrorsToEvent`.
    pub fn search(
        &self,
        query: &str,
        mode: DepSearchMode,
        filter: &DepFilter,
    ) -> Result<Vec<DepHit>, DepIndexError> {
        if filter.limit == 0 {
            return Ok(Vec::new());
        }
        let hits = match mode {
            DepSearchMode::Exact => self
                .search_exact(query, filter)?
                .into_iter()
                .map(|symbol| DepHit {
                    symbol,
                    score: None,
                })
                .collect(),
            DepSearchMode::Semantic => self.search_bm25(query, filter)?,
            DepSearchMode::Hybrid => {
                let exact = self.search_exact(query, filter)?;
                let semantic = self.search_bm25(query, filter)?;
                let exact_ids: Vec<String> = exact.iter().map(|s| s.symbol_id.clone()).collect();
                let sem_ids: Vec<String> = semantic
                    .iter()
                    .map(|h| h.symbol.symbol_id.clone())
                    .collect();
                let mut pool: BTreeMap<String, DepSymbol> = BTreeMap::new();
                pool.extend(exact.into_iter().map(|s| (s.symbol_id.clone(), s)));
                pool.extend(
                    semantic
                        .into_iter()
                        .map(|h| (h.symbol.symbol_id.clone(), h.symbol)),
                );
                reciprocal_rank_fusion(&[exact_ids, sem_ids])
                    .into_iter()
                    .take(filter.limit)
                    .filter_map(|(id, score)| {
                        pool.remove(&id).map(|symbol| DepHit {
                            symbol,
                            score: Some(score),
                        })
                    })
                    .collect()
            }
        };
        let exact_names = self.search_exact_names(query, filter)?;
        Ok(rank_name_tiers(query, exact_names, hits, filter.limit))
    }

    /// Symbols named exactly `query` (ignoring case), the same-case spelling first.
    fn search_exact_names(
        &self,
        query: &str,
        filter: &DepFilter,
    ) -> Result<Vec<DepSymbol>, DepIndexError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql =
            format!("SELECT {SYMBOL_COLUMNS} FROM dep_symbols WHERE lower(display_name) = ?1");
        let mut args: Vec<rusqlite::types::Value> =
            vec![query.to_lowercase().into(), query.to_string().into()];
        push_filters(&mut sql, &mut args, filter, "");
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY display_name = ?2 DESC, display_name, symbol_id LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_symbol)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Case-insensitive display-name substring hits: names starting with the query first, then
    /// shortest name, then name and id.
    fn search_exact(
        &self,
        query: &str,
        filter: &DepFilter,
    ) -> Result<Vec<DepSymbol>, DepIndexError> {
        let needle = query.trim().to_lowercase();
        let mut sql = format!(
            "SELECT {SYMBOL_COLUMNS} FROM dep_symbols WHERE instr(lower(display_name), ?1) > 0"
        );
        let mut args: Vec<rusqlite::types::Value> = vec![needle.into()];
        push_filters(&mut sql, &mut args, filter, "");
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY substr(lower(display_name), 1, length(?1)) = ?1 DESC, \
             length(display_name), display_name, symbol_id LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_symbol)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// FTS5 `bm25()` hits ("higher is better" scores), ties broken by symbol id.
    fn search_bm25(&self, query: &str, filter: &DepFilter) -> Result<Vec<DepHit>, DepIndexError> {
        let Some(match_q) = fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let [w_name, w_path, w_contract, w_doc] = BM25_WEIGHTS;
        let mut sql = format!(
            "SELECT {}, bm25(dep_symbols_fts, {w_name:.1}, {w_path:.1}, {w_contract:.1}, {w_doc:.1}) \
             AS score FROM dep_symbols_fts JOIN dep_symbols s ON s.rowid = dep_symbols_fts.rowid \
             WHERE dep_symbols_fts MATCH ?1",
            prefixed_columns("s.")
        );
        let mut args: Vec<rusqlite::types::Value> = vec![match_q.into()];
        push_filters(&mut sql, &mut args, filter, "s.");
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY score ASC, s.symbol_id ASC LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let symbol = row_symbol(r)?;
            let score: f64 = r.get(10)?;
            // FTS5 `bm25()` is "lower is better"; expose "higher is better".
            Ok(DepHit {
                symbol,
                score: Some(-score),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// Display-name match tier of `name` for `query` (lower is better): 0 the exact name, 1 the
/// exact name ignoring case, 2 a name starting with the query (ignoring case), 3 anything else.
fn name_tier(name: &str, query: &str) -> u8 {
    let query = query.trim();
    if query.is_empty() {
        return 3;
    }
    if name == query {
        return 0;
    }
    let name = name.to_lowercase();
    let query = query.to_lowercase();
    if name == query {
        1
    } else if name.starts_with(&query) {
        2
    } else {
        3
    }
}

/// `hits` plus every `exact_names` symbol they miss, stably re-ranked by [`name_tier`] (the
/// mode's own order within a tier), at most `limit`. A scored mode's added exact names carry
/// the best score of `hits`.
fn rank_name_tiers(
    query: &str,
    exact_names: Vec<DepSymbol>,
    mut hits: Vec<DepHit>,
    limit: usize,
) -> Vec<DepHit> {
    let best = hits.iter().filter_map(|h| h.score).reduce(f64::max);
    let scored = hits.iter().any(|h| h.score.is_some());
    let have: BTreeSet<String> = hits.iter().map(|h| h.symbol.symbol_id.clone()).collect();
    let missing = exact_names
        .into_iter()
        .filter(|s| !have.contains(&s.symbol_id))
        .map(|symbol| DepHit {
            symbol,
            score: scored.then(|| best.unwrap_or_default()),
        });
    let mut out: Vec<DepHit> = missing.collect();
    out.append(&mut hits);
    out.sort_by_key(|h| name_tier(&h.symbol.display_name, query));
    out.truncate(limit);
    out
}

/// `dep_symbols` columns in [`row_symbol`] order.
const SYMBOL_COLUMNS: &str =
    "symbol_id, package, path, language, kind, display_name, namespace, contract, doc, body";

/// [`SYMBOL_COLUMNS`] with every column qualified by `prefix` (e.g. `s.`).
fn prefixed_columns(prefix: &str) -> String {
    SYMBOL_COLUMNS
        .split(", ")
        .map(|c| format!("{prefix}{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Append the `path_prefix` / `kind` filters of `filter` as bound parameters.
fn push_filters(
    sql: &mut String,
    args: &mut Vec<rusqlite::types::Value>,
    filter: &DepFilter,
    qualifier: &str,
) {
    if let Some(prefix) = filter.path_prefix.as_deref().filter(|p| !p.is_empty()) {
        args.push(prefix.to_string().into());
        let n = args.len();
        // `substr`, never `LIKE`: `_` and `%` are LIKE wildcards.
        let _ = write!(sql, " AND substr({qualifier}path, 1, length(?{n})) = ?{n}");
    }
    if let Some(kind) = filter.kind.as_deref() {
        args.push(kind.to_string().into());
        let _ = write!(sql, " AND {qualifier}kind = ?{}", args.len());
    }
}

/// `usize` limit as an `SQLite` integer (saturating).
fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// Decode one [`SYMBOL_COLUMNS`] row.
fn row_symbol(r: &rusqlite::Row<'_>) -> rusqlite::Result<DepSymbol> {
    Ok(DepSymbol {
        symbol_id: r.get(0)?,
        package: r.get(1)?,
        path: r.get(2)?,
        language: r.get(3)?,
        kind: r.get(4)?,
        display_name: r.get(5)?,
        namespace: r.get(6)?,
        contract: r.get(7)?,
        doc: r.get(8)?,
        body: r.get(9)?,
    })
}

/// Open `path` with `SQLITE_OPEN_READ_ONLY`: every write through this handle fails.
fn open_read_only(path: &Path) -> Result<Connection, DepIndexError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = 1;")?;
    Ok(conn)
}

/// Whether the opened cache was built for exactly `key` (one meta row per keyed ecosystem).
fn cache_matches(conn: &Connection, key: &LockfileKey) -> bool {
    let rows: Result<Vec<(String, String)>, rusqlite::Error> = conn
        .prepare("SELECT lockfile_hash, ecosystem FROM dep_meta ORDER BY ecosystem")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        });
    let Ok(rows) = rows else {
        return false;
    };
    let want: BTreeSet<&str> = key.ecosystems().into_iter().map(Ecosystem::tag).collect();
    let have: BTreeSet<&str> = rows.iter().map(|(_, eco)| eco.as_str()).collect();
    !rows.is_empty() && rows.iter().all(|(hash, _)| *hash == key.hash) && want == have
}

/// Write a fresh index database at `path` (a temp file the caller renames into place).
fn write_index_db(
    path: &Path,
    key: &LockfileKey,
    symbols: &BTreeMap<Ecosystem, Vec<DepSymbol>>,
    indexed_at_seq: u64,
) -> Result<(), DepIndexError> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         CREATE TABLE dep_meta (
             ecosystem      TEXT PRIMARY KEY,
             lockfile_hash  TEXT NOT NULL,
             indexed_at_seq INTEGER NOT NULL,
             symbol_count   INTEGER NOT NULL
         );
         CREATE TABLE dep_symbols (
             symbol_id    TEXT PRIMARY KEY,
             package      TEXT NOT NULL,
             path         TEXT NOT NULL,
             language     TEXT NOT NULL,
             kind         TEXT NOT NULL,
             display_name TEXT NOT NULL,
             namespace    TEXT NOT NULL,
             contract     TEXT NOT NULL,
             doc          TEXT NOT NULL,
             body         TEXT NOT NULL
         );
         CREATE INDEX dep_symbols_path ON dep_symbols(path);
         CREATE VIRTUAL TABLE dep_symbols_fts USING fts5(
             name_tokens,
             path_tokens,
             contract_tokens,
             doc_tokens,
             tokenize = 'porter unicode61'
         );",
    )?;
    let tx = conn.transaction()?;
    let seq = i64::try_from(indexed_at_seq).unwrap_or(i64::MAX);
    for eco in key.ecosystems() {
        let list = symbols.get(&eco).map_or(&[][..], Vec::as_slice);
        for s in list {
            tx.execute(
                "INSERT INTO dep_symbols (symbol_id, package, path, language, kind, display_name, \
                 namespace, contract, doc, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    s.symbol_id,
                    s.package,
                    s.path,
                    s.language,
                    s.kind,
                    s.display_name,
                    s.namespace,
                    s.contract,
                    s.doc,
                    s.body
                ],
            )?;
            let rowid = tx.last_insert_rowid();
            let name = format!(
                "{} {}",
                name_tokens(&s.display_name),
                path_tokens(&s.package)
            );
            tx.execute(
                "INSERT INTO dep_symbols_fts (rowid, name_tokens, path_tokens, contract_tokens, \
                 doc_tokens) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    rowid,
                    name,
                    path_tokens(&s.path),
                    contract_tokens(&s.contract),
                    doc_tokens(&s.doc)
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO dep_meta (ecosystem, lockfile_hash, indexed_at_seq, symbol_count) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                eco.tag(),
                key.hash,
                seq,
                i64::try_from(list.len()).unwrap_or(i64::MAX)
            ],
        )?;
    }
    tx.commit()?;
    conn.close().map_err(|(_, e)| DepIndexError::from(e))?;
    Ok(())
}

/// Remaining file / byte budget of one ecosystem walk.
#[derive(Debug)]
struct Budget {
    files: usize,
    bytes: u64,
    max_file_bytes: u64,
    max_depth: usize,
}

impl Budget {
    fn new(limits: &DepLimits) -> Self {
        Self {
            files: limits.max_files,
            bytes: limits.max_total_bytes,
            max_file_bytes: limits.max_file_bytes,
            max_depth: limits.max_depth,
        }
    }

    /// Read `path` if it fits the budget (`None` when skipped, unreadable or not UTF-8).
    fn read(&mut self, path: &Path) -> Option<String> {
        if self.files == 0 {
            return None;
        }
        let len = fs::metadata(path).ok()?.len();
        if len > self.max_file_bytes || len > self.bytes {
            return None;
        }
        let text = fs::read_to_string(path).ok()?;
        self.files -= 1;
        self.bytes = self.bytes.saturating_sub(len);
        Some(text)
    }
}

/// Directory names never descended into.
fn skipped_dir(name: &str) -> bool {
    matches!(
        name,
        "tests"
            | "Tests"
            | "test"
            | "Test"
            | "__tests__"
            | "__pycache__"
            | "fixtures"
            | ".git"
            | ".bin"
            | ".cache"
    ) || name.ends_with(".dist-info")
        || name.ends_with(".egg-info")
}

/// Sorted entries of `dir` as `(name, path, is_dir)`; symlinks are skipped (no cycles).
fn sorted_entries(dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf, bool)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_symlink() {
                return None;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            Some((name, e.path(), ft.is_dir()))
        })
        .collect();
    out.sort();
    out
}

/// Every file under `root` (sorted, depth-bounded) whose name satisfies `accept`.
fn walk_files(root: &Path, max_depth: usize, accept: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = sorted_entries(&dir);
        // Push sub-directories in reverse so the walk stays in sorted (pre-)order.
        let mut subdirs = Vec::new();
        for (name, path, is_dir) in entries {
            if is_dir {
                if depth < max_depth && !skipped_dir(&name) {
                    subdirs.push((path, depth + 1));
                }
            } else if accept(&name) {
                out.push(path);
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    out
}

/// Whether `name` ends with `suffix`, ignoring ASCII case.
fn has_suffix_ci(name: &str, suffix: &str) -> bool {
    name.len()
        .checked_sub(suffix.len())
        .and_then(|start| name.get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// `path` relative to `root` with `/` separators.
fn rel_path(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Extract every keyed ecosystem's symbols (bounded by `limits`).
fn collect_symbols(
    repo_root: &Path,
    key: &LockfileKey,
    limits: &DepLimits,
) -> BTreeMap<Ecosystem, Vec<DepSymbol>> {
    let mut out = BTreeMap::new();
    for eco in key.ecosystems() {
        let mut budget = Budget::new(limits);
        let raw = match eco {
            Ecosystem::Php => collect_php(repo_root, &mut budget, limits),
            Ecosystem::Node => collect_node(repo_root, &mut budget, limits),
            Ecosystem::Python => collect_python(repo_root, &mut budget, limits),
            Ecosystem::Rust => Vec::new(),
        };
        out.insert(eco, dedupe_ids(raw));
    }
    out
}

/// Make symbol ids unique (`~2`, `~3`, ... for overloads and re-declarations).
fn dedupe_ids(symbols: Vec<DepSymbol>) -> Vec<DepSymbol> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    symbols
        .into_iter()
        .map(|mut s| {
            let n = seen.entry(s.symbol_id.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                s.symbol_id = format!("{}~{n}", s.symbol_id);
            }
            s
        })
        .collect()
}

/// A declaration found by an extractor, before it becomes a [`DepSymbol`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decl {
    kind: &'static str,
    name: String,
    namespace: String,
    /// Qualified name used in the symbol id (`Model::save`, `demo.Foo`).
    qualified: String,
    contract: String,
    doc: String,
    body: String,
}

/// Turn the declarations of one file into symbols.
fn file_symbols(
    eco: Ecosystem,
    language: &str,
    package: &str,
    path: &str,
    decls: Vec<Decl>,
) -> Vec<DepSymbol> {
    decls
        .into_iter()
        .map(|d| DepSymbol {
            symbol_id: format!(
                "{DEP_SYMBOL_PREFIX}{}:{package}:{path}#{}",
                eco.tag(),
                d.qualified
            ),
            package: package.to_string(),
            path: path.to_string(),
            language: language.to_string(),
            kind: d.kind.to_string(),
            display_name: d.name,
            namespace: d.namespace,
            contract: d.contract,
            doc: d.doc,
            body: d.body,
        })
        .collect()
}

/// PHP: `vendor/<vendor>/<pkg>/src/**/*.php` (the package root when it has no `src/`).
fn collect_php(repo_root: &Path, budget: &mut Budget, limits: &DepLimits) -> Vec<DepSymbol> {
    let vendor = repo_root.join("vendor");
    let mut out = Vec::new();
    for (vname, vpath, is_dir) in sorted_entries(&vendor) {
        if !is_dir || vname.starts_with('.') || vname == "bin" || vname == "composer" {
            continue;
        }
        for (pname, ppath, is_dir) in sorted_entries(&vpath) {
            if !is_dir {
                continue;
            }
            let package = format!("{vname}/{pname}");
            let src = ppath.join("src");
            let root = if src.is_dir() { src } else { ppath };
            for file in walk_files(&root, budget.max_depth, &|n| has_suffix_ci(n, ".php")) {
                let Some(text) = budget.read(&file) else {
                    continue;
                };
                let rel = rel_path(repo_root, &file);
                let decls = extract_php(&text, limits.max_body_bytes);
                out.extend(file_symbols(Ecosystem::Php, "php", &package, &rel, decls));
            }
        }
    }
    out
}

/// TypeScript: every `*.d.ts` / `*.d.mts` / `*.d.cts` under `node_modules/`.
fn collect_node(repo_root: &Path, budget: &mut Budget, limits: &DepLimits) -> Vec<DepSymbol> {
    let root = repo_root.join("node_modules");
    let mut out = Vec::new();
    let is_dts = |n: &str| {
        [".d.ts", ".d.mts", ".d.cts"]
            .iter()
            .any(|s| has_suffix_ci(n, s))
    };
    for file in package_fair(&root, walk_files(&root, budget.max_depth, &is_dts)) {
        let Some(text) = budget.read(&file) else {
            continue;
        };
        let rel = rel_path(repo_root, &file);
        let package = node_package(&rel);
        let decls = extract_ts(&text, limits.max_body_bytes);
        out.extend(file_symbols(
            Ecosystem::Node,
            "typescript",
            &package,
            &rel,
            decls,
        ));
    }
    out
}

/// `files` under `root` (`node_modules/`) in package-fair order: round-robin over packages
/// (one file of every package per round, each package's shallowest files first), so a file
/// budget spent on a few huge packages early in the alphabet (`@sentry/*`, `drizzle-orm`) never
/// starves later ones (`zod`). A `.d.mts` / `.d.cts` twin of a present `.d.ts` is dropped.
fn package_fair(root: &Path, files: Vec<PathBuf>) -> Vec<PathBuf> {
    let all: BTreeSet<String> = files.iter().map(|f| rel_path(root, f)).collect();
    let mut packages: BTreeMap<String, Vec<(usize, String, PathBuf)>> = BTreeMap::new();
    for file in files {
        let rel = rel_path(root, &file);
        let lower = rel.to_ascii_lowercase();
        let twin = [".d.mts", ".d.cts"].iter().any(|ext| {
            lower.ends_with(ext) && all.contains(&format!("{}.d.ts", &rel[..rel.len() - ext.len()]))
        });
        if twin {
            continue;
        }
        let tail_at = rel
            .rfind("node_modules/")
            .map_or(0, |i| i + "node_modules/".len());
        let segments = if rel[tail_at..].starts_with('@') {
            2
        } else {
            1
        };
        let package_end = rel[tail_at..]
            .match_indices('/')
            .nth(segments - 1)
            .map_or(rel.len(), |(i, _)| tail_at + i);
        let depth = rel[package_end..].matches('/').count();
        packages
            .entry(rel[..package_end].to_string())
            .or_default()
            .push((depth, rel, file));
    }
    let mut queues: Vec<std::vec::IntoIter<(usize, String, PathBuf)>> = packages
        .into_values()
        .map(|mut list| {
            list.sort();
            list.into_iter()
        })
        .collect();
    let mut out = Vec::new();
    while !queues.is_empty() {
        queues.retain_mut(|queue| match queue.next() {
            Some((_, _, file)) => {
                out.push(file);
                true
            }
            None => false,
        });
    }
    out
}

/// Package of a `node_modules` path: the segment(s) after the LAST `node_modules/`
/// (`@scope/name` for scoped packages).
fn node_package(rel: &str) -> String {
    let tail = rel.rsplit("node_modules/").next().unwrap_or(rel);
    let mut parts = tail.split('/');
    match (parts.next(), parts.next()) {
        (Some(scope), Some(name)) if scope.starts_with('@') => format!("{scope}/{name}"),
        (Some(name), _) => name.to_string(),
        _ => String::new(),
    }
}

/// Python: every `site-packages` directory under `.venv/` (`.pyi` stubs shadow `.py`).
fn collect_python(repo_root: &Path, budget: &mut Budget, limits: &DepLimits) -> Vec<DepSymbol> {
    let venv = repo_root.join(".venv");
    let mut site_dirs = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(venv, 0)];
    while let Some((dir, depth)) = stack.pop() {
        for (name, path, is_dir) in sorted_entries(&dir) {
            if !is_dir {
                continue;
            }
            if name == "site-packages" {
                site_dirs.push(path);
            } else if depth < 4 && !skipped_dir(&name) {
                stack.push((path, depth + 1));
            }
        }
    }
    site_dirs.sort();
    let mut out = Vec::new();
    let is_py = |n: &str| has_suffix_ci(n, ".py") || has_suffix_ci(n, ".pyi");
    for site in site_dirs {
        let files = walk_files(&site, budget.max_depth, &is_py);
        let stubs: BTreeSet<PathBuf> = files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "pyi"))
            .map(|f| f.with_extension("py"))
            .collect();
        for file in files {
            if stubs.contains(&file) {
                continue;
            }
            let Some(text) = budget.read(&file) else {
                continue;
            };
            let module = rel_path(&site, &file);
            let package = module
                .split('/')
                .next()
                .unwrap_or_default()
                .trim_end_matches(".pyi")
                .trim_end_matches(".py")
                .to_string();
            let dotted = python_module(&module);
            let rel = rel_path(repo_root, &file);
            let decls = extract_python(&text, &dotted, limits.max_body_bytes);
            out.extend(file_symbols(
                Ecosystem::Python,
                "python",
                &package,
                &rel,
                decls,
            ));
        }
    }
    out
}

/// Dotted module of a `site-packages`-relative path (`pkg/sub/__init__.pyi` -> `pkg.sub`).
fn python_module(rel: &str) -> String {
    let stem = rel.trim_end_matches(".pyi").trim_end_matches(".py");
    let stem = stem.strip_suffix("/__init__").unwrap_or(stem);
    stem.replace('/', ".")
}

/// Source language of [`mask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Php,
    Ts,
    Python,
}

/// Copy of `src` (same byte length) with every comment and string-literal CONTENT byte
/// replaced by a space (newlines kept), so braces, colons and keywords inside them never count.
/// Delimiters are ASCII, so the code bytes left intact are whole UTF-8 sequences.
fn mask(src: &str, lang: Lang) -> Vec<u8> {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        let to = to.min(out.len());
        if let Some(span) = out.get_mut(from.min(to)..to) {
            for ch in span.iter_mut().filter(|ch| **ch != b'\n') {
                *ch = b' ';
            }
        }
    };
    let at = |k: usize| bytes.get(k).copied().unwrap_or(0);
    let mut i = 0;
    while i < bytes.len() {
        let ch = at(i);
        let line_comment = (ch == b'/' && at(i + 1) == b'/' && lang != Lang::Python)
            || (ch == b'#' && (lang == Lang::Python || (lang == Lang::Php && at(i + 1) != b'[')));
        if line_comment {
            let end = bytes[i..]
                .iter()
                .position(|&x| x == b'\n')
                .map_or(bytes.len(), |p| i + p);
            blank(&mut out, i, end);
            i = end;
        } else if ch == b'/' && at(i + 1) == b'*' && lang != Lang::Python {
            let end = find_seq(bytes, i + 2, b"*/").map_or(bytes.len(), |p| p + 2);
            blank(&mut out, i, end);
            i = end;
        } else if lang == Lang::Python
            && (ch == b'"' || ch == b'\'')
            && at(i + 1) == ch
            && at(i + 2) == ch
        {
            let close = [ch, ch, ch];
            let end = find_seq(bytes, i + 3, &close).map_or(bytes.len(), |p| p + 3);
            blank(&mut out, i + 3, end.saturating_sub(3).max(i + 3));
            i = end;
        } else if ch == b'"' || ch == b'\'' || (ch == b'`' && lang == Lang::Ts) {
            let mut pos = i + 1;
            while pos < bytes.len() {
                let cur = at(pos);
                if cur == b'\\' {
                    pos += 2;
                    continue;
                }
                if cur == ch || (cur == b'\n' && ch != b'`' && lang != Lang::Php) {
                    break;
                }
                pos += 1;
            }
            blank(&mut out, i + 1, pos);
            i = pos + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// First index `>= from` where `needle` starts in `hay`.
fn find_seq(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from >= hay.len() {
        return None;
    }
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

/// `(start, end)` byte span of every line (end excludes the `\n`).
fn line_spans(b: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            out.push((start, i));
            start = i + 1;
        }
    }
    if start < b.len() {
        out.push((start, b.len()));
    }
    out
}

/// Number of leading ASCII whitespace bytes of `line`.
fn indent_of(line: &[u8]) -> usize {
    line.iter().take_while(|c| c.is_ascii_whitespace()).count()
}

/// Strip the leading word `word` (followed by whitespace) from `s`.
fn strip_word<'a>(s: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    let rest = s.strip_prefix(word)?;
    let ws = indent_of(rest);
    if ws == 0 {
        return None;
    }
    rest.get(ws..)
}

/// Identifier at the start of `s` (`[A-Za-z0-9_$]` plus any non-ASCII byte), if any.
fn ident(s: &[u8]) -> Option<String> {
    let len = s
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80)
        .count();
    let raw = s.get(..len)?;
    let first = *raw.first()?;
    if first.is_ascii_digit() {
        return None;
    }
    std::str::from_utf8(raw).ok().map(ToString::to_string)
}

/// Index just past the brace closing the `{` at `open` (or `b.len()` when unbalanced).
fn match_brace(b: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    b.len()
}

/// From `start`, the first `{` or `;` outside parentheses / brackets: `(signature end, extent
/// end)` where the extent ends after `;` or after the brace matching `{`.
fn block_extent(b: &[u8], start: usize) -> (usize, usize) {
    let mut nest = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'(' | b'[' => nest += 1,
            b')' | b']' => nest = nest.saturating_sub(1),
            b';' if nest == 0 => return (i, i + 1),
            b'{' if nest == 0 => return (i, match_brace(b, i)),
            _ => {}
        }
    }
    (b.len(), b.len())
}

/// Net `{` minus `}` of a masked line.
fn brace_delta(line: &[u8]) -> i64 {
    line.iter().fold(0i64, |d, &c| match c {
        b'{' => d + 1,
        b'}' => d - 1,
        _ => d,
    })
}

/// `src[from..to]` clamped to char boundaries, never panicking.
fn slice(src: &str, from: usize, to: usize) -> &str {
    let mut from = from.min(src.len());
    while from > 0 && !src.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = to.min(src.len()).max(from);
    while to < src.len() && !src.is_char_boundary(to) {
        to += 1;
    }
    src.get(from..to).unwrap_or_default()
}

/// Whitespace-collapsed signature text (capped at 1024 chars).
fn signature(src: &str, from: usize, to: usize) -> String {
    let sig = slice(src, from, to)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    sig.chars().take(1024).collect()
}

/// Exact body text `src[from..to]`, truncated on a char boundary to `max` bytes.
fn body_text(src: &str, from: usize, to: usize, max: usize) -> String {
    let text = slice(src, from, to).trim_end();
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n/* ... truncated by the sace dependency index ... */",
        text.get(..cut).unwrap_or_default()
    )
}

/// The `/** ... */` doc block ending right above line `idx` (attribute / decorator lines in
/// between are skipped), cleaned of comment markers.
fn doc_block_above(src: &str, spans: &[(usize, usize)], idx: usize) -> String {
    let mut i = idx;
    let line = |k: usize| spans.get(k).map_or("", |&(s, e)| slice(src, s, e)).trim();
    while i > 0 && (line(i - 1).starts_with("#[") || line(i - 1).starts_with('@')) {
        i -= 1;
    }
    if i == 0 || !line(i - 1).ends_with("*/") {
        return String::new();
    }
    let end = i - 1;
    let mut start = end;
    while !line(start).starts_with("/*") {
        if start == 0 {
            return String::new();
        }
        start -= 1;
    }
    if !line(start).starts_with("/**") {
        return String::new();
    }
    let mut out = Vec::new();
    for k in start..=end {
        let mut l = line(k);
        l = l.strip_prefix("/**").unwrap_or(l);
        l = l.strip_suffix("*/").unwrap_or(l);
        l = l.trim();
        l = l.strip_prefix('*').unwrap_or(l).trim();
        if !l.is_empty() {
            out.push(l);
        }
    }
    out.join("\n")
}

/// Declarations of one PHP file.
fn extract_php(src: &str, max_body: usize) -> Vec<Decl> {
    let m = mask(src, Lang::Php);
    let spans = line_spans(&m);
    let mut out = Vec::new();
    let mut namespace = String::new();
    // Open types: (qualified name, member depth, end offset).
    let mut types: Vec<(String, i64, usize)> = Vec::new();
    let mut depth: i64 = 0;
    let mut skip_until = 0usize;
    for (idx, &(start, end)) in spans.iter().enumerate() {
        let line = m.get(start..end).unwrap_or_default();
        types.retain(|t| t.2 > start);
        if start >= skip_until {
            let ind = indent_of(line);
            let decl_start = start + ind;
            let text = line.get(ind..).unwrap_or_default();
            if let Some(rest) = strip_word(text, b"namespace") {
                let len = rest
                    .iter()
                    .take_while(|&&c| c != b';' && c != b'{' && !c.is_ascii_whitespace())
                    .count();
                namespace = std::str::from_utf8(rest.get(..len).unwrap_or_default())
                    .unwrap_or_default()
                    .to_string();
            } else if let Some((kind, name, private)) = php_decl(text) {
                let (sig_end, ext_end) = block_extent(&m, decl_start);
                let doc = doc_block_above(src, &spans, idx);
                let contract = signature(src, decl_start, sig_end);
                let body = body_text(src, start, ext_end, max_body);
                if kind == "function" {
                    match types.last() {
                        Some((owner, member_depth, _)) if *member_depth == depth => {
                            if !private {
                                out.push(Decl {
                                    kind: "method",
                                    qualified: format!("{}::{name}", short_name(owner)),
                                    name,
                                    namespace: owner.clone(),
                                    contract,
                                    doc,
                                    body,
                                });
                            }
                        }
                        None => out.push(Decl {
                            kind: "function",
                            qualified: name.clone(),
                            name,
                            namespace: namespace.clone(),
                            contract,
                            doc,
                            body,
                        }),
                        Some(_) => {}
                    }
                    skip_until = ext_end;
                } else if types.is_empty() {
                    let qualified = if namespace.is_empty() {
                        name.clone()
                    } else {
                        format!("{namespace}\\{name}")
                    };
                    types.push((qualified, depth + 1, ext_end));
                    out.push(Decl {
                        kind,
                        qualified: name.clone(),
                        name,
                        namespace: namespace.clone(),
                        contract,
                        doc,
                        body,
                    });
                }
            }
        }
        depth += brace_delta(line);
    }
    out
}

/// Last `\`-separated segment of a qualified PHP name.
fn short_name(qualified: &str) -> &str {
    qualified.rsplit('\\').next().unwrap_or(qualified)
}

/// `(kind, name, is_private)` of a PHP declaration line (modifiers stripped).
fn php_decl(text: &[u8]) -> Option<(&'static str, String, bool)> {
    let mut rest = text;
    let mut private = false;
    loop {
        let mut stripped = false;
        for word in [
            &b"abstract"[..],
            b"final",
            b"readonly",
            b"public",
            b"protected",
            b"private",
            b"static",
        ] {
            if let Some(r) = strip_word(rest, word) {
                private |= word == b"private";
                rest = r;
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    for (word, kind) in [
        (&b"class"[..], "class"),
        (b"interface", "interface"),
        (b"trait", "trait"),
        (b"enum", "enum"),
    ] {
        if let Some(r) = strip_word(rest, word) {
            return ident(r).map(|n| (kind, n, private));
        }
    }
    let r = strip_word(rest, b"function")?;
    let r = r.strip_prefix(b"&").unwrap_or(r);
    ident(r.get(indent_of(r)..)?).map(|n| ("function", n, private))
}

/// Declarations of one `.d.ts` file (members of classes / interfaces are not indexed).
fn extract_ts(src: &str, max_body: usize) -> Vec<Decl> {
    let m = mask(src, Lang::Ts);
    let spans = line_spans(&m);
    let mut out = Vec::new();
    // Open ambient scopes (`declare module "x" {`, `namespace N {`): (name, member depth, end).
    let mut scopes: Vec<(String, i64, usize)> = Vec::new();
    let mut depth: i64 = 0;
    let mut skip_until = 0usize;
    for (idx, &(start, end)) in spans.iter().enumerate() {
        let line = m.get(start..end).unwrap_or_default();
        scopes.retain(|s| s.2 > start);
        let at_scope_level = scopes.last().map_or(0, |s| s.1) == depth;
        if start >= skip_until && at_scope_level {
            let ind = indent_of(line);
            let decl_start = start + ind;
            let text = line.get(ind..).unwrap_or_default();
            if let Some(d) = ts_decl(text) {
                let ambient = d.exported || !scopes.is_empty();
                let namespace = scopes
                    .iter()
                    .map(|s| s.0.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if d.kind == "module" {
                    let (_, ext_end) = block_extent(&m, decl_start);
                    let name = if d.name.is_empty() {
                        module_name(src, &m, decl_start)
                    } else {
                        d.name
                    };
                    scopes.push((name, depth + 1, ext_end));
                } else if ambient {
                    let (sig_end, ext_end) = if d.block {
                        block_extent(&m, decl_start)
                    } else {
                        let e = statement_end(&m, decl_start);
                        (e, e)
                    };
                    let qualified = if namespace.is_empty() {
                        d.name.clone()
                    } else {
                        format!("{namespace}.{}", d.name)
                    };
                    out.push(Decl {
                        kind: d.kind,
                        name: d.name,
                        namespace,
                        qualified,
                        contract: signature(src, decl_start, sig_end)
                            .trim_end_matches(';')
                            .to_string(),
                        doc: doc_block_above(src, &spans, idx),
                        body: body_text(src, start, ext_end, max_body),
                    });
                    skip_until = ext_end;
                }
            }
        }
        depth += brace_delta(line);
    }
    out
}

/// A recognized TypeScript declaration head.
#[derive(Debug)]
struct TsDecl {
    kind: &'static str,
    name: String,
    exported: bool,
    /// Whether the extent is a `{ ... }` block (else a statement ending at `;`).
    block: bool,
}

/// Parse the head of a TypeScript declaration line.
fn ts_decl(text: &[u8]) -> Option<TsDecl> {
    let mut rest = text;
    let mut exported = false;
    loop {
        let mut stripped = false;
        for word in [
            &b"export"[..],
            b"declare",
            b"default",
            b"abstract",
            b"async",
        ] {
            if let Some(r) = strip_word(rest, word) {
                exported |= word == b"export" || word == b"declare";
                rest = r;
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    if let Some(r) = strip_word(rest, b"const")
        && let Some(r2) = strip_word(r, b"enum")
    {
        return ident(r2).map(|name| TsDecl {
            kind: "enum",
            name,
            exported,
            block: true,
        });
    }
    for (word, kind, block) in [
        (&b"function"[..], "function", true),
        (b"class", "class", true),
        (b"interface", "interface", true),
        (b"enum", "enum", true),
        (b"type", "type_alias", false),
        (b"const", "const", false),
        (b"let", "let", false),
        (b"var", "var", false),
    ] {
        if let Some(r) = strip_word(rest, word) {
            let r = r.strip_prefix(b"*").unwrap_or(r);
            return ident(r.get(indent_of(r)..)?).map(|name| TsDecl {
                kind,
                name,
                exported,
                block,
            });
        }
    }
    for word in [&b"namespace"[..], b"module"] {
        if let Some(r) = strip_word(rest, word) {
            // `declare module "pkg" {`: the (masked) string name is read back by the caller.
            let name = ident(r).unwrap_or_default();
            return Some(TsDecl {
                kind: "module",
                name,
                exported,
                block: true,
            });
        }
    }
    None
}

/// The quoted name of `declare module "x"` starting at `start` (masked text is blank there).
fn module_name(src: &str, m: &[u8], start: usize) -> String {
    let (sig_end, _) = block_extent(m, start);
    let head = slice(src, start, sig_end);
    head.split(['"', '\''])
        .nth(1)
        .unwrap_or_default()
        .to_string()
}

/// End of a non-block TypeScript statement starting at `start`: after the first `;` outside
/// brackets, or at a line break outside brackets when neither side continues the expression.
fn statement_end(b: &[u8], start: usize) -> usize {
    let mut nest = 0usize;
    let mut i = start;
    while i < b.len() {
        let c = b.get(i).copied().unwrap_or(0);
        match c {
            b'(' | b'[' | b'{' | b'<' => nest += 1,
            b')' | b']' | b'}' | b'>' => {
                // `=>` is an arrow, not a closing angle bracket.
                if !(c == b'>' && i > 0 && b.get(i - 1) == Some(&b'=')) {
                    nest = nest.saturating_sub(1);
                }
            }
            b';' if nest == 0 => return i + 1,
            b'\n' if nest == 0 => {
                let before = b
                    .get(start..i)
                    .unwrap_or_default()
                    .iter()
                    .rev()
                    .find(|x| !x.is_ascii_whitespace())
                    .copied();
                let after = b
                    .get(i + 1..)
                    .unwrap_or_default()
                    .iter()
                    .find(|x| !x.is_ascii_whitespace())
                    .copied();
                let continues_before = before.is_some_and(|x| b"=|&,:?(<".contains(&x));
                let continues_after = after.is_some_and(|x| b"|&.?=".contains(&x));
                if !continues_before && !continues_after {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Top-level public `class` / `def` declarations of one Python module (`module` = dotted name).
fn extract_python(src: &str, module: &str, max_body: usize) -> Vec<Decl> {
    let m = mask(src, Lang::Python);
    let spans = line_spans(&m);
    let mut out = Vec::new();
    let mut decorator_start: Option<usize> = None;
    for (idx, &(start, end)) in spans.iter().enumerate() {
        let line = m.get(start..end).unwrap_or_default();
        if line.first().is_none_or(u8::is_ascii_whitespace) {
            continue;
        }
        if line.starts_with(b"@") {
            decorator_start.get_or_insert(start);
            continue;
        }
        let head = strip_word(line, b"async").unwrap_or(line);
        let parsed = strip_word(head, b"def")
            .map(|r| ("function", r))
            .or_else(|| strip_word(head, b"class").map(|r| ("class", r)));
        let body_start = decorator_start.take().unwrap_or(start);
        let Some((kind, r)) = parsed else {
            continue;
        };
        let Some(name) = ident(r).filter(|n| !n.starts_with('_')) else {
            continue;
        };
        let sig_end = python_signature_end(&m, start);
        let ext_end = python_block_end(&m, &spans, idx, sig_end);
        out.push(Decl {
            kind,
            qualified: name.clone(),
            name,
            namespace: module.to_string(),
            contract: signature(src, start, sig_end),
            doc: python_docstring(src, sig_end + 1, ext_end),
            body: body_text(src, body_start, ext_end, max_body),
        });
    }
    out
}

/// Offset of the `:` ending a Python `def` / `class` header (outside brackets).
fn python_signature_end(b: &[u8], start: usize) -> usize {
    let mut nest = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'(' | b'[' | b'{' => nest += 1,
            b')' | b']' | b'}' => nest = nest.saturating_sub(1),
            b':' if nest == 0 => return i,
            _ => {}
        }
    }
    b.len()
}

/// End offset of the block whose header ends at `sig_end`: the start of the next non-blank
/// column-0 line after the header (masked, so docstring lines never end it).
fn python_block_end(b: &[u8], spans: &[(usize, usize)], idx: usize, sig_end: usize) -> usize {
    let mut last_code_end = spans.get(idx).map_or(b.len(), |s| s.1).max(sig_end);
    for &(s, e) in spans.iter().skip(idx + 1) {
        if s <= sig_end {
            last_code_end = last_code_end.max(e);
            continue;
        }
        let line = b.get(s..e).unwrap_or_default();
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if !line.first().is_some_and(u8::is_ascii_whitespace) {
            return last_code_end;
        }
        last_code_end = e;
    }
    last_code_end
}

/// The docstring opening a block (first statement in `src[from..to]`), stripped of quotes.
fn python_docstring(src: &str, from: usize, to: usize) -> String {
    let text = slice(src, from, to).trim_start();
    let text = text.trim_start_matches(['r', 'R', 'u', 'U']);
    for q in ["\"\"\"", "'''", "\"", "'"] {
        if let Some(rest) = text.strip_prefix(q)
            && let Some(end) = rest.find(q)
        {
            return rest
                .get(..end)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh, unique scratch directory (the test name keeps parallel tests apart).
    fn tmp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sace-dep-index-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    const MODEL_PHP: &str = r#"<?php

namespace Illuminate\Database\Eloquent;

use ArrayAccess;

/**
 * Base Eloquent model. Braces in strings never count: "{".
 */
abstract class Model implements ArrayAccess
{
    /**
     * Save the model to the database.
     */
    public function save(array $options = []): bool
    {
        $x = "}";
        return true;
    }

    protected static function boot()
    {
        // }
    }

    private function secret() {}

    abstract public function getTable(): string;
}

function helper($a) { return $a; }
"#;

    const DEMO_DTS: &str = r#"/**
 * Greets someone.
 */
export declare function greet(name: string): string;
export interface DemoOptions {
    verbose?: boolean;
    nested: { a: number };
}
export type DemoMode = "fast" | "slow";
export declare const VERSION: string;
declare class Hidden {}
declare module "demo-ext" {
    export function extra(): void;
}
"#;

    #[test]
    fn php_extractor_finds_types_public_methods_functions_and_docs() {
        let decls = extract_php(MODEL_PHP, 64 * 1024);
        let names: Vec<(&str, &str)> = decls.iter().map(|d| (d.kind, d.name.as_str())).collect();
        assert_eq!(
            names,
            vec![
                ("class", "Model"),
                ("method", "save"),
                ("method", "boot"),
                ("method", "getTable"),
                ("function", "helper"),
            ]
        );
        let model = &decls[0];
        assert_eq!(model.namespace, "Illuminate\\Database\\Eloquent");
        assert!(model.doc.contains("Base Eloquent model"));
        assert_eq!(
            model.contract,
            "abstract class Model implements ArrayAccess"
        );
        assert!(model.body.trim_end().ends_with('}'));
        let save = &decls[1];
        assert_eq!(save.qualified, "Model::save");
        assert_eq!(save.namespace, "Illuminate\\Database\\Eloquent\\Model");
        assert_eq!(
            save.contract,
            "public function save(array $options = []): bool"
        );
        assert_eq!(save.doc, "Save the model to the database.");
        assert!(save.body.contains("$x = \"}\";") && save.body.trim_end().ends_with('}'));
        assert_eq!(
            decls[3].body.trim(),
            "abstract public function getTable(): string;"
        );
    }

    #[test]
    fn ts_extractor_finds_exported_and_ambient_declarations() {
        let decls = extract_ts(DEMO_DTS, 64 * 1024);
        let names: Vec<(&str, &str, &str)> = decls
            .iter()
            .map(|d| (d.kind, d.name.as_str(), d.namespace.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("function", "greet", ""),
                ("interface", "DemoOptions", ""),
                ("type_alias", "DemoMode", ""),
                ("const", "VERSION", ""),
                ("class", "Hidden", ""),
                ("function", "extra", "demo-ext"),
            ]
        );
        assert_eq!(decls[0].doc, "Greets someone.");
        assert_eq!(
            decls[0].contract,
            "export declare function greet(name: string): string"
        );
        assert!(decls[1].body.contains("nested: { a: number };"));
        assert!(decls[1].body.trim_end().ends_with('}'));
        assert_eq!(decls[2].body, "export type DemoMode = \"fast\" | \"slow\";");
    }

    #[test]
    fn python_extractor_finds_top_level_public_defs_and_docstrings() {
        let src = "import os\n\n@decorator\ndef get(url: str, *, timeout: float = 1.0) -> \"Response\":\n    \"\"\"Send a GET request.\n\nclass NotReal:\n    \"\"\"\n    return 1\n\n\nclass Session(Base):\n    '''A session.'''\n    def inner(self):\n        pass\n\ndef _private():\n    pass\n";
        let decls = extract_python(src, "requests.api", 4096);
        let names: Vec<(&str, &str)> = decls.iter().map(|d| (d.kind, d.name.as_str())).collect();
        assert_eq!(names, vec![("function", "get"), ("class", "Session")]);
        assert_eq!(
            decls[0].contract,
            "def get(url: str, *, timeout: float = 1.0) -> \"Response\""
        );
        assert!(decls[0].body.starts_with("@decorator\ndef get"));
        assert!(decls[0].body.ends_with("return 1"));
        assert!(decls[0].doc.starts_with("Send a GET request."));
        assert_eq!(decls[1].doc, "A session.");
        assert_eq!(decls[1].namespace, "requests.api");
    }

    #[test]
    fn extractors_never_panic_on_hostile_input() {
        for src in [
            "",
            "{",
            "}}}}",
            "\"unterminated",
            "/* open",
            "class",
            "function &",
            "é{ ü} class Ä {",
            "export declare module",
            "def (",
            "\"\"\"",
            "@\n@\nclass",
        ] {
            let _ = extract_php(src, 3);
            let _ = extract_ts(src, 3);
            let _ = extract_python(src, "m", 3);
        }
        let long =
            "class Big {\n".to_string() + &"    public function f() {}\n".repeat(100) + "}\n";
        let decls = extract_php(&format!("<?php\n{long}"), 64);
        assert!(decls[0].body.contains("truncated"));
        assert_eq!(decls.len(), 101);
    }

    fn fixture(root: &Path, composer: &str) {
        write(root, "composer.lock", composer);
        write(
            root,
            "vendor/laravel/framework/src/Eloquent/Model.php",
            MODEL_PHP,
        );
        write(
            root,
            "vendor/laravel/framework/tests/ModelTest.php",
            "<?php class ModelTest {}",
        );
        write(root, "package-lock.json", "{\"lockfileVersion\": 3}");
        write(root, "node_modules/@types/demo/index.d.ts", DEMO_DTS);
        write(
            root,
            "node_modules/demo/lib/index.js",
            "export function greet() {}",
        );
        write(root, "poetry.lock", "# poetry");
        write(
            root,
            ".venv/lib/python3.12/site-packages/requests/api.py",
            "def get(url):\n    \"\"\"Real.\"\"\"\n    pass\n",
        );
        write(
            root,
            ".venv/lib/python3.12/site-packages/requests/api.pyi",
            "def get(url: str) -> Response: ...\n",
        );
    }

    #[test]
    fn index_builds_once_hits_cache_rekeys_on_lockfile_change_and_is_read_only() {
        let root = tmp_dir("cache");
        let cache = root.join("cache");
        fixture(&root, "{\"packages\": []}");
        let limits = DepLimits::default();

        let first = DepIndex::open_or_build(&root, &cache, &limits, 7)
            .unwrap()
            .unwrap();
        assert!(!first.cache_hit());
        let file = first.path().to_path_buf();
        assert!(file.starts_with(&cache));
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("deps-") && name.ends_with(".sace-deps.db"),
            "{name}"
        );
        let meta = first.meta().unwrap();
        let ecos: Vec<&str> = meta.iter().map(|m| m.ecosystem.as_str()).collect();
        assert_eq!(ecos, vec!["node", "php", "python"]);
        assert!(
            meta.iter()
                .all(|m| m.lockfile_hash == first.key().hash && m.indexed_at_seq == 7)
        );

        // Exact + BM25 search, filters, and exact bodies.
        let filter = DepFilter {
            limit: 10,
            ..DepFilter::default()
        };
        let hits = first
            .search("model", DepSearchMode::Exact, &filter)
            .unwrap();
        assert_eq!(hits[0].symbol.display_name, "Model");
        assert_eq!(hits[0].symbol.package, "laravel/framework");
        assert_eq!(
            hits[0].symbol.path,
            "vendor/laravel/framework/src/Eloquent/Model.php"
        );
        let tests_hit = first
            .search("ModelTest", DepSearchMode::Exact, &filter)
            .unwrap();
        assert!(
            tests_hit.is_empty(),
            "tests/ must be skipped: {tests_hit:?}"
        );
        let sem = first
            .search("save the model", DepSearchMode::Semantic, &filter)
            .unwrap();
        assert!(
            sem.iter().any(|h| h.symbol.display_name == "save"),
            "{sem:?}"
        );
        let hybrid = first
            .search("greet", DepSearchMode::Hybrid, &filter)
            .unwrap();
        assert_eq!(hybrid[0].symbol.package, "@types/demo");
        let py = first.search("get", DepSearchMode::Exact, &filter).unwrap();
        let get = py.iter().find(|h| h.symbol.language == "python").unwrap();
        assert!(get.symbol.path.ends_with("api.pyi"), "stub shadows .py");
        let only_ts = first
            .search(
                "e",
                DepSearchMode::Exact,
                &DepFilter {
                    path_prefix: Some("node_modules/".into()),
                    kind: Some("interface".into()),
                    limit: 10,
                },
            )
            .unwrap();
        assert_eq!(only_ts.len(), 1);
        assert_eq!(only_ts[0].symbol.display_name, "DemoOptions");
        let got = first.get(&hits[0].symbol.symbol_id).unwrap().unwrap();
        assert_eq!(got, hits[0].symbol);
        assert!(
            got.body
                .contains("abstract class Model implements ArrayAccess")
        );
        assert!(first.get("dep:php:nope").unwrap().is_none());

        // The handle is read-only.
        let refused = first.conn.execute("DELETE FROM dep_symbols", []);
        assert!(refused.is_err(), "read-only handle accepted a write");
        let count = first.symbol_count().unwrap();
        assert!(count > 5);
        drop(first);

        // Second open: cache hit, same file, nothing rebuilt.
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let second = DepIndex::open_or_build(&root, &cache, &limits, 99)
            .unwrap()
            .unwrap();
        assert!(second.cache_hit());
        assert_eq!(second.path(), file.as_path());
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        assert_eq!(second.meta().unwrap()[0].indexed_at_seq, 7);
        drop(second);

        // A changed composer.lock produces a new key and a new index file.
        write(
            &root,
            "composer.lock",
            "{\"packages\": [\"laravel/framework\"]}",
        );
        let third = DepIndex::open_or_build(&root, &cache, &limits, 8)
            .unwrap()
            .unwrap();
        assert!(!third.cache_hit());
        assert_ne!(third.path(), file.as_path());
        assert!(file.exists(), "old keyed index is left intact");
        let _ = fs::remove_dir_all(&root);
    }

    /// The `*ZodError*` helper names `@sentry/core` ships next to the real `zod` class.
    const ZOD_ERROR_HELPERS: [&str; 12] = [
        "applyZodErrorsToEvent",
        "isZodError",
        "formatZodError",
        "sentryZodError",
        "flattenZodError",
        "toZodError",
        "parseZodError",
        "zodErrorsIntegration",
        "ZodErrorLike",
        "ZodErrorMap",
        "zodError",
        "assertZodError",
    ];

    /// `node_modules` with `@sentry/core`'s helpers (plus a `.d.cts` twin when `twin`) and
    /// `zod`'s `ZodError` class.
    fn zod_fixture(root: &Path, twin: bool) {
        write(root, "package-lock.json", "{\"lockfileVersion\": 3}");
        let mut sentry = String::new();
        for h in ZOD_ERROR_HELPERS {
            sentry +=
                "/** Sentry zod error helper: zod error zod error. */\nexport declare function ";
            sentry += h;
            sentry += "(error: unknown): void;\n";
        }
        let helpers = "node_modules/@sentry/core/build/types/integrations/zoderrors.d";
        write(root, &format!("{helpers}.ts"), &sentry);
        if twin {
            write(root, &format!("{helpers}.cts"), &sentry);
        }
        write(
            root,
            "node_modules/zod/lib/ZodError.d.ts",
            "export declare class ZodError<T = any> extends Error {\n    issues: unknown[];\n}\n",
        );
    }

    /// Issue #75: searching `ZodError` ranks the exact name first among a dozen `*ZodError*`
    /// helpers in every mode, even with a `limit` below the helper count.
    #[test]
    fn zod_error_ranks_first_among_zod_error_helpers() {
        let root = tmp_dir("zod-rank");
        zod_fixture(&root, false);
        let idx = DepIndex::open_or_build(&root, &root.join("c"), &DepLimits::default(), 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            idx.symbol_count().unwrap(),
            u64::try_from(ZOD_ERROR_HELPERS.len()).unwrap() + 1
        );
        let filter = DepFilter {
            limit: 4,
            ..DepFilter::default()
        };
        for mode in [
            DepSearchMode::Exact,
            DepSearchMode::Semantic,
            DepSearchMode::Hybrid,
        ] {
            let hits = idx.search("ZodError", mode, &filter).unwrap();
            let names: Vec<&str> = hits
                .iter()
                .map(|h| h.symbol.display_name.as_str())
                .collect();
            assert_eq!(names.len(), 4, "{mode:?}: {names:?}");
            assert_eq!(names[0], "ZodError", "{mode:?}: {names:?}");
            assert_eq!(hits[0].symbol.package, "zod", "{mode:?}");
            // Same name, other case: exact-case first, then the case-insensitive match.
            let hits = idx.search("zodError", mode, &filter).unwrap();
            assert_eq!(hits[0].symbol.display_name, "zodError", "{mode:?}");
            assert_eq!(hits[1].symbol.display_name, "ZodError", "{mode:?}");
        }
        // Exact mode: exact, then prefix (`ZodErrorMap`, `ZodErrorLike`), then infix names.
        let hits = idx
            .search("ZodError", DepSearchMode::Exact, &filter)
            .unwrap();
        let names: Vec<&str> = hits
            .iter()
            .map(|h| h.symbol.display_name.as_str())
            .collect();
        assert_eq!(
            names[..4],
            ["ZodError", "zodError", "ZodErrorMap", "ZodErrorLike"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Regression test for large monorepos (100k+ dependency symbols): the file
    /// budget is shared round-robin across packages, so big packages early in the alphabet
    /// cannot exhaust it before `zod`, and a `.d.cts` twin never spends it twice.
    #[test]
    fn node_walk_is_package_fair_and_skips_type_twins() {
        let root = tmp_dir("zod-walk");
        zod_fixture(&root, true);
        for i in 0..10 {
            write(
                &root,
                &format!("node_modules/drizzle-orm/m{i}.d.ts"),
                &format!("export declare function drizzle{i}(): void;\n"),
            );
        }
        // Five files: an alphabetical walk spends them all on `@sentry/core` and `drizzle-orm`.
        let limits = DepLimits {
            max_files: 5,
            ..DepLimits::default()
        };
        let idx = DepIndex::open_or_build(&root, &root.join("c"), &limits, 0)
            .unwrap()
            .unwrap();
        let names = |q: &str| -> Vec<String> {
            let filter = DepFilter {
                limit: 100,
                ..DepFilter::default()
            };
            idx.search(q, DepSearchMode::Exact, &filter)
                .unwrap()
                .into_iter()
                .map(|h| h.symbol.display_name)
                .collect()
        };
        let zod = names("ZodError");
        assert_eq!(zod.len(), ZOD_ERROR_HELPERS.len() + 1, "{zod:?}");
        assert_eq!(zod[0], "ZodError");
        assert_eq!(
            names("drizzle").len(),
            3,
            "round-robin: one file per package per round"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn no_lockfile_means_no_index_and_limits_bound_the_walk() {
        let root = tmp_dir("bounds");
        assert!(lockfile_key(&root).unwrap().is_none());
        assert!(
            DepIndex::open_or_build(&root, &root.join("c"), &DepLimits::default(), 0)
                .unwrap()
                .is_none()
        );
        write(&root, "package-lock.json", "{}");
        for i in 0..5 {
            write(
                &root,
                &format!("node_modules/p{i}/index.d.ts"),
                &format!("export declare function f{i}(): void;\n"),
            );
        }
        let limits = DepLimits {
            max_files: 2,
            ..DepLimits::default()
        };
        let idx = DepIndex::open_or_build(&root, &root.join("c"), &limits, 0)
            .unwrap()
            .unwrap();
        assert_eq!(idx.symbol_count().unwrap(), 2);
        assert_eq!(
            node_package("node_modules/.pnpm/a@1/node_modules/@s/b/x.d.ts"),
            "@s/b"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
