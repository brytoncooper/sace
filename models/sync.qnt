// -*- mode: Bluespec; -*-
// SACE v3 — Model 6: Careful Synchronization Verification
//
// Exhaustively verifies the 5 critical synchronization boundaries between:
//   1. Authoritative MVCC DAG (`SqliteStore` WAL)
//   2. Scoped dependency-closure slicing (`StdioAdapter::slice_closure`)
//   3. Warm compiler overlay (`tsgo` `wsDir` overlaying `workspaceRoot` with `rootDirs`)
//   4. Fail-closed compiler diagnostic handling (no silent pass on config/global errors)
//   5. Atomic one-way snapshot export (`export_git`) vs concurrent commits
//
// Designed for fast exhaustive TLC checking (< 15s) + 5 planted-bug mutation checks.

module sync_core {
  const AGENTS: Set[str]
  const CTRS: Set[str]
  const MAX_VER: int

  // Planted-bug switches (all false in `real`)
  const BUG_UNDER_SLICE: bool
  const BUG_STALE_SHADOW: bool
  const BUG_UNLOCKED_OVERLAY_RACE: bool
  const BUG_FAIL_OPEN_CONFIG: bool
  const BUG_TORN_EXPORT: bool

  type ExportState = {
    active: bool,
    pinnedSnap: str -> int,
    written: str -> int,
    doneCtrs: Set[str],
  }

  type ValState = {
    phase: str,             // "idle" | "validating"
    snap: str -> int,       // snapshot this agent is validating
    target: str,            // target container being checked
    sliceCtrs: Set[str],    // containers projected into wsDir for this check
    configErr: bool,        // simulated tsconfig/global compiler error
    brokenTarget: bool,     // whether target container has a real semantic error
  }

  // Dependency chain among containers: c3 -> c2 -> c1 (so transitive closure of c3 is {c3, c2, c1})
  pure def directDeps(c: str): Set[str] =
    if (c == "c3") Set("c2")
    else if (c == "c2") Set("c1")
    else Set()

  pure def closureOf(c: str): Set[str] =
    if (c == "c3") Set("c3", "c2", "c1")
    else if (c == "c2") Set("c2", "c1")
    else Set("c1")

  pure def sliceFor(c: str): Set[str] =
    if (BUG_UNDER_SLICE) Set(c).union(directDeps(c)) // misses 2-hop transitive dep c1 from c3!
    else closureOf(c)

  // Authoritative HEAD snapshot: container -> version
  var headSnap: str -> int
  // Base workspace on disk (may lag behind `headSnap` until exported)
  var workspaceDisk: str -> int
  // Shared warm compiler overlay (`wsDir`): container -> projected version (-1 = absent)
  var overlayDir: str -> int
  // Mutex owner of the warm overlay ("none" or agent id)
  var overlayOwner: str
  // Per-agent Phase-1 validation state
  var vals: str -> ValState
  // Ongoing one-way export state
  var exporter: ExportState

  // 1-bit observation / violation flags (keep state space tiny!)
  var tornOverlayObserved: bool
  var staleShadowObserved: bool
  var underSliceSkewObserved: bool
  var failOpenObserved: bool
  var tornExportObserved: bool
  var cleanSyncCompleted: bool

  // Effective view `tsgo` sees via `rootDirs: [wsDir, workspaceDisk]`
  pure def effectiveView(ov: str -> int, disk: str -> int, c: str): int =
    if (ov.get(c) >= 0) ov.get(c) else disk.get(c)

