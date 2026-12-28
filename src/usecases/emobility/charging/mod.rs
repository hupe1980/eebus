//! The machinery shared by the two use cases that set a car's charging current.
//!
//! Overload Protection ([`opev`](crate::usecases::emobility::opev)) and Optimization of
//! Self-Consumption ([`oscev`](crate::usecases::emobility::oscev)) are one exchange with
//! opposite meanings. Both give a car a current per phase in amperes, both watch a
//! four-second heartbeat, and both carry an error state that means what a missing
//! heartbeat means. [`Purpose`] is what differs:
//!
//! | | OPEV | OSCEV |
//! |---|---|---|
//! | `limitCategory` | `obligation`: a fuse | `recommendation`: surplus on offer |
//! | `scopeType` | `overloadProtection` | `selfConsumption` |
//! | when the manager is silent | the safe current applies | there is no offer |
//!
//! A car usually plays both, on the one `LoadControl` feature its entity may have, so
//! [`EvActor`] and [`OverloadGuardActor`] each run both. The obligation always binds:
//! [`EvActor::ceiling`] is what the car may never exceed, and [`EvActor::offer`] is the
//! surplus it may choose to follow, never above that ceiling.
//!
//! # A current the car cannot charge at is a pause
//!
//! A car has a minimum charging current: under IEC 61851 a pilot signal cannot ask for less
//! than 6 A, and below it the car does not charge. Neither side ever raises a value to that
//! minimum. A ceiling is there because the supply cannot carry more, and OPEV §2.4.3
//! expects a manager to "set the curtailment setpoints to zero" in an overload. So the
//! guard sends, and the car applies, **zero** for anything below the minimum, and both use
//! [`ChargingCurrents::within`] to decide it. Table 7 needs a value with every active limit
//! and puts no lower bound on it; Table 9 says what the car can charge *at*, and zero is the
//! one value outside it that cannot be misread as a request to charge.
//!
//! # Compared with LPC
//!
//! | | LPC | OPEV / OSCEV |
//! |---|---|---|
//! | What is limited | total active power, in watts | charging current, **per phase**, in amperes |
//! | Heartbeat timeout | 120 s | **4 s** ([OPEV-005], [OSCEV-005]) |
//! | On losing the peer | the failsafe power limit, for hours | a safe current, immediately |
//!
//! ```
//! use core::time::Duration;
//! use eebus::model::ElectricalConnectionPhaseName as Phase;
//! use eebus::usecases::emobility::charging::{ChargingCurrents, EvCharging};
//!
//! // A car that falls back to 6 A per phase if left alone.
//! let mut ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
//! assert_eq!(ev.effective(Phase::A), Some(6.0), "nothing heard from yet");
//!
//! // The manager is alive and allows 16 A on one phase, 10 A on the others.
//! let now = Duration::from_secs(1);
//! ev.on_heartbeat(now);
//! ev.on_limit(ChargingCurrents::new(16.0, 10.0, 10.0), now);
//! assert_eq!(ev.effective(Phase::A), Some(16.0));
//!
//! // Four seconds of silence and the safe current is back. [OPEV-005]
//! ev.handle_timeout(now + Duration::from_secs(5));
//! assert_eq!(ev.effective(Phase::A), Some(6.0));
//! assert!(ev.source().is_safe_fallback());
//! ```

use alloc::vec::Vec;
use core::time::Duration;

use crate::model::{
    ElectricalConnectionPhaseName as Phase, EntityType, FeatureType, Function, LoadControlCategory,
    ScopeType,
};
use crate::usecases::descriptor::FunctionUse;

use super::{actors, names};

mod ev;
mod guard;
mod payload;

pub use ev::{CurrentSource, EvActor, EvCharging, EvEvent, EvRefused, locate_guard};
pub use guard::{EvPeer, GuardEvent, OverloadGuardActor, RequireError, locate_all};
pub(crate) use payload::{
    CAPACITY_ID, ELECTRICAL_CONNECTION, FIRST_EVCEM_ID, FIRST_EVSOC_ID, POWER_BAND_ID, phase_id,
};
pub use payload::{
    LimitRefused, PhaseLimits, electrical_connection_feature, limit_data, limit_descriptions,
    load_control_feature, parameter_descriptions, permitted_value_sets, read_limits,
    read_permitted_range,
};

