//! What the two use cases put on the wire, and how it is read back.

use alloc::vec;
use alloc::vec::Vec;

use crate::model::{
    CmdData, ElectricalConnectionId, ElectricalConnectionParameterDescriptionData,
    ElectricalConnectionParameterDescriptionListData, ElectricalConnectionParameterId,
    ElectricalConnectionPermittedValueSetData, ElectricalConnectionPermittedValueSetListData,
    ElectricalConnectionPhaseName as Phase, FeatureType, Function, LoadControlLimitData,
    LoadControlLimitDescriptionData, LoadControlLimitDescriptionListData, LoadControlLimitId,
    LoadControlLimitListData, LoadControlLimitType, MeasurementId, Role, ScaledNumber,
    ScaledNumberRange, ScaledNumberSet, ScopeType, UnitOfMeasurement,
};
use crate::spine::{LocalFeature, Operations};
use crate::usecases::addressing::{Parameter, ParameterIds};

use super::{ChargingBand, ChargingCurrents, DECIMALS, PHASES, Purpose};

// ---- how this implementation numbers a car's lists --------------------------------
//
// OPEV and OSCEV §3.2.1.2: "There SHALL be at maximum one Feature with the Feature Type in
// the Entity", so every use case a car plays shares three features and their identifiers
// have to be disjoint. One allocation, used by all of them:
//
//   connection   1
//   limit        1-3 obligation, 4-6 recommendation, one per phase
//   parameter,   1-3 the current on each phase, which is also what EVCEM measures
//   measurement  10 the EVCC power band; 11-29 other EVCEM; 30 the EVSOC capacity;
//                31 and up other EVSOC

pub(crate) const POWER_BAND_ID: u32 = 10;
pub(crate) const FIRST_EVCEM_ID: u32 = 11;
pub(crate) const CAPACITY_ID: u32 = 30;
pub(crate) const FIRST_EVSOC_ID: u32 = 31;

/// The one connection a car describes.
pub(crate) const ELECTRICAL_CONNECTION: ElectricalConnectionId = ElectricalConnectionId(1);

/// The `measurementId` and `parameterId` of the current on one phase.
pub(crate) fn phase_id(phase: &Phase) -> Option<u32> {
    PHASES
        .iter()
        .position(|known| known == phase)
        .map(|index| index as u32 + 1)
}

fn limit_id(purpose: Purpose, phase: &Phase) -> Option<LoadControlLimitId> {
    let offset = match purpose {
        Purpose::OverloadProtection => 0,
        Purpose::SelfConsumption => PHASES.len() as u32,
    };
    Some(LoadControlLimitId(phase_id(phase)? + offset))
}

/// Which `limitId` a car keeps each phase's current limit under.
///
/// Two functions say it between them and neither says it alone. The limit descriptions
/// (Table 6) give `limitId` and the `measurementId` it points at; the parameter
/// descriptions (Table 8) give that `measurementId` a phase. A manager that skipped the
/// correlation and used its own numbering would be writing to real limits of the car's —
/// acknowledged, applied, and on the wrong phase.
///
/// Feed it both description payloads, in either order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PhaseLimits {
    /// What each parameter describes, which is where a `measurementId` gets its phase.
    parameters: ParameterIds,
    /// `limitId` to `measurementId`, from the limit descriptions of this purpose.
    limits: Vec<(LoadControlLimitId, MeasurementId)>,
}

impl PhaseLimits {
    /// Nothing known yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The numbering this implementation publishes for a car charging on `phases`.
    pub(crate) fn own(purpose: Purpose, phases: &[Phase]) -> Self {
        let mut limits = Self::new();
        limits.learn(&parameter_descriptions(phases), purpose);
        limits.learn(&limit_descriptions(purpose, phases), purpose);
        limits
    }

