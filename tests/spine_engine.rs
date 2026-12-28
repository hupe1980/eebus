//! Two SPINE engines holding a complete conversation.
//!
//! Discovery, binding, subscription, a partial write and its acknowledgement, run
//! against a virtual clock. The laboratory's own cases are in `spine_test_specification.rs`.

use core::time::Duration;

use eebus::model::{
    CmdClassifier, CmdData, Datagram, DeviceType, EntityType, FeatureAddress, FeatureType,
    Function, LoadControlLimitData, LoadControlLimitId, LoadControlLimitListData, MsgCounter,
    Payload, ScaledNumber,
};
use eebus::spine::{
    Engine, ErrorNumber, LocalDevice, LocalEntity, LocalFeature, Operations, SpineEvent,
    feature_address, node_management,
};
use eebus::usecases::lpc;

/// A heat pump: the Controllable System of LPC.
fn heat_pump() -> Engine {
    let mut device =
        LocalDevice::new("i:67890", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
    let appliance = LocalEntity::new([1], EntityType::HeatPumpAppliance)
        .with_feature(
            LocalFeature::new(1, FeatureType::LoadControl, eebus::model::Role::Server)
                .with_function(
                    Function::LoadControlLimitDescriptionListData,
                    Operations::read(),
                )
                .with_function(Function::LoadControlLimitListData, Operations::read_write()),
        )
        .with_feature(
            LocalFeature::new(2, FeatureType::DeviceDiagnosis, eebus::model::Role::Server)
                .with_function(Function::DeviceDiagnosisHeartbeatData, Operations::read()),
        );
    device.add_entity(appliance).unwrap();

    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
    engine
}

/// A sub-meter: a Monitored Unit publishing measurements.
fn sub_meter() -> Engine {
    let mut device =
        LocalDevice::new("i:67890", "SubMeter-1", DeviceType::ElectricitySupplySystem).unwrap();
    let meter = LocalEntity::new([1], EntityType::SubMeterElectricity).with_feature(
        LocalFeature::new(1, FeatureType::Measurement, eebus::model::Role::Server)
            .with_function(Function::MeasurementListData, Operations::read()),
    );
    device.add_entity(meter).unwrap();
    Engine::new(device)
}

/// A control box: the Energy Guard of LPC.
fn control_box() -> Engine {
    let mut device = LocalDevice::new(
        "i:12345",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .unwrap();
    let guard = LocalEntity::new([1], EntityType::GridGuard).with_feature(LocalFeature::new(
        1,
        FeatureType::Generic,
        eebus::model::Role::Client,
    ));
    device.add_entity(guard).unwrap();

    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);
    engine
}

/// Delivers everything both engines have queued, encoding and decoding on the way so
/// that the wire format is exercised too.
fn pump(a: &mut Engine, b: &mut Engine, now: Duration) {
    for _ in 0..32 {
        let mut moved = false;
        while let Some(datagram) = a.poll_transmit() {
            b.handle_datagram(&round_trip(&datagram), now);
            moved = true;
        }
        while let Some(datagram) = b.poll_transmit() {
            a.handle_datagram(&round_trip(&datagram), now);
            moved = true;
        }
        if !moved {
            return;
        }
    }
    panic!("the exchange did not settle");
}

fn round_trip(datagram: &Datagram) -> Datagram {
    let wire = eebus::model::to_json(datagram).expect("encode");
    let decoded = eebus::model::from_json_str(&wire).expect("decode");
    assert_eq!(&decoded, datagram, "the datagram survives the wire");
    decoded
}

fn events(engine: &mut Engine) -> Vec<SpineEvent> {
    core::iter::from_fn(|| engine.poll_event()).collect()
}

/// Runs the SPINE IG §2.6.2 escalation path to its end, and returns everything it raised.
///
/// A request does not time out at its first response deadline: it is retried three times
/// on a growing delay, and only the last silence gives up. A test about the giving up has
/// to walk the whole ladder.
fn exhaust_retries(engine: &mut Engine) -> Vec<SpineEvent> {
    let mut raised = Vec::new();
    for _ in 0..=(2 * eebus::spine::RETRY_SCHEDULE.len()) {
        let Some(deadline) = engine.poll_timeout() else {
            break;
        };
        engine.handle_timeout(deadline);
        raised.extend(events(engine));
        while engine.poll_transmit().is_some() {}
    }
    raised
}

/// A node discovers a partner it knows nothing about, and finds its entities, features and
/// use cases.
#[test]
fn discovery_of_an_unknown_partner() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let heat_pump_address = pump_device.device().address().clone();
    let guard_nm = node_management(guard.device().address());
    let pump_nm = node_management(&heat_pump_address);

    guard.read(
        &pump_nm,
        &guard_nm,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    guard.read(
        &pump_nm,
        &guard_nm,
        Function::NodeManagementUseCaseData,
        now,
    );
    pump(&mut guard, &mut pump_device, now);

    let remote = guard.peer(&heat_pump_address).expect("the peer");
    assert_eq!(remote.entities.len(), 2, "entity 0 and the appliance");

    let appliance = remote.entity(&[1]).expect("the appliance");
    assert_eq!(appliance.entity_type, Some(EntityType::HeatPumpAppliance));

    let load_control = appliance
        .feature(&FeatureType::LoadControl, eebus::model::Role::Server)
        .expect("load control");
    assert!(load_control.is_writeable(&Function::LoadControlLimitListData));

    let use_case = remote
        .use_case("limitationOfPowerConsumption", "ControllableSystem")
        .expect("the use case");
    assert!(use_case.supports_scenario(1));

    // And the events say so, which is what a use case reacts to.
    let seen = events(&mut guard);
    assert!(
        seen.iter()
            .any(|e| matches!(e, SpineEvent::DiscoveryUpdated { .. }))
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, SpineEvent::UseCasesUpdated { .. }))
    );
}

/// A write without a binding is refused with `errorNumber` 9, and the stored data is
/// untouched.
#[test]
fn an_unbound_write_is_refused() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let target = pump_device.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);

    guard.write(&target, &source, limit(3_000.0), true, now);
    pump(&mut guard, &mut pump_device, now);

    let result = events(&mut guard)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::ResultReceived { error, .. } => Some(error),
            _ => None,
        })
        .expect("a result came back");
    assert_eq!(result, ErrorNumber::BindingRequired);

    let feature = pump_device.device().resolve(&target).unwrap();
    assert!(
        feature.data(&Function::LoadControlLimitListData).is_none(),
        "nothing was written"
    );
}

/// The other half of that rule, and the half a blanket rule gets wrong: a
/// feature whose use case says **not** to bind accepts the write.
///
/// §7.3 puts the requirement on the feature — "please note that some feature types define
/// requirements for binding!" — and the test case follows it: reject an unbound write "if
/// the target feature **requires** a binding (e.g. LoadControl)". Every use case in
/// `usecases::hvac` says the opposite, in the same words each time: "Binding SHOULD NOT be
/// used for this Scenario". A device that refused those would refuse every conformant
/// Configuration Appliance, and the hot water setpoint no other vendor's manager could set
/// would look, from both ends, like a device that simply does not work.
#[test]
fn a_feature_that_does_not_require_a_binding_takes_the_write() {
    use eebus::model::{
        ScaledNumber, SetpointData, SetpointDescriptionData, SetpointDescriptionListData,
        SetpointId, SetpointListData, SetpointType, UnitOfMeasurement,
    };
    use eebus::spine::WriteBinding;
    use eebus::usecases::hvac::cdt;

    let now = Duration::ZERO;
    let mut manager = control_box();

    let mut device =
        LocalDevice::new("i:67890", "HeatPump-2", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::DHWCircuit).with_feature(cdt::setpoint_feature(1)),
        )
        .unwrap();
    let target = device.address_of(&[1], 1);
    device
        .resolve_mut(&target)
        .unwrap()
        .set_data(CmdData::SetpointDescriptionListData(
            SetpointDescriptionListData {
                setpoint_description_data: Some(vec![SetpointDescriptionData {
                    setpoint_id: Some(SetpointId(1)),
                    setpoint_type: Some(SetpointType::ValueAbsolute),
                    unit: Some(UnitOfMeasurement::DegC),
                    scope_type: Some(eebus::model::ScopeType::DhwTemperature),
                    ..Default::default()
                }]),
            },
        ))
        .unwrap();
    assert_eq!(
        device.resolve(&target).unwrap().write_binding(),
        WriteBinding::NotRequired,
        "CDT §3.4.1.1 says so, and the constructor is where that has to live"
    );
    let mut circuit = Engine::new(device);
    circuit.add_use_case([1], 1, &cdt::DHW_CIRCUIT);

    let source = manager.device().address_of(&[1], 1);
    // No binding request anywhere above this line.
    manager.write(
        &target,
        &source,
        CmdData::SetpointListData(SetpointListData {
            setpoint_data: Some(vec![SetpointData {
                setpoint_id: Some(SetpointId(1)),
                value: ScaledNumber::from_f64(60.0, 1),
                ..Default::default()
            }]),
        }),
        true,
        now,
    );
    pump(&mut manager, &mut circuit, now);

    // The circuit defers its setpoint writes, so the application answers.
    let write = events(&mut circuit)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::WriteRequested(write) => Some(write),
            _ => None,
        })
        .expect("the write reached the application rather than being refused at the door");
    circuit.accept_write(write.token, now).expect("stored");
    pump(&mut manager, &mut circuit, now);

    let result = events(&mut manager)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::ResultReceived { error, .. } => Some(error),
            _ => None,
        })
        .expect("a result came back");
    assert_eq!(
        result,
        ErrorNumber::None,
        "an unbound write to a feature that requires no binding is applied"
    );
    assert!(
        circuit
            .device()
            .resolve(&target)
            .unwrap()
            .data(&Function::SetpointListData)
            .is_some(),
        "and the temperature landed"
    );

    // The rule is per feature, not per device: the grid features on the same node still
    // refuse. `heat_pump()`'s `LoadControl` is the default and is checked above.
    assert_eq!(
        eebus::usecases::limitation::load_control_feature(1).write_binding(),
        WriteBinding::Required,
        "a limit is an instruction with consequences; §7.3's binding is who may give it"
    );
}

/// The full sequence: bind, subscribe, then write. This is the pre-scenario
/// communication of LPC §3.3 followed by scenario 1.
#[test]
fn a_bound_write_is_applied_and_acknowledged() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let target = pump_device.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);

    guard.request_binding(&source, &target, now);
    guard.request_subscription(&source, &target, now);
    pump(&mut guard, &mut pump_device, now);

    assert!(
        pump_device.relations().is_bound(&source, &target),
        "the heat pump granted the binding"
    );
    assert!(pump_device.relations().is_subscribed(&source, &target));

    let _ = events(&mut guard);
    guard.write(&target, &source, limit(3_000.0), true, now);
    pump(&mut guard, &mut pump_device, now);

    // The heat pump applied it and told its use case.
    let written = events(&mut pump_device)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::DataWritten { function, .. } => Some(function),
            _ => None,
        })
        .expect("the write was reported");
    assert_eq!(written, Function::LoadControlLimitListData);

    let stored = pump_device
        .device()
        .resolve(&target)
        .unwrap()
        .data(&Function::LoadControlLimitListData)
        .expect("the limit was stored");
    let CmdData::LoadControlLimitListData(list) = stored else {
        panic!("expected the limit list");
    };
    assert_eq!(
        list.load_control_limit_data.as_ref().unwrap()[0]
            .value
            .as_ref()
            .unwrap()
            .to_f64(),
        Some(3_000.0)
    );

    // And the control box got its acknowledgement.
    let result = events(&mut guard)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::ResultReceived { error, .. } => Some(error),
            _ => None,
        })
        .expect("an acknowledgement came back");
    assert_eq!(result, ErrorNumber::None);
}

/// A message overtaken in flight by one its sender numbered later is still processed.
///
/// Nothing makes arrival order counter order: a peer that allocates the counter in one task
/// and writes the datagram from another interleaves them, and `eebus-go` does. Dropping the
/// overtaken one would also drop the result its `ackRequest` asked for.
#[test]
fn a_datagram_overtaken_by_a_later_numbered_one_is_still_processed() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let target = pump_device.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);

    guard.request_binding(&source, &target, now);
    guard.request_subscription(&source, &target, now);

    let mut sent: Vec<Datagram> = core::iter::from_fn(|| guard.poll_transmit()).collect();
    assert_eq!(
        sent.len(),
        2,
        "a binding request and a subscription request"
    );
    sent.swap(0, 1);

    for datagram in &sent {
        assert!(
            pump_device.handle_datagram(&round_trip(datagram), now),
            "a lower counter is processed as usual (§5.2.3.1)"
        );
    }

    assert!(
        pump_device.relations().is_bound(&source, &target),
        "the binding request arrived second and was granted all the same"
    );
    assert!(pump_device.relations().is_subscribed(&source, &target));
    assert_eq!(
        core::iter::from_fn(|| pump_device.poll_transmit()).count(),
        2,
        "both calls asked for an acknowledgement, and both were answered"
    );
}

/// A partial write merges into what is stored rather than replacing it — the rule the
/// SPINE implementation guide §3.3 devotes a table to, here over the wire.
#[test]
fn a_partial_write_over_the_wire_keeps_untouched_elements() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let target = pump_device.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);
    guard.request_binding(&source, &target, now);
    pump(&mut guard, &mut pump_device, now);

    guard.write(&target, &source, limit(4_200.0), true, now);
    pump(&mut guard, &mut pump_device, now);

    // A second write that carries only the activation flag.
    let update = CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(1)),
            is_limit_active: Some(false),
            ..Default::default()
        }]),
    });
    guard.write(&target, &source, update, true, now);
    pump(&mut guard, &mut pump_device, now);

    let CmdData::LoadControlLimitListData(list) = pump_device
        .device()
        .resolve(&target)
        .unwrap()
        .data(&Function::LoadControlLimitListData)
        .unwrap()
    else {
        panic!("expected the limit list");
    };
    let entry = &list.load_control_limit_data.as_ref().unwrap()[0];
    assert_eq!(entry.is_limit_active, Some(false), "the update applied");
    assert_eq!(
        entry.value.as_ref().unwrap().to_f64(),
        Some(4_200.0),
        "the value survived the partial write"
    );
}

/// A subscriber is notified when the server's data changes.
#[test]
fn subscribers_are_notified_of_a_change() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let target = pump_device.device().address_of(&[1], 2);
    let source = guard.device().address_of(&[1], 1);
    guard.request_subscription(&source, &target, now);
    pump(&mut guard, &mut pump_device, now);
    let _ = events(&mut guard);

    pump_device
        .device_mut()
        .resolve_mut(&target)
        .unwrap()
        .set_data(CmdData::DeviceDiagnosisHeartbeatData(
            eebus::model::DeviceDiagnosisHeartbeatData {
                heartbeat_counter: Some(7),
                heartbeat_timeout: Some("PT1M".into()),
                ..Default::default()
            },
        ))
        .unwrap();
    pump_device.notify(&target, &Function::DeviceDiagnosisHeartbeatData, now);
    pump(&mut guard, &mut pump_device, now);

    let notified = events(&mut guard)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::DataNotified { data, .. } => Some(data),
            _ => None,
        })
        .expect("the notification arrived");
    let CmdData::DeviceDiagnosisHeartbeatData(heartbeat) = notified else {
        panic!("expected a heartbeat");
    };
    assert_eq!(heartbeat.heartbeat_counter, Some(7));
}

/// A binding on a server feature that is not there is refused.
#[test]
fn a_binding_to_an_unknown_feature_is_refused() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let nowhere = pump_device.device().address_of(&[9], 9);
    let source = guard.device().address_of(&[1], 1);
    guard.request_binding(&source, &nowhere, now);
    pump(&mut guard, &mut pump_device, now);

    let result = events(&mut guard)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::ResultReceived { error, .. } => Some(error),
            _ => None,
        })
        .expect("a result came back");
    assert_eq!(result, ErrorNumber::DestinationUnknown);
}

/// SPINE implementation guide §2.1: a datagram whose header is incomplete is discarded
/// without a response, because there is nowhere reliable to send one.
#[test]
fn ig_2_1_an_incomplete_header_is_discarded_silently() {
    let mut pump_device = heat_pump();
    let now = Duration::ZERO;

    for datagram in [
        Datagram::default(),
        Datagram {
            header: Some(eebus::model::Header::default()),
            payload: Some(Payload::default()),
        },
        Datagram {
            header: Some(eebus::model::Header {
                msg_counter: Some(MsgCounter(1)),
                // No classifier, so nothing can be done with it.
                ..Default::default()
            }),
            payload: Some(Payload::default()),
        },
    ] {
        assert!(!pump_device.handle_datagram(&datagram, now));
        assert!(
            pump_device.poll_transmit().is_none(),
            "and no answer is sent"
        );
    }
}

