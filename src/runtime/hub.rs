//! One node, several peers: the connection table and the event loop over it.
//!
//! There is *one* [`Engine`], because there is one device with one set of features, one
//! subscription list and one set of bindings; and there are several connections, one per
//! peer. The [`Hub`] joins the two. It listens and dials, runs every TLS and SHIP handshake
//! off the loop so that a slow or unapproved peer holds nothing else up, asks the
//! application when a peer needs a trust decision, routes each datagram the engine produces
//! to the peer it addresses, runs the opening discovery so an application hears about a
//! peer only once it knows what that peer is, resolves double connections (SHIP §12.2.3),
//! keeps idle connections alive with the pings §10.4 asks for, dials remembered peers back,
//! and drives the clock — the engine's deadlines, the SHIP timers, and whatever the
//! application asked to be woken for.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use core::time::Duration;
//! use std::net::SocketAddr;
//! use eebus::runtime::{Hub, HubEvent, Node, TrustStore};
//!
//! # let node: Node = unimplemented!();
//! # let engine: eebus::spine::Engine = unimplemented!();
//! let mut hub = Hub::new(node, engine);
//! hub.listen("0.0.0.0:4712").await?;                 // the household end listens…
//! hub.dial("192.0.2.10:4712".parse::<SocketAddr>()?); // …and a control box is dialled
//!
//! loop {
//!     match hub.next().await? {
//!         HubEvent::TrustRequested { peer, .. } => hub.approve(peer.ski), // or show it
//!         HubEvent::PeerDiscovered { device, .. } => println!("found {}", device.as_str()),
//!         HubEvent::Spine(event) => { /* hand it to a use case */ }
//!         HubEvent::Disconnected { ski, .. } => println!("lost {ski}"),
//!         HubEvent::Tick => { /* a timer the application asked for */ }
//!         HubEvent::PeerKeysUpdated { .. } => { /* persist the trust store */ }
//!         _ => {}
//!     }
//! }
//! # }
//! ```

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use std::net::SocketAddr;

use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::model::{AddressDevice, Datagram, MsgCounter};
use crate::ship::{AbortReason, CURVE_SECP256R1, ConnectionCloseReason, Resolution, Ski};
use crate::spine::{Engine, SpineEvent};

use super::Awaiting;
use super::connection::{ConnectionError, ShipConnection, TrustReporter};
use super::keepalive::{self, KeepAlive};
use super::node::{Endpoint, Node};
use super::reconnect::reconnect_delay_for;
#[cfg(all(feature = "mdns", feature = "pairing"))]
use super::trust::PairedUnit;

/// How long a connection may be idle before a keep-alive ping goes out.
///
/// SHIP §10.4 asks for a ping at least every fifty seconds; going lower wastes radio time on a
/// battery-powered peer, going higher risks a NAT dropping the flow.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(50);

/// How long a ping may go unanswered before the connection counts as dead (§10.4).
pub const PONG_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a peer is given to confirm a `connectionClose` (§13.4.8).
pub const CLOSE_MAX_TIME: Duration = Duration::from_secs(2);

/// How long output for one peer may wait without the socket taking any of it.
///
/// A peer that stops reading fills its socket buffers and then takes nothing. It costs no
/// other connection anything — the hub writes to every peer as it can, never to one at a
/// time — but it is not a peer the node is talking to, and after this long it is dropped
/// as [`Disconnect::Unresponsive`]. The same order as [`PONG_TIMEOUT`]: a peer that cannot
/// take one frame in the time it may take to answer a ping is not answering pings either.
pub const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How many connections one hub holds at once, unless told otherwise.
///
/// SHIP sets no cap. Handshakes in progress count as well as connections held; past the
/// cap a new connection is refused and existing peers keep being served. Raise it with
/// [`Hub::set_max_connections`] on a gateway that serves more.
pub const DEFAULT_MAX_CONNECTIONS: usize = 16;

/// How many connections to the *same* peer a hub tolerates.
///
/// Two is not a mistake: SHIP §12.2.3 exists precisely because two nodes that discover
/// each other at the same moment both dial, and the second connection is legitimate
/// until arbitration settles it. A third is not something the protocol produces.
pub const MAX_CONNECTIONS_PER_PEER: usize = 2;

/// How long each transport step of a connection may take: the TCP connect of a dial, and
/// then TLS plus the WebSocket upgrade of every connection, dialled or accepted.
///
/// None of them has a timer of its own. A peer that is switched off, or behind a firewall
/// that drops rather than refuses, would hold a dial for the operating system's timeout;
/// a device that opens a socket and then says nothing would hold an accept slot for ever,
/// with no key, no pairing and no SKI. The SHIP handshake that follows has timers of its
/// own and is not covered by this.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How many peers may be waiting on a trust decision at once.
///
/// A peer in SHIP `hello: pending` holds a slot for up to four minutes, longer with
/// prolongation. Past four, a peer is answered `hello: aborted` at once (try again later).
pub const MAX_PENDING_TRUST: usize = 4;

/// How long a connection has to last before the redial backoff starts over.
///
/// Reaching data exchange proves little: a peer that opens and closes at once, for want of
/// a slot or because it is restarting in a loop, would otherwise be dialled as fast as it
/// hangs up. §13.4.8.1.2 asks that an immediate reconnection "SHOULD be avoided".
pub const STABLE_AFTER: Duration = Duration::from_secs(60);

/// How long the newer of two connections to a peer is given to show that it is in use,
/// before the older one is closed regardless (§12.2.3).
///
/// Shorter than the three seconds after which the peer starts arbitrating by itself.
const HANDOVER_TIME: Duration = Duration::from_secs(2);

/// How many pairing requests are kept while the paired unit protects its place.
#[cfg(all(feature = "mdns", feature = "pairing"))]
const MAX_HELD_REQUESTS: usize = 4;

/// How many untrusted peers seen on the network a hub remembers the address of.
///
/// Enough to hold every device on a large installation between "found" and "approved";
/// bounded because mDNS is unauthenticated and the list is filled by whoever announces.
#[cfg(feature = "mdns")]
const MAX_SIGHTINGS: usize = 64;

/// The most nodes dialled at a time on the strength of an announced SHIP ID alone.
#[cfg(feature = "mdns")]
const MAX_UNPROVED: usize = 8;

/// Why a connection ended.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Disconnect {
    /// The peer closed it, or the socket failed.
    Remote,
    /// The peer closed it with `removedConnection` (SHIP §13.4.8.1.1): it has dropped this
    /// node from its trusted devices.
    ///
    /// The hub stops dialling it. The trust this node has in the peer is untouched, because
    /// that is this node's user's to withdraw; [`Hub::remember`] dials again, and so does
    /// the peer connecting by itself, after which it is an ordinary peer once more.
    Removed,
    /// A keep-alive ping went unanswered, or the peer stopped taking what this node sends:
    /// [`MAX_OUTBOX`](super::MAX_OUTBOX) messages waited for it, or none moved for
    /// [`WRITE_STALL_TIMEOUT`].
    Unresponsive,
    /// The peer named a SPINE device address that is not its own to use: it restated a
    /// different one than this connection is bound to, claimed one another connection
    /// holds, or claimed **this node's own**. Routing is by that address, so any of the
    /// three would misdeliver datagrams. Two devices sharing a vendor and serial produce
    /// all three without any malice, and the third — the peer's address colliding with
    /// ours — is the one that collision produces most directly.
    AddressConflict,
    /// This node closed it.
    Local,
}

/// Which end opened a connection, and where the other end is.
///
/// Carried by the events about a connection that has not yet reached the peer's SPINE
/// address — a trust request, a failed handshake — because until then the socket address
/// is all there is to name it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The peer dialled this node.
    Accepted {
        /// The address it dialled from.
        from: SocketAddr,
    },
    /// This node dialled the peer.
    Dialed {
        /// The address it was dialled at.
        address: SocketAddr,
    },
}

impl Origin {
    /// The peer's socket address, whichever end dialled.
    pub fn address(&self) -> SocketAddr {
        match self {
            Origin::Accepted { from } => *from,
            Origin::Dialed { address } => *address,
        }
    }
}

impl core::fmt::Display for Origin {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Origin::Accepted { from } => write!(f, "accepted from {from}"),
            Origin::Dialed { address } => write!(f, "dialled at {address}"),
        }
    }
}

/// A connection [`Hub::adopt`] would not take, handed back with the reason.
///
/// The connection is still open and still the caller's: close it, hand it somewhere else,
/// or drop it. It comes back boxed because a [`ShipConnection`] is two kilobytes and
/// every ordinary call would otherwise carry that on the stack.
#[derive(Debug)]
pub struct Refused {
    reason: ConnectionError,
    ski: Ski,
    connection: Box<ShipConnection>,
}

impl Refused {
    /// Why the hub would not take it.
    ///
    /// [`ConnectionError::SelfConnection`] or [`ConnectionError::TooManyConnections`];
    /// the second covers both the overall cap and SHIP §8.1's per-direction reservation.
    pub fn reason(&self) -> &ConnectionError {
        &self.reason
    }

    /// The peer the connection proved, which TLS established before it was refused.
    pub fn ski(&self) -> Ski {
        self.ski
    }

    /// Takes the connection back.
    pub fn into_connection(self) -> Box<ShipConnection> {
        self.connection
    }
}

impl core::fmt::Display for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "the connection to {} was refused: {}",
            self.ski, self.reason
        )
    }
}

impl std::error::Error for Refused {}

/// Something that happened on one of the hub's connections.
// `SpineEvent` carries a payload; boxing it would make every match arm indirect for the
// sake of a stack frame nobody is short of.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum HubEvent {
    /// A peer this node has not approved has connected and is waiting for a decision.
    ///
    /// The peer has completed TLS — so the SKI is proven, not claimed — and has been told
    /// `hello: pending` (SHIP §13.4.4.1). Show the SKI to a user and answer with
    /// [`Hub::approve`] or [`Hub::refuse`]; until then the peer keeps the connection up
    /// for as long as its own SHIP timers allow, prolonging where it can, and nothing
    /// else on the hub waits for it. A peer approved some other way — the SKI added to
    /// the [`TrustStore`](super::TrustStore) directly, or scanned from a QR code — gets
    /// through just the same.
    TrustRequested {
        /// The peer, as its certificate proved it: both the SKI a user compares against
        /// the label and the fingerprint a QR code carries.
        peer: super::PendingPeer,
        /// Which end dialled, and where the peer is.
        origin: Origin,
    },
    /// A peer requires **its** PIN before it exchanges data, and this node has none for it.
    ///
    /// Ask the user for the PIN on the peer's label and answer with [`Hub::enter_pin`]
    /// within [`PIN_WAIT`](crate::ship::PIN_WAIT), or later: a PIN entered after the
    /// connection has timed out goes out on the next one.
    PinRequested {
        /// The peer.
        peer: super::PendingPeer,
        /// Which end dialled, and where the peer is.
        origin: Origin,
    },
    /// A peer says the PIN it was sent is wrong.
    PinRejected {
        /// The peer.
        ski: Ski,
    },
    /// A peer proved it holds this node's PIN (SHIP §12.5).
    ///
    /// A second factor, and §12.5 makes the *first* peer to present one since a factory
    /// default eligible to act as a SHIP commissioning tool. The hub has already applied
    /// that rule through [`TrustStore::award_pin_trust`](super::TrustStore::award_pin_trust);
    /// this reports what came of it, so a device can persist the store and show somebody
    /// which peer is now the commissioning tool.
    PinVerified {
        /// The peer.
        ski: Ski,
        /// What it is trusted at now. [`None`] if it is not in the trust store.
        level: Option<crate::ship::TrustLevel>,
    },
    /// This node's PIN was **not** sent to a peer, because §12.5 forbids it.
    ///
    /// "the SHIP node PIN SHALL NOT be transmitted if the public key of the corresponding
    /// communication partner has a user trust level that is less than '32'". From the
    /// peer's side this looks exactly like having no PIN at all — the connection carries on
    /// with data exchange restricted — so an installer watching a commissioning fail needs
    /// this to tell the two apart.
    PinWithheld {
        /// The peer.
        ski: Ski,
        /// What it is trusted at, which was not enough.
        level: crate::ship::TrustLevel,
    },
    /// A peer completed the SHIP handshake and is now connected.
    ///
    /// Once per peer: a second connection to a peer already connected (§12.2.3) is settled
    /// without a word, after which [`PeerDiscovered`](Self::PeerDiscovered) comes again.
    Connected {
        /// Its SKI.
        ski: Ski,
        /// The SHIP version the handshake settled on.
        ///
        /// Worth a line in a start-up log: the difference between 1.0 and 1.1 decides
        /// whether `accessMethods.id` is there to dial back with.
        version: Option<crate::ship::ShipVersion>,
    },
    /// A connection did not reach the data phase.
    ///
    /// A dial that found nobody, a TLS handshake that failed, a SHIP handshake the peer
    /// aborted or a trust decision that never came — and a hub with no room, which is
    /// [`ConnectionError::TooManyConnections`]. A remembered peer is dialled again on its
    /// backoff; anything else is the application's to retry.
    HandshakeFailed {
        /// Which end dialled, and where the peer is.
        origin: Origin,
        /// The peer, where the connection got far enough to prove one.
        ski: Option<Ski>,
        /// What went wrong.
        error: Arc<ConnectionError>,
    },
    /// A peer answered the opening discovery, so its device address and its use cases
    /// are now known.
    ///
    /// This is the event an application waits for: everything addressed in SPINE needs
    /// the device part, and until the peer has said what it is there is nothing to
    /// address.
    ///
    /// It comes again when a second connection to the same peer has been settled (§12.2.3),
    /// and then means the same as the first time: subscriptions and bindings start from
    /// nothing.
    PeerDiscovered {
        /// Its SKI.
        ski: Ski,
        /// Its SPINE device address.
        device: AddressDevice,
    },
    /// A peer announced a certificate update, and the trust store has followed it.
    ///
    /// SHIP §12.1.3: the SKIs a peer will use from now on arrive over the connection its
    /// current certificate secures, so the trust survives a renewal that would otherwise
    /// send an installer round the building. Both lists are already applied; the event is
    /// for an application that persists its trust store — which it should, or the next
    /// restart forgets the renewal.
    PeerKeysUpdated {
        /// The peer whose key material changed, by the SKI it goes by from now on.
        ski: Ski,
        /// SKIs now trusted for it.
        trusted: Vec<Ski>,
        /// SKIs no longer trusted for it.
        untrusted: Vec<Ski>,
    },
    /// The last connection to a peer ended.
    Disconnected {
        /// The peer that was on it.
        ski: Ski,
        /// Why.
        reason: Disconnect,
    },
    /// A SHIP node announced itself on the network, or changed what it announces.
    ///
    /// Reported by a [`browse`](Hub::browse). A trusted peer has already been remembered
    /// and is being dialled; an untrusted one is reported so a user can be shown it, and
    /// is dialled the moment [`Hub::approve`] names its SKI. Everything in the record is
    /// a claim until TLS proves the SKI.
    #[cfg(feature = "mdns")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
    Found {
        /// What was announced.
        peer: crate::mdns::Discovered,
        /// Whether this node already trusts it, by its SKI or by a certificate it has yet to
        /// present, and so has taken it up.
        trusted: bool,
    },
    /// A SHIP node withdrew its announcement, and has been dropped from the redial
    /// schedule.
    #[cfg(feature = "mdns")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
    Lost {
        /// The mDNS instance that has gone.
        instance: String,
        /// The SKI it was discovered under, where it was a remembered peer.
        ski: Option<Ski>,
    },
    /// A control unit paired itself through the SHIP Pairing Service.
    ///
    /// Its certificate is trusted from this moment, and a connection it makes reaches the
    /// data phase with nobody having compared a SKI (Pairing Service §10.2). Persist the
    /// trust store: this is a pairing, and losing it means an installer's visit.
    ///
    /// `displaced` is the unit this one replaced, if any. §10.3 permits exactly one at a
    /// time, so a replacement is also a revocation, and worth telling a user about.
    ///
    /// The unit's `ski` is [`None`] here and filled in when it connects — the request
    /// does not carry one (§10.2). A device that persists on this event alone therefore
    /// stores the pairing without it, which still admits the unit, because the
    /// fingerprint is what the trust rests on; persisting on [`Connected`](Self::Connected)
    /// as well is what records the whole of it.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    Paired {
        /// The unit now trusted.
        unit: PairedUnit,
        /// The unit it replaced.
        displaced: Option<PairedUnit>,
    },
    /// A pairing request addressed to this node was not honoured.
    ///
    /// Almost always an installer who mistyped the secret or scanned the wrong QR code,
    /// which is exactly the case the Pairing Service §5.5 expects to be corrected and
    /// re-announced — so this is worth showing, where a request for some *other* node is
    /// not reported at all.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    PairingRefused {
        /// The mDNS instance the request was announced under.
        instance: String,
        /// Why it was refused.
        error: crate::ship::pairing::PairingError,
    },
    /// A request made with [`Hub::request_pairing`] has done its work and is withdrawn: one
    /// connection with the device has held for fifteen minutes.
    ///
    /// Delete the stored request. §4.2 forbids announcing it again, "after reboot or other
    /// kinds of connection interruptions".
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    PairingSettled {
        /// The SHIP ID of the device that now trusts this node.
        ship_id: String,
    },
    /// The SPINE engine reported something.
    Spine(SpineEvent),
    /// A timer expired: either the engine's, or one the application asked for with
    /// [`Hub::wake_at`].
    Tick,
}

