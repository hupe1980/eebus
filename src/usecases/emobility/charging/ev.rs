//! The car: what current it may charge at, and why.

use alloc::vec::Vec;
use core::time::Duration;

use crate::model::{
    AddressDevice, CmdData, ElectricalConnectionPhaseName as Phase, FeatureAddress, FeatureType,
    Function, MsgCounter, Role,
};
use crate::spine::{Engine, ErrorNumber, RemoteDevice, SpineEvent, WriteRequest};
use crate::usecases::UnitId;
use crate::usecases::emobility::{evsecc, oscev};
use crate::usecases::exchange::{Presence, describe_entries, publish_entries};

use super::payload::{
    LimitRefused, PhaseLimits, limit_data, limit_descriptions, parameter_descriptions,
    permitted_value_sets, read_limits,
};
use super::{
    ChargingBand, ChargingCurrents, ENERGY_GUARD_ACTORS, HEARTBEAT_TIMEOUT, PHASES, Purpose,
};

/// Why the car is charging at the current it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurrentSource {
    /// No limit has been written in this session, or no heartbeat heard.
    NotYetCurtailed,
    /// The Energy Guard's limit applies.
    Curtailed,
    /// The Energy Guard has gone quiet for longer than four seconds ([OPEV-005]).
    GuardSilent,
    /// The Energy Guard has announced a failure ([OPEV-007]).
    GuardFailed,
}

impl CurrentSource {
    /// Whether the car is on its own safe current rather than the manager's.
    pub fn is_safe_fallback(self) -> bool {
        !matches!(self, CurrentSource::Curtailed)
    }

    /// The name a debug interface reports this under.
    pub const fn as_str(self) -> &'static str {
        match self {
            CurrentSource::NotYetCurtailed => "notYetCurtailed",
            CurrentSource::Curtailed => "curtailed",
            CurrentSource::GuardSilent => "guardSilent",
            CurrentSource::GuardFailed => "guardFailed",
        }
    }
}

impl core::fmt::Display for CurrentSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The car's side of one use case: what current applies, and why.
///
/// Three inputs and one output. The inputs are the Energy Guard's limit, its heartbeat and
/// its operating state; the output is a current per phase. Two of the three inputs are
/// about whether to believe the first, and both fail *safe*: to a current that cannot
/// overload anything, not to the last one written.
#[derive(Clone, Debug)]
pub struct EvCharging {
    safe: ChargingCurrents,
    limit: Option<ChargingCurrents>,
    band: ChargingBand,
    last_heartbeat: Option<Duration>,
    guard_failed: bool,
    timeout: Duration,
    /// The clock, advanced by every input and by `handle_timeout`.
    ///
    /// Held rather than passed to each query, so that asking what the car is charging at
    /// cannot give an answer from a different moment than the one the caller means. The
    /// same shape as [`ControllableSystem`](crate::usecases::limitation::ControllableSystem).
    now: Duration,
}

impl EvCharging {
    /// A car that falls back to `safe` when the Energy Guard is not to be relied on.
    ///
    /// The safe current is the one that cannot overload the supply no matter what else is
    /// drawing, typically the 6 A that is the least a type 2 car charges at. For OSCEV it
    /// is [`ChargingCurrents::default`]: without a CEM to rely on there is no offer.
    pub fn new(safe: ChargingCurrents, now: Duration) -> Self {
        Self {
            safe,
            limit: None,
            band: ChargingBand::new(),
            last_heartbeat: None,
            guard_failed: false,
            timeout: HEARTBEAT_TIMEOUT,
            now,
        }
    }

