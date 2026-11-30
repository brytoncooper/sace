// -*- mode: Bluespec; -*-
// SACE v3 — Model 14: scale & discovery upgrades surfaced by real-world monorepo field testing
//
//   (a) transitive barrel re-export + workspace alias resolution, with explicit `Unresolved`
//       import edges (`callers_complete_or_flagged`: never "0 callers, coverage complete" when an
//       alias / barrel chain could not be resolved), cycle-safe (`M1 -> M2 -> M1`);
//   (b) atomic `rename_symbol`: the definition's `display_name` AND every live caller's reference
//       are rewritten in ONE transaction; Phase 2 rejects a concurrent tx whose caller still uses
//       the old name;
//   (c) sparse overlay `run_tests`: untouched dirs are symlinked and untouched files hardlinked
//       from `repo_root`; changed / created files are written as FRESH inodes (unlink-and-write);
//       deleted files are omitted. `repo_root` is never mutated and the sandbox reads exactly the
//       full projection;
//   (d) the incremental O(k) BM25 search index `head_search_fts`: ONE FTS5 row per symbol holding
//       its camelCase-split name tokens, path tokens and doc tokens; every commit DELETEs and
//       re-INSERTs only the k written symbol ids (renames, moves, creates, deletes);
//   plus the `external_imports` wipe guard (`confirm_clear`).
//
// Proven unbounded in `proofs/SACE/ScaleAndDiscovery.lean`.
//
// Sizes (exhaustive TLC in seconds): 2 agents, <= 2 ops per tx, 2 txs.
//   D   definition `getUser` (rename_symbol toggles it to `fetchUser`), path `api`
//   K1  live caller `loadProfile` of D, path `api`, references `getUser`
//   K2  caller `showProfile` of D, fresh slot (created during the run), path `web`
//   barrels: workspace alias `@ws/users` -> M1, M1 `export * from D`, M2 `export * from <none>`;
//            an app file `App` imports `D` through the alias. re-export targets {D, M1, M2, none}.
//   one container `app` with external_imports {zod}.
//   paths: `api`, `web` (files, projected from the symbols), `lib` (an untouched directory).
//
//   1. invBarrelResolutionSound      the stored import resolution equals the ground truth
//                                    (reachability fixpoint), and `callers(D)` is never empty with
//                                    `coverage_complete` while the alias does reach D
//   2. invRenameAtomicSound          every live caller on main references D's current name
//   3. invSparseOverlayIsolated      repo_disk == REPO0, and the last sandbox reads (through its
//                                    links) exactly the full projection of the tested view
//   4. invSearchFtsExact             search_fts == { (s, tokens(s)) | s live on main }, so
//                                    search_fts(t) == search_scan(main, t) for every term t
//   5. invSearchFtsIncrementalBound  the last commit touched <= k ids, <= 2k FTS mutations
//   6. invImportWipeGuarded          no commit ever cleared a non-empty external_imports without
//                                    confirm_clear
//
// Planted bugs (each a TLC [violation] of its target invariant, [ok] on the other five):
//   scale_bug_skip_barrel_hops               1-hop resolver: a 2-hop chain is silently dropped
//   scale_bug_metadata_only_rename           rename_symbol rewrites only D's metadata
//   scale_bug_in_place_hardlink_write        changed files written THROUGH the hardlink
//   scale_bug_search_fts_stale_on_rename     FTS skips rename / move rows (ghost + missed hits)
//   scale_bug_search_fts_full_rebuild        FTS rebuilt from scratch on every commit (O(N))
//   scale_bug_allow_unconfirmed_import_wipe  non-empty imports cleared without confirm_clear

module scale_core {
  const BUG_SKIP_BARREL_HOPS: bool
  const BUG_METADATA_ONLY_RENAME: bool
  const BUG_IN_PLACE_HARDLINK_WRITE: bool
  const BUG_SEARCH_FTS_STALE_ON_RENAME: bool
  const BUG_SEARCH_FTS_FULL_REBUILD: bool
  const BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE: bool
  // The staging tools offered to agents. Every exhaustive check offers all of them; a
  // sub-alphabet only restricts the step relation, so whatever it reaches is reachable in the
  // full model too.
  const TOOLS: Set[str]

