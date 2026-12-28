//! LPC and LPP over the wire: the actor between the state machine and the engine.
//!
//! [`ControllableSystem`] decides *what* a system does with a limit; this module decides
//! *how* that reaches the wire — which features to build, how to read a
//! `loadControlLimitListData` write as a [`LimitWrite`], and which acknowledgement to
//! send back.
//!
//! One [`ControllableSystemActor`] is one appliance. It serves LPC, LPP or both from one
//! `LoadControl` and one `DeviceConfiguration` feature, as SPINE's one feature per type and
//! entity requires: a [`ControllableSystem`] per [`Direction`], one Energy Guard, one
//! heartbeat and one Failsafe Duration Minimum.

use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use crate::model::{
    CmdData, DeviceConfigurationKeyId, DeviceConfigurationKeyValueData,
    DeviceConfigurationKeyValueDescriptionData, DeviceConfigurationKeyValueDescriptionListData,
    DeviceConfigurationKeyValueListData, DeviceConfigurationKeyValueValue,
    DeviceDiagnosisHeartbeatData, ElectricalConnectionCharacteristicContext,
    ElectricalConnectionCharacteristicData, ElectricalConnectionCharacteristicId,
    ElectricalConnectionCharacteristicListData, ElectricalConnectionCharacteristicType,
    ElectricalConnectionId, ElectricalConnectionParameterId, FeatureAddress, FeatureType, Function,
    LoadControlCategory, LoadControlLimitData, LoadControlLimitDescriptionData,
    LoadControlLimitDescriptionListData, LoadControlLimitId, LoadControlLimitListData,
    LoadControlLimitType, MeasurementId, Role, ScaledNumber, ScopeType, UnitOfMeasurement,
};
use crate::spine::{Engine, HeartbeatProducer, LocalFeature, Operations, SpineEvent};

use super::audit::{AuditLog, LimitRecord};
use super::state::{
    ControllableSystem, LimitWrite, LimitationState, LocalDecision, NackReason, WriteOutcome,
};
use super::{Direction, FAILSAFE_DURATION_MINIMUM_KEY};

/// The `limitId` **this** implementation publishes a direction's active power limit under.
///
/// The specification's placeholder `<l1#1>` leaves the number to the device, so this is a
/// local choice and nothing else. **It is not a number to address a peer by**: a client
/// finds a peer's limit with [`resolve_writable_limit`], which matches on the elements the
/// specification does fix. An Energy Guard that assumed this numbering could write a
/// consumption limit into a peer's production limit, and be acknowledged for it.
pub const fn limit_id(direction: Direction) -> LoadControlLimitId {
    LoadControlLimitId(match direction {
        Direction::Consumption => 1,
        Direction::Production => 2,
    })
}

/// The `measurementId` the limit description points at.
///
/// The implementation guides §3.4 make this element mandatory whether or not a
/// matching measurand exists: a description without it is invalid, and where the device
/// has no `Measurement` feature the guide asks for a high number no measurand uses.
pub const MEASUREMENT_ID: MeasurementId = MeasurementId(1);

/// The `keyId` **this** implementation publishes a direction's failsafe limit under.
///
/// A local choice, like [`limit_id`]: the fixed element is the `keyName`. Address a peer's
/// key with [`addressing::find_key_id`](crate::usecases::addressing::find_key_id).
pub const fn failsafe_limit_key_id(direction: Direction) -> DeviceConfigurationKeyId {
    DeviceConfigurationKeyId(match direction {
        Direction::Consumption => 1,
        Direction::Production => 3,
    })
}

/// The `keyId` **this** implementation publishes the Failsafe Duration Minimum under, which
/// is one data point for both directions (LPP UC TS §2.7.1).
pub const FAILSAFE_DURATION_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(2);

/// The `electricalConnectionId` the constraints of scenario 4 are published under.
///
/// LPC/LPP Table 27 requires this to be the *same* identifier the device uses for MPC's
/// `<ec1#1>`, where it implements MPC as well, so that an Energy Guard reading both sees
/// one electrical connection rather than two. [`crate::usecases::monitoring`] numbers
/// its connection the same way.
pub const ELECTRICAL_CONNECTION_ID: ElectricalConnectionId = ElectricalConnectionId(1);

/// The `parameterId` of the constraints, likewise shared with MPC.
pub const PARAMETER_ID: ElectricalConnectionParameterId = ElectricalConnectionParameterId(1);

/// The `characteristicId` of a direction's nominal maximum.
pub const fn characteristic_id(direction: Direction) -> ElectricalConnectionCharacteristicId {
    ElectricalConnectionCharacteristicId(match direction {
        Direction::Consumption => 1,
        Direction::Production => 2,
    })
}

/// The state machines one appliance runs, one for each direction it can be limited in.
///
/// What a feature publishes is a whole list, so everything built here covers every
/// direction served.
#[derive(Clone, Debug, Default)]
pub struct Systems {
    consumption: Option<ControllableSystem>,
    production: Option<ControllableSystem>,
}

impl Systems {
    /// `system`, limited in `direction` alone.
    pub fn one(direction: Direction, system: ControllableSystem) -> Self {
        let mut systems = Self::default();
        *systems.slot(direction) = Some(system);
        systems
    }

    /// Whether one appliance can run these ([`ControllableSystemBuilder::install`] asks).
    fn check(&self) -> Result<(), InvalidSystems> {
        let mut configs = self.iter().map(|(_, system)| system.config());
        let first = configs.next().ok_or(InvalidSystems::NoDirection)?;
        for other in configs {
            if (first.failsafe_duration, first.failsafe_duration_max)
                != (other.failsafe_duration, other.failsafe_duration_max)
            {
                return Err(InvalidSystems::DifferentFailsafeDurations);
            }
            if first.on_cem != other.on_cem {
                return Err(InvalidSystems::DifferentActors);
            }
        }
        Ok(())
    }

    fn slot(&mut self, direction: Direction) -> &mut Option<ControllableSystem> {
        match direction {
            Direction::Consumption => &mut self.consumption,
            Direction::Production => &mut self.production,
        }
    }

    /// The state machine for `direction`, if the appliance serves it.
    pub fn get(&self, direction: Direction) -> Option<&ControllableSystem> {
        match direction {
            Direction::Consumption => self.consumption.as_ref(),
            Direction::Production => self.production.as_ref(),
        }
    }

    /// The state machines, consumption first.
    pub fn iter(&self) -> impl Iterator<Item = (Direction, &ControllableSystem)> {
        Direction::ALL
            .into_iter()
            .filter_map(|direction| Some((direction, self.get(direction)?)))
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (Direction, &mut ControllableSystem)> {
        [
            (Direction::Consumption, &mut self.consumption),
            (Direction::Production, &mut self.production),
        ]
        .into_iter()
        .filter_map(|(direction, system)| Some((direction, system.as_mut()?)))
    }
}

/// Builds the `LoadControl` feature a Controllable System offers (LPC/LPP Table 21).
///
/// Writes are deferred: the Controllable System decides whether it can follow a limit,
/// and that decision is the acknowledgement.
pub fn load_control_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::LoadControl, Role::Server)
        .with_deferred_writes()
        .with_function(
            Function::LoadControlLimitDescriptionListData,
            Operations::read(),
        )
        .with_function(Function::LoadControlLimitListData, Operations::read_write())
}

/// Builds the `DeviceConfiguration` feature a Controllable System offers (LPC/LPP Table 24).
pub fn device_configuration_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::DeviceConfiguration, Role::Server)
        .with_deferred_writes()
        .with_function(
            Function::DeviceConfigurationKeyValueDescriptionListData,
            Operations::read(),
        )
        .with_function(
            Function::DeviceConfigurationKeyValueListData,
            Operations::read_write(),
        )
}

/// Builds the `ElectricalConnection` feature scenario 4 is served from (LPC/LPP Table 27).
///
/// Reads only: the nominal maxima are what the device *is*, and no Energy Guard may write
/// them.
pub fn electrical_connection_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::ElectricalConnection, Role::Server).with_function(
        Function::ElectricalConnectionCharacteristicListData,
        Operations::read(),
    )
}

