//! The § 14a control box, as a grid operator's test engineer would check it.
//!
//! One Energy Guard serving **both** Limitation of Power Consumption and Production — the
//! way the VDE FNN Hinweis *Schnittstellen der Steuerungseinrichtung* (1.0, 2025) has a
//! control box speak EEBUS: "Folgende technische Anwendungsfälle der VDE-AR-E 2829-6-1 sind
//! in der IF_CLS_CTRL umgesetzt" (§5.3, LPC and LPP), with the failsafe limits "Bezug und
//! Einspeisung" and their duration transmitted to every controllable device (§4.1.2.5).
//!
//! The FNN's own *Testfallspezifikation Steuerbox* is not public; its §4.2 leaves protocol
//! conformance to the EEBUS Initiative, whose High-Level Test Specifications carry the
//! cases a laboratory runs with the Energy Guard as device under test. Those cases are here
//! (`ATC_*_COM_PT_EG…`), each run against one box controlling a household that plays both
//! use cases — a heat pump on one entity, a PV inverter on another — plus what the FNN
//! Hinweis asks of a box on a lost connection (§5.2). The second half drives a household
//! energy manager that plays both on **one** entity, built by hand, because that is where
//! the two use cases share their features.
//!
//! Every test names its source. `steuerbox/SR-###` marks the security requirements of the
//! feature that introduced the suite.

mod common;

use core::time::Duration;

use common::round_trip;
use eebus::model::{
    AddressDevice, CmdClassifier, CmdData, DeviceConfigurationKeyId, DeviceConfigurationKeyName,
    DeviceConfigurationKeyValueDescriptionData, DeviceConfigurationKeyValueDescriptionListData,
    DeviceConfigurationKeyValueType, DeviceType, EnergyDirection, EntityType, FeatureType,
    Function, LoadControlCategory, LoadControlLimitData, LoadControlLimitDescriptionData,
    LoadControlLimitDescriptionListData, LoadControlLimitId, LoadControlLimitListData,
    LoadControlLimitType, MeasurementId, Role, ScaledNumber, ScopeType, UnitOfMeasurement,
};
use eebus::spine::{
    Engine, LocalDevice, LocalEntity, LocalFeature, Operations, SpineEvent, node_management,
};
use eebus::usecases::limitation::{
    self, ControllableSystem, ControllableSystemActor, CsConfig, CsEvent, CsFeatures, Direction,
    EffectiveLimit, EnergyGuardActor, Failsafe, FailsafeValue, FailsafeValues, GuardEvent,
    InvalidFailsafe, LimitWrite, LimitationState, LocalDecision, NextWrite, RejectReason,
    RequireError,
};
use eebus::usecases::{lpc, lpp};

const TWO_HOURS: Duration = Duration::from_secs(2 * 3_600);
const THREE_HOURS: Duration = Duration::from_secs(3 * 3_600);

/// The box's failsafe values: neither is what the household starts with, so every value the
/// household ends up holding is one the box wrote.
fn box_failsafe() -> FailsafeValues {
    FailsafeValues::new(THREE_HOURS)
        .consumption(4_200)
        .production(1_500)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The control box's device: one entity, one client feature, one heartbeat, the Energy
/// Guard of both use cases.
fn control_box(failsafe: FailsafeValues, now: Duration) -> (Engine, EnergyGuardActor) {
    let mut device = LocalDevice::new(
        "i:12345",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::GridGuard)
                .with_feature(limitation::client_feature(1))
                .with_feature(limitation::device_diagnosis_feature(2)),
        )
        .unwrap();
    let client = device.address_of(&[1], 1);
    let diagnosis = device.address_of(&[1], 2);
    let mut engine = Engine::new(device);
    for direction in failsafe.directions() {
        engine.add_use_case([1], 1, direction_guard(direction));
    }
    let guard = EnergyGuardActor::new(client, diagnosis, failsafe, now).expect("valid values");
    (engine, guard)
}

fn direction_guard(
    direction: Direction,
) -> &'static eebus::usecases::descriptor::UseCaseDescriptor {
    match direction {
        Direction::Consumption => &lpc::ENERGY_GUARD,
        Direction::Production => &lpp::ENERGY_GUARD,
    }
}

// ---- A household: a heat pump (LPC) on entity 1, a PV inverter (LPP) on entity 2 ------

struct Home {
    box_engine: Engine,
    guard: EnergyGuardActor,
    home_engine: Engine,
    /// The heat pump's Controllable System, entity 1.
    pump: ControllableSystemActor,
    /// The inverter's Controllable System, entity 2.
    inverter: ControllableSystemActor,
    now: Duration,
    reports: Vec<GuardEvent>,
    /// What each Controllable System decided, with the direction it plays.
    decisions: Vec<(Direction, CsEvent)>,
    /// Every heartbeat counter the household received from the box, with when.
    heartbeats: Vec<(Duration, u64)>,
    /// The box's datagrams are lost: it has gone silent.
    box_is_silent: bool,
    /// The household's datagrams are lost: it has gone silent.
    home_is_silent: bool,
    policy: fn(&LimitWrite) -> LocalDecision,
}

impl Home {
    fn new() -> Self {
        Self::with_failsafe(box_failsafe())
    }