/// What a background task delivers to the loop.
enum Inbound {
    /// The listener accepted a socket; the hub decides whether to run it.
    Accepted(TcpStream),
    /// A handshake in progress is waiting for a person.
    PersonNeeded {
        id: u64,
        peer: super::PendingPeer,
        origin: Origin,
    },
    /// A handshake reached the data phase.
    Established {
        id: u64,
        connection: Box<ShipConnection>,
        origin: Origin,
    },
    /// A handshake did not.
    Failed {
        id: u64,
        origin: Origin,
        error: ConnectionError,
    },
    #[cfg(feature = "mdns")]
    Found(Box<crate::mdns::Discovered>),
    #[cfg(feature = "mdns")]
    Lost(String),
    /// A `_shippairing._tcp` request was announced or withdrawn.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    Pairing(crate::mdns::PairingEvent),
}

/// What woke the loop.
enum Wake {
    Inbound(Inbound),
    Frame((usize, Result<crate::ship::ShipMessage, ConnectionError>)),
    WriteFailed(usize, ConnectionError),
    Deadline,
}

/// One connection, and what the hub has learned over it.
#[derive(Debug)]
struct Link {
    /// The number its handshake got when its socket was opened: a higher one is more recent
    /// (§12.2.3), whichever finished its handshake first.
    id: u64,
    ski: Ski,
    connection: ShipConnection,
    /// Which end opened it, which is what SHIP §8.1's reservation counts.
    origin: Origin,
    /// The peer's SPINE device address, once its discovery has answered.
    device: Option<AddressDevice>,
    /// When the connection was established, for the redial backoff.
    opened: Duration,
    /// The last sign of life — a frame or an answered ping — for the keep-alive.
    last_seen: Duration,
    /// When the outstanding keep-alive ping went out.
    pinged_at: Option<Duration>,
    /// The discovery requests still outstanding, which have no device address to route
    /// by and so are routed by counter.
    bootstrap: Vec<MsgCounter>,
    /// Whether the peer has answered the opening discovery here.
    announced: bool,
    /// Whether this connection has already asked the peer for its key material.
    asked_for_keys: bool,
}

impl Link {
    /// Where the keep-alive stands at `now`; an answered ping counts as a sign of life.
    fn keepalive(&mut self, now: Duration) -> KeepAlive {
        let state = keepalive::check(
            self.pinged_at,
            self.connection.awaiting_pong(),
            now,
            PONG_TIMEOUT,
        );
        if state == KeepAlive::Answered {
            self.pinged_at = None;
            self.last_seen = now;
        }
        state
    }
}

/// A peer holding more than one connection, mid-arbitration (SHIP §12.2.3).
#[derive(Clone, Copy, Debug)]
struct Duplicate {
    ski: Ski,
    /// When more than one connection to this peer was first seen — what the
    /// three-second grace period is measured from.
    since: Duration,
    /// Whether this node has already put a ping down every connection.
    ///
    /// Without this the smaller-SKI side livelocks: it pings, both connections answer,
    /// and it has nothing left to do but ping again. §12.2.3 says it closes the older
    /// one itself, and this is what remembers that the round has been run.
    probed: bool,
    /// When there is next something to decide.
    next: Duration,
}

/// A peer this hub is expected to stay connected to.
#[derive(Clone, Debug)]
struct Known {
    ski: Ski,
    /// Where the application said it is. mDNS does not touch it.
    configured: Option<Endpoint>,
    /// Where mDNS says it is, and under which instance name. A withdrawal names the
    /// instance and nothing else.
    discovered: Option<(String, Endpoint)>,
    /// The SHIP ID it was taken up for, while it has not proved the certificate trusted for
    /// that ID. Its SKI is only a claim until then.
    unproved: Option<String>,
    /// How many attempts have failed since the last connection that lasted.
    attempts: u32,
    /// When to dial next, if it is not connected. [`None`] once the peer has said it
    /// removed this node.
    next_attempt: Option<Duration>,
    /// The handshake dialling it right now.
    dialing: Option<u64>,
}

impl Known {
    fn endpoints(&self) -> Vec<Endpoint> {
        let discovered = self.discovered.iter().map(|(_, endpoint)| endpoint);
        self.configured.iter().chain(discovered).cloned().collect()
    }
}

/// An untrusted peer seen on the network, kept so an approval can dial it.
#[derive(Clone, Debug)]
struct Sighting {
    ski: Ski,
    #[cfg_attr(not(feature = "mdns"), allow(dead_code))]
    ship_id: String,
    instance: String,
    endpoint: Endpoint,
}

/// A pairing request this node has on the air: `devZ`'s end of the Pairing Service.
#[cfg(all(feature = "mdns", feature = "pairing"))]
#[derive(Debug)]
struct Request {
    /// The device it asks for trust.
    ship_id: String,
    requester: crate::ship::pairing::Requester,
    /// Dropped with the request, which is what withdraws it.
    _announced: crate::mdns::AnnouncedPairing,
}

