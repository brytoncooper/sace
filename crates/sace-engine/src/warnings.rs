//! Piggybacked stale-contract warning cursor (SACE v3 §4.3, `models/warnings.qnt`).
//!
//! Enforces the verified delivery invariants:
//! 1. Server cursor advances ONLY for items shown in full (never for `+K more` overflow).
//! 2. Runs on EVERY tool call, including reads.
//! 3. Same `(symbol_id, version_hash)` is never reported twice to the same session.

use crate::store::ObjectStore;
use sace_model::{ContainerId, Snapshot, SymbolId, SymbolVersion, VersionHash};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleItem {
    pub symbol_id: SymbolId,
    pub previous_version: VersionHash,
    pub current_version: VersionHash,
}

/// A public symbol that landed on a ref's HEAD in a container this session read there, after it
/// read it (#184). Signature only: never a body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingAddition {
    pub symbol_id: SymbolId,
    pub container_id: ContainerId,
    pub path: String,
    pub name: String,
    pub kind: String,
    /// The contract surface collapsed to one line of at most [`MAX_SIBLING_SIGNATURE_CHARS`].
    pub signature: String,
}

/// Most `sibling_additions` one delivery carries; the rest follow on the next tool call.
pub const MAX_SIBLING_ADDITIONS: usize = 5;

/// Containers one session tracks for `sibling_additions`; the least recently read is evicted.
pub const MAX_TRACKED_CONTAINERS: usize = 64;

/// Longest `SiblingAddition::signature`, in chars.
pub const MAX_SIBLING_SIGNATURE_CHARS: usize = 120;

/// The one-line note a delivery carries only when `sibling_additions` is non-empty.
pub const SIBLING_ADDITIONS_NOTE: &str = "Informational: new public symbols landed in containers you read; reuse if overlapping, otherwise ignore.";

/// Adapter `SymbolVersion::visibility` values meaning "visible outside its module / package".
/// Every other value (`private`, `internal`, `crate`, `pub(crate)`, `pub(super)`, `package`,
/// `protected`, `local`, empty or unknown) is never reported.
const PUBLIC_VISIBILITIES: [&str; 5] = ["pub", "public", "export", "exported", "open"];

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WarningDelivery {
    pub shown: Vec<StaleItem>,
    pub overflow_count: usize,
    /// Public symbols that landed in containers this session read, after it read them (#184).
    /// Omitted from the wire when empty, so a clean reply costs zero extra tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sibling_additions: Vec<SiblingAddition>,
    /// [`SIBLING_ADDITIONS_NOTE`] exactly when `sibling_additions` is non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl WarningDelivery {
    /// Nothing to deliver: no stale item, no overflow, no sibling addition.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shown.is_empty() && self.overflow_count == 0 && self.sibling_additions.is_empty()
    }

    /// Append `additions` (each symbol once) and set the note when any are present.
    pub fn add_sibling_additions(&mut self, additions: Vec<SiblingAddition>) {
        for addition in additions {
            if !self
                .sibling_additions
                .iter()
                .any(|known| known.symbol_id == addition.symbol_id)
            {
                self.sibling_additions.push(addition);
            }
        }
        if !self.sibling_additions.is_empty() {
            self.note = Some(SIBLING_ADDITIONS_NOTE.to_string());
        }
    }
}

/// Per-MCP-session read-set cursor.
#[derive(Debug, Clone, Default)]
pub struct WarningCursor {
    max_shown: usize,
    /// Server's record of the last `version_hash` this session has actually seen per symbol.
    recorded: BTreeMap<SymbolId, VersionHash>,
    /// Containers this session read, per ref, for passive `sibling_additions` (#184).
    siblings: SiblingTracker,
}

/// One container a session read on one ref: every symbol id it already knows there.
#[derive(Debug, Clone, Default)]
struct ReadContainer {
    /// Members at the read snapshot, ids the session read or wrote since, and every addition
    /// already reported or skipped as non-public: never reported again.
    known: BTreeSet<SymbolId>,
    last_read: u64,
    /// Scan on the next call even when the ref's HEAD did not move (just tracked, or the
    /// per-delivery cap left additions for later).
    pending_scan: bool,
}