/// A partial read is answered with what the filter asked for, and nothing else.
///
/// SPINE §5.3.4.4: selectors name the entries, elements name the parts of them. The
/// reply says it is partial (§5.3.4.5) and keeps every identifier, because that is how
/// the client tells the entries apart.
#[test]
fn a_partial_read_returns_only_the_selected_entries() {
    let now = Duration::ZERO;
    let mut pump_device = heat_pump();

    let target = pump_device.device().address_of(&[1], 1);
    pump_device
        .device_mut()
        .resolve_mut(&target)
        .unwrap()
        .set_data(CmdData::LoadControlLimitListData(
            LoadControlLimitListData {
                load_control_limit_data: Some(vec![
                    LoadControlLimitData {
                        limit_id: Some(LoadControlLimitId(1)),
                        is_limit_active: Some(true),
                        value: Some(ScaledNumber::new(4_200, 0)),
                        ..Default::default()
                    },
                    LoadControlLimitData {
                        limit_id: Some(LoadControlLimitId(2)),
                        is_limit_active: Some(false),
                        value: Some(ScaledNumber::new(11_000, 0)),
                        ..Default::default()
                    },
                ]),
            },
        ))
        .unwrap();

    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);

    let filter = eebus::model::Filter::partial().select(
        eebus::model::FilterSelectors::LoadControlLimitListDataSelectors(
            eebus::model::LoadControlLimitListDataSelectors {
                limit_id: Some(LoadControlLimitId(2)),
            },
        ),
    );
    pump_device.handle_datagram(
        &read_with(&source, &target, Function::LoadControlLimitListData, filter),
        now,
    );

    let answer = pump_device.poll_transmit().expect("a reply");
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    assert!(
        cmd.filter
            .iter()
            .flatten()
            .any(eebus::model::Filter::is_partial),
        "the reply announces itself as partial"
    );
    let Some(CmdData::LoadControlLimitListData(list)) = &cmd.data else {
        panic!("expected the limit list, got {:?}", cmd.data);
    };
    let entries = list.load_control_limit_data.as_ref().unwrap();
    assert_eq!(entries.len(), 1, "only the selected entry comes back");
    assert_eq!(entries[0].limit_id, Some(LoadControlLimitId(2)));
    assert_eq!(entries[0].value, Some(ScaledNumber::new(11_000, 0)));
}

/// An elements filter narrows what comes back, but never the identifiers: §5.3.4.5 says
/// they are full in a reply even when the read did not ask for them.
#[test]
fn an_elements_filter_keeps_the_identifiers() {
    let now = Duration::ZERO;
    let mut pump_device = heat_pump();
    let target = pump_device.device().address_of(&[1], 1);
    pump_device
        .device_mut()
        .resolve_mut(&target)
        .unwrap()
        .set_data(CmdData::LoadControlLimitListData(
            LoadControlLimitListData {
                load_control_limit_data: Some(vec![LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(1)),
                    is_limit_active: Some(true),
                    is_limit_changeable: Some(true),
                    value: Some(ScaledNumber::new(4_200, 0)),
                    ..Default::default()
                }]),
            },
        ))
        .unwrap();

    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);
    let filter = eebus::model::Filter::partial().covering(
        eebus::model::FilterElements::LoadControlLimitDataElements(
            eebus::model::LoadControlLimitDataElements {
                value: Some(Default::default()),
                ..Default::default()
            },
        ),
    );
    pump_device.handle_datagram(
        &read_with(&source, &target, Function::LoadControlLimitListData, filter),
        now,
    );

    let answer = pump_device.poll_transmit().expect("a reply");
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    let Some(CmdData::LoadControlLimitListData(list)) = &cmd.data else {
        panic!("expected the limit list");
    };
    let entry = &list.load_control_limit_data.as_ref().unwrap()[0];
    assert_eq!(
        entry.limit_id,
        Some(LoadControlLimitId(1)),
        "the identifier survives"
    );
    assert_eq!(entry.value, Some(ScaledNumber::new(4_200, 0)));
    assert_eq!(
        entry.is_limit_active, None,
        "elements not asked for are dropped"
    );
    assert_eq!(entry.is_limit_changeable, None);
}

/// A selector this implementation cannot match by comparison — an interval, say — is
/// refused with `errorNumber` 8 rather than served as though it were absent.
///
/// Serving it would return entries the client explicitly excluded, which is a worse
/// answer than no answer: §5.3.4.9 provides number 8 for exactly this.
#[test]
fn an_unsupported_selector_is_refused() {
    let now = Duration::ZERO;
    let mut meter = sub_meter();
    let target = meter.device().address_of(&[1], 1);
    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);

    let filter = eebus::model::Filter::partial().select(
        eebus::model::FilterSelectors::MeasurementListDataSelectors(
            eebus::model::MeasurementListDataSelectors {
                timestamp_interval: Some(Default::default()),
                ..Default::default()
            },
        ),
    );
    meter.handle_datagram(
        &read_with(&source, &target, Function::MeasurementListData, filter),
        now,
    );

    let answer = meter.poll_transmit().expect("an answer");
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    let Some(CmdData::ResultData(result)) = &cmd.data else {
        panic!("expected a result, got {:?}", cmd.data);
    };
    assert_eq!(
        result.error_number,
        Some(ErrorNumber::RestrictedExchangeNotSupported)
    );
}

/// A filter naming another function's selectors is the same kind of refusal.
#[test]
fn a_filter_for_another_function_is_refused() {
    let now = Duration::ZERO;
    let mut pump_device = heat_pump();
    let target = pump_device.device().address_of(&[1], 1);
    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);

    let filter = eebus::model::Filter::partial().select(
        eebus::model::FilterSelectors::MeasurementListDataSelectors(Default::default()),
    );
    pump_device.handle_datagram(
        &read_with(&source, &target, Function::LoadControlLimitListData, filter),
        now,
    );

    let answer = pump_device.poll_transmit().expect("an answer");
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    let Some(CmdData::ResultData(result)) = &cmd.data else {
        panic!("expected a result, got {:?}", cmd.data);
    };
    assert_eq!(
        result.error_number,
        Some(ErrorNumber::RestrictedExchangeNotSupported)
    );
}

/// A read of a function that exists but holds nothing is answered with an empty payload.
///
/// Silence would leave the peer waiting out its ten-second response deadline for a
/// question that has a perfectly good answer.
#[test]
fn a_read_of_an_empty_function_is_still_answered() {
    let now = Duration::ZERO;
    let mut pump_device = heat_pump();
    let target = pump_device.device().address_of(&[1], 1);
    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);

    pump_device.handle_datagram(
        &Datagram {
            header: Some(eebus::model::Header {
                msg_counter: Some(MsgCounter(1)),
                cmd_classifier: Some(CmdClassifier::Read),
                address_source: Some(source),
                address_destination: Some(target),
                ..Default::default()
            }),
            payload: Some(Payload {
                cmd: Some(vec![eebus::model::Cmd::read(
                    Function::LoadControlLimitListData,
                )]),
            }),
        },
        now,
    );

    let answer = pump_device.poll_transmit().expect("a reply");
    assert_eq!(
        answer.header.as_ref().unwrap().cmd_classifier,
        Some(CmdClassifier::Reply)
    );
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    assert!(matches!(
        cmd.data,
        Some(CmdData::LoadControlLimitListData(_))
    ));
}

/// A datagram addressed to some other device is not ours to serve: enhanced-mode
/// routing is not implemented, so §5.2.5.2's number 5 is the truthful answer.
#[test]
fn a_datagram_for_another_device_is_reported_unreachable() {
    let now = Duration::ZERO;
    let mut pump_device = heat_pump();
    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);
    let elsewhere = eebus::spine::feature_address(
        &eebus::spine::device_address("i:99999", "SomeoneElse").unwrap(),
        &[1],
        1,
    );

    let accepted = pump_device.handle_datagram(
        &Datagram {
            header: Some(eebus::model::Header {
                msg_counter: Some(MsgCounter(1)),
                cmd_classifier: Some(CmdClassifier::Write),
                address_source: Some(source),
                address_destination: Some(elsewhere),
                ack_request: Some(true),
                ..Default::default()
            }),
            payload: Some(Payload {
                cmd: Some(vec![eebus::model::Cmd::with_data(
                    CmdData::LoadControlLimitListData(LoadControlLimitListData::default()),
                )]),
            }),
        },
        now,
    );

    assert!(!accepted);
    let answer = pump_device.poll_transmit().expect("a result");
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    let Some(CmdData::ResultData(result)) = &cmd.data else {
        panic!("expected a result");
    };
    assert_eq!(
        result.error_number,
        Some(ErrorNumber::DestinationUnreachable)
    );
}

/// A read of `function` carrying `filter`.
fn read_with(
    source: &FeatureAddress,
    destination: &FeatureAddress,
    function: Function,
    filter: eebus::model::Filter,
) -> Datagram {
    Datagram {
        header: Some(eebus::model::Header {
            msg_counter: Some(MsgCounter(1)),
            cmd_classifier: Some(CmdClassifier::Read),
            address_source: Some(source.clone()),
            address_destination: Some(destination.clone()),
            ack_request: Some(true),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![eebus::model::Cmd::read(function).with_filter(filter)]),
        }),
    }
}

/// A request that goes unanswered expires, and the implementation guide §2.6.1 wants
/// that told apart from a refusal: only the first calls for a retry.
#[test]
fn an_unanswered_request_times_out() {
    let mut guard = control_box();
    let now = Duration::ZERO;

    let pump_nm = node_management(&heat_pump().device().address().clone());
    let guard_nm = node_management(guard.device().address());
    let request = guard.read(
        &pump_nm,
        &guard_nm,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );

    assert_eq!(
        guard.poll_timeout(),
        Some(Duration::from_secs(10)),
        "the default maximum response delay"
    );
    // But the first silence is a retry, not a verdict (SPINE IG §2.6.2).
    guard.handle_timeout(Duration::from_secs(10));
    assert!(
        !events(&mut guard)
            .iter()
            .any(|e| matches!(e, SpineEvent::RequestTimedOut { .. })),
        "one lost datagram is not an unresponsive peer"
    );

    let raised = exhaust_retries(&mut guard);
    assert_eq!(
        raised
            .iter()
            .filter(|e| matches!(e, SpineEvent::RequestRetried { .. }))
            .count(),
        eebus::spine::RETRY_SCHEDULE.len(),
        "every rung of the ladder was tried"
    );
    assert_eq!(
        raised.into_iter().find_map(|e| match e {
            SpineEvent::RequestTimedOut { request, .. } => Some(request),
            _ => None,
        }),
        Some(request),
        "and the give-up names the counter the caller was handed, not a retry's"
    );
    assert_eq!(guard.poll_timeout(), None, "and it is not waited on twice");
}

fn limit(watts: f64) -> CmdData {
    CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(1)),
            is_limit_active: Some(true),
            value: ScaledNumber::from_f64(watts, 0),
            ..Default::default()
        }]),
    })
}

/// The engine addresses every message with the device part, which the SPINE
/// implementation guide §2.7 requires in both directions.
#[test]
fn ig_2_7_every_address_carries_the_device_part() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let pump_device = heat_pump();

    let pump_nm = node_management(pump_device.device().address());
    let guard_nm = node_management(guard.device().address());
    guard.read(
        &pump_nm,
        &guard_nm,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );

    let datagram = guard.poll_transmit().unwrap();
    let header = datagram.header.as_ref().unwrap();
    for address in [&header.address_source, &header.address_destination] {
        let address: &FeatureAddress = address.as_ref().unwrap();
        assert!(address.device.is_some(), "the device part is populated");
        assert!(address.entity.is_some());
        assert!(address.feature.is_some());
    }
}

/// Partial detailed discovery (§7.1.3): a client that only wants to know where one
/// feature lives asks for it by type, and gets that instead of the whole device tree.
#[test]
fn partial_detailed_discovery_returns_only_the_matching_features() {
    use eebus::model::{
        NodeManagementDetailedDiscoveryDataSelectors,
        NodeManagementDetailedDiscoveryDataSelectorsFeatureInformation,
    };

    let now = Duration::ZERO;
    let mut pump_device = heat_pump();
    let guard = control_box();
    let source = guard.device().address_of(&[1], 1);
    let target = node_management(pump_device.device().address());

    let filter = eebus::model::Filter::partial().select(
        eebus::model::FilterSelectors::NodeManagementDetailedDiscoveryDataSelectors(
            NodeManagementDetailedDiscoveryDataSelectors {
                feature_information: Some(
                    NodeManagementDetailedDiscoveryDataSelectorsFeatureInformation {
                        feature_type: Some(FeatureType::LoadControl),
                        ..Default::default()
                    },
                ),
                ..Default::default()
            },
        ),
    );
    pump_device.handle_datagram(
        &read_with(
            &source,
            &target,
            Function::NodeManagementDetailedDiscoveryData,
            filter,
        ),
        now,
    );

    let answer = pump_device.poll_transmit().expect("a reply");
    let cmd = &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    let Some(CmdData::NodeManagementDetailedDiscoveryData(discovery)) = &cmd.data else {
        panic!("expected discovery data, got {:?}", cmd.data);
    };
    let features = discovery.feature_information.as_ref().unwrap();
    assert_eq!(features.len(), 1, "only the LoadControl feature comes back");
    assert_eq!(
        features[0]
            .description
            .as_ref()
            .unwrap()
            .feature_type
            .as_ref(),
        Some(&FeatureType::LoadControl)
    );
    assert!(
        discovery.device_information.is_some(),
        "the client still needs to know whose feature it is"
    );
}

/// A peer's write is a change, and a subscriber asked to be told about changes.
///
/// The use-case implementation guide §3.2.2 makes subscriptions the primary mechanism
/// and polling the fallback, which only works if a write actually produces a notify.
#[test]
fn a_write_notifies_the_subscribers_of_the_feature() {
    let now = Duration::ZERO;
    let mut pump_device = heat_pump();
    let mut guard = control_box();

    let client = guard.device().address_of(&[1], 1);
    let server = pump_device.device().address_of(&[1], 1);
    let watcher = eebus::spine::feature_address(
        &eebus::spine::device_address("i:11111", "Display").unwrap(),
        &[1],
        1,
    );
    pump_device.insert_binding(&client, &server);
    pump_device.insert_subscription(&watcher, &server);

    guard.write(
        &server,
        &client,
        CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(1)),
                is_limit_active: Some(true),
                value: Some(ScaledNumber::new(3_000, 0)),
                ..Default::default()
            }]),
        }),
        true,
        now,
    );
    let write = guard.poll_transmit().expect("the write");
    pump_device.handle_datagram(&write, now);

    let out: Vec<Datagram> = core::iter::from_fn(|| pump_device.poll_transmit()).collect();
    let notify = out
        .iter()
        .find(|d| {
            d.header.as_ref().unwrap().cmd_classifier == Some(CmdClassifier::Notify)
                && d.header.as_ref().unwrap().address_destination.as_ref() == Some(&watcher)
        })
        .expect("the subscriber was told");
    let cmd = &notify.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];
    let Some(CmdData::LoadControlLimitListData(list)) = &cmd.data else {
        panic!("expected the limit list");
    };
    assert_eq!(
        list.load_control_limit_data.as_ref().unwrap()[0].value,
        Some(ScaledNumber::new(3_000, 0))
    );
}

/// §7.3.2 and §7.4.2: a node that announces its binding and subscription tables as
/// readable answers with the relations it actually holds.
///
/// An empty list — what a declared but never-stored function gives — would tell a peer
/// that the binding it is relying on does not exist.
#[test]
fn the_binding_and_subscription_tables_report_what_is_held() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let guard_nm = node_management(guard.device().address());
    let pump_nm = node_management(pump_device.device().address());
    let guard_client = guard.device().address_of(&[1], 1);
    let load_control = pump_device.device().address_of(&[1], 1);

    // The control box binds to and subscribes to the heat pump's LoadControl.
    guard.request_binding(&guard_client, &load_control, now);
    guard.request_subscription(&guard_client, &load_control, now);
    pump(&mut guard, &mut pump_device, now);
    assert_eq!(pump_device.relations().bindings().len(), 1);
    assert_eq!(pump_device.relations().subscriptions().len(), 1);

    // Now it reads the two tables back.
    for function in [
        Function::NodeManagementBindingData,
        Function::NodeManagementSubscriptionData,
    ] {
        guard.read(&pump_nm, &guard_nm, function.clone(), now);
    }
    pump(&mut guard, &mut pump_device, now);

    let replies: Vec<CmdData> = events(&mut guard)
        .into_iter()
        .filter_map(|event| match event {
            SpineEvent::ReplyReceived { data, .. } => Some(data),
            _ => None,
        })
        .collect();

    let bindings = replies
        .iter()
        .find_map(|data| match data {
            CmdData::NodeManagementBindingData(list) => Some(list),
            _ => None,
        })
        .expect("the binding table was served");
    let entry = &bindings.binding_entry.as_ref().expect("entries")[0];
    assert_eq!(entry.client_address.as_ref(), Some(&guard_client));
    assert_eq!(entry.server_address.as_ref(), Some(&load_control));
    assert!(
        entry.binding_id.is_some(),
        "the server's identifier is named"
    );

    let subscriptions = replies
        .iter()
        .find_map(|data| match data {
            CmdData::NodeManagementSubscriptionData(list) => Some(list),
            _ => None,
        })
        .expect("the subscription table was served");
    let entry = &subscriptions.subscription_entry.as_ref().expect("entries")[0];
    assert_eq!(entry.client_address.as_ref(), Some(&guard_client));
    assert_eq!(entry.server_address.as_ref(), Some(&load_control));
    assert!(entry.subscription_id.is_some());
}

