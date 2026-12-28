//! The Controllable System state machine of Limitation of Power Consumption/Production.
//!
//! The tests walk the thirteen transitions of LPC UC TS 1.0.0 §2.3.3 in order, then the
//! rules the 2026 implementation guide added. Each is named after the requirement it
//! covers, so a reviewer — or a certification laboratory — can follow the specification
//! and the test list side by side.
//!
//! They cover LPP at the same time. LPP UC TS §2.3.3 states the same thirteen
//! transitions with the same identifiers under an `LPP` prefix, which is why one state
//! machine serves both; `limitation_over_the_wire.rs` checks the part that does differ.

use core::time::Duration;

use eebus::model::ErrorNumber;

use eebus::usecases::limitation::{
    ControllableSystem, CsConfig, EffectiveLimit, LimitWrite, LimitationState, LocalDecision,
    NackReason, RejectReason, WriteOutcome,
};

const FAILSAFE_WATTS: f64 = 4_200.0;
const FAILSAFE_DURATION: Duration = Duration::from_secs(2 * 3_600);

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn new_cs() -> ControllableSystem {
    ControllableSystem::new(
        CsConfig::new(FAILSAFE_WATTS, FAILSAFE_DURATION).with_nominal_max(11_000.0),
        Duration::ZERO,
    )
    .unwrap()
}

/// Runs the opening sequence — heartbeat, then limit — and returns the clock.
fn commission(cs: &mut ControllableSystem, write: LimitWrite) -> Duration {
    let mut now = secs(10);
    cs.on_heartbeat(now);
    now += secs(1);
    assert!(
        cs.on_limit_write(&write, LocalDecision::Apply, now)
            .is_accepted()
    );
    now
}

/// Transition 0, [LPC-901]: a restart lands in `init`, limited by the failsafe value.
///
/// The direction matters: a device that came up unlimited would draw full power for the
/// two minutes before the Energy Guard reaches it, which after a regional outage is
/// exactly when the grid can least afford it.
#[test]
fn lpc_901_restart_starts_limited_by_the_failsafe_value() {
    let cs = new_cs();
    assert_eq!(cs.state(), LimitationState::Init);
    assert_eq!(
        cs.effective_limit(),
        EffectiveLimit::failsafe(FAILSAFE_WATTS)
    );
    assert!(!cs.is_limit_active(), "[LPC-009/2]");
}

/// Transition 1, [LPC-902] and [LPC-905]: a deactivated limit after a heartbeat leaves
/// `init` for `unlimited/controlled`.
#[test]
fn lpc_902_905_init_to_unlimited_controlled() {
    let mut cs = new_cs();
    commission(&mut cs, LimitWrite::deactivated());
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
}

/// Transition 2, [LPC-904]: an activated limit that can be applied leads to `limited`.
#[test]
fn lpc_904_init_to_limited() {
    let mut cs = new_cs();
    commission(&mut cs, LimitWrite::active(3_000.0));
    assert_eq!(cs.state(), LimitationState::Limited);
    assert_eq!(cs.effective_limit(), EffectiveLimit::active(3_000.0));
    assert!(cs.is_limit_active(), "[LPC-009/1]");
}

/// Transition 3, [LPC-906]: silence for two minutes after a restart ends the wait.
#[test]
fn lpc_906_init_to_unlimited_autonomous_after_120_seconds() {
    let mut cs = new_cs();
    assert_eq!(cs.poll_timeout(), Some(secs(120)));

    cs.handle_timeout(secs(119));
    assert_eq!(cs.state(), LimitationState::Init, "not yet");

    cs.handle_timeout(secs(120));
    assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
}

/// Transition 4, [LPC-910]: from `unlimited/controlled`, an applicable limit engages.
#[test]
fn lpc_910_unlimited_controlled_to_limited() {
    let mut cs = new_cs();
    let mut now = commission(&mut cs, LimitWrite::deactivated());
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);

    now += secs(5);
    assert!(
        cs.on_limit_write(&LimitWrite::active(2_000.0), LocalDecision::Apply, now)
            .is_accepted()
    );
    assert_eq!(cs.state(), LimitationState::Limited);
    assert_eq!(cs.effective_limit(), EffectiveLimit::active(2_000.0));
}

