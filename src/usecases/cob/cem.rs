//! The energy manager on an engine.

use alloc::vec::Vec;
use core::time::Duration;

use super::{
    Bounds, CONTROL_MODE_KEY_NAME, Change, ControlMode, FAILSAFE_DURATION_RANGE, Frame,
    HEARTBEAT_PERIOD, HEARTBEAT_TIMEOUT, INVERTER_ACTOR, InverterKind, NAME, SetpointWrite,
    configured_power_payload, control_mode_payload, failsafe_duration_payload, is_quantity,
    read_control_mode, setpoint_withdrawals, setpoint_write_data,
};
use crate::model::{
    AddressDevice, CmdData, DeviceConfigurationKeyName as Key, EntityType, FeatureAddress,
    FeatureType, Filter, Function, MsgCounter, Role, ScopeType, SetpointId,
};
use crate::spine::{
    Engine, ErrorNumber, HeartbeatMonitor, HeartbeatProducer, RETRY_SCHEDULE, RemoteDevice,
    SpineEvent,
};
use crate::usecases::UnitId;
use crate::usecases::addressing::KeyIds;
use crate::usecases::exchange::{Presence, WriteError, accepts_partial_write};

/// How long after a refusal, of a binding as well, or after the inverter dropped what it had accepted, a
/// requirement is stated again.
const RETRY: Duration = Duration::from_secs(60);

/// A heartbeat this old is followed by a new one before a control mode is written: the write
/// counts only within sixty seconds of one ([COB-495]).
const HEARTBEAT_FRESHNESS: Duration = Duration::from_secs(30);

/// An inverter found in a peer's discovery data.
#[derive(Clone, Debug, PartialEq)]
pub struct InverterPeer {
    /// The entity that plays the actor.
    pub unit: UnitId,
    /// Its `Setpoint` feature.
    pub setpoint: FeatureAddress,
    /// Its `DeviceConfiguration` feature.
    pub device_configuration: FeatureAddress,
    /// Its `DeviceDiagnosis` feature, which carries its heartbeat.
    pub device_diagnosis: Option<FeatureAddress>,
}

/// Finds every inverter a peer offers for control.
pub fn locate_all(remote: &RemoteDevice) -> Vec<InverterPeer> {
    let mut found: Vec<InverterPeer> = Vec::new();
    for played in remote
        .use_cases_played(NAME, INVERTER_ACTOR)
        .filter(|played| played.supports_scenario(1) || played.supports_scenario(2))
    {
        let path = played
            .address
            .as_ref()
            .map(crate::spine::entity_path)
            .filter(|path| !path.is_empty());
        for entity in remote.entities.iter().filter(|entity| match &path {
            Some(path) => entity.address == *path,
            None => entity.entity_type == Some(EntityType::Inverter),
        }) {
            let server = |kind| {
                entity
                    .feature(&kind, Role::Server)
                    .map(|feature| feature.address.clone())
            };
            let (Some(setpoint), Some(device_configuration)) = (
                server(FeatureType::Setpoint),
                server(FeatureType::DeviceConfiguration),
            ) else {
                continue;
            };
            let Some(unit) = UnitId::of(&setpoint) else {
                continue;
            };
            if found.iter().all(|peer| peer.unit != unit) {
                found.push(InverterPeer {
                    unit,
                    setpoint,
                    device_configuration,
                    device_diagnosis: server(FeatureType::DeviceDiagnosis),
                });
            }
        }
    }
    found
}

/// What an energy manager learned about an inverter.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CemEvent {
    /// The inverter can be controlled: it is bound, described, and listens for the heartbeat.
    ///
    /// What was already required goes out with this.
    Ready {
        /// The inverter.
        unit: UnitId,
        /// What kind of machine it is, which decides what the `power` frame means
        /// ([COB-970]).
        kind: InverterKind,
    },
    /// The inverter accepted a change.
    Accepted {
        /// The inverter.
        unit: UnitId,
        /// The change, as required.
        change: Change,
    },
    /// The inverter refused a change, and what it had before stands. It is written again
    /// after a minute, until something else is required in its place.
    Refused {
        /// The inverter.
        unit: UnitId,
        /// The change, as required.
        change: Change,
        /// What it was answered with.
        error: ErrorNumber,
    },
    /// The inverter refused to be bound, which is usual where another manager controls it.
    ///
    /// Reported once. The binding is asked for again every minute.
    BindingRefused {
        /// The inverter.
        unit: UnitId,
        /// What the request was answered with.
        error: ErrorNumber,
    },
    /// The inverter reports another Active Control Mode ([COB-031]).
    ///
    /// `auto` is its own decision ([COB-910/1]). The manager leaves it at that until a control
    /// mode is required again. A failsafe the manager did not notice also ends in `auto`; it
    /// is told apart by an active setpoint the inverter dropped, so where none was required,
    /// require the mode again.
    ModeChanged {
        /// The inverter.
        unit: UnitId,
        /// The mode it reports.
        mode: ControlMode,
    },
    /// Two minutes without the inverter's own heartbeat ([COB-052]). What to do about it is
    /// up to the application (§2.6.5.1).
    HeartbeatLost {
        /// The inverter.
        unit: UnitId,
    },
    /// A request went unanswered through the whole of the SPINE implementation guide §2.6.2
    /// escalation path. It is sent afresh.
    Unresponsive {
        /// The inverter.
        unit: UnitId,
    },
    /// The inverter left, or stopped offering the use case.
    ///
    /// What was required is kept, and stated again once it is back.
    /// [`detach`](CemActor::detach) forgets it.
    Gone {
        /// The inverter.
        unit: UnitId,
    },
}

