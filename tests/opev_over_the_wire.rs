//! Overload Protection by EV Charging Current Curtailment, both actors, over SPINE.
//!
//! An energy manager and a car run the whole use case between them: discovery, the
//! binding, the band the car can charge in, a per-phase curtailment, and the four-second
//! watchdog that puts the car back on a safe current when the manager goes quiet.
//!
//! Everything travels as real datagrams against a virtual clock, so the four seconds cost
//! nothing to test — and neither does what happens on the fifth.

use core::time::Duration;

use eebus::model::{
    CmdData, Datagram, DeviceType, ElectricalConnectionPhaseName as Phase, EntityType, FeatureType,
    Function, Role, ScaledNumber,
};
use eebus::spine::{
    Engine, LocalDevice, LocalEntity, LocalFeature, Operations, SpineEvent, node_management,
};
use eebus::usecases::UnitId;
use eebus::usecases::emobility::charging::{
    self, ChargingBand, ChargingCurrents, CurrentSource, EvActor, EvCharging, EvEvent, EvRefused,
    GuardEvent, LimitRefused, OverloadGuardActor, Purpose,
};
use eebus::usecases::emobility::{opev, oscev};

/// What the car can charge at: six amperes minimum, sixteen maximum.
const RANGE: (f64, f64) = (6.0, 16.0);

struct Pair {
    manager: Engine,
    guard: OverloadGuardActor,
    car: Engine,
    ev: EvActor,
    now: Duration,
    guard_events: Vec<GuardEvent>,
    ev_events: Vec<EvEvent>,
    /// The car's answers with this list get lost.
    losing: Option<Function>,
}

impl Pair {
    fn new() -> Self {
        Self::taking(Operations::read_write())
    }

    /// The same, for a car whose limit list takes the writes `operations` declares.
    fn taking(operations: Operations) -> Self {
        let now = Duration::ZERO;

        let mut manager_device = LocalDevice::new(
            "i:12345",
            "EnergyManager-1",
            DeviceType::EnergyManagementSystem,
        )
        .unwrap();
        manager_device
            .add_entity(
                LocalEntity::new([1], EntityType::CEM)
                    .with_feature(LocalFeature::new(1, FeatureType::Generic, Role::Client))
                    .with_feature(OverloadGuardActor::device_diagnosis_feature(2)),
            )
            .unwrap();
        let client = manager_device.address_of(&[1], 1);
        let diagnosis = manager_device.address_of(&[1], 2);
        let mut manager = Engine::new(manager_device);
        manager.add_use_case([1], 1, &opev::ENERGY_GUARD);
        manager.add_use_case([1], 1, &oscev::CEM);
        let guard = OverloadGuardActor::new(client, diagnosis, now);

        // The car sits behind the wallbox, which is what the resource hierarchy of
        // §3.2.1.1 describes: the `EV` entity is a child of the `EVSE` entity.
        let mut car_device =
            LocalDevice::new("i:67890", "Wallbox-1", DeviceType::ChargingStation).unwrap();
        car_device
            .add_entity(LocalEntity::new([1], EntityType::EVSE))
            .unwrap();
        car_device.add_entity(ev_entity(operations)).unwrap();
        let load_control = car_device.address_of(&[1, 1], 1);
        let electrical_connection = car_device.address_of(&[1, 1], 2);
        let mut car = Engine::new(car_device);
        car.add_use_case([1, 1], 1, &opev::EV);
        car.add_use_case([1, 1], 1, &oscev::EV);

        let ev = EvActor::new(load_control, electrical_connection, charging::PHASES, RANGE)
            .with_overload_protection(ChargingCurrents::same(RANGE.0), now)
            .with_self_consumption(now);
        ev.publish(&mut car, now);

        Self {
            manager,
            guard,
            car,
            ev,
            now,
            guard_events: Vec::new(),
            ev_events: Vec::new(),
            losing: None,
        }
    }

