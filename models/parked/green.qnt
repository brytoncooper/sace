// -*- mode: Bluespec; -*-

/// SACE model 2a: the `green` ref (spec §5.8).
///
/// The question this model answers:
///   Commits land on `main` before their tests have run. Can `green` ever point
///   at a broken snapshot, can a good commit be reverted, and does `main`
///   always get back to green (or raise an escalation)?
///
/// What is abstracted away:
///   - A commit is either good or introduces one defect. The defect is named
///     after the commit that introduced it (its index on `main`).
///   - Running a commit's tests on a snapshot always catches that commit's own
///     defect if it is still there. It may or may not notice other open defects.
///   - Agents are free to never fix anything. Only the system is guaranteed to act.
///
/// Run every check with ./check.sh green
module green {

  pure val MAX_AGENT_COMMITS = 3

  /// Which rule to break. "none" is the real protocol.
  const BUG: str

  // ── State ────────────────────────────────────────────────────────────────

  /// open[k] = the defects present in snapshot k. Snapshot 0 is the clean start.
  var open: List[Set[int]]
  /// For a revert commit: the commit it reverted.
  var undoes: int -> int
  /// clearedAt[i] = k: commit i's tests passed when run on snapshot k.
  var clearedAt: int -> int
  /// Culprits with an open fix-forward task.
  var tasks: Set[int]
  /// Culprits handed to a human because the system could not revert them.
  var escalated: Set[int]
  var green: int

  // Bookkeeping for the properties. The protocol never reads these.
  var agentCommits: int
  var reverted: Set[int]
  var seen: Set[str]

  val tip = open.length() - 1
  val commits = 1.to(tip)

  pure def least(s: Set[int]): int = s.fold(1000, (m, x) => if (x < m) x else m)

  action init = all {
    open' = [Set()],
    undoes' = Map(),
    clearedAt' = Map(),
    tasks' = Set(),
    escalated' = Set(),
    green' = 0,
    agentCommits' = 0,
    reverted' = Set(),
    seen' = Set(),
  }

  // ── Agent actions (never guaranteed to happen) ───────────────────────────

  /// An agent lands ordinary work. It may introduce a defect.
  action land(bad: bool): bool = all {
    agentCommits < MAX_AGENT_COMMITS,
    open' = open.append(open[tip].union(if (bad) Set(tip + 1) else Set())),
    agentCommits' = agentCommits + 1,
    undoes' = undoes, clearedAt' = clearedAt, tasks' = tasks, escalated' = escalated,
    green' = green, reverted' = reverted, seen' = seen,
  }

  /// An agent fixes a culprit it was told about. The fix may itself be bad.
  action fix(culprit: int, bad: bool): bool = all {
    tasks.union(escalated).contains(culprit),
    agentCommits < MAX_AGENT_COMMITS,
    open' = open.append(open[tip].exclude(Set(culprit)).union(if (bad) Set(tip + 1) else Set())),
    agentCommits' = agentCommits + 1,
    tasks' = tasks.exclude(Set(culprit)),
    escalated' = escalated.exclude(Set(culprit)),
    seen' = seen.union(Set("fixed forward")),
    undoes' = undoes, clearedAt' = clearedAt, green' = green, reverted' = reverted,
  }

  // ── System actions (guaranteed to keep happening) ────────────────────────

  /// Run commit i's tests on the newest snapshot.
  /// `alsoNoticed` are other open defects this run happens to catch.
  action test(i: int, alsoNoticed: Set[int]): bool = {
    val ownDefect = Set(i).intersect(open[tip])
    val failures = ownDefect.union(alsoNoticed)
    // Bisecting finds the earliest commit responsible.
    val culprit = if (BUG == "blame the failing commit") i else least(failures)
    val isRevert = undoes.keys().contains(culprit)
    all {
      commits.contains(i),
      not(clearedAt.keys().contains(i)),
      alsoNoticed.subseteq(open[tip].exclude(Set(i))),
      if (failures == Set()) all {
        clearedAt' = clearedAt.put(i, tip),
        tasks' = tasks, escalated' = escalated,
      } else if (tasks.union(escalated).contains(culprit)) all {
        clearedAt' = clearedAt, tasks' = tasks, escalated' = escalated,
      } else if (isRevert and BUG != "revert a revert") all {
        // A failed revert is never reverted again: that would bring the
        // original defect back. A human decides.
        clearedAt' = clearedAt, tasks' = tasks, escalated' = escalated.union(Set(culprit)),
      } else all {
        clearedAt' = clearedAt, tasks' = tasks.union(Set(culprit)), escalated' = escalated,
      },
      open' = open, undoes' = undoes, green' = green,
      agentCommits' = agentCommits, reverted' = reverted, seen' = seen,
    }
  }

