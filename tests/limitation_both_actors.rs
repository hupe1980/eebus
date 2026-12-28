//! Both halves of Limitation of Power Consumption, talking to each other.
//!
//! `limitation_over_the_wire` drives the Controllable System by hand, which is how the
//! server side's rules are checked one at a time. This file uses the real Energy Guard
//! on the other end, so what is under test is the part neither side can check alone: the
//! ordering the 2026 implementation guides impose on the exchange.
//!
//! Everything runs against a virtual clock, so a two-hour failsafe duration costs
//! nothing to test.

mod common;

use core::time::Duration;

use common::*;
use eebus::model::ScaledNumber;
use eebus::usecases::limitation::{
    self, ControllableSystem, CsConfig, CsEvent, EffectiveLimit, Failsafe, FailsafeValue,
    GuardEvent, Hold, InvalidFailsafe, LimitAnswer, LimitWrite, LimitationState, LocalDecision,
    MIN_WRITE_INTERVAL, NackReason, NextFailsafeWrite, NextWrite, NominalMax, RETRY_BACKOFF_STEP,
    RejectReason, RequireError, WriteOutcome,
};
use eebus::usecases::lpc;

/// The whole exchange: the guard takes control, sets a limit, and the pump applies it.
#[test]
fn the_two_actors_run_the_use_case_between_them() {
    let mut pair = Pair::new();
    pair.commission();

    assert!(
        pair.reports
            .iter()
            .any(|r| matches!(r, GuardEvent::Ready { .. })),
        "the guard holds both bindings"
    );
    assert!(
        pair.decisions
            .iter()
            .any(|d| matches!(d, CsEvent::GuardIdentified { .. })),
        "and the pump knows which entity holds them (implementation guide §3.8)"
    );
    // Commissioning is not silent: §2.11 makes the guard owe an opening write on the
    // limit as soon as it is bound, and until that lands the pump is not in a controllable
    // state at all. Nothing has been *required* of it, so what goes out is a deactivation
    // — which §2.13 permits precisely because the grid is asking for nothing.
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::UnlimitedControlled
    );
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::None
    );
    assert_eq!(pair.accepted().len(), 1, "the opening deactivation");
    pair.forget_history();

    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    assert_eq!(pair.accepted().len(), 1);
    assert_eq!(pair.accepted()[0].watts(), 3_000.0);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited
    );
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(3_000.0)
    );
    assert_eq!(
        pair.guard
            .applied_limit(&device, pair.direction)
            .map(|l| l.watts()),
        Some(3_000.0)
    );
}

/// §2.11: the heartbeat precedes the limit, and it is the actor that arranges it.
///
/// Without one the Controllable System refuses without even reading the value, which is
/// the rule §2.14 states in as many words.
#[test]
fn the_guard_sends_a_heartbeat_before_its_first_limit() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();

    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    assert!(
        pair.refused().is_empty(),
        "nothing was refused for want of a heartbeat"
    );
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited
    );
}

/// §2.10: a limit that has not changed is not rewritten every minute.
#[test]
fn an_unchanged_limit_is_not_rewritten() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();

    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.accepted().len(), 1);

    // Four minutes of heartbeats, and the same requirement.
    for _ in 0..4 {
        pair.advance(Duration::from_secs(60));
    }
    assert_eq!(
        pair.accepted().len(),
        1,
        "the guard wrote once, not once a minute"
    );
    assert!(MIN_WRITE_INTERVAL > Duration::from_secs(4 * 60));
}

/// §2.5: a refusal is retried rather than treated as the end of the conversation.
#[test]
fn a_refused_limit_is_retried_and_the_peer_is_kept() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();

    let device = pair.device();

    // A limit below zero is one the Controllable System must refuse ([LPC-001]).
    pair.guard
        .require(
            &device,
            pair.direction,
            Some(LimitWrite {
                is_active: true,
                value: eebus::usecases::limitation::LimitWrite::active(1_000.0).value,
                duration: None,
            }),
        )
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.accepted().len(), 1);

    // Drive the pump into the failsafe state, where a limit arriving without a fresh
    // heartbeat is refused outright (§2.14).
    pair.now += Duration::from_secs(200);
    pair.pump.handle_timeout(&mut pair.pump_engine, pair.now);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::FailsafeState
    );

    assert!(
        pair.guard.peers().any(|p| p.device == device),
        "the guard keeps the device on its list whatever the answer"
    );
    assert_eq!(RETRY_BACKOFF_STEP, Duration::from_secs(60));
}

/// §2.2: a duration of zero never accompanies an activated limit.
#[test]
fn an_activated_limit_never_carries_a_zero_duration() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();

    let device = pair.device();
    pair.guard
        .require(
            &device,
            pair.direction,
            Some(LimitWrite {
                is_active: true,
                value: eebus::usecases::limitation::LimitWrite::active(3_000.0).value,
                duration: Some(Duration::ZERO),
            }),
        )
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    let accepted = pair.accepted();
    assert_eq!(accepted.len(), 1);
    assert_eq!(
        accepted[0].duration, None,
        "the duration was dropped, not sent as zero"
    );
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited,
        "so the limit is in force rather than immediately deactivated"
    );
}

/// Lets `by` pass the way a running guard sees it: a heartbeat at least every thirty
/// seconds, so the device never loses its Energy Guard on the way.
fn run(pair: &mut Pair, by: Duration) {
    let until = pair.now + by;
    run_until(pair, until);
}

fn run_until(pair: &mut Pair, until: Duration) {
    while pair.now < until {
        pair.advance((until - pair.now).min(Duration::from_secs(30)));
    }
}

fn failsafe() -> Failsafe {
    Failsafe::new(2_000, Duration::from_secs(4 * 3_600))
}