    /// Discovery both ways, then the manager taking control and the car subscribing to
    /// the manager's heartbeat.
    fn commission(&mut self) {
        let manager_nm = node_management(self.manager.device().address());
        let car_nm = node_management(self.car.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            self.manager
                .read(&car_nm, &manager_nm, function.clone(), self.now);
            self.car.read(&manager_nm, &car_nm, function, self.now);
        }
        let car_device = self.car.device().address().clone();
        self.manager.subscribe_to_discovery(&car_device, self.now);
        self.settle();

        let remote = self.manager.peer(&car_device).expect("the car");
        let mut peers = charging::locate_all(remote);
        assert_eq!(peers.len(), 1);
        self.guard
            .attach(&mut self.manager, peers.remove(0), self.now);

        let manager_device = self.manager.device().address().clone();
        let remote = self.car.peer(&manager_device).expect("the manager");
        let guard_diagnosis = charging::locate_guard(remote).expect("its DeviceDiagnosis");
        self.ev.watch(&mut self.car, guard_diagnosis, self.now);
        self.settle();
    }

    fn settle(&mut self) {
        for _ in 0..128 {
            let mut moved = false;
            while let Some(datagram) = self.manager.poll_transmit() {
                self.car.handle_datagram(&round_trip(&datagram), self.now);
                moved = true;
            }
            while let Some(datagram) = self.car.poll_transmit() {
                let commands = datagram.payload.iter().flat_map(|p| p.cmd.iter().flatten());
                let lost = commands
                    .filter_map(|cmd| cmd.data.as_ref())
                    .any(|data| Some(Function::from(data.key())) == self.losing);
                if !lost {
                    self.manager
                        .handle_datagram(&round_trip(&datagram), self.now);
                }
                moved = true;
            }
            let events: Vec<SpineEvent> = core::iter::from_fn(|| self.car.poll_event()).collect();
            for event in &events {
                if let Some(event) = self.ev.handle_event(&mut self.car, event, self.now) {
                    self.ev_events.push(event);
                    moved = true;
                }
            }
            let events: Vec<SpineEvent> =
                core::iter::from_fn(|| self.manager.poll_event()).collect();
            for event in &events {
                let events = self.guard.handle_event(&mut self.manager, event, self.now);
                moved |= !events.is_empty();
                self.guard_events.extend(events);
            }
            if !moved {
                return;
            }
        }
        panic!("the exchange did not settle");
    }

    /// Fires both actors' timers, then settles.
    fn advance(&mut self, by: Duration) {
        self.now += by;
        self.guard.handle_timeout(&mut self.manager, self.now);
        if let Some(event) = self.ev.handle_timeout(&mut self.car, self.now) {
            self.ev_events.push(event);
        }
        self.manager.handle_timeout(self.now);
        self.car.handle_timeout(self.now);
        self.settle();
    }

    fn unit(&self) -> UnitId {
        self.guard.units().next().expect("an attached car").clone()
    }

    /// Requires a ceiling, and lets it cross the wire. No time passes.
    fn require(&mut self, currents: ChargingCurrents) {
        self.require_for(opev::PURPOSE, currents);
    }

    fn require_for(&mut self, purpose: Purpose, currents: ChargingCurrents) {
        let unit = self.unit();
        self.guard
            .require(&mut self.manager, &unit, purpose, currents, self.now)
            .expect("the car plays it");
        self.settle();
    }

    fn obligation(&self) -> &EvCharging {
        self.ev.charging(opev::PURPOSE).expect("the car plays OPEV")
    }

    fn accepted(&self) -> Vec<ChargingCurrents> {
        self.guard_events
            .iter()
            .filter_map(|e| match e {
                GuardEvent::Accepted { ceiling, .. } => *ceiling,
                _ => None,
            })
            .collect()
    }

    /// What the car's limit list says: identifier, whether active, and amperes.
    fn published(&self) -> Vec<(u32, bool, Option<f64>)> {
        let load_control = self.car.device().address_of(&[1, 1], 1);
        let Some(CmdData::LoadControlLimitListData(list)) = self
            .car
            .device()
            .resolve(&load_control)
            .and_then(|f| f.data(&Function::LoadControlLimitListData))
        else {
            panic!("the car published its limits");
        };
        list.load_control_limit_data
            .iter()
            .flatten()
            .map(|entry| {
                (
                    entry.limit_id.expect("identified").get(),
                    entry.is_limit_active == Some(true),
                    entry.value.as_ref().and_then(ScaledNumber::to_f64),
                )
            })
            .collect()
    }

