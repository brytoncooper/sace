/-!
# SACE.Authoring — Unbounded Proofs for the Authoring Lifecycle and Sandboxed `run_tests`

Matches `models/authoring.qnt` (exhaustive TLC on 2 agents / 3 symbol slots / 3 container slots /
1 package / 1 sandbox). The theorems here hold for ALL symbol, container, path, name and package
types, ALL snapshots, ALL staged write sets, ALL snapshot-id types and ALL sandbox budgets.
Lean 4 core only (no Mathlib), zero `sorry`, standard axioms only.

A snapshot maps every symbol slot to a record (`live`, `ctr`, `name`, the external packages its
body `needs`) and every container slot to a record (`live`, `path`, `imports`, `members`).
`members` is NOT covered by the container's version: Phase 2 rebuilds it commutatively against
HEAD (`mergeMembers`), so `commit` never reads the transaction's base.

1. `concurrent_creates_same_container_preserve_both` — two transactions creating `s1 ≠ s2` in the
   same container both land, in either order, with `C.members` exactly the live member set.
2. `phase2_authoring_preserves_well_formed` — the Phase 2 HEAD guards (live container, empty
   delete, unique path, unique scope) plus the commutative merge preserve
   `NoGhostContainers ∧ MembersExact ∧ UniquePaths ∧ UniqueScopes`.
3. `import_staleness_guard_preserves_soundness` — Phase 1 import check + the two-sided Phase 2
   staleness guard keep every live symbol's required packages in its container's imports.
4. `counter_witness_overwrite_members_drops_sibling` — copying `members` from `tx.base` drops a
   concurrently created sibling (the real merge keeps it).
5. `counter_witness_missing_import_guard_unsound` — without the staleness guard a symbol whose
   Phase 1 passed lands after its package was removed.
6. `test_sandbox_overlay_equiv` — projecting a tx's staged write log entry by entry into a scratch
   copy of its base yields exactly the overlay that Phase 1 validates and `commit` lands.
7. `test_sandbox_pin_gc_safe_and_cleanup` — on every reachable state `gc_sweep` never reclaims an
   active run's pinned snapshot, completion/failure/error/timeout releases the pin and the scratch
   sandbox (`leakedPins = 0`, `leakedSandboxes = 0`), active sandboxes stay within budget, and no
   `run_tests` step changes the repository state.
-/

namespace SACE.Authoring

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-! ## Snapshots, staged writes and the commutative commit -/

section Model

variable {S C P N K : Type}

/-- A symbol record: liveness, its container, its scope name, the external packages its body
    requires (auto-extracted at staging). -/
structure SymRec (C N K : Type) where
  live : Bool
  ctr : C
  name : N
  needs : K → Prop

/-- A container record: liveness, path, external imports, and the (unversioned) member set. -/
structure CtrRec (S P K : Type) where
  live : Bool
  path : P
  imports : K → Prop
  members : S → Prop

structure Snap (S C P N K : Type) where
  syms : S → SymRec C N K
  ctrs : C → CtrRec S P K

/-- Commutative members merge: drop every written symbol, add the written ones now live in `c`. -/
def mergeMembers (m : S → Prop) (c : C) (ws : S → Option (SymRec C N K)) : S → Prop :=
  fun x =>
    match ws x with
    | some r => r.live = true ∧ r.ctr = c
    | none => m x

/-- Overlay staged writes on `s`; container members are merged from `mb`. The `members` field of a
    staged container record is ignored. -/
def applyW (s : Snap S C P N K) (ws : S → Option (SymRec C N K))
    (wc : C → Option (CtrRec S P K)) (mb : Snap S C P N K) : Snap S C P N K where
  syms x := (ws x).getD (s.syms x)
  ctrs c := { ((wc c).getD (s.ctrs c)) with members := mergeMembers (mb.ctrs c).members c ws }

/-- The real Phase 2 commit: overlay on HEAD, members merged against HEAD. -/
def commit (main : Snap S C P N K) (ws : S → Option (SymRec C N K))
    (wc : C → Option (CtrRec S P K)) : Snap S C P N K :=
  applyW main ws wc main

/-- The buggy commit: overlay on HEAD but members copied from (and merged on) `tx.base`.
    (`models/authoring.qnt` applies the bug only to containers whose membership the tx changes;
    the counter-witness below changes exactly that container.) -/
def naiveCommit (main base : Snap S C P N K) (ws : S → Option (SymRec C N K))
    (wc : C → Option (CtrRec S P K)) : Snap S C P N K :=
  applyW main ws wc base

theorem applyW_syms (s : Snap S C P N K) ws wc mb (x : S) :
    (applyW s ws wc mb).syms x = (ws x).getD (s.syms x) := rfl

theorem applyW_live (s : Snap S C P N K) ws wc mb (c : C) :
    ((applyW s ws wc mb).ctrs c).live = ((wc c).getD (s.ctrs c)).live := rfl

theorem applyW_path (s : Snap S C P N K) ws wc mb (c : C) :
    ((applyW s ws wc mb).ctrs c).path = ((wc c).getD (s.ctrs c)).path := rfl

