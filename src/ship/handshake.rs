//! The SHIP Message Exchange handshake, as a state machine with no I/O.
//!
//! A SHIP connection opens with five phases (SHIP §13.4.4): Connection Mode
//! Initialisation, hello, protocol handshake, PIN verification and — once data exchange
//! is running — access methods. [`Handshake`] implements them as a pure state machine:
//! you feed it received messages and the current time, and ask it what to send, when to
//! wake it again, and what happened.
//!
//! ```
//! use core::time::Duration;
//! use eebus::ship::{Handshake, HandshakeConfig, Role, ShipMessage, Trust};
//!
//! let t0 = Duration::ZERO;
//! let mut client = Handshake::new(Role::Client, HandshakeConfig::default(), Trust::VERIFIED, t0);
//! let mut server = Handshake::new(Role::Server, HandshakeConfig::default(), Trust::VERIFIED, t0);
//!
//! // Pump both sides until neither has anything left to say.
//! let mut now = t0;
//! loop {
//!     let mut moved = false;
//!     while let Some(msg) = client.poll_transmit() {
//!         server.handle_message(msg, now).unwrap();
//!         moved = true;
//!     }
//!     while let Some(msg) = server.poll_transmit() {
//!         client.handle_message(msg, now).unwrap();
//!         moved = true;
//!     }
//!     now += Duration::from_millis(1);
//!     if !moved {
//!         break;
//!     }
//! }
//!
//! assert!(client.is_ready_for_data());
//! assert!(server.is_ready_for_data());
//! ```
//!
//! Because nothing here touches a socket or a clock, the whole handshake — including
//! every timeout and the prolongation dance — is exercised in ordinary unit tests with
//! a virtual clock, and the same code runs under Tokio, in a simulator, or on an
//! embedded target.

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use super::constant_time_eq;
use super::{
    AccessMethods, AccessMethodsDnsSdMDns, ConnectionClose, ConnectionClosePhase,
    ConnectionCloseReason, ConnectionHello, ConnectionHelloKeyMaterialState, ConnectionHelloPhase,
    ConnectionPinError, ConnectionPinInput, ConnectionPinState, ControlMessage, EndMessage,
    FORMAT_JSON_UTF8, KeyMaterialState, KeyMaterialStateRequest, KeyMaterialStateResponse,
    MessageProtocolFormat, MessageProtocolFormats, MessageProtocolHandshake,
    MessageProtocolHandshakeError, MessageProtocolHandshakeVersion, PinInputPermission, PinState,
    ProtocolHandshakeType, ShipMessage, TrustLevel,
};

/// Which end of the TCP connection this node is.
///
/// SHIP is symmetric once data flows, but the protocol handshake is not: the client
/// proposes, the server selects, the client confirms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The node that opened the connection.
    Client,
    /// The node that accepted it.
    Server,
}

/// What this node currently thinks of the peer's public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// The key is known and accepted; the hello phase can complete immediately.
    ///
    /// The [`TrustLevel`] is not decoration. §12.3.2 states three rules about the *numbers*
    /// — talk at all, send a PIN, commission — and a stack that only knows "trusted" cannot
    /// apply any of them. [`TrustLevel::USER_VERIFIED`] is what a person approving a SKI
    /// amounts to, and what [`TrustStore`](crate::runtime::TrustStore) records.
    ///
    /// A level below [`MIN_USER_TRUST`](super::MIN_USER_TRUST) aborts the handshake rather
    /// than opening it: "if the 'user trust' is less than '8', the communication SHALL be
    /// aborted".
    Trusted(TrustLevel),
    /// A person still has to approve the key. The peer is told to wait, and
    /// [`Handshake::set_trust`] delivers the answer when it arrives.
    Pending,
    /// The key is refused; the handshake aborts.
    Rejected,
}

impl Trust {
    /// A peer a person approved: [`TrustLevel::USER_VERIFIED`], Table 10's `user verified`.
    pub const VERIFIED: Self = Self::Trusted(TrustLevel::USER_VERIFIED);

    /// What this peer is trusted at, or [`TrustLevel::UNTRUSTED`] if it is not.
    pub fn level(self) -> TrustLevel {
        match self {
            Self::Trusted(level) => level,
            Self::Pending | Self::Rejected => TrustLevel::UNTRUSTED,
        }
    }
}

/// Whether this node demands a PIN before it will exchange data (SHIP §13.4.4.3.5.1).
///
/// The default is [`None`](PinRequirement::None), which is also what EEBUS
/// certification exercises: the SHIP test specification fixes the device under test's
/// PIN requirement to `none`, and the specification itself warns that a node cannot
/// know whether its peer has any way to enter a PIN.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum PinRequirement {
    /// This node has no PIN and grants unrestricted data exchange.
    #[default]
    None,
    /// A correct PIN is required before data exchange starts.
    Required(String),
    /// Data exchange starts without a PIN but stays restricted until one arrives.
    Optional(String),
}

/// Prints which requirement this is, never the PIN itself.
///
/// A PIN's whole defence is the escalating penalty of §13.4.4.3.4, so one that has reached
/// a log has no defence left. Redacting here rather than at the call site is what makes
/// every type that *holds* a requirement — [`HandshakeConfig`], [`Handshake`], and whatever
/// a runtime wraps them in — safe to print without anybody having to know.
impl core::fmt::Debug for PinRequirement {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Required(_) => f.write_str("Required(<redacted>)"),
            Self::Optional(_) => f.write_str("Optional(<redacted>)"),
        }
    }
}

/// A SHIP protocol version, as `protocolHandshake` carries it (§13.4.4.2).
///
/// A tuple of two numbers is what the wire holds and the wrong thing for an API to hand
/// back: `(1, 1)` says nothing about which number is the major, and a consumer comparing
/// it against the certification minimum has to know. This orders the way versions order,
/// prints the way people write them, and names the two that matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShipVersion {
    /// The major version. SHIP has only ever had 1.
    pub major: u16,
    /// The minor version.
    pub minor: u16,
}

impl ShipVersion {
    /// SHIP 1.0 — what the certification suite requires as a minimum.
    pub const V1_0: Self = Self::new(1, 0);
    /// SHIP 1.1 — what this crate implements and announces as `announceMax`.
    pub const V1_1: Self = Self::new(1, 1);

    /// A version from its two numbers.
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }
}

