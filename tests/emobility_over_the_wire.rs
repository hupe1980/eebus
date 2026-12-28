//! The e-mobility family, over the SPINE engine.
//!
//! `opev_over_the_wire.rs` drives one use case in detail. This file checks the parts that
//! only appear when the family is taken together: that a car's commissioning data reaches
//! an energy manager through discovery and reads, that the two curtailment use cases stay
//! distinguishable on one connection, and that what a car measures can be checked against
//! what it was told.

use core::time::Duration;

use eebus::model::{
    CmdData, DeviceType, ElectricalConnectionPhaseName as Phase, EntityType, Function,
};
use eebus::spine::{Engine, LocalDevice, LocalEntity, SpineEvent, node_management};
use eebus::usecases::emobility::{charging, evcc, evcem, evsoc, opev, oscev};
use eebus::usecases::monitoring::{Measurand, Quantity, Readings};

/// A car and an energy manager, exchanging real datagrams over a virtual clock.
struct Link {
    car: Engine,
    manager: Engine,
    now: Duration,
}

impl Link {
    fn new() -> Self {
        // The car sits under the wallbox, as EVCC scenario 1 describes: entity [1] is the
        // EVSE, entity [1, 1] is the EV that appeared when it was plugged in.
        let mut car_device =
            LocalDevice::new("i:46925", "Wallbox-1", DeviceType::ChargingStation).unwrap();
        car_device
            .add_entity(LocalEntity::new([1], EntityType::EVSE))
            .unwrap();
        car_device
            .add_entity(
                LocalEntity::new([1, 1], EntityType::EV)
                    .with_feature(evcc::device_configuration_feature(1))
                    .with_feature(evcc::identification_feature(2))
                    .with_feature(evcc::device_classification_feature(3))
                    .with_feature(charging::load_control_feature(4))
                    .with_feature(evcc::electrical_connection_feature(5))
                    .with_feature(evcc::device_diagnosis_feature(6)),
            )
            .unwrap();

        let mut car = Engine::new(car_device);
        car.add_use_case([1, 1], 1, &evcc::EV);
        car.add_use_case([1, 1], 4, &opev::EV);
        car.add_use_case([1, 1], 4, &oscev::EV);

        let mut manager_device =
            LocalDevice::new("i:46925", "CEM-1", DeviceType::EnergyManagementSystem).unwrap();
        manager_device
            .add_entity(LocalEntity::new([1], EntityType::CEM))
            .unwrap();
        let mut manager = Engine::new(manager_device);
        manager.add_use_case([1], 0, &evcc::CEM);

        Self {
            car,
            manager,
            now: Duration::ZERO,
        }
    }

    /// Discovery both ways, so each side knows what the other is.
    fn discover(&mut self) {
        let car_nm = node_management(self.car.device().address());
        let manager_nm = node_management(self.manager.device().address());
        for function in [
            Function::NodeManagementDetailedDiscoveryData,
            Function::NodeManagementUseCaseData,
        ] {
            self.manager
                .read(&car_nm, &manager_nm, function.clone(), self.now);
            self.car.read(&manager_nm, &car_nm, function, self.now);
        }
        self.settle();
    }

    fn settle(&mut self) {
        for _ in 0..64 {
            let mut moved = false;
            while let Some(datagram) = self.manager.poll_transmit() {
                self.car.handle_datagram(&datagram, self.now);
                moved = true;
            }
            while let Some(datagram) = self.car.poll_transmit() {
                self.manager.handle_datagram(&datagram, self.now);
                moved = true;
            }
            while self.car.poll_event().is_some() {
                moved = true;
            }
            if !moved {
                return;
            }
        }
        panic!("the exchange did not settle");
    }