    fn with_failsafe(failsafe: FailsafeValues) -> Self {
        let now = Duration::ZERO;
        let (box_engine, guard) = control_box(failsafe, now);

        let mut device = LocalDevice::new("i:67890", "Home-1", DeviceType::Generic).unwrap();
        for (entity, kind) in [
            (1, EntityType::HeatPumpAppliance),
            (2, EntityType::Inverter),
        ] {
            device
                .add_entity(
                    LocalEntity::new([entity], kind)
                        .with_feature(limitation::load_control_feature(1))
                        .with_feature(limitation::device_configuration_feature(2))
                        .with_feature(limitation::device_diagnosis_feature(3))
                        .with_feature(limitation::electrical_connection_feature(4))
                        .with_feature(limitation::device_diagnosis_client_feature(5)),
                )
                .unwrap();
        }
        let mut home_engine = Engine::new(device);
        home_engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
        home_engine.add_use_case([2], 1, &lpp::CONTROLLABLE_SYSTEM);
        let mut install = |entity: u32, direction: Direction, nominal: f64| {
            let at = |feature| home_engine.device().address_of(&[entity], feature);
            let features = CsFeatures {
                load_control: at(1),
                device_configuration: at(2),
                device_diagnosis: at(3),
                device_diagnosis_client: at(5),
            };
            let electrical = at(4);
            // Factory defaults the box is expected to overwrite.
            let config = CsConfig::new(9_000.0, TWO_HOURS).with_nominal_max(nominal);
            ControllableSystemActor::builder(features)
                .serving(direction, ControllableSystem::new(config, now).unwrap())
                .with_electrical_connection(electrical)
                .install(&mut home_engine, now)
                .unwrap()
        };
        let pump = install(1, lpc::DIRECTION, 11_000.0);
        let inverter = install(2, lpp::DIRECTION, 10_000.0);

        Self {
            box_engine,
            guard,
            home_engine,
            pump,
            inverter,
            now,
            reports: Vec::new(),
            decisions: Vec::new(),
            heartbeats: Vec::new(),
            box_is_silent: false,
            home_is_silent: false,
            policy: |_| LocalDecision::Apply,
        }
    }

    fn device(&self) -> AddressDevice {
        self.home_engine.device().address().clone()
    }

    /// Discovery both ways; the guard attaches itself to each direction the household plays.
    fn commission(&mut self) {
        let ours = node_management(self.box_engine.device().address());
        let theirs = node_management(self.home_engine.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            self.box_engine
                .read(&theirs, &ours, function.clone(), self.now);
            self.home_engine.read(&ours, &theirs, function, self.now);
        }
        self.settle();
    }

    fn settle(&mut self) {
        for _ in 0..256 {
            let mut moved = false;
            while let Some(datagram) = self.box_engine.poll_transmit() {
                moved = true;
                if !self.box_is_silent {
                    self.home_engine
                        .handle_datagram(&round_trip(&datagram), self.now);
                }
            }
            while let Some(datagram) = self.home_engine.poll_transmit() {
                moved = true;
                if !self.home_is_silent {
                    self.box_engine
                        .handle_datagram(&round_trip(&datagram), self.now);
                }
            }
            let events: Vec<SpineEvent> =
                core::iter::from_fn(|| self.home_engine.poll_event()).collect();
            for event in &events {
                if let SpineEvent::DataNotified { resolved, .. } = event
                    && let Some(counter) = limitation::read_heartbeat(resolved)
                    && matches!(resolved, CmdData::DeviceDiagnosisHeartbeatData(_))
                    && self.is_from_box(event)
                    // The household's engine reports one notification per subscribed
                    // feature; the beat is one.
                    && self.heartbeats.last().is_none_or(|(_, last)| *last != counter)
                {
                    self.heartbeats.push((self.now, counter));
                }
                for (direction, actor) in [
                    (lpc::DIRECTION, &mut self.pump),
                    (lpp::DIRECTION, &mut self.inverter),
                ] {
                    let policy = self.policy;
                    for decision in actor.handle_event_with(
                        &mut self.home_engine,
                        event,
                        self.now,
                        |_, write| policy(write),
                    ) {
                        self.decisions.push((direction, decision));
                        moved = true;
                    }
                }
            }
            let events: Vec<SpineEvent> =
                core::iter::from_fn(|| self.box_engine.poll_event()).collect();
            for event in &events {
                let reports = self
                    .guard
                    .handle_event(&mut self.box_engine, event, self.now);
                moved |= !reports.is_empty();
                self.reports.extend(reports);
            }
            if !moved {
                return;
            }
        }
        panic!("the exchange did not settle");
    }

    fn is_from_box(&self, event: &SpineEvent) -> bool {
        let SpineEvent::DataNotified { feature, .. } = event else {
            return false;
        };
        feature.device.as_ref() == Some(self.box_engine.device().address())
    }

    fn advance(&mut self, by: Duration) {
        self.now += by;
        let reports = self.guard.handle_timeout(&mut self.box_engine, self.now);
        self.reports.extend(reports);
        for (direction, actor) in [
            (lpc::DIRECTION, &mut self.pump),
            (lpp::DIRECTION, &mut self.inverter),
        ] {
            for decision in actor.handle_timeout(&mut self.home_engine, self.now) {
                self.decisions.push((direction, decision));
            }
        }
        self.box_engine.handle_timeout(self.now);
        self.home_engine.handle_timeout(self.now);
        self.settle();
    }

    /// Runs the clock in one-second steps.
    fn run(&mut self, span: Duration) {
        let until = self.now + span;
        while self.now < until {
            self.advance(secs(1));
        }
    }

    fn actor(&self, direction: Direction) -> &ControllableSystemActor {
        match direction {
            Direction::Consumption => &self.pump,
            Direction::Production => &self.inverter,
        }
    }

    fn accepted(&self, direction: Direction) -> Vec<LimitWrite> {
        self.reports
            .iter()
            .filter_map(|r| match r {
                GuardEvent::LimitAccepted {
                    direction: d,
                    limit,
                    ..
                } if *d == direction => Some(*limit),
                _ => None,
            })
            .collect()
    }