/// Bounded per-session container read set behind `sibling_additions`, keyed by
/// `(ref_name, container_id)` so additions are always diffed within ONE ref's history.
#[derive(Debug, Clone, Default)]
struct SiblingTracker {
    containers: BTreeMap<(String, ContainerId), ReadContainer>,
    /// HEAD snapshot of each tracked ref at its last scan.
    scanned: BTreeMap<String, String>,
    tick: u64,
}

impl SiblingTracker {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    /// Drop the least recently read containers beyond [`MAX_TRACKED_CONTAINERS`], then forget
    /// the last scan of every ref that no longer has a tracked container.
    fn evict(&mut self) {
        while self.containers.len() > MAX_TRACKED_CONTAINERS {
            let oldest = self
                .containers
                .iter()
                .min_by_key(|(_, entry)| entry.last_read)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.containers.remove(&oldest);
        }
        let containers = &self.containers;
        self.scanned
            .retain(|ref_name, _| containers.keys().any(|(tracked, _)| tracked == ref_name));
    }
}

impl WarningCursor {
    pub fn new(max_shown: usize) -> Self {
        Self {
            max_shown: max_shown.max(1),
            recorded: BTreeMap::new(),
            siblings: SiblingTracker::default(),
        }
    }

    pub fn recorded(&self) -> &BTreeMap<SymbolId, VersionHash> {
        &self.recorded
    }

    /// Evaluate staleness on ANY tool call (`reads_returned` = symbols directly returned by this
    /// call; empty for writes/searches). Returns bounded warnings and advances `recorded` ONLY
    /// for `reads_returned ∪ shown` (never overflow!).
    pub fn on_tool_call(
        &mut self,
        head: &Snapshot,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        let mut stale: Vec<StaleItem> = Vec::new();
        for (sym_id, seen_ver) in &self.recorded {
            // If this call is directly returning the fresh symbol, don't duplicate it as a warning.
            if reads_returned.contains(sym_id) {
                continue;
            }
            let current_ver = head
                .symbols
                .get(sym_id)
                .map(|sv| sv.version_hash.clone())
                .unwrap_or_default();
            if &current_ver != seen_ver {
                stale.push(StaleItem {
                    symbol_id: sym_id.clone(),
                    previous_version: seen_ver.clone(),
                    current_version: current_ver,
                });
            }
        }

        let total_stale = stale.len();
        let shown: Vec<StaleItem> = stale.into_iter().take(self.max_shown).collect();
        let overflow_count = total_stale.saturating_sub(shown.len());

        // Advance cursor ONLY for directly returned reads + items shown in full!
        for sym_id in reads_returned {
            let cur = head
                .symbols
                .get(sym_id)
                .map(|sv| sv.version_hash.clone())
                .unwrap_or_default();
            self.recorded.insert(sym_id.clone(), cur);
        }
        for item in &shown {
            self.recorded
                .insert(item.symbol_id.clone(), item.current_version.clone());
        }

        WarningDelivery {
            shown,
            overflow_count,
            ..WarningDelivery::default()
        }
    }

    /// `O(|read_set`|) RAM variant of `on_tool_call` querying ONLY tracked `symbol_id` versions from
    /// `store` (never loads a full 100k-symbol `Snapshot` on every MCP call!). Also piggybacks the
    /// session's pending `sibling_additions` (#184), scanned per tracked ref, not `snapshot_id`.
    pub fn on_tool_call_store(
        &mut self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        let siblings = self.sibling_additions_store(store);
        let mut needed: BTreeSet<SymbolId> = self.recorded.keys().cloned().collect();
        needed.extend(reads_returned.iter().cloned());
        if needed.is_empty() {
            let mut delivery = WarningDelivery::default();
            delivery.add_sibling_additions(siblings);
            return delivery;
        }
        let versions = store
            .symbol_versions_in_snapshot(snapshot_id, &needed)
            .unwrap_or_default();

        let mut stale: Vec<StaleItem> = Vec::new();
        for (sym_id, seen_ver) in &self.recorded {
            if reads_returned.contains(sym_id) {
                continue;
            }
            let current_ver = versions.get(sym_id).cloned().unwrap_or_default();
            if &current_ver != seen_ver {
                stale.push(StaleItem {
                    symbol_id: sym_id.clone(),
                    previous_version: seen_ver.clone(),
                    current_version: current_ver,
                });
            }
        }

        let total_stale = stale.len();
        let shown: Vec<StaleItem> = stale.into_iter().take(self.max_shown).collect();
        let overflow_count = total_stale.saturating_sub(shown.len());

        for sym_id in reads_returned {
            let cur = versions.get(sym_id).cloned().unwrap_or_default();
            self.recorded.insert(sym_id.clone(), cur);
        }
        for item in &shown {
            self.recorded
                .insert(item.symbol_id.clone(), item.current_version.clone());
        }

        let mut delivery = WarningDelivery {
            shown,
            overflow_count,
            ..WarningDelivery::default()
        };
        delivery.add_sibling_additions(siblings);
        delivery
    }

