import SACE.Commit

/-!
# SACE Proof 9: Re-extracting `refs` and `contract` on every staged write

`SACE.Commit` reasons about an adapter whose dependency relation `A.deps e` and public face
`e.face` are *functions of the entry*. The implementation, however, keeps them as a **stored cache**
next to the body (`SymbolVersion.refs`, `SymbolVersion.contract`), and Phase 1's check set, Phase 2's
outgoing-dependency guard and the reverse-impact index (`reverse_callers_in_snapshot`) all read
that cache. Before this fix `write_symbol` / `replace_in_symbol` replaced the body but kept the
cache, so

* a call newly added to a body had no cached edge, and Phase 2 never compared that callee's face
  between `t.checked` and `main` (new-dependency skew), and
* a signature changed in the body kept the old cached contract, so `faceChanged` was false and no
  caller was ever re-validated.

This file models the language semantics as an `Extractor` (the TRUE edges and contract of a body)
and proves, for any adapter and any snapshot sizes (no bounds, zero `sorry`):

1. `reextract_covers`: re-extracting the cache from every staged body keeps it a superset of the
   true dependencies on every overlay (an invariant every commit preserves).
2. `reextract_refs_catches_new_dep_skew`: with a re-extracted cache, the engine's Phase 2 guard
   evaluated over CACHED edges implies EXACTLY clause (b) of `SACE.Commit.notStale`; in particular a
   face change of a newly added callee makes the engine's guard fail (the commit is re-checked).
3. `reextract_contract_triggers_caller_recheck`: with a re-extracted contract, a true signature
   change is a `faceChanged`, so every impacted caller is in `scopedCheckSet` and is validated by
   `txValidate`.
4. `reextract_restores_notStale` / `reextract_phase2_commit_sound`: the engine's Phase 2 guards over
   re-extracted caches imply `SACE.Commit.notStale` — the exact hypothesis of the `phase2Commit`
   step of `SACE.Commit.Step`, hence of `commit_preserves_fullValid` — and the commit keeps `main`
   globally `fullValid`.

Counter-witnesses (`stale_refs_counterexample`, `stale_contract_hides_face_change`) show the stale
cache really violates those preconditions, so the hypotheses above are not vacuous.
-/

namespace SACE.Extract

open SACE SACE.Commit

/-- The language's TRUE body semantics, as computed by a `LanguageAdapter`'s `analyze_symbol`
    (`resolve_and_extract` + `extract_contract`, spec §3.1). -/
structure Extractor (SymId Contract Body : Type) where
  refsOf     : Body → SymId → Prop
  contractOf : Body → Contract

variable {SymId ContainerId Namespace Name Contract Body : Type}

/-- The stored edge cache of the overlay after `stage_write` re-extracts every staged body:
    a written symbol's cache is recomputed from its new body, every other symbol keeps `C0`. -/
def reextractCache (X : Extractor SymId Contract Body) (C0 : SymId → SymId → Prop)
    (w : Writes SymId ContainerId Namespace Name Contract Body) : SymId → SymId → Prop :=
  fun x d =>
    match w x with
    | some e => X.refsOf e.body d
    | none   => C0 x d

/-- The pre-fix cache: a staged body edit keeps the previously stored edges. -/
def staleCache (C0 : SymId → SymId → Prop) : SymId → SymId → Prop := C0

