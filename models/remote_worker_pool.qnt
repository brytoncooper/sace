// -*- mode: Bluespec; -*-

/// SACE Model 20: Self-healing supervised sidecars & a stateless remote compiler / test worker
/// pool (issues #98, #100, #102; adapter sidecars, `validate_scoped`, remote workers).
///
/// The server dispatches adapter jobs to a pool of worker SLOTS. A slot is either a local
/// supervised sidecar process (stdio pipe) or a remote worker node (network). Each slot has a
/// lifecycle state, a `generation` epoch (bumped on every respawn) and an ISOLATED private scratch
/// directory in which exactly one snapshot overlay is materialized per job. Every step is its own
/// action so TLC explores every interleaving of dispatch, execution, faults and recovery:
///
///   assignJob            : a Pending job is dispatched to a Healthy slot; the slot's scratch is
///                          wiped and the job's snapshot overlay is materialized cleanly; the job
///                          records (slot, generation) it was sent to.
///   workerExecute        : the worker runs the job against its scratch and emits a reply tagged
///                          (slot, generation, job, verdict). `Extract` (pure, idempotent AST
///                          extraction) answers `Done`; `Validate` (`validate_scoped`, soundness /
///                          security critical) answers `Pass` / `Fail`.
///   workerCrashOrOom     : a Healthy or Busy worker dies (crash, OOM-kill, timeout-kill,
///                          network partition). The supervisor sees `BrokenPipe` / EOF; replies
///                          already in flight may still arrive later. Scratch bytes survive on
///                          disk.
///   staleReplyFromOldGen : a delayed pipe / network reply from an OLDER generation of the slot
///                          finally arrives (after the slot was respawned and re-dispatched).
///   respawnWorker        : the supervisor restarts a Dead slot as a FRESH generation with a
///                          clean, empty scratch (`Respawning`), then `workerReady` -> Healthy.
///   reassignOrFailClosed : a Running job whose (slot, generation) is no longer Busy on it (broken
///                          pipe) is re-queued while it has tries left, else it FAILS CLOSED
///                          (`Error`, never `Pass`).
///
/// The supervisor accepts a reply only when its (slot, generation, job) tag matches the slot's
/// CURRENT generation and in-flight job; everything else is dropped.
///
/// Invariants (all exhaustive via TLC):
///   invFailClosedValidation        : a `Validate` job on an invalid snapshot never gets `Pass`,
///                                    whatever crashes / OOMs / respawns / stale replies happen.
///   invNoCrossSnapshotContamination: a Busy worker's scratch holds exactly its job's snapshot
///                                    overlay (no leftover bytes from an earlier job or a crashed
///                                    generation), so every emitted verdict is the ground truth.
///   invNoPermanentWedge            : every Dead worker satisfies the exact guard of
///                                    `respawnWorker` (it can always go Respawning -> Healthy
///                                    with a fresh generation; no permanent `Broken pipe`), and a
///                                    Respawning worker starts from a clean scratch.
///   invStaleGenRejected            : every accepted reply carried the slot's current generation.
///
/// Instances: `rwp_real` (mixed Extract / Validate jobs, one fault) and `rwp_real_exhaust` (two
/// faults, so retries run out and a job must fail closed with `Error`) must hold `invAll`.
/// Planted bugs (each must be a TLC violation):
///   rwp_bug_no_respawn         -> invNoPermanentWedge             (today's permanent Broken pipe)
///   rwp_bug_fail_open_on_crash -> invFailClosedValidation         (EOF read as empty diagnostics)
///   rwp_bug_accept_stale_gen   -> invFailClosedValidation, invStaleGenRejected
///   rwp_bug_dirty_scratch      -> invNoCrossSnapshotContamination (scratch reused without wipe)
module remote_worker_pool {

  const SLOTS: Set[int]           // worker slots (local supervised sidecars or remote nodes)
  const JOB_KIND: int -> str      // job id -> "Extract" | "Validate"
  const JOB_SNAP: int -> int      // job id -> snapshot id it runs against (ids >= 1, 0 = none)
  const VALID_SNAPS: Set[int]     // ground truth: snapshots `validate_scoped` must accept
  const MAX_CRASHES: int          // fault budget (crash / OOM / partition); respawns are unbounded
  const MAX_TRIES: int            // dispatch attempts per job before it fails closed
  const BUG: str                  // "none" for the real protocol

