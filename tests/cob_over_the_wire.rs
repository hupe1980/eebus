//! Control of Battery, both actors, over SPINE.
//!
//! An energy manager and an inverter run the whole use case between them: the bindings, the
//! control mode and the setpoints, the failsafe after two minutes of silence and the way back.
//! Everything travels as real datagrams against a virtual clock.

use core::time::Duration;

use eebus::model::{
    CmdData, Datagram, DeviceConfigurationKeyId, DeviceType, EntityType, FeatureAddress,
    FeatureType, Function, Role, ScaledNumber, SetpointId,
};
use eebus::spine::{
    Engine, ErrorNumber, LocalDevice, LocalEntity, LocalFeature, Operations, SpineEvent,
    node_management,
};
use eebus::usecases::UnitId;
use eebus::usecases::cob::{
    self, Bounds, CemActor, CemEvent, Change, CobConfig, CobState, ControlMode, EffectiveControl,
    Frame, InverterActor, InverterEvent, InverterFeatures, InverterKind, NackReason, RequireError,
    SetpointWrite, WriteOutcome,
};

const MINUTE: Duration = Duration::from_secs(60);

struct Pair {
    manager: Engine,
    cem: CemActor,
    device: Engine,
    inverter: InverterActor,
    now: Duration,
    cem_events: Vec<CemEvent>,
    inverter_events: Vec<InverterEvent>,
    /// Whether the manager's datagrams arrive.
    connected: bool,
    /// A list the inverter's answers with get lost.
    losing: Option<Function>,
}

fn config() -> CobConfig {
    CobConfig::new(
        InverterKind::Hybrid,
        Duration::from_secs(2 * 3_600),
        Bounds::new(-5_000, 5_000),
        Bounds::new(-15_000, 15_000),
    )
    .with_default(Frame::Power, -500)
}

impl Pair {
    /// Two connected devices with the manager in control of the inverter's features, and no
    /// control mode required yet.
    fn new() -> Self {
        Self::taking(Operations::read_write())
    }

    fn taking(operations: Operations) -> Self {
        Self::losing(operations, None)
    }