    /// Track the containers of `read` (live symbols a read returned from `snapshot_id` of
    /// `ref_name`) for `sibling_additions`: a newly tracked container knows every member it had
    /// at `snapshot_id`; an already tracked one only learns the returned ids. A no-op when
    /// `ref_name` is not a ref (a commit id never gains members). Best-effort: a store error only
    /// skips that container.
    pub fn track_read_containers(
        &mut self,
        store: &dyn ObjectStore,
        ref_name: &str,
        snapshot_id: &str,
        read: &BTreeMap<SymbolId, SymbolVersion>,
    ) {
        if read.is_empty() || store.get_ref(ref_name).is_err() {
            return;
        }
        let mut by_container: BTreeMap<&ContainerId, Vec<&SymbolId>> = BTreeMap::new();
        for sv in read.values().filter(|sv| sv.alive) {
            by_container
                .entry(&sv.container_id)
                .or_default()
                .push(&sv.symbol_id);
        }
        for (container_id, ids) in by_container {
            let tick = self.siblings.next_tick();
            let key = (ref_name.to_string(), container_id.clone());
            if let Some(entry) = self.siblings.containers.get_mut(&key) {
                entry.known.extend(ids.into_iter().cloned());
                entry.last_read = tick;
                continue;
            }
            let Ok(members) = store.container_members_in_snapshot(snapshot_id, container_id) else {
                continue;
            };
            let mut known: BTreeSet<SymbolId> =
                members.into_iter().map(|sv| sv.symbol_id).collect();
            known.extend(ids.into_iter().cloned());
            let entry = ReadContainer {
                known,
                last_read: tick,
                pending_scan: true,
            };
            self.siblings.containers.insert(key, entry);
        }
        self.siblings.evict();
    }

    /// Mark `written` (symbols this session's own commit wrote, at `snapshot_id`) as known in
    /// every tracked container holding them: a session is never told about its own additions.
    pub fn note_own_writes(
        &mut self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        written: &BTreeSet<SymbolId>,
    ) {
        if written.is_empty() || self.siblings.containers.is_empty() {
            return;
        }
        let Ok(written) = store.get_symbols_in_snapshot(snapshot_id, written) else {
            return;
        };
        for ((_, container_id), entry) in &mut self.siblings.containers {
            entry.known.extend(
                written
                    .values()
                    .filter(|sv| &sv.container_id == container_id)
                    .map(|sv| sv.symbol_id.clone()),
            );
        }
    }

    /// Fold the container tracking of `other` (a detached read's scratch cursor) into this one.
    /// A container this cursor already tracks learns only the ids `other` actually returned, so
    /// additions that landed since this cursor's own read are still reported.
    pub fn merge_sibling_tracking(&mut self, other: &Self) {
        for (key, theirs) in &other.siblings.containers {
            let tick = self.siblings.next_tick();
            if let Some(entry) = self.siblings.containers.get_mut(key) {
                entry.known.extend(
                    theirs
                        .known
                        .iter()
                        .filter(|id| other.recorded.contains_key(*id))
                        .cloned(),
                );
                entry.last_read = tick;
            } else {
                let entry = ReadContainer {
                    known: theirs.known.clone(),
                    last_read: tick,
                    pending_scan: true,
                };
                self.siblings.containers.insert(key.clone(), entry);
            }
        }
        self.siblings.evict();
    }

    /// Put `additions` back as unreported (they rode a reply that was discarded or truncated):
    /// the next tool call scans their containers again and delivers them.
    pub fn unreport_sibling_additions(&mut self, additions: &[SiblingAddition]) {
        for addition in additions {
            for ((_, container_id), entry) in &mut self.siblings.containers {
                if *container_id == addition.container_id && entry.known.remove(&addition.symbol_id)
                {
                    entry.pending_scan = true;
                }
            }
        }
    }