/// Builds the `DeviceDiagnosis` feature that carries the heartbeat (LPC/LPP Table 26).
///
/// Both actors serve one. The Energy Guard is a client actor, but its heartbeat runs
/// the other way — the Controllable System subscribes to it — and the use-case
/// implementation guide §2.1.3 says a secondary function running against the grain does
/// not change an actor's classification.
pub fn device_diagnosis_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::DeviceDiagnosis, Role::Server)
        .with_function(Function::DeviceDiagnosisHeartbeatData, Operations::read())
}

/// Builds the **client**-role `DeviceDiagnosis` feature a Controllable System subscribes
/// from.
///
/// A subscription runs from a client feature to a server one (SPINE §5.3.6), and the
/// Controllable System is on the client end of exactly one relationship: the Energy
/// Guard's heartbeat. Subscribing from the server feature that carries its *own* heartbeat
/// is a role mismatch, which `spine-go` refuses; real devices carry a `DeviceDiagnosis`
/// server and client side by side for this reason.
///
pub fn device_diagnosis_client_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::DeviceDiagnosis, Role::Client)
}

/// The limit descriptions a Controllable System publishes (LPC/LPP Table 22).
///
/// Every element here is fixed by the specification: the limit is an obligation,
/// expressed in watts, with a sign-dependent absolute value.
pub fn limit_descriptions(systems: &Systems) -> CmdData {
    let entry = |(direction, _): (Direction, _)| LoadControlLimitDescriptionData {
        limit_id: Some(limit_id(direction)),
        limit_type: Some(LoadControlLimitType::SignDependentAbsValueLimit),
        limit_category: Some(LoadControlCategory::Obligation),
        limit_direction: Some(direction.energy_direction()),
        measurement_id: Some(MEASUREMENT_ID),
        unit: Some(UnitOfMeasurement::W),
        scope_type: Some(ScopeType::ActivePowerLimit),
        ..Default::default()
    };
    CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
        load_control_limit_description_data: Some(systems.iter().map(entry).collect()),
    })
}

/// The active power limits with their wire sign and remaining duration at `now`
/// (LPC/LPP Table 23). Use the same monotonic clock as the state machines.
pub fn limit_data(systems: &Systems, now: Duration) -> CmdData {
    let entry = |(direction, system): (Direction, &ControllableSystem)| LoadControlLimitData {
        is_limit_changeable: Some(true),
        ..limit_entry(&system.reported_limit(now), limit_id(direction), direction)
    };
    CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(systems.iter().map(entry).collect()),
    })
}

