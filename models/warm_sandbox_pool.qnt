// -*- mode: Bluespec; -*-
// Issue #216: Cargo, named suites, and non-Cargo commands share one sandbox pool.
// Issue #211: dynamic slot allocation, the in-flight cap race and idle eviction.
//
// File value 0 means absent. The three paths represent an edited tracked file,
// a deleted tracked file, and an untracked artifact. Manifests record the last
// projection; tests mutate the actual sandbox files without changing the manifest.
//
// Slot lifecycle (`TestSlotPool` in `crates/sace-server/src/repo_backend.rs`): a
// slot's warm state (`WarmSlot` manifest + workspace) is created lazily on first
// use, and the cap is enforced by popping the free set under the pool mutex. A
// slot id is modeled as `opened` only once its warm state exists, so the number
// of allocated slots is genuine state, not the size of a fixed index set. There
// are MORE slot ids than CAP, so `invSlotCapRespected` is a real bound:
//   - checkout of a cold (unopened) id is an in-flight creation: the lease is held
//     before the warm state exists, and the cap check must count in-flight leases
//     together with opened slots, atomically with taking the lease;
//   - start completes the creation (the slot becomes `opened`) and resets it;
//   - idle eviction closes an opened, unleased slot (dropping its warm state and
//     files); a later checkout reopens it as a fresh creation. The Rust pool does
//     not evict idle slots today; this transition is the safety contract any
//     eviction (or warm-state reclaim) must meet: never touch a leased slot.

module warm_sandbox_pool_core {
  const BUG_KEEP_UNTRACKED: bool
  // Check-then-act race: the cap check counts only opened slots and ignores
  // in-flight creations that already hold a lease.
  const BUG_OPEN_WITHOUT_CAP_CHECK: bool
  // Eviction only checks that the slot is opened, not that it is unleased.
  const BUG_EVICT_IN_FLIGHT: bool

  pure val RUNS: Set[str] = Set("cargo", "named-suite", "non-cargo")
  // Slot ids the allocator could hand out; strictly more than CAP.
  pure val SLOTS: Set[int] = Set(0, 1, 2)
  pure val CAP: int = 2
  pure val PATHS: Set[str] = Set("source", "obsolete", "artifact")
  pure val ABSENT: int = 0
  pure val TEST_BYTES: int = 3

  type Files = str -> int
  type Run = { phase: str, slot: int }
  type Slot = { opened: bool, free: bool, dirty: bool, manifest: Files, files: Files }

  pure val REPO_ROOT: Files = Map("source" -> 1, "obsolete" -> 1, "artifact" -> 0)
  pure val PATCHES: str -> Files = Map(
    "cargo" -> Map(),
    "named-suite" -> Map("source" -> 2, "obsolete" -> 0),
    "non-cargo" -> Map("source" -> 2)
  )
  pure val EMPTY: Files = PATHS.mapBy(_ => ABSENT)
  pure val COLD: Slot = { opened: false, free: true, dirty: false, manifest: EMPTY, files: EMPTY }
  pure val IDLE: Run = { phase: "idle", slot: -1 }

  pure def projected(runner: str): Files = {
    val delta = PATCHES.get(runner)
    PATHS.mapBy(path => if (delta.keys().contains(path)) delta.get(path) else REPO_ROOT.get(path))
  }

  pure def resetFiles(slot: Slot, desired: Files): Files = PATHS.mapBy(path => {
    val actual = slot.files.get(path)
    val tracked = slot.manifest.get(path)
    val wanted = desired.get(path)
    if (BUG_KEEP_UNTRACKED and slot.dirty and tracked == ABSENT and wanted == ABSENT)
      actual
    else if (actual == tracked and tracked == wanted)
      actual
    else
      wanted
  })

  var runs: str -> Run
  var slots: int -> Slot
  var repoRoot: Files
  // One-step witness: later checkout may reuse a released slot.
  var lastAbortSlot: int
  // Ghost: slot ids that have been evicted at least once, and whether one was reopened.
  var evicted: Set[int]
  var reopened: bool

  // Slots that count against the cap: opened ones plus in-flight creations (leased, not yet opened).
  def allocated: Set[int] = SLOTS.filter(index => slots.get(index).opened or not(slots.get(index).free))
  def counted: Set[int] =
    if (BUG_OPEN_WITHOUT_CAP_CHECK) SLOTS.filter(index => slots.get(index).opened) else allocated

  action init = all {
    runs' = RUNS.mapBy(_ => IDLE),
    slots' = SLOTS.mapBy(_ => COLD),
    repoRoot' = REPO_ROOT,
    lastAbortSlot' = -1,
    evicted' = Set(),
    reopened' = false,
  }

  action update(runner: str, nextRun: Run, slot: int, nextSlot: Slot, aborted: bool): bool = all {
    runs' = runs.set(runner, nextRun),
    slots' = slots.set(slot, nextSlot),
    repoRoot' = repoRoot,
    lastAbortSlot' = if (aborted) slot else -1,
  }

  // Take a free slot. A cold id is an in-flight creation and needs room under CAP.
  action checkout(runner: str, index: int): bool = {
    val slot = slots.get(index)
    all {
      runs.get(runner).phase == "idle",
      slot.free,
      slot.opened or counted.size() < CAP,
      update(runner, { phase: "preparing", slot: index }, index, { ...slot, free: false }, false),
      evicted' = evicted,
      reopened' = reopened,
    }
  }

