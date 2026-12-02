import Init.Omega

/-!
# SGP request execution (issue #201)

The model abstracts the engine to an ownership/permission gate and per-symbol
version checks. A request has an immutable authenticated principal and a
request-local handle table. Peers can land writes between any two SGP steps.
Agent, session and symbol identifiers, version numbers, and execution length
are unrestricted. A handle's scope is semantic provenance for the lookup;
the wire spelling `@sN` supplies only the local index.

Adapter validity and transaction durability belong to the underlying engine.
-/

namespace SACE.SgpPipeline

structure Principal (Agent Session : Type) where
  agent : Agent
  session : Session

structure Request (Agent Session RequestId : Type) where
  id : RequestId
  authenticated : Principal Agent Session
  canWrite : Bool
  retryLimit : Nat

structure Handle (RequestId : Type) where
  scope : RequestId
  index : Nat

def resolve {RequestId Symbol : Type} [DecidableEq RequestId]
    (request : RequestId) (table : Nat → Option Symbol) (handle : Handle RequestId) :
    Option Symbol :=
  if handle.scope = request then table handle.index else none

/-- The direct engine check uses the original capability and the owner of the
    actual transaction. A supplied claim must agree with the authenticated principal. -/
def engineAllows {Agent Session RequestId : Type}
    (r : Request Agent Session RequestId) (claim owner : Principal Agent Session) : Prop :=
  r.canWrite = true ∧ claim = r.authenticated ∧ owner = r.authenticated

inductive Phase where
  | active | tested | committed | aborted | failed
  deriving DecidableEq

structure Tx (Agent Session Symbol : Type) where
  owner : Principal Agent Session
  implicitTx : Bool
  versionAtBegin : Symbol → Nat
  anchoredRevision : Nat
  staged : Symbol → Bool

structure State (Agent Session Symbol : Type) where
  phase : Phase
  tx : Option (Tx Agent Session Symbol)
  handles : Nat → Option Symbol
  versions : Symbol → Nat
  revision : Nat
  retries : Nat
  landings : Nat

def initial {Agent Session Symbol : Type} (versions : Symbol → Nat) (revision : Nat) :
    State Agent Session Symbol :=
  ⟨.active, none, fun _ => none, versions, revision, 0, 0⟩

def noConflict {Agent Session Symbol : Type}
    (s : State Agent Session Symbol) (tx : Tx Agent Session Symbol) : Prop :=
  ∀ x, tx.staged x = true → s.versions x = tx.versionAtBegin x

def closeOnError {Agent Session Symbol : Type}
    (tx : Option (Tx Agent Session Symbol)) (autoAbort keep : Bool) :
    Option (Tx Agent Session Symbol) :=
  tx.filter fun t => !(t.implicitTx && autoAbort && !keep)

inductive Op (Agent Session RequestId Symbol : Type) where
  | explore (index : Nat) (symbol : Symbol)
  | implicitBegin (claim : Principal Agent Session)
  | attach (claim : Principal Agent Session) (tx : Tx Agent Session Symbol)
  | stage (claim owner : Principal Agent Session) (handle : Handle RequestId)
  | test
  | autoRebase (claim owner : Principal Agent Session)
  | commit (claim owner : Principal Agent Session)
  | abort (claim owner : Principal Agent Session)
  | error (autoAbort keep : Bool)
  | peerCommit (symbol : Symbol)