pub(super) fn limit_entry(
    limit: &LimitWrite,
    limit_id: LoadControlLimitId,
    direction: Direction,
) -> LoadControlLimitData {
    LoadControlLimitData {
        limit_id: Some(limit_id),
        is_limit_active: Some(limit.is_active),
        value: direction.apply_limit_sign(limit.value),
        time_period: limit.duration.map(|duration| crate::model::TimePeriod {
            end_time: Some(crate::model::format_iso8601_duration(duration).into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The nominal maximum a Controllable System publishes in scenario 4.
///
/// The two are mutually exclusive, and which one applies is not a matter of taste: LPC
/// UC TS §2.6.4.1 says [LPC/LPP-041] "SHALL only be used if the CS is an energy consuming
/// device … not an energy manager", and [LPC/LPP-042] "SHALL only be used if the CS is an
/// energy manager … not a single device". A heat pump has a nameplate; an energy manager
/// has a contract. Publishing the wrong one tells the Energy Guard it is limiting
/// something other than what it is.
///
/// Each carries the exact magnitude in watts — positive in both directions ([LPC-010],
/// [LPP-010]); only the *active* production limit is negative on the wire.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NominalMax {
    /// [LPC/LPP-041]: the most this appliance can physically draw or feed in.
    Device(ScaledNumber),
    /// [LPC/LPP-042]: the most this energy manager's customer contract allows.
    Contractual(ScaledNumber),
}

impl NominalMax {
    /// [`Device`](Self::Device), in watts ([`IntoScaled`](crate::model::IntoScaled)).
    pub fn device(watts: impl crate::model::IntoScaled) -> Self {
        Self::Device(watts.into_scaled().canonical())
    }

    /// [`Contractual`](Self::Contractual), in watts
    /// ([`IntoScaled`](crate::model::IntoScaled)).
    pub fn contractual(watts: impl crate::model::IntoScaled) -> Self {
        Self::Contractual(watts.into_scaled().canonical())
    }

    /// The value in watts, exactly, whichever kind it is.
    pub fn scaled(self) -> ScaledNumber {
        match self {
            NominalMax::Device(value) | NominalMax::Contractual(value) => value,
        }
    }

    /// The value in watts, whichever kind it is; NaN when not representable.
    pub fn watts(self) -> f64 {
        self.scaled().to_f64().unwrap_or(f64::NAN)
    }

    /// The `characteristicType` this value is published under.
    pub fn characteristic(self, direction: Direction) -> ElectricalConnectionCharacteristicType {
        match self {
            NominalMax::Device(_) => direction.nominal_max_characteristic(),
            NominalMax::Contractual(_) => direction.contractual_max_characteristic(),
        }
    }
}

/// Which nominal maximum this configuration should publish, if any.
///
/// An energy manager publishes its contract and a device publishes its nameplate; a
/// configuration that carries the value belonging to the *other* kind of actor publishes
/// nothing, rather than publishing it under a name the specification reserves.
pub fn nominal_max(system: &ControllableSystem) -> Option<NominalMax> {
    let config = system.config();
    if config.on_cem {
        config.contractual_max.map(NominalMax::Contractual)
    } else {
        config.nominal_max.map(NominalMax::Device)
    }
}

/// The constraints of scenario 4, as `electricalConnectionCharacteristicListData`
/// (LPC/LPP Table 27).
///
/// Empty when the device has no nominal maximum to publish — scenario 4 is `R` for a
/// Controllable System, and a device that does not know its own nameplate publishes
/// nothing rather than a guess.
pub fn constraints(systems: &Systems) -> CmdData {
    let entry = |(direction, system): (Direction, &ControllableSystem)| {
        let max = nominal_max(system)?;
        Some(ElectricalConnectionCharacteristicData {
            electrical_connection_id: Some(ELECTRICAL_CONNECTION_ID),
            parameter_id: Some(PARAMETER_ID),
            characteristic_id: Some(characteristic_id(direction)),
            characteristic_context: Some(ElectricalConnectionCharacteristicContext::Entity),
            characteristic_type: Some(max.characteristic(direction)),
            value: Some(max.scaled()),
            unit: Some(UnitOfMeasurement::W),
        })
    };
    CmdData::ElectricalConnectionCharacteristicListData(
        ElectricalConnectionCharacteristicListData {
            electrical_connection_characteristic_data: Some(
                systems.iter().filter_map(entry).collect(),
            ),
        },
    )
}

/// Reads the nominal maximum out of an `electricalConnectionCharacteristicListData`.
///
/// This is what an Energy Guard needs to turn a percentage from the grid operator into
/// watts. It reports which of the two it found, because the two mean different things:
/// exceeding a nameplate is impossible, and exceeding a contract is merely expensive.
pub fn read_constraints(data: &CmdData, direction: Direction) -> Option<NominalMax> {
    let CmdData::ElectricalConnectionCharacteristicListData(list) = data else {
        return None;
    };
    list.electrical_connection_characteristic_data
        .iter()
        .flatten()
        .find_map(|entry| {
            // Exactly as published; an unrepresentable value is no maximum at all.
            let value = entry.value.filter(|v| v.to_f64().is_some())?.canonical();
            match entry.characteristic_type.as_ref() {
                Some(kind) if *kind == direction.nominal_max_characteristic() => {
                    Some(NominalMax::Device(value))
                }
                Some(kind) if *kind == direction.contractual_max_characteristic() => {
                    Some(NominalMax::Contractual(value))
                }
                _ => None,
            }
        })
}

/// The failsafe key descriptions (LPC/LPP Table 24): a limit for each direction, and the
/// one duration they share.
pub fn failsafe_descriptions(systems: &Systems) -> CmdData {
    let limits = systems.iter().map(
        |(direction, _)| DeviceConfigurationKeyValueDescriptionData {
            key_id: Some(failsafe_limit_key_id(direction)),
            key_name: Some(direction.failsafe_limit_key()),
            value_type: Some(crate::model::DeviceConfigurationKeyValueType::ScaledNumber),
            unit: Some(UnitOfMeasurement::W),
            ..Default::default()
        },
    );
    let duration = DeviceConfigurationKeyValueDescriptionData {
        key_id: Some(FAILSAFE_DURATION_KEY),
        key_name: Some(FAILSAFE_DURATION_MINIMUM_KEY),
        value_type: Some(crate::model::DeviceConfigurationKeyValueType::Duration),
        ..Default::default()
    };
    CmdData::DeviceConfigurationKeyValueDescriptionListData(
        DeviceConfigurationKeyValueDescriptionListData {
            device_configuration_key_value_description_data: Some(
                limits.chain([duration]).collect(),
            ),
        },
    )
}

/// The current failsafe values (LPC/LPP Table 25).
pub fn failsafe_values(systems: &Systems) -> CmdData {
    let entry = |key, value| DeviceConfigurationKeyValueData {
        key_id: Some(key),
        value: Some(value),
        is_value_changeable: Some(true),
    };
    let limits = systems.iter().map(|(direction, system)| {
        entry(
            failsafe_limit_key_id(direction),
            DeviceConfigurationKeyValueValue {
                scaled_number: Some(system.config().failsafe),
                ..Default::default()
            },
        )
    });
    // The same in every machine: `install` requires it and every write keeps it so.
    let duration = systems.iter().next().map(|(_, system)| {
        entry(
            FAILSAFE_DURATION_KEY,
            DeviceConfigurationKeyValueValue {
                duration: Some(crate::model::format_iso8601_duration(
                    system.config().failsafe_duration,
                )),
                ..Default::default()
            },
        )
    });
    CmdData::DeviceConfigurationKeyValueListData(DeviceConfigurationKeyValueListData {
        device_configuration_key_value_data: Some(limits.chain(duration).collect()),
    })
}

/// A heartbeat message (LPC/LPP Table 26).
///
/// `heartbeatCounter` increases with every notification but not with a reply, and
/// `heartbeatTimeout` is at most sixty seconds — LPC uses sixty, and a shorter value is
/// permitted where another use case on the same connection needs one.
///
/// `timestamp` is an *instant*, and [`None`] for a device that has no clock to read one
/// from. The schema's element is the `AbsoluteOrRelativeTimeType` union, but the relative
/// half says nothing here — "this heartbeat was produced zero seconds ago" is not a fact
/// about anything — so this takes the absolute one and writes it in canonical form. The
/// implementation guide §3.7 asks a server to set it and equally says a client need not
/// check it, which is why an appliance with no real-time clock sends [`None`] rather than
/// a number off the engine's monotonic uptime.
///
/// ```
/// use core::time::Duration;
/// use eebus::model::DateTime;
/// use eebus::usecases::limitation;
///
/// let beat = limitation::heartbeat(
///     7,
///     Duration::from_secs(60),
///     Some(DateTime::from_unix_seconds(1_788_596_100)),
/// );
/// assert!(serde_json::to_string(&beat).unwrap().contains("2026-09-05T08:15:00Z"));
/// ```
pub fn heartbeat(
    counter: u64,
    timeout: Duration,
    timestamp: Option<crate::model::DateTime>,
) -> CmdData {
    CmdData::DeviceDiagnosisHeartbeatData(DeviceDiagnosisHeartbeatData {
        timestamp: timestamp.map(crate::model::AbsoluteOrRelativeTime::from_timestamp),
        heartbeat_counter: Some(counter),
        heartbeat_timeout: Some(crate::model::format_iso8601_duration(timeout)),
    })
}

/// Why a single writable active power limit could not be commissioned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LimitResolutionError {
    /// The peer has not supplied both complete, usable lists for this feature.
    #[error("the limit description and current lists are not both available")]
    MissingSnapshot,
    /// No description matches the requested direction, type, category and scope.
    #[error("no matching active power limit description")]
    NoDescription,
    /// More than one description matches, even if the identifiers differ.
    #[error("multiple matching active power limit descriptions")]
    AmbiguousDescriptions,
    /// The matching description omits its primary identifier.
    #[error("the active power limit description has no limitId")]
    MissingId,
    /// Another description on this feature uses the selected identifier.
    #[error("limitId {0} is reused in the limit descriptions")]
    ReusedId(LoadControlLimitId),
    /// The matching description omits its unit or specifies a unit other than watts.
    #[error("limitId {0} must be measured in watts")]
    WrongUnit(LoadControlLimitId),
    /// The current list has no entry with the selected identifier.
    #[error("no current entry for limitId {0}")]
    MissingCurrent(LoadControlLimitId),
    /// The current list contains the selected identifier more than once.
    #[error("multiple current entries for limitId {0}")]
    AmbiguousCurrent(LoadControlLimitId),
    /// The current entry omits its changeable flag or explicitly denies writes.
    #[error("limitId {0} does not declare isLimitChangeable=true")]
    NotChangeable(LoadControlLimitId),
}

/// Resolves one writable LPC or LPP limit from the **same LoadControl feature's**
/// resolved description and current lists (LPC/LPP Tables 22–23).
///
/// The identifier must be unique in both lists. Under a partial update an omitted
/// field retains its previous value, so pass full or merged snapshots.
pub fn resolve_writable_limit(
    descriptions: &LoadControlLimitDescriptionListData,
    current: &LoadControlLimitListData,
    direction: Direction,
) -> Result<LoadControlLimitId, LimitResolutionError> {
    let descriptions = descriptions
        .load_control_limit_description_data
        .as_deref()
        .unwrap_or_default();
    let mut candidates = descriptions.iter().filter(|entry| {
        entry.limit_type == Some(LoadControlLimitType::SignDependentAbsValueLimit)
            && entry.limit_category == Some(LoadControlCategory::Obligation)
            && entry.limit_direction == Some(direction.energy_direction())
            && entry.scope_type == Some(ScopeType::ActivePowerLimit)
    });
    let selected = candidates
        .next()
        .ok_or(LimitResolutionError::NoDescription)?;
    if candidates.next().is_some() {
        return Err(LimitResolutionError::AmbiguousDescriptions);
    }
    let id = selected.limit_id.ok_or(LimitResolutionError::MissingId)?;
    if descriptions
        .iter()
        .filter(|e| e.limit_id == Some(id))
        .nth(1)
        .is_some()
    {
        return Err(LimitResolutionError::ReusedId(id));
    }
    if selected.unit != Some(UnitOfMeasurement::W) {
        return Err(LimitResolutionError::WrongUnit(id));
    }
    let mut entries = current
        .load_control_limit_data
        .iter()
        .flatten()
        .filter(|e| e.limit_id == Some(id));
    let entry = entries
        .next()
        .ok_or(LimitResolutionError::MissingCurrent(id))?;
    if entries.next().is_some() {
        return Err(LimitResolutionError::AmbiguousCurrent(id));
    }
    if entry.is_limit_changeable != Some(true) {
        return Err(LimitResolutionError::NotChangeable(id));
    }
    Ok(id)
}

/// The identifiers a peer chose for the data this use case addresses.
///
/// Every identifier LPC and LPP write to is a placeholder in the specification — `<l1#1>`
/// for the limit, `<k1#1>` and `<k2#1>` for the two failsafe keys — which means the
/// *peer* picks the number and publishes what it means in a description function. A
/// client that assumes its own numbering is not addressing the peer's data; it is
/// addressing whatever the peer happens to keep at that index, and the acknowledgement it
/// gets back says the write succeeded.
///
/// [`EnergyGuardActor`](super::EnergyGuardActor) keeps one of these per peer and fills it
/// from its description and current-list reads on [`attach`](super::EnergyGuardActor::attach).
/// It is public for a guard built by hand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerIds {
    /// The peer's `limitId` for this direction's active power limit.
    pub limit: Option<LoadControlLimitId>,
    /// The peer's `keyId` for the failsafe active power limit.
    pub failsafe_limit: Option<DeviceConfigurationKeyId>,
    /// The peer's `keyId` for the Failsafe Duration Minimum.
    pub failsafe_duration: Option<DeviceConfigurationKeyId>,
}

impl PeerIds {
    /// Nothing known yet.
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn learn_failsafe_keys(&mut self, data: &CmdData, direction: Direction) {
        self.failsafe_limit =
            crate::usecases::addressing::find_key_id(data, &direction.failsafe_limit_key());
        self.failsafe_duration =
            crate::usecases::addressing::find_key_id(data, &FAILSAFE_DURATION_MINIMUM_KEY);
    }

    /// Whether the limit can be addressed, which is what a limit write needs.
    pub fn can_write_limit(&self) -> bool {
        self.limit.is_some()
    }
}

/// Reads a `loadControlLimitListData` payload as a local magnitude in watts.
/// A value with the wrong wire sign or an unrepresentable magnitude is rejected.
///
/// `limit_id` is the identifier the limit is published under **on the device the payload
/// belongs to**: this device's own [`limit_id`] when a Controllable System reads a write
/// addressed to it, and the peer's — from [`resolve_writable_limit`] — when an Energy Guard reads
/// what a peer reports about itself. Returns [`None`] when the payload names a different
/// limit, which the Controllable System refuses rather than guesses at.
///
/// **Give this the resolved state, not a partial update.** It reads the payload as a
/// complete description of the limit, so it requires the value and activation flag.
/// A partial write can omit either to mean *unchanged* (SPINE IG §3.3). Pass
/// [`WriteRequest::resolved`] for the resulting state and use [`WriteRequest::data`]
/// to determine which entries the write addresses.
///
/// [`WriteRequest::resolved`]: crate::spine::WriteRequest::resolved
/// [`WriteRequest::data`]: crate::spine::WriteRequest::data
pub fn read_limit_write(
    data: &CmdData,
    limit_id: LoadControlLimitId,
    direction: Direction,
) -> Option<LimitWrite> {
    let CmdData::LoadControlLimitListData(list) = data else {
        return None;
    };
    let mut matching = list
        .load_control_limit_data
        .as_ref()?
        .iter()
        .filter(|entry| entry.limit_id == Some(limit_id));
    let entry = matching.next()?;
    if matching.next().is_some() {
        return None;
    }

    // A `value` that is present but unreadable — a `scale` that overflows `f64`, say —
    // makes the whole write unusable. Refusing it produces a NACK; substituting a number
    // the peer never sent would apply a limit nobody asked for.
    let value = direction.apply_limit_sign(entry.value?)?;

    // The same rule for the duration, and here it matters more. §3.1.8.2: "Durations used
    // within this Use Case SHALL be presented as relative times. The same holds for the
    // `endTime` Element used for the duration of validity ([LPC-004])." So an `endTime`
    // that is present and is not a duration — an absolute `2026-09-05T10:00:00Z`, which
    // the *schema's* union permits and this use case forbids — is a broken write.
    //
    // Reading it as [`None`] would be the dangerous half of the mistake: `None` here means
    // "no duration", so a limit the guard meant to expire in two hours would be applied
    // until something else replaced it. Refusing produces a NACK, and a NACK is a fact the
    // Energy Guard can act on.
    let duration = match entry.time_period.as_ref().and_then(|p| p.end_time.as_ref()) {
        Some(end_time) => Some(end_time.as_duration()?),
        None => None,
    };

    let limit = LimitWrite {
        is_active: entry.is_limit_active?,
        value,
        duration,
    };
    limit.check().ok()?;
    Some(limit)
}

/// Reads a heartbeat notification's counter.
pub fn read_heartbeat(data: &CmdData) -> Option<u64> {
    let CmdData::DeviceDiagnosisHeartbeatData(heartbeat) = data else {
        return None;
    };
    heartbeat.heartbeat_counter.or(Some(0))
}

/// What the Controllable System actor did.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CsEvent {
    /// A write on the Active Power Limit was decided.
    ///
    /// Under §14a EnWG this is the record the operator has to be able to produce
    /// (implementation guide §4.1.5): what was asked for, and what was answered.
    LimitDecided {
        /// Which limit.
        direction: Direction,
        /// The `msgCounter` of the write, which the acknowledgement references.
        request: crate::model::MsgCounter,
        /// What the Energy Guard asked for.
        write: LimitWrite,
        /// What was answered.
        outcome: WriteOutcome,
    },
    /// A write on the LoadControl feature could not be read as a limit, and was refused.
    ///
    /// Either the payload named a limit this system does not serve, or it named the right
    /// one and carried a value that cannot be represented. The two are told apart by the
    /// state: only the second reaches the state machine, because only the second is a
    /// limit write. Neither carries a [`LimitWrite`], which is why this is its own event
    /// rather than a [`CsEvent::LimitDecided`] with a value nobody sent.
    LimitUnreadable {
        /// Which limit, or [`None`] if the write named none that this system serves.
        direction: Option<Direction>,
        /// The `msgCounter` of the write, which the refusal references.
        request: crate::model::MsgCounter,
        /// The refusal, which is always a [`WriteOutcome::Rejected`].
        outcome: WriteOutcome,
    },
    /// A write on the failsafe values was decided. The values in force are in each
    /// [`system`](ControllableSystemActor::system)'s configuration.
    FailsafeDecided {
        /// The `msgCounter` of the write.
        request: crate::model::MsgCounter,
        /// What was answered.
        outcome: WriteOutcome,
    },
    /// An Energy Guard entity completed both bindings and is now the one in control.
    ///
    /// The LPC implementation guide §3.8 makes this the moment the heartbeat
    /// subscription may be sent: until both bindings arrive from one entity, which of a
    /// device's energy-manager entities is in charge is unknown.
    GuardIdentified {
        /// The entity that holds both bindings.
        guard: FeatureAddress,
    },
    /// A state machine changed state on its own: a timer ran out.
    StateChanged {
        /// Which one.
        direction: Direction,
        /// What it was.
        from: LimitationState,
        /// What it is now.
        to: LimitationState,
    },
}

/// The Controllable System, wired to a SPINE engine.
///
/// Holds a [`ControllableSystem`] for each direction the appliance is limited in and the
/// addresses of the features they share, and turns engine events into state-machine input
/// and back. Everything the implementation guides ask of the *communication* — the binding
/// lock of §3.5, the single controlling entity of §3.8, the heartbeat of scenario 3 — is
/// here; everything they ask of the *decision* is in [`ControllableSystem`].
#[derive(Debug)]
pub struct ControllableSystemActor {
    systems: Systems,
    load_control: FeatureAddress,
    device_configuration: FeatureAddress,
    device_diagnosis: FeatureAddress,
    /// The client-role `DeviceDiagnosis` this system subscribes to the guard's heartbeat
    /// from (SPINE §5.3.6: a subscription runs client → server).
    device_diagnosis_client: FeatureAddress,
    /// Where scenario 4's constraints are served from, for a device that publishes them.
    electrical_connection: Option<FeatureAddress>,
    heartbeat: HeartbeatProducer,
    /// The Energy Guard entities holding each of the two bindings (§3.8).
    bound_load_control: Option<FeatureAddress>,
    bound_configuration: Option<FeatureAddress>,
    guard: Option<FeatureAddress>,
    /// The identified guard's heartbeat feature, and whether it has been subscribed to.
    guard_diagnosis: Option<FeatureAddress>,
    subscribed: bool,
    /// Whether the guard's own discovery has been asked for, so it is asked once.
    guard_discovery_asked: bool,
    audit: AuditLog,
}

/// Where a Controllable System serves each of its three features.
///
/// A struct rather than three arguments, because all three are a [`FeatureAddress`] and
/// nothing but the order says which is which. Passing the heartbeat's address where the
/// limit's belongs compiles, runs, and produces a device that answers a grid operator's
/// limit write on the wrong feature — which is precisely the class of mistake the rest of
/// this crate spends distinct newtypes to prevent.
///
/// ```
/// use eebus::prelude::*;
/// use eebus::usecases::limitation::CsFeatures;
///
/// # fn wire(device: &LocalDevice) -> CsFeatures {
/// CsFeatures {
///     load_control: device.address_of(&[1], 1),
///     device_configuration: device.address_of(&[1], 2),
///     device_diagnosis: device.address_of(&[1], 3),
///     device_diagnosis_client: device.address_of(&[1], 5),
/// }
/// # }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct CsFeatures {
    /// `LoadControl`, where the active power limit is written.
    pub load_control: FeatureAddress,
    /// `DeviceConfiguration`, where the failsafe values live.
    pub device_configuration: FeatureAddress,
    /// `DeviceDiagnosis`, where this system's own heartbeat is published.
    pub device_diagnosis: FeatureAddress,
    /// The **client**-role `DeviceDiagnosis` this system subscribes to the guard's
    /// heartbeat from.
    ///
    /// A subscription runs client → server, so the system's own server feature cannot be
    /// the near end of it: `spine-go` refuses that with a role mismatch, and the heartbeat
    /// it would have carried is what LPC IG §2.11 gates every limit on. Build it with
    /// [`device_diagnosis_client_feature`].
    pub device_diagnosis_client: FeatureAddress,
}