/// Transition 5, [LPC-911]: no heartbeat for two minutes falls back to the failsafe.
#[test]
fn lpc_911_unlimited_controlled_to_failsafe() {
    let mut cs = new_cs();
    commission(&mut cs, LimitWrite::deactivated());

    // The window runs from the last heartbeat, at t = 10 s, not from the write that
    // followed it.
    cs.handle_timeout(secs(10) + secs(119));
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);

    cs.handle_timeout(secs(10) + secs(120));
    assert_eq!(cs.state(), LimitationState::FailsafeState);
    assert_eq!(
        cs.effective_limit(),
        EffectiveLimit::failsafe(FAILSAFE_WATTS)
    );
}

/// Transition 6, [LPC-908]: an expired duration deactivates the limit.
#[test]
fn lpc_908_limited_to_unlimited_controlled_when_the_duration_expires() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active_for(3_000.0, secs(900)));
    assert_eq!(cs.state(), LimitationState::Limited);

    // The heartbeat keeps arriving; only the duration runs out.
    for t in (60..=900).step_by(60) {
        cs.on_heartbeat(now + secs(t));
        cs.handle_timeout(now + secs(t));
    }
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
}

/// Transition 6, [LPC-909]: a deactivated limit has the same effect, immediately
/// ([LPC-008], [LPC-009]).
#[test]
fn lpc_909_limited_to_unlimited_controlled_on_deactivation() {
    let mut cs = new_cs();
    let mut now = commission(&mut cs, LimitWrite::active(3_000.0));
    now += secs(30);
    cs.on_heartbeat(now);
    assert!(
        cs.on_limit_write(&LimitWrite::deactivated(), LocalDecision::Apply, now)
            .is_accepted()
    );
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
}

/// Transition 7, [LPC-912], for want of the heartbeat of [LPC-031]: a limited system falls back to the failsafe when the
/// heartbeat stops — which is also what a lost connection looks like.
#[test]
fn lpc_912_limited_to_failsafe() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));

    cs.handle_timeout(now + secs(200));
    assert_eq!(cs.state(), LimitationState::FailsafeState);
    assert_eq!(
        cs.effective_limit(),
        EffectiveLimit::failsafe(FAILSAFE_WATTS)
    );
}

/// Transitions 8 and 9, [LPC-918] to [LPC-920]: the failsafe state is left only on a
/// heartbeat followed by a limit write.
#[test]
fn lpc_918_919_920_leaving_the_failsafe_state() {
    for (write, expected) in [
        (LimitWrite::active(2_500.0), LimitationState::Limited),
        (
            LimitWrite::deactivated(),
            LimitationState::UnlimitedControlled,
        ),
    ] {
        let mut cs = new_cs();
        let mut now = commission(&mut cs, LimitWrite::active(3_000.0));
        cs.handle_timeout(now + secs(200));
        assert_eq!(cs.state(), LimitationState::FailsafeState);

        now += secs(300);
        cs.on_heartbeat(now);
        now += secs(1);
        assert!(
            cs.on_limit_write(&write, LocalDecision::Apply, now)
                .is_accepted()
        );
        assert_eq!(cs.state(), expected);
    }
}

/// Transition 10, [LPC-922]: after the Failsafe Duration Minimum the system stops
/// waiting for an Energy Guard that never came back.
#[test]
fn lpc_922_failsafe_to_unlimited_autonomous_after_the_minimum_duration() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    cs.handle_timeout(now + secs(200));
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    cs.handle_timeout(now + secs(200) + FAILSAFE_DURATION - secs(1));
    assert_eq!(
        cs.state(),
        LimitationState::FailsafeState,
        "the minimum still holds"
    );

    cs.handle_timeout(now + secs(200) + FAILSAFE_DURATION);
    assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);
}

/// Transition 10, [LPC-921]: heartbeats resume but no limit follows within two minutes,
/// so the Energy Guard is alive but not controlling.
#[test]
fn lpc_921_failsafe_to_unlimited_autonomous_when_no_limit_follows() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    cs.handle_timeout(now + secs(200));
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    let resumed = now + secs(300);
    cs.on_heartbeat(resumed);
    assert_eq!(
        cs.poll_timeout(),
        Some(resumed + secs(120)),
        "the window runs from the heartbeat, not from entering the state"
    );

    cs.handle_timeout(resumed + secs(119));
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    cs.handle_timeout(resumed + secs(120));
    assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);
}

/// Transitions 11 and 12, [LPC-918], [LPC-919], [LPC-920]: the autonomous state is left the same
/// way the failsafe state is.
#[test]
fn lpc_919_unlimited_autonomous_to_limited() {
    let mut cs = new_cs();
    cs.handle_timeout(secs(120));
    assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);

    let mut now = secs(500);
    cs.on_heartbeat(now);
    now += secs(1);
    assert!(
        cs.on_limit_write(&LimitWrite::active(1_000.0), LocalDecision::Apply, now)
            .is_accepted()
    );
    assert_eq!(cs.state(), LimitationState::Limited);
}