    /// Reads one function off the car and returns every reply that has arrived.
    ///
    /// Every reply, not the first: the manager's event queue also holds the discovery
    /// replies, and taking the first match would hand back whichever of them happened to
    /// be at the front.
    fn read(&mut self, feature: u32, function: Function) -> Vec<CmdData> {
        let source = self.manager.device().address_of(&[1], 0);
        let target = self.car.device().address_of(&[1, 1], feature);
        self.manager.read(&target, &source, function, self.now);
        self.settle();

        core::iter::from_fn(|| self.manager.poll_event())
            .filter_map(|event| match event {
                SpineEvent::ReplyReceived { data, .. } => Some(data),
                _ => None,
            })
            .collect()
    }
}

/// The car publishes what it is, and the manager reads it back — the whole of EVCC's
/// scenarios 2 to 7 over the wire.
#[test]
fn a_car_describes_itself_and_the_manager_learns_it() {
    let mut link = Link::new();

    let profile = evcc::EvProfile::new()
        .communication_standard(evcc::CommunicationStandard::Iso15118Ed2)
        .asymmetric_charging(true)
        .identification(evcc::EvIdentification::eui48("AA-BB-CC-DD-EE-FF"))
        .charging_power(1_400.0, 11_000.0)
        .asleep(false);

    // What the car serves.
    for (feature, payload) in [
        (1, profile.key_descriptions()),
        (1, profile.key_values()),
        (2, profile.identification_data()),
        (5, profile.power_parameter_description()),
        (5, profile.power_limits()),
        (6, profile.state_data()),
    ] {
        let address = link.car.device().address_of(&[1, 1], feature);
        link.car
            .device_mut()
            .resolve_mut(&address)
            .expect("the feature exists")
            .set_data(payload)
            .expect("a payload the feature serves");
    }
    link.discover();

    // What the manager reads.
    let mut reader = evcc::EvReader::new();
    for (feature, function) in [
        // The descriptions first, because they are what say which of *this car's*
        // identifiers is which. Reading the values alone leaves them unaddressable.
        (1, Function::DeviceConfigurationKeyValueDescriptionListData),
        (
            5,
            Function::ElectricalConnectionParameterDescriptionListData,
        ),
        (1, Function::DeviceConfigurationKeyValueListData),
        (2, Function::IdentificationListData),
        (5, Function::ElectricalConnectionPermittedValueSetListData),
        (6, Function::DeviceDiagnosisStateData),
    ] {
        let replies = link.read(feature, function.clone());
        assert!(!replies.is_empty(), "no reply to {function:?}");
        for reply in &replies {
            reader.apply(reply);
        }
    }
    let learned = reader.profile();

    assert_eq!(
        learned.communication_standard,
        Some(evcc::CommunicationStandard::Iso15118Ed2)
    );
    assert!(learned.supports_data_exchange(), "so EVSOC may be asked");
    assert_eq!(learned.asymmetric_charging, Some(true));
    assert_eq!(
        learned.identification,
        Some(evcc::EvIdentification::eui48("AA-BB-CC-DD-EE-FF"))
    );
    assert!(
        learned
            .identification
            .as_ref()
            .is_some_and(|id| id.is_well_formed())
    );
    assert_eq!(learned.charging_power, Some((1_400.0, Some(11_000.0))));
    assert_eq!(learned.asleep, Some(false));
}

/// A car announcing both curtailment use cases stays legible: discovery finds each of them
/// under its own name, and the descriptions differ in exactly the two elements that decide
/// whether the ceiling is a fuse or an offer.
#[test]
fn the_two_curtailment_use_cases_are_told_apart_on_one_connection() {
    let mut link = Link::new();
    link.discover();

    let device = link.car.device().address().clone();
    let remote = link.manager.peer(&device).expect("the car");

    let cars = charging::locate_all(remote);
    assert_eq!(cars.len(), 1, "one car, however many use cases it plays");
    assert_eq!(cars[0].purposes, [opev::PURPOSE, oscev::PURPOSE]);

    let obligation = charging::limit_descriptions(opev::PURPOSE, &charging::PHASES);
    let recommendation = charging::limit_descriptions(oscev::PURPOSE, &charging::PHASES);
    assert_ne!(obligation, recommendation);

    let CmdData::LoadControlLimitDescriptionListData(list) = &obligation else {
        unreachable!("built above");
    };
    let entry = &list.load_control_limit_description_data.as_ref().unwrap()[0];
    assert_eq!(
        entry.limit_category.as_ref().map(|c| c.as_str()),
        Some("obligation")
    );
    assert_eq!(
        entry.scope_type.as_ref().map(|s| s.as_str()),
        Some("overloadProtection")
    );

    let CmdData::LoadControlLimitDescriptionListData(list) = &recommendation else {
        unreachable!("built above");
    };
    let entry = &list.load_control_limit_description_data.as_ref().unwrap()[0];
    assert_eq!(
        entry.limit_category.as_ref().map(|c| c.as_str()),
        Some("recommendation")
    );
    assert_eq!(
        entry.scope_type.as_ref().map(|s| s.as_str()),
        Some("selfConsumption")
    );
}