inductive Step {Agent Session RequestId Symbol : Type}
    [DecidableEq RequestId] [DecidableEq Symbol] (r : Request Agent Session RequestId) :
    State Agent Session Symbol → Op Agent Session RequestId Symbol →
    State Agent Session Symbol → Prop where
  | explore {s index symbol} :
      s.phase = .active → s.handles index = none →
      Step r s (.explore index symbol)
        { s with handles := fun n => if n = index then some symbol else s.handles n }
  | implicitBegin {s claim} :
      s.phase = .active → s.tx = none → engineAllows r claim r.authenticated →
      Step r s (.implicitBegin claim)
        { s with tx := some ⟨r.authenticated, true, s.versions, s.revision, fun _ => false⟩ }
  | attach {s claim tx} :
      s.phase = .active → s.tx = none → tx.implicitTx = false →
      engineAllows r claim tx.owner →
      Step r s (.attach claim tx) { s with tx := some tx }
  | stage {s claim tx handle symbol} :
      s.phase = .active → s.tx = some tx → engineAllows r claim tx.owner →
      resolve r.id s.handles handle = some symbol →
      Step r s (.stage claim tx.owner handle)
        { s with tx := some { tx with staged := fun x =>
            if x = symbol then true else tx.staged x } }
  | test {s tx} :
      s.phase = .active → s.tx = some tx →
      Step r s .test { s with phase := .tested }
  | autoRebase {s claim tx} :
      s.phase = .tested → s.tx = some tx → engineAllows r claim tx.owner →
      tx.anchoredRevision ≠ s.revision → noConflict s tx → s.retries < r.retryLimit →
      Step r s (.autoRebase claim tx.owner)
        { s with tx := some { tx with anchoredRevision := s.revision }, retries := s.retries + 1 }
  | commit {s claim tx} :
      s.phase = .tested → s.tx = some tx → engineAllows r claim tx.owner →
      tx.anchoredRevision = s.revision → noConflict s tx →
      Step r s (.commit claim tx.owner)
        { s with
          phase := .committed, tx := none, revision := s.revision + 1
          versions := fun x => s.versions x + (if tx.staged x then 1 else 0)
          landings := s.landings + 1 }
  | abort {s claim tx} :
      (s.phase = .active ∨ s.phase = .tested) → s.tx = some tx →
      engineAllows r claim tx.owner →
      Step r s (.abort claim tx.owner) { s with phase := .aborted, tx := none }
  | error {s autoAbort keep} :
      (s.phase = .active ∨ s.phase = .tested) →
      Step r s (.error autoAbort keep)
        { s with phase := .failed, tx := closeOnError s.tx autoAbort keep }
  | peerCommit {s symbol} :
      Step r s (.peerCommit symbol)
        { s with
          revision := s.revision + 1
          versions := fun x => s.versions x + (if x = symbol then 1 else 0) }