/// [LPC-907]: a refusal leaves a controlled state as it was.
#[test]
fn lpc_907_a_rejection_does_not_change_a_controlled_state() {
    let mut cs = new_cs();
    let mut now = commission(&mut cs, LimitWrite::active(3_000.0));
    now += secs(10);
    cs.on_heartbeat(now);

    let outcome = cs.on_limit_write(
        &LimitWrite::active(0.0),
        LocalDecision::Reject(RejectReason::SelfProtection),
        now,
    );
    assert_eq!(
        outcome,
        WriteOutcome::Rejected(NackReason::CannotApply(RejectReason::SelfProtection))
    );
    assert_eq!(
        outcome.error_number(),
        ErrorNumber::CommandRejected,
        "SPINE: command rejected"
    );
    assert_eq!(
        cs.state(),
        LimitationState::Limited,
        "the earlier limit still holds"
    );
    assert_eq!(cs.effective_limit(), EffectiveLimit::active(3_000.0));
}

/// [LPC-918]: a refusal *from the failsafe state* still counts as contact, so the
/// system moves to `unlimited/controlled` rather than staying limited.
#[test]
fn lpc_918_a_rejection_from_failsafe_reaches_unlimited_controlled() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    cs.handle_timeout(now + secs(200));
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    let resumed = now + secs(300);
    cs.on_heartbeat(resumed);
    let outcome = cs.on_limit_write(
        &LimitWrite::active(0.0),
        LocalDecision::Reject(RejectReason::SafetyRelated),
        resumed + secs(1),
    );
    assert!(!outcome.is_accepted());
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
}

/// Implementation guide §2.14: in the failsafe state a write without a heartbeat inside
/// the preceding sixty seconds is refused *without evaluating the limit*, and the
/// failsafe stays in force.
///
/// This is the rule that stops an Energy Guard which has lost its own upstream link
/// from lifting a limitation it can no longer justify.
#[test]
fn ig_2_14_a_write_without_a_recent_heartbeat_is_refused() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    cs.handle_timeout(now + secs(200));
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    // A heartbeat, then a write more than sixty seconds later.
    let resumed = now + secs(300);
    cs.on_heartbeat(resumed);
    let outcome = cs.on_limit_write(
        &LimitWrite::deactivated(),
        LocalDecision::Apply,
        resumed + secs(61),
    );

    assert_eq!(
        outcome,
        WriteOutcome::Rejected(NackReason::NoRecentHeartbeat)
    );
    assert_eq!(
        cs.state(),
        LimitationState::FailsafeState,
        "the failsafe persists"
    );
    assert_eq!(
        cs.effective_limit(),
        EffectiveLimit::failsafe(FAILSAFE_WATTS)
    );
}

/// Implementation guide §2.11: before the opening heartbeat-then-limit sequence has
/// completed, a write on any other data point is refused.
#[test]
fn ig_2_11_other_data_points_are_refused_before_the_sequence_completes() {
    let mut cs = new_cs();

    // Pre-heartbeat: nothing is accepted.
    assert_eq!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(5_000.0, 3).unwrap_or_default(),
            secs(1)
        ),
        WriteOutcome::Rejected(NackReason::SequenceIncomplete)
    );

    // Post-heartbeat but pre-limit: the limit would be accepted, the failsafe is not.
    cs.on_heartbeat(secs(10));
    assert_eq!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(5_000.0, 3).unwrap_or_default(),
            secs(11)
        ),
        WriteOutcome::Rejected(NackReason::SequenceIncomplete)
    );

    // After the limit, the failsafe values open up.
    assert!(
        cs.on_limit_write(&LimitWrite::active(3_000.0), LocalDecision::Apply, secs(12))
            .is_accepted()
    );
    assert!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(5_000.0, 3).unwrap_or_default(),
            secs(13)
        )
        .is_accepted()
    );
    assert_eq!(cs.config().failsafe_watts(), 5_000.0);
}

/// Implementation guide §2.15: the failsafe values are mandatory to accept, so that a
/// device cannot be left on a factory default that protects nothing.
#[test]
fn ig_2_15_failsafe_values_are_writeable() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));

    assert!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(2_000.0, 3).unwrap_or_default(),
            now
        )
        .is_accepted()
    );
    assert_eq!(cs.config().failsafe_watts(), 2_000.0);

    assert!(
        cs.on_failsafe_duration_write(secs(4 * 3_600), now)
            .is_accepted()
    );
    assert_eq!(cs.config().failsafe_duration, secs(4 * 3_600));
}