    /// Learns what one description payload says, and reports whether it was one.
    ///
    /// `purpose` is what keeps the two use cases apart: a car curtailed for overload
    /// protection *and* offered surplus publishes two limits per phase, an `obligation`
    /// and a `recommendation`, and writing a recommendation where an obligation was meant
    /// tells the car it may ignore the fuse.
    pub fn learn(&mut self, data: &CmdData, purpose: Purpose) -> bool {
        match data {
            CmdData::LoadControlLimitDescriptionListData(list) => {
                for entry in list.load_control_limit_description_data.iter().flatten() {
                    let (Some(limit), Some(measurement)) = (entry.limit_id, entry.measurement_id)
                    else {
                        continue;
                    };
                    if entry.limit_type != Some(LoadControlLimitType::MaxValueLimit)
                        || entry.limit_category != Some(purpose.limit_category())
                        || entry.scope_type != Some(purpose.scope_type())
                    {
                        continue;
                    }
                    match self.limits.iter_mut().find(|(id, _)| *id == limit) {
                        Some((_, stored)) => *stored = measurement,
                        None => self.limits.push((limit, measurement)),
                    }
                }
                true
            }
            _ => self.parameters.learn(data),
        }
    }

    /// The parameter describing the current one phase is limited in.
    ///
    /// Reached through the limit's own `measurementId`, so a power band on the same feature
    /// (EVCC scenario 6) is never taken for a current one.
    fn parameter_for(&self, phase: &Phase) -> Option<&Parameter> {
        self.limits
            .iter()
            .filter_map(|(_, measurement)| self.parameters.of_measurement(*measurement))
            .find(|parameter| parameter.phases.as_ref() == Some(phase))
    }

    /// The phase a `limitId` of this purpose belongs to.
    fn phase_of(&self, limit: LoadControlLimitId) -> Option<Phase> {
        let (_, measurement) = self.limits.iter().find(|(id, _)| *id == limit)?;
        self.parameters.phase_of_measurement(*measurement).cloned()
    }

    /// The car's `limitId` for one phase, once both descriptions have arrived.
    pub fn limit_for(&self, phase: &Phase) -> Option<LoadControlLimitId> {
        self.limits
            .iter()
            .find(|(_, measurement)| {
                self.parameters.phase_of_measurement(*measurement) == Some(phase)
            })
            .map(|(limit, _)| *limit)
    }

    /// The phases this car publishes a limit for, in the order the limits are numbered.
    pub fn phases(&self) -> Vec<Phase> {
        let mut found: Vec<(LoadControlLimitId, Phase)> = PHASES
            .iter()
            .filter_map(|phase| Some((self.limit_for(phase)?, phase.clone())))
            .collect();
        found.sort_by_key(|(id, _)| id.get());
        found.into_iter().map(|(_, phase)| phase).collect()
    }

    /// Whether any phase can be addressed at all.
    pub fn is_known(&self) -> bool {
        PHASES.iter().any(|phase| self.limit_for(phase).is_some())
    }
}

// ---- what the car publishes ----------------------------------------------------

/// Builds the `LoadControl` feature a car serves (Table 5).
///
/// Writes are deferred: whether a current can be followed is the car's decision, and
/// nothing else can make it.
pub fn load_control_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::LoadControl, Role::Server)
        .with_deferred_writes()
        .with_function(
            Function::LoadControlLimitDescriptionListData,
            Operations::read(),
        )
        .with_function(Function::LoadControlLimitListData, Operations::read_write())
}

/// Builds the `ElectricalConnection` feature that says what the car can take (Table 5).
pub fn electrical_connection_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::ElectricalConnection, Role::Server)
        .with_function(
            Function::ElectricalConnectionParameterDescriptionListData,
            Operations::read(),
        )
        .with_function(
            Function::ElectricalConnectionPermittedValueSetListData,
            Operations::read(),
        )
}

/// The limit descriptions a car publishes, one per phase (Table 6).
///
/// `maxValueLimit` in amperes either way: the number written is a ceiling on current, not
/// a power and not a target. What [`Purpose`] decides is the pair a car reads to know
/// whether it *must* stay below it — `obligation` and `overloadProtection` — or *may* —
/// `recommendation` and `selfConsumption`.
pub fn limit_descriptions(purpose: Purpose, phases: &[Phase]) -> CmdData {
    CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
        load_control_limit_description_data: Some(
            phases
                .iter()
                .filter_map(|phase| {
                    let id = limit_id(purpose, phase)?;
                    Some(LoadControlLimitDescriptionData {
                        limit_id: Some(id),
                        limit_type: Some(LoadControlLimitType::MaxValueLimit),
                        limit_category: Some(purpose.limit_category()),
                        // The foreign identifier that ties this limit to the measurement
                        // of the same phase, where the car publishes one.
                        measurement_id: Some(MeasurementId(phase_id(phase)?)),
                        unit: Some(UnitOfMeasurement::A),
                        scope_type: Some(purpose.scope_type()),
                        ..Default::default()
                    })
                })
                .collect(),
        ),
    })
}