/// What EVCEM is for: a manager that limited a car to 6 A on phase B can see that it took
/// 6 A on phase B, rather than believing its own write.
#[test]
fn evcem_makes_a_curtailment_checkable_rather_than_asserted() {
    let mut car = evcem::monitored_unit()
        .with(Measurand::on(Quantity::Current, Phase::A))
        .with(Measurand::on(Quantity::Current, Phase::B))
        .with(Measurand::unphased(Quantity::EnergyCharged));

    // The manager wrote 16 A on A and 6 A on B; this is what the car actually drew.
    car.set(&Measurand::on(Quantity::Current, Phase::A), 15.9);
    car.set(&Measurand::on(Quantity::Current, Phase::B), 6.0);
    car.set(&Measurand::unphased(Quantity::EnergyCharged), 8_400.0);

    let mut readings = Readings::new();
    readings.describe(&car.measurement_descriptions());
    readings.describe(&car.parameter_descriptions());
    readings.apply(&car.measurements());

    let written = charging::ChargingCurrents::new(16.0, 6.0, 0.0);
    for (phase, wrote) in [(Phase::A, written.a), (Phase::B, written.b)] {
        let drew = readings
            .value(&Measurand::on(Quantity::Current, phase.clone()))
            .expect("the car measured this phase");
        let wrote = wrote.expect("the manager wrote this phase");
        assert!(
            drew <= wrote + 0.1,
            "the car drew {drew} A where it was allowed {wrote} A"
        );
    }
    assert_eq!(
        readings.value(&Measurand::unphased(Quantity::EnergyCharged)),
        Some(8_400.0)
    );
}

/// EVSOC over EVCC: the battery may only be asked about once the car has said it has a
/// data link to ask over.
#[test]
fn a_car_without_a_data_link_is_not_asked_about_its_battery() {
    let pilot_wire =
        evcc::EvProfile::new().communication_standard(evcc::CommunicationStandard::Iec61851);
    assert!(
        !pilot_wire.supports_data_exchange(),
        "a pilot wire carries a current and no questions"
    );

    let iso =
        evcc::EvProfile::new().communication_standard(evcc::CommunicationStandard::Iso15118Ed2);
    assert!(iso.supports_data_exchange());

    // And what it would be asked, once it can be.
    let mut car = evsoc::monitored_unit().with(Measurand::unphased(Quantity::StateOfCharge));
    car.set(&Measurand::unphased(Quantity::StateOfCharge), 40.0);
    let mut readings = Readings::new();
    readings.describe(&car.measurement_descriptions());
    readings.describe(&car.parameter_descriptions());

    readings.apply(&car.measurements());
    let capacity = evsoc::read_nominal_capacity(&evsoc::nominal_capacity(77_000.0));
    let battery = evsoc::Battery::of(&readings, capacity);
    assert_eq!(battery.energy_to_full(), Some(46_200.0));
}

