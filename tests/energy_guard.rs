//! What an Energy Guard owes a device when things go wrong: refusals, silence, lost
//! connections, limits that run out, and peers that take only whole lists.

mod common;

use core::time::Duration;

use common::*;
use eebus::model::*;
use eebus::spine::{
    Engine, LocalDevice, LocalEntity, LocalFeature, Operations, SpineEvent, node_management,
};
use eebus::usecases::limitation::{
    self, Direction, EffectiveLimit, EnergyGuardActor, Failsafe, FailsafeValues, GuardEvent, Hold,
    LimitAnswer, LimitWrite, LocalDecision, MIN_WRITE_INTERVAL, NackReason, NextWrite,
    RETRY_BACKOFF_STEP, RejectReason,
};
use eebus::usecases::{lpc, lpp};

const fn s(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn refuse(_: &LimitWrite) -> LocalDecision {
    LocalDecision::Reject(RejectReason::SafetyRelated)
}

impl Pair {
    /// Lets time pass a second at a time, as a running hub does.
    fn run(&mut self, seconds: u64) {
        for _ in 0..seconds {
            self.advance(s(1));
        }
    }

    /// Commissioned, the opening write and the failsafe values answered, §2.10 idle.
    fn settled() -> Self {
        let mut pair = Self::new();
        pair.commission();
        pair.run(400);
        pair.forget_history();
        pair.guard.audit_mut().drain();
        pair
    }

    fn disconnect(&mut self) {
        let (pump, guard) = (self.device(), self.guard_engine.device().address().clone());
        self.guard_engine.remove_peer(&pump);
        self.pump_engine.remove_peer(&guard);
        self.settle();
    }

    fn require(&mut self, limit: impl Into<Option<LimitWrite>>) {
        let device = self.device();
        self.guard
            .require(&device, self.direction, limit.into())
            .unwrap();
    }

    fn next(&self) -> NextWrite {
        self.guard
            .next_limit_write(&self.device(), self.direction, self.now)
    }

    /// The seconds until the pump follows `limit`, up to `most`.
    fn seconds_until(&mut self, limit: EffectiveLimit, most: u64) -> Option<u64> {
        (1..=most).find(|_| {
            self.advance(s(1));
            self.pump.system(self.direction).unwrap().effective_limit() == limit
        })
    }

    /// A report of the pump's limit, as its `LoadControl` would notify it.
    fn notify_limit(&mut self, watts: i64, left: &str) {
        let list = CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(limitation::limit_id(lpc::DIRECTION)),
                is_limit_changeable: Some(true),
                is_limit_active: Some(true),
                value: Some(ScaledNumber::whole(watts)),
                time_period: Some(TimePeriod {
                    end_time: Some(String::from(left).into()),
                    ..Default::default()
                }),
            }]),
        });
        let event = SpineEvent::DataNotified {
            feature: self.pump_load_control(),
            is_partial: false,
            data: list.clone(),
            resolved: list,
        };
        let reports = self
            .guard
            .handle_event(&mut self.guard_engine, &event, self.now);
        self.reports.extend(reports);
        self.settle();
    }

    fn answers(&self) -> Vec<LimitAnswer> {
        self.guard.audit().records().map(|r| r.outcome).collect()
    }
}

// ---- The grid situation, and devices that are away ----------------------------------

/// §2.13: a device that reconnects is told the limit in force, never a deactivation first.
#[test]
fn a_limit_for_every_device_reaches_one_that_was_away() {
    let mut pair = Pair::settled();
    pair.disconnect();
    pair.guard
        .require_all(pair.direction, Some(LimitWrite::active(3_000)))
        .unwrap();
    pair.commission();
    pair.run(5);
    assert_eq!(pair.accepted(), [LimitWrite::active(3_000)]);
}

/// And one stated before the first connection is the opening write.
#[test]
fn a_limit_for_every_device_is_the_opening_write() {
    let mut pair = Pair::new();
    pair.guard
        .require_all(pair.direction, Some(LimitWrite::active(3_000)))
        .unwrap();
    let device = pair.device();
    assert_eq!(pair.next(), NextWrite::NotReady, "owed to {device:?}");
    pair.commission();
    pair.run(5);
    assert_eq!(pair.accepted(), [LimitWrite::active(3_000)]);
    assert!(
        !pair
            .reports
            .iter()
            .any(|r| matches!(r, GuardEvent::RequirementMissing { .. }))
    );
}

