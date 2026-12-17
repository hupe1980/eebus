//! The machinery shared by Limitation of Power Consumption and Production.
//!
//! LPC and LPP are the same use case pointed in opposite directions. Their technical
//! specifications are structurally identical — the same four scenarios, the same table
//! numbers, the same thirteen state transitions, the same 120-second heartbeat window and
//! two-to-twenty-four-hour failsafe duration — and their requirement identifiers differ
//! only in the prefix: [LPC-901] and [LPP-901] state the same rule. The 2026
//! implementation guides run in parallel too, down to the section numbers.
//!
//! So the state machine and the actor are written once here and pointed by
//! [`Direction`]. What differs between the two use cases is the direction announced in
//! the limit description, the wire sign of the active power limit, the failsafe key, and
//! the use-case descriptor. The application and state machine use magnitudes in watts.
//!
//! Use it through [`crate::usecases::lpc`] or [`crate::usecases::lpp`], which carry the
//! descriptors and the direction constant for their use case.
//!
//! **The application decides whether the appliance follows a limit.** The binding decides
//! who may write one, and nothing in EEBUS is finer than that. An appliance that may have
//! to refuse a limit — for self-protection, for safety, or by a policy such as a
//! plausibility floor — answers through
//! [`ControllableSystemActor::handle_event_with`], whose documentation sets out what §14a
//! EnWG leaves no discretion over.

use crate::model::{
    DeviceConfigurationKeyName, ElectricalConnectionCharacteristicType, EnergyDirection,
    ScaledNumber,
};
use crate::usecases::descriptor::names;

mod actor;
pub use actor::*;

mod audit;
pub use audit::*;

mod guard;
pub use guard::*;

mod state;
pub use state::*;

/// Which of the two limitation use cases an actor is playing.
///
/// Both state machines use nonnegative magnitudes. The direction determines the active
/// limit’s wire sign (§2.8.1: ≥ 0 for LPC, ≤ 0 for LPP), its description, and the failsafe
/// configuration key. See [Sign conventions](crate#sign-conventions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// Limitation of Power Consumption: how much the device may draw.
    ///
    /// The basis of §14a EnWG in Germany.
    Consumption,
    /// Limitation of Power Production: how much the device may feed in.
    ///
    /// The basis of EEG §9 (2023) in Germany.
    Production,
}

impl Direction {
    /// Converts between the SPINE active-limit sign and the local magnitude. Applying
    /// the same operation twice gives the original quantity. Multiplying the mantissa
    /// exactly also detects the one signed integer that has no positive counterpart.
    fn apply_limit_sign(self, value: ScaledNumber) -> Option<ScaledNumber> {
        match self {
            Self::Consumption => Some(value.canonical()),
            Self::Production => value.checked_mul(&ScaledNumber::whole(-1)),
        }
    }

    /// The `limitDirection` of the limit description (LPC/LPP Table 22).
    pub const fn energy_direction(self) -> EnergyDirection {
        match self {
            Self::Consumption => EnergyDirection::Consume,
            Self::Production => EnergyDirection::Produce,
        }
    }

    /// The `keyName` of the failsafe power limit ([LPC-021], [LPP-021]).
    ///
    /// The schema names both, so this is a variant rather than a string: a typo cannot
    /// reach the wire as an `Other` extension nobody recognises.
    pub const fn failsafe_limit_key(self) -> DeviceConfigurationKeyName {
        match self {
            Self::Consumption => DeviceConfigurationKeyName::FailsafeConsumptionActivePowerLimit,
            Self::Production => DeviceConfigurationKeyName::FailsafeProductionActivePowerLimit,
        }
    }

    /// The `characteristicType` of the device's own nominal maximum ([LPC/LPP-041]).
    ///
    /// LPC UC TS §2.6.4.1 and LPP §2.6.4.1: this value says what the appliance is
    /// physically able to draw or feed in, and it is for appliances only. An energy
    /// manager publishes [`contractual_max_characteristic`](Self::contractual_max_characteristic)
    /// instead — it has no single nameplate of its own, and the number an Energy Guard
    /// needs from it is what the customer's contract allows.
    pub const fn nominal_max_characteristic(self) -> ElectricalConnectionCharacteristicType {
        match self {
            Self::Consumption => ElectricalConnectionCharacteristicType::PowerConsumptionNominalMax,
            Self::Production => ElectricalConnectionCharacteristicType::PowerProductionNominalMax,
        }
    }

    /// The `characteristicType` of an energy manager's contractual maximum ([LPC/LPP-042]).
    ///
    /// The counterpart of [`nominal_max_characteristic`](Self::nominal_max_characteristic),
    /// and mutually exclusive with it: the specification says each SHALL only be used by
    /// the kind of actor it belongs to.
    pub const fn contractual_max_characteristic(self) -> ElectricalConnectionCharacteristicType {
        match self {
            Self::Consumption => {
                ElectricalConnectionCharacteristicType::ContractualConsumptionNominalMax
            }
            Self::Production => {
                ElectricalConnectionCharacteristicType::ContractualProductionNominalMax
            }
        }
    }

    /// The use-case name a device announces in `nodeManagementUseCaseData`.
    pub const fn use_case_name(self) -> &'static str {
        match self {
            Self::Consumption => names::LPC,
            Self::Production => names::LPP,
        }
    }

    /// The name of scenario 1, as the specification writes it.
    pub const fn scenario_one_name(self) -> &'static str {
        match self {
            Self::Consumption => "Control active power consumption limit",
            Self::Production => "Control active power production limit",
        }
    }
}

impl core::fmt::Display for Direction {
    /// `consumption` or `production`, as an operator's log line says it.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Consumption => "consumption",
            Self::Production => "production",
        })
    }
}

impl Direction {
    /// Both directions, consumption first.
    pub const ALL: [Self; 2] = [Self::Consumption, Self::Production];

    /// The prefix runtime signals are named with: `lpc` or `lpp`.
    ///
    /// The abbreviation the test specification uses, lowercased, which is what the
    /// laboratory's own tooling expects to see in a debug interface.
    pub const fn signal_prefix(self) -> &'static str {
        match self {
            Self::Consumption => "lpc",
            Self::Production => "lpp",
        }
    }
}

/// The `keyName` of the failsafe duration, which both use cases share
/// ([LPC-022], [LPP-022]).
pub const FAILSAFE_DURATION_MINIMUM_KEY: DeviceConfigurationKeyName =
    DeviceConfigurationKeyName::FailsafeDurationMinimum;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_directions_publish_what_their_specifications_ask_for() {
        assert_eq!(
            Direction::Consumption.failsafe_limit_key().as_str(),
            "failsafeConsumptionActivePowerLimit",
            "LPC Table 24"
        );
        assert_eq!(
            Direction::Production.failsafe_limit_key().as_str(),
            "failsafeProductionActivePowerLimit",
            "LPP Table 24"
        );
        assert_eq!(
            FAILSAFE_DURATION_MINIMUM_KEY.as_str(),
            "failsafeDurationMinimum",
            "shared by both, LPC/LPP Table 24"
        );
        assert_eq!(
            Direction::Consumption.energy_direction(),
            EnergyDirection::Consume
        );
        assert_eq!(
            Direction::Production.energy_direction(),
            EnergyDirection::Produce
        );
    }
}
