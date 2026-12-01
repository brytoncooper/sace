// -*- mode: Bluespec; -*-

/// SACE server scheduler: 3-lane scheduling, weighted RAM admission control (`MemoryBudget`)
/// and per-slot worker isolation (issues #98 and #101).
///
/// Every request is routed to exactly one lane:
///
///   FastAst : in-process AST reads / `stage_batch` edits. Weight 0, its own dedicated lane;
///             it NEVER waits on the `Compile` / `Test` lanes or on the `MemoryBudget`.
///   Compile : `validate_scoped`. Acquires an exclusive isolated worker slot `0..N_SLOTS-1`
///             (its own scratch dir + `.sace.lock`) AND reserves `W_COMPILE` from the budget.
///   Test    : `run_tests`. Reserves `W_TEST_LIGHT` or `W_TEST_HEAVY` from the budget; when the
///             budget cannot cover it the request is refused with `429 Retry-After` at once,
///             nothing is admitted and nothing is reserved.
///
/// A heavy job ends by finishing, timing out, or being cancelled / panicking. All three run the
/// same RAII drop guard, which hands back the job's exact weight and its worker slot.
///
/// Invariants (all exhaustive via TLC):
///   invMemBounded        : `memUsed <= MAX_MEM_BUDGET`, and `memUsed` equals the summed weight
///                          of the active jobs exactly (no drift, no leaked permits).
///   invSlotExclusive     : no two active `Compile` jobs share a worker slot, every active
///                          `Compile` job holds its slot, and every held slot belongs to the
///                          active `Compile` job recorded on it (no leaked slots).
///   invNoFastHolBlocking : when `Compile` and `Test` are 100% saturated (budget full and every
///                          slot busy), the `FastAst` admission guard still passes.
///   invCleanIdle         : with no active heavy job, `memUsed == 0` and every slot is free.
///
/// Planted bugs (each must be a TLC `[violation]`):
///   unbounded_test_ram    : `Test` admitted by job count, not by budget (the 21 GB OOM).
///   leak_permit_on_cancel : cancel / panic drops the job without returning its weight.
///   shared_slot           : `Compile` takes a slot without checking it is free (the shared
///                           `.sace.lock`).
///   shared_pool_hol       : `FastAst` needs a free `Compile` slot (the 12-minute
///                           `stage_batch` stall).
module server_scheduler_lanes {

  const JOBS: Set[str]            // heavy (Compile / Test) request ids; reused after release
  const N_SLOTS: int              // isolated Compile worker slots
  const MAX_MEM_BUDGET: int       // `MemoryBudget` capacity (weight units)
  const W_COMPILE: int
  const W_TEST_LIGHT: int
  const W_TEST_HEAVY: int
  const MAX_TESTS_BY_COUNT: int   // the count cap the `unbounded_test_ram` bug admits by
  const MAX_FAST: int             // model bound on concurrent FastAst requests (not a lane cap)
  const BUG: str                  // "none" for the real scheduler

  pure val SLOTS = 0.to(N_SLOTS - 1)
  pure val NO_SLOT = -1
  pure val FREE = ""
  pure val TEST_WEIGHTS = Set(W_TEST_LIGHT, W_TEST_HEAVY)
  pure val LANES = Set("compile", "test")

  type Job = { st: str, lane: str, w: int, slot: int }

  pure val IDLE_JOB: Job = { st: "idle", lane: "", w: 0, slot: NO_SLOT }

  // ── State ────────────────────────────────────────────────────────────────

  var jobs: str -> Job            // heavy job table
  var memUsed: int                // `MemoryBudget` units currently reserved
  var slotHeld: int -> str        // worker slot -> owning job ("" = free)
  var fastActive: int             // in-flight FastAst requests (weight 0)
  var sawCancel: bool             // ghost: some job was cancelled / panicked
  var sawTimeout: bool            // ghost: some job timed out
  var lastEvent: str              // ghost: the last step (reachability witnesses)

  // ── Derived views ───────────────────────────────────────────────────────

  val activeJobs = JOBS.filter(j => jobs.get(j).st == "active")
  val activeCompile = activeJobs.filter(j => jobs.get(j).lane == "compile")
  val activeTests = activeJobs.filter(j => jobs.get(j).lane == "test")
  val activeWeight = activeJobs.fold(0, (acc, j) => acc + jobs.get(j).w)
  val freeSlots = SLOTS.filter(s => slotHeld.get(s) == FREE)
  val saturated = memUsed == MAX_MEM_BUDGET and freeSlots == Set()

  // ── Admission guards (the actions below and the invariants share them) ──

  /// FastAst runs on its own lane: it depends on no heavy-lane resource.
  val fastLaneReady = if (BUG == "shared_pool_hol") freeSlots != Set() else true

  val compileAdmissible =
    memUsed + W_COMPILE <= MAX_MEM_BUDGET and (BUG == "shared_slot" or freeSlots != Set())

  def compileSlotOk(s: int): bool = BUG == "shared_slot" or slotHeld.get(s) == FREE

  def testAdmissible(w: int): bool =
    if (BUG == "unbounded_test_ram") activeTests.size() < MAX_TESTS_BY_COUNT
    else memUsed + w <= MAX_MEM_BUDGET

  action init = all {
    jobs' = JOBS.mapBy(_ => IDLE_JOB),
    memUsed' = 0,
    slotHeld' = SLOTS.mapBy(_ => FREE),
    fastActive' = 0,
    sawCancel' = false,
    sawTimeout' = false,
    lastEvent' = "init",
  }

  // ── FastAst lane ────────────────────────────────────────────────────────