/// Which of the two current-curtailment use cases an actor is playing.
///
/// The state machine does not depend on this — a ceiling is a number of amperes either
/// way — but what the car is *told* about the number does, and that changes what a
/// well-behaved car does with it: an obligation is a fuse it must not blow, and a
/// recommendation is free solar power it may decline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// Overload Protection: the supply cannot carry more ([OPEV-001]).
    OverloadProtection,
    /// Optimization of Self-Consumption: there is self-produced power going spare
    /// ([OSCEV-001]).
    SelfConsumption,
}

impl Purpose {
    /// The `limitCategory` of the limit description (OPEV/OSCEV Table 6).
    ///
    /// The one element a car must not misread. `obligation` is a ceiling it may not
    /// exceed; `recommendation` is an offer, and a car that treats the second as the first
    /// will stop charging when the sun goes in.
    pub const fn limit_category(self) -> LoadControlCategory {
        match self {
            Self::OverloadProtection => LoadControlCategory::Obligation,
            Self::SelfConsumption => LoadControlCategory::Recommendation,
        }
    }

    /// The `scopeType` of the limit description.
    pub const fn scope_type(self) -> ScopeType {
        match self {
            Self::OverloadProtection => ScopeType::OverloadProtection,
            Self::SelfConsumption => ScopeType::SelfConsumption,
        }
    }

    /// The use-case name a device announces in `nodeManagementUseCaseData`.
    pub const fn use_case_name(self) -> &'static str {
        match self {
            Self::OverloadProtection => names::OPEV,
            Self::SelfConsumption => names::OSCEV,
        }
    }

    /// The prefix runtime signals are named with: `opev` or `oscev`.
    pub const fn signal_prefix(self) -> &'static str {
        match self {
            Self::OverloadProtection => "opev",
            Self::SelfConsumption => "oscev",
        }
    }

    /// The name of scenario 1, as the specification writes it.
    pub const fn scenario_one_name(self) -> &'static str {
        match self {
            Self::OverloadProtection => "Energy Guard curtails charging current of EV",
            Self::SelfConsumption => "CEM informs EV about self-produced current",
        }
    }
}

/// The version this implementation speaks.
///
/// OPEV 1.0.1b and OSCEV 1.0.1b both carry `1.0.1` as their `useCaseVersion`; the `b` is a
/// document sub-revision, which is why the descriptors state it separately.
pub const VERSION: &str = "1.0.1";

/// How long the car waits before falling back to its safe current ([OPEV-005]).
///
/// Four seconds, where LPC allows a hundred and twenty. A charging current is followed
/// immediately, so the protection can be that tight — and the fuse it protects does not
/// wait either.
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(4);

/// The actor names an energy manager may use for this use case (§3.2.2.1).
///
/// `CEM` for something that manages energy, `EnergyGuard` for something that only guards.
/// A car looking for a counterpart accepts either, because the specification lets the
/// manager choose.
pub const ENERGY_GUARD_ACTORS: &[&str] = &[actors::CEM, actors::ENERGY_GUARD];

/// How many decimal places a charging current keeps on the wire: milliamperes.
const DECIMALS: u8 = 3;

/// The three phases, in the order the limits are numbered.
pub const PHASES: [Phase; 3] = [Phase::A, Phase::B, Phase::C];

/// A charging current per phase, in amperes.
///
/// A car that cannot charge asymmetrically uses [`same`](Self::same) and the Energy Guard
/// writes the same value to all three; a car that can takes three different ones
/// ([OPEV-002]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChargingCurrents {
    /// Phase A, in amperes.
    pub a: Option<f64>,
    /// Phase B.
    pub b: Option<f64>,
    /// Phase C.
    pub c: Option<f64>,
}

impl ChargingCurrents {
    /// A current for each phase.
    pub fn new(a: f64, b: f64, c: f64) -> Self {
        Self {
            a: Some(a),
            b: Some(b),
            c: Some(c),
        }
    }

    /// The same current on every phase, which is what a symmetric charger takes.
    pub fn same(amperes: f64) -> Self {
        Self::new(amperes, amperes, amperes)
    }

    /// A current on one phase only, for a single-phase connection.
    pub fn single(phase: Phase, amperes: f64) -> Self {
        let mut currents = Self::default();
        currents.set(phase, Some(amperes));
        currents
    }