  action init = all {
    headSnap' = CTRS.mapBy(_ => 0),
    workspaceDisk' = CTRS.mapBy(_ => 0),
    overlayDir' = CTRS.mapBy(_ => -1),
    overlayOwner' = "none",
    vals' = AGENTS.mapBy(_ => {
      phase: "idle",
      snap: CTRS.mapBy(_ => 0),
      target: "c1",
      sliceCtrs: Set(),
      configErr: false,
      brokenTarget: false,
    }),
    exporter' = {
      active: false,
      pinnedSnap: CTRS.mapBy(_ => 0),
      written: CTRS.mapBy(_ => 0),
      doneCtrs: Set(),
    },
    tornOverlayObserved' = false,
    staleShadowObserved' = false,
    underSliceSkewObserved' = false,
    failOpenObserved' = false,
    tornExportObserved' = false,
    cleanSyncCompleted' = false,
  }

  // Concurrent atomic commit advancing HEAD on one container (SQLite WAL writer)
  action commitHead(c: str): bool = all {
    headSnap.get(c) < MAX_VER,
    headSnap' = headSnap.set(c, headSnap.get(c) + 1),
    workspaceDisk' = workspaceDisk,
    overlayDir' = overlayDir,
    overlayOwner' = overlayOwner,
    vals' = vals,
    exporter' = exporter,
    tornOverlayObserved' = tornOverlayObserved,
    staleShadowObserved' = staleShadowObserved,
    underSliceSkewObserved' = underSliceSkewObserved,
    failOpenObserved' = failOpenObserved,
    tornExportObserved' = tornExportObserved,
    cleanSyncCompleted' = cleanSyncCompleted,
  }

  // Step 1 of Phase-1 scoped validation: acquire overlay lock, project slice into wsDir,
  // and evict stale entries not in the slice.
  action beginValidate(a: str, targetCtr: str, hasCfgErr: bool, isBroken: bool): bool = {
    val st = vals.get(a)
    val sl = sliceFor(targetCtr)
    val canAcquire = if (BUG_UNLOCKED_OVERLAY_RACE) true else (overlayOwner == "none")
    val nextOverlay = CTRS.mapBy(c =>
      if (sl.contains(c)) headSnap.get(c)
      else if (BUG_STALE_SHADOW) overlayDir.get(c) // BUG: leaves stale files from prior snapshot!
      else -1
    )
    all {
      st.phase == "idle",
      canAcquire,
      overlayOwner' = a,
      overlayDir' = nextOverlay,
      vals' = vals.set(a, {
        phase: "validating",
        snap: headSnap,
        target: targetCtr,
        sliceCtrs: sl,
        configErr: hasCfgErr,
        brokenTarget: isBroken,
      }),
      headSnap' = headSnap,
      workspaceDisk' = workspaceDisk,
      exporter' = exporter,
      tornOverlayObserved' = tornOverlayObserved,
      staleShadowObserved' = staleShadowObserved,
      underSliceSkewObserved' = underSliceSkewObserved,
      failOpenObserved' = failOpenObserved,
      tornExportObserved' = tornExportObserved,
      cleanSyncCompleted' = cleanSyncCompleted,
    }
  }

  // Step 2 of Phase-1 scoped validation: `tsgo` reads effectiveView(overlayDir, workspaceDisk)
  // across the full true closure of `target`, evaluates diagnostics, and releases overlay lock.
  action finishValidate(a: str): bool = {
    val st = vals.get(a)
    val trueClosure = closureOf(st.target)
    // Did another agent mutate overlayDir under us while validating?
    val torn = st.sliceCtrs.exists(c => overlayDir.get(c) != st.snap.get(c))
    // Did a stale file outside our slice remain in overlayDir shadowing workspaceDisk with an outdated version?
    val staleShadow = CTRS.exclude(st.sliceCtrs).exists(c =>
      overlayDir.get(c) >= 0 and overlayDir.get(c) != workspaceDisk.get(c)
    )
    // Did under-slicing cause any container in trueClosure to resolve to a version != st.snap[c]?
    val sliceSkew = trueClosure.exists(c =>
      effectiveView(overlayDir, workspaceDisk, c) != st.snap.get(c)
    )
    // Fail-closed compiler rule: configErr MUST reject!
    val reportedPass =
      if (st.configErr) BUG_FAIL_OPEN_CONFIG // BUG: fails open when config error is ignored!
      else not(st.brokenTarget)
    val failOpen = st.configErr and reportedPass
    all {
      st.phase == "validating",
      vals' = vals.set(a, {
        phase: "idle",
        snap: CTRS.mapBy(_ => 0),
        target: "c1",
        sliceCtrs: Set(),
        configErr: false,
        brokenTarget: false,
      }),
      overlayOwner' = if (overlayOwner == a) "none" else overlayOwner,
      overlayDir' = overlayDir,
      headSnap' = headSnap,
      workspaceDisk' = workspaceDisk,
      exporter' = exporter,
      tornOverlayObserved' = (tornOverlayObserved or torn),
      staleShadowObserved' = (staleShadowObserved or staleShadow),
      underSliceSkewObserved' = (underSliceSkewObserved or sliceSkew),
      failOpenObserved' = (failOpenObserved or failOpen),
      tornExportObserved' = tornExportObserved,
      cleanSyncCompleted' = (cleanSyncCompleted or (not(torn) and not(staleShadow) and not(sliceSkew) and not(failOpen))),
    }
  }

  // Start atomic one-way export (pins a single snapshot before writing any files)
  action beginExport: bool = all {
    not(exporter.active),
    exporter' = {
      active: true,
      pinnedSnap: headSnap,
      written: workspaceDisk,
      doneCtrs: Set(),
    },
    headSnap' = headSnap,
    workspaceDisk' = workspaceDisk,
    overlayDir' = overlayDir,
    overlayOwner' = overlayOwner,
    vals' = vals,
    tornOverlayObserved' = tornOverlayObserved,
    staleShadowObserved' = staleShadowObserved,
    underSliceSkewObserved' = underSliceSkewObserved,
    failOpenObserved' = failOpenObserved,
    tornExportObserved' = tornExportObserved,
    cleanSyncCompleted' = cleanSyncCompleted,
  }

  // Export one container file (buggy mode re-reads `headSnap` instead of `pinnedSnap`!)
  action stepExport(c: str): bool = {
    val verToWrite = if (BUG_TORN_EXPORT) headSnap.get(c) else exporter.pinnedSnap.get(c)
    all {
      exporter.active,
      not(exporter.doneCtrs.contains(c)),
      exporter' = {
        ...exporter,
        written: exporter.written.set(c, verToWrite),
        doneCtrs: exporter.doneCtrs.union(Set(c)),
      },
      headSnap' = headSnap,
      workspaceDisk' = workspaceDisk,
      overlayDir' = overlayDir,
      overlayOwner' = overlayOwner,
      vals' = vals,
      tornOverlayObserved' = tornOverlayObserved,
      staleShadowObserved' = staleShadowObserved,
      underSliceSkewObserved' = underSliceSkewObserved,
      failOpenObserved' = failOpenObserved,
      tornExportObserved' = tornExportObserved,
      cleanSyncCompleted' = cleanSyncCompleted,
    }
  }

  // Finish export: verify exported workspace matches ONE exact snapshot (not torn across commits)
  action finishExport: bool = {
    val matchesPinned = CTRS.forall(c => exporter.written.get(c) == exporter.pinnedSnap.get(c))
    val matchesHead = CTRS.forall(c => exporter.written.get(c) == headSnap.get(c))
    val torn = not(matchesPinned) and not(matchesHead)
    all {
      exporter.active,
      exporter.doneCtrs == CTRS,
      workspaceDisk' = exporter.written,
      exporter' = {
        active: false,
        pinnedSnap: CTRS.mapBy(_ => 0),
        written: CTRS.mapBy(_ => 0),
        doneCtrs: Set(),
      },
      headSnap' = headSnap,
      overlayDir' = overlayDir,
      overlayOwner' = overlayOwner,
      vals' = vals,
      tornOverlayObserved' = tornOverlayObserved,
      staleShadowObserved' = staleShadowObserved,
      underSliceSkewObserved' = underSliceSkewObserved,
      failOpenObserved' = failOpenObserved,
      tornExportObserved' = (tornExportObserved or torn),
      cleanSyncCompleted' = cleanSyncCompleted,
    }
  }

  action step = any {
    nondet c = CTRS.oneOf()
    commitHead(c),
    nondet a = AGENTS.oneOf()
    nondet c = CTRS.oneOf()
    nondet cfg = Set(false, true).oneOf()
    nondet brk = Set(false, true).oneOf()
    beginValidate(a, c, cfg, brk),
    nondet a = AGENTS.oneOf()
    finishValidate(a),
    beginExport,
    nondet c = CTRS.oneOf()
    stepExport(c),
    finishExport,
  }

  // ── Safety Invariants ──────────────────────────────────────────────────

  val invNoTornOverlay: bool = not(tornOverlayObserved)
  val invNoStaleShadow: bool = not(staleShadowObserved)
  val invNoUnderSliceSkew: bool = not(underSliceSkewObserved)
  val invFailClosedCompiler: bool = not(failOpenObserved)
  val invNoTornExport: bool = not(tornExportObserved)

  // Every active validator holds the overlay lock when mutual exclusion is enabled
  val invOverlayMutex: bool =
    AGENTS.forall(a => vals.get(a).phase == "validating" implies overlayOwner == a)

  val invAll: bool = all {
    invNoTornOverlay,
    invNoStaleShadow,
    invNoUnderSliceSkew,
    invFailClosedCompiler,
    invNoTornExport,
    invOverlayMutex,
  }

  // Reachability observation: prove clean synchronization actually executes!
  val obsNeverCompletedCleanSync: bool = not(cleanSyncCompleted)
}

