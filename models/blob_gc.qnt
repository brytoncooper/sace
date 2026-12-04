// -*- mode: Bluespec; -*-

/// SACE Model 37: safe garbage collection of content-addressed upload blobs (#181).
///
/// Implementation: `crates/sace-server/src/blob_store/gc.rs` (`BlobGcGate`, `collect_garbage`)
/// and `crates/sace-server/src/folder_upload/stream.rs` (leased reference windows).
///
/// A blob is referenced by durable records: a streaming upload's completed file record and the
/// `.sace-blobs.json` manifest written into a checkout. In-process uploads create a reference in
/// a leased window: `lease` → (dedup hit on an existing blob | fresh `put`) → `record` (lease
/// released). A sweep takes the exclusive side of the same gate (`gcMark`: no lease outstanding,
/// none granted until `gcDone`), snapshots the live set from the records together with the blobs'
/// listed ages, then deletes candidates one at a time (`gcSweep`).
///
/// A `remote` writer models a writer the gate cannot see (another server process sharing the
/// bucket). It only stores fresh content (`remotePut` of an absent blob) and records it later;
/// the grace period is the assumption that such a writer records within `grace`, i.e. a blob
/// does not become `old` while its remote record is pending (`tick` is disabled for it).
///
/// Invariant `noDanglingReference`: every recorded reference (and every blob an upload holds
/// between its dedup / put and its record) names a stored blob.
module blob_gc {
  // Planted-bug switches. All false in `blob_gc_real`.
  const GC_IGNORES_LEASES: bool  // sweep starts and leases are granted regardless of the gate
  const NO_GRACE: bool           // candidates ignore the listed age (young blobs are swept)

  pure val Writers = Set("u1", "u2")
  pure val Blobs = Set("b1", "b2")

  type Upload = { phase: str, blob: str }  // phase: "idle" | "leased" | "holding"

  var present: str -> bool       // stored in the blob store
  var old: str -> bool           // listed age is at least `grace`
  var refs: str -> Set[str]      // durable references recorded by each in-process upload
  var uploads: str -> Upload
  var remote: Set[str]           // remote puts whose record is still pending
  var remoteRefs: Set[str]       // references recorded by the remote writer
  var gcActive: bool
  var cand: Set[str]             // sweep candidates snapshotted by `gcMark`
  var swept: Set[str]            // ghost: blobs some sweep deleted

  pure val idleUpload: Upload = { phase: "idle", blob: "" }

  action init = all {
    present' = Blobs.mapBy(_ => false),
    old' = Blobs.mapBy(_ => false),
    refs' = Writers.mapBy(_ => Set()),
    uploads' = Writers.mapBy(_ => idleUpload),
    remote' = Set(),
    remoteRefs' = Set(),
    gcActive' = false,
    cand' = Set(),
    swept' = Set(),
  }

