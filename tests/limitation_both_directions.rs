//! One appliance limited in both directions: a storage inverter whose entity plays the
//! Controllable System of LPC and of LPP, on one `LoadControl`, one `DeviceConfiguration`
//! and one heartbeat (LPP UC TS §2.7.1, implementation guide §2.9).

mod common;

use core::time::Duration;

use common::round_trip;
use eebus::model::{
    CmdData, DeviceConfigurationKeyId, DeviceConfigurationKeyValueData,
    DeviceConfigurationKeyValueListData, DeviceConfigurationKeyValueValue, DeviceType, EntityType,
    Function, LoadControlLimitData, LoadControlLimitId, LoadControlLimitListData, ScaledNumber,
};
use eebus::spine::{Engine, ErrorNumber, LocalDevice, LocalEntity, SpineEvent, node_management};
use eebus::usecases::limitation::{
    self, ControllableSystem, ControllableSystemActor, CsConfig, CsEvent, CsFeatures, Direction,
    EffectiveLimit, EnergyGuardActor, Failsafe, FailsafeValues, InvalidCsConfig, InvalidSystems,
    LimitWrite, LimitationState, LocalDecision, RejectReason,
};
use eebus::usecases::{lpc, lpp};

const LPC: Direction = lpc::DIRECTION;
const LPP: Direction = lpp::DIRECTION;
const HOUR: Duration = Duration::from_secs(3_600);

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn system(failsafe_watts: u32) -> ControllableSystem {
    ControllableSystem::new(
        CsConfig::new(failsafe_watts, 2 * HOUR).with_nominal_max(11_000.0),
        Duration::ZERO,
    )
    .unwrap()
}

/// The storage inverter's device, and where its one Controllable System entity serves what.
fn appliance() -> (Engine, CsFeatures) {
    let mut device = LocalDevice::new("i:67890", "Storage-1", DeviceType::Inverter).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::Inverter)
                .with_feature(limitation::load_control_feature(1))
                .with_feature(limitation::device_configuration_feature(2))
                .with_feature(limitation::device_diagnosis_feature(3))
                .with_feature(limitation::electrical_connection_feature(4))
                .with_feature(limitation::device_diagnosis_client_feature(5)),
        )
        .unwrap();
    let features = CsFeatures {
        load_control: device.address_of(&[1], 1),
        device_configuration: device.address_of(&[1], 2),
        device_diagnosis: device.address_of(&[1], 3),
        device_diagnosis_client: device.address_of(&[1], 5),
    };
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
    engine.add_use_case([1], 1, &lpp::CONTROLLABLE_SYSTEM);
    (engine, features)
}

/// A control box and the storage inverter.
struct Site {
    box_engine: Engine,
    guard: EnergyGuardActor,
    engine: Engine,
    actor: ControllableSystemActor,
    now: Duration,
    events: Vec<CsEvent>,
    /// The answers to the box's writes, in order.
    answers: Vec<ErrorNumber>,
    box_is_silent: bool,
    /// The box's writes are the test's own. Its actor is told nothing, or it would restore
    /// the limits it stands for as soon as it saw others.
    by_hand: bool,
    policy: fn(Direction, &LimitWrite) -> LocalDecision,
}

impl Site {
    /// Commissioned by a box that serves both directions: both opening limit writes have
    /// been answered.
    fn new() -> Self {
        Self::with_box(
            FailsafeValues::new(3 * HOUR)
                .consumption(4_200)
                .production(1_500),
        )
    }

    fn with_box(failsafe: FailsafeValues) -> Self {
        let now = Duration::ZERO;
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
        let guard = EnergyGuardActor::new(
            device.address_of(&[1], 1),
            device.address_of(&[1], 2),
            failsafe,
            now,
        )
        .unwrap();
        let mut box_engine = Engine::new(device);
        box_engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);
        box_engine.add_use_case([1], 1, &lpp::ENERGY_GUARD);

        let (mut engine, features) = appliance();
        let electrical = engine.device().address_of(&[1], 4);
        let actor = ControllableSystemActor::builder(features)
            .consumption(system(9_000))
            .production(system(8_000))
            .with_electrical_connection(electrical)
            .install(&mut engine, now)
            .unwrap();

