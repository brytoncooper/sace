//! Bounded commit-DAG queries for merges (issue #26, `models/merge.qnt` `mergeDag`,
//! `proofs/SACE/Merge.lean` §DAG hardening).
//!
//! Every store writer stamps a commit with `seq` strictly greater than the `seq` of each of its
//! parents (enforced on write by [`check_commit_seq`]), so `seq` is a generation number:
//! `a ∈ ancestors(b)` implies `seq(a) <= seq(b)`, with equality only when `a == b`. Ancestry,
//! merge-base and first-parent queries therefore walk only the commits whose `seq` lies above the
//! query's floor instead of the whole history. A legacy edge that breaks the rule (written before
//! the check existed) switches the graph to unpruned walks for the rest of its lifetime.

use crate::store::{ObjectStore, StoreError};
use sace_model::{Commit, CommitId};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

/// Reject a commit whose `seq` is not strictly greater than the `seq` of every parent already in
/// `store`. Parents the store does not hold (imported history, reclaimed commits) are skipped.
///
/// # Errors
/// [`StoreError::Backend`] naming the offending parent.
pub fn check_commit_seq(store: &dyn ObjectStore, commit: &Commit) -> Result<(), StoreError> {
    for parent in &commit.parents {
        if let Ok(p) = store.get_commit(parent)
            && p.seq >= commit.seq
        {
            return Err(StoreError::Backend(format!(
                "commit seq must increase along every parent edge (commit_gen): commit seq {} <= parent `{parent}` seq {}",
                commit.seq, p.seq
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Node {
    parents: Vec<CommitId>,
    seq: u64,
}

/// Lazily loaded, memoized view of the commit DAG for one merge computation.
pub struct CommitGraph<'s> {
    store: &'s dyn ObjectStore,
    /// `None`: the commit is not loadable from the store.
    nodes: BTreeMap<CommitId, Option<Node>>,
    reach: BTreeMap<(CommitId, CommitId), bool>,
    full: BTreeMap<CommitId, BTreeSet<CommitId>>,
    first_parent: BTreeMap<CommitId, (BTreeSet<CommitId>, Option<CommitId>)>,
    monotonic: bool,
}

impl std::fmt::Debug for CommitGraph<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitGraph")
            .field("loaded", &self.nodes.len())
            .field("monotonic", &self.monotonic)
            .finish_non_exhaustive()
    }
}

impl<'s> CommitGraph<'s> {
    pub fn new(store: &'s dyn ObjectStore) -> Self {
        Self {
            store,
            nodes: BTreeMap::new(),
            reach: BTreeMap::new(),
            full: BTreeMap::new(),
            first_parent: BTreeMap::new(),
            monotonic: true,
        }
    }

    /// Number of distinct commits loaded so far (the work a bounded walk performed).
    pub fn loaded(&self) -> usize {
        self.nodes.len()
    }

    /// Whether every edge walked so far had a strictly decreasing `seq`.
    pub fn is_monotonic(&self) -> bool {
        self.monotonic
    }

    fn node(&mut self, id: &str) -> Option<Node> {
        if let Some(n) = self.nodes.get(id) {
            return n.clone();
        }
        let n = self.store.get_commit(id).ok().map(|c| Node {
            parents: c.parents,
            seq: c.seq,
        });
        self.nodes.insert(id.to_string(), n.clone());
        n
    }

    /// `seq` of `id`, `None` when it is not loadable.
    pub fn seq(&mut self, id: &str) -> Option<u64> {
        self.node(id).map(|n| n.seq)
    }

    /// Whether `id` is loadable from the store.
    pub fn contains(&mut self, id: &str) -> bool {
        self.node(id).is_some()
    }

    /// Record an edge `child -> parent`; a non-decreasing `seq` disables pruning for good.
    fn note_edge(&mut self, child_seq: u64, parent_seq: u64) {
        if parent_seq >= child_seq && self.monotonic {
            self.monotonic = false;
            self.reach.clear();
            self.first_parent.clear();
        }
    }

    /// Unpruned reflexive-transitive ancestor set of `b` (same contents as
    /// [`ObjectStore::ancestors`]: unloadable parent ids are members but are not expanded).
    fn full_ancestors(&mut self, b: &str) -> BTreeSet<CommitId> {
        if let Some(set) = self.full.get(b) {
            return set.clone();
        }
        let mut visited = BTreeSet::from([b.to_string()]);
        let mut stack = vec![b.to_string()];
        while let Some(cid) = stack.pop() {
            let Some(n) = self.node(&cid) else { continue };
            for p in n.parents {
                if visited.insert(p.clone()) {
                    if let Some(ps) = self.seq(&p) {
                        self.note_edge(n.seq, ps);
                    }
                    stack.push(p);
                }
            }
        }
        self.full.insert(b.to_string(), visited.clone());
        visited
    }

    /// Reflexive ancestry: `a ∈ ancestors(b)`. Walks only commits with `seq > seq(a)`.
    pub fn is_ancestor(&mut self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        let key = (a.to_string(), b.to_string());
        if let Some(r) = self.reach.get(&key) {
            return *r;
        }
        let Some(start) = self.node(b) else {
            return false;
        };
        let floor = self.seq(a);
        let result = match floor {
            Some(floor) if self.monotonic => self.pruned_reach(a, b, &start, floor),
            _ => self.full_ancestors(b).contains(a),
        };
        // A walk that discovered a legacy non-monotonic edge must not be trusted.
        let result = if self.monotonic {
            result
        } else {
            self.full_ancestors(b).contains(a)
        };
        self.reach.insert(key, result);
        result
    }

    fn pruned_reach(&mut self, a: &str, b: &str, start: &Node, floor: u64) -> bool {
        if start.seq <= floor {
            return false;
        }
        let mut seen = BTreeSet::from([b.to_string()]);
        let mut stack = vec![start.clone()];
        while let Some(n) = stack.pop() {
            for p in &n.parents {
                if p == a {
                    return true;
                }
                if !seen.insert(p.clone()) {
                    continue;
                }
                let Some(pn) = self.node(p) else { continue };
                self.note_edge(n.seq, pn.seq);
                if !self.monotonic {
                    return false;
                }
                // Every ancestor of `pn` has a smaller seq, so none of them can be `a`.
                if pn.seq > floor {
                    stack.push(pn);
                }
            }
        }
        false
    }

    /// Strict causal precedence on provenance ids: `a ≺ b` iff `a != b` and `a ∈ ancestors(b)`.
    /// The empty id (no provenance) precedes every non-empty id.
    pub fn strictly_before(&mut self, a: &str, b: &str) -> bool {
        if a == b || a.is_empty() {
            return a != b && !b.is_empty();
        }
        if b.is_empty() {
            return false;
        }
        self.is_ancestor(a, b)
    }

    /// The maximal common ancestors (merge bases) of `commits`: every common ancestor that is
    /// not a strict ancestor of another common ancestor. `None` when a commit is not loadable
    /// or the walk reached an unloadable commit (the caller falls back to base-free rules).
    ///
    /// With monotonic `seq` this is the generation-ordered paint walk: commits are visited in
    /// decreasing `seq`, so a commit's paint is final when it is popped, and the walk stops as
    /// soon as every queued commit is below an already-found base.
    pub fn merge_bases(&mut self, commits: &BTreeSet<CommitId>) -> Option<BTreeSet<CommitId>> {
        if commits.is_empty() {
            return None;
        }
        for c in commits {
            self.node(c)?;
        }
        if self.monotonic {
            let painted = self.paint_bases(commits);
            if self.monotonic {
                return painted.map(|bases| self.maximal(&bases));
            }
        }
        // Legacy fallback (a non-monotonic edge was seen): intersect the full ancestor sets.
        let mut common: Option<BTreeSet<CommitId>> = None;
        for c in commits {
            let ancs = self.full_ancestors(c);
            common = Some(match common {
                None => ancs,
                Some(acc) => acc.intersection(&ancs).cloned().collect(),
            });
        }
        let bases = self.maximal(&common?);
        if bases.iter().any(|c| self.seq(c).is_none()) {
            return None;
        }
        Some(bases)
    }

    fn maximal(&mut self, set: &BTreeSet<CommitId>) -> BTreeSet<CommitId> {
        let all: Vec<CommitId> = set.iter().cloned().collect();
        all.iter()
            .filter(|c| !all.iter().any(|o| *c != o && self.is_ancestor(c, o)))
            .cloned()
            .collect()
    }

    fn paint_bases(&mut self, commits: &BTreeSet<CommitId>) -> Option<BTreeSet<CommitId>> {
        let n = commits.len();
        let mut sides: BTreeMap<CommitId, BTreeSet<usize>> = BTreeMap::new();
        let mut stale: BTreeSet<CommitId> = BTreeSet::new();
        let mut unloadable: BTreeSet<CommitId> = BTreeSet::new();
        let mut heap: BinaryHeap<(u64, CommitId)> = BinaryHeap::new();
        for (i, c) in commits.iter().enumerate() {
            let seq = self.seq(c)?;
            sides.entry(c.clone()).or_default().insert(i);
            heap.push((seq, c.clone()));
        }
        let mut queued: BTreeSet<CommitId> = commits.clone();
        let mut out = BTreeSet::new();
        while heap.iter().any(|(_, id)| !stale.contains(id)) {
            let Some((seq, id)) = heap.pop() else { break };
            let painted = sides.get(&id).cloned().unwrap_or_default();
            let is_stale = stale.contains(&id);
            let is_base = !is_stale && painted.len() == n;
            if is_base {
                out.insert(id.clone());
            }
            let Some(node) = self.node(&id) else { continue };
            for p in &node.parents {
                sides
                    .entry(p.clone())
                    .or_default()
                    .extend(painted.iter().copied());
                if is_base || is_stale {
                    stale.insert(p.clone());
                }
                let Some(pseq) = self.seq(p) else {
                    unloadable.insert(p.clone());
                    continue;
                };
                self.note_edge(seq, pseq);
                if !self.monotonic {
                    return None;
                }
                if queued.insert(p.clone()) {
                    heap.push((pseq, p.clone()));
                }
            }
        }
        // A common ancestor the store cannot load cannot be a usable base: fail closed.
        let undecidable = unloadable
            .iter()
            .any(|u| !stale.contains(u) && sides.get(u).is_some_and(|s| s.len() == n));
        if undecidable { None } else { Some(out) }
    }

    /// The commit on `head`'s first-parent chain that brought `x` into `head`'s history: the
    /// chain commit `m` with `x ∈ ancestors(m)` but `x ∉ ancestors(m.parents[0])` (for a merge
    /// commit, `m.parents[0]` is the target's pre-merge HEAD). `x` itself when it is on the
    /// chain. `None` when `x` is not an ancestor of `head`, or the chain is not loadable.
    pub fn first_parent_merge_point(&mut self, head: &str, x: &str) -> Option<CommitId> {
        if !self.is_ancestor(x, head) {
            return None;
        }
        let mut cur = head.to_string();
        let mut seen = BTreeSet::new();
        loop {
            // A cycle (corrupt store) has no merge point.
            if !seen.insert(cur.clone()) {
                return None;
            }
            let node = self.node(&cur)?;
            let Some(first) = node.parents.first() else {
                return Some(cur);
            };
            if !self.is_ancestor(x, first) {
                return Some(cur);
            }
            cur.clone_from(first);
        }
    }

    /// Whether `x` is on the first-parent chain of `head` (reflexive). Walks `parents[0]` from
    /// `head` only down to `seq(x)`; the chain walked so far is memoized per `head`.
    pub fn on_first_parent_chain(&mut self, head: &str, x: &str) -> bool {
        if head == x {
            return true;
        }
        let floor = if self.monotonic { self.seq(x) } else { None };
        let (mut members, mut frontier) = self
            .first_parent
            .remove(head)
            .unwrap_or_else(|| (BTreeSet::from([head.to_string()]), Some(head.to_string())));
        let mut found = members.contains(x);
        while !found && let Some(cur) = frontier.clone() {
            let Some(n) = self.node(&cur) else {
                frontier = None;
                break;
            };
            if floor.is_some_and(|f| n.seq <= f) {
                break;
            }
            let next = n.parents.first().cloned();
            if let Some(p) = &next {
                if let Some(ps) = self.seq(p) {
                    self.note_edge(n.seq, ps);
                }
                // A cycle (corrupt store) ends the chain.
                if !members.insert(p.clone()) {
                    frontier = None;
                    break;
                }
                found = p == x;
            }
            frontier = next;
        }
        if self.monotonic {
            self.first_parent
                .insert(head.to_string(), (members, frontier));
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;
    use sace_model::Snapshot;

    fn graph_store() -> (MemoryStore, CommitId) {
        MemoryStore::init_with_root(
            Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
            "main",
        )
    }

    fn commit(store: &mut MemoryStore, parents: &[&CommitId], tag: &str) -> CommitId {
        let seq = parents
            .iter()
            .map(|p| store.get_commit(p).unwrap().seq)
            .max()
            .unwrap_or(0)
            + 1;
        let snap = store.get_commit(parents[0]).unwrap().snapshot_id;
        store
            .put_commit(Commit::new(
                parents.iter().map(|p| (*p).clone()).collect(),
                snap,
                tag,
                seq,
                BTreeSet::new(),
            ))
            .unwrap()
    }

    #[test]
    fn writers_must_increase_seq_along_every_edge() {
        let (mut store, root) = graph_store();
        let snap = store.get_commit(&root).unwrap().snapshot_id;
        let bad = Commit::new(vec![root.clone()], snap.clone(), "x", 0, BTreeSet::new());
        assert!(store.put_commit(bad).is_err());
        let ok = Commit::new(vec![root], snap, "x", 1, BTreeSet::new());
        assert!(store.put_commit(ok).is_ok());
    }

    #[test]
    fn pruned_queries_match_full_ancestry_on_a_criss_cross() {
        let (mut store, root) = graph_store();
        let c_a = commit(&mut store, &[&root], "a");
        let c_b = commit(&mut store, &[&root], "b");
        let c_x = commit(&mut store, &[&c_a, &c_b], "x");
        let c_y = commit(&mut store, &[&c_b, &c_a], "y");
        let c_x2 = commit(&mut store, &[&c_x], "x2");
        let all = [&root, &c_a, &c_b, &c_x, &c_y, &c_x2];
        let mut graph = CommitGraph::new(&store);
        for from in all {
            for to in all {
                let full = store.ancestors(to).unwrap().contains(from.as_str());
                assert_eq!(graph.is_ancestor(from, to), full, "{from} in anc({to})");
            }
        }
        let bases = graph
            .merge_bases(&BTreeSet::from([c_x2.clone(), c_y.clone()]))
            .unwrap();
        assert_eq!(bases, BTreeSet::from([c_a.clone(), c_b.clone()]));
        assert!(graph.on_first_parent_chain(&c_x2, &c_a));
        assert!(!graph.on_first_parent_chain(&c_x2, &c_b));
        assert!(graph.on_first_parent_chain(&c_y, &c_b));
        assert!(graph.is_monotonic());
    }

    #[test]
    fn merge_base_walk_is_bounded_by_seq_on_long_history() {
        let (mut store, root) = graph_store();
        let mut tip = root;
        for i in 0..1_000 {
            tip = commit(&mut store, &[&tip], &format!("c{i}"));
        }
        let fork = tip.clone();
        let left = commit(&mut store, &[&fork], "left");
        let right = commit(&mut store, &[&fork], "right");
        let mut g = CommitGraph::new(&store);
        let bases = g
            .merge_bases(&BTreeSet::from([left.clone(), right.clone()]))
            .unwrap();
        assert_eq!(bases, BTreeSet::from([fork.clone()]));
        assert!(g.is_ancestor(&fork, &left));
        assert!(!g.is_ancestor(&left, &right));
        assert!(g.loaded() < 10, "walked {} commits", g.loaded());
    }
}