  // ── Sizes ───────────────────────────────────────────────────────────────

  pure val AGENTS: Set[str] = Set("A", "B")
  pure val SYMS: Set[str] = Set("D", "K1", "K2")
  pure val CALLERS: Set[str] = Set("K1", "K2")
  pure val NAME_OLD: str = "getUser"
  pure val NAME_NEW: str = "fetchUser"
  // camelCase-split name tokens (plus the whole lowercased name), path tokens, doc tokens
  pure val NAME_TOK: str -> Set[str] = Map(
    "getUser" -> Set("getuser", "get", "user"),
    "fetchUser" -> Set("fetchuser", "fetch", "user"),
    "loadProfile" -> Set("loadprofile", "load", "profile"),
    "showProfile" -> Set("showprofile", "show", "profile"))
  pure val PATH_TOK: str -> Set[str] = Map("api" -> Set("api"), "web" -> Set("web"))
  pure val DOC_TOK: str -> Set[str] = Map("D" -> Set("account"), "K1" -> Set("profile"), "K2" -> Set("card"))
  pure val TERMS: Set[str] = Set("getuser", "get", "user", "fetchuser", "fetch", "loadprofile", "load",
    "profile", "showprofile", "show", "api", "web", "account", "card")
  pure val FILE_PATHS: Set[str] = Set("api", "web")
  pure val PATHS: Set[str] = Set("api", "web", "lib")
  pure val MODULES: Set[str] = Set("M1", "M2")
  pure val BKEYS: Set[str] = Set("alias", "M1", "M2")
  pure val TARGETS: Set[str] = Set("D", "M1", "M2", "none")
  pure val FUEL: int = 3                       // |MODULES| + 1
  pure val MAX_OPS: int = 2
  pure val MAX_TXS: int = 2

  // ── Records ─────────────────────────────────────────────────────────────

  // `ref`: the name a caller's body uses to call D ("" for D itself). `ver`: stamped with the
  // committing seq, never reset.
  type Sym = { live: bool, name: str, path: str, ref: str, ver: int }
  type Snap = str -> Sym
  // A barrel / alias entry: its single `export * from <tgt>` (or alias mapping) target.
  type Edge = { tgt: str, ver: int }
  type Barrels = str -> Edge
  type Ctr = { imports: Set[str], ver: int }
  type Tx = {
    phase: str,             // "Idle" | "Open" | "Checked"
    base: Snap,             // pinned HEAD at begin
    bbase: Barrels,
    cbase: Ctr,
    ws: str -> Sym,         // staged symbol writes
    bw: str -> Edge,        // staged barrel / alias writes
    cw: str -> Ctr,         // staged container write ("app")
    confirm: bool,          // confirm_clear passed on the imports write
    ops: int,
  }
  type File = Set[(str, str, str)]            // (symbol, name, ref) of its live members

  pure val FRESH: Sym = { live: false, name: "showProfile", path: "web", ref: "", ver: 0 }
  pure val MAIN0: Snap = SYMS.mapBy(x =>
    if (x == "D") { live: true, name: NAME_OLD, path: "api", ref: "", ver: 0 }
    else if (x == "K1") { live: true, name: "loadProfile", path: "api", ref: NAME_OLD, ver: 0 }
    else FRESH)
  pure val BARRELS0: Barrels = BKEYS.mapBy(k =>
    if (k == "alias") { tgt: "M1", ver: 0 } else if (k == "M1") { tgt: "D", ver: 0 } else { tgt: "none", ver: 0 })
  pure val CTR0: Ctr = { imports: Set("zod"), ver: 0 }
  pure val IDLE: Tx = {
    phase: "Idle", base: MAIN0, bbase: BARRELS0, cbase: CTR0,
    ws: Map(), bw: Map(), cw: Map(), confirm: false, ops: 0,
  }

  // ── Snapshot algebra ────────────────────────────────────────────────────

