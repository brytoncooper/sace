/-!
# SACE Proof 37: Safe GC of Content-Addressed Upload Blobs (Unbounded) (#181)

Mirrors `models/blob_gc.qnt` (implementation: `crates/sace-server/src/blob_store/gc.rs`,
`crates/sace-server/src/folder_upload/stream.rs`) for ANY number of in-process uploads
(`Writer : Type`), ANY number of blobs (`Blob : Type`) and ANY unbounded interleaving of
leased reference windows (lease → dedup hit | fresh put → record), reference deletion
(session purge / repo removal), remote writers outside the gate (fresh put → record), clock
ticks, and GC runs (exclusive mark with a live-set + listing snapshot, per-blob sweep, done).

Proved (`blob_gc_no_dangling_reference`, `blob_gc_sweeps_only_unreferenced`): in every
reachable state every recorded reference — and every blob an upload holds between its dedup /
put and its record — names a stored blob, and every sweep candidate is unreferenced.

Assumption (the grace period): a remote writer records its reference before its blob's listed
age reaches the grace period (`tick` is disabled for a blob whose remote record is pending),
and a remote writer only stores content that is absent (it never deduplicates against a blob
an in-flight sweep may have selected).
-/

namespace SACE.BlobGC

/-- Point update of a function. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

@[simp] theorem upd_ne {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β)
    (h : x ≠ a) : upd f a b x = f x := by
  simp [upd, h]

/-- An in-process upload's reference window. -/
inductive Upload (Blob : Type) where
  | idle
  | leased
  | holding (b : Blob)

structure State (Writer Blob : Type) where
  present    : Blob → Bool
  old        : Blob → Bool            -- listed age is at least the grace period
  refs       : Writer → Blob → Bool   -- durable references recorded by each upload
  upload     : Writer → Upload Blob
  remote     : Blob → Bool            -- remote put whose record is pending
  remoteRefs : Blob → Bool
  gcActive   : Bool
  cand       : Blob → Bool            -- sweep candidates snapshotted at mark time

def State.init {Writer Blob : Type} : State Writer Blob :=
  { present := fun _ => false, old := fun _ => false, refs := fun _ _ => false,
    upload := fun _ => .idle, remote := fun _ => false, remoteRefs := fun _ => false,
    gcActive := false, cand := fun _ => false }

/-- Nothing references `b` (live-set membership, computed when a sweep marks). -/
def unreferenced {Writer Blob : Type} (st : State Writer Blob) (b : Blob) : Prop :=
  (∀ w, st.refs w b = false) ∧ st.remoteRefs b = false

inductive Step {Writer Blob : Type} [DecidableEq Writer] [DecidableEq Blob] :
    State Writer Blob → State Writer Blob → Prop where
  | lease (st : State Writer Blob) (w : Writer)
      (hIdle : st.upload w = .idle) (hNoGc : st.gcActive = false) :
      Step st { st with upload := upd st.upload w .leased }
  | dedup (st : State Writer Blob) (w : Writer) (b : Blob)
      (hLeased : st.upload w = .leased) (hPresent : st.present b = true) :
      Step st { st with upload := upd st.upload w (.holding b) }
  | freshPut (st : State Writer Blob) (w : Writer) (b : Blob)
      (hLeased : st.upload w = .leased) :
      Step st { st with present := upd st.present b true, old := upd st.old b false,
                        upload := upd st.upload w (.holding b) }
  | record (st : State Writer Blob) (w : Writer) (b : Blob)
      (hHolding : st.upload w = .holding b) :
      Step st { st with refs := upd st.refs w (upd (st.refs w) b true),
                        upload := upd st.upload w .idle }
  | dropRefs (st : State Writer Blob) (w : Writer) :
      Step st { st with refs := upd st.refs w (fun _ => false) }
  | remotePut (st : State Writer Blob) (b : Blob) (hAbsent : st.present b = false) :
      Step st { st with present := upd st.present b true, old := upd st.old b false,
                        remote := upd st.remote b true }
  | remoteRecord (st : State Writer Blob) (b : Blob) (hPending : st.remote b = true) :
      Step st { st with remote := upd st.remote b false,
                        remoteRefs := upd st.remoteRefs b true }
  | remoteDrop (st : State Writer Blob) (b : Blob) :
      Step st { st with remoteRefs := upd st.remoteRefs b false }
  | tick (st : State Writer Blob) (b : Blob) (hSettled : st.remote b = false) :
      Step st { st with old := upd st.old b true }
  | gcMark (st : State Writer Blob) (cand : Blob → Bool)
      (hNoGc : st.gcActive = false) (hAllIdle : ∀ w, st.upload w = .idle)
      (hCand : ∀ b, cand b = true →
        st.present b = true ∧ st.old b = true ∧ unreferenced st b) :
      Step st { st with gcActive := true, cand := cand }
  | gcSweep (st : State Writer Blob) (b : Blob)
      (hActive : st.gcActive = true) (hCand : st.cand b = true) :
      Step st { st with present := upd st.present b false, cand := upd st.cand b false }
  | gcDone (st : State Writer Blob) (hActive : st.gcActive = true) :
      Step st { st with gcActive := false, cand := fun _ => false }

