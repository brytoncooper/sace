/-!
# SACE.RebaseTxRankShift — `rebase_tx` over mid-container rank shifts (issue #63)

Unbounded proofs, for ARBITRARY symbol ids `S`, ARBITRARY payloads `B` (a symbol's body and
contract, e.g. a Rust item or a Markdown section), ARBITRARY container sizes, ARBITRARY staged
write sets and ARBITRARY concurrent HEAD traces (body edits and other agents' mid-container
inserts, any length).

The hazard: `create_symbol` with an insertion point in the middle of a container re-ranks every
later sibling. The engine keeps those position-only re-ranks in `tx.writes` as FULL symbol
snapshots that still carry the body the tx saw at its base. A `rebase_tx` that keeps such a
stale snapshot as an override silently reverts every concurrent HEAD edit of a shifted sibling.

Model (mirrors the engine's data, no trusted tag):

* `StagedW` — a staged write = full symbol snapshot `sym` + the symbol at the tx base (`base`,
  `none` for a create). A write is *position-only* iff its staged body equals its base body.
* `rebaseW` (fixed per-write rebase against HEAD's symbol):
  - create:        HEAD has no such symbol -> keep; otherwise fail-closed conflict;
  - position-only: carry HEAD's CURRENT symbol (body and contract) forward;
                   a symbol deleted on HEAD -> conflict;
  - body edit:     HEAD body still equals the base body -> keep the edit; HEAD changed the
                   body too -> fail-closed conflict (never a silent overwrite).
* `rebaseWith` collects every conflict; `commitWith` refuses (HEAD unchanged) unless there is
  none, then inserts the new member before its anchor in HEAD's CURRENT member order and
  re-derives `order_rank` from that order for EVERY live member (ordering metadata is separate
  from body writes).

Main theorems:
1. `rebase_preserves_head_body_on_rank_shift` — a position-only shifted sibling commits with
   HEAD's body; `rebase_untouched_keeps_head` + `rebase_no_lost_head_edits` — no symbol the tx
   did not body-edit ever loses a HEAD edit.
2. `rebase_body_conflict_fail_closed` — a body edit racing a HEAD body edit of the same symbol
   is reported as a conflict and the commit is refused; `rebase_body_edit_survives` — without a
   race the edit lands.
3. `rebase_rank_order_unique` — after commit every member's stored rank is its position in the
   merged member order, so distinct members carry distinct ranks (the projection key
   `(order_rank, symbol_id)` is then decided by `order_rank` alone), HEAD's sibling order is
   preserved, and the new member sits exactly at its anchor.
4. `rebase_trace_progress` — over ANY concurrent HEAD trace, a tx of position-only shifts plus a
   fresh create always commits (no spurious conflicts from concurrent inserts or sibling edits).
5. `witness_rank_shift_both_survive` — non-vacuity: a concrete mid-container insert rebased over
   a concurrent edit of a shifted sibling AND a concurrent insert by a third agent commits with
   all three changes; `bug_stale_shift_reverts_head_edit` — the planted bug (keep stale shifted
   snapshots) loses the HEAD edit; `witness_same_symbol_race_fails_closed` — a same-symbol race
   is refused where the planted bug silently overwrites HEAD.
-/

namespace SACE.RebaseTxRankShift

/-- A live symbol: its payload (body + contract, abstract) and its stored `order_rank`. -/
structure Sym (B : Type) where
  body : B
  rank : Nat
  deriving DecidableEq

/-- A snapshot of one container's symbols. -/
abbrev Snap (S B : Type) := S → Option (Sym B)

/-- One entry of `tx.writes`: a FULL staged snapshot plus the symbol at the tx base. -/
structure StagedW (B : Type) where
  sym : Sym B
  base : Option (Sym B)

/-- HEAD of the ref: symbols plus the container's member order. -/
structure HeadState (S B : Type) where
  snap : Snap S B
  members : List S

/-- A tx that inserted `newSym` before `anchor` (and staged `writes`). -/
structure Tx (S B : Type) where
  writes : List (S × StagedW B)
  newSym : S
  anchor : S

/-- A concurrent commit landing on HEAD: a body edit, or another agent's mid-container insert. -/
inductive HeadOp (S B : Type) where
  | edit (s : S) (b : B)
  | insert (m : S) (b : B) (anchor : S)

variable {S B : Type} [DecidableEq S]

/-! ### Member order -/

/-- Position of `a` in `l` (`l.length` when absent). -/
def idx (a : S) : List S → Nat
  | [] => 0
  | x :: l => if x = a then 0 else idx a l + 1

/-- Insert `n` immediately before `anc` (append when `anc` is absent). -/
def insertBefore (anc n : S) : List S → List S
  | [] => [n]
  | x :: l => if x = anc then n :: x :: l else x :: insertBefore anc n l

/-- The staged write of `s` (first entry wins). -/
def look (s : S) : List (S × StagedW B) → Option (StagedW B)
  | [] => none
  | (k, w) :: rest => if k = s then some w else look s rest

/-! ### Rebase and commit -/

/-- Fixed per-write rebase against HEAD's symbol. `none` = fail-closed conflict. -/
def rebaseW [DecidableEq B] (h : Option (Sym B)) (w : StagedW B) : Option (StagedW B) :=
  match w.base, h with
  | none, none => some w
  | none, some _ => none
  | some b0, some y =>
    if w.sym.body = b0.body then some { sym := y, base := some y }
    else if y.body = b0.body then some { w with base := some y }
    else none
  | some _, none => none

/-- The planted bug: every staged snapshot (incl. stale position-only ones) is kept verbatim. -/
def rebaseWBug (_h : Option (Sym B)) (w : StagedW B) : Option (StagedW B) := some w

/-- Rebase every staged write: `(conflicts, rebased writes)`. -/
def rebaseWith (rw : Option (Sym B) → StagedW B → Option (StagedW B)) (head : Snap S B) :
    List (S × StagedW B) → List S × List (S × StagedW B)
  | [] => ([], [])
  | (s, w) :: rest =>
    match rw (head s) w with
    | some w' => ((rebaseWith rw head rest).1, (s, w') :: (rebaseWith rw head rest).2)
    | none => (s :: (rebaseWith rw head rest).1, (rebaseWith rw head rest).2)