  action keepStore = all { present' = present, old' = old }
  action keepRemote = all { remote' = remote, remoteRefs' = remoteRefs }
  action keepGc = all { gcActive' = gcActive, cand' = cand, swept' = swept }

  action lease(w: str): bool = all {
    uploads.get(w).phase == "idle",
    GC_IGNORES_LEASES or not(gcActive),
    uploads' = uploads.set(w, { phase: "leased", blob: "" }),
    refs' = refs, keepStore, keepRemote, keepGc,
  }

  /// Dedup hit: the content is already stored, so only a reference will be recorded.
  action dedup(w: str, b: str): bool = all {
    uploads.get(w).phase == "leased",
    present.get(b),
    uploads' = uploads.set(w, { phase: "holding", blob: b }),
    refs' = refs, keepStore, keepRemote, keepGc,
  }

  /// Fresh `PUT`: stored now, so its listed age is young.
  action freshPut(w: str, b: str): bool = all {
    uploads.get(w).phase == "leased",
    present' = present.set(b, true),
    old' = old.set(b, false),
    uploads' = uploads.set(w, { phase: "holding", blob: b }),
    refs' = refs, keepRemote, keepGc,
  }

  /// Durably record the reference (session record / checkout manifest), releasing the lease.
  action record(w: str): bool = {
    val u = uploads.get(w)
    all {
      u.phase == "holding",
      refs' = refs.set(w, refs.get(w).union(Set(u.blob))),
      uploads' = uploads.set(w, idleUpload),
      keepStore, keepRemote, keepGc,
    }
  }

  /// A session purge / repo removal deletes an upload's records.
  action dropRefs(w: str): bool = all {
    refs.get(w) != Set(),
    refs' = refs.set(w, Set()),
    uploads' = uploads, keepStore, keepRemote, keepGc,
  }

  action remotePut(b: str): bool = all {
    not(present.get(b)),
    present' = present.set(b, true),
    old' = old.set(b, false),
    remote' = remote.union(Set(b)),
    remoteRefs' = remoteRefs,
    refs' = refs, uploads' = uploads, keepGc,
  }

  action remoteRecord(b: str): bool = all {
    remote.contains(b),
    remote' = remote.exclude(Set(b)),
    remoteRefs' = remoteRefs.union(Set(b)),
    refs' = refs, uploads' = uploads, keepStore, keepGc,
  }

  action remoteDrop(b: str): bool = all {
    remoteRefs.contains(b),
    remoteRefs' = remoteRefs.exclude(Set(b)),
    remote' = remote,
    refs' = refs, uploads' = uploads, keepStore, keepGc,
  }

  /// Time passes: a stored blob's age reaches the grace period. A pending remote record is
  /// assumed to land within the grace period.
  action tick(b: str): bool = all {
    present.get(b),
    not(old.get(b)),
    not(remote.contains(b)),
    old' = old.set(b, true),
    present' = present,
    refs' = refs, uploads' = uploads, keepRemote, keepGc,
  }

  def referenced(b: str): bool =
    Writers.exists(w => refs.get(w).contains(b)) or remoteRefs.contains(b)

  /// Exclusive side of the gate, then snapshot the live set and the listing (with ages).
  action gcMark: bool = all {
    not(gcActive),
    GC_IGNORES_LEASES or Writers.forall(w => uploads.get(w).phase == "idle"),
    gcActive' = true,
    cand' = Blobs.filter(b => present.get(b) and (NO_GRACE or old.get(b)) and not(referenced(b))),
    swept' = swept,
    refs' = refs, uploads' = uploads, keepStore, keepRemote,
  }

  action gcSweep(b: str): bool = all {
    gcActive,
    cand.contains(b),
    present' = present.set(b, false),
    old' = old,
    cand' = cand.exclude(Set(b)),
    swept' = swept.union(Set(b)),
    gcActive' = gcActive,
    refs' = refs, uploads' = uploads, keepRemote,
  }

  action gcDone: bool = all {
    gcActive,
    gcActive' = false,
    cand' = Set(),
    swept' = swept,
    refs' = refs, uploads' = uploads, keepStore, keepRemote,
  }

  action step = any {
    nondet w = Writers.oneOf()
    nondet b = Blobs.oneOf()
    any {
      lease(w), dedup(w, b), freshPut(w, b), record(w), dropRefs(w),
      remotePut(b), remoteRecord(b), remoteDrop(b), tick(b), gcSweep(b),
    },
    gcMark,
    gcDone,
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val noDanglingReference: bool = and {
    Writers.forall(w => refs.get(w).forall(b => present.get(b))),
    remoteRefs.forall(b => present.get(b)),
    Writers.forall(w => uploads.get(w).phase == "holding" implies present.get(uploads.get(w).blob)),
  }

  /// A sweep only deletes blobs that nothing references.
  val sweepOnlyUnreferenced: bool = cand.forall(b => not(referenced(b)))

  val invAll: bool = noDanglingReference and sweepOnlyUnreferenced

  // ── Reachability witnesses ──────────────────────────────────────────────

  val obsCollected: bool = swept != Set()
  /// A blob that was collected once is stored and referenced again.
  val obsRecollectedThenReferenced: bool =
    Blobs.exists(b => swept.contains(b) and present.get(b) and referenced(b))
  val obsDedupHit: bool = Writers.exists(w =>
    uploads.get(w).phase == "holding" and Writers.exists(v => v != w and refs.get(v).contains(uploads.get(w).blob)))
}

module blob_gc_real {
  import blob_gc(GC_IGNORES_LEASES = false, NO_GRACE = false).*
}

module blob_gc_bug_ignores_leases {
  import blob_gc(GC_IGNORES_LEASES = true, NO_GRACE = false).*
}

module blob_gc_bug_no_grace {
  import blob_gc(GC_IGNORES_LEASES = false, NO_GRACE = true).*
}
