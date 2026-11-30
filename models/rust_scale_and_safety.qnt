// -*- mode: Bluespec; -*-
// SACE v3 — Model 15: `adapters/rs` scale & safety fixes surfaced by the 39,101-file Rust field
// trial (`recnepspencer/worth`)
//
//   (1) grouped `CrateIndex` (live symbols grouped by `container_id` ONCE, O(S)) == the naive
//       O(C x S) per-module rescan, and cycle-safe glob resolution (`use m::*;`) with a per-query
//       `visited` set: terminates on every glob graph (`A <-> B`, `A -> B -> C -> A`, diamonds),
//       pops each module at most once (visits <= |Modules|, never b^d) and resolves exactly the
//       reflexive-transitive glob closure;
//   (2) multi-workspace Cargo manifest routing: walk UP from the EDITED FILE to the nearest
//       `Cargo.toml`; route to the enclosing `[workspace]` iff it lists the crate as a member (and
//       does not exclude it), else to the crate's own manifest; a commit touching several
//       workspaces validates EVERY one of them (conjunction, fail-closed);
//   (3) the persistent scratch mirror preserves mode / executable bits — including on an
//       incremental refresh whose bytes already match a stale `0644` mirror file
//       (`scripts/macos_linker` stays executable);
//   (4) `git ls-files --cached --others --exclude-standard` is authoritative: a `.gitignore`
//       re-include (`!src/target/native_basis.rs`) beats the heuristic `target/` skip in BOTH
//       import and mirror; only `SACE_EXCLUDE` and gitignored build artifacts are excluded;
//   (5) inline `mod tests { use super::*; ... }` pushes the child scope, so `super::x` and the
//       local glob bind the enclosing FILE module's items (exact `Calls` edges from
//       `#[cfg(test)] mod tests` to its siblings); whenever the validator's `to_check` (direct
//       edits + impacted callers) holds a `#[cfg(test)]` / aux-test-target symbol, test targets
//       are compiled;
//   (6) the sidecar's dedicated stdin reader thread observes parent death (EOF) even while the
//       worker runs a job, cancels child processes and exits: zero orphans.
//
// Proven unbounded in `proofs/SACE/RustScaleAndSafety.lean`.
//
// State-space shape. The six concerns share NO state: every variable belongs to exactly one
// concern and every invariant reads exactly one concern's variable. `init` picks a `focus`
// concern nondeterministically and only that concern's actions are enabled, so TLC explores the
// DISJOINT UNION of the six state spaces instead of their Cartesian product. An invariant over
// one concern's variable holds on every reachable state of the interleaved product iff it holds
// on that concern's projection — which is exactly what the union enumerates.
//
// Sizes (exhaustive TLC in seconds):
//   glob     modules {A, B, C}, all 6 directed glob edges toggleable (self-globs excluded),
//            2 movable symbols over {A, B, C, dead}                                 (1024 states)
//   ws       root `[workspace]` (members crates/core, workspaces/* [+ tools/agent-context],
//            exclude workspaces/worth-store), standalone tools/agent-context (its `[workspace]`
//            table and root membership toggleable), workspaces/worth-store (its own
//            `[workspace]` table toggleable: without it, only `exclude` keeps it out of the root);
//            edited files core.rs / agent.rs / store.rs; one commit = any non-empty touched set
//            with any broken subset
//   mirror   scripts/macos_linker (+x) and src/lib.rs (0644); repo edits / chmods, a legacy
//            (pre-fix) mirror copy that wrote bytes as 0644, and incremental refreshes
//   tracked  5 files (src/lib.rs, src/target/native_basis.rs, target/debug/out.rs, src/gen.rs,
//            vendor/huge.rs); git add / rm, the `!` re-include rule, SACE_EXCLUDE toggles
//   inline   `helper` (file module m), `user` (m), `it_works` (#[cfg(test)] mod tests, via
//            `super::helper` or `use super::*`), `it_main` (aux test target tests/it.rs);
//            rename_symbol, manual (partial) renames, test-body edits
//   sidecar  parent, dedicated reader thread, worker, <= 1 child process, <= 2 requests
//
//   invGlobVisitBounded              every glob query drains its worklist with visits <= |MODS|
//   invGlobResolutionExact           grouped index == naive index, and every glob query
//                                    resolves exactly the items of its reflexive-transitive closure
//   invMultiWorkspaceRoutingSound    every touched file routes to its true owning workspace, and
//                                    no commit ever landed while a touched workspace was broken
//   invMirrorPreservesExecBits       after a refresh, mirror == repo (bytes AND exec bit) on every path
//   invTrackedTargetPreserved        import set == mirror set == (git listing \ SACE_EXCLUDE); both
//                                    call sites apply ONE shared source filter (`keep`), so bug 4
//                                    plants the `target` skip in that filter and hits both
//   invInlineModCallersComplete      the resolver's edges re-extracted on every landed main, every
//                                    rename_symbol rewrite set and every validator impacted set
//                                    equalled the ground-truth (correct Rust scoping) callers
//   invTestTargetsCheckedSound       no commit whose to_check held a test symbol ran without test
//                                    targets, and nothing broken in to_check ever landed
//   invNoOrphanOnParentDeath         after parent death the sidecar (or a child) never outlives
//                                    GRACE ticks, a dead sidecar leaves no child process, and the
//                                    sidecar never exits while the parent lives
//
// Planted bugs (each a TLC [violation] of its target invariant, [ok] on all the others):
//   rscale_bug_no_glob_visited          (1)  only `gm != m`: revisits on A <-> B, visits > |MODS|
//   rscale_bug_group_overwrite          (extra) `insert(ctr, vec![s])`: grouped index drops a sibling
//   rscale_bug_walk_from_import_root    (2)  manifest walk starts at the import root
//   rscale_bug_any_workspace_passes     (extra) disjunction: one passing workspace accepts the commit
//   rscale_bug_ignore_ws_exclude        (extra) `exclude` ignored: excluded crate routed to the root
//   rscale_bug_mirror_write_only        (3)  `fs::write` only: +x never synced
//   rscale_bug_target_dir_skip          (4)  hard-coded `target` component skip over git files
//   rscale_bug_inline_mod_no_scope      (5a) inline mod not pushed: `super::helper` -> m.parent()
//   rscale_bug_ignore_local_glob        (5a, extra) local `use super::*;` ignored: bare `helper()` lost
//   rscale_bug_skip_cfg_test            (5b) test targets never enabled
//   rscale_bug_single_thread_sidecar    (6)  stdin read only between jobs: EOF ignored mid-job
//   rscale_bug_exit_without_cancel      (extra) reader exits on EOF without killing the child