/-- Payload a symbol commits with, before ranks are re-derived. -/
def pre (head : Snap S B) (ws : List (S × StagedW B)) (x : S) : Option (Sym B) :=
  match look x ws with
  | some w => some w.sym
  | none => head x

/-- Ordering metadata: a member's rank is its position in the merged member order. -/
def reRank (ms : List S) (x : S) (y : Sym B) : Sym B :=
  if idx x ms < ms.length then { y with rank := idx x ms } else y

def applyTx (head : Snap S B) (ms : List S) (ws : List (S × StagedW B)) : Snap S B :=
  fun x => (pre head ws x).map (reRank ms x)

/-- `rebase_tx` followed by `commit`: refused (`none`, HEAD unchanged) on any conflict. -/
def commitWith (rw : Option (Sym B) → StagedW B → Option (StagedW B)) (head : HeadState S B)
    (tx : Tx S B) : Option (HeadState S B) :=
  if (rebaseWith rw head.snap tx.writes).1 = [] then
    some { snap := applyTx head.snap (insertBefore tx.anchor tx.newSym head.members)
                     (rebaseWith rw head.snap tx.writes).2,
           members := insertBefore tx.anchor tx.newSym head.members }
  else none

abbrev commitTx [DecidableEq B] : HeadState S B → Tx S B → Option (HeadState S B) :=
  commitWith rebaseW

/-! ### Concurrent HEAD traces -/

def stepHead (st : HeadState S B) : HeadOp S B → HeadState S B
  | .edit s b =>
    { st with snap := fun x => if x = s then (st.snap x).map (fun y => { y with body := b })
                               else st.snap x }
  | .insert m b anc =>
    match st.snap m with
    | some _ => st
    | none => { snap := fun x => if x = m then some ⟨b, 0⟩ else st.snap x,
                members := insertBefore anc m st.members }

def runTrace (st : HeadState S B) : List (HeadOp S B) → HeadState S B
  | [] => st
  | op :: ops => runTrace (stepHead st op) ops

/-! ### Order lemmas -/

theorem idx_lt_iff_mem (a : S) : ∀ (l : List S), idx a l < l.length ↔ a ∈ l
  | [] => by simp [idx]
  | x :: l => by
    by_cases hxa : x = a
    · subst hxa
      simp [idx]
    · have hax : a ≠ x := fun e => hxa e.symm
      simp [idx, hxa, hax, idx_lt_iff_mem a l]