module sync_real {
  import sync_core(
    AGENTS = Set("a1", "a2"),
    CTRS = Set("c1", "c2", "c3"),
    MAX_VER = 1,
    BUG_UNDER_SLICE = false,
    BUG_STALE_SHADOW = false,
    BUG_UNLOCKED_OVERLAY_RACE = false,
    BUG_FAIL_OPEN_CONFIG = false,
    BUG_TORN_EXPORT = false,
  ).*
}

module sync_bug_under_slice {
  import sync_core(
    AGENTS = Set("a1"),
    CTRS = Set("c1", "c2", "c3"),
    MAX_VER = 1,
    BUG_UNDER_SLICE = true,
    BUG_STALE_SHADOW = false,
    BUG_UNLOCKED_OVERLAY_RACE = false,
    BUG_FAIL_OPEN_CONFIG = false,
    BUG_TORN_EXPORT = false,
  ).*
}

module sync_bug_stale_shadow {
  import sync_core(
    AGENTS = Set("a1"),
    CTRS = Set("c1", "c2", "c3"),
    MAX_VER = 1,
    BUG_UNDER_SLICE = false,
    BUG_STALE_SHADOW = true,
    BUG_UNLOCKED_OVERLAY_RACE = false,
    BUG_FAIL_OPEN_CONFIG = false,
    BUG_TORN_EXPORT = false,
  ).*
}

