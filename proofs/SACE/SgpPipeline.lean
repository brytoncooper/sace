import Init.Omega

/-!
# SGP request execution (issue #201)

The model abstracts the engine to an ownership/permission gate and per-symbol
version checks. A request has an immutable authenticated principal and a
request-local handle table. Peers can land writes between any two SGP steps.
Agent, session and symbol identifiers, version numbers, and execution length
are unrestricted. A handle's scope is semantic provenance for the lookup;
the wire spelling `@sN` supplies only the local index.

Issue #240 adds session-scoped handles that persist across turns in a bounded
cache with monotonic indices, file-level `edit(path, old, new)` routed to a
single symbol, whole-file `write_file` behind a path ACL, and `pr`/`merge`
behind the same engine check.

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

/-! ## Session-scoped handles across turns (issue #240)

Each authenticated `(repo, agent, session)` key owns one handle cache that
persists across SGP turns. A cache retains at most `capacity` handles. Indices
are issued in increasing order and never reused. Eviction may pick any
retained entry, which covers LRU. `clear` drops the retained handles and keeps
the issued indices retired. `terminate` ends the session. `minted` is ghost
state that records the symbol each index was issued for. -/

structure SessionKey (Repo Agent Session : Type) where
  repo : Repo
  agent : Agent
  session : Session
  deriving DecidableEq

def sessionKey {Repo Agent Session RequestId : Type}
    (repo : Repo) (r : Request Agent Session RequestId) : SessionKey Repo Agent Session :=
  ⟨repo, r.authenticated.agent, r.authenticated.session⟩

structure SessionHandle (Key : Type) where
  scope : Key
  index : Nat

inductive HandleLookup (Symbol : Type) where
  | found (symbol : Symbol)
  | evicted
  | unknown
  deriving DecidableEq

structure HandleCache (Symbol : Type) where
  alive : Bool
  live : Nat → Option Symbol
  minted : Nat → Option Symbol
  issued : Nat
  size : Nat

def HandleCache.fresh {Symbol : Type} : HandleCache Symbol :=
  ⟨true, fun _ => none, fun _ => none, 0, 0⟩

/-- Bind the next index, `@s(issued + 1)`. -/
def HandleCache.issue {Symbol : Type} (c : HandleCache Symbol) (symbol : Symbol) :
    HandleCache Symbol :=
  { c with
    live := fun n => if n = c.issued + 1 then some symbol else c.live n
    minted := fun n => if n = c.issued + 1 then some symbol else c.minted n
    issued := c.issued + 1 }

def HandleCache.evict {Symbol : Type} (c : HandleCache Symbol) (victim : Nat) :
    HandleCache Symbol :=
  { c with live := fun n => if n = victim then none else c.live n }

def HandleCache.lookup {Symbol : Type} (c : HandleCache Symbol) (index : Nat) :
    HandleLookup Symbol :=
  if c.alive then
    match c.live index with
    | some symbol => .found symbol
    | none => if 1 ≤ index ∧ index ≤ c.issued then .evicted else .unknown
  else .unknown

/-- One turn's change to one session's cache. A hit only refreshes LRU order,
    which is abstracted away. -/
inductive CacheStep {Symbol : Type} (capacity : Nat) :
    HandleCache Symbol → HandleCache Symbol → Prop where
  | insert {c symbol} : c.alive = true → c.size < capacity →
      CacheStep capacity c { c.issue symbol with size := c.size + 1 }
  | evictInsert {c symbol victim} : c.alive = true → c.size = capacity →
      c.live victim ≠ none → CacheStep capacity c ((c.evict victim).issue symbol)
  | clear {c} : CacheStep capacity c { c with live := fun _ => none, size := 0 }
  | terminate {c} :
      CacheStep capacity c { c with alive := false, live := fun _ => none, size := 0 }