    /// Uses a heartbeat timeout below the four seconds [OPEV-005] allows at most.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.min(HEARTBEAT_TIMEOUT);
        self
    }

    /// Declares the band this car can charge in, in amperes.
    ///
    /// A limit above it is capped, and one below it is a pause: see
    /// [`ChargingCurrents::within`].
    #[must_use]
    pub fn with_range(mut self, min: f64, max: f64) -> Self {
        self.band = ChargingBand::uniform(min, max);
        self
    }

    /// The safe current this car falls back to.
    pub fn safe_current(&self) -> ChargingCurrents {
        self.safe
    }

    /// The last limit the Energy Guard wrote in this session, whether or not it is in force.
    ///
    /// What the car *publishes* on `LoadControl`, because that function records what the
    /// manager set and not what the car happens to be charging at. The two differ exactly
    /// when the manager is not to be relied on, and `isLimitActive` says so.
    pub fn limit(&self) -> Option<ChargingCurrents> {
        self.limit
    }

    /// When the last heartbeat from the manager arrived, if one has.
    pub fn last_heartbeat(&self) -> Option<Duration> {
        self.last_heartbeat
    }

    /// Records a heartbeat from the Energy Guard ([OPEV-006]).
    pub fn on_heartbeat(&mut self, now: Duration) {
        self.now = self.now.max(now);
        self.last_heartbeat = Some(now);
    }

    /// Records the Energy Guard's operating state ([OPEV-007]).
    ///
    /// A manager in failure is one whose limit cannot be relied on, and the car treats that
    /// exactly as it treats silence.
    pub fn on_guard_state(&mut self, failed: bool) {
        self.guard_failed = failed;
    }

    /// Records what the manager allows ([OPEV-001], [OPEV-004]): a current, or [`None`] on a
    /// phase it does not limit.
    ///
    /// Only a heartbeat makes it count. A write is not evidence that the manager is still
    /// there, whether it curtails or releases.
    pub fn on_limit(&mut self, currents: ChargingCurrents, now: Duration) {
        self.now = self.now.max(now);
        self.limit = Some(currents.within(&self.band));
    }

    /// Forgets the session: the limit, the heartbeat and the failure all belonged to it.
    ///
    /// The car is on its safe current until a manager has been heard from *and* has written
    /// a limit again.
    pub fn end_session(&mut self) {
        self.limit = None;
        self.forget_health();
    }

    fn forget_health(&mut self) {
        self.last_heartbeat = None;
        self.guard_failed = false;
    }

    /// Advances the four-second watchdog.
    ///
    /// Call it at or after the instant [`poll_timeout`](Self::poll_timeout) reported; it
    /// is what turns silence into a fallback.
    pub fn handle_timeout(&mut self, now: Duration) {
        self.now = self.now.max(now);
    }

    /// The clock this car is working from.
    pub fn now(&self) -> Duration {
        self.now
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    ///
    /// [`None`] once the fallback has happened: only a heartbeat changes anything after it.
    pub fn poll_timeout(&self) -> Option<Duration> {
        self.last_heartbeat
            .map(|last| last + self.timeout)
            .filter(|deadline| *deadline > self.now)
    }

    /// Why the car is charging at the current it is.
    pub fn source(&self) -> CurrentSource {
        if self.guard_failed {
            return CurrentSource::GuardFailed;
        }
        match self.last_heartbeat {
            None => CurrentSource::NotYetCurtailed,
            // `>=`: the deadline `poll_timeout` publishes is `last + timeout`, and
            // waiting until exactly that instant has to be enough.
            Some(last) if self.now.saturating_sub(last) >= self.timeout => {
                CurrentSource::GuardSilent
            }
            Some(_) if self.limit.is_some() => CurrentSource::Curtailed,
            Some(_) => CurrentSource::NotYetCurtailed,
        }
    }

    /// The current to charge at on one phase, in amperes.
    ///
    /// This is the number the pilot signal is set from; everything else in this type
    /// exists to compute it. [`None`] means this phase is not curtailed at all — the car
    /// may draw whatever its own electrics allow.
    pub fn effective(&self, phase: Phase) -> Option<f64> {
        match self.source() {
            CurrentSource::Curtailed => self.limit.and_then(|limit| limit.get(phase)),
            _ => self.safe.get(phase),
        }
    }

    /// Every phase's current.
    pub fn effective_currents(&self) -> ChargingCurrents {
        let mut currents = ChargingCurrents::default();
        for phase in PHASES {
            let value = self.effective(phase.clone());
            currents.set(phase, value);
        }
        currents
    }
}

