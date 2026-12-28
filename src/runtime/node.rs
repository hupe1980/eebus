//! A node on the network: what it will accept, and whom it will dial.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use std::sync::Mutex;

use std::net::SocketAddr;

use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};
use tokio::sync::watch;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request as ServerRequest, Response as ServerResponse,
};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::ship::{
    DEFAULT_PATH, Fingerprint, HandshakeConfig, HeldPin, OwnKeys, Role, SUBPROTOCOL, Ski, Trust,
};
use crate::tls::{ShipTls, peer_fingerprint, peer_ski};

use super::MAX_CONNECTIONS_PER_PEER;
use super::connection::{
    ConnectionError, ShipConnection, TrustReporter, check_subprotocol, run_handshake, tls_failure,
};
use super::trust::TrustStore;

/// Where a peer can be reached, and what to call it when asking.
///
/// A bare [`SocketAddr`] converts into one. What mDNS found converts with everything it
/// announced, because SHIP §10.2 has a client present the host, port and path "in the exact
/// same fashion as previously discovered".
///
/// ```
/// use eebus::runtime::Endpoint;
///
/// let address: core::net::SocketAddr = "192.0.2.10:4712".parse()?;
/// let endpoint = Endpoint::from(address);
/// assert_eq!(endpoint.addresses, [address]);
/// assert_eq!(endpoint.path, "/ship/");
/// # Ok::<(), core::net::AddrParseError>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The addresses to try, in turn, until one accepts a connection.
    pub addresses: Vec<SocketAddr>,
    /// The peer's host name, sent as the TLS server name (§9.4) and in the `Host` header.
    ///
    /// [`None`] where only an address is known. TLS wants a name regardless, and §9.4 has a
    /// local SHIP server ignore it, so `ship.local` is sent.
    pub host: Option<String>,
    /// The WebSocket path.
    pub path: String,
    /// The peer expected there, by any SKI its trust record holds.
    ///
    /// TLS proves who answers. Somebody else is refused with
    /// [`ConnectionError::UnexpectedPeer`] before SHIP starts, because an address changes
    /// hands and the device that has it now may be connected already. [`None`] takes
    /// whoever answers.
    pub ski: Option<Ski>,
    /// The certificate expected there, for a peer known by that alone (Pairing Service §10.2).
    ///
    /// Any other is refused with [`ConnectionError::UnexpectedCertificate`] before SHIP
    /// starts, and nobody is asked to trust it.
    pub fingerprint: Option<Fingerprint>,
}

impl From<SocketAddr> for Endpoint {
    fn from(address: SocketAddr) -> Self {
        Self {
            addresses: alloc::vec![address],
            host: None,
            path: DEFAULT_PATH.into(),
            ski: None,
            fingerprint: None,
        }
    }
}

#[cfg(feature = "mdns")]
#[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
impl From<&crate::mdns::Discovered> for Endpoint {
    fn from(found: &crate::mdns::Discovered) -> Self {
        Self {
            addresses: found.addresses.clone(),
            host: Some(found.host.clone()),
            path: found.record.path.clone(),
            ski: Some(found.ski),
            fingerprint: None,
        }
    }
}

impl Endpoint {
    /// Opens a socket to the first address that accepts one.
    ///
    /// Each address gets [`CONNECT_TIMEOUT`](super::CONNECT_TIMEOUT). The error is the last
    /// address's.
    pub(crate) async fn open(&self) -> Result<(TcpStream, SocketAddr), ConnectionError> {
        let mut failed = std::io::Error::from(std::io::ErrorKind::AddrNotAvailable).into();
        for address in &self.addresses {
            match bounded(async { Ok(TcpStream::connect(address).await?) }).await {
                Ok(stream) => return Ok((stream, *address)),
                Err(error) => failed = error,
            }
        }
        Err(failed)
    }

    /// The host to name, and the URI to ask for.
    fn request(&self, port: u16) -> (rustls::pki_types::ServerName<'static>, String) {
        use rustls::pki_types::ServerName;
        let named = self.host.as_deref().map(|host| host.trim_end_matches('.'));
        let (host, name) = named
            .and_then(|host| Some((host, ServerName::try_from(String::from(host)).ok()?)))
            .unwrap_or_else(|| {
                let host = "ship.local";
                (host, ServerName::try_from(host).expect("a valid DNS name"))
            });
        let path = self.path.trim_start_matches('/');
        (name, alloc::format!("wss://{host}:{port}/{path}"))
    }
}

