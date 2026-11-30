// -*- mode: Bluespec; -*-
// SACE v3 — Model 17: the networked transaction server (`crates/sace-server`)
//
//   (1) durable lease-backed transactions: every tx lives in the durable `active_txs` table with
//       a TTL lease (`lease_expires_at`) and a snapshot pin on its base. `heartbeat` extends a
//       LIVE lease only (it can never revive an expired one); the reaper aborts every expired tx
//       and releases its pin, so GC reclaims the snapshots of crashed VMs. An expired tx never
//       commits, and no committed / aborted / reaped tx keeps a pin;
//   (2) idempotent HTTP retry: `write_symbol` / `commit` carrying an `Idempotency-Key` execute
//       AT MOST ONCE. The key's response is stored atomically with the effect (same SQLite tx), and
//       every retry — concurrent duplicate, retry after a lost response, retry after a server
//       crash — is answered from that cache: HEAD advances once, the op is applied once, every
//       response for the key is the same;
//   (3) lock-free parallel Phase 1 + serialized Phase 2 CAS: compiler workers validate against
//       a snapshot WITHOUT the writer lock (Phase 1 emits certificates for every call edge leaving
//       to_check = writes + impacted callers); Phase 2 takes the single writer lock and lands the
//       tx only if NO symbol of `writes ∪ deps(writes) ∪ impacted ∪ deps(impacted)` changed since
//       the Phase-1 snapshot — otherwise it rejects (the agent retries Phase 1 on the new HEAD);
//   (4) tx survival on failed commit: a commit rejected by validation or a stale base leaves the
//       tx in `active_txs` with its staged writes AND its snapshot pin intact, so the agent can
//       fix / rebase and retry; only a successful commit, `abort_tx` or lease expiry removes it
//       and releases its pin;
//   (5) read-your-own-staged-tx: `read_symbol(tx_id)` / `read_container(tx_id)` return exactly
//       overlay(base_snapshot, tx.writes / deletes / imports) — never `main` — and a read of
//       `main` never sees an uncommitted staged write.
//
// Proven unbounded in `proofs/SACE/NetworkTxServer.lean`.
//
// State-space shape. As in Models 15 / 16 the five concerns share NO state: every variable
// belongs to exactly one concern and every invariant reads exactly one concern's variable. `init`
// picks a `focus` concern nondeterministically and only that concern's actions are enabled, so TLC
// explores the DISJOINT UNION of the five state spaces instead of their Cartesian product.
//
// Sizes (exhaustive TLC in seconds):
//   lease    txs {t1 (open at time 0), t2}; clock 0..4, TTL 2; begin / commit / abort / VM
//            crash / clock tick delivering any subset of heartbeats / reaper / GC sweep /
//            another agent's commit; snapshots 0..3
//   idem     keys {k_write (write_symbol), k_commit (commit)}; <= 3 sends per key, <= 2 copies
//            in flight; deliver (in any order, duplicates included), server crash (in-flight
//            requests and in-memory state lost, durable cache kept)
//   cas      symbols {a, b, c, d}, call graph c -> a, c -> b (d edge-free); workers {w1, w2};
//            <= 2 landed commits (+1 in flight); Phase 1, lock acquire, Phase 2 CAS
//   fail     symbol x; one tx (re-begun after it ends); stage clean / broken writes,
//            another agent's commit on a staged symbol (stale base), commit, rebase, abort,
//            lease expiry, GC; HEAD <= 3
//   staged   symbols {a, b} over {absent, 1, 2} + an import block over {1, 2}; another agent's
//            commits; <= 2 staged ops (write / delete / import update); commit / abort
//
//   invExpiredTxCannotCommit          no tx ever committed after its lease lapsed (the clock, not
//                                     the commit path, marks a lease lapsed)
//   invLeaseReaperNoDanglingPin       pin holders == active txs, and no active tx's base snapshot
//                                     was reclaimed by GC
//   invIdempotentRetryExactOnce       every key executed at most once, every response for a key is
//                                     the same, HEAD / the op log advanced at most once
//   invParallelPhase1CasSound         every call edge of main is certified against the CURRENT
//                                     versions of both endpoints (validated state)
//   invFailedCommitPreservesTxAndPin  a failed commit never lost the tx, its staged writes or its
//                                     base; an active tx's base is pinned and never reclaimed; an
//                                     ended tx holds no pin
//   invStagedReadEquivOverlay         tx reads == overlay(base, staged ops) on every symbol and on
//                                     the container (members + imports); main reads == main
//
// Planted bugs (each a TLC [violation] of its target invariant, [ok] on all the others):
//   ntx_bug_commit_expired          (1a) commit skips the lease check
//   ntx_bug_heartbeat_revives       (1a, extra) heartbeat extends an already-expired lease
//   ntx_bug_reap_keeps_pin          (1b) reaper aborts the tx without releasing its snapshot pin
//   ntx_bug_skip_idempotency        (2)  retry skips the Idempotency-Key lookup: re-executes
//   ntx_bug_cache_not_atomic        (2, extra) response cached AFTER the effect, in a separate
//                                    step: a duplicate / a crash in between re-executes
//   ntx_bug_trust_phase1            (3)  Phase 2 trusts the Phase-1 verdict, no drift re-check
//   ntx_bug_cas_no_impacted_deps    (3, extra) CAS re-checks writes ∪ deps ∪ impacted, not
//                                    deps(impacted)
//   ntx_bug_drop_tx_on_fail         (4)  failed commit drops the tx (staged work lost) + its pin
//   ntx_bug_unpin_on_fail           (4, extra) failed commit keeps the tx but unpins its base
//   ntx_bug_staged_reads_main       (5)  staged read overlays the tx onto `main`, not its base
//   ntx_bug_leak_staged_to_main     (5, extra) write-through staging: `main` reads see staged writes
//   ntx_bug_delete_wins             (5, extra) write after delete keeps the delete marker: the
//                                    re-created symbol reads as absent

