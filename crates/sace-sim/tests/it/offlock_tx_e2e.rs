//! Off-lock transaction staging & `preview_tx` under a seeded DST (issue #64, Part 3;
//! `models/offlock_tx_staging.qnt`, `proofs/SACE/OfflockTxStaging.lean`).
//!
//! [`Runtime`] is an executable REFERENCE implementation of the protocol the Quint model and the
//! Lean proof verify: the inner mutex is taken only for brief critical sections, and every
//! tx-scoped operation is split into two halves with the expensive work (adapter parsing,
//! derived writes, preview projection, commit validation) between them, OFF the lock, on a
//! snapshot:
//!
//! * `start_stage` refuses (`TxBusy`) unless the tx is open, not `Mutating`, not `Committing`;
//!   `finish_stage` re-checks the tx is still open, installs `snapshot ∪ {write}` and acks.
//! * `start_preview` refuses while `Committing`; `finish_preview` is read-only.
//! * `start_commit` refuses unless open, not `Mutating`, not `Committing`; `finish_commit`
//!   lands the snapshot (or fails and keeps the tx open with its writes).
//! * `abort` / `reap` refuse while `Committing`, but close a tx that is `Mutating` or
//!   `Previewing` off-lock; the late `finish_stage` must then be rejected.
//!
//! A seeded `SplitMix64` scheduler interleaves 64 logical agents (plus a lease reaper) over a
//! shared runtime, deliberately aiming agents at OTHER agents' txs (same-tx `Mutating` vs
//! `Committing` collisions, abort during another agent's off-lock stage), and checks every
//! invariant of the model after EVERY step. Each planted Quint bug is re-planted here and must
//! be caught by its target invariant on fixed seeds.

use sace_sim::SplitMix64;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// One planted bug from `models/offlock_tx_staging.qnt` (or none: the real protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bug {
    None,
    /// `start_stage` skips the per-tx `Mutating`/`Committing` guard.
    NoMutatingGuard,
    /// `finish_stage` does not re-check that the tx survived the off-lock work.
    ResurrectAfterAbort,
    /// `start_stage` keeps the runtime lock across the off-lock work.
    HoldLockOffLock,
    /// `finish_preview` writes its cloned snapshot back into the tx.
    PreviewWriteback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Open,
    Aborted,
    Committed,
}

/// Why a brief critical section refused to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The tx itself is `Mutating` / `Committing` (retryable).
    TxBusy,
    /// The tx is aborted / reaped / committed (or unknown).
    Gone,
    /// ANOTHER tx holds the runtime lock across its off-lock work (only under a planted bug).
    Blocked,
}

#[derive(Debug, Clone)]
struct TxRec {
    status: Status,
    version: u64,
    staged: BTreeSet<u64>,
    /// In-flight off-lock stages (`> 1` only when the guard is missing).
    mutating: u32,
    committing: bool,
    previews: u32,
}

#[derive(Debug, Clone, Default)]
struct Inner {
    txs: BTreeMap<u64, TxRec>,
    head: BTreeSet<u64>,
    next_tx: u64,
    /// Tx holding the runtime lock between two steps (always `None` in the real protocol).
    lock_holder: Option<u64>,
}

impl Inner {
    fn lock_free_for(&self, tx: u64) -> Result<(), Refusal> {
        match self.lock_holder {
            Some(holder) if holder != tx => Err(Refusal::Blocked),
            _ => Ok(()),
        }
    }

    fn open_tx(&mut self, tx: u64) -> Result<&mut TxRec, Refusal> {
        self.lock_free_for(tx)?;
        match self.txs.get_mut(&tx) {
            Some(rec) if rec.status == Status::Open => Ok(rec),
            _ => Err(Refusal::Gone),
        }
    }
}

/// Snapshot handed to the off-lock half of a stage.
#[derive(Debug, Clone)]
struct StageTicket {
    tx: u64,
    write: u64,
    version: u64,
    base: BTreeSet<u64>,
}

#[derive(Debug, Clone)]
struct PreviewTicket {
    tx: u64,
    view: BTreeSet<u64>,
}

