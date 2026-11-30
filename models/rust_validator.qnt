// -*- mode: Bluespec; -*-
// SACE v3 — Model 11: 3-tier incremental Rust validator (`adapters/rs/`)
//
//   Tier 1  warm `rust-analyzer` LSP daemon: in-memory VFS overlays, per-URI `doc_version`,
//           asynchronous `(uri, resp_version, verdict)` diagnostic replies, health + RSS budget.
//   Tier 2  direct `rustc` from a bounded flag cache keyed by crate -> cached `dep_fp`.
//   Tier 3  `cargo check` fallback: refreshes deps and re-captures the crate's flags.
//
// Hybrid commit certification: RA runs first as a fast FILTER. A fresh RA `TypeError` rejects at
// once (no `rustc`). Anything else (RA `Clean`, RA faulted / indexing / timed out, stale replies,
// snapshot too big for the VFS cap) escalates to direct `rustc`, or to `cargo check` on a flag-cache
// miss or stale `dep_fp`. Only `rustc`/`cargo` ever ACCEPT.
//
// Ground truth (the architectural fact this model is about): every file's content is one of
//   0 = clean, 1 = type/name/syntax error, 2 = borrowck/const-eval-only error.
// `rustc` (and `cargo check`) detects classes 1 AND 2; `rust-analyzer` only detects class 1 and
// reports `Clean` on a borrowck-only error.
//
// Modelling assumptions (explicit):
//   * Diagnostics locality: RA's verdict for a URI depends on that URI's content only. Cross-file
//     staleness can only turn into a FALSE REJECT here, because RA never accepts.
//   * `rustc` with stale flags links against outdated `.rmeta`: its verdict is arbitrary.
//   * The rustc scratch overlay is independent of the RA VFS (it is a directory of files).
//
//   * The client's received-diagnostics map (`published`) survives daemon crash / recycle /
//     respawn; `doc_version` never resets, so the version gate alone rejects old replies.
//
// Sizes are tiny on purpose (exhaustive TLC in seconds): 2 URIs, 2 crates, 1 VFS overlay, 1 flag
// cache slot, RSS budget 1 (one retained Salsa revision per overlay write), 2 validation
// transactions, 1 manifest edit, 1 daemon fault. A 2-file snapshot exceeds the VFS cap and
// bypasses RA (straight to Tier 2/3). The unbounded case is `proofs/SACE/RustValidator.lean`.
//
// Note on `rust_bug_accept_stale_ra_version`: it violates invNoStaleDiagnostics but NOT
// invSoundCertification. RA never accepts, so a stale RA reply can only cause a false reject
// (stale TypeError) or a needless escalation (stale Clean). The hybrid protocol is
// defense-in-depth against this bug.
//
//   1. invNoStaleDiagnostics       no reply with resp_version < doc_version[u] is ever used.
//   2. invOverlayMatchesSnapshot   whenever RA or rustc runs, its overlay == the target snapshot
//                                  (removed / reverted files included: no leaked edits).
//   3. invDirectRustcCoherent      direct rustc never runs with stale flags, and its verdict is
//                                  the rustc oracle on the overlay it compiled.
//   4. invSoundCertification       no accepted snapshot contains a TypeError or BorrowckOnlyError.
//   5. invFailClosedOnDaemonFault  with RA Crashed / TimedOut / Indexing, nothing is approved on
//                                  RA's word; acceptance only comes from rustc on a clean snapshot.
//   6. invMemoryAndProcessBounded  |vfs| <= MAX_VFS_OVERLAYS, |flag_cache| <= MAX_FLAG_CACHE,
//                                  live_daemons <= 1, ra_rss <= MAX_RA_RSS.
//
// Planted bugs (each must be a TLC [violation] of its target invariant):
//   rust_bug_accept_stale_ra_version  RA decision uses the latest received reply, any version
//   rust_bug_skip_vfs_cleanup         rustc scratch overlay never deletes removed/reverted files
//   rust_bug_stale_rustc_flags        flag-cache hit ignores the cached dep fingerprint
//   rust_bug_ra_certifies_borrowck    RA `Clean` accepts without rustc certification
//   rust_bug_fail_open_on_ra_crash    RA fault is treated as "0 diagnostics" and accepted
//   rust_bug_unbounded_vfs_leak       no didClose, no RSS recycle, no flag-cache eviction, and a
//                                     hung daemon is not reaped on restart