  pure def overlay(s: Snap, ws: str -> Sym): Snap =
    SYMS.mapBy(x => if (ws.keys().contains(x)) ws.get(x) else s.get(x))
  pure def overlayB(b: Barrels, bw: str -> Edge): Barrels =
    BKEYS.mapBy(k => if (bw.keys().contains(k)) bw.get(k) else b.get(k))
  pure def overlayC(c: Ctr, cw: str -> Ctr): Ctr = if (cw.keys().contains("app")) cw.get("app") else c

  // ── (a) Barrel / alias resolution ───────────────────────────────────────

  // The resolver `resolve_import`: walk the alias / `export *` chain with a visited set and
  // FUEL = |MODULES| + 1 hops. Returns "D" (canonical target) or "Unresolved" (flagged edge).
  pure def resolveReal(b: Barrels): str = {
    val r = range(0, FUEL).foldl({ cur: b.get("alias").tgt, seen: Set(), res: "" }, (st, _) =>
      if (st.res != "") st
      else if (st.cur == "D") { ...st, res: "D" }
      else if (st.cur == "none" or st.seen.contains(st.cur)) { ...st, res: "Unresolved" }
      else { ...st, seen: st.seen.union(Set(st.cur)), cur: b.get(st.cur).tgt })
    if (r.res == "") "Unresolved" else r.res
  }
  // BUG: one hop only; a deeper chain is dropped silently ("None": no caller, no flag).
  pure def resolveOneHop(b: Barrels): str = {
    val t = b.get("alias").tgt
    if (t == "D") "D" else if (t == "none") "Unresolved"
    else if (b.get(t).tgt == "D") "D" else "None"
  }
  pure def resolve(b: Barrels): str = if (BUG_SKIP_BARREL_HOPS) resolveOneHop(b) else resolveReal(b)

  // Independent oracle: the set of targets reachable from the alias (fixpoint, no visited set).
  pure def reachable(b: Barrels): Set[str] = {
    val r0 = Set(b.get("alias").tgt)
    val r1 = r0.union(r0.filter(m => MODULES.contains(m)).map(m => b.get(m).tgt))
    r1.union(r1.filter(m => MODULES.contains(m)).map(m => b.get(m).tgt))
  }
  pure def truth(b: Barrels): str = if (reachable(b).contains("D")) "D" else "Unresolved"

  // `callers_complete_or_flagged(D)` over the import edge of `App`.
  pure def importCallers(imp: str): Set[str] = if (imp == "D") Set("App") else Set()
  pure def coverageComplete(imp: str): bool = imp != "Unresolved"

  // ── (b) Rename coherence ────────────────────────────────────────────────

  pure def callerOk(s: Snap, c: str): bool = s.get(c).live implies s.get(c).ref == s.get("D").name
  pure def callersCoherent(s: Snap): bool = CALLERS.forall(c => callerOk(s, c))
  pure def otherName(n: str): str = if (n == NAME_OLD) NAME_NEW else NAME_OLD

  // ── (c) Projection & sparse overlay ─────────────────────────────────────

  pure val LIB: File = Set(("lib", "", ""))
  pure def fileOf(s: Snap, p: str): File =
    if (p == "lib") LIB
    else SYMS.filter(x => s.get(x).live and s.get(x).path == p).map(x => (x, s.get(x).name, s.get(x).ref))
  pure def project(s: Snap): str -> File = PATHS.mapBy(p => fileOf(s, p))
  pure val REPO0: str -> File = project(MAIN0)

  // ── (d) Search FTS (one row per symbol: its token set) ──────────────────

  pure def tokensOf(x: str, r: Sym): Set[str] =
    NAME_TOK.get(r.name).union(PATH_TOK.get(r.path)).union(DOC_TOK.get(x))
  pure def ftsOf(s: Snap): Set[(str, Set[str])] = SYMS.filter(x => s.get(x).live).map(x => (x, tokensOf(x, s.get(x))))
  pure def searchFts(rows: Set[(str, Set[str])], t: str): Set[str] = rows.filter(r => r._2.contains(t)).map(r => r._1)
  pure def searchScan(s: Snap, t: str): Set[str] = SYMS.filter(x => s.get(x).live and tokensOf(x, s.get(x)).contains(t))