/// A release for every device replaces what was required of one that is away.
#[test]
fn a_release_for_every_device_reaches_one_that_was_away() {
    let mut pair = Pair::settled();
    pair.require(LimitWrite::active(3_000));
    pair.run(5);
    pair.disconnect();
    pair.guard.require_all(pair.direction, None).unwrap();
    pair.forget_history();
    pair.commission();
    pair.run(400);
    assert_eq!(pair.accepted(), [LimitWrite::deactivated()]);
}

/// A device's own requirement is the exception to the one for all.
#[test]
fn a_requirement_for_one_device_outranks_the_one_for_all() {
    let mut pair = Pair::settled();
    pair.disconnect();
    pair.guard
        .require_all(pair.direction, Some(LimitWrite::active(3_000)))
        .unwrap();
    pair.require(LimitWrite::active(5_000));
    pair.commission();
    pair.run(5);
    assert_eq!(pair.accepted(), [LimitWrite::active(5_000)]);
}

/// A guard that was told nothing says so before it writes, and an answer in time is what it
/// writes.
#[test]
fn a_device_with_nothing_stated_is_reported_before_the_opening_write() {
    let mut pair = Pair::new();
    pair.commission();
    let device = pair.device();
    let missing = GuardEvent::RequirementMissing {
        device: device.clone(),
        direction: pair.direction,
    };
    assert_eq!(pair.reports.first(), Some(&missing));
    assert_eq!(
        (missing.device(), missing.direction()),
        (&device, pair.direction)
    );

    // Taken up again, and answered the moment it is reported.
    pair.guard.detach(&mut pair.guard_engine, &device);
    pair.settle();
    pair.forget_history();
    let found = SpineEvent::DiscoveryUpdated { device };
    let reports = pair
        .guard
        .handle_event(&mut pair.guard_engine, &found, pair.now);
    assert_eq!(reports, [missing]);
    pair.require(LimitWrite::active(3_000));
    pair.settle();
    // The pump is still subscribed and does not ask again: ten seconds of grace.
    pair.run(11);
    assert_eq!(pair.accepted(), [LimitWrite::active(3_000)]);
}

// ---- A limit that is replaced before it is answered ----------------------------------

/// A peer that applies limits and never answers still gets a tighter one in seconds.
#[test]
fn a_changed_limit_replaces_one_that_is_never_answered() {
    let mut pair = Pair::settled();
    pair.pump_is_deaf = true;
    pair.require(LimitWrite::active(9_000));
    pair.advance(s(1));
    pair.require(LimitWrite::active(3_000));
    let seconds = pair.seconds_until(EffectiveLimit::active(3_000), 2_000);
    assert!(seconds.is_some_and(|n| n <= 11), "took {seconds:?} s");
    assert_eq!(pair.answers(), [LimitAnswer::Unanswered]);

    // The replaced write is withdrawn: §2.6.2's retransmissions carry only the new one.
    pair.trace.clear();
    pair.run(1_300);
    let writes: Vec<String> = pair
        .wire()
        .into_iter()
        .filter(|line| line.contains("box") && line.contains("loadControlLimitListData"))
        .collect();
    assert!(!writes.is_empty());
    assert!(writes.iter().all(|line| !line.contains("9000")));
}

/// Silence and refusals are errors, and §2.10 exempts what follows them.
#[test]
fn a_changed_limit_after_a_refusal_or_silence_does_not_wait_five_minutes() {
    let mut pair = Pair::settled();
    pair.pump_policy = refuse;
    pair.require(LimitWrite::active(9_000));
    pair.run(2);
    assert_eq!(pair.refused().len(), 1);
    pair.pump_policy = |_| LocalDecision::Apply;
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    assert_eq!(pair.accepted(), [LimitWrite::active(3_000)]);

    let mut pair = Pair::settled();
    pair.pump_is_deaf = true;
    pair.require(LimitWrite::active(9_000));
    pair.advance(s(1));
    pair.run(20);
    pair.pump_is_deaf = false;
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    assert_eq!(pair.accepted(), [LimitWrite::active(3_000)]);
}