    /// Public symbols that landed, since this session read them, in its tracked containers on
    /// each tracked ref's HEAD: at most [`MAX_SIBLING_ADDITIONS`], each at most once. A ref whose
    /// HEAD did not move since its last scan costs no container read.
    fn sibling_additions_store(&mut self, store: &dyn ObjectStore) -> Vec<SiblingAddition> {
        let refs: BTreeSet<String> = self
            .siblings
            .containers
            .keys()
            .map(|(ref_name, _)| ref_name.clone())
            .collect();
        let mut out = Vec::new();
        for ref_name in refs {
            let Some(head) = ref_head_snapshot(store, &ref_name) else {
                continue;
            };
            let changed = match self.siblings.scanned.get(&ref_name) {
                Some(previous) if *previous == head => Some(BTreeSet::new()),
                Some(previous) => store
                    .changed_containers_between(previous, &head)
                    .ok()
                    .flatten(),
                None => None,
            };
            for ((tracked_ref, container_id), entry) in &mut self.siblings.containers {
                if *tracked_ref != ref_name {
                    continue;
                }
                let due = entry.pending_scan
                    || match &changed {
                        Some(set) => set.contains(container_id),
                        None => true,
                    };
                if due {
                    entry.pending_scan =
                        !scan_container(store, &head, container_id, entry, &mut out);
                }
            }
            self.siblings.scanned.insert(ref_name, head);
        }
        out
    }
}

/// Diff `container_id` at `head` against `entry.known`, pushing public additions to `out` (up
/// to [`MAX_SIBLING_ADDITIONS`] in total). Returns whether every new member was settled:
/// `false` when the cap left public additions for the next call or the store failed.
fn scan_container(
    store: &dyn ObjectStore,
    head: &str,
    container_id: &ContainerId,
    entry: &mut ReadContainer,
    out: &mut Vec<SiblingAddition>,
) -> bool {
    let Ok(members) = store.container_members_in_snapshot(head, container_id) else {
        return false;
    };
    let mut fresh: Vec<SymbolVersion> = members
        .into_iter()
        .filter(|sv| sv.alive && !entry.known.contains(&sv.symbol_id))
        .collect();
    if fresh.is_empty() {
        return true;
    }
    fresh.sort_by(|a, b| {
        a.order_rank
            .cmp(&b.order_rank)
            .then_with(|| a.symbol_id.cmp(&b.symbol_id))
    });
    let mut path: Option<String> = None;
    let mut settled = true;
    for sv in fresh {
        if !is_public_visibility(&sv.visibility) {
            entry.known.insert(sv.symbol_id);
            continue;
        }
        if out.len() >= MAX_SIBLING_ADDITIONS {
            settled = false;
            continue;
        }
        let path = path
            .get_or_insert_with(|| container_path(store, head, container_id))
            .clone();
        entry.known.insert(sv.symbol_id.clone());
        out.push(SiblingAddition {
            signature: one_line_signature(&sv.contract.surface, &sv.display_name),
            symbol_id: sv.symbol_id,
            container_id: sv.container_id,
            path,
            name: sv.display_name,
            kind: sv.kind,
        });
    }
    settled
}

/// Whether an adapter `visibility` value means the symbol is visible outside its module or
/// package: an exact, case-insensitive match against [`PUBLIC_VISIBILITIES`], so restricted
/// forms such as `pub(crate)` are not public.
#[must_use]
pub fn is_public_visibility(visibility: &str) -> bool {
    let visibility = visibility.trim();
    PUBLIC_VISIBILITIES
        .iter()
        .any(|public| public.eq_ignore_ascii_case(visibility))
}

/// `surface` (else `fallback`) with all whitespace runs collapsed to one space, cut to at most
/// [`MAX_SIBLING_SIGNATURE_CHARS`] chars (char-safe, ending in `…` when cut).
fn one_line_signature(surface: &str, fallback: &str) -> String {
    let collapse = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = collapse(surface);
    if line.is_empty() {
        line = collapse(fallback);
    }
    if line.chars().count() <= MAX_SIBLING_SIGNATURE_CHARS {
        return line;
    }
    let mut cut: String = line
        .chars()
        .take(MAX_SIBLING_SIGNATURE_CHARS.saturating_sub(1))
        .collect();
    cut.push('…');
    cut
}

