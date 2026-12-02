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
after a concurrent commit or a rebase.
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
  (policy.denyDeleteTest = true → isTest before = true → after ≠ none) ∧
  (policy.denyTestWeakening = true → weakened after = true → weakened before = true) ∧
  (∀ rule, ruleApplies Entry.forbiddenImport after rule → ruleApplies Entry.forbiddenImport before rule) ∧
  (∀ rule, ruleApplies Entry.forbiddenPattern after rule → ruleApplies Entry.forbiddenPattern before rule)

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

end SACE.PolicyGate
