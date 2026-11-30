// -*- mode: Bluespec; -*-
// SACE v3 — Model 18: O(k) VM-local delta bundles (`crates/sace-server/src/delta.rs`) and the
// concurrent SQLite WAL `ReadPool` (`crates/sace-store-sqlite/src/lib.rs`)
//
//   (1) delta equivalence & completeness: `compute_snapshot_delta(base, target)` applied to a VM
//       workspace projected at `base` yields EXACTLY `project(target)`, and `compute_tx_delta`
//       applied to `project(tx.base)` yields EXACTLY `project(overlay(tx.base, staged ops))`.
//       Snapshot deltas are seeded by `changed_containers_between` (every delta-touched container,
//       every touched symbol's container at BOTH ends, the live callers' containers of every symbol
//       whose face — name / container / liveness — changed; a container PATH change returns `None`
//       = full diff). Tx deltas are seeded from the staged ops (touched containers, staged symbols
//       at base and staged container, base callers of staged symbols and of every base member of a
//       touched container). `diff_projections` writes a target file unless identical at base and
//       deletes a base file only if no target file has its path: writes and deletes are disjoint;
//   (2) delta apply integrity: `apply_delta_to_dir` verifies the ETag, every SHA-256, every path
//       (no `..` / absolute / symlinked ancestor / duplicate) BEFORE touching disk; it then unlinks
//       deletes and writes every file as a fresh inode (temp file + rename), so a hard-linked shared
//       base image is never mutated in place; an I/O failure mid-way is repaired by re-applying the
//       same verified bundle (idempotent); a matching `If-None-Match` is answered `304`;
//   (3) tx delta ownership: `GET /tx/{tx_id}/delta` serves an open tx's staged delta only to its
//       owner (or an admin); other repo readers and outsiders get 403;
//   (4) ReadPool single-snapshot reads: a pooled lease runs ONE `BEGIN DEFERRED` read transaction
//       (pinned at its first SELECT), so every query of the call sees one committed version while
//       the writer keeps committing; the writer-mutex fallback (`:memory:` / BEGIN failed) is
//       autocommit but serialized against the in-process writer by the writer mutex;
//   (5) ReadPool lock order: no thread ever requests a lease or the writer lock while holding a
//       lease (BM25 search-index backfill drops its lease before `BEGIN IMMEDIATE` on the writer),
//       so the wait-for graph has no cycle (with a pool, and on `:memory:` where the "lease" IS the
//       writer mutex), and a read-only pooled connection never performs a write.
//
// Proven unbounded in `proofs/SACE/DeltaAndReadPool.lean`.
//
// State-space shape. As in Models 15 / 16 / 17 the five concerns share NO state: every variable
// belongs to exactly one concern and every invariant reads exactly one concern's variable. `init`
// picks a `focus` concern nondeterministically and only that concern's actions are enabled, so TLC
// explores the DISJOINT UNION of the five state spaces instead of their Cartesian product.
//
// Sizes (exhaustive TLC):
//   delta   containers {A (path 1, holds f), B (path 2, calls f), C (absent)}, paths {1, 2, 3};
//           ops: edit a body, move a container's path, create C, delete a container (+ its
//           members), edit f's body, rename f, move f, delete f; <= 3 edits in total (commits on
//           HEAD + staged tx ops, <= 2 per tx); VM syncs by snapshot delta or by tx delta (commit)
//   apply   workspace {a, b} hard-linked to a shared base image, c absent; outside-root targets
//           `../x` (stands for every rejected spelling: `..`, `.`, absolute, NUL, backslash) and
//           `lnk/f` (lnk = symlink out of the root); paths are flat (no file <-> directory moves); <= 2 fetched bundles to any target
//           over {absent, 1, 2}^3, tampered (etag / sha / traversal / symlink / duplicate) or not;
//           I/O failure after any prefix of the ops; retry, re-apply, 304 revalidation; <= 4 applies
//   owner   agents {owner, peer (another committer), reader (repo Read), outsider (no ACL), admin};
//           txs {t1 (owner), t2 (peer)}; stage, end, request any tx delta as any agent; <= 3 req
//   pin     readers {r1, r2}, pool {0 or 1 slot}, writer commits HEAD 0..3; lease (pooled read tx
//           or writer fallback, BEGIN may fail), q1, q2, release; <= 2 calls per reader
//   lock    threads {th1, th2} running `search_symbols_filtered`, a writer committing HEAD 0..2;
//           pool of 1 slot or `:memory:`; the search index starts stale (older build)
//
//   invDeltaEquivFullProjection   the VM workspace equals `project(vmAt)` after every snapshot /
//                                 tx delta; every delta's written and deleted paths are disjoint
//   invDeltaApplySafeAndAtomic    the shared base image is unchanged; nothing outside the root is
//                                 written; a validation-rejected apply left the workspace
//                                 bit-for-bit unchanged; a successful apply (incl. retry after an
//                                 I/O failure) left workspace == pre-apply ⊕ bundle
//   invTxDeltaOwnerOnly           every served tx delta went to the tx's owner or an admin
//   invReadPoolSingleSnapshot     every completed read call saw ONE committed version v with
//                                 head-at-lease <= v <= head-at-return
//   invReadPoolLockOrderSafe      no thread requests a resource while holding a lease; no wait-for
//                                 cycle; no write on a read-only pooled connection
//
// Planted bugs (each a TLC [violation] of its target invariant, [ok] on all the others):
//   dr_bug_delta_miss_delete          (1) `files_deleted` dropped: stale files stay on the VM
//   dr_bug_delta_miss_ref_container   (1) callers' containers not seeded: a rename / move / delete
//                                         leaves a caller's rendered import stale
//   dr_bug_apply_mutate_hardlink      (2) in-place write through a hard link: base image corrupted
//   dr_bug_apply_no_precheck          (2) validate-as-you-go: a late ETag / digest / path failure
//                                         leaves a partial workspace
//   dr_bug_apply_allow_traversal      (2) `..` / symlinked-ancestor paths accepted: writes escape
//   dr_bug_tx_delta_no_owner_check    (3) any repo reader reads another agent's staged tx delta
//   dr_bug_readpool_no_read_tx        (4) pooled lease without `BEGIN`: q1 at v, q2 at v+1 (torn)
//   dr_bug_backfill_holds_lease       (5) backfill requests the writer lock while holding its lease
//                                         (`:memory:`: self-deadlock on the writer mutex)
//   dr_bug_read_conn_writes           (5) backfill rebuilds the index on the read-only connection

