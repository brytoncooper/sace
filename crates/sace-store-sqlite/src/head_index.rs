//! Materialized per-ref HEAD indexes and pinned-base overlays.

use crate::codec::{
    MASK_CTR, OVERLAY_MATERIALIZE_DIVISOR, OVERLAY_MIN_MATERIALIZE_ROWS, decode_blob,
};
use crate::{MASK_SYM, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{CommitPins, StoreError};
use sace_model::{Container, ContainerId, EdgeKind, SnapshotId, SymbolId, SymbolVersion};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};

/// The HEAD index serving reads of one snapshot (#77): the materialized `head_*` index `key`, or
/// the overlay `ov` layered over the materialized base index `key`. An overlay's rows live in the
/// same `head_*` tables under its own key; `head_overlay_masks` lists the base ids it hides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeadIdx {
    /// Materialized index key (`head_refs_synced.ref_name`): the HEAD itself, or the base.
    pub(crate) key: String,
    /// Overlay key (`head_overlays.ov_key`); `None` for a materialized HEAD.
    pub(crate) ov: Option<String>,
}

/// Overlay HEAD indexes (#77): resolution, merged reads and O(k) maintenance.
///
/// Invariants (kept inside every write transaction):
/// - an overlay's base is a materialized index; overlays never stack;
/// - every row an overlay holds under its key is masked, and a masked id without a row is absent;
/// - every overlay symbol's container is masked too (copied from the base when unchanged), so
///   per-key joins of `head_search_fts_ids` / `head_symbols` with `head_containers` stay exact;
/// - when an overlay's path (or existence) of a container differs from the base's, every base
///   member of that container is masked, so unmasked base rows never meet a stale path;
/// - before a base index advances, each overlay over it adopts the pre-images of the rows the
impl SqliteStore {
    /// The index serving HEAD reads of `snapshot_id`: a materialized one when there is one, else an
    /// overlay over a materialized base (`None`: a historical snapshot).
    pub(crate) fn head_idx_impl(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Option<HeadIdx>, StoreError> {
        if let Some(key) = Self::find_synced_head_ref(conn, snapshot_id) {
            return Ok(Some(HeadIdx { key, ov: None }));
        }
        conn.prepare_cached(
            "SELECT o.ov_key, o.base_key FROM head_overlays o \
             JOIN head_refs_synced h ON h.ref_name = o.base_key \
             WHERE o.snapshot_id = ?1 ORDER BY o.ov_key LIMIT 1",
        )
        .map_err(backend)?
        .query_row(params![snapshot_id], |r| {
            Ok(HeadIdx {
                key: r.get(1)?,
                ov: Some(r.get(0)?),
            })
        })
        .optional()
        .map_err(backend)
    }

    /// The snapshot materialized index `key` is synced to.
    pub(crate) fn index_snapshot(
        conn: &Connection,
        key: &str,
    ) -> Result<Option<SnapshotId>, StoreError> {
        conn.prepare_cached("SELECT snapshot_id FROM head_refs_synced WHERE ref_name = ?1")
            .map_err(backend)?
            .query_row(params![key], |r| r.get(0))
            .optional()
            .map_err(backend)
    }

    /// Whether overlay `ov` hides the base row of `id` (mask `kind`).
    pub(crate) fn is_masked(
        conn: &Connection,
        ov: &str,
        kind: i64,
        id: &str,
    ) -> Result<bool, StoreError> {
        conn.prepare_cached(
            "SELECT 1 FROM head_overlay_masks WHERE ov_key = ?1 AND kind = ?2 AND id = ?3",
        )
        .map_err(backend)?
        .exists(params![ov, kind, id])
        .map_err(backend)
    }

    /// Whether `idx` is an overlay hiding the base row of `id` (mask `kind`).
    pub(crate) fn hides(
        conn: &Connection,
        idx: &HeadIdx,
        kind: i64,
        id: &str,
    ) -> Result<bool, StoreError> {
        match idx.ov.as_deref() {
            Some(ov) => Self::is_masked(conn, ov, kind, id),
            None => Ok(false),
        }
    }

    /// The key holding the HEAD row of `id` (mask `kind`) at `idx`: the overlay when it masks
    /// `id` (no row there means absent), else the base.
    pub(crate) fn row_key<'a>(
        conn: &Connection,
        idx: &'a HeadIdx,
        kind: i64,
        id: &str,
    ) -> Result<&'a str, StoreError> {
        match idx.ov.as_deref() {
            Some(ov) if Self::is_masked(conn, ov, kind, id)? => Ok(ov),
            _ => Ok(&idx.key),
        }
    }

    /// Every id of mask `kind` the overlay of `idx` hides (empty for a materialized HEAD).
    pub(crate) fn masked_ids(
        conn: &Connection,
        idx: &HeadIdx,
        kind: i64,
    ) -> Result<BTreeSet<String>, StoreError> {
        let Some(ov) = idx.ov.as_deref() else {
            return Ok(BTreeSet::new());
        };
        let mut stmt = conn
            .prepare_cached("SELECT id FROM head_overlay_masks WHERE ov_key = ?1 AND kind = ?2")
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![ov, kind], |r| r.get(0))
            .map_err(backend)?;
        rows.collect::<Result<_, _>>().map_err(backend)
    }

    pub(crate) fn sym_id_of(sv: &SymbolVersion) -> &str {
        &sv.symbol_id
    }

    pub(crate) fn ctr_id_of(ctr: &Container) -> &str {
        &ctr.container_id
    }

    /// The next row of `rows` whose column 0 decodes as a `T` blob (undecodable rows skipped).
    pub(crate) fn next_decoded<T: DeserializeOwned>(
        rows: &mut rusqlite::Rows<'_>,
    ) -> Result<Option<T>, StoreError> {
        while let Some(row) = rows.next().map_err(backend)? {
            let bytes: Vec<u8> = row.get(0).map_err(backend)?;
            if let Ok(value) = decode_blob::<T>(&bytes) {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// The next row of `rows` with column 0 decoded as a symbol blob (a corrupt blob is an error).
    pub(crate) fn next_blob_strict(
        rows: &mut rusqlite::Rows<'_>,
    ) -> Result<Option<SymbolVersion>, StoreError> {
        match rows.next().map_err(backend)? {
            Some(row) => {
                let bytes: Vec<u8> = row.get(0).map_err(backend)?;
                decode_blob(&bytes).map(Some)
            }
            None => Ok(None),
        }
    }

    /// Every row of `stmt` (run with `params`) whose column 0 decodes as a `T` blob.
    pub(crate) fn decoded_rows<T: DeserializeOwned>(
        stmt: &mut rusqlite::Statement<'_>,
        params: impl rusqlite::Params,
    ) -> Result<Vec<T>, StoreError> {
        let mut rows = stmt.query(params).map_err(backend)?;
        let mut out = Vec::new();
        while let Some(value) = Self::next_decoded(&mut rows)? {
            out.push(value);
        }
        Ok(out)
    }

    /// Feed `sink` the rows of a HEAD in ascending id order: the base layer's rows (`next_base`,
    /// ascending) minus the ids in `masked`, interleaved with the overlay's own rows `ov_rows`
    /// (ascending; none for a materialized HEAD). `sink` returns `Ok(false)` to stop early.
    pub(crate) fn merge_layers<T>(
        mut next_base: impl FnMut() -> Result<Option<T>, StoreError>,
        ov_rows: Vec<T>,
        id_of: fn(&T) -> &str,
        masked: &BTreeSet<String>,
        mut sink: impl FnMut(T) -> Result<bool, StoreError>,
    ) -> Result<(), StoreError> {
        let mut ov_rows = ov_rows.into_iter().peekable();
        loop {
            let base = loop {
                match next_base()? {
                    Some(row) if masked.contains(id_of(&row)) => {}
                    other => break other,
                }
            };
            let Some(base) = base else {
                break;
            };
            while let Some(row) = ov_rows.next_if(|o| id_of(o) < id_of(&base)) {
                if !sink(row)? {
                    return Ok(());
                }
            }
            if !sink(base)? {
                return Ok(());
            }
        }
        for row in ov_rows {
            if !sink(row)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Live symbols with a resolved edge (or `parent_id`) to `target` at `idx`'s HEAD.
    pub(crate) fn head_callers(
        conn: &Connection,
        idx: &HeadIdx,
        target: &str,
    ) -> Result<BTreeSet<SymbolId>, StoreError> {
        let mut stmt = conn
            .prepare_cached("SELECT from_id FROM head_edges WHERE ref_name = ?1 AND to_id = ?2")
            .map_err(backend)?;
        let mut layer = |key: &str| -> Result<Vec<String>, StoreError> {
            stmt.query_map(params![key, target], |r| r.get(0))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)
        };
        let mut out = BTreeSet::new();
        for from in layer(&idx.key)? {
            if !Self::hides(conn, idx, MASK_SYM, &from)? {
                out.insert(from);
            }
        }
        if let Some(ov) = idx.ov.as_deref() {
            out.extend(layer(ov)?);
        }
        Ok(out)
    }

    /// Container of LIVE symbol `symbol_id` at `idx`'s HEAD.
    pub(crate) fn head_live_ctr_of(
        conn: &Connection,
        idx: &HeadIdx,
        symbol_id: &str,
    ) -> Result<Option<ContainerId>, StoreError> {
        let key = Self::row_key(conn, idx, MASK_SYM, symbol_id)?;
        conn.prepare_cached(
            "SELECT container_id FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2 AND alive = 1",
        )
        .map_err(backend)?
        .query_row(params![key, symbol_id], |r| r.get(0))
        .optional()
        .map_err(backend)
    }

    /// Every ref's HEAD snapshot (one scan of `refs`).
    pub(crate) fn ref_head_snapshots(
        conn: &Connection,
    ) -> Result<BTreeSet<SnapshotId>, StoreError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT DISTINCT json_extract(c.payload, '$.snapshot_id') \
                 FROM refs r JOIN commits c ON c.commit_id = r.commit_id",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, Option<String>>(0))
            .map_err(backend)?;
        let mut out = BTreeSet::new();
        for row in rows {
            if let Some(sid) = row.map_err(backend)? {
                out.insert(sid);
            }
        }
        Ok(out)
    }

    /// Every snapshot a GC pin holds (one scan of `gc_pins`): their overlays are kept (#284).
    pub(crate) fn pinned_snapshots(conn: &Connection) -> Result<BTreeSet<SnapshotId>, StoreError> {
        let mut stmt = conn
            .prepare_cached("SELECT DISTINCT snapshot_id FROM gc_pins")
            .map_err(backend)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        rows.collect::<Result<_, _>>().map_err(backend)
    }

    /// Whether a pin other than the committing tx's own `pins` holds `snapshot_id`.
    pub(crate) fn foreign_pin_on(
        conn: &Connection,
        snapshot_id: &str,
        pins: CommitPins<'_>,
    ) -> Result<bool, StoreError> {
        let mut stmt = conn
            .prepare_cached("SELECT pin_id FROM gc_pins WHERE snapshot_id = ?1")
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![snapshot_id], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        for pin in rows {
            if !pins.owns(&pin.map_err(backend)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether some overlay serves `snapshot_id`.
    pub(crate) fn overlay_serves(conn: &Connection, snapshot_id: &str) -> Result<bool, StoreError> {
        conn.prepare_cached("SELECT 1 FROM head_overlays WHERE snapshot_id = ?1")
            .map_err(backend)?
            .exists(params![snapshot_id])
            .map_err(backend)
    }

    /// Whether overlay `ov` holds more than [`OVERLAY_MIN_MATERIALIZE_ROWS`] symbol rows AND more
    /// than `1 / OVERLAY_MATERIALIZE_DIVISOR` of its base `base`'s (the overlay-size budget).
    pub(crate) fn overlay_outgrew_base(
        conn: &Connection,
        ov: &str,
        base: &str,
    ) -> Result<bool, StoreError> {
        let mut count = conn
            .prepare_cached("SELECT COUNT(*) FROM head_symbols WHERE ref_name = ?1")
            .map_err(backend)?;
        let rows: i64 = count
            .query_row(params![ov], |r| r.get(0))
            .map_err(backend)?;
        if rows <= OVERLAY_MIN_MATERIALIZE_ROWS {
            return Ok(false);
        }
        let base_rows: i64 = count
            .query_row(params![base], |r| r.get(0))
            .map_err(backend)?;
        Ok(rows.saturating_mul(OVERLAY_MATERIALIZE_DIVISOR) > base_rows)
    }

    /// Hide `id` (mask `kind`) of the base from overlay `ov`.
    pub(crate) fn mask_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        kind: i64,
        id: &str,
    ) -> Result<(), StoreError> {
        tx.prepare_cached(
            "INSERT OR IGNORE INTO head_overlay_masks(ov_key, kind, id) VALUES (?1, ?2, ?3)",
        )
        .map_err(backend)?
        .execute(params![ov, kind, id])
        .map_err(backend)?;
        Ok(())
    }

    /// Register (or re-point) overlay `ov` over materialized `base` as the index of `snapshot_id`.
    pub(crate) fn register_overlay_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO head_overlays(ov_key, base_key, snapshot_id) VALUES (?1, ?2, ?3) \
             ON CONFLICT(ov_key) DO UPDATE SET base_key = excluded.base_key, \
               snapshot_id = excluded.snapshot_id",
            params![ov, base, snapshot_id],
        )
        .map_err(backend)?;
        Ok(())
    }

    /// Drop the derived rows (reverse edges, name / body / BM25 FTS rows, unresolved edges) of
    /// `symbol_id` under `key`, whose previous structural row was live iff `was_live`.
    pub(crate) fn clear_symbol_rows_in_tx(
        tx: &rusqlite::Transaction<'_>,
        key: &str,
        symbol_id: &str,
        was_live: bool,
    ) -> Result<(), StoreError> {
        tx.prepare_cached("DELETE FROM head_edges WHERE ref_name = ?1 AND from_id = ?2")
            .map_err(backend)?
            .execute(params![key, symbol_id])
            .map_err(backend)?;
        if was_live {
            // `ref_name` / `symbol_id` are UNINDEXED FTS5 columns: only pay for the scan when a
            // name row can exist (dead and fresh symbols have none).
            tx.prepare_cached(
                "DELETE FROM head_symbols_fts WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .execute(params![key, symbol_id])
            .map_err(backend)?;
        }
        if Self::drop_body_row(tx, key, symbol_id)?.is_some() {
            tx.prepare_cached(
                "DELETE FROM head_bodies_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .execute(params![key, symbol_id])
            .map_err(backend)?;
        }
        Self::drop_search_row(tx, key, symbol_id)
    }

    /// (Re)write every HEAD row of `sv` under `key`: the structural row (blob `blob_key`) and,
    /// when live, its reverse edges, name / body / BM25 (`path`) FTS rows and unresolved edges.
    pub(crate) fn put_symbol_rows_in_tx(
        tx: &rusqlite::Transaction<'_>,
        key: &str,
        sv: &SymbolVersion,
        blob_key: &str,
        path: &str,
    ) -> Result<(), StoreError> {
        let was_live: Option<bool> = tx
            .prepare_cached("SELECT alive FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2")
            .map_err(backend)?
            .query_row(params![key, sv.symbol_id], |r| Ok(r.get::<_, i64>(0)? != 0))
            .optional()
            .map_err(backend)?;
        if let Some(was_live) = was_live {
            Self::clear_symbol_rows_in_tx(tx, key, &sv.symbol_id, was_live)?;
        }
        tx.prepare_cached(
            "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(ref_name, symbol_id) DO UPDATE SET \
               version_hash = excluded.version_hash, \
               display_name = excluded.display_name, \
               namespace = excluded.namespace, \
               container_id = excluded.container_id, \
               alive = excluded.alive",
        )
        .map_err(backend)?
        .execute(params![
            key,
            sv.symbol_id,
            blob_key,
            sv.display_name,
            sv.namespace,
            sv.container_id,
            i64::from(sv.alive)
        ])
        .map_err(backend)?;
        if !sv.alive {
            return Ok(());
        }
        tx.prepare_cached(
            "INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) VALUES (?1, ?2, ?3)",
        )
        .map_err(backend)?
        .execute(params![key, sv.symbol_id, sv.display_name])
        .map_err(backend)?;
        let mut ins_edge = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id) VALUES (?1, ?2, ?3)",
            )
            .map_err(backend)?;
        let resolved = sv.refs.iter().filter(|e| e.kind != EdgeKind::Unresolved);
        for to in resolved.map(|e| &e.to).chain(sv.parent_id.as_ref()) {
            ins_edge
                .execute(params![key, sv.symbol_id, to])
                .map_err(backend)?;
        }
        Self::put_body_row(tx, key, &sv.symbol_id, &sv.body)?;
        Self::insert_search_row(tx, key, sv, path)
    }

    /// `path_meta` of container `cid` at the HEAD of overlay `ov` over `base` (`None`: absent).
    pub(crate) fn overlay_ctr_path(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        cid: &str,
    ) -> Result<Option<String>, StoreError> {
        let key = if Self::is_masked(tx, ov, MASK_CTR, cid)? {
            ov
        } else {
            base
        };
        tx.prepare_cached(
            "SELECT path_meta FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
        )
        .map_err(backend)?
        .query_row(params![key, cid], |r| r.get(0))
        .optional()
        .map_err(backend)
    }

    /// Unless `ov` already masks container `cid`, mask it and copy `base`'s current row of it
    /// (none when `base` has none, i.e. absent at `ov`'s HEAD too).
    pub(crate) fn adopt_base_container_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        cid: &str,
    ) -> Result<(), StoreError> {
        if Self::is_masked(tx, ov, MASK_CTR, cid)? {
            return Ok(());
        }
        Self::mask_in_tx(tx, ov, MASK_CTR, cid)?;
        tx.prepare_cached(
            "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
             SELECT ?1, container_id, container_hash, path_meta FROM head_containers \
             WHERE ref_name = ?2 AND container_id = ?3",
        )
        .map_err(backend)?
        .execute(params![ov, base, cid])
        .map_err(backend)?;
        Ok(())
    }

    /// Unless `ov` already masks symbol `symbol_id`, mask it and copy `base`'s current record of
    /// it (with its container, see [`Self::adopt_base_container_in_tx`]); a symbol `base` lacks is
    /// left masked without a row, i.e. absent at `ov`'s HEAD.
    pub(crate) fn adopt_base_symbol_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        symbol_id: &str,
    ) -> Result<(), StoreError> {
        if Self::is_masked(tx, ov, MASK_SYM, symbol_id)? {
            return Ok(());
        }
        Self::mask_in_tx(tx, ov, MASK_SYM, symbol_id)?;
        let vh: Option<String> = tx
            .prepare_cached(
                "SELECT version_hash FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![base, symbol_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        let Some(vh) = vh else {
            return Ok(());
        };
        let sv = Self::load_sym_blob(tx, &vh)?;
        Self::adopt_base_container_in_tx(tx, ov, base, &sv.container_id)?;
        let path = Self::overlay_ctr_path(tx, ov, base, &sv.container_id)?.unwrap_or_default();
        Self::put_symbol_rows_in_tx(tx, ov, &sv, &vh, &path)
    }

    /// [`Self::adopt_base_symbol_in_tx`] for every symbol `base` places in container `cid`.
    pub(crate) fn adopt_base_members_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        cid: &str,
    ) -> Result<(), StoreError> {
        let members: Vec<String> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT symbol_id FROM head_symbols WHERE ref_name = ?1 AND container_id = ?2",
                )
                .map_err(backend)?;
            stmt.query_map(params![base, cid], |r| r.get(0))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        for symbol_id in members {
            Self::adopt_base_symbol_in_tx(tx, ov, base, &symbol_id)?;
        }
        Ok(())
    }

    /// `path_meta` of container `cid` in materialized index `key` (`None`: absent).
    pub(crate) fn key_ctr_path(
        tx: &rusqlite::Transaction<'_>,
        key: &str,
        cid: &str,
    ) -> Result<Option<String>, StoreError> {
        tx.prepare_cached(
            "SELECT path_meta FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
        )
        .map_err(backend)?
        .query_row(params![key, cid], |r| r.get(0))
        .optional()
        .map_err(backend)
    }

    /// Move overlay `ov` (over materialized `base`) along one delta commit in O(k), plus the
    /// members of containers whose path changes or that are deleted. Mirrors
    /// [`Self::apply_delta_to_head_in_tx`]: same rows, same path tokens.
    pub(crate) fn apply_delta_to_overlay_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
        deleted_containers: &BTreeSet<ContainerId>,
        blob_keys: &BTreeMap<SymbolId, String>,
    ) -> Result<(), StoreError> {
        for cid in deleted_containers {
            // Untouched members keep their rows (as in a materialized index), now owned by `ov`
            // so the base's container row never answers a join for them.
            if Self::key_ctr_path(tx, base, cid)?.is_some() {
                Self::adopt_base_members_in_tx(tx, ov, base, cid)?;
            }
            Self::mask_in_tx(tx, ov, MASK_CTR, cid)?;
            tx.prepare_cached(
                "DELETE FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
            )
            .map_err(backend)?
            .execute(params![ov, cid])
            .map_err(backend)?;
        }
        for (cid, ctr) in delta_containers {
            let old_path = Self::overlay_ctr_path(tx, ov, base, cid)?;
            Self::mask_in_tx(tx, ov, MASK_CTR, cid)?;
            tx.prepare_cached(
                "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(ref_name, container_id) DO UPDATE SET \
                   container_hash = excluded.container_hash, \
                   path_meta = excluded.path_meta",
            )
            .map_err(backend)?
            .execute(params![ov, cid, ctr.container_hash, ctr.path_meta])
            .map_err(backend)?;
            if old_path.is_some_and(|p| p != ctr.path_meta) {
                // Re-index the path tokens of the overlay's own untouched live members.
                let members: Vec<String> = {
                    let mut stmt = tx
                        .prepare_cached(
                            "SELECT symbol_id FROM head_search_fts_ids WHERE ref_name = ?1 AND container_id = ?2",
                        )
                        .map_err(backend)?;
                    stmt.query_map(params![ov, cid], |r| r.get(0))
                        .map_err(backend)?
                        .collect::<Result<_, _>>()
                        .map_err(backend)?
                };
                for sid in members {
                    if delta_symbols.contains_key(&sid) {
                        continue;
                    }
                    let vh: Option<String> = tx
                        .prepare_cached(
                            "SELECT version_hash FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2 AND alive = 1",
                        )
                        .map_err(backend)?
                        .query_row(params![ov, sid], |r| r.get(0))
                        .optional()
                        .map_err(backend)?;
                    if let Some(vh) = vh {
                        let sv = Self::load_sym_blob(tx, &vh)?;
                        Self::put_search_row(tx, ov, &sv, &ctr.path_meta)?;
                    }
                }
            }
            if Self::key_ctr_path(tx, base, cid)?.is_some_and(|p| p != ctr.path_meta) {
                Self::adopt_base_members_in_tx(tx, ov, base, cid)?;
            }
        }
        for (sid, sv) in delta_symbols {
            Self::mask_in_tx(tx, ov, MASK_SYM, sid)?;
            Self::adopt_base_container_in_tx(tx, ov, base, &sv.container_id)?;
            let path = Self::overlay_ctr_path(tx, ov, base, &sv.container_id)?.unwrap_or_default();
            let key = blob_keys.get(sid).unwrap_or(&sv.version_hash);
            Self::put_symbol_rows_in_tx(tx, ov, sv, key, &path)?;
        }
        Ok(())
    }

    /// Called BEFORE materialized index `base` applies a delta: every overlay layered on it
    /// adopts the pre-images of the rows that delta overwrites (and an absence mask for the ids it
    /// creates), so each keeps reading its own snapshot: O(k) per overlay, zero full copies.
    pub(crate) fn rebase_overlays_in_tx(
        tx: &rusqlite::Transaction<'_>,
        base: &str,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
        deleted_containers: &BTreeSet<ContainerId>,
    ) -> Result<(), StoreError> {
        let overlays: Vec<String> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT ov_key FROM head_overlays WHERE base_key = ?1 ORDER BY ov_key",
                )
                .map_err(backend)?;
            stmt.query_map(params![base], |r| r.get(0))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        for ov in &overlays {
            for cid in delta_containers.keys().chain(deleted_containers) {
                Self::adopt_base_container_in_tx(tx, ov, base, cid)?;
                let new_base = delta_containers.get(cid).map(|c| c.path_meta.as_str());
                if Self::key_ctr_path(tx, ov, cid)?.as_deref() != new_base {
                    Self::adopt_base_members_in_tx(tx, ov, base, cid)?;
                }
            }
            for sid in delta_symbols.keys() {
                Self::adopt_base_symbol_in_tx(tx, ov, base, sid)?;
            }
        }
        Ok(())
    }

    /// Copy every row and mask of overlay `from` (over `base`) to the new overlay `to`: O(overlay).
    pub(crate) fn copy_overlay_in_tx(
        tx: &rusqlite::Transaction<'_>,
        from: &str,
        to: &str,
        base: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT OR IGNORE INTO head_overlay_masks(ov_key, kind, id) \
             SELECT ?2, kind, id FROM head_overlay_masks WHERE ov_key = ?1",
            params![from, to],
        )
        .map_err(backend)?;
        tx.execute(
            "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
             SELECT ?2, container_id, container_hash, path_meta FROM head_containers WHERE ref_name = ?1",
            params![from, to],
        )
        .map_err(backend)?;
        let versions: Vec<String> = {
            let mut stmt = tx
                .prepare_cached("SELECT version_hash FROM head_symbols WHERE ref_name = ?1")
                .map_err(backend)?;
            stmt.query_map(params![from], |r| r.get(0))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        for vh in versions {
            let sv = Self::load_sym_blob(tx, &vh)?;
            let path = Self::overlay_ctr_path(tx, to, base, &sv.container_id)?.unwrap_or_default();
            Self::put_symbol_rows_in_tx(tx, to, &sv, &vh, &path)?;
        }
        Ok(())
    }

    /// Replace overlay `ov` (over `base`, serving `snapshot_id`) with a materialized index once it
    /// holds more than [`OVERLAY_MIN_MATERIALIZE_ROWS`] symbol rows AND more than
    /// `1 / OVERLAY_MATERIALIZE_DIVISOR` of its base's.
    pub(crate) fn materialize_large_overlay_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ov: &str,
        base: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        if !Self::overlay_outgrew_base(tx, ov, base)? {
            return Ok(());
        }
        Self::drop_head_index_in_tx(tx, ov)?;
        let key = Self::fresh_index_key(tx, ov)?;
        Self::rebuild_head_index_in_tx(tx, &key, snapshot_id)
    }
}