    /// The car's `EV` entity goes, and the manager is told.
    fn unplug(&mut self) {
        self.car.remove_entity(&[1, 1], self.now).expect("there");
    }

    fn plug_in(&mut self) {
        self.car
            .add_entity(ev_entity(Operations::read_write()), self.now)
            .expect("free");
        self.car.add_use_case([1, 1], 1, &opev::EV);
        self.car.add_use_case([1, 1], 1, &oscev::EV);
        self.ev.publish(&mut self.car, self.now);
        let guard = self.ev.watching().expect("commissioned").clone();
        self.ev.watch(&mut self.car, guard, self.now);
    }
}

fn ev_entity(limits: Operations) -> LocalEntity {
    LocalEntity::new([1, 1], EntityType::EV)
        .with_feature(
            charging::load_control_feature(1)
                .with_function(Function::LoadControlLimitListData, limits),
        )
        .with_feature(charging::electrical_connection_feature(2))
}

fn round_trip(datagram: &Datagram) -> Datagram {
    let wire = eebus::model::to_json(datagram).expect("encode");
    let decoded = eebus::model::from_json_str(&wire).expect("decode");
    assert_eq!(&decoded, datagram, "the datagram survives the wire");
    decoded
}

/// The whole use case: the manager learns what the car can take, then curtails it.
#[test]
fn the_manager_learns_the_band_and_then_curtails() {
    let mut pair = Pair::new();
    pair.commission();

    let ready = pair
        .guard_events
        .iter()
        .find_map(|e| match e {
            GuardEvent::Ready { band, .. } => band.clone(),
            _ => None,
        })
        .expect("the binding and the band both arrived");
    // Per phase, resolved through the car's own parameter descriptions.
    for phase in eebus::usecases::emobility::charging::PHASES {
        assert_eq!(ready.for_phase(&phase), Some(RANGE));
    }
    assert_eq!(
        pair.guard.band_of(&pair.unit()),
        Some(ChargingBand::uniform(RANGE.0, RANGE.1))
    );

    // [OPEV-002]: a different current on each phase.
    pair.require(ChargingCurrents::new(16.0, 10.0, 6.0));

    assert_eq!(pair.accepted().len(), 1);
    assert_eq!(pair.obligation().source(), CurrentSource::Curtailed);
    assert_eq!(pair.obligation().effective(Phase::A), Some(16.0));
    assert_eq!(pair.obligation().effective(Phase::B), Some(10.0));
    assert_eq!(pair.obligation().effective(Phase::C), Some(6.0));
}

/// Table 9 is optional for OPEV: a car that announces no band is limited all the same.
#[test]
fn a_car_that_announces_no_band_is_ready_and_is_limited() {
    let mut pair = Pair::new();
    let electrical_connection = pair.car.device().address_of(&[1, 1], 2);
    pair.car
        .device_mut()
        .resolve_mut(&electrical_connection)
        .expect("served")
        .set_data(CmdData::ElectricalConnectionPermittedValueSetListData(
            Default::default(),
        ))
        .expect("announced");
    pair.commission();

    assert!(
        pair.guard_events
            .iter()
            .any(|e| matches!(e, GuardEvent::Ready { band: None, .. })),
        "{:?}",
        pair.guard_events
    );
    pair.require(ChargingCurrents::same(10.0));
    assert_eq!(pair.accepted(), [ChargingCurrents::same(10.0)]);
}

/// [OPEV-005]: four seconds of silence and the car is back on its safe current.
///
/// The number is the point. LPC gives a heat pump two minutes because its compressor
/// cannot be asked for a change sooner; a car's pilot signal changes at once, and the
/// fuse it protects does not wait.
#[test]
fn opev_005_four_seconds_of_silence_puts_the_car_back_on_its_safe_current() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(16.0));
    assert_eq!(pair.obligation().effective(Phase::A), Some(16.0));

    // The manager stops beating. Nothing is signalled; it simply goes quiet, and the car
    // wakes at the instant it asked for.
    let deadline = pair.ev.poll_timeout().expect("the watchdog is armed");
    assert_eq!(deadline, pair.now + Duration::from_secs(4));
    pair.now = deadline;
    pair.ev.handle_timeout(&mut pair.car, pair.now);
    assert_eq!(
        pair.ev.poll_timeout(),
        None,
        "only a heartbeat changes it now"
    );

    assert_eq!(pair.obligation().source(), CurrentSource::GuardSilent);
    assert_eq!(
        pair.obligation().effective(Phase::A),
        Some(RANGE.0),
        "back to six amperes, which cannot overload anything"
    );

    // And the moment it comes back, so does the curtailment.
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.obligation().source(), CurrentSource::Curtailed);
    assert_eq!(pair.obligation().effective(Phase::A), Some(16.0));
}