  type Worker = {
    st: str,              // "Healthy" | "Busy" | "Dead" | "Respawning"
    job: int,             // in-flight job (0 = none)
    gen: int,             // generation epoch, bumped on every respawn
    scratchSnap: int,     // snapshot overlay materialized for the current job (0 = empty)
    leftover: Set[int],   // bytes of earlier overlays still in the private scratch dir
    replied: bool,        // the current job's reply was already emitted
    supervised: bool,     // a supervisor owns the child and will respawn it
  }
  type Job = { st: str, slot: int, gen: int, tries: int }  // "Pending" | "Running" | verdict
  type Reply = { slot: int, gen: int, job: int, verdict: str }

  // ── State ────────────────────────────────────────────────────────────────

  var workers: int -> Worker
  var jobs: int -> Job
  var replies: Set[Reply]         // replies in flight on pipes / the network
  var crashes: int
  var accepts: Set[(int, int)]    // ghost: (reply gen, slot gen) of every accept whose gens differ
  var lastEvent: str              // ghost: witness events only

  val JOBS = JOB_KIND.keys()

  pure def snapValid(s: int): bool = VALID_SNAPS.contains(s)

  /// The only correct answer for job `j` (computed on its exact clean overlay).
  pure def truth(j: int): str =
    if (JOB_KIND.get(j) == "Extract") "Done"
    else if (snapValid(JOB_SNAP.get(j))) "Pass"
    else "Fail"

  /// Guard of `respawnWorker`, shared with `invNoPermanentWedge`.
  pure def canRespawn(w: Worker): bool = w.st == "Dead" and w.supervised

  pure def busyOn(w: Worker, j: int, g: int): bool = w.st == "Busy" and w.job == j and w.gen == g

  pure val WORKER0: Worker = {
    st: "Healthy", job: 0, gen: 0, scratchSnap: 0, leftover: Set(), replied: false,
    supervised: true,
  }
  pure val JOB0: Job = { st: "Pending", slot: 0, gen: 0, tries: 0 }

  action init = all {
    workers' = SLOTS.mapBy(_ => WORKER0),
    jobs' = JOBS.mapBy(_ => JOB0),
    replies' = Set(),
    crashes' = 0,
    accepts' = Set(),
    lastEvent' = "init",
  }

  // ── Dispatch & execution ────────────────────────────────────────────────