/// Why [`Hub::request_pairing`] could not ask a device for trust. Nothing is announced
/// then, and no device is trusted that was not before.
#[cfg(all(feature = "mdns", feature = "pairing"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RequestPairingError {
    /// The QR code is this node's own.
    #[error("the pairing request is addressed to this node itself")]
    OwnCode,
    /// The request could not be built.
    #[error(transparent)]
    Request(#[from] crate::ship::pairing::PairingError),
    /// There was no randomness for the nonce.
    #[error(transparent)]
    Random(#[from] crate::tls::TlsError),
    /// The request could not be announced.
    #[error(transparent)]
    Announce(#[from] crate::mdns::MdnsError),
}

/// `devA`'s end of the SHIP Pairing Service, and the §4.3 policy over it.
#[cfg(all(feature = "mdns", feature = "pairing"))]
#[derive(Debug)]
struct Pairing {
    receiver: crate::ship::pairing::Receiver,
    /// When the paired unit was last in SHIP message exchange.
    ///
    /// [`None`] means "not since this hub started", which is the same thing for §4.3's
    /// purposes: the rule is about a *continuously running* node that has been unable to
    /// reach its unit for fifteen minutes, and a hub that has just started has been
    /// unable to reach it for exactly as long as it has been running.
    last_exchange: Option<Duration>,
    /// Requests for this node that arrived while the gate was shut, by instance name.
    ///
    /// mDNS reports a request when it appears and not again while it stays, so one that is
    /// passed over is not seen a second time.
    held: Vec<(String, Vec<(String, String)>)>,
}

#[cfg(all(feature = "mdns", feature = "pairing"))]
impl Pairing {
    /// When `addCu` requests are processed again (Pairing Service §4.3).
    ///
    /// Not while the pairing is working, which is what stops a captured or malicious
    /// announcement breaking a pairing that is doing its job — the specification is
    /// explicit that this matters most when the secret is static. Again once the paired
    /// unit has been unreachable for [`REPLACEABLE_AFTER`](crate::ship::pairing::REPLACEABLE_AFTER),
    /// which is how a broken control unit gets replaced without a factory reset.
    fn accepts_at(&self, paired: bool) -> Duration {
        use crate::ship::pairing::REPLACEABLE_AFTER;
        if paired {
            self.last_exchange.unwrap_or(Duration::ZERO) + REPLACEABLE_AFTER
        } else {
            Duration::ZERO
        }
    }
}

/// A node's connections and the SPINE engine behind them.
#[derive(Debug)]
pub struct Hub {
    node: Arc<Node>,
    engine: Engine,
    links: Vec<Link>,
    clock: Instant,
    /// When the application asked to be woken.
    wake_at: Option<Duration>,
    /// Peers seen holding more than one connection, and how far arbitration has got.
    duplicates: Vec<Duplicate>,
    /// The most connections this hub will hold at once.
    max_connections: usize,
    /// Peers to dial back when the connection to them drops.
    known: Vec<Known>,
    /// Untrusted peers the network has announced, waiting on an approval.
    sightings: Vec<Sighting>,
    pending: VecDeque<HubEvent>,
    /// Which connection the loop polls first, rotated so that one busy peer cannot keep
    /// the others waiting behind it.
    turn: usize,
    /// What the background tasks deliver: accepted sockets, finished handshakes, trust
    /// requests, and what mDNS found.
    inbox: mpsc::UnboundedReceiver<Inbound>,
    inbox_tx: mpsc::UnboundedSender<Inbound>,
    /// Handshakes running in the background, counted against the cap — split by which
    /// end opened them, because SHIP §8.1 reserves a slot for each direction and a
    /// handshake that has not finished has already taken the socket it will need.
    in_flight_dialed: usize,
    in_flight_accepted: usize,
    /// Handshakes held in the SHIP pending state, waiting on a decision.
    ///
    /// Keyed by handshake, because that is what the outcome comes back with; the SKI is
    /// remembered so a failure can still name the peer. Bounded by [`MAX_PENDING_TRUST`]
    /// peers — an unapproved peer holds a connection slot on nobody's authority, so the
    /// number of them is not left to whoever is on the wire — with at most
    /// [`MAX_CONNECTIONS_PER_PEER`] handshakes each.
    awaiting_trust: Vec<(u64, Ski)>,
    /// The number the next background handshake gets.
    next_handshake: u64,
    /// The mDNS instance name this node's own announcement arrived under.
    ///
    /// Kept for one reason: a `Found` that was suppressed must have its `Lost` suppressed
    /// as well, or an application pairing the two sees a departure with no arrival.
    #[cfg(feature = "mdns")]
    own_instance: Option<String>,
    /// `devA`'s end of the SHIP Pairing Service, once an application has turned it on.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    pairing: Option<Pairing>,
    /// `devZ`'s end: the requests on the air, one per device.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    requests: Vec<Request>,
    /// Woken by the trust store, so a revocation withdraws a request at once.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    trust_changed: tokio::sync::watch::Receiver<u64>,
    /// The listener and browse tasks this hub owns, ended with it.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Hub {
    /// A hub serving `engine` over `node`'s connections.
    pub fn new(node: Node, engine: Engine) -> Self {
        let (inbox_tx, inbox) = mpsc::unbounded_channel();
        Self {
            #[cfg(all(feature = "mdns", feature = "pairing"))]
            trust_changed: node.trust_store().watch(),
            #[cfg(all(feature = "mdns", feature = "pairing"))]
            requests: Vec::new(),
            node: Arc::new(node),
            engine,
            links: Vec::new(),
            clock: Instant::now(),
            wake_at: None,
            duplicates: Vec::new(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            known: Vec::new(),
            sightings: Vec::new(),
            pending: VecDeque::new(),
            turn: 0,
            inbox,
            inbox_tx,
            in_flight_dialed: 0,
            in_flight_accepted: 0,
            awaiting_trust: Vec::new(),
            next_handshake: 0,
            #[cfg(feature = "mdns")]
            own_instance: None,
            #[cfg(all(feature = "mdns", feature = "pairing"))]
            pairing: None,
            tasks: Vec::new(),
        }
    }

    /// The node's identity and trust store.
    pub fn node(&self) -> &Node {
        &self.node
    }

    /// This node's SHIP ID.
    pub fn ship_id(&self) -> &str {
        self.node.ship_id()
    }

    /// This node's certificate fingerprint, which the Pairing Service identifies it by.
    pub fn fingerprint(&self) -> crate::ship::Fingerprint {
        self.node.fingerprint()
    }

    /// This node's SKI, which is what a peer is asked to trust.
    pub fn ski(&self) -> Ski {
        self.node.ski()
    }

    /// The SPINE engine, for publishing data and issuing reads and writes.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The SPINE engine, mutably.
    ///
    /// Anything queued on it goes out on the next [`next`](Self::next).
    pub fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }

    /// The hub's monotonic clock, in the form every sans-IO core in this crate takes.
    pub fn now(&self) -> Duration {
        self.clock.elapsed()
    }

    /// Asks to be woken at `at`, which [`next`](Self::next) answers with
    /// [`HubEvent::Tick`].
    ///
    /// This is how a use case's timers reach the event loop: an actor says when it next
    /// needs attention, and the hub folds that into its own deadlines. `at` is an instant
    /// on the same clock as [`now`](Self::now), not a delay.
    ///
    /// The earliest instant asked for wins, and it is cleared once it fires. An instant
    /// already in the past is not an error and does not starve the connections: the hub
    /// runs the timers and comes straight back, rather than reading with a zero-length
    /// timeout.
    pub fn wake_at(&mut self, at: Duration) {
        self.wake_at = Some(match self.wake_at {
            Some(existing) => existing.min(at),
            None => at,
        });
    }

    /// The peers currently connected, each once.
    pub fn peers(&self) -> impl Iterator<Item = Ski> + '_ {
        let links = &self.links;
        links
            .iter()
            .enumerate()
            .filter(|(index, link)| !links[..*index].iter().any(|l| l.ski == link.ski))
            .map(|(_, link)| link.ski)
    }

    /// The SPINE device address of a connected peer, once discovery has answered.
    pub fn device_of(&self, ski: &Ski) -> Option<&AddressDevice> {
        self.links.iter().find(|l| &l.ski == ski)?.device.as_ref()
    }

    /// The SHIP version negotiated with a connected peer.
    ///
    /// [`None`] when nothing is connected to that SKI, or when the handshake has not
    /// reached the protocol phase.
    pub fn ship_version(&self, ski: &Ski) -> Option<crate::ship::ShipVersion> {
        self.links
            .iter()
            .find(|l| &l.ski == ski)?
            .connection
            .ship_version()
    }

    /// The SKI a device address belongs to.
    pub fn ski_of(&self, device: &AddressDevice) -> Option<Ski> {
        self.links
            .iter()
            .find(|l| l.device.as_ref() == Some(device))
            .map(|l| l.ski)
    }

    // ---- pairing ---------------------------------------------------------------

    /// Approves a peer: adds its SKI to the trust store, lets a handshake waiting on it
    /// through, and dials it if the network has announced it.
    ///
    /// The answer to [`HubEvent::TrustRequested`], and to a [`HubEvent::Found`] that was
    /// not trusted. Adding the SKI to the [`TrustStore`](super::TrustStore) directly does
    /// the first two of those as well — the store is what the handshake watches — so an
    /// application that approves from a user interface thread needs only that; this is
    /// the same, plus the dial. Persist the store afterwards, or the approval is gone at
    /// the next restart.
    pub fn approve(&mut self, ski: Ski) {
        // This node's own SKI is not something a user can usefully approve, and a trust
        // store restored from disk may carry one. Refusing it here keeps it off the dial
        // list whatever the store says.
        if ski == self.node.ski() {
            return;
        }
        self.node.trust_store().trust(ski);
        if let Some(index) = self.sightings.iter().position(|s| s.ski == ski) {
            let sighting = self.sightings.remove(index);
            self.note_discovered(ski, sighting.instance, sighting.endpoint);
        }
    }

    /// Refuses a peer whose handshake is waiting on a decision.
    ///
    /// The other answer to [`HubEvent::TrustRequested`] and [`HubEvent::PinRequested`]: the peer is told `hello: aborted`
    /// and the connection ends, reported as [`HubEvent::HandshakeFailed`]. It says nothing
    /// about the future — the peer may dial again and be asked about again — and it does
    /// not forget a SKI already in the trust store; that is
    /// [`TrustStore::forget`](super::TrustStore::forget).
    pub fn refuse(&self, ski: Ski) {
        self.node.refuse_pairing(ski);
    }

    /// Supplies a peer's PIN, as a person read it off that peer's label or a QR code.
    ///
    /// The answer to [`HubEvent::PinRequested`]. It may be entered before the peer connects
    /// and while it is connected with restricted data exchange; it goes out when the peer
    /// asks for it. See [`Node::enter_pin`].
    pub fn enter_pin(&mut self, ski: Ski, pin: impl Into<String>) {
        let Some(link) = self.links.iter_mut().rev().find(|link| link.ski == ski) else {
            return self.node.enter_pin(ski, pin);
        };
        // A full queue shows on the link's next write.
        let _ = link.connection.queue_pin(pin);
    }

    // ---- opening connections ---------------------------------------------------

    /// Binds a listener and accepts on it for as long as the hub lives.
    ///
    /// Every socket accepted goes through [`accept`](Self::accept): TLS, the WebSocket
    /// upgrade and the SHIP handshake run in the background, and the outcome arrives as
    /// [`HubEvent::Connected`], [`HubEvent::TrustRequested`] or
    /// [`HubEvent::HandshakeFailed`]. Returns the address bound, which is what an mDNS
    /// announcement needs.
    ///
    /// Cancel-safe: cancelled before it returns, it leaves nothing bound.
    pub async fn listen(
        &mut self,
        address: impl ToSocketAddrs,
    ) -> Result<SocketAddr, ConnectionError> {
        let listener = self.node.listen(address).await?;
        let bound = listener.local_addr()?;
        let inbox = self.inbox_tx.clone();
        self.tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        if inbox.send(Inbound::Accepted(stream)).is_err() {
                            return;
                        }
                    }
                    // Out of descriptors, most likely. Spinning on the error would make
                    // it worse; a pause lets the load pass.
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        }));
        Ok(bound)
    }

    /// Dials a peer once, in the background.
    ///
    /// For an address that came from configuration rather than from discovery — a peer to
    /// dial once and see. The outcome arrives as [`HubEvent::Connected`],
    /// [`HubEvent::TrustRequested`] or [`HubEvent::HandshakeFailed`], and nothing on the
    /// hub waits for it. A peer that should be dialled *again* whenever the connection
    /// drops is [`remember`](Self::remember).
    pub fn dial(&mut self, endpoint: impl Into<Endpoint>) {
        self.spawn_dial(alloc::vec![endpoint.into()], None);
    }

    /// Runs the server side of the stack on an accepted socket, in the background.
    ///
    /// [`listen`](Self::listen) calls this for every socket it accepts; it is public for
    /// a listener the application owns. The outcome arrives as an event. A hub with no
    /// room — connections held plus handshakes running — drops the socket at once and
    /// reports [`ConnectionError::TooManyConnections`], so that a device dialling in
    /// repeatedly cannot displace the peers already served.
    pub fn accept(&mut self, stream: TcpStream) {
        let from = stream
            .peer_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let origin = Origin::Accepted { from };
        if !self.has_room_for(origin) {
            drop(stream);
            self.pending.push_back(HubEvent::HandshakeFailed {
                origin,
                ski: None,
                error: Arc::new(ConnectionError::TooManyConnections),
            });
            return;
        }
        self.in_flight_accepted += 1;
        let node = self.node.clone();
        let inbox = self.inbox_tx.clone();
        let id = self.handshake_id();
        tokio::spawn(async move {
            let report = reporter(&inbox, id, origin);
            let outcome = node.accept_reporting(stream, Some(report)).await;
            let _ = inbox.send(Inbound::outcome(id, origin, outcome));
        });
    }

    fn handshake_id(&mut self) -> u64 {
        self.next_handshake += 1;
        self.next_handshake
    }

    /// Adds a connection the caller established itself.
    ///
    /// Every connection this hub holds arrives here — the listener's, the dialler's and
    /// the application's alike — which is what makes it the place to state the invariants
    /// that must hold of *all* of them rather than of one path.
    ///
    /// # Errors
    ///
    /// Hands the connection back, with the reason, when the peer is this node itself
    /// ([`ConnectionError::SelfConnection`]), when the hub is already holding
    /// [`max_connections`](Self::max_connections) or has no slot left in this direction
    /// (SHIP §8.1, [`ConnectionError::TooManyConnections`]), or when a second connection
    /// to this peer already exists and is being arbitrated. The caller owns the refused
    /// connection and decides how to end it.
    pub fn adopt(&mut self, connection: ShipConnection) -> Result<Ski, Refused> {
        let id = self.handshake_id();
        self.adopt_from(id, connection, None)
    }

    /// [`adopt`](Self::adopt), knowing which end opened the connection.
    ///
    /// `origin` is [`None`] for a connection an application made itself and did not say
    /// how; it is then counted as a dialled one, which is the conservative reading of
    /// §8.1 — it leaves the accepting slot free.
    fn adopt_from(
        &mut self,
        id: u64,
        connection: ShipConnection,
        origin: Option<Origin>,
    ) -> Result<Ski, Refused> {
        let ski = connection.peer();
        let now = self.now();

        // A node is not its own peer; TLS cannot catch this, so it is refused here.
        if ski == self.node.ski() {
            return Err(Refused {
                reason: ConnectionError::SelfConnection,
                ski,
                connection: Box::new(connection),
            });
        }

        let origin = origin.unwrap_or(Origin::Dialed {
            address: SocketAddr::from(([0, 0, 0, 0], 0)),
        });

        // The peer may have changed keys since the tables last heard its name.
        if let Some(known) = self.node.trust_store().get(&ski) {
            self.rename(&known.keys.skis().collect::<Vec<_>>(), ski);
        }

        let to_this_peer = self.links.iter().filter(|l| l.ski == ski).count();
        if to_this_peer >= MAX_CONNECTIONS_PER_PEER || !self.has_slot_for(origin) {
            return Err(Refused {
                reason: ConnectionError::TooManyConnections,
                ski,
                connection: Box::new(connection),
            });
        }

        if to_this_peer > 0 && !self.duplicates.iter().any(|d| d.ski == ski) {
            self.duplicates.push(Duplicate {
                ski,
                since: now,
                probed: false,
                next: now,
            });
        }

        self.links.push(Link {
            id,
            ski,
            connection,
            origin,
            device: None,
            opened: now,
            last_seen: now,
            pinged_at: None,
            bootstrap: Vec::new(),
            announced: false,
            asked_for_keys: false,
        });
        // An update may have begun while this handshake ran.
        if let (Some(keys), Some(link)) = (self.node.current_key_material(), self.links.last_mut())
        {
            // A connection that cannot take it is found broken when it is next read.
            let _ = link.connection.queue_key_material(&keys);
        }
        let version = self
            .links
            .last()
            .and_then(|link| link.connection.ship_version());
        if to_this_peer == 0 {
            self.pending.push_back(HubEvent::Connected { ski, version });
        }
        if let Some(known) = self.known.iter_mut().find(|k| k.ski == ski) {
            known.next_attempt.get_or_insert(now);
        }
        self.start_discovery(self.links.len() - 1, now);
        Ok(ski)
    }

    /// Whether another handshake in this direction fits, under the cap and under
    /// SHIP §8.1's reservation.
    ///
    /// §8.1 is two rules. §623 caps the total. §628–631 then lets a node holding `x`
    /// connections spend at most `x-1` on ones it dialled — *"always reserve one connection
    /// for the TCP server port"* — and §632–635 says the same in reverse. The case the
    /// reservation is for is ordinary: a gateway that has dialled every peer it knows about
    /// must still be able to accept a Steuerbox.
    ///
    /// Handshakes still running count, because the socket is already spent. The reservation
    /// applies only above one connection, as both sentences say in their first clause;
    /// §624–627 describes a one-connection node separately.
    fn has_room_for(&self, origin: Origin) -> bool {
        let held = self.links.len() + self.in_flight_dialed + self.in_flight_accepted;
        if held >= self.max_connections {
            return false;
        }
        if self.max_connections <= 1 {
            return true;
        }
        let reserved = self.max_connections - 1;
        match origin {
            Origin::Dialed { .. } => self.dialed() < reserved,
            Origin::Accepted { .. } => self.accepted() < reserved,
        }
    }

    /// Whether an established connection fits, which is the same question without the
    /// handshake that produced it — it has finished, so it is no longer in flight.
    fn has_slot_for(&self, origin: Origin) -> bool {
        if self.links.len() >= self.max_connections {
            return false;
        }
        if self.max_connections <= 1 {
            return true;
        }
        let reserved = self.max_connections - 1;
        let held =
            |kind: fn(&Origin) -> bool| self.links.iter().filter(|l| kind(&l.origin)).count();
        match origin {
            Origin::Dialed { .. } => held(|o| matches!(o, Origin::Dialed { .. })) < reserved,
            Origin::Accepted { .. } => held(|o| matches!(o, Origin::Accepted { .. })) < reserved,
        }
    }

    /// Gives a finished handshake's in-flight slot back, in the direction it took one.
    fn release_in_flight(&mut self, origin: Origin) {
        match origin {
            Origin::Dialed { .. } => {
                self.in_flight_dialed = self.in_flight_dialed.saturating_sub(1)
            }
            Origin::Accepted { .. } => {
                self.in_flight_accepted = self.in_flight_accepted.saturating_sub(1)
            }
        }
    }

    /// Connections this node opened, held or being opened.
    fn dialed(&self) -> usize {
        self.links
            .iter()
            .filter(|l| matches!(l.origin, Origin::Dialed { .. }))
            .count()
            + self.in_flight_dialed
    }

    /// Connections this node accepted, held or being accepted.
    fn accepted(&self) -> usize {
        self.links
            .iter()
            .filter(|l| matches!(l.origin, Origin::Accepted { .. }))
            .count()
            + self.in_flight_accepted
    }

    /// Starts a dial in the background, looking for `expected` if it is a redial.
    ///
    /// Only that peer is accepted then. The addresses are tried in turn. The origin of the result names the one that
    /// answered, or the first where none did.
    fn spawn_dial(&mut self, endpoints: Vec<Endpoint>, expected: Option<Ski>) {
        let first = endpoints
            .iter()
            .find_map(|endpoint| endpoint.addresses.first())
            .copied()
            .unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)));
        let origin = Origin::Dialed { address: first };
        if !self.has_room_for(origin) {
            self.pending.push_back(HubEvent::HandshakeFailed {
                origin,
                ski: expected,
                error: Arc::new(ConnectionError::TooManyConnections),
            });
            if let Some(ski) = expected {
                self.defer_redial(&ski);
            }
            return;
        }
        self.in_flight_dialed += 1;
        let id = self.handshake_id();
        if let Some(known) = expected.and_then(|ski| self.known.iter_mut().find(|k| k.ski == ski)) {
            known.dialing = Some(id);
        }
        let node = self.node.clone();
        let inbox = self.inbox_tx.clone();
        tokio::spawn(async move {
            let mut origin = origin;
            let mut outcome = Err(ConnectionError::Timeout);
            for mut endpoint in endpoints {
                endpoint.ski = expected.or(endpoint.ski);
                match endpoint.open().await {
                    Ok((stream, address)) => {
                        origin = Origin::Dialed { address };
                        let report = reporter(&inbox, id, origin);
                        outcome = node
                            .connect_over_reporting(stream, &endpoint, Some(report))
                            .await;
                        break;
                    }
                    Err(error) => outcome = Err(error),
                }
            }
            let _ = inbox.send(Inbound::outcome(id, origin, outcome));
        });
    }

    // ---- peers to keep ---------------------------------------------------------

    /// Remembers a peer, so the hub dials it and dials it again when the link drops.
    ///
    /// This is what turns a discovered address into a connection that stays up: mDNS
    /// finds a `_ship._tcp` service and hands its SKI and address here, or an installer's
    /// configuration does. The hub dials it, and on a failure backs off from a second to
    /// two minutes, spread out by the peer's SKI so a building coming back from a power
    /// cut does not have every device dialling in the same instant.
    ///
    /// Only a trusted peer is worth remembering — an untrusted one will be held in the
    /// SHIP hello phase and time out — but the hub does not enforce that, because a user
    /// may be approving it while the connection is being made.
    ///
    /// **This node's own SKI is never remembered**, and the call answers `false`. A node
    /// that announces `_ship._tcp` and browses for it meets its own announcement, and an
    /// application driving its own browse reaches this function with it; dialling it
    /// either fails for ever against a port nothing serves, or succeeds and produces a
    /// connection to itself. Returns whether the peer was taken up.
    ///
    /// An endpoint given here is configuration: an mDNS announcement adds to it, and a
    /// withdrawn one takes nothing from it.
    pub fn remember(&mut self, ski: Ski, endpoint: impl Into<Endpoint>) -> bool {
        let Some(known) = self.known_or_new(ski) else {
            return false;
        };
        known.configured = Some(endpoint.into());
        self.redial_now(&ski);
        true
    }

    /// The schedule entry for a peer, created on first sight. [`None`] for this node itself.
    fn known_or_new(&mut self, ski: Ski) -> Option<&mut Known> {
        if ski == self.node.ski() {
            return None;
        }
        let index = match self.known.iter().position(|k| k.ski == ski) {
            Some(index) => index,
            None => {
                let now = self.now();
                self.known.push(Known {
                    ski,
                    configured: None,
                    discovered: None,
                    unproved: None,
                    attempts: 0,
                    next_attempt: Some(now),
                    dialing: None,
                });
                self.known.len() - 1
            }
        };
        self.known.get_mut(index)
    }

    /// Starts a peer's backoff over: there is a new reason to think it can be reached.
    fn redial_now(&mut self, ski: &Ski) {
        let now = self.now();
        if let Some(known) = self.known.iter_mut().find(|k| &k.ski == ski) {
            known.attempts = 0;
            known.next_attempt = Some(now);
        }
    }

    /// Takes up what mDNS says about a trusted peer.
    ///
    /// Only news shortens the backoff. A responder repeats itself, and a repetition is not
    /// a reason to dial, nor to bother a peer that has removed this node.
    fn note_discovered(&mut self, ski: Ski, instance: String, endpoint: Endpoint) {
        let Some(known) = self.known_or_new(ski) else {
            return;
        };
        let discovered = Some((instance, endpoint));
        if known.discovered != discovered {
            known.discovered = discovered;
            if known.next_attempt.is_some() {
                self.redial_now(&ski);
            }
        }
    }

    /// Remembers a peer mDNS found, if it is one this node trusts.
    ///
    /// [`browse`](Self::browse) does this for every announcement it sees; it is public
    /// for an application that runs its own browse. A trusted peer is dialled and kept
    /// dialled; an untrusted one is kept aside, and dialled the moment
    /// [`approve`](Self::approve) names it. Returns whether the peer was taken up.
    ///
    /// Everything in a TXT record is a claim rather than a fact — the SKI included. It
    /// becomes a fact when TLS proves the peer holds the matching key, which is why the
    /// hub checks what it connected to rather than what it was told.
    ///
    /// **This node's own announcement is ignored.** A node that announces and browses —
    /// which is the whole of a device's networking, and what [`browse`](Self::browse)
    /// recommends — sees itself, and its own SKI is the one TXT record whose claim is
    /// already known to be true. Neither remembered nor kept as a sighting, so it is
    /// never dialled and never offered to a user as something to pair with.
    #[cfg(feature = "mdns")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
    pub fn remember_discovered(&mut self, found: &crate::mdns::Discovered) -> bool {
        if found.ski == self.node.ski() {
            return false;
        }
        if found.addresses.is_empty() {
            return false;
        }
        let endpoint = Endpoint::from(found);
        // By the record, because a renewal may have given the peer a second SKI.
        if let Some(peer) = self.node.trust_store().get(&found.ski) {
            self.note_discovered(peer.ski(), found.instance.clone(), endpoint);
            return true;
        }
        self.set_aside(Sighting {
            ski: found.ski,
            ship_id: found.record.id.as_str().into(),
            instance: found.instance.clone(),
            endpoint,
        });
        self.take_up_expected();
        self.known
            .iter()
            .any(|k| k.ski == found.ski && k.unproved.is_some())
    }

    /// Keeps what mDNS said of a peer that is not to be dialled, until that changes.
    #[cfg(feature = "mdns")]
    fn set_aside(&mut self, sighting: Sighting) {
        self.sightings.retain(|s| s.ski != sighting.ski);
        if self.sightings.len() >= MAX_SIGHTINGS {
            self.sightings.remove(0);
        }
        self.sightings.push(sighting);
    }

    /// Stops dialling a node that is no longer trusted. mDNS reports a peer once, so where it
    /// is stays on hand for the day it is trusted again.
    #[cfg(feature = "mdns")]
    fn release(&mut self, ski: &Ski, ship_id: &str) {
        let Some(index) = self.known.iter().position(|k| &k.ski == ski) else {
            return;
        };
        if let Some((instance, endpoint)) = self.known.remove(index).discovered {
            self.set_aside(Sighting {
                ski: *ski,
                ship_id: ship_id.into(),
                instance,
                endpoint,
            });
        }
    }

    /// Dials the nodes on the network whose certificate is trusted and has not been seen yet.
    ///
    /// They are found by SHIP ID (Pairing Service §4.1), which anybody may announce, so the
    /// number taken up is bounded, and TLS decides whether one gets in.
    #[cfg(feature = "mdns")]
    fn take_up_expected(&mut self) {
        let store = self.node.trust_store().clone();
        let mut index = 0;
        while let Some(sighting) = self.sightings.get(index) {
            let unproved = self.known.iter().filter(|k| k.unproved.is_some()).count();
            if unproved >= MAX_UNPROVED || store.expected(&sighting.ship_id).is_none() {
                index += 1;
                continue;
            }
            let Sighting {
                ski,
                ship_id,
                instance,
                endpoint,
            } = self.sightings.remove(index);
            self.note_discovered(ski, instance, endpoint);
            if let Some(known) = self.known.iter_mut().find(|k| k.ski == ski) {
                known.unproved = Some(ship_id);
            }
        }
    }

    /// Drops what was dialled for a certificate that has since been presented, by this node
    /// or another, or is no longer trusted.
    #[cfg(feature = "mdns")]
    fn settle_unproved(&mut self) {
        let store = self.node.trust_store();
        let mut released = Vec::new();
        for known in &mut self.known {
            let Some(ship_id) = &known.unproved else {
                continue;
            };
            if store.is_trusted(&known.ski) {
                known.unproved = None;
            } else if store.expected(ship_id).is_none() && known.configured.is_none() {
                released.push((known.ski, ship_id.clone()));
            }
        }
        for (ski, ship_id) in released {
            self.release(&ski, &ship_id);
        }
    }

    /// Forgets where mDNS said a peer was, once the announcement is withdrawn.
    ///
    /// What [`crate::mdns::BrowseEvent::Lost`] carries is the instance, so this is how a
    /// withdrawal reaches the redial schedule. A peer known only from its announcement
    /// leaves the schedule; one the application [remembered](Self::remember) stays, at the
    /// address it was given. Returns the SKI that had been discovered under that name.
    #[cfg(feature = "mdns")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
    pub fn forget_discovered(&mut self, instance: &str) -> Option<Ski> {
        self.sightings.retain(|s| s.instance != instance);
        let known = self.known.iter_mut().find(|k| {
            k.discovered
                .as_ref()
                .is_some_and(|(name, _)| name == instance)
        })?;
        known.discovered = None;
        let ski = known.ski;
        self.known
            .retain(|k| k.configured.is_some() || k.discovered.is_some());
        Some(ski)
    }

    /// Closes every connection to a peer, with a `connectionClose` rather than a dropped
    /// socket. Returns how many were closed.
    ///
    /// SPINE IG §2.6.2's fourth escalation step, which the engine does not take on its own:
    /// §2.6.4 says one unresponsive use case is not a reason to drop a connection carrying
    /// others, and only the application knows which it has. The engine reports
    /// [`SpineEvent::RequestTimedOut`](crate::spine::SpineEvent); the decision arrives here.
    ///
    /// **A closed peer comes back.** Closing says nothing about the future, so a remembered
    /// peer is redialled on the usual backoff — which is what a wedged session needs.
    /// §2.6.3's *block the peer* is this and [`forget_peer`](Self::forget_peer), which stops
    /// the redials:
    ///
    /// ```no_run
    /// # fn example(hub: &mut eebus::runtime::Hub, ski: &eebus::ship::Ski) {
    /// use eebus::ship::ConnectionCloseReason;
    ///
    /// hub.forget_peer(ski);
    /// hub.close(ski, ConnectionCloseReason::RemovedConnection);
    /// # }
    /// ```
    ///
    /// Neither touches trust: a closed peer that dials back in is still approved, and
    /// [`TrustStore::forget`](super::TrustStore::forget) is the other decision. The close
    /// handshakes run off the loop, and the peer is reported as
    /// [`HubEvent::Disconnected`] with [`Disconnect::Local`].
    pub fn close(&mut self, ski: &Ski, reason: ConnectionCloseReason) -> usize {
        let (closing, kept): (Vec<Link>, Vec<Link>) = core::mem::take(&mut self.links)
            .into_iter()
            .partition(|link| &link.ski == ski);
        self.links = kept;
        let closed = closing.len();
        for link in closing {
            self.after_link(*ski, link.device, link.opened, Disconnect::Local);
            let connection = link.connection;
            tokio::spawn(async move { connection.close(reason, CLOSE_MAX_TIME).await });
        }
        closed
    }

    /// Stops dialling a peer. Any connection to it stays up — [`close`](Self::close) is
    /// what ends one, and the two together are §2.6.3's "block the peer".
    pub fn forget_peer(&mut self, ski: &Ski) {
        self.known.retain(|k| &k.ski != ski);
    }

    /// The peers the hub will dial, connected or not.
    pub fn remembered(&self) -> impl Iterator<Item = Ski> + '_ {
        self.known.iter().map(|k| k.ski)
    }

    /// Turns on `devA`'s end of the SHIP Pairing Service.
    ///
    /// From here on, [`browse_pairing`](Self::browse_pairing) evaluates every
    /// `_shippairing._tcp` request the network announces against the secret printed on
    /// this node's label, and an authentic one is trusted without asking anybody:
    /// [`HubEvent::Paired`]. This is what makes a metering control unit installable by an
    /// electrician who never sees either device's screen.
    ///
    /// The [`Receiver`](crate::ship::pairing::Receiver) carries the replay guard of §11,
    /// whose entries a device persists and restores — without that, a captured
    /// announcement replayed after a reboot is honoured again.
    ///
    /// ```no_run
    /// # fn example(hub: &mut eebus::runtime::Hub, mdns: &eebus::mdns::Mdns)
    /// #     -> Result<(), Box<dyn std::error::Error>> {
    /// use eebus::ship::pairing::{PairingSecret, Receiver};
    ///
    /// let secret = PairingSecret::from_hex("7A37DCF81BDB50F8E92CFA4160CCB3DE")?;
    /// let fingerprint = hub.node().fingerprint();
    /// hub.accept_pairing_requests(Receiver::new(hub.ship_id().to_string(), fingerprint, secret));
    /// hub.browse_pairing(mdns)?;
    /// # Ok(()) }
    /// ```
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    pub fn accept_pairing_requests(&mut self, receiver: crate::ship::pairing::Receiver) {
        self.pairing = Some(Pairing {
            receiver,
            last_exchange: None,
            held: Vec::new(),
        });
    }

    /// Stops evaluating pairing requests. The unit already paired stays trusted.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    pub fn refuse_pairing_requests(&mut self) {
        self.pairing = None;
    }

    /// The replay guard, whose entries are what to persist after a [`HubEvent::Paired`].
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    pub fn pairing_guard(&self) -> Option<&crate::ship::pairing::ReplayGuard> {
        self.pairing.as_ref().map(|p| p.receiver.guard())
    }

    /// Browses for `_shippairing._tcp` requests for as long as the hub lives.
    ///
    /// Requests are evaluated by [`accept_pairing_requests`](Self::accept_pairing_requests)'s
    /// receiver; without one, nothing is looked at. A request for another node is not
    /// reported — on a network with two energy managers each sees the other's — and one
    /// for this node that fails becomes [`HubEvent::PairingRefused`].
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    pub fn browse_pairing(
        &mut self,
        mdns: &crate::mdns::Mdns,
    ) -> Result<(), crate::mdns::MdnsError> {
        let browse = mdns.browse_pairing()?;
        let inbox = self.inbox_tx.clone();
        std::thread::Builder::new()
            .name("eebus-mdns-pairing".into())
            .spawn(move || {
                loop {
                    if inbox.is_closed() {
                        return;
                    }
                    let Some(event) = browse.recv_timeout(Duration::from_millis(500)) else {
                        continue;
                    };
                    if inbox.send(Inbound::Pairing(event)).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| {
                crate::mdns::MdnsError::Daemon(mdns_sd::Error::Msg(error.to_string()))
            })?;
        Ok(())
    }

    /// Evaluates one announced pairing request (Pairing Service §9), and acts on it.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    fn evaluate_pairing(&mut self, event: crate::mdns::PairingEvent) {
        use crate::mdns::PairingEvent;
        use crate::ship::pairing::PairingError;

        let now = self.now();
        let paired = self.node.trust_store().unit().is_some();
        let Some(pairing) = self.pairing.as_mut() else {
            return;
        };
        // A withdrawal is `devZ` saying the request is finished with. Nothing to undo: the
        // trust it established is trust, and §4.2 has the request disappear as soon as the
        // connection it asked for is working.
        let (PairingEvent::Announced { instance, .. } | PairingEvent::Withdrawn { instance }) =
            &event;
        pairing.held.retain(|(held, _)| held != instance);
        let PairingEvent::Announced { instance, pairs } = event else {
            return;
        };
        if now < pairing.accepts_at(paired) {
            if crate::ship::pairing::value_of(&pairs, "forId") == Some(self.node.ship_id()) {
                if pairing.held.len() >= MAX_HELD_REQUESTS {
                    pairing.held.remove(0);
                }
                pairing.held.push((instance, pairs));
            }
            return;
        }
        let request = match pairing.receiver.evaluate(&pairs) {
            Ok(request) => request,
            // Not addressed here. Silent by design: this is the ordinary case on any
            // network with more than one energy manager on it.
            Err(PairingError::NotForThisNode) => return,
            Err(error) => {
                self.pending
                    .push_back(HubEvent::PairingRefused { instance, error });
                return;
            }
        };
        // A request naming our own certificate (`devZ` is this node) authenticates
        // trivially and means nothing; it is ignored.
        if request.trust_par == self.node.fingerprint() {
            return;
        }
        let unit = PairedUnit::from_request(&request);
        // Every name the present unit's connection may go by, read before it is replaced.
        let store = self.node.trust_store();
        let former = store.unit().and_then(|unit| store.get(&unit.ski?));
        // A unit that re-pairs — a reboot, a fresh nonce — displaces "itself", which is
        // not a revocation and must not close its connection or be reported as one.
        let displaced = store
            .trust_unit(unit.clone())
            .filter(|previous| previous.fingerprint != unit.fingerprint);
        // §4.3: the pairing is now the one being protected, so it is what the fifteen
        // minutes are measured against — not the unit that was just replaced.
        if let Some(pairing) = self.pairing.as_mut() {
            pairing.last_exchange = Some(now);
        }
        let former = former.filter(|_| displaced.is_some());
        // §4.2 step 3: both ends dial, whichever finds the other first.
        self.take_up_expected();
        // Before the disconnection it causes.
        self.pending.push_back(HubEvent::Paired { unit, displaced });
        // A unit that has been displaced is gone: its connection is not authorised any
        // more, and leaving it up would let the old control unit keep writing limits.
        if let Some(former) = former {
            let ship_id = former.ship_id.unwrap_or_default();
            for ski in former.keys.skis() {
                self.release(&ski, &ship_id);
                self.close(&ski, ConnectionCloseReason::RemovedConnection);
            }
        }
    }

    /// Evaluates the requests held back, once the gate is open. Returns whether there were
    /// any.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    fn evaluate_held_requests(&mut self) -> bool {
        let now = self.now();
        let paired = self.node.trust_store().unit().is_some();
        let Some(pairing) = self.pairing.as_mut() else {
            return false;
        };
        if pairing.held.is_empty() || now < pairing.accepts_at(paired) {
            return false;
        }
        // One that is honoured shuts the gate again, and the rest go back to waiting.
        for (instance, pairs) in core::mem::take(&mut pairing.held) {
            self.evaluate_pairing(crate::mdns::PairingEvent::Announced { instance, pairs });
        }
        true
    }

    /// Notes that the paired control unit is reachable (Pairing Service §4.3, rule 1.b.ii).
    ///
    /// By SKI, not by the certificate it paired with: a unit that renews its certificate is
    /// the same unit.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    fn note_unit_exchange(&mut self, ski: &Ski, now: Duration) {
        if let Some(pairing) = self.pairing.as_mut() {
            let store = self.node.trust_store();
            let is_unit = store
                .unit()
                .and_then(|unit| unit.ski)
                .is_some_and(|unit| store.get(&unit).is_some_and(|peer| peer.keys.contains(ski)));
            if is_unit {
                pairing.last_exchange = Some(now);
            }
        }
    }

    /// Asks a device for trust: `devZ`'s end of the SHIP Pairing Service, a control unit's.
    ///
    /// Everything it takes comes off the device's QR code. The hub trusts the device's
    /// certificate, dials the device as soon as [`browse`](Self::browse) finds it, and
    /// announces a signed request that makes the device trust this node in return. The
    /// request stays up until one connection has held for fifteen minutes (§4.2), which is
    /// [`HubEvent::PairingSettled`].
    ///
    /// Until then the application stores the QR code, beside the trust store, and calls this
    /// again after a restart. Calling it again for the same SHIP ID is also how a mistyped
    /// secret is corrected (§5.5): the earlier request is withdrawn first.
    ///
    /// # Errors
    ///
    /// Where the request cannot be announced, a device that was not trusted before is not
    /// trusted afterwards.
    ///
    /// ```no_run
    /// # fn example(hub: &mut eebus::runtime::Hub, mdns: &mut eebus::mdns::Mdns, scanned: &str)
    /// #     -> Result<(), Box<dyn std::error::Error>> {
    /// use eebus::ship::pairing::PairingTarget;
    ///
    /// hub.request_pairing(mdns, PairingTarget::from_qr(&scanned.parse()?)?)?;
    /// # Ok(()) }
    /// ```
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    pub fn request_pairing(
        &mut self,
        mdns: &mut crate::mdns::Mdns,
        target: crate::ship::pairing::PairingTarget,
    ) -> Result<(), RequestPairingError> {
        use crate::ship::pairing::{Nonce, Requester};

        let ship_id: String = target.ship_id().as_str().into();
        if ship_id == self.node.ship_id() || target.fingerprint() == self.node.fingerprint() {
            return Err(RequestPairingError::OwnCode);
        }
        let mut nonce = [0; Nonce::LEN];
        crate::tls::random(&mut nonce)?;
        let announcement = target.request(
            self.node.ship_id(),
            self.node.fingerprint(),
            Nonce::from_bytes(nonce),
        )?;

        let known = self.node.trust_store().knows(&ship_id);
        // §5.5: the goodbye goes out before the request that corrects it.
        self.requests.retain(|request| request.ship_id != ship_id);
        // §4.2 step 1: trust, and a connection attempt, come before the announcement.
        let store = self.node.trust_store().clone();
        store.trust_certificate(ship_id.clone(), target.fingerprint());
        for link in &self.links {
            if link.connection.peer_fingerprint() == target.fingerprint() {
                store.admit(link.ski, &target.fingerprint());
            }
        }
        if let Some((ski, pin)) = target.pin() {
            self.node.enter_pin(ski, pin);
        }
        self.take_up_expected();
        // Also a device that once removed this node: the installer is standing in front of it.
        let mut skis = store.skis_of(&ship_id);
        let unproved = self
            .known
            .iter()
            .filter(|k| k.unproved.as_ref() == Some(&ship_id));
        skis.extend(unproved.map(|k| k.ski));
        for ski in skis {
            self.redial_now(&ski);
        }
        self.redial(self.now());

        match mdns.announce_pairing(&announcement) {
            Ok(announced) => {
                self.requests.push(Request {
                    ship_id,
                    requester: Requester::new(announcement),
                    _announced: announced,
                });
                Ok(())
            }
            Err(error) => {
                if !known {
                    self.cancel_pairing(&ship_id);
                }
                Err(error.into())
            }
        }
    }

    /// Withdraws trust in a device, and with it the request for its trust, if one is up.
    ///
    /// §4.2: the request is gone "immediately". The device is no longer dialled, and an open
    /// connection to it is closed. [Forgetting](super::TrustStore::forget_ship_id) the device
    /// in the trust store withdraws the request too. Returns whether there was anything to
    /// withdraw.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "mdns", feature = "pairing"))))]
    pub fn cancel_pairing(&mut self, ship_id: &str) -> bool {
        let known = self.node.trust_store().knows(ship_id);
        let announced = self.requests.len();
        self.requests.retain(|request| request.ship_id != ship_id);
        for ski in self.node.trust_store().forget_ship_id(ship_id) {
            self.release(&ski, ship_id);
            self.close(&ski, ConnectionCloseReason::RemovedConnection);
        }
        known || self.requests.len() != announced
    }

    /// Keeps the requests on the air in step with the trust store and the connections.
    /// Returns whether one was settled.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    fn follow_requests(&mut self) -> bool {
        if self.requests.is_empty() {
            return false;
        }
        let now = self.now();
        let store = self.node.trust_store().clone();
        // The SHIP ID is on the record since the device presented its certificate, and stays
        // on it when the device renews that.
        let connected: Vec<String> = self
            .links
            .iter()
            .filter_map(|link| store.get(&link.ski)?.ship_id)
            .collect();
        let before = self.pending.len();
        let pending = &mut self.pending;
        self.requests.retain_mut(|request| {
            let requester = &mut request.requester;
            match connected.contains(&request.ship_id) {
                true if !requester.is_connected() => requester.on_connected(now),
                false => requester.on_disconnected(),
                true => {}
            }
            requester.handle_timeout(now);
            if requester.is_settled() {
                pending.push_back(HubEvent::PairingSettled {
                    ship_id: core::mem::take(&mut request.ship_id),
                });
                return false;
            }
            store.knows(&request.ship_id)
        });
        self.pending.len() > before
    }

    /// Browses for `_ship._tcp` on `mdns` for as long as the hub lives.
    ///
    /// Every announcement arrives as [`HubEvent::Found`], having already been taken up
    /// through [`remember_discovered`](Self::remember_discovered); every withdrawal as
    /// [`HubEvent::Lost`], having already been dropped from the redial schedule. With a
    /// listener and an announcement beside it, this is the whole of a device's networking:
    /// it finds its peers, is found by them, and asks the application only when a trust
    /// decision is needed.
    ///
    /// A node that announces and browses necessarily meets **its own** announcement. That
    /// is not reported: it is not a peer, its SKI is never remembered, and it is never
    /// offered for pairing. Should one be dialled anyway — an address configured by hand,
    /// a trust store restored from elsewhere — the connection is refused when TLS proves
    /// who answered, with [`ConnectionError::SelfConnection`].
    #[cfg(feature = "mdns")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
    pub fn browse(&mut self, mdns: &crate::mdns::Mdns) -> Result<(), crate::mdns::MdnsError> {
        let browse = mdns.browse()?;
        let inbox = self.inbox_tx.clone();
        // The mDNS receiver blocks a thread rather than a task, so it gets a thread of
        // its own, and checks between events whether the hub is still there to tell.
        std::thread::Builder::new()
            .name("eebus-mdns-browse".into())
            .spawn(move || {
                loop {
                    if inbox.is_closed() {
                        return;
                    }
                    let Some(event) = browse.recv_timeout(Duration::from_millis(500)) else {
                        continue;
                    };
                    let inbound = match event {
                        crate::mdns::BrowseEvent::Found(found) => Inbound::Found(Box::new(found)),
                        crate::mdns::BrowseEvent::Lost { instance } => Inbound::Lost(instance),
                    };
                    if inbox.send(inbound).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| {
                crate::mdns::MdnsError::Daemon(mdns_sd::Error::Msg(error.to_string()))
            })?;
        Ok(())
    }

    /// The most connections this hub will hold at once.
    pub fn max_connections(&self) -> usize {
        self.max_connections
    }

    /// Changes how many connections this hub will hold at once.
    ///
    /// [`DEFAULT_MAX_CONNECTIONS`] suits a household. A gateway serving a whole building
    /// raises it; a controller with a few kilobytes to spare lowers it. Connections
    /// already held are never dropped to meet a lowered limit — the cap decides what is
    /// *accepted*, and closing a working session to satisfy a setting would be worse
    /// than being over it.
    pub fn set_max_connections(&mut self, limit: usize) {
        // §623: "A SHIP node MUST support a minimum of '1' simultaneously active
        // connection." Nought is a node that cannot take part at all — an arithmetic slip
        // on a configured value, never an intention — so it is raised to that floor.
        self.max_connections = limit.max(1);
    }

    // ---- key material -----------------------------------------------------------

    /// Announces `keys` to every connected peer (SHIP §12.1.3.2), and to every later one.
    ///
    /// Call it when a certificate renewal begins, with the
    /// [`OwnKeys`](crate::ship::OwnKeys) that name the successor. Peers not currently
    /// connected are reached the next time they are, because the `updateCounter` in the
    /// `hello` tells them to ask.
    ///
    /// Queued: it goes out as the hub runs, or on [`flush`](Self::flush).
    pub fn announce_key_material(&mut self, keys: &crate::ship::OwnKeys) {
        self.node.set_key_material(keys.clone());
        let failed: Vec<(usize, Disconnect)> = self
            .links
            .iter_mut()
            .enumerate()
            .filter_map(|(index, link)| {
                link.connection
                    .queue_key_material(keys)
                    .err()
                    .map(|error| (index, disconnect_for(&error)))
            })
            .collect();
        for (index, reason) in failed.into_iter().rev() {
            self.drop_link(index, reason);
        }
    }

    // ---- closing -----------------------------------------------------------------

    /// Sends everything the engine has queued, without waiting for anything to arrive.
    ///
    /// [`next`](Self::next) does this on the way in, so a loop that keeps calling it never
    /// needs this. It is for the two places that are not a loop: before
    /// [`shutdown`](Self::shutdown), so that an acknowledgement a use case has just
    /// decided actually reaches the peer, and in a test that stops as soon as it has seen
    /// what it was waiting for.
    ///
    /// Deciding is not answering. A Controllable System that accepts a limit and then
    /// stops driving its hub has left the `result` message in the queue, and the Energy
    /// Guard is still waiting for it — which, under §14a, is the difference between a
    /// limitation that was honoured and one that cannot be shown to have been.
    ///
    /// Cancel-safe, like [`next`](Self::next). Waits at most [`WRITE_STALL_TIMEOUT`] for a
    /// peer whose socket takes nothing, and drops it as [`Disconnect::Unresponsive`].
    pub async fn flush(&mut self) -> Result<(), ConnectionError> {
        self.dispatch();
        self.drain_all().await;
        Ok(())
    }

    /// Writes everything queued on every connection, all of them at once.
    async fn drain_all(&mut self) {
        loop {
            let links = &mut self.links;
            let progress = core::future::poll_fn(|cx| {
                let mut busy = false;
                for (index, link) in links.iter_mut().enumerate() {
                    if !link.connection.has_output() {
                        continue;
                    }
                    match link.connection.poll_drain(cx) {
                        core::task::Poll::Ready(Ok(())) => {}
                        core::task::Poll::Ready(Err(error)) => {
                            return core::task::Poll::Ready(Some((index, error)));
                        }
                        core::task::Poll::Pending => busy = true,
                    }
                }
                if busy {
                    core::task::Poll::Pending
                } else {
                    core::task::Poll::Ready(None)
                }
            });
            match tokio::time::timeout(WRITE_STALL_TIMEOUT, progress).await {
                Ok(None) => return,
                Ok(Some((index, error))) => self.drop_link(index, disconnect_for(&error)),
                Err(_) => {
                    let stalled: Vec<usize> = self
                        .links
                        .iter()
                        .enumerate()
                        .filter(|(_, link)| link.connection.has_output())
                        .map(|(index, _)| index)
                        .collect();
                    for index in stalled.into_iter().rev() {
                        self.drop_link(index, Disconnect::Unresponsive);
                    }
                    return;
                }
            }
        }
    }

    /// Closes every connection and shuts the hub down.
    ///
    /// Anything the engine still has queued is sent first: closing on top of an
    /// unacknowledged write would leave the peer waiting for an answer that was already
    /// decided. The listener and browse tasks end with it.
    ///
    /// Every peer is told at the same time, so this takes no longer than the slowest of them:
    /// a few multiples of [`CLOSE_MAX_TIME`] at worst.
    ///
    /// Cancelling it leaves the listener and browse stopped; the close handshakes already
    /// started finish by themselves, and calling it again closes what is left.
    pub async fn shutdown(&mut self, reason: ConnectionCloseReason) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.dispatch();
        self.drain_all().await;
        let closing: Vec<_> = core::mem::take(&mut self.links)
            .into_iter()
            .map(|link| tokio::spawn(link.connection.close(reason, CLOSE_MAX_TIME)))
            .collect();
        for close in closing {
            let _ = close.await;
        }
        self.duplicates.clear();
    }

    // ---- the loop ----------------------------------------------------------------

    /// Runs the hub's loop, handing every event to `handler`, until `handler` says stop.
    ///
    /// **The simplest loop.** `handler` returns
    /// [`ControlFlow::Break`](core::ops::ControlFlow::Break) to end it, and gets `&mut Hub`
    /// so that it can do anything the loop could — approve a peer, write a limit, ask for a
    /// tick. Cancel-safe, like [`next`](Self::next).
    ///
    /// ```no_run
    /// # async fn example(mut hub: eebus::runtime::Hub) -> Result<(), Box<dyn std::error::Error>> {
    /// use core::ops::ControlFlow;
    /// use eebus::runtime::HubEvent;
    ///
    /// hub.listen("0.0.0.0:4712").await?;
    /// hub.run(|hub, event| {
    ///     if let HubEvent::TrustRequested { peer, .. } = event {
    ///         println!("approve {}?", peer.ski); // a real device asks its user
    ///         hub.approve(peer.ski);
    ///     }
    ///     ControlFlow::Continue(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The handler is synchronous: anything that has to await belongs after `run` returns,
    /// or behind a channel the handler writes to.
    pub async fn run<F>(&mut self, mut handler: F) -> Result<(), ConnectionError>
    where
        F: FnMut(&mut Self, HubEvent) -> core::ops::ControlFlow<()>,
    {
        loop {
            let event = self.next().await?;
            if handler(self, event).is_break() {
                return Ok(());
            }
        }
    }

    /// Waits for the next thing to happen.
    ///
    /// Everything the engine has queued goes out first, so an application that has just
    /// written a limit does not have to remember to flush. Then it waits — on every
    /// connection, on the handshakes and dials running in the background, on the
    /// listener and the browse, and on the earliest deadline — and returns the first
    /// thing that arrives.
    ///
    /// # Cancel-safe
    ///
    /// It may sit in a [`tokio::select!`] or under a `tokio::time::timeout`. Nothing is
    /// written *by* this future: datagrams, SHIP answers and keep-alive pings go into each
    /// connection's queue, and a message leaves that queue only in the same poll in which
    /// the socket accepted it. Accepted bytes wait in the WebSocket layer's own buffer,
    /// which the next call carries on flushing. Dropping the future at any point therefore
    /// loses no message, puts no partial frame on the wire and closes no connection.
    ///
    /// Writes to every peer progress *while* it waits, all of them at once, so one peer
    /// that stops reading delays nobody else. Its output is capped
    /// ([`MAX_OUTBOX`](super::MAX_OUTBOX)) and so is its stall
    /// ([`WRITE_STALL_TIMEOUT`]); past either it is dropped as
    /// [`Disconnect::Unresponsive`].
    ///
    /// [`run`](Self::run) is still the shape to reach for. Where a hand-written loop needs
    /// a timer of its own, [`wake_at`](Self::wake_at) folds it into the hub's deadlines and
    /// answers with [`HubEvent::Tick`].
    pub async fn next(&mut self) -> Result<HubEvent, ConnectionError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }

            self.dispatch();
            if let Some(event) = self.engine.poll_event() {
                return Ok(HubEvent::Spine(event));
            }
            if self.follow_key_material() {
                continue;
            }
            if self.arbitrate() {
                continue;
            }
            #[cfg(all(feature = "mdns", feature = "pairing"))]
            if self.evaluate_held_requests() || self.follow_requests() {
                continue;
            }

            let now = self.now();
            self.redial(now);
            let deadline = self.next_deadline(now);

            // Due timers run before reading; a zero-length read timeout would starve the
            // sockets.
            if deadline.is_some_and(|at| at <= now) {
                self.fire_timers(now);
                self.send_keepalives(now);
                continue;
            }

            self.turn = self.turn.wrapping_add(1);
            let wake = {
                #[cfg(all(feature = "mdns", feature = "pairing"))]
                let requesting = !self.requests.is_empty();
                let Hub {
                    inbox,
                    links,
                    turn,
                    #[cfg(all(feature = "mdns", feature = "pairing"))]
                    trust_changed,
                    ..
                } = &mut *self;
                // A request is withdrawn as soon as the trust behind it is.
                let revoked = async {
                    #[cfg(all(feature = "mdns", feature = "pairing"))]
                    if requesting && trust_changed.changed().await.is_ok() {
                        return;
                    }
                    core::future::pending::<()>().await;
                };
                let wait = deadline.map(|at| at.saturating_sub(now));
                let start = *turn;
                // Every branch is cancel-safe: the channel hands a message over whole
                // or not at all, a read is buffered by the WebSocket layer until it is
                // complete, and a write takes a message off its queue only in the poll
                // that handed it to the socket. Losing the race costs nothing.
                tokio::select! {
                    biased;
                    inbound = inbox.recv() => match inbound {
                        Some(inbound) => Wake::Inbound(inbound),
                        // The hub holds a sender, so this cannot happen; treated as a
                        // wake-up rather than an error.
                        None => Wake::Deadline,
                    },
                    io = core::future::poll_fn(|cx| poll_io(links, start, cx)) => io,
                    () = revoked => Wake::Deadline,
                    _ = tokio::time::sleep(wait.unwrap_or(Duration::ZERO)), if wait.is_some() => {
                        Wake::Deadline
                    }
                }
            };

            match wake {
                Wake::Inbound(inbound) => self.handle_inbound(inbound),
                Wake::Frame((index, Ok(message))) => {
                    let now = self.now();
                    self.links[index].last_seen = now;
                    self.links[index].pinged_at = None;
                    // Pairing Service §4.3 rule 1.a counts *SHIP Message Exchange*, not
                    // connections: this is where a working pairing keeps proving it works,
                    // and so keeps the node from entertaining a request to replace it.
                    #[cfg(all(feature = "mdns", feature = "pairing"))]
                    {
                        let ski = self.links[index].ski;
                        self.note_unit_exchange(&ski, now);
                    }
                    let link = &mut self.links[index];
                    if link.connection.handle_message(&message).is_err() {
                        self.drop_link(index, Disconnect::Remote);
                        continue;
                    }
                    if let Err(error) = self.links[index].connection.queue_control() {
                        self.drop_link(index, disconnect_for(&error));
                        continue;
                    }

                    if self.drop_if_ended(index) {
                        continue;
                    }
                    // A payload this node cannot parse is dropped, not fatal: one peer
                    // sending nonsense must not take down the connections to every other
                    // peer. Its request expires on its own side.
                    if let crate::ship::ShipMessage::Data(data) = message
                        && let Ok(Some(datagram)) = crate::ship::spine_datagram(&data)
                        && let Some(reason) = self.receive(index, datagram, now)
                    {
                        self.drop_link(index, reason);
                    }
                }
                Wake::Frame((index, Err(ConnectionError::NotBinary))) => {
                    // §10.3: tell the peer which rule it broke — off the loop, so a peer
                    // that also stopped reading holds up nobody.
                    let link = self.take_link(index);
                    let refusal = link
                        .connection
                        .reject(1003, "SHIP carries binary frames only");
                    tokio::spawn(refusal);
                    self.after_link(link.ski, link.device, link.opened, Disconnect::Remote);
                }
                Wake::Frame((index, Err(_))) => self.drop_link(index, Disconnect::Remote),
                Wake::WriteFailed(index, error) => {
                    self.drop_link(index, disconnect_for(&error));
                }
                Wake::Deadline => {
                    let now = self.now();
                    self.fire_timers(now);
                    self.send_keepalives(now);
                }
            }
        }
    }

    // ---- internals -------------------------------------------------------------

    /// Takes what a background task delivered.
    fn handle_inbound(&mut self, inbound: Inbound) {
        match inbound {
            Inbound::Accepted(stream) => self.accept(stream),
            Inbound::PersonNeeded { id, peer, origin } => match peer.awaiting {
                Awaiting::Pin => self
                    .pending
                    .push_back(HubEvent::PinRequested { peer, origin }),
                Awaiting::Trust => self.on_trust_requested(id, peer, origin),
            },
            #[cfg(all(feature = "mdns", feature = "pairing"))]
            Inbound::Pairing(event) => self.evaluate_pairing(event),
            Inbound::Established {
                id,
                connection,
                origin,
            } => self.on_established(id, *connection, origin),
            Inbound::Failed { id, origin, error } => {
                self.release_in_flight(origin);
                let waiting = self.awaiting_trust.iter().position(|(held, _)| *held == id);
                // The peer, which a handshake that reached the pending state proved.
                let mut proved = waiting.map(|index| self.awaiting_trust.remove(index).1);
                if let ConnectionError::UnexpectedPeer { found, .. } = error {
                    proved = Some(found);
                }
                if let Some(expected) = self.end_dial(id) {
                    self.defer_redial(&expected);
                }
                self.pending.push_back(HubEvent::HandshakeFailed {
                    origin,
                    ski: proved,
                    error: Arc::new(error),
                });
            }
            #[cfg(feature = "mdns")]
            Inbound::Found(found) => {
                // Our own announcement is not an event about a peer: an application that
                // shows untrusted sightings to a user would be asking them to pair the
                // device with itself.
                if found.ski == self.node.ski() {
                    // Remembered only so that its withdrawal can be suppressed too. An
                    // application that pairs `Found` with `Lost` would otherwise see a
                    // peer depart that it had never seen arrive.
                    self.own_instance = Some(found.instance.clone());
                    return;
                }
                let trusted = self.remember_discovered(&found);
                self.pending.push_back(HubEvent::Found {
                    peer: *found,
                    trusted,
                });
            }
            #[cfg(feature = "mdns")]
            Inbound::Lost(instance) => {
                if self.own_instance.as_deref() == Some(instance.as_str()) {
                    self.own_instance = None;
                    return;
                }
                let ski = self.forget_discovered(&instance);
                self.pending.push_back(HubEvent::Lost { instance, ski });
            }
        }
    }

    /// A handshake is holding a peer this node has not approved.
    fn on_trust_requested(&mut self, id: u64, peer: super::PendingPeer, origin: Origin) {
        // **One slot per SKI.** One peer is one decision — answering it releases every
        // handshake that SKI is holding — so a peer that dials twice is asked about once.
        // The SKI came out of a completed TLS handshake, so the peer proved it holds the
        // key; an address proves nothing.
        let ski = peer.ski;
        let mut waiting: Vec<Ski> = self.awaiting_trust.iter().map(|(_, held)| *held).collect();
        waiting.sort_unstable();
        waiting.dedup();
        let known = waiting.contains(&ski);
        if !known && waiting.len() >= MAX_PENDING_TRUST {
            // Refused rather than queued: the peer is told `hello: aborted` and its slot
            // comes back at once, where leaving it pending would hold a connection for
            // minutes on nobody's authority. It may ask again.
            self.node.refuse_pairing(ski);
            self.pending.push_back(HubEvent::HandshakeFailed {
                origin,
                ski: Some(ski),
                error: Arc::new(ConnectionError::TooManyPendingPairings),
            });
            return;
        }
        self.awaiting_trust.push((id, ski));
        if !known {
            self.pending
                .push_back(HubEvent::TrustRequested { peer, origin });
        }
    }

    /// A handshake in the background reached the data phase.
    fn on_established(&mut self, id: u64, connection: ShipConnection, origin: Origin) {
        self.release_in_flight(origin);
        self.awaiting_trust.retain(|(held, _)| *held != id);
        let ski = connection.peer();
        #[cfg(all(feature = "mdns", feature = "pairing"))]
        {
            let now = self.now();
            self.note_unit_exchange(&ski, now);
        }

        self.end_dial(id);
        let Refused {
            reason, connection, ..
        } = match self.adopt_from(id, connection, Some(origin)) {
            Ok(_) => return,
            Err(refused) => refused,
        };
        // Having refused *itself*, do not redial: the address is our own, so retrying
        // loops. Forgotten outright, so a trust store that holds this node's own SKI
        // cannot keep the schedule alive.
        if matches!(reason, ConnectionError::SelfConnection) {
            self.known.retain(|k| k.ski != ski);
            self.sightings.retain(|s| s.ski != ski);
        } else {
            self.defer_redial(&ski);
        }
        // Closed politely, off the loop: the peer is given `maxTime` to confirm and nothing
        // here waits for it.
        tokio::spawn(connection.close(ConnectionCloseReason::Unspecific, CLOSE_MAX_TIME));
        self.pending.push_back(HubEvent::HandshakeFailed {
            origin,
            ski: Some(ski),
            error: Arc::new(reason),
        });
    }

    /// Notes that a dial has finished, and says whom it was looking for.
    fn end_dial(&mut self, id: u64) -> Option<Ski> {
        let known = self.known.iter_mut().find(|k| k.dialing == Some(id))?;
        known.dialing = None;
        Some(known.ski)
    }

    /// Calls a peer by its new SKI in every table: a renewal does not make it another peer.
    fn rename(&mut self, from: &[Ski], to: Ski) {
        for link in &mut self.links {
            if from.contains(&link.ski) {
                link.ski = to;
            }
        }
        for duplicate in &mut self.duplicates {
            if from.contains(&duplicate.ski) {
                duplicate.ski = to;
            }
        }
        let (same, mut known): (Vec<Known>, Vec<Known>) = core::mem::take(&mut self.known)
            .into_iter()
            .partition(|k| k.ski == to || from.contains(&k.ski));
        // Two entries become one, holding what either knew.
        if let Some(merged) = same.into_iter().reduce(|a, b| Known {
            configured: a.configured.or(b.configured),
            discovered: b.discovered.or(a.discovered),
            unproved: a.unproved.or(b.unproved),
            dialing: a.dialing.or(b.dialing),
            next_attempt: a.next_attempt.or(b.next_attempt),
            ..a
        }) {
            known.push(Known { ski: to, ..merged });
        }
        self.known = known;
    }

    /// Queues everything the engine has produced on whichever connection each datagram
    /// names. Nothing waits here; the loop writes as the sockets take it.
    fn dispatch(&mut self) {
        while let Some(datagram) = self.engine.poll_transmit() {
            let Some(index) = self.route(&datagram) else {
                // Nowhere to send it. Dropping is the only option, and it is not silent:
                // the engine's own response deadline will report the request as timed
                // out, which is what the application acts on.
                continue;
            };
            if let Err(error) = self.links[index].connection.queue(&datagram) {
                self.drop_link(index, disconnect_for(&error));
            }
        }
    }

    /// Which connection a datagram belongs on.
    ///
    /// By the destination's device address, which is what the SPINE implementation guide
    /// §2.7 makes mandatory in every message — with one exception, the opening detailed
    /// discovery read, which is routed by the counter the hub recorded when it sent it.
    fn route(&self, datagram: &Datagram) -> Option<usize> {
        let header = datagram.header.as_ref()?;
        if let Some(device) = header
            .address_destination
            .as_ref()
            .and_then(|d| d.device.as_ref())
        {
            return self.link_of(device);
        }
        // A retry has a counter of its own and belongs where its request went.
        let counter = header.msg_counter?;
        let counter = self.engine.request_for(counter).unwrap_or(counter);
        self.links
            .iter()
            .position(|l| l.bootstrap.contains(&counter))
    }

    /// The connection to send to a device on: the most recent one bound to it.
    fn link_of(&self, device: &AddressDevice) -> Option<usize> {
        self.links
            .iter()
            .enumerate()
            .filter(|(_, link)| link.device.as_ref() == Some(device))
            .max_by_key(|(_, link)| link.id)
            .map(|(index, _)| index)
    }

    /// Reads the peer's identity and use cases as soon as the connection opens.
    ///
    /// Both are addressed without a device part, which §2.7 permits for exactly this
    /// message: the peer's address is what the answer contains.
    fn start_discovery(&mut self, index: usize, now: Duration) {
        self.links[index].announced = false;
        self.links[index].bootstrap = self.engine.start_discovery(now).to_vec();
    }

    /// Takes a datagram off one connection into the engine, learning who is on it.
    ///
    /// The peer's SPINE device address is bound to the connection once and not afterwards:
    /// routing is *by* that address ([`route`](Self::route)), and SHIP authenticates a SKI,
    /// not anything a datagram says about who sent it.
    ///
    /// A datagram that leaves the source device out is read as coming from the device the
    /// connection is bound to, which is what the omission means.
    ///
    /// Returns the reason to close the connection when the peer contradicts that binding.
    fn receive(
        &mut self,
        index: usize,
        mut datagram: Datagram,
        now: Duration,
    ) -> Option<Disconnect> {
        let source = datagram
            .header
            .as_mut()
            .and_then(|h| h.address_source.as_mut());
        let bound = self.links[index].device.clone();
        let claimed = source.as_ref().and_then(|source| source.device.clone());
        match (bound, claimed) {
            (Some(bound), None) => {
                if let Some(source) = source {
                    source.device = Some(bound);
                }
            }
            // The value the connection is *bound* to must be one that can be keyed on.
            (None, Some(claimed)) if !crate::spine::is_usable_device_address(claimed.as_str()) => {}
            (bound, Some(claimed)) => {
                let ski = self.links[index].ski;
                let holder = self.link_of(&claimed);
                let held_by_another = holder.is_some_and(|holder| self.links[holder].ski != ski);
                match bind_device(
                    bound.as_ref(),
                    &claimed,
                    self.engine.device().address(),
                    held_by_another,
                ) {
                    Binding::Bound => {}
                    Binding::Bind => self.links[index].device = Some(claimed),
                    Binding::Conflict => return Some(Disconnect::AddressConflict),
                }
            }
            (None, None) => {}
        }

        if let Some(reference) = datagram
            .header
            .as_ref()
            .and_then(|h| h.msg_counter_reference)
        {
            let reference = self.engine.request_for(reference).unwrap_or(reference);
            self.links[index].bootstrap.retain(|c| *c != reference);
        }

        self.engine.handle_datagram(&datagram, now);

        // The peer is "discovered" once both opening reads have been answered, not on
        // the first datagram to carry its address: an application told about it earlier
        // would look for use cases the second answer has not delivered yet.
        let link = &mut self.links[index];
        if !link.announced
            && link.bootstrap.is_empty()
            && let Some(device) = link.device.clone()
        {
            link.announced = true;
            let ski = link.ski;
            // A double connection may be waiting for this to be settled.
            if let Some(duplicate) = self
                .duplicates
                .iter_mut()
                .find(|d| d.ski == ski && !d.probed)
            {
                duplicate.next = now;
            }
            // The second connection to a peer brings no news of it.
            if self
                .links
                .iter()
                .filter(|l| l.ski == ski && l.announced)
                .count()
                > 1
            {
                return None;
            }
            // §7.5.4: "a device that uses use case discovery should always subscribe to
            // use case discovery", and §7.1.5 makes the same subscription the only way to
            // hear that one of the peer's entities has *gone*. One subscription covers
            // both — §7.4.1 permits only whole-feature subscriptions, and the two
            // discovery functions live on the same NodeManagement instance.
            //
            // Here rather than beside the opening reads, because those are addressed
            // without a device part (§2.7) and a subscription request needs one. A peer
            // that declines answers with a `result`, which reaches the application as a
            // `SpineEvent` and changes nothing else.
            self.engine.subscribe_to_discovery(&device, now);
            self.pending
                .push_back(HubEvent::PeerDiscovered { ski, device });
        }
        None
    }

    /// SHIP §12.1.3: takes up a peer's certificate updates, and asks when behind.
    ///
    /// Returns `true` when something changed, so the caller re-runs the loop.
    fn follow_key_material(&mut self) -> bool {
        let mut moved = false;

        for index in 0..self.links.len() {
            let ski = self.links[index].ski;
            for outcome in self.links[index].connection.take_pin_events() {
                moved = true;
                self.pending.push_back(match outcome {
                    super::PinOutcome::Verified { level } => HubEvent::PinVerified { ski, level },
                    super::PinOutcome::Withheld { level } => HubEvent::PinWithheld { ski, level },
                    super::PinOutcome::Rejected => HubEvent::PinRejected { ski },
                });
            }

            let announced = self.links[index].connection.take_peer_key_material();
            for state in announced {
                // The curve is the one this connection negotiated. This backend offers
                // secp256r1 alone (SHIP §9.3 makes it the SHALL), so that is what a
                // peer's certificates are taken up for; §12.1.3.3 asks a node not to
                // trust key material for curves it has not verified.
                let store = self.node.trust_store();
                let ski = self.links[index].ski;
                let Some(before) = store.get(&ski) else {
                    continue;
                };
                let Some(update) = store.update_keys(&ski, &state, CURVE_SECP256R1) else {
                    continue;
                };
                if update.trust.is_empty() && update.untrust.is_empty() {
                    continue;
                }
                // The key this connection runs on may be one of those just retired. The
                // connection stays up, under the name the peer goes by now.
                let held: Vec<Ski> = before.keys.skis().collect();
                let ski = held
                    .iter()
                    .chain(&update.trust)
                    .find_map(|ski| store.get(ski))
                    .map_or(ski, |peer| peer.ski());
                self.rename(&held, ski);
                self.pending.push_back(HubEvent::PeerKeysUpdated {
                    ski,
                    trusted: update.trust,
                    untrusted: update.untrust,
                });
                moved = true;
            }

            // §12.1.3.4: a `hello` counter above what is stored means there is something
            // to catch up on, and the request carries what this node holds.
            if let Some(announced) = self.links[index].connection.peer_key_counter()
                && !self.links[index].asked_for_keys
            {
                let known = self
                    .node
                    .trust_store()
                    .get(&self.links[index].ski)
                    .map_or(0, |peer| peer.keys.update_counter());
                if announced > known {
                    self.links[index].asked_for_keys = true;
                    // A full queue drops the link on its next write, where the loop
                    // can see it; nothing is gained by dropping it mid-scan.
                    let _ = self.links[index].connection.queue_key_request(known);
                    moved = true;
                }
            }
        }
        moved
    }

    /// SHIP §12.2.3: settles every peer holding more than one connection.
    ///
    /// Returns `true` when something changed, so the caller re-runs the loop rather than
    /// going to sleep on a decision it has just taken.
    fn arbitrate(&mut self) -> bool {
        let now = self.now();
        let mut moved = false;
        for duplicate in self.duplicates.clone() {
            if now >= duplicate.next {
                moved |= self.arbitrate_one(duplicate, now);
            }
        }
        moved
    }

    fn arbitrate_one(&mut self, duplicate: Duplicate, now: Duration) -> bool {
        let Duplicate {
            ski, since, probed, ..
        } = duplicate;

        let connections = self.links.iter().filter(|l| l.ski == ski).count();
        let local = self.node.ski();

        match crate::ship::resolve(&local, &ski, connections, since, probed, now) {
            Resolution::Settled => {
                self.duplicates.retain(|d| d.ski != ski);
                false
            }
            Resolution::KeepNewest => {
                // The peer learns of the newer connection from its own handshake, and a close
                // that overtakes that would look like losing this node altogether. An answer
                // on the newer one shows it is in use.
                let same = self.links.iter().filter(|l| l.ski == ski);
                let newest = same.max_by_key(|link| link.id);
                let in_use = newest.is_some_and(|link| link.announced);
                let until = since + HANDOVER_TIME;
                if !in_use && now < until {
                    self.arbitrate_next(&ski, until);
                    return false;
                }
                self.close_duplicates(&ski);
                true
            }
            Resolution::Wait { until } => {
                self.arbitrate_next(&ski, until);
                false
            }
            Resolution::Probe => {
                // The peer had the bigger SKI and did not act. One ping round, and one
                // only — `Resolution` is what remembers that, so the decision below can
                // be reached from a unit test with no socket in it.
                let mut failed = Vec::new();
                for index in 0..self.links.len() {
                    if self.links[index].ski == ski {
                        // The probe re-arms `awaiting_pong`: count an answered
                        // keep-alive first.
                        self.links[index].keepalive(now);
                        // A ping that cannot even be queued is a peer that stopped reading.
                        if let Err(error) = self.links[index].connection.queue_ping() {
                            failed.push((index, disconnect_for(&error)));
                        }
                    }
                }
                if let Some(entry) = self.duplicates.iter_mut().find(|d| d.ski == ski) {
                    entry.probed = true;
                }
                let dropped = !failed.is_empty();
                for (index, reason) in failed.into_iter().rev() {
                    self.drop_link(index, reason);
                }
                self.arbitrate_next(&ski, now + PONG_TIMEOUT);
                dropped
            }
            Resolution::CloseAfterProbe => {
                let unanswered: Vec<usize> = self
                    .links
                    .iter()
                    .enumerate()
                    .filter(|(_, l)| l.ski == ski && l.connection.awaiting_pong())
                    .map(|(index, _)| index)
                    .collect();
                for index in unanswered.into_iter().rev() {
                    self.drop_link(index, Disconnect::Unresponsive);
                }
                // Whatever answered, keep the most recent of it — the same choice
                // §12.2.3 gives the other side, so the two agree on the survivor.
                self.close_duplicates(&ski);
                true
            }
        }
    }

    fn arbitrate_next(&mut self, ski: &Ski, at: Duration) {
        if let Some(duplicate) = self.duplicates.iter_mut().find(|d| &d.ski == ski) {
            duplicate.next = at;
        }
    }

    /// Keeps the most recent connection to `ski` and closes the rest.
    fn close_duplicates(&mut self, ski: &Ski) {
        let keep = self
            .links
            .iter()
            .enumerate()
            .filter(|(_, l)| &l.ski == ski)
            .max_by_key(|(_, l)| l.id)
            .map(|(index, _)| index);
        let Some(keep) = keep else {
            self.duplicates.retain(|d| &d.ski != ski);
            return;
        };

        let doomed: Vec<usize> = self
            .links
            .iter()
            .enumerate()
            .filter(|(index, l)| &l.ski == ski && *index != keep)
            .map(|(index, _)| index)
            .collect();
        for index in doomed.into_iter().rev() {
            let link = self.take_link(index);
            // §12.2.3: a connection already exchanging data is closed by the handshake
            // of §13.4.8, not by pulling the socket out from under the peer — and off
            // the loop, because the peer is given two seconds to confirm and nothing
            // else should wait for it.
            let Link {
                connection,
                device,
                opened,
                ..
            } = link;
            tokio::spawn(connection.close(ConnectionCloseReason::Unspecific, CLOSE_MAX_TIME));
            self.after_link(*ski, device, opened, Disconnect::Local);
        }
        self.duplicates.retain(|d| &d.ski != ski);
    }

    /// The earliest instant anything wants attention.
    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let mut next = self.wake_at;
        let mut consider = |at: Duration| {
            next = Some(next.map_or(at, |current: Duration| current.min(at)));
        };

        if let Some(at) = self.engine.poll_timeout() {
            consider(at);
        }
        for known in &self.known {
            if known.dialing.is_none()
                && !self.links.iter().any(|l| l.ski == known.ski)
                && let Some(at) = known.next_attempt
            {
                consider(at);
            }
        }
        for duplicate in &self.duplicates {
            consider(duplicate.next);
        }
        #[cfg(all(feature = "mdns", feature = "pairing"))]
        if let Some(pairing) = &self.pairing
            && !pairing.held.is_empty()
        {
            consider(pairing.accepts_at(self.node.trust_store().unit().is_some()));
        }
        #[cfg(all(feature = "mdns", feature = "pairing"))]
        for request in &self.requests {
            if let Some(at) = request.requester.poll_timeout() {
                consider(at);
            }
        }
        for link in &self.links {
            // SHIP timers are on the connection's clock; convert to the hub's.
            if let Some(at) = link.connection.poll_timeout() {
                consider(now + at.saturating_sub(link.connection.age()));
            }
            match link.pinged_at {
                Some(at) => consider(at + PONG_TIMEOUT),
                None => consider(link.last_seen + KEEPALIVE_INTERVAL),
            }
            if let Some(stalled) = link.connection.stalled_for() {
                consider(now + WRITE_STALL_TIMEOUT.saturating_sub(stalled));
            }
        }
        next
    }

    /// Runs every timer that is due, and queues what they produced.
    fn fire_timers(&mut self, now: Duration) {
        self.engine.handle_timeout(now);
        for index in (0..self.links.len()).rev() {
            let connection = &mut self.links[index].connection;
            let queued = connection
                .handle_timeout()
                .and_then(|()| connection.queue_control());
            match queued {
                Ok(()) => {
                    self.drop_if_ended(index);
                }
                Err(error) => self.drop_link(index, disconnect_for(&error)),
            }
        }

        // Connections whose keep-alive ping went unanswered.
        let dead: Vec<usize> = self
            .links
            .iter_mut()
            .enumerate()
            .filter_map(|(index, link)| (link.keepalive(now) == KeepAlive::Dead).then_some(index))
            .collect();
        for index in dead.into_iter().rev() {
            self.drop_link(index, Disconnect::Unresponsive);
        }

        // Connections whose peer has stopped taking what is sent to it.
        let stalled: Vec<usize> = self
            .links
            .iter()
            .enumerate()
            .filter_map(|(index, link)| {
                (link.connection.stalled_for() >= Some(WRITE_STALL_TIMEOUT)).then_some(index)
            })
            .collect();
        for index in stalled.into_iter().rev() {
            self.drop_link(index, Disconnect::Unresponsive);
        }

        let woken = self.wake_at.is_some_and(|at| now >= at);
        if woken {
            self.wake_at = None;
            self.pending.push_back(HubEvent::Tick);
        }
    }

    /// Removes a connection the SHIP layer has ended: a `connectionClose`, or an abort
    /// after a timer ran out. Returns whether it had.
    fn drop_if_ended(&mut self, index: usize) -> bool {
        let reason = match self.links[index].connection.end_reason() {
            None => return false,
            Some(AbortReason::PeerClosed(ConnectionCloseReason::RemovedConnection)) => {
                Disconnect::Removed
            }
            Some(AbortReason::Timeout(_)) => Disconnect::Unresponsive,
            Some(_) => Disconnect::Remote,
        };
        self.drop_link(index, reason);
        true
    }

    /// Takes a connection out of the table, with the opening reads it has not answered: they
    /// name no device, so nothing else could say whose they were.
    fn take_link(&mut self, index: usize) -> Link {
        let link = self.links.remove(index);
        for request in &link.bootstrap {
            self.engine.cancel_request(*request);
        }
        link
    }

    /// Removes a connection and everything the engine held for it.
    fn drop_link(&mut self, index: usize, reason: Disconnect) {
        let link = self.take_link(index);
        if link.connection.end_reason().is_some() {
            // The last word is still queued: a `connectionClose` is owed its confirmation.
            tokio::spawn(link.connection.finish());
        }
        self.after_link(link.ski, link.device, link.opened, reason);
    }

    /// Settles what a connection that has left the table leaves behind.
    fn after_link(
        &mut self,
        ski: Ski,
        device: Option<AddressDevice>,
        opened: Duration,
        reason: Disconnect,
    ) {
        let now = self.now();
        if let Some(device) = &device {
            // The LPC implementation guide §2.17 draws the line here: the session artefacts
            // go, the use case's own state does not.
            self.engine.remove_peer(device);
        }
        // Of two connections to one peer (§12.2.3), either may have carried a subscription,
        // and which one each end thought current is not something they need agree on. That
        // one of them has closed is, so the session starts over on the other then.
        if let Some(heir) = self.links.iter().position(|l| l.ski == ski) {
            self.start_discovery(heir, now);
            return;
        }
        self.duplicates.retain(|d| d.ski != ski);
        if let Some(known) = self.known.iter_mut().find(|k| k.ski == ski) {
            if now.saturating_sub(opened) >= STABLE_AFTER {
                known.attempts = 0;
            }
            if reason == Disconnect::Removed {
                known.next_attempt = None;
            }
        }
        self.defer_redial(&ski);
        self.pending
            .push_back(HubEvent::Disconnected { ski, reason });
    }

    /// Counts a failed attempt against a remembered peer and schedules the next one, unless
    /// the peer is not to be dialled at all.
    fn defer_redial(&mut self, ski: &Ski) {
        let now = self.now();
        if let Some(known) = self.known.iter_mut().find(|k| &k.ski == ski)
            && known.next_attempt.is_some()
        {
            known.next_attempt = Some(now + reconnect_delay_for(&known.ski, known.attempts));
            known.attempts = known.attempts.saturating_add(1);
        }
    }

    /// Starts a dial for every remembered peer that is not connected, not already being
    /// dialled, and whose backoff has expired.
    fn redial(&mut self, now: Duration) {
        #[cfg(feature = "mdns")]
        self.settle_unproved();
        let due: Vec<(Ski, Vec<Endpoint>)> = self
            .known
            .iter()
            .filter(|known| {
                known.dialing.is_none()
                    && known.next_attempt.is_some_and(|at| now >= at)
                    && !self.links.iter().any(|l| l.ski == known.ski)
            })
            .map(|known| {
                #[cfg_attr(not(feature = "mdns"), expect(unused_mut))]
                let mut endpoints = known.endpoints();
                #[cfg(feature = "mdns")]
                if let Some(ship_id) = &known.unproved {
                    let expected = self.node.trust_store().expected(ship_id);
                    for endpoint in &mut endpoints {
                        endpoint.fingerprint = expected;
                    }
                }
                (known.ski, endpoints)
            })
            .collect();
        for (ski, endpoints) in due {
            self.spawn_dial(endpoints, Some(ski));
        }
    }

    /// Queues the keep-alive pings that are due (§10.4).
    fn send_keepalives(&mut self, now: Duration) {
        let mut failed = Vec::new();
        for (index, link) in self.links.iter_mut().enumerate() {
            if link.pinged_at.is_none() && now.saturating_sub(link.last_seen) >= KEEPALIVE_INTERVAL
            {
                // Waited for from the moment it is queued: a ping that cannot get out
                // because the peer stopped reading is a ping it does not answer.
                match link.connection.queue_ping() {
                    Ok(()) => link.pinged_at = Some(now),
                    Err(error) => failed.push((index, disconnect_for(&error))),
                }
            }
        }
        for (index, reason) in failed.into_iter().rev() {
            self.drop_link(index, reason);
        }
    }
}