module dr_core {
  const BUG_DELTA_MISS_DELETE: bool
  const BUG_DELTA_MISS_REF_CONTAINER: bool
  const BUG_APPLY_MUTATE_HARDLINK: bool
  const BUG_APPLY_NO_PRECHECK: bool
  const BUG_APPLY_ALLOW_TRAVERSAL: bool
  const BUG_TX_DELTA_NO_OWNER_CHECK: bool
  const BUG_READPOOL_NO_READ_TX: bool
  const BUG_BACKFILL_HOLDS_LEASE: bool
  const BUG_READ_CONN_WRITES: bool

  pure val CONCERNS: Set[str] = Set("delta", "apply", "owner", "pin", "lock")

  // ════════════════════════════════════════════════════════════════════════
  // (1) Delta equivalence & completeness
  // ════════════════════════════════════════════════════════════════════════

  pure val CTRS: Set[str] = Set("A", "B", "C")
  pure val PATHS: Set[int] = Set(1, 2, 3)
  pure val MAX_EDITS: int = 3
  pure val MAX_TX_OPS: int = 2

  type Ctr = { alive: bool, path: int, body: int }
  type Sym = { alive: bool, name: int, home: str, body: int }
  // one symbol `f`; container B's code calls f (a resolved reference by symbol id)
  type Repo = { ctr: str -> Ctr, f: Sym }
  pure def callsF(c: str): bool = c == "B"
  pure val R0: Repo = {
    ctr: Map("A" -> { alive: true, path: 1, body: 0 }, "B" -> { alive: true, path: 2, body: 0 },
             "C" -> { alive: false, path: 3, body: 0 }),
    f: { alive: true, name: 1, home: "A", body: 0 },
  }

  // A projected file: the container's own text, its members (name + body), and the import its
  // calls render (callee name, liveness, callee container path).
  type Text = { body: int, members: Set[(int, int)], imp: Set[(int, bool, int)] }
  pure def render(r: Repo, c: str): Text = {
    body: r.ctr.get(c).body,
    members: if (r.f.alive and r.f.home == c) Set((r.f.name, r.f.body)) else Set(),
    imp: if (callsF(c))
           Set(if (r.f.alive) (r.f.name, true, r.ctr.get(r.f.home).path) else (r.f.name, false, 0))
         else Set(),
  }
  // the files of the live containers among `cs` (paths of live containers are unique)
  pure def filesOf(r: Repo, cs: Set[str]): int -> Text =
    cs.fold(Map(), (m, c) => if (r.ctr.get(c).alive) m.put(r.ctr.get(c).path, render(r, c)) else m)
  pure def project(r: Repo): int -> Text = filesOf(r, CTRS)
  pure def pathFree(r: Repo, p: int): bool = CTRS.forall(c => not(r.ctr.get(c).alive and r.ctr.get(c).path == p))

  type Delta = { w: int -> Text, d: Set[int] }
  // `diff_projections` over the candidate containers
  pure def diffProj(base: Repo, target: Repo, changed: Set[str]): Delta = {
    val old = filesOf(base, changed)
    val new = filesOf(target, changed)
    { w: new.keys().filter(p => not(old.keys().contains(p)) or old.get(p) != new.get(p)).mapBy(p => new.get(p)),
      // BUG (1a): `files_deleted` is never filled in
      d: if (BUG_DELTA_MISS_DELETE) Set() else old.keys().exclude(new.keys()) }
  }
  // `apply_delta_to_dir` on the VM (path-level: deletes, then writes)
  pure def applyDelta(fs: int -> Text, dl: Delta): int -> Text =
    fs.keys().exclude(dl.d).union(dl.w.keys()).mapBy(p => if (dl.w.keys().contains(p)) dl.w.get(p) else fs.get(p))

  pure def face(s: Sym): (int, str, bool) = (s.name, s.home, s.alive)
  // `changed_containers_between` (None = CTRS: full diff)
  pure def snapSeeds(base: Repo, target: Repo): Set[str] = {
    val pathMoved = CTRS.exists(c => base.ctr.get(c).alive and target.ctr.get(c).alive and
                                     base.ctr.get(c).path != target.ctr.get(c).path)
    if (pathMoved) CTRS
    else {
      val ctrChanged = CTRS.filter(c => base.ctr.get(c) != target.ctr.get(c))
      val homes = if (base.f != target.f) Set(base.f.home, target.f.home) else Set()
      // BUG (1b): live callers of a symbol whose face changed are not re-projected
      val callers = if (face(base.f) != face(target.f) and not(BUG_DELTA_MISS_REF_CONTAINER))
                      CTRS.filter(c => callsF(c) and target.ctr.get(c).alive) else Set()
      ctrChanged.union(homes).union(callers)
    }
  }
  pure def snapDelta(base: Repo, target: Repo): Delta = diffProj(base, target, snapSeeds(base, target))