/// Why a requirement was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RequireError {
    /// No such inverter is attached.
    #[error("no inverter is attached under that unit")]
    NotAttached,
    /// Only the inverter chooses `auto` ([COB-030/3]).
    #[error("only the inverter may choose the control mode `auto`")]
    AutoNotPermitted,
    /// Not a number, a negative maximum, or a failsafe duration outside two to twenty-four
    /// hours ([COB-044/3]).
    #[error("the value is out of range")]
    OutOfRange,
    /// The inverter describes no such value.
    #[error("the inverter does not offer that value")]
    NotOffered,
}

/// Where one requirement has got to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Progress {
    Owed,
    Sent(MsgCounter),
    /// Accepted, and not in a list the inverter has sent since.
    Accepted,
    /// Accepted, and what the inverter reports is its own account of it.
    Applied,
    /// Refused or unanswered, and owed again at this time.
    Later {
        at: Duration,
    },
    /// Waiting for the list a full write has to repeat, which is read again at this time.
    Unread {
        at: Duration,
    },
}

impl Progress {
    /// When it is owed again without an answer from the inverter.
    fn due_at(self) -> Option<Duration> {
        match self {
            Self::Later { at } | Self::Unread { at } => Some(at),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Required {
    change: Change,
    /// When the duration of a setpoint runs out, whenever it is written.
    until: Option<Duration>,
    progress: Progress,
    /// How often in a row it went unanswered.
    unanswered: usize,
}

/// What does not survive a reconnection.
#[derive(Debug, Default)]
struct Session {
    /// The bindings to `Setpoint` and `DeviceConfiguration`, as requested and as granted.
    binding_requests: [Option<MsgCounter>; 2],
    bound: [bool; 2],
    /// When a refused binding is asked for again.
    rebind_at: Option<Duration>,
    binding_refusal_reported: bool,
    kind: Option<InverterKind>,
    setpoint_ids: [Option<SetpointId>; 2],
    bounds: [Option<Bounds>; 2],
    keys: KeyIds,
    /// Whether the inverter listens for the heartbeat of this manager.
    watches: bool,
    /// Whether a control mode was answered, after which everything else is evaluated (§2.3).
    established: bool,
    /// Nothing is written before then.
    resume_at: Option<Duration>,
    established_at: Option<Duration>,
    mode: Option<ControlMode>,
    ready_reported: bool,
    monitor: HeartbeatMonitor,
}

#[derive(Debug)]
struct Tracked {
    peer: InverterPeer,
    live: bool,
    /// By [`Change::slot`], one of each.
    required: Vec<Required>,
    session: Session,
}

impl Required {
    fn is_setpoint(&self) -> bool {
        matches!(self.change, Change::Setpoint(..))
    }
}

impl Tracked {
    fn features(&self) -> impl Iterator<Item = &FeatureAddress> {
        [&self.peer.setpoint, &self.peer.device_configuration].into_iter()
    }

    fn is_ready(&self) -> bool {
        let session = &self.session;
        self.live
            && session.bound == [true; 2]
            && session.watches
            && session.kind.is_some()
            && session.keys.get(&CONTROL_MODE_KEY_NAME).is_some()
    }

    /// The feature that holds the value `change` is about.
    fn target(&self, change: &Change) -> &FeatureAddress {
        match change {
            Change::Setpoint(..) => &self.peer.setpoint,
            _ => &self.peer.device_configuration,
        }
    }

    /// The names a power key can have, by machine (Table 36).
    fn key_names(change: &Change) -> &'static [Key] {
        match change {
            Change::ControlMode(_) => &[CONTROL_MODE_KEY_NAME],
            Change::MaxCharge(_) => &[Key::MaxAcChargePower, Key::MaxDcChargePower],
            Change::MaxDischarge(_) => &[Key::MaxAcDischargePower, Key::MaxDcDischargePower],
            Change::Failsafe(Frame::Power, _) => {
                &[Key::FailsafeAcPowerSetpoint, Key::FailsafeDcPowerSetpoint]
            }
            Change::Failsafe(Frame::Pcc, _) => &[Key::FailsafePccPowerSetpoint],
            Change::FailsafeDuration(_) => &[Key::FailsafeDurationMinimum],
            Change::Setpoint(..) => &[],
        }
    }

    /// Whether the inverter has described the value `change` is about.
    fn offers(&self, change: &Change) -> bool {
        match change {
            Change::Setpoint(frame, _) => self.session.setpoint_ids[*frame as usize].is_some(),
            _ => Self::key_names(change)
                .iter()
                .any(|name| self.session.keys.get(name).is_some()),
        }
    }

    /// States everything again, the control mode first.
    fn owe_everything(&mut self, engine: &mut Engine) {
        self.session.established = false;
        for required in &mut self.required {
            if let Progress::Sent(request) = required.progress {
                engine.cancel_request(request);
            }
            required.progress = Progress::Owed;
        }
    }
}

/// The CEM actor of COB on an [`Engine`]: controls any number of inverters, and keeps them to
/// what the application requires.
///
/// Give it every [`SpineEvent`], and call [`handle_timeout`](Self::handle_timeout) at
/// [`poll_timeout`](Self::poll_timeout). A requirement stands: it is written once the inverter
/// can take it, and again after a reconnection or after a failsafe.
///
/// ```no_run
/// # use core::time::Duration;
/// # use eebus::spine::{Engine, SpineEvent};
/// # use eebus::usecases::cob::{self, CemActor, CemEvent, Frame, SetpointWrite};
/// # fn example(engine: &mut Engine, cem: &mut CemActor, event: &SpineEvent, now: Duration)
/// #     -> Result<(), cob::RequireError> {
/// if let SpineEvent::UseCasesUpdated { device } = event {
///     let found = engine.peer(device).map(cob::locate_all).unwrap_or_default();
///     for inverter in found {
///         cem.attach(engine, inverter, now);
///     }
/// }
/// for event in cem.handle_event(engine, event, now) {
///     if let CemEvent::Ready { unit, .. } = event {
///         // Discharge at 2.5 kW for a quarter of an hour.
///         let write = SetpointWrite::active_for(-2_500, Duration::from_secs(900));
///         cem.control(engine, &unit, Frame::Power, write, now)?;
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct CemActor {
    client: FeatureAddress,
    diagnosis: FeatureAddress,
    heartbeat: HeartbeatProducer,
    last_beat: Option<Duration>,
    inverters: Vec<Tracked>,
}

impl CemActor {
    /// A manager that writes from the client feature `client` and serves its heartbeat from
    /// `diagnosis`, built with [`device_diagnosis_feature`](super::device_diagnosis_feature).
    pub fn new(client: FeatureAddress, diagnosis: FeatureAddress, now: Duration) -> Self {
        Self {
            client,
            diagnosis,
            heartbeat: HeartbeatProducer::new(now)
                .with_period(HEARTBEAT_PERIOD, now)
                .due_at(now),
            last_beat: None,
            inverters: Vec::new(),
        }
    }

    /// Takes control of an inverter: binds, subscribes and reads.
    ///
    /// For one that is attached already nothing changes, so this can be called whenever
    /// discovery or use case data arrives.
    pub fn attach(&mut self, engine: &mut Engine, peer: InverterPeer, now: Duration) {
        let index = match self.position(&peer.unit) {
            Some(index) if self.inverters[index].live && self.inverters[index].peer == peer => {
                return;
            }
            Some(index) => {
                self.inverters[index].peer = peer;
                index
            }
            None => {
                self.inverters.push(Tracked {
                    peer,
                    live: false,
                    required: Vec::new(),
                    session: Session::default(),
                });
                self.inverters.len() - 1
            }
        };
        self.commission(engine, index, now);
    }

    /// Stops controlling an inverter and forgets what was required of it.
    ///
    /// Nothing is written: without a manager's heartbeat the inverter goes to its failsafe
    /// values. Require a deactivated setpoint first to hand it to its default.
    pub fn detach(&mut self, engine: &mut Engine, unit: &UnitId) {
        if let Some(index) = self.position(unit) {
            self.suspend(engine, index);
            self.inverters.remove(index);
        }
    }

    /// The inverters attached.
    pub fn units(&self) -> impl Iterator<Item = &UnitId> {
        self.inverters.iter().map(|tracked| &tracked.peer.unit)
    }

    /// What a setpoint of `frame` may be ([COB-980]), once the inverter has said.
    pub fn bounds_of(&self, unit: &UnitId, frame: Frame) -> Option<Bounds> {
        self.session(unit)?.bounds[frame as usize]
    }

    /// The Active Control Mode the inverter reports.
    pub fn mode_of(&self, unit: &UnitId) -> Option<ControlMode> {
        self.session(unit)?.mode
    }

    /// Requires a setpoint and the control mode it applies in: [`require`](Self::require) for
    /// both.
    ///
    /// # Errors
    ///
    /// As [`require`](Self::require).
    pub fn control(
        &mut self,
        engine: &mut Engine,
        unit: &UnitId,
        frame: Frame,
        setpoint: SetpointWrite,
        now: Duration,
    ) -> Result<(), RequireError> {
        self.set(unit, Change::Setpoint(frame, setpoint), engine, now)?;
        let mode = match frame {
            Frame::Power => ControlMode::Power,
            Frame::Pcc => ControlMode::Pcc,
        };
        self.require(engine, unit, Change::ControlMode(mode), now)
    }

    /// Requires one change of an inverter, in place of an earlier one of the same value.
    ///
    /// An inverter evaluates nothing before a control mode is established (§2.3), so nothing
    /// goes out until one is required. The duration of a setpoint runs from this call.
    ///
    /// # Errors
    ///
    /// [`RequireError`]. The inverter's own refusal arrives as [`CemEvent::Refused`].
    pub fn require(
        &mut self,
        engine: &mut Engine,
        unit: &UnitId,
        change: Change,
        now: Duration,
    ) -> Result<(), RequireError> {
        let index = self.set(unit, change, engine, now)?;
        self.write_if_due(engine, index, now);
        Ok(())
    }

    fn set(
        &mut self,
        unit: &UnitId,
        change: Change,
        engine: &mut Engine,
        now: Duration,
    ) -> Result<usize, RequireError> {
        let index = self.position(unit).ok_or(RequireError::NotAttached)?;
        let tracked = &mut self.inverters[index];
        let valid = match &change {
            Change::ControlMode(ControlMode::Auto) => return Err(RequireError::AutoNotPermitted),
            Change::ControlMode(_) => true,
            Change::Setpoint(_, write) => is_quantity(&write.value),
            Change::Failsafe(_, value) => is_quantity(value),
            Change::MaxCharge(value) | Change::MaxDischarge(value) => {
                value.to_f64().is_some_and(|watts| watts >= 0.0)
            }
            Change::FailsafeDuration(duration) => FAILSAFE_DURATION_RANGE.contains(duration),
        };
        if !valid {
            return Err(RequireError::OutOfRange);
        }
        if tracked.session.ready_reported && !tracked.offers(&change) {
            return Err(RequireError::NotOffered);
        }
        let required = Required {
            change,
            until: match &change {
                Change::Setpoint(_, write) => write.duration.map(|left| now.saturating_add(left)),
                _ => None,
            },
            progress: Progress::Owed,
            unanswered: 0,
        };
        match tracked
            .required
            .binary_search_by_key(&change.slot(), |held| held.change.slot())
        {
            Ok(at) => {
                let held = &mut tracked.required[at];
                let repeated = held.change == change && required.until.is_none();
                // A mode the inverter has left on its own is asked for again.
                let left = matches!(change, Change::ControlMode(mode)
                    if held.progress == Progress::Applied
                        && tracked.session.mode.is_some_and(|reported| reported != mode));
                if repeated && !left && !matches!(held.progress, Progress::Later { .. }) {
                    return Ok(index);
                }
                if let Progress::Sent(superseded) = held.progress {
                    // Its retries would put the old value back.
                    engine.cancel_request(superseded);
                }
                *held = required;
            }
            Err(at) => tracked.required.insert(at, required),
        }
        Ok(index)
    }

    /// When [`handle_timeout`](Self::handle_timeout) has to be called next.
    pub fn poll_timeout(&self) -> Duration {
        self.inverters
            .iter()
            .filter(|tracked| tracked.live)
            .flat_map(|tracked| {
                let retries = tracked
                    .required
                    .iter()
                    .filter_map(|held| held.progress.due_at());
                retries
                    .chain(tracked.session.resume_at)
                    .chain(tracked.session.rebind_at)
                    .chain(tracked.session.monitor.poll_timeout())
            })
            .fold(self.heartbeat.poll_timeout(), Duration::min)
    }

    /// Sends the heartbeat when it is due, and writes what is due again.
    pub fn handle_timeout(&mut self, engine: &mut Engine, now: Duration) -> Vec<CemEvent> {
        // A manager that was held up for two minutes has every inverter in its failsafe.
        let stalled = self
            .last_beat
            .is_some_and(|at| now.saturating_sub(at) >= HEARTBEAT_TIMEOUT);
        if self.heartbeat.tick(engine, &self.diagnosis, now) {
            self.last_beat = Some(now);
        }
        let mut events = Vec::new();
        for index in 0..self.inverters.len() {
            let tracked = &mut self.inverters[index];
            if stalled {
                tracked.owe_everything(engine);
            }
            for held in &mut tracked.required {
                if held.progress.due_at().is_some_and(|at| at <= now) {
                    held.progress = Progress::Owed;
                    if matches!(held.change, Change::ControlMode(_)) {
                        // Whatever else is owed waits for the answer: an inverter in its
                        // failsafe evaluates nothing before the mode.
                        tracked.session.established = false;
                    }
                }
            }
            if tracked.session.rebind_at.take_if(|at| *at <= now).is_some() {
                let written = [&tracked.peer.setpoint, &tracked.peer.device_configuration];
                for (at, feature) in written.into_iter().enumerate() {
                    if !tracked.session.bound[at] && tracked.session.binding_requests[at].is_none()
                    {
                        tracked.session.binding_requests[at] =
                            Some(engine.request_binding(&self.client, feature, now));
                    }
                }
            }
            tracked.session.resume_at.take_if(|at| *at <= now);
            if tracked.live && tracked.session.monitor.handle_timeout(now) {
                events.push(CemEvent::HeartbeatLost {
                    unit: tracked.peer.unit.clone(),
                });
            }
            self.write_if_due(engine, index, now);
        }
        events
    }

    /// Handles an event.
    pub fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Vec<CemEvent> {
        let mut events = Vec::new();
        for index in 0..self.inverters.len() {
            let tracked = &self.inverters[index];
            let presence = match event {
                SpineEvent::UseCasesUpdated { device } => self.offer(engine, index, device),
                _ => Presence::of(
                    engine,
                    event,
                    &tracked.peer.unit,
                    tracked.features(),
                    tracked.live,
                )
                // Its features say nothing about whether it still offers the use case.
                .and_then(|presence| match presence {
                    Presence::Back if !self.is_offered(engine, index) => {
                        tracked.live.then_some(Presence::Gone)
                    }
                    presence => Some(presence),
                }),
            };
            match presence {
                Some(Presence::Gone) => {
                    events.push(CemEvent::Gone {
                        unit: tracked.peer.unit.clone(),
                    });
                    self.suspend(engine, index);
                }
                Some(Presence::Back) => self.commission(engine, index, now),
                None => {}
            }
        }
        match event {
            SpineEvent::ReplyReceived {
                feature, resolved, ..
            }
            | SpineEvent::DataNotified {
                feature, resolved, ..
            } => self.learn(engine, feature, resolved, now, &mut events),
            SpineEvent::SubscriptionGranted { client, server } if *server == self.diagnosis => {
                for index in 0..self.inverters.len() {
                    let tracked = &mut self.inverters[index];
                    if client.device.as_ref() == Some(&tracked.peer.unit.device) {
                        tracked.session.watches = true;
                        // It has not heard the last one.
                        self.last_beat = None;
                        self.advance(engine, index, now, &mut events);
                    }
                }
            }
            SpineEvent::ResultReceived { request, error } => {
                self.resolve(engine, *request, Some(*error), now, &mut events);
            }
            SpineEvent::RequestTimedOut { request, .. } => {
                self.resolve(engine, *request, None, now, &mut events);
            }
            _ => {}
        }
        events
    }

    fn position(&self, unit: &UnitId) -> Option<usize> {
        self.inverters
            .iter()
            .position(|tracked| tracked.peer.unit == *unit)
    }

    fn session(&self, unit: &UnitId) -> Option<&Session> {
        Some(&self.inverters[self.position(unit)?].session)
    }

    /// Whether new use case data takes an inverter away or brings it back.
    fn offer(&self, engine: &Engine, index: usize, device: &AddressDevice) -> Option<Presence> {
        let tracked = &self.inverters[index];
        if tracked.peer.unit.device != *device {
            return None;
        }
        match (tracked.live, self.is_offered(engine, index)) {
            (true, false) => Some(Presence::Gone),
            (false, true) => Some(Presence::Back),
            _ => None,
        }
    }

    fn is_offered(&self, engine: &Engine, index: usize) -> bool {
        let unit = &self.inverters[index].peer.unit;
        engine
            .peer(&unit.device)
            .is_some_and(|remote| locate_all(remote).iter().any(|peer| peer.unit == *unit))
    }

    fn commission(&mut self, engine: &mut Engine, index: usize, now: Duration) {
        self.suspend(engine, index);
        let watches = {
            let device = &self.inverters[index].peer.unit.device;
            engine
                .relations()
                .subscribers_of(&self.diagnosis)
                .any(|subscriber| subscriber.device.as_ref() == Some(device))
        };
        let tracked = &mut self.inverters[index];
        tracked.live = true;
        tracked.session.watches = watches;
        if tracked.peer.device_diagnosis.is_some() {
            tracked.session.monitor.observe(now);
        }
        let InverterPeer {
            setpoint,
            device_configuration,
            device_diagnosis,
            ..
        } = &tracked.peer;
        let written = [setpoint, device_configuration];
        tracked.session.binding_requests =
            written.map(|feature| Some(engine.request_binding(&self.client, feature, now)));
        for feature in written.into_iter().chain(device_diagnosis) {
            engine.request_subscription(&self.client, feature, now);
        }
        for (feature, function) in [
            (setpoint, Function::SetpointDescriptionListData),
            (setpoint, Function::SetpointConstraintsListData),
            (setpoint, Function::SetpointListData),
            (
                device_configuration,
                Function::DeviceConfigurationKeyValueDescriptionListData,
            ),
            (
                device_configuration,
                Function::DeviceConfigurationKeyValueListData,
            ),
        ] {
            engine.read(feature, &self.client, function, now);
        }
    }

    fn suspend(&mut self, engine: &mut Engine, index: usize) {
        let tracked = &mut self.inverters[index];
        tracked.live = false;
        tracked.owe_everything(engine);
        let session = core::mem::take(&mut tracked.session);
        for request in session.binding_requests.into_iter().flatten() {
            engine.cancel_request(request);
        }
    }

    fn learn(
        &mut self,
        engine: &mut Engine,
        feature: &FeatureAddress,
        data: &CmdData,
        now: Duration,
        events: &mut Vec<CemEvent>,
    ) {
        for index in 0..self.inverters.len() {
            let tracked = &mut self.inverters[index];
            if !tracked.live {
                continue;
            }
            if tracked.peer.device_diagnosis.as_ref() == Some(feature) {
                tracked.session.monitor.observe_data(data, now);
            }
            if tracked.features().all(|own| own != feature) {
                continue;
            }
            let unit = tracked.peer.unit.clone();
            let session = &mut tracked.session;
            for held in &mut tracked.required {
                let listed = match data {
                    CmdData::SetpointListData(_) => held.is_setpoint(),
                    CmdData::DeviceConfigurationKeyValueListData(_) => !held.is_setpoint(),
                    _ => false,
                };
                match held.progress {
                    Progress::Accepted if listed => held.progress = Progress::Applied,
                    Progress::Unread { .. } if listed => held.progress = Progress::Owed,
                    _ => {}
                }
            }
            match data {
                CmdData::SetpointDescriptionListData(list) => {
                    for entry in list.setpoint_description_data.iter().flatten() {
                        let (frame, kind) = match &entry.scope_type {
                            Some(ScopeType::PccPower) => (Frame::Pcc, None),
                            Some(ScopeType::BatteryAcPower) => {
                                (Frame::Power, Some(InverterKind::Battery))
                            }
                            Some(ScopeType::BatteryDcPower) => {
                                (Frame::Power, Some(InverterKind::Hybrid))
                            }
                            _ => continue,
                        };
                        session.setpoint_ids[frame as usize] = entry.setpoint_id;
                        session.kind = kind.or(session.kind);
                    }
                }
                CmdData::SetpointListData(list) => {
                    // Accepted, and off before its time: the inverter was in its failsafe,
                    // where every setpoint is deactivated ([COB-009/2]).
                    let dropped = tracked.required.iter().any(|held| {
                        let Change::Setpoint(frame, write) = &held.change else {
                            return false;
                        };
                        held.progress == Progress::Applied
                            && write.is_active
                            // Its clock and this one may differ by the way of the write.
                            && held.until.is_none_or(|until| until > now + RETRY)
                            && list.setpoint_data.iter().flatten().any(|entry| {
                                entry.setpoint_id == session.setpoint_ids[*frame as usize]
                                    && entry.is_setpoint_active == Some(false)
                            })
                    });
                    if dropped {
                        session.resume_at = session
                            .established_at
                            .map(|at| at + RETRY)
                            .filter(|at| *at > now);
                        tracked.owe_everything(engine);
                        // The mode counts only after a heartbeat that arrived ([COB-495]).
                        self.last_beat = None;
                    }
                }
                CmdData::DeviceConfigurationKeyValueDescriptionListData(_) => {
                    // The whole list, so a key that is gone from it is gone.
                    session.keys = KeyIds::new();
                    session.keys.learn(data);
                }
                _ => {}
            }
            // Either order of arrival: a list says nothing until its descriptions are here.
            let session = &mut tracked.session;
            if let Some(CmdData::SetpointConstraintsListData(list)) = engine.remote_data(
                &tracked.peer.setpoint,
                &Function::SetpointConstraintsListData,
            ) {
                for frame in Frame::ALL {
                    session.bounds[frame as usize] = list
                        .setpoint_constraints_data
                        .iter()
                        .flatten()
                        .find(|entry| {
                            entry.setpoint_id.is_some()
                                && entry.setpoint_id == session.setpoint_ids[frame as usize]
                        })
                        .and_then(|entry| {
                            Some(Bounds {
                                min: entry.setpoint_range_min?,
                                max: entry.setpoint_range_max?,
                                step: entry.setpoint_step_size,
                            })
                        });
                }
            }
            let mode = session.keys.get(&CONTROL_MODE_KEY_NAME).and_then(|key| {
                let values = engine.remote_data(
                    &tracked.peer.device_configuration,
                    &Function::DeviceConfigurationKeyValueListData,
                )?;
                read_control_mode(values, key)
            });
            if let Some(mode) = mode.filter(|mode| session.mode != Some(*mode)) {
                session.mode = Some(mode);
                events.push(CemEvent::ModeChanged { unit, mode });
            }
            self.advance(engine, index, now, events);
        }
    }

    fn resolve(
        &mut self,
        engine: &mut Engine,
        request: MsgCounter,
        answer: Option<ErrorNumber>,
        now: Duration,
        events: &mut Vec<CemEvent>,
    ) {
        for index in 0..self.inverters.len() {
            let tracked = &mut self.inverters[index];
            let unit = tracked.peer.unit.clone();
            let session = &mut tracked.session;

            if let Some(at) = session
                .binding_requests
                .iter()
                .position(|pending| *pending == Some(request))
            {
                session.binding_requests[at] = None;
                match answer {
                    Some(error) if error.is_success() => session.bound[at] = true,
                    Some(error) => {
                        session.rebind_at = Some(now + RETRY);
                        if !core::mem::replace(&mut session.binding_refusal_reported, true) {
                            events.push(CemEvent::BindingRefused { unit, error });
                        }
                    }
                    None => {
                        let feature =
                            [&tracked.peer.setpoint, &tracked.peer.device_configuration][at];
                        session.binding_requests[at] =
                            Some(engine.request_binding(&self.client, feature, now));
                        events.push(CemEvent::Unresponsive { unit });
                    }
                }
                self.advance(engine, index, now, events);
                return;
            }

            let Some(held) = tracked
                .required
                .iter_mut()
                .find(|held| held.progress == Progress::Sent(request))
            else {
                continue;
            };
            let change = held.change;
            if answer.is_some() && matches!(change, Change::ControlMode(_)) {
                // Refused as well: the inverter then runs its own logic with this manager
                // present, and evaluates what it writes ([COB-904/3]).
                session.established = true;
                session.established_at = Some(now);
            }
            if answer.is_some() {
                held.unanswered = 0;
            }
            match answer {
                Some(error) if error.is_success() => {
                    held.progress = Progress::Accepted;
                    events.push(CemEvent::Accepted { unit, change });
                }
                Some(error) => {
                    held.progress = Progress::Later { at: now + RETRY };
                    if matches!(change, Change::ControlMode(_)) {
                        self.last_beat = None;
                    }
                    events.push(CemEvent::Refused {
                        unit,
                        change,
                        error,
                    });
                }
                None => match RETRY_SCHEDULE.get(held.unanswered) {
                    Some(delay) => {
                        held.unanswered += 1;
                        held.progress = Progress::Later { at: now + *delay };
                    }
                    None => {
                        held.unanswered = 0;
                        held.progress = Progress::Owed;
                        events.push(CemEvent::Unresponsive { unit });
                    }
                },
            }
            self.write_if_due(engine, index, now);
            return;
        }
    }

    /// Reports readiness once, and writes what can be written now.
    fn advance(
        &mut self,
        engine: &mut Engine,
        index: usize,
        now: Duration,
        events: &mut Vec<CemEvent>,
    ) {
        let tracked = &mut self.inverters[index];
        if tracked.is_ready()
            && !tracked.session.ready_reported
            && let Some(kind) = tracked.session.kind
        {
            tracked.session.ready_reported = true;
            events.push(CemEvent::Ready {
                unit: tracked.peer.unit.clone(),
                kind,
            });
        }
        self.write_if_due(engine, index, now);
    }

    fn write_if_due(&mut self, engine: &mut Engine, index: usize, now: Duration) {
        let tracked = &mut self.inverters[index];
        // Over before it was written, or over at the inverter as well.
        tracked.required.retain(|held| {
            let stands = held.until.is_none_or(|until| until > now);
            if !stands && let Progress::Sent(request) = held.progress {
                engine.cancel_request(request);
            }
            stands
        });
        if !tracked.is_ready() || tracked.session.resume_at.is_some_and(|at| at > now) {
            return;
        }
        for at in 0..self.inverters[index].required.len() {
            let tracked = &self.inverters[index];
            let held = tracked.required[at];
            let is_mode = matches!(held.change, Change::ControlMode(_));
            if held.progress != Progress::Owed || !(tracked.session.established || is_mode) {
                continue;
            }
            if is_mode
                && self
                    .last_beat
                    .is_none_or(|beat| now.saturating_sub(beat) >= HEARTBEAT_FRESHNESS)
            {
                self.heartbeat.beat_now(engine, &self.diagnosis, now);
                self.last_beat = Some(now);
            }
            let progress = match self.write(engine, index, &held, now) {
                Some(Ok(request)) => {
                    // A retry would repeat a duration that has run on, or a whole list that
                    // has changed since. It is written anew instead.
                    engine.expect_first_answer(request);
                    Progress::Sent(request)
                }
                Some(Err(WriteError::ListNotRead(function))) => {
                    let tracked = &self.inverters[index];
                    let asked = tracked.required.iter().any(|other| {
                        other.is_setpoint() == held.is_setpoint()
                            && matches!(other.progress, Progress::Unread { .. })
                    });
                    if !asked {
                        let target = tracked.target(&held.change);
                        let request = engine.read(target, &self.client, function, now);
                        // Asked again below, so the engine's own retries would pile up.
                        engine.expect_first_answer(request);
                    }
                    Progress::Unread { at: now + RETRY }
                }
                Some(Err(_)) | None => continue,
            };
            self.inverters[index].required[at].progress = progress;
        }
    }

    /// Sends one change, or nothing where the inverter has not described it yet.
    ///
    /// A full write replaces the inverter's list, so one goes out only once that list is
    /// here, and repeats with it what this manager wrote since.
    fn write(
        &self,
        engine: &mut Engine,
        index: usize,
        held: &Required,
        now: Duration,
    ) -> Option<Result<MsgCounter, WriteError>> {
        let tracked = &self.inverters[index];
        let Tracked {
            session, required, ..
        } = tracked;
        let data = session.payload(held, now)?;
        let target = tracked.target(&held.change);
        let function = Function::from(data.key());
        if accepts_partial_write(engine, target, &function) {
            let mut filters = match &held.change {
                Change::Setpoint(frame, write) => {
                    setpoint_withdrawals(write, session.setpoint_ids[*frame as usize]?)
                }
                _ => Vec::new(),
            };
            filters.push(Filter::partial());
            return Some(Ok(engine.write_filtered(
                target,
                &self.client,
                data,
                filters,
                now,
            )));
        }
        let Some(mut list) = engine.complete_remote_data(target, &function).cloned() else {
            return Some(Err(WriteError::ListNotRead(function)));
        };
        let standing = required.iter().filter(|other| {
            other.change.slot() != held.change.slot()
                && other.is_setpoint() == held.is_setpoint()
                && match other.progress {
                    Progress::Sent(_) | Progress::Accepted => true,
                    // The list has it with the duration of the day it was sent.
                    Progress::Applied => other.until.is_some(),
                    Progress::Owed | Progress::Later { .. } | Progress::Unread { .. } => false,
                }
        });
        for data in standing
            .filter_map(|other| session.payload(other, now))
            .chain([data])
        {
            if held.is_setpoint() {
                // A setpoint replaces the one before it whole.
                list.delete_restricted(&data, &[], None).ok()?;
            }
            list.apply(data, true).ok()?;
        }
        Some(Ok(engine.write(target, &self.client, list, false, now)))
    }
}

impl Session {
    /// The one entry that states a requirement, by the inverter's own identifiers.
    fn payload(&self, held: &Required, now: Duration) -> Option<CmdData> {
        if let Change::Setpoint(frame, write) = &held.change {
            let write = SetpointWrite {
                duration: held.until.map(|until| until.saturating_sub(now)),
                ..*write
            };
            return Some(setpoint_write_data(
                &write,
                self.setpoint_ids[*frame as usize]?,
            ));
        }
        let key = Tracked::key_names(&held.change)
            .iter()
            .find_map(|name| self.keys.get(name))?;
        match &held.change {
            Change::ControlMode(mode) => Some(control_mode_payload(*mode, key)),
            Change::MaxCharge(value) | Change::MaxDischarge(value) | Change::Failsafe(_, value) => {
                Some(configured_power_payload(*value, key))
            }
            Change::FailsafeDuration(duration) => Some(failsafe_duration_payload(*duration, key)),
            Change::Setpoint(..) => None,
        }
    }
}