/// [OPEV-007]: a manager that says it has failed is not trusted, even while it beats.
#[test]
fn opev_007_a_failed_manager_is_not_relied_on() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(16.0));
    assert_eq!(pair.obligation().effective(Phase::A), Some(16.0));

    pair.guard.set_failed(&mut pair.manager, true, pair.now);
    pair.advance(Duration::from_secs(1));

    assert_eq!(pair.obligation().source(), CurrentSource::GuardFailed);
    assert_eq!(
        pair.obligation().effective(Phase::A),
        Some(RANGE.0),
        "the heartbeat is still arriving and is still not enough"
    );

    pair.guard.set_failed(&mut pair.manager, false, pair.now);
    pair.advance(Duration::from_secs(1));
    assert_eq!(pair.obligation().source(), CurrentSource::Curtailed);
    assert_eq!(pair.obligation().effective(Phase::A), Some(16.0));
}

/// A supply with room for less than the car's minimum has room for no charging at all.
///
/// OPEV §2.4.3 has the manager pause a car by setting its limits to zero, and IEC 61851
/// cannot signal a current below 6 A. The car's minimum would be three times what the fuse
/// can carry.
#[test]
fn a_limit_below_the_minimum_pauses_the_car() {
    // 029-audit-hardening/SR-028
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(2.0));

    let zero = ChargingCurrents::same(0.0);
    assert_eq!(pair.accepted(), [zero]);
    assert_eq!(pair.ev.ceiling(), zero);

    // And it is said once: what the car holds is what the manager meant.
    for _ in 0..10 {
        pair.advance(Duration::from_secs(1));
    }
    assert_eq!(pair.accepted(), [zero]);
}

/// [OPEV-004]: "no curtailment needed" is something the manager says, not something it
/// leaves the car to infer.
#[test]
fn opev_004_no_curtailment_needed_is_written_rather_than_implied() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(10.0));
    assert_eq!(pair.obligation().effective(Phase::A), Some(10.0));

    pair.require(ChargingCurrents::default());

    assert_eq!(
        pair.obligation().source(),
        CurrentSource::Curtailed,
        "the manager is still in charge"
    );
    assert_eq!(
        pair.obligation().effective(Phase::A),
        None,
        "and it has said no limit is needed"
    );
}

/// The manager beats often enough that a car never falls back while it is working.
///
/// The heartbeat period is half the watchdog, so one lost message is a gap and not a
/// fallback — which at four seconds is the difference between a car that charges and one
/// that drops to six amperes every time a frame is late.
#[test]
fn the_heartbeat_keeps_the_car_curtailed_through_normal_operation() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(16.0));
    assert_eq!(pair.obligation().source(), CurrentSource::Curtailed);

    // Twenty seconds of ordinary operation, driven a second at a time.
    for _ in 0..20 {
        pair.advance(Duration::from_secs(1));
        assert_eq!(
            pair.obligation().source(),
            CurrentSource::Curtailed,
            "the car fell back while the manager was working"
        );
        assert_eq!(pair.obligation().effective(Phase::A), Some(16.0));
    }

    // And the period really is at most half the watchdog.
    assert!(charging::HEARTBEAT_TIMEOUT / 2 >= Duration::from_secs(2));
}