    fn losing(operations: Operations, losing: Option<Function>) -> Self {
        let now = Duration::from_secs(1);
        let mut box_device =
            LocalDevice::new("i:12345", "CEM-1", DeviceType::EnergyManagementSystem).unwrap();
        box_device
            .add_entity(
                LocalEntity::new([1], EntityType::CEM)
                    .with_feature(LocalFeature::new(1, FeatureType::Generic, Role::Client))
                    .with_feature(cob::device_diagnosis_feature(2)),
            )
            .unwrap();
        let [client, diagnosis] = [1, 2].map(|feature| box_device.address_of(&[1], feature));
        let mut manager = Engine::new(box_device);
        manager.add_use_case([1], 1, &cob::CEM);

        let mut device = LocalDevice::new("i:46925", "Inverter-1", DeviceType::Inverter).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::Inverter)
                    .with_feature(
                        cob::setpoint_feature(1)
                            .with_function(Function::SetpointListData, operations),
                    )
                    .with_feature(
                        cob::device_configuration_feature(2).with_function(
                            Function::DeviceConfigurationKeyValueListData,
                            operations,
                        ),
                    )
                    .with_feature(cob::device_diagnosis_feature(3))
                    .with_feature(cob::device_diagnosis_client_feature(4)),
            )
            .unwrap();
        let [
            setpoint,
            device_configuration,
            device_diagnosis,
            device_diagnosis_client,
        ] = [1, 2, 3, 4].map(|feature| device.address_of(&[1], feature));
        let mut device = Engine::new(device);
        device.add_use_case([1], 1, &cob::INVERTER);
        let inverter = InverterActor::install(
            InverterFeatures {
                setpoint,
                device_configuration,
                device_diagnosis,
                device_diagnosis_client,
            },
            config(),
            &mut device,
            now,
        );

        let mut pair = Self {
            manager,
            cem: CemActor::new(client, diagnosis, now),
            device,
            inverter,
            now,
            cem_events: Vec::new(),
            inverter_events: Vec::new(),
            connected: true,
            losing,
        };
        pair.discover();
        pair
    }

    fn discover(&mut self) {
        let ours = node_management(self.manager.device().address());
        let theirs = node_management(self.device.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            self.manager.read(&theirs, &ours, function, self.now);
        }
        let device = self.device.device().address().clone();
        self.manager.subscribe_to_discovery(&device, self.now);
        self.settle();
    }

    fn settle(&mut self) {
        for _ in 0..128 {
            let mut moved = false;
            while let Some(datagram) = self.manager.poll_transmit() {
                if self.connected {
                    self.device
                        .handle_datagram(&over_the_wire(&datagram), self.now);
                }
                moved = true;
            }
            while let Some(datagram) = self.device.poll_transmit() {
                let carries = datagram.payload.iter().flat_map(|p| p.cmd.iter().flatten());
                let lost = carries
                    .filter_map(|cmd| cmd.data.as_ref())
                    .any(|data| Some(Function::from(data.key())) == self.losing);
                if self.connected && !lost {
                    self.manager
                        .handle_datagram(&over_the_wire(&datagram), self.now);
                }
                moved = true;
            }
            while let Some(event) = self.device.poll_event() {
                self.inverter_events.extend(self.inverter.handle_event(
                    &mut self.device,
                    &event,
                    self.now,
                ));
                moved = true;
            }
            while let Some(event) = self.manager.poll_event() {
                if let SpineEvent::UseCasesUpdated { device } = &event {
                    let found = self.manager.peer(device).map(cob::locate_all);
                    for peer in found.unwrap_or_default() {
                        self.cem.attach(&mut self.manager, peer, self.now);
                    }
                }
                self.cem_events
                    .extend(self.cem.handle_event(&mut self.manager, &event, self.now));
                moved = true;
            }
            if !moved {
                return;
            }
        }
        panic!("the two never come to rest");
    }

    /// Lets time pass, with both sides keeping their deadlines.
    fn advance(&mut self, by: Duration) {
        let end = self.now + by;
        loop {
            let next = self
                .cem
                .poll_timeout()
                .min(self.inverter.poll_timeout())
                .min(self.manager.poll_timeout().unwrap_or(end))
                .min(self.device.poll_timeout().unwrap_or(end))
                .max(self.now + Duration::from_millis(1));
            self.now = next.min(end);
            self.tick();
            if self.now == end {
                return;
            }
        }
    }

    fn tick(&mut self) {
        self.manager.handle_timeout(self.now);
        self.device.handle_timeout(self.now);
        self.cem_events
            .extend(self.cem.handle_timeout(&mut self.manager, self.now));
        self.inverter_events
            .extend(self.inverter.handle_timeout(&mut self.device, self.now));
        self.settle();
        // A deadline that stays in the past has a driver spin.
        assert!(self.cem.poll_timeout() > self.now);
        assert!(self.inverter.poll_timeout() > self.now);
    }

    fn unit(&self) -> UnitId {
        self.cem.units().next().expect("attached").clone()
    }

    fn control(&mut self, frame: Frame, write: SetpointWrite) {
        let unit = self.unit();
        self.cem
            .control(&mut self.manager, &unit, frame, write, self.now)
            .expect("taken");
        self.settle();
    }

    fn require(&mut self, change: Change) {
        let unit = self.unit();
        self.cem
            .require(&mut self.manager, &unit, change, self.now)
            .expect("taken");
        self.settle();
    }

    fn effective(&self) -> EffectiveControl {
        self.inverter.control().effective()
    }

    /// A write the actor would not send, from the feature that holds the binding.
    fn write_raw(&mut self, function_of: u32, data: CmdData) {
        let target = self.device.device().address_of(&[1], function_of);
        let client = self.manager.device().address_of(&[1], 1);
        self.manager.write(&target, &client, data, true, self.now);
        self.settle();
    }

    fn last_decision(&self) -> (&[Change], WriteOutcome) {
        self.inverter_events
            .iter()
            .rev()
            .find_map(|event| match event {
                InverterEvent::Decided {
                    changes, outcome, ..
                } => Some((changes.as_slice(), *outcome)),
                _ => None,
            })
            .expect("a write was decided")
    }

    fn accepted(&self) -> usize {
        self.cem_events
            .iter()
            .filter(|event| matches!(event, CemEvent::Accepted { .. }))
            .count()
    }
}

