/// Formal model for #173. Guard and fast are distinct supervisors for each lightweight
/// language. Worker aliases address the same guard slot. The supervisor mutex covers
/// spawn, the RPC and process retirement; idle reaping takes it with try_lock.
///
/// The registry's PendingOpen is separate from the stdio mutex. Each follower observes
/// the result published by OpenFlight::drop, including errors and unwind. The model
/// tracks one pending cell and two followers. Cells for later attempts are independent.
module adapter_residency {
  const REAP_BUSY: bool

  pure val Languages = Set("python", "quint")
  pure val Lanes = Set("guard", "fast")
  pure val SlotIds = tuples(Languages, Lanes)
  pure val SlotCap = 2
  pure val IdleTTL = 2
  pure val Followers = Set("a", "b")

  type Slot = { phase: str, borrowed: bool, hasPid: bool, idleAge: int }
  type Flight = { phase: str, followers: str -> str }

  var slots: (str, str) -> Slot
  var flight: Flight

  pure val sleeping: Slot = { phase: "Sleeping", borrowed: false, hasPid: false, idleAge: 0 }
  pure val starting: Slot = { ...sleeping, phase: "Starting" }
  pure val warm: Slot = { ...sleeping, phase: "Warm", hasPid: true }
  pure val reaping: Slot = { ...warm, phase: "Reaping" }

  action init = all {
    slots' = SlotIds.mapBy(_ => sleeping),
    flight' = { phase: "Idle", followers: Followers.mapBy(_ => "Absent") },
  }

  action updateSlot(id: (str, str), updated: Slot): bool = all {
    slots' = slots.set(id, updated),
    flight' = flight,
  }

  action slotStep(id: (str, str)): bool = {
    val slot = slots.get(id)
    any {
      all { slot.phase == "Sleeping", updateSlot(id, starting) },
      // On spawn failure any partially launched child has already been collected.
      all { slot.phase == "Starting", updateSlot(id, warm) },
      all { slot.phase == "Starting", updateSlot(id, sleeping) },
      all { slot.phase == "Warm", not(slot.borrowed),
        updateSlot(id, { ...slot, borrowed: true }) },
      all { slot.phase == "Warm", slot.borrowed, updateSlot(id, warm) },
      all { slot.phase == "Warm", not(slot.borrowed), slot.idleAge < IdleTTL,
        updateSlot(id, { ...slot, idleAge: slot.idleAge + 1 }) },
      all { slot.phase == "Warm", slot.idleAge == IdleTTL,
        (not(slot.borrowed) or REAP_BUSY),
        updateSlot(id, { ...reaping, borrowed: slot.borrowed }) },
      // Crash detection aborts the borrower before the retired child is collected.
      all { slot.phase == "Warm", slot.borrowed, updateSlot(id, reaping) },
      collect(id),
    }
  }

  action collect(id: (str, str)): bool = all {
    slots.get(id).phase == "Reaping",
    updateSlot(id, sleeping),
  }

  action updateFlight(updated: Flight): bool = all {
    slots' = slots,
    flight' = updated,
  }

  action publish(result: str): bool = all {
    flight.phase == "Opening",
    updateFlight({
      phase: result,
      followers: Followers.mapBy(f =>
        if (flight.followers.get(f) == "Waiting") result else "Absent"),
    }),
  }

  action settleFlight = any { publish("Opened"), publish("Failed") }

  action flightStep = any {
    all { flight.phase == "Idle", updateFlight({ ...flight, phase: "Opening" }) },
    {
      nondet f = Followers.oneOf()
      all {
        flight.phase == "Opening",
        flight.followers.get(f) == "Absent",
        updateFlight({ ...flight, followers: flight.followers.set(f, "Waiting") }),
      }
    },
    settleFlight,
  }

  action step = any {
    { nondet id = SlotIds.oneOf() slotStep(id) },
    flightStep,
  }

  val SlotCapRespected = Languages.forall(lang =>
    SlotIds.filter(id => id._1 == lang and
      Set("Starting", "Warm").contains(slots.get(id).phase)).size() <= SlotCap)

  val NoUseAfterReap = SlotIds.forall(id => {
    val slot = slots.get(id)
    slot.borrowed implies (slot.phase == "Warm" and slot.hasPid)
  })

  val SingleFlightNoDeadlock = Followers.forall(f => {
    val status = flight.followers.get(f)
    (status == "Waiting" implies flight.phase == "Opening") and
    (Set("Opened", "Failed").contains(status) implies status == flight.phase)
  })

  val NoZombieLeak = SlotIds.forall(id => {
    val slot = slots.get(id)
    slot.hasPid == Set("Warm", "Reaping").contains(slot.phase)
  })

  // Progress assumes scheduling for the opener and cleanup, and completion of the
  // OS operations they perform. Arbitrary RPCs need not respond within a deadline.
  temporal FlightSettles = weakFair(settleFlight, (slots, flight)) implies
    always(flight.phase == "Opening" implies
      eventually(Set("Opened", "Failed").contains(flight.phase)))

  temporal RetiredSlotsCollected = SlotIds.forall(id =>
    weakFair(collect(id), (slots, flight)) implies
      always(slots.get(id).phase == "Reaping" implies
        eventually(slots.get(id).phase == "Sleeping" and not(slots.get(id).hasPid))))

  temporal ResidencyProgress = FlightSettles and RetiredSlotsCollected
}

module adapter_residency_real {
  import adapter_residency(REAP_BUSY = false).*
}

module adapter_residency_bug_reap_busy {
  import adapter_residency(REAP_BUSY = true).*
}