impl core::fmt::Display for ShipVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Timers and capabilities of one SHIP node.
///
/// The defaults are the specification's recommended values (SHIP §4.2, Table 1), not
/// the minimum of each permitted range.
#[derive(Clone, Debug)]
pub struct HandshakeConfig {
    /// `CmiTimeout`, permitted 10–30 s, recommended 30 s.
    pub cmi_timeout: Duration,
    /// `T_hello_init`, permitted 60–240 s, recommended 120 s. Also `T_hello_inc`.
    pub hello_init: Duration,
    /// The generic `Wait-Timer` of the protocol handshake, PIN and access phases: 10 s.
    pub wait_timer: Duration,
    /// The highest SHIP version this node speaks; announced as `announceMax`.
    ///
    /// §13.4.4.2.2 requires a node to support every version from 1.0 up to this one, so
    /// lowering it is how a device is pinned to the certification minimum.
    pub max_version: ShipVersion,
    /// Message formats this node supports, most preferred first.
    pub formats: Vec<String>,
    /// This node's PIN requirement.
    pub pin: PinRequirement,
    /// How many invalid PINs this peer has already sent, on earlier connections.
    ///
    /// §13.4.4.3.4: reconnecting "SHALL NOT disable or weaken the penalties". At three and
    /// above the handshake opens with the penalty running again in full.
    pub invalid_pins: u32,
    /// This node's SHIP ID, returned in `accessMethods.id`.
    pub ship_id: Option<String>,
    /// This node's key material, if it takes part in SHIP 1.1.0 certificate updates.
    ///
    /// Present means the `hello` phase carries the `updateCounter` of §12.1.3.4, so a
    /// peer that has been away can tell at once that this node's certificate has changed
    /// and ask for the rest. Absent means the node behaves as a 1.0.1 node does.
    pub key_material: Option<super::OwnKeys>,
}

impl Default for HandshakeConfig {
    fn default() -> Self {
        Self {
            cmi_timeout: Duration::from_secs(30),
            hello_init: Duration::from_secs(120),
            wait_timer: Duration::from_secs(10),
            max_version: ShipVersion::V1_1,
            formats: vec![FORMAT_JSON_UTF8.to_string()],
            pin: PinRequirement::None,
            invalid_pins: 0,
            ship_id: None,
            key_material: None,
        }
    }
}

/// `T_hello_prolong_thr_inc` (SHIP §13.4.4.1.3): below this, a peer's announced waiting
/// time is too short to be worth prolonging.
const T_HELLO_PROLONG_THR_INC: Duration = Duration::from_secs(30);
/// `T_hello_prolong_waiting_gap`: how far ahead of the peer's deadline to ask.
const T_HELLO_PROLONG_WAITING_GAP: Duration = Duration::from_secs(15);

/// How long the hello phase may last in all, prolongations included.
///
/// SHIP bounds each wait and not their number: a peer may ask for more time for ever, and
/// `waiting` is a `u32` of milliseconds, which is forty-nine days. This is the absolute
/// limit on how long an undecided peer holds a connection, and announced waits are capped
/// by it too. It leaves room for the two prolongations §13.4.4.1.3 obliges a node to grant,
/// at the longest `T_hello_inc` the specification permits, and for a person to walk to the
/// other device and back.
pub const HELLO_LIMIT: Duration = Duration::from_secs(30 * 60);

/// How long the PIN phase waits for the next step once both requirements are known.
///
/// §13.4.4.3.5.2, `SME_PIN_STATE_ASK_PROCESS` rule 9: at least 30 and at most 120 seconds.
/// The longest, because it is the time a person has to type the PIN in.
pub const PIN_WAIT: Duration = Duration::from_secs(120);

/// The penalty after the third to fifth invalid PIN (SHIP §13.4.4.3.4 rule 2).
///
/// The specification permits 10–15 seconds and the parameter table recommends 15; longer
/// only "in case of increased security requirements".
pub const PIN_PENALTY_SHORT: Duration = Duration::from_secs(15);

/// The penalty after the sixth invalid PIN and beyond (§13.4.4.3.4 rule 3).
pub const PIN_PENALTY_LONG: Duration = Duration::from_secs(90);

/// How many invalid PINs are tolerated before the short penalty applies.
const PIN_ATTEMPTS_BEFORE_SHORT_PENALTY: u32 = 3;

/// How many invalid PINs before the long penalty applies.
const PIN_ATTEMPTS_BEFORE_LONG_PENALTY: u32 = 6;

/// The penalty owed after `attempts` invalid PINs.
///
/// The point of the escalation is that a brute-force search over an eight-digit hex PIN
/// becomes arithmetically impossible rather than merely slow: at ninety seconds a try,
/// the search space outlives the device.
pub const fn pin_penalty(attempts: u32) -> Option<Duration> {
    if attempts >= PIN_ATTEMPTS_BEFORE_LONG_PENALTY {
        Some(PIN_PENALTY_LONG)
    } else if attempts >= PIN_ATTEMPTS_BEFORE_SHORT_PENALTY {
        Some(PIN_PENALTY_SHORT)
    } else {
        None
    }
}

/// Which of the five phases the connection is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Exchanging the two-byte CMI message.
    Cmi,
    /// Establishing mutual trust.
    Hello,
    /// Agreeing on a SHIP version and message format.
    ProtocolHandshake,
    /// Exchanging PIN requirements.
    Pin,
    /// Data may flow; access-method queries run alongside it.
    DataExchange,
    /// A close has been announced and the connection is winding down.
    Closing,
    /// Finished, in either direction.
    Closed,
    /// Given up. The reason is reported as an [`Event::Aborted`].
    Aborted,
}

/// Something the application needs to know about.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// The peer's key is not yet trusted and the peer has been told to wait. Show the
    /// SKI to the user and answer with [`Handshake::set_trust`].
    TrustRequired,
    /// The peer is waiting for *its* user to approve this node's key.
    PeerAwaitingTrust {
        /// How long the peer says it will keep waiting.
        waiting: Duration,
    },
    /// The handshake finished; data exchange is open.
    Ready {
        /// The SHIP version both sides settled on.
        version: ShipVersion,
        /// The message format both sides settled on.
        format: String,
    },
    /// The peer reported its PIN requirement.
    PeerPinState(PinState),
    /// The peer proved it holds this node's PIN (§12.5).
    ///
    /// Worth acting on rather than logging: it is a *second factor*, and §12.5 makes the
    /// first peer to present one since a factory default eligible for the trust that lets
    /// it act as a SHIP commissioning tool. Answer it with
    /// [`TrustStore::award_pin_trust`](crate::runtime::TrustStore::award_pin_trust), which
    /// applies the once-only rule because only a store that outlives the connection can.
    PeerPinVerified,
    /// This node's PIN was **not** sent, because the peer is not trusted enough (§12.5).
    ///
    /// "the SHIP node PIN SHALL NOT be transmitted if the public key of the corresponding
    /// communication partner has a user trust level that is less than '32'". The connection
    /// carries on and the peer keeps data exchange restricted, which looks exactly like
    /// having no PIN at all — so this says which it was.
    PinWithheld {
        /// What the peer is trusted at, which was not enough.
        level: TrustLevel,
    },
    /// This node's PIN input went to the peer. Discard any copy of the PIN (§12.5).
    PinSent,
    /// The peer says the PIN it was sent is wrong.
    PinRejected,
    /// The peer sent a wrong PIN.
    ///
    /// Count it where it outlives the connection, and hand the count to the next handshake
    /// as [`HandshakeConfig::invalid_pins`]: §13.4.4.3.4 forbids a reconnection to weaken
    /// the penalty.
    PeerPinInvalid {
        /// How many invalid PINs the peer has now sent, earlier connections included.
        attempts: u32,
    },
    /// The peer supplied its access methods.
    PeerAccessMethods(AccessMethods),
    /// The peer's `hello` announced the state of its key material (SHIP §12.1.3.4).
    ///
    /// Compare it with what is stored for this peer: a higher counter means its
    /// certificate has changed, and [`Handshake::request_key_material`] asks for the
    /// rest once data exchange opens.
    PeerKeyMaterialCounter {
        /// What the peer announced.
        update_counter: u16,
    },
    /// The peer sent its key material.
    ///
    /// It has already been acknowledged; what to do with it is
    /// [`PeerKeys::apply`](super::PeerKeys::apply)'s answer, and the curve to pass is
    /// the one this connection's TLS negotiated.
    PeerKeyMaterial(KeyMaterialState),
    /// The peer asked for this node's key material, which has been sent.
    PeerAskedForKeyMaterial {
        /// The counter the peer says it holds.
        known_update_counter: u16,
    },
    /// The connection is finished or was given up.
    Aborted(AbortReason),
}