fn over_the_wire(datagram: &Datagram) -> Datagram {
    let text = eebus::model::to_json(datagram).expect("encodes");
    eebus::model::from_json_str(&text).expect("decodes")
}

fn watts(value: i64) -> ScaledNumber {
    ScaledNumber::whole(value)
}

#[test]
fn a_manager_takes_control_of_a_battery() {
    let mut pair = Pair::new();
    let unit = pair.unit();
    assert!(pair.cem_events.contains(&CemEvent::Ready {
        unit: unit.clone(),
        kind: InverterKind::Hybrid,
    }));
    assert!(matches!(
        pair.inverter_events.as_slice(),
        [InverterEvent::ManagerIdentified { .. }]
    ));
    assert_eq!(
        pair.cem.bounds_of(&unit, Frame::Pcc),
        Some(Bounds::new(-15_000, 15_000))
    );
    assert_eq!(pair.inverter.control().state(), CobState::Init);

    // The mode first, because nothing else counts before it (§2.3).
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    assert_eq!(pair.inverter.control().state(), CobState::PowerControl);
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
    assert_eq!(pair.accepted(), 2);
    assert_eq!(pair.cem.mode_of(&unit), Some(ControlMode::Power));

    // Into the other frame, with its setpoint already there.
    pair.inverter_events.clear();
    pair.control(Frame::Pcc, SetpointWrite::active(0));
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(0)));
    assert!(matches!(
        pair.inverter_events.as_slice(),
        [
            InverterEvent::Decided { changes: first, .. },
            InverterEvent::Decided { .. },
            InverterEvent::StateChanged {
                to: CobState::PccControl,
                ..
            },
        ] if matches!(first[..], [Change::Setpoint(Frame::Pcc, _)])
    ));

    // Said once: a requirement that stands is not written again.
    let accepted = pair.accepted();
    pair.control(Frame::Pcc, SetpointWrite::active(0));
    pair.advance(5 * MINUTE);
    assert_eq!(pair.accepted(), accepted);
    assert_eq!(pair.inverter.control().state(), CobState::PccControl);
}

#[test]
fn everything_a_manager_may_configure_arrives() {
    let mut pair = Pair::new();
    for change in [
        Change::MaxCharge(watts(4_000)),
        Change::MaxDischarge(watts(2_000)),
        Change::Failsafe(Frame::Power, watts(-100)),
        Change::Failsafe(Frame::Pcc, watts(200)),
        Change::FailsafeDuration(Duration::from_secs(3 * 3_600)),
    ] {
        pair.require(change);
    }
    assert_eq!(pair.accepted(), 0, "nothing is evaluated before a mode");

    pair.require(Change::ControlMode(ControlMode::Pcc));
    assert_eq!(pair.accepted(), 6);
    let config = pair.inverter.control().config();
    assert_eq!(config.max_charge, watts(4_000));
    assert_eq!(config.max_discharge, watts(2_000));
    assert_eq!(config.frame(Frame::Power).failsafe, watts(-100));
    assert_eq!(config.frame(Frame::Pcc).failsafe, watts(200));
    assert_eq!(config.failsafe_duration, Duration::from_secs(3 * 3_600));
}

#[test]
fn a_requirement_the_specification_rules_out_is_not_sent() {
    let mut pair = Pair::new();
    let unit = pair.unit();
    for (change, error) in [
        (
            Change::ControlMode(ControlMode::Auto),
            RequireError::AutoNotPermitted,
        ),
        (Change::MaxCharge(watts(-1)), RequireError::OutOfRange),
        (
            Change::Setpoint(Frame::Power, SetpointWrite::active(f64::NAN)),
            RequireError::OutOfRange,
        ),
        (
            Change::FailsafeDuration(Duration::from_secs(3_600)),
            RequireError::OutOfRange,
        ),
    ] {
        assert_eq!(
            pair.cem.require(&mut pair.manager, &unit, change, pair.now),
            Err(error)
        );
    }
}