module sync_bug_unlocked_race {
  import sync_core(
    AGENTS = Set("a1", "a2"),
    CTRS = Set("c1", "c2", "c3"),
    MAX_VER = 1,
    BUG_UNDER_SLICE = false,
    BUG_STALE_SHADOW = false,
    BUG_UNLOCKED_OVERLAY_RACE = true,
    BUG_FAIL_OPEN_CONFIG = false,
    BUG_TORN_EXPORT = false,
  ).*
}

module sync_bug_fail_open {
  import sync_core(
    AGENTS = Set("a1"),
    CTRS = Set("c1", "c2", "c3"),
    MAX_VER = 1,
    BUG_UNDER_SLICE = false,
    BUG_STALE_SHADOW = false,
    BUG_UNLOCKED_OVERLAY_RACE = false,
    BUG_FAIL_OPEN_CONFIG = true,
    BUG_TORN_EXPORT = false,
  ).*
}

module sync_bug_torn_export {
  import sync_core(
    AGENTS = Set("a1"),
    CTRS = Set("c1", "c2", "c3"),
    MAX_VER = 1,
    BUG_UNDER_SLICE = false,
    BUG_STALE_SHADOW = false,
    BUG_UNLOCKED_OVERLAY_RACE = false,
    BUG_FAIL_OPEN_CONFIG = false,
    BUG_TORN_EXPORT = true,
  ).*
}