    fn failsafe_accepted(&self, direction: Direction) -> Vec<FailsafeValue> {
        self.reports
            .iter()
            .filter_map(|r| match r {
                GuardEvent::FailsafeAccepted {
                    direction: d,
                    value,
                    ..
                } if *d == direction => Some(*value),
                _ => None,
            })
            .collect()
    }

    fn forget_history(&mut self) {
        self.reports.clear();
        self.decisions.clear();
        self.heartbeats.clear();
    }

    /// The box's end of a lost connection, and the household's.
    fn disconnect(&mut self) {
        let home = self.device();
        let control_box = self.box_engine.device().address().clone();
        self.box_engine.remove_peer(&home);
        self.home_engine.remove_peer(&control_box);
        self.settle();
    }

    /// The control box restarts: a fresh engine and guard, with the same failsafe values.
    fn reboot_box(&mut self) {
        let box_device = self.box_engine.device().address().clone();
        self.home_engine.remove_peer(&box_device);
        let failsafe = *self.guard.failsafe();
        (self.box_engine, self.guard) = control_box(failsafe, self.now);
        self.settle();
    }
}

/// The opening sequence every reconnection owes: a heartbeat and an Active Power Limit
/// write for each direction within sixty seconds ([LPC/LPP-TS-030]).
fn assert_reapplied_within_a_minute(home: &mut Home, since: Duration) {
    home.run(secs(60));
    assert!(
        home.heartbeats
            .iter()
            .any(|(at, _)| *at - since <= secs(60)),
        "a heartbeat within sixty seconds"
    );
    for direction in Direction::ALL {
        assert!(
            !home.accepted(direction).is_empty(),
            "a {direction} limit within sixty seconds: {:?}",
            home.reports
        );
    }
}

// ---- Building the box -----------------------------------------------------------------

/// A box that cannot say what a device falls back to cannot be built: a household end that
/// receives no failsafe values may lift the limit (evcc 0.321.0), and the FNN Hinweis
/// §4.1.2.5 has the box transmit them "Bezug und Einspeisung". [LPC/LPP-001],
/// [LPC/LPP-022]. steuerbox/SR-046
#[test]
fn a_box_without_valid_failsafe_values_cannot_be_built() {
    let (mut engine, _) = control_box(box_failsafe(), Duration::ZERO);
    let client = engine.device().address_of(&[1], 1);
    let diagnosis = engine.device().address_of(&[1], 2);
    let build = |failsafe| {
        EnergyGuardActor::new(client.clone(), diagnosis.clone(), failsafe, Duration::ZERO).err()
    };

    assert_eq!(
        build(FailsafeValues::new(TWO_HOURS)),
        Some(InvalidFailsafe::NoDirection)
    );
    assert_eq!(
        build(FailsafeValues::new(secs(3_600)).consumption(4_200)),
        Some(InvalidFailsafe::DurationMinimum(secs(3_600))),
        "an hour is below the two the use cases allow"
    );
    assert_eq!(
        build(FailsafeValues::new(secs(25 * 3_600)).production(0)),
        Some(InvalidFailsafe::DurationMinimum(secs(25 * 3_600)))
    );
    for watts in [-1.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(
            build(
                FailsafeValues::new(TWO_HOURS)
                    .consumption(4_200)
                    .production(watts)
            ),
            Some(InvalidFailsafe::Limit {
                direction: Direction::Production,
                ..
            })
        ));
    }
    let _ = engine.poll_transmit();
}

/// A box built for one direction serves that one only: it does not attach to a device in
/// the other, and refuses a limit for it. steuerbox/SR-049
#[test]
fn a_box_serves_only_the_directions_it_has_failsafe_values_for() {
    let mut home = Home::with_failsafe(FailsafeValues::new(TWO_HOURS).consumption(4_200));
    home.commission();
    home.run(secs(15));
    let device = home.device();

    assert!(home.guard.serves(Direction::Consumption) && !home.guard.serves(Direction::Production));
    assert!(
        home.guard
            .peers()
            .all(|peer| peer.direction == Direction::Consumption)
    );
    assert!(home.guard.is_ready(&device, Direction::Consumption));
    assert!(!home.guard.is_ready(&device, Direction::Production));
    assert!(matches!(
        home.guard
            .require(&device, Direction::Production, Some(LimitWrite::active(0))),
        Err(RequireError::NotServed(_))
    ));
    assert_eq!(
        home.guard
            .require_failsafe(&device, FailsafeValues::new(TWO_HOURS).production(0)),
        Err(InvalidFailsafe::NotServed(Direction::Production))
    );
    assert_eq!(
        home.inverter.system(Direction::Production).unwrap().state(),
        LimitationState::Init,
        "nobody controls it"
    );
}

// ---- Commissioning: FNN Hinweis §4.1.2.5, ATC_*_COM_PT_EGMessages_004 ----------------------