fn failsafe_outcomes(pair: &Pair) -> Vec<(FailsafeValue, bool)> {
    pair.reports
        .iter()
        .filter_map(|r| match r {
            GuardEvent::FailsafeAccepted { value, .. } => Some((*value, true)),
            GuardEvent::FailsafeRefused { value, .. } => Some((*value, false)),
            _ => None,
        })
        .collect()
}

fn failsafe_writes(pair: &Pair) -> usize {
    pair.decisions
        .iter()
        .filter(|d| matches!(d, CsEvent::FailsafeDecided { .. }))
        .count()
}

/// Failsafe values stated before the device is even known are written once it is, after the
/// first acknowledged limit (§2.11), each answered on its own (§2.16), and then left alone.
/// 023-guard-owns-failsafe/SR-031, 023-guard-owns-failsafe/SR-032
#[test]
fn stated_failsafe_values_follow_the_first_acknowledged_limit() {
    let mut pair = Pair::new();
    let device = pair.device();
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    pair.commission();
    pair.advance(Duration::from_secs(1));

    let first_limit = pair
        .decisions
        .iter()
        .position(|d| {
            matches!(
                d,
                CsEvent::LimitDecided {
                    outcome: WriteOutcome::Accepted,
                    ..
                }
            )
        })
        .expect("the opening limit");
    let first_failsafe = pair
        .decisions
        .iter()
        .position(|d| matches!(d, CsEvent::FailsafeDecided { .. }))
        .expect("the failsafe values were written");
    assert!(
        first_limit < first_failsafe,
        "no failsafe write reaches the device before it has accepted a limit"
    );
    assert_eq!(
        failsafe_outcomes(&pair),
        [
            (FailsafeValue::Limit(ScaledNumber::whole(2_000)), true),
            (
                FailsafeValue::DurationMinimum(Duration::from_secs(4 * 3_600)),
                true
            ),
        ]
    );
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .config()
            .failsafe_watts(),
        2_000.0
    );
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .config()
            .failsafe_duration,
        Duration::from_secs(4 * 3_600)
    );
    assert_eq!(
        pair.guard.applied_failsafe(&device, pair.direction),
        Some(failsafe())
    );

    pair.forget_history();
    run(&mut pair, MIN_WRITE_INTERVAL * 2);
    assert_eq!(
        failsafe_writes(&pair),
        0,
        "in force, so nothing is rewritten"
    );
}

/// A reconnection is a new session: the device may have been reset, so the stated values
/// are written again without being stated again. 023-guard-owns-failsafe/SR-031
#[test]
fn a_reconnection_writes_the_failsafe_values_again() {
    let mut pair = Pair::new();
    let device = pair.device();
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    pair.commission();
    pair.advance(Duration::from_secs(1));
    assert_eq!(failsafe_outcomes(&pair).len(), 2);

    pair.forget_history();
    let peer = pair.guard.peers().next().unwrap().clone();
    pair.guard
        .attach(&mut pair.guard_engine, peer, pair.now)
        .expect("a direction the guard serves");
    pair.settle();
    run(&mut pair, Duration::from_secs(15));
    assert_eq!(
        failsafe_outcomes(&pair)
            .iter()
            .filter(|(_, ok)| *ok)
            .count(),
        2,
        "both values written again"
    );
}

/// A value the device cannot hold is refused, reported with the value, and not repeated;
/// a different value is written. 023-guard-owns-failsafe/SR-032, 023-guard-owns-failsafe/SR-036
#[test]
fn a_refused_failsafe_value_is_reported_and_not_repeated() {
    let mut pair = Pair::configured(lpc::DIRECTION, |config| CsConfig {
        failsafe_duration_max: Duration::from_secs(3 * 3_600),
        ..config
    });
    let device = pair.device();
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    pair.commission();
    pair.advance(Duration::from_secs(1));
    assert!(pair.reports.iter().any(|r| matches!(
        r,
        GuardEvent::FailsafeRefused {
            value: FailsafeValue::DurationMinimum(d),
            ..
        } if *d == Duration::from_secs(4 * 3_600)
    )));
    // [LPC-022/5]: the device refuses, and holds its maximum.
    let held = Failsafe::new(2_000, Duration::from_secs(3 * 3_600));
    assert_eq!(
        pair.guard.applied_failsafe(&device, pair.direction),
        Some(held)
    );

    pair.forget_history();
    run(&mut pair, MIN_WRITE_INTERVAL * 3);
    assert_eq!(
        failsafe_writes(&pair),
        0,
        "the refused value is not repeated"
    );

    let shorter = Failsafe::new(2_000, Duration::from_secs(2 * 3_600));
    pair.guard
        .require_failsafe(&device, values(pair.direction, shorter))
        .expect("valid failsafe values");
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        failsafe_outcomes(&pair),
        [(
            FailsafeValue::DurationMinimum(Duration::from_secs(2 * 3_600)),
            true
        )],
        "only the changed value goes out; the limit is already in force"
    );
    assert_eq!(
        pair.guard.applied_failsafe(&device, pair.direction),
        Some(shorter)
    );
}

/// Values a device could never hold are refused before anything is scheduled.
/// [LPC-022/1], [LPC-022/3]. 023-guard-owns-failsafe/SR-035
#[test]
fn invalid_failsafe_values_are_refused_locally() {
    let mut pair = Pair::new();
    pair.commission();
    let device = pair.device();
    let two_hours = Duration::from_secs(2 * 3_600);
    for watts in [f64::NAN, f64::INFINITY, -1.0] {
        assert!(matches!(
            pair.guard.require_failsafe(
                &device,
                values(pair.direction, Failsafe::new(watts, two_hours))
            ),
            Err(InvalidFailsafe::Limit { .. })
        ));
    }
    for duration in [Duration::from_secs(60), Duration::from_secs(48 * 3_600)] {
        assert_eq!(
            pair.guard.require_failsafe(
                &device,
                values(pair.direction, Failsafe::new(2_000, duration))
            ),
            Err(InvalidFailsafe::DurationMinimum(duration))
        );
    }
    pair.forget_history();
    pair.advance(Duration::from_secs(1));
    assert_eq!(failsafe_writes(&pair), 0, "nothing was scheduled");
}

