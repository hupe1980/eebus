//! The energy manager: what the supply can carry, and what the roof has to spare.

use alloc::vec::Vec;
use core::time::Duration;

use crate::model::{
    AddressDevice, CmdData, DeviceDiagnosisOperatingState, EntityType, FeatureAddress, FeatureType,
    Function, MsgCounter, Role,
};
use crate::spine::{
    Engine, ErrorNumber, HeartbeatProducer, LocalFeature, Operations, RemoteDevice, SpineEvent,
};
use crate::usecases::UnitId;
use crate::usecases::emobility::{actors, evsecc};
use crate::usecases::exchange::{Presence, accepts_partial_write, write_entries};

use super::payload::{PhaseLimits, limit_data, read_permitted_range};
use super::{ChargingBand, ChargingCurrents, HEARTBEAT_TIMEOUT, Purpose};

/// How long a write the car refused rests before the guard asks again.
///
/// A refusal is an answer, and repeating the question at once gets the same one. It is
/// asked again because the requirement stands: a fuse does not stop mattering.
const REFUSED_RETRY: Duration = Duration::from_secs(10);

/// How long a car that takes only full writes may owe the list they are built on.
///
/// The longest a SPINE peer may take to answer (§5.2.5). After that the ceiling goes out
/// without it: an offer lost from the car's list costs less than a fuse.
const OPENING_READ: Duration = Duration::from_secs(10);

/// Where one car's charging limits live, and what they may be used for.
#[derive(Clone, Debug, PartialEq)]
pub struct EvPeer {
    /// Which car: its device and its `EV` entity.
    pub unit: UnitId,
    /// Its `LoadControl` feature, which carries the per-phase current limits.
    pub load_control: FeatureAddress,
    /// Its `ElectricalConnection` feature, which says what it can take.
    pub electrical_connection: FeatureAddress,
    /// Which of the two use cases it announced. Both are served from the same features.
    pub purposes: Vec<Purpose>,
}

/// Finds every car of a peer that takes a charging limit, from its discovery data.
///
/// A wallbox with two sockets has an `EV` entity on each, and each is a car of its own. A
/// peer that announces the use case without saying which entity plays it (SPINE 1.1.1 and
/// several devices since) is taken to mean every `EV` entity that has the features.
pub fn locate_all(remote: &RemoteDevice) -> Vec<EvPeer> {
    let mut found: Vec<EvPeer> = Vec::new();
    for purpose in [Purpose::OverloadProtection, Purpose::SelfConsumption] {
        for played in remote
            .use_cases_played(purpose.use_case_name(), actors::EV)
            .filter(|played| played.supports_scenario(1))
        {
            let entity = played
                .address
                .as_ref()
                .map(crate::spine::entity_path)
                .filter(|path| !path.is_empty());
            let cars = remote.entities.iter().filter(|candidate| match &entity {
                Some(path) => candidate.address == *path,
                None => candidate.entity_type == Some(EntityType::EV),
            });
            for car in cars {
                let (Some(load_control), Some(electrical_connection)) = (
                    car.feature(&FeatureType::LoadControl, Role::Server),
                    car.feature(&FeatureType::ElectricalConnection, Role::Server),
                ) else {
                    continue;
                };
                let Some(unit) = UnitId::of(&load_control.address) else {
                    continue;
                };
                match found.iter_mut().find(|peer| peer.unit == unit) {
                    Some(peer) if peer.purposes.contains(&purpose) => {}
                    Some(peer) => peer.purposes.push(purpose),
                    None => found.push(EvPeer {
                        unit,
                        load_control: load_control.address.clone(),
                        electrical_connection: electrical_connection.address.clone(),
                        purposes: alloc::vec![purpose],
                    }),
                }
            }
        }
    }
    found
}

