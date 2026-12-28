//! The Energy Guard commissions a peer and keeps it at what the grid requires.
//!
//! One guard is one control box: it plays the Energy Guard of LPC, of LPP, or of both, with
//! one heartbeat. It is built from its [`FailsafeValues`], and the directions it serves are
//! exactly the ones those values name, so a box that forgets them cannot be built — a
//! Controllable System that never receives failsafe values may lift the limit (VDE FNN
//! Hinweis *Schnittstellen der Steuerungseinrichtung* §4.1.2.5 requires them for consumption and production alike).
//!
//! The application states what the grid requires; the guard decides when each write goes
//! out. [`EnergyGuardActor::require_all`] states it for a direction,
//! [`EnergyGuardActor::require`] for one device, and [`EnergyGuardActor::require_failsafe`]
//! overrides the failsafe values of one device.
//!
//! **State the grid situation before the first connection.** As soon as a device is
//! commissioned the guard owes it an opening limit write (§2.11), and with nothing stated
//! that write is a deactivation: a restarted box would release a device the grid still needs
//! limited, which §2.13 forbids. [`GuardEvent::RequirementMissing`] reports it before
//! anything is written.
//!
//! After the peer subscribes, the guard sends a heartbeat and the opening limit, and the
//! failsafe values once a limit has been acknowledged. Reconnection repeats both. Writes are
//! spaced five minutes apart (§2.10), except after a refusal, after silence, and when the
//! application calls [`EnergyGuardActor::expedite`]; each refusal adds a minute to the retry
//! delay (§2.5). [`EnergyGuardActor::next_limit_write`] says when the limit goes out and what
//! is holding it.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use crate::model::{
    AddressDevice, CmdData, DeviceConfigurationKeyId, DeviceConfigurationKeyValueData,
    DeviceConfigurationKeyValueListData, DeviceConfigurationKeyValueValue, FeatureAddress,
    FeatureType, Filter, FilterElements, FilterSelectors, Function, IntoScaled,
    LoadControlLimitData, LoadControlLimitDataElements, LoadControlLimitId,
    LoadControlLimitListData, LoadControlLimitListDataSelectors, MsgCounter, Role, ScaledNumber,
    TimePeriodElements,
};
use crate::spine::{
    DEFAULT_MAX_RESPONSE_DELAY, Engine, ErrorNumber, HeartbeatMonitor, HeartbeatProducer,
    LocalFeature, RemoteDevice, RemoteFeature, SpineEvent,
};

use crate::usecases::exchange::accepts_partial_write;

use super::Direction;
use super::actor::{LimitResolutionError, NominalMax, PeerIds, resolve_writable_limit};
use super::audit::{AuditLog, LimitAnswer, LimitRecord};
use super::state::{FAILSAFE_DURATION_RANGE, InvalidLimit, LimitWrite, NackReason, check_value};

/// The first retry after a refusal, and the step each further retry adds (§2.5).
pub const RETRY_BACKOFF_STEP: Duration = Duration::from_secs(60);

/// How often the guide asks an Energy Guard not to exceed when writing (§2.10).
pub const MIN_WRITE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How long a heartbeat this node sent still counts as recent enough to precede a limit.
///
/// The Controllable System's window is sixty seconds (§2.11); half of it leaves room for
/// the write to cross the network and still land inside.
const HEARTBEAT_FRESHNESS: Duration = Duration::from_secs(30);

/// How long to wait for the Controllable System to subscribe to the heartbeat before
/// writing anyway.
///
/// LPC scenario 3 has the Controllable System subscribe, and until it has, a notified
/// heartbeat reaches nobody and the limit that follows is refused. Waiting for the
/// subscription is right; waiting forever is not, because a peer may have kept a
/// subscription across the reconnection and see no reason to ask again.
const SUBSCRIPTION_GRACE: Duration = Duration::from_secs(10);

/// Builds the `Generic` client feature an Energy Guard holds its client side on.
///
/// The LPC implementation guide §3.3 asks an actor to put all of its client
/// functionality on one `Generic` feature rather than mirroring each server feature it
/// talks to — which is what makes "who is the Energy Guard here" a single address.
pub fn client_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::Generic, Role::Client)
}

/// Where one Controllable System's features live.
///
/// Built from the peer's detailed discovery with [`locate`], or by hand for a peer whose
/// addresses are already known.
#[derive(Clone, Debug, PartialEq)]
pub struct ControllableSystemPeer {
    /// The peer's device address.
    pub device: AddressDevice,
    /// Which use case this peer plays here: LPC or LPP. A device that plays both is two
    /// peers, one per direction.
    pub direction: Direction,
    /// Its `LoadControl` feature, which carries the limit.
    pub load_control: FeatureAddress,
    /// Its `DeviceConfiguration` feature, which carries the failsafe values.
    pub device_configuration: FeatureAddress,
    /// Its `DeviceDiagnosis` feature, if it serves one.
    pub device_diagnosis: Option<FeatureAddress>,
    /// Its `ElectricalConnection` feature, if it publishes the constraints of scenario 4.
    pub electrical_connection: Option<FeatureAddress>,
}

/// Finds a peer's limitation features from its detailed discovery and use-case data.
///
/// A device-only target must identify one scenario-1 actor and one server for each
/// required feature on its entity. Ambiguous discovery yields [`None`]. The peer's
/// `useCaseAvailable` is ignored: a system cannot escape a limit with it (SPINE
/// implementation guide §2.2).
pub fn locate(remote: &RemoteDevice, direction: Direction) -> Option<ControllableSystemPeer> {
    let mut actors = remote
        .use_cases_played(
            direction.use_case_name(),
            crate::usecases::descriptor::actors::CONTROLLABLE_SYSTEM,
        )
        .filter(|actor| actor.supports_scenario(1));
    let actor = actors.next()?;
    if actors.next().is_some() {
        return None;
    }
    // Legacy actors can omit the entity path. In that case the LoadControl server
    // identifies the entity, and all the other addresses must be on that same entity.
    let load = remote.feature_for(actor, &FeatureType::LoadControl, Role::Server)?;
    if !load.is_writeable(&Function::LoadControlLimitListData) {
        return None;
    }
    let entity = remote.entity(&crate::spine::entity_path(&load.address))?;
    let server = |kind| {
        let mut matches = entity
            .features
            .iter()
            .filter(|f| f.feature_type == kind && f.role == Role::Server);
        let feature = matches.next()?;
        (matches.next().is_none() && feature.address.feature.is_some())
            .then(|| feature.address.clone())
    };
    Some(ControllableSystemPeer {
        device: remote.address.clone()?,
        direction,
        load_control: server(FeatureType::LoadControl)?,
        device_configuration: server(FeatureType::DeviceConfiguration)?,
        device_diagnosis: server(FeatureType::DeviceDiagnosis),
        electrical_connection: server(FeatureType::ElectricalConnection),
    })
}

/// What the Energy Guard learned about one Controllable System.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GuardEvent {
    /// A device was taken up and nothing has been stated for this direction, neither with
    /// [`require`](EnergyGuardActor::require) nor with
    /// [`require_all`](EnergyGuardActor::require_all).
    ///
    /// The opening write of §2.11 follows as soon as the peer has answered the bindings and
    /// reads, and it is a deactivation, which §2.13 permits only when the grid does. Stating
    /// the requirement at once, before the next event is handled, is in time; stating it
    /// before the first connection is the way not to depend on that.
    RequirementMissing {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
    },
    /// The pre-scenario communication finished: both bindings are held, the peer's own
    /// `limitId` has been read, and the limit can be written.
    Ready {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
    },
    /// The Controllable System accepted a limit ([LPC/LPP-002]).
    ///
    /// Under §14a EnWG this pair — what was sent and what came back — is the evidence
    /// the operator has to be able to produce (implementation guide §4.1.5).
    LimitAccepted {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// What it accepted.
        limit: LimitWrite,
        /// The counter of the write it answers.
        request: MsgCounter,
    },
    /// The Controllable System refused a limit ([LPC/LPP-003]).
    ///
    /// The peer stays in the guard's list and the write is retried; §2.5 is explicit
    /// that a refusal is not grounds for dropping a device.
    LimitRefused {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// What it refused.
        limit: LimitWrite,
        /// What it reported.
        error: ErrorNumber,
        /// When the guard will try again.
        retry_at: Duration,
    },
    /// The Controllable System reported its nominal maximum (scenario 4).
    ///
    /// This is what turns a percentage from the grid operator into watts, so an Energy
    /// Guard that works that way has to wait for it before it can write a limit at all.
    /// Which of the two kinds arrived matters: a device's nameplate ([LPC/LPP-041]) is a
    /// physical ceiling, a contractual maximum ([LPC/LPP-042]) is not.
    ConstraintsLearned {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// What it reported.
        nominal_max: NominalMax,
    },
    /// The Controllable System's own heartbeat stopped, or never started: the clock runs
    /// from [`attach`](EnergyGuardActor::attach), so a peer silent from the start is
    /// reported too.
    ///
    /// Informational only: §2.12 forbids letting it change what this actor does. A box
    /// logs it, as the FNN Hinweis §5.2 requires of a communication fault.
    PeerHeartbeatLost {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
    },
    /// The peer's LoadControl snapshots do not identify a writable limit.
    /// Reported when the reason changes. A corrected list can restore readiness.
    LimitUnavailable {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// Which commissioning check failed.
        reason: LimitResolutionError,
    },
    /// The peer refused a binding, so it accepts no write from this guard.
    ///
    /// The usual reason is another energy manager that holds it: a Controllable System
    /// grants one binding partner per feature (§3.5). The request is repeated, a minute
    /// later each time.
    BindingRefused {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// The peer's feature: its `LoadControl` or its `DeviceConfiguration`.
        feature: FeatureAddress,
        /// What it reported.
        error: ErrorNumber,
        /// When the guard asks again.
        retry_at: Duration,
    },
    /// A request to this peer went unanswered through the whole of the SPINE
    /// implementation guide §2.6.2 escalation path.
    ///
    /// Not a refusal — that is a completed exchange, and arrives as
    /// [`LimitRefused`](Self::LimitRefused). This is silence, and whatever the request was
    /// holding has been released, so the guard carries on rather than waiting for an
    /// acknowledgement that is not coming.
    ///
    /// Worth surfacing (§2.6.4): under §14a EnWG a control box whose limit writes are being
    /// swallowed has stopped controlling, and looks from the outside exactly like one the
    /// grid is asking nothing of.
    PeerUnresponsive {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// What went unanswered.
        outstanding: Unanswered,
    },
    /// The Controllable System accepted a failsafe value ([LPC/LPP-002/2]).
    FailsafeAccepted {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// What it accepted.
        value: FailsafeValue,
        /// The counter of the write it answers.
        request: MsgCounter,
    },
    /// The Controllable System refused a failsafe value ([LPC/LPP-003/2]).
    ///
    /// Implementation guide §2.15 lets it refuse a value only when it is outside the
    /// device's range — or when the §2.11 sequence has to be run again, which
    /// `errorNumber` cannot tell apart. So the same value is written again only after the
    /// next acknowledged limit write, a different value, or a reconnection.
    FailsafeRefused {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
        /// What it refused.
        value: FailsafeValue,
        /// What it reported.
        error: ErrorNumber,
    },
    /// The peer's complete key description lacks a failsafe key, so the failsafe values
    /// cannot be written to it. Reported once, and again only after a description that
    /// had both keys.
    FailsafeUnavailable {
        /// The peer.
        device: AddressDevice,
        /// Which of its limits: LPC or LPP.
        direction: Direction,
    },
}

impl GuardEvent {
    /// The device the event is about.
    pub fn device(&self) -> &AddressDevice {
        match self {
            Self::RequirementMissing { device, .. }
            | Self::BindingRefused { device, .. }
            | Self::Ready { device, .. }
            | Self::LimitAccepted { device, .. }
            | Self::LimitRefused { device, .. }
            | Self::ConstraintsLearned { device, .. }
            | Self::PeerHeartbeatLost { device, .. }
            | Self::LimitUnavailable { device, .. }
            | Self::PeerUnresponsive { device, .. }
            | Self::FailsafeAccepted { device, .. }
            | Self::FailsafeRefused { device, .. }
            | Self::FailsafeUnavailable { device, .. } => device,
        }
    }

    /// Which of the device's limits the event is about: LPC or LPP.
    pub fn direction(&self) -> Direction {
        match self {
            Self::RequirementMissing { direction, .. }
            | Self::BindingRefused { direction, .. }
            | Self::Ready { direction, .. }
            | Self::LimitAccepted { direction, .. }
            | Self::LimitRefused { direction, .. }
            | Self::ConstraintsLearned { direction, .. }
            | Self::PeerHeartbeatLost { direction, .. }
            | Self::LimitUnavailable { direction, .. }
            | Self::PeerUnresponsive { direction, .. }
            | Self::FailsafeAccepted { direction, .. }
            | Self::FailsafeRefused { direction, .. }
            | Self::FailsafeUnavailable { direction, .. } => *direction,
        }
    }
}

/// What a peer failed to answer ([`GuardEvent::PeerUnresponsive`]).
///
/// They are not equally bad, which is what an installer's one line has to say: a lost
/// limit is a grid instruction that went nowhere, a lost description is an installation
/// that never started, a lost failsafe write leaves the device's fallback unconfirmed, and
/// without a binding the device accepts nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unanswered {
    /// A limit write. The limit has been let go and will be written again.
    Limit,
    /// A description read. Until one arrives, no limit can be addressed at all.
    Description,
    /// A binding request. Without it the peer accepts no write; it is requested again.
    Binding,
    /// A failsafe value write. It is written again.
    Failsafe,
}

