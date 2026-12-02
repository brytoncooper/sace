// SGP request-local handles and transaction dispatch (issue #201).
// Two concurrent requests and one independent peer commit. The peer can only
// write an unrelated symbol. A rebase moves the base and preserves staged writes.
module sgp_pipeline {
  const LEAK_ON_ERROR: bool
  pure val sessions = Set("A", "B")
  pure val principals = Set("A", "B", "reader")
  pure val symbols = Set("x", "y")
  pure val versioned = symbols.union(Set("outside"))
  pure val retryLimit = 1

  type Versions = str -> int
  type Pipeline = {
    phase: str, open: bool, implicitTx: bool, discovered: Set[str],
    staged: Set[str], base: Versions, originalBase: Versions, retries: int,
    author: str, claim: str, target: str,
  }
  var pipes: str -> Pipeline
  var headVersions: Versions

  pure def emptyPipe(base: Versions): Pipeline = {
    phase: "active", open: false, implicitTx: false, discovered: Set(),
    staged: Set(), base: base, originalBase: base, retries: 0,
    author: "", claim: "", target: "",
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
    nondet origin = sessions.oneOf()
    nondet slot = symbols.oneOf()
    any {
      explore(a, slot),
      begin(a, caller, claim, true),
      begin(a, caller, claim, false),
      stage(a, caller, claim, owner, origin, slot),
      test(a),
      autoRebase(a, caller, claim, owner),
      commit(a, caller, claim, owner),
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

  val obsRetryExhausted = sessions.exists(a => {
    val p = pipes.get(a)
    p.phase == "tested" and p.retries == retryLimit and
      p.base != headVersions and noConflict(p, headVersions)
  })

  val obsConflict = sessions.exists(a => {
    val p = pipes.get(a)
    p.phase == "tested" and not(noConflict(p, headVersions))
  })

  val allInvariants = and {
    NoLeakedImplicitTx, HandleSessionIsolation,
    AutoRebaseBoundedAndSound, NoAuthOrOwnershipBypass,
  }
}

module sgp_real { import sgp_pipeline(LEAK_ON_ERROR = false).*
}

module sgp_bug_leak_on_error { import sgp_pipeline(LEAK_ON_ERROR = true).*
}