/// [LPC-022/4] and implementation guide §3.1: a failsafe duration outside two to
/// twenty-four hours is refused. [LPC-022/5]: one above the device's maximum also sets the
/// device to that maximum, one below the minimum changes nothing.
#[test]
fn lpc_022_4_a_duration_out_of_range_is_refused() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));

    for (asked, held) in [
        (secs(3_600), FAILSAFE_DURATION),
        (secs(25 * 3_600), secs(24 * 3_600)),
    ] {
        assert_eq!(
            cs.on_failsafe_duration_write(asked, now),
            WriteOutcome::Rejected(NackReason::DurationOutOfRange)
        );
        assert_eq!(cs.config().failsafe_duration, held, "{asked:?}");
    }
}

/// Implementation guide §3.6: a limit below zero is refused. Sign conventions make a
/// negative consumption limit meaningless, and accepting one would be indistinguishable
/// from a limit of zero.
///
/// Refusing it is not the whole answer, though. [LPC-TS-018] says a heartbeat followed by
/// an activated limit that is *not accepted* still moves a system out of `init`, and
/// [LPC-TS-035/1] makes a negative value one of the things that is not accepted — so the
/// refusal and the transition go together. `ATC_LPC_COM_PT_CSTransition1_001` is the
/// laboratory's test for exactly this pair.
#[test]
fn ig_3_6_a_negative_limit_is_refused_and_still_establishes_control() {
    let mut cs = new_cs();
    cs.on_heartbeat(secs(10));
    assert_eq!(
        cs.on_limit_write(
            &LimitWrite {
                is_active: true,
                value: eebus::usecases::limitation::LimitWrite::active(-1.0).value,
                duration: None
            },
            LocalDecision::Apply,
            secs(11)
        ),
        WriteOutcome::Rejected(NackReason::NegativeValue)
    );
    assert_eq!(
        cs.state(),
        LimitationState::UnlimitedControlled,
        "[LPC-TS-018]: a refused limit is still contact with an Energy Guard in control"
    );
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
}

/// The other half of the same rule: a refusal must *not* disturb a system that is already
/// under control. `ATC_LPC_COM_NT_CSLimited_001` and `ATC_LPC_COM_NT_CSUnlCntrl_001`.
#[test]
fn lpc_907_a_refusal_leaves_the_controlled_states_alone() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    assert_eq!(cs.state(), LimitationState::Limited);

    let negative = LimitWrite {
        is_active: true,
        value: eebus::usecases::limitation::LimitWrite::active(-1.0).value,
        duration: None,
    };
    assert_eq!(
        cs.on_limit_write(&negative, LocalDecision::Apply, now + secs(1)),
        WriteOutcome::Rejected(NackReason::NegativeValue)
    );
    assert_eq!(cs.state(), LimitationState::Limited, "still limited");
    assert_eq!(cs.effective_limit(), EffectiveLimit::active(3_000.0));
}

/// A write with no heartbeat behind it is not evaluated at all, so it is not a refusal
/// and moves nothing: `ATC_LPC_COM_NT_CSConnection_001`, against the two above. Getting
/// the order of these two gates wrong is how a system leaves `init` on a message it was
/// never supposed to read.
#[test]
fn lpc_ts_036_an_unevaluated_write_changes_nothing_even_when_its_value_is_invalid() {
    let mut cs = new_cs();
    let outcome = cs.on_limit_write(
        &LimitWrite {
            is_active: true,
            value: eebus::usecases::limitation::LimitWrite::active(-1.0).value,
            duration: None,
        },
        LocalDecision::Apply,
        secs(11),
    );
    assert_eq!(
        outcome,
        WriteOutcome::Rejected(NackReason::NoRecentHeartbeat),
        "the ordering gate answers before the value is looked at"
    );
    assert_eq!(cs.state(), LimitationState::Init, "still waiting");
}

/// Implementation guide §2.16, example 1: rewriting the same value is accepted. Only an
/// invalid command or one the device cannot follow is refused.
#[test]
fn ig_2_16_an_unchanged_value_is_still_accepted() {
    let mut cs = new_cs();
    let mut now = commission(&mut cs, LimitWrite::active(3_000.0));
    now += secs(5);
    cs.on_heartbeat(now);
    assert!(
        cs.on_limit_write(&LimitWrite::active(3_000.0), LocalDecision::Apply, now)
            .is_accepted()
    );
    assert_eq!(cs.state(), LimitationState::Limited);
}