/// [F5] The summary goes the other way: the manager writes it into the wallbox.
///
/// Every other use case in this family has the wallbox serving and the manager reading.
/// EVCS inverts it — the EVSE serves a **writeable** `Bill` and the Energy Broker fills it
/// in, because only the manager knows what the roof was producing and what the tariff was.
/// This is that write over real datagrams, plus the wallbox asking for it with
/// `updateRequired` [EVCS-009] and setting the flag back once it has arrived.
#[test]
fn the_energy_broker_writes_a_charging_summary_into_the_wallbox() {
    use eebus::model::Currency;
    use eebus::usecases::emobility::evcs::{self, ChargingSummary, Period, Share};

    let now = Duration::ZERO;

    // The wallbox: an EVSE entity with the one feature this use case needs.
    let mut evse_device =
        LocalDevice::new("i:46925", "Wallbox-2", DeviceType::ChargingStation).unwrap();
    evse_device
        .add_entity(LocalEntity::new([1], EntityType::EVSE).with_feature(evcs::bill_feature(1)))
        .unwrap();
    let bill = evse_device.address_of(&[1], 1);
    let mut evse = Engine::new(evse_device);
    evse.add_use_case([1], 1, &evcs::EVSE);
    // The wallbox is asking: the session just ended and it wants the numbers.
    for payload in [
        evcs::summary_description(true),
        evcs::summary_constraints(2),
    ] {
        evse.device_mut()
            .resolve_mut(&bill)
            .expect("the feature")
            .set_data(payload)
            .expect("publishable");
    }

    // The manager: one `Generic` client feature, as the LPC IG §3.3 asks for.
    let mut manager_device =
        LocalDevice::new("i:46925", "CEM-2", DeviceType::EnergyManagementSystem).unwrap();
    manager_device
        .add_entity(
            LocalEntity::new([1], EntityType::CEM)
                .with_feature(eebus::usecases::limitation::client_feature(1)),
        )
        .unwrap();
    let client = manager_device.address_of(&[1], 1);
    let mut manager = Engine::new(manager_device);
    // This CEM entity is the Energy Guard too, so §3.2.2.1 names the actor `CEM`.
    manager.add_use_case([1], 1, &evcs::CEM);

    let settle = |manager: &mut Engine, evse: &mut Engine| {
        for _ in 0..64 {
            let mut moved = false;
            while let Some(datagram) = manager.poll_transmit() {
                evse.handle_datagram(&datagram, now);
                moved = true;
            }
            while let Some(datagram) = evse.poll_transmit() {
                manager.handle_datagram(&datagram, now);
                moved = true;
            }
            if !moved {
                return;
            }
        }
        panic!("the exchange did not settle");
    };

    // Discovery, then the description read that says which `billId` and whether the
    // wallbox is asking.
    let evse_nm = node_management(evse.device().address());
    let manager_nm = node_management(manager.device().address());
    for function in [
        Function::NodeManagementDetailedDiscoveryData,
        Function::NodeManagementUseCaseData,
    ] {
        manager.read(&evse_nm, &manager_nm, function, now);
    }
    settle(&mut manager, &mut evse);

    let device = evse.device().address().clone();
    let remote = manager.peer(&device).expect("the wallbox");
    let peer = evcs::locate(remote).expect("a wallbox that serves a Bill");
    assert_eq!(peer.bill, bill);
    assert_eq!(
        remote
            .use_cases
            .iter()
            .find(|u| u.name.as_str() == evcs::NAME)
            .map(|u| u.actor.as_str()),
        Some(evcs::EVSE_ACTOR),
    );

    manager.read(
        &peer.bill.clone(),
        &client,
        Function::BillDescriptionListData,
        now,
    );
    settle(&mut manager, &mut evse);
    let described = core::iter::from_fn(|| manager.poll_event())
        .filter_map(|event| match event {
            SpineEvent::ReplyReceived { resolved, .. } => evcs::find_summary(&resolved),
            _ => None,
        })
        .next()
        .expect("the wallbox published its bill description");
    assert_eq!(
        described,
        (evcs::BILL_ID, true),
        "the wallbox is asking for the summary [EVCS-009]"
    );

    // A binding first: the guide requires one before a client may write.
    manager.request_binding(&client, &peer.bill.clone(), now);
    settle(&mut manager, &mut evse);
    assert!(
        evse.relations().is_bound(&client, &peer.bill),
        "the wallbox granted it"
    );

    // 18 kWh at €4.20, three quarters of it off the roof.
    let summary = ChargingSummary::new(
        Period::since(Duration::from_secs(3 * 3_600)),
        18_000.0,
        4.20,
        Currency::EUR,
        Share::new(25.0, 90.0),
        Share::new(75.0, 10.0),
    )
    .for_bill(described.0);
    let request = manager.write(&peer.bill.clone(), &client, summary.write(), false, now);
    settle(&mut manager, &mut evse);

    // The wallbox acknowledged it, and holds it.
    let accepted = core::iter::from_fn(|| manager.poll_event()).any(|event| {
        matches!(
            event,
            SpineEvent::ResultReceived { request: held, error }
                if held == request && error == eebus::spine::ErrorNumber::None
        )
    });
    assert!(accepted, "the write was acknowledged");

    let held = evse
        .device()
        .resolve(&bill)
        .and_then(|feature| feature.data(&Function::BillListData))
        .cloned()
        .expect("the wallbox stored it");
    let read = ChargingSummary::read(&held).expect("a charging summary");
    assert_eq!(read.energy_wh, 18_000.0);
    assert_eq!(read.grid_energy_wh(), Some(4_500.0));
    assert!((read.self_produced_cost().unwrap() - 0.42).abs() < 1e-9);
    assert!(read.shares_add_up());
    assert_eq!(read, summary);

    // Table 6: having been written, the wallbox stops asking.
    evse.device_mut()
        .resolve_mut(&bill)
        .expect("the feature")
        .set_data(evcs::summary_description(false))
        .expect("publishable");
    let described = evse
        .device()
        .resolve(&bill)
        .and_then(|feature| feature.data(&Function::BillDescriptionListData))
        .cloned()
        .expect("a description");
    assert_eq!(evcs::find_summary(&described), Some((evcs::BILL_ID, false)));
}