/// Every device the box commissions receives the box's failsafe values for its direction —
/// without the application naming the device — once its opening limit has been
/// acknowledged (IG §2.11). `ATC_LPC_COM_PT_EGMessages_004`,
/// `ATC_LPP_COM_PT_EGMessages_004`; FNN Hinweis §4.1.2.5. steuerbox/SR-046 [LPC-002/2], [LPP-002/2]
#[test]
fn commissioning_writes_both_directions_failsafe_values() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    let device = home.device();

    for (direction, watts) in [
        (Direction::Consumption, 4_200),
        (Direction::Production, 1_500),
    ] {
        let config = home.actor(direction).system(direction).unwrap().config();
        assert_eq!(config.failsafe_watts(), watts as f64, "{direction}");
        assert_eq!(config.failsafe_duration, THREE_HOURS, "{direction}");
        assert_eq!(
            home.guard.applied_failsafe(&device, direction),
            Some(Failsafe::new(watts, THREE_HOURS)),
            "{direction}"
        );
        assert_eq!(
            home.failsafe_accepted(direction),
            [
                FailsafeValue::Limit(ScaledNumber::whole(watts)),
                FailsafeValue::DurationMinimum(THREE_HOURS)
            ],
            "{direction}: each value once, after the limit"
        );
        let limit_first = home
            .decisions
            .iter()
            .position(|(d, e)| *d == direction && matches!(e, CsEvent::LimitDecided { .. }));
        let failsafe_first = home
            .decisions
            .iter()
            .position(|(d, e)| *d == direction && matches!(e, CsEvent::FailsafeDecided { .. }));
        assert!(
            limit_first < failsafe_first,
            "{direction}: no failsafe write before the limit"
        );
    }
}

/// A device that needs other values gets them, and only it; a direction its override
/// leaves out keeps the box's limit, and the duration is the override's for both.
/// steuerbox/SR-048
#[test]
fn an_override_changes_one_device_and_one_duration() {
    let mut home = Home::new();
    let device = home.device();
    home.guard
        .require_failsafe(&device, FailsafeValues::new(TWO_HOURS).consumption(6_000))
        .expect("valid values");
    home.commission();
    home.run(secs(15));

    assert_eq!(
        home.guard.applied_failsafe(&device, Direction::Consumption),
        Some(Failsafe::new(6_000, TWO_HOURS))
    );
    assert_eq!(
        home.guard.applied_failsafe(&device, Direction::Production),
        Some(Failsafe::new(1_500, TWO_HOURS)),
        "the box's production limit, the override's duration"
    );
}

// ---- Heartbeat: ATC_*_COM_PT_EGHeartbeat_001 ------------------------------------------------

/// One box, one heartbeat: whatever the number of use cases it plays, the household sees a
/// single counter that rises by one per beat, at least once a minute
/// ([LPC/LPP-TS-006/007]). Two guards on one `DeviceDiagnosis` feature would interleave two
/// counters, and a counter that goes back reads as a lost or replayed heartbeat.
/// `ATC_LPC_COM_PT_EGHeartbeat_001`, `ATC_LPP_COM_PT_EGHeartbeat_001`. steuerbox/SR-047
#[test]
fn one_heartbeat_for_both_use_cases() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    home.forget_history();

    home.run(secs(3_600));
    let counters: Vec<u64> = home.heartbeats.iter().map(|(_, c)| *c).collect();
    assert!(
        (59..=61).contains(&counters.len()),
        "one beat a minute for an hour, not two: {}",
        counters.len()
    );
    assert!(
        counters.windows(2).all(|w| w[1] == w[0] + 1),
        "one counter, rising by one: {counters:?}"
    );
    assert!(
        home.heartbeats
            .windows(2)
            .all(|w| w[1].0 - w[0].0 <= secs(60)),
        "never more than sixty seconds apart"
    );
    for direction in Direction::ALL {
        assert_ne!(
            home.actor(direction).system(direction).unwrap().state(),
            LimitationState::FailsafeState,
            "{direction}: the household never lost the box"
        );
    }
}

// ---- Limits: ATC_*_COM_PT_EGMessages_001–003 ---------------------------------------------

/// Each limit goes to its own use case and comes back named: an activated limit without a
/// duration is accepted, and the record says which direction it was.
/// `ATC_LPC_COM_PT_EGMessages_001`, `ATC_LPP_COM_PT_EGMessages_001`. steuerbox/SR-049
#[test]
fn each_limit_goes_to_its_own_use_case() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    home.forget_history();
    let device = home.device();

    home.guard
        .require(
            &device,
            Direction::Consumption,
            Some(LimitWrite::active(4_200)),
        )
        .unwrap();
    home.guard
        .require(&device, Direction::Production, Some(LimitWrite::active(0)))
        .unwrap();
    home.advance(secs(1));

    assert_eq!(
        home.accepted(Direction::Consumption),
        [LimitWrite::active(4_200)]
    );
    assert_eq!(
        home.accepted(Direction::Production),
        [LimitWrite::active(0)]
    );
    assert_eq!(
        home.pump
            .system(Direction::Consumption)
            .unwrap()
            .effective_limit(),
        EffectiveLimit::active(4_200.0)
    );
    assert_eq!(
        home.inverter
            .system(Direction::Production)
            .unwrap()
            .effective_limit(),
        EffectiveLimit::active(0.0)
    );
    for direction in Direction::ALL {
        assert!(
            home.guard
                .audit()
                .records()
                .any(|r| r.direction == Some(direction) && r.outcome.is_accepted()),
            "the § 14a record names {direction}"
        );
    }
}

/// A NACK is retried within 120 seconds ([LPC/LPP-TS-046]); the refusal is evidence too.
/// `ATC_LPC_COM_PT_EGMessages_002`, `ATC_LPP_COM_PT_EGMessages_002`.
#[test]
fn a_refused_limit_is_written_again_within_two_minutes() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    let device = home.device();

    home.policy = |_| LocalDecision::Reject(RejectReason::SelfProtection);
    home.forget_history();
    for direction in Direction::ALL {
        home.guard
            .require(&device, direction, Some(LimitWrite::active(3_000)))
            .unwrap();
    }
    home.advance(secs(1));
    let refused_at = home.now;
    for direction in Direction::ALL {
        assert!(
            home.reports.iter().any(
                |r| matches!(r, GuardEvent::LimitRefused { direction: d, .. } if *d == direction)
            ),
            "{direction} refused"
        );
        assert!(
            home.guard
                .audit()
                .records()
                .any(|r| r.direction == Some(direction) && !r.outcome.is_accepted())
        );
    }

    home.policy = |_| LocalDecision::Apply;
    home.run(secs(120));
    for direction in Direction::ALL {
        assert_eq!(
            home.accepted(direction),
            [LimitWrite::active(3_000)],
            "{direction}"
        );
    }
    assert!(home.now - refused_at <= secs(120));
}