/// One direction's failsafe values as they are in force on a device ([LPC/LPP-021],
/// [LPC/LPP-022]): what [`EnergyGuardActor::applied_failsafe`] reports.
///
/// ```
/// use core::time::Duration;
/// use eebus::usecases::limitation::Failsafe;
///
/// let failsafe = Failsafe::new(4_200, Duration::from_secs(2 * 3_600));
/// assert_eq!(failsafe.to_string(), "4200 W for at least 7200 s");
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Failsafe {
    /// The failsafe limit, in watts, a magnitude in either direction.
    pub limit: ScaledNumber,
    /// The least time the device stays in its failsafe state: two to twenty-four hours.
    pub duration_minimum: Duration,
}

impl Failsafe {
    /// The failsafe limit in watts — an integer, a float, or an exact [`ScaledNumber`] —
    /// and the Failsafe Duration Minimum.
    pub fn new(limit: impl IntoScaled, duration_minimum: Duration) -> Self {
        Self {
            limit: limit.into_scaled().canonical(),
            duration_minimum,
        }
    }
}

impl fmt::Display for Failsafe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} W for at least {}",
            self.limit,
            Seconds(self.duration_minimum)
        )
    }
}

/// What every Controllable System of a control box falls back to when it loses the box:
/// a failsafe limit per direction, and one Failsafe Duration Minimum.
///
/// An [`EnergyGuardActor`] is built from these, and serves exactly the directions that have
/// a limit — so there is no guard that plays LPC or LPP and has nothing to tell a device
/// about losing it. That is the point: implementation guide §2.15 makes both values
/// mandatory for a Controllable System to accept, a device left on its factory default may
/// fall back to its full nominal power, and a household end such as evcc lifts the limit
/// when no failsafe values arrive. The VDE FNN Hinweis *Schnittstellen der
/// Steuerungseinrichtung* (§4.1.2.5) has a control box transmit them for consumption and
/// production alike.
///
/// The duration is one value for both directions because it is one data point: LPC and LPP
/// share the `failsafeDurationMinimum` key ([LPP-TS-041]).
///
/// ```
/// use core::time::Duration;
/// use eebus::usecases::limitation::{Direction, FailsafeValues};
///
/// let two_hours = Duration::from_secs(2 * 3_600);
/// let failsafe = FailsafeValues::new(two_hours).consumption(4_200).production(0);
/// assert!(failsafe.check().is_ok());
/// assert_eq!(failsafe.directions().collect::<Vec<_>>(), Direction::ALL);
/// assert_eq!(
///     failsafe.to_string(),
///     "consumption 4200 W, production 0 W, for at least 7200 s"
/// );
///
/// // One hour is below the two the use cases allow.
/// let short = FailsafeValues::new(Duration::from_secs(3_600)).consumption(4_200);
/// assert!(short.check().is_err());
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FailsafeValues {
    consumption: Option<ScaledNumber>,
    production: Option<ScaledNumber>,
    duration_minimum: Duration,
}

impl FailsafeValues {
    /// The Failsafe Duration Minimum, with no direction yet: add each one served with
    /// [`consumption`](Self::consumption) and [`production`](Self::production).
    pub const fn new(duration_minimum: Duration) -> Self {
        Self {
            consumption: None,
            production: None,
            duration_minimum,
        }
    }

    /// The failsafe consumption limit in watts ([LPC-021]): the guard plays LPC.
    #[must_use]
    pub fn consumption(mut self, watts: impl IntoScaled) -> Self {
        self.consumption = Some(watts.into_scaled().canonical());
        self
    }

    /// The failsafe production limit in watts, a magnitude ([LPP-021]): the guard plays LPP.
    #[must_use]
    pub fn production(mut self, watts: impl IntoScaled) -> Self {
        self.production = Some(watts.into_scaled().canonical());
        self
    }

    /// The failsafe limit of one direction, if it is served.
    pub fn limit(&self, direction: Direction) -> Option<ScaledNumber> {
        match direction {
            Direction::Consumption => self.consumption,
            Direction::Production => self.production,
        }
    }

    /// The Failsafe Duration Minimum, shared by both directions.
    pub fn duration_minimum(&self) -> Duration {
        self.duration_minimum
    }

    /// One direction's pair, if it is served.
    pub fn get(&self, direction: Direction) -> Option<Failsafe> {
        Some(Failsafe {
            limit: self.limit(direction)?,
            duration_minimum: self.duration_minimum,
        })
    }

    /// The directions these values serve, consumption first.
    pub fn directions(&self) -> impl Iterator<Item = Direction> + '_ {
        Direction::ALL
            .into_iter()
            .filter(|direction| self.limit(*direction).is_some())
    }

    /// Whether the values are ones a device can hold: at least one direction, each limit a
    /// finite number of watts at or above zero ([LPC/LPP-001]), and a duration of two to
    /// twenty-four hours ([LPC/LPP-022]).
    ///
    /// # Errors
    ///
    /// [`InvalidFailsafe`] naming the first value that is not.
    pub fn check(&self) -> Result<(), InvalidFailsafe> {
        if self.directions().next().is_none() {
            return Err(InvalidFailsafe::NoDirection);
        }
        for direction in Direction::ALL {
            if let Some(value) = self.limit(direction) {
                check_value(value).map_err(|_| InvalidFailsafe::Limit { direction, value })?;
            }
        }
        if !FAILSAFE_DURATION_RANGE.contains(&self.duration_minimum) {
            return Err(InvalidFailsafe::DurationMinimum(self.duration_minimum));
        }
        Ok(())
    }
}

impl fmt::Display for FailsafeValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for direction in self.directions() {
            if let Some(watts) = self.limit(direction) {
                write!(f, "{direction} {watts} W, ")?;
            }
        }
        write!(f, "for at least {}", Seconds(self.duration_minimum))
    }
}

/// Why failsafe values were refused: when an [`EnergyGuardActor`] was built, or by
/// [`EnergyGuardActor::require_failsafe`].
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidFailsafe {
    /// No direction has a failsafe limit, so the guard would serve nothing.
    #[error("failsafe values name no direction: state a consumption or a production limit")]
    NoDirection,
    /// A limit is not a finite number of watts at or above zero.
    #[error(
        "a failsafe {direction} limit is a finite number of watts at or above zero, not {value}"
    )]
    Limit {
        /// Whose limit.
        direction: Direction,
        /// What was stated.
        value: ScaledNumber,
    },
    /// The duration lies outside two to twenty-four hours.
    #[error("a failsafe duration minimum lies between 2 and 24 hours, not {}", Seconds(*.0))]
    DurationMinimum(Duration),
    /// The values name a direction this guard does not serve.
    #[error("this guard does not serve {0}: build it with failsafe values for {0}")]
    NotServed(Direction),
}

/// A peer, limit or override for a direction the guard does not serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("this guard does not serve {0}: build it with failsafe values for {0}")]
pub struct NotServed(pub Direction);

/// Why [`EnergyGuardActor::require`] refused a limit.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RequireError {
    /// The limit's watts are not a finite number at or above zero ([LPC/LPP-001]).
    #[error(transparent)]
    Invalid(#[from] InvalidLimit),
    /// The guard does not serve this direction.
    #[error(transparent)]
    NotServed(#[from] NotServed),
}

/// One of the two failsafe values, as a [`GuardEvent`] reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum FailsafeValue {
    /// The failsafe limit, in watts.
    Limit(ScaledNumber),
    /// The Failsafe Duration Minimum.
    DurationMinimum(Duration),
}

impl fmt::Display for FailsafeValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(watts) => write!(f, "failsafe limit {watts} W"),
            Self::DurationMinimum(duration) => {
                write!(f, "failsafe duration minimum {}", Seconds(*duration))
            }
        }
    }
}

/// When a write goes out: the limit's ([`EnergyGuardActor::next_limit_write`]) or a failsafe
/// value's ([`EnergyGuardActor::next_failsafe_write`]).
///
/// One vocabulary for all three, so one status line or test helper serves them. Each answer
/// is the decision the guard's own write path makes: a [`Due`](Self::Due) or
/// [`Held`](Self::Held) write leaves at that instant, given a
/// [`handle_timeout`](EnergyGuardActor::handle_timeout) at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NextWrite {
    /// Nothing is pending: the peer has acknowledged what is required, or nothing is.
    Idle,
    /// The peer is not commissioned yet — or not attached, with a requirement held for it.
    /// For a failsafe value: the configuration binding or that value's key is missing.
    NotReady,
    /// A failsafe value waits for a limit write to be acknowledged in this session
    /// (implementation guide §2.11: until then the peer may refuse any other data point).
    /// Ends by itself once the opening limit write is answered; never a limit's answer.
    AwaitingLimit,
    /// A write is in flight, this one or another to the same feature of the peer, and its
    /// answer comes first. A changed value does not wait longer than the peer's response
    /// time (ten seconds unless it announces another): the old write is then withdrawn.
    AwaitingAnswer,
    /// The write goes out at the next [`handle_timeout`](EnergyGuardActor::handle_timeout).
    Due,
    /// The write goes out at `until`, and not before.
    Held {
        /// The instant, on the scale of the `now` passed to the guard.
        until: Duration,
        /// What is holding it.
        by: Hold,
    },
    /// The peer refused this failsafe value ([`GuardEvent::FailsafeRefused`]). It is written
    /// again after the next acknowledged limit write, when a different value is stated, or
    /// after a reconnection. Never a limit's answer: a refused limit is
    /// [`Held`](Self::Held) by [`Hold::RefusalBackoff`].
    Refused,
}

/// When each failsafe value goes out ([`EnergyGuardActor::next_failsafe_write`]), named as
/// [`Failsafe`] names the values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NextFailsafeWrite {
    /// The failsafe limit.
    pub limit: NextWrite,
    /// The Failsafe Duration Minimum.
    pub duration_minimum: NextWrite,
}

/// What holds a wanted write back ([`NextWrite::Held`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Hold {
    /// The peer has not subscribed to the heartbeat yet, and a limit it cannot hear a
    /// heartbeat before is refused (§2.11). Ends after ten seconds regardless. The limit
    /// only.
    SubscriptionGrace,
    /// The peer refused the last write; each refusal adds a minute (§2.5). The limit only:
    /// a refused failsafe value is [`NextWrite::Refused`].
    RefusalBackoff,
    /// No more than one write every five minutes (§2.10), per data point: the limit and
    /// each failsafe value keep their own five minutes. [`EnergyGuardActor::expedite`]
    /// lifts it for a limit.
    RateLimit,
}

/// Whole seconds as `7200 s`, anything finer as [`Duration`]'s debug form.
struct Seconds(Duration);

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.subsec_nanos() == 0 {
            write!(f, "{} s", self.0.as_secs())
        } else {
            write!(f, "{:?}", self.0)
        }
    }
}

/// The next write of one data point, decided from state alone.
///
/// Every hold is an absolute instant, so no clock is needed to compute it, and the same
/// answer serves the write path, [`EnergyGuardActor::poll_timeout`] and
/// [`EnergyGuardActor::next_limit_write`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Schedule {
    Idle,
    NotReady,
    /// A failsafe value, waiting for this session's acknowledged limit (§2.11).
    AwaitingLimit,
    /// A write to the same feature is unanswered. With `until`, this one leaves then
    /// regardless: the peer's time to answer is over.
    AwaitingAnswer {
        until: Option<Duration>,
    },
    /// A failsafe value the peer refused, not written again until something changes.
    Refused,
    /// Wanted, and allowed from `at` (zero when nothing holds it).
    At {
        at: Duration,
        by: Option<Hold>,
    },
}

impl Schedule {
    /// The instant the write leaves, for a write that waits for nothing else. Only these
    /// enter [`EnergyGuardActor::poll_timeout`]: every other state ends with an event, not
    /// an instant, so none of them can leave a deadline that never advances.
    fn due_at(self) -> Option<Duration> {
        match self {
            Self::At { at, .. } => Some(at),
            Self::AwaitingAnswer { until } => until,
            _ => None,
        }
    }

    /// The public answer, as of `now`.
    fn answer(self, now: Duration) -> NextWrite {
        match self {
            Self::Idle => NextWrite::Idle,
            Self::NotReady => NextWrite::NotReady,
            Self::AwaitingLimit => NextWrite::AwaitingLimit,
            Self::AwaitingAnswer { until: Some(at) } if at <= now => NextWrite::Due,
            Self::AwaitingAnswer { .. } => NextWrite::AwaitingAnswer,
            Self::Refused => NextWrite::Refused,
            Self::At { at, by: Some(by) } if at > now => NextWrite::Held { until: at, by },
            Self::At { .. } => NextWrite::Due,
        }
    }
}

/// `schedule`, held back while the peer may still answer another write to the feature.
fn one_in_flight(schedule: Schedule, busy_until: Option<Duration>) -> Schedule {
    match (schedule, busy_until) {
        (Schedule::At { at, .. }, Some(until)) if at < until => {
            Schedule::AwaitingAnswer { until: Some(until) }
        }
        _ => schedule,
    }
}

/// What the grid requires of one device in one direction.
///
/// A limit's duration is anchored to an instant once it runs. Every later write carries what
/// is left of it, and when it is over the requirement is a release ([LPC/LPP-004],
/// [LPC/LPP-007]).
#[derive(Clone, Copy, Debug)]
struct Requirement {
    limit: LimitWrite,
    ends_at: Option<Duration>,
}

impl Requirement {
    /// `None` is a release.
    fn new(limit: Option<LimitWrite>) -> Self {
        Self {
            limit: limit.map_or_else(LimitWrite::deactivated, normalise),
            ends_at: None,
        }
    }

