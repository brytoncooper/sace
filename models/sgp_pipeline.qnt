// SGP request-local handles and transaction dispatch (issue #201).
// Two concurrent requests and one independent peer commit. The peer can only
// write an unrelated symbol. A rebase moves the base and preserves staged writes.
// Issue #240 adds file-level edit(path, old, new) routing, whole-file write_file
// under a path ACL, and pr/merge behind the same engine check. Session-scoped
// handles across turns are modelled in sgp_session_handles below.
module sgp_pipeline {
  const LEAK_ON_ERROR: bool
  const ALLOW_AMBIGUOUS_ROUTE: bool
  const STAGE_UNCHANGED_ON_OVERWRITE: bool
  const SKIP_PATH_ACL: bool
  const SKIP_MERGE_AUTH: bool
  pure val sessions = Set("A", "B")
  pure val principals = Set("A", "B", "reader")
  pure val symbols = Set("x", "y")
  pure val versioned = symbols.union(Set("outside", "z"))
  pure val retryLimit = 1

  type Versions = str -> int
  type Pipeline = {
    phase: str, open: bool, implicitTx: bool, discovered: Set[str],
    staged: Set[str], base: Versions, originalBase: Versions, retries: int,
    author: str, claim: str, target: str,
    published: str, routeViolation: bool, writeViolation: bool,
  }
  var pipes: str -> Pipeline
  var headVersions: Versions

  pure def emptyPipe(base: Versions): Pipeline = {
    phase: "active", open: false, implicitTx: false, discovered: Set(),
    staged: Set(), base: base, originalBase: base, retries: 0,
    author: "", claim: "", target: "",
    published: "", routeViolation: false, writeViolation: false,
  }

  action init = {
    val zero = versioned.mapBy(_ => 0)
    all { headVersions' = zero, pipes' = sessions.mapBy(_ => emptyPipe(zero)) }
  }

  // Each discovered symbol represents a slot in the request's @sN table.
  pure def resolves(request: str, origin: str, slot: str, bindings: Set[str]): bool =
    request == origin and bindings.contains(slot)

  // Each request represents the owner of one transaction slot. "reader" can
  // explore here but has no write permission. A claimed agent is untrusted.
  pure def engineAllows(caller: str, claim: str, owner: str): bool =
    sessions.contains(caller) and caller == claim and caller == owner

  pure def noConflict(p: Pipeline, versions: Versions): bool =
    p.staged.forall(s => p.base.get(s) == versions.get(s))

  // Files (#240). "src" holds two sibling symbols; "ro" is outside every path ACL.
  pure val paths = Set("src", "ro")
  pure def fileSymbols(path: str): Set[str] = if (path == "src") symbols else Set("z")
  pure def aclAllows(owner: str, path: str): bool = sessions.contains(owner) and path == "src"

  // Symbol bodies are abstracted to which `old` patterns they contain.
  pure val patterns = Set("px", "py", "pxy", "pnone")
  pure def containsPattern(s: str, pattern: str): bool =
    (pattern == "px" and s == "x") or (pattern == "py" and s == "y") or
      (pattern == "pxy" and symbols.contains(s))

  pure def routeMatches(path: str, pattern: str): Set[str] =
    fileSymbols(path).filter(s => containsPattern(s, pattern))

  // Routing stages the unique match and fails closed otherwise.
  def routeTargets(path: str, pattern: str): Set[str] = {
    val m = routeMatches(path, pattern)
    if (m.size() == 1 or (ALLOW_AMBIGUOUS_ROUTE and m.size() > 1)) m else Set()
  }

  pure def routeOk(path: str, pattern: str, delta: Set[str]): bool = {
    val m = routeMatches(path, pattern)
    delta.size() <= 1 and delta.subseteq(m) and (m.size() == 1 or delta == Set())
  }

  // Overwrite contents: symbol -> body revision. Absence means deleted.
  pure def current(path: str): str -> int =
    if (path == "src") Map("x" -> 0, "y" -> 0) else Map("z" -> 0)
  // Added symbols are covered by the Lean model; a third src symbol would
  // multiply the exhaustive state space here.
  pure val writes = Set(("src", "same"), ("src", "editX"), ("src", "delY"),
                        ("src", "parseErr"), ("ro", "editZ"))
  pure def proposed(path: str, choice: str): str -> int =
    if (choice == "editX") Map("x" -> 1, "y" -> 0)
    else if (choice == "delY") Map("x" -> 0)
    else if (choice == "editZ") Map("z" -> 1)
    else current(path)