/// §2.10 is a recommendation, and a curtailment that cannot wait is a reason to depart from
/// it — once.
#[test]
fn an_urgent_limit_does_not_wait_five_minutes() {
    let mut pair = Pair::settled();
    let (device, direction) = (pair.device(), pair.direction);
    assert!(!pair.guard.expedite(&device, direction), "nothing is owed");
    pair.require(LimitWrite::active(9_000));
    pair.advance(s(1));
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    assert!(matches!(
        pair.next(),
        NextWrite::Held {
            by: Hold::RateLimit,
            ..
        }
    ));
    assert!(pair.guard.expedite(&device, direction));
    assert_eq!(pair.next(), NextWrite::Due);
    pair.advance(s(1));
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .effective_limit()
            .watts(),
        Some(3_000.0)
    );

    pair.require(LimitWrite::active(2_000));
    assert!(
        matches!(pair.next(), NextWrite::Held { until, .. } if until == pair.now + MIN_WRITE_INTERVAL),
        "the exemption covered one write"
    );
}

/// Calling it while the replaced write is still in flight is not too early.
#[test]
fn an_urgent_limit_follows_the_answer_to_the_one_it_replaces() {
    let mut pair = Pair::settled();
    pair.pump_is_deaf = true;
    pair.require(LimitWrite::active(9_000));
    pair.advance(s(1));
    let (device, direction) = (pair.device(), pair.direction);
    pair.require(LimitWrite::active(3_000));
    assert!(pair.guard.expedite(&device, direction));
    assert_eq!(pair.next(), NextWrite::AwaitingAnswer);
    pair.pump_is_deaf = false;
    pair.run(11);
    assert_eq!(pair.accepted(), [LimitWrite::active(3_000)]);
}

// ---- Refusals ------------------------------------------------------------------------

/// §2.11: a refused opening write is tried again although nothing is required, because the
/// failsafe values wait for it.
#[test]
fn a_refused_opening_write_is_tried_again() {
    let mut pair = Pair::new();
    pair.pump_policy = refuse;
    pair.commission();
    pair.run(5);
    assert_eq!(pair.refused(), [LimitWrite::deactivated()]);
    assert!(matches!(
        pair.next(),
        NextWrite::Held {
            by: Hold::RefusalBackoff,
            ..
        }
    ));
    pair.pump_policy = |_| LocalDecision::Apply;
    pair.run(RETRY_BACKOFF_STEP.as_secs() + 1);
    assert_eq!(pair.accepted(), [LimitWrite::deactivated()]);
    assert!(
        pair.guard
            .applied_failsafe(&pair.device(), pair.direction)
            .is_some()
    );
}

/// The same for one that got no answer.
#[test]
fn an_unanswered_opening_write_is_sent_again() {
    let mut pair = Pair::new();
    pair.pump_policy = refuse;
    pair.commission();
    pair.run(5);
    // Refused once, so that the retry meets the silence and not the bindings.
    pair.pump_policy = |_| LocalDecision::Apply;
    pair.pump_is_deaf = true;
    pair.run(1_300);
    assert!(pair.accepted().is_empty());
    pair.pump_is_deaf = false;
    pair.run(1_300);
    assert_eq!(pair.accepted(), [LimitWrite::deactivated()]);
}

/// Stating the limit again does not disturb the retry, however often it is stated.
#[test]
fn restating_a_refused_limit_keeps_its_retry() {
    let mut pair = Pair::settled();
    pair.pump_policy = refuse;
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    let held = pair.next();
    assert_eq!(
        held,
        NextWrite::Held {
            until: pair.now + RETRY_BACKOFF_STEP,
            by: Hold::RefusalBackoff
        }
    );
    pair.require(LimitWrite::active(3_000));
    assert_eq!(pair.next(), held);
}