/// Only the Energy Guard the car subscribed to keeps it curtailed.
///
/// A heartbeat is a claim that someone is watching the supply. Taking one from whatever
/// device happens to send it would let anything on the connection hold the car at full
/// current — which is the opposite of what scenarios 2 and 3 are for.
#[test]
fn a_heartbeat_from_somebody_else_does_not_count() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(16.0));
    assert_eq!(pair.obligation().source(), CurrentSource::Curtailed);

    // Something else on the connection sends a heartbeat while the manager goes quiet.
    let elsewhere = eebus::spine::feature_address(
        &eebus::spine::device_address("i:99999", "Impostor").unwrap(),
        &[1],
        1,
    );
    pair.now += Duration::from_secs(6);
    let beat = eebus::model::CmdData::DeviceDiagnosisHeartbeatData(
        eebus::model::DeviceDiagnosisHeartbeatData {
            heartbeat_counter: Some(1),
            ..Default::default()
        },
    );
    pair.ev.handle_event(
        &mut pair.car,
        &SpineEvent::DataNotified {
            is_partial: false,
            feature: elsewhere,
            data: beat.clone(),
            resolved: beat,
        },
        pair.now,
    );
    pair.ev.handle_timeout(&mut pair.car, pair.now);

    assert_eq!(
        pair.obligation().source(),
        CurrentSource::GuardSilent,
        "the impostor's heartbeat did not keep the car curtailed"
    );
    assert_eq!(pair.obligation().effective(Phase::A), Some(RANGE.0));
}

/// What the car publishes on `LoadControl` is what the manager set, not what the car is
/// charging at — the two differ exactly when the manager is not to be relied on.
#[test]
fn the_published_limit_is_the_managers_not_the_safe_current() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(16.0));

    // Silence: the car drops to six amperes, and says the sixteen is no longer in force.
    pair.now += Duration::from_secs(6);
    pair.ev.handle_timeout(&mut pair.car, pair.now);
    pair.settle();

    let (_, active, value) = pair.published()[0];
    assert!(!active, "no longer in force");
    assert_eq!(
        value,
        Some(16.0),
        "and still the number the manager wrote, which Table 7 says to ignore"
    );
    assert_eq!(
        pair.obligation().effective(Phase::A),
        Some(RANGE.0),
        "while the car itself is on six"
    );
}

/// An overload is a matter of seconds, so a new ceiling does not wait for a heartbeat or a
/// timer, and overtakes the answer still owed to the one before it.
#[test]
fn a_new_ceiling_goes_out_at_once() {
    let mut pair = Pair::new();
    pair.commission();
    let unit = pair.unit();

    for amperes in [16.0, 8.0] {
        pair.guard
            .require(
                &mut pair.manager,
                &unit,
                opev::PURPOSE,
                ChargingCurrents::same(amperes),
                pair.now,
            )
            .unwrap();
    }
    pair.settle();

    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(8.0));
    assert_eq!(pair.accepted().last(), Some(&ChargingCurrents::same(8.0)));
}

/// Releasing one phase releases that phase: a phase the manager says nothing about is
/// written as not limited, and not left out, which would leave the old limit standing.
#[test]
fn a_phase_that_is_no_longer_limited_is_released() {
    // 029-audit-hardening/SR-028
    let mut pair = Pair::new();
    pair.commission();
    pair.require(ChargingCurrents::same(10.0));

    pair.require(ChargingCurrents::single(Phase::A, 8.0));

    assert_eq!(pair.ev.ceiling(), ChargingCurrents::single(Phase::A, 8.0));
}

/// The two use cases share a car's one `LoadControl` feature and neither disturbs the
/// other. The offer is the car's to follow, and never above what the fuse allows.
#[test]
fn an_offer_and_a_ceiling_stand_side_by_side_and_the_ceiling_binds() {
    let mut pair = Pair::new();
    pair.commission();

    pair.require(ChargingCurrents::same(10.0));
    pair.require_for(oscev::PURPOSE, ChargingCurrents::same(14.0));
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
    assert_eq!(pair.ev.offer(), ChargingCurrents::same(10.0));

    pair.require_for(oscev::PURPOSE, ChargingCurrents::same(7.0));
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
    assert_eq!(pair.ev.offer(), ChargingCurrents::same(7.0));

    // Without a manager there is a safe current to fall back to, and no offer.
    pair.now += Duration::from_secs(5);
    pair.ev.handle_timeout(&mut pair.car, pair.now);
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(RANGE.0));
    assert_eq!(pair.ev.offer(), ChargingCurrents::default());
}