/// A NodeManagement function this node does not serve is refused, not answered empty:
/// `possibleOperations` lists four, and a read of anything else is `errorNumber` 6.
#[test]
fn an_unserved_node_management_function_is_not_answered_with_an_empty_payload() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let guard_nm = node_management(guard.device().address());
    let pump_nm = node_management(pump_device.device().address());
    guard.read(
        &pump_nm,
        &guard_nm,
        Function::NodeManagementDestinationListData,
        now,
    );
    pump(&mut guard, &mut pump_device, now);

    let seen = events(&mut guard);
    assert!(
        seen.iter().any(|event| matches!(
            event,
            SpineEvent::ResultReceived {
                error: ErrorNumber::CommandNotSupported,
                ..
            }
        )),
        "expected errorNumber 6, saw {seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, SpineEvent::ReplyReceived { .. })),
        "and no reply pretending the function is served"
    );
}

// ---- resource limits -------------------------------------------------------------
//
// A deferred write is memory the peer allocates and the application frees. Both ends of
// that arrangement have to be bounded, or a peer that writes faster than an application
// answers is a peer that can exhaust a heat-pump controller from the LAN.

/// A heat pump whose limit writes wait for the application, as LPC requires.
fn deciding_heat_pump() -> Engine {
    let mut device =
        LocalDevice::new("i:67890", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
    let appliance = LocalEntity::new([1], EntityType::HeatPumpAppliance).with_feature(
        LocalFeature::new(1, FeatureType::LoadControl, eebus::model::Role::Server)
            .with_function(Function::LoadControlLimitListData, Operations::read_write())
            .with_deferred_writes(),
    );
    device.add_entity(appliance).unwrap();
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
    engine
}

/// Binds the guard to the pump's LoadControl and returns the two addresses.
fn bound_pair(
    guard: &mut Engine,
    cs: &mut Engine,
    now: Duration,
) -> (FeatureAddress, FeatureAddress) {
    let target = cs.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);
    guard.request_binding(&source, &target, now);
    pump(guard, cs, now);
    assert!(cs.relations().is_bound(&source, &target), "binding granted");
    let _ = events(guard);
    let _ = events(cs);
    (target, source)
}

/// A peer that writes faster than the application answers is told it is being turned
/// away, rather than costing the device a kilobyte per write.
///
/// `errorNumber` 3 is what §5.2.5 defines for exactly this: the recipient is overloaded.
#[test]
fn a_flood_of_undecided_writes_is_refused_rather_than_queued() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = deciding_heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    let mut deferred = 0usize;
    let mut overloaded = 0usize;
    for _ in 0..(eebus::spine::MAX_DEFERRED_WRITES * 3) {
        guard.write(&target, &source, limit(3_000.0), true, now);
        let datagram = guard.poll_transmit().expect("the write");
        pump_device.handle_datagram(&round_trip(&datagram), now);

        // The application deliberately never decides.
        let requested = events(&mut pump_device)
            .iter()
            .any(|e| matches!(e, SpineEvent::WriteRequested(_)));
        if requested {
            deferred += 1;
        }
        while let Some(answer) = pump_device.poll_transmit() {
            let json = eebus::model::to_json(&answer).expect("encode");
            if json.contains("\"errorNumber\":3") {
                overloaded += 1;
            }
            guard.handle_datagram(&answer, now);
        }
    }

    assert_eq!(
        deferred,
        eebus::spine::MAX_DEFERRED_WRITES,
        "the queue grew past its cap"
    );
    assert!(
        overloaded > 0,
        "a refused write must say why: `errorNumber` 3, overload"
    );
}

/// A write the application never decides is abandoned once the peer has stopped waiting.
///
/// Ten seconds is §5.2.5's maximum response delay. An answer after that arrives at a peer
/// that gave up, so the entry buys nothing — and under §14a a limit that was never
/// decided is worth an event rather than a silent disappearance.
#[test]
fn an_undecided_write_is_abandoned_once_the_peer_has_given_up() {
    let mut now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = deciding_heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    guard.write(&target, &source, limit(3_000.0), true, now);
    let datagram = guard.poll_transmit().expect("the write");
    pump_device.handle_datagram(&round_trip(&datagram), now);

    let token = events(&mut pump_device)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::WriteRequested(w) => Some(w.token),
            _ => None,
        })
        .expect("the write was put to the application");

    now += Duration::from_secs(30);
    pump_device.handle_timeout(now);

    let abandoned = events(&mut pump_device)
        .into_iter()
        .any(|e| matches!(e, SpineEvent::WriteAbandoned { token: t, .. } if t == token));
    assert!(abandoned, "the abandoned write was not reported");

    // And the queue is empty again, so the next write is served.
    guard.write(&target, &source, limit(4_200.0), true, now);
    let datagram = guard.poll_transmit().expect("the second write");
    pump_device.handle_datagram(&round_trip(&datagram), now);
    assert!(
        events(&mut pump_device)
            .iter()
            .any(|e| matches!(e, SpineEvent::WriteRequested(_))),
        "the slot was not released"
    );
}

/// A peer with a binding cannot grow a stored list one message at a time.
///
/// A partial write appends any entry whose identifier matches nothing stored, which is
/// correct — and, repeated with a fresh identifier each time, a way to spend a
/// controller's memory over a legitimate protocol flow. Nothing in SPINE caps it.
#[test]
fn a_stored_list_cannot_be_grown_without_bound() {
    use eebus::model::MeasurementId;

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut meter = sub_meter_writeable();
    let (target, source) = bound_pair(&mut guard, &mut meter, now);

    let mut refusals = 0usize;
    for id in 0..(eebus::spine::MAX_LIST_ENTRIES + 8) {
        let entry = eebus::model::MeasurementData {
            measurement_id: Some(MeasurementId(id as u32)),
            value: Some(ScaledNumber::new(id as i64, 0)),
            ..Default::default()
        };
        let update = CmdData::MeasurementListData(eebus::model::MeasurementListData {
            measurement_data: Some(vec![entry]),
        });
        guard.write(&target, &source, update, true, now);
        let datagram = guard.poll_transmit().expect("the write");
        meter.handle_datagram(&round_trip(&datagram), now);
        while let Some(answer) = meter.poll_transmit() {
            if eebus::model::to_json(&answer)
                .expect("encode")
                .contains("\"errorNumber\":3")
            {
                refusals += 1;
            }
            guard.handle_datagram(&answer, now);
        }
        let _ = events(&mut meter);
        let _ = events(&mut guard);
    }

    assert!(
        refusals >= 8,
        "the list grew past its cap: {refusals} refusals"
    );

    let stored = meter
        .device()
        .resolve(&target)
        .unwrap()
        .data(&Function::MeasurementListData)
        .expect("the list");
    let CmdData::MeasurementListData(list) = stored else {
        panic!("expected the measurement list");
    };
    assert_eq!(
        list.measurement_data.as_ref().unwrap().len(),
        eebus::spine::MAX_LIST_ENTRIES,
        "the cap is the cap"
    );
}

/// A sub-meter whose measurement list a bound peer may write.
fn sub_meter_writeable() -> Engine {
    let mut device =
        LocalDevice::new("i:67890", "SubMeter-2", DeviceType::ElectricitySupplySystem).unwrap();
    let meter = LocalEntity::new([1], EntityType::SubMeterElectricity).with_feature(
        LocalFeature::new(1, FeatureType::Measurement, eebus::model::Role::Server)
            .with_function(Function::MeasurementListData, Operations::read_write()),
    );
    device.add_entity(meter).unwrap();
    Engine::new(device)
}

// ---- Restricted Function Exchange on a write --------------------------------------

/// LPC UC TS §3.4.1.4: one command that deletes a limit's `endTime` and writes its new
/// value, and both halves happen.
///
/// A write command may carry several filters (SPINE §5.3.4.2), and this is the shape the
/// use case is built on: the delete withdraws the duration, the partial update supplies
/// the value, and the Controllable System never sees the limit without one or the other.
/// Reading the command as "a delete" and stopping there removes the limit outright — a
/// curtailment lifted rather than made open-ended, which under §14a EnWG is the failure
/// that matters.
#[test]
fn lpc_3_4_1_4_a_delete_of_one_element_and_a_write_in_one_command() {
    use eebus::model::{
        Filter, FilterElements, FilterSelectors, LoadControlLimitDataElements,
        LoadControlLimitListDataSelectors, TimePeriod, TimePeriodElements,
    };

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let target = pump_device.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);
    guard.request_binding(&source, &target, now);
    pump(&mut guard, &mut pump_device, now);

    // A limit that runs until eleven o'clock.
    let stored = CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(1)),
            is_limit_active: Some(true),
            value: ScaledNumber::from_f64(4_200.0, 0),
            time_period: Some(TimePeriod {
                end_time: Some("2026-08-30T11:00:00Z".into()),
                ..Default::default()
            }),
            ..Default::default()
        }]),
    });
    pump_device
        .device_mut()
        .resolve_mut(&target)
        .expect("the LoadControl feature")
        .set_data(stored)
        .expect("publish the limit");

    // Withdraw the end time, and lower the limit, in one command.
    let delete = Filter::delete()
        .select(FilterSelectors::LoadControlLimitListDataSelectors(
            LoadControlLimitListDataSelectors {
                limit_id: Some(LoadControlLimitId(1)),
            },
        ))
        .covering(FilterElements::LoadControlLimitDataElements(
            LoadControlLimitDataElements {
                time_period: Some(TimePeriodElements {
                    end_time: Some(eebus::codec::ElementTag),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));
    let cmd = eebus::model::Cmd::with_data(limit(3_000.0))
        .with_filter(delete)
        .with_filter(Filter::partial());
    let counter = MsgCounter(4_242);
    let datagram = Datagram {
        header: Some(write_header(&source, &target, counter)),
        payload: Some(Payload {
            cmd: Some(vec![cmd]),
        }),
    };

    assert!(pump_device.handle_datagram(&round_trip(&datagram), now));

    let Some(CmdData::LoadControlLimitListData(list)) = pump_device
        .device()
        .resolve(&target)
        .and_then(|f| f.data(&Function::LoadControlLimitListData))
    else {
        panic!("the limit is gone entirely");
    };
    let entries = list.load_control_limit_data.as_ref().expect("entries");
    assert_eq!(entries.len(), 1, "the entry survived the delete");
    let entry = &entries[0];
    assert_eq!(entry.limit_id, Some(LoadControlLimitId(1)), "identity kept");
    assert_eq!(
        entry.value.as_ref().and_then(ScaledNumber::to_f64),
        Some(3_000.0),
        "the partial update in the same command was applied"
    );
    assert_eq!(entry.is_limit_active, Some(true), "still active");
    assert!(
        entry
            .time_period
            .as_ref()
            .is_none_or(|p| p.end_time.is_none()),
        "the end time was withdrawn"
    );

    let answered = pump_device.poll_transmit().expect("an acknowledgement");
    let json = eebus::model::to_json(&answered).expect("encode");
    assert!(
        json.contains("\"errorNumber\":0"),
        "the command was accepted: {json}"
    );
}

/// A `write` header addressed from `source` to `destination`.
fn write_header(
    source: &FeatureAddress,
    destination: &FeatureAddress,
    counter: MsgCounter,
) -> eebus::model::Header {
    eebus::model::Header {
        specification_version: Some("1.3.0".into()),
        address_source: Some(source.clone()),
        address_destination: Some(destination.clone()),
        msg_counter: Some(counter),
        cmd_classifier: Some(CmdClassifier::Write),
        ack_request: Some(true),
        ..Default::default()
    }
}

/// A write the application has not decided is a deadline the caller can wait on.
///
/// `handle_timeout` abandons an undecided write once §5.2.5's maximum response delay has
/// passed, but a caller only calls it when `poll_timeout` says to. A device that merely
/// *serves* writes has no request of its own outstanding, so leaving the deferred writes
/// out of the answer reported "nothing to wait for" — after which nothing expired, and
/// the queue `MAX_DEFERRED_WRITES` bounds filled up and stayed full.
#[test]
fn an_undecided_write_is_a_deadline_the_caller_is_told_about() {
    let mut now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = deciding_heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);
    assert_eq!(
        pump_device.poll_timeout(),
        None,
        "a device that only serves has nothing outstanding of its own"
    );

    guard.write(&target, &source, limit(3_000.0), true, now);
    let datagram = guard.poll_transmit().expect("the write");
    pump_device.handle_datagram(&round_trip(&datagram), now);
    assert!(
        events(&mut pump_device)
            .iter()
            .any(|e| matches!(e, SpineEvent::WriteRequested(_))),
        "the write was put to the application"
    );

    let deadline = pump_device
        .poll_timeout()
        .expect("the undecided write is a deadline");

    // Waiting on that deadline — which is all a `Hub`-shaped loop does — is enough.
    now = deadline;
    pump_device.handle_timeout(now);
    assert!(
        events(&mut pump_device)
            .iter()
            .any(|e| matches!(e, SpineEvent::WriteAbandoned { .. })),
        "the write was never abandoned"
    );
    assert_eq!(pump_device.poll_timeout(), None, "and nothing is left over");
}

/// A peer that goes away takes its undecided writes with it.
///
/// The answer had nowhere to go the moment the connection did, so holding the slot spends
/// one of `MAX_DEFERRED_WRITES` on a peer that is gone. The application is told rather
/// than left holding a token that will never resolve.
#[test]
fn a_disconnected_peers_undecided_writes_are_released() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = deciding_heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    guard.write(&target, &source, limit(3_000.0), true, now);
    let datagram = guard.poll_transmit().expect("the write");
    pump_device.handle_datagram(&round_trip(&datagram), now);
    let _ = events(&mut pump_device);

    pump_device.remove_peer(guard.device().address());

    assert!(
        events(&mut pump_device)
            .iter()
            .any(|e| matches!(e, SpineEvent::WriteAbandoned { .. })),
        "the application was not told the decision is no longer wanted"
    );
    assert_eq!(pump_device.poll_timeout(), None, "and the slot is free");
    let _ = source;
}

/// §7.1.3: NodeManagement's own data is computed, and a subscriber to it can be notified.
///
/// A peer may subscribe to NodeManagement to hear about a change to the entity list
/// rather than polling for it (§7.4.2). The subscription was granted and the notification
/// could never be built: `notify` read only *stored* data, and NodeManagement stores
/// none of its four functions.
#[test]
fn a_subscriber_to_node_management_is_notified_of_the_computed_data() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();

    let pump_nm = node_management(pump_device.device().address());
    let guard_nm = node_management(guard.device().address());
    guard.request_subscription(&guard_nm, &pump_nm, now);
    pump(&mut guard, &mut pump_device, now);
    assert!(
        pump_device
            .relations()
            .subscriptions()
            .iter()
            .any(|s| s.server.feature == pump_nm.feature),
        "the subscription was granted"
    );
    let _ = events(&mut guard);

    pump_device.notify(
        &pump_nm,
        &Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    let notification = pump_device
        .poll_transmit()
        .expect("a notification for the subscriber");
    guard.handle_datagram(&round_trip(&notification), now);

    assert!(
        events(&mut guard).iter().any(|e| matches!(
            e,
            SpineEvent::DataNotified {
                data: CmdData::NodeManagementDetailedDiscoveryData(_),
                ..
            }
        )),
        "the discovery data never reached the subscriber"
    );
}

/// A result from one peer does not answer a request sent to another.
///
/// `msgCounter` is allocated per engine, so the same number means different things to
/// different peers. Matching a response on the counter alone lets any device on the LAN
/// claim an answer that belongs to somebody else's conversation — and under §14a EnWG the
/// counter and the answer that names it *are* the record that a limit was applied.
#[test]
fn a_result_from_the_wrong_peer_does_not_answer_the_request() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let mut meter = sub_meter();

    // Two peers, so the guard knows both device addresses.
    pump(&mut guard, &mut pump_device, now);
    let pump_nm = node_management(pump_device.device().address());
    let meter_nm = node_management(meter.device().address());
    let guard_nm = node_management(guard.device().address());
    guard.discover(pump_device.device().address(), now);
    pump(&mut guard, &mut pump_device, now);
    guard.discover(meter.device().address(), now);
    pump(&mut guard, &mut meter, now);
    let _ = events(&mut guard);

    // A read addressed to the heat pump, left unanswered.
    let counter = guard.read(&pump_nm, &guard_nm, Function::LoadControlLimitListData, now);
    let _ = guard.poll_transmit().expect("the read goes out");

    // The sub-meter answers it instead.
    let impostor = Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(meter_nm.clone()),
            address_destination: Some(guard_nm.clone()),
            msg_counter: Some(MsgCounter(9_001)),
            msg_counter_reference: Some(counter),
            cmd_classifier: Some(CmdClassifier::Result),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![eebus::model::Cmd::with_data(CmdData::ResultData(
                eebus::model::ResultData {
                    error_number: Some(ErrorNumber::None),
                    description: None,
                },
            ))]),
        }),
    };
    guard.handle_datagram(&round_trip(&impostor), now);

    assert!(
        !events(&mut guard)
            .iter()
            .any(|e| matches!(e, SpineEvent::ResultReceived { .. })),
        "another peer's result was filed against this request"
    );

    // And the request is still outstanding, so it times out honestly — once the whole of
    // §2.6.2's escalation path has been walked.
    guard.poll_timeout().expect("the read is still pending");
    assert!(
        exhaust_retries(&mut guard).iter().any(
            |e| matches!(e, SpineEvent::RequestTimedOut { request, .. } if *request == counter)
        ),
        "the unanswered read was never reported"
    );
    let _ = pump_nm;
}

// ---- what a client is told a notification means -----------------------------------