/// A binding another energy manager holds is reported, and asked for again.
#[test]
fn a_refused_binding_is_reported_and_requested_again() {
    let mut pair = Pair::new();
    let mut device =
        LocalDevice::new("i:999", "Other", DeviceType::EnergyManagementSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::CEM).with_feature(limitation::client_feature(1)),
        )
        .unwrap();
    let client = device.address_of(&[1], 1);
    let address = device.address().clone();
    let mut other = Engine::new(device);
    let load_control = pair.pump_load_control();
    other.request_binding(&client, &load_control, pair.now);
    while let Some(datagram) = other.poll_transmit() {
        pair.pump_engine.handle_datagram(&datagram, pair.now);
    }
    while pair.pump_engine.poll_transmit().is_some() {}

    pair.commission();
    let refused = |pair: &Pair| -> Vec<(FeatureAddress, Duration)> {
        pair.reports
            .iter()
            .filter_map(|r| match r {
                GuardEvent::BindingRefused {
                    feature, retry_at, ..
                } if *feature == pair.pump_load_control() => Some((feature.clone(), *retry_at)),
                _ => None,
            })
            .collect()
    };
    let first = pair.now + RETRY_BACKOFF_STEP;
    assert_eq!(refused(&pair), [(load_control.clone(), first)]);
    assert_eq!(pair.next(), NextWrite::NotReady);
    pair.run(61);
    assert_eq!(
        refused(&pair)[1..],
        [(load_control, first + 2 * RETRY_BACKOFF_STEP)],
        "a minute later each time"
    );

    pair.pump_engine.remove_peer(&address);
    pair.settle();
    pair.run(130);
    assert_eq!(pair.accepted(), [LimitWrite::deactivated()]);
}

// ---- A limit that runs out -----------------------------------------------------------

/// [LPC-007]: a limit for two minutes is one write, not one every five minutes.
#[test]
fn a_timed_limit_is_not_renewed() {
    let mut pair = Pair::settled();
    pair.require(LimitWrite::active_for(3_000, s(120)));
    let mut limited = 0;
    for _ in 0..3_600 {
        pair.advance(s(1));
        limited += u64::from(
            pair.pump.system(pair.direction).unwrap().effective_limit()
                == EffectiveLimit::active(3_000),
        );
    }
    assert_eq!(pair.accepted(), [LimitWrite::active_for(3_000, s(120))]);
    assert!((119..=121).contains(&limited), "limited for {limited} s");
    assert_eq!(pair.next(), NextWrite::Idle);
}

/// A reconnection repeats what is left of it, within the minute [LPC-913] allows.
#[test]
fn a_reconnection_carries_what_is_left_of_a_timed_limit() {
    let mut pair = Pair::settled();
    pair.require(LimitWrite::active_for(3_000, s(900)));
    pair.run(600);
    pair.disconnect();
    pair.run(100);
    pair.forget_history();
    pair.commission();
    pair.run(3);
    let [again] = pair.accepted()[..] else {
        panic!("one write, not {:?}", pair.accepted());
    };
    let left = again.duration.expect("still a timed limit");
    assert!((195..=201).contains(&left.as_secs()), "{left:?} left");
    pair.forget_history();

    pair.disconnect();
    pair.run(300);
    pair.commission();
    pair.run(5);
    assert_eq!(
        pair.accepted(),
        [LimitWrite::deactivated()],
        "and nothing is left of it after its end"
    );
}

/// A refusal does not extend it either.
#[test]
fn a_refused_timed_limit_ends_when_it_would_have() {
    let mut pair = Pair::settled();
    pair.pump_policy = refuse;
    pair.require(LimitWrite::active_for(3_000, s(90)));
    pair.advance(s(1));
    pair.pump_policy = |_| LocalDecision::Apply;
    pair.run(60);
    assert_eq!(pair.accepted(), [LimitWrite::active_for(3_000, s(30))]);
    pair.run(600);
    assert_eq!(pair.accepted().len(), 1);
}

/// A peer that counts down in whole seconds, or on its own clock, is not corrected.
#[test]
fn a_peers_countdown_need_not_match_to_the_millisecond() {
    let mut pair = Pair::settled();
    pair.require(LimitWrite::active_for(3_000, s(7_200)));
    pair.run(600);
    pair.advance(Duration::from_millis(20));
    pair.forget_history();
    pair.notify_limit(3_000, "PT6598S");
    assert_eq!(pair.next(), NextWrite::Idle);

    // Half an hour short is another matter: what is left goes out again.
    pair.notify_limit(3_000, "PT4800S");
    pair.advance(s(1));
    let [again] = pair.accepted()[..] else {
        panic!("one write, not {:?}", pair.accepted());
    };
    let left = again.duration.expect("a timed limit").as_secs();
    assert!((6_598..=6_601).contains(&left), "{left} s left");
}