/// Why a [`ControllableSystemActor`] was not installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidSystems {
    /// Neither [`consumption`](ControllableSystemBuilder::consumption) nor
    /// [`production`](ControllableSystemBuilder::production) was given.
    #[error("a controllable system is limited in at least one direction")]
    NoDirection,
    /// The two directions start with different failsafe durations, or accept different
    /// longest ones. It is one data point (LPP UC TS §2.7.1).
    #[error("consumption and production share one failsafe duration minimum")]
    DifferentFailsafeDurations,
    /// One direction runs on an energy manager and the other does not. One entity is one or
    /// the other.
    #[error("both directions run on an energy manager, or neither does")]
    DifferentActors,
}

/// Builds a [`ControllableSystemActor`], ending at [`install`](Self::install).
///
/// There is no other way to make one: an actor that was never installed answers discovery
/// and grants bindings, publishes no limit description, and so is never limited — and
/// nothing on the wire says why.
#[derive(Debug)]
#[must_use = "nothing is served until `install`"]
pub struct ControllableSystemBuilder {
    actor: ControllableSystemActor,
}

impl ControllableSystemBuilder {
    /// Serves LPC: what the appliance may draw.
    pub fn consumption(mut self, system: ControllableSystem) -> Self {
        self.actor.systems.consumption = Some(system);
        self
    }