module rust_validator_core {
  const BUG_STALE_RA_VERSION: bool
  const BUG_SKIP_VFS_CLEANUP: bool
  const BUG_STALE_RUSTC_FLAGS: bool
  const BUG_RA_CERTIFIES_BORROWCK: bool
  const BUG_FAIL_OPEN_ON_RA_CRASH: bool
  const BUG_UNBOUNDED_VFS_LEAK: bool

  // ── Sizes ───────────────────────────────────────────────────────────────

  pure val URIS: Set[str] = Set("a", "b")
  pure val CRATES: Set[str] = Set("k1", "k2")
  pure val CONTENTS: Set[int] = Set(0, 1, 2)
  pure val MAX_VFS_OVERLAYS: int = 1
  pure val MAX_FLAG_CACHE: int = 1
  pure val MAX_RA_RSS: int = 1
  pure val MAX_TXS: int = 2
  pure val MAX_FP: int = 1
  pure val MAX_FAULTS: int = 1

  // Every non-empty snapshot over URIS (absent URI = file deleted / reverted to disk).
  pure val SNAPS: Set[str -> int] =
    URIS.powerset().exclude(Set(Set())).map(s => s.setOfMaps(CONTENTS)).flatten()

  pure val VERDICTS: Set[str] = Set("Clean", "TypeError", "BorrowckOnlyError")

  // ── Ground truth ────────────────────────────────────────────────────────

  // The `rustc` oracle: detects type errors AND borrowck-only errors.
  pure def evalRustc(files: str -> int): str =
    if (files.keys().exists(u => files.get(u) == 1)) "TypeError"
    else if (files.keys().exists(u => files.get(u) == 2)) "BorrowckOnlyError"
    else "Clean"

  // `rust-analyzer` (Salsa, in-memory): type/name/syntax errors only; blind to borrowck.
  pure def raEval(content: int): str = if (content == 1) "TypeError" else "Clean"

  type Reply = { uri: str, ver: int, verdict: str }

  // State of the in-progress transaction.
  type Pending = {
    synced: bool,  // the RA VFS holds the target (sync or respawn re-sync done)
    raSaw: str,    // "none" | "Clean": RA verdict that escalated to rustc
    fault: str,    // "none" | RA health when the tx escalated on a fault
    stale: bool,   // the RA decision consumed a stale reply
  }
  pure val NO_PEND: Pending = { synced: false, raSaw: "none", fault: "none", stale: false }

  // Outcome of the latest finished transaction (checked in every state).
  type Decision = {
    outcome: str,      // "none" | "accept" | "reject"
    via: str,          // "none" | "ra" | "rustc" | "cargo"
    truth: str,        // evalRustc(target): ground truth of the snapshot
    raSaw: str,
    stale: bool,
    flagsFresh: bool,  // tier 2/3 ran with flags matching the current dep_fp
    verdict: str,      // the deciding tier's verdict
    compiled: str,     // evalRustc(scratch): oracle on the overlay rustc actually compiled
    fault: str,
    cacheStale: bool,  // tier 3 ran because the crate's cached dep_fp was stale
  }
  pure val NO_DEC: Decision = {
    outcome: "none", via: "none", truth: "Clean", raSaw: "none", stale: false,
    flagsFresh: true, verdict: "Clean", compiled: "Clean", fault: "none", cacheStale: false,
  }

  // ── State ───────────────────────────────────────────────────────────────

