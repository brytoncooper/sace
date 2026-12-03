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

    /// A dangling reference is inherited only when every parent already has the exact
    /// resolved edge from a live caller to a missing or dead target.
    fn inherited_dangling_ref(
        parents: &BTreeMap<CommitId, Snapshot>,
        caller: &SymbolId,
        target: &SymbolId,
    ) -> bool {
        !parents.is_empty()
            && parents.values().all(|p| {
                p.symbols
                    .get(caller)
                    .is_some_and(|sv| sv.alive && sv.resolved_deps().contains(target))
                    && p.symbols.get(target).is_none_or(|sv| !sv.alive)
            })
    }

    /// Whole-snapshot core checks for dangling resolved references and scope collisions.
    /// A violation is inherited if every participating parent already had it.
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
                if !dep_alive && !Self::inherited_dangling_ref(parents, sid, &dep) {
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

    /// The manual resolution of a `SymbolConflict` on one symbol (issue #57): `body` on a
    /// deterministic metadata template, the alive maximal entry with the lowest `version_hash`
    /// (any maximal entry when all are tombstones), so the result is independent of commit order.
    ///
    /// `refs` / `contract` / `doc` are re-extracted later against the merged snapshot. The
    /// provenance (`last_commit`, `body_commit`, `meta_commit`) is cleared: the body is new in
    /// the merge itself, and [`Self::merge_into_ref_with_resolutions`] stamps all three with the
    /// merge commit id. `None` only for an empty `maximal` (never a conflict).
    fn resolved_version(maximal: &[SymbolVersion], body: &str) -> Option<SymbolVersion> {
        let template = maximal
            .iter()
            .filter(|m| m.alive)
            .min_by(|a, b| a.version_hash.cmp(&b.version_hash))
            .or_else(|| {
                maximal
                    .iter()
                    .min_by(|a, b| a.version_hash.cmp(&b.version_hash))
            })?;
        let mut sv = template.clone();
        sv.alive = true;
        body.clone_into(&mut sv.body);
        sv.sym_ver = maximal.iter().map(|m| m.sym_ver).max().unwrap_or(0);
        sv.last_commit.clear();
        sv.body_commit.clear();
        sv.meta_commit.clear();
        sv.rehash();
        Some(sv)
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
        Self::merge_commits_with_resolutions(store, adapter, commit_ids, &BTreeMap::new())
    }

    /// [`Self::merge_commits`] with manual conflict resolutions (issue #57): `resolutions` maps a
    /// symbol id to the body that replaces its `SymbolConflict`.
    ///
    /// Fail closed:
    /// - a symbol that would conflict and has a resolution takes `resolved_body` on a
    ///   deterministic metadata template (lowest `version_hash` among the alive competing
    ///   entries), with `refs` / `contract` / `doc` re-extracted by the adapter against the merged
    ///   snapshot (an analysis error is a `SemanticConflict`); conflicts without a resolution are
    ///   still reported;
    /// - a resolution for a symbol that does NOT conflict in this merge (or does not exist) is
    ///   never applied: it is reported as a `SemanticConflict` naming the symbol;
    /// - every resolved symbol, plus its `impacted` dependents, is in the adapter's scoped check
    ///   set, and the whole-snapshot core checks cover it, so a resolution that breaks the merged
    ///   program is a `SemanticConflict`.
    ///
    /// Order-independent in `commit_ids` like [`Self::merge_commits`]. A resolved symbol of the
    /// returned snapshot has empty provenance; [`Self::merge_into_ref_with_resolutions`] stamps it.
    pub fn merge_commits_with_resolutions(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        commit_ids: &[CommitId],
        resolutions: &BTreeMap<SymbolId, String>,
    ) -> Result<MergeOutcome, StoreError> {
        Self::merge_with_synthesized(
            store,
            adapter,
            commit_ids,
            resolutions,
            &mut BTreeSet::new(),
        )
    }

    fn merge_with_synthesized(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        commit_ids: &[CommitId],
        resolutions: &BTreeMap<SymbolId, String>,
        synthesized: &mut BTreeSet<SymbolId>,
    ) -> Result<MergeOutcome, StoreError> {
        let unique_cids: BTreeSet<CommitId> = commit_ids.iter().cloned().collect();
        if unique_cids.is_empty() {
            return Err(StoreError::Backend(
                "merge_commits requires at least 1 commit".into(),
            ));
        }

        // Compare branch ancestry before symbol provenance. Git can restore a symbol's
        // provenance from outside its snapshot's ancestry.
        let mut anc_map: BTreeMap<CommitId, BTreeSet<CommitId>> = unique_cids
            .iter()
            .map(|cid| Ok((cid.clone(), store.ancestors(cid)?)))
            .collect::<Result<_, StoreError>>()?;
        let maximal_cids: BTreeSet<CommitId> = unique_cids
            .iter()
            .filter(|cid| {
                !unique_cids
                    .iter()
                    .any(|other| Self::strictly_before(&anc_map, cid, other))
            })
            .cloned()
            .collect();
        if maximal_cids.len() == 1
            && resolutions.is_empty()
            && let Some(cid) = maximal_cids.first()
        {
            let commit = store.get_commit(cid)?;
            let snapshot = store.get_snapshot(&commit.snapshot_id)?;
            return Ok(MergeOutcome::Merged(snapshot));
        }

        let mut snaps: BTreeMap<CommitId, Snapshot> = BTreeMap::new();
        let mut all_syms: BTreeSet<SymbolId> = BTreeSet::new();
        let mut all_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
        let relevant_ancestors: BTreeSet<_> = maximal_cids
            .iter()
            .flat_map(|cid| &anc_map[cid])
            .cloned()
            .collect();
        for ancestor in relevant_ancestors {
            if !anc_map.contains_key(&ancestor)
                && let Ok(ancestry) = store.ancestors(&ancestor)
            {
                anc_map.insert(ancestor, ancestry);
            }
        }
        for cid in &maximal_cids {
            let commit = store.get_commit(cid)?;
            let snap = store.get_snapshot(&commit.snapshot_id)?;
            all_syms.extend(snap.symbols.keys().cloned());
            all_ctrs.extend(snap.containers.keys().cloned());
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
        let mut used_resolutions: BTreeSet<SymbolId> = BTreeSet::new();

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
                synthesized.insert(sid.clone());
                merged_syms.insert(sid.clone(), combined);
            } else if let Some(resolved) = resolutions
                .get(sid)
                .and_then(|body| Self::resolved_version(&maximal, body))
            {
                merged_syms.insert(sid.clone(), resolved);
                used_resolutions.insert(sid.clone());
            } else {
                let competing_commits: BTreeSet<CommitId> =
                    maximal.iter().map(|m| m.last_commit.clone()).collect();
                conflicts.push(MergeConflict::SymbolConflict {
                    symbol_id: sid.clone(),
                    competing_commits,
                });
            }
        }

        // Fail closed on a resolution that matched no symbol conflict of this merge.
        let extraneous: Vec<Diagnostic> = resolutions
            .keys()
            .filter(|sid| !used_resolutions.contains(*sid))
            .map(|sid| Diagnostic {
                symbol_id: sid.clone(),
                line: 1,
                message: format!(
                    "manual resolution for `{sid}` matches no symbol conflict of this merge (not conflicting, or unknown); it was not applied"
                ),
                suggestion: Some(
                    "resolve only symbols reported as SymbolConflict by this merge".into(),
                ),
            })
            .collect();
        if !extraneous.is_empty() {
            conflicts.push(MergeConflict::SemanticConflict(extraneous));
        }
        if !conflicts.is_empty() {
            return Ok(MergeOutcome::Conflicts(conflicts));
        }

        // Step 2: Commutative N-way container reconstruction against the merge base (the
        // maximal common ancestors): a container absent on a branch but present at the base was
        // DELETED there (never resurrected), one absent at the base was CREATED; concurrent
        // `external_imports` edits are 3-way merged; any other divergent edit, delete-vs-modify,
        // or live symbol left in a deleted container is a semantic conflict.
        let base_ctrs = Self::merge_base_containers(store, &anc_map, &maximal_cids);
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

        let mut merged_snap = Snapshot::from_maps(merged_syms, merged_ctrs);

        // Re-extract refs + contract (+ doc) of every manually resolved body against the merged
        // snapshot (fail closed), exactly as a staged body edit is re-extracted on commit.
        if !used_resolutions.is_empty() {
            let mut analysis_diags: Vec<Diagnostic> = Vec::new();
            let mut analysed: Vec<SymbolVersion> = Vec::new();
            for sid in &used_resolutions {
                let Some(sv) = merged_snap.symbols.get(sid) else {
                    continue;
                };
                match adapter.analyze_symbol_with_doc(&merged_snap, sv) {
                    Ok(analysis) => {
                        let mut next = sv.clone();
                        next.refs = analysis.refs;
                        next.contract = analysis.contract;
                        if let Some(doc) = analysis.doc {
                            next.doc = doc;
                        }
                        next.rehash();
                        analysed.push(next);
                    }
                    Err(message) => analysis_diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!(
                            "adapter could not re-extract refs/contract of the resolved `{sid}`: {message}"
                        ),
                        suggestion: None,
                    }),
                }
            }
            if !analysis_diags.is_empty() {
                return Ok(MergeOutcome::Conflicts(vec![
                    MergeConflict::SemanticConflict(analysis_diags),
                ]));
            }
            for next in analysed {
                merged_snap.symbols.insert(next.symbol_id.clone(), next);
            }
            merged_snap.compute_id();
        }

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
        let mut to_check = Self::scoped_check_set(adapter, &merged_snap, &snaps);
        // A resolved body is new in the merge: always check it and every dependent of its face.
        for sid in &used_resolutions {
            to_check.insert(sid.clone());
            to_check.extend(adapter.impacted(&merged_snap, sid));
        }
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
        Self::merge_into_ref_with_resolutions(
            store,
            adapter,
            branch_commits,
            target_ref,
            agent_id,
            &BTreeMap::new(),
        )
    }

    /// [`Self::merge_into_ref`] with manual conflict resolutions (issue #57, see
    /// [`Self::merge_commits_with_resolutions`] for the fail-closed rules). Any conflict, unused
    /// resolution or validation failure returns `Ok(Err(..))` and never moves `target_ref`. A
    /// resolved symbol's `last_commit`, `body_commit` and `meta_commit` are all stamped with the
    /// merge commit id, so the resolution causally dominates every competing branch version.
    pub fn merge_into_ref_with_resolutions(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        agent_id: impl Into<AgentId>,
        resolutions: &BTreeMap<SymbolId, String>,
    ) -> Result<Result<Commit, Vec<MergeConflict>>, StoreError> {
        let target_head = store.get_ref(target_ref)?;
        let target_commit = store.get_commit(&target_head)?;
        let mut all_parents: BTreeSet<CommitId> = branch_commits.iter().cloned().collect();
        all_parents.insert(target_head.clone());
        let parents_vec: Vec<CommitId> = all_parents.into_iter().collect();

        let mut synthesized = BTreeSet::new();
        match Self::merge_with_synthesized(
            store,
            adapter,
            &parents_vec,
            resolutions,
            &mut synthesized,
        )? {
            MergeOutcome::Conflicts(c) => Ok(Err(c)),
            MergeOutcome::Merged(mut snap) => {
                let mut max_seq = target_commit.seq;
                for p in &parents_vec {
                    max_seq = max_seq.max(store.get_commit(p)?.seq);
                }
                let next_seq = max_seq + 1;
                let target_snap = store.get_snapshot(&target_commit.snapshot_id)?;
                let written = snap
                    .symbols
                    .iter()
                    .filter(|(sid, sv)| {
                        synthesized.contains(*sid)
                            || resolutions.contains_key(*sid)
                            || target_snap.symbols.get(*sid) != Some(*sv)
                    })
                    .map(|(sid, _)| sid.clone())
                    .collect();

                // Build deterministic N-parent merge commit and stamp synthesized symbols' `last_commit`.
                let provisional_id = Commit::new(
                    parents_vec.clone(),
                    snap.snapshot_id.clone(),
                    agent_id.into(),
                    next_seq,
                    written,
                );
                for (sid, sv) in &mut snap.symbols {
                    if resolutions.contains_key(sid) {
                        // A successful merge used every resolution: the body is the merge's own.
                        sv.last_commit.clone_from(&provisional_id.commit_id);
                        sv.body_commit.clone_from(&provisional_id.commit_id);
                        sv.meta_commit.clone_from(&provisional_id.commit_id);
                        sv.sym_ver = next_seq;
                        sv.rehash();
                    } else if synthesized.contains(sid) {
                        sv.last_commit.clone_from(&provisional_id.commit_id);
                        sv.sym_ver = next_seq;
                        sv.rehash();
                    }
                }
                snap.compute_id();
                // O(k) delta commit vs the target's HEAD (#79), never a full HEAD-index rebuild.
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

    #[test]
    fn inherited_dangling_refs_do_not_hide_new_cross_branch_refs() {
        let mut caller = sym("caller", "caller", "m1");
        caller.refs.insert(DependencyEdge {
            to: "missing".into(),
            kind: EdgeKind::Calls,
        });
        caller.refs.insert(DependencyEdge {
            to: "target".into(),
            kind: EdgeKind::Calls,
        });
        caller.rehash();
        let target = sym("target", "target", "m1");
        let left = snap(&[caller.clone(), target]);
        let right = snap(&[{
            let mut caller = caller.clone();
            caller.refs.retain(|dep| dep.to != "target");
            caller.rehash();
            caller
        }]);
        let merged = snap(&[caller]);
        let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].message, "cross-branch dangling ref to `target`");
    }

    #[test]
    fn ancestor_tip_with_restored_provenance_cannot_conflict_with_descendant() {
        let (mut store, root) = resolution_repo();
        let exported = branch(
            &mut store,
            &root,
            "export",
            &[
                ("f", "fn f() { exported }"),
                ("g", "fn g() { export only }"),
            ],
        );
        let ancestor = branch(
            &mut store,
            &root,
            &exported,
            &[("f", "fn f() { exported }")],
        );
        let tip = branch(&mut store, &ancestor, "tip", &[("f", "fn f() { updated }")]);
        let peer = branch(&mut store, &ancestor, "peer", &[("g", "fn g() { peer }")]);
        // Only the redundant ancestor carries the restored version in the N-way case.
        let independent = branch(
            &mut store,
            &root,
            "independent",
            &[("g", "fn g() { independent }")],
        );
        let adapter = BodyAdapter::default();

        let expected = store
            .get_snapshot(&store.get_commit(&tip).unwrap().snapshot_id)
            .unwrap();
        let fast_forward =
            MergeEngine::merge_commits(&store, &adapter, &[ancestor.clone(), tip.clone()]).unwrap();
        assert_eq!(fast_forward, MergeOutcome::Merged(expected));

        let maximal =
            MergeEngine::merge_commits(&store, &adapter, &[tip.clone(), independent.clone()])
                .unwrap();
        assert!(matches!(maximal, MergeOutcome::Merged(_)), "{maximal:?}");
        let with_ancestor =
            MergeEngine::merge_commits(&store, &adapter, &[ancestor, tip.clone(), independent])
                .unwrap();
        assert_eq!(with_ancestor, maximal);

        // A maximal peer still carrying the restored version can produce a genuine conflict.
        let with_peer = MergeEngine::merge_commits(&store, &adapter, &[tip, peer]).unwrap();
        assert!(
            matches!(with_peer, MergeOutcome::Conflicts(_)),
            "{with_peer:?}"
        );
    }

    // ─── Issue #57: manual conflict resolutions ──────────────────────────────────────────

    use crate::adapter::{CompatClass, SoundnessMode};
    use crate::store::MemoryStore;
    use sace_model::{DependencyEdge, EdgeKind, ProjectedContainer};
    use std::sync::Mutex;

    /// Body-derived mock adapter: `call:<id>` tokens are `Calls` edges, the contract surface is
    /// the body's first line, a body containing `TYPE_ERROR` fails `validate_scoped`, and
    /// `impacted` is the live direct callers. Records every scoped check set it validates.
    #[derive(Debug, Default)]
    struct BodyAdapter {
        checked: Mutex<Vec<BTreeSet<SymbolId>>>,
    }

    impl LanguageAdapter for BodyAdapter {
        fn language(&self) -> &'static str {
            "mock"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::DynamicPartial
        }
        fn compute_derived_writes(
            &self,
            _: &Snapshot,
            _: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
            CompatClass::Unknown
        }
        fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
            snapshot
                .live_symbols()
                .filter(|(_, sv)| sv.resolved_deps().contains(target))
                .map(|(sid, _)| sid.clone())
                .collect()
        }
        fn validate_scoped(
            &self,
            snapshot: &Snapshot,
            to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            self.checked.lock().unwrap().push(to_check.clone());
            let diags: Vec<Diagnostic> = to_check
                .iter()
                .filter_map(|sid| snapshot.symbols.get(sid))
                .filter(|sv| sv.alive && sv.body.contains("TYPE_ERROR"))
                .map(|sv| Diagnostic {
                    symbol_id: sv.symbol_id.clone(),
                    line: 1,
                    message: "type error".into(),
                    suggestion: None,
                })
                .collect();
            if diags.is_empty() { Ok(()) } else { Err(diags) }
        }
        fn project_container(
            &self,
            _: &Snapshot,
            _: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("unused".into())
        }
        fn analyze_symbol(
            &self,
            _: &Snapshot,
            symbol: &SymbolVersion,
        ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
            let refs = symbol
                .body
                .split_whitespace()
                .filter_map(|tok| tok.strip_prefix("call:"))
                .map(|to| DependencyEdge {
                    to: to.into(),
                    kind: EdgeKind::Calls,
                })
                .collect();
            let surface = symbol.body.lines().next().unwrap_or_default();
            Ok((refs, Contract::new("mock", surface)))
        }
    }

    /// Root `main` with container `m1` holding `f`, `g` and `h`; `h` calls `f`.
    fn resolution_repo() -> (MemoryStore, CommitId) {
        let mut h = sym("h", "h", "m1");
        h.body = "fn h() { call:f }".into();
        h.refs.insert(DependencyEdge {
            to: "f".into(),
            kind: EdgeKind::Calls,
        });
        h.rehash();
        let syms = [sym("f", "f", "m1"), sym("g", "g", "m1"), h];
        let mut ctr = Container::new("m1", "mock", "module", "m1.mock", false);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        let root = Snapshot::from_maps(
            syms.iter()
                .map(|s| (s.symbol_id.clone(), s.clone()))
                .collect(),
            BTreeMap::from([("m1".to_string(), ctr)]),
        );
        MemoryStore::init_with_root(root, "main")
    }

    /// A branch commit on `parent` replacing the bodies of `edits` (`(symbol_id, body)`), every
    /// edit stamped with the provenance `tag` (distinct per branch, so edits are concurrent).
    fn branch(
        store: &mut MemoryStore,
        parent: &CommitId,
        tag: &str,
        edits: &[(&str, &str)],
    ) -> CommitId {
        let base = store.get_commit(parent).unwrap();
        let mut snap = store.get_snapshot(&base.snapshot_id).unwrap();
        for (sid, body) in edits {
            let sv = snap.symbols.get_mut(*sid).unwrap();
            sv.body = (*body).into();
            sv.last_commit = tag.into();
            sv.body_commit = tag.into();
            sv.meta_commit = tag.into();
            sv.rehash();
        }
        snap.compute_id();
        let snap_id = store.put_snapshot(snap).unwrap();
        let written = edits.iter().map(|(s, _)| (*s).to_string()).collect();
        let commit = Commit::new(vec![parent.clone()], snap_id, tag, base.seq + 1, written);
        store.put_commit(commit).unwrap()
    }

    fn resolve(pairs: &[(&str, &str)]) -> BTreeMap<SymbolId, String> {
        pairs
            .iter()
            .map(|(s, b)| ((*s).to_string(), (*b).to_string()))
            .collect()
    }

    fn symbol_conflicts(conflicts: &[MergeConflict]) -> Vec<SymbolId> {
        conflicts
            .iter()
            .filter_map(|c| match c {
                MergeConflict::SymbolConflict { symbol_id, .. } => Some(symbol_id.clone()),
                MergeConflict::SemanticConflict(_) => None,
            })
            .collect()
    }

    fn semantic_diags(conflicts: &[MergeConflict]) -> Vec<Diagnostic> {
        conflicts
            .iter()
            .filter_map(|c| match c {
                MergeConflict::SemanticConflict(d) => Some(d.clone()),
                MergeConflict::SymbolConflict { .. } => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn resolving_a_symbol_conflict_produces_a_valid_n_parent_merge() {
        let (mut store, root) = resolution_repo();
        let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
        let b = branch(&mut store, &root, "bb", &[("f", "fn f() { b }")]);
        let c = branch(&mut store, &root, "bc", &[("g", "fn g() { c }")]);
        let adapter = BodyAdapter::default();

        // Without a resolution `f` is a genuine conflict.
        let MergeOutcome::Conflicts(cs) =
            MergeEngine::merge_commits(&store, &adapter, &[a.clone(), b.clone(), c.clone()])
                .unwrap()
        else {
            panic!("expected a conflict");
        };
        assert_eq!(symbol_conflicts(&cs), vec!["f".to_string()]);

        let resolved_body = "fn f(x: u32) { call:g }";
        let res = resolve(&[("f", resolved_body)]);
        let merge = MergeEngine::merge_into_ref_with_resolutions(
            &mut store,
            &adapter,
            &[a.clone(), b.clone(), c.clone()],
            "main",
            "merger",
            &res,
        )
        .unwrap()
        .unwrap();
        let parents: BTreeSet<CommitId> = merge.parents.iter().cloned().collect();
        assert_eq!(parents, BTreeSet::from([root, a, b, c]));
        assert_eq!(store.get_ref("main").unwrap(), merge.commit_id);

        let (_, head) = store.head_snapshot("main").unwrap();
        let f = &head.symbols["f"];
        assert_eq!(f.body, resolved_body);
        assert!(f.alive);
        // refs + contract re-extracted from the resolved body.
        assert!(f.resolved_deps().contains("g"));
        assert_eq!(f.contract.surface, resolved_body);
        // Provenance stamped with the merge commit: the resolution dominates both branches.
        assert_eq!(f.last_commit, merge.commit_id);
        assert_eq!(f.body_commit, merge.commit_id);
        assert_eq!(f.meta_commit, merge.commit_id);
        assert_eq!(head.symbols["g"].body, "fn g() { c }");

        // The resolved symbol AND its caller `h` (face changed) were adapter-validated.
        let checked = adapter.checked.lock().unwrap();
        let last = checked.last().unwrap();
        assert!(last.contains("f") && last.contains("h"), "{last:?}");
    }

    #[test]
    fn merge_preserves_inherited_symbols_with_split_provenance() {
        let (mut store, root) = resolution_repo();
        let base_commit = store.get_commit(&root).unwrap();
        let mut base = store.get_snapshot(&base_commit.snapshot_id).unwrap();
        let h = base.symbols.get_mut("h").unwrap();
        h.body = "fn h() { call:f } // previously edited".into();
        h.last_commit.clone_from(&root);
        h.body_commit.clone_from(&root);
        h.rehash();
        base.compute_id();
        let inherited = base.symbols["h"].clone();
        let base = Commit::new(
            vec![root.clone()],
            store.put_snapshot(base).unwrap(),
            "fixture",
            base_commit.seq + 1,
            BTreeSet::from(["h".into()]),
        );
        let base = store.put_commit(base).unwrap();
        let left = branch(&mut store, &base, "left", &[("f", "fn f() { left }")]);
        let right = branch(&mut store, &base, "right", &[("g", "fn g() { right }")]);
        store.cas_ref("main", Some(&root), left).unwrap();

        let merge = MergeEngine::merge_into_ref(
            &mut store,
            &BodyAdapter::default(),
            &[right],
            "main",
            "merger",
        )
        .unwrap()
        .unwrap();
        assert_eq!(merge.written_symbols, BTreeSet::from(["g".into()]));
        let (_, merged) = store.head_snapshot("main").unwrap();
        assert_eq!(merged.symbols["h"], inherited);
    }

    #[test]
    fn resolutions_keep_the_merge_order_independent() {
        let (mut store, root) = resolution_repo();
        let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
        let b = branch(&mut store, &root, "bb", &[("f", "fn f() { b }")]);
        let c = branch(&mut store, &root, "bc", &[("g", "fn g() { c }")]);
        let adapter = BodyAdapter::default();
        let res = resolve(&[("f", "fn f() { resolved }")]);

        let fwd = MergeEngine::merge_commits_with_resolutions(
            &store,
            &adapter,
            &[a.clone(), b.clone(), c.clone()],
            &res,
        )
        .unwrap();
        let rev = MergeEngine::merge_commits_with_resolutions(
            &store,
            &adapter,
            &[c.clone(), b.clone(), a.clone(), b],
            &res,
        )
        .unwrap();
        assert!(matches!(fwd, MergeOutcome::Merged(_)), "{fwd:?}");
        assert_eq!(fwd, rev);
    }

    #[test]
    fn partial_resolutions_still_report_the_remaining_conflict() {
        let (mut store, root) = resolution_repo();
        let a = branch(
            &mut store,
            &root,
            "ba",
            &[("f", "fn f() { a }"), ("g", "fn g() { a }")],
        );
        let b = branch(
            &mut store,
            &root,
            "bb",
            &[("f", "fn f() { b }"), ("g", "fn g() { b }")],
        );
        let adapter = BodyAdapter::default();
        let head_before = store.get_ref("main").unwrap();

        let res = resolve(&[("f", "fn f() { resolved }")]);
        let out = MergeEngine::merge_into_ref_with_resolutions(
            &mut store,
            &adapter,
            &[a, b],
            "main",
            "merger",
            &res,
        )
        .unwrap();
        let conflicts = out.unwrap_err();
        assert_eq!(symbol_conflicts(&conflicts), vec!["g".to_string()]);
        assert!(semantic_diags(&conflicts).is_empty(), "{conflicts:?}");
        assert_eq!(store.get_ref("main").unwrap(), head_before);
    }

    #[test]
    fn extraneous_resolutions_fail_closed() {
        let (mut store, root) = resolution_repo();
        let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
        let b = branch(&mut store, &root, "bb", &[("g", "fn g() { b }")]);
        let adapter = BodyAdapter::default();
        let head_before = store.get_ref("main").unwrap();

        // `f` merges cleanly (only one branch edited it) and `nope` does not exist.
        for res in [
            resolve(&[("f", "fn f() { sneaky }")]),
            resolve(&[("nope", "fn nope() {}")]),
        ] {
            let MergeOutcome::Conflicts(cs) = MergeEngine::merge_commits_with_resolutions(
                &store,
                &adapter,
                &[a.clone(), b.clone()],
                &res,
            )
            .unwrap() else {
                panic!("an unused resolution must fail closed");
            };
            let diags = semantic_diags(&cs);
            let named: Vec<&SymbolId> = res.keys().collect();
            assert_eq!(diags.len(), 1, "{diags:?}");
            assert_eq!(&&diags[0].symbol_id, &named[0]);
            assert!(diags[0].message.contains("matches no symbol conflict"));

            let out = MergeEngine::merge_into_ref_with_resolutions(
                &mut store,
                &adapter,
                &[a.clone(), b.clone()],
                "main",
                "merger",
                &res,
            )
            .unwrap();
            assert!(out.is_err());
            assert_eq!(store.get_ref("main").unwrap(), head_before);
        }

        // A real conflict resolved next to an extraneous entry still fails closed.
        let c = branch(&mut store, &root, "bc", &[("f", "fn f() { c }")]);
        let res = resolve(&[("f", "fn f() { ok }"), ("g", "fn g() { sneaky }")]);
        let MergeOutcome::Conflicts(cs) =
            MergeEngine::merge_commits_with_resolutions(&store, &adapter, &[a, b, c], &res)
                .unwrap()
        else {
            panic!("an unused resolution must fail closed");
        };
        assert!(symbol_conflicts(&cs).is_empty(), "{cs:?}");
        let diags = semantic_diags(&cs);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].symbol_id, "g");
    }

    #[test]
    fn invalid_resolutions_fail_closed_without_moving_the_target() {
        let (mut store, root) = resolution_repo();
        let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
        let b = branch(&mut store, &root, "bb", &[("f", "fn f() { b }")]);
        let adapter = BodyAdapter::default();
        let head_before = store.get_ref("main").unwrap();

        // Adapter type error in the resolved body, then a dangling ref the core checks catch.
        for (body, needle) in [
            ("fn f() { TYPE_ERROR }", "type error"),
            ("fn f() { call:missing }", "dangling ref"),
        ] {
            let res = resolve(&[("f", body)]);
            let conflicts = MergeEngine::merge_into_ref_with_resolutions(
                &mut store,
                &adapter,
                &[a.clone(), b.clone()],
                "main",
                "merger",
                &res,
            )
            .unwrap()
            .unwrap_err();
            let diags = semantic_diags(&conflicts);
            assert!(
                diags
                    .iter()
                    .any(|d| d.symbol_id == "f" && d.message.contains(needle)),
                "{conflicts:?}"
            );
            assert!(symbol_conflicts(&conflicts).is_empty());
            assert_eq!(store.get_ref("main").unwrap(), head_before);
        }
    }
}