module rscale_core {
  const BUG_NO_GLOB_VISITED: bool
  const BUG_GROUP_OVERWRITE: bool
  const BUG_WALK_FROM_IMPORT_ROOT: bool
  const BUG_ANY_WORKSPACE_PASSES: bool
  const BUG_IGNORE_WS_EXCLUDE: bool
  const BUG_MIRROR_WRITE_ONLY: bool
  const BUG_TARGET_DIR_SKIP: bool
  const BUG_INLINE_MOD_NO_SCOPE: bool
  const BUG_IGNORE_LOCAL_GLOB: bool
  const BUG_SKIP_CFG_TEST: bool
  const BUG_SINGLE_THREAD_SIDECAR: bool
  const BUG_EXIT_WITHOUT_CANCEL: bool

  pure val CONCERNS: Set[str] = Set("glob", "ws", "mirror", "tracked", "inline", "sidecar")

  // ════════════════════════════════════════════════════════════════════════
  // (1) Grouped CrateIndex + cycle-safe glob resolution
  // ════════════════════════════════════════════════════════════════════════

  pure val MODS: Set[str] = Set("A", "B", "C")
  pure val MOD_LIST: List[str] = ["A", "B", "C"]
  pure val GSYMS: Set[str] = Set("s1", "s2")
  pure val LOCS: Set[str] = Set("A", "B", "C", "dead")
  // Enough pops for a visited-less BFS to cover every module at depth <= 2 (1 + 2 + 4 = 7 tree
  // nodes on 3 modules), so the planted bug 1 still resolves exactly and ONLY its visit bound fails.
  pure val GLOB_FUEL: int = 8

  type Glob = { edges: Set[(str, str)], loc: str -> str }
  pure val GLOB0: Glob = { edges: Set(), loc: Map("s1" -> "A", "s2" -> "B") }

  // `CrateIndex::build`: ONE pass over the live symbols, grouped by container.
  // BUG (extra): `insert(ctr, vec![s])` overwrites instead of pushing.
  pure def groupIndex(loc: str -> str): str -> Set[str] =
    GSYMS.fold(MODS.mapBy(_ => Set()), (acc, s) =>
      if (loc.get(s) == "dead") acc
      else acc.set(loc.get(s), if (BUG_GROUP_OVERWRITE) Set(s) else acc.get(loc.get(s)).union(Set(s))))
  // Naive O(C x S): rescan every symbol per module.
  pure def naiveIndex(loc: str -> str): str -> Set[str] = MODS.mapBy(m => GSYMS.filter(s => loc.get(s) == m))

  type WalkSt = { vis: Set[str], q: List[str], visits: int, items: Set[str] }
  // `resolve_glob(start)`: BFS worklist; a module is marked visited when pushed.
  // BUG 1: no visited set, only `gm != m` (the module being expanded).
  pure def walk(edges: Set[(str, str)], idx: str -> Set[str], start: str): WalkSt =
    range(0, GLOB_FUEL).foldl({ vis: Set(start), q: [start], visits: 0, items: Set() }, (st, _) =>
      if (st.q.length() == 0) st
      else {
        val m = st.q.head()
        val fresh = MOD_LIST.select(g => edges.contains((m, g)) and
          (if (BUG_NO_GLOB_VISITED) g != m else not(st.vis.contains(g))))
        { vis: fresh.foldl(st.vis, (acc, g) => acc.union(Set(g))),
          q: st.q.tail().concat(fresh),
          visits: st.visits + 1,
          items: st.items.union(idx.get(m)) }
      })
  pure def walkOf(g: Glob, start: str): WalkSt = walk(g.edges, groupIndex(g.loc), start)

  // Independent oracle: reflexive-transitive glob closure (2 rounds suffice on 3 modules), with
  // items taken from the NAIVE index.
  pure def succOf(edges: Set[(str, str)], r: Set[str]): Set[str] =
    edges.filter(e => r.contains(e._1)).map(e => e._2)
  pure def closure(edges: Set[(str, str)], start: str): Set[str] = {
    val r1 = Set(start).union(succOf(edges, Set(start)))
    r1.union(succOf(edges, r1))
  }
  pure def truthItems(g: Glob, start: str): Set[str] = GSYMS.filter(s => closure(g.edges, start).contains(g.loc.get(s)))

  // ════════════════════════════════════════════════════════════════════════
  // (2) Multi-workspace Cargo manifest routing
  // ════════════════════════════════════════════════════════════════════════

