// -*- mode: Bluespec; -*-
// SACE v3 — Model 19: generic passthrough text containers (`text = builtin`) mixed atomically with
// code symbols, and warm per-slot `CARGO_TARGET_DIR` isolation for concurrent `run_tests` (issue #3)
//
// Two independent cores (separate state spaces, so each stays exhaustive under TLC in seconds):
//
// ── twr_text_core: routing priority, fail-closed, atomic mixed commits, lossless round-trip ──────
//
// Router (`spawn_adapters` + `RouterAdapter`): a container's owner is decided by its extension.
//   1. a registered LANGUAGE adapter for the extension always wins (`.rs` -> rust, `.md` ->
//      markdown), even when `text = builtin` is configured;
//   2. otherwise, iff `text = builtin` is configured, the generic passthrough TEXT adapter owns it
//      (`Cargo.toml`, `.lean`, `.qnt`, `.tla`, ...: stored verbatim, no symbols, no refs);
//   3. otherwise the container is rejected (fail closed: an unconfigured extension never enters
//      the graph silently).
//
// Mixed transactions: one tx may stage code-symbol writes (`S` in `lib.rs`) AND text-container
// writes (`Cargo.toml`, a new `Spec.lean`). The coupling the model checks is the manifest edge:
// `uses(S) ⊆ features(Cargo.toml)` (cargo must build HEAD). Phase 1 validates the overlay on the
// pinned base; Phase 2 (atomic, under the lock, against HEAD) applies EVERY write (code + text)
// in one step and rejects:
//   * write-write conflicts on every written object, text containers included;
//   * the manifest dependency edge: a tx writing `S` when `Cargo.toml` changed on HEAD since its
//     base, or writing `Cargo.toml` when `S` changed on HEAD since its base.
// Versions are stamped by the committing seq and never reset.
//
// Lossless: the text adapter stores the agent's bytes verbatim (CRLF, BOM, no trailing newline,
// ...; modeled by the `crlf` bit), so export(HEAD) == the bytes the agent authored, and re-import
// of the export is the identity (sync_from_git of an unchanged export is a no-op).
//
// Sizes: 2 agents, <= 2 txs, <= 2 ops per tx; containers lib.rs (rust, live), Cargo.toml (text,
// live iff text=builtin), README.md (markdown, fresh), Spec.lean (unconfigured ext, fresh);
// features {f1, f2}; bytes = (features, crlf).
//
//   1. invLanguageWins      every live container whose extension has a registered language adapter
//                           is owned by that adapter; `text` only ever owns adapter-less extensions
//   2. invFailClosed        every live container has a real owner, and `text` owns one only when
//                           `text = builtin` is configured
//   3. invMixedAtomic       HEAD builds: uses(S) ⊆ features(Cargo.toml) — never a half-applied
//                           code+manifest commit, never a lost manifest update
//   4. invTextLossless      every live text container's HEAD bytes == the bytes last authored for
//                           it, and import(export(bytes)) == bytes
//
// ── twr_runner_core: warm per-slot CARGO_TARGET_DIR isolation ─────────────────────────────────────
//
// `TestSlotPool` (2 slots) serves 3 concurrent Cargo `run_tests` (r1, r2, r3, each testing its own
// snapshot). `acquire` hands out the LOWEST free slot (blocks while none is free); slot `i` builds
// into `slot_target_dir(i)` = `<isolated temp dir>/slot-i`, OUTSIDE repo_root and persistent across
// runs (warm, incremental); the `TestSlot` guard is held for the whole run (plan + command) and
// returned on drop. A run: acquire -> compile (writes its test binary into its target dir) ->
// execute (runs the binary found there, returns the slot) -> idle again.
//
//   5. invSlotExclusive        active runs hold pairwise distinct slots, none of them free
//   6. invTargetDirExclusive   active runs build into pairwise distinct target dirs
//   7. invNoCrossContamination every finished run executed the binary of ITS OWN snapshot
//   8. invRepoRootPristine     repo_root is never written and no active run targets a dir in it
//
// Planted bugs (each a TLC [violation] of its target invariant, every other invariant intact):
//   twr_text_bug_text_shadows_language  text fallback consulted BEFORE language adapters (README.md
//                                       becomes an opaque text blob)          -> invLanguageWins
//   twr_text_bug_text_fail_open         unconfigured extension accepted as text although
//                                       `text = builtin` is absent            -> invFailClosed
//   twr_text_bug_split_text_commit      Phase 2 applies code writes, text writes land in a later
//                                       separate step (non-atomic)            -> invMixedAtomic
//   twr_text_bug_skip_text_conflict     Phase 2 version-checks code symbols only: text containers
//                                       and the manifest edge are invisible  -> invMixedAtomic
//   twr_text_bug_text_normalize         text import normalizes line endings   -> invTextLossless
//   twr_runner_bug_shared_target_dir    every slot builds into ONE per-repo target dir
//                                       -> invTargetDirExclusive, invNoCrossContamination
//   twr_runner_bug_slot_dir_in_repo_root slot dirs joined onto repo_root/target -> invRepoRootPristine
//   twr_runner_bug_release_slot_early   slot guard dropped after planning, before the cargo command
//                                       -> invSlotExclusive, invTargetDirExclusive,
//                                          invNoCrossContamination