theorem applyW_imports (s : Snap S C P N K) ws wc mb (c : C) :
    ((applyW s ws wc mb).ctrs c).imports = ((wc c).getD (s.ctrs c)).imports := rfl

theorem applyW_members (s : Snap S C P N K) ws wc mb (c : C) :
    ((applyW s ws wc mb).ctrs c).members = mergeMembers (mb.ctrs c).members c ws := rfl

/-! ## Well-formedness -/

/-- Symbol `x` is live in container `c`. -/
def LiveIn (s : Snap S C P N K) (x : S) (c : C) : Prop :=
  (s.syms x).live = true ∧ (s.syms x).ctr = c

/-- Invariant 1: every live symbol resides in a live container. -/
def NoGhostContainers (s : Snap S C P N K) : Prop :=
  ∀ x, (s.syms x).live = true → (s.ctrs (s.syms x).ctr).live = true

/-- Invariant 2: `C.members` is exactly the set of live symbols in `C` (stated for every container
    slot; with `NoGhostContainers` a dead container has no members). -/
def MembersExact (s : Snap S C P N K) : Prop :=
  ∀ c x, (s.ctrs c).members x ↔ LiveIn s x c

/-- Invariant 3a: live containers have distinct paths. -/
def UniquePaths (s : Snap S C P N K) : Prop :=
  ∀ c d, c ≠ d → (s.ctrs c).live = true → (s.ctrs d).live = true → (s.ctrs c).path ≠ (s.ctrs d).path

/-- Invariant 3b: live symbols in the same container have distinct scope names. -/
def UniqueScopes (s : Snap S C P N K) : Prop :=
  ∀ x y, x ≠ y → (s.syms x).live = true → (s.syms y).live = true →
    (s.syms x).ctr = (s.syms y).ctr → (s.syms x).name ≠ (s.syms y).name

/-- Invariant 4: every package a live symbol requires is imported by its container. -/
def ImportsSound (s : Snap S C P N K) : Prop :=
  ∀ x k, (s.syms x).live = true → (s.syms x).needs k → (s.ctrs (s.syms x).ctr).imports k

def WellFormed (s : Snap S C P N K) : Prop :=
  NoGhostContainers s ∧ MembersExact s ∧ UniquePaths s ∧ UniqueScopes s

/-! ## The commutative members merge -/

/-- The real commit keeps `members` exact for ANY staged writes, with no guard at all: it is a
    function of HEAD and the writes only. -/
theorem commit_preserves_membersExact (main : Snap S C P N K) ws wc
    (hm : MembersExact main) : MembersExact (commit main ws wc) := by
  intro c x
  unfold commit LiveIn
  rw [applyW_members, applyW_syms]
  unfold mergeMembers
  cases h : ws x with
  | none => simp only [Option.getD_none]; exact hm c x
  | some r => simp only [Option.getD_some]

/-- Staged writes to disjoint symbol sets with no container `members` field: the two commits
    commute on every container's member set. -/
theorem commit_members_comm (main : Snap S C P N K) ws1 ws2 wc1 wc2
    (hdisj : ∀ x, ws1 x = none ∨ ws2 x = none) (c : C) (x : S) :
    ((commit (commit main ws1 wc1) ws2 wc2).ctrs c).members x ↔
      ((commit (commit main ws2 wc2) ws1 wc1).ctrs c).members x := by
  unfold commit
  simp only [applyW_members, mergeMembers]
  cases h1 : ws1 x with
  | none =>
    cases h2 : ws2 x with
    | none => exact Iff.rfl
    | some r => exact Iff.rfl
  | some r =>
    cases h2 : ws2 x with
    | none => exact Iff.rfl
    | some r' =>
      cases hdisj x with
      | inl h => rw [h1] at h; cases h
      | inr h => rw [h2] at h; cases h