        let mut site = Self {
            box_engine,
            guard,
            engine,
            actor,
            now,
            events: Vec::new(),
            answers: Vec::new(),
            box_is_silent: false,
            by_hand: false,
            policy: |_, _| LocalDecision::Apply,
        };
        let ours = node_management(site.box_engine.device().address());
        let theirs = node_management(site.engine.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            site.box_engine.read(&theirs, &ours, function.clone(), now);
            site.engine.read(&ours, &theirs, function, now);
        }
        site.settle();
        site.run(secs(5));
        site
    }

    fn settle(&mut self) {
        for _ in 0..256 {
            let mut moved = false;
            while let Some(datagram) = self.box_engine.poll_transmit() {
                moved = true;
                if !self.box_is_silent {
                    self.engine
                        .handle_datagram(&round_trip(&datagram), self.now);
                }
            }
            while let Some(datagram) = self.engine.poll_transmit() {
                moved = true;
                self.box_engine
                    .handle_datagram(&round_trip(&datagram), self.now);
            }
            while let Some(event) = self.engine.poll_event() {
                moved = true;
                let events =
                    self.actor
                        .handle_event_with(&mut self.engine, &event, self.now, self.policy);
                self.events.extend(events);
            }
            while let Some(event) = self.box_engine.poll_event() {
                moved = true;
                if let SpineEvent::ResultReceived { error, .. } = &event {
                    self.answers.push(*error);
                }
                if !self.by_hand {
                    self.guard
                        .handle_event(&mut self.box_engine, &event, self.now);
                }
            }
            if !moved {
                return;
            }
        }
        panic!("the exchange did not settle");
    }

    fn run(&mut self, span: Duration) {
        let until = self.now + span;
        while self.now < until {
            self.now += secs(1);
            self.guard.handle_timeout(&mut self.box_engine, self.now);
            let events = self.actor.handle_timeout(&mut self.engine, self.now);
            self.events.extend(events);
            self.box_engine.handle_timeout(self.now);
            self.engine.handle_timeout(self.now);
            self.settle();
        }
    }

    fn forget(&mut self) {
        self.events.clear();
        self.answers.clear();
    }

    /// Writes `data` on feature `feature` by hand, and returns the one answer.
    fn write(&mut self, feature: u32, data: CmdData) -> ErrorNumber {
        self.forget();
        self.by_hand = true;
        let client = self.box_engine.device().address_of(&[1], 1);
        let server = self.engine.device().address_of(&[1], feature);
        self.box_engine
            .write(&server, &client, data, true, self.now);
        self.settle();
        let [answer] = self.answers[..] else {
            panic!("one write, one answer: {:?}", self.answers);
        };
        answer
    }

    fn state(&self, direction: Direction) -> LimitationState {
        self.actor.system(direction).unwrap().state()
    }

    fn effective(&self, direction: Direction) -> EffectiveLimit {
        self.actor.system(direction).unwrap().effective_limit()
    }

    fn failsafe(&self, direction: Direction) -> (f64, Duration) {
        let config = self.actor.system(direction).unwrap().config();
        (config.failsafe_watts(), config.failsafe_duration)
    }

    /// The limits as a peer reading `LoadControl` gets them: ID, active, value.
    fn published(&self) -> Vec<(LoadControlLimitId, bool, f64)> {
        let address = self.engine.device().address_of(&[1], 1);
        let feature = self.engine.device().resolve(&address).unwrap();
        let Some(CmdData::LoadControlLimitListData(list)) =
            feature.data(&Function::LoadControlLimitListData)
        else {
            panic!("limits are published");
        };
        list.load_control_limit_data
            .iter()
            .flatten()
            .map(|entry| {
                (
                    entry.limit_id.unwrap(),
                    entry.is_limit_active.unwrap(),
                    entry.value.unwrap().to_f64().unwrap(),
                )
            })
            .collect()
    }
}

fn limit(direction: Direction, active: bool, watts: f64) -> LoadControlLimitData {
    LoadControlLimitData {
        limit_id: Some(limitation::limit_id(direction)),
        is_limit_active: Some(active),
        value: ScaledNumber::from_f64(watts, 0),
        ..Default::default()
    }
}

fn limits(entries: impl IntoIterator<Item = LoadControlLimitData>) -> CmdData {
    CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(entries.into_iter().collect()),
    })
}