    /// Serves LPP: what the appliance may feed in.
    pub fn production(mut self, system: ControllableSystem) -> Self {
        self.actor.systems.production = Some(system);
        self
    }

    /// Serves `direction`, for a caller that has it as a value.
    pub fn serving(self, direction: Direction, system: ControllableSystem) -> Self {
        match direction {
            Direction::Consumption => self.consumption(system),
            Direction::Production => self.production(system),
        }
    }

    /// Serves scenario 4's constraints from an `ElectricalConnection` feature.
    ///
    /// Scenario 4 is `R` for a Controllable System, and the Energy Guard's side of it is
    /// `M`: without the nominal maximum, an operator that works in percentages has no way
    /// to turn one into watts ([LPC/LPP-041], [LPC/LPP-042]). Which of the two values is
    /// published follows from [`CsConfig`](super::CsConfig) — the nameplate for an
    /// appliance, the contract for an energy manager — and a device that has set neither
    /// publishes an empty list rather than a guess.
    ///
    /// The address must be a feature built by
    /// [`electrical_connection_feature`](super::electrical_connection_feature).
    pub fn with_electrical_connection(mut self, address: FeatureAddress) -> Self {
        self.actor.electrical_connection = Some(address);
        self
    }

    /// Replaces the § 14a record, for a device that keeps more or less history.
    pub fn with_audit_log(mut self, audit: AuditLog) -> Self {
        self.actor.audit = audit;
        self
    }

    /// Publishes what the actor serves, tells the engine what belongs together, and hands
    /// the actor back.
    ///
    /// Besides the descriptions and current values, it locks `LoadControl` and
    /// `DeviceConfiguration` to one binding partner: the LPC implementation guide §3.5
    /// (1.1.0) asks for that because the use case needs both, and two energy managers
    /// coming up together can otherwise win one each.
    ///
    /// # Errors
    ///
    /// [`InvalidSystems`] if no direction is served, or if two disagree about something the
    /// appliance has one of.
    pub fn install(
        self,
        engine: &mut Engine,
        now: Duration,
    ) -> Result<ControllableSystemActor, InvalidSystems> {
        let mut actor = self.actor;
        actor.systems.check()?;
        // The heartbeat runs from the moment the system is on the wire, not from the
        // moment the builder was made.
        actor.heartbeat = HeartbeatProducer::new(now);
        engine.bind_features_together([
            actor.load_control.clone(),
            actor.device_configuration.clone(),
        ]);
        actor.publish(engine, now);
        Ok(actor)
    }
}

impl ControllableSystemActor {
    /// Begins wiring an appliance's state machines to the features they are served from.
    ///
    /// Give the builder a [`ControllableSystem`] for each direction the device announces —
    /// [`crate::usecases::lpc`] and [`crate::usecases::lpp`] have the descriptors — and end
    /// at [`ControllableSystemBuilder::install`]:
    ///
    /// ```
    /// use core::time::Duration;
    /// use eebus::prelude::*;
    /// use eebus::usecases::limitation::{
    ///     self, ControllableSystem, ControllableSystemActor, CsConfig, CsFeatures,
    /// };
    ///
    /// # fn build() -> Result<(), Box<dyn std::error::Error>> {
    /// // A storage inverter: it draws from the grid and feeds into it.
    /// let mut device = LocalDevice::new("i:46925", "Storage-1", DeviceType::Inverter)?;
    /// device.add_entity(
    ///     LocalEntity::new([1], EntityType::Inverter)
    ///         .with_feature(limitation::load_control_feature(1))
    ///         .with_feature(limitation::device_configuration_feature(2))
    ///         .with_feature(limitation::device_diagnosis_feature(3))
    ///         .with_feature(limitation::device_diagnosis_client_feature(4)),
    /// )?;
    /// let mut engine = Engine::new(device);
    /// let features = CsFeatures {
    ///     load_control: engine.device().address_of(&[1], 1),
    ///     device_configuration: engine.device().address_of(&[1], 2),
    ///     device_diagnosis: engine.device().address_of(&[1], 3),
    ///     device_diagnosis_client: engine.device().address_of(&[1], 4),
    /// };
    ///
    /// let now = Duration::ZERO;
    /// let two_hours = Duration::from_secs(7_200);
    /// let actor = ControllableSystemActor::builder(features)
    ///     .consumption(ControllableSystem::new(CsConfig::new(4_200, two_hours), now)?)
    ///     .production(ControllableSystem::new(CsConfig::new(0, two_hours), now)?)
    ///     .install(&mut engine, now)?;
    /// assert_eq!(actor.directions().count(), 2);
    /// # Ok(())
    /// # }
    /// # build().unwrap();
    /// ```
    pub fn builder(features: CsFeatures) -> ControllableSystemBuilder {
        let CsFeatures {
            load_control,
            device_configuration,
            device_diagnosis,
            device_diagnosis_client,
        } = features;
        ControllableSystemBuilder {
            actor: Self {
                systems: Systems::default(),
                load_control,
                device_configuration,
                device_diagnosis,
                device_diagnosis_client,
                electrical_connection: None,
                heartbeat: HeartbeatProducer::new(Duration::ZERO),
                bound_load_control: None,
                bound_configuration: None,
                guard: None,
                guard_diagnosis: None,
                subscribed: false,
                guard_discovery_asked: false,
                audit: AuditLog::new(),
            },
        }
    }

    /// Which limitation use cases this actor plays, consumption first.
    pub fn directions(&self) -> impl Iterator<Item = Direction> {
        self.systems.iter().map(|(direction, _)| direction)
    }

    /// The state machine for `direction`, to read the effective limit from; [`None`] if the
    /// appliance is not limited in it.
    pub fn system(&self, direction: Direction) -> Option<&ControllableSystem> {
        self.systems.get(direction)
    }

    /// The state machine for `direction`, for a change that comes from the appliance itself:
    /// a failsafe value set on its own display. Follow it with [`publish`](Self::publish),
    /// or the Energy Guard goes on reading the old one.
    pub fn system_mut(&mut self, direction: Direction) -> Option<&mut ControllableSystem> {
        self.systems.slot(direction).as_mut()
    }

