// -*- mode: Bluespec; -*-

/// SACE model 2b: stale-contract warnings (spec §4.3).
///
/// The question this model answers:
///   The server attaches warnings to an agent's next tool call, at most
///   MAX_SHOWN per reply. Can an agent ever be left believing something
///   out of date without knowing it? Is anything reported twice?
///
/// What is abstracted away:
///   - Each symbol has one version number. A "change" bumps it. That stands for
///     anything the agent should hear about: a contract, name or existence
///     change of something it read, or a newer version of something it is writing.
///   - Warnings are advisory. The commit protocol (model 1) never relies on them.
///   - Intent announcements are not modelled.
///
/// Run every check with ./check.sh warnings
module warnings {

  pure val AGENTS = Set("A", "B")
  pure val SYMS = Set("f", "g", "h")
  pure val MAX_CHANGES = 4
  pure val MAX_SHOWN = 1 // warnings shown in full per reply; the rest become "+K more"

  /// Which rule to break. "none" is the real protocol.
  const BUG: str

  // ── State ────────────────────────────────────────────────────────────────

  /// The current version of each symbol on `main`.
  var current: str -> int
  /// Server side: for each agent, the version of each symbol it has been shown.
  var recorded: str -> (str -> int)
  /// Agent side: the version of each symbol the agent has actually seen.
  var knows: str -> (str -> int)
  /// The agent's last reply ended with "+K more".
  var moreWaiting: str -> bool

  // Bookkeeping for the properties. The protocol never reads these.
  var changedSinceCall: str -> Set[str]
  var shownOnce: Set[(str, str, int)]
  var shownTwice: bool
  var changes: int

  action init = all {
    current' = SYMS.mapBy(_ => 0),
    recorded' = AGENTS.mapBy(_ => Map()),
    knows' = AGENTS.mapBy(_ => Map()),
    moreWaiting' = AGENTS.mapBy(_ => false),
    changedSinceCall' = AGENTS.mapBy(_ => Set()),
    shownOnce' = Set(),
    shownTwice' = false,
    changes' = 0,
  }

  // ── Actions ──────────────────────────────────────────────────────────────

  /// Some commit lands and changes a symbol.
  action change(s: str): bool = all {
    changes < MAX_CHANGES,
    current' = current.set(s, current.get(s) + 1),
    changedSinceCall' = AGENTS.mapBy(a => changedSinceCall.get(a).union(Set(s))),
    changes' = changes + 1,
    recorded' = recorded, knows' = knows, moreWaiting' = moreWaiting,
    shownOnce' = shownOnce, shownTwice' = shownTwice,
  }

  /// Bring a map of versions up to date for the given symbols.
  def refreshed(versions: str -> int, syms: Set[str]): str -> int =
    versions.keys().union(syms).mapBy(s =>
      if (syms.contains(s)) current.get(s) else versions.get(s))

  /// An agent makes any tool call. `reads` are the symbols the call returns
  /// (empty for a write or a search). `shown` are the warnings attached.
  action call(a: str, reads: Set[str], shown: Set[str]): bool = {
    val stale = recorded.get(a).keys().filter(s => current.get(s) != recorded.get(a).get(s))
    val warningsOff = BUG == "no warnings on read calls" and reads != Set()
    val seenNow = reads.union(shown)
    val markedAsShown =
      if (BUG == "mark overflow as shown") reads.union(stale)
      else if (BUG == "never mark as shown") reads
      else seenNow
    val reports = shown.map(s => (a, s, current.get(s)))
    all {
      // the server picks which stale items to show, up to the limit
      shown.subseteq(stale),
      if (warningsOff) shown == Set()
      else shown.size() == (if (stale.size() < MAX_SHOWN) stale.size() else MAX_SHOWN),
      knows' = knows.set(a, refreshed(knows.get(a), seenNow)),
      recorded' = recorded.set(a, refreshed(recorded.get(a), markedAsShown)),
      moreWaiting' = moreWaiting.set(a, (not(warningsOff) and stale.size() > shown.size())),
      changedSinceCall' = changedSinceCall.set(a, Set()),
      shownTwice' = (shownTwice or reports.intersect(shownOnce) != Set()),
      shownOnce' = shownOnce.union(reports),
      current' = current, changes' = changes,
    }
  }

  action anyCall(a: str): bool = {
    nondet reads = SYMS.powerset().oneOf()
    nondet shown = SYMS.powerset().oneOf()
    call(a, reads, shown)
  }

  /// A tool call that reads nothing, such as a write or a search.
  action callWithoutReading(a: str): bool = {
    nondet shown = SYMS.powerset().oneOf()
    call(a, Set(), shown)
  }

  action step = {
    nondet a = AGENTS.oneOf()
    nondet s = SYMS.oneOf()
    any { change(s), anyCall(a) }
  }

  // ── Properties ───────────────────────────────────────────────────────────

  /// 1. The server never believes an agent has seen something it has not.
  val serverNeverAhead = AGENTS.forall(a => recorded.get(a) == knows.get(a))

  /// 2. If an agent is out of date on something it read, then either that
  ///    changed after its last tool call, or its last reply said "+K more".
  ///    So an agent is never out of date without a way to know it.
  val neverSilentlyStale = AGENTS.forall(a =>
    knows.get(a).keys().forall(s =>
      knows.get(a).get(s) == current.get(s)
        or changedSinceCall.get(a).contains(s)
        or moreWaiting.get(a)))

  /// 3. The same change is never reported to the same agent twice.
  val neverShownTwice = not(shownTwice)

  /// 4. An agent that keeps making tool calls ends up fully up to date from
  ///    the warnings alone, even if it never reads anything again.
  ///    (Changes stop eventually because the model caps them.)
  temporal catchesUp =
    weakFair(callWithoutReading("A"), (current, recorded, knows, moreWaiting,
                                       changedSinceCall, shownOnce, shownTwice, changes)) implies
      eventually(always(knows.get("A").keys().forall(s =>
        knows.get("A").get(s) == current.get(s))))

  // ── Sanity checks: each must be VIOLATED on the real protocol ────────────

  val neverWarns = shownOnce == Set()
  val neverSaysMore = AGENTS.forall(a => not(moreWaiting.get(a)))
}

module real             { import warnings(BUG = "none").* }
module bugMarkOverflow  { import warnings(BUG = "mark overflow as shown").* }
module bugNoWarnOnRead  { import warnings(BUG = "no warnings on read calls").* }
module bugNeverMark     { import warnings(BUG = "never mark as shown").* }