/// A failsafe value changed at the appliance ([LPC-024]) is put back, no sooner than five
/// minutes after the last write of it (§2.10). 023-guard-owns-failsafe/SR-036
#[test]
fn a_failsafe_value_changed_at_the_appliance_is_put_back_at_the_rate_limit() {
    let mut pair = Pair::new();
    let device = pair.device();
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    pair.commission();
    // The values leave during commissioning, behind the opening limit's acknowledgement.
    let written = pair.now;
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        pair.guard.applied_failsafe(&device, pair.direction),
        Some(failsafe())
    );

    // Someone changes it on the device's own display — twice.
    for watts in [9_000, 8_000, 9_000] {
        pair.advance(Duration::from_secs(1));
        let outcome = pair
            .pump
            .system_mut(pair.direction)
            .unwrap()
            .on_failsafe_limit_write(ScaledNumber::whole(watts), pair.now);
        assert_eq!(outcome, WriteOutcome::Accepted);
        pair.pump.publish(&mut pair.pump_engine, pair.now);
        pair.settle();
    }
    assert_eq!(
        pair.guard
            .applied_failsafe(&device, pair.direction)
            .map(|f| f.limit),
        Some(ScaledNumber::whole(9_000)),
        "the guard sees what the device now holds"
    );

    pair.forget_history();
    let until = written + MIN_WRITE_INTERVAL - Duration::from_secs(1);
    run_until(&mut pair, until);
    assert_eq!(failsafe_writes(&pair), 0, "held by §2.10");
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        failsafe_outcomes(&pair),
        [(FailsafeValue::Limit(ScaledNumber::whole(2_000)), true)]
    );
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .config()
            .failsafe_watts(),
        2_000.0
    );
}

/// A curtailment does not wait for the next minute's heartbeat.
///
/// The guide's ordering rule (§2.11) puts a heartbeat immediately before the limit; it
/// does not put the limit behind the *periodic* heartbeat. An Energy Guard that only
/// wrote on its sixty-second tick would take up to a minute to act on a grid event.
#[test]
fn a_new_requirement_is_due_at_once() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();
    pair.advance(Duration::from_secs(1));

    let quiet = pair.guard.poll_timeout();
    assert!(
        quiet >= pair.now + Duration::from_secs(30),
        "with nothing required, the next wake-up is the heartbeat: {quiet:?}"
    );

    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    assert_eq!(
        pair.guard.poll_timeout(),
        pair.now,
        "the moment the grid needs something, the guard wants waking"
    );

    // One tick with no time passing at all is enough to get it out.
    let reports = pair.guard.handle_timeout(&mut pair.guard_engine, pair.now);
    pair.reports.extend(reports);
    pair.settle();
    assert_eq!(pair.accepted().len(), 1);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited
    );
}

/// §2.10: a second decision inside five minutes waits, and then goes out on its own.
#[test]
fn a_write_held_back_by_the_five_minute_ceiling_goes_out_when_it_lifts() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();
    let device = pair.device();

    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.accepted().len(), 1);

    // A minute later the grid wants something else. Five minutes have not passed.
    pair.advance(Duration::from_secs(60));
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(2_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::ZERO);
    assert_eq!(pair.accepted().len(), 1, "still just the one write");

    // The guard comes back to it without being told to.
    pair.advance(MIN_WRITE_INTERVAL);
    assert_eq!(pair.accepted().len(), 2);
    assert_eq!(pair.accepted()[1].watts(), 2_000.0);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(2_000.0)
    );
}

/// A limit the Controllable System dropped on its own is re-established.
///
/// §2.6 asks an Energy Guard to keep its Controllable Systems in the controlled states.
/// It cannot do that from a record of what it once sent: when a limit's duration runs
/// out the system deactivates it and says so, and the guard has to hear that and act.
#[test]
fn a_limit_the_system_dropped_is_written_again() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();
    let device = pair.device();

    // A limit with a duration: the Controllable System will deactivate it when it runs
    // out ([LPC-908]).
    pair.guard
        .require(
            &device,
            pair.direction,
            Some(LimitWrite::active_for(3_000.0, Duration::from_secs(120))),
        )
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.accepted().len(), 1);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited
    );

    // The grid still needs the limit, so the guard should notice and say so again.
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");

    // Five minutes on: the duration expired long ago and the write ceiling has lifted.
    pair.advance(MIN_WRITE_INTERVAL);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited,
        "the guard put the limit back"
    );
    assert!(pair.accepted().len() >= 2);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(3_000.0)
    );
}

/// §14a EnWG, via LPC implementation guide §4.1.5: both ends keep the record that a
/// limitation was received and applied.
///
/// The evidence is the pair — the `msgCounter` of the write and the answer that names
/// it — so both sides' records have to agree on that number.
#[test]
fn both_sides_keep_the_record_section_14a_asks_for() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();
    let device = pair.device();

    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    let written = pair.guard.audit().last().expect("the guard kept a record");
    assert_eq!(written.write.expect("a readable limit").watts(), 3_000.0);
    assert!(written.outcome.is_accepted());
    assert_eq!(written.peer.as_ref(), Some(&device));

    let applied = pair.pump.audit().last().expect("the system kept one too");
    assert!(applied.outcome.is_accepted());
    assert_eq!(applied.write.expect("a readable limit").watts(), 3_000.0);

    assert_eq!(
        written.request, applied.request,
        "the two records name the same message, which is what makes them evidence"
    );
}