/// What the Energy Guard learned.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GuardEvent {
    /// The car can be written to: the binding is held and its limits are described.
    ///
    /// A limit already required has gone out by now, without waiting for this.
    Ready {
        /// The car.
        unit: UnitId,
        /// The band it can charge in, in amperes. [`None`] for a car that publishes none,
        /// which OPEV Table 9 allows.
        band: Option<ChargingBand>,
    },
    /// The car accepted what it was sent.
    Accepted {
        /// The car.
        unit: UnitId,
        /// What it may not exceed ([OPEV-001]), as sent: zero is a pause. [`None`] where
        /// nothing was required for this purpose.
        ceiling: Option<ChargingCurrents>,
        /// The surplus it was offered ([OSCEV-001]).
        offer: Option<ChargingCurrents>,
    },
    /// The car refused what it was sent. **Its current is not bounded by it.**
    ///
    /// Asked again after ten seconds, or at once with a new requirement. An offer sent
    /// along with a ceiling is dropped first, so that it cannot be what the car objects to.
    Refused {
        /// The car.
        unit: UnitId,
        /// What it reported.
        error: ErrorNumber,
    },
    /// The car refused the binding, so nothing can be written to it.
    BindingRefused {
        /// The car.
        unit: UnitId,
        /// What it reported.
        error: ErrorNumber,
    },
    /// A request to this car went unanswered through the whole of the SPINE
    /// implementation guide §2.6.2 escalation path.
    ///
    /// Silence, not a refusal. The request goes out afresh and the guard carries on, but a
    /// car that has stopped answering is one whose current the supply can no longer bound
    /// (§2.6.4).
    Unresponsive {
        /// The car.
        unit: UnitId,
    },
    /// The car stopped or resumed a use case, as a car without flexibility does with OSCEV
    /// ([OSCEV-009]).
    ///
    /// Nothing is written for a purpose that is not among them. What was required is kept
    /// and written again once it is.
    PurposesChanged {
        /// The car.
        unit: UnitId,
        /// What it supports now.
        purposes: Vec<Purpose>,
    },
    /// The car was unplugged, or its device went away (EVCC scenario 8).
    ///
    /// What was required of it is kept and written again to whatever is plugged in there
    /// next: the supply behind the socket is the same one. [`detach`](OverloadGuardActor::detach)
    /// forgets it.
    Gone {
        /// The car.
        unit: UnitId,
    },
}

/// Why a requirement was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RequireError {
    /// No such car is attached.
    #[error("no car is attached under that unit")]
    NotAttached,
    /// The car did not announce the use case, so it has no such limit.
    #[error("the car does not play that use case")]
    NotPlayed,
}

/// What a car is to be told, on both counts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Targets {
    ceiling: Option<ChargingCurrents>,
    offer: Option<ChargingCurrents>,
}

/// One use case of one car.
#[derive(Debug)]
struct Channel {
    purpose: Purpose,
    /// Whether the car supports it now. What was required stays while it does not.
    played: bool,
    required: Option<ChargingCurrents>,
    /// Which `limitId` this car keeps each phase under for this purpose.
    limits: PhaseLimits,
}

/// One car, and where the guard has got to with it.
#[derive(Debug)]
struct TrackedEv {
    peer: EvPeer,
    channels: Vec<Channel>,
    /// Whether discovery shows the car.
    live: bool,
    session: Session,
}

/// What does not survive the car being unplugged.
#[derive(Debug, Default)]
struct Session {
    binding_request: Option<MsgCounter>,
    bound: bool,
    /// Table 9 as it arrived. It says nothing until the descriptions do, and the replies
    /// come back in either order.
    permitted: Option<CmdData>,
    /// The read of Table 9, until it is settled one way or the other.
    permitted_read: Option<MsgCounter>,
    /// The read of the limits themselves, until it is settled, and how long to wait for it.
    /// A car that takes only full writes is not written to before then: the write would
    /// delete what it leaves out.
    limits_read: Option<(MsgCounter, Duration)>,
    sent: Option<(MsgCounter, Targets)>,
    applied: Option<Targets>,
    retry_at: Option<Duration>,
    offer_refused: bool,
    ready_reported: bool,
}