theorem idx_inj (a b : S) : ∀ (l : List S), idx a l < l.length → idx b l < l.length →
    idx a l = idx b l → a = b
  | [], ha, _, _ => by simp [idx] at ha
  | x :: l, ha, hb, he => by
    by_cases hxa : x = a
    · by_cases hxb : x = b
      · exact hxa.symm.trans hxb
      · subst hxa
        simp [idx, hxb] at he
    · by_cases hxb : x = b
      · subst hxb
        simp [idx, hxa] at he
      · have ha' : idx a l < l.length := by simp [idx, hxa] at ha; omega
        have hb' : idx b l < l.length := by simp [idx, hxb] at hb; omega
        have he' : idx a l = idx b l := by simp [idx, hxa, hxb] at he; omega
        exact idx_inj a b l ha' hb' he'

/-- Inserting `n` before `anc` shifts exactly the members at or after `anc` by one. -/
theorem idx_insertBefore (anc n a : S) (hn : a ≠ n) : ∀ (l : List S), idx a l < l.length →
    idx a (insertBefore anc n l) = if idx a l < idx anc l then idx a l else idx a l + 1
  | [], h => by simp [idx] at h
  | x :: l, h => by
    have hna : ¬ n = a := fun e => hn e.symm
    by_cases hx : x = anc
    · subst hx
      simp [insertBefore, idx, hna]
    · by_cases hxa : x = a
      · subst hxa
        simp [insertBefore, hx, idx]
      · have h' : idx a l < l.length := by simp [idx, hxa] at h; omega
        have ih' := idx_insertBefore anc n a hn l h'
        have e0 : idx a (insertBefore anc n (x :: l)) = idx a (insertBefore anc n l) + 1 := by
          simp [insertBefore, hx, idx, hxa]
        have e1 : idx a (x :: l) = idx a l + 1 := by simp [idx, hxa]
        have e2 : idx anc (x :: l) = idx anc l + 1 := by simp [idx, hx]
        rw [e0, ih', e1, e2]
        split <;> split <;> omega

/-- The new member lands exactly at the anchor's position. -/
theorem idx_insertBefore_new (anc n : S) : ∀ (l : List S), n ∉ l →
    idx n (insertBefore anc n l) = idx anc l
  | [], _ => by simp [insertBefore, idx]
  | x :: l, hn => by
    have hxn : ¬ x = n := by intro e; apply hn; simp [e]
    have hn' : n ∉ l := by intro h; apply hn; simp [h]
    by_cases hx : x = anc
    · subst hx
      simp [insertBefore, idx]
    · have e0 : idx n (insertBefore anc n (x :: l)) = idx n (insertBefore anc n l) + 1 := by
        simp [insertBefore, hx, idx, hxn]
      have e2 : idx anc (x :: l) = idx anc l + 1 := by simp [idx, hx]
      rw [e0, e2, idx_insertBefore_new anc n l hn']

/-- HEAD's sibling order survives the insertion. -/
theorem insertBefore_order (anc n a b : S) (l : List S) (ha : a ∈ l) (hb : b ∈ l)
    (han : a ≠ n) (hbn : b ≠ n) :
    idx a l < idx b l ↔ idx a (insertBefore anc n l) < idx b (insertBefore anc n l) := by
  rw [idx_insertBefore anc n a han l ((idx_lt_iff_mem a l).2 ha),
    idx_insertBefore anc n b hbn l ((idx_lt_iff_mem b l).2 hb)]
  split <;> split <;> constructor <;> intro h <;> omega

/-! ### Rebase lemmas (generic in the per-write rule) -/

theorem look_rebase_ok (rw : Option (Sym B) → StagedW B → Option (StagedW B)) (head : Snap S B)
    (s : S) (ws : List (S × StagedW B)) : ∀ w, (rebaseWith rw head ws).1 = [] →
    look s ws = some w → ∃ w', rw (head s) w = some w' ∧ look s (rebaseWith rw head ws).2 = some w' := by
  induction ws with
  | nil => intro w _ hl; simp [look] at hl
  | cons p rest ih =>
    obtain ⟨k, w0⟩ := p
    intro w hc hl
    cases hr : rw (head k) w0 with
    | none => simp [rebaseWith, hr] at hc
    | some w' =>
      simp [rebaseWith, hr] at hc
      by_cases hk : k = s
      · subst hk
        simp [look] at hl
        subst hl
        exact ⟨w', hr, by simp [rebaseWith, hr, look]⟩
      · simp [look, hk] at hl
        obtain ⟨w'', h1, h2⟩ := ih w hc hl
        exact ⟨w'', h1, by simp [rebaseWith, hr, look, hk, h2]⟩

theorem look_rebase_none (rw : Option (Sym B) → StagedW B → Option (StagedW B)) (head : Snap S B)
    (s : S) (ws : List (S × StagedW B)) : look s ws = none → look s (rebaseWith rw head ws).2 = none := by
  induction ws with
  | nil => intro _; simp [rebaseWith, look]
  | cons p rest ih =>
    obtain ⟨k, w0⟩ := p
    intro hl
    by_cases hk : k = s
    · simp [look, hk] at hl
    · simp [look, hk] at hl
      cases hr : rw (head k) w0 with
      | none => simp [rebaseWith, hr, ih hl]
      | some w' => simp [rebaseWith, hr, look, hk, ih hl]

theorem rebaseWith_conflict_mem (rw : Option (Sym B) → StagedW B → Option (StagedW B))
    (head : Snap S B) (s : S) (w : StagedW B) (hr : rw (head s) w = none)
    (ws : List (S × StagedW B)) : look s ws = some w → s ∈ (rebaseWith rw head ws).1 := by
  induction ws with
  | nil => intro hl; simp [look] at hl
  | cons p rest ih =>
    obtain ⟨k, w0⟩ := p
    intro hl
    by_cases hk : k = s
    · subst hk
      simp [look] at hl
      subst hl
      simp [rebaseWith, hr]
    · simp [look, hk] at hl
      cases hr' : rw (head k) w0 with
      | none => simp [rebaseWith, hr', ih hl]
      | some w' => simp [rebaseWith, hr', ih hl]

omit [DecidableEq S] in
theorem rebaseWith_all_ok (rw : Option (Sym B) → StagedW B → Option (StagedW B))
    (head : Snap S B) (ws : List (S × StagedW B)) :
    (∀ p ∈ ws, rw (head p.1) p.2 ≠ none) → (rebaseWith rw head ws).1 = [] := by
  induction ws with
  | nil => intro _; simp [rebaseWith]
  | cons p rest ih =>
    intro hall
    obtain ⟨k, w0⟩ := p
    have h0 := hall (k, w0) (by simp)
    have hrest : ∀ q ∈ rest, rw (head q.1) q.2 ≠ none := fun q hq => hall q (by simp [hq])
    cases hr : rw (head k) w0 with
    | none => exact absurd hr h0
    | some w' => simp [rebaseWith, hr, ih hrest]

theorem commitWith_some {rw : Option (Sym B) → StagedW B → Option (StagedW B)}
    {head : HeadState S B} {tx : Tx S B} {post : HeadState S B}
    (h : commitWith rw head tx = some post) :
    (rebaseWith rw head.snap tx.writes).1 = [] ∧
    post = { snap := applyTx head.snap (insertBefore tx.anchor tx.newSym head.members)
                       (rebaseWith rw head.snap tx.writes).2,
             members := insertBefore tx.anchor tx.newSym head.members } := by
  unfold commitWith at h
  split at h
  · exact ⟨by assumption, (Option.some.inj h).symm⟩
  · cases h

theorem commitWith_eq (rw : Option (Sym B) → StagedW B → Option (StagedW B))
    (head : HeadState S B) (tx : Tx S B) (hc : (rebaseWith rw head.snap tx.writes).1 = []) :
    commitWith rw head tx =
      some { snap := applyTx head.snap (insertBefore tx.anchor tx.newSym head.members)
                       (rebaseWith rw head.snap tx.writes).2,
             members := insertBefore tx.anchor tx.newSym head.members } := by
  simp [commitWith, hc]

theorem commitWith_none (rw : Option (Sym B) → StagedW B → Option (StagedW B))
    (head : HeadState S B) (tx : Tx S B) (hc : (rebaseWith rw head.snap tx.writes).1 ≠ []) :
    commitWith rw head tx = none := by
  simp [commitWith, hc]

theorem reRank_body (ms : List S) (x : S) (y : Sym B) : (reRank ms x y).body = y.body := by
  unfold reRank; split <;> rfl

theorem reRank_rank (ms : List S) (x : S) (y : Sym B) (h : idx x ms < ms.length) :
    (reRank ms x y).rank = idx x ms := by
  simp [reRank, h]

theorem applyTx_rank (head : Snap S B) (ms : List S) (ws : List (S × StagedW B)) (a : S)
    (ya : Sym B) (ha : a ∈ ms) (h : applyTx head ms ws a = some ya) : ya.rank = idx a ms := by
  simp only [applyTx] at h
  cases hp : pre head ws a with
  | none => rw [hp] at h; cases h
  | some y =>
    rw [hp] at h
    simp at h
    subst h
    exact reRank_rank ms a y ((idx_lt_iff_mem a ms).2 ha)

/-! ### 1. Position-only shifts carry HEAD's body forward -/

theorem rebase_preserves_head_body_on_rank_shift [DecidableEq B] (head : HeadState S B)
    (tx : Tx S B) (post : HeadState S B) (hcommit : commitTx head tx = some post) (s : S)
    (w : StagedW B) (b0 : Sym B) (hw : look s tx.writes = some w) (hbase : w.base = some b0)
    (hshift : w.sym.body = b0.body) :
    (post.snap s).map Sym.body = (head.snap s).map Sym.body ∧ (post.snap s).isSome := by
  obtain ⟨hc, rfl⟩ := commitWith_some hcommit
  obtain ⟨w', hr, hl⟩ := look_rebase_ok rebaseW head.snap s tx.writes w hc hw
  cases hy : head.snap s with
  | none => rw [hy] at hr; simp [rebaseW, hbase] at hr
  | some y =>
    rw [hy] at hr
    simp [rebaseW, hbase, hshift] at hr
    subst hr
    simp [applyTx, pre, hl, reRank_body]

theorem rebase_untouched_keeps_head [DecidableEq B] (head : HeadState S B) (tx : Tx S B)
    (post : HeadState S B) (hcommit : commitTx head tx = some post) (x : S)
    (hx : look x tx.writes = none) :
    (post.snap x).map Sym.body = (head.snap x).map Sym.body := by
  obtain ⟨_, rfl⟩ := commitWith_some hcommit
  have hl := look_rebase_none rebaseW head.snap x tx.writes hx
  cases hh : head.snap x <;> simp [applyTx, pre, hl, hh, reRank_body]

/-- **Zero lost HEAD edits.** Every symbol the tx did not body-edit commits with HEAD's body. -/
theorem rebase_no_lost_head_edits [DecidableEq B] (head : HeadState S B) (tx : Tx S B)
    (post : HeadState S B) (hcommit : commitTx head tx = some post) (x : S)
    (hx : ∀ w, look x tx.writes = some w → ∃ b0, w.base = some b0 ∧ w.sym.body = b0.body) :
    (post.snap x).map Sym.body = (head.snap x).map Sym.body := by
  cases hl : look x tx.writes with
  | none => exact rebase_untouched_keeps_head head tx post hcommit x hl
  | some w =>
    obtain ⟨b0, hb, hs⟩ := hx w hl
    exact (rebase_preserves_head_body_on_rank_shift head tx post hcommit x w b0 hl hb hs).1

/-! ### 2. Same-symbol body races fail closed -/

theorem rebase_body_conflict_fail_closed [DecidableEq B] (head : HeadState S B) (tx : Tx S B)
    (s : S) (w : StagedW B) (b0 y : Sym B) (hw : look s tx.writes = some w)
    (hbase : w.base = some b0) (hedit : w.sym.body ≠ b0.body) (hhead : head.snap s = some y)
    (hrace : y.body ≠ b0.body) :
    s ∈ (rebaseWith rebaseW head.snap tx.writes).1 ∧ commitTx head tx = none := by
  have hr : rebaseW (head.snap s) w = none := by
    rw [hhead]; simp [rebaseW, hbase, hedit, hrace]
  have hm := rebaseWith_conflict_mem rebaseW head.snap s w hr tx.writes hw
  refine ⟨hm, commitWith_none rebaseW head tx ?_⟩
  intro he
  rw [he] at hm
  cases hm

theorem rebase_body_edit_survives [DecidableEq B] (head : HeadState S B) (tx : Tx S B)
    (post : HeadState S B) (hcommit : commitTx head tx = some post) (s : S) (w : StagedW B)
    (b0 y : Sym B) (hw : look s tx.writes = some w) (hbase : w.base = some b0)
    (hhead : head.snap s = some y) (hnorace : y.body = b0.body) :
    (post.snap s).map Sym.body = some w.sym.body := by
  obtain ⟨hc, rfl⟩ := commitWith_some hcommit
  obtain ⟨w', hr, hl⟩ := look_rebase_ok rebaseW head.snap s tx.writes w hc hw
  rw [hhead] at hr
  by_cases hb : w.sym.body = b0.body
  · simp [rebaseW, hbase, hb] at hr
    subst hr
    simp [applyTx, pre, hl, reRank_body, hnorace, hb]
  · simp [rebaseW, hbase, hb, hnorace] at hr
    subst hr
    simp [applyTx, pre, hl, reRank_body]

/-! ### 3. Ranks are re-derived from the merged order: unique and order-preserving -/

theorem rebase_rank_order_unique [DecidableEq B] (head : HeadState S B) (tx : Tx S B)
    (post : HeadState S B) (hcommit : commitTx head tx = some post) :
    post.members = insertBefore tx.anchor tx.newSym head.members ∧
    (∀ a ya, a ∈ post.members → post.snap a = some ya → ya.rank = idx a post.members) ∧
    (∀ a b ya yb, a ∈ post.members → b ∈ post.members → post.snap a = some ya →
      post.snap b = some yb → ya.rank = yb.rank → a = b) ∧
    (∀ a b, a ∈ head.members → b ∈ head.members → a ≠ tx.newSym → b ≠ tx.newSym →
      (idx a head.members < idx b head.members ↔ idx a post.members < idx b post.members)) ∧
    (tx.newSym ∉ head.members → idx tx.newSym post.members = idx tx.anchor head.members) := by
  obtain ⟨_, rfl⟩ := commitWith_some hcommit
  refine ⟨rfl, fun a ya ha h => applyTx_rank _ _ _ a ya ha h, ?_,
    fun a b ha hb han hbn => insertBefore_order _ _ a b _ ha hb han hbn,
    fun hn => idx_insertBefore_new _ _ _ hn⟩
  intro a b ya yb ha hb hya hyb he
  have h1 := applyTx_rank _ _ _ a ya ha hya
  have h2 := applyTx_rank _ _ _ b yb hb hyb
  exact idx_inj a b _ ((idx_lt_iff_mem _ _).2 ha) ((idx_lt_iff_mem _ _).2 hb) (by omega)

/-! ### 4. Progress over arbitrary concurrent HEAD traces -/

theorem stepHead_live (st : HeadState S B) (op : HeadOp S B) (s : S) (y : Sym B)
    (h : st.snap s = some y) : ∃ y', (stepHead st op).snap s = some y' := by
  cases op with
  | edit s' b =>
    by_cases hs : s = s'
    · subst hs
      exact ⟨{ y with body := b }, by simp [stepHead, h]⟩
    · exact ⟨y, by simp [stepHead, hs, h]⟩
  | insert m b anc =>
    cases hm : st.snap m with
    | some _ => exact ⟨y, by simp [stepHead, hm, h]⟩
    | none =>
      have hsm : s ≠ m := by intro e; rw [e, hm] at h; cases h
      exact ⟨y, by simp [stepHead, hm, hsm, h]⟩

theorem runTrace_live (ops : List (HeadOp S B)) : ∀ (st : HeadState S B) (s : S) (y : Sym B),
    st.snap s = some y → ∃ y', (runTrace st ops).snap s = some y' := by
  induction ops with
  | nil => intro st s y h; exact ⟨y, h⟩
  | cons op ops ih =>
    intro st s y h
    obtain ⟨y1, h1⟩ := stepHead_live st op s y h
    exact ih (stepHead st op) s y1 h1

theorem rebase_trace_progress [DecidableEq B] (st0 : HeadState S B) (ops : List (HeadOp S B))
    (tx : Tx S B)
    (hws : ∀ p ∈ tx.writes,
      (∃ b0 y, p.2.base = some b0 ∧ p.2.sym.body = b0.body ∧ st0.snap p.1 = some y) ∨
      (p.2.base = none ∧ (runTrace st0 ops).snap p.1 = none)) :
    ∃ post, commitTx (runTrace st0 ops) tx = some post := by
  have hc : (rebaseWith rebaseW (runTrace st0 ops).snap tx.writes).1 = [] := by
    apply rebaseWith_all_ok
    intro p hp
    rcases hws p hp with ⟨b0, y, hb, hbody, hy⟩ | ⟨hb, hn⟩
    · obtain ⟨y', hy'⟩ := runTrace_live ops st0 p.1 y hy
      rw [hy']
      simp [rebaseW, hb, hbody]
    · rw [hn]
      simp [rebaseW, hb]
  exact ⟨_, commitWith_eq rebaseW _ tx hc⟩

/-! ### 5. Non-vacuity witnesses and the planted bug -/

section Witness

/-- Base container: members `[1, 2, 3]` with bodies `10, 20, 30`. -/
def st0 : HeadState Nat Nat :=
  { snap := fun x => if x = 1 then some ⟨10, 0⟩ else if x = 2 then some ⟨20, 1⟩
                     else if x = 3 then some ⟨30, 2⟩ else none,
    members := [1, 2, 3] }

/-- Agent A: `create_symbol 9` before `2`. The engine stages the create plus position-only
    re-ranks of the shifted siblings `2` and `3` as FULL snapshots carrying their base bodies. -/
def txA : Tx Nat Nat :=
  { writes := [(9, ⟨⟨90, 1⟩, none⟩), (2, ⟨⟨20, 2⟩, some ⟨20, 1⟩⟩), (3, ⟨⟨30, 3⟩, some ⟨30, 2⟩⟩)],
    newSym := 9, anchor := 2 }

/-- Concurrent HEAD: agent B edits the shifted sibling `3`; agent C inserts `7` before `1`. -/
def opsBC : List (HeadOp Nat Nat) := [.edit 3 31, .insert 7 70 1]

def view (p : Option (HeadState Nat Nat)) : Option (List Nat × List (Option (Sym Nat))) :=
  p.map (fun st => (st.members, st.members.map st.snap))

theorem witness_head_has_sibling_edit : ((runTrace st0 opsBC).snap 3).map Sym.body = some 31 := by
  decide

/-- **Non-vacuity.** The mid-container insert rebases over the concurrent sibling edit and the
    concurrent insert: all three agents' changes survive, ranks are `0..4` in merged order. -/
theorem witness_rank_shift_both_survive :
    view (commitTx (runTrace st0 opsBC) txA) = some ([7, 1, 9, 2, 3],
      [some ⟨70, 0⟩, some ⟨10, 1⟩, some ⟨90, 2⟩, some ⟨20, 3⟩, some ⟨31, 4⟩]) := by
  decide

/-- **Planted bug.** Keeping the stale shifted snapshot reverts agent B's edit (`31` -> `30`)
    with no conflict reported. -/
theorem bug_stale_shift_reverts_head_edit :
    (rebaseWith rebaseWBug (runTrace st0 opsBC).snap txA.writes).1 = [] ∧
    view (commitWith rebaseWBug (runTrace st0 opsBC) txA) = some ([7, 1, 9, 2, 3],
      [some ⟨70, 0⟩, some ⟨10, 1⟩, some ⟨90, 2⟩, some ⟨20, 3⟩, some ⟨30, 4⟩]) := by
  decide

/-- Agent A inserts `9` before `2` AND edits `2`'s body to `25`. -/
def txE : Tx Nat Nat :=
  { writes := [(9, ⟨⟨90, 1⟩, none⟩), (2, ⟨⟨25, 2⟩, some ⟨20, 1⟩⟩), (3, ⟨⟨30, 3⟩, some ⟨30, 2⟩⟩)],
    newSym := 9, anchor := 2 }

/-- Agent D concurrently edits `2`'s body to `21`. -/
def opsD : List (HeadOp Nat Nat) := [.edit 2 21]

/-- **Same-symbol race fails closed.** The fixed rebase reports exactly `2` and refuses the
    commit; the planted bug silently overwrites HEAD's `21` with `25`. -/
theorem witness_same_symbol_race_fails_closed :
    (rebaseWith rebaseW (runTrace st0 opsD).snap txE.writes).1 = [2] ∧
    commitTx (runTrace st0 opsD) txE = none ∧
    view (commitWith rebaseWBug (runTrace st0 opsD) txE) = some ([1, 9, 2, 3],
      [some ⟨10, 0⟩, some ⟨90, 1⟩, some ⟨25, 2⟩, some ⟨30, 3⟩]) := by
  refine ⟨by decide, ?_, by decide⟩
  simp only [commitTx]
  exact commitWith_none rebaseW _ _ (by decide)

end Witness

end SACE.RebaseTxRankShift