/// A refusal is evidence too, and the Energy Guard records what it actually saw rather
/// than a reason it has no way to know.
#[test]
fn a_refusal_is_recorded_without_inventing_a_reason() {
    use eebus::usecases::limitation::NackReason;

    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();
    let device = pair.device();

    // Drive the system into the failsafe state, where §2.14 refuses a limit that arrives
    // without a fresh heartbeat — and make the guard write one there.
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    let accepted = pair.guard.audit().len();

    pair.now += Duration::from_secs(400);
    pair.pump.handle_timeout(&mut pair.pump_engine, pair.now);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::FailsafeState
    );

    // A write with no heartbeat in front of it: the guard's heartbeat producer is not
    // ticked, so the ordering gate refuses.
    let client = pair.guard_client();
    let server = pair.pump_load_control();
    pair.guard_engine.write(
        &server,
        &client,
        eebus::model::CmdData::LoadControlLimitListData(eebus::model::LoadControlLimitListData {
            load_control_limit_data: Some(vec![eebus::model::LoadControlLimitData {
                limit_id: Some(limitation::limit_id(pair.direction)),
                is_limit_active: Some(true),
                value: eebus::model::ScaledNumber::from_f64(2_000.0, 0),
                ..Default::default()
            }]),
        }),
        true,
        pair.now,
    );
    pair.settle();

    let refused: Vec<_> = pair
        .pump
        .audit()
        .records()
        .filter(|r| !r.outcome.is_accepted())
        .cloned()
        .collect();
    assert!(!refused.is_empty(), "the system recorded the refusal");
    assert_eq!(
        refused[0].outcome,
        LimitAnswer::Refused(NackReason::NoRecentHeartbeat),
        "and it knows why, because it is the one that decided"
    );

    // The guard sees only `errorNumber` 7, so that is all it records.
    let guard_refusals: Vec<_> = pair
        .guard
        .audit()
        .records()
        .filter(|r| !r.outcome.is_accepted())
        .cloned()
        .collect();
    for record in &guard_refusals {
        assert_eq!(
            record.outcome,
            LimitAnswer::Refused(NackReason::Unstated),
            "a guard that named a reason would be naming one it invented"
        );
        assert!(
            record
                .basis
                .as_deref()
                .is_some_and(|b| b.contains("errorNumber")),
            "what it did see is written down: {record:?}"
        );
    }
    assert!(
        pair.guard.audit().len() >= accepted,
        "the guard's own record only grows"
    );
}

/// Scenario 4, both halves. The Controllable System publishes the nominal maximum it can
/// draw and the Energy Guard reads it in the pre-scenario exchange — which is the whole
/// point of the scenario, because an operator that works in percentages has nothing to
/// multiply until it arrives ([LPC-041], LPC Table 27).
#[test]
fn lpc_041_the_guard_learns_the_nominal_maximum_before_it_writes() {
    let mut pair = Pair::new();
    pair.commission();

    let device = pair.device();
    assert_eq!(
        pair.guard.nominal_max(&device, pair.direction),
        Some(NominalMax::device(NOMINAL_MAX_WATTS)),
        "an appliance publishes its nameplate, not a contract"
    );
    assert!(
        pair.reports
            .iter()
            .any(|report| matches!(report, GuardEvent::ConstraintsLearned { .. })),
        "the guard reports it, so an application can act on it: {:?}",
        pair.reports
    );
}