/// A partial notification is merged before the application sees it.
///
/// SPINE IG §3.2.2 asks a client to subscribe rather than poll, and a server is free to
/// notify a *partial* update — the specification's own `RFE_N-*` examples do. An omitted
/// element then means *unchanged* (§3.3), so a measurement notified as a bare `number`
/// with its `scale` left out is off by whatever the stored scale was: 30 W where 3 kW was
/// meant. That is the write path's most consequential rule, pointed the other way, and it
/// is why the event carries `resolved` as well as `data`.
#[test]
fn a_partial_notification_is_merged_into_what_the_peer_sent_before() {
    use eebus::model::{
        Filter, MeasurementData, MeasurementId, MeasurementListData, Number, Scale,
    };

    let now = Duration::ZERO;
    let mut manager = control_box();
    let meter_device = eebus::spine::device_address("i:67890", "SubMeter-1").expect("an address");
    let meter = eebus::spine::feature_address(&meter_device, &[1], 1);
    let client = manager.device().address_of(&[1], 1);

    let reading = |number: i64, scale: Option<i16>| {
        CmdData::MeasurementListData(MeasurementListData {
            measurement_data: Some(vec![MeasurementData {
                measurement_id: Some(MeasurementId(1)),
                value: Some(ScaledNumber {
                    number: Some(Number(number)),
                    scale: scale.map(Scale),
                }),
                ..Default::default()
            }]),
        })
    };
    let notify = |data: CmdData, counter: u64, partial: bool| {
        let mut cmd = eebus::model::Cmd::with_data(data);
        if partial {
            cmd = cmd.with_filter(Filter::partial());
        }
        Datagram {
            header: Some(eebus::model::Header {
                specification_version: Some("1.3.0".into()),
                address_source: Some(meter.clone()),
                address_destination: Some(client.clone()),
                msg_counter: Some(MsgCounter(counter)),
                cmd_classifier: Some(CmdClassifier::Notify),
                ..Default::default()
            }),
            payload: Some(Payload {
                cmd: Some(vec![cmd]),
            }),
        }
    };

    // 3 kW, in full: 3 × 10³.
    manager.handle_datagram(&round_trip(&notify(reading(3, Some(3)), 1, false)), now);
    let _ = events(&mut manager);

    // The next reading carries only the mantissa, which is what a partial update is for.
    manager.handle_datagram(&round_trip(&notify(reading(4, None), 2, true)), now);

    let (data, resolved) = events(&mut manager)
        .into_iter()
        .find_map(|e| match e {
            SpineEvent::DataNotified { data, resolved, .. } => Some((data, resolved)),
            _ => None,
        })
        .expect("the notification");

    let watts = |data: &CmdData| match data {
        CmdData::MeasurementListData(list) => list.measurement_data.as_ref().unwrap()[0]
            .value
            .as_ref()
            .and_then(ScaledNumber::to_f64),
        _ => None,
    };
    assert_eq!(watts(&data), Some(4.0), "the fragment alone says 4 W");
    assert_eq!(
        watts(&resolved),
        Some(4_000.0),
        "and it means 4 kW, because the scale it omitted is unchanged"
    );

    // And the engine will say so again without the application having kept the event.
    assert_eq!(
        manager
            .remote_data(&meter, &Function::MeasurementListData)
            .and_then(watts),
        Some(4_000.0)
    );
}

/// A `delete` in a notification removes what it addresses from the merged state.
#[test]
fn a_notified_delete_narrows_the_merged_state() {
    use eebus::model::{
        Filter, FilterElements, FilterSelectors, LoadControlLimitDataElements,
        LoadControlLimitListDataSelectors, TimePeriod, TimePeriodElements,
    };

    let now = Duration::ZERO;
    let mut manager = control_box();
    let pump_device = eebus::spine::device_address("i:67890", "HeatPump-1").expect("an address");
    let pump = eebus::spine::feature_address(&pump_device, &[1], 1);
    let client = manager.device().address_of(&[1], 1);

    let send = |cmd: eebus::model::Cmd, counter: u64| Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(pump.clone()),
            address_destination: Some(client.clone()),
            msg_counter: Some(MsgCounter(counter)),
            cmd_classifier: Some(CmdClassifier::Notify),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![cmd]),
        }),
    };

    let full = CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(1)),
            is_limit_active: Some(true),
            value: ScaledNumber::from_f64(4_200.0, 0),
            time_period: Some(TimePeriod {
                end_time: Some("PT2H".into()),
                ..Default::default()
            }),
            ..Default::default()
        }]),
    });
    manager.handle_datagram(
        &round_trip(&send(eebus::model::Cmd::with_data(full), 1)),
        now,
    );
    let _ = events(&mut manager);

    let withdraw = eebus::model::Cmd::with_data(CmdData::LoadControlLimitListData(
        LoadControlLimitListData::default(),
    ))
    .with_filter(
        Filter::delete()
            .select(FilterSelectors::LoadControlLimitListDataSelectors(
                LoadControlLimitListDataSelectors {
                    limit_id: Some(LoadControlLimitId(1)),
                },
            ))
            .covering(FilterElements::LoadControlLimitDataElements(
                LoadControlLimitDataElements {
                    time_period: Some(TimePeriodElements {
                        end_time: Some(eebus::codec::ElementTag),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
    );
    manager.handle_datagram(&round_trip(&send(withdraw, 2)), now);
    let _ = events(&mut manager);

    let Some(CmdData::LoadControlLimitListData(list)) =
        manager.remote_data(&pump, &Function::LoadControlLimitListData)
    else {
        panic!("the limit is gone entirely");
    };
    let entry = &list.load_control_limit_data.as_ref().expect("entries")[0];
    assert_eq!(entry.is_limit_active, Some(true), "still limited");
    assert_eq!(
        entry.value.as_ref().and_then(ScaledNumber::to_f64),
        Some(4_200.0),
        "at the same value"
    );
    assert!(
        entry
            .time_period
            .as_ref()
            .is_none_or(|p| p.end_time.is_none()),
        "and now without an end"
    );
}

/// A partial detailed-discovery notification does not erase what it does not mention.
///
/// §7.1.5 has a peer re-send its discovery document when its entities or features change,
/// and nothing stops that re-send being partial — the specification gives the function
/// selectors precisely so that it can be. Applied as though it were the whole document, a
/// notification carrying only `featureInformation` sets the device type, the entity list
/// and the SPINE version list to nothing: the peer is still connected and this device now
/// believes it has no entities.
#[test]
fn a_partial_discovery_notification_keeps_what_it_does_not_mention() {
    use eebus::model::{
        Filter, NodeManagementDetailedDiscoveryData,
        NodeManagementDetailedDiscoveryFeatureInformation,
        NodeManagementDetailedDiscoveryFeatureInformationDescription,
        NodeManagementDetailedDiscoveryFeatureInformationDescriptionFeatureAddress,
    };

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let pump_address = pump_device.device().address().clone();

    // The whole document first, which is how a connection opens.
    guard.discover(&pump_address, now);
    pump(&mut guard, &mut pump_device, now);
    let before = guard.peer(&pump_address).expect("the peer").clone();
    assert_eq!(before.entities.len(), 2, "entity 0 and the appliance");
    assert!(before.device_type.is_some());
    assert!(!before.spine_versions.is_empty());
    let _ = events(&mut guard);

    // Then a partial notification that mentions one feature and nothing else.
    let fragment =
        CmdData::NodeManagementDetailedDiscoveryData(NodeManagementDetailedDiscoveryData {
            feature_information: Some(vec![NodeManagementDetailedDiscoveryFeatureInformation {
                description: Some(NodeManagementDetailedDiscoveryFeatureInformationDescription {
                    feature_address: Some(
                        NodeManagementDetailedDiscoveryFeatureInformationDescriptionFeatureAddress {
                            entity: Some(vec![eebus::model::AddressEntity(1)]),
                            feature: Some(eebus::model::AddressFeature(9)),
                        },
                    ),
                    feature_type: Some(FeatureType::Measurement),
                    role: Some(eebus::model::Role::Server),
                    ..Default::default()
                }),
            }]),
            ..Default::default()
        });
    let notification = Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(node_management(&pump_address)),
            address_destination: Some(node_management(guard.device().address())),
            msg_counter: Some(MsgCounter(9_100)),
            cmd_classifier: Some(CmdClassifier::Notify),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![
                eebus::model::Cmd::with_data(fragment).with_filter(Filter::partial()),
            ]),
        }),
    };
    guard.handle_datagram(&round_trip(&notification), now);

    let after = guard.peer(&pump_address).expect("the peer still");
    assert_eq!(
        after.device_type, before.device_type,
        "the device type was not mentioned and must survive"
    );
    assert_eq!(
        after.spine_versions, before.spine_versions,
        "nor was the version list"
    );
    assert_eq!(
        after.entities.len(),
        2,
        "and the entity list is still the peer's, not the fragment's"
    );
    assert!(
        after.entity(&[1]).is_some_and(|e| e
            .feature(&FeatureType::Measurement, eebus::model::Role::Server)
            .is_some()),
        "while the feature the fragment did carry arrived"
    );
}

/// A feature that announced whole-function writes only does not serve a delete.
///
/// `possibleOperations` carries one `partial` flag for the whole of §5.3.4, so a feature
/// declaring `write` without it is saying it exchanges whole functions. Serving a delete
/// on it anyway would be doing something never announced, so the answer is `errorNumber` 8.
#[test]
fn a_delete_on_a_whole_function_only_feature_is_refused() {
    use eebus::model::Filter;

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut device =
        LocalDevice::new("i:67890", "Plain-1", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance).with_feature(
                LocalFeature::new(1, FeatureType::LoadControl, eebus::model::Role::Server)
                    .with_function(
                        Function::LoadControlLimitListData,
                        Operations::read_write_full(),
                    ),
            ),
        )
        .unwrap();
    let mut plain = Engine::new(device);
    let target = plain.device().address_of(&[1], 1);
    let source = guard.device().address_of(&[1], 1);
    guard.request_binding(&source, &target, now);
    pump(&mut guard, &mut plain, now);

    let cmd = eebus::model::Cmd::with_data(limit(3_000.0)).with_filter(Filter::delete());
    let datagram = Datagram {
        header: Some(write_header(&source, &target, MsgCounter(7_007))),
        payload: Some(Payload {
            cmd: Some(vec![cmd]),
        }),
    };
    plain.handle_datagram(&round_trip(&datagram), now);

    let answer = eebus::model::to_json(&plain.poll_transmit().expect("an answer")).expect("encode");
    assert!(
        answer.contains("\"errorNumber\":8"),
        "expected `restricted exchange not supported`, saw {answer}"
    );

    // And a full write on the same feature is still served, so the refusal is about the
    // restricted exchange and not about the feature.
    let full = Datagram {
        header: Some(write_header(&source, &target, MsgCounter(7_008))),
        payload: Some(Payload {
            cmd: Some(vec![eebus::model::Cmd::with_data(limit(3_000.0))]),
        }),
    };
    plain.handle_datagram(&round_trip(&full), now);
    let answer = eebus::model::to_json(&plain.poll_transmit().expect("an answer")).expect("encode");
    assert!(
        answer.contains("\"errorNumber\":0"),
        "a full write must still work: {answer}"
    );
}

// ---- how long a peer is given to answer -------------------------------------------

/// §5.2.5.3: a feature that announces a longer `maxResponseDelay` is given it.
///
/// The default is ten seconds, and a client that assumes it reports a conformant peer as
/// unresponsive. The implementation guide §2.6.1 separates a timeout from a refusal
/// precisely because §2.6.2's staggered retry follows the first and not the second — so
/// guessing does not merely mislabel the peer, it retries against one that is answering as
/// fast as it said it would.
#[test]
fn a_feature_that_announced_a_longer_delay_is_given_it() {
    let now = Duration::ZERO;
    let mut guard = control_box();

    // A heat pump whose LoadControl says it may take a minute — an appliance that has to
    // ask a compressor controller before it can answer.
    let mut device =
        LocalDevice::new("i:67890", "SlowPump-1", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance).with_feature(
                LocalFeature::new(1, FeatureType::LoadControl, eebus::model::Role::Server)
                    .with_function(Function::LoadControlLimitListData, Operations::read_write())
                    .with_deferred_writes()
                    .with_max_response_delay(Duration::from_secs(60)),
            ),
        )
        .unwrap();
    let mut slow = Engine::new(device);
    let pump_address = slow.device().address().clone();

    guard.discover(&pump_address, now);
    pump(&mut guard, &mut slow, now);
    let _ = events(&mut guard);

    // The guard read it off discovery.
    let target = eebus::spine::feature_address(&pump_address, &[1], 1);
    let remote = guard.peer(&pump_address).expect("the peer");
    assert_eq!(
        remote
            .feature_at(&target)
            .and_then(|f| f.max_response_delay),
        Some(Duration::from_secs(60)),
        "the announcement did not survive discovery"
    );

    // So a request to it is not called timed out after the default ten seconds.
    let source = guard.device().address_of(&[1], 1);
    let counter = guard.read(&target, &source, Function::LoadControlLimitListData, now);
    let _ = guard.poll_transmit();
    guard.handle_timeout(now + Duration::from_secs(30));
    assert!(
        !events(&mut guard)
            .iter()
            .any(|e| matches!(e, SpineEvent::RequestTimedOut { .. })),
        "the peer was called unresponsive while it was still within its own deadline"
    );

    // Past it, the ladder starts — and each retry is given the peer's own delay again,
    // which is why walking it takes the announced sixty seconds three more times.
    guard.handle_timeout(now + Duration::from_secs(61));
    assert!(
        exhaust_retries(&mut guard).iter().any(
            |e| matches!(e, SpineEvent::RequestTimedOut { request, .. } if *request == counter)
        ),
        "and past it, the timeout still fires"
    );
}

/// The same figure holds a deferred write open: the peer waits, so the engine does too.
///
/// A write the application has not decided is abandoned once the peer has stopped waiting.
/// How long that is, is what the feature announced — so a Controllable System that said it
/// may take a minute is not abandoned after ten seconds, which would leave the Energy Guard
/// with no answer at all and, under §14a EnWG, no record that the limit was ever decided.
#[test]
fn a_slow_feature_keeps_its_undecided_writes_as_long_as_it_announced() {
    let now = Duration::ZERO;

    let deciding = |delay: Option<Duration>| {
        let mut device =
            LocalDevice::new("i:67890", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
        let mut feature =
            LocalFeature::new(1, FeatureType::LoadControl, eebus::model::Role::Server)
                .with_function(Function::LoadControlLimitListData, Operations::read_write())
                .with_deferred_writes();
        if let Some(delay) = delay {
            feature = feature.with_max_response_delay(delay);
        }
        device
            .add_entity(LocalEntity::new([1], EntityType::HeatPumpAppliance).with_feature(feature))
            .unwrap();
        Engine::new(device)
    };

    for (announced, expected) in [
        (None, Duration::from_secs(10)),
        (Some(Duration::from_secs(60)), Duration::from_secs(60)),
    ] {
        let mut guard = control_box();
        let mut pump_device = deciding(announced);
        let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

        guard.write(&target, &source, limit(3_000.0), true, now);
        let datagram = guard.poll_transmit().expect("the write");
        pump_device.handle_datagram(&round_trip(&datagram), now);
        assert!(
            events(&mut pump_device)
                .iter()
                .any(|e| matches!(e, SpineEvent::WriteRequested(_))),
            "the write was put to the application"
        );
        assert_eq!(
            pump_device.poll_timeout(),
            Some(now + expected),
            "announced {announced:?}"
        );
    }
}

/// A binding or subscription call names its client in the payload, and the client has to
/// be the peer that sent it.
///
/// SHIP authenticated the sender; the payload is what the sender says. A paired peer that
/// could name another device's client address would be able to release that device's
/// binding — the one thing standing between an Energy Guard's limit and a second energy
/// manager — or grant itself a relation in the other's name. Neither is a right §7.3 gives
/// a binding's client over anybody else.
#[test]
fn a_peer_cannot_act_on_a_relation_in_another_peers_name() {
    use eebus::model::{
        NodeManagementBindingDeleteCall, NodeManagementBindingDeleteCallBindingDelete,
        NodeManagementSubscriptionRequestCall,
        NodeManagementSubscriptionRequestCallSubscriptionRequest,
    };

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let mut meter = sub_meter();
    let (target, guard_client) = bound_pair(&mut guard, &mut pump_device, now);
    let meter_nm = node_management(meter.device().address());
    let pump_nm = node_management(pump_device.device().address());

    // The meter tries to release the guard's binding.
    let release = Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(meter_nm.clone()),
            address_destination: Some(pump_nm.clone()),
            msg_counter: Some(MsgCounter(50)),
            cmd_classifier: Some(CmdClassifier::Call),
            ack_request: Some(true),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![eebus::model::Cmd::with_data(
                CmdData::NodeManagementBindingDeleteCall(NodeManagementBindingDeleteCall {
                    binding_delete: Some(NodeManagementBindingDeleteCallBindingDelete {
                        client_address: Some(guard_client.clone()),
                        server_address: Some(target.clone()),
                        ..Default::default()
                    }),
                }),
            )]),
        }),
    };
    pump_device.handle_datagram(&round_trip(&release), now);
    assert!(
        pump_device.relations().is_bound(&guard_client, &target),
        "the guard's binding is still held"
    );
    let answer = pump_device.poll_transmit().expect("a result");
    let error = match answer
        .payload
        .and_then(|p| p.cmd)
        .and_then(|c| c.into_iter().next())
    {
        Some(eebus::model::Cmd {
            data: Some(CmdData::ResultData(result)),
            ..
        }) => result.error_number,
        other => panic!("expected a result, saw {other:?}"),
    };
    assert_eq!(error, Some(ErrorNumber::CommandRejected));

    // And it cannot subscribe in the guard's name either; from its own, it can.
    let subscribe = |client: FeatureAddress, counter: u64| Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(meter_nm.clone()),
            address_destination: Some(pump_nm.clone()),
            msg_counter: Some(MsgCounter(counter)),
            cmd_classifier: Some(CmdClassifier::Call),
            ack_request: Some(true),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![eebus::model::Cmd::with_data(
                CmdData::NodeManagementSubscriptionRequestCall(
                    NodeManagementSubscriptionRequestCall {
                        subscription_request: Some(
                            NodeManagementSubscriptionRequestCallSubscriptionRequest {
                                client_address: Some(client),
                                server_address: Some(target.clone()),
                                server_feature_type: None,
                            },
                        ),
                    },
                ),
            )]),
        }),
    };
    pump_device.handle_datagram(&round_trip(&subscribe(guard_client.clone(), 51)), now);
    let _ = pump_device.poll_transmit();
    assert_eq!(
        pump_device.relations().subscriptions().len(),
        0,
        "nothing was granted in the guard's name"
    );

    // A client address without a device part is completed from the header, which is how
    // `spine-go` phrases it.
    let own = FeatureAddress {
        device: None,
        ..meter.device().address_of(&[1], 1)
    };
    pump_device.handle_datagram(&round_trip(&subscribe(own, 52)), now);
    let _ = pump_device.poll_transmit();
    let granted = pump_device.relations().subscriptions();
    assert_eq!(granted.len(), 1);
    assert_eq!(
        granted[0].client.device.as_ref(),
        Some(meter.device().address()),
        "filed under the peer that asked"
    );
    let _ = events(&mut meter);
}