def updateStore {Key Symbol : Type} [DecidableEq Key]
    (store : Key → HandleCache Symbol) (key : Key) (c : HandleCache Symbol) :
    Key → HandleCache Symbol :=
  fun k => if k = key then c else store k

/-- Any interleaving of turns by any sessions. -/
inductive StoreRun {Key Symbol : Type} [DecidableEq Key] (capacity : Nat) :
    (Key → HandleCache Symbol) → (Key → HandleCache Symbol) → Prop where
  | refl (store) : StoreRun capacity store store
  | step {store store' key c} : StoreRun capacity store store' →
      CacheStep capacity (store' key) c → StoreRun capacity store (updateStore store' key c)

/-- The request's authenticated key selects the cache. -/
def resolveSession {Key Symbol : Type} [DecidableEq Key]
    (store : Key → HandleCache Symbol) (request : Key) (handle : SessionHandle Key) :
    HandleLookup Symbol :=
  if handle.scope = request then (store request).lookup handle.index else .unknown

def CacheWF {Symbol : Type} (capacity : Nat) (c : HandleCache Symbol) : Prop :=
  (∀ n x, c.live n = some x → c.minted n = some x) ∧
  (∀ n, c.minted n ≠ none → 1 ≤ n ∧ n ≤ c.issued) ∧
  c.size ≤ capacity

private theorem fresh_wf {Symbol : Type} (capacity : Nat) :
    CacheWF capacity (HandleCache.fresh : HandleCache Symbol) := by
  refine ⟨?_, ?_, ?_⟩ <;> simp [HandleCache.fresh]

private theorem issue_wf {Symbol : Type} {capacity : Nat} {c : HandleCache Symbol}
    {symbol : Symbol} (live : ∀ n x, c.live n = some x → c.minted n = some x)
    (minted : ∀ n, c.minted n ≠ none → 1 ≤ n ∧ n ≤ c.issued) (size : c.size ≤ capacity) :
    CacheWF capacity (c.issue symbol) := by
  refine ⟨?_, ?_, size⟩
  · intro n x h
    simp only [HandleCache.issue] at h ⊢
    split at h
    · simp_all
    · rename_i ne; simp [ne, live n x h]
  · intro n h
    simp only [HandleCache.issue] at h ⊢
    split at h
    · omega
    · have := minted n h; omega

private theorem cache_step_wf {Symbol : Type} {capacity : Nat} {c c' : HandleCache Symbol}
    (wf : CacheWF capacity c) (step : CacheStep capacity c c') : CacheWF capacity c' := by
  obtain ⟨live, minted, size⟩ := wf
  cases step with
  | insert _ room =>
    have h := issue_wf (capacity := capacity + 1) (symbol := ‹_›) live minted (by omega)
    exact ⟨h.1, h.2.1, show c.size + 1 ≤ capacity by omega⟩
  | evictInsert _ full _ =>
    apply issue_wf
    · intro n x h
      simp only [HandleCache.evict] at h ⊢
      split at h
      · simp at h
      · exact live n x h
    · exact minted
    · simp [HandleCache.evict]; omega
  | clear => exact ⟨by simp, minted, by simp⟩
  | terminate => exact ⟨by simp, minted, by simp⟩

/-- A turn never rebinds an issued index: the only index that changes its
    ghost binding is the fresh `issued + 1`, and issued indices only grow. -/
theorem sgp_handle_index_never_reused {Symbol : Type} {capacity : Nat}
    {c c' : HandleCache Symbol} (wf : CacheWF capacity c) (step : CacheStep capacity c c') :
    c.issued ≤ c'.issued ∧
    (∀ n x, c.minted n = some x → c'.minted n = some x) ∧
    (∀ n, c'.minted n ≠ c.minted n → n = c.issued + 1 ∧ c.minted n = none) := by
  obtain ⟨_, minted, _⟩ := wf
  have fresh : c.minted (c.issued + 1) = none := by
    cases h : c.minted (c.issued + 1) with
    | none => rfl
    | some _ => have := minted (c.issued + 1) (by simp [h]); omega
  have viaIssue : ∀ (d : HandleCache Symbol) (symbol : Symbol),
      d.minted = c.minted → d.issued = c.issued →
      c.issued ≤ (d.issue symbol).issued ∧
      (∀ n x, c.minted n = some x → (d.issue symbol).minted n = some x) ∧
      (∀ n, (d.issue symbol).minted n ≠ c.minted n → n = c.issued + 1 ∧ c.minted n = none) := by
    intro d symbol sameMinted sameIssued
    refine ⟨by simp [HandleCache.issue, sameIssued], ?_, ?_⟩
    · intro n x h
      have := minted n (by simp [h])
      have ne : n ≠ c.issued + 1 := by omega
      simp [HandleCache.issue, sameMinted, sameIssued, ne, h]
    · intro n changed
      simp only [HandleCache.issue, sameMinted, sameIssued] at changed
      split at changed
      · rename_i same; exact ⟨same, same ▸ fresh⟩
      · exact (changed rfl).elim
  cases step with
  | insert => exact viaIssue c _ rfl rfl
  | evictInsert => exact viaIssue (c.evict _) _ rfl rfl
  | clear => exact ⟨Nat.le_refl _, fun _ _ h => h, fun _ changed => (changed rfl).elim⟩
  | terminate => exact ⟨Nat.le_refl _, fun _ _ h => h, fun _ changed => (changed rfl).elim⟩

private theorem store_wf {Key Symbol : Type} [DecidableEq Key] {capacity : Nat}
    {store store' : Key → HandleCache Symbol} (wf : ∀ k, CacheWF capacity (store k))
    (run : StoreRun capacity store store') : ∀ k, CacheWF capacity (store' k) := by
  induction run with
  | refl => exact wf
  | step _ step ih =>
    intro k
    simp only [updateStore]
    split
    · exact cache_step_wf (ih _) step
    · exact ih k

private theorem store_minted {Key Symbol : Type} [DecidableEq Key] {capacity : Nat}
    {store store' : Key → HandleCache Symbol} (wf : ∀ k, CacheWF capacity (store k))
    (run : StoreRun capacity store store') {key : Key} {n : Nat} {x : Symbol}
    (bound : (store key).minted n = some x) : (store' key).minted n = some x := by
  induction run with
  | refl => exact bound
  | step prefixRun step ih =>
    simp only [updateStore]
    split
    · rename_i same; subst same
      exact (sgp_handle_index_never_reused (store_wf wf prefixRun _) step).2.1 n x ih
    · exact ih

/-- A found handle was issued to this live session for exactly that symbol. -/
theorem sgp_session_resolution_sound {Key Symbol : Type} [DecidableEq Key] {capacity : Nat}
    {store : Key → HandleCache Symbol} (wf : ∀ k, CacheWF capacity (store k))
    {request : Key} {handle : SessionHandle Key} {x : Symbol}
    (found : resolveSession store request handle = .found x) :
    handle.scope = request ∧ (store request).alive = true ∧
    (store request).minted handle.index = some x := by
  unfold resolveSession HandleCache.lookup at found
  split at found
  · rename_i inScope
    split at found
    · rename_i alive
      split at found
      · rename_i bound
        cases found
        exact ⟨inScope, alive, (wf request).1 _ _ bound⟩
      · split at found <;> cases found
    · cases found
  · cases found

/-- Cross-turn isolation: a handle minted in another session never resolves,
    even for the same agent or the same numeric `@sN`. -/
theorem sgp_session_handle_isolation_across_turns {Key Symbol : Type} [DecidableEq Key]
    (store : Key → HandleCache Symbol) {request : Key} {handle : SessionHandle Key}
    (foreign : handle.scope ≠ request) : resolveSession store request handle = .unknown := by
  simp [resolveSession, foreign]

theorem sgp_session_isolation_same_agent {Repo Agent Session Symbol : Type}
    [DecidableEq Repo] [DecidableEq Agent] [DecidableEq Session]
    (store : SessionKey Repo Agent Session → HandleCache Symbol)
    {minting request : SessionKey Repo Agent Session} (index : Nat)
    (otherSession : minting.session ≠ request.session) :
    resolveSession store request ⟨minting, index⟩ = .unknown :=
  sgp_session_handle_isolation_across_turns store
    (fun same => otherSession (congrArg SessionKey.session same))

/-- After `clear`, no retained handle resolves. Issued indices stay retired. -/
theorem sgp_cleared_session_resolves_nothing {Symbol : Type} (c : HandleCache Symbol)
    (index : Nat) (x : Symbol) :
    ({ c with live := fun _ => none, size := 0 } : HandleCache Symbol).lookup index ≠ .found x := by
  unfold HandleCache.lookup
  split
  · simp only
    split <;> simp
  · simp

/-- A terminated session resolves nothing for the rest of any run. -/
theorem sgp_terminated_session_resolves_nothing {Key Symbol : Type} [DecidableEq Key]
    {capacity : Nat} {store store' : Key → HandleCache Symbol} {key : Key}
    (dead : (store key).alive = false) (run : StoreRun capacity store store')
    (handle : SessionHandle Key) : resolveSession store' key handle = .unknown := by
  have stillDead : (store' key).alive = false := by
    induction run with
    | refl => exact dead
    | step _ step ih =>
      simp only [updateStore]
      split
      · rename_i same; subst same
        cases step <;> simp_all
      · exact ih
  simp [resolveSession, HandleCache.lookup, stillDead]

/-- Once index `k` named `s₁` in a session, every later lookup of `k` in that
    session, after any evictions, clears and insertions by any sessions,
    yields `s₁`, `evicted` or `unknown`, never a different symbol. -/
theorem sgp_monotonic_no_alias_after_eviction {Key Symbol : Type} [DecidableEq Key]
    {capacity : Nat} {store store' : Key → HandleCache Symbol}
    (reachable : StoreRun capacity (fun _ => HandleCache.fresh) store)
    (later : StoreRun capacity store store') {key : Key} {index : Nat} {s₁ s₂ : Symbol}
    (bound : resolveSession store key ⟨key, index⟩ = .found s₁)
    (resolved : resolveSession store' key ⟨key, index⟩ = .found s₂) : s₂ = s₁ := by
  have wf := store_wf (fun _ => fresh_wf capacity) reachable
  have first := (sgp_session_resolution_sound wf bound).2.2
  have kept := store_minted wf later first
  have now := (sgp_session_resolution_sound (store_wf wf later) resolved).2.2
  simp_all

/-! ## File-level operations (issue #240) -/

/-- Symbols of the file whose body contains the edit's `old` text. -/
def routeMatches {Symbol : Type} (fileSymbols : List Symbol) (containsOld : Symbol → Bool) :
    List Symbol :=
  fileSymbols.filter containsOld

def stageOne {Symbol : Type} [DecidableEq Symbol] (staged : Symbol → Bool) (symbol : Symbol) :
    Symbol → Bool :=
  fun x => if x = symbol then true else staged x

/-- `edit(path, old, new)` stages the unique matching symbol and fails closed
    on zero or several matches. -/
def autoRouteEdit {Symbol : Type} [DecidableEq Symbol] (staged : Symbol → Bool)
    (fileSymbols : List Symbol) (containsOld : Symbol → Bool) : Symbol → Bool :=
  match routeMatches fileSymbols containsOld with
  | [symbol] => stageOne staged symbol
  | _ => staged

/-- `write_file` in overwrite mode. A denied path or a parse error leaves the
    staged set unchanged. Otherwise only symbols whose body changed, appeared
    or disappeared are staged. -/
def writeFileStage {Symbol : Type} (staged : Symbol → Bool) (allowed : Bool)
    (current : Symbol → Option String) (parsed : Option (Symbol → Option String)) :
    Symbol → Bool :=
  match allowed, parsed with
  | true, some next => fun x => staged x || decide (current x ≠ next x)
  | _, _ => staged

private theorem route_cases {Symbol : Type} [DecidableEq Symbol] (staged : Symbol → Bool)
    (fileSymbols : List Symbol) (containsOld : Symbol → Bool) :
    (∃ x, routeMatches fileSymbols containsOld = [x] ∧
      autoRouteEdit staged fileSymbols containsOld = stageOne staged x) ∨
    ((routeMatches fileSymbols containsOld).length ≠ 1 ∧
      autoRouteEdit staged fileSymbols containsOld = staged) := by
  unfold autoRouteEdit
  split
  · rename_i x h; exact Or.inl ⟨x, h, rfl⟩
  · rename_i notSingle
    refine Or.inr ⟨?_, rfl⟩
    intro single
    match h : routeMatches fileSymbols containsOld, single with
    | [x], _ => exact notSingle x h

/-- An auto-routed edit stages at most the unique symbol whose body contains
    `old`, never unstages, never touches any sibling, and fails closed. -/
theorem sgp_auto_route_edit_single_symbol {Symbol : Type} [DecidableEq Symbol]
    (staged : Symbol → Bool) (fileSymbols : List Symbol) (containsOld : Symbol → Bool) :
    (∀ x, staged x = true → autoRouteEdit staged fileSymbols containsOld x = true) ∧
    (∀ x, autoRouteEdit staged fileSymbols containsOld x ≠ staged x →
      routeMatches fileSymbols containsOld = [x] ∧ x ∈ fileSymbols ∧ containsOld x = true) ∧
    (∀ x y, autoRouteEdit staged fileSymbols containsOld x ≠ staged x →
      autoRouteEdit staged fileSymbols containsOld y ≠ staged y → x = y) ∧
    ((routeMatches fileSymbols containsOld).length ≠ 1 →
      autoRouteEdit staged fileSymbols containsOld = staged) := by
  have only : ∀ x, autoRouteEdit staged fileSymbols containsOld x ≠ staged x →
      routeMatches fileSymbols containsOld = [x] := by
    intro x changed
    rcases route_cases staged fileSymbols containsOld with ⟨y, single, eq⟩ | ⟨_, eq⟩
    · rw [eq] at changed
      unfold stageOne at changed
      split at changed
      · rename_i same; subst same; exact single
      · exact absurd rfl changed
    · rw [eq] at changed; exact absurd rfl changed
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro x h
    rcases route_cases staged fileSymbols containsOld with ⟨y, _, eq⟩ | ⟨_, eq⟩
    · rw [eq]; unfold stageOne; split <;> simp_all
    · rw [eq]; exact h
  · intro x changed
    have single := only x changed
    have mem : x ∈ routeMatches fileSymbols containsOld := by rw [single]; simp
    unfold routeMatches at mem
    exact ⟨single, (List.mem_filter.mp mem).1, (List.mem_filter.mp mem).2⟩
  · intro x y hx hy
    have := (only x hx).symm.trans (only y hy)
    simp_all
  · intro notSingle
    rcases route_cases staged fileSymbols containsOld with ⟨_, single, _⟩ | ⟨_, eq⟩
    · simp_all
    · exact eq

/-- A denied path or parse error stages nothing. Overwrite never stages an
    unchanged symbol and never unstages an earlier write. -/
theorem sgp_write_file_acl_and_mvcc {Symbol : Type} (staged : Symbol → Bool) (allowed : Bool)
    (current : Symbol → Option String) (parsed : Option (Symbol → Option String)) :
    (allowed = false → writeFileStage staged allowed current parsed = staged) ∧
    (parsed = none → writeFileStage staged allowed current parsed = staged) ∧
    (∀ next x, parsed = some next → current x = next x →
      writeFileStage staged allowed current parsed x = staged x) ∧
    (∀ x, staged x = true → writeFileStage staged allowed current parsed x = true) ∧
    (∀ x, writeFileStage staged allowed current parsed x = true →
      staged x = true ∨ ∃ next, allowed = true ∧ parsed = some next ∧ current x ≠ next x) := by
  cases allowed <;> cases parsed <;> simp_all [writeFileStage]

inductive Phase where
  | active | tested | committed | aborted | failed
  deriving DecidableEq

structure Tx (Agent Session Symbol : Type) where
  owner : Principal Agent Session
  implicitTx : Bool
  versionAtBegin : Symbol → Nat
  anchoredRevision : Nat
  staged : Symbol → Bool

/-- `fileSymbols`, `fileBody` and `pathAllowed` are repository state the
    caller cannot supply. -/
structure State (Agent Session Symbol : Type) where
  phase : Phase
  tx : Option (Tx Agent Session Symbol)
  handles : Nat → Option Symbol
  versions : Symbol → Nat
  revision : Nat
  retries : Nat
  landings : Nat
  fileSymbols : String → List Symbol
  fileBody : String → Symbol → Option String
  pathAllowed : Principal Agent Session → String → Bool

def initial {Agent Session Symbol : Type} (versions : Symbol → Nat) (revision : Nat)
    (fileSymbols : String → List Symbol) (fileBody : String → Symbol → Option String)
    (pathAllowed : Principal Agent Session → String → Bool) :
    State Agent Session Symbol :=
  ⟨.active, none, fun _ => none, versions, revision, 0, 0, fileSymbols, fileBody, pathAllowed⟩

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
  | routeEdit (claim owner : Principal Agent Session) (path : String)
      (containsOld : Symbol → Bool)
  | writeFile (claim owner : Principal Agent Session) (path : String)
      (parsed : Option (Symbol → Option String))
  | test
  | autoRebase (claim owner : Principal Agent Session)
  | commit (claim owner : Principal Agent Session)
  | pr (claim owner : Principal Agent Session)
  | merge (claim owner : Principal Agent Session)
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
  | routeEdit {s claim tx path containsOld} :
      s.phase = .active → s.tx = some tx → engineAllows r claim tx.owner →
      Step r s (.routeEdit claim tx.owner path containsOld)
        { s with tx := some { tx with staged :=
            (autoRouteEdit tx.staged (s.fileSymbols path) containsOld) } }
  | writeFile {s claim tx path parsed} :
      s.phase = .active → s.tx = some tx → engineAllows r claim tx.owner →
      Step r s (.writeFile claim tx.owner path parsed)
        { s with tx := some { tx with staged :=
            (writeFileStage tx.staged (s.pathAllowed tx.owner path) (s.fileBody path) parsed) } }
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
  -- Publishing a committed branch moves no version of this request's state.
  | pr {s claim owner} :
      s.phase = .committed → engineAllows r claim owner →
      Step r s (.pr claim owner) s
  | merge {s claim owner} :
      s.phase = .committed → engineAllows r claim owner →
      Step r s (.merge claim owner) s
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
  | initial (versions revision fileSymbols fileBody pathAllowed) :
      Reachable r (initial versions revision fileSymbols fileBody pathAllowed)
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
    case routeEdit allowed =>
      cases openTx
      exact ⟨allowed.1, rfl, allowed.2.2⟩
    case writeFile allowed =>
      cases openTx
      exact ⟨allowed.1, rfl, allowed.2.2⟩
    case autoRebase allowed _ _ _ =>
      cases openTx
      exact ⟨allowed.1, rfl, allowed.2.2⟩
    case error => exact ih (keptTx openTx)
    all_goals simp_all

/-- All successful mutations use the direct engine check for the same caller
    and transaction owner, including file-level edits, `write_file`, `pr` and
    `merge`. Implicit error cleanup also uses an owned transaction. -/
theorem sgp_no_auth_bypass {op : Op Agent Session RequestId Symbol}
    (run : Reachable r s) (step : Step r s op s') :
    match op with
    | .implicitBegin claim => engineAllows r claim r.authenticated
    | .attach claim tx => engineAllows r claim tx.owner
    | .stage claim owner _ | .routeEdit claim owner _ _ | .writeFile claim owner _ _
    | .autoRebase claim owner | .commit claim owner | .pr claim owner | .merge claim owner
    | .abort claim owner =>
        engineAllows r claim owner
    | .error _ _ => ∀ tx, s.tx = some tx → engineAllows r r.authenticated tx.owner
    | _ => True := by
  cases step
  case error => exact fun _ openTx => owned_reachable run openTx
  all_goals simp_all

/-- An ambiguous or empty route leaves the whole request state unchanged. -/
theorem sgp_route_edit_fails_closed {claim owner : Principal Agent Session} {path : String}
    {containsOld : Symbol → Bool}
    (step : Step r s (.routeEdit claim owner path containsOld) s')
    (ambiguous : (routeMatches (s.fileSymbols path) containsOld).length ≠ 1) : s' = s := by
  cases step with
  | routeEdit _ openTx _ =>
    rw [(sgp_auto_route_edit_single_symbol _ _ _).2.2.2 ambiguous]
    cases s; cases openTx; rfl

/-- A routed edit keeps the transaction owner and changes at most the unique
    matching symbol of that file. -/
theorem sgp_route_edit_step_isolation {claim owner : Principal Agent Session} {path : String}
    {containsOld : Symbol → Bool} {tx tx' : Tx Agent Session Symbol}
    (step : Step r s (.routeEdit claim owner path containsOld) s')
    (before : s.tx = some tx) (after : s'.tx = some tx') :
    tx'.owner = tx.owner ∧ ∀ x, tx'.staged x ≠ tx.staged x →
      routeMatches (s.fileSymbols path) containsOld = [x] := by
  cases step with
  | routeEdit _ openTx _ =>
    rw [openTx] at before; cases before; cases after
    exact ⟨rfl, fun x changed =>
      ((sgp_auto_route_edit_single_symbol _ _ _).2.1 x changed).1⟩

/-- A denied path or a parse error leaves the request state unchanged. An
    accepted overwrite keeps the owner and stages only changed symbols. -/
theorem sgp_write_file_step_acl_and_mvcc {claim owner : Principal Agent Session}
    {path : String} {parsed : Option (Symbol → Option String)}
    (step : Step r s (.writeFile claim owner path parsed) s') :
    ((s.pathAllowed owner path = false ∨ parsed = none) → s' = s) ∧
    (∀ tx tx', s.tx = some tx → s'.tx = some tx' → tx'.owner = tx.owner ∧
      ∀ x, tx'.staged x = true → tx.staged x = true ∨
        ∃ next, parsed = some next ∧ s.fileBody path x ≠ next x) := by
  cases step with
  | writeFile _ openTx _ =>
    constructor
    · intro rejected
      rcases rejected with denied | noParse
      · rw [(sgp_write_file_acl_and_mvcc _ _ _ _).1 denied]
        cases s; cases openTx; rfl
      · rw [(sgp_write_file_acl_and_mvcc _ _ _ _).2.1 noParse]
        cases s; cases openTx; rfl
    · intro tx tx' before after
      rw [openTx] at before; cases before; cases after
      refine ⟨rfl, fun x h => ?_⟩
      rcases (sgp_write_file_acl_and_mvcc _ _ _ _).2.2.2.2 x h with old | ⟨next, _, p, d⟩
      · exact Or.inl old
      · exact Or.inr ⟨next, p, d⟩

end SACE.SgpPipeline