    /// The record of every limit written to this system and how it was answered.
    ///
    /// Under §14a EnWG this is the operator's evidence that a limitation was honoured
    /// (LPC implementation guide §4.1.5). It fills itself; draining it into storage is
    /// the application's business, and so is how long the operator has to keep it.
    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }

    /// The record, for draining it into storage.
    pub fn audit_mut(&mut self) -> &mut AuditLog {
        &mut self.audit
    }

    /// The Energy Guard entity in control, once its bindings have settled (§3.8).
    pub fn guard(&self) -> Option<&FeatureAddress> {
        self.guard.as_ref()
    }

    /// Publishes the descriptions and current values this actor serves, and notifies
    /// anyone subscribed to them.
    ///
    /// Called by [`ControllableSystemBuilder::install`], and again whenever the state
    /// machine's view changes, so that a peer reading — or watching — gets what it
    /// actually holds.
    pub fn publish(&self, engine: &mut Engine, now: Duration) {
        let load_control = self.load_control.clone();
        let configuration = self.device_configuration.clone();

        let mut limit_changed = false;
        if let Some(feature) = engine.device_mut().resolve_mut(&load_control) {
            let _ = feature.set_data(limit_descriptions(&self.systems));
            limit_changed = feature
                .set_data(limit_data(&self.systems, now))
                .unwrap_or(false);
        }
        let mut failsafe_changed = false;
        if let Some(feature) = engine.device_mut().resolve_mut(&configuration) {
            let _ = feature.set_data(failsafe_descriptions(&self.systems));
            failsafe_changed = feature
                .set_data(failsafe_values(&self.systems))
                .unwrap_or(false);
        }

        if let Some(address) = self.electrical_connection.as_ref()
            && let Some(feature) = engine.device_mut().resolve_mut(address)
        {
            // The nominal maxima do not change while the device runs, so nothing is
            // notified for them: a peer reads them once, in the pre-scenario exchange.
            let _ = feature.set_data(constraints(&self.systems));
        }

        // Implementation guide §2.4: only what changed is notified.
        if limit_changed {
            engine.notify(&load_control, &Function::LoadControlLimitListData, now);
        }
        if failsafe_changed {
            engine.notify(
                &configuration,
                &Function::DeviceConfigurationKeyValueListData,
                now,
            );
        }
    }

    /// Interrupts an active limitation for a permitted reason ([LPC/LPP-923]).
    ///
    /// The device's own decision, not the Energy Guard's: a heat pump that must run to
    /// defrost, an inverter a regulator requires to keep feeding in. The published limit
    /// follows, so the Energy Guard sees the deactivation rather than an appliance
    /// quietly exceeding what it was told.
    ///
    /// Returns whether anything changed; nothing does outside the `limited` state, or in a
    /// direction the appliance does not serve.
    pub fn interrupt(
        &mut self,
        engine: &mut Engine,
        direction: Direction,
        reason: super::state::RejectReason,
        now: Duration,
    ) -> bool {
        let interrupted = self
            .systems
            .slot(direction)
            .as_mut()
            .is_some_and(|system| system.interrupt(reason, now));
        if interrupted {
            self.publish(engine, now);
        }
        interrupted
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    pub fn poll_timeout(&self) -> Duration {
        self.systems
            .iter()
            .filter_map(|(_, system)| system.poll_timeout())
            .fold(self.heartbeat.poll_timeout(), Duration::min)
    }

    /// Advances the heartbeat and the state machines' timers.
    ///
    /// Returns a [`CsEvent::StateChanged`] for each direction whose state changed, which is
    /// what the appliance acts on — the failsafe fallback of [LPC/LPP-911] arrives this
    /// way. One silent Energy Guard moves both.
    pub fn handle_timeout(&mut self, engine: &mut Engine, now: Duration) -> Vec<CsEvent> {
        let diagnosis = self.device_diagnosis.clone();
        let heartbeat_due = self.heartbeat.tick(engine, &diagnosis, now);

        // Refresh a running countdown at the heartbeat cadence. Calling this method
        // more frequently must not generate a new notification on every tick.
        let countdown = self.systems.iter().any(|(_, system)| {
            let remaining = system.reported_limit(now).duration;
            remaining == Some(Duration::ZERO) || (heartbeat_due && remaining.is_some())
        });
        let events = self.advance(now);
        if countdown || !events.is_empty() {
            self.publish(engine, now);
        }
        events
    }

    /// Brings every state machine's timers up to `now`, and says which of them moved.
    fn advance(&mut self, now: Duration) -> Vec<CsEvent> {
        self.systems
            .iter_mut()
            .filter_map(|(direction, system)| {
                let from = system.state();
                system.handle_timeout(now);
                let to = system.state();
                (from != to).then_some(CsEvent::StateChanged {
                    direction,
                    from,
                    to,
                })
            })
            .collect()
    }

    /// Handles one engine event, and resolves any write it carries.
    ///
    /// Every limit the system can read is answered as one it can follow. An appliance that
    /// may have to refuse — for self-protection, for safety, or by a policy of its own —
    /// calls [`handle_event_with`](Self::handle_event_with) instead.
    pub fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Vec<CsEvent> {
        self.handle_event_with(engine, event, now, |_, _| LocalDecision::Apply)
    }

    /// Handles one engine event, and asks `decide` whether the appliance follows a limit.
    ///
    /// This is where the application decides. `decide` sees each limit write on the
    /// merged state, before it is answered, with the direction it limits, and is called once
    /// for each limit that can be read as one. Its answer goes to
    /// [`ControllableSystem::on_limit_write`], so the heartbeat-then-limit gate
    /// (implementation guide §2.11) and the value checks run first and win. A
    /// [`LocalDecision::Reject`] is answered with `errorNumber` 7, moves the state machine
    /// as any refusal does, and is filed in [`audit`](Self::audit) as
    /// [`NackReason::CannotApply`](super::state::NackReason::CannotApply) with the sender's
    /// device address. The reason stays local; the Energy Guard sees a refusal and nothing
    /// more ([LPC/LPP-003]).
    ///
    /// EEBUS authorises a limit by the binding and nothing finer, so this is the only place
    /// the *value* a bound control box sends can be questioned — and only narrowly. LPC/LPP
    /// UC TS §2.2: the system "SHALL apply the limit unless the rejection of the limit is
    /// required by" self-protection, safety, or a legal or regulatory specification
    /// ([`RejectReason`](super::state::RejectReason) is that list). Under §14a EnWG every
    /// limit at or above the minimum the regulation leaves the appliance has to be followed.
    /// A refusal applies no safer value ([LPC/LPP-902], [LPC/LPP-907], [LPC/LPP-918]).
    ///
    /// A plausibility floor refuses what the grid operator may not impose:
    ///
    /// ```
    /// use core::time::Duration;
    /// use eebus::spine::{Engine, SpineEvent};
    /// use eebus::usecases::limitation::{
    ///     ControllableSystemActor, CsEvent, Direction, LimitWrite, LocalDecision, RejectReason,
    /// };
    ///
    /// /// The least power §14a EnWG lets a grid operator leave this heat pump.
    /// const FLOOR_WATTS: f64 = 4_200.0;
    ///
    /// /// Refuses an active limit below the floor. Everything else is followed: a
    /// /// deactivation, a limit at the floor, a limit above what the pump can draw.
    /// fn policy(_: Direction, write: &LimitWrite) -> LocalDecision {
    ///     if write.is_active && write.watts() < FLOOR_WATTS {
    ///         LocalDecision::Reject(RejectReason::Regulatory)
    ///     } else {
    ///         LocalDecision::Apply
    ///     }
    /// }
    ///
    /// fn on_event(
    ///     pump: &mut ControllableSystemActor,
    ///     engine: &mut Engine,
    ///     event: &SpineEvent,
    ///     now: Duration,
    /// ) {
    ///     for event in pump.handle_event_with(engine, event, now, policy) {
    ///         // Already answered and already in `pump.audit()`; this is for the display.
    ///         if let CsEvent::LimitDecided { write, outcome, .. } = event {
    ///             println!("{:.0} W: {:?}", write.watts(), outcome);
    ///         }
    ///     }
    /// }
    ///
    /// assert_eq!(policy(Direction::Consumption, &LimitWrite::active(3_000.0)), LocalDecision::Reject(RejectReason::Regulatory));
    /// assert_eq!(policy(Direction::Consumption, &LimitWrite::active(4_200.0)), LocalDecision::Apply);
    /// assert_eq!(policy(Direction::Consumption, &LimitWrite::deactivated()), LocalDecision::Apply);
    /// # let _ = on_event;
    /// ```
    ///
    /// The floor, the cases it does not fit (an appliance behind an energy manager) and what
    /// it leaves open are on the site, under *Refusing a limit by policy* in the LPC guide.
    pub fn handle_event_with(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
        decide: impl FnMut(Direction, &LimitWrite) -> LocalDecision,
    ) -> Vec<CsEvent> {
        match event {
            SpineEvent::DataNotified {
                feature, resolved, ..
            }
            | SpineEvent::ReplyReceived {
                feature, resolved, ..
            } => {
                // A heartbeat from the Energy Guard is what keeps the failsafe at bay —
                // from *the* Energy Guard, the one whose `DeviceDiagnosis` this system
                // subscribed to once its bindings settled (§3.8). Any other peer on the
                // network can notify a heartbeat too, and one that counted would keep the
                // failsafe at bay on the word of a device that is not in control.
                //
                // `resolved`, not `data`: a notification may be partial, and a heartbeat
                // that carries only its counter still has the timeout the peer announced.
                let from_the_guard = self
                    .guard_diagnosis
                    .as_ref()
                    .is_some_and(|guard| crate::spine::same_feature(guard, feature));
                if !from_the_guard || read_heartbeat(resolved).is_none() {
                    return Vec::new();
                }
                let events = self.advance(now);
                for (_, system) in self.systems.iter_mut() {
                    system.on_heartbeat(now);
                }
                if !events.is_empty() {
                    self.publish(engine, now);
                }
                events
            }
            SpineEvent::BindingGranted { client, server } => {
                let event = self.on_binding(client, server);
                self.follow_the_guards_heartbeat(engine, now);
                event.into_iter().collect()
            }
            SpineEvent::DiscoveryUpdated { .. } => {
                // The Energy Guard's own features arrived; §3.8's subscription can now
                // be addressed.
                self.follow_the_guards_heartbeat(engine, now);
                Vec::new()
            }
            SpineEvent::BindingReleased { client, server } => {
                let binding = if crate::spine::same_feature(server, &self.load_control) {
                    &mut self.bound_load_control
                } else if crate::spine::same_feature(server, &self.device_configuration) {
                    &mut self.bound_configuration
                } else {
                    return Vec::new();
                };
                if binding
                    .as_ref()
                    .is_some_and(|bound| crate::spine::same_feature(bound, client))
                {
                    *binding = None;
                    self.forget_guard();
                }
                Vec::new()
            }
            SpineEvent::PeerRemoved { device } => {
                for binding in [&mut self.bound_load_control, &mut self.bound_configuration] {
                    if binding.as_ref().and_then(|client| client.device.as_ref()) == Some(device) {
                        *binding = None;
                    }
                }
                if self.guard.as_ref().and_then(|guard| guard.device.as_ref()) == Some(device) {
                    self.forget_guard();
                }
                Vec::new()
            }
            // The engine may have timed out or disconnected a peer while the event
            // was queued. Only a live request may change the appliance or its audit.
            SpineEvent::WriteRequested(write) if !engine.can_answer_write(write.token, now) => {
                Vec::new()
            }
            SpineEvent::WriteRequested(write) if write.feature == self.load_control => {
                let mut events = self.advance(now);
                events.extend(self.decide_limits(engine, write, now, decide));
                self.publish(engine, now);
                events
            }
            SpineEvent::WriteRequested(write) if write.feature == self.device_configuration => {
                let mut events = self.advance(now);
                events.push(self.decide_failsafe(engine, write, now));
                self.publish(engine, now);
                events
            }
            _ => Vec::new(),
        }
    }

    fn forget_guard(&mut self) {
        self.guard = None;
        self.guard_diagnosis = None;
        self.subscribed = false;
        self.guard_discovery_asked = false;
    }

    /// §3.8: the Energy Guard entity is the one that binds both features.
    fn on_binding(&mut self, client: &FeatureAddress, server: &FeatureAddress) -> Option<CsEvent> {
        if server == &self.load_control {
            self.bound_load_control = Some(client.clone());
        } else if server == &self.device_configuration {
            self.bound_configuration = Some(client.clone());
        } else {
            return None;
        }

        let (Some(a), Some(b)) = (&self.bound_load_control, &self.bound_configuration) else {
            return None;
        };
        // The engine's binding lock already refuses a second entity, so reaching here
        // with two different ones is not possible; the check documents the rule and
        // costs nothing.
        if !crate::spine::same_entity(a, b) || self.guard.is_some() {
            return None;
        }
        self.guard = Some(a.clone());
        Some(CsEvent::GuardIdentified { guard: a.clone() })
    }

    /// §3.8 step 4: once one entity holds both bindings, subscribe to *its* heartbeat.
    ///
    /// Not before. An energy manager may expose several `CEM` entities and only one of
    /// them is in control; subscribing to the wrong one's heartbeat would keep the
    /// failsafe at bay on the word of an entity that is not the one writing limits.
    fn follow_the_guards_heartbeat(&mut self, engine: &mut Engine, now: Duration) {
        if self.subscribed {
            return;
        }
        let Some(guard) = self.guard.clone() else {
            return;
        };
        let Some(device) = guard.device.clone() else {
            return;
        };

        let entity = crate::spine::entity_path(&guard);
        let diagnosis = engine
            .peer(&device)
            .and_then(|remote| remote.entity(&entity))
            .and_then(|entity| entity.feature(&FeatureType::DeviceDiagnosis, Role::Server))
            .map(|feature| feature.address.clone());

        match diagnosis {
            Some(diagnosis) => {
                // From the *client* feature: SPINE §5.3.6 runs a subscription client →
                // server, and `spine-go` refuses one whose near end is a server feature.
                let local = self.device_diagnosis_client.clone();
                engine.request_subscription(&local, &diagnosis, now);
                self.guard_diagnosis = Some(diagnosis);
                self.subscribed = true;
            }
            None if !self.guard_discovery_asked => {
                // Ask who it is; the answer brings us back here through
                // `SpineEvent::DiscoveryUpdated`. Asked once: an Energy Guard that
                // serves no `DeviceDiagnosis` will not grow one, and re-reading on every
                // discovery update would answer its own reply forever.
                self.guard_discovery_asked = true;
                let source = crate::spine::node_management(engine.device().address());
                let destination = crate::spine::node_management(&device);
                engine.read(
                    &destination,
                    &source,
                    Function::NodeManagementDetailedDiscoveryData,
                    now,
                );
            }
            None => {}
        }
    }

    /// The directions a limit write addresses, or [`None`] if it names a limit this system
    /// does not serve, names one twice, or names none.
    fn addressed(&self, data: &CmdData) -> Option<Vec<Direction>> {
        let CmdData::LoadControlLimitListData(list) = data else {
            return None;
        };
        let mut addressed = Vec::new();
        for entry in list.load_control_limit_data.as_deref()? {
            let direction = self
                .directions()
                .find(|direction| entry.limit_id == Some(limit_id(*direction)))
                .filter(|direction| !addressed.contains(direction))?;
            addressed.push(direction);
        }
        (!addressed.is_empty()).then_some(addressed)
    }

    /// Decides every limit a write carries, and answers it once.
    ///
    /// One write has one answer, so its limits are applied together or not at all.
    fn decide_limits(
        &mut self,
        engine: &mut Engine,
        request: &crate::spine::WriteRequest,
        now: Duration,
        mut decide: impl FnMut(Direction, &LimitWrite) -> LocalDecision,
    ) -> Vec<CsEvent> {
        let peer = request.from.device.clone();
        let token = request.token;
        // Only the arriving fragment tells us which entries the sender addressed;
        // only the merged snapshot tells us what a partial update will apply.
        let Some(addressed) = self.addressed(&request.data) else {
            // Not a write on any limit of this system, so no state machine hears of it.
            let outcome = WriteOutcome::Rejected(NackReason::UnknownDataPoint);
            engine.reject_write(token, outcome.error_number(), now);
            return vec![self.record(None, request.request, None, outcome, peer, now)];
        };
        // A partial write inherits its omitted fields from *now*. In particular,
        // copying an old relative endTime would restart the limit's timer.
        let resolved = engine.resolve_pending_write(token, limit_data(&self.systems, now));

        // The application says whether the appliance follows a limit; the state machine
        // handles everything else — the ordering gate, the value range and the transition
        // — and its gate is checked before the decision is.
        let mut next = self.systems.clone();
        let mut decided: Vec<(Direction, Option<LimitWrite>, WriteOutcome)> = Vec::new();
        for (direction, system) in next.iter_mut() {
            if !addressed.contains(&direction) {
                continue;
            }
            let write = resolved
                .as_ref()
                .and_then(|data| read_limit_write(data, limit_id(direction), direction));
            let outcome = match &write {
                Some(write) => system.on_limit_write(write, decide(direction, write), now),
                // It named this limit and carried a value that cannot be represented:
                // a refused limit write, which moves the machine ([LPC/LPP-902],
                // [LPC/LPP-918]).
                None => system.on_unreadable_limit_write(now),
            };
            decided.push((direction, write, outcome));
        }

        let refused = decided.iter().any(|(.., outcome)| !outcome.is_accepted());
        let stored = !refused
            && engine
                .accept_write_with(token, limit_data(&next, now), now)
                .is_ok();
        if refused {
            engine.reject_write(token, crate::spine::ErrorNumber::CommandRejected, now);
        }
        for (direction, _, outcome) in &mut decided {
            if stored || !outcome.is_accepted() {
                // As decided: the applied limit, or the refusal's transition.
                *self.systems.slot(*direction) = next.slot(*direction).take();
            } else if let Some(system) = self.systems.slot(*direction) {
                *outcome = if refused {
                    system.on_withheld_limit_write(now)
                } else {
                    system.on_unstored_limit_write(now)
                };
            }
        }
        decided
            .into_iter()
            .map(|(direction, write, outcome)| {
                self.record(
                    Some(direction),
                    request.request,
                    write,
                    outcome,
                    peer.clone(),
                    now,
                )
            })
            .collect()
    }

    /// Files the §14a record of a limit and its answer, and reports it.
    fn record(
        &mut self,
        direction: Option<Direction>,
        request: crate::model::MsgCounter,
        write: Option<LimitWrite>,
        outcome: WriteOutcome,
        peer: Option<crate::model::AddressDevice>,
        now: Duration,
    ) -> CsEvent {
        let mut record = LimitRecord::unreadable(now, direction, request, outcome);
        record.write = write;
        record.peer = peer;
        self.audit.record(record);
        match (direction, write) {
            (Some(direction), Some(write)) => CsEvent::LimitDecided {
                direction,
                request,
                write,
                outcome,
            },
            _ => CsEvent::LimitUnreadable {
                direction,
                request,
                outcome,
            },
        }
    }

    /// Decides a write on the failsafe values, and answers it once: all of it is applied, or
    /// none ([LPC/LPP-003/2]).
    fn decide_failsafe(
        &mut self,
        engine: &mut Engine,
        write: &crate::spine::WriteRequest,
        now: Duration,
    ) -> CsEvent {
        let token = write.token;
        let resolved = engine.resolve_pending_write(token, failsafe_values(&self.systems));
        let mut next = self.systems.clone();
        let mut outcome = apply_failsafe(&mut next, &write.data, resolved.as_ref(), now);
        if outcome.is_accepted() {
            match engine.accept_write_with(token, failsafe_values(&next), now) {
                Ok(()) => self.systems = next,
                Err(_) => outcome = WriteOutcome::Rejected(NackReason::NotStored),
            }
        } else {
            engine.reject_write(token, outcome.error_number(), now);
            // [LPC/LPP-022/5]: a duration above the device's maximum is refused, and the
            // maximum is what applies afterwards. The one thing a refusal changes.
            if outcome == WriteOutcome::Rejected(NackReason::DurationOutOfRange) {
                for (direction, system) in self.systems.iter_mut() {
                    if let Some(decided) = next.get(direction) {
                        system.set_failsafe_duration(decided.config().failsafe_duration);
                    }
                }
            }
        }
        CsEvent::FailsafeDecided {
            request: write.request,
            outcome,
        }
    }
}