/// The largest SHIP message this node will accept.
///
/// SHIP fixes no maximum, and neither does SPINE. But a peer on the same subnet can send
/// whatever it likes once TLS is up, and the default in the WebSocket layer is 64 MiB —
/// enough to exhaust a heat-pump controller by accident. The largest legitimate message
/// is a detailed-discovery reply from a device with a great many entities, which is a few
/// tens of kilobytes; a megabyte is generous.
pub const MAX_MESSAGE_SIZE: usize = 1024 * 1024;

/// The WebSocket configuration SHIP asks for.
///
/// Bounded on both sides, and unmasked frames refused: RFC 6455 requires a client to mask,
/// and accepting unmasked frames from one is accepting a peer that is not speaking
/// WebSocket properly.
fn socket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_MESSAGE_SIZE))
        .accept_unmasked_frames(false)
}

/// A SHIP node: an identity, a trust store, and the sockets that use them.
///
/// ```no_run
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use eebus::cert::{self, CertParams};
/// use eebus::runtime::{Node, TrustStore};
/// use eebus::tls::ShipTls;
///
/// let identity = cert::self_signed(CertParams::new("i:46925_u:ControlBox-1"))?;
/// let node = Node::new("i:46925_u:ControlBox-1", ShipTls::new(identity), TrustStore::new());
///
/// // A device the installer has approved.
/// node.trust_store().trust("5555AAAAFFFF1111CCCC3333EEEEDDDD99992222".parse()?);
/// let mut connection = node.connect("192.0.2.10:4712").await?;
/// # Ok(()) }
/// ```
#[derive(Debug)]
pub struct Node {
    ship_id: String,
    tls: ShipTls,
    trust: TrustStore,
    handshake: HandshakeConfig,
    /// Changes while the node runs, when a certificate update begins.
    key_material: Mutex<Option<OwnKeys>>,
    /// The handshakes running right now, and what has been decided about them.
    handshakes: Mutex<Handshakes>,
    /// Bumped whenever [`pending_peers`](Self::pending_peers) changes, so a user interface
    /// can wait rather than poll.
    pending_changed: watch::Sender<u64>,
}

/// What a peer in [`Node::pending_peers`] is waiting for a person to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Awaiting {
    /// Approve its SKI: [`TrustStore::trust`], or [`Node::refuse_pairing`].
    Trust,
    /// Enter **its** PIN, which it requires before it exchanges data: [`Node::enter_pin`].
    Pin,
}

/// A peer that has proved who it is and is waiting for somebody to do something.
///
/// It has completed TLS — the SKI and the fingerprint are *proved*, not claimed. While the
/// SHIP timers allow, a person can compare these forty hex digits with the label on the box;
/// field reports make that exchange the most common §14a commissioning failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingPeer {
    /// The Subject Key Identifier of the peer's public key: what SHIP §12.2 trusts, and
    /// what is printed on the box.
    pub ski: Ski,
    /// The SHA-256 fingerprint of the whole certificate.
    ///
    /// The other identity SHIP knows a node by (Pairing Service §10.2), and the one a QR
    /// code carries as `FPH256`. A peer may be admitted on either.
    pub fingerprint: Fingerprint,
    /// What it is waiting for.
    pub awaiting: Awaiting,
}

#[derive(Debug, Default)]
struct Handshakes {
    next_id: u64,
    running: Vec<Running>,
    /// PINs a person has entered, each until the peer it belongs to has been sent it.
    pins: BTreeMap<Ski, HeldPin>,
}

/// One handshake between the end of TLS and the start of data exchange.
#[derive(Debug)]
struct Running {
    id: u64,
    peer: PeerIdentity,
    awaiting: Option<Awaiting>,
    verdict: Option<Verdict>,
}

/// Why a running handshake is to end.
///
/// Addressed to the handshake rather than to the SKI: a verdict exists only while there is
/// somebody to hear it, so it cannot outlast its occasion and turn away a later attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// A person said no.
    Refused,
    /// The same peer has started newer ones, and a node runs only so many.
    Superseded,
}