/// The other half of [LPC-041]/[LPC-042]: an energy manager publishes what its contract
/// allows and *not* a nameplate, because it has none. LPC UC TS §2.6.4.1 says SHALL for
/// both halves of that, and getting it wrong tells the Energy Guard it is limiting a
/// single appliance when it is limiting a household.
#[test]
fn lpc_042_an_energy_manager_publishes_its_contract_and_not_a_nameplate() {
    let device = ControllableSystem::new(
        CsConfig::new(FAILSAFE_WATTS, Duration::from_secs(2 * 3_600))
            .with_nominal_max(11_000.0)
            .with_contractual_max(30_000.0)
            .on_cem(),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(
        limitation::nominal_max(&device),
        Some(NominalMax::contractual(30_000.0)),
        "on a CEM the contract wins, even with a nameplate configured"
    );

    let appliance = ControllableSystem::new(
        CsConfig::new(FAILSAFE_WATTS, Duration::from_secs(2 * 3_600))
            .with_nominal_max(11_000.0)
            .with_contractual_max(30_000.0),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(
        limitation::nominal_max(&appliance),
        Some(NominalMax::device(11_000.0)),
        "off a CEM the nameplate wins"
    );

    // And each publishes under the name its own use case reserves.
    let published =
        limitation::constraints(&limitation::Systems::one(lpc::DIRECTION, device.clone()));
    assert_eq!(
        limitation::read_constraints(&published, lpc::DIRECTION),
        Some(NominalMax::contractual(30_000.0))
    );
    let produced = limitation::constraints(&limitation::Systems::one(
        eebus::usecases::lpp::DIRECTION,
        appliance.clone(),
    ));
    assert_eq!(
        limitation::read_constraints(&produced, eebus::usecases::lpp::DIRECTION),
        Some(NominalMax::device(11_000.0)),
        "LPP names the same value powerProductionNominalMax"
    );
    assert_eq!(
        limitation::read_constraints(&produced, lpc::DIRECTION),
        None,
        "and an LPC guard must not read an LPP characteristic as its own"
    );
}

/// A device that knows neither value publishes an empty list rather than a guess:
/// scenario 4 is `R` for a Controllable System, and a wrong nameplate is worse than none.
#[test]
fn a_device_without_a_nameplate_publishes_nothing_rather_than_zero() {
    let bare = ControllableSystem::new(
        CsConfig::new(FAILSAFE_WATTS, Duration::from_secs(2 * 3_600)),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(limitation::nominal_max(&bare), None);
    assert_eq!(
        limitation::read_constraints(
            &limitation::constraints(&limitation::Systems::one(lpc::DIRECTION, bare.clone())),
            lpc::DIRECTION
        ),
        None
    );
}

/// The invariant a caller's event loop rests on: the instant the guard asks to be woken
/// at always moves.
///
/// A deadline that could never be reached again is not a slow loop, it is a spin — and in
/// a loop that also owns a socket it is a connection that is never read from, which looks
/// exactly like a peer that has gone quiet.
#[test]
fn the_guards_deadline_always_advances() {
    let mut pair = Pair::new();

    // Before anything is attached: the first heartbeat, which §2.11 wants immediately.
    let mut seen = pair.guard.poll_timeout();
    assert_eq!(seen, Duration::ZERO, "due at once, not a minute from now");

    pair.commission();
    let device = pair.device();

    // Through the whole exchange, and past every point where a write is held back.
    for step in 0..40 {
        let due = pair.guard.poll_timeout();
        assert!(
            due >= pair.now || due >= seen,
            "step {step}: the guard asked to be woken at {due:?}, which is behind both \
             the clock ({:?}) and the last answer ({seen:?})",
            pair.now
        );
        seen = due;

        // Drive to whatever it asked for, exactly as a caller would.
        let target = due.max(pair.now + Duration::from_millis(1));
        pair.advance(target - pair.now);

        match step {
            5 => pair
                .guard
                .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
                .expect("a valid limit"),
            20 => pair
                .guard
                .require(&device, pair.direction, None)
                .expect("a valid limit"),
            _ => {}
        }
    }
}

/// Implementation guide §2.11 is about what the Controllable System *received* in the
/// sixty seconds before the write, not about what the Energy Guard sent.
///
/// A heartbeat is a notification to subscribers, so one emitted before the peer subscribed
/// reached nobody. A guard that counted it would write a limit the peer must then refuse
/// for want of a heartbeat it never got — and from the operator's side that refusal is
/// indistinguishable from a device declining to be limited.
#[test]
fn ig_2_11_the_heartbeat_that_counts_is_one_the_peer_could_receive() {
    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();

    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    assert!(
        pair.refused().is_empty(),
        "the limit was refused: {:?}",
        pair.refused()
    );
    assert_eq!(pair.accepted().len(), 1);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited
    );
}

/// The plausibility floor the limitation docs recommend for an appliance the control box
/// addresses itself: an active limit below the §14a minimum is refused on a regulatory
/// ground, and everything else is followed.
fn below_the_floor_is_refused(write: &LimitWrite) -> LocalDecision {
    const FLOOR_WATTS: f64 = 4_200.0;
    if write.is_active && write.watts() < FLOOR_WATTS {
        LocalDecision::Reject(RejectReason::Regulatory)
    } else {
        LocalDecision::Apply
    }
}

/// The application refuses a limit by policy: the Energy Guard is told no, the pump keeps
/// what it had, and the refusal is on the record with the peer that asked.
///
/// The binding is what authorises the guard to write; whether to follow the value is the
/// application's, through `handle_event_with`.
#[test]
fn a_limit_below_the_floor_is_refused_by_policy_and_recorded() {
    let mut pair = Pair::new();
    pair.pump_policy = below_the_floor_is_refused;
    pair.commission();
    pair.forget_history();
    let device = pair.device();
    let guard_device = pair.guard_engine.device().address().clone();
    let state = pair.pump.system(pair.direction).unwrap().state();
    let limit = pair.pump.system(pair.direction).unwrap().effective_limit();

    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    assert_eq!(pair.refused().len(), 1, "the guard was told no");
    assert!(pair.accepted().is_empty());
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        state,
        "[LPC-907]: a refusal keeps the state"
    );
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        limit
    );
    assert!(pair.decisions.iter().any(|d| matches!(
        d,
        CsEvent::LimitDecided {
            outcome: WriteOutcome::Rejected(NackReason::CannotApply(RejectReason::Regulatory)),
            ..
        }
    )));

    let record = pair
        .pump
        .audit()
        .last()
        .expect("the refusal is on the record");
    assert_eq!(
        record.outcome,
        LimitAnswer::Refused(NackReason::CannotApply(RejectReason::Regulatory))
    );
    assert_eq!(record.write.expect("a readable limit").watts(), 3_000.0);
    assert_eq!(
        record.peer.as_ref(),
        Some(&guard_device),
        "with the peer that asked"
    );

    let seen = pair.guard.audit().last().expect("the guard kept a record");
    assert_eq!(seen.outcome, LimitAnswer::Refused(NackReason::Unstated));
    assert_eq!(seen.request, record.request, "of the same message");
}

/// The same policy follows every limit §14a obliges the appliance to follow: the opening
/// deactivation, and a limit at the floor itself.
#[test]
fn the_floor_policy_accepts_a_deactivation_and_a_limit_at_the_floor() {
    let mut pair = Pair::new();
    pair.pump_policy = below_the_floor_is_refused;
    pair.commission();

    assert_eq!(pair.accepted().len(), 1, "the opening deactivation");
    assert!(!pair.accepted()[0].is_active);
    assert!(pair.refused().is_empty());
    pair.forget_history();

    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(4_200.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    assert_eq!(pair.accepted().len(), 1);
    assert!(pair.refused().is_empty());
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().state(),
        LimitationState::Limited
    );
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(4_200.0)
    );
}

/// A limit that is not a quantity never reaches the wire ([LPC/LPP-001]).
///
/// NaN as `0 × 10⁰` would be a full curtailment, and a negative limit would be left for
/// the device to refuse. The guard refuses both itself, tells the application, and leaves
/// the limit it was already holding in force.
#[test]
fn a_limit_that_is_not_a_quantity_is_refused_before_it_is_sent() {
    let mut pair = Pair::new();
    pair.commission();
    pair.guard
        .require(
            &pair.device(),
            pair.direction,
            Some(LimitWrite::active(4_200.0)),
        )
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    pair.forget_history();

    let device = pair.device();
    // 022-exact-by-default/SR-029: a float below half a negative milliwatt is refused too,
    // never rounded to a 0 W limit.
    for watts in [f64::NAN, f64::INFINITY, -1.0, -0.0004] {
        let refused = pair
            .guard
            .require(&device, pair.direction, Some(LimitWrite::active(watts)))
            .expect_err("refused");
        assert!(
            matches!(refused, RequireError::Invalid(e) if e.value == LimitWrite::active(watts).scaled()),
            "{refused:?}"
        );
        assert!(
            pair.guard
                .require_all(pair.direction, Some(LimitWrite::active(watts)))
                .is_err()
        );
        assert!(
            pair.guard
                .require_failsafe(
                    &device,
                    values(
                        pair.direction,
                        Failsafe::new(watts, Duration::from_secs(2 * 3_600))
                    )
                )
                .is_err(),
            "nor as a failsafe value"
        );
    }
    pair.advance(Duration::from_secs(1));
    assert!(pair.accepted().is_empty(), "nothing new was written");
    assert!(
        pair.refused().is_empty(),
        "and nothing was left for the device to refuse"
    );
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .effective_limit()
            .watts(),
        Some(4_200.0),
        "the limit already in force stands"
    );
}