    /// Starts a duration that is not running yet.
    fn running_from(mut self, start: Duration) -> Self {
        if self.ends_at.is_none() && self.limit.is_active {
            self.ends_at = self.limit.duration.map(|d| start.saturating_add(d));
        }
        self
    }

    /// The limit to write at `now`.
    fn at(&self, now: Duration) -> LimitWrite {
        match self.ends_at {
            None => self.limit,
            Some(end) if end <= now => LimitWrite::deactivated(),
            Some(end) => {
                let left = end - now;
                // Whole seconds, rounded up: nothing is gained by a peer parsing nanoseconds.
                let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
                LimitWrite {
                    duration: Some(Duration::from_secs(seconds)),
                    ..self.limit
                }
            }
        }
    }

    /// How far a peer's countdown may be off: whole-second reports, latency, two clocks.
    fn slack(&self) -> Duration {
        Duration::from_secs(2) + self.limit.duration.unwrap_or_default() / 1_000
    }

    /// Whether a peer that reports `reported` holds what is required.
    fn is_met_by(&self, reported: &LimitWrite, now: Duration) -> bool {
        let wanted = self.at(now);
        if !wanted.is_active || !reported.is_active {
            return wanted.is_active == reported.is_active;
        }
        wanted.value == reported.value
            && match (self.ends_at, wanted.duration, reported.duration) {
                (_, None, None) => true,
                // A peer may count down or repeat what it was sent.
                (Some(_), Some(left), Some(reported)) => {
                    Some(reported) <= self.limit.duration
                        && reported.saturating_add(self.slack()) >= left
                }
                _ => false,
            }
    }
}

/// A limit write waiting for its answer.
#[derive(Clone, Copy, Debug)]
struct Sent {
    request: MsgCounter,
    limit: LimitWrite,
    at: Duration,
    /// When the peer's time to answer is over.
    answer_by: Duration,
    /// The requirement changed since.
    superseded: bool,
}

/// One of the two bindings a limitation needs.
#[derive(Clone, Debug)]
struct Binding {
    feature: FeatureAddress,
    bound: bool,
    pending: Option<MsgCounter>,
    refusals: u32,
    retry_at: Option<Duration>,
}

impl Binding {
    fn new(feature: FeatureAddress) -> Self {
        Self {
            feature,
            bound: false,
            pending: None,
            refusals: 0,
            retry_at: None,
        }
    }

    fn request(&mut self, engine: &mut Engine, client: &FeatureAddress, now: Duration) {
        self.pending = Some(engine.request_binding(client, &self.feature, now));
        self.retry_at = None;
    }

    /// Not granted: ask again, a minute later than last time.
    fn failed(&mut self, now: Duration) -> Duration {
        self.pending = None;
        let at = back_off(&mut self.refusals, now);
        self.retry_at = Some(at);
        at
    }
}

/// Counts a refusal, and says when to try again: a minute later each time (§2.5).
fn back_off(refusals: &mut u32, now: Duration) -> Duration {
    *refusals = refusals.saturating_add(1);
    now + RETRY_BACKOFF_STEP.saturating_mul(*refusals)
}

/// Where one failsafe value stands with a peer, for the current session.
#[derive(Clone, Debug, Default)]
struct Slot<T> {
    /// What the peer acknowledged or, since this session's first write, reported.
    held: Option<T>,
    /// The write in flight.
    outstanding: Option<(MsgCounter, T)>,
    /// When the peer's time to answer it is over.
    answer_by: Duration,
    /// The value the peer last refused; not written again until the stated value changes.
    refused: Option<T>,
    /// When this value was last written, for §2.10.
    last_write: Option<Duration>,
    /// The last write went unanswered; its retry is exempt from §2.10.
    retry: bool,
}

impl<T: Copy + PartialEq> Slot<T> {
    /// The next write of `stated`. `commissioned`: the configuration binding and this
    /// value's key are in place. `limit_acknowledged`: §2.11's sequence has completed in
    /// this session.
    fn schedule(
        &self,
        stated: Option<T>,
        commissioned: bool,
        limit_acknowledged: bool,
    ) -> Schedule {
        let Some(stated) = stated else {
            return Schedule::Idle;
        };
        if let Some((_, sent)) = self.outstanding {
            return Schedule::AwaitingAnswer {
                until: (sent != stated).then_some(self.answer_by),
            };
        }
        if self.held == Some(stated) {
            return Schedule::Idle;
        }
        if self.refused == Some(stated) {
            return Schedule::Refused;
        }
        if !commissioned {
            return Schedule::NotReady;
        }
        if !limit_acknowledged {
            return Schedule::AwaitingLimit;
        }
        match self.last_write {
            Some(last) if !self.retry => Schedule::At {
                at: last + MIN_WRITE_INTERVAL,
                by: Some(Hold::RateLimit),
            },
            _ => Schedule::At {
                at: Duration::ZERO,
                by: None,
            },
        }
    }

    fn is_request(&self, request: MsgCounter) -> bool {
        self.outstanding.is_some_and(|(c, _)| c == request)
    }

    fn sent(&mut self, request: MsgCounter, value: T, now: Duration, answer_by: Duration) {
        self.outstanding = Some((request, value));
        self.answer_by = answer_by;
        self.last_write = Some(now);
        self.retry = false;
    }

    /// The write `request` went unanswered: let it go and retry. Whether it was this one.
    fn silent(&mut self, request: MsgCounter) -> bool {
        if !self.is_request(request) {
            return false;
        }
        self.outstanding = None;
        self.retry = true;
        true
    }

    /// The peer answered; returns the value it answered about.
    fn answered(&mut self, accepted: bool) -> Option<T> {
        let (_, value) = self.outstanding.take()?;
        if accepted {
            self.held = Some(value);
            self.refused = None;
        } else {
            self.refused = Some(value);
        }
        Some(value)
    }

    /// A report from the peer. Before this session's first write it is ignored, so every
    /// session writes the stated values once; while a write is in flight its answer decides.
    fn observe(&mut self, reported: T) {
        if self.last_write.is_some() && self.outstanding.is_none() {
            self.held = Some(reported);
        }
    }
}

/// One Controllable System, and where the guard has got to with it.
#[derive(Clone, Debug)]
struct Tracked {
    peer: ControllableSystemPeer,
    /// Whether this entry writes the Failsafe Duration Minimum.
    ///
    /// LPC and LPP share the key ([LPP-TS-041]). Where both directions of one device use the
    /// same `DeviceConfiguration` feature, consumption writes it and production reads it, so
    /// the key gets one write per session rather than two.
    owns_duration: bool,
    /// `LoadControl`, then `DeviceConfiguration`.
    bindings: [Binding; 2],
    /// Whether [`GuardEvent::Ready`] has been reported for this attach.
    ready_reported: bool,
    /// The identifiers this peer chose for the limit and the two failsafe keys.
    ///
    /// Empty until the description reads come back. Nothing may be written before the
    /// limit is in here: the numbers are the peer's, not this crate's.
    ids: PeerIds,
    /// Require fresh observations of each list after attach before using the
    /// engine's merged snapshots, which may already contain a prior session.
    saw_limit_descriptions: bool,
    saw_current_limits: bool,
    limit_error: Option<LimitResolutionError>,
    /// The limit the grid situation requires of this peer.
    required: Requirement,
    /// Whether the application stated it, rather than nothing.
    stated: bool,
    /// Whether the peer is known to hold what is required. Never before this session's first
    /// answer, so every session owes an opening write (§2.11); not after silence, because the
    /// peer may or may not have applied what it did not answer.
    settled: bool,
    sent: Option<Sent>,
    /// The limit this peer acknowledged or reported.
    applied: Option<LimitWrite>,
    /// When the last write went out, for §2.10. The opening write does not count: a
    /// requirement that follows it must not wait five minutes behind a deactivation.
    last_write: Option<Duration>,
    /// The next write is exempt from §2.10: it follows a refusal or silence ("except for
    /// retries due to errors or timing problems"), or the application called it urgent.
    unspaced: bool,
    /// When to try again after a refusal, and how many refusals there have been.
    retry_at: Option<Duration>,
    refusals: u32,
    monitor: HeartbeatMonitor,
    /// The description reads still outstanding, by counter.
    ///
    /// These gate every write — without the peer's `limitId` and `keyId`s there is no
    /// address to write to — so an unanswered one is an installation that never starts.
    /// Tracked so a give-up can be told from a read still in flight.
    pending_reads: Vec<(MsgCounter, Function)>,
    /// When the subscription grace period started: the last binding granted, because a
    /// Controllable System looks for the heartbeat of the guard that holds both (§3.8).
    grace_from: Duration,
    /// Whether the peer has subscribed to this guard's heartbeat (scenario 3).
    watches_heartbeat: bool,
    /// What scenario 4 reported, once the read comes back.
    nominal_max: Option<NominalMax>,
    /// When this peer was last sent a heartbeat it could actually have received.
    ///
    /// Not the same as "when did this guard last beat". A heartbeat is a notification to
    /// *subscribers*, so one emitted before this peer subscribed reached it no more than
    /// if it had never been sent — and implementation guide §2.11 is about what the
    /// Controllable System *received* in the sixty seconds before the write, not about
    /// what the Energy Guard sent. Tracking it per peer is what stops the guard writing a
    /// limit that the peer must then refuse for want of a heartbeat it never got.
    beat_seen_at: Option<Duration>,
    /// Whether a limit write has been acknowledged in this session.
    ///
    /// §2.11: in `init` or the failsafe state a Controllable System evaluates a write to any
    /// other data point only after the heartbeat-then-limit sequence, and the acknowledgement
    /// is the only observable sign that the limit was evaluated. The failsafe values wait for
    /// it.
    limit_acknowledged: bool,
    /// The failsafe values this peer falls back to: the guard's, or the device's override.
    failsafe: Failsafe,
    failsafe_limit: Slot<ScaledNumber>,
    failsafe_duration: Slot<Duration>,
    /// Whether the last complete key description lacked a failsafe key, as reported.
    failsafe_keys_missing: bool,
    /// Whether a failsafe value can be written: always to a peer that takes a partial write,
    /// and otherwise once its complete list is known, because the write has to repeat it.
    failsafe_writable: bool,
}

impl Tracked {
    fn new(peer: ControllableSystemPeer, failsafe: Failsafe, now: Duration) -> Self {
        // A peer that publishes a heartbeat is watched from the moment it is attached,
        // not from its first beat: a household that goes silent before it ever beats is
        // a communication fault too, and the box has to log it (FNN Hinweis §5.2).
        let mut monitor = HeartbeatMonitor::new();
        if peer.device_diagnosis.is_some() {
            monitor.observe(now);
        }
        let bindings = [&peer.load_control, &peer.device_configuration]
            .map(|feature| Binding::new(feature.clone()));
        Self {
            peer,
            owns_duration: true,
            bindings,
            ready_reported: false,
            ids: PeerIds::new(),
            saw_limit_descriptions: false,
            saw_current_limits: false,
            limit_error: None,
            required: Requirement::new(None),
            stated: false,
            settled: false,
            sent: None,
            applied: None,
            last_write: None,
            unspaced: false,
            retry_at: None,
            refusals: 0,
            monitor,
            pending_reads: Vec::new(),
            grace_from: now,
            watches_heartbeat: false,
            nominal_max: None,
            beat_seen_at: None,
            limit_acknowledged: false,
            failsafe,
            failsafe_limit: Slot::default(),
            failsafe_duration: Slot::default(),
            failsafe_keys_missing: false,
            failsafe_writable: true,
        }
    }

    /// Whether everything a limit write needs is in place.
    ///
    /// Both bindings, and the peer's own `limitId`. The identifier belongs here rather
    /// than beside the write because a guard that is "ready" without one is ready to
    /// address nothing: the alternative to waiting is writing to whatever the peer keeps
    /// under a number this crate chose for itself.
    fn is_ready(&self) -> bool {
        self.bindings.iter().all(|b| b.bound) && self.ids.can_write_limit()
    }

    /// The next limit write: the one decision the write path, `poll_timeout` and
    /// `next_limit_write` all read.
    fn limit_schedule(&self) -> Schedule {
        if !self.is_ready() {
            // A missing binding is unblocked by the binding arriving, and a write in flight
            // by its answer — events, not instants — so neither reports a deadline that
            // could never be reached again.
            return Schedule::NotReady;
        }
        if let Some(sent) = self.sent {
            return Schedule::AwaitingAnswer {
                until: sent.superseded.then_some(sent.answer_by),
            };
        }
        if self.settled {
            return Schedule::Idle;
        }
        let holds = [
            // §2.11: a limit only counts if the peer heard a heartbeat first, and it can
            // only hear one once it is subscribed.
            (!self.watches_heartbeat).then(|| {
                (
                    self.grace_from + SUBSCRIPTION_GRACE,
                    Hold::SubscriptionGrace,
                )
            }),
            // §2.5: a refusal holds the retry back.
            self.retry_at.map(|at| (at, Hold::RefusalBackoff)),
            // §2.10: no more than one write every five minutes, retries excepted.
            self.last_write
                .filter(|_| !self.unspaced)
                .map(|last| (last + MIN_WRITE_INTERVAL, Hold::RateLimit)),
        ];
        let (mut at, mut by) = (Duration::ZERO, None);
        for (instant, hold) in holds.into_iter().flatten() {
            if instant > at {
                (at, by) = (instant, Some(hold));
            }
        }
        Schedule::At { at, by }
    }