fn watts(key: DeviceConfigurationKeyId, watts: f64) -> DeviceConfigurationKeyValueData {
    DeviceConfigurationKeyValueData {
        key_id: Some(key),
        value: Some(DeviceConfigurationKeyValueValue {
            scaled_number: ScaledNumber::from_f64(watts, 0),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn duration(iso: &str) -> DeviceConfigurationKeyValueData {
    DeviceConfigurationKeyValueData {
        key_id: Some(limitation::FAILSAFE_DURATION_KEY),
        value: Some(DeviceConfigurationKeyValueValue {
            duration: Some(iso.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn keys(entries: impl IntoIterator<Item = DeviceConfigurationKeyValueData>) -> CmdData {
    CmdData::DeviceConfigurationKeyValueListData(DeviceConfigurationKeyValueListData {
        device_configuration_key_value_data: Some(entries.into_iter().collect()),
    })
}

/// One guard entity finds both use cases on one entity, opens both, and overwrites both
/// failsafe limits and the one duration they share. [LPC-022], [LPP-022]
#[test]
fn one_guard_commissions_both_directions_of_one_entity() {
    let mut site = Site::new();
    site.run(secs(30));
    assert_eq!(site.state(LPC), LimitationState::UnlimitedControlled);
    assert_eq!(site.state(LPP), LimitationState::UnlimitedControlled);
    assert_eq!(site.failsafe(LPC), (4_200.0, 3 * HOUR));
    assert_eq!(site.failsafe(LPP), (1_500.0, 3 * HOUR));

    let device = site.engine.device().address().clone();
    for direction in [LPC, LPP] {
        assert_eq!(
            site.guard
                .nominal_max(&device, direction)
                .map(|max| max.watts()),
            Some(11_000.0),
            "{direction}"
        );
        assert!(
            site.guard.applied_failsafe(&device, direction).is_some(),
            "{direction}"
        );
    }
}

/// A limit for one direction leaves the other as it was, and each limit is published under
/// its own ID with its own sign.
#[test]
fn a_limit_moves_only_its_own_direction() {
    let mut site = Site::new();
    let answer = site.write(1, limits([limit(LPP, true, -2_000.0)]));
    assert_eq!(answer, ErrorNumber::None);
    assert_eq!(site.state(LPP), LimitationState::Limited);
    assert_eq!(site.effective(LPP), EffectiveLimit::active(2_000.0));
    assert_eq!(site.state(LPC), LimitationState::UnlimitedControlled);
    assert_eq!(site.events.len(), 1);

    let published = site.published();
    assert_eq!(published.len(), 2);
    assert!(published.contains(&(limitation::limit_id(LPP), true, -2_000.0)));
    assert!(
        published
            .iter()
            .any(|(id, active, _)| *id == limitation::limit_id(LPC) && !active)
    );
}

/// Both limits in one write get one answer, one event and one record each.
#[test]
fn two_limits_in_one_write_are_applied_together() {
    let mut site = Site::new();
    let before = site.actor.audit().len();
    let answer = site.write(
        1,
        limits([limit(LPC, true, 3_000.0), limit(LPP, true, -2_000.0)]),
    );
    assert_eq!(answer, ErrorNumber::None);
    assert_eq!(site.effective(LPC), EffectiveLimit::active(3_000.0));
    assert_eq!(site.effective(LPP), EffectiveLimit::active(2_000.0));
    let decided: Vec<_> = site
        .events
        .iter()
        .filter_map(|event| match event {
            CsEvent::LimitDecided {
                direction, outcome, ..
            } => Some((*direction, outcome.is_accepted())),
            _ => None,
        })
        .collect();
    assert_eq!(decided, [(LPC, true), (LPP, true)]);
    assert_eq!(site.actor.audit().len(), before + 2);
}

/// One limit the appliance cannot follow refuses the write, so the other is not applied
/// either: the box is told "refused" and must be able to rely on it.
#[test]
fn one_refused_limit_refuses_the_whole_write() {
    let mut site = Site::new();
    site.policy = |direction, write| {
        if direction == LPP && write.is_active {
            LocalDecision::Reject(RejectReason::SelfProtection)
        } else {
            LocalDecision::Apply
        }
    };
    let answer = site.write(
        1,
        limits([limit(LPC, true, 3_000.0), limit(LPP, true, -2_000.0)]),
    );
    assert_eq!(answer, ErrorNumber::CommandRejected);
    for direction in [LPC, LPP] {
        assert_ne!(site.state(direction), LimitationState::Limited);
    }
    assert!(site.published().iter().all(|(_, active, _)| !active));
    assert!(site.events.iter().all(|event| matches!(
        event,
        CsEvent::LimitDecided { outcome, .. } if !outcome.is_accepted()
    )));
    assert_eq!(site.events.len(), 2, "each refusal has its own event");
}

/// A write naming a limit the appliance does not serve is refused and moves nothing, also
/// when it carries a good one besides. Naming one twice is as ambiguous.
#[test]
fn an_unknown_or_repeated_limit_moves_nothing() {
    let mut site = Site::new();
    let unknown = LoadControlLimitData {
        limit_id: Some(LoadControlLimitId(9)),
        ..limit(LPC, true, 1_000.0)
    };
    for entries in [
        vec![unknown.clone()],
        vec![limit(LPC, true, 1_000.0), unknown],
        vec![limit(LPC, true, 1_000.0), limit(LPC, false, 1_000.0)],
        vec![],
    ] {
        let states = [site.state(LPC), site.state(LPP)];
        assert_ne!(site.write(1, limits(entries)), ErrorNumber::None);
        assert_eq!([site.state(LPC), site.state(LPP)], states);
        assert!(matches!(
            site.events[..],
            [CsEvent::LimitUnreadable {
                direction: None,
                ..
            }]
        ));
    }
}

/// The failsafe duration is one data point with two machines behind it: a write is good
/// while either permits it, and then holds for both. Implementation guide §2.9.
#[test]
fn the_shared_duration_is_writable_while_either_direction_permits_it() {
    // This box limits what the appliance feeds in and nothing else, so LPC never sees the
    // limit write that opens its other data points.
    let mut site = Site::with_box(FailsafeValues::new(3 * HOUR).production(1_500));
    site.run(secs(30));
    assert_eq!(site.failsafe(LPP), (1_500.0, 3 * HOUR));
    assert_eq!(
        site.failsafe(LPC),
        (9_000.0, 3 * HOUR),
        "LPP permitted the duration, and there is one"
    );
    let own = keys([watts(limitation::failsafe_limit_key_id(LPC), 1_000.0)]);
    assert_eq!(
        site.write(2, own),
        ErrorNumber::CommandRejected,
        "LPC's own limit waits for LPC's own sequence"
    );

    // Silence takes both machines back to the start of the sequence.
    site.box_is_silent = true;
    site.run(secs(125));
    site.box_is_silent = false;
    assert_eq!(
        site.write(2, keys([duration("PT5H")])),
        ErrorNumber::CommandRejected,
        "neither permits it"
    );
    assert_eq!(site.failsafe(LPP).1, 3 * HOUR);
}

/// A failsafe write is applied whole or not at all. [LPC-003/2], [LPP-003/2]
#[test]
fn a_failsafe_write_with_one_bad_value_changes_nothing() {
    // 029-audit-hardening/SR-027
    let mut site = Site::new();
    site.write(
        1,
        limits([limit(LPC, true, 3_000.0), limit(LPP, true, -2_000.0)]),
    );
    let before = [site.failsafe(LPC), site.failsafe(LPP)];
    for entries in [
        vec![
            watts(limitation::failsafe_limit_key_id(LPC), 99_000.0),
            duration("PT1H"),
        ],
        vec![
            watts(limitation::failsafe_limit_key_id(LPC), 2_000.0),
            watts(DeviceConfigurationKeyId(77), 1.0),
        ],
        // Too long, but not reached: the unknown key refuses the write first.
        vec![duration("PT48H"), watts(DeviceConfigurationKeyId(77), 1.0)],
        vec![],
    ] {
        assert_ne!(site.write(2, keys(entries.clone())), ErrorNumber::None);
        assert_eq!(
            [site.failsafe(LPC), site.failsafe(LPP)],
            before,
            "{entries:?}"
        );
    }
}

/// A duration above the maximum is refused, and both directions then hold the maximum.
/// [LPC-022/5], [LPP-022/5]
#[test]
fn a_duration_above_the_maximum_leaves_the_maximum() {
    let mut site = Site::new();
    site.write(1, limits([limit(LPC, false, 0.0)]));
    let own = watts(limitation::failsafe_limit_key_id(LPC), 1_000.0);
    assert_eq!(
        site.write(2, keys([own, duration("PT48H")])),
        ErrorNumber::CommandRejected
    );
    assert_eq!(site.failsafe(LPC), (4_200.0, 24 * HOUR), "the limit stays");
    assert_eq!(site.failsafe(LPP), (1_500.0, 24 * HOUR));
}

/// One heartbeat keeps both directions alive, so one silence moves both, each with its own
/// event. [LPC-911], [LPP-911]
#[test]
fn a_silent_guard_moves_both_directions_to_failsafe() {
    let mut site = Site::new();
    site.write(
        1,
        limits([limit(LPC, true, 3_000.0), limit(LPP, true, -2_000.0)]),
    );
    site.forget();
    site.box_is_silent = true;
    site.run(secs(125));
    let moved: Vec<_> = site
        .events
        .iter()
        .filter_map(|event| match event {
            CsEvent::StateChanged {
                direction,
                from: LimitationState::Limited,
                to: LimitationState::FailsafeState,
            } => Some(*direction),
            _ => None,
        })
        .collect();
    assert_eq!(moved, [LPC, LPP]);
    assert_eq!(site.effective(LPC), EffectiveLimit::failsafe(4_200.0));
    assert_eq!(site.effective(LPP), EffectiveLimit::failsafe(1_500.0));
}

/// An interruption ends one limitation and leaves the other in force. [LPP-923]
#[test]
fn an_interruption_is_for_one_direction() {
    let mut site = Site::new();
    site.write(
        1,
        limits([limit(LPC, true, 3_000.0), limit(LPP, true, -2_000.0)]),
    );
    let now = site.now;
    assert!(
        site.actor
            .interrupt(&mut site.engine, LPP, RejectReason::Regulatory, now)
    );
    assert_eq!(site.state(LPP), LimitationState::UnlimitedControlled);
    assert_eq!(site.state(LPC), LimitationState::Limited);
    let published = site.published();
    assert!(published.contains(&(limitation::limit_id(LPC), true, 3_000.0)));
    assert!(
        published
            .iter()
            .any(|(id, active, _)| *id == limitation::limit_id(LPP) && !active)
    );
}

/// What one appliance has one of cannot differ between its directions, and a machine cannot
/// be built around values it would refuse from a guard.
#[test]
fn contradicting_or_impossible_configurations_are_refused() {
    let install = |systems: Vec<(Direction, ControllableSystem)>| {
        let (mut engine, features) = appliance();
        systems
            .into_iter()
            .fold(
                ControllableSystemActor::builder(features),
                |builder, (direction, system)| builder.serving(direction, system),
            )
            .install(&mut engine, Duration::ZERO)
            .map(|_| ())
    };
    let build = |config: CsConfig| ControllableSystem::new(config, Duration::ZERO);
    assert_eq!(install(vec![]), Err(InvalidSystems::NoDirection));
    assert_eq!(
        install(vec![
            (LPC, system(4_200)),
            (LPP, build(CsConfig::new(0, 3 * HOUR)).unwrap()),
        ]),
        Err(InvalidSystems::DifferentFailsafeDurations)
    );
    assert_eq!(
        install(vec![(LPC, system(4_200)), (LPP, system(0))]),
        Ok(())
    );

    for (config, why) in [
        (CsConfig::new(f64::NAN, 2 * HOUR), "not a number"),
        (CsConfig::new(-1, 2 * HOUR), "negative"),
        (CsConfig::new(1, HOUR), "below two hours"),
        (CsConfig::new(1, 25 * HOUR), "above a day"),
        (
            CsConfig {
                failsafe_duration_max: HOUR,
                ..CsConfig::new(1, 2 * HOUR)
            },
            "a maximum below the value",
        ),
    ] {
        let refused: Result<_, InvalidCsConfig> = build(config);
        assert!(refused.is_err(), "{why}");
    }
}

/// `Failsafe` the guard asks for and `CsConfig` the appliance holds agree on the units.
#[test]
fn an_applied_failsafe_is_what_the_appliance_holds() {
    let mut site = Site::new();
    site.run(secs(30));
    let device = site.engine.device().address().clone();
    assert_eq!(
        site.guard.applied_failsafe(&device, LPP),
        Some(Failsafe::new(1_500, 3 * HOUR))
    );
}