module twr_text_core {
  const TEXT_BUILTIN: bool
  const BUG_TEXT_SHADOWS_LANGUAGE: bool
  const BUG_TEXT_FAIL_OPEN: bool
  const BUG_SPLIT_TEXT_COMMIT: bool
  const BUG_SKIP_TEXT_CONFLICT: bool
  const BUG_TEXT_NORMALIZE: bool

  // ── Sizes ───────────────────────────────────────────────────────────────

  pure val AGENTS: Set[str] = Set("A", "B")
  pure val CTRS: Set[str] = Set("lib.rs", "Cargo.toml", "README.md", "Spec.lean")
  pure val EXT: str -> str = Map("lib.rs" -> "rs", "Cargo.toml" -> "toml", "README.md" -> "md", "Spec.lean" -> "lean")
  // Registered language adapters (`[adapters]` of sace.toml); `toml` / `lean` have none.
  pure val LANG: str -> str = Map("rs" -> "rust", "md" -> "markdown")
  pure val MANIFEST: str = "Cargo.toml"
  // Features cargo sees when Cargo.toml is not a graph container (plain on-disk scaffolding).
  pure val DISK_FEATS: Set[str] = Set("f1", "f2")
  pure val FEATS: Set[Set[str]] = Set(Set("f1"), Set("f1", "f2"))
  pure val MAX_OPS: int = 2
  pure val MAX_TXS: int = 2

  // ── Records ─────────────────────────────────────────────────────────────

  type Bytes = { feats: Set[str], crlf: bool }
  // `owner`: "rust" | "markdown" | "text" | "" (not in the graph)
  type Ctr = { live: bool, owner: str, bytes: Bytes, ver: int }
  type Ctrs = str -> Ctr
  type Sym = { uses: Set[str], ver: int }
  type Tx = {
    phase: str,           // "Idle" | "Open" | "Checked"
    baseC: Ctrs,          // pinned HEAD at begin
    baseS: Sym,
    wc: str -> Ctr,       // staged container writes (create / text edit)
    raw: str -> Bytes,    // the bytes the agent handed in for each staged text container
    symW: bool,           // `S` written?
    sym: Sym,
    ops: int,
  }
  type Seen = {
    langWins: bool, textFallback: bool, unconfiguredRejected: bool, mixedAtomic: bool,
    crlfRoundTrip: bool, manifestRaceCaught: bool, codeWithoutManifestRejected: bool,
  }