  /// Dispatch a Pending job to a Healthy slot: wipe the private scratch, materialize exactly the
  /// job's snapshot overlay, and remember (slot, generation) the job was sent to.
  action assignJob(j: int, s: int): bool = {
    val w = workers.get(s)
    val job = jobs.get(j)
    all {
      job.st == "Pending",
      job.tries < MAX_TRIES,
      w.st == "Healthy",
      workers' = workers.set(s, { ...w, st: "Busy", job: j, scratchSnap: JOB_SNAP.get(j),
        // Planted bug: reuse the scratch dir without wiping it (the previous overlay's bytes stay).
        leftover: if (BUG == "dirty_scratch") w.leftover.union(Set(w.scratchSnap)).exclude(Set(0))
                  else Set(),
        replied: false }),
      jobs' = jobs.set(j, { st: "Running", slot: s, gen: w.gen, tries: job.tries + 1 }),
      replies' = replies, crashes' = crashes, accepts' = accepts, lastEvent' = lastEvent,
    }
  }

  /// The worker runs its job against its scratch and emits a reply tagged with its generation.
  /// Leftover overlay bytes (stale build artifacts of a passing snapshot) can mask errors.
  action workerExecute(s: int): bool = {
    val w = workers.get(s)
    val verdict =
      if (JOB_KIND.get(w.job) == "Extract") "Done"
      else if (snapValid(w.scratchSnap) or w.leftover.exists(x => snapValid(x))) "Pass"
      else "Fail"
    all {
      w.st == "Busy",
      not(w.replied),
      workers' = workers.set(s, { ...w, replied: true }),
      jobs' = jobs,
      replies' = replies.union(Set({ slot: s, gen: w.gen, job: w.job, verdict: verdict })),
      crashes' = crashes, accepts' = accepts, lastEvent' = lastEvent,
    }
  }

  /// The supervisor reads one reply off a pipe / socket.
  action receiveReply(r: Reply): bool = {
    val w = workers.get(r.slot)
    val fresh = busyOn(w, r.job, r.gen) and jobs.get(r.job).st == "Running"
      and jobs.get(r.job).slot == r.slot and jobs.get(r.job).gen == r.gen
    // Planted bug: match the reply to whatever the slot is running NOW (no generation / job tag
    // check), so a delayed reply from a crashed generation answers the new job.
    val bugAccept = BUG == "accept_stale_gen" and w.st == "Busy"
      and jobs.get(w.job).st == "Running"
    val target = if (fresh) r.job else w.job
    all {
      replies.contains(r),
      replies' = replies.exclude(Set(r)),
      crashes' = crashes,
      if (fresh or bugAccept) all {
        jobs' = jobs.set(target, { ...jobs.get(target), st: r.verdict }),
        // The overlay's bytes stay in the private scratch dir until the next wipe.
        workers' = workers.set(r.slot, { ...w, st: "Healthy", job: 0, replied: false }),
        // Every acceptance path records a generation mismatch (kept sparse: matches add nothing).
        accepts' = if (r.gen != w.gen) accepts.union(Set((r.gen, w.gen))) else accepts,
        lastEvent' = lastEvent,
      } else all {
        // Tag mismatch (older generation, or the slot moved on): dropped.
        jobs' = jobs, workers' = workers, accepts' = accepts,
        lastEvent' = if (r.gen != w.gen) "staleReplyIgnored" else lastEvent,
      },
    }
  }

  /// A reply from the slot's current generation arrives.
  action deliverReply = {
    nondet r = replies.oneOf()
    all {
      r.gen == workers.get(r.slot).gen,
      receiveReply(r),
    }
  }

  /// A delayed pipe / network reply from an older (crashed) generation of `s` arrives.
  action staleReplyFromOldGen(s: int, oldGen: int): bool = {
    nondet r = replies.filter(x => x.slot == s and x.gen == oldGen).oneOf()
    all {
      oldGen < workers.get(s).gen,
      receiveReply(r),
    }
  }

  // ── Faults & recovery ───────────────────────────────────────────────────

  /// Crash / OOM-kill / timeout-kill / partition of a Healthy or Busy worker: the supervisor
  /// sees `BrokenPipe` / EOF. Replies already in flight stay in flight; scratch bytes stay on disk.
  action workerCrashOrOom(s: int): bool = {
    val w = workers.get(s)
    all {
      crashes < MAX_CRASHES,
      w.st == "Healthy" or w.st == "Busy",
      // The dead child's scratch bytes (`scratchSnap`, `leftover`) stay on disk.
      workers' = workers.set(s, { ...w, st: "Dead", job: 0, replied: false,
        // Planted bug: today's one-shot sidecar -- nobody owns the dead child, so the server
        // keeps writing into the same broken pipe forever.
        supervised: BUG != "no_respawn" }),
      jobs' = jobs, replies' = replies, crashes' = crashes + 1, accepts' = accepts,
      lastEvent' = lastEvent,
    }
  }

  /// The supervisor restarts a Dead slot as a fresh generation with a clean, empty scratch.
  action respawnWorker(s: int): bool = {
    val w = workers.get(s)
    all {
      canRespawn(w),
      workers' = workers.set(s, { ...w, st: "Respawning", job: 0, gen: w.gen + 1,
        scratchSnap: 0,
        // Planted bug (dirty_scratch): the new generation inherits the crashed one's bytes.
        leftover: if (BUG == "dirty_scratch") w.leftover.union(Set(w.scratchSnap)).exclude(Set(0))
                  else Set(),
        replied: false }),
      jobs' = jobs, replies' = replies, crashes' = crashes, accepts' = accepts,
      lastEvent' = lastEvent,
    }
  }

  /// The fresh generation finished its handshake.
  action workerReady(s: int): bool = {
    val w = workers.get(s)
    all {
      w.st == "Respawning",
      workers' = workers.set(s, { ...w, st: "Healthy" }),
      jobs' = jobs, replies' = replies, crashes' = crashes, accepts' = accepts,
      lastEvent' = lastEvent,
    }
  }

  /// A Running job whose (slot, generation) is no longer Busy on it lost its pipe: re-queue it
  /// while it has tries left, else fail closed. Never synthesize a verdict from an EOF.
  action reassignOrFailClosed(j: int): bool = {
    val job = jobs.get(j)
    all {
      job.st == "Running",
      not(busyOn(workers.get(job.slot), j, job.gen)),
      jobs' = jobs.set(j,
        // Planted bug: an EOF / broken pipe on `validate_scoped` parses as "no diagnostics".
        if (BUG == "fail_open_on_crash" and JOB_KIND.get(j) == "Validate") { ...job, st: "Pass" }
        else if (job.tries < MAX_TRIES) { ...job, st: "Pending" }
        else { ...job, st: "Error" }),
      workers' = workers, replies' = replies, crashes' = crashes, accepts' = accepts,
      lastEvent' = lastEvent,
    }
  }

  action step = {
    nondet s = SLOTS.oneOf()
    nondet j = JOBS.oneOf()
    nondet g = 0.to(MAX_CRASHES).oneOf()
    any {
      assignJob(j, s),
      workerExecute(s),
      deliverReply,
      staleReplyFromOldGen(s, g),
      workerCrashOrOom(s),
      respawnWorker(s),
      workerReady(s),
      reassignOrFailClosed(j),
    }
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invFailClosedValidation = JOBS.forall(j =>
    (JOB_KIND.get(j) == "Validate" and not(snapValid(JOB_SNAP.get(j))))
      implies jobs.get(j).st != "Pass")

  val invNoCrossSnapshotContamination = all {
    SLOTS.forall(s => {
      val w = workers.get(s)
      w.st == "Busy" implies (w.scratchSnap == JOB_SNAP.get(w.job) and w.leftover == Set())
    }),
    replies.forall(r => r.verdict == truth(r.job)),
  }

  val invNoPermanentWedge = SLOTS.forall(s => {
    val w = workers.get(s)
    all {
      w.st == "Dead" implies canRespawn(w),
      w.st == "Respawning" implies (w.gen > 0 and w.scratchSnap == 0 and w.leftover == Set()),
    }
  })

  val invStaleGenRejected = accepts == Set()

  val invAll = all {
    invFailClosedValidation, invNoCrossSnapshotContamination, invNoPermanentWedge,
    invStaleGenRejected,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  /// A valid `Validate` job lost its worker mid-run, was re-dispatched to a respawned generation
  /// and passed there.
  val obsCrashThenRespawnThenPass = JOBS.exists(j => {
    val job = jobs.get(j)
    job.st == "Pass" and job.tries >= 2 and job.gen > 0
  })

  /// An invalid `Validate` job lost its worker at least once and still ended `Fail` / `Error`.
  val obsInvalidFailsClosedAfterCrash = JOBS.exists(j => {
    val job = jobs.get(j)
    JOB_KIND.get(j) == "Validate" and not(snapValid(JOB_SNAP.get(j))) and job.tries >= 2
      and (job.st == "Fail" or job.st == "Error")
  })

  val obsStaleReplyIgnored = lastEvent == "staleReplyIgnored"
}


/// Mixed pool: two slots, a valid and an invalid `Validate` job plus an `Extract` job, one fault.
module rwp_real {
  import remote_worker_pool(SLOTS = Set(1, 2),
    JOB_KIND = Map(1 -> "Validate", 2 -> "Validate", 3 -> "Extract"),
    JOB_SNAP = Map(1 -> 1, 2 -> 2, 3 -> 2), VALID_SNAPS = Set(1),
    MAX_CRASHES = 1, MAX_TRIES = 2, BUG = "none").*
}

/// Retry exhaustion: two faults, so a job can burn every try and must fail closed (`Error`).
module rwp_real_exhaust {
  import remote_worker_pool(SLOTS = Set(1, 2),
    JOB_KIND = Map(1 -> "Validate", 2 -> "Validate"),
    JOB_SNAP = Map(1 -> 1, 2 -> 2), VALID_SNAPS = Set(1),
    MAX_CRASHES = 2, MAX_TRIES = 2, BUG = "none").*
}

module rwp_bug_no_respawn {
  import remote_worker_pool(SLOTS = Set(1, 2),
    JOB_KIND = Map(1 -> "Validate", 2 -> "Validate", 3 -> "Extract"),
    JOB_SNAP = Map(1 -> 1, 2 -> 2, 3 -> 2), VALID_SNAPS = Set(1),
    MAX_CRASHES = 1, MAX_TRIES = 2, BUG = "no_respawn").*
}

module rwp_bug_fail_open_on_crash {
  import remote_worker_pool(SLOTS = Set(1, 2),
    JOB_KIND = Map(1 -> "Validate", 2 -> "Validate", 3 -> "Extract"),
    JOB_SNAP = Map(1 -> 1, 2 -> 2, 3 -> 2), VALID_SNAPS = Set(1),
    MAX_CRASHES = 1, MAX_TRIES = 2, BUG = "fail_open_on_crash").*
}

module rwp_bug_accept_stale_gen {
  import remote_worker_pool(SLOTS = Set(1, 2),
    JOB_KIND = Map(1 -> "Validate", 2 -> "Validate", 3 -> "Extract"),
    JOB_SNAP = Map(1 -> 1, 2 -> 2, 3 -> 2), VALID_SNAPS = Set(1),
    MAX_CRASHES = 1, MAX_TRIES = 2, BUG = "accept_stale_gen").*
}

module rwp_bug_dirty_scratch {
  import remote_worker_pool(SLOTS = Set(1, 2),
    JOB_KIND = Map(1 -> "Validate", 2 -> "Validate", 3 -> "Extract"),
    JOB_SNAP = Map(1 -> 1, 2 -> 2, 3 -> 2), VALID_SNAPS = Set(1),
    MAX_CRASHES = 1, MAX_TRIES = 2, BUG = "dirty_scratch").*
}