  var txs: int
  var phase: str                   // "idle" | "ra" | "rustc"
  var target: str -> int           // target snapshot of the current tx
  var target_crate: str
  var dep_fp: int                  // Cargo.toml + Cargo.lock + upstream .rmeta fingerprint
  var flag_cache: str -> int       // crate -> dep_fp its captured rustc flags were built for
  var health: str                  // "Healthy" | "Indexing" | "Crashed" | "TimedOut"
  var live_daemons: int
  var ra_rss: int
  var vfs: str -> int              // RA in-memory overlays (didOpen / didChange / didClose)
  var doc_version: str -> int      // per-URI, strictly monotonic, never reset (even on close)
  var inflight: Set[Reply]         // diagnostics computed but not yet received
  var published: str -> Reply      // last reply received per URI (may be older than doc_version!)
  var scratch: str -> int          // rustc scratch overlay directory
  var pend: Pending
  var dec: Decision
  var faults: int
  var recycled: bool               // an RSS-budget recycle has happened

  pure def raResponsive(h: str): bool = h == "Healthy" or h == "Indexing"

  // Incremental overlay sync: write every target file, delete every other file unless `leak`.
  pure def syncMap(old: str -> int, snap: str -> int, leak: bool): str -> int = {
    val kept = if (leak) old.keys() else Set()
    snap.keys().union(kept).mapBy(u => if (snap.keys().contains(u)) snap.get(u) else old.get(u))
  }

  pure def bump(ver: str -> int, us: Set[str]): str -> int =
    URIS.mapBy(u => if (us.contains(u)) ver.get(u) + 1 else ver.get(u))

  pure def requests(snap: str -> int, us: Set[str], ver: str -> int): Set[Reply] =
    us.map(u => { uri: u, ver: ver.get(u), verdict: raEval(snap.get(u)) })

  action init = all {
    txs' = 0,
    phase' = "idle",
    target' = Map(),
    target_crate' = "k1",
    dep_fp' = 0,
    flag_cache' = Map(),
    health' = "Healthy",
    live_daemons' = 1,
    ra_rss' = 0,
    vfs' = Map(),
    doc_version' = URIS.mapBy(_ => 0),
    inflight' = Set(),
    published' = Map(),
    scratch' = Map(),
    pend' = NO_PEND,
    dec' = NO_DEC,
    faults' = 0,
    recycled' = false,
  }

  // ── Frame helpers ───────────────────────────────────────────────────────

  action keepTx = all {
    txs' = txs, target' = target, target_crate' = target_crate, scratch' = scratch,
  }
  action keepRa = all {
    health' = health, live_daemons' = live_daemons, ra_rss' = ra_rss, vfs' = vfs,
    doc_version' = doc_version, inflight' = inflight, published' = published,
    faults' = faults, recycled' = recycled,
  }
  action keepDeps = all { dep_fp' = dep_fp, flag_cache' = flag_cache }