  pure val ROOT: str = "."   // the repo / import root
  pure val PARENT: str -> str = Map(
    "." -> "",
    "crates" -> ".", "crates/core" -> "crates", "crates/core/src" -> "crates/core",
    "tools" -> ".", "tools/agent-context" -> "tools", "tools/agent-context/src" -> "tools/agent-context",
    "workspaces" -> ".", "workspaces/worth-store" -> "workspaces",
    "workspaces/worth-store/src" -> "workspaces/worth-store")
  // ground-truth tables (independent of the walk): ancestors-or-self and depth
  pure val ANC: str -> Set[str] = Map(
    "." -> Set("."),
    "crates" -> Set(".", "crates"), "crates/core" -> Set(".", "crates", "crates/core"),
    "crates/core/src" -> Set(".", "crates", "crates/core", "crates/core/src"),
    "tools" -> Set(".", "tools"), "tools/agent-context" -> Set(".", "tools", "tools/agent-context"),
    "tools/agent-context/src" -> Set(".", "tools", "tools/agent-context", "tools/agent-context/src"),
    "workspaces" -> Set(".", "workspaces"),
    "workspaces/worth-store" -> Set(".", "workspaces", "workspaces/worth-store"),
    "workspaces/worth-store/src" -> Set(".", "workspaces", "workspaces/worth-store", "workspaces/worth-store/src"))
  pure val DEPTH: str -> int = Map(
    "." -> 0, "crates" -> 1, "crates/core" -> 2, "crates/core/src" -> 3,
    "tools" -> 1, "tools/agent-context" -> 2, "tools/agent-context/src" -> 3,
    "workspaces" -> 1, "workspaces/worth-store" -> 2, "workspaces/worth-store/src" -> 3)
  pure val MANIFESTS: Set[str] = Set(".", "crates/core", "tools/agent-context", "workspaces/worth-store")
  pure val WS_FILES: Set[str] = Set("core.rs", "agent.rs", "store.rs")
  pure val FILE_DIR: str -> str = Map(
    "core.rs" -> "crates/core/src", "agent.rs" -> "tools/agent-context/src",
    "store.rs" -> "workspaces/worth-store/src")

  type Ws = {
    agentHasWs: bool,        // tools/agent-context/Cargo.toml has its own [workspace] table
    agentListed: bool,       // the root [workspace] lists tools/agent-context as a member
    storeHasWs: bool,        // workspaces/worth-store/Cargo.toml has its own [workspace] table
    touched: Set[str],       // files of the last commit attempt
    landedBroken: bool,      // history ghost: a commit landed while a touched workspace was broken
    multiLanded: bool,       // witness: a commit spanning >= 2 workspaces landed
    brokenRejected: bool,    // witness: one passing + one failing workspace -> rejected
    nestedRouted: bool,      // witness: a nested standalone crate routed to its own manifest
  }
  pure val WS0: Ws = {
    agentHasWs: true, agentListed: false, storeHasWs: true, touched: Set(), landedBroken: false,
    multiLanded: false, brokenRejected: false, nestedRouted: false,
  }

  pure def hasWs(w: Ws, d: str): bool =
    d == ROOT or (d == "workspaces/worth-store" and w.storeHasWs) or (d == "tools/agent-context" and w.agentHasWs)
  pure def wsDirs(w: Ws): Set[str] = MANIFESTS.filter(d => hasWs(w, d))
  // root: `members = ["crates/core", "workspaces/*"(, "tools/agent-context")]`, `exclude = ["workspaces/worth-store"]`
  pure def members(w: Ws, d: str): Set[str] =
    if (d == ROOT) Set("crates/core", "workspaces/worth-store").union(if (w.agentListed) Set("tools/agent-context") else Set())
    else Set()
  pure def excluded(d: str): Set[str] = if (d == ROOT) Set("workspaces/worth-store") else Set()

  // Walk up from `d` to the nearest ancestor-or-self in `targets` ("" if none).
  pure def walkUp(d: str, targets: Set[str]): str =
    range(0, 5).foldl({ cur: d, found: "" }, (st, _) =>
      if (st.found != "" or st.cur == "") st
      else if (targets.contains(st.cur)) { ...st, found: st.cur }
      else { ...st, cur: PARENT.get(st.cur) }).found

  // The router. BUG 2: the walk starts at the import root, not at the edited file.
  pure def route(w: Ws, f: str): str = {
    val c = walkUp(if (BUG_WALK_FROM_IMPORT_ROOT) ROOT else FILE_DIR.get(f), MANIFESTS)
    if (hasWs(w, c)) c
    else {
      val e = if (c == ROOT) "" else walkUp(PARENT.get(c), wsDirs(w))
      // BUG (extra): the router ignores the enclosing workspace's `exclude` list
      if (e != "" and members(w, e).contains(c) and (BUG_IGNORE_WS_EXCLUDE or not(excluded(e).contains(c)))) e else c
    }
  }

  // Ground truth: deepest manifest ancestor = the crate; it owns itself if it has a [workspace]
  // table, else it belongs to the deepest strictly-enclosing workspace iff listed and not excluded.
  pure def deepest(s: Set[str]): str =
    s.filter(x => s.forall(y => DEPTH.get(y) <= DEPTH.get(x))).fold("", (acc, x) => x)
  pure def owner(w: Ws, f: str): str = {
    val c = deepest(ANC.get(FILE_DIR.get(f)).intersect(MANIFESTS))
    val encl = ANC.get(c).exclude(Set(c)).intersect(wsDirs(w))
    if (hasWs(w, c)) c
    else if (encl != Set() and members(w, deepest(encl)).contains(c) and not(excluded(deepest(encl)).contains(c))) deepest(encl)
    else c
  }