/// Applies a failsafe write to `systems`, which are discarded unless all of it is accepted.
///
/// `written` says which keys the write addresses; `resolved` what they become, since a
/// partial write may carry a bare `number` whose scale is in the stored value.
fn apply_failsafe(
    systems: &mut Systems,
    written: &CmdData,
    resolved: Option<&CmdData>,
    now: Duration,
) -> WriteOutcome {
    let (
        CmdData::DeviceConfigurationKeyValueListData(written),
        Some(CmdData::DeviceConfigurationKeyValueListData(resolved)),
    ) = (written, resolved)
    else {
        return WriteOutcome::Rejected(NackReason::UnknownDataPoint);
    };
    let entries = |list: &DeviceConfigurationKeyValueListData| {
        list.device_configuration_key_value_data
            .clone()
            .unwrap_or_default()
    };
    let (written, resolved) = (entries(written), entries(resolved));
    if written.is_empty() {
        return WriteOutcome::Rejected(NackReason::UnknownDataPoint);
    }

    // The limits first. A duration can be refused and still take effect, so it is reached
    // only by a write that is otherwise acceptable.
    let mut duration = None;
    for key in written.iter().map(|entry| entry.key_id) {
        let value = resolved
            .iter()
            .find(|entry| entry.key_id == key)
            .and_then(|entry| entry.value.as_ref());
        if key == Some(FAILSAFE_DURATION_KEY) {
            duration = Some(
                value
                    .and_then(|value| value.duration.as_deref())
                    .and_then(crate::model::parse_iso8601_duration),
            );
            continue;
        }
        let system = systems
            .iter_mut()
            .find(|(direction, _)| key == Some(failsafe_limit_key_id(*direction)));
        let outcome = match (system, value.and_then(|value| value.scaled_number)) {
            (None, _) => WriteOutcome::Rejected(NackReason::UnknownDataPoint),
            (Some(_), None) => WriteOutcome::Rejected(NackReason::Unreadable),
            (Some((_, system)), Some(watts)) => system.on_failsafe_limit_write(watts, now),
        };
        if !outcome.is_accepted() {
            return outcome;
        }
    }

    let duration = match duration {
        None => return WriteOutcome::Accepted,
        Some(None) => return WriteOutcome::Rejected(NackReason::Unreadable),
        Some(Some(duration)) => duration,
    };
    // Implementation guide §2.9: one data point, writable while either use case permits it.
    let gates: Vec<_> = systems
        .iter()
        .map(|(_, system)| system.check_secondary_write())
        .collect();
    if let [Some(closed), ..] = gates[..]
        && gates.iter().all(Option::is_some)
    {
        return closed;
    }
    systems
        .iter_mut()
        .map(|(_, system)| system.set_failsafe_duration(duration))
        .fold(WriteOutcome::Accepted, |_, outcome| outcome)
}