  // The started phase captures the contents at test entry before the first write.
  // Starting a not-yet-opened slot completes its creation.
  action start(runner: str, index: int): bool = {
    val lease = runs.get(runner)
    val slot = slots.get(index)
    val desired = projected(runner)
    all {
      lease.phase == "preparing",
      lease.slot == index,
      update(runner, { ...lease, phase: "started" }, index,
        { ...slot, opened: true, dirty: false, manifest: desired, files: resetFiles(slot, desired) }, false),
      evicted' = evicted,
      reopened' = (reopened or (not(slot.opened) and evicted.contains(index))),
    }
  }

  action mutate(runner: str, index: int, path: str, bytes: int): bool = {
    val lease = runs.get(runner)
    val slot = slots.get(index)
    all {
      lease.phase == "started" or lease.phase == "running",
      lease.slot == index,
      update(runner, { ...lease, phase: "running" }, index,
        { ...slot, files: slot.files.set(path, bytes) }, false),
      evicted' = evicted,
      reopened' = reopened,
    }
  }

  action release(runner: str, index: int, interrupted: bool): bool = {
    val lease = runs.get(runner)
    val slot = slots.get(index)
    all {
      lease.slot == index,
      lease.phase != "idle",
      interrupted or lease.phase != "preparing",
      update(runner, IDLE, index, { ...slot, free: true, dirty: true }, interrupted),
      evicted' = evicted,
      reopened' = reopened,
    }
  }

  // Idle eviction: close an opened slot nobody holds, dropping its warm state.
  action evict(index: int): bool = {
    val slot = slots.get(index)
    all {
      slot.opened,
      BUG_EVICT_IN_FLIGHT or slot.free,
      slots' = slots.set(index, { ...COLD, free: slot.free }),
      runs' = runs,
      repoRoot' = repoRoot,
      lastAbortSlot' = -1,
      evicted' = evicted.union(Set(index)),
      reopened' = reopened,
    }
  }

  action step = {
    nondet runner = RUNS.oneOf()
    nondet index = SLOTS.oneOf()
    any {
      checkout(runner, index),
      start(runner, index),
      mutate(runner, index, "source", TEST_BYTES),
      mutate(runner, index, "obsolete", ABSENT),
      mutate(runner, index, "artifact", TEST_BYTES),
      release(runner, index, false),
      // Panic unwind, handled abort, and dropping the guard use the same release.
      release(runner, index, true),
      evict(index),
    }
  }

  // Opened slots plus in-flight creations never exceed CAP (there are more ids than CAP).
  val invSlotCapRespected: bool = allocated.size() <= CAP

  // A slot a run has started on (its creation finished) stays opened until released:
  // eviction never closes a leased / in-flight slot.
  val invNoEvictInFlight: bool = RUNS.forall(runner => {
    val lease = runs.get(runner)
    lease.phase != "idle" implies all {
      not(slots.get(lease.slot).free),
      (lease.phase == "started" or lease.phase == "running") implies slots.get(lease.slot).opened,
    }
  })

  val invSlotMutualExclusion: bool = RUNS.forall(runner => {
    val lease = runs.get(runner)
    lease.phase != "idle" implies all {
      SLOTS.contains(lease.slot),
      SLOTS.forall(index => lease.slot == index implies not(slots.get(index).free)),
      RUNS.forall(other =>
        (other != runner and runs.get(other).phase != "idle") implies runs.get(other).slot != lease.slot),
    }
  })

  val invCleanResetBeforeRun: bool = RUNS.forall(runner => {
    val lease = runs.get(runner)
    SLOTS.forall(index => (lease.phase == "started" and lease.slot == index) implies all {
      slots.get(index).manifest == projected(runner),
      slots.get(index).files == projected(runner),
    })
  })

  val invRepoRootUntouched: bool = repoRoot == REPO_ROOT

  val invNoSlotLeakOnAbort: bool = SLOTS.forall(index => lastAbortSlot == index implies all {
    slots.get(index).free,
    slots.get(index).dirty,
    RUNS.forall(runner => runs.get(runner).slot != index),
  })

  val invAll: bool = all {
    invSlotCapRespected,
    invNoEvictInFlight,
    invSlotMutualExclusion,
    invCleanResetBeforeRun,
    invRepoRootUntouched,
    invNoSlotLeakOnAbort,
  }

  val obsConcurrentKinds: bool =
    runs.get("cargo").phase == "started" and runs.get("non-cargo").phase == "started"

  val obsAbortReturnsDirtyFiles: bool = SLOTS.exists(index =>
    lastAbortSlot == index and slots.get(index).files.get("artifact") == TEST_BYTES)

  // The cap is reached while a third id stays unopened.
  val obsCapReached: bool = allocated.size() == CAP

  // An evicted slot was opened again by a later run.
  val obsEvictThenReopen: bool = reopened
}

module warm_sandbox_pool_real {
  import warm_sandbox_pool_core(BUG_KEEP_UNTRACKED = false, BUG_OPEN_WITHOUT_CAP_CHECK = false, BUG_EVICT_IN_FLIGHT = false).*
}

module warm_sandbox_pool_bug_keep_untracked {
  import warm_sandbox_pool_core(BUG_KEEP_UNTRACKED = true, BUG_OPEN_WITHOUT_CAP_CHECK = false, BUG_EVICT_IN_FLIGHT = false).*
}

module warm_sandbox_pool_bug_open_without_cap_check {
  import warm_sandbox_pool_core(BUG_KEEP_UNTRACKED = false, BUG_OPEN_WITHOUT_CAP_CHECK = true, BUG_EVICT_IN_FLIGHT = false).*
}

module warm_sandbox_pool_bug_evict_in_flight {
  import warm_sandbox_pool_core(BUG_KEEP_UNTRACKED = false, BUG_OPEN_WITHOUT_CAP_CHECK = false, BUG_EVICT_IN_FLIGHT = true).*
}