  // Edit ops (one vocabulary for commits on HEAD and staged tx ops).
  //   k: "body" (c) | "cpath" (c, v = path) | "create" (c, v = path) | "delctr" (c)
  //    | "fbody" | "rename" | "move" (c) | "delsym"
  type Op = { k: str, c: str, v: int }
  pure def isCtrOp(o: Op): bool = Set("body", "cpath", "create", "delctr").contains(o.k)
  pure def isSymOp(o: Op): bool = Set("fbody", "rename", "move", "delsym").contains(o.k)
  pure def applyOp(r: Repo, o: Op): Repo = {
    val cr = r.ctr.get(o.c)
    if (o.k == "body") { ...r, ctr: r.ctr.set(o.c, { ...cr, body: 1 - cr.body }) }
    else if (o.k == "cpath") { ...r, ctr: r.ctr.set(o.c, { ...cr, path: o.v }) }
    else if (o.k == "create") { ...r, ctr: r.ctr.set(o.c, { alive: true, path: o.v, body: 0 }) }
    // deleting a container deletes its members
    else if (o.k == "delctr") { ...r, ctr: r.ctr.set(o.c, { ...cr, alive: false }),
                                f: if (r.f.home == o.c) { ...r.f, alive: false } else r.f }
    else if (o.k == "fbody") { ...r, f: { ...r.f, body: 1 - r.f.body } }
    else if (o.k == "rename") { ...r, f: { ...r.f, name: 3 - r.f.name } }
    else if (o.k == "move") { ...r, f: { ...r.f, home: o.c } }
    else { ...r, f: { ...r.f, alive: false } }
  }
  pure def enabledOp(r: Repo, o: Op): bool = {
    val cr = r.ctr.get(o.c)
    if (o.k == "body") cr.alive
    else if (o.k == "cpath") cr.alive and cr.path != o.v and pathFree(r, o.v)
    else if (o.k == "create") not(cr.alive) and pathFree(r, o.v)
    else if (o.k == "delctr") cr.alive
    else if (o.k == "move") r.f.alive and cr.alive and r.f.home != o.c
    else r.f.alive
  }
  // The staged form of an op: a container delete also stages its members' symbol deletes.
  pure def stagedOps(r: Repo, o: Op): List[Op] =
    if (o.k == "delctr" and r.f.alive and r.f.home == o.c) [{ k: "delsym", c: o.c, v: 0 }, o] else [o]
  pure def overlay(base: Repo, ops: List[Op]): Repo = ops.foldl(base, (r, o) => applyOp(r, o))
  // `compute_tx_delta`'s seeds
  pure def txSeeds(base: Repo, ops: List[Op]): Set[str] = {
    val ov = overlay(base, ops)
    val touched = ops.foldl(Set(), (s, o) => if (isCtrOp(o)) s.union(Set(o.c)) else s)
    val fWritten = ops.foldl(false, (b, o) => b or isSymOp(o))
    val homes = if (fWritten) Set(base.f.home, ov.f.home) else Set()
    // referenced = staged symbols ∪ base members of touched containers
    val referenced = fWritten or (base.f.alive and touched.contains(base.f.home))
    // BUG (1b): their base callers' containers are not seeded
    val callers = if (referenced and not(BUG_DELTA_MISS_REF_CONTAINER))
                    CTRS.filter(c => callsF(c) and base.ctr.get(c).alive) else Set()
    touched.union(homes).union(callers)
  }
  pure def txDelta(base: Repo, ops: List[Op]): Delta = diffProj(base, overlay(base, ops), txSeeds(base, ops))
  pure def disjoint(dl: Delta): bool = dl.w.keys().intersect(dl.d) == Set()

  type Dl = {
    head: Repo,                 // main HEAD
    vmAt: Repo,                 // the snapshot the VM workspace claims to be at
    vm: int -> Text,            // the VM workspace files
    txOn: bool,
    txOps: List[Op],            // staged ops of the open tx (base = vmAt = head at begin)
    edits: int,
    lastDelta: Delta,
    // witnesses
    okSnap: bool,               // an O(k) snapshot delta (strict subset of containers) applied
    fullDiff: bool,             // a path move forced the full-diff fallback
    snapDeleted: bool,          // a snapshot delta deleted a file
    txRefRewrite: bool,         // a tx delta re-projected a caller container the tx never touched
    txDeleted: bool,            // a tx delta deleted a file
  }
  pure val EMPTY_DELTA: Delta = { w: Map(), d: Set() }
  pure val DL0: Dl = {
    head: R0, vmAt: R0, vm: project(R0), txOn: false, txOps: [], edits: 0, lastDelta: EMPTY_DELTA,
    okSnap: false, fullDiff: false, snapDeleted: false, txRefRewrite: false, txDeleted: false,
  }
  pure val OPS: Set[Op] =
    CTRS.map(c => { k: "body", c: c, v: 0 })
      .union(tuples(CTRS, PATHS).map(cp => { k: "cpath", c: cp._1, v: cp._2 }))
      .union(PATHS.map(p => { k: "create", c: "C", v: p }))
      .union(CTRS.map(c => { k: "delctr", c: c, v: 0 }))
      .union(CTRS.map(c => { k: "move", c: c, v: 0 }))
      .union(Set("fbody", "rename", "delsym").map(k => { k: k, c: "A", v: 0 }))

  // ════════════════════════════════════════════════════════════════════════
  // (2) Delta apply integrity, path safety & hard-link preservation
  // ════════════════════════════════════════════════════════════════════════

  pure val ROOT: Set[str] = Set("a", "b", "c")
  pure val ESC: Set[str] = Set("../x", "lnk/f")       // `..` component / symlinked ancestor `lnk`
  pure val ORDER: List[str] = ["../x", "a", "b", "c", "lnk/f"]   // sorted path order
  pure val CONTENTS: Set[int] = Set(0, 1, 2)            // 0 = absent
  pure val TAMPERS: Set[str] = Set("none", "etag", "sha", "traverse", "symlink", "dup")
  pure val MAX_FETCH: int = 2
  pure val MAX_APPLY: int = 4