// ---- What a write that got no answer leaves behind ------------------------------------

/// The peer may have applied the limit whose acknowledgement was lost, so a release after
/// it has to go out.
#[test]
fn a_release_is_written_after_a_lost_acknowledgement() {
    let mut pair = Pair::settled();
    pair.pump_is_deaf = true;
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(3_000)
    );
    pair.require(None);
    pair.run(1_300);
    assert_eq!(
        pair.guard.applied_limit(&pair.device(), pair.direction),
        None
    );
    pair.pump_is_deaf = false;
    pair.run(1_300);
    assert_eq!(
        pair.guard.applied_limit(&pair.device(), pair.direction),
        Some(LimitWrite::deactivated())
    );
    assert_eq!(
        pair.pump
            .system(pair.direction)
            .unwrap()
            .effective_limit()
            .watts(),
        None
    );
}

/// §4.1.5: every write has its line in the record, and silence is not called a refusal.
#[test]
fn a_write_in_flight_when_the_connection_ends_is_on_the_record() {
    // 029-audit-hardening/SR-026
    let mut pair = Pair::settled();
    pair.pump_is_deaf = true;
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    pair.disconnect();
    let record = pair.guard.audit().last().expect("a record of the write");
    assert_eq!(record.outcome, LimitAnswer::Unanswered);
    assert_eq!(record.write, Some(LimitWrite::active(3_000)));
    assert_eq!(record.peer.as_ref(), Some(&pair.device()));
    assert!(record.basis.is_some());

    let mut pair = Pair::settled();
    pair.pump_is_deaf = true;
    pair.require(LimitWrite::active(3_000));
    pair.run(1_280);
    assert_eq!(pair.answers(), [LimitAnswer::Unanswered]);

    let mut pair = Pair::settled();
    pair.pump_policy = refuse;
    pair.require(LimitWrite::active(3_000));
    pair.advance(s(1));
    assert_eq!(pair.answers(), [LimitAnswer::Refused(NackReason::Unstated)]);
}

// ---- Peers that take only whole lists --------------------------------------------------

/// A battery with one `LoadControl` and one `DeviceConfiguration` for both directions,
/// neither of which takes a partial write, and with data in both lists that is not the
/// guard's.
struct WholeLists {
    guard_engine: Engine,
    guard: EnergyGuardActor,
    battery: Engine,
    now: Duration,
    reports: Vec<GuardEvent>,
}

const CONSUMPTION: LoadControlLimitId = LoadControlLimitId(7);
const PRODUCTION: LoadControlLimitId = LoadControlLimitId(1);
const FOREIGN_LIMIT: LoadControlLimitId = LoadControlLimitId(9);
const FOREIGN_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(3);
const KEYS: [(DeviceConfigurationKeyId, DeviceConfigurationKeyValueType); 4] = [
    (FOREIGN_KEY, DeviceConfigurationKeyValueType::ScaledNumber),
    (
        DeviceConfigurationKeyId(5),
        DeviceConfigurationKeyValueType::ScaledNumber,
    ),
    (
        DeviceConfigurationKeyId(6),
        DeviceConfigurationKeyValueType::ScaledNumber,
    ),
    (
        DeviceConfigurationKeyId(8),
        DeviceConfigurationKeyValueType::Duration,
    ),
];

