// -*- mode: Bluespec; -*-
// Issue #202: policy checks must use the effective change against current HEAD.
// Issue #212: a ref-advancing merge (`merge_branches`, clean or with caller-supplied
// resolutions) lands through the same gate as a commit.
// Paths are distinct glob-match classes. Content flags stand for facts extracted
// by adapters. One symbol and two landings suffice to exercise a stale approval.
// The content rules mirror `crates/sace-engine/src/policy.rs` exactly: forbidden imports and
// patterns are denied on every live result (no grandfathering of pre-existing matches), test
// weakening compares against an existing test, and only an admin WITH the protected grant may
// delete a restricted kind.
module policy_gate {
  const TRUST_STAGED_APPROVAL: bool
  const MERGE_SKIPS_POLICY: bool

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
  type Landing = { actor: str, before: Entry, after: Entry, rebased: bool, merged: bool }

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
      // `admin` is `CallerPolicyScope::unrestricted_admin` (admins hold the protected grant).
      isAdmin: actor == "admin", allowProtected: actor == "delegate" or actor == "admin",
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

  pure def contentAllowed(s: CallerPolicyScope, before: Entry, after: Entry): bool = and {
    // `deny_delete_symbol_kinds`: waived only for an admin with the protected grant.
    not(POLICY.denyDeleteTest and before.exists and before.isTest and not(after.exists) and
        not(s.isAdmin and s.allowProtected)),
    // `deny_test_weakening`: an existing test must not gain a disabling marker.
    not(POLICY.denyTestWeakening and before.exists and after.exists and after.weakened and
        not(before.weakened)),
    // `forbid_imports` / `forbid_patterns`: every live result is checked, for everyone.
    not(after.exists and after.badImport and POLICY.forbidImport.contains(after.path)),
    not(after.exists and after.badPattern and POLICY.forbidPattern.contains(after.path)),
  }

  pure def allowed(actor: str, before: Entry, after: Entry): bool =
    touched(before, after).forall(path => permits(scope(actor), path)) and
    contentAllowed(scope(actor), before, after)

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
      landed' = landed.union(Set({ actor: actor, before: current, after: after, rebased: tx.rebased, merged: false })),
    }
  }

  // `merge_branches` (issue #212): `actor` lands a branch whose net change (or the
  // conflict resolution it supplies) is `request`, possibly authored by someone else. The
  // engine checks the merged result against current HEAD under the merging caller's scope
  // (`PolicyContext::check_change`). Planted bug: the merge bypasses the gate.
  action merge(actor: str, request: Request): bool = {
    val after = applyRequest(current, request)
    all {
      revision < 2,
      current.exists,
      after != current,
      MERGE_SKIPS_POLICY or allowed(actor, current, after),
      current' = after,
      revision' = revision + 1,
      txs' = txs,
      landed' = landed.union(Set({ actor: actor, before: current, after: after, rebased: false, merged: true })),
    }
  }

  action step = {
    nondet actor = ACTORS.oneOf()
    nondet request = REQUESTS.oneOf()
    any {
      stage(actor, request),
      rebase(actor),
      commit(actor),
      merge(actor, request),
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
  val obsMergeLanded = landed.exists(change => change.merged)
  val obsAdminDeletedTest = landed.exists(change =>
    change.actor == "admin" and change.before.isTest and not(change.after.exists))
}

module policy_gate_real {
  import policy_gate(TRUST_STAGED_APPROVAL = false, MERGE_SKIPS_POLICY = false).*
}

// A peer moves a symbol into a restricted path while a scoped edit is open.
// Trusting stage-time authorization after rebase permits an unauthorized write.
module policy_gate_bug {
  import policy_gate(TRUST_STAGED_APPROVAL = true, MERGE_SKIPS_POLICY = false).*
}

// Issue #212: `merge_branches` without the mandatory policy context lets a scoped token land
// a protected / denied path or forbidden content through a merge or its resolutions.
module policy_gate_merge_bug {
  import policy_gate(TRUST_STAGED_APPROVAL = false, MERGE_SKIPS_POLICY = true).*
}