#[derive(Debug, Clone)]
struct CommitTicket {
    tx: u64,
    snapshot: BTreeSet<u64>,
}

/// The shared repo runtime: every method is ONE brief critical section.
#[derive(Debug)]
struct Runtime {
    inner: Mutex<Inner>,
    bug: Bug,
}

impl Runtime {
    fn new(bug: Bug) -> Self {
        Self {
            inner: Mutex::new(Inner {
                next_tx: 1,
                ..Inner::default()
            }),
            bug,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self) -> Inner {
        self.lock().clone()
    }

    fn begin_tx(&self) -> Result<u64, Refusal> {
        let mut inner = self.lock();
        let tx = inner.next_tx;
        inner.lock_free_for(tx)?;
        inner.next_tx += 1;
        inner.txs.insert(
            tx,
            TxRec {
                status: Status::Open,
                version: 0,
                staged: BTreeSet::new(),
                mutating: 0,
                committing: false,
                previews: 0,
            },
        );
        Ok(tx)
    }

    fn start_stage(&self, tx: u64, write: u64) -> Result<StageTicket, Refusal> {
        let mut inner = self.lock();
        let guarded = self.bug != Bug::NoMutatingGuard;
        let rec = inner.open_tx(tx)?;
        if guarded && (rec.mutating > 0 || rec.committing) {
            return Err(Refusal::TxBusy);
        }
        rec.mutating += 1;
        let ticket = StageTicket {
            tx,
            write,
            version: rec.version,
            base: rec.staged.clone(),
        };
        if self.bug == Bug::HoldLockOffLock {
            inner.lock_holder = Some(tx);
        }
        Ok(ticket)
    }

    /// Install the off-lock result. `Ok` = the write is acknowledged to the client.
    fn finish_stage(&self, ticket: &StageTicket) -> Result<(), Refusal> {
        let mut inner = self.lock();
        inner.lock_free_for(ticket.tx)?;
        if inner.lock_holder == Some(ticket.tx) {
            inner.lock_holder = None;
        }
        let recheck = self.bug != Bug::ResurrectAfterAbort;
        let Some(rec) = inner.txs.get_mut(&ticket.tx) else {
            return Err(Refusal::Gone);
        };
        rec.mutating = rec.mutating.saturating_sub(1);
        if recheck && rec.status != Status::Open {
            return Err(Refusal::Gone);
        }
        let mut staged = ticket.base.clone();
        staged.insert(ticket.write);
        rec.status = Status::Open;
        rec.staged = staged;
        rec.version = ticket.version + 1;
        Ok(())
    }

    fn start_preview(&self, tx: u64) -> Result<PreviewTicket, Refusal> {
        let mut inner = self.lock();
        let rec = inner.open_tx(tx)?;
        if rec.committing {
            return Err(Refusal::TxBusy);
        }
        rec.previews += 1;
        Ok(PreviewTicket {
            tx,
            view: rec.staged.clone(),
        })
    }

    /// The projected preview (its tx view over the committed head).
    fn finish_preview(&self, ticket: &PreviewTicket) -> Result<BTreeSet<u64>, Refusal> {
        let mut inner = self.lock();
        inner.lock_free_for(ticket.tx)?;
        let write_back = self.bug == Bug::PreviewWriteback;
        let head = inner.head.clone();
        if let Some(rec) = inner.txs.get_mut(&ticket.tx) {
            rec.previews = rec.previews.saturating_sub(1);
            if write_back && rec.status == Status::Open {
                rec.staged.clone_from(&ticket.view);
            }
        }
        Ok(head.union(&ticket.view).copied().collect())
    }

    fn start_commit(&self, tx: u64) -> Result<CommitTicket, Refusal> {
        let mut inner = self.lock();
        let rec = inner.open_tx(tx)?;
        if rec.mutating > 0 || rec.committing {
            return Err(Refusal::TxBusy);
        }
        rec.committing = true;
        Ok(CommitTicket {
            tx,
            snapshot: rec.staged.clone(),
        })
    }

    /// `Ok(true)` = landed and closed; `Ok(false)` = failed validation, tx survives.
    fn finish_commit(&self, ticket: &CommitTicket, valid: bool) -> Result<bool, Refusal> {
        let mut inner = self.lock();
        inner.lock_free_for(ticket.tx)?;
        let Some(rec) = inner.txs.get_mut(&ticket.tx) else {
            return Err(Refusal::Gone);
        };
        rec.committing = false;
        if rec.status != Status::Open {
            return Err(Refusal::Gone);
        }
        if !valid {
            return Ok(false);
        }
        rec.status = Status::Committed;
        rec.staged.clear();
        inner.head.extend(ticket.snapshot.iter().copied());
        Ok(true)
    }

    /// `abort_tx` (agent) and `reap_tx` (lease reaper) share this critical section.
    fn close(&self, tx: u64) -> Result<(), Refusal> {
        let mut inner = self.lock();
        let rec = inner.open_tx(tx)?;
        if rec.committing {
            return Err(Refusal::TxBusy);
        }
        rec.status = Status::Aborted;
        rec.staged.clear();
        Ok(())
    }

    // Guard probes (read-only): exactly the guards of the critical sections above.
    fn can_begin(&self) -> bool {
        let inner = self.lock();
        inner.lock_free_for(inner.next_tx).is_ok()
    }

    fn can_start_stage_and_commit(&self, tx: u64) -> bool {
        let inner = self.lock();
        inner.lock_free_for(tx).is_ok()
            && inner
                .txs
                .get(&tx)
                .is_some_and(|r| r.status == Status::Open && r.mutating == 0 && !r.committing)
    }

    fn can_close(&self, tx: u64) -> bool {
        let inner = self.lock();
        inner.lock_free_for(tx).is_ok()
            && inner
                .txs
                .get(&tx)
                .is_some_and(|r| r.status == Status::Open && !r.committing)
    }
}

/// The invariant that failed, with the step it failed at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    LostStagedWrite {
        step: usize,
        tx: u64,
        write: u64,
    },
    MutatingAndCommitting {
        step: usize,
        tx: u64,
    },
    Resurrected {
        step: usize,
        tx: u64,
    },
    CrossTxBlocked {
        step: usize,
        busy: u64,
        blocked: u64,
    },
    PreviewNotPure {
        step: usize,
        tx: u64,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// How often each interesting interleaving was exercised (non-vacuity).
#[derive(Debug, Clone, Copy, Default)]
struct Coverage {
    steps: usize,
    stages_acked: usize,
    tx_busy: usize,
    late_stage_rejected: usize,
    abort_during_offlock_stage: usize,
    commits_landed: usize,
    commits_failed: usize,
    commit_while_other_mutating: usize,
    preview_while_other_mutating: usize,
    same_tx_collisions: usize,
}

impl Coverage {
    fn add(&mut self, o: &Self) {
        self.steps += o.steps;
        self.stages_acked += o.stages_acked;
        self.tx_busy += o.tx_busy;
        self.late_stage_rejected += o.late_stage_rejected;
        self.abort_during_offlock_stage += o.abort_during_offlock_stage;
        self.commits_landed += o.commits_landed;
        self.commits_failed += o.commits_failed;
        self.commit_while_other_mutating += o.commit_while_other_mutating;
        self.preview_while_other_mutating += o.preview_while_other_mutating;
        self.same_tx_collisions += o.same_tx_collisions;
    }
}

#[derive(Debug)]
enum Pending {
    Stage(StageTicket),
    Preview(PreviewTicket),
    Commit(CommitTicket),
}

#[derive(Debug, Default)]
struct Agent {
    tx: Option<u64>,
    pending: Option<Pending>,
}

/// Ghost state the oracle keeps beside the runtime.
#[derive(Debug, Default)]
struct Ghost {
    acked: BTreeMap<u64, BTreeSet<u64>>,
    terminated: BTreeSet<u64>,
}

const AGENTS: usize = 64;

/// Which invariants the oracle checks (all of them, unless a test isolates one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Checks {
    All,
    /// Mute `invNoMutatingAndCommitting` so the lost write it leads to is observed.
    AllButExclusion,
}