impl Inbound {
    fn outcome(id: u64, origin: Origin, outcome: Result<ShipConnection, ConnectionError>) -> Self {
        match outcome {
            Ok(connection) => Self::Established {
                id,
                connection: Box::new(connection),
                origin,
            },
            Err(error) => Self::Failed { id, origin, error },
        }
    }
}

/// A callback that turns a handshake's need of a person into an event on the hub.
fn reporter(inbox: &mpsc::UnboundedSender<Inbound>, id: u64, origin: Origin) -> TrustReporter {
    let inbox = inbox.clone();
    Box::new(move |peer| {
        let _ = inbox.send(Inbound::PersonNeeded { id, peer, origin });
    })
}

/// What a SPINE source address does to the connection it arrived on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    /// The connection is already bound to it.
    Bound,
    /// The connection is unbound and the address is free: bind it.
    Bind,
    /// It contradicts the binding, another connection holds it, or it is this node's.
    Conflict,
}

/// The device-address binding rule, decided without a socket.
///
/// An address is bound to a connection once and never re-bound: routing is *by* it, and
/// SHIP authenticates a SKI, not anything a datagram says about who sent it. It cannot be
/// one another *peer's* connection holds — or **this node's own**, which is not in the link table:
/// two devices shipped with the same vendor and serial, one of them ours, is the innocent
/// way to arrive there, and an address this node answers to cannot also name somewhere to
/// send.
fn bind_device(
    bound: Option<&AddressDevice>,
    claimed: &AddressDevice,
    own: &AddressDevice,
    held_by_another: bool,
) -> Binding {
    match bound {
        Some(bound) if bound == claimed => Binding::Bound,
        Some(_) => Binding::Conflict,
        None if claimed == own || held_by_another => Binding::Conflict,
        None => Binding::Bind,
    }
}