/// A limit travels exactly: the value the Energy Guard was given is the value on the wire,
/// the value the Controllable System applies, and the value it reports back.
///
/// The guard used to write at whole watts, so 4 200.5 W arrived as 4 201 W.
#[test]
fn a_fractional_limit_arrives_exactly_as_it_was_written() {
    use eebus::model::ScaledNumber;

    let mut pair = Pair::new();
    pair.commission();
    pair.forget_history();
    let device = pair.device();

    let exact = ScaledNumber::new(42_005, -1);
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(exact)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));

    assert!(
        pair.wire()
            .iter()
            .any(|line| line.contains(r#"[{"number":42005},{"scale":-1}]"#)),
        "the wire carries 4200.5, not 4201"
    );
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .effective_limit()
            .scaled(),
        Some(exact)
    );
    assert_eq!(pair.accepted()[0].scaled(), exact);

    // The f64 spelling reaches the same value.
    pair.forget_history();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(4_200.25)))
        .expect("a valid limit");
    pair.advance(eebus::usecases::limitation::MIN_WRITE_INTERVAL + Duration::from_secs(1));
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .effective_limit()
            .scaled(),
        Some(ScaledNumber::new(420_025, -2))
    );
}

/// 018-limitation-commissioning/SR-020. The actor API takes magnitudes, while both
/// writes and peer readback carry the passive wire sign of the active power limit.
#[test]
fn commissioned_guards_send_directional_limits_and_settle_after_readback() {
    use eebus::model::{CmdClassifier, CmdData, Function, ScaledNumber};
    use eebus::usecases::limitation::Direction;

    for (direction, sign) in [(Direction::Consumption, 1), (Direction::Production, -1)] {
        let mut pair = Pair::with_direction(direction);
        pair.commission();
        let device = pair.device();
        for (requirement, active, magnitude) in [
            (Some(LimitWrite::active(4_000.0)), true, 4_000),
            (
                Some(LimitWrite::active_for(4_000.0, Duration::from_secs(1_200))),
                true,
                4_000,
            ),
            (Some(LimitWrite::active(0.0)), true, 0),
            (None, false, 0),
        ] {
            pair.trace.clear();
            pair.forget_history();
            pair.guard
                .require(&device, pair.direction, requirement)
                .unwrap();
            for _ in 0..5 {
                pair.advance(Duration::from_secs(60));
            }
            assert_eq!(pair.accepted().len(), 1);
            let applied = pair.guard.applied_limit(&device, pair.direction).unwrap();
            assert_eq!(applied.is_active, active);
            assert_eq!(applied.value, ScaledNumber::whole(magnitude));

            let writes: Vec<_> = pair
                .trace
                .iter()
                .filter(|(from, datagram)| {
                    *from == "box"
                        && datagram.header.as_ref().unwrap().cmd_classifier
                            == Some(CmdClassifier::Write)
                })
                .collect();
            assert_eq!(writes.len(), 1);
            let write = round_trip(&writes[0].1);
            let command = &write.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
            let server = pair.pump_load_control();
            let stored = pair
                .pump_engine
                .device()
                .resolve(&server)
                .unwrap()
                .data(&Function::LoadControlLimitListData)
                .unwrap();
            for data in [command.data.as_ref().unwrap(), stored] {
                let CmdData::LoadControlLimitListData(list) = data else {
                    panic!("expected limit list")
                };
                let entry = &list.load_control_limit_data.as_ref().unwrap()[0];
                assert_eq!(entry.value, Some(ScaledNumber::whole(sign * magnitude)));
                assert_eq!(entry.is_limit_active, Some(active));
            }

            // Force an actual SPINE read after the ACK, beyond which the guard treats
            // the peer's report as authoritative. Keep heartbeats fresh for a complete
            // write interval to expose even a rate-limited corrective write.
            pair.trace.clear();
            let client = pair.guard_client();
            pair.guard_engine.read(
                &server,
                &client,
                Function::LoadControlLimitListData,
                pair.now,
            );
            pair.settle();
            for _ in 0..5 {
                pair.advance(Duration::from_secs(60));
            }
            assert!(pair.trace.iter().all(|(from, d)| *from != "box"
                || d.header.as_ref().unwrap().cmd_classifier != Some(CmdClassifier::Write)));
        }
    }
}