/// Implementation guide §2.16, example 2: an activated limit with a duration of zero is
/// accepted and takes effect as an immediate deactivation.
#[test]
fn ig_2_16_a_zero_duration_deactivates_and_is_accepted() {
    let mut cs = new_cs();
    let mut now = commission(&mut cs, LimitWrite::active(3_000.0));
    now += secs(5);
    cs.on_heartbeat(now);

    let outcome = cs.on_limit_write(
        &LimitWrite::active_for(1_000.0, Duration::ZERO),
        LocalDecision::Apply,
        now,
    );
    assert!(outcome.is_accepted(), "accepted, not refused");
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
}

/// Implementation guide §2.17: losing the connection is not a restart. The state machine
/// falls to the failsafe and stays there for the Failsafe Duration Minimum; it must not
/// return to `init`, where two minutes of silence would make it unlimited instead.
#[test]
fn ig_2_17_a_lost_connection_reaches_failsafe_not_init() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    assert_eq!(cs.state(), LimitationState::Limited);

    // The connection drops: no notification, the heartbeats simply stop.
    cs.handle_timeout(now + secs(120));
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    // Two minutes later — the point at which `init` would have gone unlimited — the
    // failsafe still applies.
    cs.handle_timeout(now + secs(240));
    assert_eq!(cs.state(), LimitationState::FailsafeState);
    assert_eq!(
        cs.effective_limit(),
        EffectiveLimit::failsafe(FAILSAFE_WATTS)
    );

    // And it holds for the whole minimum duration.
    cs.handle_timeout(now + secs(120) + FAILSAFE_DURATION - secs(1));
    assert_eq!(cs.state(), LimitationState::FailsafeState);
}

/// The state machine never asks to be woken without reason, and never sleeps through a
/// deadline: every state that has a timer reports one.
#[test]
fn every_timed_state_reports_a_deadline() {
    let mut cs = new_cs();
    assert!(cs.poll_timeout().is_some(), "init settles");

    let now = commission(&mut cs, LimitWrite::active_for(3_000.0, secs(900)));
    assert_eq!(
        cs.poll_timeout(),
        Some(now - secs(1) + secs(120)),
        "limited: the heartbeat window comes before the duration"
    );

    cs.handle_timeout(now + secs(200));
    assert_eq!(cs.state(), LimitationState::FailsafeState);
    assert!(
        cs.poll_timeout().is_some(),
        "failsafe has a minimum duration"
    );

    cs.handle_timeout(now + secs(200) + FAILSAFE_DURATION);
    assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);
    assert_eq!(
        cs.poll_timeout(),
        None,
        "autonomous waits only for the Energy Guard to speak"
    );
}

/// [LPC/LPP-923]: the Controllable System may interrupt `limited` for reasons the
/// specification names, and the Energy Guard sees the limit deactivated.
///
/// This is the one transition out of `limited` the device makes for itself. Without it a
/// heat pump that must run to defrost has no way to say so except by violating the limit
/// silently.
#[test]
fn lpc_923_the_system_may_interrupt_a_limitation_for_a_permitted_reason() {
    let mut cs = new_cs();
    commission(&mut cs, LimitWrite::active(3_000.0));
    assert_eq!(cs.state(), LimitationState::Limited);
    assert!(cs.is_limit_active());

    let now = Duration::from_secs(20);
    assert!(cs.interrupt(RejectReason::SelfProtection, now));
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
    assert!(
        !cs.is_limit_active(),
        "[LPC-009/2]: the limit reads deactivated outside `limited`"
    );
}

/// [LPC-901/2]: `uncontrolledLoads` is a reason an energy manager may give and a device may not: a
/// device has no loads but its own.
#[test]
fn lpc_923_uncontrolled_loads_is_a_reason_only_an_energy_manager_has() {
    let mut device = new_cs();
    commission(&mut device, LimitWrite::active(3_000.0));
    assert!(!device.interrupt(RejectReason::UncontrolledLoads, Duration::from_secs(20)));
    assert_eq!(device.state(), LimitationState::Limited);

    let mut manager = ControllableSystem::new(
        CsConfig::new(FAILSAFE_WATTS, FAILSAFE_DURATION).on_cem(),
        Duration::ZERO,
    )
    .unwrap();
    commission(&mut manager, LimitWrite::active(3_000.0));
    assert!(manager.interrupt(RejectReason::UncontrolledLoads, Duration::from_secs(20)));
    assert_eq!(manager.state(), LimitationState::UnlimitedControlled);
}