impl TrackedEv {
    fn band(&self) -> ChargingBand {
        self.session
            .permitted
            .as_ref()
            .zip(
                self.channels
                    .iter()
                    .find(|channel| channel.limits.is_known()),
            )
            .map(|(data, channel)| read_permitted_range(data, &channel.limits))
            .unwrap_or_default()
    }

    fn serves(&self, feature: &FeatureAddress) -> bool {
        self.peer.load_control == *feature || self.peer.electrical_connection == *feature
    }

    /// What the car is to be told now, on the phases it has.
    fn targets(&self) -> Targets {
        let band = self.band();
        let mut targets = Targets::default();
        for channel in &self.channels {
            let Some(required) = channel
                .required
                .filter(|_| channel.played && channel.limits.is_known())
            else {
                continue;
            };
            let within = required.within(&band);
            let mut currents = ChargingCurrents::default();
            for phase in channel.limits.phases() {
                currents.set(phase.clone(), within.get(phase));
            }
            match channel.purpose {
                Purpose::OverloadProtection => targets.ceiling = Some(currents),
                Purpose::SelfConsumption if self.session.offer_refused => {}
                Purpose::SelfConsumption => targets.offer = Some(currents),
            }
        }
        targets
    }

    fn payload(&self, targets: &Targets) -> Option<CmdData> {
        self.channels
            .iter()
            .filter_map(|channel| {
                let currents = match channel.purpose {
                    Purpose::OverloadProtection => targets.ceiling,
                    Purpose::SelfConsumption => targets.offer,
                }?;
                Some(limit_data(&currents, true, &channel.limits))
            })
            .reduce(|mut list, more| {
                let _ = list.apply(more, true);
                list
            })
    }
}

/// The Energy Guard of OPEV and the CEM of OSCEV, wired to a SPINE engine.
///
/// One actor for both use cases and for every car, because a car has one `LoadControl`
/// feature and grants one binding on it. It serves the heartbeat and the operating state
/// the cars watch, and writes the per-phase currents.
///
/// [`require`](Self::require) sends a changed current at once, ahead of an answer still
/// owed to the one before it: a breaker carrying twice its rating trips within seconds.
#[derive(Debug)]
pub struct OverloadGuardActor {
    client: FeatureAddress,
    diagnosis: FeatureAddress,
    heartbeat: HeartbeatProducer,
    failed: bool,
    cars: Vec<TrackedEv>,
}

impl OverloadGuardActor {
    /// A guard writing from `client` and beating from `diagnosis`.
    pub fn new(client: FeatureAddress, diagnosis: FeatureAddress, now: Duration) -> Self {
        Self {
            client,
            diagnosis,
            // Half the car's watchdog, so one lost message is not a fallback.
            heartbeat: HeartbeatProducer::new(now)
                .with_period(HEARTBEAT_TIMEOUT / 2, now)
                .due_at(now),
            failed: false,
            cars: Vec::new(),
        }
    }

    /// Builds the `DeviceDiagnosis` feature the guard serves (Table 12, Table 13).
    pub fn device_diagnosis_feature(address: u32) -> LocalFeature {
        LocalFeature::new(address, FeatureType::DeviceDiagnosis, Role::Server)
            .with_function(Function::DeviceDiagnosisHeartbeatData, Operations::read())
            .with_function(Function::DeviceDiagnosisStateData, Operations::read())
    }

    /// Declares this manager unable to be relied on ([OPEV-007]).
    ///
    /// Cars watching fall back to their safe currents at once, rather than after four
    /// seconds of silence.
    pub fn set_failed(&mut self, engine: &mut Engine, failed: bool, now: Duration) {
        self.failed = failed;
        self.publish_state(engine, now);
    }