impl WholeLists {
    fn new() -> Self {
        let mut device =
            LocalDevice::new("i:1", "Box-1", DeviceType::ElectricitySupplySystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::GridGuard)
                    .with_feature(limitation::client_feature(1))
                    .with_feature(limitation::device_diagnosis_feature(2)),
            )
            .unwrap();
        let (client, diagnosis) = (device.address_of(&[1], 1), device.address_of(&[1], 2));
        let mut guard_engine = Engine::new(device);
        guard_engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);
        guard_engine.add_use_case([1], 1, &lpp::ENERGY_GUARD);
        let failsafe = FailsafeValues::new(s(7_200))
            .consumption(4_200)
            .production(0);
        let guard = EnergyGuardActor::new(client, diagnosis, failsafe, s(0)).unwrap();

        let mut device =
            LocalDevice::new("i:2", "Battery-1", DeviceType::HeatGenerationSystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::HeatPumpAppliance)
                    .with_feature(
                        LocalFeature::new(1, FeatureType::LoadControl, Role::Server)
                            .with_function(
                                Function::LoadControlLimitDescriptionListData,
                                Operations::read(),
                            )
                            .with_function(
                                Function::LoadControlLimitListData,
                                Operations::read_write_full(),
                            ),
                    )
                    .with_feature(
                        LocalFeature::new(2, FeatureType::DeviceConfiguration, Role::Server)
                            .with_function(
                                Function::DeviceConfigurationKeyValueDescriptionListData,
                                Operations::read(),
                            )
                            .with_function(
                                Function::DeviceConfigurationKeyValueListData,
                                Operations::read_write_full(),
                            ),
                    )
                    .with_feature(limitation::device_diagnosis_feature(3)),
            )
            .unwrap();
        let (load_control, configuration) =
            (device.address_of(&[1], 1), device.address_of(&[1], 2));
        let mut battery = Engine::new(device);
        battery.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
        battery.add_use_case([1], 1, &lpp::CONTROLLABLE_SYSTEM);
        for (feature, data) in [
            (&load_control, limit_descriptions()),
            (&load_control, limits()),
            (&configuration, key_descriptions()),
            (&configuration, keys()),
        ] {
            let feature = battery.device_mut().resolve_mut(feature).unwrap();
            feature.set_data(data).unwrap();
        }
        let mut this = Self {
            guard_engine,
            guard,
            battery,
            now: s(0),
            reports: Vec::new(),
        };
        let ours = node_management(this.guard_engine.device().address());
        let theirs = node_management(this.battery.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            this.guard_engine
                .read(&theirs, &ours, function.clone(), this.now);
            this.battery.read(&ours, &theirs, function, this.now);
        }
        this.settle();
        this
    }

    fn device(&self) -> AddressDevice {
        self.battery.device().address().clone()
    }

    fn settle(&mut self) {
        loop {
            let mut moved = false;
            while let Some(datagram) = self.guard_engine.poll_transmit() {
                self.battery
                    .handle_datagram(&round_trip(&datagram), self.now);
                moved = true;
            }
            while let Some(datagram) = self.battery.poll_transmit() {
                self.guard_engine
                    .handle_datagram(&round_trip(&datagram), self.now);
                moved = true;
            }
            while self.battery.poll_event().is_some() {}
            while let Some(event) = self.guard_engine.poll_event() {
                self.reports.extend(self.guard.handle_event(
                    &mut self.guard_engine,
                    &event,
                    self.now,
                ));
                moved = true;
            }
            if !moved {
                return;
            }
        }
    }

    fn run(&mut self, seconds: u64) {
        for _ in 0..seconds {
            self.now += s(1);
            self.reports
                .extend(self.guard.handle_timeout(&mut self.guard_engine, self.now));
            self.guard_engine.handle_timeout(self.now);
            self.battery.handle_timeout(self.now);
            self.settle();
        }
    }

    fn data(&self, feature: u32, function: &Function) -> CmdData {
        let address = self.battery.device().address_of(&[1], feature);
        let feature = self.battery.device().resolve(&address).unwrap();
        feature.data(function).unwrap().clone()
    }

    fn limits(&self) -> Vec<LoadControlLimitData> {
        match self.data(1, &Function::LoadControlLimitListData) {
            CmdData::LoadControlLimitListData(list) => list.load_control_limit_data.unwrap(),
            other => panic!("{other:?}"),
        }
    }

    fn limit(&self, id: LoadControlLimitId) -> LoadControlLimitData {
        let limits = self.limits();
        let mut found = limits.iter().filter(|l| l.limit_id == Some(id));
        let limit = found.next().unwrap_or_else(|| panic!("no {id:?}")).clone();
        assert_eq!(found.next(), None);
        limit
    }

    fn keys(&self) -> Vec<DeviceConfigurationKeyValueData> {
        match self.data(2, &Function::DeviceConfigurationKeyValueListData) {
            CmdData::DeviceConfigurationKeyValueListData(list) => {
                list.device_configuration_key_value_data.unwrap()
            }
            other => panic!("{other:?}"),
        }
    }
}