/// A handshake's entry in its [`Node`], for as long as the handshake runs.
///
/// Dropped when the handshake ends however it ends, a cancelled future included.
pub(crate) struct Registration<'a> {
    node: &'a Node,
    id: u64,
    peer: PeerIdentity,
}

impl Registration<'_> {
    /// What has been decided about this handshake, if anything.
    pub(crate) fn verdict(&self) -> Option<Verdict> {
        let handshakes = self.node.handshakes();
        handshakes.running.iter().find(|r| r.id == self.id)?.verdict
    }

    /// Lists the peer as waiting for a person, or takes it off the list.
    pub(crate) fn set_awaiting(&self, awaiting: Option<Awaiting>) -> Option<PendingPeer> {
        {
            let mut handshakes = self.node.handshakes();
            let entry = handshakes.running.iter_mut().find(|r| r.id == self.id)?;
            if entry.awaiting == awaiting {
                return None;
            }
            entry.awaiting = awaiting;
        }
        self.node.note_pending_changed();
        Some(self.peer.awaiting(awaiting?))
    }

    /// Takes the peer off the list if approval is what it was waiting for.
    pub(crate) fn trust_granted(&self) {
        let waiting = self
            .node
            .handshakes()
            .running
            .iter()
            .any(|r| r.id == self.id && r.awaiting == Some(Awaiting::Trust));
        if waiting {
            self.set_awaiting(None);
        }
    }

    /// The PIN a person has entered for this peer.
    pub(crate) fn pin(&self) -> Option<HeldPin> {
        self.node.handshakes().pins.get(&self.peer.ski).cloned()
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.node
            .handshakes()
            .running
            .retain(|running| running.id != self.id);
        self.node.note_pending_changed();
    }
}

impl Node {
    /// A node with this SHIP ID, TLS identity and trust store.
    pub fn new(ship_id: impl Into<String>, tls: ShipTls, trust: TrustStore) -> Self {
        let ship_id = ship_id.into();
        Self {
            handshake: HandshakeConfig {
                ship_id: Some(ship_id.clone()),
                ..HandshakeConfig::default()
            },
            ship_id,
            tls,
            trust,
            key_material: Mutex::default(),
            handshakes: Mutex::default(),
            pending_changed: watch::Sender::new(0),
        }
    }

    /// Declares this node's key material, so it takes part in certificate updates.
    ///
    /// SHIP §12.1.3: without it the node behaves as a 1.0.1 node — its certificate can
    /// only be replaced by re-establishing trust by hand. With it, the `updateCounter`
    /// rides in every `hello` and a renewal reaches peers over the connections the old
    /// certificate still secures.
    #[must_use]
    pub fn key_material(self, keys: OwnKeys) -> Self {
        self.set_key_material(keys);
        self
    }

    /// Replaces the key material that every connection from now on announces.
    ///
    /// Connections that are already open keep theirs:
    /// [`Hub::announce_key_material`](super::Hub::announce_key_material) does both.
    pub fn set_key_material(&self, keys: OwnKeys) {
        *self
            .key_material
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(keys);
    }

    /// What a handshake that starts now is configured with.
    fn handshake_now(&self) -> HandshakeConfig {
        HandshakeConfig {
            key_material: self.current_key_material(),
            ..self.handshake.clone()
        }
    }