/// The snapshot `ref_name`'s HEAD commit points at, when `ref_name` is a live ref.
fn ref_head_snapshot(store: &dyn ObjectStore, ref_name: &str) -> Option<String> {
    let commit_id = store.get_ref(ref_name).ok()?;
    store
        .get_commit(&commit_id)
        .ok()
        .map(|commit| commit.snapshot_id)
}

/// `container_id`'s path in `snapshot_id` (empty when the store cannot say).
fn container_path(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    container_id: &ContainerId,
) -> String {
    let ids = BTreeSet::from([container_id.clone()]);
    match store.get_containers_in_snapshot(snapshot_id, &ids) {
        Ok(mut found) => match found.remove(container_id) {
            Some(container) => container.path_meta,
            None => String::new(),
        },
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod sibling_tests {
    //! Issue #184: passive, container-scoped, signature-only `sibling_additions`.

    use super::*;
    use crate::store::MemoryStore;
    use sace_model::{Commit, Container, Contract};

    const READ: &str = "c_read";
    const OTHER: &str = "c_other";

    fn sym(id: &str, container: &str, visibility: &str) -> SymbolVersion {
        SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "toy".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: container.into(),
            parent_id: None,
            visibility: visibility.into(),
            body: format!("fn {id}() {{ secret_body(); }}"),
            doc: String::new(),
            contract: Contract::new("toy", format!("fn {id}()")),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: format!("v_{id}"),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }

    /// A store whose refs advance by one full snapshot per `commit`.
    #[derive(Debug, Default)]
    struct Repo {
        store: MemoryStore,
        symbols: BTreeMap<SymbolId, SymbolVersion>,
        seq: u64,
    }

    impl Repo {
        /// `main` holding `symbols`.
        fn with(symbols: &[SymbolVersion]) -> Self {
            let mut repo = Self::default();
            repo.add("main", symbols);
            repo
        }

        /// Add `added` to the working set and commit it all to `ref_name`; returns the snapshot.
        fn add(&mut self, ref_name: &str, added: &[SymbolVersion]) -> String {
            for sv in added {
                self.symbols.insert(sv.symbol_id.clone(), sv.clone());
            }
            self.commit(ref_name)
        }

        fn commit(&mut self, ref_name: &str) -> String {
            self.seq += 1;
            let mut containers = BTreeMap::new();
            for (cid, path) in [(READ, "src/read.toy"), (OTHER, "src/other.toy")] {
                containers.insert(
                    cid.to_string(),
                    Container::new(cid, "toy", "file", path, false),
                );
            }
            let snapshot = Snapshot {
                snapshot_id: format!("snap_{}", self.seq),
                symbols: self.symbols.clone(),
                containers,
            };
            let snapshot_id = self.store.put_snapshot(snapshot).expect("snapshot");
            let parent = self.store.get_ref(ref_name).ok();
            let commit = Commit {
                commit_id: format!("commit_{}", self.seq),
                parents: parent.iter().cloned().collect(),
                snapshot_id: snapshot_id.clone(),
                agent_id: "teammate".into(),
                seq: self.seq,
                written_symbols: BTreeSet::new(),
                message: None,
                timestamp_ms: None,
            };
            let commit_id = self.store.put_commit(commit).expect("commit");
            self.store
                .cas_ref(ref_name, parent.as_deref(), commit_id)
                .expect("cas");
            snapshot_id
        }

        fn head(&self, ref_name: &str) -> String {
            ref_head_snapshot(&self.store, ref_name).expect("head")
        }

        /// `cursor` reads `ids` from `ref_name`'s HEAD, exactly as a read tool observes them.
        fn read(&self, cursor: &mut WarningCursor, ref_name: &str, ids: &[&str]) {
            let head = self.head(ref_name);
            let ids: BTreeSet<SymbolId> = ids.iter().map(|id| (*id).to_string()).collect();
            let read = self
                .store
                .get_symbols_in_snapshot(&head, &ids)
                .expect("read");
            cursor.track_read_containers(&self.store, ref_name, &head, &read);
            let delivery = cursor.on_tool_call_store(&self.store, &head, &ids);
            assert!(delivery.sibling_additions.is_empty(), "{delivery:?}");
        }

        /// Any later tool call that returns no symbol.
        fn call(&self, cursor: &mut WarningCursor) -> WarningDelivery {
            cursor.on_tool_call_store(&self.store, &self.head("main"), &BTreeSet::new())
        }
    }

    fn ids(delivery: &WarningDelivery) -> Vec<&str> {
        delivery
            .sibling_additions
            .iter()
            .map(|addition| addition.symbol_id.as_str())
            .collect()
    }

    #[test]
    fn a_clean_call_carries_no_sibling_additions() {
        let repo = Repo::with(&[sym("a", READ, "pub"), sym("b", READ, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        let delivery = repo.call(&mut cursor);
        assert!(delivery.sibling_additions.is_empty());
        assert_eq!(delivery.note, None);
        assert!(delivery.is_empty(), "{delivery:?}");
    }

    #[test]
    fn a_teammate_public_addition_is_delivered_once_signature_only() {
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        repo.add("main", &[sym("fresh", READ, "exported")]);

        let first = repo.call(&mut cursor);
        let expected = SiblingAddition {
            symbol_id: "fresh".into(),
            container_id: READ.into(),
            path: "src/read.toy".into(),
            name: "fresh".into(),
            kind: "function".into(),
            signature: "fn fresh()".into(),
        };
        assert_eq!(first.sibling_additions, vec![expected]);
        assert_eq!(first.note.as_deref(), Some(SIBLING_ADDITIONS_NOTE));
        assert!(first.shown.is_empty(), "no stale noise: {first:?}");
        assert!(!first.is_empty());

        let second = repo.call(&mut cursor);
        assert!(second.is_empty() && second.note.is_none(), "{second:?}");
    }

    #[test]
    fn additions_to_unread_containers_are_never_reported() {
        let mut repo = Repo::with(&[sym("a", READ, "pub"), sym("o", OTHER, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        repo.add("main", &[sym("far", OTHER, "pub")]);
        assert!(repo.call(&mut cursor).is_empty());
    }

    #[test]
    fn non_public_additions_are_never_reported() {
        let hidden = [
            "private",
            "internal",
            "crate",
            "pub(crate)",
            "pub(super)",
            "package",
            "protected",
            "local",
            "",
        ];
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        let added: Vec<SymbolVersion> = hidden
            .iter()
            .enumerate()
            .map(|(i, vis)| sym(&format!("hidden_{i}"), READ, vis))
            .collect();
        repo.add("main", &added);
        assert!(repo.call(&mut cursor).is_empty());
        for vis in hidden {
            assert!(!is_public_visibility(vis), "{vis}");
        }
        for vis in ["pub", "Public", " export ", "exported", "open"] {
            assert!(is_public_visibility(vis), "{vis}");
        }

        repo.add("main", &[sym("shown", READ, "public")]);
        assert_eq!(ids(&repo.call(&mut cursor)), vec!["shown"]);
    }

    #[test]
    fn deliveries_are_capped_and_leftovers_follow_once() {
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        let added: Vec<SymbolVersion> = (0..MAX_SIBLING_ADDITIONS + 2)
            .map(|i| sym(&format!("n{i}"), READ, "pub"))
            .collect();
        repo.add("main", &added);

        let first = repo.call(&mut cursor);
        assert_eq!(first.sibling_additions.len(), MAX_SIBLING_ADDITIONS);
        let second = repo.call(&mut cursor);
        assert_eq!(second.sibling_additions.len(), 2);
        assert!(repo.call(&mut cursor).is_empty());

        let mut all: Vec<&str> = ids(&first);
        all.extend(ids(&second));
        all.sort_unstable();
        all.dedup();
        assert_eq!(
            all.len(),
            MAX_SIBLING_ADDITIONS + 2,
            "each delivered exactly once"
        );
    }

    #[test]
    fn the_session_s_own_writes_are_not_reported() {
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        let snapshot = repo.add("main", &[sym("mine", READ, "pub")]);
        cursor.note_own_writes(
            &repo.store,
            &snapshot,
            &BTreeSet::from(["mine".to_string()]),
        );
        assert!(repo.call(&mut cursor).is_empty());
    }

    #[test]
    fn additions_are_diffed_within_the_ref_that_was_read() {
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        repo.commit("feat");
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "feat", &["a"]);

        // Landing on `main` does not touch `feat`: nothing to report.
        repo.add("main", &[sym("later", READ, "pub")]);
        assert!(repo.call(&mut cursor).is_empty());

        // Once it lands on `feat`, it is new there.
        repo.commit("feat");
        assert_eq!(ids(&repo.call(&mut cursor)), vec!["later"]);
    }

    #[test]
    fn merged_detached_reads_only_teach_the_ids_they_returned() {
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        let mut cursor = WarningCursor::new(5);
        repo.read(&mut cursor, "main", &["a"]);
        repo.add("main", &[sym("fresh", READ, "pub")]);

        // A detached read of `a` on a scratch cursor sees `fresh` as a member, not as read.
        let mut scratch = WarningCursor::new(5);
        repo.read(&mut scratch, "main", &["a"]);
        cursor.merge_sibling_tracking(&scratch);
        assert_eq!(ids(&repo.call(&mut cursor)), vec!["fresh"]);

        // A container first read on the detached path is adopted.
        let mut fresh_cursor = WarningCursor::new(5);
        fresh_cursor.merge_sibling_tracking(&scratch);
        repo.add("main", &[sym("newer", READ, "pub")]);
        assert_eq!(ids(&repo.call(&mut fresh_cursor)), vec!["newer"]);
    }

    #[test]
    fn discarded_deliveries_are_unreported_and_follow_later() {
        let mut repo = Repo::with(&[sym("a", READ, "pub")]);
        let old = repo.head("main");
        repo.add("main", &[sym("fresh", READ, "pub")]);

        // A detached scratch cursor reads `a` at an OLD snapshot (a tx base behind HEAD): its
        // own epilogue scans HEAD and reports `fresh` on a reply the host then discards.
        let mut scratch = WarningCursor::new(5);
        let ids_read = BTreeSet::from(["a".to_string()]);
        let read = repo
            .store
            .get_symbols_in_snapshot(&old, &ids_read)
            .expect("read");
        scratch.track_read_containers(&repo.store, "main", &old, &read);
        let discarded = scratch.on_tool_call_store(&repo.store, &old, &ids_read);
        assert_eq!(ids(&discarded), vec!["fresh"]);
        scratch.unreport_sibling_additions(&discarded.sibling_additions);

        // The session cursor adopting that container still delivers `fresh`, exactly once.
        let mut cursor = WarningCursor::new(5);
        cursor.merge_sibling_tracking(&scratch);
        assert_eq!(ids(&repo.call(&mut cursor)), vec!["fresh"]);
        assert!(repo.call(&mut cursor).is_empty());
    }

    #[test]
    fn tracked_containers_are_bounded() {
        let repo = Repo::with(&[]);
        let mut cursor = WarningCursor::new(5);
        let head = repo.head("main");
        let total = MAX_TRACKED_CONTAINERS + 10;
        for i in 0..total {
            let sv = sym(&format!("s{i}"), &format!("c{i}"), "pub");
            let read = BTreeMap::from([(sv.symbol_id.clone(), sv)]);
            cursor.track_read_containers(&repo.store, "main", &head, &read);
        }
        let tracked = &cursor.siblings.containers;
        assert_eq!(tracked.len(), MAX_TRACKED_CONTAINERS);
        let key = |i: usize| ("main".to_string(), format!("c{i}"));
        assert!(tracked.contains_key(&key(total - 1)), "most recent kept");
        assert!(!tracked.contains_key(&key(0)), "least recent evicted");

        // A commit id is not a ref: nothing to track.
        let mut other = WarningCursor::new(5);
        let sv = sym("x", READ, "pub");
        let read = BTreeMap::from([(sv.symbol_id.clone(), sv)]);
        other.track_read_containers(&repo.store, "commit_1", &head, &read);
        assert!(other.siblings.containers.is_empty());
    }

    #[test]
    fn signatures_are_one_bounded_line() {
        let long = format!("pub fn \u{e9}{}(\n    x: u8,\n) -> R", "\u{fc}".repeat(200));
        let sig = one_line_signature(&long, "fallback");
        assert!(!sig.contains('\n'));
        assert_eq!(sig.chars().count(), MAX_SIBLING_SIGNATURE_CHARS);
        assert!(sig.ends_with('\u{2026}'));
        assert_eq!(one_line_signature("  fn  a( )\n", "x"), "fn a( )");
        assert_eq!(one_line_signature(" \n ", "name"), "name");
    }
}
