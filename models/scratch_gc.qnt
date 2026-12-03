// -*- mode: Bluespec; -*-

/// SACE Model 33: automatic dead-PID & stale scratch / cargo-target GC (#231).
///
/// Directories under `<temp>` are tagged with the PID of the server process that owns them:
///   - `sace-test-target/<hash>-p<PID>`  per-process Cargo target dir        (kind "target")
///   - `sace-run-tests-<PID>-<n>`        ephemeral `run_tests` sandbox        (kind "runTests")
///   - `sace-exportpr-<PID>-<n>`         `export_pr` scratch clone            (kind "exportPr")
///
/// Processes start, crash (SIGKILL: no cleanup), shut down gracefully, and are restarted
/// with a reused PID. The liveness oracle (`kill -0` / `/proc/<pid>` / process lookup)
/// answers `Alive | Dead | Unknown`; it is sound (`Dead` only for a dead PID) but may
/// answer `Unknown` at any time (EPERM, races, unsupported platform).
///
/// An in-flight `run_tests` / `export_pr` holds a lease on its directory. Leases are held
/// by the live process (an OS lock / in-memory registry), so a crash releases them.
///
/// GC paths:
///   - startup sweep (while the process is `Starting`) and periodic sweep (`Running`)
///     reclaim a dir iff it has no active lease and its owner is `Dead`; scratch dirs
///     additionally need age >= TTL.
///   - size-cap LRU eviction of `sace-test-target` evicts the oldest reclaimable target.
///   - graceful shutdown drains its leases, then removes only `-p<self_pid>` dirs.
///
/// Atomicity assumption: the liveness check and the removal of ONE directory form one
/// step (the sweeper re-checks liveness immediately before each removal). A PID may be
/// reused between the removals of two different directories, which this model covers.
///
/// `last` is a ghost record of the most recent action and exactly what it deleted,
/// together with the owner's true liveness, the oracle's answer and the lease at the
/// moment of deletion.
module scratch_gc {
  // Planted-bug switches. All false in `scratch_gc_real`.
  const UNKNOWN_AS_DEAD: bool         // oracle `Unknown` treated as `Dead`
  const EVICT_IGNORES_LIVENESS: bool  // size-cap LRU evicts targets without a liveness check
  const TTL_IGNORES_LEASE: bool       // stale-scratch TTL expiry ignores leases and liveness
  const LEASE_LEAKS_ON_CRASH: bool    // a crashed holder's lease is never released
  const SHUTDOWN_PREFIX_MATCH: bool   // shutdown deletes `*-p<self_pid>*` by prefix

  pure val Pids = Set(1, 12)
  /// (p, q): the decimal form of p is a proper prefix of q (`-p1` is a prefix of `-p12`).
  pure val PidPrefixPairs = Set((1, 12))
  pure val Kinds = Set("target", "runTests", "exportPr")
  pure val Dirs = tuples(Kinds, Pids)
  pure val Ttl = 1
  pure val TargetCap = 1
  pure val GcActions = Set("startupSweep", "periodicSweep", "sizeCapEvict")

  type Dir = (str, int)
  type DirState = { present: bool, leased: bool, age: int }
  type Deletion = { dir: Dir, ownerAlive: bool, seen: str, leased: bool }
  type Last = { op: str, actor: int, deleted: Set[Deletion] }

  // ── State ────────────────────────────────────────────────────────────────

  var phase: int -> str     // "Dead" | "Starting" | "Running"
  var opaque: int -> bool   // the liveness probe currently fails for this PID
  var dirs: Dir -> DirState
  var last: Last            // ghost: most recent action and its deletions

  pure def owner(d: Dir): int = d._2
  pure def kind(d: Dir): str = d._1
  pure val absent: DirState = { present: false, leased: false, age: 0 }

  def alive(p: int): bool = phase.get(p) != "Dead"

  /// Sound liveness oracle: never `Dead` for a live PID, but may be `Unknown`.
  def oracle(p: int): str =
    if (opaque.get(p)) "Unknown" else if (alive(p)) "Alive" else "Dead"

  def seenDead(p: int): bool =
    oracle(p) == "Dead" or (UNKNOWN_AS_DEAD and oracle(p) == "Unknown")

  /// Sweep predicate shared by the startup and periodic sweeps.
  def sweepable(d: Dir): bool = {
    val s = dirs.get(d)
    s.present and (
      if (kind(d) == "target")
        not(s.leased) and seenDead(owner(d))
      else if (TTL_IGNORES_LEASE)
        s.age >= Ttl
      else
        not(s.leased) and seenDead(owner(d)) and s.age >= Ttl
    )
  }

  /// Size-cap eviction candidates: `sace-test-target` entries only.
  def evictable(d: Dir): bool = {
    val s = dirs.get(d)
    kind(d) == "target" and s.present and not(s.leased) and
      (seenDead(owner(d)) or EVICT_IGNORES_LIVENESS)
  }

  def targetUsage: int =
    Dirs.filter(d => kind(d) == "target" and dirs.get(d).present).size()

  def deletion(d: Dir): Deletion =
    { dir: d, ownerAlive: alive(owner(d)), seen: oracle(owner(d)), leased: dirs.get(d).leased }

