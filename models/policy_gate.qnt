// -*- mode: Bluespec; -*-
// Issue #202: policy checks must use the effective change against current HEAD.
// Paths are distinct glob-match classes. Content flags stand for facts extracted
// by adapters. One symbol and two commits suffice to exercise a stale approval.
module policy_gate {
  const TRUST_STAGED_APPROVAL: bool

  type CallerPolicyScope = {
    isAdmin: bool, allowProtected: bool, allowPaths: Set[str], denyPaths: Set[str]
  }

  type RepoPolicy = {
    protectedPaths: Set[str], denyDeleteTest: bool, denyTestWeakening: bool,
    forbidImport: Set[str], forbidPattern: Set[str]
  }

  type Entry = {
    path: str, exists: bool, isTest: bool, weakened: bool, badImport: bool, badPattern: bool
  }

  type Request = { kind: str, target: str, content: str }
  type Tx = { base: int, request: Request, rebased: bool }
  type Landing = { actor: str, before: Entry, after: Entry, rebased: bool }

  pure val PATHS = Set("public", "protected", "denied", "outside")
  pure val ACTORS = Set("scoped", "delegate", "admin")
  pure val POLICY: RepoPolicy = {
    protectedPaths: Set("protected"), denyDeleteTest: true, denyTestWeakening: true,
    forbidImport: Set("public", "protected"), forbidPattern: Set("public", "protected")
  }

  pure def scope(actor: str): CallerPolicyScope =
    if (actor == "scoped") {
      isAdmin: false, allowProtected: false,
      allowPaths: Set("public", "protected", "denied"), denyPaths: Set("denied")
    } else {
      isAdmin: actor == "admin", allowProtected: actor == "delegate",
      allowPaths: Set(), denyPaths: Set()
    }

  pure val EMPTY_REQUEST: Request = { kind: "", target: "", content: "" }
  pure val IDLE: Tx = { base: -1, request: EMPTY_REQUEST, rebased: false }
  pure val REQUESTS: Set[Request] =
    PATHS.map(path => { kind: "move", target: path, content: "" })
      .union(Set("clean", "test", "weak", "import", "pattern").map(content =>
        { kind: "edit", target: "", content: content }))
      .union(Set({ kind: "delete", target: "", content: "" }))

  pure def applyRequest(before: Entry, request: Request): Entry =
    if (request.kind == "move") { ...before, path: request.target }
    else if (request.kind == "delete") { ...before, exists: false }
    else {
      path: before.path, exists: true,
      isTest: request.content == "test" or request.content == "weak",
      weakened: request.content == "weak",
      badImport: request.content == "import", badPattern: request.content == "pattern"
    }

  pure def touched(before: Entry, after: Entry): Set[str] =
    (if (before.exists) Set(before.path) else Set())
      .union(if (after.exists) Set(after.path) else Set())

  pure def permits(s: CallerPolicyScope, path: str): bool =
    not(s.denyPaths.contains(path)) and
    (s.allowPaths == Set() or s.allowPaths.contains(path)) and
    (not(POLICY.protectedPaths.contains(path)) or s.isAdmin or s.allowProtected)

  pure def contentAllowed(before: Entry, after: Entry): bool = and {
    not(POLICY.denyDeleteTest and before.exists and before.isTest and not(after.exists)),
    not(POLICY.denyTestWeakening and after.exists and after.weakened and
        not(before.exists and before.weakened)),
    not(after.exists and after.badImport and POLICY.forbidImport.contains(after.path) and
        not(before.exists and before.badImport and POLICY.forbidImport.contains(before.path))),
    not(after.exists and after.badPattern and POLICY.forbidPattern.contains(after.path) and
        not(before.exists and before.badPattern and POLICY.forbidPattern.contains(before.path))),
  }

  pure def allowed(actor: str, before: Entry, after: Entry): bool =
    touched(before, after).forall(path => permits(scope(actor), path)) and
    contentAllowed(before, after)

  var current: Entry
  var revision: int
  var txs: str -> Tx
  var landed: Set[Landing]

  action init = all {
    current' = { path: "public", exists: true, isTest: true, weakened: false,
              badImport: false, badPattern: false },
    revision' = 0,
    txs' = ACTORS.mapBy(_ => IDLE),
    landed' = Set(),
  }

  // Opening and staging one operation are collapsed into one atomic step.
  action stage(actor: str, request: Request): bool = all {
    txs.get(actor) == IDLE,
    current.exists,
    allowed(actor, current, applyRequest(current, request)),
    txs' = txs.set(actor, { base: revision, request: request, rebased: false }),
    current' = current, revision' = revision, landed' = landed,
  }

  // Abstract a successful conflict resolution by keeping the staged request.
  // Its effective before/after entries will now be computed against new HEAD.
  action rebase(actor: str): bool = {
    val tx = txs.get(actor)
    all {
      tx.base >= 0,
      tx.base < revision,
      txs' = txs.set(actor, { ...tx, base: revision, rebased: true }),
      current' = current, revision' = revision, landed' = landed,
    }
  }

  action commit(actor: str): bool = {
    val tx = txs.get(actor)
    val after = applyRequest(current, tx.request)
    all {
      revision < 2,
      tx.base == revision,
      current.exists,
      after != current,
      (TRUST_STAGED_APPROVAL and tx.rebased) or allowed(actor, current, after),
      current' = after,
      revision' = revision + 1,
      txs' = txs.set(actor, IDLE),
      landed' = landed.union(Set({ actor: actor, before: current, after: after, rebased: tx.rebased })),
    }
  }

  action step = {
    nondet actor = ACTORS.oneOf()
    nondet request = REQUESTS.oneOf()
    any {
      stage(actor, request),
      rebase(actor),
      commit(actor),
      all { current' = current, revision' = revision, txs' = txs, landed' = landed },
    }
  }

  val NoPolicyViolationCommitted =
    landed.forall(change => allowed(change.actor, change.before, change.after))

  val DenyPrecedence = landed.forall(change =>
    touched(change.before, change.after).intersect(scope(change.actor).denyPaths) == Set())

  val ProtectedRequiresPrivilege = landed.forall(change =>
    touched(change.before, change.after).intersect(POLICY.protectedPaths) == Set() or
    scope(change.actor).isAdmin or scope(change.actor).allowProtected)

  val obsRebasedCommit = landed.exists(change => change.rebased)
}

module policy_gate_real {
  import policy_gate(TRUST_STAGED_APPROVAL = false).*
}

// A peer moves a symbol into a restricted path while a scoped edit is open.
// Trusting stage-time authorization after rebase permits an unauthorized write.
module policy_gate_bug {
  import policy_gate(TRUST_STAGED_APPROVAL = true).*
}