  // Finish the current tx with a decision.
  action finish(outcome: str, via: str, stale: bool, flagsFresh: bool, verdict: str,
                cacheStale: bool): bool = all {
    phase' = "idle",
    pend' = NO_PEND,
    dec' = {
      outcome: outcome, via: via, truth: evalRustc(target), raSaw: pend.raSaw, stale: stale,
      flagsFresh: flagsFresh, verdict: verdict, compiled: evalRustc(scratch), fault: pend.fault,
      cacheStale: cacheStale,
    },
  }

  // ── Begin a validation tx: incremental RA VFS sync + rustc scratch sync ──

  action beginTx = {
    nondet snap = SNAPS.oneOf()
    nondet k = CRATES.oneOf()
    val fits = snap.keys().size() <= MAX_VFS_OVERLAYS
    val doSync = fits and raResponsive(health)
    val changed = snap.keys().filter(u => not(vfs.keys().contains(u)) or vfs.get(u) != snap.get(u))
    // Clean shutdown + respawn BEFORE the edit would push RA past its RSS budget.
    val recycle = not(BUG_UNBOUNDED_VFS_LEAK) and ra_rss + changed.size() > MAX_RA_RSS
    val sendTo = if (recycle) snap.keys() else changed
    val newVer = bump(doc_version, sendTo)
    all {
      phase == "idle",
      txs < MAX_TXS,
      txs' = txs + 1,
      phase' = "ra",
      target' = snap,
      target_crate' = k,
      scratch' = syncMap(scratch, snap, BUG_SKIP_VFS_CLEANUP), // BUG: removed files linger
      vfs' =
        if (not(doSync)) vfs
        else if (recycle) snap
        else syncMap(vfs, snap, BUG_UNBOUNDED_VFS_LEAK),      // BUG: never didClose
      doc_version' = if (doSync) newVer else doc_version,
      inflight' =
        if (not(doSync)) inflight
        else if (recycle) requests(snap, sendTo, newVer)
        else inflight.union(requests(snap, sendTo, newVer)),
      published' = published, // client-side map survives the recycle: only the version gate protects
      ra_rss' =
        if (not(doSync)) ra_rss
        else if (recycle) snap.keys().size()
        else ra_rss + changed.size(),
      health' = if (doSync and recycle) "Indexing" else health,
      recycled' = (recycled or (doSync and recycle)),
      live_daemons' = live_daemons,
      faults' = faults,
      pend' = NO_PEND.with("synced", doSync),
      dec' = dec,
      keepDeps,
    }
  }

  // ── Tier 1: rust-analyzer ───────────────────────────────────────────────

  // An in-flight reply arrives (possibly AFTER a newer didChange: out of order).
  action deliver = all {
    inflight != Set(),
    raResponsive(health),
    nondet r = inflight.oneOf()
    all {
      published' = published.put(r.uri, r),
      inflight' = inflight.exclude(Set(r)),
    },
    health' = health, live_daemons' = live_daemons, ra_rss' = ra_rss, vfs' = vfs,
    doc_version' = doc_version, faults' = faults, recycled' = recycled,
    phase' = phase, pend' = pend, dec' = dec,
    keepTx, keepDeps,
  }

  // Replies RA's decision may use: exact current version (BUG: any received version).
  def raReady: bool = target.keys().forall(u => and {
    published.keys().contains(u),
    BUG_STALE_RA_VERSION or published.get(u).ver == doc_version.get(u),
  })
  def raStale: bool = target.keys().exists(u =>
    published.keys().contains(u) and published.get(u).ver < doc_version.get(u))
  def raVerdict: str =
    if (target.keys().exists(u => published.keys().contains(u) and published.get(u).verdict == "TypeError"))
      "TypeError"
    else "Clean"
  def raCanDecide: bool = all { phase == "ra", health == "Healthy", pend.synced, raReady }

  // Fresh RA TypeError: reject immediately without spawning rustc.
  action raFastReject = all {
    raCanDecide,
    raVerdict == "TypeError",
    finish("reject", "ra", raStale, true, "TypeError", false),
    keepTx, keepRa, keepDeps,
  }

  // RA Clean: escalate to Tier 2/3 (RA is blind to borrowck).
  action raEscalateClean = all {
    not(BUG_RA_CERTIFIES_BORROWCK),
    raCanDecide,
    raVerdict == "Clean",
    phase' = "rustc",
    pend' = pend.with("raSaw", "Clean").with("stale", raStale),
    dec' = dec,
    keepTx, keepRa, keepDeps,
  }

  // BUG: RA Clean certifies the commit without rustc.
  action raCertifyClean = all {
    BUG_RA_CERTIFIES_BORROWCK,
    raCanDecide,
    raVerdict == "Clean",
    all {
      finish("accept", "ra", raStale, true, "Clean", false),
    },
    keepTx, keepRa, keepDeps,
  }

  // RA Crashed / TimedOut / Indexing: fail closed by escalating (BUG: accept as 0 diagnostics).
  action raFault = all {
    phase == "ra",
    health != "Healthy",
    if (BUG_FAIL_OPEN_ON_RA_CRASH)
      all {
        phase' = "idle",
        pend' = NO_PEND,
        dec' = NO_DEC.with("outcome", "accept").with("via", "ra").with("truth", evalRustc(target))
                     .with("compiled", evalRustc(scratch)).with("fault", health),
      }
    else
      all { phase' = "rustc", pend' = pend.with("fault", health), dec' = dec },
    keepTx, keepRa, keepDeps,
  }

  // Healthy RA without a usable fresh answer (deadline, over-cap snapshot): escalate.
  action raGiveUp = all {
    phase == "ra",
    health == "Healthy",
    phase' = "rustc",
    pend' = pend,
    dec' = dec,
    keepTx, keepRa, keepDeps,
  }

  // ── Tiers 2 and 3: direct rustc / cargo check ───────────────────────────

  def cached: bool = flag_cache.keys().contains(target_crate)
  def flagsFresh: bool = cached and flag_cache.get(target_crate) == dep_fp
  def flagHit: bool = if (BUG_STALE_RUSTC_FLAGS) cached else flagsFresh

  // Tier 2: invoke rustc directly with the cached flags (no Cargo).
  action rustcDirect = all {
    phase == "rustc",
    flagHit,
    nondet staleVerdict = VERDICTS.oneOf()
    val v = if (flagsFresh) evalRustc(scratch) else staleVerdict
    finish(if (v == "Clean") "accept" else "reject", "rustc", pend.stale, flagsFresh, v, false),
    keepTx, keepRa, keepDeps,
  }

  // Tier 3: cargo check refreshes deps, then re-captures the crate's flags at the current dep_fp
  // (evicting another crate's entry when the cache is full).
  action cargoCheck = all {
    phase == "rustc",
    not(flagHit),
    nondet victim = CRATES.oneOf()
    val needEvict = and {
      not(BUG_UNBOUNDED_VFS_LEAK), // BUG: never evicts a flag-cache entry
      not(cached),
      flag_cache.keys().size() >= MAX_FLAG_CACHE,
    }
    val v = evalRustc(scratch)
    all {
      not(needEvict) or (victim != target_crate and flag_cache.keys().contains(victim)),
      flag_cache' = flag_cache.keys().filter(x => not(needEvict and x == victim))
                      .union(Set(target_crate))
                      .mapBy(x => if (x == target_crate) dep_fp else flag_cache.get(x)),
      finish(if (v == "Clean") "accept" else "reject", "cargo", pend.stale, true, v, cached),
    },
    dep_fp' = dep_fp,
    keepTx, keepRa,
  }

  // ── Environment: manifest edits, daemon lifecycle and faults ────────────

  // Cargo.toml / Cargo.lock / upstream .rmeta change: new dependency fingerprint.
  action editManifest = all {
    dep_fp < MAX_FP,
    dep_fp' = dep_fp + 1,
    flag_cache' = flag_cache,
    phase' = phase, pend' = pend, dec' = dec,
    keepTx, keepRa,
  }

  action indexDone = all {
    health == "Indexing",
    health' = "Healthy",
    live_daemons' = live_daemons, ra_rss' = ra_rss, vfs' = vfs, doc_version' = doc_version,
    inflight' = inflight, published' = published, faults' = faults, recycled' = recycled,
    phase' = phase, pend' = pend, dec' = dec,
    keepTx, keepDeps,
  }

  // The daemon process dies: its VFS, replies and memory are gone.
  action crash = all {
    raResponsive(health),
    faults < MAX_FAULTS,
    health' = "Crashed",
    live_daemons' = live_daemons - 1,
    ra_rss' = 0,
    vfs' = Map(),
    inflight' = Set(),
    published' = published,   // client-side map: stale entries survive, gated by doc_version
    doc_version' = doc_version,
    faults' = faults + 1,
    recycled' = recycled,
    phase' = phase, pend' = pend.with("synced", false), dec' = dec,
    keepTx, keepDeps,
  }

  // The daemon hangs: still alive, never answers.
  action hang = all {
    raResponsive(health),
    faults < MAX_FAULTS,
    health' = "TimedOut",
    faults' = faults + 1,
    live_daemons' = live_daemons, ra_rss' = ra_rss, vfs' = vfs, doc_version' = doc_version,
    inflight' = inflight, published' = published, recycled' = recycled,
    phase' = phase, pend' = pend.with("synced", false), dec' = dec,
    keepTx, keepDeps,
  }

  // Kill a hung daemon (BUG: leak it), spawn a fresh one, and re-open the target if mid-tx.
  action respawn = all {
    health == "Crashed" or health == "TimedOut",
    val afterKill =
      if (health == "TimedOut" and not(BUG_UNBOUNDED_VFS_LEAK)) live_daemons - 1 else live_daemons
    val resync = phase == "ra" and target.keys().size() <= MAX_VFS_OVERLAYS
    val newVer = bump(doc_version, target.keys())
    all {
      live_daemons' = afterKill + 1,
      health' = "Indexing",
      vfs' = if (resync) target else Map(),
      doc_version' = if (resync) newVer else doc_version,
      inflight' = if (resync) requests(target, target.keys(), newVer) else Set(),
      published' = published,
      ra_rss' = if (resync) target.keys().size() else 0,
      pend' = if (phase == "ra") pend.with("synced", resync) else pend,
    },
    faults' = faults, recycled' = recycled,
    phase' = phase, dec' = dec,
    keepTx, keepDeps,
  }

  action stutter = all {
    phase == "idle",
    txs >= MAX_TXS,
    phase' = phase, pend' = pend, dec' = dec,
    keepTx, keepRa, keepDeps,
  }

  action step = any {
    beginTx,
    deliver,
    raFastReject,
    raEscalateClean,
    raCertifyClean,
    raFault,
    raGiveUp,
    rustcDirect,
    cargoCheck,
    editManifest,
    indexDone,
    crash,
    hang,
    respawn,
    stutter,
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  // 1. No reply older than the URI's current doc_version is ever used for a decision; and no
  //    reply (in flight or received) ever claims a version newer than the document.
  val invNoStaleDiagnostics: bool = and {
    not(dec.stale),
    not(pend.stale),
    inflight.forall(r => r.ver <= doc_version.get(r.uri)),
    published.keys().forall(u => published.get(u).ver <= doc_version.get(u)),
  }

  // 2. While RA is answering for the target its VFS is exactly the target, and while rustc runs
  //    its scratch overlay is exactly the target (no leaked edits from earlier txs).
  val invOverlayMatchesSnapshot: bool = and {
    (phase == "ra" and pend.synced and raResponsive(health)) implies vfs == target,
    phase == "rustc" implies scratch == target,
  }

  // 3. Direct rustc never runs with stale cached flags, and its verdict is the rustc oracle on
  //    the overlay it compiled. Cached fingerprints never come from the future.
  val invDirectRustcCoherent: bool = and {
    dec.via == "rustc" implies (dec.flagsFresh and dec.verdict == dec.compiled),
    dec.via == "cargo" implies dec.verdict == dec.compiled,
    flag_cache.keys().forall(c => flag_cache.get(c) <= dep_fp),
  }

  // 4. Commit certification never accepts a TypeError or a BorrowckOnlyError.
  val invSoundCertification: bool = dec.outcome == "accept" implies dec.truth == "Clean"

  // 5. A tx that saw RA Crashed / TimedOut / Indexing is accepted only by rustc/cargo on a
  //    clean snapshot, never on RA's word.
  val invFailClosedOnDaemonFault: bool =
    (dec.outcome == "accept" and dec.fault != "none") implies (dec.via != "ra" and dec.truth == "Clean")

  // 6. Memory and process bounds, across crashes, restarts and RSS recycles.
  val invVfsBounded: bool = vfs.keys().size() <= MAX_VFS_OVERLAYS
  val invFlagCacheBounded: bool = flag_cache.keys().size() <= MAX_FLAG_CACHE
  val invSingleDaemon: bool = live_daemons >= 0 and live_daemons <= 1
  val invRssBounded: bool = ra_rss <= MAX_RA_RSS
  val invMemoryAndProcessBounded: bool = and {
    invVfsBounded,
    invFlagCacheBounded,
    invSingleDaemon,
    invRssBounded,
  }

  val invAll: bool = and {
    invNoStaleDiagnostics,
    invOverlayMatchesSnapshot,
    invDirectRustcCoherent,
    invSoundCertification,
    invFailClosedOnDaemonFault,
    invMemoryAndProcessBounded,
  }

  // ── Reachability witnesses (non-vacuity) ────────────────────────────────

  // Warm direct rustc certifies from cached flags (no cargo).
  val obsDirectRustcFastHit: bool = dec.via == "rustc" and dec.outcome == "accept"
  // A manifest/dep change made the cached flags stale; cargo refreshed them and accepted.
  val obsFlagInvalidatedAndRefreshed: bool = and {
    dec.via == "cargo", dec.cacheStale, dec.outcome == "accept",
    flag_cache.keys().contains(target_crate), flag_cache.get(target_crate) == dep_fp,
  }
  // Warm RA rejects a TypeError without spawning rustc.
  val obsRaFastReject: bool = dec.via == "ra" and dec.outcome == "reject" and dec.truth == "TypeError"
  // RA said Clean on a borrowck-only error; direct rustc caught and rejected it.
  val obsBorrowckCaughtByRustc: bool = and {
    dec.raSaw == "Clean", dec.truth == "BorrowckOnlyError", dec.via == "rustc",
    dec.outcome == "reject",
  }
  // RA crashed, the tx escalated fail-closed, and a single fresh daemon is back.
  val obsRaCrashRecovered: bool = and {
    dec.fault == "Crashed", dec.outcome != "none", dec.via != "ra",
    raResponsive(health), live_daemons == 1,
  }
  // RA hit its RSS budget, was recycled, and stays within budget with one daemon.
  val obsRaRecycledAtRssBudget: bool = and {
    recycled, ra_rss <= MAX_RA_RSS, raResponsive(health), live_daemons == 1, txs >= 2,
  }
}

module rust_real {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = false, BUG_SKIP_VFS_CLEANUP = false, BUG_STALE_RUSTC_FLAGS = false,
    BUG_RA_CERTIFIES_BORROWCK = false, BUG_FAIL_OPEN_ON_RA_CRASH = false, BUG_UNBOUNDED_VFS_LEAK = false,
  ).*
}