/// A wallbox that announces `write` without `partial` (the Porsche Mobile Charger Connect
/// does) takes a full list, and an entry left out of one is an entry deleted.
#[test]
fn a_car_that_takes_only_full_writes_keeps_the_limits_a_write_is_not_about() {
    let full_only = Operations {
        write_partial: false,
        ..Operations::read_write()
    };
    let mut pair = Pair::taking(full_only);
    pair.commission();
    pair.require_for(oscev::PURPOSE, ChargingCurrents::same(12.0));

    // A guard that knows of the obligation alone, as evcc does with two controllers.
    let unit = pair.unit();
    pair.guard.detach(&mut pair.manager, &unit);
    let device = pair.car.device().address().clone();
    let mut peer = charging::locate_all(pair.manager.peer(&device).unwrap()).remove(0);
    peer.purposes = vec![opev::PURPOSE];
    pair.guard.attach(&mut pair.manager, peer, pair.now);
    pair.settle();
    pair.require(ChargingCurrents::same(10.0));

    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
    assert_eq!(
        pair.published()
            .iter()
            .filter(|(id, active, value)| *id > 3 && *active && *value == Some(12.0))
            .count(),
        3,
        "the offer is still on every phase"
    );
}

/// A car that takes only full writes and never sends its list is limited all the same, ten
/// seconds later: a cable over its limit cannot wait for good.
#[test]
fn a_car_that_keeps_its_list_to_itself_is_limited_after_ten_seconds() {
    let mut pair = Pair::taking(Operations::read_write_full());
    pair.losing = Some(Function::LoadControlLimitListData);
    pair.commission();
    pair.require(ChargingCurrents::same(10.0));
    assert_eq!(pair.accepted(), [], "the list may still come");

    pair.advance(Duration::from_secs(10));
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
}

/// A write the car cannot apply is refused, and what was in force stays in force.
#[test]
fn an_active_limit_without_a_value_does_not_lift_the_ceiling() {
    let mut pair = Pair::new();
    pair.commission();
    pair.require(ChargingCurrents::same(10.0));

    let load_control = pair.car.device().address_of(&[1, 1], 1);
    let client = pair.manager.device().address_of(&[1], 1);
    // A full write: a partial one leaves the stored value in place.
    let valueless = CmdData::LoadControlLimitListData(eebus::model::LoadControlLimitListData {
        load_control_limit_data: Some(vec![eebus::model::LoadControlLimitData {
            limit_id: Some(eebus::model::LoadControlLimitId(1)),
            is_limit_active: Some(true),
            ..Default::default()
        }]),
    });
    pair.manager
        .write(&load_control, &client, valueless, false, pair.now);
    pair.settle();

    assert!(matches!(
        pair.ev_events.last(),
        Some(EvEvent::Refused {
            reason: EvRefused::Limit(LimitRefused::ActiveWithoutValue),
            ..
        })
    ));
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
}

/// A refusal is an answer. Asking again on every tick gets the same one.
#[test]
fn a_refused_write_is_not_repeated_on_every_tick() {
    let mut pair = Pair::new();
    pair.commission();
    // The car watches another manager, so it refuses this one.
    let other = eebus::spine::feature_address(
        &eebus::spine::device_address("i:99999", "Other").unwrap(),
        &[1],
        1,
    );
    pair.ev.watch(&mut pair.car, other, pair.now);
    pair.require(ChargingCurrents::same(10.0));
    let refusals = |pair: &Pair| {
        pair.guard_events
            .iter()
            .filter(|event| matches!(event, GuardEvent::Refused { .. }))
            .count()
    };
    assert_eq!(refusals(&pair), 1);
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(RANGE.0));
    assert!(matches!(
        pair.ev_events.last(),
        Some(EvEvent::Refused {
            reason: EvRefused::NotTheGuard,
            ..
        })
    ));

    for _ in 0..9 {
        pair.advance(Duration::from_secs(1));
    }
    assert_eq!(refusals(&pair), 1, "still resting");
    pair.advance(Duration::from_secs(1));
    assert_eq!(
        refusals(&pair),
        2,
        "the requirement stands, so it is asked again"
    );
}

/// A manager that failed before the car arrived announces nothing new, so the car asks.
#[test]
fn a_failure_announced_before_the_car_arrived_is_read() {
    let mut pair = Pair::new();
    pair.guard.set_failed(&mut pair.manager, true, pair.now);
    pair.commission();
    assert_eq!(pair.obligation().source(), CurrentSource::GuardFailed);
}