/// What the car's actor did.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum EvEvent {
    /// The manager's write was applied.
    LimitsChanged {
        /// The `msgCounter` of the write, which the acknowledgement references.
        request: MsgCounter,
        /// What the car may not exceed now: [`EvActor::ceiling`].
        ceiling: ChargingCurrents,
        /// The surplus on offer now: [`EvActor::offer`].
        offer: ChargingCurrents,
    },
    /// The manager's write was refused, and nothing changed.
    Refused {
        /// The `msgCounter` of the write.
        request: MsgCounter,
        /// Why.
        reason: EvRefused,
    },
    /// The reason one of the two currents is what it is has changed.
    ///
    /// The obligation's where the car plays OPEV, the recommendation's where it plays OSCEV
    /// alone. One manager gives both, so losing it moves both.
    SourceChanged {
        /// What it was.
        from: CurrentSource,
        /// What it is now.
        to: CurrentSource,
    },
}

/// Why a car refused a write to its limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EvRefused {
    /// The write cannot be applied.
    #[error(transparent)]
    Limit(#[from] LimitRefused),
    /// It came from a device other than the manager whose heartbeat the car watches.
    ///
    /// The heartbeat vouches for the limits of the device that sends it, and for no others.
    #[error("the write is not from the energy manager this car watches")]
    NotTheGuard,
    /// The engine could not store it.
    #[error("the write could not be stored")]
    NotStored,
    /// It offers self-produced current while the car takes none
    /// ([`EvActor::set_flexible`]).
    #[error("the car takes no self-produced current at present")]
    NotFlexible,
}

/// A car playing OPEV, OSCEV or both, wired to a SPINE engine.
///
/// One actor for both, because they share everything but their meaning: the one
/// `LoadControl` feature the entity may have, the manager, its heartbeat and its state.
/// Writes are deferred, so the acknowledgement says what the car did with the limit.
///
/// ```
/// use core::time::Duration;
/// use eebus::usecases::emobility::charging::{ChargingCurrents, EvActor, PHASES};
/// # use eebus::model::{DeviceType, EntityType};
/// # use eebus::spine::{LocalDevice, LocalEntity};
/// # use eebus::usecases::emobility::charging;
/// # let mut device = LocalDevice::new("i:67890", "Wallbox-1", DeviceType::ChargingStation).unwrap();
/// # device.add_entity(LocalEntity::new([1], EntityType::EV)
/// #     .with_feature(charging::load_control_feature(1))
/// #     .with_feature(charging::electrical_connection_feature(2))).unwrap();
/// # let (load_control, connection) = (device.address_of(&[1], 1), device.address_of(&[1], 2));
/// let now = Duration::ZERO;
/// let car = EvActor::new(load_control, connection, PHASES, (6.0, 16.0))
///     .with_overload_protection(ChargingCurrents::same(6.0), now)
///     .with_self_consumption(now);
///
/// assert_eq!(car.ceiling(), ChargingCurrents::same(6.0), "nothing heard from yet");
/// assert_eq!(car.offer(), ChargingCurrents::default(), "and nothing on offer");
/// ```
#[derive(Debug)]
pub struct EvActor {
    obligation: Option<EvCharging>,
    recommendation: Option<EvCharging>,
    load_control: FeatureAddress,
    electrical_connection: FeatureAddress,
    phases: Vec<Phase>,
    range: (f64, f64),
    /// The manager's `DeviceDiagnosis`, once [`watch`](Self::watch) has been given it.
    guard_diagnosis: Option<FeatureAddress>,
    /// Whether that feature is there, as far as discovery says.
    guard_live: bool,
    /// Who wrote the limits that are standing.
    writer: Option<AddressDevice>,
    last_source: CurrentSource,
    /// Whether the car can take self-produced current ([OSCEV-009]).
    flexible: bool,
}

