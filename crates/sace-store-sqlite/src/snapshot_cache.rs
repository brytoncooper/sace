//! Snapshot heap-size estimation and LRU cache eviction internals.

use crate::BoundedSnapshotCache;
use sace_model::{Container, Snapshot, SnapshotId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(crate) const MAX_CACHED_SNAP_SYMS: usize = 2_000;

/// Conservative estimate of a [`Snapshot`]'s heap footprint in bytes for byte-budgeted LRU
/// eviction in [`BoundedSnapshotCache`] (issue #301).
pub(crate) fn estimate_snapshot_bytes(snap: &Snapshot) -> usize {
    let mut total = size_of::<Snapshot>().saturating_add(snap.snapshot_id.len());
    for (sid, sv) in &snap.symbols {
        let sym_bytes = size_of::<SymbolVersion>()
            .saturating_add(64)
            .saturating_add(sid.len())
            .saturating_add(sv.symbol_id.len())
            .saturating_add(sv.language.len())
            .saturating_add(sv.kind.len())
            .saturating_add(sv.display_name.len())
            .saturating_add(sv.namespace.len())
            .saturating_add(sv.container_id.len())
            .saturating_add(sv.parent_id.as_ref().map_or(0, String::len))
            .saturating_add(sv.visibility.len())
            .saturating_add(sv.body.len())
            .saturating_add(sv.doc.len())
            .saturating_add(sv.contract.surface.len())
            .saturating_add(sv.contract.contract_hash.len())
            .saturating_add(sv.body_hash.len())
            .saturating_add(sv.version_hash.len())
            .saturating_add(
                sv.refs
                    .len()
                    .saturating_mul(size_of::<sace_model::DependencyEdge>().saturating_add(32)),
            );
        total = total.saturating_add(sym_bytes);
    }
    for (cid, ctr) in &snap.containers {
        let members_bytes: usize = ctr
            .members
            .iter()
            .map(String::len)
            .fold(0, usize::saturating_add);
        let imports_bytes: usize = ctr
            .external_imports
            .iter()
            .map(String::len)
            .fold(0, usize::saturating_add);
        let ctr_bytes = size_of::<Container>()
            .saturating_add(64)
            .saturating_add(cid.len())
            .saturating_add(ctr.container_id.len())
            .saturating_add(ctr.language.len())
            .saturating_add(ctr.kind.len())
            .saturating_add(ctr.path_meta.len())
            .saturating_add(ctr.container_hash.len())
            .saturating_add(members_bytes)
            .saturating_add(imports_bytes);
        total = total.saturating_add(ctr_bytes);
    }
    total
}

impl BoundedSnapshotCache {
    pub(crate) fn get(&mut self, id: &str) -> Option<Snapshot> {
        let snap = self.entries.get(id)?.1.clone();
        self.touch(id);
        Some(snap)
    }

    pub(crate) fn insert(&mut self, id: SnapshotId, snap: Snapshot) {
        if self.capacity == 0 || self.max_bytes == 0 || snap.symbols.len() > MAX_CACHED_SNAP_SYMS {
            return;
        }
        let bytes = estimate_snapshot_bytes(&snap);
        if bytes > self.max_bytes {
            return;
        }
        if let Some((old_bytes, _)) = self.entries.remove(&id) {
            self.used_bytes = self.used_bytes.saturating_sub(old_bytes);
            if let Some(pos) = self.order.iter().position(|x| x == &id) {
                let _ = self.order.remove(pos);
            }
        }
        while self.entries.len() >= self.capacity
            || self.used_bytes.saturating_add(bytes) > self.max_bytes
        {
            if let Some(victim) = self.order.pop_front() {
                if let Some((evicted_bytes, _)) = self.entries.remove(&victim) {
                    self.used_bytes = self.used_bytes.saturating_sub(evicted_bytes);
                }
            } else {
                break;
            }
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.order.push_back(id.clone());
        self.entries.insert(id, (bytes, snap));
    }

    pub(crate) fn touch(&mut self, id: &str) {
        if let Some(pos) = self.order.iter().position(|x| x == id)
            && let Some(key) = self.order.remove(pos)
        {
            self.order.push_back(key);
        }
    }

    pub(crate) fn retain_only(&mut self, keep: &BTreeSet<SnapshotId>) {
        self.entries.retain(|k, _| keep.contains(k));
        self.order.retain(|k| keep.contains(k));
        self.used_bytes = self
            .entries
            .values()
            .map(|(bytes, _)| *bytes)
            .fold(0, usize::saturating_add);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

impl BoundedSnapshotCache {
    pub(crate) fn with_max_bytes(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            used_bytes: 0,
            order: VecDeque::new(),
            entries: BTreeMap::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        self.used_bytes
    }
}