/-- **Theorem 1.** tx1 creates `s1` in `c`, tx2 creates `s2 ≠ s1` in `c` with a distinct scope
    name; their symbol write sets are disjoint (an overlapping write is a write-write conflict on
    the symbol's version). tx2's base may predate tx1's commit: `commit` never reads a base. In
    either landing order both are members of `c`, `c.members` equals the exact live member set,
    the two orders give the same member set, and the scope names stay distinct. -/
theorem concurrent_creates_same_container_preserve_both
    (main0 : Snap S C P N K) (c : C) (s1 s2 : S) (r1 r2 : SymRec C N K)
    (ws1 ws2 : S → Option (SymRec C N K)) (wc1 wc2 : C → Option (CtrRec S P K))
    (hw1 : ws1 s1 = some r1) (hw2 : ws2 s2 = some r2)
    (hdisj : ∀ x, ws1 x = none ∨ ws2 x = none)
    (hl1 : r1.live = true) (hc1 : r1.ctr = c) (hl2 : r2.live = true) (hc2 : r2.ctr = c)
    (hname : r1.name ≠ r2.name)
    (hexact : MembersExact main0) :
    let m12 := commit (commit main0 ws1 wc1) ws2 wc2
    let m21 := commit (commit main0 ws2 wc2) ws1 wc1
    (m12.ctrs c).members s1 ∧ (m12.ctrs c).members s2 ∧
    (m21.ctrs c).members s1 ∧ (m21.ctrs c).members s2 ∧
    (∀ x, (m12.ctrs c).members x ↔ LiveIn m12 x c) ∧
    (∀ x, (m21.ctrs c).members x ↔ LiveIn m21 x c) ∧
    (∀ x, (m12.ctrs c).members x ↔ (m21.ctrs c).members x) ∧
    (m12.syms s1).name ≠ (m12.syms s2).name := by
  intro m12 m21
  have h21 : ws2 s1 = none := by
    cases hdisj s1 with
    | inl h => rw [hw1] at h; cases h
    | inr h => exact h
  have h12 : ws1 s2 = none := by
    cases hdisj s2 with
    | inl h => exact h
    | inr h => rw [hw2] at h; cases h
  have e12 : MembersExact m12 :=
    commit_preserves_membersExact _ _ _ (commit_preserves_membersExact _ _ _ hexact)
  have e21 : MembersExact m21 :=
    commit_preserves_membersExact _ _ _ (commit_preserves_membersExact _ _ _ hexact)
  have hs1 : m12.syms s1 = r1 := by
    simp only [m12, commit, applyW_syms, h21, hw1, Option.getD_none, Option.getD_some]
  have hs2 : m12.syms s2 = r2 := by
    simp only [m12, commit, applyW_syms, hw2, Option.getD_some]
  have ht1 : m21.syms s1 = r1 := by
    simp only [m21, commit, applyW_syms, hw1, Option.getD_some]
  have ht2 : m21.syms s2 = r2 := by
    simp only [m21, commit, applyW_syms, h12, hw2, Option.getD_none, Option.getD_some]
  refine ⟨?_, ?_, ?_, ?_, e12 c, e21 c, commit_members_comm main0 ws1 ws2 wc1 wc2 hdisj c, ?_⟩
  · exact (e12 c s1).mpr ⟨by rw [hs1]; exact hl1, by rw [hs1]; exact hc1⟩
  · exact (e12 c s2).mpr ⟨by rw [hs2]; exact hl2, by rw [hs2]; exact hc2⟩
  · exact (e21 c s1).mpr ⟨by rw [ht1]; exact hl1, by rw [ht1]; exact hc1⟩
  · exact (e21 c s2).mpr ⟨by rw [ht2]; exact hl2, by rw [ht2]; exact hc2⟩
  · rw [hs1, hs2]; exact hname

/-! ## 2. Phase 2 structural guards -/

/-- The Phase 2 HEAD guards, evaluated on `after = commit main ws wc` (HEAD plus the overlay). -/
structure Phase2Guards (main : Snap S C P N K) (ws : S → Option (SymRec C N K))
    (wc : C → Option (CtrRec S P K)) : Prop where
  /-- live-container guard: a written live symbol's container is live after the overlay. -/
  liveCtr : ∀ x r, ws x = some r → r.live = true → ((commit main ws wc).ctrs r.ctr).live = true
  /-- non-empty delete guard: a deleted container holds no live symbol on HEAD-after-overlay. -/
  deleteEmpty : ∀ c r, wc c = some r → r.live = false → ∀ x, ¬ LiveIn (commit main ws wc) x c
  /-- path guard: a written live container's path is not used by any other live container. -/
  uniquePath : ∀ c r, wc c = some r → r.live = true → ∀ d, d ≠ c →
    ((commit main ws wc).ctrs d).live = true → ((commit main ws wc).ctrs d).path ≠ r.path
  /-- scope guard: a written live symbol's name is free in its container. -/
  uniqueScope : ∀ x r, ws x = some r → r.live = true → ∀ y, y ≠ x →
    LiveIn (commit main ws wc) y r.ctr → ((commit main ws wc).syms y).name ≠ r.name

theorem bool_false_of_ne_true {b : Bool} (h : b ≠ true) : b = false := by
  cases b with
  | false => rfl
  | true => exact absurd rfl h

/-- **Theorem 2.** Under the Phase 2 guards, committing preserves
    `NoGhostContainers ∧ MembersExact ∧ UniquePaths ∧ UniqueScopes`. -/
theorem phase2_authoring_preserves_well_formed [DecidableEq S] [DecidableEq C]
    (main : Snap S C P N K) (ws : S → Option (SymRec C N K)) (wc : C → Option (CtrRec S P K))
    (hwf : WellFormed main) (g : Phase2Guards main ws wc) :
    WellFormed (commit main ws wc) := by
  obtain ⟨hghost, hmem, hpath, hscope⟩ := hwf
  refine ⟨?_, commit_preserves_membersExact main ws wc hmem, ?_, ?_⟩
  · -- no ghost containers
    intro x hx
    cases hwx : ws x with
    | some r =>
      have hs : (commit main ws wc).syms x = r := by
        simp only [commit, applyW_syms, hwx, Option.getD_some]
      rw [hs] at hx ⊢
      exact g.liveCtr x r hwx hx
    | none =>
      have hs : (commit main ws wc).syms x = main.syms x := by
        simp only [commit, applyW_syms, hwx, Option.getD_none]
      rw [hs] at hx ⊢
      have hlive := hghost x hx
      cases hwc : wc (main.syms x).ctr with
      | none =>
        simp only [commit, applyW_live, hwc, Option.getD_none]
        exact hlive
      | some rc =>
        simp only [commit, applyW_live, hwc, Option.getD_some]
        cases hrl : rc.live with
        | true => rfl
        | false =>
          exact absurd ⟨by rw [hs]; exact hx, by rw [hs]⟩
            (g.deleteEmpty _ rc hwc hrl x)
  · -- unique paths
    intro c d hcd hc hd
    cases hwc : wc c with
    | some rc =>
      have hpc : ((commit main ws wc).ctrs c).path = rc.path := by
        simp only [commit, applyW_path, hwc, Option.getD_some]
      have hlc : rc.live = true := by
        have := hc; simp only [commit, applyW_live, hwc, Option.getD_some] at this; exact this
      rw [hpc]
      exact fun h => g.uniquePath c rc hwc hlc d (fun e => hcd e.symm) hd h.symm
    | none =>
      cases hwd : wc d with
      | some rd =>
        have hpd : ((commit main ws wc).ctrs d).path = rd.path := by
          simp only [commit, applyW_path, hwd, Option.getD_some]
        have hld : rd.live = true := by
          have := hd; simp only [commit, applyW_live, hwd, Option.getD_some] at this; exact this
        rw [hpd]
        exact g.uniquePath d rd hwd hld c hcd hc
      | none =>
        simp only [commit, applyW_live, applyW_path, hwc, hwd, Option.getD_none] at hc hd ⊢
        exact hpath c d hcd hc hd
  · -- unique scopes
    intro x y hxy hx hy hctr
    cases hwx : ws x with
    | some rx =>
      have hsx : (commit main ws wc).syms x = rx := by
        simp only [commit, applyW_syms, hwx, Option.getD_some]
      rw [hsx] at hx hctr ⊢
      exact fun h => g.uniqueScope x rx hwx hx y (fun e => hxy e.symm) ⟨hy, hctr.symm⟩ h.symm
    | none =>
      cases hwy : ws y with
      | some ry =>
        have hsy : (commit main ws wc).syms y = ry := by
          simp only [commit, applyW_syms, hwy, Option.getD_some]
        rw [hsy] at hy hctr ⊢
        exact g.uniqueScope y ry hwy hy x hxy ⟨hx, hctr⟩
      | none =>
        simp only [commit, applyW_syms, hwx, hwy, Option.getD_none] at hx hy hctr ⊢
        exact hscope x y hxy hx hy hctr

/-! ## 3. Import staleness -/

/-- **Theorem 3.** Phase 1 validated the imports on `checked + writes`, and Phase 2 retries
    (does not commit) unless
    * (out) every written live symbol whose container is not rewritten sees the same container
      imports on HEAD as on `checked`, and
    * (in) every symbol live on HEAD in a rewritten container, and not itself written, is
      unchanged since `checked` (no concurrent create / move-in / edit).
    Then every live symbol's required packages are imported by its container after the commit. -/
theorem import_staleness_guard_preserves_soundness
    (main checked : Snap S C P N K) (ws : S → Option (SymRec C N K))
    (wc : C → Option (CtrRec S P K))
    (hmain : ImportsSound main)
    (hphase1 : ImportsSound (applyW checked ws wc checked))
    (hout : ∀ x r, ws x = some r → r.live = true → wc r.ctr = none →
      ∀ k, (main.ctrs r.ctr).imports k ↔ (checked.ctrs r.ctr).imports k)
    (hin : ∀ c rc, wc c = some rc → ∀ x, ws x = none → LiveIn main x c →
      main.syms x = checked.syms x) :
    ImportsSound (commit main ws wc) := by
  intro x k hx hk
  cases hwx : ws x with
  | some r =>
    have hs : (commit main ws wc).syms x = r := by
      simp only [commit, applyW_syms, hwx, Option.getD_some]
    have hsc : (applyW checked ws wc checked).syms x = r := by
      simp only [applyW_syms, hwx, Option.getD_some]
    rw [hs] at hx hk ⊢
    have h1 := hphase1 x k (by rw [hsc]; exact hx) (by rw [hsc]; exact hk)
    rw [hsc] at h1
    cases hwc : wc r.ctr with
    | some rc =>
      simp only [applyW_imports, hwc, Option.getD_some] at h1
      simp only [commit, applyW_imports, hwc, Option.getD_some]
      exact h1
    | none =>
      simp only [applyW_imports, hwc, Option.getD_none] at h1
      simp only [commit, applyW_imports, hwc, Option.getD_none]
      exact (hout x r hwx hx hwc k).mpr h1
  | none =>
    have hs : (commit main ws wc).syms x = main.syms x := by
      simp only [commit, applyW_syms, hwx, Option.getD_none]
    rw [hs] at hx hk ⊢
    cases hwc : wc (main.syms x).ctr with
    | none =>
      simp only [commit, applyW_imports, hwc, Option.getD_none]
      exact hmain x k hx hk
    | some rc =>
      have heq := hin _ rc hwc x hwx ⟨hx, rfl⟩
      have hsc : (applyW checked ws wc checked).syms x = main.syms x := by
        simp only [applyW_syms, hwx, Option.getD_none]; exact heq.symm
      have h1 := hphase1 x k (by rw [hsc]; exact hx) (by rw [hsc]; exact hk)
      rw [hsc] at h1
      simp only [applyW_imports, hwc, Option.getD_some] at h1
      simp only [commit, applyW_imports, hwc, Option.getD_some]
      exact h1

end Model

/-! ## 4–5. Counter-witnesses (concrete: every slot type is `Nat`, package `0`) -/

section Witness

abbrev NSnap := Snap Nat Nat Nat Nat Nat

/-- Container `0` is live at path `0`, imports package `0`, and has no members; no symbol is live. -/
def w0 : NSnap where
  syms _ := { live := false, ctr := 0, name := 0, needs := fun _ => False }
  ctrs c := { live := decide (c = 0), path := c, imports := fun k => k = 0, members := fun _ => False }

/-- A transaction creating symbol `x` (scope name `x`) in container `0`, requiring package `p`. -/
def createIn0 (x : Nat) (needs : Nat → Prop) : Nat → Option (SymRec Nat Nat Nat) :=
  fun y => if y = x then some { live := true, ctr := 0, name := x, needs := needs } else none

def noCtrWrites : Nat → Option (CtrRec Nat Nat Nat) := fun _ => none
def noSymWrites : Nat → Option (SymRec Nat Nat Nat) := fun _ => none

/-- **Theorem 4.** tx1 creates symbol `1` in container `0` and lands; tx2, based on the snapshot
    BEFORE tx1, creates symbol `2` there. The buggy commit copies `members` from tx2's base: symbol
    `1` is live in container `0` but no longer a member, so `MembersExact` fails. The real
    commutative commit keeps both. -/
theorem counter_witness_overwrite_members_drops_sibling :
    let main1 := commit w0 (createIn0 1 (fun _ => False)) noCtrWrites
    let bad := naiveCommit main1 w0 (createIn0 2 (fun _ => False)) noCtrWrites
    let good := commit main1 (createIn0 2 (fun _ => False)) noCtrWrites
    LiveIn bad 1 0 ∧ ¬ (bad.ctrs 0).members 1 ∧ ¬ MembersExact bad ∧
    (good.ctrs 0).members 1 ∧ (good.ctrs 0).members 2 := by
  intro main1 bad good
  have hlive : LiveIn bad 1 0 := by
    simp [bad, main1, naiveCommit, commit, LiveIn, applyW_syms, createIn0]
  have hnot : ¬ (bad.ctrs 0).members 1 := by
    simp [bad, naiveCommit, applyW_members, mergeMembers, createIn0, w0]
  refine ⟨hlive, hnot, fun h => hnot ((h 0 1).mpr hlive), ?_, ?_⟩
  · simp [good, main1, commit, applyW_members, mergeMembers, createIn0]
  · simp [good, commit, applyW_members, mergeMembers, createIn0]

/-- **Theorem 5.** tx A creates symbol `1` in container `0` needing package `0`; its Phase 1 on
    `checked = w0` passes. Concurrently tx B removes package `0` from container `0` and lands.
    Skipping the staleness guard lands A: symbol `1` is live, needs `0`, and its container no longer
    imports it. The (out) staleness guard would have fired (the imports changed since Phase 1). -/
theorem counter_witness_missing_import_guard_unsound :
    let wsA := createIn0 1 (fun k => k = 0)
    let wcB : Nat → Option (CtrRec Nat Nat Nat) := fun c =>
      if c = 0 then some { w0.ctrs 0 with imports := fun _ => False } else none
    let main1 := commit w0 noSymWrites wcB
    ImportsSound w0 ∧ ImportsSound (applyW w0 wsA noCtrWrites w0) ∧ ImportsSound main1 ∧
    ¬ ImportsSound (commit main1 wsA noCtrWrites) ∧
    ¬ (∀ k, (main1.ctrs 0).imports k ↔ (w0.ctrs 0).imports k) := by
  intro wsA wcB main1
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · intro x k hx _
    simp [w0] at hx
  · intro x k hx hk
    by_cases h : x = 1
    · subst h
      simp [wsA, createIn0, applyW_syms, applyW_imports, noCtrWrites, w0] at hk ⊢
      exact hk
    · simp [wsA, createIn0, applyW_syms, h, w0] at hx
  · intro x k hx _
    simp [main1, commit, applyW_syms, noSymWrites, w0] at hx
  · intro h
    have := h 1 0 (by simp [main1, wsA, commit, applyW_syms, createIn0])
      (by simp [main1, wsA, commit, applyW_syms, createIn0])
    simp [main1, wsA, wcB, commit, applyW_syms, applyW_imports, createIn0, noCtrWrites] at this
  · intro h
    have := (h 0).mpr (by simp [w0])
    simp [main1, wcB, commit, applyW_imports] at this

end Witness

/-! ## 6. `run_tests(tx)` sandbox projection -/

section Sandbox

variable {S C P N K : Type} [DecidableEq S] [DecidableEq C]

/-- One entry of a transaction's staged write log, in staging order (later entries win). -/
inductive StagedWrite (S C P N K : Type) where
  | sym (x : S) (r : SymRec C N K)
  | ctr (c : C) (r : CtrRec S P K)

/-- The staged symbol map the commit engine keeps for a log. -/
def logWs : List (StagedWrite S C P N K) → (S → Option (SymRec C N K)) → S → Option (SymRec C N K)
  | [], m => m
  | .sym x r :: l, m => logWs l (upd m x (some r))
  | .ctr _ _ :: l, m => logWs l m

/-- The staged container map the commit engine keeps for a log. -/
def logWc : List (StagedWrite S C P N K) → (C → Option (CtrRec S P K)) → C → Option (CtrRec S P K)
  | [], m => m
  | .sym _ _ :: l, m => logWc l m
  | .ctr c r :: l, m => logWc l (upd m c (some r))

def stagedWs (log : List (StagedWrite S C P N K)) : S → Option (SymRec C N K) := logWs log (fun _ => none)
def stagedWc (log : List (StagedWrite S C P N K)) : C → Option (CtrRec S P K) := logWc log (fun _ => none)

/-- Write one staged entry into the scratch sandbox: a symbol file is replaced and its container
    membership moved; a container file's header (live / path / imports) is replaced, its member
    listing kept. -/
def projectStep (d : Snap S C P N K) : StagedWrite S C P N K → Snap S C P N K
  | .sym x r =>
    { syms := upd d.syms x r
      ctrs := fun c => { d.ctrs c with
        members := fun y => if y = x then (r.live = true ∧ r.ctr = c) else (d.ctrs c).members y } }
  | .ctr c r =>
    { syms := d.syms
      ctrs := upd d.ctrs c { r with members := (d.ctrs c).members } }

/-- `run_tests(tx)`: copy the pinned base into the scratch dir, then replay the staged log. -/
def project (d : Snap S C P N K) : List (StagedWrite S C P N K) → Snap S C P N K
  | [] => d
  | w :: l => project (projectStep d w) l

/-- Two snapshots agree on every symbol record, every container header, and every member set. -/
def SnapEq (s t : Snap S C P N K) : Prop :=
  (∀ x, s.syms x = t.syms x) ∧
  (∀ c, (s.ctrs c).live = (t.ctrs c).live ∧ (s.ctrs c).path = (t.ctrs c).path ∧
        (s.ctrs c).imports = (t.ctrs c).imports) ∧
  (∀ c x, (s.ctrs c).members x ↔ (t.ctrs c).members x)

theorem projectStep_rel (base d : Snap S C P N K) (ws : S → Option (SymRec C N K))
    (wc : C → Option (CtrRec S P K)) (h : SnapEq d (applyW base ws wc base))
    (w : StagedWrite S C P N K) :
    SnapEq (projectStep d w) (applyW base (logWs [w] ws) (logWc [w] wc) base) := by
  obtain ⟨hs, hc, hm⟩ := h
  cases w with
  | sym x r =>
    refine ⟨?_, ?_, ?_⟩
    · intro y
      by_cases hy : y = x
      · subst hy; simp [projectStep, logWs, applyW_syms, upd]
      · simp only [projectStep, logWs, applyW_syms, upd, hy, ite_false]
        exact hs y
    · intro c
      simp only [projectStep, logWs, logWc]
      exact hc c
    · intro c y
      by_cases hy : y = x
      · subst hy; simp [projectStep, logWs, applyW_members, mergeMembers, upd]
      · simp only [projectStep, logWs, applyW_members, mergeMembers, upd, hy, ite_false]
        have := hm c y
        rw [applyW_members] at this
        exact this
  | ctr c r =>
    refine ⟨?_, ?_, ?_⟩
    · intro y
      simp only [projectStep, logWs]
      exact hs y
    · intro c'
      by_cases hc' : c' = c
      · subst hc'; simp [projectStep, logWc, applyW_live, applyW_path, applyW_imports, upd]
      · simp only [projectStep, logWc, applyW_live, applyW_path, applyW_imports, upd, hc', ite_false]
        exact hc c'
    · intro c' y
      by_cases hc' : c' = c
      · subst hc'
        simp only [projectStep, logWs, logWc, upd, ite_true]
        exact hm c' y
      · simp only [projectStep, logWs, logWc, upd, hc', ite_false]
        exact hm c' y

theorem project_rel (base : Snap S C P N K) :
    ∀ (log : List (StagedWrite S C P N K)) (d : Snap S C P N K) (ws : S → Option (SymRec C N K))
      (wc : C → Option (CtrRec S P K)), SnapEq d (applyW base ws wc base) →
      SnapEq (project d log) (applyW base (logWs log ws) (logWc log wc) base)
  | [], d, ws, wc, h => h
  | w :: l, d, ws, wc, h => by
    have h1 := projectStep_rel base d ws wc h w
    have h2 := project_rel base l (projectStep d w) (logWs [w] ws) (logWc [w] wc) h1
    cases w <;> exact h2

omit [DecidableEq S] [DecidableEq C] in
theorem snapEq_base (base : Snap S C P N K) :
    SnapEq base (applyW base (fun _ => none) (fun _ => none) base) :=
  ⟨fun _ => rfl, fun _ => ⟨rfl, rfl, rfl⟩, fun _ _ => Iff.rfl⟩

/-- **Theorem 6.** The sandbox `run_tests(tx)` projects (the tx's pinned base, then its staged
    log replayed entry by entry) is exactly `apply_overlay(base, tx)`: the overlay Phase 1
    validates on `checked = base` and the snapshot `commit(tx)` lands when no other commit
    intervened. -/
theorem test_sandbox_overlay_equiv (base : Snap S C P N K) (log : List (StagedWrite S C P N K)) :
    SnapEq (project base log) (applyW base (stagedWs log) (stagedWc log) base) ∧
    SnapEq (project base log) (commit base (stagedWs log) (stagedWc log)) :=
  ⟨project_rel base log base _ _ (snapEq_base base), project_rel base log base _ _ (snapEq_base base)⟩

end Sandbox

/-! ## 7. GC pins, RAII cleanup, budget, repository isolation -/

section Gc

variable {I R : Type} [DecidableEq I]

/-- Snapshot store + `run_tests` bookkeeping. `runs` lists the source snapshot of every active
    run (one entry per sandbox); `pinCount` is the GC pin multiset; `repo` is the repository
    state (HEAD, SQLite store, working tree) that tests must never touch. -/
structure TestState (I R : Type) where
  head : I
  retained : I → Prop
  txBase : I → Prop
  pinCount : I → Nat
  runs : List I
  sandboxes : Nat
  repo : R

inductive Outcome where
  | completed | failed | errored | timedOut

/-- `gc_sweep`: keep only HEAD, open tx bases, and pinned snapshots. -/
def gcSweep (st : TestState I R) : TestState I R :=
  { st with retained := fun j => st.retained j ∧ (j = st.head ∨ st.txBase j ∨ 0 < st.pinCount j) }

/-- `run_tests` start: pin the source, create the scratch sandbox. -/
def testBegin (st : TestState I R) (j : I) : TestState I R :=
  { st with runs := j :: st.runs, pinCount := upd st.pinCount j (st.pinCount j + 1),
            sandboxes := st.sandboxes + 1 }

/-- RAII drop for EVERY outcome: kill, remove the scratch sandbox, release the pin. -/
def testEnd (st : TestState I R) (j : I) (_o : Outcome) : TestState I R :=
  { st with runs := st.runs.erase j, pinCount := upd st.pinCount j (st.pinCount j - 1),
            sandboxes := st.sandboxes - 1 }

/-- Everything that can happen, interleaved arbitrarily: commits (which change the repo),
    transactions opening / closing (tx-base roots change arbitrarily), GC, test start, test end. -/
inductive Step (maxSb : Nat) : TestState I R → TestState I R → Prop where
  | commit (st : TestState I R) (h : I) (r : R) :
      Step maxSb st { st with head := h, retained := fun j => st.retained j ∨ j = h, repo := r }
  | txRoots (st : TestState I R) (b : I → Prop) : Step maxSb st { st with txBase := b }
  | gc (st : TestState I R) : Step maxSb st (gcSweep st)
  | begin (st : TestState I R) (j : I) :
      st.retained j → st.sandboxes < maxSb → Step maxSb st (testBegin st j)
  | finish (st : TestState I R) (j : I) (o : Outcome) :
      j ∈ st.runs → Step maxSb st (testEnd st j o)

def initState (h : I) (r : R) : TestState I R :=
  { head := h, retained := fun j => j = h, txBase := fun _ => False, pinCount := fun _ => 0,
    runs := [], sandboxes := 0, repo := r }

inductive Reachable (maxSb : Nat) (h0 : I) (r0 : R) : TestState I R → Prop where
  | init : Reachable maxSb h0 r0 (initState h0 r0)
  | step {st st' : TestState I R} : Reachable maxSb h0 r0 st → Step maxSb st st' →
      Reachable maxSb h0 r0 st'

def leakedPins (st : TestState I R) (j : I) : Nat := st.pinCount j - st.runs.count j
def leakedSandboxes (st : TestState I R) : Nat := st.sandboxes - st.runs.length

/-- Pins are exactly the active runs, one sandbox per run, within budget, every active source
    snapshot retained. -/
def Inv (maxSb : Nat) (st : TestState I R) : Prop :=
  (∀ j, st.pinCount j = st.runs.count j) ∧ st.sandboxes = st.runs.length ∧
  st.sandboxes ≤ maxSb ∧ (∀ j, j ∈ st.runs → st.retained j)

theorem inv_init (maxSb : Nat) (h : I) (r : R) : Inv maxSb (initState h r) :=
  ⟨fun _ => rfl, rfl, Nat.zero_le _, fun _ hj => nomatch hj⟩

theorem step_preserves_inv {maxSb : Nat} {st st' : TestState I R} (hinv : Inv maxSb st)
    (hs : Step maxSb st st') : Inv maxSb st' := by
  obtain ⟨hpin, hsb, hle, hret⟩ := hinv
  cases hs with
  | commit h r => exact ⟨hpin, hsb, hle, fun j hj => Or.inl (hret j hj)⟩
  | txRoots b => exact ⟨hpin, hsb, hle, hret⟩
  | gc =>
    refine ⟨hpin, hsb, hle, fun j hj => ⟨hret j hj, Or.inr (Or.inr ?_)⟩⟩
    rw [hpin j]
    exact List.count_pos_iff.mpr hj
  | begin j hr hlt =>
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro k
      simp only [testBegin, upd, List.count_cons]
      by_cases hk : k = j
      · subst hk; simp [hpin k]
      · have : (j == k) = false := by simp [Ne.symm hk]
        simp [hk, this, hpin k]
    · simp [testBegin, hsb]
    · exact hlt
    · intro k hk
      simp only [testBegin, List.mem_cons] at hk
      cases hk with
      | inl h => subst h; exact hr
      | inr h => exact hret k h
  | finish j o hj =>
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro k
      simp only [testEnd, upd, List.count_erase]
      by_cases hk : k = j
      · subst hk; simp [hpin k]
      · have : (j == k) = false := by simp [Ne.symm hk]
        simp [hk, this, hpin k]
    · simp only [testEnd]
      rw [List.length_erase_of_mem hj, hsb]
    · simp only [testEnd]
      exact Nat.le_trans (Nat.sub_le _ _) hle
    · intro k hk
      exact hret k (List.mem_of_mem_erase hk)

theorem reachable_inv {maxSb : Nat} {h0 : I} {r0 : R} {st : TestState I R}
    (h : Reachable maxSb h0 r0 st) : Inv maxSb st := by
  induction h with
  | init => exact inv_init maxSb h0 r0
  | step _ hs ih => exact step_preserves_inv ih hs

/-- **Theorem 7.** On every reachable state, for every interleaving of commits, transaction
    roots, GC sweeps and other runs:
    * every active run's source snapshot is retained, and a `gc_sweep` keeps it;
    * no pin or sandbox is leaked, and active sandboxes stay within `maxSb`;
    * ending a run with ANY outcome (completed / failed / errored / timed out) keeps zero leaks,
      and once no run is active there are no pins and no sandboxes at all;
    * a start/end bracket restores the pins, runs and sandbox count exactly;
    * no `run_tests` step (start, end) and no GC sweep changes the repository state. -/
theorem test_sandbox_pin_gc_safe_and_cleanup {maxSb : Nat} {h0 : I} {r0 : R}
    {st : TestState I R} (hr : Reachable maxSb h0 r0 st) :
    (∀ j, j ∈ st.runs → st.retained j ∧ (gcSweep st).retained j) ∧
    (∀ j, leakedPins st j = 0) ∧ leakedSandboxes st = 0 ∧ st.sandboxes ≤ maxSb ∧
    (∀ j o, j ∈ st.runs →
      (∀ k, leakedPins (testEnd st j o) k = 0) ∧ leakedSandboxes (testEnd st j o) = 0 ∧
      ((testEnd st j o).runs = [] → (∀ k, (testEnd st j o).pinCount k = 0) ∧
        (testEnd st j o).sandboxes = 0)) ∧
    (∀ j o, (∀ k, (testEnd (testBegin st j) j o).pinCount k = st.pinCount k) ∧
      (testEnd (testBegin st j) j o).runs = st.runs ∧
      (testEnd (testBegin st j) j o).sandboxes = st.sandboxes) ∧
    (∀ j o, (testBegin st j).repo = st.repo ∧ (testEnd st j o).repo = st.repo ∧
      (gcSweep st).repo = st.repo) := by
  have hinv := reachable_inv hr
  obtain ⟨hpin, hsb, hle, hret⟩ := hinv
  refine ⟨?_, ?_, ?_, hle, ?_, ?_, fun _ _ => ⟨rfl, rfl, rfl⟩⟩
  · intro j hj
    refine ⟨hret j hj, hret j hj, Or.inr (Or.inr ?_)⟩
    rw [hpin j]
    exact List.count_pos_iff.mpr hj
  · intro j; simp [leakedPins, hpin j]
  · simp [leakedSandboxes, hsb]
  · intro j o hj
    have hinv' := step_preserves_inv ⟨hpin, hsb, hle, hret⟩ (Step.finish (R := R) st j o hj)
    obtain ⟨hpin', hsb', _, _⟩ := hinv'
    refine ⟨fun k => by simp [leakedPins, hpin' k], by simp [leakedSandboxes, hsb'], ?_⟩
    intro hnil
    refine ⟨fun k => by rw [hpin' k, hnil]; rfl, by rw [hsb', hnil]; rfl⟩
  · intro j o
    refine ⟨?_, ?_, ?_⟩
    · intro k
      by_cases hk : k = j
      · subst hk; simp [testEnd, testBegin, upd]
      · simp [testEnd, testBegin, upd, hk]
    · simp [testEnd, testBegin]
    · simp [testEnd, testBegin]

end Gc

end SACE.Authoring