impl EvActor {
    /// A car charging on `phases` between `range.0` and `range.1` amperes per phase.
    ///
    /// The minimum is the current below which it does not charge. Say which use cases it
    /// plays with [`with_overload_protection`](Self::with_overload_protection) and
    /// [`with_self_consumption`](Self::with_self_consumption).
    pub fn new(
        load_control: FeatureAddress,
        electrical_connection: FeatureAddress,
        phases: impl Into<Vec<Phase>>,
        range: (f64, f64),
    ) -> Self {
        Self {
            obligation: None,
            recommendation: None,
            load_control,
            electrical_connection,
            phases: phases.into(),
            range,
            guard_diagnosis: None,
            guard_live: false,
            writer: None,
            last_source: CurrentSource::NotYetCurtailed,
            flexible: true,
        }
    }

    /// Plays OPEV, falling back to `safe` without a manager to rely on.
    #[must_use]
    pub fn with_overload_protection(mut self, safe: ChargingCurrents, now: Duration) -> Self {
        let (min, max) = self.range;
        self.obligation = Some(EvCharging::new(safe, now).with_range(min, max));
        self
    }

    /// Plays OSCEV. Without a manager to rely on there is no offer.
    #[must_use]
    pub fn with_self_consumption(mut self, now: Duration) -> Self {
        let (min, max) = self.range;
        self.recommendation =
            Some(EvCharging::new(ChargingCurrents::default(), now).with_range(min, max));
        self
    }

    /// The state of one use case, where the car plays it.
    pub fn charging(&self, purpose: Purpose) -> Option<&EvCharging> {
        match purpose {
            Purpose::OverloadProtection => self.obligation.as_ref(),
            Purpose::SelfConsumption => self.recommendation.as_ref(),
        }
    }

    /// The current the car may not exceed on each phase, in amperes: what the pilot signal
    /// is held to.
    ///
    /// [`None`] on a phase the manager does not limit, or for a car that does not play OPEV.
    /// Zero is a pause. A recommendation never moves it.
    pub fn ceiling(&self) -> ChargingCurrents {
        self.obligation
            .as_ref()
            .map(EvCharging::effective_currents)
            .unwrap_or_default()
    }

    /// The self-produced current on offer on each phase ([OSCEV-001]), never above the
    /// [`ceiling`](Self::ceiling).
    ///
    /// Following it is the car's choice, usually its driver's: a car set to charge on
    /// surplus draws this, and any other one charges up to the ceiling. [`None`] where
    /// nothing is on offer, and zero where the surplus is below what the car can charge at.
    pub fn offer(&self) -> ChargingCurrents {
        self.recommendation
            .as_ref()
            .map(|charging| charging.effective_currents().at_most(&self.ceiling()))
            .unwrap_or_default()
    }

    /// Stops or resumes taking self-produced current ([OSCEV-009]): a car without
    /// flexibility, because its battery is full or its driver is in a hurry, "SHALL stop to
    /// support this scenario".
    ///
    /// Peers are told that scenario 1 of OSCEV is gone, and no offer stands until it is back
    /// and the manager has written a new one. OPEV and its ceiling are untouched. Returns
    /// whether anything changed.
    pub fn set_flexible(&mut self, engine: &mut Engine, flexible: bool, now: Duration) -> bool {
        let Some(charging) = &mut self.recommendation else {
            return false;
        };
        if core::mem::replace(&mut self.flexible, flexible) == flexible {
            return false;
        }
        if !flexible {
            charging.limit = None;
        }
        let scenarios: &[u32] = if flexible { &[1, 2, 3] } else { &[2, 3] };
        let entity = crate::spine::entity_path(&self.load_control);
        engine.set_scenarios(&entity, &oscev::EV, scenarios, now);
        self.publish_limits(engine, now);
        true
    }