/// A wallbox with two sockets has a car on each, and a peer that names no entity in its
/// use case announcement (SPINE 1.1.1) means every car that has the features.
#[test]
fn a_wallbox_with_two_sockets_has_two_cars() {
    use eebus::spine::{LocalUseCase, RemoteDevice, detailed_discovery, use_case_data};

    let mut wallbox =
        LocalDevice::new("i:46925", "Wallbox-3", DeviceType::ChargingStation).unwrap();
    for socket in [1, 2] {
        wallbox
            .add_entity(LocalEntity::new([socket], EntityType::EVSE))
            .unwrap();
        wallbox
            .add_entity(
                LocalEntity::new([socket, 1], EntityType::EV)
                    .with_feature(charging::load_control_feature(1))
                    .with_feature(charging::electrical_connection_feature(2)),
            )
            .unwrap();
    }
    let mut announced = use_case_data(
        &wallbox,
        &[
            LocalUseCase::new([1, 1], 1, &opev::EV),
            LocalUseCase::new([2, 1], 1, &opev::EV),
        ],
    );
    for named in [true, false] {
        if !named {
            for entry in announced.use_case_information.iter_mut().flatten() {
                entry.address = None;
            }
        }
        let mut remote = RemoteDevice::default();
        remote.apply_detailed_discovery(&detailed_discovery(&wallbox));
        remote.apply_use_case_data(&announced);

        let cars: Vec<Vec<u32>> = charging::locate_all(&remote)
            .into_iter()
            .map(|car| car.unit.entity)
            .collect();
        assert_eq!(cars, [[1, 1], [2, 1]], "named: {named}");
    }
}