/// A write that asks for nothing is not acknowledged as though it had.
///
/// Answering a `write` with `ackRequest` and no command with `errorNumber` 0 would be an
/// acknowledgement, under §14a EnWG, of a limit that was never sent.
#[test]
fn an_empty_write_is_not_acknowledged_as_a_success() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    let empty = Datagram {
        header: Some(write_header(&source, &target, MsgCounter(60))),
        payload: Some(Payload { cmd: Some(vec![]) }),
    };
    pump_device.handle_datagram(&round_trip(&empty), now);
    let answer = pump_device.poll_transmit().expect("a result");
    let error = match answer
        .payload
        .and_then(|p| p.cmd)
        .and_then(|c| c.into_iter().next())
    {
        Some(eebus::model::Cmd {
            data: Some(CmdData::ResultData(result)),
            ..
        }) => result.error_number,
        other => panic!("expected a result, saw {other:?}"),
    };
    assert_eq!(error, Some(ErrorNumber::General));
}

/// A payload carrying two commands is refused whole, not executed in part.
///
/// SPINE §5.3.2: "each instance of a payload element SHALL contain exactly one cmd
/// instance". The XML Schema permits more, so a peer can send them, and a single
/// `result` cannot report two outcomes — a peer told "applied" about a pair of writes of
/// which one failed has been told something untrue. Under §14a that is the difference
/// between evidence and a guess, so the whole datagram is answered `errorNumber` 1 and
/// neither command is applied.
#[test]
fn a_payload_with_two_commands_is_refused_rather_than_half_applied() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    let limit = |watts: f64| eebus::model::Cmd {
        data: Some(CmdData::LoadControlLimitListData(
            LoadControlLimitListData {
                load_control_limit_data: Some(vec![LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(1)),
                    is_limit_active: Some(true),
                    value: ScaledNumber::from_f64(watts, 0),
                    ..Default::default()
                }]),
            },
        )),
        ..Default::default()
    };
    let two = Datagram {
        header: Some(write_header(&source, &target, MsgCounter(61))),
        payload: Some(Payload {
            cmd: Some(vec![limit(4200.0), limit(11000.0)]),
        }),
    };
    pump_device.handle_datagram(&round_trip(&two), now);

    let answer = pump_device.poll_transmit().expect("a result");
    let error = match answer
        .payload
        .and_then(|p| p.cmd)
        .and_then(|c| c.into_iter().next())
    {
        Some(eebus::model::Cmd {
            data: Some(CmdData::ResultData(result)),
            ..
        }) => result.error_number,
        other => panic!("expected a result, saw {other:?}"),
    };
    assert_eq!(error, Some(ErrorNumber::General));
    assert!(
        events(&mut pump_device)
            .iter()
            .all(|event| !matches!(event, SpineEvent::WriteRequested(_))),
        "neither command reached the application"
    );
}

/// Discovery is filed under the address the header carries — the one SHIP authenticated
/// and the one every reply goes back to — not under whatever the payload claims.
#[test]
fn discovery_is_filed_under_the_header_address_not_the_payloads() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let guard_nm = node_management(guard.device().address());
    let pump_nm = node_management(pump_device.device().address());
    guard.read(
        &pump_nm,
        &guard_nm,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    let read = guard.poll_transmit().expect("the read");
    pump_device.handle_datagram(&round_trip(&read), now);
    let mut reply = pump_device.poll_transmit().expect("the reply");

    // The payload names somebody else.
    let impostor = eebus::spine::device_address("i:99999", "Impostor").unwrap();
    if let Some(eebus::model::Cmd {
        data: Some(CmdData::NodeManagementDetailedDiscoveryData(discovery)),
        ..
    }) = reply
        .payload
        .as_mut()
        .and_then(|p| p.cmd.as_mut())
        .and_then(|c| c.first_mut())
    {
        discovery
            .device_information
            .as_mut()
            .and_then(|d| d.description.as_mut())
            .and_then(|d| d.device_address.as_mut())
            .expect("the address is there")
            .device = Some(impostor.clone());
    }
    guard.handle_datagram(&round_trip(&reply), now);

    assert!(
        guard
            .peer(pump_device.device().address())
            .is_some_and(|p| !p.entities.is_empty()),
        "filed under the sender"
    );
    assert!(
        guard.peer(&impostor).is_none(),
        "and nothing was filed under the name in the payload"
    );
}

// ---- §7.1.5, changes during runtime -------------------------------------------------

/// An entity that goes away is observable, and only from the device that removes it.
///
/// SPINE §7.1.5 rule 4: the removal is a **notify** carrying
/// `entityInformation.description.lastStateChange = "removed"` and no `featureInformation`
/// at all. There is no other way for a peer to learn it — a discovery document merges, so
/// a shorter re-send says nothing about what went — which is what makes an *arrival*
/// visible everywhere and a *departure* visible only here. EVCC scenario 8, the car that
/// drove away, is this message.
#[test]
fn an_entity_that_is_removed_is_announced_and_disappears_from_the_peer() {
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    // The compressor a heat pump can decommission, inside the appliance that holds it.
    pump_station
        .device_mut()
        .add_entity(
            LocalEntity::new([1, 1], EntityType::Compressor).with_feature(LocalFeature::new(
                1,
                FeatureType::Measurement,
                eebus::model::Role::Server,
            )),
        )
        .unwrap();

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    manager.read(
        &theirs,
        &ours,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    // The manager subscribes to NodeManagement, which is what §7.1.5's notify goes to.
    manager.request_subscription(&ours, &theirs, now);
    pump(&mut manager, &mut pump_station, now);
    let _ = events(&mut manager);

    let device = pump_station.device().address().clone();
    let remote = manager.peer(&device).expect("the heat pump");
    assert!(
        remote.entity(&[1, 1]).is_some(),
        "the compressor was discovered"
    );
    assert!(remote.entity(&[1]).is_some(), "and so was its parent");

    // It is decommissioned.
    let gone = pump_station
        .remove_entity(&[1, 1], now)
        .expect("an entity that is there");
    assert_eq!(gone.len(), 1);
    pump(&mut pump_station, &mut manager, now);

    let remote = manager.peer(&device).expect("the heat pump");
    assert!(
        remote.entity(&[1, 1]).is_none(),
        "the peer heard the departure"
    );
    assert!(
        remote.entity(&[1]).is_some(),
        "and kept everything the message did not mention — rule 3 leaves it out"
    );
    assert!(
        remote
            .entity(&[1])
            .and_then(|e| e.feature(&FeatureType::LoadControl, eebus::model::Role::Server))
            .is_some(),
        "the appliance's own features are untouched"
    );
    assert!(
        events(&mut manager)
            .iter()
            .any(|e| matches!(e, SpineEvent::DiscoveryUpdated { .. })),
        "and the application was told the tree moved"
    );

    // And the merged document a consumer can ask for reflects it too, rather than the
    // fragment the notification carried.
    let held = manager
        .remote_data(&theirs, &Function::NodeManagementDetailedDiscoveryData)
        .expect("the merged discovery document");
    let CmdData::NodeManagementDetailedDiscoveryData(document) = held else {
        panic!("expected the discovery function");
    };
    let addressed: Vec<Vec<u32>> = document
        .entity_information
        .iter()
        .flatten()
        .filter_map(|entry| entry.description.as_ref())
        .filter_map(|d| d.entity_address.as_ref())
        .filter_map(|a| a.entity.as_ref())
        .map(|entity| entity.iter().map(|e| e.get()).collect())
        .collect();
    assert_eq!(
        addressed,
        vec![vec![0u32], vec![1]],
        "the compressor is gone from the document, and the rest of the tree is not"
    );
}

/// A charging point's second car sits at the address the first one had. It must not inherit
/// the first one's readings or relations, and what it did not remove must stay.
#[test]
fn an_entity_a_peer_removes_takes_its_data_and_relations_with_it() {
    // 029-audit-hardening/SR-031
    use eebus::model::{MeasurementData, MeasurementId, MeasurementListData};

    let now = Duration::ZERO;
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let meter = LocalFeature::new(1, FeatureType::Measurement, eebus::model::Role::Server)
        .with_function(Function::MeasurementListData, Operations::read());
    pump_station
        .device_mut()
        .add_entity(LocalEntity::new([1, 1], EntityType::Compressor).with_feature(meter))
        .unwrap();
    let device = pump_station.device().address().clone();
    let reading = feature_address(&device, &[1, 1], 1);
    pump_station
        .device_mut()
        .resolve_mut(&reading)
        .unwrap()
        .set_data(CmdData::MeasurementListData(MeasurementListData {
            measurement_data: Some(vec![MeasurementData {
                measurement_id: Some(MeasurementId(1)),
                value: Some(ScaledNumber::new(700, 0)),
                ..Default::default()
            }]),
        }))
        .unwrap();

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    manager.read(
        &theirs,
        &ours,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    manager.request_subscription(&ours, &theirs, now);
    pump(&mut manager, &mut pump_station, now);

    let limit = feature_address(&device, &[1], 1);
    let client = feature_address(&manager.device().address().clone(), &[1], 1);
    manager.request_subscription(&client, &reading, now);
    manager.request_subscription(&client, &limit, now);
    manager.read(&reading, &client, Function::MeasurementListData, now);
    pump(&mut manager, &mut pump_station, now);
    assert!(
        manager
            .remote_data(&reading, &Function::MeasurementListData)
            .is_some()
    );
    assert!(manager.relations().holds_subscription(&client, &reading));
    assert!(manager.relations().holds_subscription(&client, &limit));

    pump_station.remove_entity(&[1, 1], now).unwrap();
    pump(&mut pump_station, &mut manager, now);

    assert!(
        manager
            .remote_data(&reading, &Function::MeasurementListData)
            .is_none(),
        "the reading went with the entity that made it"
    );
    assert!(!manager.relations().holds_subscription(&client, &reading));
    assert!(
        manager.relations().holds_subscription(&client, &limit),
        "the entity that stays keeps its relations"
    );
    assert!(
        manager.relations().holds_subscription(&ours, &theirs),
        "and so does NodeManagement"
    );
}

/// The same from the side that grants: a client that is gone has no write permission left,
/// and neither has the next entity at its address.
#[test]
fn a_client_entity_a_peer_removes_loses_its_binding() {
    // 029-audit-hardening/SR-031
    let now = Duration::ZERO;
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let theirs = node_management(manager.device().address());
    let ours = node_management(pump_station.device().address());
    pump_station.read(
        &theirs,
        &ours,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    pump_station.request_subscription(&ours, &theirs, now);
    pump(&mut pump_station, &mut manager, now);

    let client = feature_address(&manager.device().address().clone(), &[1], 1);
    let server = feature_address(&pump_station.device().address().clone(), &[1], 1);
    manager.request_binding(&client, &server, now);
    pump(&mut manager, &mut pump_station, now);
    assert!(pump_station.relations().is_bound(&client, &server));

    manager.remove_entity(&[1], now).unwrap();
    pump(&mut manager, &mut pump_station, now);
    assert!(!pump_station.relations().is_bound(&client, &server));
}

/// Removing the parent takes the sub-entity with it, on both sides.
#[test]
fn removing_an_entity_removes_everything_addressed_beneath_it() {
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    pump_station
        .device_mut()
        .add_entity(LocalEntity::new([1, 1], EntityType::Compressor))
        .unwrap();

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    for function in [
        Function::NodeManagementDetailedDiscoveryData,
        Function::NodeManagementUseCaseData,
    ] {
        manager.read(&theirs, &ours, function, now);
    }
    manager.request_subscription(&ours, &theirs, now);
    // And a subscription to a feature of the entity that is about to go.
    let load_control = pump_station.device().address_of(&[1], 1);
    let client = manager.device().address_of(&[1], 1);
    manager.request_subscription(&client, &load_control, now);
    pump(&mut manager, &mut pump_station, now);
    let _ = events(&mut manager);
    assert!(
        pump_station
            .relations()
            .is_subscribed(&client, &load_control),
        "the subscription was granted"
    );

    assert!(
        manager
            .peer(&pump_station.device().address().clone())
            .and_then(|r| r.use_case("limitationOfPowerConsumption", "ControllableSystem"))
            .is_some(),
        "the appliance announced the use case"
    );

    let gone = pump_station.remove_entity(&[1], now).expect("it is there");
    assert_eq!(gone.len(), 2, "the appliance and the compressor inside it");
    assert_eq!(gone[0].address(), [1], "the named entity first");
    assert!(
        !pump_station
            .relations()
            .is_subscribed(&client, &load_control),
        "a subscription to a feature that is gone is a promise this device cannot keep"
    );
    pump(&mut pump_station, &mut manager, now);

    let device = pump_station.device().address().clone();
    let remote = manager.peer(&device).expect("the heat pump");
    assert!(remote.entity(&[1]).is_none());
    assert!(remote.entity(&[1, 1]).is_none());
    assert!(
        remote
            .use_case("limitationOfPowerConsumption", "ControllableSystem")
            .is_none(),
        "and the use case the entity announced went with it"
    );
}

/// Entity [0] carries the primary NodeManagement instance and cannot be removed.
#[test]
fn the_node_management_entity_cannot_be_removed() {
    let mut pump_station = heat_pump();
    assert_eq!(
        pump_station.remove_entity(&[0], Duration::ZERO),
        Err(eebus::spine::DeviceError::EntityZeroIsMandatory)
    );
    assert_eq!(
        pump_station.remove_entity(&[9], Duration::ZERO),
        Err(eebus::spine::DeviceError::UnknownEntity)
    );
}

/// An entity added at runtime arrives without taking the rest of the tree with it.
///
/// §7.1.5 rule 3 has the device send only what changed, so the update names one entity.
/// Merged as an ordinary partial write, `entityInformation` would be *replaced* by that
/// one-entry list and the peer would forget everything else it had discovered.
#[test]
fn an_entity_added_at_runtime_does_not_erase_the_rest_of_the_tree() {
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    manager.read(
        &theirs,
        &ours,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    manager.request_subscription(&ours, &theirs, now);
    pump(&mut manager, &mut pump_station, now);
    let _ = events(&mut manager);

    pump_station
        .add_entity(
            LocalEntity::new([2], EntityType::Compressor).with_feature(LocalFeature::new(
                1,
                FeatureType::Measurement,
                eebus::model::Role::Server,
            )),
            now,
        )
        .expect("a fresh address");
    pump(&mut pump_station, &mut manager, now);

    let device = pump_station.device().address().clone();
    let remote = manager.peer(&device).expect("the heat pump");
    assert!(remote.entity(&[2]).is_some(), "the new entity arrived");
    assert_eq!(
        remote.entity(&[2]).map(|e| e.features.len()),
        Some(1),
        "rule 5b: with its features, or there is nothing to bind to"
    );
    assert!(
        remote.entity(&[1]).is_some() && remote.entity(&[0]).is_some(),
        "and the entities the message did not mention are still there"
    );
    assert_eq!(
        remote.entity(&[1]).map(|e| e.features.len()),
        Some(2),
        "with their features"
    );
}

/// The merge rules of discovery go by the payload. A delete addressed by a selector is
/// answered with a read of the whole document, not with a guess that removes nothing or
/// everything.
#[test]
fn a_delete_on_detailed_discovery_by_selector_is_followed_by_a_read() {
    use eebus::model::{
        Cmd, Filter, FilterSelectors, NodeManagementDetailedDiscoveryData,
        NodeManagementDetailedDiscoveryDataSelectors,
    };

    let now = Duration::ZERO;
    let pump_station = heat_pump();
    let mut manager = control_box();
    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());

    let empty = CmdData::NodeManagementDetailedDiscoveryData(
        NodeManagementDetailedDiscoveryData::default(),
    );
    let selectors = FilterSelectors::NodeManagementDetailedDiscoveryDataSelectors(
        NodeManagementDetailedDiscoveryDataSelectors::default(),
    );
    let mut filter = Filter::delete();
    filter.selectors = Some(vec![selectors]);
    let cmd = Cmd::with_data(empty).with_filter(filter);
    let notify = command(&theirs, &ours, 900, CmdClassifier::Notify, cmd);
    manager.handle_datagram(&round_trip(&notify), now);

    assert!(
        events(&mut manager)
            .iter()
            .any(|e| matches!(e, SpineEvent::UpdateUnresolved { .. }))
    );
    let read = manager.poll_transmit().expect("a read");
    assert_eq!(
        read.header.unwrap().cmd_classifier,
        Some(CmdClassifier::Read)
    );
}

/// A peer that says "gone" with `cmdClassifier: delete` is understood as saying that.
///
/// §7.1.5 prescribes `lastStateChange: removed` inside a notify, so nothing conformant
/// arrives this way — but a delete is the obvious other reading of "remove this entity",
/// and the generic delete path would have cleared the *whole* document: a peer meaning
/// "this entity is gone" would have been heard as "I have no entities at all".
#[test]
fn a_delete_on_detailed_discovery_removes_what_it_names_and_no_more() {
    use eebus::model::{
        Cmd, Filter, NodeManagementDetailedDiscoveryData,
        NodeManagementDetailedDiscoveryEntityInformation,
        NodeManagementDetailedDiscoveryEntityInformationDescription,
        NodeManagementDetailedDiscoveryEntityInformationDescriptionEntityAddress,
    };

    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    pump_station
        .device_mut()
        .add_entity(LocalEntity::new([1, 1], EntityType::Compressor))
        .unwrap();

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    manager.read(
        &theirs,
        &ours,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    pump(&mut manager, &mut pump_station, now);
    let _ = events(&mut manager);

    let device = pump_station.device().address().clone();
    assert!(manager.peer(&device).unwrap().entity(&[1, 1]).is_some());

    // Hand-built, because this crate does not send it: the entity, addressed, deleted.
    let payload = NodeManagementDetailedDiscoveryData {
        entity_information: Some(vec![NodeManagementDetailedDiscoveryEntityInformation {
            description: Some(
                NodeManagementDetailedDiscoveryEntityInformationDescription {
                    entity_address: Some(
                        NodeManagementDetailedDiscoveryEntityInformationDescriptionEntityAddress {
                            entity: Some(vec![
                                eebus::model::AddressEntity(1),
                                eebus::model::AddressEntity(1),
                            ]),
                        },
                    ),
                    ..Default::default()
                },
            ),
        }]),
        ..Default::default()
    };
    let datagram = Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(theirs.clone()),
            address_destination: Some(ours.clone()),
            msg_counter: Some(MsgCounter(9_001)),
            cmd_classifier: Some(CmdClassifier::Notify),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![
                Cmd::with_data(CmdData::NodeManagementDetailedDiscoveryData(payload))
                    .with_filter(Filter::delete()),
            ]),
        }),
    };
    manager.handle_datagram(&round_trip(&datagram), now);

    let remote = manager.peer(&device).expect("the heat pump");
    assert!(
        remote.entity(&[1, 1]).is_none(),
        "the entity the delete named is gone"
    );
    assert!(
        remote.entity(&[1]).is_some() && remote.entity(&[0]).is_some(),
        "and nothing else went with it"
    );
    assert_eq!(
        remote.entity(&[1]).map(|e| e.features.len()),
        Some(2),
        "including the features it did not name"
    );
}