inductive Reachable {Writer Blob : Type} [DecidableEq Writer] [DecidableEq Blob] :
    State Writer Blob → Prop where
  | init : Reachable State.init
  | step {s₁ s₂} : Reachable s₁ → Step s₁ s₂ → Reachable s₂

/-- The inductive invariant. -/
structure Inv {Writer Blob : Type} (st : State Writer Blob) : Prop where
  refsPresent    : ∀ w b, st.refs w b = true → st.present b = true
  remoteRefsPres : ∀ b, st.remoteRefs b = true → st.present b = true
  holdingPresent : ∀ w b, st.upload w = .holding b → st.present b = true
  remoteYoung    : ∀ b, st.remote b = true → st.present b = true ∧ st.old b = false
  gcExclusive    : st.gcActive = true → ∀ w, st.upload w = .idle
  candSafe       : ∀ b, st.cand b = true →
    st.present b = true ∧ st.old b = true ∧ unreferenced st b ∧ st.gcActive = true

theorem inv_init {Writer Blob : Type} : Inv (State.init : State Writer Blob) := by
  constructor <;> intros <;> simp_all [State.init]

/-- An upload outside `idle` means no sweep is running. -/
theorem no_gc_of_busy {Writer Blob : Type} {st : State Writer Blob} (hI : Inv st) {w : Writer}
    (hBusy : st.upload w ≠ .idle) : st.gcActive = false := by
  cases h : st.gcActive with
  | false => rfl
  | true => exact absurd (hI.gcExclusive h w) hBusy

theorem no_cand_of_busy {Writer Blob : Type} {st : State Writer Blob} (hI : Inv st)
    {w : Writer} (hBusy : st.upload w ≠ .idle) (b : Blob) : st.cand b = false := by
  cases h : st.cand b with
  | false => rfl
  | true =>
    have := (hI.candSafe b h).2.2.2
    rw [no_gc_of_busy hI hBusy] at this
    cases this