inductive Reachable {Agent Session RequestId Symbol : Type}
    [DecidableEq RequestId] [DecidableEq Symbol] (r : Request Agent Session RequestId) :
    State Agent Session Symbol → Prop where
  | initial (versions revision) : Reachable r (initial versions revision)
  | next {s op s'} : Reachable r s → Step r s op s' → Reachable r s'

variable {Agent Session RequestId Symbol : Type} [DecidableEq RequestId] [DecidableEq Symbol]
variable {r : Request Agent Session RequestId} {s s' : State Agent Session Symbol}

/-- Automatic error cleanup closes an implicit transaction unless retention was
    requested. No subsequent request step can reopen a failed pipeline. -/
theorem sgp_no_leaked_implicit_tx {tx : Tx Agent Session Symbol}
    (step : Step r s (.error true false) s') (openTx : s.tx = some tx)
    (implicitTx : tx.implicitTx = true) : s'.tx = none := by
  cases step <;> simp [closeOnError, openTx, implicitTx]

omit [DecidableEq Symbol] in
/-- Equal numeric indices in different requests do not share a binding. -/
theorem sgp_handle_session_isolation {handle : Handle RequestId}
    (foreign : handle.scope ≠ r.id) : resolve r.id s.handles handle = none := by
  simp [resolve, foreign]

private def retryInvariant (r : Request Agent Session RequestId)
    (s : State Agent Session Symbol) : Prop :=
  s.retries ≤ r.retryLimit ∧ s.landings ≤ 1 ∧ (s.landings = 1 → s.phase = .committed)

private theorem retry_reachable (run : Reachable r s) : retryInvariant r s := by
  induction run with
  | initial => simp [retryInvariant, initial]
  | next _ step ih =>
    obtain ⟨budget, once, committed⟩ := ih
    cases step
    case autoRebase _ _ _ _ _ remaining =>
      exact ⟨Nat.succ_le_of_lt remaining, once, committed⟩
    case commit tested _ _ _ _ =>
      refine ⟨budget, ?_, fun _ => rfl⟩
      have priorCannotHaveLanded : ¬ _ := fun h => by
        have phase := committed h
        simp_all
      dsimp
      omega
    case test active _ =>
      exact ⟨budget, once, fun h => by have phase := committed h; simp_all⟩
    case abort live _ _ =>
      exact ⟨budget, once, fun h => by have phase := committed h; simp_all⟩
    case error live =>
      exact ⟨budget, once, fun h => by have phase := committed h; simp_all⟩
    all_goals exact ⟨budget, once, committed⟩

/-- A retry preserves staged writes, the original write versions and ownership.
    Only a terminal, conflict-free commit increments landed versions. Across
    arbitrary peer interleavings, the budget is respected and landing happens at most once. -/
theorem sgp_auto_rebase_preserves_soundness {op : Op Agent Session RequestId Symbol}
    (run : Reachable r s) (step : Step r s op s') :
    s'.retries ≤ r.retryLimit ∧ s'.landings ≤ 1 ∧
    match op with
    | .autoRebase _ _ =>
        ∃ tx, s.tx = some tx ∧ noConflict s tx ∧
          s'.tx = some { tx with anchoredRevision := s.revision } ∧
          s'.versions = s.versions ∧ s'.landings = s.landings ∧ s'.retries = s.retries + 1
    | .commit _ _ =>
        ∃ tx, s.tx = some tx ∧ noConflict s tx ∧ s'.tx = none ∧
          (∀ x, s'.versions x = s.versions x + (if tx.staged x then 1 else 0)) ∧
          s'.landings = s.landings + 1
    | _ => True := by
  obtain ⟨budget, once, _⟩ := retry_reachable (Reachable.next run step)
  refine ⟨budget, once, ?_⟩
  cases step <;> simp_all

omit [DecidableEq Symbol] in
private theorem keptTx {before : Option (Tx Agent Session Symbol)}
    {tx : Tx Agent Session Symbol} {autoAbort keep : Bool}
    (kept : closeOnError before autoAbort keep = some tx) : before = some tx := by
  cases before with
  | none => simp [closeOnError] at kept
  | some original =>
    unfold closeOnError Option.filter at kept
    split at kept <;> simp_all

private theorem owned_reachable (run : Reachable r s) {tx : Tx Agent Session Symbol}
    (openTx : s.tx = some tx) : engineAllows r r.authenticated tx.owner := by
  induction run generalizing tx with
  | initial => simp [initial] at openTx
  | next _ step ih =>
    cases step
    case implicitBegin allowed =>
      cases openTx
      exact ⟨allowed.1, rfl, rfl⟩
    case attach allowed =>
      cases openTx
      exact ⟨allowed.1, rfl, allowed.2.2⟩
    case stage allowed _ =>
      cases openTx
      exact ⟨allowed.1, rfl, allowed.2.2⟩
    case autoRebase allowed _ _ _ =>
      cases openTx
      exact ⟨allowed.1, rfl, allowed.2.2⟩
    case error => exact ih (keptTx openTx)
    all_goals simp_all

/-- All successful mutations use the direct engine check for the same caller
    and transaction owner. Implicit error cleanup also uses an owned transaction. -/
theorem sgp_no_auth_bypass {op : Op Agent Session RequestId Symbol}
    (run : Reachable r s) (step : Step r s op s') :
    match op with
    | .implicitBegin claim => engineAllows r claim r.authenticated
    | .attach claim tx => engineAllows r claim tx.owner
    | .stage claim owner _ | .autoRebase claim owner | .commit claim owner | .abort claim owner =>
        engineAllows r claim owner
    | .error _ _ => ∀ tx, s.tx = some tx → engineAllows r r.authenticated tx.owner
    | _ => True := by
  cases step
  case error => exact fun _ openTx => owned_reachable run openTx
  all_goals simp_all

end SACE.SgpPipeline