/// Why a connection goes when writing to it failed.
fn disconnect_for(error: &ConnectionError) -> Disconnect {
    match error {
        ConnectionError::Backlogged => Disconnect::Unresponsive,
        _ => Disconnect::Remote,
    }
}

impl Drop for Hub {
    /// The listener and browse tasks are the hub's, and end with it.
    fn drop(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

/// One turn of every connection: writes as far as each socket takes them, then a read.
///
/// Connections are visited from `start`, rotated by the caller, so a peer with a steady
/// stream of frames cannot keep the ones after it waiting. A drain that completes needs
/// no attention and is not reported; a write that fails is, and so is every complete
/// frame. With no connections, or nothing ready, it is pending, and the loop waits on its
/// other sources.
fn poll_io(
    links: &mut [Link],
    start: usize,
    cx: &mut core::task::Context<'_>,
) -> core::task::Poll<Wake> {
    use core::task::Poll;
    let count = links.len();
    for offset in 0..count {
        let index = (start + offset) % count;
        let connection = &mut links[index].connection;
        if connection.has_output()
            && let Poll::Ready(Err(error)) = connection.poll_drain(cx)
        {
            return Poll::Ready(Wake::WriteFailed(index, error));
        }
        if let Poll::Ready(outcome) = connection.poll_next_message(cx) {
            return Poll::Ready(Wake::Frame((index, outcome)));
        }
    }
    Poll::Pending
}

impl core::fmt::Display for Disconnect {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Disconnect::Remote => "closed by the peer",
            Disconnect::Unresponsive => "unresponsive",
            Disconnect::Removed => "closed by the peer, which has removed this node",
            Disconnect::AddressConflict => "claimed another peer's device address",
            Disconnect::Local => "closed locally",
        })
    }
}