  pure val BLANK: Bytes = { feats: Set(), crlf: false }
  pure val BYTES: Set[Bytes] = tuples(FEATS, Set(false, true)).map(p => { feats: p._1, crlf: p._2 })
  pure val CTRS0: Ctrs = CTRS.mapBy(c =>
    if (c == "lib.rs") { live: true, owner: "rust", bytes: BLANK, ver: 0 }
    else if (c == MANIFEST)
      { live: TEXT_BUILTIN, owner: if (TEXT_BUILTIN) "text" else "", bytes: { feats: Set("f1", "f2"), crlf: false }, ver: 0 }
    else { live: false, owner: "", bytes: BLANK, ver: 0 })
  pure val SYM0: Sym = { uses: Set("f1"), ver: 0 }
  pure val IDLE: Tx = { phase: "Idle", baseC: CTRS0, baseS: SYM0, wc: Map(), raw: Map(), symW: false, sym: SYM0, ops: 0 }
  pure val SEEN0: Seen = {
    langWins: false, textFallback: false, unconfiguredRejected: false, mixedAtomic: false,
    crlfRoundTrip: false, manifestRaceCaught: false, codeWithoutManifestRejected: false,
  }

  // ── Router ──────────────────────────────────────────────────────────────

  pure def route(ext: str): str =
    if (BUG_TEXT_SHADOWS_LANGUAGE and TEXT_BUILTIN) "text"            // BUG: fallback checked first
    else if (LANG.keys().contains(ext)) LANG.get(ext)                  // language adapters win
    else if (TEXT_BUILTIN or BUG_TEXT_FAIL_OPEN) "text"                // BUG (fail-open): no config
    else "reject"                                                      // fail closed

  // Text import (`ingest`) / export (`render`): the export renders the stored bytes verbatim.
  pure def ingest(b: Bytes): Bytes = if (BUG_TEXT_NORMALIZE) { ...b, crlf: false } else b
  pure def render(b: Bytes): Bytes = b

  // ── Snapshot algebra ────────────────────────────────────────────────────

  pure def has(m: str -> Ctr, c: str): bool = m.keys().contains(c)
  pure def overlay(s: Ctrs, w: str -> Ctr): Ctrs = CTRS.mapBy(c => if (has(w, c)) w.get(c) else s.get(c))
  pure def isText(r: Ctr): bool = r.live and r.owner == "text"
  pure def manifestFeats(cs: Ctrs): Set[str] =
    if (isText(cs.get(MANIFEST))) cs.get(MANIFEST).bytes.feats else DISK_FEATS
  pure def builds(cs: Ctrs, s: Sym): bool = s.uses.subseteq(manifestFeats(cs))

  // ── State ───────────────────────────────────────────────────────────────

  var ctrs: Ctrs
  var symS: Sym
  var seq: int
  var txs: int
  var tx: str -> Tx
  var authored: str -> Bytes      // ghost: the bytes last authored (committed) for each container
  var pending: str -> Ctr         // BUG_SPLIT_TEXT_COMMIT only: text writes not yet applied
  var pendingRaw: str -> Bytes
  var seen: Seen

  action init = all {
    ctrs' = CTRS0,
    symS' = SYM0,
    seq' = 0,
    txs' = 0,
    tx' = AGENTS.mapBy(_ => IDLE),
    authored' = CTRS.mapBy(c => CTRS0.get(c).bytes),
    pending' = Map(),
    pendingRaw' = Map(),
    seen' = SEEN0,
  }

  action onlyTxS(t: str -> Tx, s: Seen): bool = all {
    tx' = t, seen' = s,
    ctrs' = ctrs, symS' = symS, seq' = seq, txs' = txs,
    authored' = authored, pending' = pending, pendingRaw' = pendingRaw,
  }
  action onlyTx(t: str -> Tx): bool = onlyTxS(t, seen)

  // ── Staging (each tool call is one op) ──────────────────────────────────

  def viewC(a: str): Ctrs = overlay(tx.get(a).baseC, tx.get(a).wc)
  def viewS(a: str): Sym = if (tx.get(a).symW) tx.get(a).sym else tx.get(a).baseS
  def openTx(a: str): bool = tx.get(a).phase == "Open" and tx.get(a).ops < MAX_OPS