  pure def unchangedSymbols(old: str -> int, updated: str -> int): Set[str] =
    old.keys().intersect(updated.keys()).filter(s => old.get(s) == updated.get(s))

  // A parse error or a denied path stages nothing. Otherwise only changed,
  // added and deleted symbols are staged.
  def writeTargets(owner: str, path: str, choice: str): Set[str] = {
    val old = current(path)
    val updated = proposed(path, choice)
    val touched = old.keys().union(updated.keys())
    if (choice == "parseErr" or (not(SKIP_PATH_ACL) and not(aclAllows(owner, path)))) Set()
    else if (STAGE_UNCHANGED_ON_OVERWRITE) touched
    else touched.exclude(unchangedSymbols(old, updated))
  }

  pure def writeOk(owner: str, path: str, choice: str, delta: Set[str]): bool = and {
    (aclAllows(owner, path) and choice != "parseErr") or delta == Set(),
    delta.intersect(unchangedSymbols(current(path), proposed(path, choice))) == Set(),
  }

  action save(a: str, p: Pipeline): bool = all { pipes' = pipes.set(a, p), headVersions' = headVersions }

  action explore(a: str, s: str): bool = {
    val p = pipes.get(a)
    all {
      p.phase == "active",
      not(p.discovered.contains(s)),
      save(a, { ...p, discovered: p.discovered.union(Set(s)) }),
    }
  }

  // The explicit branch represents attaching the caller's already-open tx.
  action begin(a: str, caller: str, claim: str, isImplicit: bool): bool = {
    val p = pipes.get(a)
    all {
      p.phase == "active", not(p.open), engineAllows(caller, claim, a),
      save(a, { ...p, open: true, implicitTx: isImplicit, base: headVersions, originalBase: headVersions,
                author: caller, claim: claim, target: a }),
    }
  }

  action stage(a: str, caller: str, claim: str, owner: str, origin: str, slot: str): bool = {
    val p = pipes.get(owner)
    all {
      p.phase == "active", p.open, a == caller,
      engineAllows(caller, claim, owner),
      resolves(a, origin, slot, pipes.get(origin).discovered),
      not(p.staged.contains(slot)),
      save(owner, { ...p, staged: p.staged.union(Set(slot)),
                    author: caller, claim: claim, target: owner }),
    }
  }

  // edit(path, old, new): stage only the symbol whose body contains `old`.
  // The routed symbol is returned with a handle, so it joins the request table.
  action autoRouteEdit(a: str, caller: str, claim: str, owner: str, path: str, pattern: str): bool = {
    val p = pipes.get(owner)
    val delta = routeTargets(path, pattern)
    all {
      p.phase == "active", p.open, a == caller,
      engineAllows(caller, claim, owner),
      save(owner, { ...p, staged: p.staged.union(delta), discovered: p.discovered.union(delta),
                    routeViolation: p.routeViolation or not(routeOk(path, pattern, delta)),
                    author: caller, claim: claim, target: owner }),
    }
  }

  // write_file(path, content) in overwrite mode.
  action writeFile(a: str, caller: str, claim: str, owner: str, path: str, choice: str): bool = {
    val p = pipes.get(owner)
    val delta = writeTargets(owner, path, choice)
    all {
      p.phase == "active", p.open, a == caller,
      engineAllows(caller, claim, owner),
      save(owner, { ...p, staged: p.staged.union(delta), discovered: p.discovered.union(delta),
                    writeViolation: p.writeViolation or not(writeOk(owner, path, choice, delta)),
                    author: caller, claim: claim, target: owner }),
    }
  }

  action test(a: str): bool = {
    val p = pipes.get(a)
    all {
      p.phase == "active", p.open, p.staged != Set(),
      save(a, { ...p, phase: "tested" }),
    }
  }

  action autoRebase(a: str, caller: str, claim: str, owner: str): bool = {
    val p = pipes.get(owner)
    all {
      p.phase == "tested", p.open, a == caller, engineAllows(caller, claim, owner),
      p.base != headVersions, noConflict(p, headVersions), p.retries < retryLimit,
      save(owner, { ...p, base: headVersions, retries: p.retries + 1,
                    author: caller, claim: claim, target: owner }),
    }
  }