/// [COB-913], and 030-complete-the-engine/SR-025: two minutes without the manager and the
/// inverter is on its failsafe, whoever else sends a heartbeat. The manager is back in control
/// with what it required, without the application doing anything.
#[test]
fn a_silent_manager_loses_the_battery_and_gets_it_back() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));

    let beat = CmdData::DeviceDiagnosisHeartbeatData(Default::default());
    let stranger = {
        let device = LocalDevice::new("i:99999", "Other-1", DeviceType::Generic).unwrap();
        device.address_of(&[1], 2)
    };
    for _ in 0..12 {
        pair.now += Duration::from_secs(10);
        let event = SpineEvent::DataNotified {
            feature: stranger.clone(),
            is_partial: false,
            data: beat.clone(),
            resolved: beat.clone(),
        };
        pair.inverter
            .handle_event(&mut pair.device, &event, pair.now);
        pair.inverter_events
            .extend(pair.inverter.handle_timeout(&mut pair.device, pair.now));
    }
    assert_eq!(pair.inverter.control().state(), CobState::Failsafe);
    assert_eq!(pair.effective(), EffectiveControl::Failsafe(watts(0)));

    pair.cem_events.clear();
    pair.advance(2 * MINUTE);
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
}

/// A failsafe the manager did not notice from its own clock shows in the setpoint list, where
/// every setpoint is deactivated ([COB-009/2]).
#[test]
fn a_setpoint_the_inverter_dropped_is_stated_again() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    pair.advance(5 * MINUTE);

    // The manager's datagrams are lost, and it does not know.
    for _ in 0..4 {
        pair.now += MINUTE;
        pair.cem.handle_timeout(&mut pair.manager, pair.now);
        while pair.manager.poll_transmit().is_some() {}
        pair.inverter_events
            .extend(pair.inverter.handle_timeout(&mut pair.device, pair.now));
    }
    assert_eq!(pair.inverter.control().state(), CobState::Failsafe);
    pair.settle();
    pair.advance(2 * MINUTE);
    assert_eq!(pair.inverter.control().state(), CobState::PowerControl);
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
}

/// [COB-005/1], [COB-006/1]: a duration runs from when it was required, survives a
/// reconnection as what is left of it, and hands the inverter to its default at the end.
#[test]
fn a_setpoint_runs_out_when_it_was_meant_to() {
    let mut pair = Pair::new();
    pair.control(
        Frame::Power,
        SetpointWrite::active_for(3_000, Duration::from_secs(600)),
    );
    pair.advance(5 * MINUTE);

    pair.manager
        .remove_peer(&pair.device.device().address().clone());
    pair.device
        .remove_peer(&pair.manager.device().address().clone());
    pair.settle();
    assert!(matches!(
        pair.cem_events.last(),
        Some(CemEvent::Gone { .. })
    ));
    pair.now += Duration::from_secs(10);
    pair.discover();
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
    let held = pair.inverter.control().setpoint(Frame::Power).unwrap();
    assert_eq!(held.duration, Some(Duration::from_secs(290)));

    pair.advance(Duration::from_secs(291));
    assert_eq!(pair.effective(), EffectiveControl::Default(watts(-500)));
    pair.advance(5 * MINUTE);
    assert_eq!(
        pair.effective(),
        EffectiveControl::Default(watts(-500)),
        "a setpoint that is over is not stated again"
    );
}