  // ── State ───────────────────────────────────────────────────────────────

  var main: Snap
  var barrels: Barrels
  var ctr: Ctr
  var seq: int
  var txs: int
  var tx: str -> Tx
  var imp: str                   // stored resolution of App's alias import edge
  var fts: Set[(str, Set[str])]  // head_search_fts
  var repoDisk: str -> File      // repo_root on disk
  var sbRead: str -> File        // what the last run_tests sandbox reads (through its links)
  var sbFull: str -> File        // full projection of the view that run tested
  // accounting of the last commit
  var lastK: int                 // |symbol writes|
  var lastFtsTouched: int
  var lastFtsOps: int
  // history ghost: a landed commit cleared non-empty imports without confirm_clear
  var unguardedWipe: bool
  // reachability latches
  var barrelTwoHops: bool
  var unresolvedFlagged: bool
  var atomicRename: bool
  var staleCallerRejected: bool
  var sparseClean: bool
  var ftsTracksRename: bool

  action init = all {
    main' = MAIN0,
    barrels' = BARRELS0,
    ctr' = CTR0,
    seq' = 0,
    txs' = 0,
    tx' = AGENTS.mapBy(_ => IDLE),
    imp' = resolve(BARRELS0),
    fts' = ftsOf(MAIN0),
    repoDisk' = REPO0,
    sbRead' = REPO0,
    sbFull' = REPO0,
    lastK' = 0,
    lastFtsTouched' = 0,
    lastFtsOps' = 0,
    unguardedWipe' = false,
    barrelTwoHops' = false,
    unresolvedFlagged' = false,
    atomicRename' = false,
    staleCallerRejected' = false,
    sparseClean' = false,
    ftsTracksRename' = false,
  }

  action commitFrames = all {
    main' = main, barrels' = barrels, ctr' = ctr, seq' = seq, imp' = imp, fts' = fts,
    lastK' = lastK, lastFtsTouched' = lastFtsTouched, lastFtsOps' = lastFtsOps,
    unguardedWipe' = unguardedWipe, barrelTwoHops' = barrelTwoHops, unresolvedFlagged' = unresolvedFlagged,
    atomicRename' = atomicRename, ftsTracksRename' = ftsTracksRename,
  }
  action sandboxFrames = all { repoDisk' = repoDisk, sbRead' = sbRead, sbFull' = sbFull, sparseClean' = sparseClean }

  action onlyTxL(t: str -> Tx, scr: bool): bool = all {
    tx' = t, txs' = txs, staleCallerRejected' = scr, commitFrames, sandboxFrames,
  }
  action onlyTx(t: str -> Tx): bool = onlyTxL(t, staleCallerRejected)

  // ── Staging (each tool call is one op) ──────────────────────────────────

  def view(a: str): Snap = overlay(tx.get(a).base, tx.get(a).ws)
  def viewB(a: str): Barrels = overlayB(tx.get(a).bbase, tx.get(a).bw)
  def viewC(a: str): Ctr = overlayC(tx.get(a).cbase, tx.get(a).cw)
  def openTx(a: str): bool = tx.get(a).phase == "Open" and tx.get(a).ops < MAX_OPS

  action beginTx(a: str): bool = all {
    tx.get(a).phase == "Idle",
    txs < MAX_TXS,
    tx' = tx.set(a, { ...IDLE, phase: "Open", base: main, bbase: barrels, cbase: ctr }),
    txs' = txs + 1,
    staleCallerRejected' = staleCallerRejected,
    commitFrames, sandboxFrames,
  }

  action stageSyms(a: str, ws: str -> Sym): bool = onlyTx(tx.set(a, { ...tx.get(a), ws: ws, ops: tx.get(a).ops + 1 }))