module ntx_core {
  const BUG_COMMIT_EXPIRED: bool
  const BUG_HEARTBEAT_REVIVES: bool
  const BUG_REAP_KEEPS_PIN: bool
  const BUG_SKIP_IDEMPOTENCY: bool
  const BUG_CACHE_NOT_ATOMIC: bool
  const BUG_TRUST_PHASE1: bool
  const BUG_CAS_NO_IMPACTED_DEPS: bool
  const BUG_DROP_TX_ON_FAIL: bool
  const BUG_UNPIN_ON_FAIL: bool
  const BUG_STAGED_READS_MAIN: bool
  const BUG_LEAK_STAGED_TO_MAIN: bool
  const BUG_DELETE_WINS: bool

  pure val CONCERNS: Set[str] = Set("lease", "idem", "cas", "fail", "staged")

  // ════════════════════════════════════════════════════════════════════════
  // (1) Durable lease-backed transactions + reaper
  // ════════════════════════════════════════════════════════════════════════

  pure val TXS: Set[str] = Set("t1", "t2")
  pure val TTL: int = 2
  pure val MAX_T: int = 4
  pure val L_MAX_HEAD: int = 3
  pure val L_SNAPS: Set[int] = 0.to(L_MAX_HEAD)

  // st: "none" | "active" | "committed" | "aborted" | "reaped"
  type LTx = {
    st: str,
    base: int,           // pinned base snapshot
    lease: int,          // lease_expires_at
    born: int,           // begin time
    lapsed: bool,        // ghost set by the CLOCK: `now >= lease` was observed while active
    crashed: bool,       // the agent VM holding the tx died (no more heartbeat / commit / abort)
  }
  pure val LTX0: LTx = { st: "none", base: 0, lease: 0, born: 0, lapsed: false, crashed: false }
  type Ls = {
    now: int,
    head: int,
    txs: str -> LTx,
    pins: Set[str],              // txs holding a pin on their base snapshot
    reclaimed: Set[int],         // snapshots swept by GC
    expiredCommitted: bool,      // ghost: a commit landed for a lapsed / expired tx
    extendedCommitted: bool,     // witness: a tx committed after born + TTL thanks to heartbeats
    crashReclaimed: bool,        // witness: a crashed VM's tx was reaped and its base swept
  }
  // t1 is already open (begun on snapshot 0 at time 0); t2 begins later
  pure val LS0: Ls = {
    now: 0, head: 0, txs: TXS.mapBy(t => if (t == "t1") { ...LTX0, st: "active", lease: TTL } else LTX0),
    pins: Set("t1"), reclaimed: Set(),
    expiredCommitted: false, extendedCommitted: false, crashReclaimed: false,
  }
  pure def tickTx(x: LTx, now: int, beat: bool): LTx =
    if (x.st != "active") x
    else {
      val lapsed = x.lapsed or now >= x.lease
      val extend = beat and not(x.crashed) and (BUG_HEARTBEAT_REVIVES or now < x.lease)
      { ...x, lapsed: lapsed, lease: if (extend) now + TTL else x.lease }
    }
  pure def activeTxs(l: Ls): Set[str] = TXS.filter(t => l.txs.get(t).st == "active")
  pure def pinnedSnaps(l: Ls): Set[int] = l.pins.map(t => l.txs.get(t).base)

  // ════════════════════════════════════════════════════════════════════════
  // (2) Idempotent HTTP retry
  // ════════════════════════════════════════════════════════════════════════

