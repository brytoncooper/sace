/-!
# SACE.GitProvenance — Export → GitHub Merge → Re-Import Provenance Continuity (issue #56)

Unbounded proofs matching `models/git_provenance.qnt`, for ARBITRARY commit DAGs,
ARBITRARY symbol / hash types and ARBITRARY commits.

Protocol:
* `export_git` records an export receipt `sym ↦ (version_hash, P_exp)`.
* GitHub merges the PR (squash / rebase / merge commit — only the resulting tree matters).
* `sync_from_git` re-imports the GitHub tree onto the tracking ref `origin-main`:
  a symbol whose re-imported `version_hash` equals its receipt hash gets the receipt
  provenance back; any receipt miss mints the fresh sync commit `C_sync` (fail-closed).
* `MergeEngine` causally merges `main ⊔ origin-main`, per symbol, atomically.

Main theorems:
1. `unchanged_export_reimport_no_false_conflict` — Case A: unchanged on GitHub and
   `P_exp ≺ P_local2` ⇒ the merge takes local `v2`, no false self-conflict.
2. `reviewer_edit_fails_closed` — Case B: reviewer edit (`h_rev ≠ h1`, `h_rev ≠ h2`) ⇒
   re-import mints fresh incomparable provenance, the symbol merge is a `SymbolConflict`
   and the whole (atomic) merge is rejected, leaving the reviewer's code on `origin-main`.
3. `tracking_ref_preserves_orthogonal_local_edits` — Case C: syncing onto the tracking ref
   never touches `main`, and every successful causal merge keeps every local edit made
   after the export on symbols the reviewer did not touch.
4. `direct_sync_clobbers_local_edit` — the planted Quint bug, proved: syncing straight onto
   diverged `main` loses the local edit.
-/

namespace SACE.GitProvenance

abbrev CommitId := Nat

/-- An arbitrary commit DAG, given by its (reflexive) ancestry relation:
    `anc b a = true` iff `a` is an ancestor of (or equal to) `b`. -/
structure Dag where
  anc : CommitId → CommitId → Bool

/-- Partial-order axioms of DAG ancestry. -/
structure WellFormed (d : Dag) : Prop where
  refl : ∀ c, d.anc c c = true
  trans : ∀ a b c, d.anc b a = true → d.anc c b = true → d.anc c a = true
  antisym : ∀ a b, d.anc b a = true → d.anc a b = true → a = b

/-- Strict causal precedence `a ≺ b`. -/
def before (d : Dag) (a b : CommitId) : Bool :=
  decide (a ≠ b) && d.anc b a

theorem before_asymm {d : Dag} (hwf : WellFormed d) {a b : CommitId}
    (h : before d a b = true) : before d b a = false := by
  simp only [before, Bool.and_eq_true, decide_eq_true_eq] at h
  cases hba : before d b a
  · rfl
  · simp only [before, Bool.and_eq_true, decide_eq_true_eq] at hba
    exact absurd (hwf.antisym a b h.2 hba.2) h.1

/-- A versioned symbol: content-addressed `version_hash` plus causal provenance. -/
structure Entry (Hash : Type) where
  hash : Hash
  prov : CommitId
  deriving DecidableEq

/-- Export receipt: `sym ↦ (version_hash, P_exp)` (absent for never-exported symbols). -/
abbrev Receipt (Sym Hash : Type) := Sym → Option (Entry Hash)

/-- `sync_from_git` provenance restore for one symbol. The receipt is honoured ONLY when the
    re-imported `version_hash` equals the receipt's hash; otherwise fail closed to `fresh`. -/