fn limit_descriptions() -> CmdData {
    let described = |(id, direction, scope)| LoadControlLimitDescriptionData {
        limit_id: Some(id),
        limit_type: Some(LoadControlLimitType::SignDependentAbsValueLimit),
        limit_category: Some(LoadControlCategory::Obligation),
        limit_direction: Some(direction),
        measurement_id: Some(MeasurementId(1)),
        unit: Some(UnitOfMeasurement::W),
        scope_type: Some(scope),
        ..Default::default()
    };
    CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
        load_control_limit_description_data: Some(
            [
                (
                    PRODUCTION,
                    EnergyDirection::Produce,
                    ScopeType::ActivePowerLimit,
                ),
                (
                    CONSUMPTION,
                    EnergyDirection::Consume,
                    ScopeType::ActivePowerLimit,
                ),
                (
                    FOREIGN_LIMIT,
                    EnergyDirection::Consume,
                    ScopeType::OverloadProtection,
                ),
            ]
            .map(described)
            .into(),
        ),
    })
}

fn foreign_limit() -> LoadControlLimitData {
    LoadControlLimitData {
        limit_id: Some(FOREIGN_LIMIT),
        is_limit_changeable: Some(true),
        is_limit_active: Some(true),
        value: Some(ScaledNumber::whole(16)),
        ..Default::default()
    }
}

fn limits() -> CmdData {
    let ours = |id| LoadControlLimitData {
        limit_id: Some(id),
        is_limit_changeable: Some(true),
        ..Default::default()
    };
    CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![ours(PRODUCTION), foreign_limit(), ours(CONSUMPTION)]),
    })
}

fn key_descriptions() -> CmdData {
    let names = [
        DeviceConfigurationKeyName::PeakPowerOfPvSystem,
        lpc::DIRECTION.failsafe_limit_key(),
        lpp::DIRECTION.failsafe_limit_key(),
        limitation::FAILSAFE_DURATION_MINIMUM_KEY,
    ];
    CmdData::DeviceConfigurationKeyValueDescriptionListData(
        DeviceConfigurationKeyValueDescriptionListData {
            device_configuration_key_value_description_data: Some(
                KEYS.into_iter()
                    .zip(names)
                    .map(
                        |((id, value_type), name)| DeviceConfigurationKeyValueDescriptionData {
                            key_id: Some(id),
                            key_name: Some(name),
                            unit: (value_type == DeviceConfigurationKeyValueType::ScaledNumber)
                                .then_some(UnitOfMeasurement::W),
                            value_type: Some(value_type),
                            ..Default::default()
                        },
                    )
                    .collect(),
            ),
        },
    )
}

fn watts(watts: i64) -> DeviceConfigurationKeyValueValue {
    DeviceConfigurationKeyValueValue {
        scaled_number: Some(ScaledNumber::whole(watts)),
        ..Default::default()
    }
}

fn keys() -> CmdData {
    let key = |id, value| DeviceConfigurationKeyValueData {
        key_id: Some(id),
        value: Some(value),
        is_value_changeable: Some(true),
    };
    CmdData::DeviceConfigurationKeyValueListData(DeviceConfigurationKeyValueListData {
        device_configuration_key_value_data: Some(vec![
            key(FOREIGN_KEY, watts(9_900)),
            key(KEYS[1].0, watts(1)),
        ]),
    })
}