    /// The next write of each failsafe value, limit first.
    fn failsafe_schedules(&self) -> [Schedule; 2] {
        let bound = self.bindings[1].bound && self.failsafe_writable;
        [
            self.failsafe_limit.schedule(
                Some(self.failsafe.limit),
                bound && self.ids.failsafe_limit.is_some(),
                self.limit_acknowledged,
            ),
            self.failsafe_duration.schedule(
                self.owns_duration.then_some(self.failsafe.duration_minimum),
                bound && self.ids.failsafe_duration.is_some(),
                self.limit_acknowledged,
            ),
        ]
    }

    fn direction(&self) -> Direction {
        self.peer.direction
    }

    /// Records what the grid now requires, and schedules the write.
    fn require(&mut self, limit: Option<LimitWrite>, now: Duration) {
        let required = Requirement::new(limit);
        self.stated = true;
        // The same limit again changes nothing, least of all when it is retried. A duration
        // that is already running starts afresh.
        if required.limit == self.required.limit && self.required.ends_at.is_none() {
            return;
        }
        self.required = required;
        self.retry_at = None;
        self.refusals = 0;
        if let Some(sent) = &mut self.sent {
            sent.superseded = true;
        }
        self.settle(
            self.applied
                .is_some_and(|applied| required.is_met_by(&applied, now)),
        );
    }

    /// Decides whether the peer holds what is required, given that it `met` it by its last
    /// answer or report.
    fn settle(&mut self, met: bool) {
        self.settled = met && self.sent.is_none() && self.limit_acknowledged;
        self.unspaced &= !self.settled;
    }

    /// Lets a duration that ran out end the requirement. The peer deactivates the limit
    /// itself ([LPC/LPP-007]), so nothing is written unless it reports otherwise.
    fn end_if_over(&mut self, now: Duration) {
        if self.required.ends_at.is_none_or(|end| end > now) {
            return;
        }
        self.required = Requirement::new(None);
        self.retry_at = None;
        self.refusals = 0;
        if let Some(sent) = &mut self.sent {
            sent.superseded = true;
        }
        if self.settled {
            self.applied = Some(LimitWrite::deactivated());
        } else {
            self.settle(self.applied.is_some_and(|applied| !applied.is_active));
        }
    }

    fn is(&self, device: &AddressDevice, direction: Direction) -> bool {
        &self.peer.device == device && self.peer.direction == direction
    }

    /// A complete list arrived. A notification can satisfy a read before its reply: stop
    /// asking.
    fn read_answered(&mut self, engine: &mut Engine, function: &Function) {
        if let Some(index) = self.pending_reads.iter().position(|(_, f)| f == function) {
            let (request, _) = self.pending_reads.swap_remove(index);
            engine.cancel_request(request);
        }
    }

    /// Forgets the failsafe exchange: a new session writes the stated values again.
    fn restart_failsafe(&mut self, engine: &mut Engine) {
        for request in [
            self.failsafe_limit.outstanding.map(|(c, _)| c),
            self.failsafe_duration.outstanding.map(|(c, _)| c),
        ]
        .into_iter()
        .flatten()
        {
            engine.cancel_request(request);
        }
        self.limit_acknowledged = false;
        self.failsafe_limit = Slot::default();
        self.failsafe_duration = Slot::default();
    }
}

/// The Energy Guard actor of Limitation of Power Consumption or Production.
#[derive(Debug)]
pub struct EnergyGuardActor {
    /// The failsafe values of every device without an override; the directions served.
    failsafe: FailsafeValues,
    client: FeatureAddress,
    diagnosis: FeatureAddress,
    heartbeat: HeartbeatProducer,

    peers: Vec<Tracked>,
    /// What the grid requires of every device in a direction, consumption first: the last
    /// [`require_all`](EnergyGuardActor::require_all).
    standing: [Option<Requirement>; 2],
    /// What the grid requires of a device that is not attached: one never seen, or one that
    /// is away. A requirement is a fact about the installation, not about a connection.
    held: Vec<(AddressDevice, Direction, Requirement)>,
    /// Failsafe values stated for one device, in place of the guard's, until
    /// [`detach`](EnergyGuardActor::detach).
    overrides: Vec<(AddressDevice, FailsafeValues)>,
    audit: AuditLog,
    /// The latest `now` passed in: a write already due is due *now*, and
    /// [`poll_timeout`](EnergyGuardActor::poll_timeout) never reports an earlier instant.
    clock: Duration,
}

impl EnergyGuardActor {
    /// A control box writing from `client` and beating from `diagnosis`, serving the
    /// directions `failsafe` names.
    ///
    /// The device has to announce the Energy Guard of each direction served
    /// ([`lpc::ENERGY_GUARD`](crate::usecases::lpc::ENERGY_GUARD),
    /// [`lpp::ENERGY_GUARD`](crate::usecases::lpp::ENERGY_GUARD)); one heartbeat serves both.
    ///
    /// ```
    /// use core::time::Duration;
    /// use eebus::model::{DeviceType, EntityType};
    /// use eebus::spine::{Engine, LocalDevice, LocalEntity};
    /// use eebus::usecases::limitation::{self, EnergyGuardActor, FailsafeValues};
    /// use eebus::usecases::{lpc, lpp};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut device = LocalDevice::new("i:46925", "ControlBox-1", DeviceType::ElectricitySupplySystem)?;
    /// device.add_entity(
    ///     LocalEntity::new([1], EntityType::GridGuard)
    ///         .with_feature(limitation::client_feature(1))
    ///         .with_feature(limitation::device_diagnosis_feature(2)),
    /// )?;
    /// let (client, diagnosis) = (device.address_of(&[1], 1), device.address_of(&[1], 2));
    /// let mut engine = Engine::new(device);
    /// engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);
    /// engine.add_use_case([1], 1, &lpp::ENERGY_GUARD);
    ///
    /// let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600))
    ///     .consumption(4_200)
    ///     .production(0);
    /// let guard = EnergyGuardActor::new(client, diagnosis, failsafe, Duration::ZERO)?;
    /// assert!(guard.serves(lpc::DIRECTION) && guard.serves(lpp::DIRECTION));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`InvalidFailsafe`] when the values name no direction, a limit is not a finite
    /// number of watts at or above zero, or the duration lies outside two to twenty-four
    /// hours.
    pub fn new(
        client: FeatureAddress,
        diagnosis: FeatureAddress,
        failsafe: FailsafeValues,
        now: Duration,
    ) -> Result<Self, InvalidFailsafe> {
        failsafe.check()?;
        Ok(Self {
            failsafe,
            client,
            diagnosis,
            // §2.11: a Controllable System evaluates a limit only after a heartbeat, so
            // the first one goes out immediately rather than a minute from now.
            heartbeat: HeartbeatProducer::new(now).due_at(now),
            peers: Vec::new(),
            standing: [None; 2],
            held: Vec::new(),
            overrides: Vec::new(),
            audit: AuditLog::new(),
            clock: now,
        })
    }

    /// Whether this guard plays the Energy Guard of `direction`.
    pub fn serves(&self, direction: Direction) -> bool {
        self.failsafe.limit(direction).is_some()
    }