/// There is nothing to interrupt outside `limited`.
#[test]
fn an_interruption_outside_limited_does_nothing() {
    let mut cs = new_cs();
    assert_eq!(cs.state(), LimitationState::Init);
    assert!(!cs.interrupt(RejectReason::SelfProtection, Duration::from_secs(1)));
    assert_eq!(cs.state(), LimitationState::Init);
}

/// [LPC/LPP-042]: an energy manager never exceeds its contractual maximum, whatever the
/// Energy Guard says — including when it says nothing.
#[test]
fn lpc_042_the_contractual_maximum_caps_everything() {
    let config = CsConfig::new(FAILSAFE_WATTS, FAILSAFE_DURATION).with_contractual_max(11_000.0);
    let mut cs = ControllableSystem::new(config, Duration::ZERO).unwrap();

    // In `init` the failsafe is the smaller of the two.
    assert_eq!(cs.power_ceiling(), Some(4_200.0));

    // Unlimited by the use case still means capped by the contract.
    let now = Duration::from_secs(10);
    cs.on_heartbeat(now);
    cs.on_limit_write(&LimitWrite::deactivated(), LocalDecision::Apply, now);
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);
    assert_eq!(cs.effective_limit(), EffectiveLimit::None);
    assert_eq!(cs.power_ceiling(), Some(11_000.0));

    // A limit below the contract wins; one above it does not.
    cs.on_limit_write(&LimitWrite::active(3_000.0), LocalDecision::Apply, now);
    assert_eq!(cs.power_ceiling(), Some(3_000.0));
    cs.on_limit_write(&LimitWrite::active(30_000.0), LocalDecision::Apply, now);
    assert_eq!(cs.power_ceiling(), Some(11_000.0));
}

/// A device with no contract is bounded only by what it is told.
#[test]
fn without_a_contract_the_ceiling_is_the_limit_itself() {
    let mut cs = new_cs();
    assert_eq!(cs.power_ceiling(), Some(4_200.0), "the failsafe, in `init`");

    let now = Duration::from_secs(10);
    cs.on_heartbeat(now);
    cs.on_limit_write(&LimitWrite::deactivated(), LocalDecision::Apply, now);
    assert_eq!(cs.power_ceiling(), None, "genuinely unbounded");
}

/// [LPC-914]: Table 1 asks whether the heartbeat arrived *in time*, which is a question about the
/// clock. The answer must not depend on how punctually the caller ticked.
#[test]
fn lpc_914_a_stale_heartbeat_is_stale_even_if_no_timer_was_run() {
    let mut cs = new_cs();
    cs.on_heartbeat(Duration::from_secs(1));
    cs.on_limit_write(
        &LimitWrite::active(3_000.0),
        LocalDecision::Apply,
        Duration::from_secs(2),
    );
    assert_eq!(cs.state(), LimitationState::Limited);

    // Five minutes later, with no `handle_timeout` in between, a limit arrives. The
    // system has long since been in the failsafe state, and the write finds it there —
    // without a fresh heartbeat, so §2.14 refuses it.
    let outcome = cs.on_limit_write(
        &LimitWrite::active(5_000.0),
        LocalDecision::Apply,
        Duration::from_secs(300),
    );
    assert_eq!(
        outcome,
        WriteOutcome::Rejected(NackReason::NoRecentHeartbeat)
    );
    assert_eq!(cs.state(), LimitationState::FailsafeState);
    assert_eq!(cs.effective_limit(), EffectiveLimit::failsafe(4_200.0));
}

/// [LPC-TS-037] is stated per state, not once per device: losing the Energy Guard means
/// the heartbeat-then-limit sequence has to be run again before anything else may be
/// written. `ATC_LPC_COM_PT_CSFS_003` is the laboratory's test for it.
#[test]
fn lpc_ts_037_the_ordering_gate_rearms_when_control_is_lost() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::deactivated());
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);

    // While controlled, a failsafe write goes through.
    assert_eq!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(3_800.0, 3).unwrap_or_default(),
            now + secs(1)
        ),
        WriteOutcome::Accepted
    );

    // The Energy Guard falls silent; the system drops into the failsafe state.
    let lost = now + secs(1) + Duration::from_secs(120);
    cs.handle_timeout(lost);
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    // A heartbeat resumes, but the sequence has not: a failsafe write is refused.
    cs.on_heartbeat(lost + secs(1));
    assert_eq!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(1_000.0, 3).unwrap_or_default(),
            lost + secs(2)
        ),
        WriteOutcome::Rejected(NackReason::SequenceIncomplete)
    );
    assert_eq!(cs.config().failsafe_watts(), 3_800.0, "unchanged");

    // The limit write completes it, and the failsafe write is evaluated again.
    assert_eq!(
        cs.on_limit_write(
            &LimitWrite::deactivated(),
            LocalDecision::Apply,
            lost + secs(3)
        ),
        WriteOutcome::Accepted
    );
    assert_eq!(
        cs.on_failsafe_limit_write(
            eebus::model::ScaledNumber::from_f64(1_000.0, 3).unwrap_or_default(),
            lost + secs(4)
        ),
        WriteOutcome::Accepted
    );
    assert_eq!(cs.config().failsafe_watts(), 1_000.0);
}