/// The limit of a session that ended does not apply to the next one.
#[test]
fn a_manager_that_left_takes_its_limits_along() {
    let mut pair = Pair::new();
    pair.commission();
    pair.require(ChargingCurrents::same(16.0));

    let manager = pair.manager.device().address().clone();
    pair.car.remove_peer(&manager);
    pair.settle();

    assert_eq!(pair.obligation().limit(), None);
    assert_eq!(pair.obligation().source(), CurrentSource::NotYetCurtailed);
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(RANGE.0));
}

/// A car unplugged and plugged in again is limited again, whether the manager sees the
/// two changes one by one or both at once.
#[test]
fn a_car_that_comes_back_is_limited_again() {
    for at_once in [false, true] {
        let mut pair = Pair::new();
        pair.commission();
        pair.require(ChargingCurrents::same(10.0));
        let accepted = pair.accepted().len();

        pair.unplug();
        if !at_once {
            pair.settle();
            let unit = pair.unit();
            assert_eq!(pair.guard_events.last(), Some(&GuardEvent::Gone { unit }));
        }
        pair.plug_in();
        pair.settle();

        assert_eq!(pair.accepted().len(), accepted + 1, "at once: {at_once}");
        assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
    }
}

/// [OSCEV-009]: a car without flexibility stops supporting the offer. The ceiling stays, the
/// manager stops offering, and both resume without a new session.
#[test]
fn oscev_009_a_car_without_flexibility_stops_taking_offers() {
    let mut pair = Pair::new();
    pair.commission();
    pair.require_for(Purpose::OverloadProtection, ChargingCurrents::same(12.0));
    pair.require_for(Purpose::SelfConsumption, ChargingCurrents::same(8.0));
    assert_eq!(pair.ev.offer(), ChargingCurrents::same(8.0));

    assert!(pair.ev.set_flexible(&mut pair.car, false, pair.now));
    assert!(
        !pair.ev.set_flexible(&mut pair.car, false, pair.now),
        "said once"
    );
    pair.settle();
    assert_eq!(pair.ev.offer(), ChargingCurrents::default());
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(12.0));
    let unit = pair.unit();
    assert!(pair.guard_events.contains(&GuardEvent::PurposesChanged {
        unit: unit.clone(),
        purposes: vec![Purpose::OverloadProtection],
    }));
    assert_eq!(
        pair.guard.require(
            &mut pair.manager,
            &unit,
            Purpose::SelfConsumption,
            ChargingCurrents::same(9.0),
            pair.now,
        ),
        Err(charging::RequireError::NotPlayed)
    );

    pair.guard_events.clear();
    pair.require_for(Purpose::OverloadProtection, ChargingCurrents::same(10.0));
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(10.0));
    assert!(
        pair.guard_events
            .iter()
            .all(|event| matches!(event, GuardEvent::Accepted { offer: None, .. })),
        "{:?}",
        pair.guard_events
    );

    assert!(pair.ev.set_flexible(&mut pair.car, true, pair.now));
    pair.settle();
    assert_eq!(
        pair.ev.offer(),
        ChargingCurrents::same(8.0),
        "what was offered before is offered again"
    );
}

/// An offer already on its way when the car stopped taking them is refused, and the ceiling
/// in the same write is stated again without it.
#[test]
fn an_offer_that_crosses_the_withdrawal_does_not_cost_the_ceiling() {
    let mut pair = Pair::new();
    pair.commission();
    let unit = pair.unit();
    for (purpose, amperes) in [
        (Purpose::OverloadProtection, 12.0),
        (Purpose::SelfConsumption, 8.0),
    ] {
        pair.guard
            .require(
                &mut pair.manager,
                &unit,
                purpose,
                ChargingCurrents::same(amperes),
                pair.now,
            )
            .unwrap();
    }
    pair.ev.set_flexible(&mut pair.car, false, pair.now);
    pair.settle();

    assert!(pair.ev_events.iter().any(|event| matches!(
        event,
        EvEvent::Refused {
            reason: EvRefused::NotFlexible,
            ..
        }
    )));
    assert_eq!(pair.ev.ceiling(), ChargingCurrents::same(12.0));
    assert_eq!(pair.ev.offer(), ChargingCurrents::default());
}