def reimport {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (s : Sym) : Entry Hash :=
  match rcpt s with
  | some r => if r.hash = tree s then ⟨tree s, r.prov⟩ else ⟨tree s, fresh⟩
  | none => ⟨tree s, fresh⟩

/-- Per-symbol merge outcome. -/
inductive Outcome (Hash : Type) where
  | take (e : Entry Hash)
  | conflict
  deriving DecidableEq

/-- `MergeEngine` per-symbol causal dominance rule (`ours = main`, `theirs = origin-main`). -/
def mergeSym {Hash : Type} [DecidableEq Hash] (d : Dag) (a b : Entry Hash) : Outcome Hash :=
  if a.hash = b.hash then .take (if before d a.prov b.prov then b else a)
  else if before d a.prov b.prov then .take b
  else if before d b.prov a.prov then .take a
  else .conflict

/-- Atomic whole-container merge: fails if ANY symbol conflicts, else takes every winner. -/
noncomputable def mergeSnap {Sym Hash : Type} [DecidableEq Hash]
    (d : Dag) (ours theirs : Sym → Entry Hash) : Option (Sym → Entry Hash) := by
  classical
  exact
    if ∀ s, mergeSym d (ours s) (theirs s) ≠ .conflict then
      some (fun s => match mergeSym d (ours s) (theirs s) with
        | .take e => e
        | .conflict => ours s)
    else none

/-- Local refs touched by `sync_from_git`. -/
structure Refs (Sym Hash : Type) where
  main : Sym → Entry Hash
  originMain : Sym → Entry Hash

/-- Correct `sync_from_git`: write the re-imported tree ONLY onto the tracking ref. -/
def syncToTrackingRef {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash)
    (r : Refs Sym Hash) : Refs Sym Hash :=
  { r with originMain := reimport rcpt fresh tree }

/-- Planted bug (`git_provenance_bug_direct_sync_clobber`): write straight onto `main`. -/
def syncDirect {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash)
    (_r : Refs Sym Hash) : Refs Sym Hash :=
  { main := reimport rcpt fresh tree, originMain := reimport rcpt fresh tree }

/-- `fresh` is a newly minted sync commit: it is an ancestor of no other commit, and the
    tracking ref it extends does not contain the local commit `p` (it forked at the export). -/
def FreshAgainst (d : Dag) (fresh p : CommitId) : Prop :=
  (∀ x, x ≠ fresh → d.anc x fresh = false) ∧ d.anc fresh p = false

theorem fresh_incomparable {d : Dag} (hwf : WellFormed d) {fresh p : CommitId}
    (hf : FreshAgainst d fresh p) :
    before d fresh p = false ∧ before d p fresh = false := by
  have hne : p ≠ fresh := by
    intro h
    subst h
    have := hwf.refl p
    rw [hf.2] at this
    cases this
  constructor
  · simp [before, hf.1 p hne]
  · simp [before, hf.2]

/-! ### Receipt soundness -/

/-- Re-import restores receipt provenance exactly when the hash matches the receipt. -/
theorem reimport_hit {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (s : Sym)
    (h : Hash) (p : CommitId) (hr : rcpt s = some ⟨h, p⟩) (ht : tree s = h) :
    reimport rcpt fresh tree s = ⟨h, p⟩ := by
  simp [reimport, hr, ht]

/-- Any receipt miss (hash differs or never exported) fails closed to `fresh`. -/
theorem reimport_miss {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (s : Sym)
    (hmiss : ∀ r, rcpt s = some r → r.hash ≠ tree s) :
    reimport rcpt fresh tree s = ⟨tree s, fresh⟩ := by
  unfold reimport
  cases hr : rcpt s with
  | none => rfl
  | some r => simp [hmiss r hr]

/-! ### Case A -/

/-- Local `v2` causally descending from `P_exp` beats the restored receipt entry. -/
theorem mergeSym_local_descendant {Hash : Type} [DecidableEq Hash]
    {d : Dag} (hwf : WellFormed d) (ours theirs : Entry Hash)
    (hlt : before d theirs.prov ours.prov = true) :
    mergeSym d ours theirs = .take ours := by
  have hnot := before_asymm hwf hlt
  unfold mergeSym
  by_cases hh : ours.hash = theirs.hash
  · simp [hh, hnot]
  · simp [hh, hnot, hlt]

/-- **Theorem 1 (Case A — unchanged on GitHub ⇒ zero false self-conflict).**
    For an arbitrary well-formed DAG and arbitrary symbol: if the re-imported GitHub hash
    equals the export receipt hash `h1` and `P_exp ≺ P_local2`, then `sync_from_git`
    restores `P_exp` and the causal merge selects local `v2` with no conflict. -/
theorem unchanged_export_reimport_no_false_conflict {Sym Hash : Type} [DecidableEq Hash]
    {d : Dag} (hwf : WellFormed d)
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (s : Sym)
    (h1 h2 : Hash) (pExp pLocal2 : CommitId)
    (hReceipt : rcpt s = some ⟨h1, pExp⟩)
    (hUnchanged : tree s = h1)
    (hDesc : before d pExp pLocal2 = true) :
    reimport rcpt fresh tree s = ⟨h1, pExp⟩ ∧
    mergeSym d ⟨h2, pLocal2⟩ (reimport rcpt fresh tree s) = .take ⟨h2, pLocal2⟩ := by
  have hre := reimport_hit rcpt fresh tree s h1 pExp hReceipt hUnchanged
  refine ⟨hre, ?_⟩
  rw [hre]
  exact mergeSym_local_descendant hwf _ _ hDesc

/-- A merge preserves inherited provenance and stamps synthesized or resolved records. -/
def stampMerge {Hash : Type} (newOutput : Bool) (mergeId : CommitId)
    (record : Entry Hash) : Entry Hash :=
  if newOutput then { record with prov := mergeId } else record

/-- A receipt recorded before an unrelated merge still restores the inherited record's
    provenance. In particular, the commit attached to the receipt need not be rewritten. -/
theorem inherited_merge_preserves_receipt {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh mergeId : CommitId) (tree : Sym → Hash)
    (s : Sym) (record : Entry Hash)
    (hReceipt : rcpt s = some record) (hTree : tree s = record.hash) :
    reimport rcpt fresh tree s = stampMerge false mergeId record := by
  cases record
  simpa [stampMerge] using reimport_hit rcpt fresh tree s _ _ hReceipt hTree

/-- Restamping an inherited record breaks equality with the restored pre-merge receipt. -/
theorem restamping_inherited_breaks_receipt {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh mergeId : CommitId) (tree : Sym → Hash)
    (s : Sym) (record : Entry Hash)
    (hReceipt : rcpt s = some record) (hTree : tree s = record.hash)
    (hFresh : mergeId ≠ record.prov) :
    reimport rcpt fresh tree s ≠ stampMerge true mergeId record := by
  rw [inherited_merge_preserves_receipt rcpt fresh mergeId tree s record hReceipt hTree]
  intro h
  exact hFresh (congrArg Entry.prov h).symm

/-! ### Case B -/

/-- **Theorem 2 (Case B — reviewer edit fails closed).**
    If the reviewer's hash `hRev` differs from the receipt hash `h1` and from local `h2`,
    and `C_sync` is freshly minted against `P_local2`, then:
    (a) re-import mints `C_sync` (never `P_exp`, even though a receipt exists for `s`);
    (b) the symbol merge is a `SymbolConflict`;
    (c) the atomic container merge is rejected — so `main` is not overwritten and the
        reviewer's code stays on `origin-main`. -/
theorem reviewer_edit_fails_closed {Sym Hash : Type} [DecidableEq Hash]
    {d : Dag} (hwf : WellFormed d) (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (s : Sym)
    (h1 h2 hRev : Hash) (pExp pLocal2 : CommitId)
    (hReceipt : rcpt s = some ⟨h1, pExp⟩)
    (hEdited : tree s = hRev) (hRevExp : hRev ≠ h1) (hRevLocal : hRev ≠ h2)
    (hFresh : FreshAgainst d fresh pLocal2)
    (ours : Sym → Entry Hash) (hOurs : ours s = ⟨h2, pLocal2⟩) :
    reimport rcpt fresh tree s = ⟨hRev, fresh⟩ ∧
    mergeSym d ⟨h2, pLocal2⟩ (reimport rcpt fresh tree s) = .conflict ∧
    mergeSnap d ours (reimport rcpt fresh tree) = none := by
  have hre : reimport rcpt fresh tree s = ⟨hRev, fresh⟩ := by
    rw [reimport_miss rcpt fresh tree s (by
      intro r hr
      rw [hReceipt] at hr
      cases hr
      rw [hEdited]
      exact fun h => hRevExp h.symm), hEdited]
  have hinc := fresh_incomparable hwf hFresh
  have hc : mergeSym d ⟨h2, pLocal2⟩ (reimport rcpt fresh tree s) = .conflict := by
    rw [hre]
    have hne : h2 ≠ hRev := fun h => hRevLocal h.symm
    simp [mergeSym, hne, hinc.1, hinc.2]
  refine ⟨hre, hc, ?_⟩
  unfold mergeSnap
  have : ¬ ∀ x, mergeSym d (ours x) (reimport rcpt fresh tree x) ≠ .conflict := by
    intro hall
    exact hall s (by rw [hOurs]; exact hc)
  simp [this]

/-- Receipt provenance is never re-attached to a reviewer-edited symbol (provided the
    fresh sync commit differs from `P_exp`). -/
theorem reviewer_edit_never_gets_receipt_provenance {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (s : Sym)
    (h1 : Hash) (pExp : CommitId) (hReceipt : rcpt s = some ⟨h1, pExp⟩)
    (hEdited : tree s ≠ h1) (hFreshNe : fresh ≠ pExp) :
    (reimport rcpt fresh tree s).prov ≠ pExp := by
  simp [reimport, hReceipt, Ne.symm hEdited, hFreshNe]

/-! ### Case C -/

/-- **Theorem 3 (Case C — tracking ref + causal merge preserves orthogonal local edits).**
    For ANY symbol set and ANY local `main`:
    (a) `sync_from_git` onto the tracking ref leaves `main` untouched;
    (b) every symbol `s` that was exported with `(hExp s, P_exp s)`, left unchanged on
        GitHub, and edited locally after the export (`P_exp s ≺ (main s).prov`) never
        conflicts in the merge; and
    (c) whenever the causal merge lands, every such local edit is kept verbatim. -/
theorem tracking_ref_preserves_orthogonal_local_edits {Sym Hash : Type} [DecidableEq Hash]
    {d : Dag} (hwf : WellFormed d)
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (r : Refs Sym Hash)
    (Orth : Sym → Prop)
    (hOrth : ∀ s, Orth s → ∃ hExp pExp,
      rcpt s = some ⟨hExp, pExp⟩ ∧ tree s = hExp ∧ before d pExp (r.main s).prov = true) :
    (syncToTrackingRef rcpt fresh tree r).main = r.main ∧
    (∀ s, Orth s →
      mergeSym d ((syncToTrackingRef rcpt fresh tree r).main s)
        ((syncToTrackingRef rcpt fresh tree r).originMain s) = .take (r.main s)) ∧
    (∀ m, mergeSnap d (syncToTrackingRef rcpt fresh tree r).main
        (syncToTrackingRef rcpt fresh tree r).originMain = some m →
      ∀ s, Orth s → m s = r.main s) := by
  have hsym : ∀ s, Orth s →
      mergeSym d (r.main s) (reimport rcpt fresh tree s) = .take (r.main s) := by
    intro s hs
    obtain ⟨hExp, pExp, hr, ht, hlt⟩ := hOrth s hs
    rw [reimport_hit rcpt fresh tree s hExp pExp hr ht]
    exact mergeSym_local_descendant hwf _ _ hlt
  refine ⟨rfl, hsym, ?_⟩
  intro m hm s hs
  simp only [syncToTrackingRef] at hm
  unfold mergeSnap at hm
  split at hm
  · cases hm
    simp only [hsym s hs]
  · cases hm

/-! ### Planted bug, proved -/

/-- **Bug witness (`git_provenance_bug_direct_sync_clobber`).** Syncing straight onto
    diverged `main` replaces a local edit `h2` on a symbol unchanged on GitHub (`h1 ≠ h2`)
    with the exported `h1`: the local edit is lost. -/
theorem direct_sync_clobbers_local_edit {Sym Hash : Type} [DecidableEq Hash]
    (rcpt : Receipt Sym Hash) (fresh : CommitId) (tree : Sym → Hash) (r : Refs Sym Hash)
    (s : Sym) (h1 h2 : Hash) (pExp pLocal2 : CommitId)
    (hReceipt : rcpt s = some ⟨h1, pExp⟩) (hUnchanged : tree s = h1)
    (hMain : r.main s = ⟨h2, pLocal2⟩) (hDiff : h1 ≠ h2) :
    (syncDirect rcpt fresh tree r).main s ≠ r.main s := by
  simp only [syncDirect, reimport_hit rcpt fresh tree s h1 pExp hReceipt hUnchanged, hMain]
  intro h
  cases h
  exact hDiff rfl

end SACE.GitProvenance