/// Implementation guide §2.11 and §2.14 come before the application: a write with no
/// heartbeat behind it is not evaluated, so neither a policy that follows it nor one that
/// refuses it changes the answer or the state.
///
/// This is what `ControllableSystemActor::handle_event_with` relies on. Its decision
/// arrives here as `decision`, so an application cannot take a system out of `init` or
/// the failsafe state on the word of a peer that is not provably in control.
#[test]
fn the_heartbeat_gate_wins_over_any_decision() {
    for decision in [
        LocalDecision::Apply,
        LocalDecision::Reject(RejectReason::Regulatory),
    ] {
        let mut cs = new_cs();
        let outcome = cs.on_limit_write(&LimitWrite::active(3_000.0), decision, secs(5));
        assert_eq!(
            outcome,
            WriteOutcome::Rejected(NackReason::NoRecentHeartbeat),
            "{decision:?}"
        );
        assert_eq!(cs.state(), LimitationState::Init, "{decision:?}");
        assert_eq!(
            cs.effective_limit(),
            EffectiveLimit::failsafe(FAILSAFE_WATTS)
        );
    }
}

/// [LPC-021]: the operator's failsafe figure is published and applied exactly as configured.
///
/// It is a configured figure, not a measurement: an `f64` in between would make it
/// approximate before the state machine ever held it, and the device used to publish it
/// rounded to whole watts while applying the unrounded value.
#[test]
fn a_failsafe_configured_exactly_is_published_and_applied_exactly() {
    use eebus::model::{CmdData, ScaledNumber};
    use eebus::usecases::limitation;

    let exact = ScaledNumber::new(42_005, -1);
    let cs = limitation::ControllableSystem::new(
        CsConfig::new(exact, Duration::from_secs(2 * 3_600)),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(cs.effective_limit(), EffectiveLimit::Failsafe(exact));

    let CmdData::DeviceConfigurationKeyValueListData(list) = limitation::failsafe_values(
        &limitation::Systems::one(eebus::usecases::lpc::DIRECTION, cs),
    ) else {
        panic!("the failsafe values are a key-value list");
    };
    let published = list
        .device_configuration_key_value_data
        .iter()
        .flatten()
        .find(|e| {
            e.key_id
                == Some(limitation::failsafe_limit_key_id(
                    eebus::usecases::lpc::DIRECTION,
                ))
        })
        .and_then(|e| e.value.as_ref())
        .and_then(|v| v.scaled_number);
    assert_eq!(published, Some(exact), "4200.5 W, not 4201 W");
}

/// [LPC-921]: the two minutes run from the first heartbeat after the silence. A guard that
/// keeps beating and never writes does not extend them.
#[test]
fn lpc_921_further_heartbeats_do_not_extend_the_window() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    let resumed = now + secs(300);
    for beat in 0..=3 {
        cs.on_heartbeat(resumed + secs(beat * 30));
    }
    assert_eq!(cs.state(), LimitationState::FailsafeState);
    assert_eq!(cs.poll_timeout(), Some(resumed + secs(120)));
    cs.on_heartbeat(resumed + secs(120));
    assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);
}

/// [LPC-022/4]: the maximum itself is inside the range; one second more is not, and sets
/// the maximum ([LPC-022/5]).
#[test]
fn lpc_022_the_maximum_duration_is_accepted() {
    let max = secs(4 * 3_600);
    let mut config = CsConfig::new(FAILSAFE_WATTS, FAILSAFE_DURATION);
    config.failsafe_duration_max = max;
    let mut cs = ControllableSystem::new(config, Duration::ZERO).unwrap();
    let now = commission(&mut cs, LimitWrite::deactivated());
    assert!(cs.on_failsafe_duration_write(max, now).is_accepted());
    assert_eq!(
        cs.on_failsafe_duration_write(max + secs(1), now),
        WriteOutcome::Rejected(NackReason::DurationOutOfRange)
    );
    assert_eq!(cs.config().failsafe_duration, max);
}