/// evcc issue 34066: a peer that announces `write` without `partial` is written its whole
/// list, and nothing in it that is not the guard's changes.
#[test]
fn a_peer_without_partial_writes_is_sent_the_whole_list() {
    let mut pair = WholeLists::new();
    let device = pair.device();
    let timed = LimitWrite::active_for(4_200, s(3_600));
    pair.guard
        .require(&device, Direction::Consumption, Some(timed))
        .unwrap();
    pair.guard
        .require(
            &device,
            Direction::Production,
            Some(LimitWrite::active(500)),
        )
        .unwrap();
    pair.run(30);

    assert_eq!(pair.limit(FOREIGN_LIMIT), foreign_limit());
    let consumption = pair.limit(CONSUMPTION);
    assert_eq!(consumption.value, Some(ScaledNumber::whole(4_200)));
    assert_eq!(consumption.is_limit_changeable, Some(true));
    assert!(consumption.time_period.is_some());
    let production = pair.limit(PRODUCTION);
    assert_eq!(production.is_limit_active, Some(true));
    assert_eq!(
        production.value.and_then(|v| v.to_f64()).map(f64::abs),
        Some(500.0)
    );

    // The failsafe values, beside a key that is not the guard's.
    let keys = pair.keys();
    let value = |id| {
        let entry = keys.iter().find(|k| k.key_id == Some(id)).unwrap();
        entry.value.clone().unwrap()
    };
    assert_eq!(value(KEYS[0].0), watts(9_900));
    assert_eq!(value(KEYS[1].0), watts(4_200));
    assert_eq!(value(KEYS[2].0), watts(0));
    assert_eq!(value(KEYS[3].0).duration, Some("PT2H".into()));
    assert_eq!(keys.len(), 4);
    assert!(!pair.reports.iter().any(|r| matches!(
        r,
        GuardEvent::FailsafeRefused { .. } | GuardEvent::LimitRefused { .. }
    )));
}

/// §3.4.1.4: an open-ended limit takes the end time of the one before it away, which such a
/// peer cannot be asked to delete by filter.
#[test]
fn a_whole_list_leaves_out_an_end_time_that_no_longer_applies() {
    let mut pair = WholeLists::new();
    let device = pair.device();
    pair.guard
        .require(
            &device,
            Direction::Consumption,
            Some(LimitWrite::active_for(4_200, s(3_600))),
        )
        .unwrap();
    pair.run(400);
    // The other direction repeats what is left, not the hour it was sent.
    pair.guard
        .require(
            &device,
            Direction::Production,
            Some(LimitWrite::active(500)),
        )
        .unwrap();
    pair.run(1);
    let end = pair.limit(CONSUMPTION).time_period.unwrap().end_time;
    let end = end.expect("an end time").to_string();
    assert!(end.starts_with("PT53M"), "{end}");

    pair.guard
        .require(
            &device,
            Direction::Consumption,
            Some(LimitWrite::active(3_000)),
        )
        .unwrap();
    pair.run(1);
    let limit = pair.limit(CONSUMPTION);
    assert_eq!(limit.value, Some(ScaledNumber::whole(3_000)));
    assert!(limit.time_period.is_none_or(|p| p.end_time.is_none()));
    assert!(pair.limit(PRODUCTION).value.is_some());
    assert_eq!(pair.limit(FOREIGN_LIMIT), foreign_limit());
}

/// The crate's own Controllable System, answering for itself instead of only storing.
#[test]
fn a_controllable_system_without_partial_writes_is_limited() {
    let mut pair = Pair::new();
    for (feature, function) in [
        (1, Function::LoadControlLimitListData),
        (2, Function::DeviceConfigurationKeyValueListData),
    ] {
        let address = pair.pump_engine.device().address_of(&[1], feature);
        let device = pair.pump_engine.device_mut();
        let feature = device.resolve_mut(&address).unwrap();
        *feature = feature
            .clone()
            .with_function(function, Operations::read_write_full());
    }
    let device = pair.device();
    let direction = pair.direction;
    pair.guard
        .require_failsafe(
            &device,
            values(direction, Failsafe::new(5_000, s(3 * 3_600))),
        )
        .unwrap();
    pair.commission();
    pair.require(LimitWrite::active_for(3_000, s(3_600)));
    pair.run(5);
    pair.require(LimitWrite::active(2_000));
    pair.run(400);
    assert!(pair.refused().is_empty());
    assert_eq!(
        pair.pump.system(pair.direction).unwrap().effective_limit(),
        EffectiveLimit::active(2_000)
    );
    let config = pair.pump.system(pair.direction).unwrap().config();
    assert_eq!(config.failsafe, ScaledNumber::whole(5_000));
    assert_eq!(config.failsafe_duration, s(3 * 3_600));
}