/// Limits with a duration run out at the household, and the box writes the next one; then
/// a deactivation releases both. Three cycles here, of the test case's twenty-five, at the
/// pace §2.10 allows. `ATC_LPC_COM_PT_EGMessages_003`, `ATC_LPP_COM_PT_EGMessages_003`.
#[test]
fn timed_limits_cycle_and_a_deactivation_releases_them() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    let device = home.device();

    for cycle in 1..=3_u32 {
        home.forget_history();
        let watts = 3_000 + cycle * 100;
        for direction in Direction::ALL {
            home.guard
                .require(
                    &device,
                    direction,
                    Some(LimitWrite::active_for(watts, secs(60))),
                )
                .unwrap();
        }
        home.run(limitation::MIN_WRITE_INTERVAL);
        for direction in Direction::ALL {
            assert_eq!(
                home.accepted(direction),
                [LimitWrite::active_for(watts, secs(60))],
                "cycle {cycle}, {direction}"
            );
            assert_eq!(
                home.actor(direction).system(direction).unwrap().state(),
                LimitationState::UnlimitedControlled,
                "cycle {cycle}, {direction}: the minute ran out"
            );
        }
    }

    home.forget_history();
    for direction in Direction::ALL {
        home.guard
            .require(&device, direction, Some(LimitWrite::active(2_000)))
            .unwrap();
    }
    home.run(limitation::MIN_WRITE_INTERVAL);
    for direction in Direction::ALL {
        home.guard.require(&device, direction, None).unwrap();
    }
    home.run(limitation::MIN_WRITE_INTERVAL);
    for direction in Direction::ALL {
        assert_eq!(
            home.actor(direction).system(direction).unwrap().state(),
            LimitationState::UnlimitedControlled
        );
        assert_eq!(
            home.accepted(direction).last().map(|l| l.is_active),
            Some(false),
            "{direction}: released by an explicit deactivation (IG §2.13)"
        );
    }
}

/// No more than one write every five minutes per limit (IG §2.10): a changed requirement
/// waits, and the schedule says until when.
#[test]
fn each_limit_keeps_its_own_five_minutes() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    let device = home.device();
    for direction in Direction::ALL {
        home.guard
            .require(&device, direction, Some(LimitWrite::active(3_000)))
            .unwrap();
    }
    home.advance(secs(1));
    let written = home.now;
    home.forget_history();

    for direction in Direction::ALL {
        home.guard
            .require(&device, direction, Some(LimitWrite::active(2_000)))
            .unwrap();
        assert_eq!(
            home.guard.next_limit_write(&device, direction, home.now),
            NextWrite::Held {
                until: written + limitation::MIN_WRITE_INTERVAL,
                by: eebus::usecases::limitation::Hold::RateLimit
            },
            "{direction}"
        );
    }
    home.run(limitation::MIN_WRITE_INTERVAL - secs(2));
    assert!(
        Direction::ALL.iter().all(|d| home.accepted(*d).is_empty()),
        "held"
    );
    home.run(secs(2));
    for direction in Direction::ALL {
        assert_eq!(
            home.accepted(direction),
            [LimitWrite::active(2_000)],
            "{direction}"
        );
    }
}

// ---- Connection: ATC_*_COM_PT_EGConnection_001–003, FNN Hinweis §5.2 ----------------------

/// After the box restarts it sends a heartbeat and both limits within sixty seconds, and the
/// failsafe values again. `ATC_LPC_COM_PT_EGConnection_001`,
/// `ATC_LPP_COM_PT_EGConnection_001`.
#[test]
fn a_restarted_box_reapplies_both_limits_within_a_minute() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));

    home.reboot_box();
    home.forget_history();
    let since = home.now;
    home.commission();
    assert_reapplied_within_a_minute(&mut home, since);
    for direction in Direction::ALL {
        assert_eq!(
            home.failsafe_accepted(direction).len(),
            2,
            "{direction}: written again"
        );
    }
}

/// After the connection is lost and re-established the same holds, and the grid's
/// requirement survives the gap. `ATC_LPC_COM_PT_EGConnection_002`,
/// `ATC_LPP_COM_PT_EGConnection_002`.
#[test]
fn a_reconnection_reapplies_both_limits_within_a_minute() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    let device = home.device();
    home.guard
        .require(
            &device,
            Direction::Consumption,
            Some(LimitWrite::active(4_200)),
        )
        .unwrap();
    home.guard
        .require(&device, Direction::Production, Some(LimitWrite::active(0)))
        .unwrap();
    home.advance(secs(1));

    home.disconnect();
    home.forget_history();
    home.run(secs(5));
    let since = home.now;
    home.commission();
    assert_reapplied_within_a_minute(&mut home, since);
    assert_eq!(
        home.accepted(Direction::Consumption),
        [LimitWrite::active(4_200)]
    );
    assert_eq!(
        home.accepted(Direction::Production),
        [LimitWrite::active(0)]
    );
}