/// Run one seeded schedule of `steps` steps; `Err` = first invariant violation.
fn run_schedule(seed: u64, steps: usize, bug: Bug, checks: Checks) -> Result<Coverage, Violation> {
    let rt = Runtime::new(bug);
    let mut rng = SplitMix64::new(0x5ace_0064 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut agents: Vec<Agent> = (0..AGENTS).map(|_| Agent::default()).collect();
    let mut ghost = Ghost::default();
    let mut cov = Coverage::default();
    let mut next_write: u64 = 1;

    for step in 0..steps {
        cov.steps += 1;
        let before = rt.snapshot();
        let mut preview_step: Option<u64> = None;

        if rng.gen_range(20) == 0 {
            // Lease reaper: expire a random open tx (refused while it commits).
            if let Some(tx) = pick_open_tx(&before, &mut rng) {
                let mutating = before.txs[&tx].mutating > 0;
                if rt.close(tx).is_ok() {
                    ghost.terminated.insert(tx);
                    if mutating {
                        cov.abort_during_offlock_stage += 1;
                    }
                } else {
                    cov.tx_busy += 1;
                }
            }
        } else {
            let a = rng.gen_range(AGENTS);
            match agents[a].pending.take() {
                Some(Pending::Stage(ticket)) => match rt.finish_stage(&ticket) {
                    Ok(()) => {
                        if ghost.terminated.contains(&ticket.tx) {
                            return Err(Violation::Resurrected {
                                step,
                                tx: ticket.tx,
                            });
                        }
                        ghost
                            .acked
                            .entry(ticket.tx)
                            .or_default()
                            .insert(ticket.write);
                        cov.stages_acked += 1;
                    }
                    Err(Refusal::Gone) => cov.late_stage_rejected += 1,
                    Err(_) => agents[a].pending = Some(Pending::Stage(ticket)),
                },
                Some(Pending::Preview(ticket)) => {
                    preview_step = Some(ticket.tx);
                    if rt.finish_preview(&ticket).is_err() {
                        agents[a].pending = Some(Pending::Preview(ticket));
                    }
                }
                Some(Pending::Commit(ticket)) => {
                    let valid = rng.gen_range(4) != 0;
                    let others_mutating = before
                        .txs
                        .iter()
                        .any(|(t, r)| *t != ticket.tx && r.mutating > 0);
                    match rt.finish_commit(&ticket, valid) {
                        Ok(true) => {
                            ghost.terminated.insert(ticket.tx);
                            cov.commits_landed += 1;
                            if others_mutating {
                                cov.commit_while_other_mutating += 1;
                            }
                        }
                        Ok(false) => cov.commits_failed += 1,
                        Err(Refusal::Gone) => {}
                        Err(_) => agents[a].pending = Some(Pending::Commit(ticket)),
                    }
                }
                None => {
                    start_op(
                        &rt,
                        &before,
                        &mut rng,
                        &mut agents,
                        a,
                        &mut ghost,
                        &mut cov,
                        &mut next_write,
                        &mut preview_step,
                    );
                }
            }
        }

        let after = rt.snapshot();
        check_invariants(step, &rt, &before, &after, &ghost, preview_step, checks)?;
    }
    Ok(cov)
}

fn pick_open_tx(inner: &Inner, rng: &mut SplitMix64) -> Option<u64> {
    let open: Vec<u64> = inner
        .txs
        .iter()
        .filter(|(_, r)| r.status == Status::Open)
        .map(|(t, _)| *t)
        .collect();
    (!open.is_empty()).then(|| open[rng.gen_range(open.len())])
}

/// Idle agent `a` starts a new operation: on its own tx, or (adversarially) on another's.
#[expect(
    clippy::too_many_arguments,
    reason = "test scheduler step threading the oracle's state"
)]
fn start_op(
    rt: &Runtime,
    before: &Inner,
    rng: &mut SplitMix64,
    agents: &mut [Agent],
    a: usize,
    ghost: &mut Ghost,
    cov: &mut Coverage,
    next_write: &mut u64,
    preview_step: &mut Option<u64>,
) {
    let own_open = agents[a]
        .tx
        .filter(|t| before.txs.get(t).is_some_and(|r| r.status == Status::Open));
    let foreign = if rng.gen_range(3) == 0 {
        pick_open_tx(before, rng)
    } else {
        None
    };
    let Some(tx) = foreign.or(own_open) else {
        if let Ok(tx) = rt.begin_tx() {
            agents[a].tx = Some(tx);
        }
        return;
    };
    if foreign.is_some_and(|f| Some(f) != own_open) {
        cov.same_tx_collisions += 1;
    }
    let others_mutating = before.txs.iter().any(|(t, r)| *t != tx && r.mutating > 0);
    let res = match rng.gen_range(10) {
        0..=4 => {
            let write = *next_write;
            *next_write += 1;
            rt.start_stage(tx, write)
                .map(|t| agents[a].pending = Some(Pending::Stage(t)))
        }
        5 | 6 => rt.start_preview(tx).map(|t| {
            *preview_step = Some(tx);
            if others_mutating {
                cov.preview_while_other_mutating += 1;
            }
            agents[a].pending = Some(Pending::Preview(t));
        }),
        7 | 8 => rt
            .start_commit(tx)
            .map(|t| agents[a].pending = Some(Pending::Commit(t))),
        _ => {
            let mutating = before.txs[&tx].mutating > 0;
            rt.close(tx).map(|()| {
                ghost.terminated.insert(tx);
                if mutating {
                    cov.abort_during_offlock_stage += 1;
                }
            })
        }
    };
    if res == Err(Refusal::TxBusy) {
        cov.tx_busy += 1;
    }
}