    /// The directions this guard serves, consumption first.
    pub fn directions(&self) -> impl Iterator<Item = Direction> + '_ {
        self.failsafe.directions()
    }

    /// The failsafe values of every device without an override.
    pub fn failsafe(&self) -> &FailsafeValues {
        &self.failsafe
    }

    /// The record of every limit this guard wrote and how it was answered.
    ///
    /// The LPC implementation guide §4.1.5 has an Energy Guard report exactly this to the
    /// grid operator's backend, where the success or failure of each write is kept for
    /// later evaluation. It fills itself; draining it is the application's business.
    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }

    /// The record, for draining it into storage.
    pub fn audit_mut(&mut self) -> &mut AuditLog {
        &mut self.audit
    }

    /// Replaces the record, for a guard that keeps more or less history.
    #[must_use]
    pub fn with_audit_log(mut self, audit: AuditLog) -> Self {
        self.audit = audit;
        self
    }

    /// The peers this guard is controlling.
    pub fn peers(&self) -> impl Iterator<Item = &ControllableSystemPeer> {
        self.peers.iter().map(|t| &t.peer)
    }

    /// Whether a peer's pre-scenario communication has finished for one direction: both
    /// bindings held and the peer's own `limitId` known.
    pub fn is_ready(&self, device: &AddressDevice, direction: Direction) -> bool {
        self.tracked(device, direction)
            .is_some_and(Tracked::is_ready)
    }

    /// The limit a peer has acknowledged in one direction, as far as this guard knows.
    pub fn applied_limit(
        &self,
        device: &AddressDevice,
        direction: Direction,
    ) -> Option<LimitWrite> {
        self.tracked(device, direction)?.applied
    }

    /// Starts controlling a Controllable System.
    ///
    /// Sends the binding requests the use case needs — `LoadControl` for the limit,
    /// `DeviceConfiguration` for the failsafe values — subscribes to every server feature
    /// the four scenarios touch, and reads the active limit descriptions, current limits
    /// and failsafe key descriptions. Calling it again restarts commissioning while
    /// retaining the required limit.
    ///
    /// The description reads are not optional and not an optimisation. `limitId` and the
    /// failsafe `keyId`s are the peer's own (LPC/LPP Tables 22 and 24 spell them
    /// `<l1#(1..1)>`, `<k1#(1..1)>`, `<k2#(1..1)>`), so until they come back this guard
    /// has no address to write to — see [`PeerIds`](super::PeerIds).
    ///
    /// The guard attaches a peer itself when its discovery announces a direction the guard
    /// serves; this is for a peer whose addresses are known some other way.
    ///
    /// # Errors
    ///
    /// [`NotServed`] for a peer in a direction this guard does not serve; nothing changes.
    pub fn attach(
        &mut self,
        engine: &mut Engine,
        peer: ControllableSystemPeer,
        now: Duration,
    ) -> Result<(), NotServed> {
        let direction = peer.direction;
        if !self.serves(direction) {
            return Err(NotServed(direction));
        }
        self.clock = self.clock.max(now);
        let device = peer.device.clone();
        self.suspend(engine, &device, direction);

        let failsafe = self.failsafe_for(&device, direction);
        let mut tracked = Tracked::new(peer, failsafe, now);
        if let Some(required) = self
            .take_held(&device, direction)
            .or(self.standing[direction as usize])
        {
            tracked.required = required;
            tracked.stated = true;
        }
        for binding in &mut tracked.bindings {
            binding.request(engine, &self.client, now);
        }
        tracked.failsafe_writable = accepts_partial_write(
            engine,
            &tracked.peer.device_configuration,
            &Function::DeviceConfigurationKeyValueListData,
        );
        let failsafe_values = (!tracked.failsafe_writable).then(|| {
            (
                tracked.peer.device_configuration.clone(),
                Function::DeviceConfigurationKeyValueListData,
            )
        });
        // How this peer numbers its data. Reads, not writes, so they need no binding and
        // go out with the binding requests rather than behind them. Their counters are
        // kept: nothing is written until they come back, so an unanswered one has to be
        // something the application is told about rather than a silence.
        for (feature, function) in [
            (
                tracked.peer.load_control.clone(),
                Function::LoadControlLimitDescriptionListData,
            ),
            (
                tracked.peer.load_control.clone(),
                Function::LoadControlLimitListData,
            ),
            (
                tracked.peer.device_configuration.clone(),
                Function::DeviceConfigurationKeyValueDescriptionListData,
            ),
        ]
        .into_iter()
        .chain(failsafe_values)
        {
            let counter = engine.read(&feature, &self.client, function.clone(), now);
            tracked.pending_reads.push((counter, function));
        }
        // Every server feature this guard reads, which is what §3.4.n.1 asks for in each
        // of the four scenarios: "Actors SHALL create a subscription for each server
        // Feature that is relevant for the corresponding Actor within this Scenario".
        // The list is `lpc::ENERGY_GUARD.features_needing_subscription()` resolved
        // against the addresses this peer announced, and `tests/use_case_delivery.rs`
        // holds the two together.
        //
        // None of the four is a formality:
        //
        // * `LoadControl` — a Controllable System that leaves the limited state on its
        //   own notifies the change, and a guard that missed it thinks it is still
        //   limiting something.
        // * `DeviceConfiguration` — the failsafe values are writable at the appliance
        //   too ([LPC-024]), so the pair this guard wrote is not necessarily the pair in
        //   force an hour later.
        // * `DeviceDiagnosis` — scenario 3, the peer's own heartbeat.
        // * `ElectricalConnection` — the nameplate does not change, but the *contractual*
        //   maximum in the same list does: it is what a §14a agreement sets, and it is
        //   changed by the grid operator rather than by this guard.
        for feature in [
            Some(tracked.peer.load_control.clone()),
            Some(tracked.peer.device_configuration.clone()),
            tracked.peer.device_diagnosis.clone(),
            tracked.peer.electrical_connection.clone(),
        ]
        .into_iter()
        .flatten()
        {
            engine.request_subscription(&self.client, &feature, now);
        }
        // Scenario 4's initial read. The reply is what [`GuardEvent::ConstraintsLearned`]
        // reports; the subscription above is what keeps it true afterwards.
        if let Some(electrical) = tracked.peer.electrical_connection.clone() {
            engine.read(
                &electrical,
                &self.client,
                Function::ElectricalConnectionCharacteristicListData,
                now,
            );
        }
        self.peers.push(tracked);
        self.assign_duration_owners();
        Ok(())
    }

    /// The failsafe values one device in one direction falls back to: its override's
    /// limit, else the guard's, and its override's duration, else the guard's — one
    /// duration per device, because the key is one key ([LPP-TS-041]).
    fn failsafe_for(&self, device: &AddressDevice, direction: Direction) -> Failsafe {
        let custom = self
            .overrides
            .iter()
            .find(|(d, _)| d == device)
            .map(|(_, values)| values);
        Failsafe {
            limit: custom
                .and_then(|values| values.limit(direction))
                .or_else(|| self.failsafe.limit(direction))
                .unwrap_or_else(|| ScaledNumber::whole(0)),
            duration_minimum: custom.unwrap_or(&self.failsafe).duration_minimum(),
        }
    }

    /// Decides which entry writes the shared duration key of each device (see
    /// `Tracked::owns_duration`). An entry that gains or loses the key starts its duration
    /// exchange afresh.
    fn assign_duration_owners(&mut self) {
        for index in 0..self.peers.len() {
            let tracked = &self.peers[index];
            let owns = tracked.direction() == Direction::Consumption
                || !self.peers.iter().any(|other| {
                    other.peer.device == tracked.peer.device
                        && other.direction() == Direction::Consumption
                        && other.peer.device_configuration == tracked.peer.device_configuration
                });
            let tracked = &mut self.peers[index];
            if tracked.owns_duration != owns {
                tracked.owns_duration = owns;
                tracked.failsafe_duration = Slot::default();
            }
        }
    }

    /// The entry that writes the duration key for this one.
    fn duration_owner<'a>(&'a self, tracked: &'a Tracked) -> Option<&'a Tracked> {
        if tracked.owns_duration {
            return Some(tracked);
        }
        self.peers.iter().find(|other| {
            other.owns_duration
                && other.peer.device == tracked.peer.device
                && other.peer.device_configuration == tracked.peer.device_configuration
        })
    }

    /// Until when a write to `feature` may still be answered.
    ///
    /// The guard keeps one write in flight per feature of the peer. A device that plays
    /// both directions on one entity serves both limits from one `LoadControl` and every
    /// failsafe value from one `DeviceConfiguration`, and a write it has to approve per use
    /// case can be lost if another one arrives before it is answered: `spine-go` before
    /// the fix in its PR #115, which upstream `eebus-go` 0.8 ships, times the first one out.
    /// The second write waits one round trip instead.
    ///
    /// Not longer than the peer's time to answer: a write it let pass blocks nothing.
    fn feature_busy_until(&self, feature: &FeatureAddress) -> Option<Duration> {
        self.peers
            .iter()
            .flat_map(|t| {
                let limit = t.sent.map(|s| s.answer_by);
                let failsafe = [
                    t.failsafe_limit
                        .outstanding
                        .map(|_| t.failsafe_limit.answer_by),
                    t.failsafe_duration
                        .outstanding
                        .map(|_| t.failsafe_duration.answer_by),
                ];
                [
                    limit.filter(|_| &t.peer.load_control == feature),
                    failsafe
                        .into_iter()
                        .flatten()
                        .max()
                        .filter(|_| &t.peer.device_configuration == feature),
                ]
            })
            .flatten()
            .max()
    }

    /// [`Tracked::limit_schedule`], one write in flight per feature.
    fn limit_schedule(&self, tracked: &Tracked) -> Schedule {
        one_in_flight(
            tracked.limit_schedule(),
            self.feature_busy_until(&tracked.peer.load_control),
        )
    }

    /// [`Tracked::failsafe_schedules`], one write in flight per feature.
    fn failsafe_schedules(&self, tracked: &Tracked) -> [Schedule; 2] {
        let busy = self.feature_busy_until(&tracked.peer.device_configuration);
        tracked
            .failsafe_schedules()
            .map(|schedule| one_in_flight(schedule, busy))
    }

    /// Sends whatever has become due: after an answer, the next write to its feature.
    fn write_due(&mut self, engine: &mut Engine, now: Duration) {
        for index in 0..self.peers.len() {
            self.write_limit_if_due(engine, index, now);
            self.write_failsafe_if_due(engine, index, now);
        }
    }

    /// The identifiers a peer chose for the data this guard addresses.
    ///
    /// Filled from the description reads [`attach`](Self::attach) sends. Worth showing in
    /// a commissioning log: a peer whose `limit` is [`None`] is one no limit will be
    /// written to, and the reason is not otherwise visible on the wire.
    pub fn peer_ids(&self, device: &AddressDevice, direction: Direction) -> Option<PeerIds> {
        Some(self.tracked(device, direction)?.ids)
    }

    /// What a peer reported as its nominal maximum in scenario 4, once it has.
    ///
    /// [`None`] means the peer has not answered yet, or does not implement scenario 4 —
    /// which it need not, the specification marking it `R` for a Controllable System.
    pub fn nominal_max(&self, device: &AddressDevice, direction: Direction) -> Option<NominalMax> {
        self.tracked(device, direction)?.nominal_max
    }

    /// Stops controlling the device in every direction and forgets the grid's requirements
    /// for it: the limits and its failsafe override. What
    /// [`require_all`](Self::require_all) stated still applies if the device comes back. A
    /// transport disconnect instead suspends the peer until fresh commissioning, and keeps
    /// everything.
    pub fn detach(&mut self, engine: &mut Engine, device: &AddressDevice) {
        for direction in Direction::ALL {
            self.suspend(engine, device, direction);
        }
        self.held.retain(|(d, _, _)| d != device);
        self.overrides.retain(|(d, _)| d != device);
    }

    // Keep the grid's instruction while discovery or a reconnection replaces a target.
    fn suspend(&mut self, engine: &mut Engine, device: &AddressDevice, direction: Direction) {
        let Some(index) = self.peers.iter().position(|t| t.is(device, direction)) else {
            return;
        };
        self.abandon_write(engine, index, "the connection ended before an answer");
        let mut tracked = self.peers.remove(index);
        tracked.restart_failsafe(engine);
        for request in tracked
            .bindings
            .iter()
            .filter_map(|b| b.pending)
            .chain(tracked.pending_reads.iter().map(|(request, _)| *request))
        {
            engine.cancel_request(request);
        }
        if tracked.stated {
            let required = tracked.required.running_from(self.clock);
            self.held.push((device.clone(), direction, required));
        }
        self.assign_duration_owners();
    }

    /// Lets go of a limit write that got no answer, and records that.
    ///
    /// Whether the peer applied it is unknown, so nothing it was known to hold still counts,
    /// and a duration may be running.
    fn abandon_write(&mut self, engine: &mut Engine, index: usize, basis: &str) {
        let tracked = &mut self.peers[index];
        let Some(sent) = tracked.sent.take() else {
            return;
        };
        engine.cancel_request(sent.request);
        if !sent.superseded {
            tracked.required = tracked.required.running_from(sent.at);
        }
        tracked.applied = None;
        tracked.settled = false;
        tracked.unspaced = true;
        self.record(index, sent, LimitAnswer::Unanswered, Some(basis.into()));
    }

    /// Files what became of a limit write (§4.1.5). Every write ends here, once.
    fn record(
        &mut self,
        index: usize,
        sent: Sent,
        answer: LimitAnswer,
        basis: Option<alloc::string::String>,
    ) {
        let peer = &self.peers[index].peer;
        let mut record =
            LimitRecord::new(self.clock, peer.direction, sent.request, sent.limit, answer)
                .with_peer(peer.device.clone());
        record.basis = basis;
        self.audit.record(record);
    }

    fn take_held(&mut self, device: &AddressDevice, direction: Direction) -> Option<Requirement> {
        let index = self
            .held
            .iter()
            .position(|(d, dir, _)| d == device && *dir == direction)?;
        Some(self.held.remove(index).2)
    }

    /// Sets the limit the grid situation requires of a peer in one direction.
    ///
    /// Nothing is sent from here: the write is scheduled, and
    /// [`poll_timeout`](Self::poll_timeout) reports it at once, so the next
    /// [`handle_timeout`](Self::handle_timeout) sends the heartbeat §2.11 requires and the
    /// limit behind it. [`next_limit_write`](Self::next_limit_write) says when it goes out,
    /// and what holds it.
    ///
    /// [`None`] releases the limit with an explicit deactivation; per §2.13, pass it only
    /// when the grid permits unlimited operation. A requirement for a device that is not
    /// attached is held and applied when it attaches.
    ///
    /// A duration runs from the first write to the device, or from now for a device that is
    /// not attached. A write repeated later, after a refusal or a reconnection, carries
    /// what is left, and once the duration is over nothing is required any more. Stating the
    /// limit again while its duration runs starts the duration afresh; stating an open-ended
    /// limit again changes nothing.
    ///
    /// # Errors
    ///
    /// [`RequireError::Invalid`] when the limit's watts are not a finite number at or above
    /// zero ([LPC/LPP-001]), [`RequireError::NotServed`] for a direction this guard does not
    /// serve. Nothing is scheduled and the previous requirement stands.
    pub fn require(
        &mut self,
        device: &AddressDevice,
        direction: Direction,
        limit: Option<LimitWrite>,
    ) -> Result<(), RequireError> {
        self.check_requirement(direction, limit.as_ref())?;
        if let Some(tracked) = self.peers.iter_mut().find(|t| t.is(device, direction)) {
            tracked.require(limit, self.clock);
            return Ok(());
        }
        let _ = self.take_held(device, direction);
        let required = Requirement::new(limit).running_from(self.clock);
        self.held.push((device.clone(), direction, required));
        Ok(())
    }

    /// States what the grid requires of every device in one direction: those attached, those
    /// that are away, and those that appear later.
    ///
    /// Call it once per direction before the first connection, with [`None`] when the grid
    /// permits unlimited operation, and again whenever the situation changes. It replaces
    /// what [`require`](Self::require) stated for single devices; a later
    /// [`require`](Self::require) is the exception for one device. A duration runs from now
    /// for a device that is not attached.
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use eebus::model::FeatureAddress;
    /// use eebus::usecases::limitation::{Direction, EnergyGuardActor, FailsafeValues, LimitWrite};
    ///
    /// # fn build(client: FeatureAddress, diagnosis: FeatureAddress, now: Duration)
    /// #     -> Result<EnergyGuardActor, Box<dyn std::error::Error>> {
    /// let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600)).consumption(4_200);
    /// let mut guard = EnergyGuardActor::new(client, diagnosis, failsafe, now)?;
    /// // The limit in force when the box restarted, from the application's own storage.
    /// guard.require_all(Direction::Consumption, Some(LimitWrite::active(4_200)))?;
    /// # Ok(guard)
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As for [`require`](Self::require), and then no peer's requirement changes.
    pub fn require_all(
        &mut self,
        direction: Direction,
        limit: Option<LimitWrite>,
    ) -> Result<(), RequireError> {
        self.check_requirement(direction, limit.as_ref())?;
        for tracked in self.peers.iter_mut().filter(|t| t.direction() == direction) {
            tracked.require(limit, self.clock);
        }
        self.held.retain(|(_, dir, _)| *dir != direction);
        self.standing[direction as usize] = Some(Requirement::new(limit).running_from(self.clock));
        Ok(())
    }

    /// Exempts the next limit write to a peer from the five minutes of §2.10, for a
    /// tightening that cannot wait. Returns whether a write is owed at all.
    ///
    /// Call it after [`require`](Self::require). §2.10 is a recommendation ("it is strongly
    /// recommended that an Energy Guard SHOULD NOT write \[…\] more often than once every 5
    /// minutes"), and the use case lets a guard "send a new limit at any time" (UC TS
    /// §2.6.1.1). It covers one write, and shortens neither the wait for an answer nor the
    /// wait after a refusal.
    pub fn expedite(&mut self, device: &AddressDevice, direction: Direction) -> bool {
        let Some(tracked) = self.peers.iter_mut().find(|t| t.is(device, direction)) else {
            return false;
        };
        let owed = !tracked.settled && tracked.sent.is_none_or(|sent| sent.superseded);
        tracked.unspaced |= owed;
        owed
    }

    fn check_requirement(
        &self,
        direction: Direction,
        limit: Option<&LimitWrite>,
    ) -> Result<(), RequireError> {
        if !self.serves(direction) {
            return Err(NotServed(direction).into());
        }
        if let Some(limit) = limit {
            limit.check()?;
        }
        Ok(())
    }

    /// What the grid requires of single devices that are not attached: never seen, or away.
    /// [`None`] is a release.
    ///
    /// Empty in a healthy installation. A device that stays here was asked for something and
    /// does not answer discovery as a Controllable System — worth surfacing, because under
    /// §14a the operator is owed an answer either way.
    pub fn deferred_requirements(
        &self,
    ) -> impl Iterator<Item = (&AddressDevice, Direction, Option<LimitWrite>)> {
        self.held.iter().map(|(device, direction, required)| {
            let limit = required.at(self.clock);
            (device, *direction, limit.is_active.then_some(limit))
        })
    }

    /// Whether something is required of a device that is not attached.
    fn is_awaited(&self, device: &AddressDevice, direction: Direction) -> bool {
        self.standing[direction as usize].is_some()
            || self
                .held
                .iter()
                .any(|(d, dir, _)| d == device && *dir == direction)
    }

    /// Replaces the guard's failsafe values for one device.
    ///
    /// The guard writes its own values to every peer it commissions; this is for the device
    /// that needs different ones. A direction the override leaves out keeps the guard's
    /// limit; the duration is the override's for every direction of the device, because
    /// LPC and LPP share the key ([LPP-TS-041]). Held for a device not attached yet and
    /// across a disconnection, until [`detach`](Self::detach).
    ///
    /// The guard writes each value at the peer's own `keyId` — a `DeviceConfiguration`
    /// feature holds every key a device has, and only the `keyName` is fixed (LPC/LPP Table
    /// 24) — once per session, and only after a limit write has been acknowledged: §2.11
    /// lets a Controllable System refuse any other data point until it has evaluated the
    /// heartbeat-then-limit sequence. Each answer is a [`GuardEvent::FailsafeAccepted`] or
    /// [`GuardEvent::FailsafeRefused`]; a value the peer later reports differently (it is
    /// writable at the appliance too, [LPC/LPP-024]) is written again, at most once every
    /// five minutes (§2.10). A refused value is written again after the next acknowledged
    /// limit write, a different value or a reconnection.
    /// [`next_failsafe_write`](Self::next_failsafe_write) says, per value, which of these the
    /// guard is waiting for.
    ///
    /// # Errors
    ///
    /// [`InvalidFailsafe`] for values that fail [`FailsafeValues::check`], or that name a
    /// direction this guard does not serve. Nothing changes.
    pub fn require_failsafe(
        &mut self,
        device: &AddressDevice,
        failsafe: FailsafeValues,
    ) -> Result<(), InvalidFailsafe> {
        failsafe.check()?;
        if let Some(direction) = failsafe.directions().find(|d| !self.serves(*d)) {
            return Err(InvalidFailsafe::NotServed(direction));
        }
        self.overrides.retain(|(d, _)| d != device);
        self.overrides.push((device.clone(), failsafe));
        for index in 0..self.peers.len() {
            if &self.peers[index].peer.device == device {
                let direction = self.peers[index].direction();
                self.peers[index].failsafe = self.failsafe_for(device, direction);
            }
        }
        Ok(())
    }

    /// The failsafe values in force on a peer in one direction: acknowledged or reported
    /// this session.
    ///
    /// [`None`] until both are known.
    pub fn applied_failsafe(
        &self,
        device: &AddressDevice,
        direction: Direction,
    ) -> Option<Failsafe> {
        let tracked = self.tracked(device, direction)?;
        Some(Failsafe {
            limit: tracked.failsafe_limit.held?,
            duration_minimum: self.duration_owner(tracked)?.failsafe_duration.held?,
        })
    }

    /// When the limit the grid requires of a peer in one direction goes out, and what is
    /// holding it.
    ///
    /// Computed from the guard's state when asked, by the same decision the write path
    /// makes: a [`NextWrite::Held`] instant is the instant the write leaves, given a
    /// [`handle_timeout`](Self::handle_timeout) at it.
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use eebus::model::AddressDevice;
    /// # use eebus::usecases::limitation::{Direction, EnergyGuardActor, NextWrite};
    /// fn status(guard: &EnergyGuardActor, device: &AddressDevice, now: Duration) -> String {
    ///     match guard.next_limit_write(device, Direction::Consumption, now) {
    ///         NextWrite::Held { until, by } => format!("goes out in {:?} ({by:?})", until - now),
    ///         other => format!("{other:?}"),
    ///     }
    /// }
    /// ```
    pub fn next_limit_write(
        &self,
        device: &AddressDevice,
        direction: Direction,
        now: Duration,
    ) -> NextWrite {
        let Some(tracked) = self.tracked(device, direction) else {
            return if self.is_awaited(device, direction) {
                NextWrite::NotReady
            } else {
                NextWrite::Idle
            };
        };
        self.limit_schedule(tracked).answer(now)
    }

    /// When each failsafe value of a peer in one direction goes out, and what is holding it.
    ///
    /// The failsafe counterpart of [`next_limit_write`](Self::next_limit_write), in the same
    /// vocabulary and by the decision the write path makes. Two answers are particular to
    /// the failsafe values: [`NextWrite::AwaitingLimit`] — no limit write has been
    /// acknowledged in this session yet, and §2.11 lets the peer refuse any other data point
    /// until one is — and [`NextWrite::Refused`]. The only hold is §2.10's five minutes per
    /// value. Where both directions share one `DeviceConfiguration` feature, the duration
    /// is consumption's write, and production reports it.
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use eebus::model::AddressDevice;
    /// # use eebus::usecases::limitation::{Direction, EnergyGuardActor, NextWrite};
    /// fn failsafe_in_force(guard: &EnergyGuardActor, device: &AddressDevice, now: Duration) -> bool {
    ///     guard.directions().all(|direction| {
    ///         let next = guard.next_failsafe_write(device, direction, now);
    ///         next.limit == NextWrite::Idle
    ///             && next.duration_minimum == NextWrite::Idle
    ///             && guard.applied_failsafe(device, direction).is_some()
    ///     })
    /// }
    /// ```
    pub fn next_failsafe_write(
        &self,
        device: &AddressDevice,
        direction: Direction,
        now: Duration,
    ) -> NextFailsafeWrite {
        let Some(tracked) = self.tracked(device, direction) else {
            // Named but not attached: the values are owed and wait for the device.
            let held = self.serves(direction)
                && (self.is_awaited(device, direction)
                    || self.overrides.iter().any(|(d, _)| d == device));
            let answer = if held {
                NextWrite::NotReady
            } else {
                NextWrite::Idle
            };
            return NextFailsafeWrite {
                limit: answer,
                duration_minimum: answer,
            };
        };
        let [limit, _] = self.failsafe_schedules(tracked);
        let duration_minimum = match self.duration_owner(tracked) {
            Some(owner) => self.failsafe_schedules(owner)[1].answer(now),
            None => NextWrite::NotReady,
        };
        NextFailsafeWrite {
            limit: limit.answer(now),
            duration_minimum,
        }
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    ///
    /// The earliest of the heartbeat and any write waiting to go out, as an absolute
    /// instant on the scale of the `now` passed in. Never earlier than the latest `now`
    /// this guard was given: a write already due is due now.
    ///
    /// Every reported deadline advances once [`handle_timeout`](Self::handle_timeout) runs
    /// at it, so a loop that sleeps until this value never spins.
    pub fn poll_timeout(&self) -> Duration {
        let mut next = self.heartbeat.poll_timeout();
        for tracked in &self.peers {
            let [limit, duration] = self.failsafe_schedules(tracked);
            for at in [self.limit_schedule(tracked), limit, duration]
                .into_iter()
                .filter_map(Schedule::due_at)
            {
                next = next.min(at);
            }
            for at in tracked.bindings.iter().filter_map(|b| b.retry_at) {
                next = next.min(at);
            }
        }
        next.max(self.clock)
    }

    /// Sends the heartbeat and any limit that is due.
    ///
    /// The order within one call is the order §2.11 requires: the heartbeat is queued
    /// first, so the Controllable System has seen one by the time the write arrives.
    pub fn handle_timeout(&mut self, engine: &mut Engine, now: Duration) -> Vec<GuardEvent> {
        self.clock = self.clock.max(now);
        let mut events = Vec::new();

        // §2.12: our heartbeat does not depend on the peer's.
        let diagnosis = self.diagnosis.clone();
        if self.heartbeat.tick(engine, &diagnosis, now) {
            self.record_beat(now);
        }

        for index in 0..self.peers.len() {
            let device = self.peers[index].peer.device.clone();
            if self.peers[index].monitor.handle_timeout(now) {
                events.push(GuardEvent::PeerHeartbeatLost {
                    device: device.clone(),
                    direction: self.peers[index].direction(),
                });
            }
            for binding in &mut self.peers[index].bindings {
                if binding.retry_at.is_some_and(|at| at <= now) {
                    binding.request(engine, &self.client, now);
                }
            }
            self.write_limit_if_due(engine, index, now);
            self.write_failsafe_if_due(engine, index, now);
        }
        events
    }

    /// Feeds one engine event to the actor, and returns what it learned.
    ///
    /// Usually nothing or one event. More than one when a device plays both directions on
    /// shared features: a notification of its `LoadControl` list concerns both limits.
    /// An empty `Vec` does not allocate.
    pub fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Vec<GuardEvent> {
        self.clock = self.clock.max(now);
        let mut events = Vec::new();
        match event {
            // A peer that announces the Controllable System is taken up here rather than
            // on request: §2.11 requires the opening limit write as soon as the bindings
            // settle, whether or not the grid is asking for anything, so a guard that
            // waited to be attached would leave a conformant appliance in `init`.
            SpineEvent::DiscoveryUpdated { device } | SpineEvent::UseCasesUpdated { device } => {
                let directions: Vec<Direction> = self.directions().collect();
                for direction in directions {
                    let peer = engine
                        .peer(device)
                        .and_then(|remote| super::locate(remote, direction));
                    if self.tracked(device, direction).map(|t| &t.peer) != peer.as_ref() {
                        match peer {
                            Some(peer) => {
                                // Served by construction: the loop runs over `directions`.
                                let _ = self.attach(engine, peer, now);
                                if self.tracked(device, direction).is_some_and(|t| !t.stated) {
                                    events.push(GuardEvent::RequirementMissing {
                                        device: device.clone(),
                                        direction,
                                    });
                                }
                            }
                            None => self.suspend(engine, device, direction),
                        }
                    }
                }
            }
            SpineEvent::PeerRemoved { device } => {
                for direction in Direction::ALL {
                    self.suspend(engine, device, direction);
                }
            }
            SpineEvent::DataNotified {
                feature,
                is_partial,
                resolved: data,
                ..
            }
            | SpineEvent::ReplyReceived {
                feature,
                is_partial,
                resolved: data,
                ..
            } => {
                // Every entry the feature concerns: a device playing both directions on one
                // entity shares its features between them.
                for index in 0..self.peers.len() {
                    let tracked = &self.peers[index];
                    let concerns = tracked.peer.device_diagnosis.as_ref() == Some(feature)
                        || &tracked.peer.load_control == feature
                        || &tracked.peer.device_configuration == feature
                        || tracked.peer.electrical_connection.as_ref() == Some(feature);
                    if concerns {
                        events.extend(self.handle_data(
                            engine,
                            index,
                            feature,
                            data,
                            *is_partial,
                            now,
                        ));
                    }
                }
            }
            SpineEvent::SubscriptionGranted { client, server } => {
                // Scenario 3: the Controllable System is now listening for our
                // heartbeat, which is the precondition every limit write has.
                if server == &self.diagnosis
                    && let Some(device) = client.device.as_ref()
                {
                    for index in 0..self.peers.len() {
                        if &self.peers[index].peer.device == device {
                            self.peers[index].watches_heartbeat = true;
                            self.write_limit_if_due(engine, index, now);
                        }
                    }
                }
            }
            SpineEvent::ResultReceived { request, error } => {
                events.extend(self.resolve(engine, *request, *error, now));
                self.write_due(engine, now);
            }
            SpineEvent::RequestTimedOut { request, .. } => {
                events.extend(self.give_up(engine, *request, now));
                self.write_due(engine, now);
            }
            _ => {}
        }
        events
    }

    /// One entry's share of a notification or reply on one of its features.
    fn handle_data(
        &mut self,
        engine: &mut Engine,
        index: usize,
        feature: &FeatureAddress,
        data: &CmdData,
        is_partial: bool,
        now: Duration,
    ) -> Option<GuardEvent> {
        if self.peers[index].peer.electrical_connection.as_ref() == Some(feature) {
            let tracked = &mut self.peers[index];
            let nominal_max = super::actor::read_constraints(data, tracked.direction())?;
            if tracked.nominal_max == Some(nominal_max) {
                return None;
            }
            tracked.nominal_max = Some(nominal_max);
            return Some(GuardEvent::ConstraintsLearned {
                device: tracked.peer.device.clone(),
                direction: tracked.direction(),
                nominal_max,
            });
        }
        // How this peer numbers its data, from either description function.
        // Until the `limitId` is here the peer is not ready and nothing is
        // written, so this is what releases the opening write of §2.11.
        if let Some(event) = self.learn_ids(engine, index, feature, data, is_partial, now) {
            return Some(event);
        }
        if self.peers[index].monitor.observe_data(data, now) {
            return None;
        }
        // The Controllable System reports what it is actually limited to. If that
        // has drifted from what the grid requires — a limit whose duration ran
        // out, say — the guard has to notice and say so again: §2.6 asks it to
        // keep the system in the controlled states, and it cannot do that from a
        // record of what it once sent.
        if feature == &self.peers[index].peer.load_control {
            self.observe_applied(engine, index, data, now);
        } else if feature == &self.peers[index].peer.device_configuration
            && matches!(data, CmdData::DeviceConfigurationKeyValueListData(_))
        {
            self.observe_failsafe(engine, index, is_partial);
        }
        None
    }

    /// Lets go of a request the peer never answered.
    ///
    /// The engine raises this only once SPINE IG §2.6.2's escalation path is exhausted, so
    /// the peer is absent rather than slow and holding the slot buys nothing. The limit
    /// write is the one that matters: an outstanding one blocks every later write to that
    /// peer.
    fn give_up(
        &mut self,
        engine: &mut Engine,
        request: MsgCounter,
        now: Duration,
    ) -> Option<GuardEvent> {
        for index in 0..self.peers.len() {
            let tracked = &mut self.peers[index];
            let outstanding = if tracked.sent.is_some_and(|sent| sent.request == request) {
                // Still required, so still owed: written again at once (§2.10 exempts it).
                self.abandon_write(
                    engine,
                    index,
                    "unanswered through the whole of SPINE IG §2.6.2",
                );
                Unanswered::Limit
            } else if tracked.failsafe_limit.silent(request)
                || tracked.failsafe_duration.silent(request)
            {
                Unanswered::Failsafe
            } else if let Some(binding) = tracked
                .bindings
                .iter_mut()
                .find(|b| b.pending == Some(request))
            {
                binding.failed(now);
                Unanswered::Binding
            } else if let Some(read) = tracked
                .pending_reads
                .iter()
                .position(|(counter, _)| *counter == request)
            {
                tracked.pending_reads.swap_remove(read);
                Unanswered::Description
            } else {
                continue;
            };
            let peer = &self.peers[index].peer;
            return Some(GuardEvent::PeerUnresponsive {
                device: peer.device.clone(),
                direction: peer.direction,
                outstanding,
            });
        }
        None
    }

    /// Refresh commissioning from complete, merged snapshots of the bound features.
    fn learn_ids(
        &mut self,
        engine: &mut Engine,
        index: usize,
        feature: &FeatureAddress,
        data: &CmdData,
        is_partial: bool,
        now: Duration,
    ) -> Option<GuardEvent> {
        if matches!(
            data,
            CmdData::DeviceConfigurationKeyValueDescriptionListData(_)
        ) && feature == &self.peers[index].peer.device_configuration
        {
            return self.learn_failsafe_keys(engine, index, is_partial);
        }
        let tracked = &mut self.peers[index];
        let function = match data {
            CmdData::LoadControlLimitDescriptionListData(_)
                if feature == &tracked.peer.load_control =>
            {
                tracked.saw_limit_descriptions |= !is_partial;
                Function::LoadControlLimitDescriptionListData
            }
            CmdData::LoadControlLimitListData(_) if feature == &tracked.peer.load_control => {
                tracked.saw_current_limits |= !is_partial;
                Function::LoadControlLimitListData
            }
            _ => return None,
        };
        if !is_partial {
            tracked.read_answered(engine, &function);
        }
        if !tracked.saw_limit_descriptions || !tracked.saw_current_limits {
            return None;
        }
        // The engine already owns bounded, merged snapshots. Prefer its latest
        // state even if several notifications arrived before the actor was polled.
        let target = &tracked.peer.load_control;
        let description_list = Function::LoadControlLimitDescriptionListData;
        let current_list = Function::LoadControlLimitListData;
        let descriptions = engine.complete_remote_data(target, &description_list);
        let current = engine.complete_remote_data(target, &current_list);
        let resolution = match (descriptions, current) {
            (
                Some(CmdData::LoadControlLimitDescriptionListData(descriptions)),
                Some(CmdData::LoadControlLimitListData(current)),
            ) => resolve_writable_limit(descriptions, current, tracked.peer.direction),
            _ => {
                // Eviction breaks the chain of partial updates. Request a new baseline,
                // at most once per missing list until the peer answers or the read expires.
                let refresh = is_partial || descriptions.is_some() || current.is_some();
                let missing = [
                    (descriptions.is_none(), description_list),
                    (current.is_none(), current_list),
                ];
                for (absent, list) in missing {
                    // A rejected full response cannot be repaired by immediately
                    // requesting that same list again.
                    if refresh
                        && absent
                        && (is_partial || function != list)
                        && !tracked
                            .pending_reads
                            .iter()
                            .any(|(_, pending)| *pending == list)
                    {
                        let request = engine.read(target, &self.client, list.clone(), now);
                        tracked.pending_reads.push((request, list));
                    }
                }
                Err(LimitResolutionError::MissingSnapshot)
            }
        };
        let id = resolution.ok();
        if tracked.ids.limit != id {
            self.abandon_write(
                engine,
                index,
                "the peer renumbered its limit before an answer",
            );
            let tracked = &mut self.peers[index];
            tracked.applied = None;
            tracked.settled = false;
            tracked.ready_reported = false;
            tracked.restart_failsafe(engine);
            tracked.retry_at = None;
            tracked.refusals = 0;
            tracked.ids.limit = id;
        }
        let tracked = &mut self.peers[index];
        let previous_error = tracked.limit_error;
        tracked.limit_error = resolution.err();
        if let Some(reason) = tracked.limit_error {
            return (Some(reason) != previous_error).then(|| GuardEvent::LimitUnavailable {
                device: tracked.peer.device.clone(),
                direction: tracked.peer.direction,
                reason,
            });
        }
        self.become_ready(engine, index, now)
    }

    /// Learns the failsafe `keyId`s from the complete key description.
    ///
    /// The merged snapshot, not the update: a fragment whose baseline the engine no longer
    /// holds describes only part of the list, and reading it as the whole would forget keys
    /// the peer never withdrew.
    fn learn_failsafe_keys(
        &mut self,
        engine: &mut Engine,
        index: usize,
        is_partial: bool,
    ) -> Option<GuardEvent> {
        let function = Function::DeviceConfigurationKeyValueDescriptionListData;
        let tracked = &mut self.peers[index];
        if !is_partial {
            tracked.read_answered(engine, &function);
        }
        let snapshot =
            engine.complete_remote_data(&tracked.peer.device_configuration, &function)?;
        let before = tracked.ids;
        tracked
            .ids
            .learn_failsafe_keys(snapshot, tracked.peer.direction);
        // A key that moved is a different data point: what was held under the old one says
        // nothing about the new one.
        if tracked.ids.failsafe_limit != before.failsafe_limit {
            tracked.failsafe_limit = Slot::default();
        }
        if tracked.ids.failsafe_duration != before.failsafe_duration {
            tracked.failsafe_duration = Slot::default();
        }
        let missing =
            tracked.ids.failsafe_limit.is_none() || tracked.ids.failsafe_duration.is_none();
        let report = missing && !tracked.failsafe_keys_missing;
        tracked.failsafe_keys_missing = missing;
        report.then(|| GuardEvent::FailsafeUnavailable {
            device: tracked.peer.device.clone(),
            direction: tracked.peer.direction,
        })
    }

    /// Takes what a peer reports about its failsafe values as what is in force.
    fn observe_failsafe(&mut self, engine: &mut Engine, index: usize, is_partial: bool) {
        let tracked = &mut self.peers[index];
        let function = Function::DeviceConfigurationKeyValueListData;
        if !is_partial {
            tracked.read_answered(engine, &function);
        }
        let Some(CmdData::DeviceConfigurationKeyValueListData(list)) =
            engine.complete_remote_data(&tracked.peer.device_configuration, &function)
        else {
            return;
        };
        tracked.failsafe_writable = true;
        let value_of = |key: Option<DeviceConfigurationKeyId>| {
            let key = key?;
            list.device_configuration_key_value_data
                .iter()
                .flatten()
                .find(|entry| entry.key_id == Some(key))?
                .value
                .as_ref()
        };
        if let Some(watts) = value_of(tracked.ids.failsafe_limit).and_then(|v| v.scaled_number) {
            tracked.failsafe_limit.observe(watts.canonical());
        }
        if let Some(duration) = value_of(tracked.ids.failsafe_duration)
            .and_then(|v| v.duration.as_deref())
            .and_then(crate::model::parse_iso8601_duration)
        {
            tracked.failsafe_duration.observe(duration);
        }
    }

    /// Writes the failsafe value that is due, each in its own write so that its answer is its
    /// own (implementation guide §2.16), and one in flight per feature.
    fn write_failsafe_if_due(&mut self, engine: &mut Engine, index: usize, now: Duration) {
        let tracked = &self.peers[index];
        let [limit, duration] = self
            .failsafe_schedules(tracked)
            .map(|s| s.due_at().is_some_and(|at| at <= now));
        let failsafe = tracked.failsafe;
        let (key, value) = match (tracked.ids.failsafe_limit, tracked.ids.failsafe_duration) {
            (Some(key), _) if limit => (key, limit_value(failsafe.limit)),
            (_, Some(key)) if duration => (key, duration_value(failsafe.duration_minimum)),
            _ => return,
        };
        let target = tracked.peer.device_configuration.clone();
        let function = Function::DeviceConfigurationKeyValueListData;
        let partial = accepts_partial_write(engine, &target, &function);
        let entries = if partial {
            vec![key_value(key, value)]
        } else if let Some(entries) = self.all_keys(engine, &target, key, value) {
            entries
        } else {
            // The list this write has to repeat is not known: read it first.
            self.peers[index].failsafe_writable = false;
            self.read(engine, index, target, function, now);
            return;
        };
        let superseded = if limit {
            self.peers[index].failsafe_limit.outstanding.map(|(c, _)| c)
        } else {
            self.peers[index]
                .failsafe_duration
                .outstanding
                .map(|(c, _)| c)
        };
        if let Some(request) = superseded {
            engine.cancel_request(request);
        }
        let data =
            CmdData::DeviceConfigurationKeyValueListData(DeviceConfigurationKeyValueListData {
                device_configuration_key_value_data: Some(entries),
            });
        let answer_by = now + response_time(engine, &target);
        let request = engine.write(&target, &self.client, data, partial, now);
        let tracked = &mut self.peers[index];
        if limit {
            tracked
                .failsafe_limit
                .sent(request, failsafe.limit, now, answer_by);
        } else {
            tracked
                .failsafe_duration
                .sent(request, failsafe.duration_minimum, now, answer_by);
        }
    }

    /// Every key of a peer that takes no partial write, with `key` changed: a full write
    /// replaces the list, so leaving a key out would delete it.
    ///
    /// A value this guard knows to be in force overrides the cached one, which is only as new
    /// as the peer's last notification.
    fn all_keys(
        &self,
        engine: &Engine,
        target: &FeatureAddress,
        key: DeviceConfigurationKeyId,
        value: DeviceConfigurationKeyValueValue,
    ) -> Option<Vec<DeviceConfigurationKeyValueData>> {
        let CmdData::DeviceConfigurationKeyValueListData(list) =
            engine.complete_remote_data(target, &Function::DeviceConfigurationKeyValueListData)?
        else {
            return None;
        };
        let mut entries = list
            .device_configuration_key_value_data
            .clone()
            .unwrap_or_default();
        let in_force = self
            .peers
            .iter()
            .filter(|t| &t.peer.device_configuration == target)
            .flat_map(|t| {
                [
                    t.ids
                        .failsafe_limit
                        .zip(t.failsafe_limit.held.map(limit_value)),
                    t.ids
                        .failsafe_duration
                        .zip(t.failsafe_duration.held.map(duration_value)),
                ]
            })
            .flatten();
        for (key, value) in in_force.chain([(key, value)]) {
            match entries.iter_mut().find(|e| e.key_id == Some(key)) {
                Some(entry) => entry.value = Some(value),
                None => entries.push(key_value(key, value)),
            }
        }
        Some(entries)
    }

    /// Every limit of a peer that takes no partial write, with this guard's own as they are
    /// required; see [`all_keys`](Self::all_keys).
    fn all_limits(
        &self,
        engine: &Engine,
        index: usize,
        now: Duration,
    ) -> Option<Vec<LoadControlLimitData>> {
        let target = &self.peers[index].peer.load_control;
        let CmdData::LoadControlLimitListData(list) =
            engine.complete_remote_data(target, &Function::LoadControlLimitListData)?
        else {
            return None;
        };
        let mut entries = list.load_control_limit_data.clone().unwrap_or_default();
        for (other, tracked) in self.peers.iter().enumerate() {
            // The other direction's limit goes along as it is in force, with what is left of
            // its duration: repeating the cached duration would start it again.
            if &tracked.peer.load_control != target || !(other == index || tracked.settled) {
                continue;
            }
            let Some(id) = tracked.ids.limit else {
                continue;
            };
            let limit =
                super::actor::limit_entry(&tracked.required.at(now), id, tracked.direction());
            match entries.iter_mut().find(|e| e.limit_id == Some(id)) {
                Some(entry) => {
                    entry.is_limit_active = limit.is_limit_active;
                    entry.value = limit.value;
                    entry.time_period = limit.time_period;
                }
                None => entries.push(limit),
            }
        }
        Some(entries)
    }

    /// Reads a list this guard needs before it can write, and keeps the counter.
    fn read(
        &mut self,
        engine: &mut Engine,
        index: usize,
        target: FeatureAddress,
        function: Function,
        now: Duration,
    ) {
        let request = engine.read(&target, &self.client, function.clone(), now);
        self.peers[index].pending_reads.push((request, function));
    }

    /// Reports [`GuardEvent::Ready`] the first time everything a write needs is in place.
    ///
    /// Both the bindings and the description reads can be the last to arrive, so the
    /// check lives here rather than in whichever path happens to complete it.
    fn become_ready(
        &mut self,
        engine: &mut Engine,
        index: usize,
        now: Duration,
    ) -> Option<GuardEvent> {
        let tracked = &mut self.peers[index];
        if !tracked.is_ready() || tracked.ready_reported {
            return None;
        }
        tracked.ready_reported = true;
        let device = tracked.peer.device.clone();
        let direction = tracked.direction();
        self.write_limit_if_due(engine, index, now);
        Some(GuardEvent::Ready { device, direction })
    }

    /// Takes what a peer reports about its own limit as the truth about it.
    fn observe_applied(
        &mut self,
        engine: &mut Engine,
        index: usize,
        data: &CmdData,
        now: Duration,
    ) {
        // The peer's own `limitId`. A guard that read this with its own numbering would
        // either see nothing — and keep rewriting a limit already in force — or read some
        // other limit of the peer's as the answer to its own.
        let Some(limit_id) = self.peers[index].ids.limit else {
            return;
        };
        let direction = self.peers[index].direction();
        let Some(reported) = super::actor::read_limit_write(data, limit_id, direction) else {
            return;
        };
        let tracked = &mut self.peers[index];
        if tracked.sent.is_some() {
            // A write is in flight; its acknowledgement is the authority, not a notify
            // that may have crossed it.
            return;
        }
        // The peer's clock may reach the end of a duration a little before this one.
        if !reported.is_active {
            tracked.end_if_over(now + tracked.required.slack());
        }
        let met = tracked.required.is_met_by(&reported, now);
        // What was acknowledged stays as it was written while the peer counts it down.
        if !met
            || !tracked
                .applied
                .is_some_and(|applied| tracked.required.is_met_by(&applied, now))
        {
            tracked.applied = Some(reported);
        }
        tracked.settle(met);
        self.write_limit_if_due(engine, index, now);
    }

    fn resolve(
        &mut self,
        engine: &mut Engine,
        request: MsgCounter,
        error: ErrorNumber,
        now: Duration,
    ) -> Option<GuardEvent> {
        // A binding request coming back.
        for index in 0..self.peers.len() {
            let tracked = &mut self.peers[index];
            let Some(binding) = tracked
                .bindings
                .iter_mut()
                .find(|b| b.pending == Some(request))
            else {
                continue;
            };
            if error.is_success() {
                binding.bound = true;
                binding.pending = None;
                // A Controllable System subscribes to the guard both bindings name.
                tracked.grace_from = now;
                return self.become_ready(engine, index, now);
            }
            let retry_at = binding.failed(now);
            return Some(GuardEvent::BindingRefused {
                feature: binding.feature.clone(),
                device: tracked.peer.device.clone(),
                direction: tracked.peer.direction,
                error,
                retry_at,
            });
        }

        // A failsafe write coming back ([LPC/LPP-002/2], [LPC/LPP-003/2]).
        if let Some(index) = self.peers.iter().position(|t| {
            t.failsafe_limit.is_request(request) || t.failsafe_duration.is_request(request)
        }) {
            let tracked = &mut self.peers[index];
            let accepted = error.is_success();
            let value = if tracked.failsafe_limit.is_request(request) {
                FailsafeValue::Limit(tracked.failsafe_limit.answered(accepted)?)
            } else {
                FailsafeValue::DurationMinimum(tracked.failsafe_duration.answered(accepted)?)
            };
            let device = tracked.peer.device.clone();
            let direction = tracked.direction();
            return Some(if accepted {
                GuardEvent::FailsafeAccepted {
                    device,
                    direction,
                    value,
                    request,
                }
            } else {
                GuardEvent::FailsafeRefused {
                    device,
                    direction,
                    value,
                    error,
                }
            });
        }

        // A limit write coming back.
        let index = self
            .peers
            .iter()
            .position(|t| t.sent.is_some_and(|sent| sent.request == request))?;
        let tracked = &mut self.peers[index];
        let sent = tracked.sent.take()?;
        let limit = sent.limit;
        let device = tracked.peer.device.clone();
        let direction = tracked.direction();

        if error.is_success() {
            if !sent.superseded {
                // The peer's countdown started when it received the write: just now.
                tracked.required = tracked.required.running_from(now);
            }
            tracked.applied = Some(limit);
            tracked.refusals = 0;
            tracked.limit_acknowledged = true;
            tracked.settle(tracked.required.is_met_by(&limit, now));
            // A completed sequence: a failsafe value refused before it may have been refused
            // for want of one (a device that fell into its failsafe state re-arms §2.11), and
            // `errorNumber` cannot say which. It is tried again — at most once per limit
            // write, which §2.10 already spaces.
            tracked.failsafe_limit.refused = None;
            tracked.failsafe_duration.refused = None;
            self.record(index, sent, LimitAnswer::Accepted, None);
            // §2.11's sequence is complete; the failsafe values may follow at once.
            self.write_failsafe_if_due(engine, index, now);
            return Some(GuardEvent::LimitAccepted {
                device,
                direction,
                limit,
                request,
            });
        }

        // §2.5: keep the device, and try again a minute later than last time — or at once
        // with the requirement that replaced the refused one.
        tracked.unspaced = true;
        let retry_at = if sent.superseded {
            now
        } else {
            tracked.required = tracked.required.running_from(sent.at);
            let at = back_off(&mut tracked.refusals, now);
            tracked.retry_at = Some(at);
            at
        };
        // §4.1.5: what came back is the evidence, refusals included — a NACK is what the
        // operator has to be able to show when a limitation was *not* honoured.
        self.record(
            index,
            sent,
            LimitAnswer::Refused(NackReason::Unstated),
            Some(alloc::format!("errorNumber {} ({error})", error.number())),
        );
        Some(GuardEvent::LimitRefused {
            device,
            direction,
            limit,
            error,
            retry_at,
        })
    }

    fn write_limit_if_due(&mut self, engine: &mut Engine, index: usize, now: Duration) {
        self.peers[index].end_if_over(now);
        if self
            .limit_schedule(&self.peers[index])
            .due_at()
            .is_none_or(|at| at > now)
        {
            return;
        }

        // §2.11 again: the heartbeat goes first, in the same batch, so the write lands
        // inside the sixty-second window it opens.
        //
        // The question is what *this peer* last received, not when this guard last beat.
        // A heartbeat is a notification to subscribers, so one sent before this peer
        // subscribed reached it no more than if it had never been sent — and a guard that
        // counted it would write a limit the peer then has to refuse for want of a
        // heartbeat it never got. That refusal is indistinguishable, from the operator's
        // side, from a device declining to be limited.
        let stale = self.peers[index]
            .beat_seen_at
            .is_none_or(|at| now.saturating_sub(at) >= HEARTBEAT_FRESHNESS);
        if stale {
            let diagnosis = self.diagnosis.clone();
            self.heartbeat.beat_now(engine, &diagnosis, now);
            self.record_beat(now);
        }

        self.abandon_write(engine, index, "superseded without an answer");
        let limit = self.peers[index].required.at(now);
        let target = self.peers[index].peer.load_control.clone();
        // `is_ready` is what guarantees this: a peer whose limit description has not come
        // back is not ready, and nothing is written to it.
        let Some(limit_id) = self.peers[index].ids.limit else {
            return;
        };
        let direction = self.peers[index].direction();
        let function = Function::LoadControlLimitListData;
        let (entries, filters) = if accepts_partial_write(engine, &target, &function) {
            (
                vec![super::actor::limit_entry(&limit, limit_id, direction)],
                limit_filters(&limit, limit_id),
            )
        } else if let Some(entries) = self.all_limits(engine, index, now) {
            (entries, Vec::new())
        } else {
            // The list this write has to repeat is not known any more: read it first. Its
            // arrival makes the peer ready again.
            self.peers[index].ids.limit = None;
            self.read(engine, index, target, function, now);
            return;
        };
        let data = CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(entries),
        });
        let answer_by = now + response_time(engine, &target);
        let request = engine.write_filtered(&target, &self.client, data, filters, now);

        let tracked = &mut self.peers[index];
        tracked.sent = Some(Sent {
            request,
            limit,
            at: now,
            answer_by,
            superseded: false,
        });
        tracked.last_write = tracked.limit_acknowledged.then_some(now);
        tracked.unspaced = false;
        tracked.retry_at = None;
    }

    /// Notes that a heartbeat has gone out, against every peer that could receive it.
    ///
    /// Only the peers that are watching: a notification goes to subscribers, so a peer
    /// that has not subscribed has not been told anything, whatever the wire saw.
    fn record_beat(&mut self, now: Duration) {
        for tracked in &mut self.peers {
            if tracked.watches_heartbeat {
                tracked.beat_seen_at = Some(now);
            }
        }
    }

    fn tracked(&self, device: &AddressDevice, direction: Direction) -> Option<&Tracked> {
        self.peers.iter().find(|t| t.is(device, direction))
    }
}