/-- A cache over-approximates the true dependency relation of snapshot `s`. -/
def CacheCovers (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (C : SymId → SymId → Prop) : Prop :=
  ∀ x d, A.deps (s.syms x) d → C x d

/-- Every stored contract equals the contract its body implies. -/
def ContractsMatch (X : Extractor SymId Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body) : Prop :=
  ∀ y, (s.syms y).contract = X.contractOf (s.syms y).body

private theorem applyWrites_syms_some [DecidableEq ContainerId]
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (w : Writes SymId ContainerId Namespace Name Contract Body)
    (ot : ContainerId → Prop) [DecidablePred ot] (k : Nat) (x : SymId)
    (e : Entry SymId ContainerId Namespace Name Contract Body) (h : w x = some e) :
    (applyWrites s w ot k).syms x = e := by
  simp [applyWrites, h]

private theorem applyWrites_syms_none [DecidableEq ContainerId]
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (w : Writes SymId ContainerId Namespace Name Contract Body)
    (ot : ContainerId → Prop) [DecidablePred ot] (k : Nat) (x : SymId) (h : w x = none) :
    (applyWrites s w ot k).syms x = s.syms x := by
  simp [applyWrites, h]

/-- **Cache invariant.** If the base cache covers the base snapshot's true dependencies and every
    staged write is re-extracted, the re-extracted cache covers the overlay's true dependencies.
    Applied to `main` at every `phase2Commit`, this is preserved by every landed commit. -/
theorem reextract_covers [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (X : Extractor SymId Contract Body)
    (hDeps : ∀ e d, A.deps e d → X.refsOf e.body d)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (w : Writes SymId ContainerId Namespace Name Contract Body)
    (ot : ContainerId → Prop) [DecidablePred ot] (k : Nat)
    (C0 : SymId → SymId → Prop) (hC0 : CacheCovers A s C0) :
    CacheCovers A (applyWrites s w ot k) (reextractCache X C0 w) := by
  intro x d h
  cases hw : w x with
  | none =>
    rw [applyWrites_syms_none s w ot k x hw] at h
    simp only [reextractCache, hw]
    exact hC0 x d h
  | some e =>
    rw [applyWrites_syms_some s w ot k x e hw] at h
    simp only [reextractCache, hw]
    exact hDeps e d h

/-- Contract invariant: re-extracting the contract of every staged write keeps every stored
    contract equal to its body's contract on the overlay. -/
theorem reextract_preserves_contractsMatch [DecidableEq ContainerId]
    (X : Extractor SymId Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (w : Writes SymId ContainerId Namespace Name Contract Body)
    (ot : ContainerId → Prop) [DecidablePred ot] (k : Nat)
    (hBase : ContractsMatch X s)
    (hW : ∀ y e, w y = some e → e.contract = X.contractOf e.body) :
    ContractsMatch X (applyWrites s w ot k) := by
  intro y
  cases hw : w y with
  | none => rw [applyWrites_syms_none s w ot k y hw]; exact hBase y
  | some e => rw [applyWrites_syms_some s w ot k y e hw]; exact hW y e hw

/-- The engine's Phase 2 outgoing-dependency guard as implemented: it iterates the CACHED edges
    `C x` of every Phase-1-checked symbol (`sv.resolved_deps()` in `commit.rs`). -/
def cachedDepsGuard [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (main : Snapshot SymId ContainerId Namespace Name Contract Body)
    (t : Tx SymId ContainerId Namespace Name Contract Body)
    [DecidablePred t.orderTouched] (k : Nat) (C : SymId → SymId → Prop) : Prop :=
  ∀ x, scopedCheckSet A t.checked t.writes t.orderTouched k x →
    ((applyWrites t.checked t.writes t.orderTouched k).syms x).alive = true →
    ∀ d, C x d →
      (main.syms d).face = (t.checked.syms d).face ∧
      (main.syms d).orderRank = (t.checked.syms d).orderRank

/-- **Theorem (`reextract_refs_catches_new_dep_skew`).**
    With every staged body re-extracted, the engine's guard over CACHED edges
    (1) implies EXACTLY clause (b) of `SACE.Commit.notStale` (outgoing dependencies of every
        Phase-1-checked symbol have unchanged face and order rank), and
    (2) catches the skew of a BRAND-NEW dependency: if a staged write `x` now truly depends on `d`
        and `d`'s face changed between `t.checked` and `main`, the guard fails, so the commit is
        re-checked against `main` instead of landing. -/
theorem reextract_refs_catches_new_dep_skew [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (X : Extractor SymId Contract Body)
    (hDeps : ∀ e d, A.deps e d → X.refsOf e.body d)
    (main : Snapshot SymId ContainerId Namespace Name Contract Body)
    (t : Tx SymId ContainerId Namespace Name Contract Body)
    [DecidablePred t.orderTouched] (k : Nat)
    (C0 : SymId → SymId → Prop) (hC0 : CacheCovers A t.checked C0) :
    (cachedDepsGuard A main t k (reextractCache X C0 t.writes) →
      ∀ x, scopedCheckSet A t.checked t.writes t.orderTouched k x →
        ((applyWrites t.checked t.writes t.orderTouched k).syms x).alive = true →
        ∀ d, A.deps ((applyWrites t.checked t.writes t.orderTouched k).syms x) d →
          (main.syms d).face = (t.checked.syms d).face ∧
          (main.syms d).orderRank = (t.checked.syms d).orderRank) ∧
    (∀ x e d, t.writes x = some e → e.alive = true → X.refsOf e.body d →
      (main.syms d).face ≠ (t.checked.syms d).face →
      ¬ cachedDepsGuard A main t k (reextractCache X C0 t.writes)) := by
  refine ⟨?_, ?_⟩
  · intro hGuard x hx hAlive d hd
    exact hGuard x hx hAlive d (reextract_covers A X hDeps t.checked t.writes t.orderTouched k C0 hC0 x d hd)
  · intro x e d hW hAlive hNew hSkew hGuard
    have hx : scopedCheckSet A t.checked t.writes t.orderTouched k x :=
      Or.inl (by simp [hW])
    have hAlive' : ((applyWrites t.checked t.writes t.orderTouched k).syms x).alive = true := by
      rw [applyWrites_syms_some t.checked t.writes t.orderTouched k x e hW]; exact hAlive
    have hCache : reextractCache X C0 t.writes x d := by
      simp only [reextractCache, hW]; exact hNew
    exact hSkew (hGuard x hx hAlive' d hCache).1

/-- **Theorem (`reextract_contract_triggers_caller_recheck`).**
    If the base contract of `y` matches its body and `stage_write` re-extracts the staged contract,
    then a TRUE signature change of `y` is a `faceChanged`, so every caller `x` impacted by `y` lies
    in `scopedCheckSet` and is validated by Phase 1 (`txValidate`). -/
theorem reextract_contract_triggers_caller_recheck [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (X : Extractor SymId Contract Body)
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (w : Writes SymId ContainerId Namespace Name Contract Body)
    (ot : ContainerId → Prop) [DecidablePred ot] (k : Nat)
    (y x : SymId) (e : Entry SymId ContainerId Namespace Name Contract Body)
    (hBase : (s.syms y).contract = X.contractOf (s.syms y).body)
    (hW : w y = some e)
    (hRe : e.contract = X.contractOf e.body)
    (hTrue : X.contractOf e.body ≠ X.contractOf (s.syms y).body)
    (hImp : A.impacted (applyWrites s w ot k) y x)
    (hValid : txValidate A s w ot k)
    (hAlive : ((applyWrites s w ot k).syms x).alive = true) :
    faceChanged s w y ∧ scopedCheckSet A s w ot k x ∧ A.validSym (applyWrites s w ot k) x := by
  have hFace : faceChanged s w y := by
    refine ⟨e, hW, ?_⟩
    intro hEq
    have hC : e.contract = (s.syms y).contract := congrArg Face.contract hEq
    exact hTrue (by rw [← hRe, ← hBase]; exact hC)
  have hCheck : scopedCheckSet A s w ot k x := Or.inr (Or.inl ⟨y, hFace, hImp⟩)
  exact ⟨hFace, hCheck, hValid x hCheck hAlive⟩

/-- **Counter-witness (stale contract).** A staged write that only replaces the body (and bumps the
    version) while keeping the stored contract NEVER changes the face, whatever the new body's true
    contract is — so `reextract_contract_triggers_caller_recheck` fails without re-extraction. -/
theorem stale_contract_hides_face_change [DecidableEq ContainerId]
    (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (w : Writes SymId ContainerId Namespace Name Contract Body)
    (y : SymId) (newBody : Body) (newVer : Nat)
    (hW : w y = some { s.syms y with body := newBody, ver := newVer }) :
    ¬ faceChanged s w y := by
  rintro ⟨e, he, hNe⟩
  rw [hW] at he
  cases he
  exact hNe rfl

/-- The engine's Phase 2 staleness check as implemented: identical to `SACE.Commit.notStale`
    except that clause (b) iterates CACHED edges of `afterChecked` (`Cchk`) and clause (c) finds
    callers through CACHED reverse edges of `afterMain` (`Cmain`, the SQLite `head_edges` index). -/
def notStaleCached [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (main : Snapshot SymId ContainerId Namespace Name Contract Body)
    (mainSymVer : SymId → Nat)
    (t : Tx SymId ContainerId Namespace Name Contract Body)
    [DecidablePred t.orderTouched] (newOrderVer : Nat)
    (Cchk Cmain : SymId → SymId → Prop) : Prop :=
  let afterChecked := applyWrites t.checked t.writes t.orderTouched newOrderVer
  (∀ c, t.orderTouched c → main.ctrs c = t.checked.ctrs c) ∧
  (∀ x, scopedCheckSet A t.checked t.writes t.orderTouched newOrderVer x →
    (afterChecked.syms x).alive = true →
    (t.checked.ctrs (afterChecked.syms x).ctr).orderingSensitive = true →
    main.ctrs (afterChecked.syms x).ctr = t.checked.ctrs (afterChecked.syms x).ctr) ∧
  (∀ x, scopedCheckSet A t.checked t.writes t.orderTouched newOrderVer x →
    (afterChecked.syms x).alive = true →
    ∀ d, Cchk x d →
      (main.syms d).face = (t.checked.syms d).face ∧
      (main.syms d).orderRank = (t.checked.syms d).orderRank) ∧
  (∀ y x, faceChanged main t.writes y → Cmain x y → t.writes x = none →
    mainSymVer x = t.checkedSymVer x ∧
    faceChanged t.checked t.writes y ∧
    A.impacted afterChecked y x) ∧
  (∀ x, t.writes x = none → t.orderTouched (main.syms x).ctr →
    mainSymVer x = t.checkedSymVer x)

/-- **Restoration theorem.** For an adapter whose reverse-impact query is answered by reverse
    dependency edges (`hImpDeps`, true of the TypeScript and Python adapters), if both cached
    indexes were built by re-extraction from caches covering `t.checked` and `main`, the engine's
    Phase 2 guards imply `SACE.Commit.notStale` — exactly the `hNotStale` hypothesis of the
    `phase2Commit` constructor of `SACE.Commit.Step` (and so of `commit_preserves_fullValid`). -/
theorem reextract_restores_notStale [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (X : Extractor SymId Contract Body)
    (hDeps : ∀ e d, A.deps e d → X.refsOf e.body d)
    (hImpDeps : ∀ s y x, A.impacted s y x → A.deps (s.syms x) y)
    (main : Snapshot SymId ContainerId Namespace Name Contract Body)
    (mainSymVer : SymId → Nat)
    (t : Tx SymId ContainerId Namespace Name Contract Body)
    (hDec : DecidablePred t.orderTouched) (newOrderVer : Nat)
    (Cchk0 Cmain0 : SymId → SymId → Prop)
    (hChk : CacheCovers A t.checked Cchk0) (hMain : CacheCovers A main Cmain0)
    (hImpl : notStaleCached A main mainSymVer t newOrderVer
      (reextractCache X Cchk0 t.writes) (reextractCache X Cmain0 t.writes)) :
    notStale A main mainSymVer t hDec newOrderVer := by
  rcases hImpl with ⟨hOrd, hCtr, hOut, hIn, hMem⟩
  refine ⟨hOrd, hCtr, ?_, ?_, hMem⟩
  · exact (reextract_refs_catches_new_dep_skew A X hDeps main t newOrderVer Cchk0 hChk).1 hOut
  · intro y x hFc hImp hWx
    have hDep := hImpDeps _ y x hImp
    exact hIn y x hFc
      (reextract_covers A X hDeps main t.writes t.orderTouched newOrderVer Cmain0 hMain x y hDep) hWx

/-- **Single-commit soundness with re-extraction.** Plugging `reextract_restores_notStale` into
    `SACE.Commit.phase2_commit_sound`: if `main` is `fullValid`, Phase 1 passed, there is no scope
    collision, and the engine's CACHED Phase 2 guards pass over re-extracted caches, the commit keeps
    `main` globally `fullValid`. -/
theorem reextract_phase2_commit_sound [DecidableEq ContainerId]
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (X : Extractor SymId Contract Body)
    (hDeps : ∀ e d, A.deps e d → X.refsOf e.body d)
    (hImpDeps : ∀ s y x, A.impacted s y x → A.deps (s.syms x) y)
    (main : Snapshot SymId ContainerId Namespace Name Contract Body)
    (mainSymVer : SymId → Nat)
    (t : Tx SymId ContainerId Namespace Name Contract Body)
    [hDec : DecidablePred t.orderTouched] (newOrderVer : Nat)
    (Cchk0 Cmain0 : SymId → SymId → Prop)
    (hChk : CacheCovers A t.checked Cchk0) (hMain : CacheCovers A main Cmain0)
    (hMainValid : fullValid A main)
    (hVerAgree : ∀ x, mainSymVer x = t.checkedSymVer x → main.syms x = t.checked.syms x)
    (hTxValid : txValidate A t.checked t.writes t.orderTouched newOrderVer)
    (hScope : noScopeCollision main t)
    (hImpl : notStaleCached A main mainSymVer t newOrderVer
      (reextractCache X Cchk0 t.writes) (reextractCache X Cmain0 t.writes)) :
    fullValid A (applyWrites main t.writes t.orderTouched newOrderVer) ∧
    CacheCovers A (applyWrites main t.writes t.orderTouched newOrderVer)
      (reextractCache X Cmain0 t.writes) :=
  ⟨phase2_commit_sound A main mainSymVer t newOrderVer hMainValid hVerAgree hTxValid hScope
      (reextract_restores_notStale A X hDeps hImpDeps main mainSymVer t hDec newOrderVer
        Cchk0 Cmain0 hChk hMain hImpl),
   reextract_covers A X hDeps main t.writes t.orderTouched newOrderVer Cmain0 hMain⟩

/-! ## Counter-witness: a stale edge cache satisfies the engine's guard while `notStale` fails

Concrete instance of the `orderTotal` / `calculateTax` race: symbol `0` (`orderTotal`) is edited
to call symbol `1` (`calculateTax`), whose face changed on `main` since `t.checked`. With the stale
cache (the old body called nothing) the engine's guard over cached edges holds vacuously, while the
TRUE dependency guard (clause (b) of `notStale`, here over `refsOf body = membership`) fails. -/

/-- Minimal concrete entry: bodies are call lists, contracts are naturals. -/
abbrev CEntry := Entry Nat Unit Unit Unit Nat (List Nat)

/-- `calculateTax` at `t.checked` (contract 0) and at `main` (contract 1); the edited `orderTotal`. -/
def cOld : CEntry where
  alive := true
  name := ()
  ns := ()
  ctr := ()
  ver := 0
  body := []
  contract := 0
  parent := none
  orderRank := 0
def cNew : CEntry := { cOld with contract := 1, ver := 1 }
def cEdited : CEntry := { cOld with body := [1], ver := 1 }

/-- The engine's view: only symbol `0` is staged, with its new body. -/
def cWrites : Writes Nat Unit Unit Unit Nat (List Nat) := fun i => if i = 0 then some cEdited else none

/-- Calls are membership in the body's call list; the contract is irrelevant here. -/
def cX : Extractor Nat Nat (List Nat) := { refsOf := fun b d => d ∈ b, contractOf := fun _ => 0 }

def cChecked : Nat → CEntry := fun _ => cOld
def cMain : Nat → CEntry := fun i => if i = 1 then cNew else cOld

theorem stale_refs_counterexample :
    -- the engine's guard over the STALE cache (the old body called nothing) holds for symbol 0 ...
    (∀ d, staleCache (fun _ _ => False) 0 d → (cMain d).face = (cChecked d).face) ∧
    -- ... although the TRUE dependency guard of its new body fails at the new callee `1`,
    ¬ (∀ d, cX.refsOf cEdited.body d → (cMain d).face = (cChecked d).face) ∧
    -- and the RE-EXTRACTED cache contains the new edge, so the engine's guard fails as well.
    ¬ (∀ d, reextractCache cX (fun _ _ => False) cWrites 0 d → (cMain d).face = (cChecked d).face) := by
  have hFace : (cMain 1).face ≠ (cChecked 1).face := by
    intro h
    have hc := congrArg Face.contract h
    simp [cMain, cChecked, Entry.face, cNew, cOld] at hc
  refine ⟨fun _ h => False.elim h, ?_, ?_⟩
  · intro h
    exact hFace (h 1 (by simp [cX, cEdited, cOld]))
  · intro h
    exact hFace (h 1 (by simp [reextractCache, cWrites, cX, cEdited, cOld]))

end SACE.Extract