/// Why a handshake ended early.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AbortReason {
    /// A timer expired.
    #[error("timeout in the {0:?} phase")]
    Timeout(Phase),
    /// A message arrived that the current state does not allow.
    #[error("unexpected message in the {0:?} phase")]
    UnexpectedMessage(Phase),
    /// The version or format the peer selected is not one this node offered.
    #[error("protocol selection mismatch")]
    SelectionMismatch,
    /// The peer's key was refused locally.
    #[error("trust refused locally")]
    TrustRejected,
    /// The peer refused this node's key.
    #[error("peer refused trust")]
    PeerAborted,
    /// The peer ended the connection with a `connectionClose` (§13.4.8), and said why.
    ///
    /// [`ConnectionCloseReason::RemovedConnection`] means the peer has dropped this node
    /// from its trusted devices; [`ConnectionCloseReason::Unspecific`] is a temporary
    /// disconnection, a restart for one.
    #[error("closed by the peer ({0:?})")]
    PeerClosed(ConnectionCloseReason),
    /// This node closed the connection.
    #[error("closed locally")]
    Closed,
}

/// An error in driving the state machine, as opposed to a protocol-level abort.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HandshakeError {
    /// The handshake has already finished or aborted.
    #[error("the handshake is no longer running (phase {0:?})")]
    NotRunning(Phase),
}

/// The state of one side of a SHIP handshake.
#[derive(Debug)]
pub struct Handshake {
    role: Role,
    config: HandshakeConfig,
    phase: Phase,
    trust: Trust,

    hello_local_ready: bool,
    hello_remote_ready: bool,
    /// The waiting time the peer announced last, capped at [`HELLO_LIMIT`].
    hello_peer_waiting: Duration,
    /// Whether one more `hello` may still arrive after this node has moved on: the answer
    /// to a prolongation request that crossed the local approval.
    late_hello: bool,

    /// What the server offered, kept to compare against the client's confirmation.
    proposed: Option<MessageProtocolHandshake>,
    negotiated: Option<(ShipVersion, String)>,

    /// When the outstanding `keyMaterialState` was sent, for the resend of §12.1.3.2.
    key_material_sent_at: Option<Duration>,
    key_material_resent: bool,

    local_pin_state: PinState,
    peer_pin_state: Option<PinState>,
    peer_pin_busy: bool,
    /// The PIN to send when the peer asks for one.
    peer_pin: Option<HeldPin>,
    invalid_pins: u32,

    timers: Timers,
    outbox: VecDeque<ShipMessage>,
    events: VecDeque<Event>,
}

/// A peer's PIN waiting to be asked for, which no log is to see.
#[derive(Clone)]
pub(crate) struct HeldPin(pub(crate) String);

impl core::fmt::Debug for HeldPin {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Default)]
struct Timers {
    cmi: Option<Duration>,
    wait_for_ready: Option<Duration>,
    send_prolongation: Option<Duration>,
    prolongation_reply: Option<Duration>,
    wait: Option<Duration>,
    /// The absolute end of the hello phase, [`HELLO_LIMIT`].
    hello_limit: Option<Duration>,
    /// The brute-force penalty of §13.4.4.3.4; `inputPermission` is `busy` while it runs.
    pin_penalty: Option<Duration>,
    /// The close handshake's `maxTime`.
    close: Option<Duration>,
    /// Waiting for a `keyMaterialStateResponse` (§12.1.3.2).
    key_material: Option<Duration>,
}