  /// Weight 0, in-process: never touches the budget or the worker slots.
  action admitFast = all {
    fastActive < MAX_FAST,
    fastLaneReady,
    jobs' = jobs, memUsed' = memUsed, slotHeld' = slotHeld,
    fastActive' = fastActive + 1,
    sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "admitFast",
  }

  action finishFast = all {
    fastActive > 0,
    jobs' = jobs, memUsed' = memUsed, slotHeld' = slotHeld,
    fastActive' = fastActive - 1,
    sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "finishFast",
  }

  // ── Compile / Test lanes ────────────────────────────────────────────────

  /// `validate_scoped`: exclusive worker slot `s` AND `W_COMPILE` reserved, atomically.
  action admitCompile(j: str, s: int): bool = all {
    jobs.get(j).st == "idle",
    compileAdmissible,
    compileSlotOk(s),
    jobs' = jobs.set(j, { st: "active", lane: "compile", w: W_COMPILE, slot: s }),
    memUsed' = memUsed + W_COMPILE,
    slotHeld' = slotHeld.set(s, j),
    fastActive' = fastActive,
    sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "admitCompile",
  }

  /// `run_tests`: reserves its weight (no worker slot).
  action admitTest(j: str, w: int): bool = all {
    jobs.get(j).st == "idle",
    testAdmissible(w),
    jobs' = jobs.set(j, { st: "active", lane: "test", w: w, slot: NO_SLOT }),
    memUsed' = memUsed + w,
    slotHeld' = slotHeld,
    fastActive' = fastActive,
    sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "admitTest",
  }

  /// `429 Retry-After`, immediately: exactly when the matching admit is not enabled. Nothing is
  /// admitted, reserved or queued.
  action rejectOverBudget429(j: str, lane: str, w: int): bool = all {
    jobs.get(j).st == "idle",
    if (lane == "test") not(testAdmissible(w)) else not(compileAdmissible),
    jobs' = jobs, memUsed' = memUsed, slotHeld' = slotHeld,
    fastActive' = fastActive,
    sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = if (lane == "test") "reject429Test" else "reject429Compile",
  }

  /// The ONE release path (RAII drop guard) shared by finish, timeout and cancel / panic:
  /// returns the job's exact weight and its worker slot.
  /// `how` is "finish" | "timeout" | "cancel" (cancel also covers a worker panic).
  action release(j: str, how: str): bool = {
    val job = jobs.get(j)
    val leakWeight = how == "cancel" and BUG == "leak_permit_on_cancel"
    all {
      job.st == "active",
      jobs' = jobs.set(j, IDLE_JOB),
      memUsed' = if (leakWeight) memUsed else memUsed - job.w,
      slotHeld' = if (job.lane == "compile") slotHeld.set(job.slot, FREE) else slotHeld,
      fastActive' = fastActive,
      sawCancel' = (sawCancel or how == "cancel"),
      sawTimeout' = (sawTimeout or how == "timeout"),
      lastEvent' = how,
    }
  }

  action finishJob(j: str): bool = release(j, "finish")

  action timeoutJob(j: str): bool = release(j, "timeout")

  action cancelOrPanicJob(j: str): bool = release(j, "cancel")

  action step = {
    nondet j = JOBS.oneOf()
    nondet s = SLOTS.oneOf()
    nondet w = TEST_WEIGHTS.oneOf()
    nondet lane = LANES.oneOf()
    any {
      admitFast,
      finishFast,
      admitCompile(j, s),
      admitTest(j, w),
      rejectOverBudget429(j, lane, w),
      finishJob(j),
      timeoutJob(j),
      cancelOrPanicJob(j),
    }
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invMemBounded = all {
    memUsed <= MAX_MEM_BUDGET,
    memUsed == activeWeight,
    activeCompile.forall(j => jobs.get(j).w == W_COMPILE),
    activeTests.forall(j => TEST_WEIGHTS.contains(jobs.get(j).w)),
  }

  val invSlotExclusive = all {
    activeCompile.forall(a => activeCompile.forall(b =>
      a != b implies jobs.get(a).slot != jobs.get(b).slot)),
    activeCompile.forall(a => SLOTS.contains(jobs.get(a).slot)
      and slotHeld.get(jobs.get(a).slot) == a),
    SLOTS.forall(s => slotHeld.get(s) != FREE implies
      (activeCompile.contains(slotHeld.get(s)) and jobs.get(slotHeld.get(s)).slot == s)),
  }

  val invNoFastHolBlocking = saturated implies fastLaneReady

  val invCleanIdle = activeJobs == Set() implies (memUsed == 0 and freeSlots == SLOTS)

  val invAll = all { invMemBounded, invSlotExclusive, invNoFastHolBlocking, invCleanIdle }

  // ── Reachability witnesses ──────────────────────────────────────────────

  val obsFastDuringFullMem = lastEvent == "admitFast" and saturated
  val obsReject429 = lastEvent == "reject429Test"
  val obsRecoverAfterCancelTimeout = sawCancel and sawTimeout and saturated
  val obsAllSlotsUsedInParallel = activeCompile.size() == N_SLOTS and freeSlots == Set()
}

module ssl_real {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2, MAX_FAST = 2,
    BUG = "none").*
}

module ssl_bug_unbounded_test_ram {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2, MAX_FAST = 2,
    BUG = "unbounded_test_ram").*
}

module ssl_bug_leak_permit_on_cancel {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2, MAX_FAST = 2,
    BUG = "leak_permit_on_cancel").*
}

module ssl_bug_shared_slot {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2, MAX_FAST = 2,
    BUG = "shared_slot").*
}

module ssl_bug_shared_pool_hol {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2, MAX_FAST = 2,
    BUG = "shared_pool_hol").*
}