/// §3.4.1.4: a new setpoint without a duration withdraws the old one's, and a partial write
/// that leaves it out keeps it running.
#[test]
fn a_duration_ends_with_its_setpoint_and_not_before() {
    let mut pair = Pair::new();
    pair.control(
        Frame::Power,
        SetpointWrite::active_for(3_000, Duration::from_secs(600)),
    );
    pair.advance(MINUTE);

    let mut value_only =
        cob::setpoint_write_data(&SetpointWrite::active(2_000), cob::POWER_SETPOINT_ID);
    if let CmdData::SetpointListData(list) = &mut value_only {
        for entry in list.setpoint_data.iter_mut().flatten() {
            entry.is_setpoint_active = None;
        }
    }
    pair.write_raw(1, value_only);
    let held = pair.inverter.control().setpoint(Frame::Power).unwrap();
    assert_eq!(held.value, watts(2_000));
    assert_eq!(held.duration, Some(Duration::from_secs(540)));

    pair.control(Frame::Power, SetpointWrite::active(1_000));
    pair.advance(15 * MINUTE);
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(1_000)));
}

/// 030-complete-the-engine/SR-026: one value the inverter refuses refuses the whole write.
/// The defaults are not for a manager to change ([COB-030/2]).
#[test]
fn a_write_with_one_refused_value_changes_nothing() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    let before = pair.inverter.control().config().clone();

    let mut data = cob::configured_power_payload(watts(700), cob::FAILSAFE_POWER_KEY);
    data.apply(
        cob::configured_power_payload(watts(900), cob::DEFAULT_POWER_KEY),
        true,
    )
    .unwrap();
    pair.write_raw(2, data);
    assert_eq!(
        pair.last_decision().1,
        WriteOutcome::Rejected(NackReason::NotChangeable)
    );
    assert_eq!(pair.inverter.control().config(), &before);

    pair.write_raw(
        2,
        cob::configured_power_payload(watts(1), DeviceConfigurationKeyId(77)),
    );
    assert_eq!(
        pair.last_decision().1,
        WriteOutcome::Rejected(NackReason::UnknownDataPoint)
    );
}

/// 030-complete-the-engine/SR-027: a setpoint beyond what the inverter publishes is refused,
/// the old one stands, and it is asked again only after a while.
#[test]
fn a_setpoint_out_of_bounds_is_refused() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    pair.control(Frame::Power, SetpointWrite::active(9_000));
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
    let refused = |pair: &Pair| {
        pair.cem_events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    CemEvent::Refused {
                        error: ErrorNumber::CommandRejected,
                        change: Change::Setpoint(Frame::Power, _),
                        ..
                    }
                )
            })
            .count()
    };
    assert_eq!(refused(&pair), 1);
    pair.advance(Duration::from_secs(59));
    assert_eq!(refused(&pair), 1);
    pair.advance(Duration::from_secs(2));
    assert_eq!(refused(&pair), 2);
}

/// [COB-044/5]: a failsafe duration above the inverter's maximum is refused, and the maximum
/// is what applies afterwards.
#[test]
fn a_failsafe_duration_beyond_the_maximum_becomes_the_maximum() {
    let mut pair = Pair::new();
    pair.require(Change::ControlMode(ControlMode::Power));
    pair.write_raw(
        2,
        cob::failsafe_duration_payload(Duration::from_secs(30 * 3_600), cob::FAILSAFE_DURATION_KEY),
    );
    assert_eq!(
        pair.last_decision().1,
        WriteOutcome::Rejected(NackReason::DurationOutOfRange)
    );
    let day = Duration::from_secs(24 * 3_600);
    assert_eq!(pair.inverter.control().config().failsafe_duration, day);
    let published = pair
        .manager
        .remote_data(
            &pair.device.device().address_of(&[1], 2),
            &Function::DeviceConfigurationKeyValueListData,
        )
        .and_then(|data| cob::read_failsafe_duration(data, cob::FAILSAFE_DURATION_KEY));
    assert_eq!(published, Some(day), "and the manager is told");
}