/// The limits on every phase `limits` describes, as `loadControlLimitListData` (Table 7).
///
/// A phase with a current is an active limit where `in_force`; a phase without one is
/// written with `isLimitActive: false`, which is how a manager says no curtailment is
/// needed ([OPEV-004]). Every phase is named either way: one left out of a write keeps
/// whatever limit it had.
pub fn limit_data(currents: &ChargingCurrents, in_force: bool, limits: &PhaseLimits) -> CmdData {
    CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(
            limits
                .phases()
                .into_iter()
                .filter_map(|phase| {
                    let amperes = currents.get_ref(&phase);
                    Some(LoadControlLimitData {
                        limit_id: Some(limits.limit_for(&phase)?),
                        is_limit_changeable: Some(true),
                        is_limit_active: Some(in_force && amperes.is_some()),
                        value: amperes.map(|amperes| {
                            ScaledNumber::from_f64(amperes, DECIMALS)
                                .unwrap_or(ScaledNumber::whole(0))
                        }),
                        ..Default::default()
                    })
                })
                .collect(),
        ),
    })
}

/// The parameter descriptions tying each phase to its measurement (Table 8).
pub fn parameter_descriptions(phases: &[Phase]) -> CmdData {
    CmdData::ElectricalConnectionParameterDescriptionListData(
        ElectricalConnectionParameterDescriptionListData {
            electrical_connection_parameter_description_data: Some(
                phases
                    .iter()
                    .filter_map(|phase| {
                        let id = phase_id(phase)?;
                        Some(ElectricalConnectionParameterDescriptionData {
                            electrical_connection_id: Some(ELECTRICAL_CONNECTION),
                            parameter_id: Some(ElectricalConnectionParameterId(id)),
                            measurement_id: Some(MeasurementId(id)),
                            ac_measured_phases: Some(phase.clone()),
                            scope_type: Some(ScopeType::AcCurrent),
                            ..Default::default()
                        })
                    })
                    .collect(),
            ),
        },
    )
}

/// The band the car can charge in, on each of its phases (Table 9).
pub fn permitted_value_sets((min, max): (f64, f64), phases: &[Phase]) -> CmdData {
    CmdData::ElectricalConnectionPermittedValueSetListData(
        ElectricalConnectionPermittedValueSetListData {
            electrical_connection_permitted_value_set_data: Some(
                phases
                    .iter()
                    .filter_map(|phase| {
                        Some(ElectricalConnectionPermittedValueSetData {
                            electrical_connection_id: Some(ELECTRICAL_CONNECTION),
                            parameter_id: Some(ElectricalConnectionParameterId(phase_id(phase)?)),
                            permitted_value_set: Some(vec![ScaledNumberSet {
                                range: Some(vec![ScaledNumberRange {
                                    min: ScaledNumber::from_f64(min, DECIMALS),
                                    max: ScaledNumber::from_f64(max, DECIMALS),
                                }]),
                                ..Default::default()
                            }]),
                        })
                    })
                    .collect(),
            ),
        },
    )
}

/// Why a car cannot apply a `loadControlLimitListData` write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LimitRefused {
    /// The write names a `limitId` this car does not publish, or none at all.
    #[error("the write names no limit of this car")]
    UnknownLimit,
    /// A limit is active and carries no readable value. Table 7: "If isLimitActive is set
    /// to \"true\", the value SHALL be set". Reading it as no limit would lift a ceiling the
    /// manager has just said is in force.
    #[error("an active limit carries no readable value")]
    ActiveWithoutValue,
}