/// How long a peer may take to answer a request to `feature` (SPINE §5.2.5.3).
fn response_time(engine: &Engine, feature: &FeatureAddress) -> Duration {
    remote_feature(engine, feature)
        .and_then(|f| f.max_response_delay)
        .unwrap_or(DEFAULT_MAX_RESPONSE_DELAY)
}

fn remote_feature<'a>(engine: &'a Engine, feature: &FeatureAddress) -> Option<&'a RemoteFeature> {
    engine.peer(feature.device.as_ref()?)?.feature_at(feature)
}

fn key_value(
    key: DeviceConfigurationKeyId,
    value: DeviceConfigurationKeyValueValue,
) -> DeviceConfigurationKeyValueData {
    DeviceConfigurationKeyValueData {
        key_id: Some(key),
        value: Some(value),
        ..Default::default()
    }
}

fn limit_value(watts: ScaledNumber) -> DeviceConfigurationKeyValueValue {
    DeviceConfigurationKeyValueValue {
        scaled_number: Some(watts),
        ..Default::default()
    }
}

fn duration_value(duration: Duration) -> DeviceConfigurationKeyValueValue {
    DeviceConfigurationKeyValueValue {
        duration: Some(crate::model::format_iso8601_duration(duration)),
        ..Default::default()
    }
}