  action beginTx(a: str): bool = all {
    tx.get(a).phase == "Idle",
    txs < MAX_TXS,
    tx' = tx.set(a, { ...IDLE, phase: "Open", baseC: ctrs, baseS: symS }),
    txs' = txs + 1,
    seen' = seen,
    ctrs' = ctrs, symS' = symS, seq' = seq,
    authored' = authored, pending' = pending, pendingRaw' = pendingRaw,
  }

  // create_container: the router picks the owner from the extension.
  action createCtr(a: str, c: str, b: Bytes): bool = {
    val t = tx.get(a)
    val r = viewC(a).get(c)
    val o = route(EXT.get(c))
    all {
      openTx(a),
      not(r.live),
      if (o == "reject")
        // the tool call errors; nothing is staged
        onlyTxS(tx, { ...seen, unconfiguredRejected: true })
      else if (o == "text")
        onlyTx(tx.set(a, { ...t, wc: t.wc.put(c, { ...r, live: true, owner: o, bytes: ingest(b) }),
                                  raw: t.raw.put(c, b), ops: t.ops + 1 }))
      else all {
        b == BLANK,   // a code container's body is its symbols, not passthrough bytes
        onlyTx(tx.set(a, { ...t, wc: t.wc.put(c, { ...r, live: true, owner: o, bytes: BLANK }), ops: t.ops + 1 })),
      },
    }
  }

  // write_container on a passthrough text container: replace its bytes.
  action writeText(a: str, c: str, b: Bytes): bool = {
    val t = tx.get(a)
    val r = viewC(a).get(c)
    // the bytes the agent currently sees for `c` (its own staged raw bytes, else the stored ones)
    val cur = if (t.raw.keys().contains(c)) t.raw.get(c) else r.bytes
    all {
      openTx(a),
      isText(r),
      b != cur,
      onlyTx(tx.set(a, { ...t, wc: t.wc.put(c, { ...r, bytes: ingest(b) }), raw: t.raw.put(c, b), ops: t.ops + 1 })),
    }
  }

  // write_symbol on the Rust symbol `S`: change the cargo features it uses.
  action writeSym(a: str, u: Set[str]): bool = {
    val t = tx.get(a)
    all {
      openTx(a),
      viewS(a).uses != u,
      onlyTx(tx.set(a, { ...t, symW: true, sym: { ...viewS(a), uses: u }, ops: t.ops + 1 })),
    }
  }

  // ── Commit: Phase 1 (outside the lock, on the pinned base) ──────────────

  action phase1(a: str): bool = {
    val t = tx.get(a)
    val afterC = overlay(t.baseC, t.wc)
    val afterS = if (t.symW) t.sym else t.baseS
    all {
      t.phase == "Open",
      t.ops > 0,
      if (builds(afterC, afterS)) onlyTx(tx.set(a, { ...t, phase: "Checked" }))
      else onlyTxS(tx.set(a, IDLE), { ...seen,
        codeWithoutManifestRejected: seen.codeWithoutManifestRejected or (t.symW and not(has(t.wc, MANIFEST))) }),
    }
  }

  // ── Commit: Phase 2 (atomic, under the lock, against HEAD) ──────────────