#[cfg(all(test, feature = "mdns", feature = "pairing"))]
#[path = "hub_pairing_tests.rs"]
mod pairing_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str) -> AddressDevice {
        AddressDevice::from(name)
    }

    #[test]
    fn an_address_binds_once_and_is_never_rebound() {
        let own = device("d:_i:1_Us");
        let peer = device("d:_i:1_Peer");
        assert_eq!(bind_device(None, &peer, &own, false), Binding::Bind);
        assert_eq!(bind_device(Some(&peer), &peer, &own, false), Binding::Bound);
        assert_eq!(
            bind_device(Some(&peer), &device("d:_i:1_Other"), &own, false),
            Binding::Conflict,
            "a connection does not change who it is"
        );
    }

    #[test]
    fn an_address_held_elsewhere_or_our_own_is_refused() {
        let own = device("d:_i:1_Us");
        let peer = device("d:_i:1_Peer");
        assert_eq!(bind_device(None, &peer, &own, true), Binding::Conflict);
        assert_eq!(bind_device(None, &own, &own, false), Binding::Conflict);
    }

    /// A hub with nobody on it.
    #[cfg(feature = "mdns")]
    fn a_hub(trust: super::super::TrustStore) -> Hub {
        named_hub("i:46925_u:HeatPump-1", trust)
    }

    #[cfg(feature = "mdns")]
    fn named_hub(ship_id: &str, trust: super::super::TrustStore) -> Hub {
        use crate::cert::{self, CertParams};
        use crate::model::DeviceType;

        let identity = cert::self_signed(CertParams::new(ship_id)).unwrap();
        let node = Node::new(ship_id, crate::tls::ShipTls::new(identity), trust);
        let device =
            crate::spine::LocalDevice::new("i:46925", ship_id, DeviceType::HeatGenerationSystem);
        Hub::new(node, Engine::new(device.unwrap()))
    }

    #[cfg(feature = "mdns")]
    fn announced(ski: Ski, address: &str) -> crate::mdns::Discovered {
        crate::mdns::Discovered {
            ski,
            record: crate::ship::ShipTxtRecord::new(crate::ship::ShipId::new("1", "x"), ski),
            addresses: alloc::vec![address.parse().unwrap()],
            host: "x.local".into(),
            instance: "x".into(),
        }
    }

    /// What the application configured outlives an announcement, and a peer known only from
    /// one does not.
    #[cfg(feature = "mdns")]
    #[tokio::test]
    async fn a_withdrawn_announcement_leaves_a_configured_peer_alone() {
        let ski = Ski::from_bytes([7; 20]);
        let mut hub = a_hub(super::super::TrustStore::with([ski]));
        let configured: SocketAddr = "192.0.2.1:4712".parse().unwrap();

        assert!(hub.remember_discovered(&announced(ski, "192.0.2.2:4712")));
        assert_eq!(hub.forget_discovered("x"), Some(ski));
        assert_eq!(hub.remembered().count(), 0);

        hub.remember(ski, configured);
        assert!(hub.remember_discovered(&announced(ski, "192.0.2.2:4712")));
        assert_eq!(hub.known[0].endpoints().len(), 2, "both are tried");
        assert_eq!(hub.forget_discovered("x"), Some(ski));
        let left = hub.known[0].endpoints();
        assert_eq!(left, [Endpoint::from(configured)]);
    }

    /// A responder repeats itself, and a repetition is no reason to dial sooner.
    #[cfg(feature = "mdns")]
    #[tokio::test]
    async fn a_repeated_announcement_does_not_restart_the_backoff() {
        let ski = Ski::from_bytes([7; 20]);
        let mut hub = a_hub(super::super::TrustStore::with([ski]));
        hub.remember_discovered(&announced(ski, "192.0.2.2:4712"));
        for _ in 0..4 {
            hub.defer_redial(&ski);
        }
        let due = hub.known[0].next_attempt;
        hub.remember_discovered(&announced(ski, "192.0.2.2:4712"));
        assert_eq!((hub.known[0].attempts, hub.known[0].next_attempt), (4, due));

        hub.remember_discovered(&announced(ski, "192.0.2.3:4712"));
        assert_eq!(hub.known[0].attempts, 0, "a new address is news");
    }

    /// Pairing Service §4.3: while a pairing works, a request to replace it waits. mDNS
    /// announces it once, so it is evaluated when the fifteen minutes are over, by itself.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[tokio::test(start_paused = true)]
    async fn a_request_that_came_too_early_is_evaluated_when_its_time_comes() {
        use crate::mdns::PairingEvent;
        use crate::ship::Fingerprint;
        use crate::ship::pairing::{PairingRequest, PairingSecret, REPLACEABLE_AFTER, Receiver};

        for withdrawn in [false, true] {
            let trust = super::super::TrustStore::new();
            let old = PairedUnit::new("i:1_u:Old", Fingerprint::from_bytes([1; 32]));
            trust.trust_unit(old.clone());
            let mut hub = a_hub(trust.clone());
            let secret = || PairingSecret::from_hex("7A37DCF81BDB50F8E92CFA4160CCB3DE").unwrap();
            let request = PairingRequest::new(
                hub.ship_id(),
                hub.fingerprint(),
                "i:1_u:New",
                Fingerprint::from_bytes([2; 32]),
                "BDCEE427FA7208DF3C1F2A749BA6F4D4".parse().unwrap(),
            );
            let receiver = Receiver::new(hub.ship_id(), hub.fingerprint(), secret());
            hub.accept_pairing_requests(receiver);
            let instance = String::from("New#1");
            hub.evaluate_pairing(PairingEvent::Announced {
                instance: instance.clone(),
                pairs: request.sign(&secret()).unwrap().to_pairs(),
            });
            assert!(hub.pending.is_empty(), "not yet");
            assert_eq!(trust.unit(), Some(old.clone()));
            if withdrawn {
                hub.evaluate_pairing(PairingEvent::Withdrawn { instance });
            }

            hub.wake_at(REPLACEABLE_AFTER + Duration::from_secs(1));
            match hub.next().await.unwrap() {
                HubEvent::Paired { unit, displaced } => {
                    assert!(!withdrawn);
                    assert_eq!(unit.ship_id, "i:1_u:New");
                    assert_eq!(displaced, Some(old));
                    assert!(hub.now() >= REPLACEABLE_AFTER);
                }
                HubEvent::Tick => assert!(withdrawn, "the request was never looked at"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// Pairing Service §4.3 and §10.3: a unit that is connected is not replaced, and one
    /// that is replaced loses its connection. A request under a wrong secret is reported,
    /// and one for another node is not.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    #[tokio::test]
    async fn a_connected_unit_is_kept_and_a_replaced_one_is_disconnected() {
        use crate::mdns::PairingEvent;
        use crate::ship::Fingerprint;
        use crate::ship::pairing::{PairingRequest, PairingSecret, Receiver};

        let secret = || PairingSecret::from_hex("7A37DCF81BDB50F8E92CFA4160CCB3DE").unwrap();
        let wrong = PairingSecret::from_hex("00000000000000000000000000000001").unwrap();
        let hour = Duration::from_secs(3_600);

        let trust = super::super::TrustStore::new();
        let mut hub = a_hub(trust.clone());
        hub.clock = hub.clock.checked_sub(hour).expect("an hour of uptime");
        let mut unit = named_hub(
            "i:1_u:Old",
            super::super::TrustStore::with([hub.node().ski()]),
        );
        let old = PairedUnit::new("i:1_u:Old", unit.fingerprint());
        trust.trust_unit(old);
        hub.accept_pairing_requests(Receiver::new(hub.ship_id(), hub.fingerprint(), secret()));

        let address = hub.listen("127.0.0.1:0").await.unwrap();
        unit.dial(address);
        let unit_ski = unit.node().ski();
        tokio::spawn(async move { while unit.next().await.is_ok() {} });
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, async {
            while !matches!(hub.next().await.unwrap(), HubEvent::Connected { ski, .. } if ski == unit_ski)
            {}
        })
        .await
        .expect("the unit connects");

        let request = |to: &str, secret: &PairingSecret, instance: &str| {
            let request = PairingRequest::new(
                to,
                hub.fingerprint(),
                "i:1_u:New",
                Fingerprint::from_bytes([2; 32]),
                "BDCEE427FA7208DF3C1F2A749BA6F4D4".parse().unwrap(),
            );
            PairingEvent::Announced {
                instance: instance.into(),
                pairs: request.sign(secret).unwrap().to_pairs(),
            }
        };
        let own = hub.ship_id().to_string();
        let good = request(&own, &secret(), "New#1");
        let forged = request(&own, &wrong, "New#2");
        let elsewhere = request("i:1_u:SomebodyElse", &secret(), "New#3");

        hub.evaluate_pairing(good.clone());
        assert_eq!(trust.unit().unwrap().ship_id, "i:1_u:Old");

        // Its last sign of life is an hour old.
        hub.pairing.as_mut().unwrap().last_exchange = Some(Duration::ZERO);
        hub.evaluate_pairing(elsewhere);
        hub.evaluate_pairing(forged);
        hub.evaluate_pairing(good);
        assert_eq!(trust.unit().unwrap().ship_id, "i:1_u:New");

        let mut seen = Vec::new();
        tokio::time::timeout(limit, async {
            loop {
                match hub.next().await.unwrap() {
                    HubEvent::PairingRefused { instance, .. } => seen.push(instance),
                    HubEvent::Paired { displaced, .. } => seen.push(displaced.unwrap().ship_id),
                    HubEvent::Disconnected { ski, .. } if ski == unit_ski => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("the replaced unit is disconnected");
        assert_eq!(seen, ["New#2", "i:1_u:Old"]);
        assert!(hub.links.is_empty());
    }
}