  pure val KEYS: Set[str] = Set("k_write", "k_commit")
  pure val MAX_SENDS: int = 3
  pure val MAX_NET: int = 2
  type Id = {
    net: str -> int,           // copies of the key's request in flight
    sends: str -> int,         // first send + retries
    cache: str -> int,         // durable idempotency cache (0 = no entry)
    pending: str -> int,       // (bug only) effect done, response not yet cached (in memory)
    execs: str -> int,         // ghost: times the key's effect was executed
    head: int,                 // HEAD commits (advanced by k_commit)
    ops: int,                  // ops applied to the tx (advanced by k_write)
    seen: str -> Set[int],     // responses the client received per key
    crashed: bool,             // the server crashed and restarted once
    hits: Set[str],            // witness: keys answered from the cache
    crashHit: bool,            // witness: a retry after the crash was answered from the cache
  }
  pure val ID0: Id = {
    net: KEYS.mapBy(_ => 0), sends: KEYS.mapBy(_ => 0), cache: KEYS.mapBy(_ => 0),
    pending: KEYS.mapBy(_ => 0), execs: KEYS.mapBy(_ => 0), head: 0, ops: 0,
    seen: KEYS.mapBy(_ => Set()), crashed: false, hits: Set(), crashHit: false,
  }

  // ════════════════════════════════════════════════════════════════════════
  // (3) Lock-free Phase 1 + serialized Phase 2 CAS
  // ════════════════════════════════════════════════════════════════════════

  pure val CSYMS: Set[str] = Set("a", "b", "c", "d")   // d: no call edges
  pure val CALLS: Set[(str, str)] = Set(("c", "a"), ("c", "b"))   // c calls a and b
  pure val WORKERS: Set[str] = Set("w1", "w2")
  pure val MAX_COMMITS: int = 2

  pure def depsOf(s: str): Set[str] = CALLS.filter(e => e._1 == s).map(e => e._2)
  pure def impactedOf(w: str): Set[str] = CALLS.filter(e => e._2 == w).map(e => e._1)
  pure def depsOfSet(xs: Set[str]): Set[str] = xs.fold(Set(), (acc, x) => acc.union(depsOf(x)))
  pure def toCheck(w: str): Set[str] = Set(w).union(impactedOf(w))
  // the Phase-2 drift watch set. BUG 3: empty. BUG (extra): deps(impacted) omitted.
  pure def watchSet(w: str): Set[str] =
    if (BUG_TRUST_PHASE1) Set()
    else if (BUG_CAS_NO_IMPACTED_DEPS) Set(w).union(depsOf(w)).union(impactedOf(w))
    else Set(w).union(depsOf(w)).union(impactedOf(w)).union(depsOfSet(impactedOf(w)))

  // A call-edge certificate: the versions of (caller, callee) the edge was validated against.
  type Cert = { cv: int, dv: int }
  type Wk = { ph: str, w: str, snap: str -> int }     // ph: "idle" | "validated" | "locked"
  pure val WK0: Wk = { ph: "idle", w: "a", snap: CSYMS.mapBy(_ => 0) }
  type Cas = {
    ver: str -> int,             // main: per-symbol content version
    cert: (str, str) -> Cert,    // main: per-edge validation certificate
    lock: str,                   // the writer lock holder ("" = free)
    commits: int,
    wk: str -> Wk,
    depDriftRejected: bool,      // witness: Phase 2 rejected on drift of deps(w)
    impDriftRejected: bool,      // witness: Phase 2 rejected on drift of impacted / deps(impacted)
    p1UnderLock: bool,           // witness: a Phase 1 ran while the OTHER worker held the lock
    landed: Set[str],            // witness: workers whose commit landed
    behindLanded: bool,          // witness: a tx validated on a snapshot BEHIND HEAD landed (CAS is
                                 // symbol-scoped: the drift lay outside its watch set)
  }
  pure val CAS0: Cas = {
    ver: CSYMS.mapBy(_ => 0), cert: CALLS.mapBy(_ => { cv: 0, dv: 0 }), lock: "", commits: 0,
    wk: WORKERS.mapBy(_ => WK0), depDriftRejected: false, impDriftRejected: false,
    p1UnderLock: false, landed: Set(), behindLanded: false,
  }
  // Phase 1 against `snap` with w rewritten: certify every edge leaving to_check(w).
  pure def newVer(snap: str -> int, w: str, s: str): int = if (s == w) snap.get(w) + 1 else snap.get(s)
  pure def phase1Cert(snap: str -> int, w: str, e: (str, str)): Cert =
    { cv: newVer(snap, w, e._1), dv: newVer(snap, w, e._2) }
  // Ground truth: an edge is sound iff certified against the CURRENT versions of both endpoints.
  pure def edgeSound(c: Cas, e: (str, str)): bool =
    c.cert.get(e) == { cv: c.ver.get(e._1), dv: c.ver.get(e._2) }

  // ════════════════════════════════════════════════════════════════════════
  // (4) Tx survival on failed commit
  // ════════════════════════════════════════════════════════════════════════