    /// Whether the car takes self-produced current ([`set_flexible`](Self::set_flexible)).
    pub fn is_flexible(&self) -> bool {
        self.flexible
    }

    /// Publishes what this car serves: the limit descriptions and limits, the parameter
    /// descriptions, and the band it can charge in.
    ///
    /// The `ElectricalConnection` entries of other use cases on the same feature stay.
    pub fn publish(&self, engine: &mut Engine, now: Duration) {
        let descriptions = limit_list(|purpose| {
            self.charging(purpose)?;
            Some(limit_descriptions(purpose, &self.phases))
        });
        if let Some(descriptions) = descriptions
            && let Some(feature) = engine.device_mut().resolve_mut(&self.load_control)
        {
            let _ = feature.set_data(descriptions);
        }
        describe_entries(
            engine,
            &self.electrical_connection,
            parameter_descriptions(&self.phases),
        );
        publish_entries(
            engine,
            &self.electrical_connection,
            permitted_value_sets(self.range, &self.phases),
        );
        self.publish_limits(engine, now);
    }

    fn publish_limits(&self, engine: &mut Engine, now: Duration) {
        let Some(limits) = self.limits() else {
            return;
        };
        let changed = engine
            .device_mut()
            .resolve_mut(&self.load_control)
            .and_then(|feature| feature.set_data(limits).ok())
            .unwrap_or(false);
        if changed {
            engine.notify(&self.load_control, &Function::LoadControlLimitListData, now);
        }
    }

    /// Every limit of both use cases, as the manager set it. `isLimitActive` says whether
    /// it is in force, which it is not while the manager cannot be relied on.
    fn limits(&self) -> Option<CmdData> {
        limit_list(|purpose| {
            let charging = self.charging(purpose)?;
            Some(limit_data(
                &charging.limit().unwrap_or_default(),
                charging.source() == CurrentSource::Curtailed,
                &PhaseLimits::own(purpose, &self.phases),
            ))
        })
    }

    /// Relies on this manager: subscribes to its heartbeat and state (scenarios 2 and 3),
    /// and reads both.
    ///
    /// The reads are not optional. OPEV §3.4.2.2 and §3.4.3.2 ask for them on every
    /// (re-)connection, and a manager already in failure notifies nothing new. Find the
    /// address with [`locate_guard`].
    ///
    /// A limit this manager has already written stands; one from another device does not.
    /// The actor starts over by itself when the manager goes away and comes back.
    pub fn watch(&mut self, engine: &mut Engine, guard_diagnosis: FeatureAddress, now: Duration) {
        let same_manager = self.writer.is_none() || self.writer == guard_diagnosis.device;
        for charging in self.both() {
            if same_manager {
                charging.forget_health();
            } else {
                charging.end_session();
            }
        }
        if !same_manager {
            self.writer = None;
        }
        engine.request_subscription(&self.load_control, &guard_diagnosis, now);
        for function in [
            Function::DeviceDiagnosisHeartbeatData,
            Function::DeviceDiagnosisStateData,
        ] {
            engine.read(&guard_diagnosis, &self.load_control, function, now);
        }
        self.guard_diagnosis = Some(guard_diagnosis);
        self.guard_live = true;
        self.publish_limits(engine, now);
    }