/// Every invariant of `models/offlock_tx_staging.qnt`, checked after every step.
fn check_invariants(
    step: usize,
    rt: &Runtime,
    before: &Inner,
    after: &Inner,
    ghost: &Ghost,
    preview_step: Option<u64>,
    checks: Checks,
) -> Result<(), Violation> {
    for (&tx, rec) in &after.txs {
        // invNoLostStagedWrites
        if let Some(acked) = ghost.acked.get(&tx) {
            let kept = match rec.status {
                Status::Open => Some(&rec.staged),
                Status::Committed => Some(&after.head),
                Status::Aborted => None,
            };
            if let Some(kept) = kept
                && let Some(&write) = acked.iter().find(|w| !kept.contains(w))
            {
                return Err(Violation::LostStagedWrite { step, tx, write });
            }
        }
        // invNoMutatingAndCommitting
        if checks == Checks::All && rec.mutating > 0 && rec.committing {
            return Err(Violation::MutatingAndCommitting { step, tx });
        }
        // invAbortedNeverResurrects
        if ghost.terminated.contains(&tx) && rec.status == Status::Open {
            return Err(Violation::Resurrected { step, tx });
        }
    }
    // invCrossTxIndependence: while t1 is off-lock (Mutating / Previewing), every OTHER tx's
    // guards are exactly what its own record allows. Guards are tx-local, so each open tx is
    // probed once against the set of busy txs.
    let busy: Vec<u64> = after
        .txs
        .iter()
        .filter(|(_, r)| r.mutating > 0 || r.previews > 0)
        .map(|(t, _)| *t)
        .collect();
    if let Some(&first_busy) = busy.first() {
        if !rt.can_begin() {
            return Err(Violation::CrossTxBlocked {
                step,
                busy: first_busy,
                blocked: after.next_tx,
            });
        }
        for (&other, r2) in after.txs.iter().filter(|(_, r)| r.status == Status::Open) {
            let Some(&t1) = busy.iter().find(|&&b| b != other) else {
                continue;
            };
            let blocked = (!r2.committing && !rt.can_close(other))
                || (r2.mutating == 0 && !r2.committing && !rt.can_start_stage_and_commit(other));
            if blocked {
                return Err(Violation::CrossTxBlocked {
                    step,
                    busy: t1,
                    blocked: other,
                });
            }
        }
    }
    // invPreviewPurity: a preview step changes no staged set and not the head.
    if let Some(tx) = preview_step {
        let staged = |i: &Inner| -> BTreeMap<u64, BTreeSet<u64>> {
            i.txs.iter().map(|(t, r)| (*t, r.staged.clone())).collect()
        };
        if before.head != after.head || staged(before) != staged(after) {
            return Err(Violation::PreviewNotPure { step, tx });
        }
    }
    Ok(())
}