/// §7.5.4: a use case added at runtime does not erase the ones already announced.
///
/// "During runtime, a device MAY add/remove/modify one or more use cases. Therefore, a
/// device that uses use case discovery should always subscribe to use case discovery."
/// A subscriber that cannot survive a *partial* notification is worse off subscribed than
/// not: `useCaseInformation` is a list the generic merge cannot address — its `address` is
/// optional on the wire and its `actor` is not an identifier type — so merged the ordinary
/// way, one changed use case replaces every use case the peer plays.
#[test]
fn a_use_case_announced_at_runtime_does_not_erase_the_others() {
    use eebus::model::{
        Cmd, Filter, NodeManagementUseCaseData, NodeManagementUseCaseDataUseCaseInformation,
        NodeManagementUseCaseDataUseCaseInformationUseCaseSupport, UseCaseActor, UseCaseName,
    };

    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    for function in [
        Function::NodeManagementDetailedDiscoveryData,
        Function::NodeManagementUseCaseData,
    ] {
        manager.read(&theirs, &ours, function, now);
    }
    manager.request_subscription(&ours, &theirs, now);
    pump(&mut manager, &mut pump_station, now);
    let _ = events(&mut manager);

    let device = pump_station.device().address().clone();
    assert!(
        manager
            .peer(&device)
            .and_then(|r| r.use_case("limitationOfPowerConsumption", "ControllableSystem"))
            .is_some(),
        "the Controllable System was announced"
    );

    // The heat pump grows a second actor and notifies only that one, as rule 3 of §7.1.5
    // asks its sibling to and as any sane device would.
    let added = NodeManagementUseCaseData {
        use_case_information: Some(vec![NodeManagementUseCaseDataUseCaseInformation {
            actor: Some(UseCaseActor::from("MonitoredUnit")),
            use_case_support: Some(vec![
                NodeManagementUseCaseDataUseCaseInformationUseCaseSupport {
                    use_case_name: Some(UseCaseName::from("monitoringOfPowerConsumption")),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }]),
    };
    let datagram = Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(theirs.clone()),
            address_destination: Some(ours.clone()),
            msg_counter: Some(MsgCounter(9_100)),
            cmd_classifier: Some(CmdClassifier::Notify),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![
                Cmd::with_data(CmdData::NodeManagementUseCaseData(added))
                    .with_filter(Filter::partial()),
            ]),
        }),
    };
    manager.handle_datagram(&round_trip(&datagram), now);

    let remote = manager.peer(&device).expect("the heat pump");
    assert!(
        remote
            .use_case("monitoringOfPowerConsumption", "MonitoredUnit")
            .is_some(),
        "the new use case arrived"
    );
    assert!(
        remote
            .use_case("limitationOfPowerConsumption", "ControllableSystem")
            .is_some(),
        "and the one the message did not mention is still there"
    );
    assert!(
        events(&mut manager)
            .iter()
            .any(|e| matches!(e, SpineEvent::UseCasesUpdated { .. })),
        "the application was told"
    );
}

/// The subscription that makes any of §7.1.5 and §7.5.4 observable is asked for.
///
/// One subscription covers both discovery functions — §7.4.1 permits only whole-feature
/// subscriptions and both live on the primary NodeManagement instance — and without it a
/// peer's runtime changes are announced to nobody.
#[test]
fn a_node_subscribes_to_its_peers_discovery() {
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());
    manager.read(
        &theirs,
        &ours,
        Function::NodeManagementDetailedDiscoveryData,
        now,
    );
    pump(&mut manager, &mut pump_station, now);

    let device = pump_station.device().address().clone();
    manager.subscribe_to_discovery(&device, now);
    pump(&mut manager, &mut pump_station, now);

    assert!(
        pump_station.relations().is_subscribed(&ours, &theirs),
        "the peer granted a subscription to its NodeManagement"
    );
    assert!(
        manager.relations().holds_subscription(&ours, &theirs),
        "and this side recorded it: §7.4.1 rule 4 keeps it on both partners"
    );
    assert!(
        !manager.relations().is_subscribed(&ours, &theirs),
        "which is not the same as having granted one — that direction decides who may \
         write to us and who we notify"
    );

    // §7.4.3: what each side serves is tailored to the recipient. The manager reports the
    // relation to the peer it concerns…
    manager.read(
        &theirs,
        &ours,
        Function::NodeManagementSubscriptionData,
        now,
    );
    pump(&mut manager, &mut pump_station, now);
    let reported = events(&mut manager)
        .into_iter()
        .find_map(|event| match event {
            SpineEvent::ReplyReceived {
                resolved: CmdData::NodeManagementSubscriptionData(data),
                ..
            } => Some(data),
            _ => None,
        })
        .expect("the peer answered with its subscription table");
    assert_eq!(
        reported.subscription_entry.as_ref().map(Vec::len),
        Some(1),
        "the peer reports the one subscription that concerns this manager"
    );
}

/// §7.4.3: a peer is never told about this device's relations with a third device.
///
/// "Between two devices A and B only those subscription entries are exchanged that concern
/// the devices A and B. I.e. no subscription entries of a third device C are exchanged
/// between A and B." On a §14a box the whole table is the grid operator's relationship
/// with the household, and handing it to whatever else is on the LAN is a leak with no
/// upside.
#[test]
fn a_peer_is_not_told_about_this_devices_relations_with_a_third_device() {
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let mut meter = sub_meter();
    let now = Duration::ZERO;

    let pump_nm = node_management(pump_station.device().address());
    let manager_nm = node_management(manager.device().address());
    let meter_nm = node_management(meter.device().address());

    // The heat pump grants a subscription to the manager…
    manager.request_subscription(&manager_nm, &pump_nm, now);
    pump(&mut manager, &mut pump_station, now);
    // …and one to the meter.
    meter.request_subscription(&meter_nm, &pump_nm, now);
    pump(&mut meter, &mut pump_station, now);
    assert_eq!(
        pump_station.relations().subscriptions().len(),
        2,
        "the heat pump granted both"
    );

    // The manager reads the heat pump's table and sees only its own.
    manager.read(
        &pump_nm,
        &manager_nm,
        Function::NodeManagementSubscriptionData,
        now,
    );
    pump(&mut manager, &mut pump_station, now);
    let table = events(&mut manager)
        .into_iter()
        .find_map(|event| match event {
            SpineEvent::ReplyReceived {
                resolved: CmdData::NodeManagementSubscriptionData(data),
                ..
            } => Some(data),
            _ => None,
        })
        .expect("a reply");
    let entries = table.subscription_entry.as_ref().expect("one entry");
    assert_eq!(entries.len(), 1, "not the meter's: {entries:?}");
    assert_eq!(
        entries[0]
            .client_address
            .as_ref()
            .and_then(|a| a.device.as_ref()),
        manager.device().address().into(),
        "and it is this manager's own"
    );
}

/// Table 18: an empty table is *absent*, not an empty list.
///
/// "SHALL be present if subscription entries are available for the recipient. Otherwise,
/// it SHALL not be present." A peer that reads `[]` and a peer that reads nothing are
/// being told the same thing by a specification that took the trouble to distinguish them.
#[test]
fn a_relation_table_with_nothing_for_the_recipient_is_absent_rather_than_empty() {
    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    let pump_nm = node_management(pump_station.device().address());
    let manager_nm = node_management(manager.device().address());
    manager.read(
        &pump_nm,
        &manager_nm,
        Function::NodeManagementSubscriptionData,
        now,
    );
    pump(&mut manager, &mut pump_station, now);

    let table = events(&mut manager)
        .into_iter()
        .find_map(|event| match event {
            SpineEvent::ReplyReceived {
                resolved: CmdData::NodeManagementSubscriptionData(data),
                ..
            } => Some(data),
            _ => None,
        })
        .expect("a reply");
    assert!(
        table.subscription_entry.is_none(),
        "nothing concerns this recipient, so the element is not there: {table:?}"
    );
}

/// §7.5.3: a partial use-case read narrows the answer without narrowing what is known.
///
/// "In most cases a device is only interested to discover matching use case actors", so a
/// client filters on `actor` and `useCaseName` and gets a subset back — marked partial, as
/// §5.3.4.5 requires. A receiver that merged that subset the ordinary way would *replace*
/// its whole record of the peer with it, so asking a second, narrower question would make
/// the first answer disappear.
#[test]
fn a_partial_use_case_read_narrows_the_answer_and_not_the_record() {
    use eebus::model::{Filter, FilterSelectors, NodeManagementUseCaseDataSelectors, UseCaseActor};

    let mut pump_station = heat_pump();
    let mut manager = control_box();
    let now = Duration::ZERO;

    // The heat pump plays two actors on the same entity.
    pump_station.add_use_case([1], 1, &eebus::usecases::mpc::MONITORED_UNIT);

    let theirs = node_management(pump_station.device().address());
    let ours = node_management(manager.device().address());

    // The whole table first, so the manager knows both.
    manager.read(&theirs, &ours, Function::NodeManagementUseCaseData, now);
    pump(&mut manager, &mut pump_station, now);
    let _ = events(&mut manager);
    let device = pump_station.device().address().clone();
    assert_eq!(
        manager.peer(&device).map(|r| r.use_cases.len()),
        Some(2),
        "both actors were discovered"
    );

    // Now a narrower question: "do you play the Controllable System?"
    let filter = Filter::partial().select(FilterSelectors::NodeManagementUseCaseDataSelectors(
        NodeManagementUseCaseDataSelectors {
            use_case_information: Some(
                eebus::model::NodeManagementUseCaseDataSelectorsUseCaseInformation {
                    actor: Some(UseCaseActor::from("ControllableSystem")),
                    use_case_support: Some(
                        eebus::model::NodeManagementUseCaseDataSelectorsUseCaseInformationUseCaseSupport {
                            use_case_name: Some("limitationOfPowerConsumption".into()),
                            ..Default::default()
                        },
                    ),
                    ..Default::default()
                },
            ),
        },
    ));
    manager.read_filtered(
        &theirs,
        &ours,
        Function::NodeManagementUseCaseData,
        vec![filter],
        now,
    );
    pump(&mut manager, &mut pump_station, now);
    let answered = events(&mut manager)
        .into_iter()
        .find_map(|event| match event {
            SpineEvent::ReplyReceived {
                is_partial: true,
                data: CmdData::NodeManagementUseCaseData(data),
                ..
            } => data.use_case_information,
            _ => None,
        })
        .expect("a partial reply");
    let actors: Vec<_> = answered.iter().filter_map(|e| e.actor.clone()).collect();
    assert_eq!(actors, [UseCaseActor::from("ControllableSystem")]);

    let remote = manager.peer(&device).expect("the heat pump");
    assert!(
        remote
            .use_case("limitationOfPowerConsumption", "ControllableSystem")
            .is_some(),
        "the answer to the narrow question"
    );
    assert!(
        remote
            .use_case("monitoringOfPowerConsumption", "MonitoredUnit")
            .is_some(),
        "and the answer to the wide one is not thrown away by asking a narrow one"
    );
}

/// A datagram whose *source* is this node's own device address is not from a peer.
///
/// Nothing in SPINE forbids sending one — it does not occur to the text that a node might
/// meet itself — but every consequence lands in this engine, because the source address is
/// the key for the peer record, the relations, the message counters and the §14a audit
/// entry. Accepted, it files this node as its own peer, and `peers()` reports it.
///
/// The innocent cause is the one the runtime's `AddressConflict` already names: two devices
/// shipped with the same vendor and serial, one of them this one. The hostile cause is a
/// peer choosing the address on purpose, which costs it nothing.
#[test]
fn a_datagram_claiming_this_node_s_own_address_is_not_a_peer() {
    let mut engine = heat_pump();
    let own = engine.device().address().clone();

    let datagram = Datagram {
        header: Some(eebus::model::Header {
            specification_version: Some(eebus::model::SpecificationVersion::from("1.3.0")),
            address_source: Some(node_management(&own)),
            address_destination: Some(node_management(&own)),
            msg_counter: Some(MsgCounter(1)),
            cmd_classifier: Some(CmdClassifier::Read),
            ..Default::default()
        }),
        payload: Some(Payload::default()),
    };

    assert!(
        !engine.handle_datagram(&datagram, Duration::ZERO),
        "a datagram from this node's own address is not served"
    );
    assert_eq!(
        engine.peers().count(),
        0,
        "and this node is not filed as its own peer"
    );
    assert!(
        engine.poll_transmit().is_none(),
        "nor answered: every reply is addressed to `source`, so an error would go to this \
         node's own address — a loop, or a confirmation to an impostor"
    );
}

// ---- Addresses --------------------------------------------------------------------

/// One command, addressed and numbered.
fn command(
    source: &FeatureAddress,
    destination: &FeatureAddress,
    counter: u64,
    classifier: CmdClassifier,
    cmd: eebus::model::Cmd,
) -> Datagram {
    let mut header = write_header(source, destination, MsgCounter(counter));
    header.cmd_classifier = Some(classifier);
    Datagram {
        header: Some(header),
        payload: Some(Payload {
            cmd: Some(vec![cmd]),
        }),
    }
}

/// The `errorNumber` of the one result an engine has queued.
fn answered(engine: &mut Engine) -> ErrorNumber {
    let answers: Vec<Datagram> = core::iter::from_fn(|| engine.poll_transmit()).collect();
    let [answer] = &answers[..] else {
        panic!("expected one answer, saw {answers:?}");
    };
    match &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0].data {
        Some(CmdData::ResultData(result)) => result.error_number.expect("an error number"),
        other => panic!("expected a result, saw {other:?}"),
    }
}

fn without_device(address: &FeatureAddress) -> FeatureAddress {
    FeatureAddress {
        device: None,
        ..address.clone()
    }
}