/// Reads a write to a car's limits as the currents of one purpose.
///
/// `written` is the write as it arrived and says which phases are addressed; `resolved` is
/// what the list holds with the write merged in and says what they become
/// ([`WriteRequest`](crate::spine::WriteRequest) carries both). `standing` is what applies
/// now and stays on every phase the write does not name.
///
/// [`Ok(None)`](None) when the write addresses no limit of this purpose.
///
/// # Errors
///
/// [`LimitRefused::ActiveWithoutValue`] where an addressed limit is active, or no longer
/// there, without a value to apply.
pub fn read_limits(
    written: &CmdData,
    resolved: &CmdData,
    limits: &PhaseLimits,
    standing: ChargingCurrents,
) -> Result<Option<ChargingCurrents>, LimitRefused> {
    let (CmdData::LoadControlLimitListData(written), CmdData::LoadControlLimitListData(resolved)) =
        (written, resolved)
    else {
        return Err(LimitRefused::UnknownLimit);
    };
    let mut currents = None;
    for entry in written.load_control_limit_data.iter().flatten() {
        let Some((id, phase)) = entry
            .limit_id
            .and_then(|id| Some((id, limits.phase_of(id)?)))
        else {
            continue;
        };
        let entry = resolved
            .load_control_limit_data
            .iter()
            .flatten()
            .find(|held| held.limit_id == Some(id))
            .ok_or(LimitRefused::ActiveWithoutValue)?;
        // Table 7: deactivated means the value is ignored, and omitted means active.
        let amperes = if entry.is_limit_active == Some(false) {
            None
        } else {
            Some(
                entry
                    .value
                    .as_ref()
                    .and_then(ScaledNumber::to_f64)
                    .filter(|amperes| amperes.is_finite())
                    .ok_or(LimitRefused::ActiveWithoutValue)?,
            )
        };
        currents.get_or_insert(standing).set(phase, amperes);
    }
    Ok(currents)
}