/// A black start: the box is gone for ninety seconds — under the household's 120 s, so it
/// has not yet fallen back — and comes back. `ATC_LPC_COM_PT_EGConnection_003`,
/// `ATC_LPP_COM_PT_EGConnection_003`.
#[test]
fn a_black_start_reapplies_both_limits_within_a_minute() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));

    home.box_is_silent = true;
    home.run(secs(90));
    home.box_is_silent = false;
    home.reboot_box();
    home.forget_history();
    let since = home.now;
    home.commission();
    assert_reapplied_within_a_minute(&mut home, since);
}

/// A box that goes silent leaves every device on the failsafe values it wrote — for both
/// directions — after the household's 120 seconds ([LPC/LPP-TS-028/029]); FNN Hinweis §5.3
/// "fallen die Anlagen auf die zuvor übermittelten Failsafe-Werte zurück".
#[test]
fn a_silent_box_leaves_both_devices_on_its_failsafe_values() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));

    home.box_is_silent = true;
    home.run(secs(130));
    for (direction, watts) in [
        (Direction::Consumption, 4_200.0),
        (Direction::Production, 1_500.0),
    ] {
        let system = home.actor(direction).system(direction).unwrap();
        assert_eq!(
            system.state(),
            LimitationState::FailsafeState,
            "{direction}"
        );
        assert_eq!(
            system.effective_limit(),
            EffectiveLimit::failsafe(watts),
            "{direction}: the box's value, not the factory's 9000 W"
        );
    }
}

/// A household that goes silent is reported, per direction, so the box can log the fault
/// (FNN Hinweis §5.2: "Wird eine Kommunikationsstörung festgestellt, muss die
/// Steuerungseinrichtung diese protokollieren"); a limit written into the silence is
/// recorded as never acknowledged.
#[test]
fn a_silent_household_is_reported_for_both_directions() {
    let mut home = Home::new();
    home.commission();
    home.run(secs(15));
    let device = home.device();
    home.forget_history();

    home.home_is_silent = true;
    for direction in Direction::ALL {
        home.guard
            .require(&device, direction, Some(LimitWrite::active(3_000)))
            .unwrap();
    }
    home.run(secs(40 * 60));
    for direction in Direction::ALL {
        assert!(
            home.reports.iter().any(|r| matches!(r, GuardEvent::PeerHeartbeatLost { direction: d, .. } if *d == direction)),
            "{direction}: heartbeat loss reported"
        );
        assert!(
            home.reports.iter().any(|r| matches!(r, GuardEvent::PeerUnresponsive { direction: d, .. } if *d == direction)),
            "{direction}: the unanswered write reported"
        );
        assert!(home.accepted(direction).is_empty());
        assert!(
            home.guard
                .audit()
                .records()
                .any(|r| r.direction == Some(direction) && !r.outcome.is_accepted()),
            "{direction}: the record shows a limit never acknowledged"
        );
    }
}

// ---- One entity, both use cases: an energy manager built by hand ---------------------------

const CONSUMPTION_LIMIT: LoadControlLimitId = LoadControlLimitId(7);
const PRODUCTION_LIMIT: LoadControlLimitId = LoadControlLimitId(1);
const CONSUMPTION_FAILSAFE: DeviceConfigurationKeyId = DeviceConfigurationKeyId(5);
const PRODUCTION_FAILSAFE: DeviceConfigurationKeyId = DeviceConfigurationKeyId(8);
const DURATION_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(6);

/// A household energy manager that plays LPC and LPP on one entity: one `LoadControl`
/// feature with two limits, one `DeviceConfiguration` feature with three keys — the two
/// failsafe limits and the one duration they share ([LPP-TS-041]). Its engine stores what
/// is written, which is what lets a test read back where each write landed.
struct SharedEntity {
    box_engine: Engine,
    guard: EnergyGuardActor,
    ems: Engine,
    now: Duration,
    reports: Vec<GuardEvent>,
    /// Every write the box sent to the configuration feature, by key.
    configuration_writes: Vec<DeviceConfigurationKeyId>,
    /// The box's unanswered writes, by the feature they went to.
    in_flight: Vec<(eebus::model::FeatureAddress, eebus::model::MsgCounter)>,
    /// How often a write went to a feature that already had one unanswered.
    overlapping_writes: usize,
}

impl SharedEntity {
    fn new() -> Self {
        let now = Duration::ZERO;
        let (box_engine, guard) = control_box(box_failsafe(), now);
        let mut device =
            LocalDevice::new("i:2", "EMS-1", DeviceType::EnergyManagementSystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::CEM)
                    .with_feature(
                        LocalFeature::new(1, FeatureType::LoadControl, Role::Server)
                            .with_function(
                                Function::LoadControlLimitDescriptionListData,
                                Operations::read(),
                            )
                            .with_function(
                                Function::LoadControlLimitListData,
                                Operations::read_write(),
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
                                Operations::read_write(),
                            ),
                    )
                    .with_feature(limitation::device_diagnosis_feature(3)),
            )
            .unwrap();
        let load_control = device.address_of(&[1], 1);
        let configuration = device.address_of(&[1], 2);
        let mut ems = Engine::new(device);
        ems.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
        ems.add_use_case([1], 1, &lpp::CONTROLLABLE_SYSTEM);

