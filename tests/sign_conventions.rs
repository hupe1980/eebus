//! The sign of a known consumption and a known production, through every use case that
//! writes power, as it goes on the wire.
//!
//! The crate documentation states the rule once, in *Sign conventions*. This file is what
//! holds the table to the code: a row that drifts from what the encoders do fails here, and
//! a converter's "known consumption, known feed-in" test can cite both.
//!
//! 021-trustworthy-edges/SR-022, 021-trustworthy-edges/SR-025.

use core::time::Duration;

use eebus::model::{
    CmdData, ElectricalConnectionVoltageType, EnergyDirection, LoadControlLimitListData,
    ScaledNumber,
};
use eebus::usecases::cob::{self, SetpointWrite};
use eebus::usecases::limitation::{
    self, ControllableSystem, CsConfig, LimitWrite, LocalDecision, NominalMax, Systems,
};
use eebus::usecases::monitoring::{Measurand, MonitoredUnit, Quantity};
use eebus::usecases::{lpc, lpp, mob, mps};

const NOW: Duration = Duration::from_secs(2);

/// The active limit a Controllable System publishes after accepting a 4 000 W request.
fn active_limit_on_the_wire(direction: limitation::Direction) -> ScaledNumber {
    let mut cs = ControllableSystem::new(
        CsConfig::new(1_000.0, Duration::from_secs(2 * 3_600)).with_nominal_max(10_000.0),
        Duration::ZERO,
    )
    .unwrap();
    cs.on_heartbeat(Duration::from_secs(1));
    assert!(
        cs.on_limit_write(&LimitWrite::active(4_000.0), LocalDecision::Apply, NOW)
            .is_accepted()
    );
    let CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(entries),
    }) = limitation::limit_data(&Systems::one(direction, cs), NOW)
    else {
        panic!("a limit list");
    };
    entries[0].value.expect("an active limit carries its value")
}

/// [LPC-001]: "positive values indicate consumption … SHALL always be greater than or equal
/// to zero". [LPP-001]: "negative values indicate production … SHALL always be lower than
/// or equal to zero". Both APIs take the same nonnegative magnitude.
#[test]
fn a_4000_w_limit_is_positive_for_consumption_and_negative_for_production() {
    assert_eq!(
        active_limit_on_the_wire(lpc::DIRECTION),
        ScaledNumber::whole(4_000)
    );
    assert_eq!(
        active_limit_on_the_wire(lpp::DIRECTION),
        ScaledNumber::whole(-4_000)
    );
}

/// [LPC-010], [LPP-010]: the failsafe limit and the nominal maximum are magnitudes, positive
/// in both directions. Only the *active* production limit carries the minus sign.
#[test]
fn failsafe_and_nominal_max_are_positive_in_both_directions() {
    let cs = ControllableSystem::new(
        CsConfig::new(1_000.0, Duration::from_secs(2 * 3_600)).with_nominal_max(10_000.0),
        Duration::ZERO,
    )
    .unwrap();
    for direction in [lpc::DIRECTION, lpp::DIRECTION] {
        let systems = Systems::one(direction, cs.clone());
        assert_eq!(
            limitation::read_constraints(&limitation::constraints(&systems), direction),
            Some(NominalMax::Device(ScaledNumber::whole(10_000))),
        );
        let CmdData::DeviceConfigurationKeyValueListData(list) =
            limitation::failsafe_values(&systems)
        else {
            panic!("failsafe values");
        };
        let failsafe = list
            .device_configuration_key_value_data
            .iter()
            .flatten()
            .find_map(|entry| entry.value.as_ref()?.scaled_number)
            .expect("the failsafe limit");
        assert_eq!(failsafe, ScaledNumber::whole(1_000));
    }
}

/// [COB-001/1]: "positive values indicate consumption, negative values indicate
/// production". Charging at 3 kW is +3 000 W, discharging at 3 kW is −3 000 W, and the wire
/// carries the value as given — there is no direction to flip.
#[test]
fn a_cob_setpoint_goes_on_the_wire_with_its_passive_sign() {
    for (watts, wire) in [(3_000.0, 3_000), (-3_000.0, -3_000)] {
        let CmdData::SetpointListData(list) =
            cob::setpoint_write_data(&SetpointWrite::active(watts), cob::POWER_SETPOINT_ID)
        else {
            panic!("a setpoint list");
        };
        let value = list.setpoint_data.unwrap()[0].value.expect("a value");
        assert_eq!(value.to_i64(), Some(wire));
    }
}

/// Every monitoring use case applies the load convention ([MPC-001], [MGCP-001],
/// [MOB-001], [MOI-001], [MPS-001]), which `positiveEnergyDirection: consume` says on the
/// wire, and a producing unit publishes the negative number it was given.
#[test]
fn monitored_units_publish_the_load_convention() {
    for unit in [
        MonitoredUnit::new(1).with(Measurand::total_power()),
        mps::monitored_unit(1).with(Measurand::unphased(Quantity::DcPower)),
    ] {
        let CmdData::ElectricalConnectionDescriptionListData(list) = unit.connection_description()
        else {
            panic!("a connection description");
        };
        let entry = &list.electrical_connection_description_data.unwrap()[0];
        assert_eq!(
            entry.positive_energy_direction,
            Some(EnergyDirection::Consume)
        );
    }
}

/// 021-trustworthy-edges/SR-025: a battery and a PV string are direct-current connections
/// (MOB TS §3, MPS TS §3: `powerSupplyType "dc"`, `voltageType "dc"`); a consumer is not.
#[test]
fn direct_current_units_say_so_on_the_wire() {
    let cases: [(MonitoredUnit, ElectricalConnectionVoltageType); 3] = [
        (
            mps::monitored_unit(1).with(Measurand::unphased(Quantity::DcPower)),
            ElectricalConnectionVoltageType::Dc,
        ),
        (
            mob::monitored_unit(1)
                .with(Measurand::unphased(Quantity::DcPower))
                .with(Measurand::unphased(Quantity::StateOfCharge)),
            ElectricalConnectionVoltageType::Dc,
        ),
        (
            MonitoredUnit::new(1).with(Measurand::total_power()),
            ElectricalConnectionVoltageType::Ac,
        ),
    ];
    for (unit, expected) in cases {
        let CmdData::ElectricalConnectionDescriptionListData(list) = unit.connection_description()
        else {
            panic!("a connection description");
        };
        assert_eq!(
            list.electrical_connection_description_data.unwrap()[0].power_supply_type,
            Some(expected.clone())
        );
        let CmdData::ElectricalConnectionParameterDescriptionListData(params) =
            unit.parameter_descriptions()
        else {
            panic!("parameter descriptions");
        };
        for parameter in params
            .electrical_connection_parameter_description_data
            .unwrap()
        {
            assert_eq!(parameter.voltage_type, Some(expected.clone()));
        }
    }
}