theorem inv_step {Writer Blob : Type} [DecidableEq Writer] [DecidableEq Blob]
    {s₁ s₂ : State Writer Blob} (hI : Inv s₁) (hS : Step s₁ s₂) : Inv s₂ := by
  cases hS with
  | lease w hIdle hNoGc =>
    refine ⟨hI.refsPresent, hI.remoteRefsPres, ?_, hI.remoteYoung, ?_, ?_⟩
    · intro w' b h
      by_cases hw : w' = w
      · subst hw; simp at h
      · simp [hw] at h; exact hI.holdingPresent w' b h
    · intro h; simp [hNoGc] at h
    · intro b h
      have := hI.candSafe b h
      exact ⟨this.1, this.2.1, this.2.2.1, this.2.2.2⟩
  | dedup w b hLeased hPresent =>
    refine ⟨hI.refsPresent, hI.remoteRefsPres, ?_, hI.remoteYoung, ?_, hI.candSafe⟩
    · intro w' b' h
      by_cases hw : w' = w
      · subst hw; simp at h; subst h; exact hPresent
      · simp [hw] at h; exact hI.holdingPresent w' b' h
    · intro h
      have := no_gc_of_busy hI (w := w) (by rw [hLeased]; intro c; cases c)
      simp [this] at h
  | freshPut w b hLeased =>
    have hBusy : s₁.upload w ≠ .idle := by rw [hLeased]; intro c; cases c
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
    · intro w' b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hI.refsPresent w' b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hI.remoteRefsPres b' h
    · intro w' b' h
      by_cases hw : w' = w
      · subst hw; simp at h; subst h; simp
      · simp [hw] at h
        by_cases hb : b' = b
        · subst hb; simp
        · simp [hb]; exact hI.holdingPresent w' b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hI.remoteYoung b' h
    · intro h
      have := no_gc_of_busy hI hBusy
      simp [this] at h
    · intro b' h
      have := no_cand_of_busy hI hBusy b'
      simp [this] at h
  | record w b hHolding =>
    have hBusy : s₁.upload w ≠ .idle := by rw [hHolding]; intro c; cases c
    have hNoGc := no_gc_of_busy hI hBusy
    refine ⟨?_, hI.remoteRefsPres, ?_, hI.remoteYoung, ?_, ?_⟩
    · intro w' b' h
      by_cases hw : w' = w
      · subst hw
        by_cases hb : b' = b
        · subst hb; exact hI.holdingPresent w' b' hHolding
        · simp [hb] at h; exact hI.refsPresent w' b' h
      · simp [hw] at h; exact hI.refsPresent w' b' h
    · intro w' b' h
      by_cases hw : w' = w
      · subst hw; simp at h
      · simp [hw] at h; exact hI.holdingPresent w' b' h
    · intro h; simp [hNoGc] at h
    · intro b' h
      have := no_cand_of_busy hI hBusy b'
      simp [this] at h
  | dropRefs w =>
    refine ⟨?_, hI.remoteRefsPres, hI.holdingPresent, hI.remoteYoung, hI.gcExclusive, ?_⟩
    · intro w' b' h
      by_cases hw : w' = w
      · subst hw; simp at h
      · simp [hw] at h; exact hI.refsPresent w' b' h
    · intro b' h
      obtain ⟨hP, hO, ⟨hR, hRR⟩, hA⟩ := hI.candSafe b' h
      refine ⟨hP, hO, ⟨?_, hRR⟩, hA⟩
      intro w'
      by_cases hw : w' = w
      · subst hw; simp
      · simp [hw]; exact hR w'
  | remotePut b hAbsent =>
    refine ⟨?_, ?_, ?_, ?_, hI.gcExclusive, ?_⟩
    · intro w' b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hI.refsPresent w' b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hI.remoteRefsPres b' h
    · intro w' b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hI.holdingPresent w' b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb] at h ⊢; exact hI.remoteYoung b' h
    · intro b' h
      obtain ⟨hP, hO, hU, hA⟩ := hI.candSafe b' h
      by_cases hb : b' = b
      · subst hb; rw [hAbsent] at hP; cases hP
      · simp [hb]; exact ⟨hP, hO, hU, hA⟩
  | remoteRecord b hPending =>
    refine ⟨hI.refsPresent, ?_, hI.holdingPresent, ?_, hI.gcExclusive, ?_⟩
    · intro b' h
      by_cases hb : b' = b
      · subst hb; exact (hI.remoteYoung b' hPending).1
      · simp [hb] at h; exact hI.remoteRefsPres b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp at h
      · simp [hb] at h; exact hI.remoteYoung b' h
    · intro b' h
      obtain ⟨hP, hO, ⟨hR, hRR⟩, hA⟩ := hI.candSafe b' h
      refine ⟨hP, hO, ⟨hR, ?_⟩, hA⟩
      by_cases hb : b' = b
      · subst hb
        have := (hI.remoteYoung b' hPending).2
        rw [hO] at this; cases this
      · simp [hb]; exact hRR
  | remoteDrop b =>
    refine ⟨hI.refsPresent, ?_, hI.holdingPresent, hI.remoteYoung, hI.gcExclusive, ?_⟩
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp at h
      · simp [hb] at h; exact hI.remoteRefsPres b' h
    · intro b' h
      obtain ⟨hP, hO, ⟨hR, hRR⟩, hA⟩ := hI.candSafe b' h
      refine ⟨hP, hO, ⟨hR, ?_⟩, hA⟩
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hRR
  | tick b hSettled =>
    refine ⟨hI.refsPresent, hI.remoteRefsPres, hI.holdingPresent, ?_, hI.gcExclusive, ?_⟩
    · intro b' h
      by_cases hb : b' = b
      · subst hb; rw [hSettled] at h; cases h
      · simp [hb]; exact hI.remoteYoung b' h
    · intro b' h
      obtain ⟨hP, hO, hU, hA⟩ := hI.candSafe b' h
      refine ⟨hP, ?_, hU, hA⟩
      by_cases hb : b' = b
      · subst hb; simp
      · simp [hb]; exact hO
  | gcMark cand hNoGc hAllIdle hCand =>
    refine ⟨hI.refsPresent, hI.remoteRefsPres, hI.holdingPresent, hI.remoteYoung, ?_, ?_⟩
    · intro _ w; exact hAllIdle w
    · intro b h
      obtain ⟨hP, hO, hU⟩ := hCand b h
      exact ⟨hP, hO, hU, rfl⟩
  | gcSweep b hActive hCand =>
    obtain ⟨_, hOb, ⟨hRb, hRRb⟩, _⟩ := hI.candSafe b hCand
    refine ⟨?_, ?_, ?_, ?_, hI.gcExclusive, ?_⟩
    · intro w' b' h
      by_cases hb : b' = b
      · subst hb; rw [hRb w'] at h; cases h
      · simp [hb]; exact hI.refsPresent w' b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; rw [hRRb] at h; cases h
      · simp [hb]; exact hI.remoteRefsPres b' h
    · intro w' b' h
      have := hI.gcExclusive hActive w'
      rw [this] at h; cases h
    · intro b' h
      by_cases hb : b' = b
      · subst hb
        have := (hI.remoteYoung b' h).2
        rw [hOb] at this; cases this
      · simp [hb]; exact hI.remoteYoung b' h
    · intro b' h
      by_cases hb : b' = b
      · subst hb; simp at h
      · simp [hb] at h ⊢; exact hI.candSafe b' h
  | gcDone hActive =>
    refine ⟨hI.refsPresent, hI.remoteRefsPres, hI.holdingPresent, hI.remoteYoung, ?_, ?_⟩
    · intro h; cases h
    · intro b h; cases h

theorem inv_reachable {Writer Blob : Type} [DecidableEq Writer] [DecidableEq Blob]
    {st : State Writer Blob} (h : Reachable st) : Inv st := by
  induction h with
  | init => exact inv_init
  | step _ hS ih => exact inv_step ih hS

/-- **No dangling reference**: every recorded reference (in-process or remote) and every blob an
    upload holds before recording it names a stored blob, in every reachable state. -/
theorem blob_gc_no_dangling_reference {Writer Blob : Type} [DecidableEq Writer]
    [DecidableEq Blob] {st : State Writer Blob} (h : Reachable st) :
    (∀ w b, st.refs w b = true → st.present b = true) ∧
    (∀ b, st.remoteRefs b = true → st.present b = true) ∧
    (∀ w b, st.upload w = .holding b → st.present b = true) :=
  let hI := inv_reachable h
  ⟨hI.refsPresent, hI.remoteRefsPres, hI.holdingPresent⟩

/-- **Sweep safety**: a sweep only ever selects old, unreferenced blobs, and never while an
    upload holds a lease. -/
theorem blob_gc_sweeps_only_unreferenced {Writer Blob : Type} [DecidableEq Writer]
    [DecidableEq Blob] {st : State Writer Blob} (h : Reachable st) (b : Blob)
    (hCand : st.cand b = true) :
    st.old b = true ∧ unreferenced st b ∧ ∀ w, st.upload w = .idle :=
  let hI := inv_reachable h
  let hc := hI.candSafe b hCand
  ⟨hc.2.1, hc.2.2.1, hI.gcExclusive hc.2.2.2⟩

end SACE.BlobGC