    /// The current on one phase.
    pub fn get(&self, phase: Phase) -> Option<f64> {
        self.get_ref(&phase)
    }

    /// The current on one phase, without taking ownership of the name.
    pub fn get_ref(&self, phase: &Phase) -> Option<f64> {
        match phase {
            Phase::A => self.a,
            Phase::B => self.b,
            Phase::C => self.c,
            _ => None,
        }
    }

    /// Sets the current on one phase.
    pub fn set(&mut self, phase: Phase, amperes: Option<f64>) {
        match &phase {
            Phase::A => self.a = amperes,
            Phase::B => self.b = amperes,
            Phase::C => self.c = amperes,
            _ => {}
        }
    }

    /// The smallest current set, which is what a symmetric charger is held to.
    pub fn smallest(&self) -> Option<f64> {
        [self.a, self.b, self.c]
            .into_iter()
            .flatten()
            .fold(None, |acc: Option<f64>, v| {
                Some(acc.map_or(v, |a| a.min(v)))
            })
    }

    /// The phases with a current set.
    pub fn phases(&self) -> impl Iterator<Item = (Phase, f64)> + '_ {
        PHASES
            .iter()
            .filter_map(|phase| self.get_ref(phase).map(|amps| (phase.clone(), amps)))
    }

    /// Every current as the car can follow it: capped at the maximum of its phase, and
    /// **zero** where it is below the minimum.
    ///
    /// Never higher than what went in. Both sides apply this, so the current a guard is
    /// told was accepted is the one the car charges at. A phase the car published no band
    /// for keeps its value, and one that is no number at all is a pause.
    #[must_use]
    pub fn within(mut self, band: &ChargingBand) -> Self {
        for phase in PHASES {
            let Some(amperes) = self.get_ref(&phase) else {
                continue;
            };
            let (min, max) = band.for_phase(&phase).unwrap_or((0.0, f64::INFINITY));
            let capped = if amperes > max { max } else { amperes };
            let followed = if capped >= min {
                whole_milliamperes(capped)
            } else {
                0.0
            };
            self.set(phase, Some(followed));
        }
        self
    }

    /// The lower of two currents on each phase, where [`None`] is no limit at all.
    #[must_use]
    pub(crate) fn at_most(mut self, other: &Self) -> Self {
        for phase in PHASES {
            if let (Some(own), Some(cap)) = (self.get_ref(&phase), other.get_ref(&phase))
                && cap < own
            {
                self.set(phase, Some(cap));
            }
        }
        self
    }
}

/// Rounds **down** to what the wire carries: a ceiling rounded up is a ceiling raised.
///
/// The slack absorbs binary fractions such as `16.1 * 1000.0`, and the cast saturates.
fn whole_milliamperes(amperes: f64) -> f64 {
    if amperes > 0.0 {
        ((amperes * 1_000.0 + 1e-6) as i64) as f64 / 1_000.0
    } else {
        0.0
    }
}

/// The band a car can charge in, per phase, in amperes (Table 9).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChargingBand {
    per_phase: Vec<(Phase, (f64, f64))>,
}

impl ChargingBand {
    /// An empty band: the car has said nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same band on all three phases, for a car that charges symmetrically.
    pub fn uniform(min: f64, max: f64) -> Self {
        PHASES
            .into_iter()
            .fold(Self::new(), |band, phase| band.with(phase, min, max))
    }

    /// Records one phase's band.
    #[must_use]
    pub fn with(mut self, phase: Phase, min: f64, max: f64) -> Self {
        let band = (min.min(max), max.max(min));
        match self.per_phase.iter_mut().find(|(known, _)| known == &phase) {
            Some((_, stored)) => *stored = band,
            None => self.per_phase.push((phase, band)),
        }
        self
    }

    /// The band on one phase, where the car published one.
    pub fn for_phase(&self, phase: &Phase) -> Option<(f64, f64)> {
        self.per_phase
            .iter()
            .find(|(known, _)| known == phase)
            .map(|(_, band)| *band)
    }

    /// The phases the car published a band for.
    pub fn phases(&self) -> impl Iterator<Item = &Phase> {
        self.per_phase.iter().map(|(phase, _)| phase)
    }