    /// The manager's `DeviceDiagnosis` this car is watching, once it is.
    pub fn watching(&self) -> Option<&FeatureAddress> {
        self.guard_diagnosis.as_ref()
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    pub fn poll_timeout(&self) -> Option<Duration> {
        [&self.obligation, &self.recommendation]
            .into_iter()
            .flatten()
            .filter_map(EvCharging::poll_timeout)
            .min()
    }

    /// Advances the four-second watchdog, and publishes if the answer changed.
    pub fn handle_timeout(&mut self, engine: &mut Engine, now: Duration) -> Option<EvEvent> {
        for charging in self.both() {
            charging.handle_timeout(now);
        }
        self.settle(engine, now)
    }

    /// Handles one engine event.
    pub fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Option<EvEvent> {
        match self.guard_presence(engine, event) {
            Some(Presence::Gone) => {
                self.guard_live = false;
                self.writer = None;
                for charging in self.both() {
                    charging.end_session();
                }
                return self.settle(engine, now);
            }
            Some(Presence::Back) => {
                let guard = self.guard_diagnosis.clone()?;
                self.watch(engine, guard, now);
                return self.settle(engine, now);
            }
            None => {}
        }
        match event {
            SpineEvent::DataNotified {
                feature, resolved, ..
            }
            | SpineEvent::ReplyReceived {
                feature, resolved, ..
            // Only the manager this car watches counts. Taking a heartbeat from whoever
            // sends one would let any device on the connection vouch for the limit.
            } if self.guard_diagnosis.as_ref() == Some(feature) => {
                if let CmdData::DeviceDiagnosisHeartbeatData(_) = resolved {
                    for charging in self.both() {
                        charging.on_heartbeat(now);
                    }
                }
                if let Some(state) = evsecc::read_operating_state(resolved) {
                    for charging in self.both() {
                        charging.on_guard_state(evsecc::is_failure(&state));
                    }
                }
                self.settle(engine, now)
            }
            SpineEvent::WriteRequested(write) if write.feature == self.load_control => {
                Some(self.decide(engine, write, now))
            }
            // The device that wrote the limits is gone, and was never watched.
            SpineEvent::PeerRemoved { device } if self.writer.as_ref() == Some(device) => {
                self.writer = None;
                for charging in self.both() {
                    charging.end_session();
                }
                self.settle(engine, now)
            }
            _ => None,
        }
    }

    fn guard_presence(&self, engine: &Engine, event: &SpineEvent) -> Option<Presence> {
        let guard = self.guard_diagnosis.as_ref()?;
        let unit = UnitId::of(guard)?;
        Presence::of(
            engine,
            event,
            &unit,
            core::iter::once(guard),
            self.guard_live,
        )
    }

    fn both(&mut self) -> impl Iterator<Item = &mut EvCharging> {
        [&mut self.obligation, &mut self.recommendation]
            .into_iter()
            .flatten()
    }

    fn decide(&mut self, engine: &mut Engine, write: &WriteRequest, now: Duration) -> EvEvent {
        let before = (self.obligation.clone(), self.recommendation.clone());
        let mut outcome = self.apply(write, now);
        if outcome.is_ok() {
            // The car's own list rather than the manager's: it holds the current the car
            // will charge at, and the entries a full write left out.
            let stored = match self.limits() {
                Some(limits) => engine.accept_write_with(write.token, limits, now),
                None => engine.accept_write(write.token, now),
            };
            if stored.is_err() {
                // The manager was answered with an error, so nothing it wrote applies.
                outcome = Err(EvRefused::NotStored);
            }
        } else {
            engine.reject_write(write.token, ErrorNumber::CommandRejected, now);
        }
        let request = write.request;
        if let Err(reason) = outcome {
            (self.obligation, self.recommendation) = before;
            return EvEvent::Refused { request, reason };
        }
        self.writer = write.from.device.clone();
        self.last_source = self.source();
        EvEvent::LimitsChanged {
            request,
            ceiling: self.ceiling(),
            offer: self.offer(),
        }
    }

    fn apply(&mut self, write: &WriteRequest, now: Duration) -> Result<(), EvRefused> {
        if let Some(guard) = &self.guard_diagnosis
            && guard.device != write.from.device
        {
            return Err(EvRefused::NotTheGuard);
        }
        let mut addressed = false;
        for (purpose, charging) in [
            (Purpose::OverloadProtection, &mut self.obligation),
            (Purpose::SelfConsumption, &mut self.recommendation),
        ] {
            let Some(charging) = charging else {
                continue;
            };
            // A phase this manager has never named is one it has said nothing about, so
            // it stays on the safe current rather than being released.
            let standing = charging.limit().unwrap_or(charging.safe_current());
            let limits = PhaseLimits::own(purpose, &self.phases);
            if let Some(currents) = read_limits(&write.data, &write.resolved, &limits, standing)? {
                if purpose == Purpose::SelfConsumption && !self.flexible {
                    // A full write carries the withdrawn entries too, not active.
                    if PHASES
                        .into_iter()
                        .any(|phase| currents.get(phase).is_some())
                    {
                        return Err(EvRefused::NotFlexible);
                    }
                    continue;
                }
                charging.on_limit(currents, now);
                addressed = true;
            }
        }
        if addressed {
            Ok(())
        } else {
            Err(LimitRefused::UnknownLimit.into())
        }
    }

    fn source(&self) -> CurrentSource {
        self.obligation
            .as_ref()
            .or(self.recommendation.as_ref())
            .map_or(CurrentSource::NotYetCurtailed, EvCharging::source)
    }

    /// Republishes, and reports a change in why the current is what it is.
    fn settle(&mut self, engine: &mut Engine, now: Duration) -> Option<EvEvent> {
        self.publish_limits(engine, now);
        let to = self.source();
        let from = core::mem::replace(&mut self.last_source, to);
        (from != to).then_some(EvEvent::SourceChanged { from, to })
    }
}

/// One list out of what each use case the car plays contributes to it.
fn limit_list(entries: impl Fn(Purpose) -> Option<CmdData>) -> Option<CmdData> {
    [Purpose::OverloadProtection, Purpose::SelfConsumption]
        .into_iter()
        .filter_map(entries)
        .reduce(|mut list, more| {
            let _ = list.apply(more, true);
            list
        })
}

/// Finds the `DeviceDiagnosis` of a peer that manages this car's current.
///
/// OPEV §3.2.2.1 lets a manager call itself `CEM` or `EnergyGuard`, and either use case is
/// enough: one manager beats once for both.
pub fn locate_guard(remote: &RemoteDevice) -> Option<FeatureAddress> {
    [Purpose::OverloadProtection, Purpose::SelfConsumption]
        .into_iter()
        .flat_map(|purpose| {
            ENERGY_GUARD_ACTORS
                .iter()
                .filter_map(move |actor| remote.use_case(purpose.use_case_name(), actor))
        })
        .find_map(|use_case| {
            remote.address_of(use_case, &FeatureType::DeviceDiagnosis, Role::Server)
        })
}

impl crate::usecases::signals::Signals<Purpose> for EvCharging {
    /// What a tester reads off a car, under `opev:` or `oscev:`.
    ///
    /// The important one is `…:source`: three inputs decide the current a car draws — the
    /// manager's ceiling, the car's own safe fallback, and its electrics — and which of
    /// them won is invisible on the wire. A car at 6 A because it was told 6 A and a car at
    /// 6 A because it has heard nothing for four seconds look identical to a meter and are
    /// entirely different events.
    fn signals(&self, purpose: Purpose) -> crate::usecases::signals::SignalSet {
        use crate::usecases::signals::{Signal, SignalSet, SignalValue};
        use alloc::borrow::Cow;
        use alloc::format;

        let prefix = purpose.signal_prefix();
        let name = |data_point: &str| -> Cow<'static, str> {
            Cow::Owned(format!("{prefix}:{data_point}"))
        };