  // rename_symbol(D, new): D's display_name AND every live caller referencing the old name are
  // rewritten in the same tx. BUG: metadata only.
  action renameSym(a: str): bool = {
    val v = view(a)
    val old = v.get("D").name
    val nw = otherName(old)
    val ws1 = tx.get(a).ws.put("D", { ...v.get("D"), name: nw })
    val ws2 = if (BUG_METADATA_ONLY_RENAME) ws1
              else CALLERS.filter(c => v.get(c).live and v.get(c).ref == old)
                          .fold(ws1, (acc, c) => acc.put(c, { ...v.get(c), ref: nw }))
    all { openTx(a), stageSyms(a, ws2) }
  }

  // create_symbol: a new caller K2 calling D by D's name in the tx's view.
  action createCaller(a: str): bool = {
    val v = view(a)
    all { openTx(a), not(v.get("K2").live),
          stageSyms(a, tx.get(a).ws.put("K2", { ...v.get("K2"), live: true, ref: v.get("D").name })) }
  }

  // move_symbol: change the symbol's container path (api <-> web).
  action moveSym(a: str, x: str): bool = {
    val r = view(a).get(x)
    all { openTx(a), r.live, stageSyms(a, tx.get(a).ws.put(x, { ...r, path: if (r.path == "api") "web" else "api" })) }
  }

  // delete_symbol (callers only; D has live callers).
  action deleteCaller(a: str, x: str): bool = {
    val r = view(a).get(x)
    all { openTx(a), CALLERS.contains(x), r.live, stageSyms(a, tx.get(a).ws.put(x, { ...r, live: false })) }
  }

  // Edit a barrel's `export * from <t>` (or the workspace alias mapping).
  action setEdge(a: str, k: str, t: str): bool = {
    val e = viewB(a).get(k)
    all { openTx(a), e.tgt != t, k != "alias" or t != "D",
          onlyTx(tx.set(a, { ...tx.get(a), bw: tx.get(a).bw.put(k, { ...e, tgt: t }), ops: tx.get(a).ops + 1 })) }
  }

  // set_container_imports(app, [], confirm_clear): clearing non-empty imports needs confirm_clear.
  action clearImports(a: str, confirm: bool): bool = {
    val c = viewC(a)
    all { openTx(a), c.imports != Set(), confirm or BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE,
          onlyTx(tx.set(a, { ...tx.get(a), cw: tx.get(a).cw.put("app", { ...c, imports: Set() }),
                             confirm: confirm, ops: tx.get(a).ops + 1 })) }
  }

  action addImport(a: str): bool = {
    val c = viewC(a)
    all { openTx(a), c.imports == Set(),
          onlyTx(tx.set(a, { ...tx.get(a), cw: tx.get(a).cw.put("app", { ...c, imports: Set("zod") }),
                             ops: tx.get(a).ops + 1 })) }
  }

  // ── run_tests on the staged tx: sparse overlay sandbox ──────────────────

  // For every path: unchanged w.r.t. repo_root -> symlink (dir) / hardlink (file); deleted ->
  // omitted; changed / created -> unlink + write a FRESH inode. BUG: changed files that exist in
  // repo_root are written through the hardlink (shared inode).
  action runTests(a: str): bool = {
    val full = project(view(a))
    // kind of each sandbox entry
    def linked(p: str): bool = repoDisk.get(p) != Set() and full.get(p) == repoDisk.get(p)
    def throughLink(p: str): bool =
      BUG_IN_PLACE_HARDLINK_WRITE and repoDisk.get(p) != Set() and full.get(p) != Set() and full.get(p) != repoDisk.get(p)
    val disk2 = PATHS.mapBy(p => if (throughLink(p)) full.get(p) else repoDisk.get(p))
    // read: a link reads the (shared) repo inode, a fresh file its own data, an omitted path nothing
    val rd = PATHS.mapBy(p => if (linked(p) or throughLink(p)) disk2.get(p) else full.get(p))
    val replaced = FILE_PATHS.exists(p => REPO0.get(p) != Set() and full.get(p) != Set() and full.get(p) != REPO0.get(p))
    all {
      tx.get(a).phase == "Open",
      tx.get(a).ops > 0,
      TOOLS.contains("runTests"),
      repoDisk' = disk2,
      sbRead' = rd,
      sbFull' = full,
      sparseClean' = (sparseClean or (replaced and disk2 == REPO0 and rd == full)),
      tx' = tx, txs' = txs, staleCallerRejected' = staleCallerRejected,
      commitFrames,
    }
  }