        let described = |id, direction| LoadControlLimitDescriptionData {
            limit_id: Some(id),
            limit_type: Some(LoadControlLimitType::SignDependentAbsValueLimit),
            limit_category: Some(LoadControlCategory::Obligation),
            limit_direction: Some(direction),
            measurement_id: Some(MeasurementId(1)),
            unit: Some(UnitOfMeasurement::W),
            scope_type: Some(ScopeType::ActivePowerLimit),
            ..Default::default()
        };
        set(
            &mut ems,
            &load_control,
            CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
                load_control_limit_description_data: Some(vec![
                    described(PRODUCTION_LIMIT, EnergyDirection::Produce),
                    described(CONSUMPTION_LIMIT, EnergyDirection::Consume),
                ]),
            }),
        );
        set(
            &mut ems,
            &load_control,
            CmdData::LoadControlLimitListData(LoadControlLimitListData {
                load_control_limit_data: Some(
                    [CONSUMPTION_LIMIT, PRODUCTION_LIMIT]
                        .map(|id| LoadControlLimitData {
                            limit_id: Some(id),
                            is_limit_changeable: Some(true),
                            is_limit_active: Some(false),
                            value: Some(ScaledNumber::whole(0)),
                            ..Default::default()
                        })
                        .to_vec(),
                ),
            }),
        );
        let key = |id, name, value_type| DeviceConfigurationKeyValueDescriptionData {
            key_id: Some(id),
            key_name: Some(name),
            value_type: Some(value_type),
            ..Default::default()
        };
        set(
            &mut ems,
            &configuration,
            CmdData::DeviceConfigurationKeyValueDescriptionListData(
                DeviceConfigurationKeyValueDescriptionListData {
                    device_configuration_key_value_description_data: Some(vec![
                        key(
                            CONSUMPTION_FAILSAFE,
                            DeviceConfigurationKeyName::FailsafeConsumptionActivePowerLimit,
                            DeviceConfigurationKeyValueType::ScaledNumber,
                        ),
                        key(
                            DURATION_KEY,
                            DeviceConfigurationKeyName::FailsafeDurationMinimum,
                            DeviceConfigurationKeyValueType::Duration,
                        ),
                        key(
                            PRODUCTION_FAILSAFE,
                            DeviceConfigurationKeyName::FailsafeProductionActivePowerLimit,
                            DeviceConfigurationKeyValueType::ScaledNumber,
                        ),
                    ]),
                },
            ),
        );

        Self {
            box_engine,
            guard,
            ems,
            now,
            reports: Vec::new(),
            configuration_writes: Vec::new(),
            in_flight: Vec::new(),
            overlapping_writes: 0,
        }
    }

    fn device(&self) -> AddressDevice {
        self.ems.device().address().clone()
    }

    fn commission(&mut self) {
        let ours = node_management(self.box_engine.device().address());
        let theirs = node_management(self.ems.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            self.box_engine
                .read(&theirs, &ours, function.clone(), self.now);
            self.ems.read(&ours, &theirs, function, self.now);
        }
        self.settle();
    }

    fn settle(&mut self) {
        let configuration = self.ems.device().address_of(&[1], 2);
        for _ in 0..256 {
            let mut moved = false;
            while let Some(datagram) = self.box_engine.poll_transmit() {
                let datagram = round_trip(&datagram);
                if datagram
                    .header
                    .as_ref()
                    .and_then(|h| h.address_destination.as_ref())
                    == Some(&configuration)
                    && let Some(CmdData::DeviceConfigurationKeyValueListData(list)) = datagram
                        .payload
                        .as_ref()
                        .and_then(|p| p.cmd.as_ref()?.first()?.data.as_ref())
                {
                    self.configuration_writes.extend(
                        list.device_configuration_key_value_data
                            .iter()
                            .flatten()
                            .filter_map(|e| e.key_id),
                    );
                }
                if let Some(header) = datagram.header.as_ref()
                    && header.cmd_classifier == Some(CmdClassifier::Write)
                    && let (Some(to), Some(counter)) =
                        (header.address_destination.clone(), header.msg_counter)
                {
                    if self.in_flight.iter().any(|(f, _)| *f == to) {
                        self.overlapping_writes += 1;
                    }
                    self.in_flight.push((to, counter));
                }
                self.ems.handle_datagram(&datagram, self.now);
                moved = true;
            }
            while let Some(datagram) = self.ems.poll_transmit() {
                let datagram = round_trip(&datagram);
                if let Some(header) = datagram.header.as_ref()
                    && header.cmd_classifier == Some(CmdClassifier::Result)
                {
                    self.in_flight
                        .retain(|(_, c)| Some(*c) != header.msg_counter_reference);
                }
                self.box_engine.handle_datagram(&datagram, self.now);
                moved = true;
            }
            while self.ems.poll_event().is_some() {
                moved = true;
            }
            let events: Vec<SpineEvent> =
                core::iter::from_fn(|| self.box_engine.poll_event()).collect();
            for event in &events {
                self.reports.extend(
                    self.guard
                        .handle_event(&mut self.box_engine, event, self.now),
                );
                moved = true;
            }
            if !moved {
                return;
            }
        }
        panic!("the exchange did not settle");
    }

    fn advance(&mut self, by: Duration) {
        self.now += by;
        let reports = self.guard.handle_timeout(&mut self.box_engine, self.now);
        self.reports.extend(reports);
        self.box_engine.handle_timeout(self.now);
        self.ems.handle_timeout(self.now);
        self.settle();
    }

    fn stored_limit(&self, id: LoadControlLimitId) -> Option<LoadControlLimitData> {
        let address = self.ems.device().address_of(&[1], 1);
        let CmdData::LoadControlLimitListData(list) = self
            .ems
            .device()
            .resolve(&address)?
            .data(&Function::LoadControlLimitListData)?
        else {
            return None;
        };
        list.load_control_limit_data
            .iter()
            .flatten()
            .find(|e| e.limit_id == Some(id))
            .cloned()
    }
}

fn set(engine: &mut Engine, address: &eebus::model::FeatureAddress, data: CmdData) {
    engine
        .device_mut()
        .resolve_mut(address)
        .expect("the feature")
        .set_data(data)
        .expect("publishable");
}