impl crate::usecases::signals::Signals for ControllableSystemActor {
    /// Each state machine's signals, plus what only the actor knows.
    ///
    /// `…:guard` is the Energy Guard entity that holds both bindings (implementation
    /// guide §3.8) — the answer to "which of these energy managers is in charge?", which
    /// a laboratory driving a device with two of them has to be able to see.
    fn signals(&self, _: ()) -> crate::usecases::signals::SignalSet {
        use crate::usecases::signals::{Signal, SignalSet, SignalValue};
        use alloc::borrow::Cow;
        use alloc::format;

        let guard = match self.guard.as_ref() {
            Some(guard) => SignalValue::Text(Cow::Owned(format!(
                "{} entity {:?} feature {}",
                guard
                    .device
                    .as_ref()
                    .map(|device| device.as_str())
                    .unwrap_or("(local)"),
                guard.entity.as_deref().unwrap_or(&[]),
                guard.feature.map_or(0, |f| f.0),
            ))),
            None => SignalValue::Absent,
        };
        let mut signals = SignalSet::new();
        for (direction, system) in self.systems.iter() {
            let prefix = direction.signal_prefix();
            let records = self
                .audit
                .records()
                .filter(|record| record.direction == Some(direction))
                .count();
            for signal in system.signals(direction).iter() {
                signals = signals.with(signal.clone());
            }
            signals = signals
                .with(Signal::new(
                    Cow::Owned(format!("{prefix}:guard")),
                    guard.clone(),
                ))
                .with(Signal::new(
                    Cow::Owned(format!("{prefix}:auditRecords")),
                    SignalValue::Number(records as f64),
                ));
        }
        signals
    }
}