module rust_bug_accept_stale_ra_version {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = true, BUG_SKIP_VFS_CLEANUP = false, BUG_STALE_RUSTC_FLAGS = false,
    BUG_RA_CERTIFIES_BORROWCK = false, BUG_FAIL_OPEN_ON_RA_CRASH = false, BUG_UNBOUNDED_VFS_LEAK = false,
  ).*
}

module rust_bug_skip_vfs_cleanup {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = false, BUG_SKIP_VFS_CLEANUP = true, BUG_STALE_RUSTC_FLAGS = false,
    BUG_RA_CERTIFIES_BORROWCK = false, BUG_FAIL_OPEN_ON_RA_CRASH = false, BUG_UNBOUNDED_VFS_LEAK = false,
  ).*
}

module rust_bug_stale_rustc_flags {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = false, BUG_SKIP_VFS_CLEANUP = false, BUG_STALE_RUSTC_FLAGS = true,
    BUG_RA_CERTIFIES_BORROWCK = false, BUG_FAIL_OPEN_ON_RA_CRASH = false, BUG_UNBOUNDED_VFS_LEAK = false,
  ).*
}

module rust_bug_ra_certifies_borrowck {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = false, BUG_SKIP_VFS_CLEANUP = false, BUG_STALE_RUSTC_FLAGS = false,
    BUG_RA_CERTIFIES_BORROWCK = true, BUG_FAIL_OPEN_ON_RA_CRASH = false, BUG_UNBOUNDED_VFS_LEAK = false,
  ).*
}

module rust_bug_fail_open_on_ra_crash {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = false, BUG_SKIP_VFS_CLEANUP = false, BUG_STALE_RUSTC_FLAGS = false,
    BUG_RA_CERTIFIES_BORROWCK = false, BUG_FAIL_OPEN_ON_RA_CRASH = true, BUG_UNBOUNDED_VFS_LEAK = false,
  ).*
}

module rust_bug_unbounded_vfs_leak {
  import rust_validator_core(
    BUG_STALE_RA_VERSION = false, BUG_SKIP_VFS_CLEANUP = false, BUG_STALE_RUSTC_FLAGS = false,
    BUG_RA_CERTIFIES_BORROWCK = false, BUG_FAIL_OPEN_ON_RA_CRASH = false, BUG_UNBOUNDED_VFS_LEAK = true,
  ).*
}