  action phase2(a: str): bool = {
    val t = tx.get(a)
    val w = t.wc.keys()
    val stamp = seq + 1
    def changedC(c: str): bool = ctrs.get(c).ver != t.baseC.get(c).ver
    val changedS = symS.ver != t.baseS.ver
    // BUG_SKIP_TEXT_CONFLICT: text containers are invisible to Phase 2
    def visible(c: str): bool = not(BUG_SKIP_TEXT_CONFLICT and t.wc.get(c).owner == "text")
    val conflict = (t.symW and changedS) or w.exists(c => visible(c) and changedC(c))
    val manifestEdge = not(BUG_SKIP_TEXT_CONFLICT) and
      ((t.symW and changedC(MANIFEST)) or (has(t.wc, MANIFEST) and changedS))
    val deferred = if (BUG_SPLIT_TEXT_COMMIT) w.filter(c => t.wc.get(c).owner == "text") else Set()
    val nowW = w.exclude(deferred)
    val afterC = CTRS.mapBy(c => if (nowW.contains(c)) { ...t.wc.get(c), ver: stamp } else ctrs.get(c))
    val afterS = if (t.symW) { ...t.sym, ver: stamp } else symS
    val nowRaw = t.raw.keys().filter(c => nowW.contains(c))
    val fullC = CTRS.mapBy(c => if (w.contains(c)) { ...t.wc.get(c), ver: stamp } else ctrs.get(c))
    val crlfLanded = t.raw.keys().exists(c => t.raw.get(c).crlf and nowW.contains(c) and afterC.get(c).bytes.crlf)
    all {
      t.phase == "Checked",
      pending == Map(),
      if (conflict or manifestEdge)
        onlyTxS(tx.set(a, IDLE), { ...seen,
          manifestRaceCaught: seen.manifestRaceCaught or (not(conflict) and manifestEdge and not(builds(fullC, afterS))) })
      else all {
        ctrs' = afterC,
        symS' = afterS,
        seq' = stamp,
        txs' = txs,
        tx' = tx.set(a, IDLE),
        authored' = CTRS.mapBy(c => if (nowRaw.contains(c)) t.raw.get(c) else authored.get(c)),
        pending' = deferred.mapBy(c => { ...t.wc.get(c), ver: stamp }),
        pendingRaw' = t.raw.keys().filter(c => deferred.contains(c)).mapBy(c => t.raw.get(c)),
        seen' = { ...seen,
          langWins: seen.langWins or (TEXT_BUILTIN and nowW.exists(c => LANG.keys().contains(EXT.get(c)) and
            not(ctrs.get(c).live) and afterC.get(c).owner == LANG.get(EXT.get(c)))),
          textFallback: seen.textFallback or nowW.exists(c => EXT.get(c) == "lean" and isText(afterC.get(c))),
          mixedAtomic: seen.mixedAtomic or (t.symW and has(t.wc, MANIFEST) and nowW.contains(MANIFEST) and
            afterS.uses != symS.uses and afterC.get(MANIFEST).bytes.feats != ctrs.get(MANIFEST).bytes.feats and
            builds(afterC, afterS)),
          crlfRoundTrip: seen.crlfRoundTrip or crlfLanded,
        },
      },
    }
  }

  // BUG_SPLIT_TEXT_COMMIT only: the deferred text writes land in a separate, later step.
  action flushText: bool = all {
    pending != Map(),
    ctrs' = CTRS.mapBy(c => if (has(pending, c)) pending.get(c) else ctrs.get(c)),
    authored' = CTRS.mapBy(c => if (pendingRaw.keys().contains(c)) pendingRaw.get(c) else authored.get(c)),
    pending' = Map(),
    pendingRaw' = Map(),
    symS' = symS, seq' = seq, txs' = txs, tx' = tx, seen' = seen,
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = any {
    flushText,
    nondet a = AGENTS.oneOf()
    any {
      beginTx(a),
      nondet c = CTRS.oneOf()
      nondet b = BYTES.union(Set(BLANK)).oneOf()
      createCtr(a, c, b),
      nondet c = CTRS.oneOf()
      nondet b = BYTES.oneOf()
      writeText(a, c, b),
      nondet u = FEATS.oneOf()
      writeSym(a, u),
      phase1(a),
      phase2(a),
    },
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invLanguageWins: bool = CTRS.forall(c => ctrs.get(c).live implies all {
    LANG.keys().contains(EXT.get(c)) implies ctrs.get(c).owner == LANG.get(EXT.get(c)),
    ctrs.get(c).owner == "text" implies not(LANG.keys().contains(EXT.get(c))),
  })
  val invFailClosed: bool = CTRS.forall(c => ctrs.get(c).live implies all {
    Set("rust", "markdown", "text").contains(ctrs.get(c).owner),
    ctrs.get(c).owner == "text" implies TEXT_BUILTIN,
  })
  val invMixedAtomic: bool = builds(ctrs, symS)
  val invTextLossless: bool = CTRS.forall(c => isText(ctrs.get(c)) implies all {
    render(ctrs.get(c).bytes) == authored.get(c),
    ingest(render(ctrs.get(c).bytes)) == ctrs.get(c).bytes,
  })

  val invAll: bool = all { invLanguageWins, invFailClosed, invMixedAtomic, invTextLossless }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  // README.md created with `text = builtin` configured lands owned by the markdown adapter
  val obsLanguageWinsOverText: bool = seen.langWins
  // a `.lean` file (no language adapter) lands as a passthrough text container
  val obsTextFallbackLanded: bool = seen.textFallback
  // without `text = builtin`, creating an unconfigured-extension container is refused
  val obsUnconfiguredRejected: bool = seen.unconfiguredRejected
  // one commit changes S's features AND Cargo.toml's features together, HEAD builds
  val obsMixedCommitAtomic: bool = seen.mixedAtomic
  // CRLF bytes committed and exported verbatim
  val obsCrlfRoundTrip: bool = seen.crlfRoundTrip
  // concurrent manifest edit vs code edit (no write-write overlap) caught at Phase 2
  val obsManifestRaceCaught: bool = seen.manifestRaceCaught
  // a code edit needing a feature its manifest lacks is rejected at Phase 1
  val obsCodeWithoutManifestRejected: bool = seen.codeWithoutManifestRejected
}

module twr_runner_core {
  const BUG_SHARED_TARGET_DIR: bool
  const BUG_SLOT_DIR_IN_REPO_ROOT: bool
  const BUG_RELEASE_SLOT_EARLY: bool

  // ── Sizes ───────────────────────────────────────────────────────────────

  pure val RUNS: Set[str] = Set("r1", "r2", "r3")
  pure val SLOTS: Set[int] = Set(0, 1)
  pure val SNAP: str -> str = Map("r1" -> "s1", "r2" -> "s2", "r3" -> "s3")
  pure val DIRS: Set[str] = Set("tmp/slot-0", "tmp/slot-1", "tmp/shared", "repo/target/slot-0", "repo/target/slot-1")
  pure val IN_REPO: Set[str] = Set("repo/target/slot-0", "repo/target/slot-1")
  pure val REPO0: Set[str] = Set("repo/Cargo.toml", "repo/src/lib.rs")

  type Run = { phase: str, slot: int, dir: str, saw: str }   // "Idle" | "Planned" | "Built" | "Done"
  pure val IDLE_RUN: Run = { phase: "Idle", slot: -1, dir: "", saw: "" }

  // `slot_target_dir(repo_root, i)`
  pure def slotDir(i: int): str =
    if (BUG_SHARED_TARGET_DIR) "tmp/shared"                                    // BUG: no slot suffix
    else if (BUG_SLOT_DIR_IN_REPO_ROOT) (if (i == 0) "repo/target/slot-0" else "repo/target/slot-1")
    else if (i == 0) "tmp/slot-0" else "tmp/slot-1"

  pure def active(r: Run): bool = r.phase == "Planned" or r.phase == "Built"

  // ── State ───────────────────────────────────────────────────────────────

  var runs: str -> Run
  var free: Set[int]
  var bins: str -> str           // target dir -> snapshot whose test binary it holds ("" = cold)
  var repoFiles: Set[str]
  var warmHit: bool
  var blocked: bool
  var concurrentIsolated: bool

  action init = all {
    runs' = RUNS.mapBy(_ => IDLE_RUN),
    free' = SLOTS,
    bins' = DIRS.mapBy(_ => ""),
    repoFiles' = REPO0,
    warmHit' = false,
    blocked' = false,
    concurrentIsolated' = false,
  }

  // TestSlotPool::acquire: the LOWEST free slot.
  action acquire(r: str): bool = {
    val i = free.fold(99, (m, k) => if (k < m) k else m)
    all {
      runs.get(r).phase == "Idle",
      free != Set(),
      runs' = runs.set(r, { phase: "Planned", slot: i, dir: slotDir(i), saw: "" }),
      free' = free.exclude(Set(i)),
      bins' = bins, repoFiles' = repoFiles, warmHit' = warmHit, blocked' = blocked,
      concurrentIsolated' = concurrentIsolated,
    }
  }

  // acquire() blocks while every slot is taken.
  action waitBusy(r: str): bool = all {
    runs.get(r).phase == "Idle",
    free == Set(),
    not(blocked),
    blocked' = true,
    runs' = runs, free' = free, bins' = bins, repoFiles' = repoFiles, warmHit' = warmHit,
    concurrentIsolated' = concurrentIsolated,
  }

  // cargo test --no-run into CARGO_TARGET_DIR = run.dir (incremental if the dir is warm).
  action compile(r: str): bool = {
    val x = runs.get(r)
    val others = RUNS.exclude(Set(r)).filter(o => runs.get(o).phase == "Built")
    all {
      x.phase == "Planned",
      runs' = runs.set(r, { ...x, phase: "Built" }),
      free' = if (BUG_RELEASE_SLOT_EARLY) free.union(Set(x.slot)) else free,   // BUG: guard dropped
      bins' = bins.set(x.dir, SNAP.get(r)),
      repoFiles' = if (IN_REPO.contains(x.dir)) repoFiles.union(Set(x.dir)) else repoFiles,
      warmHit' = (warmHit or bins.get(x.dir) != ""),
      blocked' = blocked,
      concurrentIsolated' = (concurrentIsolated or others.exists(o => runs.get(o).dir != x.dir)),
    }
  }

  // run the test binary found in the target dir, then drop the TestSlot guard.
  action execute(r: str): bool = {
    val x = runs.get(r)
    all {
      x.phase == "Built",
      runs' = runs.set(r, { ...x, phase: "Done", saw: bins.get(x.dir) }),
      free' = if (BUG_RELEASE_SLOT_EARLY) free else free.union(Set(x.slot)),
      bins' = bins, repoFiles' = repoFiles, warmHit' = warmHit, blocked' = blocked,
      concurrentIsolated' = concurrentIsolated,
    }
  }

  action reset(r: str): bool = all {
    runs.get(r).phase == "Done",
    runs' = runs.set(r, IDLE_RUN),
    free' = free, bins' = bins, repoFiles' = repoFiles, warmHit' = warmHit, blocked' = blocked,
    concurrentIsolated' = concurrentIsolated,
  }

  action step = {
    nondet r = RUNS.oneOf()
    any { acquire(r), waitBusy(r), compile(r), execute(r), reset(r) }
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invSlotExclusive: bool = RUNS.forall(r => active(runs.get(r)) implies all {
    not(free.contains(runs.get(r).slot)),
    RUNS.forall(o => (o != r and active(runs.get(o))) implies runs.get(o).slot != runs.get(r).slot),
  })
  val invTargetDirExclusive: bool = RUNS.forall(r => active(runs.get(r)) implies
    RUNS.forall(o => (o != r and active(runs.get(o))) implies runs.get(o).dir != runs.get(r).dir))
  val invNoCrossContamination: bool = RUNS.forall(r => runs.get(r).phase == "Done" implies runs.get(r).saw == SNAP.get(r))
  val invRepoRootPristine: bool = all {
    repoFiles == REPO0,
    RUNS.forall(r => active(runs.get(r)) implies not(IN_REPO.contains(runs.get(r).dir))),
  }

  val invAll: bool = all { invSlotExclusive, invTargetDirExclusive, invNoCrossContamination, invRepoRootPristine }

  // ── Reachability witnesses ──────────────────────────────────────────────

  // a later run on the same slot finds that slot's target dir warm (incremental build)
  val obsWarmReuse: bool = warmHit
  // a third concurrent run blocks while both slots are held
  val obsBlockedOnBusySlot: bool = blocked
  // two runs built concurrently, each into its own private target dir
  val obsConcurrentSlotsIsolated: bool = concurrentIsolated
}

// ── Text configs ──────────────────────────────────────────────────────────

module twr_text_real {
  import twr_text_core(
    TEXT_BUILTIN = true, BUG_TEXT_SHADOWS_LANGUAGE = false, BUG_TEXT_FAIL_OPEN = false,
    BUG_SPLIT_TEXT_COMMIT = false, BUG_SKIP_TEXT_CONFLICT = false, BUG_TEXT_NORMALIZE = false,
  ).*
}

// `text = builtin` absent: unconfigured extensions fail closed.
module twr_text_real_no_text {
  import twr_text_core(
    TEXT_BUILTIN = false, BUG_TEXT_SHADOWS_LANGUAGE = false, BUG_TEXT_FAIL_OPEN = false,
    BUG_SPLIT_TEXT_COMMIT = false, BUG_SKIP_TEXT_CONFLICT = false, BUG_TEXT_NORMALIZE = false,
  ).*
}

module twr_text_bug_text_shadows_language {
  import twr_text_core(
    TEXT_BUILTIN = true, BUG_TEXT_SHADOWS_LANGUAGE = true, BUG_TEXT_FAIL_OPEN = false,
    BUG_SPLIT_TEXT_COMMIT = false, BUG_SKIP_TEXT_CONFLICT = false, BUG_TEXT_NORMALIZE = false,
  ).*
}

module twr_text_bug_text_fail_open {
  import twr_text_core(
    TEXT_BUILTIN = false, BUG_TEXT_SHADOWS_LANGUAGE = false, BUG_TEXT_FAIL_OPEN = true,
    BUG_SPLIT_TEXT_COMMIT = false, BUG_SKIP_TEXT_CONFLICT = false, BUG_TEXT_NORMALIZE = false,
  ).*
}

module twr_text_bug_split_text_commit {
  import twr_text_core(
    TEXT_BUILTIN = true, BUG_TEXT_SHADOWS_LANGUAGE = false, BUG_TEXT_FAIL_OPEN = false,
    BUG_SPLIT_TEXT_COMMIT = true, BUG_SKIP_TEXT_CONFLICT = false, BUG_TEXT_NORMALIZE = false,
  ).*
}

module twr_text_bug_skip_text_conflict {
  import twr_text_core(
    TEXT_BUILTIN = true, BUG_TEXT_SHADOWS_LANGUAGE = false, BUG_TEXT_FAIL_OPEN = false,
    BUG_SPLIT_TEXT_COMMIT = false, BUG_SKIP_TEXT_CONFLICT = true, BUG_TEXT_NORMALIZE = false,
  ).*
}

module twr_text_bug_text_normalize {
  import twr_text_core(
    TEXT_BUILTIN = true, BUG_TEXT_SHADOWS_LANGUAGE = false, BUG_TEXT_FAIL_OPEN = false,
    BUG_SPLIT_TEXT_COMMIT = false, BUG_SKIP_TEXT_CONFLICT = false, BUG_TEXT_NORMALIZE = true,
  ).*
}

// ── Runner configs ────────────────────────────────────────────────────────

module twr_runner_real {
  import twr_runner_core(BUG_SHARED_TARGET_DIR = false, BUG_SLOT_DIR_IN_REPO_ROOT = false, BUG_RELEASE_SLOT_EARLY = false).*
}

module twr_runner_bug_shared_target_dir {
  import twr_runner_core(BUG_SHARED_TARGET_DIR = true, BUG_SLOT_DIR_IN_REPO_ROOT = false, BUG_RELEASE_SLOT_EARLY = false).*
}

module twr_runner_bug_slot_dir_in_repo_root {
  import twr_runner_core(BUG_SHARED_TARGET_DIR = false, BUG_SLOT_DIR_IN_REPO_ROOT = true, BUG_RELEASE_SLOT_EARLY = false).*
}

module twr_runner_bug_release_slot_early {
  import twr_runner_core(BUG_SHARED_TARGET_DIR = false, BUG_SLOT_DIR_IN_REPO_ROOT = false, BUG_RELEASE_SLOT_EARLY = true).*
}