/// Applies §2.2 to a limit the application asked for.
///
/// A duration of zero means "deactivate now", so an *activated* limit must not carry
/// one; the guide forbids sending that combination rather than leaving the Controllable
/// System to reconcile it.
fn normalise(mut limit: LimitWrite) -> LimitWrite {
    if limit.is_active && limit.duration == Some(Duration::ZERO) {
        limit.duration = None;
    }
    limit
}

/// The filters a limit write carries (LPC/LPP §3.4.1.4).
///
/// Always a `partial` update — a write that replaced the whole function would erase
/// `isLimitChangeable` and whatever else the Controllable System keeps there. And, when
/// the limit has **no** duration, a `delete` filter ahead of it that withdraws the
/// `endTime`.
///
/// That delete is not optional and not cosmetic. Under the partial concept an absent
/// element means *unchanged*, so a guard that follows "4.2 kW for fifteen minutes" with
/// "4.2 kW, open-ended" and simply omits the `timePeriod` leaves the old end time in
/// force: the limit lapses a quarter of an hour later, the household goes back to full
/// draw, and the operator's record says it asked for something indefinite. The
/// specification spells the remedy out and puts both filters in one command, which is
/// also what keeps it atomic — there is no instant in which the peer holds neither the
/// old duration nor the new value.
///
/// It is sent unconditionally rather than only when the peer is known to hold a duration:
/// deleting an element that is not there is a no-op, and the alternative is tracking the
/// peer's stored state well enough to be sure — which, after a reconnection, this side
/// cannot be.
fn limit_filters(limit: &LimitWrite, limit_id: LoadControlLimitId) -> Vec<Filter> {
    if limit.duration.is_some() {
        return alloc::vec![Filter::partial()];
    }
    let withdraw_end_time = Filter::delete()
        .select(FilterSelectors::LoadControlLimitListDataSelectors(
            LoadControlLimitListDataSelectors {
                limit_id: Some(limit_id),
            },
        ))
        .covering(FilterElements::LoadControlLimitDataElements(
            LoadControlLimitDataElements {
                time_period: Some(TimePeriodElements {
                    end_time: Some(crate::codec::ElementTag),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));
    alloc::vec![withdraw_end_time, Filter::partial()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ScaledNumber;

    /// A peer's identifier, deliberately not the one this crate publishes for itself.
    ///
    /// Every test here addresses the limit by a number the *peer* chose, because that is
    /// the only thing the wire ever carries: a guard that assumed [`super::super::LIMIT_ID`]
    /// would write into whatever that peer keeps under `1`.
    const PEER_LIMIT: LoadControlLimitId = LoadControlLimitId(7);

    /// §3.4.1.4: a limit without a duration carries the delete that withdraws the old
    /// `endTime`, because an omitted element means "unchanged" and would leave the
    /// previous duration in force.
    #[test]
    fn a_limit_without_a_duration_withdraws_the_old_end_time() {
        let filters = limit_filters(&LimitWrite::active(4_200.0), PEER_LIMIT);
        assert_eq!(filters.len(), 2, "one delete, then the partial update");

        let delete = &filters[0];
        assert!(delete.is_delete());
        assert!(
            !delete.is_partial(),
            "the delete and the update are separate filters"
        );
        assert_eq!(
            delete.selectors.as_deref(),
            Some(
                &[FilterSelectors::LoadControlLimitListDataSelectors(
                    LoadControlLimitListDataSelectors {
                        limit_id: Some(PEER_LIMIT),
                    }
                )][..]
            ),
            "the delete names the limit it addresses"
        );
        match &delete.elements {
            Some(FilterElements::LoadControlLimitDataElements(elements)) => {
                assert!(
                    elements
                        .time_period
                        .as_ref()
                        .is_some_and(|period| period.end_time.is_some()),
                    "and the element it withdraws"
                );
                assert!(
                    elements.value.is_none() && elements.is_limit_active.is_none(),
                    "and nothing else: the value and the activation are being written"
                );
            }
            other => panic!("expected load-control elements, saw {other:?}"),
        }
        assert!(filters[1].is_partial());

        // A limit that *has* a duration writes it, so there is nothing to withdraw.
        let with_duration = limit_filters(
            &LimitWrite::active_for(4_200.0, Duration::from_secs(900)),
            PEER_LIMIT,
        );
        assert_eq!(with_duration.len(), 1);
        assert!(with_duration[0].is_partial());
    }

    /// §2.2: an activated limit never goes out with a duration of zero.
    #[test]
    fn an_activated_limit_never_carries_a_zero_duration() {
        let limit = normalise(LimitWrite {
            is_active: true,
            value: ScaledNumber::whole(4_200),
            duration: Some(Duration::ZERO),
        });
        assert_eq!(limit.duration, None, "the duration is unset, not zeroed");
        assert!(limit.is_active);

        // A deactivation may carry one: that combination is what the guide permits.
        let off = normalise(LimitWrite {
            is_active: false,
            value: ScaledNumber::whole(0),
            duration: Some(Duration::ZERO),
        });
        assert_eq!(off.duration, Some(Duration::ZERO));
    }
}