const SEEDS: u64 = 64;
const STEPS: usize = 2_000;

#[test]
fn offlock_tx_dst_holds_every_invariant_after_every_step() {
    let mut total = Coverage::default();
    for seed in 0..SEEDS {
        match run_schedule(seed, STEPS, Bug::None, Checks::All) {
            Ok(cov) => total.add(&cov),
            Err(v) => panic!("seed {seed}: invariant violated: {v}"),
        }
    }
    println!("offlock_tx DST coverage over {SEEDS} seeds x {STEPS} steps: {total:?}");
    assert_eq!(total.steps, usize::try_from(SEEDS).unwrap() * STEPS);
    // Non-vacuity: every adversarial interleaving actually happened.
    assert!(total.stages_acked > 0, "{total:?}");
    assert!(total.tx_busy > 0, "no TxBusy refusal: {total:?}");
    assert!(
        total.late_stage_rejected > 0,
        "no late finish_stage: {total:?}"
    );
    assert!(
        total.abort_during_offlock_stage > 0,
        "no abort/reap during an off-lock stage: {total:?}"
    );
    assert!(total.commits_landed > 0, "{total:?}");
    assert!(total.commits_failed > 0, "{total:?}");
    assert!(total.commit_while_other_mutating > 0, "{total:?}");
    assert!(total.preview_while_other_mutating > 0, "{total:?}");
    assert!(total.same_tx_collisions > 0, "{total:?}");
}