impl Timers {
    fn earliest(&self) -> Option<Duration> {
        [
            self.cmi,
            self.wait_for_ready,
            self.send_prolongation,
            self.prolongation_reply,
            self.wait,
            self.hello_limit,
            self.pin_penalty,
            self.close,
            self.key_material,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn clear_hello(&mut self) {
        self.hello_limit = None;
        self.wait_for_ready = None;
        self.send_prolongation = None;
        self.prolongation_reply = None;
    }
}

impl Handshake {
    /// Starts a handshake. A client's CMI message is queued at once.
    ///
    /// `now` is a reading of a monotonic clock; every later call must pass a value from
    /// the same clock. Nothing here reads the clock itself, which is what lets tests
    /// drive years of timeouts in microseconds.
    pub fn new(role: Role, config: HandshakeConfig, trust: Trust, now: Duration) -> Self {
        let local_pin_state = match config.pin {
            PinRequirement::None => PinState::None,
            PinRequirement::Required(_) => PinState::Required,
            PinRequirement::Optional(_) => PinState::Optional,
        };
        let invalid_pins = config.invalid_pins;
        let mut hs = Self {
            role,
            config,
            phase: Phase::Cmi,
            trust,
            hello_local_ready: false,
            hello_remote_ready: false,
            hello_peer_waiting: Duration::ZERO,
            late_hello: false,
            proposed: None,
            negotiated: None,
            key_material_sent_at: None,
            key_material_resent: false,
            local_pin_state,
            peer_pin_state: None,
            peer_pin_busy: false,
            peer_pin: None,
            invalid_pins,
            timers: Timers::default(),
            outbox: VecDeque::new(),
            events: VecDeque::new(),
        };
        // §13.4.3: the client speaks first, and the server answers.
        if role == Role::Client {
            hs.outbox.push_back(ShipMessage::Cmi);
        }
        hs.timers.cmi = Some(now + hs.config.cmi_timeout);
        hs
    }

    /// The phase the connection is in.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// True once SPINE messages may be exchanged.
    pub fn is_ready_for_data(&self) -> bool {
        matches!(self.phase, Phase::DataExchange | Phase::Closing)
    }

    /// The SHIP version and message format both sides agreed on.
    pub fn negotiated(&self) -> Option<&(ShipVersion, String)> {
        self.negotiated.as_ref()
    }

    /// The SHIP version both sides settled on, once the handshake has got that far.
    pub fn ship_version(&self) -> Option<ShipVersion> {
        self.negotiated.as_ref().map(|(version, _)| *version)
    }

    /// The peer's PIN requirement, once it has reported one.
    pub fn peer_pin_state(&self) -> Option<PinState> {
        self.peer_pin_state
    }

    /// The next message to put on the wire.
    pub fn poll_transmit(&mut self) -> Option<ShipMessage> {
        self.outbox.pop_front()
    }

    /// The next thing that happened.
    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called, if ever.
    pub fn poll_timeout(&self) -> Option<Duration> {
        self.timers.earliest()
    }

    /// Delivers what the node now thinks of the peer's key.
    ///
    /// During the hello phase this is the decision the peer is waiting for. Until data
    /// exchange opens it is also a revocation: a key that was trusted and no longer is
    /// aborts the handshake. Afterwards only the level is taken up; ending an open
    /// connection is [`close`](Self::close).
    pub fn set_trust(&mut self, trust: Trust, now: Duration) -> Result<(), HandshakeError> {
        self.running()?;
        let withdrawn =
            matches!(self.trust, Trust::Trusted(_)) && !matches!(trust, Trust::Trusted(_));
        self.trust = trust;
        match self.phase {
            // Evaluated when the hello phase is entered.
            Phase::Cmi => {}
            Phase::Hello | Phase::ProtocolHandshake | Phase::Pin if withdrawn => {
                self.abort(AbortReason::TrustRejected);
            }
            Phase::Hello if !self.hello_local_ready && trust != Trust::Pending => {
                self.announce_hello(now);
            }
            _ => {}
        }
        Ok(())
    }

    fn running(&self) -> Result<(), HandshakeError> {
        match self.phase {
            Phase::Aborted | Phase::Closed => Err(HandshakeError::NotRunning(self.phase)),
            _ => Ok(()),
        }
    }

    /// Announces a connection termination (SHIP §13.4.8).
    ///
    /// The close is a handshake of its own: `connectionClose{announce}` goes out, the
    /// peer confirms, and only then is the connection finished. `max_time` is what the
    /// peer is told it has to answer in, and it is also how long this waits — a peer that
    /// has already gone cannot confirm anything, and a node that waited for a
    /// confirmation that will never come would hold the socket forever. When it expires,
    /// [`handle_timeout`](Self::handle_timeout) finishes the close.
    ///
    /// Announcing it matters: without it a peer cannot tell a deliberate shutdown from a
    /// network failure, and will keep retrying against a node that has gone on purpose.
    ///
    /// Before data exchange there is no such message (§13.4.8.1), and the handshake aborts
    /// the way its current phase says.
    pub fn close(&mut self, reason: ConnectionCloseReason, max_time: Duration, now: Duration) {
        match self.phase {
            Phase::Closed | Phase::Aborted | Phase::Closing => return,
            Phase::DataExchange => {}
            _ => return self.abort(AbortReason::Closed),
        }
        self.phase = Phase::Closing;
        self.timers.close = Some(now + max_time);
        self.outbox
            .push_back(ShipMessage::End(EndMessage::ConnectionClose(
                ConnectionClose {
                    phase: Some(ConnectionClosePhase::Announce),
                    max_time: Some(max_time.as_millis().min(u128::from(u32::MAX)) as u32),
                    reason: Some(reason),
                },
            )));
    }

    /// Supplies the peer's PIN, as a person entered it or a QR code carried it.
    ///
    /// It goes out as soon as the peer asks for one and is ready to check it, which may be
    /// now, later in the handshake, or after data exchange has opened with a peer whose PIN
    /// is optional. A peer that requires its PIN holds the handshake in [`Phase::Pin`] for
    /// [`PIN_WAIT`] while somebody finds it.
    ///
    /// Returns whether it went now. §12.5: "the SHIP node PIN SHALL NOT be transmitted if
    /// the public key of the corresponding communication partner has a user trust level that
    /// is less than '32'", which is reported as [`Event::PinWithheld`]. The PIN is discarded
    /// once sent, so a wrong one is not repeated.
    pub fn send_pin(&mut self, pin: impl Into<String>, now: Duration) -> bool {
        self.peer_pin = Some(HeldPin(pin.into()));
        self.try_send_pin(now)
    }

    fn try_send_pin(&mut self, now: Duration) -> bool {
        let asked = matches!(self.phase, Phase::Pin | Phase::DataExchange)
            && matches!(
                self.peer_pin_state,
                Some(PinState::Required | PinState::Optional)
            );
        if !asked || self.peer_pin_busy || self.peer_pin.is_none() {
            return false;
        }
        let level = self.trust.level();
        if !level.permits_pin_transmission() {
            self.events.push_back(Event::PinWithheld { level });
            return false;
        }
        let pin = self
            .peer_pin
            .take()
            .map(|HeldPin(pin)| super::PinValue(pin));
        self.control(ControlMessage::ConnectionPinInput(ConnectionPinInput {
            pin,
        }));
        self.events.push_back(Event::PinSent);
        if self.phase == Phase::Pin {
            self.timers.wait = Some(now + PIN_WAIT);
        }
        true
    }

    /// Announces `keys` as this node's key material (SHIP §12.1.3.2).
    ///
    /// Called when a certificate update begins or completes, and answered by the peer with a
    /// `keyMaterialStateResponse`. If none arrives within
    /// [`STATE_RESPONSE_TIMEOUT`](super::STATE_RESPONSE_TIMEOUT) the message goes again;
    /// if the second attempt is also unanswered the connection is given up, because a
    /// peer that will not acknowledge a certificate update is a peer that will stop being
    /// able to talk to this node when the transition ends.
    ///
    /// Before data exchange opens nothing is sent; the peer is answered from `keys` when it
    /// asks.
    pub fn send_key_material(&mut self, keys: super::OwnKeys, now: Duration) {
        self.config.key_material = Some(keys);
        self.transmit_key_material(now);
    }

    fn transmit_key_material(&mut self, now: Duration) {
        let Some(message) = self
            .config
            .key_material
            .as_ref()
            .map(super::OwnKeys::to_message)
        else {
            return;
        };
        if !self.is_ready_for_data() {
            return;
        }
        self.outbox
            .push_back(ShipMessage::Control(ControlMessage::KeyMaterialState(
                message,
            )));
        self.key_material_sent_at = Some(now);
        self.key_material_resent = false;
        self.timers.key_material = Some(now + super::STATE_RESPONSE_TIMEOUT);
    }

    /// Asks the peer for its key material (SHIP §12.1.3.4).
    ///
    /// `known_update_counter` is what this node has stored for the peer. Sending it lets
    /// the peer answer only when it has something newer — and settles the race where both
    /// ends decide to talk about certificates at once.
    pub fn request_key_material(&mut self, known_update_counter: u16) {
        if !self.is_ready_for_data() {
            return;
        }
        self.outbox.push_back(ShipMessage::Control(
            ControlMessage::KeyMaterialStateRequest(KeyMaterialStateRequest {
                known_update_counter: Some(known_update_counter),
            }),
        ));
    }

    /// The key material this connection has announced, or answers with.
    pub fn key_material(&self) -> Option<&super::OwnKeys> {
        self.config.key_material.as_ref()
    }

    /// Whether a `keyMaterialState` is still waiting to be acknowledged.
    pub fn key_material_outstanding(&self) -> bool {
        self.key_material_sent_at.is_some()
    }

    /// How many invalid PINs this peer has sent, earlier connections included.
    pub fn invalid_pins(&self) -> u32 {
        self.invalid_pins
    }

    /// Whether a brute-force penalty is in force, so `inputPermission` reads `busy`.
    pub fn pin_penalty_active(&self) -> bool {
        self.timers.pin_penalty.is_some()
    }

    /// Asks the peer for the addresses it can be reached at (SHIP §13.4.6).
    ///
    /// Only meaningful once data exchange is running, and — per the SHIP implementation
    /// guide §2.1 — it must never stall SPINE traffic while the answer is outstanding.
    pub fn request_access_methods(&mut self) {
        if self.is_ready_for_data() {
            self.outbox
                .push_back(ShipMessage::Control(ControlMessage::AccessMethodsRequest(
                    Default::default(),
                )));
        }
    }

    /// Feeds a received message into the state machine.
    pub fn handle_message(
        &mut self,
        message: ShipMessage,
        now: Duration,
    ) -> Result<(), HandshakeError> {
        self.running()?;
        use ControlMessage as C;
        use Phase as P;
        use ShipMessage as M;
        // What each phase accepts. Everything else is the last arm.
        match (self.phase, message) {
            (P::Cmi, M::Cmi) => {
                if self.role == Role::Server {
                    self.outbox.push_back(M::Cmi);
                }
                self.enter_hello(now);
            }
            (P::Hello, M::Control(C::ConnectionHello(hello))) => self.on_hello(hello, now),
            (P::ProtocolHandshake, M::Control(C::ConnectionHello(_))) if self.late_hello => {
                self.late_hello = false;
            }
            (P::ProtocolHandshake, M::Control(C::MessageProtocolHandshake(message))) => {
                self.on_protocol_handshake(message, now);
            }
            // The peer has given up and is closing; it is owed no answer. The client has
            // already moved on when the server refuses its confirmation.
            (P::ProtocolHandshake | P::Pin, M::Control(C::MessageProtocolHandshakeError(_))) => {
                self.end(P::Aborted, AbortReason::PeerAborted)
            }
            (P::Pin | P::DataExchange | P::Closing, M::Control(C::ConnectionPinState(state))) => {
                self.on_pin_state(state, now)
            }
            (P::Pin | P::DataExchange | P::Closing, M::Control(C::ConnectionPinInput(input))) => {
                self.on_pin_input(input, now)
            }
            (P::Pin | P::DataExchange | P::Closing, M::Control(C::ConnectionPinError(_))) => {
                // SME_PIN_STATE_ASK_OK discards it: there is no PIN outstanding.
                if matches!(
                    self.peer_pin_state,
                    Some(PinState::Required | PinState::Optional)
                ) {
                    self.events.push_back(Event::PinRejected);
                }
            }
            (P::Pin, M::Control(_)) => {}
            (P::DataExchange | P::Closing, M::Control(control)) => self.on_control(control, now),
            // SPINE payload is the caller's business.
            (P::DataExchange | P::Closing, M::Data(_)) => {}
            (P::DataExchange | P::Closing, M::End(EndMessage::ConnectionClose(close))) => {
                self.on_close(close);
            }
            (phase, _) => self.abort(AbortReason::UnexpectedMessage(phase)),
        }
        Ok(())
    }

    /// Gives up on a frame that decodes to no SHIP message, as on one that is out of place.
    pub fn handle_malformed(&mut self) -> Result<(), HandshakeError> {
        self.running()?;
        self.abort(AbortReason::UnexpectedMessage(self.phase));
        Ok(())
    }

    /// Advances timers. Call at or after the instant [`poll_timeout`](Self::poll_timeout)
    /// reported.
    pub fn handle_timeout(&mut self, now: Duration) -> Result<(), HandshakeError> {
        self.running()?;

        // The timers whose expiry gives the handshake up, in whichever phase armed them.
        // §13.4.4.1.3, READY_TIMEOUT and PENDING_TIMEOUT alike: waiting for a user is not
        // an exemption, because a pending node whose peer is ready has retired its own
        // Wait-For-Ready-Timer (see `on_hello`).
        let timers = &mut self.timers;
        let given_up = [
            &mut timers.cmi,
            &mut timers.wait,
            &mut timers.wait_for_ready,
            &mut timers.prolongation_reply,
            &mut timers.hello_limit,
        ]
        .into_iter()
        .any(|timer| expired(timer, now));
        if given_up {
            self.abort(AbortReason::Timeout(self.phase));
            return Ok(());
        }
        if expired(&mut self.timers.send_prolongation, now) {
            self.send_prolongation_request(now);
        }
        if expired(&mut self.timers.close, now) {
            // §13.4.8: the peer was given `maxTime` to confirm and did not.
            self.end(Phase::Closed, AbortReason::Closed);
            return Ok(());
        }
        if expired(&mut self.timers.key_material, now) {
            // §12.1.3.2: resend once, then give up on this connection and try a fresh one.
            if self.key_material_resent {
                self.key_material_sent_at = None;
                self.key_material_resent = false;
                self.abort(AbortReason::Timeout(Phase::DataExchange));
                return Ok(());
            }
            self.key_material_resent = true;
            if let Some(message) = self
                .config
                .key_material
                .as_ref()
                .map(super::OwnKeys::to_message)
            {
                self.outbox
                    .push_back(ShipMessage::Control(ControlMessage::KeyMaterialState(
                        message,
                    )));
                self.key_material_sent_at = Some(now);
                self.timers.key_material = Some(now + super::STATE_RESPONSE_TIMEOUT);
            }
        }
        if expired(&mut self.timers.pin_penalty, now) {
            // §13.4.4.3.5: the penalty is over, so input is permitted again.
            self.send_pin_state();
            if self.phase == Phase::Pin {
                self.timers.wait = Some(now + PIN_WAIT);
            }
        }
        Ok(())
    }

    fn control(&mut self, message: ControlMessage) {
        self.outbox.push_back(ShipMessage::Control(message));
    }

    // ---- Hello ----------------------------------------------------------------

    fn enter_hello(&mut self, now: Duration) {
        self.timers.cmi = None;
        self.phase = Phase::Hello;
        self.timers.hello_limit = Some(now + HELLO_LIMIT);
        self.announce_hello(now);
    }

    /// Enters the basic state the local trust decision asks for, and tells the peer.
    fn announce_hello(&mut self, now: Duration) {
        match self.trust {
            // §12.3.2: "if the 'user trust' is less than '8', the communication SHALL be
            // aborted", whatever the caller called it.
            Trust::Trusted(level) if level.permits_communication() => self.hello_local_ready = true,
            Trust::Pending => self.events.push_back(Event::TrustRequired),
            _ => return self.abort(AbortReason::TrustRejected),
        }
        self.timers.send_prolongation = None;
        self.late_hello = self.timers.prolongation_reply.take().is_some();
        if !self.hello_remote_ready {
            self.timers.wait_for_ready = Some(now + self.config.hello_init);
        }
        self.send_hello_update(now);
        self.try_finish_hello(now);
    }

    /// The common procedure for sending an SME "hello" update message (§13.4.4.1.3).
    ///
    /// `waiting` is what is left of the Wait-For-Ready-Timer, and absent when it is not
    /// running. The key-material counter rides along for a node that takes part in
    /// certificate updates (§12.1.3.4): it is how a peer notices, in the first phase of a
    /// new connection, that this node's certificate has changed.
    fn send_hello_update(&mut self, now: Duration) {
        let hello = ConnectionHello {
            phase: Some(if self.hello_local_ready {
                ConnectionHelloPhase::Ready
            } else {
                ConnectionHelloPhase::Pending
            }),
            waiting: self
                .timers
                .wait_for_ready
                .map(|at| millis(at.saturating_sub(now))),
            key_material_state: self.config.key_material.as_ref().map(|keys| {
                ConnectionHelloKeyMaterialState {
                    update_counter: Some(keys.update_counter()),
                }
            }),
            ..Default::default()
        };
        self.control(ControlMessage::ConnectionHello(hello));
    }

    fn on_hello(&mut self, hello: ConnectionHello, now: Duration) {
        // §12.1.3.4: the counter rides in every connection establishment, which is how a
        // node that has been switched off learns its stored key material is stale.
        if let Some(update_counter) = hello
            .key_material_state
            .as_ref()
            .and_then(|state| state.update_counter)
        {
            self.events
                .push_back(Event::PeerKeyMaterialCounter { update_counter });
        }

        let waiting = hello
            .waiting
            .map(|ms| Duration::from_millis(u64::from(ms)).min(HELLO_LIMIT));
        match hello.phase {
            Some(ConnectionHelloPhase::Ready) => {
                self.hello_remote_ready = true;
                if !self.hello_local_ready {
                    // PENDING_LISTEN rules 1 and 2. A `ready` without a `waiting` leaves a
                    // pending node nothing to prolong. One with it ends this node's own
                    // Wait-For-Ready-Timer: what is waited on from now is the peer's
                    // patience, which the prolongation requests keep up.
                    let Some(waiting) = waiting else {
                        return self.abort(AbortReason::UnexpectedMessage(Phase::Hello));
                    };
                    self.timers.wait_for_ready = None;
                    self.arm_prolongation(waiting, now);
                }
                self.try_finish_hello(now);
            }
            // A `ready` is not taken back (§13.4.4.1.3, switching between basic states).
            Some(ConnectionHelloPhase::Pending) if !self.hello_remote_ready => {
                if hello.prolongation_request == Some(true) {
                    self.grant_prolongation();
                    self.send_hello_update(now);
                }
                if let Some(waiting) = waiting {
                    self.events.push_back(Event::PeerAwaitingTrust { waiting });
                    if !self.hello_local_ready {
                        self.arm_prolongation(waiting, now);
                    }
                }
            }
            Some(ConnectionHelloPhase::Aborted) => self.abort(AbortReason::PeerAborted),
            _ => self.abort(AbortReason::UnexpectedMessage(Phase::Hello)),
        }
    }

    /// Arms the Send-Prolongation-Request-Timer of a pending node (§13.4.4.1.3).
    ///
    /// The node still in `pending` is the one holding the connection up, so it is the one
    /// that asks, `T_hello_prolong_waiting_gap` before the *peer's* Wait-For-Ready-Timer
    /// expires. Below `T_hello_prolong_thr_inc` it does not ask, which stops a peer from
    /// driving the exchange with near-zero waits. The peer then gives up by itself, and if
    /// it does not this node does, because nothing else here would be waiting for anything.
    fn arm_prolongation(&mut self, waiting: Duration, now: Duration) {
        self.hello_peer_waiting = waiting;
        self.timers.prolongation_reply = None;
        self.timers.send_prolongation = None;
        if waiting >= T_HELLO_PROLONG_THR_INC {
            self.timers.send_prolongation = Some(now + waiting - T_HELLO_PROLONG_WAITING_GAP);
        } else if self.timers.wait_for_ready.is_none() {
            self.timers.prolongation_reply = Some(now + waiting + T_HELLO_PROLONG_WAITING_GAP);
        }
    }

    /// PENDING_TIMEOUT rule 2: `phase` and `prolongationRequest`, and nothing else.
    fn send_prolongation_request(&mut self, now: Duration) {
        self.control(ControlMessage::ConnectionHello(ConnectionHello {
            phase: Some(ConnectionHelloPhase::Pending),
            prolongation_request: Some(true),
            ..Default::default()
        }));
        self.timers.prolongation_reply = Some(now + self.hello_peer_waiting);
    }

    /// Accepts a prolongation request: the Wait-For-Ready-Timer **increases** by
    /// `T_hello_inc`, on top of what is left of it (§13.4.4.1.3).
    ///
    /// Requests are accepted up to [`HELLO_LIMIT`], past which the timer runs down.
    fn grant_prolongation(&mut self) {
        if let Some(at) = self.timers.wait_for_ready {
            let extended = at + self.config.hello_init;
            if self
                .timers
                .hello_limit
                .is_none_or(|limit| extended <= limit)
            {
                self.timers.wait_for_ready = Some(extended);
            }
        }
    }

    fn try_finish_hello(&mut self, now: Duration) {
        if self.hello_local_ready && self.hello_remote_ready {
            self.timers.clear_hello();
            self.enter_protocol_handshake(now);
        }
    }

    // ---- Protocol handshake ---------------------------------------------------

    fn enter_protocol_handshake(&mut self, now: Duration) {
        self.phase = Phase::ProtocolHandshake;
        self.timers.wait = Some(now + self.config.wait_timer);
        if self.role == Role::Client {
            let ShipVersion { major, minor } = self.config.max_version;
            self.outbox.push_back(ShipMessage::Control(
                ControlMessage::MessageProtocolHandshake(MessageProtocolHandshake {
                    handshake_type: Some(ProtocolHandshakeType::AnnounceMax),
                    version: Some(MessageProtocolHandshakeVersion {
                        major: Some(major),
                        minor: Some(minor),
                    }),
                    formats: Some(MessageProtocolFormats {
                        format: Some(
                            self.config
                                .formats
                                .iter()
                                .map(|f| MessageProtocolFormat(f.clone()))
                                .collect(),
                        ),
                    }),
                }),
            ));
        }
    }

    fn on_protocol_handshake(&mut self, msg: MessageProtocolHandshake, now: Duration) {
        self.timers.wait = None;

        match self.role {
            Role::Server if self.proposed.is_none() => {
                if msg.handshake_type != Some(ProtocolHandshakeType::AnnounceMax) {
                    return self.abort(AbortReason::UnexpectedMessage(Phase::ProtocolHandshake));
                }
                let Some(version) = self.select_version(&msg) else {
                    return self.abort(AbortReason::SelectionMismatch);
                };
                let Some(format) = self.select_format(&msg) else {
                    return self.abort(AbortReason::SelectionMismatch);
                };
                let selection = MessageProtocolHandshake {
                    handshake_type: Some(ProtocolHandshakeType::Select),
                    version: Some(MessageProtocolHandshakeVersion {
                        major: Some(version.major),
                        minor: Some(version.minor),
                    }),
                    formats: Some(MessageProtocolFormats {
                        format: Some(vec![MessageProtocolFormat(format.clone())]),
                    }),
                };
                self.proposed = Some(selection.clone());
                self.negotiated = Some((version, format));
                self.outbox.push_back(ShipMessage::Control(
                    ControlMessage::MessageProtocolHandshake(selection),
                ));
                self.timers.wait = Some(now + self.config.wait_timer);
            }
            Role::Server => {
                // The client's confirmation must be byte-for-byte what we proposed.
                if self.proposed.as_ref() != Some(&msg) {
                    return self.abort(AbortReason::SelectionMismatch);
                }
                self.enter_pin(now);
            }
            Role::Client => {
                if msg.handshake_type != Some(ProtocolHandshakeType::Select) {
                    // CLIENT_LISTEN_CHOICE 1.b: a valid protocol handshake message with
                    // the wrong type is a failed verification, not an unexpected message.
                    return self.abort(AbortReason::SelectionMismatch);
                }
                let Some(version) = msg
                    .version
                    .as_ref()
                    .and_then(|v| Some(ShipVersion::new(v.major?, v.minor?)))
                    .filter(|v| self.supports_version(*v))
                else {
                    return self.abort(AbortReason::SelectionMismatch);
                };
                let formats = msg
                    .formats
                    .as_ref()
                    .and_then(|f| f.format.as_ref())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let [only] = formats else {
                    return self.abort(AbortReason::SelectionMismatch);
                };
                if !self.config.formats.iter().any(|f| f == &only.0) {
                    return self.abort(AbortReason::SelectionMismatch);
                }
                self.negotiated = Some((version, only.0.clone()));
                // Echoing the server's message back confirms the choice.
                self.outbox.push_back(ShipMessage::Control(
                    ControlMessage::MessageProtocolHandshake(msg),
                ));
                self.enter_pin(now);
            }
        }
    }

    /// The highest version both sides speak.
    ///
    /// SHIP §13.4.4.2.2 requires every node to support all versions from 1.0 up to its
    /// own maximum, so the common maximum is simply the lower of the two.
    fn select_version(&self, msg: &MessageProtocolHandshake) -> Option<ShipVersion> {
        let peer = msg
            .version
            .as_ref()
            .and_then(|v| Some(ShipVersion::new(v.major?, v.minor?)))?;
        let ours = self.config.max_version;
        let chosen = peer.min(ours);
        (chosen.major >= 1).then_some(chosen)
    }

    fn supports_version(&self, version: ShipVersion) -> bool {
        version.major >= 1 && version <= self.config.max_version
    }

    /// The first format this node prefers that the peer also offers.
    fn select_format(&self, msg: &MessageProtocolHandshake) -> Option<String> {
        let peer = msg.formats.as_ref()?.format.as_ref()?;
        self.config
            .formats
            .iter()
            .find(|ours| peer.iter().any(|theirs| &theirs.0 == *ours))
            .cloned()
    }

    // ---- PIN ------------------------------------------------------------------

    fn enter_pin(&mut self, now: Duration) {
        self.phase = Phase::Pin;
        self.timers.wait = Some(now + self.config.wait_timer);
        if self.config.pin != PinRequirement::None {
            // What an earlier connection earned is still owed (§13.4.4.3.4).
            self.timers.pin_penalty = pin_penalty(self.invalid_pins).map(|penalty| now + penalty);
        }
        self.send_pin_state();
    }

    /// The common procedure to send the PIN requirement (§13.4.4.3.5.1).
    ///
    /// `inputPermission` is present exactly when a PIN can be sent, and reads `busy` while
    /// a brute-force penalty is running.
    fn send_pin_state(&mut self) {
        let input_permission = match self.local_pin_state {
            PinState::Required | PinState::Optional => Some(if self.pin_penalty_active() {
                PinInputPermission::Busy
            } else {
                PinInputPermission::Ok
            }),
            _ => None,
        };
        self.control(ControlMessage::ConnectionPinState(ConnectionPinState {
            pin_state: Some(self.local_pin_state),
            input_permission,
        }));
    }

    fn on_pin_state(&mut self, state: ConnectionPinState, now: Duration) {
        // SME_PIN_STATE_ASK_OK: "SHALL silently discard".
        if matches!(self.peer_pin_state, Some(PinState::None | PinState::PinOk)) {
            return;
        }
        // ASK_PROCESS rule 1: the connection closes if the two elements do not agree.
        let pin_state = match (state.pin_state, state.input_permission) {
            (Some(asks @ (PinState::Required | PinState::Optional)), Some(_)) => asks,
            (Some(open @ (PinState::None | PinState::PinOk)), None) => open,
            _ => return self.abort(AbortReason::UnexpectedMessage(self.phase)),
        };
        self.peer_pin_state = Some(pin_state);
        self.peer_pin_busy = state.input_permission == Some(PinInputPermission::Busy);
        self.events.push_back(Event::PeerPinState(pin_state));
        self.try_send_pin(now);
        self.try_finish_pin(now);
    }

    fn on_pin_input(&mut self, input: ConnectionPinInput, now: Duration) {
        let expected = match (&self.config.pin, self.local_pin_state) {
            (
                PinRequirement::Required(pin) | PinRequirement::Optional(pin),
                PinState::Required | PinState::Optional,
            ) => pin,
            // SME_PIN_STATE_CHECK_OK: there is nothing to check, and nothing to say.
            _ => return,
        };
        if self.pin_penalty_active() {
            // CHECK_BUSY_WAIT: answered with the requirement, neither verified nor counted.
            // Verifying it would let an attacker keep guessing through the penalty.
            return self.send_pin_state();
        }
        // §13.4.4.3.2: the verification SHALL NOT be case-sensitive.
        let valid = input.pin.is_some_and(|pin| {
            constant_time_eq(
                expected.to_ascii_uppercase().as_bytes(),
                pin.0.to_ascii_uppercase().as_bytes(),
            )
        });
        if valid {
            self.local_pin_state = PinState::PinOk;
            self.invalid_pins = 0;
            // §12.5: proving it holds the PIN earns the peer a *second factor* trust. How
            // much is the store's to say, so the fact is reported and not decided here.
            self.events.push_back(Event::PeerPinVerified);
            self.send_pin_state();
        } else {
            self.invalid_pins = self.invalid_pins.saturating_add(1);
            self.events.push_back(Event::PeerPinInvalid {
                attempts: self.invalid_pins,
            });
            self.control(ControlMessage::ConnectionPinError(ConnectionPinError {
                error: Some(super::ConnectionPinErrorError(1)),
            }));
            if let Some(penalty) = pin_penalty(self.invalid_pins) {
                self.timers.pin_penalty = Some(now + penalty);
                self.send_pin_state();
            }
        }
        self.try_finish_pin(now);
    }

    /// The common procedure to enable data exchange (§13.4.4.3.5.2): neither side's
    /// requirement is `required`, and the peer has reported its own.
    ///
    /// Until then the phase is bounded: by the Wait-Timer while the peer has said nothing,
    /// and by [`PIN_WAIT`] from the last step after that.
    fn try_finish_pin(&mut self, now: Duration) {
        if self.phase != Phase::Pin || self.peer_pin_state.is_none() {
            return;
        }
        let held = Some(PinState::Required);
        if Some(self.local_pin_state) == held || self.peer_pin_state == held {
            self.timers.wait = Some(now + PIN_WAIT);
            return;
        }
        self.timers.wait = None;
        self.phase = Phase::DataExchange;
        if let Some((version, format)) = self.negotiated.clone() {
            self.events.push_back(Event::Ready { version, format });
        }
    }

    // ---- Control dispatch and shutdown ----------------------------------------

    fn on_control(&mut self, control: ControlMessage, now: Duration) {
        match control {
            ControlMessage::AccessMethodsRequest(_) => {
                // The implementation guide §2.1 is explicit: answer at once and never
                // let this exchange hold up SPINE traffic in either direction.
                self.outbox
                    .push_back(ShipMessage::Control(ControlMessage::AccessMethods(
                        AccessMethods {
                            id: self.config.ship_id.clone(),
                            dns_sd_m_dns: Some(AccessMethodsDnsSdMDns::default()),
                            dns: None,
                        },
                    )));
            }
            ControlMessage::AccessMethods(methods) => {
                self.events.push_back(Event::PeerAccessMethods(methods));
            }
            ControlMessage::KeyMaterialState(state) => {
                // §12.1.3.3: acknowledge within twenty seconds. The response says the
                // message arrived and nothing about whether the keys were taken up —
                // that decision belongs to the trust store, and the peer is not told.
                self.outbox.push_back(ShipMessage::Control(
                    ControlMessage::KeyMaterialStateResponse(KeyMaterialStateResponse {
                        accept: Some(true),
                    }),
                ));
                self.events.push_back(Event::PeerKeyMaterial(state));
            }
            ControlMessage::KeyMaterialStateResponse(_) => {
                self.key_material_sent_at = None;
                self.key_material_resent = false;
                self.timers.key_material = None;
            }
            ControlMessage::KeyMaterialStateRequest(request) => {
                // §12.1.3.4: answer only when what we hold differs from what the peer
                // says it has, which is also what settles the race with an unsolicited
                // announcement crossing the request.
                let known = request.known_update_counter.unwrap_or(0);
                let ours = self
                    .config
                    .key_material
                    .as_ref()
                    .map(super::OwnKeys::update_counter);
                if ours.is_some_and(|ours| ours != known) {
                    self.transmit_key_material(now);
                }
                self.events.push_back(Event::PeerAskedForKeyMaterial {
                    known_update_counter: known,
                });
            }
            // The SHIP commissioning family is out of scope: the Installation
            // Requirements Annex A.6 does not require it.
            _ => {}
        }
    }

    fn on_close(&mut self, close: ConnectionClose) {
        match close.phase {
            Some(ConnectionClosePhase::Announce) => {
                self.outbox
                    .push_back(ShipMessage::End(EndMessage::ConnectionClose(
                        ConnectionClose {
                            phase: Some(ConnectionClosePhase::Confirm),
                            ..Default::default()
                        },
                    )));
                let reason = close.reason.unwrap_or(ConnectionCloseReason::Unspecific);
                self.end(Phase::Closed, AbortReason::PeerClosed(reason));
            }
            Some(ConnectionClosePhase::Confirm) => self.end(Phase::Closed, AbortReason::Closed),
            None => self.abort(AbortReason::UnexpectedMessage(self.phase)),
        }
    }

    /// Gives the handshake up, telling the peer in the way the current phase defines.
    ///
    /// A server answers a wrong opening message with its own CMI (§13.4.3, rule 2.2.1).
    /// The hello phase has the `aborted` hello, with no other element (§13.4.4.1.3); the
    /// protocol handshake has an error message with a number (§13.4.4.2.3, Table 15); the
    /// others just close.
    fn abort(&mut self, reason: AbortReason) {
        match self.phase {
            Phase::Cmi
                if self.role == Role::Server
                    && matches!(reason, AbortReason::UnexpectedMessage(_)) =>
            {
                self.outbox.push_back(ShipMessage::Cmi);
            }
            Phase::Hello => self.control(ControlMessage::ConnectionHello(ConnectionHello {
                phase: Some(ConnectionHelloPhase::Aborted),
                ..Default::default()
            })),
            Phase::ProtocolHandshake => {
                let error = match reason {
                    AbortReason::Timeout(_) => 1,
                    AbortReason::SelectionMismatch => 3,
                    _ => 2,
                };
                self.control(ControlMessage::MessageProtocolHandshakeError(
                    MessageProtocolHandshakeError {
                        error: Some(super::MessageProtocolHandshakeErrorError(error)),
                    },
                ));
            }
            _ => {}
        }
        self.end(Phase::Aborted, reason);
    }

    /// Stops, saying nothing more to the peer than what is already queued.
    fn end(&mut self, phase: Phase, reason: AbortReason) {
        self.phase = phase;
        self.timers = Timers::default();
        self.events.push_back(Event::Aborted(reason));
    }
}

fn millis(d: Duration) -> u32 {
    d.as_millis().min(u128::from(u32::MAX)) as u32
}

fn expired(slot: &mut Option<Duration>, now: Duration) -> bool {
    match *slot {
        Some(deadline) if now >= deadline => {
            *slot = None;
            true
        }
        _ => false,
    }
}