  action commit(a: str, caller: str, claim: str, owner: str): bool = {
    val p = pipes.get(owner)
    all {
      p.phase == "tested", p.open, a == caller, engineAllows(caller, claim, owner),
      p.base == headVersions, noConflict(p, headVersions),
      pipes' = pipes.set(owner, { ...p, phase: "committed", open: false,
                                 author: caller, claim: claim, target: owner }),
      headVersions' = versioned.mapBy(s => headVersions.get(s) + (if (p.staged.contains(s)) 1 else 0)),
    }
  }

  // pr and merge publish a committed branch and never move headVersions.
  action openPr(a: str, caller: str, claim: str, owner: str): bool = {
    val p = pipes.get(owner)
    all {
      p.phase == "committed", p.published == "", a == caller,
      engineAllows(caller, claim, owner),
      save(owner, { ...p, published: "pr", author: caller, claim: claim, target: owner }),
    }
  }

  action merge(a: str, caller: str, claim: str, owner: str): bool = {
    val p = pipes.get(owner)
    all {
      p.phase == "committed", p.published == "pr", a == caller,
      SKIP_MERGE_AUTH or engineAllows(caller, claim, owner),
      save(owner, { ...p, published: "merged", author: caller, claim: claim, target: owner }),
    }
  }

  action abort(a: str, caller: str, claim: str, owner: str): bool = {
    val p = pipes.get(owner)
    all {
      p.phase.in(Set("active", "tested")), p.open,
      a == caller, engineAllows(caller, claim, owner),
      save(owner, { ...p, phase: "aborted", open: false,
                    author: caller, claim: claim, target: owner }),
    }
  }

  // Covers failed stages, failed tests and terminal commit/rebase errors.
  // A pre-existing transaction is left with its owner for explicit recovery.
  action stepError(a: str, autoAbort: bool, keep: bool): bool = {
    val p = pipes.get(a)
    val cleanup = p.implicitTx and autoAbort and not(keep)
    all {
      p.phase.in(Set("active", "tested")),
      save(a, { ...p, phase: if (cleanup) "error_abort" else "error_keep",
                open: p.open and (not(cleanup) or LEAK_ON_ERROR) }),
    }
  }

  action peerCommit = all {
    headVersions.get("outside") == 0,
    headVersions' = headVersions.set("outside", 1),
    pipes' = pipes,
  }

  action step = {
    nondet a = sessions.oneOf()
    nondet caller = principals.oneOf()
    nondet claim = principals.oneOf()
    nondet owner = sessions.oneOf()
    any {
      { nondet slot = symbols.oneOf() explore(a, slot) },
      begin(a, caller, claim, true),
      begin(a, caller, claim, false),
      { nondet origin = sessions.oneOf() nondet slot = symbols.oneOf()
        stage(a, caller, claim, owner, origin, slot) },
      { nondet path = paths.oneOf() nondet pattern = patterns.oneOf()
        autoRouteEdit(a, caller, claim, owner, path, pattern) },
      { nondet write = writes.oneOf() writeFile(a, caller, claim, owner, write._1, write._2) },
      test(a),
      autoRebase(a, caller, claim, owner),
      commit(a, caller, claim, owner),
      openPr(a, caller, claim, owner),
      merge(a, caller, claim, owner),
      abort(a, caller, claim, owner),
      stepError(a, true, false),
      stepError(a, true, true),
      stepError(a, false, false),
      peerCommit,
      // Totalize terminal states without allowing a completed tx to run again.
      all { pipes' = pipes, headVersions' = headVersions },
    }
  }

  val NoLeakedImplicitTx = sessions.forall(a => {
    val p = pipes.get(a)
    p.phase != "error_abort" or not(p.open)
  })

  val HandleSessionIsolation = sessions.forall(a => sessions.forall(b =>
    a == b or pipes.get(a).discovered.forall(s =>
      not(resolves(b, a, s, pipes.get(a).discovered)))))

  val AutoRebaseBoundedAndSound = and {
    sessions.forall(a => {
      val p = pipes.get(a)
      p.retries <= retryLimit and
        p.staged.forall(s => p.base.get(s) == p.originalBase.get(s))
    }),
    symbols.forall(s => {
      val landed = sessions.filter(a =>
        pipes.get(a).phase == "committed" and pipes.get(a).staged.contains(s))
      headVersions.get(s) == landed.size() and
        // Two writes cannot land against the same original symbol version.
        landed.forall(a => landed.forall(b =>
          a == b or pipes.get(a).originalBase.get(s) != pipes.get(b).originalBase.get(s)))
    }),
  }

  val NoAuthOrOwnershipBypass = sessions.forall(a => {
    val p = pipes.get(a)
    p.author == "" or (p.author == a and p.claim == a and p.target == a)
  })

  // Every routed edit staged at most the unique matching symbol, never a
  // sibling in the same file, and nothing when the match was ambiguous or empty.
  val AutoRoutedEditSingleSymbolIsolation = sessions.forall(a => not(pipes.get(a).routeViolation))

  // Denied paths and parse errors staged nothing, overwrites never staged an
  // unchanged symbol, and no transaction holds a symbol outside the path ACL.
  val WriteFileAclAndMvcc = sessions.forall(a => {
    val p = pipes.get(a)
    not(p.writeViolation) and p.staged.intersect(fileSymbols("ro")) == Set()
  })

  val obsRetryExhausted = sessions.exists(a => {
    val p = pipes.get(a)
    p.phase == "tested" and p.retries == retryLimit and
      p.base != headVersions and noConflict(p, headVersions)
  })

  val obsConflict = sessions.exists(a => {
    val p = pipes.get(a)
    p.phase == "tested" and not(noConflict(p, headVersions))
  })

  // Two sessions edit different symbols of one file and both land.
  val obsSiblingFileEditsLand = sessions.forall(a => {
    val p = pipes.get(a)
    p.phase == "committed" and p.staged.size() == 1 and
      p.staged.subseteq(fileSymbols("src"))
  }) and pipes.get("A").staged != pipes.get("B").staged

  val obsMerged = sessions.exists(a => pipes.get(a).published == "merged")

  val allInvariants = and {
    NoLeakedImplicitTx, HandleSessionIsolation,
    AutoRebaseBoundedAndSound, NoAuthOrOwnershipBypass,
    AutoRoutedEditSingleSymbolIsolation, WriteFileAclAndMvcc,
  }
}