// Partial Git import: an edited consumer may depend on a producer outside the batch.
// Unedited sources retain their original refs, so their resolution inputs stay stable here.
module partial_link_core {
  const SKIP_CHILD_LINK: bool
  const KEEP_DELETED_TARGETS: bool

  pure val sources = Set("py:a", "ts:a")
  pure val targets = Set("py:b", "ts:b")
  pure val nativeTarget = Map("py:a" -> "py:b", "ts:a" -> "ts:b")

  // A selected target models an import statement. An absent target produces an unresolved ref.
  pure def link(imports: Set[str], visible: Set[str]): str -> str =
    sources.mapBy(src =>
      if (not(imports.contains(src))) "none"
      else if (visible.contains(nativeTarget.get(src))) nativeTarget.get(src)
      else "unresolved"
    )

  var targetTree: Set[str]
  var imports: Set[str]
  var refs: str -> str
  var synced: bool

  action init = {
    nondet available = targets.powerset().oneOf()
    nondet before = sources.powerset().oneOf()
    all {
      targetTree' = available,
      imports' = before,
      refs' = link(before, available),
      synced' = false,
    }
  }

  action step = {
    nondet edited = sources.powerset().oneOf()
    nondet replacement = sources.powerset().oneOf()
    nondet nextTree = targets.powerset().oneOf()
    val nextImports = imports.exclude(edited).union(replacement.intersect(edited))
    val added = nextTree.exclude(targetTree)
    val deleted = targetTree.exclude(nextTree)
    val context = if (KEEP_DELETED_TARGETS) targetTree else targetTree.exclude(deleted)
    val linked = link(nextImports, if (SKIP_CHILD_LINK) added else context.union(added))
    all {
      // A source left out of the batch keeps its refs, so its imports must still resolve
      // the same way. A producer change can affect any consumer included in the batch.
      imports.exclude(edited).forall(src =>
        targetTree.contains(nativeTarget.get(src)) == nextTree.contains(nativeTarget.get(src))
      ),
      targetTree' = nextTree,
      imports' = nextImports,
      refs' = sources.mapBy(src => if (edited.contains(src)) linked.get(src) else refs.get(src)),
      synced' = true,
    }
  }

  val invPartialLinksMatchFullImport = synced implies refs == link(imports, targetTree)
}

module partial_link_real {
  import partial_link_core(SKIP_CHILD_LINK = false, KEEP_DELETED_TARGETS = false).*
}

module partial_link_bug_skip_child {
  import partial_link_core(SKIP_CHILD_LINK = true, KEEP_DELETED_TARGETS = false).*
}

module partial_link_bug_stale_context {
  import partial_link_core(SKIP_CHILD_LINK = false, KEEP_DELETED_TARGETS = true).*
}

// Partial Git sync may receive a hash collision or an adapter may skip a modified path.
module sync_ownership_core {
  const ACCEPT_COLLISION: bool
  const DROP_SKIPPED: bool

  var owner: str
  var lostRetainedOwner: bool

  action init = all {
    owner' = "folder/file",
    lostRetainedOwner' = false,
  }

  action step = {
    nondet incoming = Set("none", "folder/file", "folder_file").oneOf()
    nondet deleted = Set(true, false).oneOf()
    val accept = ACCEPT_COLLISION or incoming == "none" or owner == "none" or
      incoming == owner or deleted
    val nextOwner =
      if (not(accept)) owner
      else if (incoming != "none") incoming
      else if (deleted or DROP_SKIPPED) "none"
      else owner
    all {
      owner' = nextOwner,
      lostRetainedOwner' = (lostRetainedOwner or
        (owner != "none" and not(deleted) and owner != nextOwner)),
    }
  }

  val invRetainedOwner = not(lostRetainedOwner)
}

module sync_ownership_real {
  import sync_ownership_core(ACCEPT_COLLISION = false, DROP_SKIPPED = false).*
}

module sync_ownership_bug_accept_collision {
  import sync_ownership_core(ACCEPT_COLLISION = true, DROP_SKIPPED = false).*
}

module sync_ownership_bug_drop_skipped {
  import sync_ownership_core(ACCEPT_COLLISION = false, DROP_SKIPPED = true).*
}