  pure val FSYMS: Set[str] = Set("x")
  pure val F_MAX_HEAD: int = 3
  // st: "none" | "active" | "committed" | "aborted" | "reaped" | "dropped" (bug only)
  type FTx = {
    st: str,
    base: int,
    writes: Set[str],          // staged writes
    broken: Set[str],          // staged writes that fail validation
    stale: Set[str],           // symbols another agent committed on main since `base`
    failedVal: bool,           // this tx had a validation failure
    failedStale: bool,         // this tx had a stale-base failure
  }
  pure val FTX0: FTx = {
    st: "none", base: 0, writes: Set(), broken: Set(), stale: Set(), failedVal: false, failedStale: false,
  }
  type Fl = {
    head: int,
    tx: FTx,
    pins: Set[int],
    reclaimed: Set[int],
    lost: bool,                // ghost: a failed commit lost the tx / its staged writes / its base
    fixedLanded: bool,         // witness: validation failure -> fix -> retry landed
    rebasedLanded: bool,       // witness: stale-base failure -> rebase -> retry landed
    reapedReclaimed: bool,     // witness: an abandoned (expired) tx's base was swept
  }
  pure val FL0: Fl = {
    head: 0, tx: FTX0, pins: Set(), reclaimed: Set(), lost: false,
    fixedLanded: false, rebasedLanded: false, reapedReclaimed: false,
  }

  // ════════════════════════════════════════════════════════════════════════
  // (5) Read-your-own-staged-tx
  // ════════════════════════════════════════════════════════════════════════

  pure val SSYMS: Set[str] = Set("a", "b")
  pure val SVALS: Set[int] = Set(1, 2)       // symbol content; 0 = absent
  pure val MAX_OPS: int = 2
  type Op = { kind: str, sym: str, v: int }   // kind: "write" | "delete" | "import"
  type Sg = {
    main: str -> int,
    mainImp: int,
    active: bool,
    base: str -> int,          // the tx's base snapshot
    baseImp: int,
    log: List[Op],             // ghost: the staged ops in order (the oracle's input)
    writes: str -> int,        // server's staged-writes table (0 = no staged write)
    deletes: Set[str],         // server's staged-deletes table
    imp: int,                  // server's staged import block (0 = none)
  }
  pure val SMAIN0: str -> int = Map("a" -> 1, "b" -> 0)
  pure val SG0: Sg = {
    main: SMAIN0, mainImp: 1, active: false, base: SMAIN0, baseImp: 1, log: [],
    writes: SSYMS.mapBy(_ => 0), deletes: Set(), imp: 0,
  }

  // Oracle: materialize the staged ops, in order, onto the base snapshot.
  type View = { sym: str -> int, imp: int }
  pure def applyOp(v: View, op: Op): View =
    if (op.kind == "write") { ...v, sym: v.sym.set(op.sym, op.v) }
    else if (op.kind == "delete") { ...v, sym: v.sym.set(op.sym, 0) }
    else { ...v, imp: op.v }
  pure def overlay(g: Sg): View = g.log.foldl({ sym: g.base, imp: g.baseImp }, (v, op) => applyOp(v, op))

  // The server: staged tables updated per op. BUG (extra) delete-wins: a write does not clear
  // the delete marker.
  pure def stageOp(g: Sg, op: Op): Sg =
    if (op.kind == "write") { ...g, log: g.log.append(op), writes: g.writes.set(op.sym, op.v),
                              deletes: if (BUG_DELETE_WINS) g.deletes else g.deletes.exclude(Set(op.sym)) }
    else if (op.kind == "delete") { ...g, log: g.log.append(op), writes: g.writes.set(op.sym, 0),
                                    deletes: g.deletes.union(Set(op.sym)) }
    else { ...g, log: g.log.append(op), imp: op.v }
  // read_symbol(tx_id, s). BUG 5: the underlay is `main` instead of the tx's base snapshot.
  pure def readTx(g: Sg, s: str): int = {
    val under = if (BUG_STAGED_READS_MAIN) g.main else g.base
    if (g.deletes.contains(s)) 0
    else if (g.writes.get(s) != 0) g.writes.get(s)
    else under.get(s)
  }
  pure def readTxImp(g: Sg): int =
    if (g.imp != 0) g.imp else if (BUG_STAGED_READS_MAIN) g.mainImp else g.baseImp
  // read_symbol(main, s). BUG (extra): write-through staging leaks the staged write.
  pure def readMain(g: Sg, s: str): int =
    if (BUG_LEAK_STAGED_TO_MAIN and g.active and g.writes.get(s) != 0) g.writes.get(s) else g.main.get(s)
  pure def readMainImp(g: Sg): int =
    if (BUG_LEAK_STAGED_TO_MAIN and g.active and g.imp != 0) g.imp else g.mainImp

  // ── State ───────────────────────────────────────────────────────────────

  var focus: str
  var ls: Ls
  var idem: Id
  var cas: Cas
  var fl: Fl
  var sg: Sg