        let mut set = SignalSet::new().with(Signal::new(
            name("source"),
            SignalValue::Text(Cow::Borrowed(self.source().as_str())),
        ));
        for phase in PHASES {
            let label = match phase {
                Phase::A => "A",
                Phase::B => "B",
                Phase::C => "C",
                _ => continue,
            };
            set = set.with(
                Signal::new(
                    name(&format!("current{label}")),
                    SignalValue::number(self.effective(phase)),
                )
                .in_unit("A"),
            );
        }
        set.with(Signal::new(
            name("lastHeartbeat"),
            SignalValue::seconds(self.last_heartbeat()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// [OPEV-003]: nothing heard from the manager means the safe current.
    #[test]
    fn opev_003_a_car_starts_on_its_safe_current() {
        let ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
        assert_eq!(ev.source(), CurrentSource::NotYetCurtailed);
        assert_eq!(ev.effective(Phase::A), Some(6.0));
    }

    /// [OPEV-005]: four seconds of silence and the car is back on its safe current.
    #[test]
    fn opev_005_silence_for_four_seconds_falls_back() {
        let mut ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
        ev.on_heartbeat(secs(1));
        ev.on_limit(ChargingCurrents::same(16.0), secs(1));
        ev.handle_timeout(secs(2));
        assert_eq!(ev.source(), CurrentSource::Curtailed);
        assert_eq!(ev.effective(Phase::A), Some(16.0));

        // Four seconds exactly is silence, so waiting until `poll_timeout` is enough.
        ev.handle_timeout(secs(4) + Duration::from_millis(999));
        assert_eq!(ev.source(), CurrentSource::Curtailed);
        ev.handle_timeout(ev.poll_timeout().expect("a published deadline"));
        assert_eq!(ev.source(), CurrentSource::GuardSilent);
        assert_eq!(ev.effective(Phase::A), Some(6.0));

        // And it comes back the moment the manager does.
        ev.on_heartbeat(secs(7));
        assert_eq!(ev.source(), CurrentSource::Curtailed);
        assert_eq!(ev.effective(Phase::A), Some(16.0));
    }

    /// [OPEV-007]: a manager in failure is treated exactly as a silent one.
    #[test]
    fn opev_007_a_failed_manager_is_not_trusted_even_while_it_beats() {
        let mut ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
        ev.on_heartbeat(secs(1));
        ev.on_limit(ChargingCurrents::same(16.0), secs(1));
        ev.handle_timeout(secs(2));
        assert_eq!(ev.effective(Phase::A), Some(16.0));

        ev.on_guard_state(true);
        assert_eq!(ev.source(), CurrentSource::GuardFailed);
        assert_eq!(
            ev.effective(Phase::A),
            Some(6.0),
            "the heartbeat is still arriving and is still not enough"
        );

        ev.on_guard_state(false);
        assert_eq!(ev.effective(Phase::A), Some(16.0));
    }

    /// [OPEV-004]: "no curtailment needed" is a message, not a silence.
    #[test]
    fn opev_004_deactivating_the_limit_is_not_the_same_as_going_quiet() {
        let mut ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
        ev.on_heartbeat(secs(1));
        ev.on_limit(ChargingCurrents::default(), secs(1));
        ev.handle_timeout(secs(2));
        assert_eq!(ev.source(), CurrentSource::Curtailed);
        assert_eq!(
            ev.effective(Phase::A),
            None,
            "not curtailed at all, which is what the manager said"
        );
    }

    /// A write that releases a limit says nothing about whether the manager is there.
    #[test]
    fn a_release_is_not_a_heartbeat() {
        let mut ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
        ev.on_limit(ChargingCurrents::default(), secs(1));
        assert_eq!(ev.last_heartbeat(), None);
        assert_eq!(ev.source(), CurrentSource::NotYetCurtailed);
        assert_eq!(ev.effective(Phase::A), Some(6.0), "the safe current");
    }

    /// The watchdog says when it next needs attention.
    #[test]
    fn the_timeout_is_reported_so_a_caller_can_schedule_it() {
        let mut ev = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO);
        assert_eq!(ev.poll_timeout(), None, "nothing to watch yet");
        ev.on_heartbeat(secs(10));
        assert_eq!(ev.poll_timeout(), Some(secs(14)));
        ev.handle_timeout(secs(14));
        assert_eq!(ev.poll_timeout(), None, "and nothing after the fallback");
    }
}
