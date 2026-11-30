//! Arbitrary N-Way Causal DAG Branch Merge Engine (SACE v3 §5.4, `proofs/SACE/Merge.lean`).
//!
//! Supports merging ANY number of branches `N >= 2` (3-way, 5-way, 20-way, ...) in one atomic
//! N-parent merge commit with:
//! 1. Per-symbol causal dominance (handles criss-cross DAGs with zero false conflicts)
//! 2. Orthogonal body vs. metadata merge (edit body on branch A + rename/move on branch B)
//! 3. Commutative N-way container merge
//! 4. Cross-branch semantic validation: whole-snapshot core checks (live refs, scope uniqueness
//!    except collisions every parent already had) in linear time, plus `LanguageAdapter`
//!    validation of the merge's scoped check set only
//! 5. Proven order-independence (commutativity), duplicate idempotence, and causal idempotence.

use crate::adapter::LanguageAdapter;
use crate::commit::same_container_meta;
use crate::store::{ObjectStore, StoreError};
use sace_model::Diagnostic;
use sace_model::{
    AgentId, Commit, CommitId, Container, ContainerId, ScopeKey, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeConflict {
    /// Two or more causally incomparable edits modified the same symbol incompatibly.
    SymbolConflict {
        symbol_id: SymbolId,
        competing_commits: BTreeSet<CommitId>,
    },
    /// Cross-branch semantic or scope conflict across the merged N branches.
    SemanticConflict(Vec<Diagnostic>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged(Snapshot),
    Conflicts(Vec<MergeConflict>),
}

/// The single element of `set`, or `None` when it has zero or several.
fn sole<'a>(set: &BTreeSet<&'a String>) -> Option<&'a String> {
    if set.len() == 1 {
        set.first().copied()
    } else {
        None
    }
}