  // ── Commit: Phase 1 (outside the lock, on the pinned base) ──────────────

  // Impact of a write set: written callers, plus every live caller of D when D's name changes
  // (BUG: a rename is "metadata only" and has no dependents).
  pure def impacted(base: Snap, after: Snap, w: Set[str]): Set[str] =
    CALLERS.filter(c => w.contains(c) or
      (w.contains("D") and after.get("D").name != base.get("D").name and not(BUG_METADATA_ONLY_RENAME)))

  action phase1(a: str): bool = {
    val t = tx.get(a)
    val after = overlay(t.base, t.ws)
    val ok = impacted(t.base, after, t.ws.keys()).forall(c => callerOk(after, c))
    all {
      t.phase == "Open",
      t.ops > 0,
      if (ok) onlyTx(tx.set(a, { ...t, phase: "Checked" })) else onlyTx(tx.set(a, IDLE)),
    }
  }

  // ── Commit: Phase 2 (atomic, under the lock, against HEAD) ──────────────

  action phase2(a: str): bool = {
    val t = tx.get(a)
    val w = t.ws.keys()
    val stamp = seq + 1
    val after = SYMS.mapBy(x => if (w.contains(x)) { ...t.ws.get(x), ver: stamp } else main.get(x))
    val afterB = BKEYS.mapBy(k => if (t.bw.keys().contains(k)) { ...t.bw.get(k), ver: stamp } else barrels.get(k))
    val afterC = if (t.cw.keys().contains("app")) { ...t.cw.get("app"), ver: stamp } else ctr
    def changed(x: str): bool = main.get(x).ver != t.base.get(x).ver
    val conflict = w.exists(x => changed(x)) or
      t.bw.keys().exists(k => barrels.get(k).ver != t.bbase.get(k).ver) or
      (t.cw.keys().contains("app") and ctr.ver != t.cbase.ver)
    // (out) a written live caller whose definition D changed on HEAD since the base
    val outStale = w.exists(c => CALLERS.contains(c) and t.ws.get(c).live) and not(w.contains("D")) and changed("D")
    // (in) a written D with a caller slot that changed on HEAD since the base
    val inStale = w.contains("D") and CALLERS.exists(c => not(w.contains(c)) and changed(c))
    // external_imports wipe guard, re-checked against HEAD
    val wipe = t.cw.keys().contains("app") and ctr.imports != Set() and afterC.imports == Set()
    val wipeBlocked = wipe and not(t.confirm) and not(BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE)
    // search_fts delta: DELETE the k written ids, INSERT the live ones (same SQLite tx as HEAD)
    val inserts = w.filter(x => after.get(x).live).map(x => (x, tokensOf(x, after.get(x))))
    val moved = w.filter(x => main.get(x).live and after.get(x).live and
      (main.get(x).name != after.get(x).name or main.get(x).path != after.get(x).path))
    val nextFts =
      if (BUG_SEARCH_FTS_FULL_REBUILD) ftsOf(after)                                   // BUG: O(N)
      else if (BUG_SEARCH_FTS_STALE_ON_RENAME)                                        // BUG: skips
        fts.filter(r => not(w.exclude(moved).contains(r._1))).union(inserts.filter(r => not(moved.contains(r._1))))
      else fts.filter(r => not(w.contains(r._1))).union(inserts)
    val deletedRows = if (BUG_SEARCH_FTS_FULL_REBUILD) fts.size()
                      else if (BUG_SEARCH_FTS_STALE_ON_RENAME) fts.filter(r => w.exclude(moved).contains(r._1)).size()
                      else fts.filter(r => w.contains(r._1)).size()
    val insertedRows = if (BUG_SEARCH_FTS_FULL_REBUILD) ftsOf(after).size()
                       else if (BUG_SEARCH_FTS_STALE_ON_RENAME) inserts.filter(r => not(moved.contains(r._1))).size()
                       else inserts.size()
    val touched = if (BUG_SEARCH_FTS_FULL_REBUILD) SYMS.size() else w.size()
    // import index: re-resolve App's alias import when a barrel / alias entry is written
    val nextImp = if (t.bw.keys() == Set()) imp else resolve(afterB)
    // witnesses
    val renamed = w.contains("D") and after.get("D").name != main.get("D").name
    val callerRenamed = CALLERS.exists(c => w.contains(c) and main.get(c).live and
      main.get(c).ref == main.get("D").name and after.get(c).ref == after.get("D").name)
    val oldTok = NAME_TOK.get(main.get("D").name).exclude(Set("user"))
    val newTok = NAME_TOK.get(after.get("D").name).exclude(Set("user"))
    val tracks = renamed and newTok.forall(q => searchFts(nextFts, q).contains("D")) and
      oldTok.forall(q => searchFts(nextFts, q) == Set())
    val m1 = afterB.get("alias").tgt
    val twoHops = t.bw.keys() != Set() and nextImp == "D" and MODULES.contains(m1) and
      MODULES.contains(afterB.get(m1).tgt) and afterB.get(afterB.get(m1).tgt).tgt == "D" and
      importCallers(nextImp).contains("App")
    val flagged = t.bw.keys() != Set() and nextImp == "Unresolved" and not(coverageComplete(nextImp))
    all {
      t.phase == "Checked",
      if (conflict or outStale or inStale or wipeBlocked)
        onlyTxL(tx.set(a, IDLE),
          staleCallerRejected or (not(conflict) and outStale and
            w.exists(c => CALLERS.contains(c) and t.ws.get(c).live and t.ws.get(c).ref != main.get("D").name)))
      else all {
        main' = after,
        barrels' = afterB,
        ctr' = afterC,
        seq' = stamp,
        tx' = tx.set(a, IDLE),
        txs' = txs,
        imp' = nextImp,
        fts' = nextFts,
        lastK' = w.size(),
        lastFtsTouched' = touched,
        lastFtsOps' = deletedRows + insertedRows,
        unguardedWipe' = (unguardedWipe or (wipe and not(t.confirm))),
        barrelTwoHops' = (barrelTwoHops or twoHops),
        unresolvedFlagged' = (unresolvedFlagged or flagged),
        atomicRename' = (atomicRename or (renamed and callerRenamed and callersCoherent(after))),
        staleCallerRejected' = staleCallerRejected,
        ftsTracksRename' = (ftsTracksRename or tracks),
        sandboxFrames,
      },
    }
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = {
    nondet a = AGENTS.oneOf()
    any {
      beginTx(a),
      all { TOOLS.contains("rename"), renameSym(a) },
      all { TOOLS.contains("createCaller"), createCaller(a) },
      nondet x = SYMS.oneOf()
      all { TOOLS.contains("move"), moveSym(a, x) },
      nondet x = CALLERS.oneOf()
      all { TOOLS.contains("deleteCaller"), deleteCaller(a, x) },
      nondet k = BKEYS.oneOf()
      nondet t = TARGETS.oneOf()
      all { TOOLS.contains("setEdge"), setEdge(a, k, t) },
      nondet c = Set(true, false).oneOf()
      all { TOOLS.contains("clearImports"), clearImports(a, c) },
      all { TOOLS.contains("addImport"), addImport(a) },
      runTests(a),
      phase1(a),
      phase2(a),
    }
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invBarrelResolutionSound: bool = all {
    imp == truth(barrels),
    // callers_complete_or_flagged: never "0 callers, coverage complete" while the alias reaches D
    not(truth(barrels) == "D" and importCallers(imp) == Set() and coverageComplete(imp)),
  }
  val invRenameAtomicSound: bool = callersCoherent(main)
  val invSparseOverlayIsolated: bool = repoDisk == REPO0 and sbRead == sbFull
  val invSearchFtsExact: bool = all {
    fts == ftsOf(main),
    TERMS.forall(t => searchFts(fts, t) == searchScan(main, t)),
  }
  val invSearchFtsIncrementalBound: bool = lastFtsTouched <= lastK and lastFtsOps <= 2 * lastK
  val invImportWipeGuarded: bool = not(unguardedWipe)

  val invAll: bool = all {
    invBarrelResolutionSound,
    invRenameAtomicSound,
    invSparseOverlayIsolated,
    invSearchFtsExact,
    invSearchFtsIncrementalBound,
    invImportWipeGuarded,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  // alias -> M1 -> M2 -> D resolves to D and App surfaces in callers(D)
  val obsBarrelResolvedTwoHops: bool = barrelTwoHops
  // an unresolvable alias / barrel chain is stored as `Unresolved` and flags coverage
  val obsUnresolvedCoverageFlagged: bool = unresolvedFlagged
  // D and its caller are renamed in one commit, callers coherent
  val obsAtomicRenameLanded: bool = atomicRename
  // a caller staged with the old name is rejected at Phase 2 after a concurrent rename
  val obsConcurrentStaleCallerRejected: bool = staleCallerRejected
  // run_tests replaced a hardlinked file with a fresh one, repo_root untouched, view exact
  val obsSparseOverlayTestedClean: bool = sparseClean
  // after old -> new: search_fts(new) finds D, search_fts(old) is empty
  val obsSearchFtsTracksRename: bool = ftsTracksRename
}

module scale_real {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = false, BUG_METADATA_ONLY_RENAME = false, BUG_IN_PLACE_HARDLINK_WRITE = false,
    BUG_SEARCH_FTS_STALE_ON_RENAME = false, BUG_SEARCH_FTS_FULL_REBUILD = false,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = false,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}

module scale_bug_skip_barrel_hops {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = true, BUG_METADATA_ONLY_RENAME = false, BUG_IN_PLACE_HARDLINK_WRITE = false,
    BUG_SEARCH_FTS_STALE_ON_RENAME = false, BUG_SEARCH_FTS_FULL_REBUILD = false,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = false,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}

module scale_bug_metadata_only_rename {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = false, BUG_METADATA_ONLY_RENAME = true, BUG_IN_PLACE_HARDLINK_WRITE = false,
    BUG_SEARCH_FTS_STALE_ON_RENAME = false, BUG_SEARCH_FTS_FULL_REBUILD = false,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = false,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}

module scale_bug_in_place_hardlink_write {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = false, BUG_METADATA_ONLY_RENAME = false, BUG_IN_PLACE_HARDLINK_WRITE = true,
    BUG_SEARCH_FTS_STALE_ON_RENAME = false, BUG_SEARCH_FTS_FULL_REBUILD = false,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = false,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}

module scale_bug_search_fts_stale_on_rename {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = false, BUG_METADATA_ONLY_RENAME = false, BUG_IN_PLACE_HARDLINK_WRITE = false,
    BUG_SEARCH_FTS_STALE_ON_RENAME = true, BUG_SEARCH_FTS_FULL_REBUILD = false,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = false,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}

module scale_bug_search_fts_full_rebuild {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = false, BUG_METADATA_ONLY_RENAME = false, BUG_IN_PLACE_HARDLINK_WRITE = false,
    BUG_SEARCH_FTS_STALE_ON_RENAME = false, BUG_SEARCH_FTS_FULL_REBUILD = true,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = false,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}

module scale_bug_allow_unconfirmed_import_wipe {
  import scale_core(
    BUG_SKIP_BARREL_HOPS = false, BUG_METADATA_ONLY_RENAME = false, BUG_IN_PLACE_HARDLINK_WRITE = false,
    BUG_SEARCH_FTS_STALE_ON_RENAME = false, BUG_SEARCH_FTS_FULL_REBUILD = false,
    BUG_ALLOW_UNCONFIRMED_IMPORT_WIPE = true,
    TOOLS = Set("rename", "createCaller", "move", "deleteCaller", "setEdge", "clearImports", "addImport", "runTests"),
  ).*
}