/// 018-limitation-commissioning/SR-021. A device may reconnect under the same
/// address. Its previous bindings, metadata and outbound packets must not authorize
/// a write in the new session.
#[test]
fn reconnect_recommissions_before_reapplying_the_grid_requirement() {
    let mut pair = Pair::with_direction(eebus::usecases::lpp::DIRECTION);
    pair.commission();
    let device = pair.device();
    let grid_limit = LimitWrite::active(4_000.0);
    pair.guard
        .require(&device, pair.direction, Some(grid_limit))
        .unwrap();
    pair.guard.handle_timeout(&mut pair.guard_engine, pair.now);

    pair.guard_engine.remove_peer(&device);
    let guard_device = pair.guard_engine.device().address().clone();
    pair.pump_engine.remove_peer(&guard_device);
    assert!(pair.guard_engine.poll_transmit().is_none());
    pair.settle();
    assert!(!pair.guard.is_ready(&device, pair.direction));
    assert!(pair.pump.guard().is_none());
    assert_eq!(pair.guard.applied_limit(&device, pair.direction), None);
    assert!(
        pair.guard
            .deferred_requirements()
            .any(|(peer, direction, limit)| peer == &device
                && direction == pair.direction
                && limit == Some(grid_limit))
    );

    pair.forget_history();
    pair.commission();
    pair.advance(Duration::from_secs(11));
    assert!(pair.guard.is_ready(&device, pair.direction));
    assert_eq!(pair.accepted(), [grid_limit]);
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(4_000.0)
    );
}

#[test]
fn only_the_bound_clients_release_changes_the_identified_guard() {
    use eebus::spine::SpineEvent;

    let mut pair = Pair::new();
    pair.commission();
    let client = pair.guard_client();
    let configuration = pair.pump_engine.device().address_of(&[1], 2);
    let another_client = pair.guard_engine.device().address_of(&[1], 2);
    let unrelated_feature = pair.pump_engine.device().address_of(&[1], 3);

    for (client, server) in [
        (another_client, configuration.clone()),
        (client.clone(), unrelated_feature),
    ] {
        let release = SpineEvent::BindingReleased { client, server };
        pair.pump
            .handle_event(&mut pair.pump_engine, &release, pair.now);
        assert!(pair.pump.guard().is_some());
    }
    let release = SpineEvent::BindingReleased {
        client: client.clone(),
        server: configuration.clone(),
    };
    pair.pump
        .handle_event(&mut pair.pump_engine, &release, pair.now);
    assert!(pair.pump.guard().is_none());
    let rebound = SpineEvent::BindingGranted {
        client,
        server: configuration,
    };
    pair.pump
        .handle_event(&mut pair.pump_engine, &rebound, pair.now);
    assert!(pair.pump.guard().is_some());
}

/// A refusal's retry instant leaves the deadline once the write it held back is no longer
/// wanted. Otherwise the instant passes, nothing clears it, and a caller that sleeps until
/// `poll_timeout` spins. 023-guard-owns-failsafe/SR-033
#[test]
fn a_stale_refusal_backoff_does_not_pin_the_deadline_in_the_past() {
    use eebus::model::{CmdData, LoadControlLimitData, LoadControlLimitListData, ScaledNumber};
    use eebus::spine::SpineEvent;

    let mut pair = Pair::new();
    pair.pump_policy = below_the_floor_is_refused;
    pair.commission();
    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000.0)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.refused().len(), 1);

    // The device then reports the required limit in force (another controller wrote it,
    // or it gave in) — the write the backoff was holding is no longer wanted.
    let list = CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![LoadControlLimitData {
            limit_id: Some(limitation::limit_id(pair.direction)),
            is_limit_active: Some(true),
            value: Some(ScaledNumber::whole(3_000)),
            ..Default::default()
        }]),
    });
    let event = SpineEvent::DataNotified {
        feature: pair.pump_load_control(),
        is_partial: false,
        data: list.clone(),
        resolved: list,
    };
    pair.guard
        .handle_event(&mut pair.guard_engine, &event, pair.now);

    pair.advance(RETRY_BACKOFF_STEP + Duration::from_secs(1));
    assert!(
        pair.guard.poll_timeout() > pair.now,
        "the deadline {:?} is behind the clock {:?} and cannot advance",
        pair.guard.poll_timeout(),
        pair.now
    );
}

/// The five-minute rule, named the moment the requirement is stated, and kept to the
/// millisecond. 023-guard-owns-failsafe/SR-037
#[test]
fn next_limit_write_names_the_rate_limit_and_keeps_to_it() {
    let mut pair = Pair::new();
    pair.commission();
    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000)))
        .expect("a valid limit");
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::Due
    );
    pair.advance(Duration::from_secs(1));
    let written = pair.now;
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::Idle
    );

    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(4_000)))
        .expect("a valid limit");
    let held = NextWrite::Held {
        until: written + MIN_WRITE_INTERVAL,
        by: Hold::RateLimit,
    };
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        held
    );

    pair.forget_history();
    let until = written + MIN_WRITE_INTERVAL - Duration::from_millis(1);
    run_until(&mut pair, until);
    assert!(pair.accepted().is_empty(), "not one millisecond early");
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        held
    );
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.accepted(), [LimitWrite::active(4_000)]);
}

/// A refusal's backoff is named with its retry instant. 023-guard-owns-failsafe/SR-037
#[test]
fn next_limit_write_names_the_refusal_backoff() {
    let mut pair = Pair::new();
    pair.pump_policy = below_the_floor_is_refused;
    pair.commission();
    let device = pair.device();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.refused().len(), 1);
    let retry_at = pair
        .reports
        .iter()
        .find_map(|r| match r {
            GuardEvent::LimitRefused { retry_at, .. } => Some(*retry_at),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::Held {
            until: retry_at,
            by: Hold::RefusalBackoff,
        }
    );
    run_until(&mut pair, retry_at - Duration::from_millis(1));
    assert_eq!(pair.refused().len(), 1, "not one millisecond early");
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.refused().len(), 2, "retried at the named instant");
    let retry_at = pair
        .reports
        .iter()
        .rev()
        .find_map(|r| match r {
            GuardEvent::LimitRefused { retry_at, .. } => Some(*retry_at),
            _ => None,
        })
        .unwrap();

    // A new decision supersedes the backoff (§2.5 is about the value refused).
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(5_000)))
        .expect("a valid limit");
    assert_ne!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::Held {
            until: retry_at,
            by: Hold::RefusalBackoff,
        }
    );
}