/// [COB-910/1]: the inverter may run its own logic. The manager hears of it, does not fight it,
/// and is back in control when either of the two says so.
#[test]
fn an_inverter_that_decides_for_itself_is_left_alone() {
    let mut pair = Pair::new();
    let unit = pair.unit();
    pair.control(Frame::Power, SetpointWrite::active(3_000));

    assert!(pair.inverter.go_autonomous(&mut pair.device, pair.now));
    pair.settle();
    assert_eq!(
        pair.cem_events.last(),
        Some(&CemEvent::ModeChanged {
            unit: unit.clone(),
            mode: ControlMode::Auto,
        })
    );
    pair.advance(10 * MINUTE);
    assert_eq!(pair.effective(), EffectiveControl::Autonomous);

    pair.control(Frame::Power, SetpointWrite::active(3_000));
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));

    pair.inverter.go_autonomous(&mut pair.device, pair.now);
    pair.inverter
        .resume(&mut pair.device, Frame::Power, pair.now);
    pair.settle();
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
}

/// A withdrawn use case is not written to, and what was required is stated once it is back.
#[test]
fn a_withdrawn_use_case_is_left_alone_until_it_returns() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    pair.device
        .set_scenarios(&[1], &cob::INVERTER, &[], pair.now);
    pair.settle();
    assert!(matches!(
        pair.cem_events.last(),
        Some(CemEvent::Gone { .. })
    ));

    let accepted = pair.accepted();
    pair.control(Frame::Power, SetpointWrite::active(2_000));
    assert_eq!(pair.accepted(), accepted);
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));

    pair.device
        .set_scenarios(&[1], &cob::INVERTER, &[1, 2, 3, 4, 5], pair.now);
    pair.settle();
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(2_000)));
}

/// An inverter that takes full writes only loses whatever a write leaves out, so each one
/// carries its whole list.
#[test]
fn an_inverter_that_takes_full_writes_only_keeps_the_other_frame() {
    let mut pair = Pair::taking(Operations::read_write_full());
    pair.control(Frame::Pcc, SetpointWrite::active(-1_000));
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    pair.require(Change::Failsafe(Frame::Power, watts(-100)));

    let control = pair.inverter.control();
    assert_eq!(
        control.effective(),
        EffectiveControl::Setpoint(watts(3_000))
    );
    assert_eq!(
        control.setpoint(Frame::Pcc).map(|held| held.value),
        Some(watts(-1_000))
    );
    assert_eq!(control.config().frame(Frame::Power).failsafe, watts(-100));
}

/// A full write is built from the list the inverter last sent. Writes that follow each other
/// before it sends the next one keep what the earlier ones changed.
#[test]
fn full_writes_in_a_row_do_not_undo_each_other() {
    let mut pair = Pair::taking(Operations::read_write_full());
    pair.control(Frame::Pcc, SetpointWrite::active(-1_000));
    let unit = pair.unit();
    let now = pair.now;
    let take = |pair: &mut Pair, change| {
        let taken = pair.cem.require(&mut pair.manager, &unit, change, now);
        taken.expect("taken");
    };
    take(
        &mut pair,
        Change::Setpoint(Frame::Power, SetpointWrite::active(3_000)),
    );
    take(&mut pair, Change::ControlMode(ControlMode::Power));
    take(&mut pair, Change::MaxCharge(watts(4_000)));
    take(&mut pair, Change::MaxDischarge(watts(2_000)));
    take(&mut pair, Change::Failsafe(Frame::Power, watts(-100)));
    pair.settle();

    let all_there = |pair: &Pair| {
        let control = pair.inverter.control();
        assert_eq!(control.state(), CobState::PowerControl);
        assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
        assert_eq!(
            control.setpoint(Frame::Pcc).map(|held| held.value),
            Some(watts(-1_000))
        );
        let config = control.config();
        assert_eq!(config.max_charge, watts(4_000));
        assert_eq!(config.max_discharge, watts(2_000));
        assert_eq!(config.frame(Frame::Power).failsafe, watts(-100));
    };
    all_there(&pair);

    // A silent manager, and everything is stated again at once.
    pair.now += 3 * MINUTE;
    pair.tick();
    pair.advance(2 * MINUTE);
    all_there(&pair);
}