/// [LPC-022/1]: 24 hours is the longest maximum a device may offer.
#[test]
fn lpc_022_a_device_may_offer_the_full_24_hours() {
    let mut config = CsConfig::new(FAILSAFE_WATTS, FAILSAFE_DURATION);
    config.failsafe_duration_max = secs(24 * 3_600);
    config.failsafe_duration = config.failsafe_duration_max;
    assert!(config.check().is_ok());
    config.failsafe_duration_max += secs(1);
    assert!(config.check().is_err());
}

/// Implementation guide §2.14 for a write that cannot be read: without a recent heartbeat
/// it is refused for that and moves nothing; with one it is a refusal like any other
/// ([LPC-918]).
#[test]
fn ig_2_14_an_unreadable_write_needs_a_recent_heartbeat_too() {
    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    let later = now + secs(300);
    assert_eq!(
        cs.on_unreadable_limit_write(later),
        WriteOutcome::Rejected(NackReason::NoRecentHeartbeat)
    );
    assert_eq!(cs.state(), LimitationState::FailsafeState);

    cs.on_heartbeat(later);
    assert_eq!(
        cs.on_unreadable_limit_write(later + secs(1)),
        WriteOutcome::Rejected(NackReason::Unreadable)
    );
    assert_eq!(cs.state(), LimitationState::UnlimitedControlled);

    // In a controlled state the heartbeat is not asked for, so the reason is the write.
    assert_eq!(
        cs.on_unreadable_limit_write(later + secs(90)),
        WriteOutcome::Rejected(NackReason::Unreadable)
    );
}

/// The texts a laboratory and an audit log read. The state names and configurations are
/// the specification's own (LPC UC TS §2.3.2, HLTS §6.5.4).
#[test]
fn states_limits_and_writes_print_as_documented() {
    for (state, name, configuration) in [
        (LimitationState::Init, "init", "CF_CS_Init"),
        (LimitationState::Limited, "limited", "CF_CS_Limited"),
        (
            LimitationState::UnlimitedControlled,
            "unlimited/controlled",
            "CF_CS_UnlCntrl",
        ),
        (LimitationState::FailsafeState, "failsafe state", "CF_CS_FS"),
        (
            LimitationState::UnlimitedAutonomous,
            "unlimited/autonomous",
            "CF_CS_UnlAuto",
        ),
    ] {
        assert_eq!(state.to_string(), name);
        assert_eq!(state.test_configuration(), configuration);
    }
    assert_eq!(EffectiveLimit::None.to_string(), "unlimited");
    assert_eq!(
        EffectiveLimit::active(4_200.0).to_string(),
        "4200 W (active)"
    );
    assert_eq!(
        EffectiveLimit::failsafe(4_200.0).to_string(),
        "4200 W (failsafe)"
    );
    let mut write = LimitWrite::active(4_200.5);
    assert_eq!(write.to_string(), "4200.5 W");
    write.duration = Some(secs(900));
    assert_eq!(write.to_string(), "4200.5 W for 900 s");
    write.duration = Some(Duration::from_millis(1_500));
    assert_eq!(write.to_string(), "4200.5 W for 1.5s");
    assert_eq!(LimitWrite::deactivated().to_string(), "deactivated");
}

/// Implementation guide §2.14: the heartbeat must be younger than sixty seconds. At sixty it
/// is not, and the failsafe value stays.
#[test]
fn ig_2_14_the_write_window_ends_at_sixty_seconds() {
    for (age, accepted) in [(59, true), (60, false)] {
        let mut cs = new_cs();
        cs.on_heartbeat(secs(10));
        let outcome = cs.on_limit_write(
            &LimitWrite::active(3_000.0),
            LocalDecision::Apply,
            secs(10 + age),
        );
        assert_eq!(outcome.is_accepted(), accepted, "{age} s");
    }
}

/// The `limit` signal is the limit in force: absent once it is lifted.
#[test]
fn the_limit_signal_is_the_limit_in_force() {
    use eebus::usecases::{lpc, signals::Signals};

    let mut cs = new_cs();
    let now = commission(&mut cs, LimitWrite::active(3_000.0));
    let limit = |cs: &ControllableSystem| {
        cs.signals(lpc::DIRECTION)
            .get("lpc:limit")
            .and_then(|value| value.as_f64())
    };
    assert_eq!(limit(&cs), Some(3_000.0));
    assert!(
        cs.on_limit_write(&LimitWrite::deactivated(), LocalDecision::Apply, now)
            .is_accepted()
    );
    assert_eq!(limit(&cs), None);
}