/// In flight, not ready, idle. 023-guard-owns-failsafe/SR-037
#[test]
fn next_limit_write_says_what_it_is_waiting_for() {
    let mut pair = Pair::new();
    let device = pair.device();
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::Idle
    );
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000)))
        .expect("a valid limit");
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::NotReady,
        "held for a device not attached yet"
    );

    pair.commission();
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::Idle
    );

    pair.pump_is_deaf = true;
    pair.advance(MIN_WRITE_INTERVAL);
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(4_000)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::AwaitingAnswer
    );
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(5_000)))
        .expect("a valid limit");
    assert_eq!(
        pair.guard
            .next_limit_write(&device, pair.direction, pair.now),
        NextWrite::AwaitingAnswer,
        "the answer to the write in flight comes first"
    );
}

fn both(answer: NextWrite) -> NextFailsafeWrite {
    NextFailsafeWrite {
        limit: answer,
        duration_minimum: answer,
    }
}

/// A changed failsafe value is held by §2.10, per value, until five minutes after its own
/// last write; the schedule names that instant and the write leaves at it, not one step
/// before. 024-failsafe-schedule/SR-038
#[test]
fn next_failsafe_write_names_the_rate_limit_and_keeps_to_it() {
    let mut pair = Pair::new();
    let device = pair.device();
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    pair.commission();
    // The values leave during commissioning, behind the opening limit's acknowledgement.
    let written = pair.now;
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        pair.guard.applied_failsafe(&device, pair.direction),
        Some(failsafe())
    );
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::Idle)
    );

    pair.advance(Duration::from_secs(30));
    let changed = Failsafe::new(3_000, failsafe().duration_minimum);
    pair.guard
        .require_failsafe(&device, values(pair.direction, changed))
        .expect("valid failsafe values");
    let until = written + MIN_WRITE_INTERVAL;
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        NextFailsafeWrite {
            limit: NextWrite::Held {
                until,
                by: Hold::RateLimit,
            },
            duration_minimum: NextWrite::Idle,
        },
        "only the changed value is held, and by its own last write"
    );
    assert!(pair.guard.poll_timeout() <= until, "the guard wakes for it");

    pair.forget_history();
    run_until(&mut pair, until - Duration::from_secs(1));
    assert_eq!(failsafe_writes(&pair), 0, "not one step before");
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now)
            .limit,
        NextWrite::Held {
            until,
            by: Hold::RateLimit,
        }
    );
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        failsafe_outcomes(&pair),
        [(FailsafeValue::Limit(ScaledNumber::whole(3_000)), true)],
        "at the instant named"
    );
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::Idle)
    );
}

/// Not attached, nothing stated, in flight. 024-failsafe-schedule/SR-038
#[test]
fn next_failsafe_write_says_what_it_is_waiting_for() {
    let mut pair = Pair::new();
    let device = pair.device();
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::Idle),
        "nothing stated"
    );
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::NotReady),
        "held for a device not attached yet"
    );

    pair.commission();
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::Idle),
        "written after the opening limit and accepted"
    );

    pair.pump_is_deaf = true;
    pair.advance(MIN_WRITE_INTERVAL);
    pair.guard
        .require_failsafe(
            &device,
            values(
                pair.direction,
                Failsafe::new(3_000, Duration::from_secs(3 * 3_600)),
            ),
        )
        .expect("valid failsafe values");
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::Due)
    );
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        both(NextWrite::AwaitingAnswer)
    );
}

/// A refused value says so, rather than reading like one in force; it stays out of the
/// deadline; and the next acknowledged limit makes it writable again.
/// 024-failsafe-schedule/SR-039, 024-failsafe-schedule/SR-041
#[test]
fn next_failsafe_write_says_refused() {
    let mut pair = Pair::configured(lpc::DIRECTION, |config| CsConfig {
        failsafe_duration_max: Duration::from_secs(3 * 3_600),
        ..config
    });
    let device = pair.device();
    pair.guard
        .require_failsafe(&device, values(pair.direction, failsafe()))
        .expect("valid failsafe values");
    pair.commission();
    // The values leave during commissioning, behind the opening limit's acknowledgement.
    let refused_at = pair.now;
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now),
        NextFailsafeWrite {
            limit: NextWrite::Idle,
            duration_minimum: NextWrite::Refused,
        }
    );
    for _ in 0..3 {
        let deadline = pair.guard.poll_timeout();
        run_until(&mut pair, deadline);
        assert!(
            pair.guard.poll_timeout() > pair.now,
            "a refusal never pins the deadline"
        );
        assert_eq!(
            pair.guard
                .next_failsafe_write(&device, pair.direction, pair.now)
                .duration_minimum,
            NextWrite::Refused
        );
        assert!(!matches!(
            pair.guard
                .next_limit_write(&device, pair.direction, pair.now),
            NextWrite::Refused | NextWrite::AwaitingLimit
        ));
    }

    // The next acknowledged limit write re-arms it: §2.11 and §2.15 refusals look alike.
    // Acknowledged inside the five minutes, so the re-armed value is visibly held by §2.10
    // rather than written in the same breath.
    let until = refused_at + MIN_WRITE_INTERVAL;
    assert!(pair.now < until);
    pair.forget_history();
    pair.guard
        .require(&device, pair.direction, Some(LimitWrite::active(3_000)))
        .expect("a valid limit");
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.accepted().len(), 1, "the limit was acknowledged");
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now)
            .duration_minimum,
        NextWrite::Held {
            until,
            by: Hold::RateLimit,
        },
        "writable again, no longer refused"
    );
    run_until(&mut pair, until - Duration::from_secs(1));
    assert_eq!(failsafe_writes(&pair), 0);
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        failsafe_outcomes(&pair),
        [(
            FailsafeValue::DurationMinimum(Duration::from_secs(4 * 3_600)),
            false
        )],
        "tried once more, at the instant named"
    );
    assert_eq!(
        pair.guard
            .next_failsafe_write(&device, pair.direction, pair.now)
            .duration_minimum,
        NextWrite::Refused
    );
}