  action init = {
    nondet f = CONCERNS.oneOf()
    all { focus' = f, ls' = LS0, idem' = ID0, cas' = CAS0, fl' = FL0, sg' = SG0 }
  }

  // ── (1) actions ─────────────────────────────────────────────────────────

  action lsStep = any {
    // begin_tx: persist in active_txs with a lease, pin HEAD
    nondet t = TXS.oneOf()
    all { ls.txs.get(t).st == "none",
          ls' = { ...ls, pins: ls.pins.union(Set(t)),
                  txs: ls.txs.set(t, { ...LTX0, st: "active", base: ls.head, lease: ls.now + TTL, born: ls.now }) } },
    // commit: lands on HEAD, releases the pin. BUG 1a: no lease check.
    nondet t = TXS.oneOf()
    val x = ls.txs.get(t)
    all { x.st == "active", not(x.crashed), BUG_COMMIT_EXPIRED or ls.now < x.lease, ls.head < L_MAX_HEAD,
          ls' = { ...ls, head: ls.head + 1, pins: ls.pins.exclude(Set(t)),
                  txs: ls.txs.set(t, { ...x, st: "committed" }),
                  expiredCommitted: ls.expiredCommitted or x.lapsed or ls.now >= x.lease,
                  extendedCommitted: ls.extendedCommitted or (ls.now >= x.born + TTL and not(x.lapsed)) } },
    // abort_tx
    nondet t = TXS.oneOf()
    val x = ls.txs.get(t)
    all { x.st == "active", not(x.crashed),
          ls' = { ...ls, pins: ls.pins.exclude(Set(t)), txs: ls.txs.set(t, { ...x, st: "aborted" }) } },
    // the agent VM crashes: the tx is abandoned (still in active_txs, still pinned)
    nondet t = TXS.oneOf()
    val x = ls.txs.get(t)
    all { x.st == "active", not(x.crashed), ls' = { ...ls, txs: ls.txs.set(t, { ...x, crashed: true }) } },
    // the clock ticks; `hb` = the live agents whose heartbeat arrives in this tick (a crashed VM
    // or a partitioned agent sends none). The CLOCK marks a lease lapsed when `now >= lease`.
    // Real: a heartbeat extends a LIVE lease only. BUG (extra): it also revives an expired one.
    nondet hb = TXS.powerset().oneOf()
    all { ls.now < MAX_T,
          ls' = { ...ls, now: ls.now + 1, txs: TXS.mapBy(t => tickTx(ls.txs.get(t), ls.now + 1, hb.contains(t))) } },
    // the reaper aborts an expired tx and releases its pin. BUG 1b: the pin is kept.
    nondet t = TXS.oneOf()
    val x = ls.txs.get(t)
    all { x.st == "active", ls.now >= x.lease,
          ls' = { ...ls, pins: if (BUG_REAP_KEEPS_PIN) ls.pins else ls.pins.exclude(Set(t)),
                  txs: ls.txs.set(t, { ...x, st: "reaped" }) } },
    // GC sweeps an old, unpinned snapshot
    nondet s = L_SNAPS.oneOf()
    all { s < ls.head, not(pinnedSnaps(ls).contains(s)), not(ls.reclaimed.contains(s)),
          ls' = { ...ls, reclaimed: ls.reclaimed.union(Set(s)),
                  crashReclaimed: ls.crashReclaimed or
                    TXS.exists(t => ls.txs.get(t).crashed and ls.txs.get(t).st == "reaped" and ls.txs.get(t).base == s) } },
    // another agent's commit advances HEAD
    all { ls.head < L_MAX_HEAD, ls' = { ...ls, head: ls.head + 1 } },
  }

  // ── (2) actions ─────────────────────────────────────────────────────────

  // The server handles one delivered copy of key k's request.
  pure def deliver(d: Id, k: str): Id = {
    val net = d.net.set(k, d.net.get(k) - 1)
    // BUG 2: the Idempotency-Key lookup is skipped.
    if (d.cache.get(k) != 0 and not(BUG_SKIP_IDEMPOTENCY))
      { ...d, net: net, seen: d.seen.set(k, d.seen.get(k).union(Set(d.cache.get(k)))),
        hits: d.hits.union(Set(k)), crashHit: d.crashHit or d.crashed }
    else {
      val isCommit = k == "k_commit"
      val resp = if (isCommit) d.head + 1 else d.ops + 1
      { ...d, net: net,
        head: if (isCommit) d.head + 1 else d.head,
        ops: if (isCommit) d.ops else d.ops + 1,
        execs: d.execs.set(k, d.execs.get(k) + 1),
        // real: response stored in the SAME durable tx as the effect.
        // BUG (extra): stored later by a separate step (lost on crash).
        cache: if (BUG_CACHE_NOT_ATOMIC) d.cache else d.cache.set(k, resp),
        pending: if (BUG_CACHE_NOT_ATOMIC) d.pending.set(k, resp) else d.pending,
        seen: d.seen.set(k, d.seen.get(k).union(Set(resp))) }
    }
  }

  action idStep = any {
    // the client sends (or retries after a timeout / lost response) the request with key k
    nondet k = KEYS.oneOf()
    all { idem.sends.get(k) < MAX_SENDS, idem.net.get(k) < MAX_NET,
          idem' = { ...idem, sends: idem.sends.set(k, idem.sends.get(k) + 1), net: idem.net.set(k, idem.net.get(k) + 1) } },
    // the server receives one copy (copies may be delivered in any order, concurrently retried)
    nondet k = KEYS.oneOf()
    all { idem.net.get(k) > 0, idem' = deliver(idem, k) },
    // (bug only) the deferred cache write
    nondet k = KEYS.oneOf()
    all { idem.pending.get(k) != 0,
          idem' = { ...idem, cache: idem.cache.set(k, idem.pending.get(k)), pending: idem.pending.set(k, 0) } },
    // the server crashes and restarts: in-flight requests and in-memory state are lost
    all { not(idem.crashed),
          idem' = { ...idem, crashed: true, net: KEYS.mapBy(_ => 0), pending: KEYS.mapBy(_ => 0) } },
  }

  // ── (3) actions ─────────────────────────────────────────────────────────

  action casStep = any {
    // Phase 1 (lock-free): snapshot main, validate w + impacted callers, emit certificates
    nondet k = WORKERS.oneOf()
    nondet w = CSYMS.oneOf()
    all { cas.wk.get(k).ph == "idle", cas.commits < MAX_COMMITS,
          cas' = { ...cas, wk: cas.wk.set(k, { ph: "validated", w: w, snap: cas.ver }),
                   p1UnderLock: cas.p1UnderLock or (cas.lock != "" and cas.lock != k) } },
    // acquire the single writer lock
    nondet k = WORKERS.oneOf()
    all { cas.wk.get(k).ph == "validated", cas.lock == "",
          cas' = { ...cas, lock: k, wk: cas.wk.set(k, { ...cas.wk.get(k), ph: "locked" }) } },
    // Phase 2 (under the lock): CAS on the watch set, then land or reject; release the lock
    nondet k = WORKERS.oneOf()
    val x = cas.wk.get(k)
    val drift = watchSet(x.w).filter(s => cas.ver.get(s) != x.snap.get(s))
    all { x.ph == "locked", cas.lock == k,
          cas' = if (drift != Set())
                   { ...cas, lock: "", wk: cas.wk.set(k, WK0),
                     depDriftRejected: cas.depDriftRejected or drift.intersect(depsOf(x.w)) != Set(),
                     impDriftRejected: cas.impDriftRejected or
                       drift.intersect(impactedOf(x.w).union(depsOfSet(impactedOf(x.w))).exclude(Set(x.w))) != Set() }
                 else
                   { ...cas, lock: "", wk: cas.wk.set(k, WK0), commits: cas.commits + 1,
                     landed: cas.landed.union(Set(k)),
                     behindLanded: cas.behindLanded or x.snap != cas.ver,
                     ver: cas.ver.set(x.w, cas.ver.get(x.w) + 1),
                     cert: CALLS.mapBy(e => if (toCheck(x.w).contains(e._1)) phase1Cert(x.snap, x.w, e) else cas.cert.get(e)) } },
  }

  // ── (4) actions ─────────────────────────────────────────────────────────

  action flStep = any {
    // begin_tx on HEAD (a new tx once the previous one ended)
    all { fl.tx.st != "active",
          fl' = { ...fl, tx: { ...FTX0, st: "active", base: fl.head }, pins: fl.pins.union(Set(fl.head)) } },
    // stage a clean write (also: fix a broken one)
    nondet s = FSYMS.oneOf()
    all { fl.tx.st == "active",
          fl' = { ...fl, tx: { ...fl.tx, writes: fl.tx.writes.union(Set(s)), broken: fl.tx.broken.exclude(Set(s)) } } },
    // stage a broken write
    nondet s = FSYMS.oneOf()
    all { fl.tx.st == "active",
          fl' = { ...fl, tx: { ...fl.tx, writes: fl.tx.writes.union(Set(s)), broken: fl.tx.broken.union(Set(s)) } } },
    // another agent commits symbol s on main while the tx is open: its base goes stale for s
    nondet s = FSYMS.oneOf()
    all { fl.tx.st == "active", fl.head < F_MAX_HEAD,
          fl' = { ...fl, head: fl.head + 1, tx: { ...fl.tx, stale: fl.tx.stale.union(Set(s)) } } },
    // commit
    val x = fl.tx
    val ok = x.broken == Set() and x.writes.intersect(x.stale) == Set()
    val failed = { ...x, failedVal: x.failedVal or x.broken != Set(),
                         failedStale: x.failedStale or x.writes.intersect(x.stale) != Set() }
    // real: the tx survives untouched. BUG 4: dropped with its staged writes and its pin.
    // BUG (extra): kept, but its base is unpinned.
    val after = if (BUG_DROP_TX_ON_FAIL) { ...failed, st: "dropped", writes: Set(), broken: Set() } else failed
    val pinsAfter = if (BUG_DROP_TX_ON_FAIL or BUG_UNPIN_ON_FAIL) fl.pins.exclude(Set(x.base)) else fl.pins
    all { x.st == "active", x.writes != Set(), ok implies fl.head < F_MAX_HEAD,
          fl' = if (ok)
                  { ...fl, head: fl.head + 1, tx: { ...x, st: "committed" }, pins: fl.pins.exclude(Set(x.base)),
                    fixedLanded: fl.fixedLanded or x.failedVal, rebasedLanded: fl.rebasedLanded or x.failedStale }
                else
                  { ...fl, tx: after, pins: pinsAfter,
                    lost: fl.lost or after.st != "active" or after.writes != x.writes or after.base != x.base } },
    // rebase the surviving tx onto HEAD (re-pin), keeping its staged writes
    all { fl.tx.st == "active", fl.head != fl.tx.base,
          fl' = { ...fl, pins: fl.pins.exclude(Set(fl.tx.base)).union(Set(fl.head)),
                  tx: { ...fl.tx, base: fl.head, stale: Set() } } },
    // abort_tx, or the lease expires and the reaper removes the tx
    nondet why = Set("aborted", "reaped").oneOf()
    all { fl.tx.st == "active",
          fl' = { ...fl, tx: { ...fl.tx, st: why }, pins: fl.pins.exclude(Set(fl.tx.base)) } },
    // GC sweeps an old, unpinned snapshot
    nondet s = 0.to(F_MAX_HEAD).oneOf()
    all { s < fl.head, not(fl.pins.contains(s)), not(fl.reclaimed.contains(s)),
          fl' = { ...fl, reclaimed: fl.reclaimed.union(Set(s)),
                  reapedReclaimed: fl.reapedReclaimed or (fl.tx.st == "reaped" and fl.tx.base == s) } },
  }

  // ── (5) actions ─────────────────────────────────────────────────────────

  action sgStep = any {
    // another agent commits on main (write, re-create or delete a symbol)
    nondet s = SSYMS.oneOf()
    nondet v = 0.to(2).oneOf()
    all { sg.main.get(s) != v, sg' = { ...sg, main: sg.main.set(s, v) } },
    // ... or updates the container's import block
    all { sg' = { ...sg, mainImp: 3 - sg.mainImp } },
    // begin_tx: base = main
    all { not(sg.active), sg' = { ...SG0, main: sg.main, mainImp: sg.mainImp, active: true,
                                  base: sg.main, baseImp: sg.mainImp } },
    // stage write_symbol / delete_symbol / update_imports
    nondet s = SSYMS.oneOf()
    nondet v = SVALS.oneOf()
    nondet kind = Set("write", "delete", "import").oneOf()
    all { sg.active, sg.log.length() < MAX_OPS, sg' = stageOp(sg, { kind: kind, sym: s, v: v }) },
    // commit (the staged ops replayed onto HEAD) or abort: the tx ends
    all { sg.active,
          sg' = { ...SG0, main: sg.log.foldl({ sym: sg.main, imp: sg.mainImp }, (v, op) => applyOp(v, op)).sym,
                  mainImp: sg.log.foldl({ sym: sg.main, imp: sg.mainImp }, (v, op) => applyOp(v, op)).imp } },
    all { sg.active, sg' = { ...SG0, main: sg.main, mainImp: sg.mainImp } },
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = any {
    all { focus == "lease", lsStep, idem' = idem, cas' = cas, fl' = fl, sg' = sg, focus' = focus },
    all { focus == "idem", idStep, ls' = ls, cas' = cas, fl' = fl, sg' = sg, focus' = focus },
    all { focus == "cas", casStep, ls' = ls, idem' = idem, fl' = fl, sg' = sg, focus' = focus },
    all { focus == "fail", flStep, ls' = ls, idem' = idem, cas' = cas, sg' = sg, focus' = focus },
    all { focus == "staged", sgStep, ls' = ls, idem' = idem, cas' = cas, fl' = fl, focus' = focus },
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invExpiredTxCannotCommit: bool = all {
    not(ls.expiredCommitted),
    TXS.forall(t => ls.txs.get(t).st == "committed" implies not(ls.txs.get(t).lapsed)),
  }
  val invLeaseReaperNoDanglingPin: bool = all {
    ls.pins == activeTxs(ls),
    activeTxs(ls).forall(t => not(ls.reclaimed.contains(ls.txs.get(t).base))),
  }
  val invIdempotentRetryExactOnce: bool = all {
    KEYS.forall(k => idem.execs.get(k) <= 1 and idem.seen.get(k).size() <= 1),
    idem.head <= 1,
    idem.ops <= 1,
  }
  val invParallelPhase1CasSound: bool = CALLS.forall(e => edgeSound(cas, e))
  val invFailedCommitPreservesTxAndPin: bool = all {
    not(fl.lost),
    fl.tx.st == "active" implies (fl.pins == Set(fl.tx.base) and not(fl.reclaimed.contains(fl.tx.base))),
    fl.tx.st != "active" implies fl.pins == Set(),
  }
  val invStagedReadEquivOverlay: bool = all {
    sg.active implies all {
      SSYMS.forall(s => readTx(sg, s) == overlay(sg).sym.get(s)),
      SSYMS.filter(s => readTx(sg, s) != 0) == SSYMS.filter(s => overlay(sg).sym.get(s) != 0),
      readTxImp(sg) == overlay(sg).imp,
    },
    SSYMS.forall(s => readMain(sg, s) == sg.main.get(s)),
    readMainImp(sg) == sg.mainImp,
  }

  val invAll: bool = all {
    invExpiredTxCannotCommit,
    invLeaseReaperNoDanglingPin,
    invIdempotentRetryExactOnce,
    invParallelPhase1CasSound,
    invFailedCommitPreservesTxAndPin,
    invStagedReadEquivOverlay,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  val obsHeartbeatExtendedCommit: bool = ls.extendedCommitted
  val obsCrashedTxReapedAndReclaimed: bool = ls.crashReclaimed
  val obsExpiredTxReapedPinReleased: bool =
    TXS.exists(t => ls.txs.get(t).st == "reaped" and not(ls.pins.contains(t))) and activeTxs(ls) != Set()
  val obsRetryWriteServedFromCache: bool = idem.hits.contains("k_write") and idem.ops == 1
  val obsRetryCommitServedFromCache: bool = idem.hits.contains("k_commit") and idem.head == 1
  val obsRetryAfterCrashServedFromCache: bool = idem.crashHit
  val obsPhase1WhileLockHeld: bool = cas.p1UnderLock
  val obsDepDriftRejected: bool = cas.depDriftRejected
  val obsImpactedDriftRejected: bool = cas.impDriftRejected
  val obsBothWorkersLanded: bool = cas.landed == WORKERS
  val obsBehindHeadDisjointLanded: bool = cas.behindLanded
  val obsFixAndRetryLanded: bool = fl.fixedLanded
  val obsRebaseAndRetryLanded: bool = fl.rebasedLanded
  val obsAbandonedTxBaseReclaimed: bool = fl.reapedReclaimed
  // a staged write is visible to its own tx and invisible to a main read
  val obsStagedReadIsolated: bool = sg.active and SSYMS.exists(s =>
    sg.writes.get(s) != 0 and readTx(sg, s) == sg.writes.get(s) and readMain(sg, s) != sg.writes.get(s))
  val obsStagedReadsBaseNotMain: bool = sg.active and SSYMS.exists(s =>
    sg.writes.get(s) == 0 and not(sg.deletes.contains(s)) and sg.base.get(s) != sg.main.get(s) and
    readTx(sg, s) == sg.base.get(s))
  val obsWriteAfterDeleteVisible: bool = sg.active and sg.log.length() == 2 and SSYMS.exists(s =>
    sg.log[0] == { kind: "delete", sym: s, v: sg.log[0].v } and sg.log[1].kind == "write" and
    sg.log[1].sym == s and readTx(sg, s) == sg.log[1].v)
  val obsStagedImportsVisible: bool = sg.active and sg.imp != 0 and sg.imp != sg.mainImp and readTxImp(sg) == sg.imp
}

module ntx_real {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_commit_expired {
  import ntx_core(
    BUG_COMMIT_EXPIRED = true, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_heartbeat_revives {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = true, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_reap_keeps_pin {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = true,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_skip_idempotency {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = true, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_cache_not_atomic {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = true, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_trust_phase1 {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = true,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_cas_no_impacted_deps {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = true, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_drop_tx_on_fail {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = true, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_unpin_on_fail {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = true,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_staged_reads_main {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = true, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_leak_staged_to_main {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = true, BUG_DELETE_WINS = false,
  ).*
}

module ntx_bug_delete_wins {
  import ntx_core(
    BUG_COMMIT_EXPIRED = false, BUG_HEARTBEAT_REVIVES = false, BUG_REAP_KEEPS_PIN = false,
    BUG_SKIP_IDEMPOTENCY = false, BUG_CACHE_NOT_ATOMIC = false, BUG_TRUST_PHASE1 = false,
    BUG_CAS_NO_IMPACTED_DEPS = false, BUG_DROP_TX_ON_FAIL = false, BUG_UNPIN_ON_FAIL = false,
    BUG_STAGED_READS_MAIN = false, BUG_LEAK_STAGED_TO_MAIN = false, BUG_DELETE_WINS = true,
  ).*
}