/// A source that names no device is nobody this engine can file, bind or answer.
///
/// Matched as a wildcard it is every peer at once: it would borrow the binding of whichever
/// one holds it, and overwrite the limit that one had written.
#[test]
fn a_source_without_a_device_borrows_nobody_s_binding() {
    // 029-audit-hardening/SR-021
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    let write = command(
        &without_device(&source),
        &target,
        900,
        CmdClassifier::Write,
        eebus::model::Cmd::with_data(limit(1.0)),
    );
    assert!(!pump_device.handle_datagram(&round_trip(&write), now));
    assert!(pump_device.poll_transmit().is_none(), "nowhere to answer");
    let feature = pump_device.device().resolve(&target).unwrap();
    assert!(feature.data(&Function::LoadControlLimitListData).is_none());
}

/// A destination may leave out the device it has reached (§5.2.2.1), and so may the server
/// address inside a request. Both are filed in full, so what was granted is what is
/// reported, matched and notified.
#[test]
fn a_local_address_is_completed_once_and_filed_in_full() {
    use eebus::model::{
        Cmd, NodeManagementSubscriptionRequestCall,
        NodeManagementSubscriptionRequestCallSubscriptionRequest,
    };

    let now = Duration::ZERO;
    let guard = control_box();
    let mut pump_device = heat_pump();
    let server = pump_device.device().address_of(&[1], 2);
    let client = guard.device().address_of(&[1], 1);

    let request = command(
        &node_management(guard.device().address()),
        &without_device(&node_management(pump_device.device().address())),
        1,
        CmdClassifier::Call,
        Cmd::with_data(CmdData::NodeManagementSubscriptionRequestCall(
            NodeManagementSubscriptionRequestCall {
                subscription_request: Some(
                    NodeManagementSubscriptionRequestCallSubscriptionRequest {
                        client_address: Some(without_device(&client)),
                        server_address: Some(without_device(&server)),
                        server_feature_type: None,
                    },
                ),
            },
        )),
    );
    pump_device.handle_datagram(&round_trip(&request), now);

    let answer = pump_device.poll_transmit().expect("a result");
    assert_eq!(
        answer.header.unwrap().address_source,
        Some(node_management(pump_device.device().address())),
        "an answer names its device (IG §2.7)"
    );
    let [held] = pump_device.relations().subscriptions() else {
        panic!("one subscription");
    };
    assert_eq!((&held.client, &held.server), (&client, &server));
    assert!(events(&mut pump_device).contains(&SpineEvent::SubscriptionGranted { client, server }));
}

/// A counter this device has seen before is processed: the peer restarted (§5.2.3.1).
#[test]
fn a_repeated_counter_is_processed() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    for watts in [3_000.0, 2_000.0] {
        let write = command(
            &source,
            &target,
            1,
            CmdClassifier::Write,
            eebus::model::Cmd::with_data(limit(watts)),
        );
        assert!(pump_device.handle_datagram(&round_trip(&write), now));
        assert_eq!(answered(&mut pump_device), ErrorNumber::None);
    }
    let feature = pump_device.device().resolve(&target).unwrap();
    assert_eq!(
        feature.data(&Function::LoadControlLimitListData),
        Some(&limit(2_000.0))
    );
}

// ---- Deadlines --------------------------------------------------------------------

/// A call acts only on the device it names. A granted binding would be write permission here,
/// asked for from somebody else.
#[test]
fn a_call_for_another_device_is_not_executed() {
    // 029-audit-hardening/SR-022
    use eebus::model::{
        Cmd, NodeManagementBindingRequestCall, NodeManagementBindingRequestCallBindingRequest,
    };

    let now = Duration::ZERO;
    let guard = control_box();
    let mut pump_device = heat_pump();
    let elsewhere = eebus::spine::device_address("i:99999", "SomeoneElse").unwrap();
    let request = command(
        &node_management(guard.device().address()),
        &node_management(&elsewhere),
        1,
        CmdClassifier::Call,
        Cmd::with_data(CmdData::NodeManagementBindingRequestCall(
            NodeManagementBindingRequestCall {
                binding_request: Some(NodeManagementBindingRequestCallBindingRequest {
                    client_address: Some(guard.device().address_of(&[1], 1)),
                    server_address: Some(pump_device.device().address_of(&[1], 1)),
                    server_feature_type: None,
                }),
            },
        )),
    );
    pump_device.handle_datagram(&round_trip(&request), now);
    assert_eq!(
        answered(&mut pump_device),
        ErrorNumber::DestinationUnreachable
    );
    assert!(pump_device.relations().bindings().is_empty());
}

/// The peer's `maxResponseDelay` is a claim: zero is none, and the longest is an hour.
#[test]
fn an_announced_delay_is_kept_within_reason() {
    // 029-audit-hardening/SR-023
    for (announced, held) in [
        (Duration::ZERO, None),
        (Duration::from_secs(60), Some(Duration::from_secs(60))),
        (
            Duration::from_secs(u64::from(u32::MAX)),
            Some(eebus::spine::LONGEST_RESPONSE_DELAY),
        ),
    ] {
        // The far end of the clock, where an unchecked addition panics.
        let now = Duration::MAX;
        let mut guard = control_box();
        let mut device =
            LocalDevice::new("i:67890", "SlowPump-1", DeviceType::HeatGenerationSystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::HeatPumpAppliance).with_feature(
                    LocalFeature::new(1, FeatureType::LoadControl, eebus::model::Role::Server)
                        .with_function(Function::LoadControlLimitListData, Operations::read())
                        .with_max_response_delay(announced),
                ),
            )
            .unwrap();
        let mut slow = Engine::new(device);
        let address = slow.device().address().clone();
        guard.discover(&address, now);
        pump(&mut guard, &mut slow, now);

        let target = slow.device().address_of(&[1], 1);
        let feature = guard.peer(&address).unwrap().feature_at(&target).unwrap();
        assert_eq!(feature.max_response_delay, held, "{announced:?}");

        let source = guard.device().address_of(&[1], 1);
        guard.read(&target, &source, Function::LoadControlLimitListData, now);
        guard.handle_timeout(now);
    }
}

// ---- Releasing relations ----------------------------------------------------------

fn release_binding(client: &FeatureAddress, server: &FeatureAddress) -> eebus::model::Cmd {
    use eebus::model::{
        NodeManagementBindingDeleteCall, NodeManagementBindingDeleteCallBindingDelete,
    };
    eebus::model::Cmd::with_data(CmdData::NodeManagementBindingDeleteCall(
        NodeManagementBindingDeleteCall {
            binding_delete: Some(NodeManagementBindingDeleteCallBindingDelete {
                client_address: Some(client.clone()),
                server_address: Some(server.clone()),
                ..Default::default()
            }),
        },
    ))
}

/// §7.3.4: a release may name an entity or a device, and covers every binding beneath it.
#[test]
fn a_release_of_a_whole_device_releases_each_binding() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);
    let diagnosis = pump_device.device().address_of(&[1], 2);
    pump_device.insert_binding(&source, &diagnosis);

    let whole = |engine: &Engine| FeatureAddress {
        device: Some(engine.device().address().clone()),
        entity: None,
        feature: None,
    };
    let release = command(
        &node_management(guard.device().address()),
        &node_management(pump_device.device().address()),
        900,
        CmdClassifier::Call,
        release_binding(&whole(&guard), &whole(&pump_device)),
    );
    pump_device.handle_datagram(&round_trip(&release), now);

    assert_eq!(answered(&mut pump_device), ErrorNumber::None);
    assert!(pump_device.relations().bindings().is_empty());
    let mut released: Vec<_> = events(&mut pump_device)
        .into_iter()
        .filter_map(|event| match event {
            SpineEvent::BindingReleased { client, server } => Some((client, server)),
            _ => None,
        })
        .collect();
    released.sort_by_key(|(_, server)| server.feature);
    assert_eq!(released, [(source.clone(), target), (source, diagnosis)]);
}

/// §7.3.1 rule 6: the *server* may release a binding too, and the client hears of it.
#[test]
fn a_release_by_the_server_reaches_the_client_s_own_record() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);
    assert!(guard.relations().holds_binding(&source, &target));

    let release = command(
        &node_management(pump_device.device().address()),
        &node_management(guard.device().address()),
        900,
        CmdClassifier::Call,
        release_binding(&source, &target),
    );
    guard.handle_datagram(&round_trip(&release), now);

    assert_eq!(answered(&mut guard), ErrorNumber::None);
    assert!(!guard.relations().holds_binding(&source, &target));
    assert!(events(&mut guard).contains(&SpineEvent::BindingReleased {
        client: source,
        server: target,
    }));
}

// ---- Received updates -------------------------------------------------------------

/// A `measurementListData` of `(measurementId, value)` entries.
fn measurements(entries: &[(Option<u32>, i64)]) -> CmdData {
    use eebus::model::{MeasurementData, MeasurementId, MeasurementListData};
    CmdData::MeasurementListData(MeasurementListData {
        measurement_data: Some(
            entries
                .iter()
                .map(|(id, value)| MeasurementData {
                    measurement_id: id.map(MeasurementId),
                    value: Some(ScaledNumber::new(*value, 0)),
                    ..Default::default()
                })
                .collect(),
        ),
    })
}

fn measurement_selector(id: u32) -> eebus::model::FilterSelectors {
    use eebus::model::{MeasurementId, MeasurementListDataSelectors};
    eebus::model::FilterSelectors::MeasurementListDataSelectors(MeasurementListDataSelectors {
        measurement_id: Some(MeasurementId(id)),
        ..Default::default()
    })
}

/// Sends `updates` from a meter one after the other, and returns what each one raised
/// together with what is held of the function at the end.
fn notified(updates: Vec<eebus::model::Cmd>) -> (Vec<SpineEvent>, Option<CmdData>) {
    let now = Duration::ZERO;
    let mut manager = control_box();
    let meter = sub_meter().device().address_of(&[1], 1);
    let client = manager.device().address_of(&[1], 1);
    let function = Function::from(updates[0].data.as_ref().unwrap().key());
    for (counter, cmd) in (1..).zip(updates) {
        let notify = command(&meter, &client, counter, CmdClassifier::Notify, cmd);
        assert!(manager.handle_datagram(&round_trip(&notify), now));
    }
    let held = manager.remote_data(&meter, &function).cloned();
    (events(&mut manager), held)
}

fn resolved(event: &SpineEvent) -> &CmdData {
    match event {
        SpineEvent::DataNotified { resolved, .. } => resolved,
        other => panic!("expected resolved data, saw {other:?}"),
    }
}

/// Table 7, "partial with selectors": the entries selected are the ones updated, whether
/// or not the update repeats their identifiers.
#[test]
fn a_notified_update_reaches_the_entries_its_selectors_name() {
    use eebus::model::{Cmd, Filter};

    let (events, held) = notified(vec![
        Cmd::with_data(measurements(&[(Some(1), 10), (Some(2), 20)])),
        Cmd::with_data(measurements(&[(None, 21)]))
            .with_filter(Filter::partial().select(measurement_selector(2))),
    ]);
    let expected = measurements(&[(Some(1), 10), (Some(2), 21)]);
    assert_eq!(resolved(&events[1]), &expected);
    assert_eq!(held, Some(expected));
}

/// Table 7, "partial without identifiers": the update applies to every entry held.
#[test]
fn a_notified_update_without_identifiers_reaches_every_entry() {
    use eebus::model::{Cmd, Filter};

    let (events, _) = notified(vec![
        Cmd::with_data(measurements(&[(Some(1), 10), (Some(2), 20)])),
        Cmd::with_data(measurements(&[(None, 0)])).with_filter(Filter::partial()),
    ]);
    assert_eq!(
        resolved(&events[1]),
        &measurements(&[(Some(1), 0), (Some(2), 0)])
    );
}

/// An update that cannot be applied is not reported as resolved, and costs nothing that
/// was known before it.
#[test]
fn an_update_that_cannot_be_applied_says_so_and_keeps_the_baseline() {
    // 029-audit-hardening/SR-029
    use eebus::model::{Cmd, Filter};

    let baseline = measurements(&[(Some(1), 10)]);
    let fragment = measurements(&[(None, 99)]);
    let (events, held) = notified(vec![
        Cmd::with_data(baseline.clone()),
        Cmd::with_data(fragment.clone())
            .with_filter(Filter::partial().select(measurement_selector(7))),
    ]);
    assert!(
        matches!(&events[1], SpineEvent::UpdateUnresolved { data, .. } if *data == fragment),
        "{:?}",
        events[1]
    );
    assert_eq!(held, Some(baseline));
}

/// A notification that cannot be applied leaves what is known out of date, so the engine
/// reads the function whole: once, however many such notifications arrive.
#[test]
fn an_update_that_cannot_be_applied_is_followed_by_one_full_read() {
    use eebus::model::{Cmd, Filter};

    let now = Duration::ZERO;
    let mut manager = control_box();
    let meter = sub_meter().device().address_of(&[1], 1);
    let client = manager.device().address_of(&[1], 1);
    for counter in 1..=3 {
        let lost = Cmd::with_data(measurements(&[(None, 99)]))
            .with_filter(Filter::partial().select(measurement_selector(7)));
        let notify = command(&meter, &client, counter, CmdClassifier::Notify, lost);
        assert!(manager.handle_datagram(&round_trip(&notify), now));
    }
    let reads: Vec<_> = core::iter::from_fn(|| manager.poll_transmit())
        .filter(|sent| sent.header.as_ref().unwrap().cmd_classifier == Some(CmdClassifier::Read))
        .collect();
    let [read] = &reads[..] else {
        panic!("one read, not {}", reads.len());
    };
    let header = read.header.as_ref().unwrap();
    assert_eq!(header.address_destination.as_ref(), Some(&meter));
    assert_eq!(header.address_source.as_ref(), Some(&client));

    // The answer is the new baseline, and it can be updated again.
    let mut reply = command(
        &meter,
        &client,
        4,
        CmdClassifier::Reply,
        Cmd::with_data(measurements(&[(Some(7), 1)])),
    );
    reply.header.as_mut().unwrap().msg_counter_reference = header.msg_counter;
    assert!(manager.handle_datagram(&round_trip(&reply), now));
    assert_eq!(
        manager.remote_data(&meter, &Function::MeasurementListData),
        Some(&measurements(&[(Some(7), 1)]))
    );
}