  // ════════════════════════════════════════════════════════════════════════
  // (3) Mirror executable-bit preservation
  // ════════════════════════════════════════════════════════════════════════

  pure val MPATHS: Set[str] = Set("scripts/macos_linker", "src/lib.rs")
  type RFile = { bytes: int, exec: bool }
  type MFile = { exists: bool, bytes: int, exec: bool }
  type Mir = {
    repo: str -> RFile,
    mirror: str -> MFile,
    synced: bool,            // the last action was a refresh (no repo change since)
    staleRepaired: bool,     // witness: a stale 0644 mirror with matching bytes regained +x
  }
  pure val NOFILE: MFile = { exists: false, bytes: 0, exec: false }
  pure val MIR0: Mir = {
    repo: Map("scripts/macos_linker" -> { bytes: 1, exec: true }, "src/lib.rs" -> { bytes: 1, exec: false }),
    mirror: MPATHS.mapBy(_ => NOFILE),
    synced: false,
    staleRepaired: false,
  }

  // One path of the incremental refresh. Real: write bytes only when they differ (fresh files are
  // created 0644), then ALWAYS `set_permissions(repo mode)`. BUG 3: `fs::write` only.
  pure def refreshOne(r: RFile, m: MFile): MFile = {
    val written = if (not(m.exists)) { exists: true, bytes: r.bytes, exec: false }
                  else if (m.bytes != r.bytes) { ...m, bytes: r.bytes }
                  else m
    if (BUG_MIRROR_WRITE_ONLY) written else { ...written, exec: r.exec }
  }

  // ════════════════════════════════════════════════════════════════════════
  // (4) Tracked-file precedence over the heuristic target/ skip
  // ════════════════════════════════════════════════════════════════════════

  pure val TFILES: Set[str] = Set("src/lib.rs", "src/target/native_basis.rs", "target/debug/out.rs", "src/gen.rs", "vendor/huge.rs")
  pure val NATIVE: str = "src/target/native_basis.rs"
  pure val IN_TARGET_DIR: Set[str] = Set("src/target/native_basis.rs", "target/debug/out.rs")
  type Trk = { tracked: Set[str], reinclude: bool, userExcl: Set[str] }
  // Before the field trial: `native_basis.rs` is neither tracked nor re-included (ignored).
  pure val TRK0: Trk = { tracked: Set("src/lib.rs", "vendor/huge.rs"), reinclude: false, userExcl: Set() }
  // `.gitignore`: `target/` plus (optionally) `!src/target/native_basis.rs`
  pure def ignored(t: Trk, f: str): bool = IN_TARGET_DIR.contains(f) and not(t.reinclude and f == NATIVE)
  // `git ls-files --cached --others --exclude-standard`
  pure def listing(t: Trk): Set[str] = t.tracked.union(TFILES.filter(f => not(t.tracked.contains(f)) and not(ignored(t, f))))
  pure def expected(t: Trk): Set[str] = listing(t).exclude(t.userExcl)
  // the shared source filter used by import AND by the mirror. BUG 4: hard-coded `target` skip.
  pure def keep(t: Trk, f: str): bool = not(t.userExcl.contains(f)) and not(BUG_TARGET_DIR_SKIP and IN_TARGET_DIR.contains(f))
  pure def importSet(t: Trk): Set[str] = listing(t).filter(f => keep(t, f))
  pure def mirrorSet(t: Trk): Set[str] = listing(t).filter(f => keep(t, f))

  // ════════════════════════════════════════════════════════════════════════
  // (5) Inline `mod` scope + local `use super::*` + #[cfg(test)] validation
  // ════════════════════════════════════════════════════════════════════════

  // Module paths: "crate" (lib.rs: `mod m;` only), "crate::m" (src/m.rs: helper, user,
  // `#[cfg(test)] mod tests { use super::*; #[test] fn it_works() { ... } }`), "crate::m::tests",
  // and the aux integration-test target tests/it.rs (`it_main` calls `crate::m::helper`).
  pure val CALLERS5: Set[str] = Set("user", "it_works", "it_main")
  pure val TESTSYMS: Set[str] = Set("it_works", "it_main")
  pure val N_OLD: str = "helper"
  pure val N_NEW: str = "helper2"
  pure def otherN(n: str): str = if (n == N_OLD) N_NEW else N_OLD
  type Inl = {
    hName: str,                 // helper's current name
    ref: str -> str,            // the name each caller uses
    err: str -> bool,           // body-local type error (test symbols)
    tKind: str,                 // it_works calls via "super" (`super::helper()`) or "glob" (`use super::*; helper()`)
    edgesMismatch: bool,        // ghost: edges re-extracted on a landed main != ground-truth edges
    renameMissed: bool,         // ghost: a rename_symbol rewrite set != ground-truth callers
    impactedMismatch: bool,     // ghost: a validator impacted set != ground-truth callers
    testsSkipped: bool,         // ghost: to_check held a test symbol but tests were not compiled
    brokenLanded: bool,         // ghost: a symbol of to_check landed broken
    renamedViaGlob: bool,       // witness: rename_symbol rewrote it_works through `use super::*`
    renamedViaSuper: bool,      // witness: ... through `super::helper`
    partialRenameRejected: bool,// witness: manual rename forgetting it_works rejected by cfg(test)
    testErrRejected: bool,      // witness: a test-only type error rejected
  }
  pure val INL0: Inl = {
    hName: N_OLD, ref: CALLERS5.mapBy(_ => N_OLD), err: TESTSYMS.mapBy(_ => false), tKind: "glob",
    edgesMismatch: false, renameMissed: false, impactedMismatch: false, testsSkipped: false, brokenLanded: false,
    renamedViaGlob: false, renamedViaSuper: false, partialRenameRejected: false, testErrRejected: false,
  }