/// Reads the band a car said it can charge in, on each phase `limits` describes (Table 9).
///
/// Only the sets of the parameters the limits point at: the same function carries EVCC's
/// power band, in watts.
pub fn read_permitted_range(data: &CmdData, limits: &PhaseLimits) -> ChargingBand {
    let mut band = ChargingBand::new();
    let CmdData::ElectricalConnectionPermittedValueSetListData(list) = data else {
        return band;
    };
    for phase in PHASES {
        let Some(parameter) = limits.parameter_for(&phase) else {
            continue;
        };
        let range = list
            .electrical_connection_permitted_value_set_data
            .iter()
            .flatten()
            .filter(|entry| {
                entry.parameter_id == Some(parameter.parameter)
                    && (entry.electrical_connection_id.is_none()
                        || entry.electrical_connection_id == parameter.connection)
            })
            .flat_map(|entry| entry.permitted_value_set.iter().flatten())
            .flat_map(|set| set.range.iter().flatten())
            .find_map(|range| Some((range.min.as_ref()?.to_f64()?, range.max.as_ref()?.to_f64()?)));
        if let Some((min, max)) = range {
            band = band.with(phase, min, max);
        }
    }
    band
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A car whose phases are not numbered the way this crate numbers its own.
    ///
    /// Table 6's `<x1>`…`<x3>` are placeholders, so this is ordinary. The manager has to
    /// read the car's two description functions and compose them; using its own numbering
    /// would curtail phase B while leaving phase A — the one the fuse was worried
    /// about — at full current, and the car would acknowledge it.
    #[test]
    fn a_cars_phases_are_found_from_its_own_descriptions() {
        // This car: phase B on limit 1, phase A on 2, phase C on 3.
        let mut limits = PhaseLimits::new();
        limits.learn(
            &CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
                load_control_limit_description_data: Some(vec![
                    described(1, 10, Purpose::OverloadProtection),
                    described(2, 20, Purpose::OverloadProtection),
                    described(3, 30, Purpose::OverloadProtection),
                ]),
            }),
            Purpose::OverloadProtection,
        );
        limits.learn(
            &CmdData::ElectricalConnectionParameterDescriptionListData(
                ElectricalConnectionParameterDescriptionListData {
                    electrical_connection_parameter_description_data: Some(vec![
                        parameter(10, Phase::B),
                        parameter(20, Phase::A),
                        parameter(30, Phase::C),
                    ]),
                },
            ),
            Purpose::OverloadProtection,
        );

        assert_eq!(limits.limit_for(&Phase::A), Some(LoadControlLimitId(2)));
        assert_eq!(limits.limit_for(&Phase::B), Some(LoadControlLimitId(1)));
        assert_eq!(limits.limit_for(&Phase::C), Some(LoadControlLimitId(3)));

        // And a write lands where the car keeps each phase.
        let currents = ChargingCurrents::single(Phase::A, 6.0);
        let CmdData::LoadControlLimitListData(list) = limit_data(&currents, true, &limits) else {
            panic!("expected the limits");
        };
        let active: Vec<_> = list
            .load_control_limit_data
            .iter()
            .flatten()
            .filter(|entry| entry.is_limit_active == Some(true))
            .filter_map(|entry| entry.limit_id)
            .collect();
        assert_eq!(
            active,
            [LoadControlLimitId(2)],
            "phase A is limit 2 on this car"
        );
    }

    /// A car offered surplus *and* held under the fuse publishes two limits per phase.
    ///
    /// Writing the obligation into the recommendation tells the car it may ignore the
    /// number, which is the difference between a protected supply and a tripped one.
    #[test]
    fn an_obligation_is_not_written_into_a_recommendation() {
        let descriptions =
            CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
                load_control_limit_description_data: Some(vec![
                    described(1, 10, Purpose::SelfConsumption),
                    described(4, 10, Purpose::OverloadProtection),
                ]),
            });
        let parameters = CmdData::ElectricalConnectionParameterDescriptionListData(
            ElectricalConnectionParameterDescriptionListData {
                electrical_connection_parameter_description_data: Some(vec![parameter(
                    10,
                    Phase::A,
                )]),
            },
        );

        let mut obligation = PhaseLimits::new();
        obligation.learn(&descriptions, Purpose::OverloadProtection);
        obligation.learn(&parameters, Purpose::OverloadProtection);
        assert_eq!(
            obligation.limit_for(&Phase::A),
            Some(LoadControlLimitId(4)),
            "overload protection is the obligation"
        );

        let mut recommendation = PhaseLimits::new();
        recommendation.learn(&descriptions, Purpose::SelfConsumption);
        recommendation.learn(&parameters, Purpose::SelfConsumption);
        assert_eq!(
            recommendation.limit_for(&Phase::A),
            Some(LoadControlLimitId(1)),
            "self-consumption is the recommendation"
        );
    }

    /// Neither description is usable alone.
    #[test]
    fn a_phase_with_only_half_its_description_is_not_addressed() {
        let mut limits = PhaseLimits::new();
        limits.learn(
            &CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
                load_control_limit_description_data: Some(vec![described(
                    1,
                    10,
                    Purpose::OverloadProtection,
                )]),
            }),
            Purpose::OverloadProtection,
        );
        assert!(!limits.is_known(), "no phase has been named yet");
        assert_eq!(limits.limit_for(&Phase::A), None);
    }

    fn described(
        limit: u32,
        measurement: u32,
        purpose: Purpose,
    ) -> LoadControlLimitDescriptionData {
        LoadControlLimitDescriptionData {
            limit_id: Some(LoadControlLimitId(limit)),
            limit_type: Some(LoadControlLimitType::MaxValueLimit),
            limit_category: Some(purpose.limit_category()),
            measurement_id: Some(MeasurementId(measurement)),
            unit: Some(UnitOfMeasurement::A),
            scope_type: Some(purpose.scope_type()),
            ..Default::default()
        }
    }

    fn parameter(measurement: u32, phase: Phase) -> ElectricalConnectionParameterDescriptionData {
        ElectricalConnectionParameterDescriptionData {
            electrical_connection_id: Some(ElectricalConnectionId(1)),
            parameter_id: Some(ElectricalConnectionParameterId(measurement)),
            measurement_id: Some(MeasurementId(measurement)),
            ac_measured_phases: Some(phase),
            ..Default::default()
        }
    }

    /// Table 6: a ceiling on current for the sake of a fuse, in amperes.
    #[test]
    fn the_limit_description_says_amperes_and_overload_protection() {
        let CmdData::LoadControlLimitDescriptionListData(list) =
            limit_descriptions(Purpose::OverloadProtection, &PHASES)
        else {
            panic!("expected the descriptions");
        };
        let entries = list.load_control_limit_description_data.as_ref().unwrap();
        assert_eq!(entries.len(), 3);
        for entry in entries {
            assert_eq!(entry.unit.as_ref(), Some(&UnitOfMeasurement::A));
            assert_eq!(
                entry.scope_type.as_ref(),
                Some(&ScopeType::OverloadProtection)
            );
            assert_eq!(
                entry.limit_type.as_ref(),
                Some(&LoadControlLimitType::MaxValueLimit)
            );
            assert_eq!(
                entry.limit_category.as_ref(),
                Some(&crate::model::LoadControlCategory::Obligation)
            );
        }
        assert_eq!(entries[0].limit_id, Some(LoadControlLimitId(1)));
        assert_eq!(entries[2].limit_id, Some(LoadControlLimitId(3)));
    }

    fn limits() -> PhaseLimits {
        PhaseLimits::own(Purpose::OverloadProtection, &PHASES)
    }

    /// [OPEV-002]: each phase carries its own limit, so a car can charge asymmetrically.
    #[test]
    fn opev_002_each_phase_is_limited_on_its_own() {
        let currents = ChargingCurrents::new(16.0, 6.0, 10.0);
        let written = limit_data(&currents, true, &limits());
        let back = read_limits(&written, &written, &limits(), ChargingCurrents::default());
        assert_eq!(back, Ok(Some(currents)));
    }

    /// Table 7: a deactivated limit's value is ignored.
    #[test]
    fn a_deactivated_limit_carries_no_current() {
        let written = limit_data(&ChargingCurrents::same(16.0), false, &limits());
        let back = read_limits(&written, &written, &limits(), ChargingCurrents::same(6.0));
        assert_eq!(back, Ok(Some(ChargingCurrents::default())));
    }

    /// Table 7: with `isLimitActive` the value SHALL be set. Without one there is nothing
    /// to apply, which is not the same as nothing to observe.
    #[test]
    fn an_active_limit_without_a_value_is_refused() {
        let written = CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(1)),
                is_limit_active: Some(true),
                ..Default::default()
            }]),
        });
        assert_eq!(
            read_limits(&written, &written, &limits(), ChargingCurrents::same(6.0)),
            Err(LimitRefused::ActiveWithoutValue)
        );
    }

    /// Table 9 round-trips, which is how the manager learns the band.
    #[test]
    fn the_permitted_range_round_trips() {
        let band = read_permitted_range(&permitted_value_sets((6.0, 16.0), &PHASES), &limits());
        for phase in PHASES {
            assert_eq!(band.for_phase(&phase), Some((6.0, 16.0)));
        }
    }

    /// Only the set the limit points at is the band: not the power band EVCC scenario 6
    /// puts on the same feature, and not another connection's parameter of the same number.
    #[test]
    fn a_permitted_set_for_another_parameter_is_not_the_charging_band() {
        // 029-audit-hardening/SR-023
        let set = |connection, parameter, min, max| ElectricalConnectionPermittedValueSetData {
            electrical_connection_id: Some(ElectricalConnectionId(connection)),
            parameter_id: Some(ElectricalConnectionParameterId(parameter)),
            permitted_value_set: Some(vec![ScaledNumberSet {
                range: Some(vec![ScaledNumberRange {
                    min: ScaledNumber::from_f64(min, 3),
                    max: ScaledNumber::from_f64(max, 3),
                }]),
                ..Default::default()
            }]),
        };
        let published = CmdData::ElectricalConnectionPermittedValueSetListData(
            ElectricalConnectionPermittedValueSetListData {
                electrical_connection_permitted_value_set_data: Some(vec![
                    set(1, POWER_BAND_ID, 1_400.0, 11_000.0),
                    set(2, 1, 230.0, 400.0),
                    set(1, 1, 6.0, 16.0),
                ]),
            },
        );

        let band = read_permitted_range(&published, &limits());
        assert_eq!(band.for_phase(&Phase::A), Some((6.0, 16.0)));
        assert_eq!(band.phases().count(), 1);
    }
}