/// One energy manager playing both use cases on one entity: each limit lands on the
/// `limitId` the peer describes for its direction, each failsafe limit on its own key, and
/// the shared duration key is written once, by consumption — not by both, and not back and
/// forth. steuerbox/SR-048, steuerbox/SR-049
#[test]
fn one_entity_both_use_cases_one_duration_write() {
    let mut ems = SharedEntity::new();
    ems.commission();
    let device = ems.device();
    for _ in 0..15 {
        ems.advance(secs(1));
    }
    for direction in Direction::ALL {
        assert!(ems.guard.is_ready(&device, direction), "{direction}");
    }
    ems.guard
        .require(
            &device,
            Direction::Consumption,
            Some(LimitWrite::active(4_200)),
        )
        .unwrap();
    ems.guard
        .require(
            &device,
            Direction::Production,
            Some(LimitWrite::active(800)),
        )
        .unwrap();
    for _ in 0..(10 * 60) {
        ems.advance(secs(1));
    }

    let watts = |id| {
        ems.stored_limit(id)
            .and_then(|l| l.value)
            .and_then(|v| v.to_f64())
    };
    assert_eq!(watts(CONSUMPTION_LIMIT), Some(4_200.0));
    assert_eq!(
        watts(PRODUCTION_LIMIT),
        Some(-800.0),
        "the production limit carries its sign"
    );
    let count = |key| {
        ems.configuration_writes
            .iter()
            .filter(|k| **k == key)
            .count()
    };
    assert_eq!(count(CONSUMPTION_FAILSAFE), 1);
    assert_eq!(count(PRODUCTION_FAILSAFE), 1);
    assert_eq!(
        count(DURATION_KEY),
        1,
        "one write of the shared key: {:?}",
        ems.configuration_writes
    );
    for (direction, watts) in [
        (Direction::Consumption, 4_200),
        (Direction::Production, 1_500),
    ] {
        assert_eq!(
            ems.guard.applied_failsafe(&device, direction),
            Some(Failsafe::new(watts, THREE_HOURS)),
            "{direction} reports the shared duration"
        );
        assert_eq!(
            ems.guard
                .next_failsafe_write(&device, direction, ems.now)
                .duration_minimum,
            NextWrite::Idle,
            "{direction}"
        );
    }
}

/// One write in flight per feature: both limits share the peer's `LoadControl` and every
/// failsafe value its `DeviceConfiguration`, and a peer that approves each write per use
/// case can lose one that arrives before the other is answered (`spine-go` before its
/// PR #115, shipped by upstream `eebus-go` 0.8). The second write waits for the first's
/// answer, and everything is still acknowledged. limitation-interop/SR-051
#[test]
fn one_write_in_flight_per_feature() {
    let mut ems = SharedEntity::new();
    ems.commission();
    let device = ems.device();
    for direction in Direction::ALL {
        ems.guard
            .require(&device, direction, Some(LimitWrite::active(3_000)))
            .unwrap();
    }
    for _ in 0..30 {
        ems.advance(secs(1));
    }

    assert_eq!(
        ems.overlapping_writes, 0,
        "no write overtook an unanswered one"
    );
    for direction in Direction::ALL {
        assert_eq!(
            ems.guard.applied_limit(&device, direction),
            Some(LimitWrite::active(3_000)),
            "{direction}"
        );
        assert_eq!(
            ems.guard.next_failsafe_write(&device, direction, ems.now),
            limitation::NextFailsafeWrite {
                limit: NextWrite::Idle,
                duration_minimum: NextWrite::Idle,
            },
            "{direction}: every failsafe value in force"
        );
    }
}

/// A notification of the feature both use cases share reaches both: the energy manager
/// drops both limits on its own, and the box notices for each and writes each again.
/// steuerbox/SR-050
#[test]
fn a_notification_of_a_shared_feature_reaches_both_use_cases() {
    let mut ems = SharedEntity::new();
    ems.commission();
    let device = ems.device();
    for _ in 0..15 {
        ems.advance(secs(1));
    }
    for direction in Direction::ALL {
        ems.guard
            .require(&device, direction, Some(LimitWrite::active(3_000)))
            .unwrap();
    }
    ems.advance(secs(1));
    for direction in Direction::ALL {
        assert_eq!(
            ems.guard.applied_limit(&device, direction),
            Some(LimitWrite::active(3_000)),
            "{direction}"
        );
    }

    // The energy manager releases both limits on its own, in one notification.
    let load_control = ems.ems.device().address_of(&[1], 1);
    set(
        &mut ems.ems,
        &load_control,
        CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(
                [CONSUMPTION_LIMIT, PRODUCTION_LIMIT]
                    .map(|id| LoadControlLimitData {
                        limit_id: Some(id),
                        is_limit_changeable: Some(true),
                        is_limit_active: Some(false),
                        value: Some(ScaledNumber::whole(0)),
                        ..Default::default()
                    })
                    .to_vec(),
            ),
        }),
    );
    ems.ems
        .notify(&load_control, &Function::LoadControlLimitListData, ems.now);
    ems.settle();
    for direction in Direction::ALL {
        assert_eq!(
            ems.guard
                .applied_limit(&device, direction)
                .map(|l| l.is_active),
            Some(false),
            "{direction} saw the release"
        );
    }

    ems.reports.clear();
    for _ in 0..(6 * 60) {
        ems.advance(secs(1));
    }
    for direction in Direction::ALL {
        assert!(
            ems.reports.iter().any(
                |r| matches!(r, GuardEvent::LimitAccepted { direction: d, .. } if *d == direction)
            ),
            "{direction}: the box restores what the grid requires"
        );
    }
}