    /// Whether this manager has announced a failure.
    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// Publishes the operating state cars watch (scenario 3).
    ///
    /// Attaching a car does it, so that the car's opening read has an answer.
    pub fn publish_state(&self, engine: &mut Engine, now: Duration) {
        let state = if self.failed {
            DeviceDiagnosisOperatingState::Failure
        } else {
            DeviceDiagnosisOperatingState::NormalOperation
        };
        let changed = engine
            .device_mut()
            .resolve_mut(&self.diagnosis)
            .and_then(|feature| feature.set_data(evsecc::operating_state(state, None)).ok())
            .unwrap_or(false);
        if changed {
            engine.notify(&self.diagnosis, &Function::DeviceDiagnosisStateData, now);
        }
    }

    /// Takes on a car: binds, subscribes to both its features, and reads how it numbers its
    /// limits and what it can charge at.
    ///
    /// Attaching it again starts the exchange over and keeps what was required. The actor
    /// does that by itself when a car is unplugged and another one, or the same, is plugged
    /// in at the same address.
    pub fn attach(&mut self, engine: &mut Engine, peer: EvPeer, now: Duration) {
        self.publish_state(engine, now);
        let channels = |known: &[Channel]| {
            peer.purposes
                .iter()
                .map(|purpose| Channel {
                    purpose: *purpose,
                    played: true,
                    required: known
                        .iter()
                        .find(|channel| channel.purpose == *purpose)
                        .and_then(|channel| channel.required),
                    limits: PhaseLimits::new(),
                })
                .collect()
        };
        let index = match self.position(&peer.unit) {
            Some(index) => {
                self.cars[index].channels = channels(&self.cars[index].channels);
                self.cars[index].peer = peer;
                index
            }
            None => {
                self.cars.push(TrackedEv {
                    channels: channels(&[]),
                    peer,
                    live: false,
                    session: Session::default(),
                });
                self.cars.len() - 1
            }
        };
        self.commission(engine, index, now);
    }

    fn commission(&mut self, engine: &mut Engine, index: usize, now: Duration) {
        self.suspend(engine, index);
        let car = &mut self.cars[index];
        car.live = true;
        let load_control = &car.peer.load_control;
        let connection = &car.peer.electrical_connection;

        car.session.binding_request = Some(engine.request_binding(&self.client, load_control, now));
        // Both, as §3.4.1.1/3 asks: the permitted range changes during a session.
        for feature in [load_control, connection] {
            engine.request_subscription(&self.client, feature, now);
        }
        for function in [
            Function::LoadControlLimitDescriptionListData,
            Function::LoadControlLimitListData,
        ] {
            let request = engine.read(load_control, &self.client, function, now);
            car.session.limits_read = Some((request, now + OPENING_READ));
        }
        for function in [
            Function::ElectricalConnectionParameterDescriptionListData,
            Function::ElectricalConnectionPermittedValueSetListData,
        ] {
            car.session.permitted_read = Some(engine.read(connection, &self.client, function, now));
        }
    }

    /// Lets go of everything the session held. What was required stays.
    fn suspend(&mut self, engine: &mut Engine, index: usize) {
        let car = &mut self.cars[index];
        car.live = false;
        let session = core::mem::take(&mut car.session);
        for request in [
            session.binding_request,
            session.permitted_read,
            session.limits_read.map(|(request, _)| request),
            session.sent.map(|(request, _)| request),
        ]
        .into_iter()
        .flatten()
        {
            engine.cancel_request(request);
        }
        for channel in &mut car.channels {
            channel.limits = PhaseLimits::new();
        }
    }

    /// Stops managing a car, and forgets what was required of it.
    ///
    /// The last limit written stands on the car until its watchdog puts it back on its safe
    /// current, which takes as long as this guard's heartbeat keeps coming.
    pub fn detach(&mut self, engine: &mut Engine, unit: &UnitId) {
        if let Some(index) = self.position(unit) {
            self.suspend(engine, index);
            self.cars.remove(index);
        }
    }