    /// Whether the car has published any band at all.
    pub fn is_empty(&self) -> bool {
        self.per_phase.is_empty()
    }
}

// ---- the feature tables both use cases share ------------------------------------
//
// OPEV Table 5 and OSCEV Table 5 are the same table. What differs is the use-case name
// the descriptors carry, which is why the descriptors live in the two modules and the
// tables live here.

pub(super) const EV_ENTITIES: &[EntityType] = &[EntityType::EV];
pub(super) const GUARD_ENTITIES: &[EntityType] = &[EntityType::CEM];

pub(super) const EV_FUNCTIONS: &[FunctionUse] = &[
    FunctionUse::server(
        FeatureType::LoadControl,
        Function::LoadControlLimitDescriptionListData,
    ),
    FunctionUse::server_writeable(FeatureType::LoadControl, Function::LoadControlLimitListData),
    FunctionUse::server(
        FeatureType::ElectricalConnection,
        Function::ElectricalConnectionParameterDescriptionListData,
    ),
    FunctionUse::server(
        FeatureType::ElectricalConnection,
        Function::ElectricalConnectionPermittedValueSetListData,
    ),
];

pub(super) const EV_WATCHES: &[FunctionUse] = &[
    // [OPEV-005], [OSCEV-005]: "SHALL be sent at least each heartbeatTimeout period",
    // and that period is at most four seconds — so here the cadence and the tolerance
    // are the same number, which is not true of LPC.
    FunctionUse::client(
        FeatureType::DeviceDiagnosis,
        Function::DeviceDiagnosisHeartbeatData,
    )
    .periodic(HEARTBEAT_TIMEOUT),
    FunctionUse::client(
        FeatureType::DeviceDiagnosis,
        Function::DeviceDiagnosisStateData,
    ),
];

pub(super) const GUARD_WRITES: &[FunctionUse] = &[
    FunctionUse::client(
        FeatureType::LoadControl,
        Function::LoadControlLimitDescriptionListData,
    ),
    FunctionUse::client_writes(FeatureType::LoadControl, Function::LoadControlLimitListData),
    FunctionUse::client(
        FeatureType::ElectricalConnection,
        Function::ElectricalConnectionParameterDescriptionListData,
    ),
    FunctionUse::client(
        FeatureType::ElectricalConnection,
        Function::ElectricalConnectionPermittedValueSetListData,
    ),
];

pub(super) const GUARD_SERVES: &[FunctionUse] = &[
    FunctionUse::server(
        FeatureType::DeviceDiagnosis,
        Function::DeviceDiagnosisHeartbeatData,
    )
    .periodic(HEARTBEAT_TIMEOUT),
    FunctionUse::server(
        FeatureType::DeviceDiagnosis,
        Function::DeviceDiagnosisStateData,
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// A value below the minimum is a pause and never the minimum; one above the maximum
    /// is the maximum (OPEV §2.4.3).
    #[test]
    fn a_current_below_the_minimum_is_a_pause_and_is_never_raised() {
        let band = ChargingBand::uniform(6.0, 16.0);
        let currents = ChargingCurrents::new(2.0, 32.0, 10.0).within(&band);
        assert_eq!(currents, ChargingCurrents::new(0.0, 16.0, 10.0));
        assert_eq!(
            ChargingCurrents::new(0.0, 6.0, -4.0).within(&band),
            ChargingCurrents::new(0.0, 6.0, 0.0)
        );
        assert_eq!(
            ChargingCurrents::same(f64::NAN).within(&band),
            ChargingCurrents::same(0.0),
            "not a number is not a permission"
        );
    }

    #[test]
    fn rounding_to_the_wire_never_raises_a_ceiling() {
        let within = |amps| ChargingCurrents::same(amps).within(&ChargingBand::new()).a;
        assert_eq!(within(15.999_9), Some(15.999));
        assert_eq!(within(16.1), Some(16.1));
        assert_eq!(within(4.35), Some(4.35));
    }

    #[test]
    fn a_phase_without_a_band_keeps_its_current() {
        let band = ChargingBand::new().with(Phase::A, 6.0, 16.0);
        assert_eq!(
            ChargingCurrents::same(20.0).within(&band),
            ChargingCurrents::new(16.0, 20.0, 20.0)
        );
    }
}