/// A car plays five use cases on one `Measurement`, one `ElectricalConnection` and one
/// `LoadControl` feature (§3.2.1.2 allows one of each). Whatever the order they publish in,
/// each keeps its entries.
#[test]
fn every_use_case_of_a_car_shares_its_features() {
    use eebus::spine::Operations;
    use eebus::usecases::publish_entries;

    let current = Measurand::on(Quantity::Current, Phase::A);
    let energy = Measurand::unphased(Quantity::EnergyCharged);
    let charge = Measurand::unphased(Quantity::StateOfCharge);
    let mut drawing = evcem::monitored_unit()
        .with(current.clone())
        .with(energy.clone());
    drawing.set(&current, 15.8);
    drawing.set(&energy, 8_400.0);
    let mut battery = evsoc::monitored_unit().with(charge.clone());
    battery.set(&charge, 40.0);
    let profile = evcc::EvProfile::new().charging_power(1_400.0, 11_000.0);

    for reversed in [false, true] {
        let mut device =
            LocalDevice::new("i:46925", "Wallbox-4", DeviceType::ChargingStation).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::EV)
                    .with_feature(charging::load_control_feature(1))
                    .with_feature(evsoc::characteristic_feature(2).with_function(
                        Function::ElectricalConnectionPermittedValueSetListData,
                        Operations::read(),
                    ))
                    .with_feature(drawing.measurement_feature(3)),
            )
            .unwrap();
        let [load_control, electrical, measurement] =
            [1, 2, 3].map(|feature| device.address_of(&[1], feature));
        let mut car = Engine::new(device);

        let actor = charging::EvActor::new(
            load_control.clone(),
            electrical.clone(),
            charging::PHASES,
            (6.0, 16.0),
        )
        .with_overload_protection(charging::ChargingCurrents::same(6.0), Duration::ZERO)
        .with_self_consumption(Duration::ZERO);
        type Publisher<'a> = Box<dyn Fn(&mut Engine) + 'a>;
        let mut publishers: Vec<Publisher> = vec![
            Box::new(|car| actor.publish(car, Duration::ZERO)),
            Box::new(|car| drawing.publish(car, &electrical, &measurement)),
            Box::new(|car| battery.publish(car, &electrical, &measurement)),
            Box::new(|car| {
                publish_entries(car, &electrical, evsoc::nominal_capacity(77_000.0));
            }),
            Box::new(|car| {
                publish_entries(car, &electrical, profile.power_parameter_description());
                publish_entries(car, &electrical, profile.power_limits());
            }),
        ];
        if reversed {
            publishers.reverse();
        }
        for publish in &publishers {
            publish(&mut car);
        }

        // Read back as a manager does, each use case by its own reader.
        let served = |feature, function: Function| {
            car.device()
                .resolve(feature)
                .and_then(|feature| feature.data(&function))
                .cloned()
                .expect("published")
        };
        let parameters = served(
            &electrical,
            Function::ElectricalConnectionParameterDescriptionListData,
        );
        let permitted = served(
            &electrical,
            Function::ElectricalConnectionPermittedValueSetListData,
        );
        let limits = served(&load_control, Function::LoadControlLimitDescriptionListData);

        for purpose in [opev::PURPOSE, oscev::PURPOSE] {
            let mut known = charging::PhaseLimits::new();
            known.learn(&limits, purpose);
            known.learn(&parameters, purpose);
            assert_eq!(known.phases().len(), 3);
            assert_eq!(
                charging::read_permitted_range(&permitted, &known),
                charging::ChargingBand::uniform(6.0, 16.0)
            );
        }
        let mut reader = evcc::EvReader::new();
        reader.apply(&parameters);
        reader.apply(&permitted);
        assert_eq!(
            reader.profile().charging_power,
            Some((1_400.0, Some(11_000.0)))
        );
        let mut readings = Readings::new();
        readings.describe(&served(
            &measurement,
            Function::MeasurementDescriptionListData,
        ));
        readings.describe(&parameters);
        readings.apply(&served(&measurement, Function::MeasurementListData));
        assert_eq!(readings.value(&current), Some(15.8));
        assert_eq!(readings.value(&energy), Some(8_400.0));
        assert_eq!(readings.value(&charge), Some(40.0));
        assert_eq!(
            evsoc::read_nominal_capacity(&served(
                &electrical,
                Function::ElectricalConnectionCharacteristicListData
            )),
            Some(77_000.0)
        );
    }
}