/// A heat pump's offer of the sequences `ids`, one alternative each.
fn offer(ids: &[u32]) -> CmdData {
    use eebus::model::{
        PowerSequenceId, SmartEnergyManagementPsAlternatives, SmartEnergyManagementPsData,
        SmartEnergyManagementPsPowerSequence, SmartEnergyManagementPsPowerSequenceDescription,
    };
    CmdData::SmartEnergyManagementPsData(SmartEnergyManagementPsData {
        alternatives: Some(
            ids.iter()
                .map(|id| SmartEnergyManagementPsAlternatives {
                    power_sequence: Some(vec![SmartEnergyManagementPsPowerSequence {
                        description: Some(SmartEnergyManagementPsPowerSequenceDescription {
                            sequence_id: Some(PowerSequenceId(*id)),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    })
}

/// A compressor that notifies a new state alone keeps its other offer, and everything else it
/// said about this one. Which offer is meant comes from the payload or from a selector.
#[test]
fn a_partial_offer_is_merged_by_its_sequence() {
    use eebus::model::{
        Cmd, Filter, FilterSelectors, PowerSequenceId, PowerSequenceState,
        SmartEnergyManagementPsData, SmartEnergyManagementPsDataSelectors,
        SmartEnergyManagementPsDataSelectorsPowerSequenceDescription,
        SmartEnergyManagementPsPowerSequenceState,
    };

    let change = |id: u32, named: bool| {
        let CmdData::SmartEnergyManagementPsData(mut data) = offer(&[id]) else {
            unreachable!()
        };
        let sequence = &mut data.alternatives.as_mut().unwrap()[0]
            .power_sequence
            .as_mut()
            .unwrap()[0];
        if !named {
            sequence.description = None;
        }
        sequence.state = Some(SmartEnergyManagementPsPowerSequenceState {
            state: Some(PowerSequenceState::Running),
            ..Default::default()
        });
        CmdData::SmartEnergyManagementPsData(data)
    };
    let states = |held: &CmdData| -> Vec<(Option<PowerSequenceId>, bool)> {
        let CmdData::SmartEnergyManagementPsData(SmartEnergyManagementPsData {
            alternatives: Some(alternatives),
            ..
        }) = held
        else {
            panic!("offers")
        };
        alternatives
            .iter()
            .flat_map(|a| a.power_sequence.iter().flatten())
            .map(|s| {
                let id = s.description.as_ref().and_then(|d| d.sequence_id);
                (id, s.state.is_some())
            })
            .collect()
    };
    let id = |id| Some(PowerSequenceId(id));

    let by_payload = Cmd::with_data(change(2, true)).with_filter(Filter::partial());
    let selector = SmartEnergyManagementPsDataSelectors {
        power_sequence_description: Some(
            SmartEnergyManagementPsDataSelectorsPowerSequenceDescription { sequence_id: id(2) },
        ),
        ..Default::default()
    };
    let by_selector = Cmd::with_data(change(2, false)).with_filter(Filter::partial().select(
        FilterSelectors::SmartEnergyManagementPsDataSelectors(selector),
    ));
    for update in [by_payload, by_selector] {
        let (events, held) = notified(vec![Cmd::with_data(offer(&[1, 2])), update]);
        assert_eq!(
            states(resolved(&events[1])),
            [(id(1), false), (id(2), true)]
        );
        assert_eq!(held.as_ref(), Some(resolved(&events[1])));
    }

    // One not seen before is one more.
    let another = Cmd::with_data(change(3, true)).with_filter(Filter::partial());
    let (events, _) = notified(vec![Cmd::with_data(offer(&[1])), another]);
    assert_eq!(
        states(resolved(&events[1])),
        [(id(1), false), (id(3), true)]
    );
}

/// OHPCF withdraws an offer with a delete by `sequenceId`, on a function that is no list.
#[test]
fn a_notified_delete_by_sequence_withdraws_that_offer_only() {
    use eebus::model::{
        Cmd, Filter, FilterSelectors, PowerSequenceId, SmartEnergyManagementPsData,
        SmartEnergyManagementPsDataSelectors,
        SmartEnergyManagementPsDataSelectorsPowerSequenceDescription,
        SmartEnergyManagementPsDataSelectorsPowerTimeSlotSchedule,
    };

    let nothing = || {
        Cmd::with_data(CmdData::SmartEnergyManagementPsData(
            SmartEnergyManagementPsData::default(),
        ))
    };
    let by_sequence = SmartEnergyManagementPsDataSelectors {
        power_sequence_description: Some(
            SmartEnergyManagementPsDataSelectorsPowerSequenceDescription {
                sequence_id: Some(PowerSequenceId(1)),
            },
        ),
        ..Default::default()
    };
    let delete = |selectors| {
        nothing().with_filter(Filter::delete().select(
            FilterSelectors::SmartEnergyManagementPsDataSelectors(selectors),
        ))
    };

    let (events, held) = notified(vec![Cmd::with_data(offer(&[1, 2])), delete(by_sequence)]);
    assert_eq!(resolved(&events[1]), &offer(&[2]));
    assert_eq!(held, Some(offer(&[2])));

    // A selector this device cannot match withdraws nothing, and is not taken for resolved.
    let by_slot = SmartEnergyManagementPsDataSelectors {
        power_time_slot_schedule: Some(SmartEnergyManagementPsDataSelectorsPowerTimeSlotSchedule {
            slot_number: Some(eebus::model::PowerTimeSlotNumber(1)),
        }),
        ..Default::default()
    };
    let (events, held) = notified(vec![Cmd::with_data(offer(&[1, 2])), delete(by_slot)]);
    assert!(matches!(events[1], SpineEvent::UpdateUnresolved { .. }));
    assert_eq!(held, Some(offer(&[1, 2])));
}

// ---- Writes are whole -------------------------------------------------------------

/// A write of two entries of which one cannot be stored stores neither.
#[test]
fn a_write_that_fails_in_part_stores_nothing() {
    // 029-audit-hardening/SR-027
    use eebus::model::{Cmd, Filter};

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut meter = sub_meter_writeable();
    let (target, source) = bound_pair(&mut guard, &mut meter, now);
    let stored = measurements(&[(Some(1), 10)]);
    meter
        .device_mut()
        .resolve_mut(&target)
        .unwrap()
        .set_data(stored.clone())
        .unwrap();

    // The delete addresses what is there; the update names no entry at all.
    let cmd = Cmd::with_data(measurements(&[(None, 5)]))
        .with_filter(Filter::delete().select(measurement_selector(1)))
        .with_filter(Filter::partial());
    let write = command(&source, &target, 900, CmdClassifier::Write, cmd);
    meter.handle_datagram(&round_trip(&write), now);

    assert_eq!(answered(&mut meter), ErrorNumber::CommandRejected);
    let feature = meter.device().resolve(&target).unwrap();
    assert_eq!(
        feature.data(&Function::MeasurementListData),
        Some(&stored),
        "the delete did not happen on its own"
    );
}

/// Accepting a write is a decision; storing it is the engine's job, and the two can
/// disagree. When they do, the peer was told the error, and so is the application.
#[test]
fn accepting_a_write_the_engine_cannot_store_is_reported() {
    use eebus::model::{Cmd, Filter};

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = deciding_heat_pump();
    let (target, source) = bound_pair(&mut guard, &mut pump_device, now);

    // Two updates that each fit what is stored now, and together do not.
    let half = eebus::spine::MAX_LIST_ENTRIES as u32 / 2 + 1;
    let tokens: Vec<_> = [0, half]
        .into_iter()
        .map(|first| {
            let entries = (first..first + half)
                .map(|id| LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(id)),
                    is_limit_active: Some(true),
                    ..Default::default()
                })
                .collect();
            let data = CmdData::LoadControlLimitListData(LoadControlLimitListData {
                load_control_limit_data: Some(entries),
            });
            let cmd = Cmd::with_data(data).with_filter(Filter::partial());
            let write = command(
                &source,
                &target,
                900 + u64::from(first),
                CmdClassifier::Write,
                cmd,
            );
            pump_device.handle_datagram(&round_trip(&write), now);
            events(&mut pump_device)
                .into_iter()
                .find_map(|event| match event {
                    SpineEvent::WriteRequested(write) => Some(write.token),
                    _ => None,
                })
                .expect("the write was put to the application")
        })
        .collect();

    assert_eq!(pump_device.accept_write(tokens[0], now), Ok(()));
    assert_eq!(answered(&mut pump_device), ErrorNumber::None);
    assert_eq!(
        pump_device.accept_write(tokens[1], now),
        Err(eebus::spine::WriteError::NotStored(
            eebus::spine::FeatureError::TooManyEntries
        ))
    );
    assert_eq!(answered(&mut pump_device), ErrorNumber::Overload);
    assert_eq!(
        pump_device.accept_write(tokens[1], now),
        Err(eebus::spine::WriteError::UnknownToken),
        "and the token resolves once"
    );
}

// ---- Changing an entity at runtime ------------------------------------------------

/// §7.1.5 rule 6: subscribers hear of exactly the features that changed.
#[test]
fn a_modified_entity_announces_what_changed_and_drops_what_hung_on_it() {
    use eebus::model::NetworkManagementStateChange as Change;

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut pump_device = heat_pump();
    let (target, _) = bound_pair(&mut guard, &mut pump_device, now);
    let device = pump_device.device().address().clone();
    guard.discover(&device, now);
    guard.subscribe_to_discovery(&device, now);
    pump(&mut guard, &mut pump_device, now);
    let _ = events(&mut guard);

    // Storing a value is no change of the entity.
    pump_device
        .modify_entity(
            &[1],
            |entity| {
                entity
                    .feature_mut(eebus::model::AddressFeature(1))
                    .unwrap()
                    .set_data(limit(1_000.0))
                    .unwrap();
            },
            now,
        )
        .unwrap();
    assert!(pump_device.poll_transmit().is_none());

    pump_device
        .modify_entity(
            &[1],
            |entity| {
                entity
                    .remove_feature(eebus::model::AddressFeature(1))
                    .expect("the LoadControl feature");
                entity.add_feature(LocalFeature::new(
                    3,
                    FeatureType::Measurement,
                    eebus::model::Role::Server,
                ))
            },
            now,
        )
        .unwrap()
        .unwrap();

    assert!(
        pump_device.relations().bindings().is_empty(),
        "the binding went with its feature"
    );
    let announced = pump_device.poll_transmit().expect("the announcement");
    let Some(CmdData::NodeManagementDetailedDiscoveryData(data)) =
        &announced.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0].data
    else {
        panic!("detailed discovery");
    };
    let mut changes: Vec<_> = data
        .feature_information
        .iter()
        .flatten()
        .filter_map(|entry| entry.description.as_ref())
        .map(|d| {
            let feature = d.feature_address.as_ref().and_then(|a| a.feature);
            (feature.unwrap().get(), d.last_state_change.unwrap())
        })
        .collect();
    changes.sort_by_key(|(feature, _)| *feature);
    assert_eq!(changes, [(1, Change::Removed), (3, Change::Added)]);

    guard.handle_datagram(&round_trip(&announced), now);
    pump(&mut guard, &mut pump_device, now);
    let remote = guard.peer(&device).unwrap();
    assert!(remote.feature_at(&target).is_none());
    assert!(
        remote.entity(&[1]).unwrap().features.len() == 2,
        "the untouched feature stayed"
    );
    assert!(
        remote
            .use_case("limitationOfPowerConsumption", "ControllableSystem")
            .is_none(),
        "and the use case anchored on the removed one is withdrawn"
    );
}

// ---- Requests under more than one counter -----------------------------------------

/// A retry goes out under a counter of its own, and still belongs to the first request.
#[test]
fn a_retry_is_traced_back_to_its_request_and_cancelled_with_it() {
    let now = Duration::ZERO;
    let mut guard = control_box();
    let request = guard.discover(heat_pump().device().address(), now)[0];
    while guard.poll_transmit().is_some() {}

    let retry = loop {
        let deadline = guard.poll_timeout().expect("a retry is due");
        guard.handle_timeout(deadline);
        let sent: Vec<MsgCounter> = core::iter::from_fn(|| guard.poll_transmit())
            .filter_map(|datagram| datagram.header.unwrap().msg_counter)
            .collect();
        if let Some(found) = sent
            .iter()
            .find(|counter| guard.request_for(**counter) == Some(request))
        {
            break *found;
        }
    };
    assert_ne!(retry, request);
    assert_eq!(guard.request_for(request), Some(request));

    guard.cancel_request(request);
    assert_eq!(guard.request_for(retry), None);
    assert!(
        !exhaust_retries(&mut guard).iter().any(|event| matches!(
            event,
            SpineEvent::RequestTimedOut { request: gone, .. } if *gone == request
        )),
        "a cancelled request is not given up on later"
    );
}

// ---- Restricted reads -------------------------------------------------------------

/// §5.3.4.7.1: several selectors in one filter pick what any of them picks.
#[test]
fn a_read_with_two_selectors_returns_both_entries() {
    use eebus::model::{Cmd, Filter};

    let now = Duration::ZERO;
    let guard = control_box();
    let mut meter = sub_meter();
    let target = meter.device().address_of(&[1], 1);
    meter
        .device_mut()
        .resolve_mut(&target)
        .unwrap()
        .set_data(measurements(&[(Some(1), 10), (Some(2), 20), (Some(3), 30)]))
        .unwrap();

    let read = command(
        &guard.device().address_of(&[1], 1),
        &target,
        1,
        CmdClassifier::Read,
        Cmd::read(Function::MeasurementListData).with_filter(
            Filter::partial()
                .select(measurement_selector(1))
                .select(measurement_selector(3)),
        ),
    );
    meter.handle_datagram(&round_trip(&read), now);
    let answer = meter.poll_transmit().expect("a reply");
    assert_eq!(
        answer.payload.unwrap().cmd.unwrap()[0].data,
        Some(measurements(&[(Some(1), 10), (Some(3), 30)]))
    );
}

// ---- Numbers as other stacks write them -------------------------------------------

/// A whole number written as a float is the whole number. One that is not whole is refused.
#[test]
fn an_integral_float_token_is_read_exactly() {
    let datagram = |number: &str| {
        format!(
            concat!(
                r#"{{"datagram":[{{"header":[{{"specificationVersion":"1.3.0"}},"#,
                r#"{{"addressSource":[{{"device":"d:_i:1_Tool"}},{{"entity":[1]}},{{"feature":1}}]}},"#,
                r#"{{"addressDestination":[{{"entity":[1]}},{{"feature":1}}]}},"#,
                r#"{{"msgCounter":7.0}},{{"cmdClassifier":"notify"}}]}},"#,
                r#"{{"payload":[{{"cmd":[[{{"measurementListData":[{{"measurementData":["#,
                r#"[{{"measurementId":1e0}},{{"value":[{{"number":{}}},{{"scale":0}}]}}]]}}]}}]]}}]}}]}}"#
            ),
            number
        )
    };
    let decoded: Datagram =
        eebus::model::from_json_str(&datagram("9.00719925474099e+15")).expect("decodes");
    assert_eq!(decoded.header.unwrap().msg_counter, Some(MsgCounter(7)));
    assert_eq!(
        decoded.payload.unwrap().cmd.unwrap()[0].data,
        Some(measurements(&[(Some(1), 9_007_199_254_740_990)]))
    );
    for refused in ["4200.5", "1e19", "1e-1"] {
        assert!(
            eebus::model::from_json_str(&datagram(refused)).is_err(),
            "{refused}"
        );
    }
}

// ---- Bounds and unions ------------------------------------------------------------

/// A list at its bound still takes updates of what it holds.
#[test]
fn a_full_list_can_still_be_updated() {
    use eebus::model::{Cmd, Filter};

    let now = Duration::ZERO;
    let mut guard = control_box();
    let mut meter = sub_meter_writeable();
    let (target, source) = bound_pair(&mut guard, &mut meter, now);
    let full: Vec<_> = (0..eebus::spine::MAX_LIST_ENTRIES as u32)
        .map(|id| (Some(id), 1))
        .collect();
    meter
        .device_mut()
        .resolve_mut(&target)
        .unwrap()
        .set_data(measurements(&full))
        .unwrap();

    let cmd = Cmd::with_data(measurements(&[(Some(3), 2)])).with_filter(Filter::partial());
    let write = command(&source, &target, 900, CmdClassifier::Write, cmd);
    meter.handle_datagram(&round_trip(&write), now);
    assert_eq!(answered(&mut meter), ErrorNumber::None);
}

/// A list longer than this device keeps is refused before it is merged, so its length costs
/// a count rather than a comparison of every entry with every other.
#[test]
fn an_oversized_partial_update_is_not_merged() {
    // 029-audit-hardening/SR-030
    use eebus::model::{Cmd, Filter};

    let baseline = measurements(&[(Some(1), 10)]);
    let entries: Vec<_> = (0..=eebus::spine::MAX_LIST_ENTRIES as u32)
        .map(|id| (Some(id), 1))
        .collect();
    let (events, held) = notified(vec![
        Cmd::with_data(baseline.clone()),
        Cmd::with_data(measurements(&entries)).with_filter(Filter::partial()),
    ]);
    assert!(matches!(events[1], SpineEvent::UpdateUnresolved { .. }));
    assert_eq!(held, Some(baseline));
}

/// The union holds for detailed discovery too: two feature types find both features.
#[test]
fn a_discovery_read_for_two_feature_types_returns_both() {
    use eebus::model::{
        Filter, FilterSelectors, NodeManagementDetailedDiscoveryDataSelectors as Selectors,
        NodeManagementDetailedDiscoveryDataSelectorsFeatureInformation as OfFeature,
    };

    let mut pump_device = heat_pump();
    let of_type = |feature_type| {
        FilterSelectors::NodeManagementDetailedDiscoveryDataSelectors(Selectors {
            feature_information: Some(OfFeature {
                feature_type: Some(feature_type),
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    let read = read_with(
        &control_box().device().address_of(&[1], 1),
        &node_management(pump_device.device().address()),
        Function::NodeManagementDetailedDiscoveryData,
        Filter::partial()
            .select(of_type(FeatureType::LoadControl))
            .select(of_type(FeatureType::DeviceDiagnosis)),
    );
    pump_device.handle_datagram(&read, Duration::ZERO);

    let answer = pump_device.poll_transmit().expect("a reply");
    let Some(CmdData::NodeManagementDetailedDiscoveryData(found)) =
        &answer.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0].data
    else {
        panic!("expected discovery data, saw {answer:?}");
    };
    assert_eq!(found.feature_information.as_ref().unwrap().len(), 2);
}

/// A use case comes and goes while its entity stays. Subscribers hear about it once per
/// change, and not at all when nothing changed.
#[test]
fn a_use_case_is_withdrawn_and_resumed_on_an_open_connection() {
    let now = Duration::ZERO;
    let (mut pump_side, mut guard) = (heat_pump(), control_box());
    let device = pump_side.device().address().clone();
    let pump_nm = node_management(&device);
    let guard_nm = node_management(guard.device().address());
    for function in [
        Function::NodeManagementDetailedDiscoveryData,
        Function::NodeManagementUseCaseData,
    ] {
        guard.read(&pump_nm, &guard_nm, function, now);
    }
    guard.request_subscription(&guard_nm, &pump_nm, now);
    pump(&mut guard, &mut pump_side, now);
    events(&mut guard);

    let role = &lpc::CONTROLLABLE_SYSTEM;
    let mut change = |scenarios: &[u32]| {
        let changed = pump_side.set_scenarios(&[1], role, scenarios, now);
        pump(&mut guard, &mut pump_side, now);
        let announced = guard
            .peer(&device)
            .unwrap()
            .use_case(role.name, "ControllableSystem")
            .map(|played| (1..=4).filter(|n| played.supports_scenario(*n)).collect());
        let updates = events(&mut guard)
            .iter()
            .filter(|event| matches!(event, SpineEvent::UseCasesUpdated { .. }))
            .count();
        (changed, updates, announced)
    };
    assert_eq!(change(&[]), (true, 1, None), "withdrawn");
    assert_eq!(change(&[]), (false, 0, None), "already");
    let all: Option<Vec<u32>> = Some(vec![1, 2, 3, 4]);
    assert_eq!(change(&[1, 2, 3, 4]), (true, 1, all.clone()));
    // Scenarios the use case does not define are nobody's to announce.
    assert_eq!(change(&[1, 2, 3, 4, 9]), (false, 0, all));

    assert!(
        !pump_side.set_available(&[1], role, false, now),
        "a server actor has no availability"
    );
    assert!(guard.set_available(&[1], &lpc::ENERGY_GUARD, false, now));
    assert!(!guard.set_available(&[1], &lpc::ENERGY_GUARD, false, now));
}