  /// The fix-forward window ran out: revert the culprit.
  /// The revert is a normal commit, so it can be rejected, and it can be bad.
  action revert(culprit: int, outcome: str): bool = {
    val undoingARevert = undoes.keys().contains(culprit)
    val broughtBack = if (undoingARevert) Set(undoes.get(culprit)) else Set()
    all {
      BUG != "never revert",
      tasks.contains(culprit),
      tasks' = tasks.exclude(Set(culprit)),
      if (outcome == "rejected") all {
        escalated' = escalated.union(Set(culprit)),
        open' = open, undoes' = undoes, reverted' = reverted,
        seen' = seen.union(Set("revert rejected")),
      } else all {
        open' = open.append(
          open[tip].exclude(Set(culprit)).union(broughtBack)
            .union(if (outcome == "lands bad") Set(tip + 1) else Set())),
        undoes' = undoes.put(tip + 1, culprit),
        reverted' = reverted.union(Set(culprit)),
        escalated' = escalated,
        seen' = seen.union(Set("revert landed")),
      },
      clearedAt' = clearedAt, green' = green, agentCommits' = agentCommits,
    }
  }

  /// Move `green` forward to snapshot j.
  /// Rule: every commit after `green` up to j has had its tests pass on a
  /// snapshot no later than j.
  action advance(j: int): bool = all {
    commits.contains(j),
    BUG == "green can move back" or j > green,
    if (BUG == "advance on own verdict") clearedAt.keys().contains(j)
    else (green + 1).to(j).forall(i =>
      clearedAt.keys().contains(i) and clearedAt.get(i) <= j),
    green' = j,
    seen' = if (j < green) seen.union(Set("green moved back")) else seen,
    open' = open, undoes' = undoes, clearedAt' = clearedAt, tasks' = tasks,
    escalated' = escalated, agentCommits' = agentCommits, reverted' = reverted,
  }

  action agentStep = {
    nondet bad = Set(true, false).oneOf()
    nondet culprit = 1.to(2 * MAX_AGENT_COMMITS).oneOf()
    any { land(bad), fix(culprit, bad) }
  }

  action systemStep = {
    nondet i = 1.to(2 * MAX_AGENT_COMMITS).oneOf()
    nondet noticed = open[tip].powerset().oneOf()
    nondet outcome = Set("lands", "lands bad", "rejected").oneOf()
    any { test(i, noticed), revert(i, outcome), advance(i) }
  }

  action step = any { agentStep, systemStep }

  // ── Properties ───────────────────────────────────────────────────────────

  /// 1. The snapshot at `green` has no defect.
  val greenIsClean = open[green] == Set()

  /// 2. Only commits that really introduced a defect are ever reverted.
  val onlyCulpritsReverted = reverted.forall(c => open[c].contains(c))

  /// 3. `green` never moves backwards.
  val greenNeverGoesBack = not(seen.contains("green moved back"))

  /// 4. `main` never stays red silently. As long as the system keeps running,
  ///    `green` catches up with `main`, or a human has been asked to step in.
  ///    (Agents stop landing eventually because the model caps their commits.)
  temporal mainRecovers =
    weakFair(systemStep, (open, undoes, clearedAt, tasks, escalated, green,
                          agentCommits, reverted, seen)) implies
      eventually(always(green == tip or escalated != Set()))

  // ── Sanity checks: each must be VIOLATED on the real protocol ────────────

  val neverRevertLands = not(seen.contains("revert landed"))
  val neverRevertRejected = not(seen.contains("revert rejected"))
  val neverFixedForward = not(seen.contains("fixed forward"))
  /// `green` never gets past a commit that was once broken.
  val greenNeverPassesABadCommit = 1.to(green).forall(c => not(open[c].contains(c)))
}

module real                 { import green(BUG = "none").* }
module bugAdvanceOwnVerdict { import green(BUG = "advance on own verdict").* }
module bugBlameFailing      { import green(BUG = "blame the failing commit").* }
module bugRevertARevert     { import green(BUG = "revert a revert").* }
module bugNeverRevert       { import green(BUG = "never revert").* }
module bugGreenMovesBack    { import green(BUG = "green can move back").* }