#[test]
fn offlock_tx_dst_is_deterministic_per_seed() {
    for seed in [0, 7, 63] {
        let a = run_schedule(seed, STEPS, Bug::None, Checks::All).unwrap();
        let b = run_schedule(seed, STEPS, Bug::None, Checks::All).unwrap();
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "seed {seed} replays differently"
        );
    }
}

/// First violation of `bug` over the fixed seeds (the DST must find it deterministically).
fn first_violation(bug: Bug) -> Violation {
    (0..SEEDS)
        .find_map(|seed| run_schedule(seed, STEPS, bug, Checks::All).err())
        .unwrap_or_else(|| panic!("planted bug {bug:?} was NOT caught by any seed"))
}

#[test]
fn planted_bug_no_mutating_guard_loses_a_staged_write() {
    let v = first_violation(Bug::NoMutatingGuard);
    assert!(
        matches!(
            v,
            Violation::LostStagedWrite { .. } | Violation::MutatingAndCommitting { .. }
        ),
        "{v}"
    );
    // With the exclusion check muted, the race must surface as an acknowledged write that is
    // lost (two racing stages, or a stage racing a landing commit).
    let lost = (0..SEEDS).find_map(|seed| {
        run_schedule(seed, STEPS, Bug::NoMutatingGuard, Checks::AllButExclusion).err()
    });
    assert!(
        matches!(lost, Some(Violation::LostStagedWrite { .. })),
        "no-guard race never lost an acknowledged write: {lost:?}"
    );
}

#[test]
fn planted_bug_resurrect_after_abort_is_caught() {
    let v = first_violation(Bug::ResurrectAfterAbort);
    assert!(matches!(v, Violation::Resurrected { .. }), "{v}");
}

#[test]
fn planted_bug_hold_lock_offlock_blocks_other_txs() {
    let v = first_violation(Bug::HoldLockOffLock);
    assert!(matches!(v, Violation::CrossTxBlocked { .. }), "{v}");
}

#[test]
fn planted_bug_preview_writeback_is_caught() {
    let v = first_violation(Bug::PreviewWriteback);
    assert!(
        matches!(
            v,
            Violation::PreviewNotPure { .. } | Violation::LostStagedWrite { .. }
        ),
        "{v}"
    );
}