/// Whether live symbols `a` and `b` already share scope key `key` in EVERY parent of the merge
/// (issue #78), i.e. the collision is inherited from history every branch shares, not
/// introduced by the merge.
///
/// Fails closed: a duplicate that only one branch has (single-branch import, or two branches
/// concurrently adding the same name) is missing from at least one parent, so it is still
/// reported; an empty parent set tolerates nothing. Symmetric in `a`/`b` and in parent order,
/// so the merge stays commutative.
fn inherited_scope_collision(
    parents: &BTreeMap<CommitId, Snapshot>,
    a: &SymbolId,
    b: &SymbolId,
    key: &ScopeKey,
) -> bool {
    let live_with_key = |snap: &Snapshot, sid: &SymbolId| {
        snap.symbols
            .get(sid)
            .is_some_and(|sv| sv.alive && sv.scope_key() == *key)
    };
    !parents.is_empty()
        && parents
            .values()
            .all(|p| live_with_key(p, a) && live_with_key(p, b))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MergeEngine;

impl MergeEngine {
    /// Strict causal precedence in the DAG (`a != b` and `a ∈ ancestors(b)`).
    fn strictly_before(anc_map: &BTreeMap<CommitId, BTreeSet<CommitId>>, a: &str, b: &str) -> bool {
        if a == b || a.is_empty() {
            return a != b && !b.is_empty();
        }
        anc_map.get(b).is_some_and(|ancs| ancs.contains(a))
    }

    /// Containers at the merge base of `commits`: the union over their maximal common ancestors
    /// (lowest id first on a collision). `None` when there is no common ancestor or a base
    /// snapshot is no longer loadable (the caller then falls back to base-free rules).
    fn merge_base_containers(
        store: &dyn ObjectStore,
        anc_map: &BTreeMap<CommitId, BTreeSet<CommitId>>,
        commits: &BTreeSet<CommitId>,
    ) -> Option<BTreeMap<ContainerId, Container>> {
        let mut common: Option<BTreeSet<CommitId>> = None;
        for cid in commits {
            let ancs = anc_map.get(cid)?;
            common = Some(match common {
                None => ancs.clone(),
                Some(acc) => acc.intersection(ancs).cloned().collect(),
            });
        }
        let common = common?;
        let lcas: Vec<&CommitId> = common
            .iter()
            .filter(|c| !common.iter().any(|o| Self::strictly_before(anc_map, c, o)))
            .collect();
        if lcas.is_empty() {
            return None;
        }
        let mut out = BTreeMap::new();
        for lca in lcas {
            let snap_id = store.get_commit(lca).ok()?.snapshot_id;
            for c in store.list_containers_in_snapshot(&snap_id, "").ok()? {
                out.entry(c.container_id.clone()).or_insert(c);
            }
        }
        Some(out)
    }

    /// Whole-snapshot core checks (`coreValid`, `proofs/SACE/Adapter.lean`): every resolved ref
    /// of a live symbol points at a live symbol, and no two live symbols share a scope key,
    /// except a pair that already shares that key in EVERY parent (issue #78, see
    /// [`inherited_scope_collision`]): the merge did not introduce it, so a baseline collision
    /// in an untouched file never blocks an unrelated merge.
    ///
    /// `O(E + N log N)`: one pass indexes live symbols by `ScopeKey`, a second emits the
    /// diagnostics in the order of the former all-pairs loop (per symbol in id order: its
    /// dangling refs, then every other symbol with the same key, in id order).
    fn core_diagnostics(
        merged: &Snapshot,
        parents: &BTreeMap<CommitId, Snapshot>,
    ) -> Vec<Diagnostic> {
        let mut by_scope: BTreeMap<ScopeKey, Vec<&SymbolId>> = BTreeMap::new();
        for (sid, sv) in merged.live_symbols() {
            by_scope.entry(sv.scope_key()).or_default().push(sid);
        }
        let mut diags = Vec::new();
        for (sid, sv) in merged.live_symbols() {
            for dep in sv.resolved_deps() {
                let dep_alive = merged.symbols.get(&dep).is_some_and(|d| d.alive);
                if !dep_alive {
                    diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("cross-branch dangling ref to `{dep}`"),
                        suggestion: None,
                    });
                }
            }
            let key = sv.scope_key();
            let Some(peers) = by_scope.get(&key) else {
                continue;
            };
            for other_id in peers
                .iter()
                .filter(|o| **o != sid && !inherited_scope_collision(parents, sid, o, &key))
            {
                diags.push(Diagnostic {
                    symbol_id: sid.clone(),
                    line: 1,
                    message: format!(
                        "cross-branch scope collision on ({}, {}, {}) with `{other_id}`",
                        key.container_id, key.namespace, key.display_name
                    ),
                    suggestion: None,
                });
            }
        }
        diags
    }

    /// The symbols the adapter re-validates on `merged` (never the whole repository).
    ///
    /// This is the commit Phase-1 `scopedCheckSet` (`proofs/SACE/Commit.lean`) of `merged` read
    /// as a write set over EACH parent snapshot `p`, unioned over the parents:
    /// 1. every symbol whose merged version differs from `p` (created, modified or deleted on
    ///    another branch, or combined by the orthogonal body/metadata merge);
    /// 2. every live dependent `impacted` on `merged` by such a symbol whose `face` differs from
    ///    `p` (this includes cross-language contract peers, which `impacted` reports);
    /// 3. every live member of a container whose record (metadata, imports, `order_ver`,
    ///    `members`) differs from `p`: the merge's `order_touched`.
    ///
    /// Soundness: `merged` is exactly `p` plus the writes of item 1, so `phase2_commit_sound`
    /// with `main = checked = p` (its staleness guards hold trivially) proves `merged`
    /// `fullValid` as soon as ONE parent is `fullValid` and that parent's set passes; scope
    /// uniqueness is checked over the whole snapshot by [`Self::core_diagnostics`], except for a
    /// pair every parent already had (issue #78, [`inherited_scope_collision`]). The union is a
    /// superset of every single-parent set, and is independent of parent order (commutativity).
    fn scoped_check_set(
        adapter: &dyn LanguageAdapter,
        merged: &Snapshot,
        parents: &BTreeMap<CommitId, Snapshot>,
    ) -> BTreeSet<SymbolId> {
        let mut to_check: BTreeSet<SymbolId> = BTreeSet::new();
        let mut face_changed: Vec<&SymbolId> = Vec::new();
        // Step 1 merged every symbol id of every parent, so `merged.symbols` covers them all.
        for (sid, sv) in &merged.symbols {
            let mut changed = false;
            let mut face = false;
            for p in parents.values() {
                let prev = p.symbols.get(sid);
                if prev.is_none_or(|old| old.version_hash != sv.version_hash) {
                    changed = true;
                    face = face || prev.is_none_or(|old| old.face() != sv.face());
                }
            }
            if changed {
                to_check.insert(sid.clone());
            }
            if face {
                face_changed.push(sid);
            }
        }
        for sid in face_changed {
            to_check.extend(adapter.impacted(merged, sid));
        }
        for (cid, ctr) in &merged.containers {
            let touched = parents.values().any(|p| {
                p.containers.get(cid).is_none_or(|old| {
                    old.order_ver != ctr.order_ver
                        || old.members != ctr.members
                        || !same_container_meta(Some(old), Some(ctr))
                })
            });
            if touched {
                to_check.extend(ctr.members.iter().cloned());
            }
        }
        to_check
    }

    /// Compute the pure, order-independent N-way merge of ANY non-empty slice of commit IDs.
    ///
    /// Deduplicates and canonicalizes `commit_ids` as a `BTreeSet` first, guaranteeing
    /// exact permutation-invariance and duplicate-idempotence for arbitrary `N`.
    pub fn merge_commits(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        commit_ids: &[CommitId],
    ) -> Result<MergeOutcome, StoreError> {
        let unique_cids: BTreeSet<CommitId> = commit_ids.iter().cloned().collect();
        assert!(
            !unique_cids.is_empty(),
            "merge_commits requires at least 1 commit"
        );

        // Load snapshots & build ancestry map for all commits and symbol provenance commits.
        let mut snaps: BTreeMap<CommitId, Snapshot> = BTreeMap::new();
        let mut anc_map: BTreeMap<CommitId, BTreeSet<CommitId>> = BTreeMap::new();
        let mut all_syms: BTreeSet<SymbolId> = BTreeSet::new();
        let mut all_ctrs: BTreeSet<ContainerId> = BTreeSet::new();

        for cid in &unique_cids {
            let commit = store.get_commit(cid)?;
            let snap = store.get_snapshot(&commit.snapshot_id)?;
            for sid in snap.symbols.keys() {
                all_syms.insert(sid.clone());
            }
            for ctr_id in snap.containers.keys() {
                all_ctrs.insert(ctr_id.clone());
            }
            let ancs = store.ancestors(cid)?;
            for a in &ancs {
                if !anc_map.contains_key(a)
                    && let Ok(sub_ancs) = store.ancestors(a)
                {
                    anc_map.insert(a.clone(), sub_ancs);
                }
            }
            anc_map.insert(cid.clone(), ancs);
            snaps.insert(cid.clone(), snap);
        }

        // Also ensure ancestry exists for every provenance commit ID referenced by any symbol.
        for snap in snaps.values() {
            for sv in snap.symbols.values() {
                for prov in [&sv.last_commit, &sv.body_commit, &sv.meta_commit] {
                    if !prov.is_empty()
                        && !anc_map.contains_key(prov)
                        && let Ok(sub_ancs) = store.ancestors(prov)
                    {
                        anc_map.insert(prov.clone(), sub_ancs);
                    }
                }
            }
        }

        let mut conflicts = Vec::new();
        let mut merged_syms: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();

        // Step 1: Per-symbol causal dominance + orthogonal body/metadata merge
        for sid in &all_syms {
            let mut present: Vec<SymbolVersion> = Vec::new();
            for snap in snaps.values() {
                if let Some(sv) = snap.symbols.get(sid) {
                    present.push(sv.clone());
                }
            }
            if present.is_empty() {
                continue;
            }

            // Filter to causally maximal entries by `last_commit` (deduplicated by `version_hash`).
            let mut maximal: Vec<SymbolVersion> = Vec::new();
            for cand in &present {
                let dominated = present.iter().any(|other| {
                    Self::strictly_before(&anc_map, &cand.last_commit, &other.last_commit)
                });
                if !dominated && !maximal.iter().any(|m| m.version_hash == cand.version_hash) {
                    maximal.push(cand.clone());
                }
            }

            if maximal.len() == 1
                && let Some(only) = maximal.pop()
            {
                merged_syms.insert(sid.clone(), only);
                continue;
            }

            // Attempt orthogonal body vs. metadata merge (all maximal entries alive,
            // exactly 1 maximal body lineage AND exactly 1 maximal metadata lineage).
            let all_alive = maximal.iter().all(|m| m.alive);
            let max_body_commits: BTreeSet<&String> = maximal
                .iter()
                .map(|m| &m.body_commit)
                .filter(|bv| {
                    !maximal
                        .iter()
                        .any(|o| Self::strictly_before(&anc_map, bv, &o.body_commit))
                })
                .collect();
            let max_meta_commits: BTreeSet<&String> = maximal
                .iter()
                .map(|m| &m.meta_commit)
                .filter(|mv| {
                    !maximal
                        .iter()
                        .any(|o| Self::strictly_before(&anc_map, mv, &o.meta_commit))
                })
                .collect();

            // Exactly one maximal lineage each; the winners are always found in `maximal` (the
            // sets were built from it), and a miss would fall through to the conflict branch.
            if all_alive
                && let (Some(body_lineage), Some(meta_lineage)) =
                    (sole(&max_body_commits), sole(&max_meta_commits))
                && let Some(bw) = maximal.iter().find(|m| &m.body_commit == body_lineage)
                && let Some(mw) = maximal.iter().find(|m| &m.meta_commit == meta_lineage)
            {
                let mut combined = bw.clone();
                combined.display_name.clone_from(&mw.display_name);
                combined.namespace.clone_from(&mw.namespace);
                combined.container_id.clone_from(&mw.container_id);
                combined.parent_id.clone_from(&mw.parent_id);
                combined.visibility.clone_from(&mw.visibility);
                combined.doc.clone_from(&mw.doc);
                combined.meta_commit.clone_from(&mw.meta_commit);
                combined.sym_ver = bw.sym_ver.max(mw.sym_ver);
                combined.rehash();
                merged_syms.insert(sid.clone(), combined);
            } else {
                let competing_commits: BTreeSet<CommitId> =
                    maximal.iter().map(|m| m.last_commit.clone()).collect();
                conflicts.push(MergeConflict::SymbolConflict {
                    symbol_id: sid.clone(),
                    competing_commits,
                });
            }
        }

        if !conflicts.is_empty() {
            return Ok(MergeOutcome::Conflicts(conflicts));
        }

        // Step 2: Commutative N-way container reconstruction against the merge base (the
        // maximal common ancestors): a container absent on a branch but present at the base was
        // DELETED there (never resurrected), one absent at the base was CREATED; concurrent
        // `external_imports` edits are 3-way merged; any other divergent edit, delete-vs-modify,
        // or live symbol left in a deleted container is a semantic conflict.
        let base_ctrs = Self::merge_base_containers(store, &anc_map, &unique_cids);
        // Live members (symbol-id order) and tombstone presence per container, grouped in one
        // pass so the per-container work below is linear in the symbol count, not `O(C * N)`.
        let mut ctr_live: BTreeMap<&ContainerId, Vec<(&SymbolId, u64)>> = BTreeMap::new();
        let mut ctr_has_dead: BTreeSet<&ContainerId> = BTreeSet::new();
        for (sid, sv) in &merged_syms {
            if sv.alive {
                ctr_live
                    .entry(&sv.container_id)
                    .or_default()
                    .push((sid, sv.order_rank));
            } else {
                ctr_has_dead.insert(&sv.container_id);
            }
        }
        let no_live: Vec<(&SymbolId, u64)> = Vec::new();
        let mut ctr_diags: Vec<Diagnostic> = Vec::new();
        let mut merged_ctrs: BTreeMap<ContainerId, Container> = BTreeMap::new();
        for ctr_id in &all_ctrs {
            let versions: Vec<Option<&Container>> = snaps
                .values()
                .map(|snap| snap.containers.get(ctr_id))
                .collect();
            let present: Vec<&Container> = versions.iter().flatten().copied().collect();
            let live = ctr_live.get(ctr_id).unwrap_or(&no_live);
            let order_ver = present.iter().map(|c| c.order_ver).max().unwrap_or(0);
            let chosen: Option<Container> = if let Some(base) = &base_ctrs {
                let base_c = base.get(ctr_id);
                let mut changed: Vec<Option<&Container>> = Vec::new();
                for v in &versions {
                    if !same_container_meta(*v, base_c)
                        && !changed.iter().any(|c| same_container_meta(*c, *v))
                    {
                        changed.push(*v);
                    }
                }
                match changed.as_slice() {
                    [] => base_c.cloned(),
                    [only] => only.cloned(),
                    many => match (base_c, many.iter().all(Option::is_some)) {
                        (Some(b), true)
                            if many.iter().flatten().all(|v| {
                                let mut probe = (*v).clone();
                                probe.external_imports.clone_from(&b.external_imports);
                                same_container_meta(Some(&probe), Some(b))
                            }) =>
                        {
                            // Canonical N-way import merge (independent of commit ids): the
                            // base order minus every branch's removals, then the union of every
                            // branch's additions in sorted order.
                            let removed: BTreeSet<&String> = many
                                .iter()
                                .flatten()
                                .flat_map(|v| {
                                    b.external_imports
                                        .iter()
                                        .filter(|l| !v.external_imports.contains(l))
                                })
                                .collect();
                            let added: BTreeSet<&String> = many
                                .iter()
                                .flatten()
                                .flat_map(|v| {
                                    v.external_imports
                                        .iter()
                                        .filter(|l| !b.external_imports.contains(l))
                                })
                                .collect();
                            let mut acc = b.clone();
                            acc.external_imports = b
                                .external_imports
                                .iter()
                                .filter(|l| !removed.contains(l))
                                .chain(added)
                                .cloned()
                                .collect();
                            Some(acc)
                        }
                        _ => {
                            ctr_diags.push(Diagnostic {
                                    symbol_id: ctr_id.clone(),
                                    line: 1,
                                    message: format!(
                                        "container `{ctr_id}` was changed incompatibly on several branches (deleted vs modified, or divergent metadata)"
                                    ),
                                    suggestion: Some(
                                        "merge the container edits on one branch first".into(),
                                    ),
                                });
                            None
                        }
                    },
                }
            } else {
                // No loadable merge base (e.g. reclaimed by GC): deterministic highest
                // `(order_ver, hash)`, except that a container absent on some branch whose every
                // merged symbol is a tombstone was deleted there and stays deleted.
                let best = present
                    .iter()
                    .max_by(|a, b| {
                        (a.order_ver, &a.container_hash).cmp(&(b.order_ver, &b.container_hash))
                    })
                    .map(|c| (*c).clone());
                let absent_somewhere = versions.iter().any(Option::is_none);
                if absent_somewhere && live.is_empty() && ctr_has_dead.contains(ctr_id) {
                    None
                } else {
                    best
                }
            };
            match chosen {
                Some(mut ctr) => {
                    // Deterministic commutative member ordering: (order_rank, symbol_id)
                    let mut members: Vec<(u64, SymbolId)> = live
                        .iter()
                        .map(|(sid, rank)| (*rank, (*sid).clone()))
                        .collect();
                    members.sort();
                    ctr.members = members.into_iter().map(|(_, sid)| sid).collect();
                    ctr.order_ver = ctr.order_ver.max(order_ver);
                    ctr.rehash();
                    merged_ctrs.insert(ctr_id.clone(), ctr);
                }
                None => {
                    for (sid, _) in live {
                        ctr_diags.push(Diagnostic {
                            symbol_id: (*sid).clone(),
                            line: 1,
                            message: format!(
                                "cross-branch: live symbol in container `{ctr_id}`, which another branch deleted"
                            ),
                            suggestion: Some(
                                "move or delete the symbol, or keep the container".into(),
                            ),
                        });
                    }
                }
            }
        }
        let mut owners: BTreeMap<&str, &ContainerId> = BTreeMap::new();
        for (cid, c) in &merged_ctrs {
            if let Some(other) = owners.insert(c.path_meta.as_str(), cid) {
                ctr_diags.push(Diagnostic {
                    symbol_id: cid.clone(),
                    line: 1,
                    message: format!(
                        "cross-branch: containers `{other}` and `{cid}` both claim path `{}`",
                        c.path_meta
                    ),
                    suggestion: None,
                });
            }
        }
        if !ctr_diags.is_empty() {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(ctr_diags),
            ]));
        }

        let merged_snap = Snapshot::from_maps(merged_syms, merged_ctrs);

        // Step 3: cross-branch semantic validation. The core checks (live refs + scope
        // uniqueness) still cover the WHOLE merged snapshot, in linear time, but tolerate a
        // scope collision every parent already had; the adapter checks only the merge's scoped
        // check set.
        let diags = Self::core_diagnostics(&merged_snap, &snaps);
        if !diags.is_empty() {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(diags),
            ]));
        }
        let to_check = Self::scoped_check_set(adapter, &merged_snap, &snaps);
        if let Err(adapter_diags) = adapter.validate_scoped(&merged_snap, &to_check) {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(adapter_diags),
            ]));
        }

        Ok(MergeOutcome::Merged(merged_snap))
    }

    /// Perform an N-way merge of `branch_commits` and atomically create an N-parent merge commit
    /// on `target_ref` (via CAS).
    pub fn merge_into_ref(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        agent_id: impl Into<AgentId>,
    ) -> Result<Result<Commit, Vec<MergeConflict>>, StoreError> {
        let target_head = store.get_ref(target_ref)?;
        let target_commit = store.get_commit(&target_head)?;
        let mut all_parents: BTreeSet<CommitId> = branch_commits.iter().cloned().collect();
        all_parents.insert(target_head.clone());
        let parents_vec: Vec<CommitId> = all_parents.into_iter().collect();

        match Self::merge_commits(store, adapter, &parents_vec)? {
            MergeOutcome::Conflicts(c) => Ok(Err(c)),
            MergeOutcome::Merged(mut snap) => {
                let mut max_seq = target_commit.seq;
                for p in &parents_vec {
                    max_seq = max_seq.max(store.get_commit(p)?.seq);
                }
                let next_seq = max_seq + 1;
                let written: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();

                // Build deterministic N-parent merge commit and stamp synthesized symbols' `last_commit`.
                let provisional_id = Commit::new(
                    parents_vec.clone(),
                    snap.snapshot_id.clone(),
                    agent_id.into(),
                    next_seq,
                    written.clone(),
                );
                for sv in snap.symbols.values_mut() {
                    if sv.last_commit != sv.body_commit || sv.last_commit != sv.meta_commit {
                        sv.last_commit.clone_from(&provisional_id.commit_id);
                        sv.sym_ver = next_seq;
                        sv.rehash();
                    }
                }
                snap.compute_id();
                // O(k) delta commit vs the target's HEAD (#79), never a full HEAD-index rebuild.
                let target_snap = store.get_snapshot(&target_commit.snapshot_id)?;
                let final_commit = crate::store::commit_snapshot_onto(
                    store,
                    target_ref,
                    Some((&target_commit, &target_snap)),
                    snap,
                    provisional_id,
                )?;
                Ok(Ok(final_commit))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_model::Contract;

    fn sym(id: &str, name: &str, ctr: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "mock".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "exported".into(),
            body: format!("fn {name}() {{}}"),
            doc: String::new(),
            contract: Contract::new("mock", "1.0"),
            refs: BTreeSet::new(),
            order_rank: 1,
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

    fn snap(syms: &[SymbolVersion]) -> Snapshot {
        let map = syms
            .iter()
            .map(|s| (s.symbol_id.clone(), s.clone()))
            .collect();
        Snapshot::from_maps(map, BTreeMap::new())
    }

    fn parents(snaps: Vec<Snapshot>) -> BTreeMap<CommitId, Snapshot> {
        snaps
            .into_iter()
            .enumerate()
            .map(|(i, s)| (format!("c{i}"), s))
            .collect()
    }

    fn collisions(diags: &[Diagnostic]) -> Vec<(String, String)> {
        diags
            .iter()
            .filter(|d| d.message.contains("scope collision"))
            .map(|d| (d.symbol_id.clone(), d.message.clone()))
            .collect()
    }

    /// Issue #78 (a): a pair that collides in every parent (a baseline duplicate in an untouched
    /// file) is inherited, not introduced, and no longer blocks the merge.
    #[test]
    fn baseline_collision_present_in_every_parent_is_tolerated() {
        let (a, b) = (sym("a", "dup", "m1"), sym("b", "dup", "m1"));
        let left = snap(&[a.clone(), b.clone(), sym("x", "x", "m2")]);
        let right = snap(&[a.clone(), b.clone(), sym("y", "y", "m3")]);
        let merged = snap(&[a, b, sym("x", "x", "m2"), sym("y", "y", "m3")]);
        let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// Issue #78 (b): a duplicate only ONE parent has (single-branch import) or that two branches
    /// introduce concurrently still fails closed, even next to a tolerated baseline pair, and
    /// only the new pair is reported.
    #[test]
    fn new_duplicates_still_fail_closed_next_to_a_baseline_pair() {
        let (base_a, base_b) = (sym("a", "dup", "m1"), sym("b", "dup", "m1"));
        let (twin_c, twin_d) = (sym("c", "twin", "m2"), sym("d", "twin", "m2"));
        // Branch-only duplicate: `c` + `d` exist only on the left parent.
        let left = snap(&[
            base_a.clone(),
            base_b.clone(),
            twin_c.clone(),
            twin_d.clone(),
        ]);
        let right = snap(&[base_a.clone(), base_b.clone()]);
        let merged = snap(&[
            base_a.clone(),
            base_b.clone(),
            twin_c.clone(),
            twin_d.clone(),
        ]);
        let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
        let got = collisions(&diags);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            got.iter()
                .all(|(sid, msg)| (sid == "c" || sid == "d") && msg.contains("(m2, value, twin)"))
        );

        // Concurrent adds: each branch adds one `twin`.
        let left = snap(&[base_a.clone(), base_b.clone(), twin_c.clone()]);
        let right = snap(&[base_a.clone(), base_b.clone(), twin_d.clone()]);
        let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
        assert_eq!(collisions(&diags).len(), 2, "{diags:?}");

        // A third symbol joining a baseline pair is new for every pair it forms.
        let third_e = sym("e", "dup", "m1");
        let left = snap(&[base_a.clone(), base_b.clone(), third_e.clone()]);
        let right = snap(&[base_a.clone(), base_b.clone()]);
        let merged = snap(&[base_a, base_b, third_e]);
        let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
        let got = collisions(&diags);
        assert_eq!(got.len(), 4, "{got:?}");
        assert!(
            got.iter()
                .all(|(sid, msg)| sid == "e" || msg.contains("`e`"))
        );
    }

    /// A pair whose key differs in some parent (one side renamed onto the other's name) is new.
    #[test]
    fn rename_onto_an_existing_name_is_not_inherited() {
        let a = sym("a", "dup", "m1");
        let b_old = sym("b", "other", "m1");
        let b_new = b_old.renamed("dup");
        let left = snap(&[a.clone(), b_new.clone()]);
        let right = snap(&[a.clone(), b_old]);
        let merged = snap(&[a, b_new]);
        let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
        assert_eq!(collisions(&diags).len(), 2, "{diags:?}");
        assert!(!inherited_scope_collision(
            &BTreeMap::new(),
            &"a".to_string(),
            &"b".to_string(),
            &sym("a", "dup", "m1").scope_key()
        ));
    }
}