  // The scope the resolver is in while visiting each caller's body. Real: entering the inline
  // `mod tests` pushes `m.child(tests)`. BUG 5a: the child scope is not pushed.
  pure def scopeOf(c: str): str =
    if (c == "user") "crate::m"
    else if (c == "it_main") "tests/it"
    else if (BUG_INLINE_MOD_NO_SCOPE) "crate::m" else "crate::m::tests"
  pure def parentMod(s: str): str = if (s == "crate::m::tests") "crate::m" else if (s == "crate::m") "crate" else "crate"
  // the only module declaring an item named helper / helper2
  pure def declaresHelper(s: str): bool = s == "crate::m"
  // which module's items a caller's reference is looked up in ("none": unresolved)
  pure def lookupMod(i: Inl, c: str): str =
    if (c == "user") "crate::m"                       // plain `helper()` in m
    else if (c == "it_main") "crate::m"               // absolute `crate::m::helper`
    else if (i.tKind == "super") parentMod(scopeOf(c)) // `super::helper()`
    // bare `helper()` under a local `use super::*;`: local items shadow, then the glob's target.
    // BUG (extra): the local glob is ignored.
    else if (declaresHelper(scopeOf(c))) scopeOf(c)
    else if (BUG_IGNORE_LOCAL_GLOB) "none"
    else parentMod(scopeOf(c))
  // helper lives in crate::m; the resolver binds `c -> helper` iff the name matches there
  pure def resolvedEdge(i: Inl, c: str): bool = lookupMod(i, c) == "crate::m" and i.ref.get(c) == i.hName
  pure def edges5(i: Inl): Set[str] = CALLERS5.filter(c => resolvedEdge(i, c))
  // ground truth (correct Rust scoping): every caller whose reference matches helper's name
  pure def truthEdges5(i: Inl): Set[str] = CALLERS5.filter(c => i.ref.get(c) == i.hName)
  pure def broken5(i: Inl, c: str): bool = i.ref.get(c) != i.hName or (TESTSYMS.contains(c) and i.err.get(c))

  // ════════════════════════════════════════════════════════════════════════
  // (6) Parent-death / stdin-EOF sidecar watchdog
  // ════════════════════════════════════════════════════════════════════════

  pure val GRACE: int = 1
  pure val MAX_REQ: int = 2
  type Sc = {
    parentAlive: bool,
    alive: bool,               // the sidecar process
    reader: str,               // dedicated reader thread: "blocked" (in read(stdin)) | "woken" (EOF) | "gone"
    worker: str,               // "idle" | "running"
    children: int,             // live child processes (cargo / rustc) of the running job
    sent: int,
    pending: int,              // requests read but not started
    ticks: int,                // time since parent death while anything of the sidecar lives (saturating)
    diedMidJob: bool,
    cleanExitMidJob: bool,     // witness: parent died mid-job, sidecar exited with 0 children
    jobDone: bool,             // witness: a job finished normally
  }
  pure val SC0: Sc = {
    parentAlive: true, alive: true, reader: "blocked", worker: "idle", children: 0, sent: 0,
    pending: 0, ticks: 0, diedMidJob: false, cleanExitMidJob: false, jobDone: false,
  }

  // ── State ───────────────────────────────────────────────────────────────

  var focus: str
  var glob: Glob
  var ws: Ws
  var mir: Mir
  var trk: Trk
  var inl: Inl
  var sc: Sc

  action init = {
    nondet f = CONCERNS.oneOf()
    all { focus' = f, glob' = GLOB0, ws' = WS0, mir' = MIR0, trk' = TRK0, inl' = INL0, sc' = SC0 }
  }

  // ── (1) actions ─────────────────────────────────────────────────────────

  action globStep = any {
    nondet x = MODS.oneOf()
    nondet y = MODS.oneOf()
    all { x != y,
          glob' = { ...glob, edges: if (glob.edges.contains((x, y))) glob.edges.exclude(Set((x, y)))
                                    else glob.edges.union(Set((x, y))) } },
    nondet s = GSYMS.oneOf()
    nondet l = LOCS.oneOf()
    all { glob.loc.get(s) != l, glob' = { ...glob, loc: glob.loc.set(s, l) } },
  }

  // ── (2) actions ─────────────────────────────────────────────────────────

  action wsStep = any {
    ws' = { ...ws, agentHasWs: not(ws.agentHasWs), touched: Set() },
    ws' = { ...ws, agentListed: not(ws.agentListed), touched: Set() },
    ws' = { ...ws, storeHasWs: not(ws.storeHasWs), touched: Set() },
    nondet touched = WS_FILES.powerset().exclude(Set(Set())).oneOf()
    nondet broken = touched.powerset().oneOf()
    // workspace `w`'s `cargo check` fails iff a broken file belongs to w's build
    def passes(w: str): bool = not(broken.exists(f => owner(ws, f) == w))
    val routes = touched.map(f => route(ws, f))
    val accept = if (BUG_ANY_WORKSPACE_PASSES) routes.exists(w => passes(w)) else routes.forall(w => passes(w))
    ws' = { ...ws,
      touched: touched,
      landedBroken: ws.landedBroken or (accept and broken != Set()),
      multiLanded: ws.multiLanded or (accept and routes.size() >= 2),
      brokenRejected: ws.brokenRejected or (not(accept) and routes.exists(w => passes(w)) and routes.size() >= 2),
      nestedRouted: ws.nestedRouted or touched.exists(f => f != "core.rs" and route(ws, f) != ROOT and route(ws, f) == owner(ws, f)),
    },
  }