module sgp_real { import sgp_pipeline(LEAK_ON_ERROR = false, ALLOW_AMBIGUOUS_ROUTE = false, STAGE_UNCHANGED_ON_OVERWRITE = false, SKIP_PATH_ACL = false, SKIP_MERGE_AUTH = false).*
}

module sgp_bug_leak_on_error { import sgp_pipeline(LEAK_ON_ERROR = true, ALLOW_AMBIGUOUS_ROUTE = false, STAGE_UNCHANGED_ON_OVERWRITE = false, SKIP_PATH_ACL = false, SKIP_MERGE_AUTH = false).*
}

module sgp_bug_ambiguous_route { import sgp_pipeline(LEAK_ON_ERROR = false, ALLOW_AMBIGUOUS_ROUTE = true, STAGE_UNCHANGED_ON_OVERWRITE = false, SKIP_PATH_ACL = false, SKIP_MERGE_AUTH = false).*
}

module sgp_bug_stage_unchanged { import sgp_pipeline(LEAK_ON_ERROR = false, ALLOW_AMBIGUOUS_ROUTE = false, STAGE_UNCHANGED_ON_OVERWRITE = true, SKIP_PATH_ACL = false, SKIP_MERGE_AUTH = false).*
}

module sgp_bug_skip_path_acl { import sgp_pipeline(LEAK_ON_ERROR = false, ALLOW_AMBIGUOUS_ROUTE = false, STAGE_UNCHANGED_ON_OVERWRITE = false, SKIP_PATH_ACL = true, SKIP_MERGE_AUTH = false).*
}

module sgp_bug_skip_merge_auth { import sgp_pipeline(LEAK_ON_ERROR = false, ALLOW_AMBIGUOUS_ROUTE = false, STAGE_UNCHANGED_ON_OVERWRITE = false, SKIP_PATH_ACL = false, SKIP_MERGE_AUTH = true).*
}

// Session-scoped SGP handles across turns (issue #240). Both sessions belong to
// the same agent. Each session keeps a bounded handle cache whose indices only
// grow. Eviction may pick any retained entry, which covers LRU. clear() drops
// the retained handles and keeps the issued indices retired. terminate() ends
// the session. Lookups mirror HandleLookup: a symbol, "evicted" or "unknown".
module sgp_session_handles {
  const REUSE_EVICTED_INDEX: bool
  const SHARE_HANDLES_ACROSS_SESSIONS: bool
  pure val sessions = Set("A", "B")
  pure def agentOf(session: str): str = "alice"
  pure val symbols = Set("x", "y", "z")
  pure val capacity = 2
  pure val maxIndex = 3
  // Includes one index that is never issued.
  pure val handleIndices = 1.to(maxIndex + 1)
  pure val cacheKeys = sessions.union(Set("alice"))