  // ── Actions ──────────────────────────────────────────────────────────────

  action init = all {
    phase' = Pids.mapBy(_ => "Dead"),
    opaque' = Pids.mapBy(_ => false),
    dirs' = Dirs.mapBy(_ => absent),
    last' = { op: "init", actor: 0, deleted: Set() },
  }

  action note(name: str, actor: int): bool =
    last' = { op: name, actor: actor, deleted: Set() }

  /// Start a process on PID `p`; a previously crashed PID is reused (restart).
  action spawn(p: int): bool = all {
    phase.get(p) == "Dead",
    phase' = phase.set(p, "Starting"),
    opaque' = opaque, dirs' = dirs, note("spawn", p),
  }

  action finishStartup(p: int): bool = all {
    phase.get(p) == "Starting",
    phase' = phase.set(p, "Running"),
    opaque' = opaque, dirs' = dirs, note("finishStartup", p),
  }

  /// SIGKILL / panic: no cleanup. The OS releases the process's leases.
  action crash(p: int): bool = all {
    alive(p),
    phase' = phase.set(p, "Dead"),
    dirs' = Dirs.mapBy(d =>
      if (owner(d) == p and not(LEASE_LEAKS_ON_CRASH)) { ...dirs.get(d), leased: false }
      else dirs.get(d)),
    opaque' = opaque, note("crash", p),
  }

  /// An in-flight `run_tests` / `export_pr` creates or reuses its dir and leases it.
  action beginOp(d: Dir): bool = all {
    phase.get(owner(d)) == "Running",
    not(dirs.get(d).leased),
    dirs' = dirs.set(d, { present: true, leased: true, age: 0 }),
    phase' = phase, opaque' = opaque, note("beginOp", owner(d)),
  }

  /// The op finishes and releases its lease. A scratch dir may be dropped by its owner
  /// (TempDir drop); a target dir is kept as the warm Cargo cache.
  action endOp(d: Dir, dropScratch: bool): bool = all {
    dirs.get(d).leased,
    alive(owner(d)),
    dirs' = dirs.set(d,
      if (dropScratch and kind(d) != "target") absent
      else { ...dirs.get(d), leased: false }),
    phase' = phase, opaque' = opaque, note("endOp", owner(d)),
  }

  /// Wall-clock time passes. Age is time since last use (mtime), so leased dirs age too.
  action tick = all {
    dirs' = Dirs.mapBy(d => {
      val s = dirs.get(d)
      if (s.present and s.age < Ttl) { ...s, age: s.age + 1 } else s
    }),
    phase' = phase, opaque' = opaque, note("tick", 0),
  }

  /// The liveness probe starts or stops failing for PID `p`.
  action probeFlake(p: int, b: bool): bool = all {
    opaque' = opaque.set(p, b),
    phase' = phase, dirs' = dirs, note("probeFlake", p),
  }

  action remove(name: str, actor: int, victims: Set[Dir]): bool = all {
    dirs' = Dirs.mapBy(d => if (victims.contains(d)) absent else dirs.get(d)),
    last' = { op: name, actor: actor, deleted: victims.map(d => deletion(d)) },
  }

  /// One step of the startup or periodic sweep run by live process `p`.
  action sweepOne(p: int, d: Dir): bool = all {
    alive(p),
    sweepable(d),
    remove(if (phase.get(p) == "Starting") "startupSweep" else "periodicSweep", p, Set(d)),
    phase' = phase, opaque' = opaque,
  }

  /// Size-cap LRU eviction (also the emergency sweep before spawning `run_tests`).
  action evictLru(p: int, d: Dir): bool = all {
    phase.get(p) == "Running",
    targetUsage > TargetCap,
    evictable(d),
    Dirs.forall(e => evictable(e) implies dirs.get(e).age <= dirs.get(d).age),
    remove("sizeCapEvict", p, Set(d)),
    phase' = phase, opaque' = opaque,
  }

  /// Graceful shutdown: drain in-flight ops, remove this process's own dirs, exit.
  action shutdown(p: int): bool = all {
    phase.get(p) == "Running",
    Dirs.forall(d => owner(d) == p implies not(dirs.get(d).leased)),
    remove("shutdown", p, Dirs.filter(d => dirs.get(d).present and
      (owner(d) == p or (SHUTDOWN_PREFIX_MATCH and PidPrefixPairs.contains((p, owner(d))))))),
    phase' = phase.set(p, "Dead"),
    opaque' = opaque,
  }

  action step = any {
    nondet p = Pids.oneOf()
    nondet d = Dirs.oneOf()
    nondet b = Set(true, false).oneOf()
    any {
      spawn(p), finishStartup(p), crash(p), shutdown(p),
      beginOp(d), endOp(d, b), tick, probeFlake(p, b),
      sweepOne(p, d), evictLru(p, d),
    }
  }

  // ── Safety invariants ────────────────────────────────────────────────────

  def reclaimedSafely(x: Deletion): bool =
    not(x.ownerAlive) and x.seen == "Dead" and not(x.leased)

  /// No sweep or size-cap eviction ever deletes a dir whose owner is `Alive` or
  /// `Unknown` (or truly alive), or a dir with an active lease.
  val invLivePidNeverDeleted =
    GcActions.contains(last.op) implies last.deleted.forall(x => reclaimedSafely(x))

  /// In-flight `run_tests` / `export_pr` dirs are never removed by anything, whatever
  /// their age or the size cap; a lease always refers to a present dir of a live owner.
  val invActiveScratchPreserved =
    last.deleted.forall(x => not(x.leased)) and
    Dirs.forall(d => dirs.get(d).leased implies (dirs.get(d).present and alive(owner(d))))

  /// Size-cap LRU eviction never evicts a live, unknown-liveness or leased dir.
  val invSizeCapPreservesLive =
    last.op == "sizeCapEvict" implies last.deleted.forall(x => reclaimedSafely(x))

  /// Graceful shutdown removes only `-p<self_pid>` dirs.
  val invShutdownOnlyDeletesSelf =
    last.op == "shutdown" implies last.deleted.forall(x => owner(x.dir) == last.actor)

  /// Every dead-PID target dir is unleased, and a sweep reclaims it whenever the oracle
  /// answers for its owner (a sweep step for it is enabled as soon as any process runs).
  val invDeadTargetsReclaimable =
    Dirs.forall(d => {
      val s = dirs.get(d)
      (kind(d) == "target" and s.present and not(alive(owner(d)))) implies
        (not(s.leased) and (not(opaque.get(owner(d))) implies sweepable(d)))
    })

  val allInvariants = and {
    invLivePidNeverDeleted, invActiveScratchPreserved, invSizeCapPreservesLive,
    invShutdownOnlyDeletesSelf, invDeadTargetsReclaimable,
  }

  // ── Reachability witnesses (non-vacuity) ─────────────────────────────────

  def deletedKind(k: str): bool = last.deleted.exists(x => kind(x.dir) == k)

  val obsStartupSweepReclaimsDeadTarget =
    last.op == "startupSweep" and deletedKind("target")
  val obsPeriodicSweepReclaimsStaleScratch =
    last.op == "periodicSweep" and (deletedKind("runTests") or deletedKind("exportPr"))
  val obsSizeCapEvicts = last.op == "sizeCapEvict" and last.deleted.size() > 0
  val obsShutdownCleansSelf = last.op == "shutdown" and deletedKind("target")
  /// A restarted (reused) PID reclaims a dir left by a different crashed PID while its
  /// own leftover dir is preserved because the PID is alive again.
  val obsRestartSweepsOtherPid =
    last.op == "startupSweep" and
    Dirs.exists(d => owner(d) == last.actor and kind(d) == "target" and dirs.get(d).present)
}