    pub(super) fn current_key_material(&self) -> Option<OwnKeys> {
        self.key_material
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Overrides the handshake timers, for a device with unusual constraints.
    pub fn handshake_config(mut self, mut config: HandshakeConfig) -> Self {
        if let Some(keys) = config.key_material.take() {
            self.set_key_material(keys);
        }
        self.handshake = HandshakeConfig {
            ship_id: config.ship_id.or_else(|| Some(self.ship_id.clone())),
            ..config
        };
        self
    }

    /// This node's SKI, which is what a peer is asked to trust.
    pub fn ski(&self) -> Ski {
        self.tls.ski()
    }

    /// This node's certificate fingerprint.
    ///
    /// The identity the SHIP Pairing Service uses (§6.2): what goes on this device's QR
    /// code as `FPH256`, and what a control unit puts in the `forPar` of a request
    /// addressed to it.
    pub fn fingerprint(&self) -> crate::ship::Fingerprint {
        self.tls.fingerprint()
    }

    /// This node's SHIP ID.
    pub fn ship_id(&self) -> &str {
        &self.ship_id
    }

    /// The trust store, for approving a peer a user has just confirmed.
    pub fn trust_store(&self) -> &TrustStore {
        &self.trust
    }

    fn handshakes(&self) -> std::sync::MutexGuard<'_, Handshakes> {
        self.handshakes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Refuses a peer whose handshake is waiting for a person.
    ///
    /// The other answer to a pending pairing. Approving is
    /// [`trust_store().trust(ski)`](TrustStore::trust); this ends every handshake that is
    /// waiting on this peer, with `hello: aborted`, so the peer learns it was turned down
    /// rather than timing out. It says nothing about the future — the peer may ask again —
    /// and does nothing at all about a peer that is not currently waiting. Returns whether
    /// one was.
    pub fn refuse_pairing(&self, ski: Ski) -> bool {
        let mut refused = false;
        for running in &mut self.handshakes().running {
            if running.peer.ski == ski && running.awaiting.is_some() {
                running.verdict = Some(Verdict::Refused);
                refused = true;
            }
        }
        self.trust.touch();
        refused
    }

    /// Supplies a peer's PIN, as a person read it off that peer's label or a QR code.
    ///
    /// The peer is sent it when it asks (SHIP §13.4.4.3), and only at a user trust of 32 or
    /// more (§12.5). Entering it before connecting is as good as entering it while the peer
    /// is [waiting](Awaiting::Pin). It is held in memory until then and discarded once sent.
    pub fn enter_pin(&self, ski: Ski, pin: impl Into<String>) {
        self.handshakes().pins.insert(ski, HeldPin(pin.into()));
        self.trust.touch();
    }

    /// Discards a peer's PIN: it has been sent, or the peer has none.
    pub(crate) fn discard_pin(&self, ski: &Ski) {
        self.handshakes().pins.remove(ski);
    }

    /// The peers whose handshake is waiting for a person right now.
    ///
    /// **This is what a box shows an installer** (see [`PendingPeer`]).
    ///
    /// Every peer here is also reported once through the
    /// [`TrustReporter`](super::TrustReporter) a call to
    /// [`accept_reporting`](Self::accept_reporting) or
    /// [`connect_over_reporting`](Self::connect_over_reporting) passed, if it passed one. This is
    /// the same thing for a caller that would rather ask than be told — a plain
    /// [`accept`](Self::accept) fills it in too.
    ///
    /// One entry per waiting handshake. An entry disappears when its handshake ends,
    /// whether that is an approval, a refusal, a timeout or a dropped socket.
    ///
    /// ```no_run
    /// # async fn example(node: &eebus::runtime::Node) {
    /// let mut changes = node.watch_pending();
    /// loop {
    ///     if changes.changed().await.is_err() {
    ///         break;
    ///     }
    ///     for peer in node.pending_peers() {
    ///         println!("approve {}? (fingerprint {})", peer.ski, peer.fingerprint);
    ///     }
    /// }
    /// # }
    /// ```
    pub fn pending_peers(&self) -> Vec<PendingPeer> {
        self.handshakes()
            .running
            .iter()
            .filter_map(|running| Some(running.peer.awaiting(running.awaiting?)))
            .collect()
    }

    /// Wakes whenever [`pending_peers`](Self::pending_peers) changes.
    ///
    /// The receiver carries a counter that means nothing on its own; what it is for is
    /// `changed().await`. It is marked as seen when handed out, so the first wake is a
    /// real change rather than the state at the time of subscribing — call
    /// [`pending_peers`](Self::pending_peers) once after subscribing if a peer may already
    /// be waiting.
    pub fn watch_pending(&self) -> watch::Receiver<u64> {
        self.pending_changed.subscribe()
    }

    fn note_pending_changed(&self) {
        self.pending_changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Enters a handshake whose peer has just proved who it is.
    ///
    /// A peer runs at most [`MAX_CONNECTIONS_PER_PEER`] of them. One more ends the oldest,
    /// not the newest: a device that lost power twice in a minute has left two dead
    /// handshakes behind and is on the third.
    pub(crate) fn register(&self, peer: PeerIdentity) -> Registration<'_> {
        let id = {
            let mut handshakes = self.handshakes();
            let mut same: Vec<&mut Running> = handshakes
                .running
                .iter_mut()
                .filter(|r| r.peer.ski == peer.ski && r.verdict.is_none())
                .collect();
            if same.len() >= MAX_CONNECTIONS_PER_PEER {
                same[0].verdict = Some(Verdict::Superseded);
            }
            handshakes.next_id += 1;
            let id = handshakes.next_id;
            handshakes.running.push(Running {
                id,
                peer,
                awaiting: None,
                verdict: None,
            });
            id
        };
        self.trust.touch();
        Registration {
            node: self,
            id,
            peer,
        }
    }

    /// The part of an "EEBUS reset" this crate can perform: forgetting every peer.
    ///
    /// SHIP §12.2.2 requires a node to offer this — "at least the SHIP node SHALL offer a
    /// possibility to delete all stored foreign public keys" — and the installation
    /// process test specification treats it as a prerequisite, because an installer
    /// removing a control box has no other way to undo the pairing.
    ///
    /// Returns how many peers were forgotten. What it deliberately does *not* do:
    ///
    /// * **Restore the node's own identity.** SHIP §12.1.1 asks that a factory reset bring
    ///   back the original certificate and key, so that the SKI printed on the label is
    ///   the one presented again. Only the device knows where that was stored.
    /// * **Delete anything from disk.** [`TrustStore::to_json`] is what persists the
    ///   store; writing the now-empty store back out is the caller's step, and doing it
    ///   for them would mean guessing at a path.
    /// * **Close open connections.** Trust is re-checked on the next handshake. Tearing
    ///   down a live limitation exchange in the middle of a reset would be its own
    ///   hazard; [`Hub::shutdown`](super::Hub::shutdown) is there for a device that means
    ///   to.
    pub fn eebus_reset(&self) -> usize {
        self.trust.forget_all()
    }

    /// Dials a peer and runs the whole stack: TCP, TLS, WebSocket, SHIP handshake.
    ///
    /// Returns once the connection is ready for SPINE data. A peer whose SKI is not
    /// trusted is held in the pending state, which is the specified behaviour — the peer's
    /// user may be approving this node at the same time — and an approval added to this
    /// node's [`TrustStore`] meanwhile lets it through; otherwise it ends when the SHIP
    /// timers run out.
    ///
    /// Cancel-safe: cancelling it abandons the attempt, and nothing of it stays registered.
    pub async fn connect(
        &self,
        address: impl ToSocketAddrs,
    ) -> Result<ShipConnection, ConnectionError> {
        let addresses = tokio::net::lookup_host(address).await?.collect();
        let endpoint = Endpoint {
            addresses,
            host: None,
            path: DEFAULT_PATH.into(),
            ski: None,
            fingerprint: None,
        };
        let (stream, _) = endpoint.open().await?;
        self.connect_over_reporting(stream, &endpoint, None).await
    }

    /// Runs the stack over a socket that is already open.
    ///
    /// Useful for a transport this crate does not provide — a test harness, a tunnel, a
    /// serial bridge — and it is what [`connect`](Self::connect) does once it has a
    /// socket. `endpoint` says what to call the peer; `report` is told when the peer turns
    /// out to need a person, as [`accept_reporting`](Self::accept_reporting) describes.
    ///
    /// Cancel-safe, like [`connect`](Self::connect).
    pub async fn connect_over_reporting(
        &self,
        stream: TcpStream,
        endpoint: &Endpoint,
        report: Option<TrustReporter>,
    ) -> Result<ShipConnection, ConnectionError> {
        let connector = TlsConnector::from(self.tls.client_config()?);
        // SHIP §10.2: Nagle would delay the small control messages the handshake is made
        // of behind an acknowledgement that has nothing to do with them.
        stream.set_nodelay(true)?;
        let (server_name, uri) = endpoint.request(stream.peer_addr()?.port());

        // TLS and the upgrade have no timer of their own, and SHIP's start only once they
        // are done: a peer that accepts the socket and then says nothing would hold this
        // dial for ever.
        let (socket, peer) = bounded(async {
            let stream = connector
                .connect(server_name, stream)
                .await
                .map_err(tls_failure)?;
            // The certificate `rustls` kept is the peer's identity: SHIP trusts a Subject
            // Key Identifier, not a name.
            let peer = PeerIdentity::of(stream.get_ref().1)?;
            if let Some(expected) = endpoint.ski
                && !self.is_same_peer(&expected, &peer.ski)
            {
                let found = peer.ski;
                return Err(ConnectionError::UnexpectedPeer { expected, found });
            }
            if let Some(expected) = endpoint.fingerprint
                && expected != peer.fingerprint
            {
                let found = peer.fingerprint;
                return Err(ConnectionError::UnexpectedCertificate { expected, found });
            }

            let mut request = uri
                .into_client_request()
                .map_err(ConnectionError::WebSocket)?;
            request.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(SUBPROTOCOL),
            );

            let (socket, response) = tokio_tungstenite::client_async_with_config(
                request,
                tokio_rustls::TlsStream::Client(stream),
                Some(socket_config()),
            )
            .await?;
            check_subprotocol(response.headers().get("Sec-WebSocket-Protocol"))?;
            Ok((socket, peer))
        })
        .await?;

        run_handshake(
            socket,
            Role::Client,
            self.handshake_now(),
            peer,
            self,
            report,
        )
        .await
    }