  // The planted sharing bug keys the cache by agent instead of by session.
  def cacheKey(session: str): str = if (SHARE_HANDLES_ACROSS_SESSIONS) agentOf(session) else session

  var live: str -> (int -> str)
  var nextIndex: str -> int
  var alive: str -> bool
  // Ghost: the first symbol each session was handed for each @sK.
  var minted: str -> (int -> str)

  action init = all {
    live' = cacheKeys.mapBy(_ => Map()),
    nextIndex' = cacheKeys.mapBy(_ => 0),
    alive' = sessions.mapBy(_ => true),
    minted' = sessions.mapBy(_ => Map()),
  }

  def lookup(session: str, k: int): str = {
    val key = cacheKey(session)
    if (not(alive.get(session))) "unknown"
    else if (live.get(key).keys().contains(k)) live.get(key).get(k)
    else if (1 <= k and k <= nextIndex.get(key)) "evicted"
    else "unknown"
  }

  // A hit only refreshes LRU order, which this model does not track.
  action insertHandle(session: str, sym: str, victim: int): bool = {
    val key = cacheKey(session)
    val cache = live.get(key)
    val full = cache.keys().size() == capacity
    val reuse = REUSE_EVICTED_INDEX and full
    val index = if (reuse) victim else nextIndex.get(key) + 1
    val kept = if (full) cache.keys().exclude(Set(victim)).mapBy(k => cache.get(k)) else cache
    all {
      alive.get(session),
      not(cache.keys().exists(k => cache.get(k) == sym)),
      not(full) or cache.keys().contains(victim),
      reuse or nextIndex.get(key) < maxIndex,
      live' = live.set(key, kept.put(index, sym)),
      nextIndex' = nextIndex.set(key, if (reuse) nextIndex.get(key) else index),
      alive' = alive,
      minted' = if (minted.get(session).keys().contains(index)) minted
                else minted.set(session, minted.get(session).put(index, sym)),
    }
  }

  action clear(session: str): bool = all {
    alive.get(session),
    live' = live.set(cacheKey(session), Map()),
    nextIndex' = nextIndex, alive' = alive, minted' = minted,
  }

  action terminate(session: str): bool = all {
    alive.get(session),
    live' = live.set(cacheKey(session), Map()),
    alive' = alive.set(session, false),
    nextIndex' = nextIndex, minted' = minted,
  }

  action step = {
    nondet session = sessions.oneOf()
    nondet sym = symbols.oneOf()
    nondet victim = handleIndices.oneOf()
    any {
      insertHandle(session, sym, victim),
      clear(session),
      terminate(session),
      all { live' = live, nextIndex' = nextIndex, alive' = alive, minted' = minted },
    }
  }

  // Any handle that resolves in a session, including the same numeric @sN,
  // was issued to that live session. Terminated sessions resolve nothing.
  val SessionHandleIsolation = sessions.forall(s => handleIndices.forall(k => {
    val r = lookup(s, k)
    not(symbols.contains(r)) or (alive.get(s) and minted.get(s).keys().contains(k))
  }))

  // Once @sK named s1, it names s1, "evicted" or nothing, never another symbol.
  // The cache stays within capacity and holds only issued indices.
  val MonotonicNoAliasAfterEviction = sessions.forall(s => {
    val key = cacheKey(s)
    val cache = live.get(key)
    cache.keys().size() <= capacity and
      cache.keys().forall(k => 1 <= k and k <= nextIndex.get(key)) and
      minted.get(s).keys().forall(k => {
        val r = lookup(s, k)
        not(symbols.contains(r)) or r == minted.get(s).get(k)
      })
  })

  val obsEvictedThenReissued = sessions.exists(s =>
    alive.get(s) and nextIndex.get(cacheKey(s)) == maxIndex and
      live.get(cacheKey(s)).keys().size() == capacity and
      handleIndices.exists(k => lookup(s, k) == "evicted"))

  val allSessionInvariants = SessionHandleIsolation and MonotonicNoAliasAfterEviction
}

module sgp_session_real {
  import sgp_session_handles(REUSE_EVICTED_INDEX = false, SHARE_HANDLES_ACROSS_SESSIONS = false).*
}

module sgp_bug_reuse_evicted_index {
  import sgp_session_handles(REUSE_EVICTED_INDEX = true, SHARE_HANDLES_ACROSS_SESSIONS = false).*
}

module sgp_bug_share_handles_across_sessions {
  import sgp_session_handles(REUSE_EVICTED_INDEX = false, SHARE_HANDLES_ACROSS_SESSIONS = true).*
}