  // ── (3) actions ─────────────────────────────────────────────────────────

  action mirStep = any {
    nondet p = MPATHS.oneOf()
    mir' = { ...mir, synced: false,
             repo: mir.repo.set(p, { ...mir.repo.get(p), bytes: 3 - mir.repo.get(p).bytes }) },
    nondet p = MPATHS.oneOf()
    mir' = { ...mir, synced: false,
             repo: mir.repo.set(p, { ...mir.repo.get(p), exec: not(mir.repo.get(p).exec) }) },
    // environment: a legacy (pre-fix) build mirrored `p` with `fs::write` (0644)
    nondet p = MPATHS.oneOf()
    mir' = { ...mir, synced: false,
             mirror: mir.mirror.set(p, { exists: true, bytes: mir.repo.get(p).bytes, exec: false }) },
    // the incremental refresh before a validation
    val refreshed = MPATHS.mapBy(p => refreshOne(mir.repo.get(p), mir.mirror.get(p)))
    val stale = MPATHS.exists(p => mir.mirror.get(p).exists and mir.mirror.get(p).bytes == mir.repo.get(p).bytes and
      not(mir.mirror.get(p).exec) and mir.repo.get(p).exec and refreshed.get(p).exec)
    mir' = { ...mir, mirror: refreshed, synced: true, staleRepaired: mir.staleRepaired or stale },
  }

  // ── (4) actions ─────────────────────────────────────────────────────────

  action trkStep = any {
    nondet f = TFILES.oneOf()
    trk' = { ...trk, tracked: if (trk.tracked.contains(f)) trk.tracked.exclude(Set(f)) else trk.tracked.union(Set(f)) },
    trk' = { ...trk, reinclude: not(trk.reinclude) },
    nondet f = TFILES.oneOf()
    trk' = { ...trk, userExcl: if (trk.userExcl.contains(f)) trk.userExcl.exclude(Set(f)) else trk.userExcl.union(Set(f)) },
  }

  // ── (5) actions: one commit attempt per step ────────────────────────────

  // Validate `to_check` = written + impacted on `after`; commit iff every compiled symbol is clean.
  // Test symbols are compiled only when test targets are on. Real: on iff to_check holds a
  // #[cfg(test)] / aux-test symbol. BUG 5b: never on.
  pure def commit5(i: Inl, after: Inl, written: Set[str], impacted: Set[str]): Inl = {
    val toCheck = written.union(impacted)
    val needTests = toCheck.exists(c => TESTSYMS.contains(c))
    val testsOn = needTests and not(BUG_SKIP_CFG_TEST)
    val compiled = toCheck.filter(c => CALLERS5.contains(c) and (TESTSYMS.contains(c) implies testsOn))
    val ok = not(compiled.exists(c => broken5(after, c)))
    // ground truth impacted set: every true caller of helper when helper is written
    val truthImpacted = if (written.contains("helper")) truthEdges5(i) else Set()
    val g = { ...i,
      testsSkipped: i.testsSkipped or (needTests and not(testsOn)),
      impactedMismatch: i.impactedMismatch or (impacted != truthImpacted) }
    if (ok) { ...after,
      edgesMismatch: i.edgesMismatch or edges5(after) != truthEdges5(after),
      renameMissed: g.renameMissed, impactedMismatch: g.impactedMismatch, testsSkipped: g.testsSkipped,
      brokenLanded: i.brokenLanded or toCheck.exists(c => CALLERS5.contains(c) and broken5(after, c)),
      renamedViaGlob: g.renamedViaGlob, renamedViaSuper: g.renamedViaSuper,
      partialRenameRejected: g.partialRenameRejected, testErrRejected: g.testErrRejected }
    else { ...g,
      partialRenameRejected: i.partialRenameRejected or (written.contains("helper") and
        toCheck.contains("it_works") and broken5(after, "it_works") and
        CALLERS5.exclude(Set("it_works")).forall(c => not(broken5(after, c)))),
      testErrRejected: i.testErrRejected or TESTSYMS.exists(c => written.contains(c) and after.err.get(c)) }
  }

  action inlStep = any {
    // rename_symbol(helper): helper + every caller the resolver binds to it, in ONE tx
    val nw = otherN(inl.hName)
    val rewrite = edges5(inl)
    val tRenamed = rewrite.contains("it_works")
    val r = commit5(inl, { ...inl, hName: nw, ref: CALLERS5.mapBy(c => if (rewrite.contains(c)) nw else inl.ref.get(c)) },
                    Set("helper").union(rewrite), edges5(inl))
    inl' = { ...r,
      renameMissed: r.renameMissed or (rewrite != truthEdges5(inl)),
      renamedViaGlob: r.renamedViaGlob or (tRenamed and inl.tKind == "glob" and r.hName == nw),
      renamedViaSuper: r.renamedViaSuper or (tRenamed and inl.tKind == "super" and r.hName == nw) },
    // manual rename via edit_symbol: helper's name + any chosen subset of callers
    nondet upd = CALLERS5.powerset().oneOf()
    val nw = otherN(inl.hName)
    inl' = commit5(inl, { ...inl, hName: nw, ref: CALLERS5.mapBy(c => if (upd.contains(c)) nw else inl.ref.get(c)) },
                   Set("helper").union(upd), edges5(inl)),
    // edit a test body: introduce / fix a body-local type error (test fns have no callers)
    nondet c = TESTSYMS.oneOf()
    nondet e = Set(true, false).oneOf()
    all { inl.err.get(c) != e, inl' = commit5(inl, { ...inl, err: inl.err.set(c, e) }, Set(c), Set()) },
    // rewrite it_works' call style (`super::helper()` <-> `use super::*; helper()`)
    inl' = commit5(inl, { ...inl, tKind: if (inl.tKind == "glob") "super" else "glob" }, Set("it_works"), Set()),
  }

  // ── (6) actions ─────────────────────────────────────────────────────────

  // Real: the reader thread handles EOF: cancel the job (kill the child), exit.
  // BUG (extra): exits without cancelling — the child is reparented and keeps running.
  pure def readerExit(s: Sc): Sc = {
    ...s, alive: false, reader: "gone", worker: "idle", pending: 0,
    children: if (BUG_EXIT_WITHOUT_CANCEL) s.children else 0,
    cleanExitMidJob: s.cleanExitMidJob or (s.diedMidJob and not(BUG_EXIT_WITHOUT_CANCEL)),
  }

  // Some thread is blocked in read(stdin) and has been woken by EOF: the dedicated reader
  // (real), or the single-threaded main loop while it is idle (it reads stdin between jobs).
  pure def eofPending(s: Sc): bool =
    s.alive and not(s.parentAlive) and
    (if (BUG_SINGLE_THREAD_SIDECAR) s.worker == "idle" else s.reader == "woken")

  action scStep = any {
    // parent writes a request; the reader (or, single-threaded, the idle main loop) reads it
    all { sc.parentAlive, sc.alive, sc.sent < MAX_REQ, sc.pending == 0,
          BUG_SINGLE_THREAD_SIDECAR implies sc.worker == "idle",
          sc' = { ...sc, sent: sc.sent + 1, pending: 1 } },
    // worker starts the job: spawns a child (cargo / rustc)
    all { sc.alive, sc.worker == "idle", sc.pending == 1,
          sc' = { ...sc, worker: "running", children: 1, pending: 0 } },
    // the job finishes normally (a runaway job may never take this step)
    all { sc.alive, sc.worker == "running",
          sc' = { ...sc, worker: "idle", children: 0, jobDone: true } },
    // the parent dies: stdin closes. A reader blocked in read(stdin) wakes with EOF.
    all { sc.parentAlive,
          sc' = { ...sc, parentAlive: false,
                  diedMidJob: sc.worker == "running",
                  reader: if (not(BUG_SINGLE_THREAD_SIDECAR) and sc.alive and sc.reader == "blocked") "woken" else sc.reader } },
    // real: the woken reader thread handles EOF
    all { not(BUG_SINGLE_THREAD_SIDECAR), sc.alive, sc.reader == "woken", sc' = readerExit(sc) },
    // single-threaded: the main loop reads stdin only when the worker is idle
    all { BUG_SINGLE_THREAD_SIDECAR, sc.alive, sc.worker == "idle", not(sc.parentAlive),
          sc' = { ...sc, alive: false, reader: "gone", pending: 0,
                  cleanExitMidJob: sc.cleanExitMidJob or (sc.diedMidJob and sc.children == 0) } },
    // time passes after parent death while the sidecar or a child lives. Scheduling assumption:
    // a thread the kernel has woken (EOF on a blocked read) runs before time advances.
    all { not(sc.parentAlive), sc.alive or sc.children > 0, not(eofPending(sc)),
          sc' = { ...sc, ticks: if (sc.ticks > GRACE) sc.ticks else sc.ticks + 1 } },
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = any {
    all { focus == "glob", globStep, ws' = ws, mir' = mir, trk' = trk, inl' = inl, sc' = sc, focus' = focus },
    all { focus == "ws", wsStep, glob' = glob, mir' = mir, trk' = trk, inl' = inl, sc' = sc, focus' = focus },
    all { focus == "mirror", mirStep, glob' = glob, ws' = ws, trk' = trk, inl' = inl, sc' = sc, focus' = focus },
    all { focus == "tracked", trkStep, glob' = glob, ws' = ws, mir' = mir, inl' = inl, sc' = sc, focus' = focus },
    all { focus == "inline", inlStep, glob' = glob, ws' = ws, mir' = mir, trk' = trk, sc' = sc, focus' = focus },
    all { focus == "sidecar", scStep, glob' = glob, ws' = ws, mir' = mir, trk' = trk, inl' = inl, focus' = focus },
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invGlobVisitBounded: bool = MODS.forall(m => {
    val r = walkOf(glob, m)
    r.q.length() == 0 and r.visits <= MODS.size()
  })
  val invGlobResolutionExact: bool = all {
    groupIndex(glob.loc) == naiveIndex(glob.loc),
    MODS.forall(m => walkOf(glob, m).items == truthItems(glob, m)),
  }
  val invMultiWorkspaceRoutingSound: bool = all {
    ws.touched.forall(f => route(ws, f) == owner(ws, f)),
    not(ws.landedBroken),
  }
  val invMirrorPreservesExecBits: bool =
    mir.synced implies MPATHS.forall(p => mir.mirror.get(p).exists and
      mir.mirror.get(p).bytes == mir.repo.get(p).bytes and mir.mirror.get(p).exec == mir.repo.get(p).exec)
  val invTrackedTargetPreserved: bool = importSet(trk) == expected(trk) and mirrorSet(trk) == expected(trk)
  val invInlineModCallersComplete: bool = all {
    not(inl.edgesMismatch),
    not(inl.renameMissed),
    not(inl.impactedMismatch),
  }
  val invTestTargetsCheckedSound: bool = not(inl.testsSkipped) and not(inl.brokenLanded)
  val invNoOrphanOnParentDeath: bool = all {
    sc.ticks <= GRACE,
    not(sc.alive) implies sc.children == 0,
    sc.parentAlive implies sc.alive,
  }

  val invAll: bool = all {
    invGlobVisitBounded,
    invGlobResolutionExact,
    invMultiWorkspaceRoutingSound,
    invMirrorPreservesExecBits,
    invTrackedTargetPreserved,
    invInlineModCallersComplete,
    invTestTargetsCheckedSound,
    invNoOrphanOnParentDeath,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  pure def resolvedExactly(g: Glob, m: str): bool = {
    val r = walkOf(g, m)
    r.q.length() == 0 and r.items == truthItems(g, m)
  }
  // A <-> B: resolving A drains after 2 visits and sees B's item
  val obsGlobTwoCycleResolved: bool = all {
    glob.edges.contains(("A", "B")), glob.edges.contains(("B", "A")),
    GSYMS.exists(s => glob.loc.get(s) == "B"),
    resolvedExactly(glob, "A"), walkOf(glob, "A").visits == 2,
  }
  // A -> B -> C -> A: every module resolves every live item, 3 visits each
  val obsGlobThreeCycleResolved: bool = all {
    glob.edges.contains(("A", "B")), glob.edges.contains(("B", "C")), glob.edges.contains(("C", "A")),
    GSYMS.forall(s => glob.loc.get(s) != "dead"),
    MODS.forall(m => resolvedExactly(glob, m) and walkOf(glob, m).visits == 3),
  }
  // diamond A -> B, A -> C, B -> C: C popped once
  val obsGlobDiamondResolved: bool = all {
    glob.edges.contains(("A", "B")), glob.edges.contains(("A", "C")), glob.edges.contains(("B", "C")),
    glob.loc.get("s1") == "C", resolvedExactly(glob, "A"), walkOf(glob, "A").visits == 3,
  }
  // two live symbols grouped into the same module
  val obsGroupedSiblings: bool = glob.loc.get("s1") == glob.loc.get("s2") and glob.loc.get("s1") != "dead" and
    groupIndex(glob.loc).get(glob.loc.get("s1")).size() == 2
  val obsNestedStandaloneRouted: bool = ws.nestedRouted
  val obsMultiWorkspaceCommitLanded: bool = ws.multiLanded
  val obsMultiWorkspaceBrokenRejected: bool = ws.brokenRejected
  val obsAgentCrateRoutedToRoot: bool = ws.touched.contains("agent.rs") and route(ws, "agent.rs") == ROOT
  // a plain crate matched by the root's members glob but excluded -> its own manifest
  val obsExcludedCrateOwnManifest: bool = ws.touched.contains("store.rs") and not(ws.storeHasWs) and
    route(ws, "store.rs") == "workspaces/worth-store"
  val obsStaleMirrorExecRepaired: bool = mir.staleRepaired and mir.synced
  val obsTrackedTargetIncluded: bool = trk.tracked.contains(NATIVE) and importSet(trk).contains(NATIVE) and mirrorSet(trk).contains(NATIVE)
  val obsIgnoredArtifactExcluded: bool = not(listing(trk).contains("target/debug/out.rs")) and importSet(trk).contains(NATIVE)
  val obsUserExcludeHonored: bool = trk.tracked.contains("vendor/huge.rs") and trk.userExcl.contains("vendor/huge.rs") and
    not(importSet(trk).contains("vendor/huge.rs"))
  val obsTestCallerRenamedViaGlob: bool = inl.renamedViaGlob
  val obsTestCallerRenamedViaSuper: bool = inl.renamedViaSuper
  val obsPartialRenameRejected: bool = inl.partialRenameRejected
  val obsTestTypeErrorRejected: bool = inl.testErrRejected
  val obsParentDeathMidJobCleanExit: bool = sc.cleanExitMidJob
  val obsJobCompleted: bool = sc.jobDone and sc.parentAlive
}

module rscale_real {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_no_glob_visited {
  import rscale_core(
    BUG_NO_GLOB_VISITED = true, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_group_overwrite {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = true, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_walk_from_import_root {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = true,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_any_workspace_passes {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = true, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_mirror_write_only {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = true, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_target_dir_skip {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = true,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_inline_mod_no_scope {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = true, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_skip_cfg_test {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = true, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_single_thread_sidecar {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = true,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_exit_without_cancel {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = true, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_ignore_local_glob {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = true, BUG_IGNORE_WS_EXCLUDE = false,
  ).*
}

module rscale_bug_ignore_ws_exclude {
  import rscale_core(
    BUG_NO_GLOB_VISITED = false, BUG_GROUP_OVERWRITE = false, BUG_WALK_FROM_IMPORT_ROOT = false,
    BUG_ANY_WORKSPACE_PASSES = false, BUG_MIRROR_WRITE_ONLY = false, BUG_TARGET_DIR_SKIP = false,
    BUG_INLINE_MOD_NO_SCOPE = false, BUG_SKIP_CFG_TEST = false, BUG_SINGLE_THREAD_SIDECAR = false,
    BUG_EXIT_WITHOUT_CANCEL = false, BUG_IGNORE_LOCAL_GLOB = false, BUG_IGNORE_WS_EXCLUDE = true,
  ).*
}