    /// Accepts one peer on an open socket.
    ///
    /// A peer this node has not approved is held in the SHIP pending state — which is what
    /// lets a user read its SKI off a screen — and an approval added to the
    /// [`TrustStore`] meanwhile completes the handshake; a
    /// [`refuse_pairing`](Self::refuse_pairing) ends it with `hello: aborted`.
    ///
    /// Cancel-safe: cancelling it abandons the handshake, and a peer that was waiting on approval leaves [`pending_peers`](Self::pending_peers).
    pub async fn accept(&self, stream: TcpStream) -> Result<ShipConnection, ConnectionError> {
        self.accept_reporting(stream, None).await
    }

    /// [`accept`](Self::accept), telling `report` when the peer is one this node has not
    /// approved and is now waiting on a decision.
    ///
    /// The peer has completed TLS by then, so the [`PendingPeer`] handed to `report` is
    /// proved rather than claimed, and the handshake goes on holding the connection while
    /// somebody decides. This is the hook a consumer needs to **show** an installer the
    /// SKI of the box that is asking; without it the only way to learn the number is to
    /// read it off the other device, which is the §14a commissioning step that most often
    /// goes wrong.
    ///
    /// The callback runs on this task, so it must not block — send it on a channel. A
    /// caller that would rather poll can use [`pending_peers`](Self::pending_peers)
    /// instead and pass [`None`] here; both are filled in either way.
    ///
    /// ```no_run
    /// # async fn example(node: &eebus::runtime::Node, stream: tokio::net::TcpStream)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    /// let connection = node
    ///     .accept_reporting(stream, Some(Box::new(move |peer| { let _ = tx.send(peer); })))
    ///     .await?;
    /// # let _ = connection;
    /// # Ok(()) }
    /// ```
    ///
    /// [`Hub`](super::Hub) uses this to raise
    /// [`HubEvent::TrustRequested`](super::HubEvent::TrustRequested); a driver that owns
    /// its own [`Engine`](crate::spine::Engine) — because it has to be testable without a
    /// socket — calls it directly.
    ///
    /// Cancel-safe, like [`accept`](Self::accept).
    pub async fn accept_reporting(
        &self,
        stream: TcpStream,
        report: Option<TrustReporter>,
    ) -> Result<ShipConnection, ConnectionError> {
        stream.set_nodelay(true)?;
        let acceptor = TlsAcceptor::from(self.tls.server_config()?);
        // Bounded for the same reason as a dial, and it matters more here: the device that
        // opens a socket and sends nothing needs no key, no pairing and no SKI, and every
        // socket it holds is a slot of the hub's connection cap.
        let (socket, peer) = bounded(async {
            let stream = acceptor.accept(stream).await.map_err(tls_failure)?;
            let peer = PeerIdentity::of(stream.get_ref().1)?;
            let socket = tokio_tungstenite::accept_hdr_async_with_config(
                tokio_rustls::TlsStream::Server(stream),
                offer_ship,
                Some(socket_config()),
            )
            .await?;
            Ok((socket, peer))
        })
        .await?;

        run_handshake(
            socket,
            Role::Server,
            self.handshake_now(),
            peer,
            self,
            report,
        )
        .await
    }

