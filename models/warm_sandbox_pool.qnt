// -*- mode: Bluespec; -*-
// Issue #216: Cargo, named suites, and non-Cargo commands share one sandbox pool.
// File value 0 means absent. The three paths represent an edited tracked file,
// a deleted tracked file, and an untracked artifact. Manifests record the last
// projection; tests mutate the actual sandbox files without changing the manifest.

module warm_sandbox_pool_core {
  const BUG_KEEP_UNTRACKED: bool

  pure val RUNS: Set[str] = Set("cargo", "named-suite", "non-cargo")
  pure val SLOTS: Set[int] = Set(0, 1)
  pure val PATHS: Set[str] = Set("source", "obsolete", "artifact")
  pure val ABSENT: int = 0
  pure val TEST_BYTES: int = 3

  type Files = str -> int
  type Run = { phase: str, slot: int }
  type Slot = { free: bool, dirty: bool, manifest: Files, files: Files }

  pure val REPO_ROOT: Files = Map("source" -> 1, "obsolete" -> 1, "artifact" -> 0)
  pure val PATCHES: str -> Files = Map(
    "cargo" -> Map(),
    "named-suite" -> Map("source" -> 2, "obsolete" -> 0),
    "non-cargo" -> Map("source" -> 2)
  )
  pure val EMPTY: Files = PATHS.mapBy(_ => ABSENT)
  pure val COLD: Slot = { free: true, dirty: false, manifest: EMPTY, files: EMPTY }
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

  action init = all {
    runs' = RUNS.mapBy(_ => IDLE),
    slots' = SLOTS.mapBy(_ => COLD),
    repoRoot' = REPO_ROOT,
    lastAbortSlot' = -1,
  }

  action update(runner: str, nextRun: Run, slot: int, nextSlot: Slot, aborted: bool): bool = all {
    runs' = runs.set(runner, nextRun),
    slots' = slots.set(slot, nextSlot),
    repoRoot' = repoRoot,
    lastAbortSlot' = if (aborted) slot else -1,
  }

  action checkout(runner: str, index: int): bool = {
    val slot = slots.get(index)
    all {
      runs.get(runner).phase == "idle",
      slot.free,
      update(runner, { phase: "preparing", slot: index }, index, { ...slot, free: false }, false),
    }
  }

  // The started phase captures the contents at test entry before the first write.
  action start(runner: str, index: int): bool = {
    val lease = runs.get(runner)
    val slot = slots.get(index)
    val desired = projected(runner)
    all {
      lease.phase == "preparing",
      lease.slot == index,
      update(runner, { ...lease, phase: "started" }, index,
        { ...slot, dirty: false, manifest: desired, files: resetFiles(slot, desired) }, false),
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
    }
  }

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
    invSlotMutualExclusion,
    invCleanResetBeforeRun,
    invRepoRootUntouched,
    invNoSlotLeakOnAbort,
  }

  val obsConcurrentKinds: bool =
    runs.get("cargo").phase == "started" and runs.get("non-cargo").phase == "started"

  val obsAbortReturnsDirtyFiles: bool = SLOTS.exists(index =>
    lastAbortSlot == index and slots.get(index).files.get("artifact") == TEST_BYTES)
}

module warm_sandbox_pool_real {
  import warm_sandbox_pool_core(BUG_KEEP_UNTRACKED = false).*
}

module warm_sandbox_pool_bug_keep_untracked {
  import warm_sandbox_pool_core(BUG_KEEP_UNTRACKED = true).*
}