    /// The cars being managed, unplugged ones included.
    pub fn units(&self) -> impl Iterator<Item = &UnitId> {
        self.cars.iter().map(|car| &car.peer.unit)
    }

    /// The band a car said it can charge in, per phase, once it has.
    pub fn band_of(&self, unit: &UnitId) -> Option<ChargingBand> {
        let band = self.cars[self.position(unit)?].band();
        (!band.is_empty()).then_some(band)
    }

    /// Sets what a car may draw, or is offered, and sends it at once.
    ///
    /// For [`Purpose::OverloadProtection`] the current the supply can carry ([OPEV-001]),
    /// for [`Purpose::SelfConsumption`] the surplus there is ([OSCEV-001]). A phase left at
    /// [`None`] is written as not limited, which [OPEV-004] asks a manager to state rather
    /// than imply. What goes out is [`within`](ChargingCurrents::within) the car's band, so
    /// a current below its minimum is sent as zero and the car pauses.
    ///
    /// A car that is not ready yet is sent the current as soon as it is.
    ///
    /// # Errors
    ///
    /// [`RequireError`] where there is no such car or no such limit on it, and nothing
    /// is being protected.
    pub fn require(
        &mut self,
        engine: &mut Engine,
        unit: &UnitId,
        purpose: Purpose,
        currents: ChargingCurrents,
        now: Duration,
    ) -> Result<(), RequireError> {
        let index = self.position(unit).ok_or(RequireError::NotAttached)?;
        let car = &mut self.cars[index];
        let channel = car
            .channels
            .iter_mut()
            .find(|channel| channel.purpose == purpose && channel.played)
            .ok_or(RequireError::NotPlayed)?;
        if channel.required != Some(currents) {
            channel.required = Some(currents);
            car.session.retry_at = None;
            if purpose == Purpose::SelfConsumption {
                car.session.offer_refused = false;
            }
        }
        self.write_if_due(engine, index, now);
        Ok(())
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    pub fn poll_timeout(&self) -> Duration {
        self.cars
            .iter()
            .filter_map(|car| car.session.retry_at)
            .fold(self.heartbeat.poll_timeout(), Duration::min)
    }

    /// Sends the heartbeat, and asks again what a car refused.
    pub fn handle_timeout(&mut self, engine: &mut Engine, now: Duration) {
        self.heartbeat.tick(engine, &self.diagnosis, now);
        for index in 0..self.cars.len() {
            let session = &mut self.cars[index].session;
            if session.retry_at.is_some_and(|at| at <= now) {
                session.retry_at = None;
            }
            self.write_if_due(engine, index, now);
        }
    }

    /// Feeds one engine event to the actor.
    pub fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Vec<GuardEvent> {
        let mut events = Vec::new();
        for index in 0..self.cars.len() {
            let car = &self.cars[index];
            let features = [&car.peer.load_control, &car.peer.electrical_connection];
            let unit = &car.peer.unit;
            match Presence::of(engine, event, unit, features.into_iter(), car.live) {
                Some(Presence::Gone) => {
                    events.push(GuardEvent::Gone { unit: unit.clone() });
                    self.suspend(engine, index);
                }
                Some(Presence::Back) => {
                    self.commission(engine, index, now);
                    let device = self.cars[index].peer.unit.device.clone();
                    if engine
                        .peer(&device)
                        .is_some_and(|peer| !locate_all(peer).is_empty())
                    {
                        events.extend(self.follow_purposes(engine, &device, now));
                    }
                }
                None => {}
            }
        }
        events.extend(match event {
            SpineEvent::UseCasesUpdated { device } => {
                return self.follow_purposes(engine, device, now);
            }
            SpineEvent::ReplyReceived {
                feature, resolved, ..
            }
            | SpineEvent::DataNotified {
                feature, resolved, ..
            } => self.learn(engine, feature, resolved, now),
            SpineEvent::ResultReceived { request, error } => {
                self.resolve(engine, *request, Some(*error), now)
            }
            SpineEvent::RequestTimedOut { request, .. } => {
                self.resolve(engine, *request, None, now)
            }
            _ => None,
        });
        events
    }

    /// Takes over which purposes the cars of a device support now.
    fn follow_purposes(
        &mut self,
        engine: &mut Engine,
        device: &AddressDevice,
        now: Duration,
    ) -> Vec<GuardEvent> {
        let mut events = Vec::new();
        let announced = engine.peer(device).map(locate_all).unwrap_or_default();
        for index in 0..self.cars.len() {
            let car = &mut self.cars[index];
            // An unplugged car's use cases go too. They are the same once it is back.
            if !car.live || car.peer.unit.device != *device {
                continue;
            }
            let purposes = announced
                .iter()
                .find(|peer| peer.unit == car.peer.unit)
                .map(|peer| peer.purposes.clone())
                .unwrap_or_default();
            if car.peer.purposes == purposes {
                continue;
            }
            let resumed = purposes
                .iter()
                .any(|purpose| !car.peer.purposes.contains(purpose));
            for purpose in &purposes {
                if !car.channels.iter().any(|known| known.purpose == *purpose) {
                    car.channels.push(Channel {
                        purpose: *purpose,
                        played: true,
                        required: None,
                        limits: PhaseLimits::new(),
                    });
                }
            }
            for channel in &mut car.channels {
                channel.played = purposes.contains(&channel.purpose);
            }
            car.peer.purposes.clone_from(&purposes);
            if !purposes.contains(&Purpose::SelfConsumption)
                && let Some(applied) = &mut car.session.applied
            {
                // Nothing is left to take back: the car dropped the offer itself.
                applied.offer = None;
            }
            events.push(GuardEvent::PurposesChanged {
                unit: car.peer.unit.clone(),
                purposes,
            });
            if resumed {
                self.commission(engine, index, now);
            }
        }
        events
    }

    fn position(&self, unit: &UnitId) -> Option<usize> {
        self.cars.iter().position(|car| car.peer.unit == *unit)
    }

    /// Takes in what a car says about itself.
    fn learn(
        &mut self,
        engine: &mut Engine,
        feature: &FeatureAddress,
        data: &CmdData,
        now: Duration,
    ) -> Option<GuardEvent> {
        let index = self
            .cars
            .iter()
            .position(|car| car.live && car.serves(feature))?;
        let car = &mut self.cars[index];
        match data {
            CmdData::ElectricalConnectionPermittedValueSetListData(_) => {
                car.session.permitted = Some(data.clone());
                car.session.permitted_read = None;
            }
            CmdData::LoadControlLimitListData(_) => car.session.limits_read = None,
            _ => {
                for channel in &mut car.channels {
                    channel.limits.learn(data, channel.purpose);
                }
            }
        }
        self.advance(engine, index, now)
    }

    /// Settles a request: with the car's answer, or with [`None`] where it never answered.
    fn resolve(
        &mut self,
        engine: &mut Engine,
        request: MsgCounter,
        answer: Option<ErrorNumber>,
        now: Duration,
    ) -> Option<GuardEvent> {
        let index = self.cars.iter().position(|car| {
            let session = &car.session;
            session.binding_request == Some(request)
                || session.permitted_read == Some(request)
                || session.limits_read.is_some_and(|(read, _)| read == request)
                || session.sent.is_some_and(|(sent, _)| sent == request)
        })?;
        let car = &mut self.cars[index];
        let unit = car.peer.unit.clone();
        let session = &mut car.session;

        if session.binding_request == Some(request) {
            session.binding_request = None;
            return match answer {
                Some(error) if error.is_success() => {
                    session.bound = true;
                    self.advance(engine, index, now)
                }
                Some(error) => Some(GuardEvent::BindingRefused { unit, error }),
                None => {
                    // Without the binding nothing can be bounded, so it is asked for again.
                    session.binding_request =
                        Some(engine.request_binding(&self.client, &car.peer.load_control, now));
                    Some(GuardEvent::Unresponsive { unit })
                }
            };
        }
        if let Some((_, targets)) = session.sent.take_if(|(sent, _)| *sent == request) {
            return Some(match answer {
                Some(error) if error.is_success() => {
                    session.applied = Some(targets);
                    GuardEvent::Accepted {
                        unit,
                        ceiling: targets.ceiling,
                        offer: targets.offer,
                    }
                }
                Some(error) => {
                    if targets.ceiling.is_some() && targets.offer.is_some() {
                        session.offer_refused = true;
                    } else {
                        session.offer_refused = false;
                        session.retry_at = Some(now + REFUSED_RETRY);
                    }
                    self.write_if_due(engine, index, now);
                    GuardEvent::Refused { unit, error }
                }
                None => {
                    self.write_if_due(engine, index, now);
                    GuardEvent::Unresponsive { unit }
                }
            });
        }
        // A read the car declined or never answered. The guard goes on without it.
        if session.limits_read.is_some_and(|(read, _)| read == request) {
            session.limits_read = None;
        } else {
            session.permitted_read = None;
        }
        self.advance(engine, index, now)
    }

    /// Writes what can be written now, and reports readiness once.
    fn advance(&mut self, engine: &mut Engine, index: usize, now: Duration) -> Option<GuardEvent> {
        self.write_if_due(engine, index, now);
        let car = &mut self.cars[index];
        let ready = car.session.bound
            && !car.session.ready_reported
            && car.session.permitted_read.is_none()
            && car.channels.iter().any(|channel| channel.limits.is_known());
        if !ready {
            return None;
        }
        car.session.ready_reported = true;
        let band = car.band();
        Some(GuardEvent::Ready {
            unit: car.peer.unit.clone(),
            band: (!band.is_empty()).then_some(band),
        })
    }

    /// Sends the car's targets where they differ from what it was last sent.
    ///
    /// Compared as sent, after the band, so a requirement the car cannot follow exactly is
    /// written once and not on every tick.
    fn write_if_due(&mut self, engine: &mut Engine, index: usize, now: Duration) {
        let car = &self.cars[index];
        let session = &car.session;
        let targets = car.targets();
        let standing = session.sent.map(|(_, sent)| sent).or(session.applied);
        if !car.live
            || !session.bound
            || session.retry_at.is_some()
            || standing.unwrap_or_default() == targets
        {
            return;
        }
        let target = car.peer.load_control.clone();
        if session.limits_read.is_some_and(|(_, until)| now < until)
            && !accepts_partial_write(engine, &target, &Function::LoadControlLimitListData)
        {
            return;
        }
        let Some(payload) = car.payload(&targets) else {
            return;
        };
        // An unanswered write is retried for minutes, and the retry of a superseded one
        // would put the old current back.
        if let Some((superseded, _)) = session.sent {
            engine.cancel_request(superseded);
        }
        // A car that takes whole lists only and does not answer the read is limited all the
        // same, with as much of its list as is known: a cable over its limit cannot wait.
        let request = write_entries(
            engine,
            &self.client,
            &target,
            payload.clone(),
            Vec::new(),
            now,
        )
        .unwrap_or_else(|_| {
            let known = engine
                .remote_data(&target, &Function::LoadControlLimitListData)
                .cloned()
                .and_then(|mut held| held.apply(payload.clone(), true).is_ok().then_some(held))
                .unwrap_or(payload);
            engine.write(&target, &self.client, known, false, now)
        });
        let session = &mut self.cars[index].session;
        session.sent = Some((request, targets));
        session.applied = None;
    }
}