module scratch_gc_real {
  import scratch_gc(
    UNKNOWN_AS_DEAD = false, EVICT_IGNORES_LIVENESS = false, TTL_IGNORES_LEASE = false,
    LEASE_LEAKS_ON_CRASH = false, SHUTDOWN_PREFIX_MATCH = false
  ).*
}

/// Planted bug: the oracle's `Unknown` is treated as `Dead`.
module scratch_gc_bug {
  import scratch_gc(
    UNKNOWN_AS_DEAD = true, EVICT_IGNORES_LIVENESS = false, TTL_IGNORES_LEASE = false,
    LEASE_LEAKS_ON_CRASH = false, SHUTDOWN_PREFIX_MATCH = false
  ).*
}

/// Planted bug: size-cap LRU eviction skips the liveness check ("it is only a cache").
module scratch_gc_bug_evict_live {
  import scratch_gc(
    UNKNOWN_AS_DEAD = false, EVICT_IGNORES_LIVENESS = true, TTL_IGNORES_LEASE = false,
    LEASE_LEAKS_ON_CRASH = false, SHUTDOWN_PREFIX_MATCH = false
  ).*
}

/// Planted bug: tmpwatch-style TTL expiry of scratch dirs ignores leases.
module scratch_gc_bug_ttl_only {
  import scratch_gc(
    UNKNOWN_AS_DEAD = false, EVICT_IGNORES_LIVENESS = false, TTL_IGNORES_LEASE = true,
    LEASE_LEAKS_ON_CRASH = false, SHUTDOWN_PREFIX_MATCH = false
  ).*
}

/// Planted bug: a crashed holder's lease persists, so its dead target is never reclaimed.
module scratch_gc_bug_lease_leak {
  import scratch_gc(
    UNKNOWN_AS_DEAD = false, EVICT_IGNORES_LIVENESS = false, TTL_IGNORES_LEASE = false,
    LEASE_LEAKS_ON_CRASH = true, SHUTDOWN_PREFIX_MATCH = false
  ).*
}

/// Planted bug: shutdown removes `*-p1*`, which also matches PID 12's dirs.
module scratch_gc_bug_shutdown_prefix {
  import scratch_gc(
    UNKNOWN_AS_DEAD = false, EVICT_IGNORES_LIVENESS = false, TTL_IGNORES_LEASE = false,
    LEASE_LEAKS_ON_CRASH = false, SHUTDOWN_PREFIX_MATCH = true
  ).*
}