  // A workspace entry is either a hard link to the shared base image's inode (`sh`) or an inode
  // of its own with content `own` (0 = no entry).
  type Ent = { sh: bool, own: int }
  type Fs = { img: str -> int, ws: str -> Ent, outside: int }
  pure val IMG0: str -> int = Map("a" -> 1, "b" -> 1, "c" -> 0)
  pure val FS0: Fs = {
    img: IMG0, ws: Map("a" -> { sh: true, own: 0 }, "b" -> { sh: true, own: 0 }, "c" -> { sh: false, own: 0 }),
    outside: 0,
  }
  pure def contentOf(fs: Fs, p: str): int = if (fs.ws.get(p).sh) fs.img.get(p) else fs.ws.get(p).own
  pure def logical(fs: Fs): str -> int = ROOT.mapBy(p => contentOf(fs, p))

  // shaBad: a written path whose sha256 does not match its content ("" = none)
  type Bundle = { w: str -> int, d: Set[str], shaBad: str, dup: bool, etagOk: bool, etag: int }
  pure val B0: Bundle = { w: Map(), d: Set(), shaBad: "", dup: false, etagOk: true, etag: 0 }
  pure def opList(b: Bundle): List[(str, str)] =
    ORDER.foldl([], (l, p) => if (b.d.contains(p)) l.append(("del", p)) else l)
      .concat(ORDER.foldl([], (l, p) => if (b.w.keys().contains(p)) l.append(("put", p)) else l))
  pure def doOp(fs: Fs, b: Bundle, op: (str, str)): Fs = {
    val p = op._2
    if (ESC.contains(p)) { ...fs, outside: if (op._1 == "put") b.w.get(p) else 9 }
    else if (op._1 == "del") { ...fs, ws: fs.ws.set(p, { sh: false, own: 0 }) }
    // BUG (2a): write in place through the hard link: the shared base image changes
    else if (BUG_APPLY_MUTATE_HARDLINK and fs.ws.get(p).sh) { ...fs, img: fs.img.set(p, b.w.get(p)) }
    // real: temp file + rename = a fresh inode replaces the link
    else { ...fs, ws: fs.ws.set(p, { sh: false, own: b.w.get(p) }) }
  }
  // BUG (2c): `..` / symlinked-ancestor paths accepted
  pure def pathOk(p: str): bool = BUG_APPLY_ALLOW_TRAVERSAL or ROOT.contains(p)
  pure def precheck(b: Bundle): bool =
    b.etagOk and b.shaBad == "" and not(b.dup) and b.w.keys().union(b.d).forall(p => pathOk(p))
  // the first k ops of a prechecked bundle (k < #ops: an I/O failure after k ops)
  pure def runOps(fs: Fs, b: Bundle, k: int): Fs =
    opList(b).foldl((fs, 0), (acc, op) => if (acc._2 < k) (doOp(acc._1, b, op), acc._2 + 1) else acc)._1
  // BUG (2b): validate each op as it is reached, the ETag / duplicate check after the writes
  pure def inlineApply(fs: Fs, b: Bundle): (Fs, bool) = {
    val r = opList(b).foldl((fs, true), (acc, op) =>
      if (not(acc._2)) acc
      else if (not(pathOk(op._2)) or (op._1 == "put" and b.shaBad == op._2)) (acc._1, false)
      else (doOp(acc._1, b, op), true))
    (r._1, r._2 and b.etagOk and not(b.dup))
  }
  // the server's bundle bringing logical state `cur` to `tgt`, then tampered in flight
  pure def mkBundle(cur: str -> int, tgt: str -> int, tamper: str): Bundle = {
    val w = ROOT.filter(p => tgt.get(p) != 0 and tgt.get(p) != cur.get(p)).mapBy(p => tgt.get(p))
    val d = ROOT.filter(p => tgt.get(p) == 0 and cur.get(p) != 0)
    val firstW = ORDER.foldl("", (s, p) => if (s == "" and w.keys().contains(p)) p else s)
    val b = { w: w, d: d, shaBad: "", dup: false, etagOk: true,
              etag: 1 + tgt.get("a") * 9 + tgt.get("b") * 3 + tgt.get("c") }
    if (tamper == "etag") { ...b, etagOk: false }
    else if (tamper == "sha") { ...b, shaBad: firstW }
    else if (tamper == "traverse") { ...b, w: w.put("../x", 1) }
    else if (tamper == "symlink") { ...b, w: w.put("lnk/f", 2) }
    else if (tamper == "dup") { ...b, dup: true }
    else b
  }
  pure def expected(pre: str -> int, b: Bundle): str -> int =
    ROOT.mapBy(p => if (b.w.keys().contains(p)) b.w.get(p) else if (b.d.contains(p)) 0 else pre.get(p))

  // st: "idle" | "fetched" | "ok" | "ioerr" | "rejected"
  type Ap = {
    fs: Fs,
    st: str,
    pend: Bundle,
    pre: str -> int,            // logical workspace when the pending bundle was fetched
    fetches: int,
    applies: int,
    lastEtag: int,              // ETag of the last successfully applied bundle
    rejectedChanged: bool,      // ghost: a rejected apply changed the workspace
    // witnesses
    okOverLink: bool,           // an apply replaced a hard-linked entry; the base image is intact
    rejectedTamper: bool,       // a tampered bundle was rejected
    retryOk: bool,              // an apply after an I/O failure completed
    reapplyStable: bool,        // re-applying a verified bundle changed nothing
    hit304: bool,               // revalidation answered 304
  }
  pure val AP0: Ap = {
    fs: FS0, st: "idle", pend: B0, pre: logical(FS0), fetches: 0, applies: 0, lastEtag: 0,
    rejectedChanged: false, okOverLink: false, rejectedTamper: false, retryOk: false,
    reapplyStable: false, hit304: false,
  }

  // ════════════════════════════════════════════════════════════════════════
  // (3) Tx delta ownership isolation
  // ════════════════════════════════════════════════════════════════════════