/// 031-list-writes/SR-020: without the inverter's list a full write would delete the other
/// frame, so the manager asks for the list again and writes once it has it.
#[test]
fn a_full_write_waits_for_the_list_it_has_to_repeat() {
    let mut pair = Pair::losing(
        Operations::read_write_full(),
        Some(Function::SetpointListData),
    );
    pair.control(Frame::Pcc, SetpointWrite::active(-1_000));
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    let control = pair.inverter.control();
    assert_eq!(control.state(), CobState::PowerControl);
    for frame in Frame::ALL {
        let held = control.setpoint(frame).filter(|held| held.is_active);
        assert_eq!(held, None, "{frame:?}");
    }

    pair.losing = None;
    pair.advance(MINUTE);
    let control = pair.inverter.control();
    assert_eq!(
        control.effective(),
        EffectiveControl::Setpoint(watts(3_000))
    );
    assert_eq!(
        control.setpoint(Frame::Pcc).map(|held| held.value),
        Some(watts(-1_000))
    );
}

/// [COB-005/1]: a setpoint that was lost on the way is written again with what is left of its
/// duration, and not at all once that is over.
#[test]
fn a_lost_setpoint_is_not_extended_by_its_retry() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(1_000));
    let start = pair.now;
    pair.connected = false;
    pair.control(
        Frame::Power,
        SetpointWrite::active_for(3_000, Duration::from_secs(60)),
    );
    pair.advance(Duration::from_secs(5));
    pair.connected = true;
    pair.advance(Duration::from_secs(30));
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
    pair.advance(start + Duration::from_secs(61) - pair.now);
    assert_eq!(pair.effective(), EffectiveControl::Default(watts(-500)));

    pair.connected = false;
    pair.control(
        Frame::Power,
        SetpointWrite::active_for(2_000, Duration::from_secs(20)),
    );
    pair.advance(Duration::from_secs(25));
    pair.connected = true;
    pair.advance(Duration::from_secs(90));
    assert_eq!(pair.effective(), EffectiveControl::Default(watts(-500)));
}

/// The failsafe setpoint drives the battery when nobody is there to correct it, so it keeps
/// to the constraints as well (lines 836-838).
#[test]
fn a_failsafe_setpoint_out_of_bounds_is_refused() {
    let mut pair = Pair::new();
    pair.require(Change::ControlMode(ControlMode::Power));
    pair.require(Change::Failsafe(Frame::Power, watts(1_000_000)));
    assert_eq!(
        pair.last_decision().1,
        WriteOutcome::Rejected(NackReason::OutOfBounds)
    );
    let config = pair.inverter.control().config();
    assert_eq!(config.frame(Frame::Power).failsafe, watts(0));
}

/// An inverter that stops its heartbeat is reported once, and the manager's next deadline
/// lies ahead (`tick` asserts it).
#[test]
fn a_silent_inverter_is_reported_once() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    for _ in 0..40 {
        pair.now += Duration::from_secs(10);
        pair.cem_events
            .extend(pair.cem.handle_timeout(&mut pair.manager, pair.now));
        while pair.manager.poll_transmit().is_some() {}
        assert!(pair.cem.poll_timeout() > pair.now);
    }
    let lost = |event: &&CemEvent| matches!(event, CemEvent::HeartbeatLost { .. });
    assert_eq!(pair.cem_events.iter().filter(lost).count(), 1);
}

/// Discovery that says nothing about use cases does not bring a withdrawn one back.
#[test]
fn a_withdrawn_use_case_stays_withdrawn_when_the_device_changes() {
    let mut pair = Pair::new();
    pair.control(Frame::Power, SetpointWrite::active(3_000));
    pair.device
        .set_scenarios(&[1], &cob::INVERTER, &[], pair.now);
    pair.settle();
    pair.cem_events.clear();
    pair.device
        .add_entity(LocalEntity::new([2], EntityType::PVString), pair.now)
        .unwrap();
    pair.settle();
    assert_eq!(pair.cem_events, []);
}