    /// Binds a listener, for a node that accepts connections.
    ///
    /// Hand each accepted socket to [`accept`](Self::accept), or let a
    /// [`Hub`](super::Hub) do both with [`Hub::listen`](super::Hub::listen). Whether to
    /// accept a second connection from a peer already connected is a decision SHIP
    /// §12.2.3 settles by SKI comparison, and belongs to the code owning the connection
    /// table.
    ///
    /// Cancel-safe: cancelled before it returns, it leaves nothing bound.
    pub async fn listen(
        &self,
        address: impl ToSocketAddrs,
    ) -> Result<TcpListener, ConnectionError> {
        Ok(TcpListener::bind(address).await?)
    }

    /// Whether two SKIs name one device: a renewal gives it a second.
    fn is_same_peer(&self, one: &Ski, other: &Ski) -> bool {
        one == other
            || self
                .trust
                .get(one)
                .is_some_and(|peer| peer.keys.contains(other))
    }

    /// Whether a peer that has completed TLS is one this node will talk to, and at what
    /// level: what the [`TrustStore`] says of its two identities, or pending.
    pub(crate) fn trust_for(&self, peer: &PeerIdentity) -> Trust {
        match self.trust.admit(peer.ski, &peer.fingerprint) {
            Some(level) => Trust::Trusted(level),
            None => Trust::Pending,
        }
    }
}

