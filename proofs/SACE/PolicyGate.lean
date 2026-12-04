import Std

/-!
# SACE.PolicyGate — repository policy for staged and published changes (#202)

Paths and rule identifiers are arbitrary types. Scope predicates model the
results of matching normalized paths against configured globs. Entries carry
the test classification and matched import/pattern rules for that version of
a symbol or container. The gate compares the effective before/after entries,
so moving a symbol checks both endpoints and can introduce a newly applicable
content rule. Matching paths and extracting these facts are adapter inputs.

Publication checks the candidate against current HEAD. The proof covers all
identifiers and arbitrarily long histories, including candidates recomputed
after a concurrent commit or a rebase, and merges (`merge_branches`, #212):
a merged snapshot, caller resolutions included, is published only through the
same gate under the merging caller's scope.

The content rules match `crates/sace-engine/src/policy.rs` (and
`models/policy_gate.qnt`): forbidden imports and patterns are denied on every
live result (no grandfathering), test weakening is judged against an existing
test, and deleting a restricted kind is waived only for an admin holding the
protected grant.
-/

namespace SACE.PolicyGate

structure CallerPolicyScope (Path : Type) where
  isAdmin : Bool
  allowProtected : Bool
  allowPaths : Option (Path → Bool)
  denyPaths : Path → Bool

structure RepoPolicy (Path : Type) where
  protectedPaths : Path → Bool
  denyDeleteTest : Bool
  denyTestWeakening : Bool

structure Entry (Path Rule : Type) where
  path : Path
  isTest : Bool
  weakened : Bool
  forbiddenImport : Rule → Prop
  forbiddenPattern : Rule → Prop

def pathAllowed (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (path : Path) : Bool :=
  !scope.denyPaths path &&
    (scope.allowPaths.map (fun ruleApplies => ruleApplies path)).getD true &&
    (!policy.protectedPaths path || scope.isAdmin || scope.allowProtected)

theorem deny_overrides_allow (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (path : Path) (denied : scope.denyPaths path = true) :
    pathAllowed scope policy path = false := by
  simp [pathAllowed, denied]

theorem protected_requires_privilege (scope : CallerPolicyScope Path)
    (policy : RepoPolicy Path) (path : Path) (protectedPath : policy.protectedPaths path = true)
    (accepted : pathAllowed scope policy path = true) :
    scope.isAdmin = true ∨ scope.allowProtected = true := by
  simp [pathAllowed, protectedPath] at accepted
  exact accepted.2

def isTest (entry : Option (Entry Path Rule)) : Bool :=
  (entry.map Entry.isTest).getD false

def weakened (entry : Option (Entry Path Rule)) : Bool :=
  (entry.map Entry.weakened).getD false

def ruleApplies (ruleMatches : Entry Path Rule → Rule → Prop)
    (entry : Option (Entry Path Rule)) (rule : Rule) : Prop :=
  entry.elim False (fun value => ruleMatches value rule)

def allowsChange (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (before after : Option (Entry Path Rule)) : Prop :=
  (∀ old, before = some old → pathAllowed scope policy old.path = true) ∧
  (∀ new, after = some new → pathAllowed scope policy new.path = true) ∧
  (policy.denyDeleteTest = true → isTest before = true →
    ¬ (scope.isAdmin = true ∧ scope.allowProtected = true) → after ≠ none) ∧
  (policy.denyTestWeakening = true → before ≠ none → weakened after = true →
    weakened before = true) ∧
  (∀ rule, ¬ ruleApplies Entry.forbiddenImport after rule) ∧
  (∀ rule, ¬ ruleApplies Entry.forbiddenPattern after rule)

/-- Forbidden content is never grandfathered: an accepted change never yields an entry that
    matches a forbidden import or pattern rule, whatever the entry held before. -/
theorem accepted_change_has_no_forbidden_content (scope : CallerPolicyScope Path)
    (policy : RepoPolicy Path) (before : Option (Entry Path Rule)) (new : Entry Path Rule)
    (accepted : allowsChange scope policy before (some new)) (rule : Rule) :
    ¬ new.forbiddenImport rule ∧ ¬ new.forbiddenPattern rule :=
  ⟨accepted.2.2.2.2.1 rule, accepted.2.2.2.2.2 rule⟩

/-- Only an admin with the protected grant may delete a test under `denyDeleteTest`. -/
theorem test_delete_requires_privileged_admin (scope : CallerPolicyScope Path)
    (policy : RepoPolicy Path) (old : Entry Path Rule) (deny : policy.denyDeleteTest = true)
    (test : old.isTest = true) (accepted : allowsChange scope policy (some old) none) :
    scope.isAdmin = true ∧ scope.allowProtected = true := by
  by_cases privileged : scope.isAdmin = true ∧ scope.allowProtected = true
  · exact privileged
  · exact absurd rfl (accepted.2.2.1 deny (by simp [isTest, test]) privileged)

abbrev Snapshot (Key Path Rule : Type) := Key → Option (Entry Path Rule)

/-- Any changed identifier is checked against both its current and proposed entry. -/
def gate (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (before after : Snapshot Key Path Rule) : Prop :=
  ∀ id, before id ≠ after id → allowsChange scope policy (before id) (after id)

structure Tx (Key Path Rule : Type) where
  scope : CallerPolicyScope Path
  base : Snapshot Key Path Rule
  candidate : Snapshot Key Path Rule → Option (Snapshot Key Path Rule)

def stageAllowed (policy : RepoPolicy Path) (tx : Tx Key Path Rule) : Prop :=
  ∃ after, tx.candidate tx.base = some after ∧ gate tx.scope policy tx.base after

def rebase (tx : Tx Key Path Rule) (head : Snapshot Key Path Rule) : Tx Key Path Rule :=
  { tx with base := head }

/-- A conflict yields no candidate. A usable candidate still needs a current policy check. -/
noncomputable def commit (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (tx : Tx Key Path Rule) : Option (Snapshot Key Path Rule) := by
  classical
  exact (tx.candidate head).filter (fun after => decide (gate tx.scope policy head after))

private theorem commit_success (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
    (published : commit policy head tx = some after) :
    tx.candidate head = some after ∧ gate tx.scope policy head after := by
  classical
  cases candidate : tx.candidate head with
  | none => simp [commit, candidate] at published
  | some next => simpa [commit, candidate] using published

theorem no_policy_violation_after_commit (policy : RepoPolicy Path)
    (head : Snapshot Key Path Rule) (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
    (published : commit policy head tx = some after) :
    gate tx.scope policy head after :=
  (commit_success policy head tx after published).2

/-- A previously approved transaction cannot publish a disallowed rebased candidate. -/
theorem rebase_preserves_policy_gate (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
    (published : commit policy head (rebase tx head) = some after) :
    stageAllowed policy (rebase tx head) :=
  ⟨after, commit_success policy head (rebase tx head) after published⟩

/-- `merge_branches` (#212): the merged snapshot (clean, or with caller-supplied conflict
    resolutions) is published by the mandatory policy context exactly like a commit whose
    candidate is that snapshot, checked against current HEAD. -/
noncomputable def mergePublish (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (scope : CallerPolicyScope Path) (merged : Snapshot Key Path Rule) :
    Option (Snapshot Key Path Rule) :=
  commit policy head { scope := scope, base := head, candidate := fun _ => some merged }

/-- A published merge is the merged snapshot and passed the gate under the merging caller's
    scope: no merge, resolutions included, bypasses the repository policy. -/
theorem merge_respects_policy_gate (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (scope : CallerPolicyScope Path) (merged after : Snapshot Key Path Rule)
    (published : mergePublish policy head scope merged = some after) :
    after = merged ∧ gate scope policy head after := by
  have h := commit_success policy head
    { scope := scope, base := head, candidate := fun _ => some merged } after published
  exact ⟨(Option.some.inj h.1).symm, h.2⟩

structure Landing (Key Path Rule : Type) where
  scope : CallerPolicyScope Path
  policy : RepoPolicy Path
  before : Snapshot Key Path Rule
  after : Snapshot Key Path Rule

inductive History (initial : Snapshot Key Path Rule) :
    Snapshot Key Path Rule → List (Landing Key Path Rule) → Prop where
  | empty : History initial initial []
  | publish {head trace} (previous : History initial head trace)
      (policy : RepoPolicy Path) (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
      (published : commit policy head tx = some after) :
      History initial after (⟨tx.scope, policy, head, after⟩ :: trace)
  | merge {head trace} (previous : History initial head trace)
      (policy : RepoPolicy Path) (scope : CallerPolicyScope Path)
      (merged after : Snapshot Key Path Rule)
      (published : mergePublish policy head scope merged = some after) :
      History initial after (⟨scope, policy, head, after⟩ :: trace)

/-- Every publication in a history of any length was authorized against its own pre-state. -/
theorem history_has_no_policy_violation {initial head : Snapshot Key Path Rule}
    {trace : List (Landing Key Path Rule)} (history : History initial head trace) :
    ∀ landing ∈ trace, gate landing.scope landing.policy landing.before landing.after := by
  induction history with
  | empty => simp
  | publish _ policy tx after published ih =>
    intro landing member
    rcases List.mem_cons.mp member with same | earlier
    · subst landing
      exact no_policy_violation_after_commit policy _ tx after published
    · exact ih landing earlier
  | merge _ policy scope merged after published ih =>
    intro landing member
    rcases List.mem_cons.mp member with same | earlier
    · subst landing
      exact (merge_respects_policy_gate policy _ scope merged after published).2
    · exact ih landing earlier

end SACE.PolicyGate