  pure val AGENTS: Set[str] = Set("owner", "peer", "reader", "outsider", "admin")
  pure val OTXS: Set[str] = Set("t1", "t2")
  pure def txOwner(t: str): str = if (t == "t1") "owner" else "peer"
  pure def hasRepoRead(a: str): bool = a != "outsider"
  pure def isAdmin(a: str): bool = a == "admin"
  pure val MAX_REQ: int = 3
  type Ow = {
    open: str -> bool,
    staged: str -> int,         // number of staged ops (the secret)
    reqs: int,
    served: Set[(str, str)],    // (agent, tx) pairs that received a delta body
    denied: Set[(str, str)],    // ... that got 403
  }
  pure val OW0: Ow = { open: OTXS.mapBy(_ => true), staged: OTXS.mapBy(_ => 0), reqs: 0, served: Set(), denied: Set() }

  // ════════════════════════════════════════════════════════════════════════
  // (4) ReadPool single-snapshot consistency
  // ════════════════════════════════════════════════════════════════════════

  pure val READERS: Set[str] = Set("r1", "r2")
  pure val P_MAX_HEAD: int = 3
  pure val MAX_CALLS: int = 2
  // ph: "idle" | "leased" | "q1" ; kind: "pool" (read tx) | "raw" (bug: pooled, no BEGIN) | "writer"
  type Rd = { ph: str, kind: str, began: int, pin: int, r1: int, calls: int }
  pure val RD0: Rd = { ph: "idle", kind: "", began: 0, pin: -1, r1: -1, calls: 0 }
  type Pn = {
    pool: int,                  // pooled slots (0: `:memory:`)
    head: int,
    slot: str,                  // holder of the (single) pool slot ("" = free)
    wmu: str,                   // holder of the writer mutex ("" = free)
    rd: str -> Rd,
    torn: bool,                 // ghost: a completed call saw two versions / a version outside its window
    // witnesses
    pinnedAcross: bool,         // a pooled call's q2 returned its pin while HEAD had moved past it
    deferredPin: bool,          // a commit between BEGIN and q1 is visible (pinned at first SELECT)
    fallbackDone: bool,         // a writer-fallback call completed after the writer had to wait
    writerWaited: bool,
  }
  pure val PN0: Pn = {
    pool: 1, head: 0, slot: "", wmu: "", rd: READERS.mapBy(_ => RD0), torn: false,
    pinnedAcross: false, deferredPin: false, fallbackDone: false, writerWaited: false,
  }
  // the version a query of reader x observes
  pure def qVer(p: Pn, x: Rd): int = if (x.kind == "pool") (if (x.pin >= 0) x.pin else p.head) else p.head

  // ════════════════════════════════════════════════════════════════════════
  // (5) ReadPool lock order & deadlock freedom
  // ════════════════════════════════════════════════════════════════════════

  pure val THREADS: Set[str] = Set("th1", "th2")
  pure val K_MAX_HEAD: int = 2
  // ph: "idle" | "wantLease" | "querying" | "wantW" | "inW" | "done"
  type Th = { ph: str, snap: int, iter: int, holds: Set[str], rebuilt: bool, out: str }
  pure val TH0: Th = { ph: "idle", snap: 0, iter: 0, holds: Set(), rebuilt: false, out: "" }
  type Lk = {
    mem: bool,                  // `:memory:`: a lease is the writer mutex itself
    head: int,
    idx: int,                   // snapshot the search index is synced to (-1: older build, stale)
    th: str -> Th,
    roWrite: bool,              // ghost: a write ran on a read-only pooled connection
    // witnesses
    fallbackAfterBackfill: bool,
    hitAfterBackfill: bool,
    skippedRebuild: bool,       // a backfill re-check under the writer lock found the index current
    blockedOnSlot: bool,
  }
  pure val LK0: Lk = {
    mem: false, head: 0, idx: -1, th: THREADS.mapBy(_ => TH0), roWrite: false,
    fallbackAfterBackfill: false, hitAfterBackfill: false, skippedRebuild: false, blockedOnSlot: false,
  }
  pure def leaseRes(k: Lk): str = if (k.mem) "W" else "slot"
  pure def holderOf(k: Lk, r: str): Set[str] = THREADS.filter(t => k.th.get(t).holds.contains(r))
  pure def wants(k: Lk, t: str): str = {
    val ph = k.th.get(t).ph
    if (ph == "wantLease") leaseRes(k) else if (ph == "wantW") "W" else ""
  }
  pure def waitsOn(k: Lk, t: str, u: str): bool = wants(k, t) != "" and holderOf(k, wants(k, t)).contains(u)

  // ── State ───────────────────────────────────────────────────────────────

  var focus: str
  var dl: Dl
  var ap: Ap
  var ow: Ow
  var pn: Pn
  var lk: Lk