/// Who the peer on a finished TLS connection turned out to be.
///
/// Both identities SHIP knows a node by: the Subject Key Identifier of its public key,
/// and the SHA-256 fingerprint of the whole certificate. They are carried together
/// because a node may have been trusted by either — a user approving a SKI, or a Pairing
/// Service request naming a fingerprint — and the handshake has to be able to ask about
/// both without going back to `rustls`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PeerIdentity {
    pub(crate) ski: Ski,
    pub(crate) fingerprint: Fingerprint,
}

impl PeerIdentity {
    fn awaiting(self, awaiting: Awaiting) -> PendingPeer {
        PendingPeer {
            ski: self.ski,
            fingerprint: self.fingerprint,
            awaiting,
        }
    }

    /// Reads both identities off a completed TLS connection.
    fn of(state: &rustls::CommonState) -> Result<Self, ConnectionError> {
        Ok(Self {
            ski: peer_ski(state).ok_or(ConnectionError::NoPeerIdentity)?,
            fingerprint: peer_fingerprint(state).ok_or(ConnectionError::NoPeerIdentity)?,
        })
    }
}

/// Accepts the upgrade only if the client asked for SHIP.
///
/// SHIP §10.1 requires the subprotocol on both the request and the response. A peer that
/// omits it is speaking some other protocol on the same port, and answering it as if it
/// were SHIP would produce a confusing failure a few frames later.
#[allow(clippy::result_large_err)] // The signature is tungstenite's, not ours to choose.
fn offer_ship(
    request: &ServerRequest,
    mut response: ServerResponse,
) -> Result<ServerResponse, ErrorResponse> {
    let asked = request
        .headers()
        .get_all("Sec-WebSocket-Protocol")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.split(',').any(|p| p.trim() == SUBPROTOCOL));

    if !asked {
        let mut refusal = ErrorResponse::new(Some(alloc::format!(
            "this endpoint speaks `{SUBPROTOCOL}` only"
        )));
        *refusal.status_mut() = StatusCode::BAD_REQUEST;
        return Err(refusal);
    }

    response.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(SUBPROTOCOL),
    );
    Ok(response)
}

/// TLS and the WebSocket upgrade, given [`CONNECT_TIMEOUT`](super::CONNECT_TIMEOUT) to
/// finish before SHIP's own timers take over.
async fn bounded<T>(
    transport: impl core::future::Future<Output = Result<T, ConnectionError>>,
) -> Result<T, ConnectionError> {
    tokio::time::timeout(super::CONNECT_TIMEOUT, transport)
        .await
        .map_err(|_| ConnectionError::Timeout)?
}