/// Another manager holds the inverter. Once it has gone, this one takes over with what was
/// required meanwhile.
#[test]
fn a_refused_binding_is_asked_for_again() {
    let mut pair = Pair::new();
    let ours = pair.manager.device().address().clone();
    let theirs = pair.device.device().address().clone();
    pair.manager.remove_peer(&theirs);
    pair.device.remove_peer(&ours);
    pair.settle();

    let mut rival = LocalDevice::new("i:99999", "Rival-1", DeviceType::Generic).unwrap();
    rival
        .add_entity(
            LocalEntity::new([1], EntityType::CEM).with_feature(LocalFeature::new(
                1,
                FeatureType::Generic,
                Role::Client,
            )),
        )
        .unwrap();
    let client = rival.address_of(&[1], 1);
    let mut rival = Engine::new(rival);
    for feature in [1, 2] {
        let server = pair.device.device().address_of(&[1], feature);
        rival.request_binding(&client, &server, pair.now);
    }
    while let Some(datagram) = rival.poll_transmit() {
        pair.device.handle_datagram(&datagram, pair.now);
    }
    while pair.device.poll_transmit().is_some() {}

    pair.cem_events.clear();
    pair.discover();
    let unit = pair.unit();
    let require = pair.cem.control(
        &mut pair.manager,
        &unit,
        Frame::Power,
        SetpointWrite::active(3_000),
        pair.now,
    );
    require.expect("taken");
    pair.advance(3 * MINUTE);
    let refused = |event: &&CemEvent| matches!(event, CemEvent::BindingRefused { .. });
    assert_eq!(pair.cem_events.iter().filter(refused).count(), 1);
    assert_ne!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));

    pair.device.remove_peer(rival.device().address());
    pair.advance(2 * MINUTE);
    assert_eq!(pair.effective(), EffectiveControl::Setpoint(watts(3_000)));
}

/// `<s1#(1..1)>` and `<k1#(1..1)>`: the inverter chooses its identifiers. This one numbers
/// everything differently, and shares its configuration with keys of its own.
#[test]
fn an_inverter_is_addressed_by_what_its_values_mean() {
    let mut pair = Pair::new();
    // The same peer, renumbered in what the manager reads.
    let setpoint = pair.device.device().address_of(&[1], 1);
    let configuration = pair.device.device().address_of(&[1], 2);
    pair.connected = false;
    renumber(&mut pair, &setpoint, &configuration);

    let unit = pair.unit();
    pair.cem
        .control(
            &mut pair.manager,
            &unit,
            Frame::Power,
            SetpointWrite::active(3_000),
            pair.now,
        )
        .unwrap();
    let written: Vec<CmdData> = core::iter::from_fn(|| pair.manager.poll_transmit())
        .filter_map(|datagram| {
            let cmd = datagram.payload?.cmd?.pop()?;
            cmd.data
        })
        .collect();
    assert!(written.iter().any(|data| {
        cob::read_control_mode(data, DeviceConfigurationKeyId(41)) == Some(ControlMode::Power)
    }));
}

/// Tells the manager that the inverter's identifiers are others than this crate's.
fn renumber(pair: &mut Pair, setpoint: &FeatureAddress, configuration: &FeatureAddress) {
    let mut keys = cob::configuration_descriptions(&config());
    let CmdData::DeviceConfigurationKeyValueDescriptionListData(list) = &mut keys else {
        unreachable!()
    };
    for entry in list
        .device_configuration_key_value_description_data
        .iter_mut()
        .flatten()
    {
        entry.key_id = entry.key_id.map(|key| DeviceConfigurationKeyId(key.0 + 40));
    }
    let mut setpoints = cob::setpoint_descriptions(&config());
    let CmdData::SetpointDescriptionListData(list) = &mut setpoints else {
        unreachable!()
    };
    for entry in list.setpoint_description_data.iter_mut().flatten() {
        entry.setpoint_id = entry.setpoint_id.map(|id| SetpointId(id.0 + 20));
    }
    for (feature, data) in [(configuration, keys), (setpoint, setpoints)] {
        let event = SpineEvent::DataNotified {
            feature: feature.clone(),
            is_partial: false,
            data: data.clone(),
            resolved: data,
        };
        pair.cem.handle_event(&mut pair.manager, &event, pair.now);
    }
}