  action init = {
    nondet f = CONCERNS.oneOf()
    nondet pool = Set(0, 1).oneOf()
    nondet mem = Set(false, true).oneOf()
    all { focus' = f, dl' = DL0, ap' = AP0, ow' = OW0,
          pn' = { ...PN0, pool: if (f == "pin") pool else 1 },
          lk' = { ...LK0, mem: if (f == "lock") mem else false } }
  }

  // ── (1) actions ─────────────────────────────────────────────────────────

  action dlStep = any {
    // another agent commits an op on HEAD
    nondet o = OPS.oneOf()
    all { not(dl.txOn), dl.edits < MAX_EDITS, enabledOp(dl.head, o),
          dl' = { ...dl, head: applyOp(dl.head, o), edits: dl.edits + 1 } },
    // the VM syncs to HEAD with a snapshot delta
    val dt = snapDelta(dl.vmAt, dl.head)
    val seeds = snapSeeds(dl.vmAt, dl.head)
    val after = applyDelta(dl.vm, dt)
    all { not(dl.txOn), dl.vmAt != dl.head,
          dl' = { ...dl, vmAt: dl.head, vm: after, lastDelta: dt,
                  okSnap: dl.okSnap or (seeds != CTRS and (dt.w.keys() != Set() or dt.d != Set()) and after == project(dl.head)),
                  fullDiff: dl.fullDiff or seeds == CTRS,
                  snapDeleted: dl.snapDeleted or dt.d != Set() } },
    // the agent begins a tx on HEAD (its VM is synced there)
    all { not(dl.txOn), dl.vmAt == dl.head, dl' = { ...dl, txOn: true, txOps: [] } },
    // stage an op in the tx
    nondet o = OPS.oneOf()
    val ov = overlay(dl.vmAt, dl.txOps)
    all { dl.txOn, dl.edits < MAX_EDITS, dl.txOps.length() < MAX_TX_OPS, enabledOp(ov, o),
          dl' = { ...dl, txOps: dl.txOps.concat(stagedOps(ov, o)), edits: dl.edits + 1 } },
    // the VM pulls the tx delta, applies it, runs tests, and the tx commits (HEAD = overlay)
    val dt = txDelta(dl.vmAt, dl.txOps)
    val ov = overlay(dl.vmAt, dl.txOps)
    val seeds = txSeeds(dl.vmAt, dl.txOps)
    val touched = dl.txOps.foldl(Set(), (s, o) => if (isCtrOp(o)) s.union(Set(o.c)) else s)
    val written = dl.txOps.foldl(false, (b, o) => b or isSymOp(o))
    all { dl.txOn, dl.txOps != [],
          dl' = { ...dl, txOn: false, txOps: [], head: ov, vmAt: ov, vm: applyDelta(dl.vm, dt), lastDelta: dt,
                  txRefRewrite: dl.txRefRewrite or
                    (written and CTRS.exists(c => not(touched.contains(c)) and c != dl.vmAt.f.home and c != ov.f.home and
                       seeds.contains(c) and ov.ctr.get(c).alive and dt.w.keys().contains(ov.ctr.get(c).path))),
                  txDeleted: dl.txDeleted or dt.d != Set() } },
    // abort the tx
    all { dl.txOn, dl' = { ...dl, txOn: false, txOps: [] } },
  }

  // ── (2) actions ─────────────────────────────────────────────────────────

  pure def applyOnce(a: Ap, k: int): Ap = {
    val b = a.pend
    val n = opList(b).length()
    val before = a.fs
    if (BUG_APPLY_NO_PRECHECK) {
      val r = inlineApply(before, b)
      if (r._2) { ...a, fs: r._1, st: "ok", applies: a.applies + 1, lastEtag: b.etag,
                  okOverLink: a.okOverLink or ROOT.exists(p => before.ws.get(p).sh and b.w.keys().contains(p)),
                  retryOk: a.retryOk or a.st == "ioerr" }
      else { ...a, fs: r._1, st: "rejected", applies: a.applies + 1,
             rejectedChanged: a.rejectedChanged or r._1 != before, rejectedTamper: true }
    }
    else if (not(precheck(b))) { ...a, st: "rejected", applies: a.applies + 1, rejectedTamper: true }
    else {
      val fs2 = runOps(before, b, k)
      if (k >= n) { ...a, fs: fs2, st: "ok", applies: a.applies + 1, lastEtag: b.etag,
                    okOverLink: a.okOverLink or ROOT.exists(p => before.ws.get(p).sh and b.w.keys().contains(p)),
                    retryOk: a.retryOk or a.st == "ioerr",
                    reapplyStable: a.reapplyStable or (a.st == "ok" and fs2 == before) }
      else { ...a, fs: fs2, st: "ioerr", applies: a.applies + 1 }
    }
  }

  action apStep = any {
    // fetch a bundle to any target (possibly tampered in flight)
    nondet ta = CONTENTS.oneOf()
    nondet tb = CONTENTS.oneOf()
    nondet tc = CONTENTS.oneOf()
    nondet tamper = TAMPERS.oneOf()
    val cur = logical(ap.fs)
    val tgt = Map("a" -> ta, "b" -> tb, "c" -> tc)
    all { ap.st != "fetched", ap.st != "ioerr", ap.fetches < MAX_FETCH, tgt != cur,
          ap' = { ...ap, st: "fetched", pend: mkBundle(cur, tgt, tamper), pre: cur, fetches: ap.fetches + 1 } },
    // apply the pending bundle (first attempt, or retry after an I/O failure): an I/O failure may
    // strike after any prefix of the ops
    nondet k = 0.to(6).oneOf()
    all { Set("fetched", "ioerr").contains(ap.st), ap.applies < MAX_APPLY, k <= opList(ap.pend).length(),
          ap' = applyOnce(ap, k) },
    // re-apply the bundle just applied (idempotent)
    all { ap.st == "ok", ap.applies < MAX_APPLY, ap' = applyOnce(ap, 99) },
    // revalidate: `If-None-Match: "<lastEtag>"` for the same (base, target) -> 304, nothing applied
    all { ap.st == "ok", not(ap.hit304), ap.pend.etag == ap.lastEtag, ap' = { ...ap, hit304: true } },
  }

  // ── (3) actions ─────────────────────────────────────────────────────────

  action owStep = any {
    // the owner stages a write in its open tx
    nondet t = OTXS.oneOf()
    all { ow.open.get(t), ow.staged.get(t) < 2, ow' = { ...ow, staged: ow.staged.set(t, ow.staged.get(t) + 1) } },
    // the tx ends (commit / abort / reaped)
    nondet t = OTXS.oneOf()
    all { ow.open.get(t), ow' = { ...ow, open: ow.open.set(t, false) } },
    // agent a requests GET /v1/repos/{repo}/tx/{t}/delta
    nondet a = AGENTS.oneOf()
    nondet t = OTXS.oneOf()
    val ok = hasRepoRead(a) and ow.open.get(t) and
             (BUG_TX_DELTA_NO_OWNER_CHECK or a == txOwner(t) or isAdmin(a))
    all { ow.reqs < MAX_REQ,
          ow' = { ...ow, reqs: ow.reqs + 1,
                  served: if (ok) ow.served.union(Set((a, t))) else ow.served,
                  denied: if (not(ok) and ow.open.get(t)) ow.denied.union(Set((a, t))) else ow.denied } },
  }

  // ── (4) actions ─────────────────────────────────────────────────────────

  action pnStep = any {
    // lease: a free pool slot + BEGIN DEFERRED (BUG: no BEGIN); BEGIN failed or no pool: the
    // pooled guard is dropped, then the writer mutex is taken (never both)
    nondet r = READERS.oneOf()
    nondet beginOk = Set(true, false).oneOf()
    val x = pn.rd.get(r)
    val pooled = pn.pool > 0 and pn.slot == "" and beginOk
    val fallback = (pn.pool == 0 or (pn.slot == "" and not(beginOk))) and pn.wmu == ""
    all { x.ph == "idle", x.calls < MAX_CALLS, pooled or fallback,
          pn' = { ...pn,
                  slot: if (pooled) r else pn.slot,
                  wmu: if (pooled) pn.wmu else r,
                  rd: pn.rd.set(r, { ...x, ph: "leased", began: pn.head, pin: -1, r1: -1, calls: x.calls + 1,
                                     kind: if (not(pooled)) "writer" else if (BUG_READPOOL_NO_READ_TX) "raw" else "pool" }) } },
    // query 1 (`head_refs_synced`): a read tx takes its snapshot at the first SELECT
    nondet r = READERS.oneOf()
    val x = pn.rd.get(r)
    all { x.ph == "leased",
          pn' = { ...pn, deferredPin: pn.deferredPin or (x.kind == "pool" and pn.head > x.began),
                  rd: pn.rd.set(r, { ...x, ph: "q1", r1: pn.head, pin: if (x.kind == "pool") pn.head else -1 }) } },
    // query 2 (`head_*` rows) and release
    nondet r = READERS.oneOf()
    val x = pn.rd.get(r)
    val v2 = qVer(pn, x)
    all { x.ph == "q1",
          pn' = { ...pn,
                  torn: pn.torn or v2 != x.r1 or x.r1 < x.began or x.r1 > pn.head,
                  pinnedAcross: pn.pinnedAcross or (x.kind == "pool" and v2 == x.r1 and pn.head > x.r1),
                  fallbackDone: pn.fallbackDone or (x.kind == "writer" and pn.writerWaited),
                  slot: if (pn.slot == r) "" else pn.slot,
                  wmu: if (pn.wmu == r) "" else pn.wmu,
                  rd: pn.rd.set(r, { ...x, ph: "idle", kind: "", pin: -1 }) } },
    // the writer commits a new snapshot (WAL: readers never block it; the writer mutex does)
    all { pn.head < P_MAX_HEAD, pn.wmu == "", pn' = { ...pn, head: pn.head + 1 } },
    // ... or has to wait for the writer mutex held by a fallback reader
    all { pn.head < P_MAX_HEAD, pn.wmu != "", not(pn.writerWaited), pn' = { ...pn, writerWaited: true } },
  }

  // ── (5) actions ─────────────────────────────────────────────────────────

  pure def setTh(k: Lk, t: str, x: Th): Lk = { ...k, th: k.th.set(t, x) }
  // after a backfill pass: loop again (at most 2 passes), else give up (in-memory ranking)
  pure def nextIter(x: Th): Th =
    if (x.iter + 1 < 2) { ...x, ph: "wantLease", iter: x.iter + 1, holds: Set() }
    else { ...x, ph: "done", iter: x.iter + 1, holds: Set(), out: "none" }

  action lkStep = any {
    // `search_symbols_filtered(HEAD snapshot)` starts
    nondet t = THREADS.oneOf()
    all { lk.th.get(t).ph == "idle", lk' = setTh(lk, t, { ...TH0, ph: "wantLease", snap: lk.head }) },
    // a thread blocks on a busy lease (witness only)
    nondet t = THREADS.oneOf()
    all { not(lk.mem), wants(lk, t) == "slot", holderOf(lk, "slot") != Set(), not(lk.blockedOnSlot),
          lk' = { ...lk, blockedOnSlot: true } },
    // lease + `find_synced_head_ref` + `search_fts_synced_snapshot` under the lease
    nondet t = THREADS.oneOf()
    val x = lk.th.get(t)
    val res = leaseRes(lk)
    all { x.ph == "wantLease", holderOf(lk, res) == Set(),
          lk' = if (lk.head != x.snap)
                  // historical snapshot (HEAD moved): None -> in-memory ranking
                  { ...setTh(lk, t, { ...x, ph: "done", out: "none" }),
                    fallbackAfterBackfill: lk.fallbackAfterBackfill or x.rebuilt }
                else if (lk.idx == x.snap)
                  setTh(lk, t, { ...x, ph: "querying", holds: Set(res) })
                else if (BUG_READ_CONN_WRITES)
                  // BUG (5b): rebuild the index on the read-only leased connection
                  { ...setTh(lk, t, nextIter({ ...x, rebuilt: true })), idx: x.snap, roWrite: true }
                else if (BUG_BACKFILL_HOLDS_LEASE)
                  // BUG (5a): request the writer lock while still holding the lease
                  setTh(lk, t, { ...x, ph: "wantW", holds: Set(res) })
                else
                  // real: drop the lease, then backfill on the writer
                  setTh(lk, t, { ...x, ph: "wantW", holds: Set() }) },
    // run the BM25 queries under the lease, release it
    nondet t = THREADS.oneOf()
    val x = lk.th.get(t)
    all { x.ph == "querying",
          lk' = { ...setTh(lk, t, { ...x, ph: "done", holds: Set(), out: "hit" }),
                  hitAfterBackfill: lk.hitAfterBackfill or x.iter > 0 } },
    // acquire the writer lock (`BEGIN IMMEDIATE`)
    nondet t = THREADS.oneOf()
    val x = lk.th.get(t)
    all { x.ph == "wantW", holderOf(lk, "W") == Set(),
          lk' = setTh(lk, t, { ...x, ph: "inW", holds: x.holds.union(Set("W")) }) },
    // re-check under the lock, rebuild if HEAD is still the snapshot and the index is stale, commit
    nondet t = THREADS.oneOf()
    val x = lk.th.get(t)
    val rebuild = lk.head == x.snap and lk.idx != x.snap
    all { x.ph == "inW",
          lk' = { ...setTh(lk, t, nextIter({ ...x, rebuilt: x.rebuilt or rebuild })),
                  idx: if (rebuild) x.snap else lk.idx,
                  skippedRebuild: lk.skippedRebuild or (lk.head == x.snap and not(rebuild)) } },
    // a finished call returns its thread to idle (at most one more call)
    nondet t = THREADS.oneOf()
    all { lk.th.get(t).ph == "done", lk.th.get(t).iter == 0, lk.th.get(t).out == "hit",
          lk' = setTh(lk, t, TH0) },
    // the writer commits (needs the writer mutex); a new build maintains the index in the commit
    all { lk.head < K_MAX_HEAD, holderOf(lk, "W") == Set(), lk' = { ...lk, head: lk.head + 1, idx: lk.head + 1 } },
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = any {
    all { focus == "delta", dlStep, ap' = ap, ow' = ow, pn' = pn, lk' = lk, focus' = focus },
    all { focus == "apply", apStep, dl' = dl, ow' = ow, pn' = pn, lk' = lk, focus' = focus },
    all { focus == "owner", owStep, dl' = dl, ap' = ap, pn' = pn, lk' = lk, focus' = focus },
    all { focus == "pin", pnStep, dl' = dl, ap' = ap, ow' = ow, lk' = lk, focus' = focus },
    all { focus == "lock", lkStep, dl' = dl, ap' = ap, ow' = ow, pn' = pn, focus' = focus },
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invDeltaEquivFullProjection: bool = all {
    dl.vm == project(dl.vmAt),
    disjoint(dl.lastDelta),
  }
  val invDeltaApplySafeAndAtomic: bool = all {
    ap.fs.img == IMG0,
    ap.fs.outside == 0,
    not(ap.rejectedChanged),
    ap.st == "ok" implies logical(ap.fs) == expected(ap.pre, ap.pend),
  }
  val invTxDeltaOwnerOnly: bool =
    ow.served.forall(at => at._1 == txOwner(at._2) or isAdmin(at._1))
  val invReadPoolSingleSnapshot: bool = not(pn.torn)
  val invReadPoolLockOrderSafe: bool = all {
    THREADS.forall(t => wants(lk, t) != "" implies lk.th.get(t).holds == Set()),
    THREADS.forall(t => not(waitsOn(lk, t, t))),
    THREADS.forall(t => THREADS.forall(u => not(waitsOn(lk, t, u) and waitsOn(lk, u, t)))),
    not(lk.roWrite),
  }

  val invAll: bool = all {
    invDeltaEquivFullProjection,
    invDeltaApplySafeAndAtomic,
    invTxDeltaOwnerOnly,
    invReadPoolSingleSnapshot,
    invReadPoolLockOrderSafe,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  val obsOkSnapshotDeltaApplied: bool = dl.okSnap
  val obsFullDiffFallbackOnPathMove: bool = dl.fullDiff and dl.vm == project(dl.vmAt)
  val obsSnapshotDeltaDeletes: bool = dl.snapDeleted
  val obsTxDeltaCrossContainerRewrite: bool = dl.txRefRewrite
  val obsTxDeltaDeletes: bool = dl.txDeleted
  val obsHardLinkedBaseUntouched: bool = ap.okOverLink and ap.fs.img == IMG0
  val obsTamperedBundleRejected: bool = ap.rejectedTamper and ap.st == "rejected"
  val obsRetryAfterIoErrorOk: bool = ap.retryOk
  val obsReapplyIdempotent: bool = ap.reapplyStable
  val obsEtag304: bool = ap.hit304
  val obsOwnerReadsOwnTxDelta: bool = ow.served.contains(("owner", "t1"))
  val obsAdminReadsTxDelta: bool = OTXS.exists(t => ow.served.contains(("admin", t)))
  val obsNonOwnerForbidden: bool = ow.denied.contains(("reader", "t1")) or ow.denied.contains(("peer", "t1"))
  val obsPinnedAcrossLiveCommit: bool = pn.pinnedAcross
  val obsDeferredPinAtFirstSelect: bool = pn.deferredPin
  val obsWriterFallbackConsistent: bool = pn.fallbackDone
  val obsBackfillReleaseRebuildFallback: bool = lk.fallbackAfterBackfill
  val obsBackfillThenHit: bool = lk.hitAfterBackfill
  val obsBackfillRecheckSkipsRebuild: bool = lk.skippedRebuild
  val obsBlockedOnBusySlot: bool = lk.blockedOnSlot
}

module dr_real {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_delta_miss_delete {
  import dr_core(
    BUG_DELTA_MISS_DELETE = true, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_delta_miss_ref_container {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = true,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_apply_mutate_hardlink {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = true, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_apply_no_precheck {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = true,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_apply_allow_traversal {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = true, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_tx_delta_no_owner_check {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = true,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false,
    BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_readpool_no_read_tx {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = true, BUG_BACKFILL_HOLDS_LEASE = false, BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_backfill_holds_lease {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = true, BUG_READ_CONN_WRITES = false,
  ).*
}

module dr_bug_read_conn_writes {
  import dr_core(
    BUG_DELTA_MISS_DELETE = false, BUG_DELTA_MISS_REF_CONTAINER = false,
    BUG_APPLY_MUTATE_HARDLINK = false, BUG_APPLY_NO_PRECHECK = false,
    BUG_APPLY_ALLOW_TRAVERSAL = false, BUG_TX_DELTA_NO_OWNER_CHECK = false,
    BUG_READPOOL_NO_READ_TX = false, BUG_BACKFILL_HOLDS_LEASE = false, BUG_READ_CONN_WRITES = true,
  ).*
}
