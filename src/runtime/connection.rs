//! One SHIP connection: a socket, and the handshake that makes it usable.

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::CloseFrame};

use crate::model::Datagram;
use crate::ship::{
    AbortReason, ConnectionCloseReason, Event, Handshake, HandshakeConfig, PinState, Role,
    SUBPROTOCOL, ShipMessage, Ski, Trust,
};

use super::node::{Node, PeerIdentity, Verdict};
use super::{Awaiting, TrustStore};

/// A stream that has been through TLS and the WebSocket upgrade.
type Socket = WebSocketStream<tokio_rustls::TlsStream<TcpStream>>;

/// Why a connection could not be made or kept.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectionError {
    /// The socket failed.
    #[error("the connection failed: {0}")]
    Io(#[from] std::io::Error),
    /// The WebSocket layer failed.
    #[error("the WebSocket failed: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    /// The TLS handshake found no cipher suite both ends implement.
    ///
    /// This node was the server and chose from what the peer offered; as the client, the
    /// same mismatch arrives as [`TlsRefused`](Self::TlsRefused).
    #[error("the peer offers none of the TLS cipher suites SHIP 9.1 names")]
    NoCommonCipherSuite,
    /// The peer ended the TLS handshake with a fatal alert.
    ///
    /// The alert is all it says. `HandshakeFailure` is what a server without a common cipher
    /// suite sends; an alert about a certificate is about **this** node's.
    #[error(
        "the peer refused the TLS handshake with the alert {0:?}; \
         for HandshakeFailure the usual cause is an incompatible cipher suite"
    )]
    TlsRefused(rustls::AlertDescription),
    /// This node refused the certificate the peer presented: a Subject Key Identifier that
    /// is not the hash of the key, a key on another curve, or no readable certificate.
    #[error("the peer's certificate was refused: {0}")]
    CertificateRefused(rustls::CertificateError),
    /// The peer did not agree to speak SHIP.
    #[error("the peer did not accept the `{SUBPROTOCOL}` subprotocol")]
    WrongSubprotocol,
    /// A SHIP message could not be encoded or decoded.
    #[error("a SHIP message was malformed: {0}")]
    Frame(#[from] crate::ship::FrameError),
    /// A message arrived that the handshake's current phase does not allow.
    #[error("the SHIP handshake refused a message: {0}")]
    Handshake(#[from] crate::ship::HandshakeError),
    /// The peer's certificate did not identify it.
    #[error("the peer presented no usable certificate")]
    NoPeerIdentity,
    /// The handshake ended without reaching the data phase.
    #[error("the SHIP handshake was aborted: {0}")]
    Aborted(AbortReason),
    /// The connection is gone, with no `connectionClose` to say why.
    #[error("the peer closed the connection")]
    Closed,
    /// The peer ended the connection with a `connectionClose` (SHIP §13.4.8).
    ///
    /// [`ConnectionCloseReason::RemovedConnection`] says it no longer trusts this node.
    #[error("the peer closed the connection ({0:?})")]
    ClosedByPeer(ConnectionCloseReason),
    /// The peer sent a text frame, which SHIP §10.3 forbids.
    #[error("SHIP carries binary frames only")]
    NotBinary,
    /// As many peers are already waiting on a trust decision as the hub will hold.
    ///
    /// Not a protocol error, and not the peer's fault: it was told `hello: aborted` so
    /// that it retries rather than occupying a connection slot for minutes while nobody
    /// has approved it. See [`MAX_PENDING_TRUST`](crate::runtime::MAX_PENDING_TRUST).
    #[error("as many peers are already waiting to be approved as the hub will hold")]
    TooManyPendingPairings,
    /// The hub is already holding as many connections as it will.
    ///
    /// Not a protocol error: the peer was turned away so that a device dialling in
    /// repeatedly cannot displace the peers already served. A socket refused before its
    /// handshake is simply dropped; one refused after it is closed with a
    /// `connectionClose`.
    #[error("the hub is already holding as many connections as it will")]
    TooManyConnections,
    /// A dial did not complete within the hub's connect timeout.
    #[error("the peer did not complete the connection in time")]
    Timeout,
    /// The peer at the other end proved *this* node's own identity.
    ///
    /// TLS cannot refuse it: the certificate, the key and the SKI are the ones the verifier
    /// asks for. Nothing above it works, though — the two ends would share a message
    /// counter, a device address and a trust store — so the connection is refused as soon
    /// as the SKI is a proven fact. A node that announces `_ship._tcp` and browses for it
    /// meets its own announcement, which is the ordinary way to arrive here.
    #[error("the peer is this node itself")]
    SelfConnection,
    /// A dial for one peer was answered by another, which TLS proved.
    ///
    /// The address has changed hands, or was given for the wrong device. The hub retries the
    /// peer it was looking for on its backoff.
    #[error("the peer that answered is {found}, not {expected}")]
    UnexpectedPeer {
        /// The peer the dial was looking for.
        expected: Ski,
        /// The peer that answered.
        found: Ski,
    },
    /// A dial for a peer known by its certificate was answered with another certificate.
    #[error("the peer that answered presents the certificate {found}, not {expected}")]
    UnexpectedCertificate {
        /// The certificate that is trusted.
        expected: crate::ship::Fingerprint,
        /// The one that was presented.
        found: crate::ship::Fingerprint,
    },
    /// The peer has stopped taking what this node sends.
    ///
    /// [`MAX_OUTBOX`] messages are waiting for it, which is a table a peer grows by not
    /// reading — so it is capped like every other one, and the connection goes rather than
    /// the memory.
    #[error("the peer has stopped reading: {MAX_OUTBOX} messages are waiting for it")]
    Backlogged,
    /// The TLS configuration was refused.
    #[error("{0}")]
    Tls(#[from] crate::tls::TlsError),
    /// A message could not be encoded or decoded as JSON.
    #[error("the message was malformed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Names what went wrong in a TLS handshake.
///
/// `tokio-rustls` reports everything as an I/O error, in which a peer with an incompatible
/// cipher suite, a peer with the wrong key and a pulled cable all look alike.
pub(crate) fn tls_failure(error: std::io::Error) -> ConnectionError {
    use rustls::{Error, PeerIncompatible};
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Error>())
    {
        Some(Error::PeerIncompatible(PeerIncompatible::NoCipherSuitesInCommon)) => {
            ConnectionError::NoCommonCipherSuite
        }
        Some(Error::AlertReceived(alert)) => ConnectionError::TlsRefused(*alert),
        Some(Error::InvalidCertificate(reason)) => {
            ConnectionError::CertificateRefused(reason.clone())
        }
        _ => ConnectionError::Io(error),
    }
}

/// A SHIP connection that has reached the data phase.
///
/// Getting here means the peer completed TLS with a certificate, agreed to speak SHIP,
/// and was trusted; from here on the connection carries SPINE datagrams.
///
/// It keeps the [`Handshake`] rather than discarding it, because SHIP control traffic
/// does not stop when the handshake finishes: access methods are exchanged afterwards,
/// and either side may close the connection with a `connectionClose`. Control messages
/// are answered here, so an application working in SPINE never sees them.
#[derive(Debug)]
pub struct ShipConnection {
    socket: Socket,
    handshake: Handshake,
    clock: Instant,
    peer: Ski,
    peer_fingerprint: crate::ship::Fingerprint,
    peer_ship_id: Option<String>,
    /// The node's trust store, which is where what a PIN earns or costs is kept.
    store: TrustStore,
    awaiting_pong: bool,
    /// What happened about PINs, waiting to be reported (SHIP §12.5).
    pin_events: Vec<PinOutcome>,
    /// Key material the peer announced, waiting to be taken up (SHIP §12.1.3.3).
    peer_key_material: Vec<crate::ship::KeyMaterialState>,
    /// The `updateCounter` the peer's `hello` carried (§12.1.3.4).
    peer_key_counter: Option<u16>,
    /// Why the SHIP layer ended the connection, once it has.
    ended: Option<AbortReason>,
    /// What is waiting to be handed to the socket, oldest first.
    ///
    /// A message leaves it only in the poll in which the socket accepted it, so a write
    /// future dropped at any point loses nothing: what was not accepted is still here, and
    /// what was accepted is in the WebSocket layer's own buffer, which the next poll
    /// carries on flushing.
    outbox: VecDeque<Message>,
    /// Whether the socket holds accepted bytes that have not been flushed.
    unflushed: bool,
    /// Since when, on [`age`](Self::age)'s clock, output has waited without progress.
    stalled_since: Option<Duration>,
}

/// How many messages may wait for one peer before it is judged to have stopped reading.
///
/// The burst a connection opens with is a few dozen datagrams; a healthy peer never comes
/// near this, and a stalled one costs at most this many encoded messages.
pub const MAX_OUTBOX: usize = 256;

impl ShipConnection {
    /// The SKI of the peer on the other end.
    ///
    /// This is the identity everything else keys off, and it came from the certificate
    /// the peer proved it holds the key to.
    pub fn peer(&self) -> Ski {
        self.peer
    }

    /// The SHA-256 fingerprint of the certificate the peer presented.
    ///
    /// The identity the SHIP Pairing Service trusts (§10.2), and the one a node paired
    /// that way was admitted on. Every peer proves one, whichever way it was trusted.
    pub fn peer_fingerprint(&self) -> crate::ship::Fingerprint {
        self.peer_fingerprint
    }

    /// The SHIP version this connection settled on, once the handshake reached it.
    ///
    /// A consumer that has to know whether it is speaking the certification minimum or
    /// something later can ask, instead of inferring it from behaviour. `Node`'s
    /// [`handshake_config`](super::Node::handshake_config) is where the ceiling is set;
    /// this is what came of it.
    ///
    /// ```no_run
    /// # fn example(connection: &eebus::runtime::ShipConnection) {
    /// use eebus::ship::ShipVersion;
    ///
    /// if connection.ship_version() == Some(ShipVersion::V1_0) {
    ///     // The peer is a 1.0 node; `accessMethods.id` will not be there.
    /// }
    /// # }
    /// ```
    pub fn ship_version(&self) -> Option<crate::ship::ShipVersion> {
        self.handshake.ship_version()
    }

    /// The message format both sides agreed on — `JSON-UTF8` in practice.
    pub fn message_format(&self) -> Option<&str> {
        self.handshake
            .negotiated()
            .map(|(_, format)| format.as_str())
    }

    /// The SHIP ID the peer announced, once it has.
    ///
    /// Known only after the peer answers the access-methods request, which the
    /// implementation guide §2.1 forbids waiting for — SPINE traffic must not be held up
    /// for it. Poll it, or read it after the first exchange.
    pub fn peer_ship_id(&self) -> Option<&str> {
        self.peer_ship_id.as_deref()
    }

    /// Asks the peer where else it can be reached (SHIP §13.4.6).
    ///
    /// Sent once automatically when the connection opens. Ask again after a peer changes
    /// address.
    ///
    /// Cancel-safe: the request is queued before anything awaits.
    pub async fn request_access_methods(&mut self) -> Result<(), ConnectionError> {
        self.handshake.request_access_methods();
        self.flush().await
    }

    /// Sends a SPINE datagram.
    ///
    /// Cancel-safe: [`queue`](Self::queue) followed by [`drain`](Self::drain).
    pub async fn send(&mut self, datagram: &Datagram) -> Result<(), ConnectionError> {
        self.queue(datagram)?;
        self.drain().await
    }

    /// Sends a SHIP message as it stands. Cancel-safe, like [`send`](Self::send).
    pub async fn send_ship(&mut self, message: &ShipMessage) -> Result<(), ConnectionError> {
        self.queue_ship(message)?;
        self.drain().await
    }

    /// Queues a SPINE datagram for the peer without waiting for the socket.
    ///
    /// It goes out on the next [`drain`](Self::drain) or [`poll_drain`](Self::poll_drain).
    /// Fails with [`ConnectionError::Backlogged`] when [`MAX_OUTBOX`] messages are already
    /// waiting.
    pub fn queue(&mut self, datagram: &Datagram) -> Result<(), ConnectionError> {
        let message = crate::ship::spine_message(datagram)?;
        self.queue_ship(&message)
    }

    /// Queues a SHIP message as it stands. See [`queue`](Self::queue).
    pub fn queue_ship(&mut self, message: &ShipMessage) -> Result<(), ConnectionError> {
        let bytes = message.encode()?;
        self.enqueue(Message::Binary(bytes.into()))
    }

    /// Queues what the SHIP state machine wants to send — control answers, the close
    /// announcement, key material. See [`queue`](Self::queue).
    pub fn queue_control(&mut self) -> Result<(), ConnectionError> {
        while let Some(message) = self.handshake.poll_transmit() {
            let bytes = message.encode()?;
            self.enqueue(Message::Binary(bytes.into()))?;
        }
        Ok(())
    }

    /// Queues a WebSocket ping, the SHIP §10.4 keep-alive. See [`queue`](Self::queue).
    pub fn queue_ping(&mut self) -> Result<(), ConnectionError> {
        self.enqueue(Message::Ping(Vec::new().into()))?;
        self.awaiting_pong = true;
        Ok(())
    }

    fn enqueue(&mut self, message: Message) -> Result<(), ConnectionError> {
        if self.outbox.len() >= MAX_OUTBOX {
            return Err(ConnectionError::Backlogged);
        }
        self.outbox.push_back(message);
        Ok(())
    }

    /// Whether anything is queued or accepted-but-unflushed.
    pub fn has_output(&self) -> bool {
        !self.outbox.is_empty() || self.unflushed
    }

    /// How long queued output has waited without the socket taking any of it.
    ///
    /// [`None`] while output moves, or when there is none. A peer that stops reading shows
    /// up here first: its socket buffers fill, and then nothing moves.
    pub fn stalled_for(&self) -> Option<Duration> {
        self.stalled_since
            .map(|since| self.clock.elapsed().saturating_sub(since))
    }

    /// Hands queued messages to the socket and flushes it, as far as it will go now.
    ///
    /// `Ready(Ok(()))` once everything queued is on its way; `Pending` while the socket
    /// pushes back. A message is taken out of the queue only in the same poll in which
    /// the socket accepted it, and accepted bytes stay in the WebSocket layer's buffer
    /// until a later poll flushes them — so this can be abandoned between any two polls
    /// without losing a message or leaving a partial frame on the wire.
    pub fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ConnectionError>> {
        use futures_util::Sink;
        let now = self.clock.elapsed();
        let mut moved = false;
        while !self.outbox.is_empty() {
            match Pin::new(&mut self.socket).poll_ready(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error.into())),
                Poll::Pending => return self.pending_drain(moved, now),
            }
            let message = self.outbox.pop_front().expect("checked non-empty");
            if let Err(error) = Pin::new(&mut self.socket).start_send(message) {
                return Poll::Ready(Err(error.into()));
            }
            self.unflushed = true;
            moved = true;
        }
        if self.unflushed {
            match Pin::new(&mut self.socket).poll_flush(cx) {
                Poll::Ready(Ok(())) => self.unflushed = false,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error.into())),
                Poll::Pending => return self.pending_drain(moved, now),
            }
        }
        self.stalled_since = None;
        Poll::Ready(Ok(()))
    }

    fn pending_drain(&mut self, moved: bool, now: Duration) -> Poll<Result<(), ConnectionError>> {
        if moved || self.stalled_since.is_none() {
            self.stalled_since = Some(now);
        }
        Poll::Pending
    }

    /// Waits until everything queued has been flushed. Cancel-safe; see
    /// [`poll_drain`](Self::poll_drain).
    pub async fn drain(&mut self) -> Result<(), ConnectionError> {
        core::future::poll_fn(|cx| self.poll_drain(cx)).await
    }

    /// Waits for the next SPINE datagram.
    ///
    /// SHIP messages that are not data are handled on the way past, because an
    /// application working in SPINE has no use for them.
    ///
    /// Cancel-safe: it may sit in a `select!` beside a shutdown signal or a deadline. What
    /// earlier calls queued — SHIP's answers to control messages — is sent first, and that
    /// [`drain`](Self::drain) is cancel-safe. The read is cancel-safe, and once a message
    /// has been taken off the socket nothing awaits before it is returned: the answers it
    /// provokes are queued and go out at the start of the next call (or with any
    /// [`send`](Self::send)).
    ///
    /// When the peer closes the connection, the confirmation it is owed goes out before
    /// this returns [`ConnectionError::ClosedByPeer`].
    pub async fn recv(&mut self) -> Result<Datagram, ConnectionError> {
        loop {
            if let Some(ended) = self.ended.clone() {
                let _ = tokio::time::timeout(super::CLOSE_MAX_TIME, self.drain()).await;
                return Err(match ended {
                    AbortReason::PeerClosed(reason) => ConnectionError::ClosedByPeer(reason),
                    other => ConnectionError::Aborted(other),
                });
            }
            self.drain().await?;
            let message = match self.next_message().await {
                Ok(message) => message,
                Err(ConnectionError::NotBinary) => {
                    // A frame SHIP §10.3 forbids carries nothing to lose; the close that
                    // answers it is bounded and may be cut short.
                    close_socket(&mut self.socket, Some(not_binary())).await;
                    return Err(ConnectionError::NotBinary);
                }
                Err(error) => return Err(error),
            };
            self.handle_message(&message)?;
            self.queue_control()?;
            // A payload for another protocol is not ours to interpret.
            if let ShipMessage::Data(data) = message
                && let Some(datagram) = crate::ship::spine_datagram(&data)?
            {
                return Ok(datagram);
            }
        }
    }

    /// Reads one SHIP message off the socket, and sends nothing of its own.
    ///
    /// Cancel-safe, which is what lets a caller select over several connections at once —
    /// [`Hub`](crate::runtime::Hub) reads every link this way and drops the losers on
    /// every turn of its loop. Whatever it returns has to be passed to
    /// [`handle_message`](Self::handle_message); the state machine has not seen it yet.
    ///
    /// The WebSocket layer may write pong/close replies while reading; `tungstenite` never
    /// blocks on them and carries an unflushed one to the next read, so a dropped future
    /// leaves no partial frame. An inbound partial frame is buffered and resumed on the
    /// next call (a `WebSocketStream` guarantee). Nothing the caller queued is sent here;
    /// that is [`poll_drain`](Self::poll_drain)'s.
    ///
    /// A frame SHIP §10.3 forbids comes back as an error rather than being answered here,
    /// because that answer is a close frame this node composes rather than one the
    /// WebSocket layer owes. The answer is [`reject`](Self::reject).
    pub async fn next_message(&mut self) -> Result<ShipMessage, ConnectionError> {
        core::future::poll_fn(|cx| self.poll_next_message(cx)).await
    }

    /// [`next_message`](Self::next_message) as a poll, for a caller that multiplexes
    /// several connections in one future.
    pub fn poll_next_message(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<ShipMessage, ConnectionError>> {
        use futures_util::Stream;
        loop {
            let frame = match Pin::new(&mut self.socket).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Err(ConnectionError::Closed)),
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error.into())),
                Poll::Ready(Some(Ok(frame))) => frame,
            };
            match frame {
                Message::Binary(bytes) => {
                    return Poll::Ready(ShipMessage::decode(&bytes).map_err(Into::into));
                }
                // §10.3 forbids it; the caller answers with 1003 through `reject`.
                Message::Text(_) => return Poll::Ready(Err(ConnectionError::NotBinary)),
                Message::Close(_) => return Poll::Ready(Err(ConnectionError::Closed)),
                Message::Pong(_) => self.awaiting_pong = false,
                // Tungstenite queues the pong itself while reading, and never blocks on
                // writing it — so a ping costs this loop nothing but another turn.
                Message::Ping(_) | Message::Frame(_) => {}
            }
        }
    }

    /// Closes the socket with a WebSocket status code, for a frame SHIP does not allow.
    ///
    /// §10.3: a text frame is answered with 1003, "unsupported data".
    ///
    /// Bounded by [`CLOSE_MAX_TIME`](super::CLOSE_MAX_TIME): a peer that sent something SHIP forbids and then
    /// stopped reading is not owed a wait.
    ///
    /// Cancelling it drops the socket without the close frame; the connection is gone either way.
    pub async fn reject(mut self, code: u16, reason: &str) {
        let frame = CloseFrame {
            code: code.into(),
            reason: reason.to_string().into(),
        };
        close_socket(&mut self.socket, Some(frame)).await;
    }

    /// Feeds a received message to the SHIP state machine.
    ///
    /// Control messages are answered from here — the answer is held by the state machine,
    /// and goes out on the next [`flush`](Self::flush) or [`queue_control`](Self::queue_control) — so an application working in SPINE never sees
    /// them. Data messages are the caller's.
    pub fn handle_message(&mut self, message: &ShipMessage) -> Result<(), ConnectionError> {
        if !matches!(message, ShipMessage::Data(_)) {
            self.handshake
                .handle_message(message.clone(), self.clock.elapsed())?;
            self.absorb_events();
        }
        Ok(())
    }

    /// Advances the SHIP timers, which the close handshake and its `maxTime` run on.
    pub fn handle_timeout(&mut self) -> Result<(), ConnectionError> {
        // A finished handshake refuses the call; that is expected.
        let _ = self.handshake.handle_timeout(self.clock.elapsed());
        self.absorb_events();
        Ok(())
    }

    /// When the SHIP state machine wants to be woken, if it does, measured like
    /// [`age`](Self::age) rather than on [`Hub::now`](super::Hub::now)'s clock.
    pub fn poll_timeout(&self) -> Option<Duration> {
        self.handshake.poll_timeout()
    }

    /// Sends a WebSocket ping.
    ///
    /// SHIP §10.4 uses these two ways: as a keep-alive on an idle connection, at least
    /// every fifty seconds, and as the liveness probe the double-connection rule of
    /// §12.2.3 falls back to.
    ///
    /// Cancel-safe: the ping is queued before anything awaits.
    pub async fn ping(&mut self) -> Result<(), ConnectionError> {
        self.queue_ping()?;
        self.drain().await
    }

    /// Whether a ping is still unanswered.
    pub fn awaiting_pong(&self) -> bool {
        self.awaiting_pong
    }

    /// Whether the SHIP layer still considers the connection usable.
    pub fn is_open(&self) -> bool {
        self.handshake.is_ready_for_data()
    }

    /// Why the SHIP layer ended the connection, once it has.
    ///
    /// [`AbortReason::PeerClosed`] carries the reason the peer gave, which is what tells a
    /// device that has been unpaired from one that is restarting.
    pub fn end_reason(&self) -> Option<&AbortReason> {
        self.ended.as_ref()
    }

    /// Supplies the peer's PIN on a connection whose peer restricts data exchange without
    /// it (SHIP §13.4.4.3). Returns whether it went now; one that has to wait for the peer
    /// goes when the peer is ready. See [`queue`](Self::queue).
    ///
    /// A peer that *requires* its PIN never gets as far as a [`ShipConnection`]; its PIN is
    /// [`Node::enter_pin`](super::Node::enter_pin)'s.
    pub fn queue_pin(&mut self, pin: impl Into<String>) -> Result<bool, ConnectionError> {
        let sent = self.handshake.send_pin(pin, self.clock.elapsed());
        self.absorb_events();
        self.queue_control()?;
        Ok(sent)
    }

    /// Sends what is still queued, for no longer than [`CLOSE_MAX_TIME`](super::CLOSE_MAX_TIME),
    /// and closes the socket: the end of a connection the SHIP layer has already ended.
    pub(crate) async fn finish(mut self) {
        let _ = tokio::time::timeout(super::CLOSE_MAX_TIME, async {
            let _ = self.flush().await;
            close_socket(&mut self.socket, None).await;
        })
        .await;
    }

    /// Closes the connection, telling the peer why (SHIP §13.4.8).
    ///
    /// The close is a handshake of its own: `connectionClose{announce}` goes out, the
    /// peer confirms, and only then does the socket close. `max_time` is what the peer is
    /// told it has to answer in, and how long this waits before closing anyway — a peer
    /// that has already gone must not hold the caller up.
    ///
    /// Announcing it matters: without it a peer cannot tell a deliberate shutdown from a
    /// network failure, and will keep retrying against a node that has gone on purpose.
    ///
    /// Cancelling it drops the socket without finishing the close handshake; the connection is gone either way.
    pub async fn close(
        mut self,
        reason: ConnectionCloseReason,
        max_time: Duration,
    ) -> Result<(), ConnectionError> {
        self.handshake.close(reason, max_time, self.clock.elapsed());
        // Bounded like the wait below: a peer that stopped reading cannot hold the close.
        let _ = tokio::time::timeout(max_time, self.flush()).await;

        // Wait for the confirmation, but not past the time the peer was given.
        let deadline = tokio::time::sleep(max_time);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                message = self.next_message() => match message {
                    Ok(message) => {
                        let _ = self.handle_message(&message);
                        if !self.is_open() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
            }
        }

        // Both ends may announce at once, and then each is owed the other's confirmation.
        self.finish().await;
        Ok(())
    }

    /// How long this connection has been up.
    pub fn age(&self) -> Duration {
        self.clock.elapsed()
    }

    /// Sends everything the handshake has queued, and everything queued before it.
    ///
    /// Cancel-safe: [`queue_control`](Self::queue_control) followed by
    /// [`drain`](Self::drain).
    pub async fn flush(&mut self) -> Result<(), ConnectionError> {
        self.queue_control()?;
        self.drain().await
    }

    /// Takes what the handshake learned from a control message.
    fn absorb_events(&mut self) {
        while let Some(event) = self.handshake.poll_event() {
            match event {
                // SHIP 1.1.0 makes `accessMethods.id` the peer's SHIP ID, which is what a
                // node needs to dial it back in the other direction.
                Event::PeerAccessMethods(methods) => self.peer_ship_id = methods.id,
                Event::PeerKeyMaterial(state) => self.peer_key_material.push(state),
                Event::PinWithheld { level } => {
                    self.pin_events.push(PinOutcome::Withheld { level });
                }
                Event::PinRejected => self.pin_events.push(PinOutcome::Rejected),
                Event::PeerPinVerified => {
                    let level = self.store.award_pin_trust(&self.peer);
                    self.pin_events.push(PinOutcome::Verified { level });
                }
                Event::PeerPinInvalid { .. } => self.store.count_invalid_pin(&self.peer),
                Event::Aborted(reason) => self.ended = Some(reason),
                Event::PeerKeyMaterialCounter { update_counter } => {
                    self.peer_key_counter = Some(update_counter);
                }
                _ => {}
            }
        }
    }

    /// The `updateCounter` the peer announced in its `hello`, if it announced one.
    ///
    /// A peer that announces nothing is a peer speaking SHIP 1.0.1, which has no
    /// certificate-update mechanism at all.
    pub fn peer_key_counter(&self) -> Option<u16> {
        self.peer_key_counter
    }

    /// Takes what has happened about PINs since this was last called (SHIP §12.5).
    pub fn take_pin_events(&mut self) -> Vec<PinOutcome> {
        core::mem::take(&mut self.pin_events)
    }

    /// Takes the key material the peer has announced since this was last called.
    pub fn take_peer_key_material(&mut self) -> Vec<crate::ship::KeyMaterialState> {
        core::mem::take(&mut self.peer_key_material)
    }

    /// Asks the peer for its key material (SHIP §12.1.3.4).
    ///
    /// `known_update_counter` is what this node has stored for it.
    ///
    /// Cancel-safe: the request is queued before anything awaits.
    pub async fn request_key_material(
        &mut self,
        known_update_counter: u16,
    ) -> Result<(), ConnectionError> {
        self.handshake.request_key_material(known_update_counter);
        self.flush().await
    }

    /// Announces `keys` as this node's key material (SHIP §12.1.3.2). A node that dials or
    /// accepts again needs them too: [`Node::set_key_material`](super::Node::set_key_material).
    ///
    /// Cancel-safe: the announcement is queued before anything awaits.
    pub async fn send_key_material(
        &mut self,
        keys: crate::ship::OwnKeys,
    ) -> Result<(), ConnectionError> {
        self.handshake.send_key_material(keys, self.clock.elapsed());
        self.flush().await
    }

    /// Queues a request for the peer's key material; see
    /// [`request_key_material`](Self::request_key_material) and [`queue`](Self::queue).
    pub fn queue_key_request(&mut self, known_update_counter: u16) -> Result<(), ConnectionError> {
        self.handshake.request_key_material(known_update_counter);
        self.queue_control()
    }

    /// Queues this node's key material; see [`send_key_material`](Self::send_key_material)
    /// and [`queue`](Self::queue).
    ///
    /// Does nothing when this connection has announced these already.
    pub fn queue_key_material(
        &mut self,
        keys: &crate::ship::OwnKeys,
    ) -> Result<(), ConnectionError> {
        let announced = self
            .handshake
            .key_material()
            .map(crate::ship::OwnKeys::update_counter);
        if announced == Some(keys.update_counter()) {
            return Ok(());
        }
        self.handshake
            .send_key_material(keys.clone(), self.clock.elapsed());
        self.queue_control()
    }
}

/// What happened about a PIN on one connection (SHIP §12.5).
///
/// Surfaced so an installer can tell a withheld PIN from none, and see who became the
/// commissioning tool: §12.5 makes the first peer to present a valid PIN since a factory
/// default eligible for that role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PinOutcome {
    /// The peer proved it holds this node's PIN.
    Verified {
        /// What it is trusted at now, after
        /// [`TrustStore::award_pin_trust`](super::TrustStore::award_pin_trust) applied
        /// §12.5's once-only rule. [`None`] where the peer is not in the trust store.
        level: Option<crate::ship::TrustLevel>,
    },
    /// This node's PIN was **not** sent: §12.5 forbids it below user trust 32.
    Withheld {
        /// What the peer is trusted at, which was not enough.
        level: crate::ship::TrustLevel,
    },
    /// The peer says the PIN it was sent is wrong.
    Rejected,
}

/// Tells whoever is driving a node that a peer is waiting for a person.
///
/// Called from the task running the handshake: when the peer has been told `hello: pending`,
/// and when it requires a PIN this node does not have. [`PendingPeer::awaiting`](super::PendingPeer::awaiting) says which. What a [`Hub`](crate::runtime::Hub) hands in turns it into
/// [`HubEvent::TrustRequested`](crate::runtime::HubEvent::TrustRequested) or
/// [`HubEvent::PinRequested`](crate::runtime::HubEvent::PinRequested); a consumer
/// driving [`Node::accept_reporting`](crate::runtime::Node::accept_reporting) directly
/// gets the same call.
///
/// It runs on the handshake's own task, so it must not block: send on a channel, or set a
/// flag. Every peer reported here is also in
/// [`Node::pending_peers`](crate::runtime::Node::pending_peers) for as long as it waits,
/// which is the answer for a caller that would rather poll than be called.
pub type TrustReporter = alloc::boxed::Box<dyn Fn(super::PendingPeer) + Send + Sync>;

/// Drives a [`Handshake`] over a socket until it reaches the data phase.
///
/// This is the whole of the sans-IO bargain in one function: the state machine says what
/// to send and when to wake it, and nothing here decides anything about the protocol.
///
/// Three things wake the loop: a frame, a SHIP timer, and a change to what the node knows —
/// its trust store, a refusal, a PIN. The third is what makes pairing interactive, and it is
/// the reason the loop takes the [`Node`] rather than a fixed [`Trust`]: a peer is let
/// through the moment a user approves its SKI, and turned away the moment a user refuses it
/// or withdraws the trust.
pub(crate) async fn run_handshake(
    mut socket: Socket,
    role: Role,
    mut config: HandshakeConfig,
    peer: PeerIdentity,
    node: &Node,
    report: Option<TrustReporter>,
) -> Result<ShipConnection, ConnectionError> {
    let clock = Instant::now();
    let store = node.trust_store();
    // Subscribed before anything is read, so a decision made in between is not lost:
    // `changed` reports every version this receiver has not yet seen.
    let mut decisions = store.watch();
    // Dropped however this function ends, a cancelled future included, so nothing decided
    // about this handshake outlives it.
    let registration = node.register(peer);

    let trust = node.trust_for(&peer);
    config.invalid_pins = store.get(&peer.ski).map_or(0, |known| known.invalid_pins);
    let mut handshake = Handshake::new(role, config, trust, Duration::ZERO);
    if let Some(pin) = registration.pin() {
        handshake.send_pin(pin.0, Duration::ZERO);
    }
    // §12.1.3.4 puts the peer's key-material counter in the `hello`, which happens before
    // there is a `ShipConnection` to hold it.
    let mut peer_key_counter = None;
    let mut pin_events: Vec<PinOutcome> = Vec::new();

    loop {
        // The trust may have been withdrawn since it was last looked at, and data exchange
        // is what it guards.
        let revoked =
            handshake.is_ready_for_data() && !matches!(node.trust_for(&peer), Trust::Trusted(_));
        if revoked {
            handshake.close(
                ConnectionCloseReason::RemovedConnection,
                Duration::ZERO,
                clock.elapsed(),
            );
        }

        // Everything the state machine wants to send.
        transmit(&mut socket, &mut handshake).await?;
        if revoked {
            close_socket(&mut socket, None).await;
            return Err(ConnectionError::Aborted(AbortReason::TrustRejected));
        }

        let mut awaiting = None;
        for event in core::iter::from_fn(|| handshake.poll_event()) {
            match event {
                Event::Aborted(reason) => {
                    close_socket(&mut socket, None).await;
                    return Err(ConnectionError::Aborted(reason));
                }
                Event::PeerKeyMaterialCounter { update_counter } => {
                    peer_key_counter = Some(update_counter);
                }
                // §12.5: a verified PIN earns the peer a second factor; the store applies
                // the once-only rule because only it survives the connection.
                Event::PeerPinVerified => {
                    let level = store.award_pin_trust(&peer.ski);
                    pin_events.push(PinOutcome::Verified { level });
                }
                Event::PeerPinInvalid { .. } => store.count_invalid_pin(&peer.ski),
                Event::PinWithheld { level } => {
                    pin_events.push(PinOutcome::Withheld { level });
                }
                Event::PinRejected => {
                    pin_events.push(PinOutcome::Rejected);
                    awaiting = Some(Some(Awaiting::Pin));
                }
                Event::PinSent => {
                    node.discard_pin(&peer.ski);
                    awaiting = Some(None);
                }
                Event::PeerPinState(PinState::Required) if registration.pin().is_none() => {
                    awaiting = Some(Some(Awaiting::Pin));
                }
                Event::TrustRequired => awaiting = Some(Some(Awaiting::Trust)),
                _ => {}
            }
        }
        // Listed before the callback: a consumer woken by `report` and asking the node what
        // is waiting must not race the bookkeeping.
        if let Some(awaiting) = awaiting
            && let Some(pending) = registration.set_awaiting(awaiting)
            && let Some(report) = &report
        {
            report(pending);
        }

        if handshake.is_ready_for_data() {
            drop(registration);
            store.presented(&peer.ski, peer.fingerprint);
            if handshake.peer_pin_state() != Some(PinState::Optional) {
                node.discard_pin(&peer.ski);
            }
            // §13.4.6: ask where else the peer can be reached. The answer arrives
            // whenever it arrives; the implementation guide §2.1 forbids waiting for it.
            handshake.request_access_methods();
            let mut connection = ShipConnection {
                socket,
                handshake,
                clock,
                peer: peer.ski,
                peer_fingerprint: peer.fingerprint,
                peer_ship_id: None,
                store: store.clone(),
                awaiting_pong: false,
                pin_events,
                peer_key_material: Vec::new(),
                peer_key_counter,
                ended: None,
                outbox: VecDeque::new(),
                unflushed: false,
                stalled_since: None,
            };
            connection.flush().await?;
            return Ok(connection);
        }

        // Wait for the peer, for the next timer the state machine asked for, or for a
        // decision. Reading the socket is cancel-safe, so losing the race costs nothing;
        // the timer and the watch are re-armed on the next turn.
        let deadline = handshake.poll_timeout();
        let wait = deadline.map(|at| at.saturating_sub(clock.elapsed()));
        let frame = tokio::select! {
            frame = socket.next() => frame,
            _ = tokio::time::sleep(wait.unwrap_or(Duration::ZERO)), if wait.is_some() => {
                handshake.handle_timeout(clock.elapsed())?;
                continue;
            }
            Ok(()) = decisions.changed() => {
                let now = clock.elapsed();
                match registration.verdict() {
                    Some(Verdict::Refused) => handshake.set_trust(Trust::Rejected, now)?,
                    Some(Verdict::Superseded) => return Err(ConnectionError::TooManyConnections),
                    None => {
                        let trust = node.trust_for(&peer);
                        if matches!(trust, Trust::Trusted(_)) {
                            registration.trust_granted();
                        }
                        handshake.set_trust(trust, now)?;
                        if let Some(pin) = registration.pin() {
                            handshake.send_pin(pin.0, now);
                        }
                    }
                }
                continue;
            }
        };

        let Some(frame) = frame else {
            return Err(ConnectionError::Closed);
        };
        match frame? {
            Message::Binary(bytes) => {
                let message = match ShipMessage::decode(&bytes) {
                    Ok(message) => message,
                    Err(error) => {
                        handshake.handle_malformed()?;
                        transmit(&mut socket, &mut handshake).await?;
                        close_socket(&mut socket, None).await;
                        return Err(error.into());
                    }
                };
                handshake.handle_message(message, clock.elapsed())?;
            }
            Message::Text(_) => {
                close_socket(&mut socket, Some(not_binary())).await;
                return Err(ConnectionError::NotBinary);
            }
            Message::Close(_) => return Err(ConnectionError::Closed),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

/// Sends everything a handshake has queued, to a peer that keeps reading.
async fn transmit(socket: &mut Socket, handshake: &mut Handshake) -> Result<(), ConnectionError> {
    while let Some(message) = handshake.poll_transmit() {
        let sent = socket.send(Message::Binary(message.encode()?.into()));
        tokio::time::timeout(super::WRITE_STALL_TIMEOUT, sent)
            .await
            .map_err(|_| ConnectionError::Timeout)??;
    }
    Ok(())
}

/// Closes a socket, for no longer than [`CLOSE_MAX_TIME`](super::CLOSE_MAX_TIME).
///
/// It reads until the peer has closed too. Dropping a TCP socket with unread input resets
/// it, and a reset discards what the peer has not read yet: the message that says why the
/// connection ends.
async fn close_socket(socket: &mut Socket, frame: Option<CloseFrame>) {
    let _ = tokio::time::timeout(super::CLOSE_MAX_TIME, async {
        if socket.close(frame).await.is_ok() {
            while let Some(Ok(_)) = socket.next().await {}
        }
    })
    .await;
}

/// The answer to a frame that is not binary, which SHIP §10.3 forbids.
fn not_binary() -> CloseFrame {
    CloseFrame {
        code: 1003.into(),
        reason: "SHIP carries binary frames only".into(),
    }
}

/// Confirms the peer agreed to speak SHIP, and nothing else.
pub(crate) fn check_subprotocol(
    negotiated: Option<&tokio_tungstenite::tungstenite::http::HeaderValue>,
) -> Result<(), ConnectionError> {
    match negotiated.and_then(|value| value.to_str().ok()) {
        Some(SUBPROTOCOL) => Ok(()),
        _ => Err(ConnectionError::WrongSubprotocol),
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    use super::super::Endpoint;
    use super::*;
    use crate::cert::{self, CertParams, Identity};
    use crate::tls::ShipTls;

    fn identity(name: &str) -> Identity {
        cert::self_signed(CertParams::new(name)).expect("an identity")
    }

    fn node(identity: Identity, trusted: impl IntoIterator<Item = Ski>) -> Node {
        Node::new(
            "i:46925_u:N",
            ShipTls::new(identity),
            TrustStore::with(trusted),
        )
    }

    /// The cipher suites a SHIP node does not offer, which is a peer with nothing in common.
    fn foreign_suites() -> Arc<CryptoProvider> {
        #[cfg(feature = "aws-lc-rs")]
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        #[cfg(not(feature = "aws-lc-rs"))]
        let provider = rustls::crypto::ring::default_provider();
        let cipher_suites = provider
            .cipher_suites
            .iter()
            .copied()
            .filter(|suite| {
                suite.version() == &rustls::version::TLS12
                    && alloc::format!("{:?}", suite.suite()).contains("ECDHE_RSA")
            })
            .collect();
        Arc::new(CryptoProvider {
            cipher_suites,
            ..provider
        })
    }

    async fn listener() -> (tokio::net::TcpListener, std::net::SocketAddr) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    /// As the server, this node saw everything the peer offers and can say what is wrong.
    #[tokio::test]
    async fn a_dialling_peer_with_no_common_cipher_suite_is_named_as_such() {
        let (listener, address) = listener().await;
        let client = tokio::spawn(async move {
            let config = rustls::ClientConfig::builder_with_provider(foreign_suites())
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
            let stream = TcpStream::connect(address).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("ship.local").unwrap();
            tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect(name, stream)
                .await
                .is_err()
        });
        let (stream, _) = listener.accept().await.unwrap();
        let error = node(identity("i:46925_u:S"), [])
            .accept(stream)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ConnectionError::NoCommonCipherSuite),
            "{error:?}"
        );
        assert!(error.to_string().contains("SHIP 9.1"), "{error}");
        assert!(client.await.unwrap());
    }

    /// As the client, all this node gets is the alert; it says so, and what usually causes it.
    #[tokio::test]
    async fn a_listening_peer_with_no_common_cipher_suite_answers_with_an_alert() {
        let (listener, address) = listener().await;
        let server = tokio::spawn(async move {
            let own = identity("i:46925_u:S");
            let config = rustls::ServerConfig::builder_with_provider(foreign_suites())
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    alloc::vec![
                        CertificateDer::from_pem_slice(own.certificate_pem().as_bytes()).unwrap()
                    ],
                    PrivateKeyDer::from_pem_slice(own.key_pem().as_bytes()).unwrap(),
                )
                .unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(stream)
                .await
                .is_err()
        });
        let error = node(identity("i:46925_u:C"), [])
            .connect(address)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                ConnectionError::TlsRefused(rustls::AlertDescription::HandshakeFailure)
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("usual cause"), "{error}");
        assert!(server.await.unwrap());
    }

    /// A certificate whose SKI is not its key's is refused by whichever end meets it, and
    /// the other end hears that its certificate was the trouble.
    #[tokio::test]
    async fn a_refused_certificate_is_not_mistaken_for_a_cipher_gap() {
        for forger_dials in [true, false] {
            let victim = identity("i:46925_u:V").ski;
            let forger = node(cert::claiming(victim, "i:46925_u:F"), []);
            let honest = node(identity("i:46925_u:H"), [victim]);
            let (client, server) = if forger_dials {
                (forger, honest)
            } else {
                (honest, forger)
            };
            let (listener, address) = listener().await;
            let accepted = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                server.accept(stream).await.unwrap_err()
            });
            let dialled = client.connect(address).await.unwrap_err();
            let accepted = accepted.await.unwrap();
            let (honest, forger) = if forger_dials {
                (accepted, dialled)
            } else {
                (dialled, accepted)
            };
            assert!(
                matches!(honest, ConnectionError::CertificateRefused(_)),
                "{honest:?}"
            );
            assert!(
                matches!(forger, ConnectionError::TlsRefused(alert)
                    if alert != rustls::AlertDescription::HandshakeFailure),
                "{forger:?}"
            );
        }
    }

    /// SHIP §9.4 and §10.2: the host, port and path of the request are the discovered ones.
    #[tokio::test]
    async fn a_dial_presents_the_host_and_path_it_was_given() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let (listener, address) = listener().await;
        let server = tokio::spawn(async move {
            let tls = ShipTls::new(identity("i:46925_u:S"));
            let (stream, _) = listener.accept().await.unwrap();
            let stream = tokio_rustls::TlsAcceptor::from(tls.server_config().unwrap())
                .accept(stream)
                .await
                .unwrap();
            let name = stream.get_ref().1.server_name().map(String::from);
            let mut asked = None;
            #[allow(clippy::result_large_err)]
            let _ = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &Request, response: Response| {
                    let host = request.headers()["Host"].to_str().unwrap().to_string();
                    asked = Some((host, request.uri().path().to_string()));
                    Ok(response)
                },
            )
            .await;
            (name, asked)
        });
        let endpoint = Endpoint {
            host: Some("HeatPump-1.local".into()),
            path: "/eebus/ship/".into(),
            ..Endpoint::from(address)
        };
        let (stream, _) = endpoint.open().await.unwrap();
        // The bare server agrees to no subprotocol, which ends it there.
        let error = node(identity("i:46925_u:C"), [])
            .connect_over_reporting(stream, &endpoint, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::WrongSubprotocol | ConnectionError::WebSocket(_)
        ));
        let (name, asked) = server.await.unwrap();
        assert!(name.unwrap().eq_ignore_ascii_case("heatpump-1.local"));
        let (host, path) = asked.expect("a request");
        assert!(
            host.eq_ignore_ascii_case(&alloc::format!("heatpump-1.local:{}", address.port())),
            "{host}"
        );
        assert_eq!(path, "/eebus/ship/");
    }

    /// Every binary frame a peer sends until it closes, which it has to do well inside the
    /// ten seconds that are the least a `CmiTimeout` may be.
    async fn frames_until_closed(socket: &mut Socket) -> Vec<Vec<u8>> {
        let read = async {
            let mut frames = Vec::new();
            while let Some(Ok(frame)) = socket.next().await {
                if let Message::Binary(bytes) = frame {
                    frames.push(bytes.to_vec());
                }
            }
            frames
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("the peer closes the connection")
    }

    /// `PAR_cmiInvalidMessageType` and `PAR_cmiInvalidCmiHead` of the test specification.
    const INVALID_CMI: [[u8; 2]; 2] = [[0x01, 0x00], [0x00, 0x01]];

    /// TC_SHIP_CMI_001: a server waits for the client's CMI message, answers an invalid one
    /// with its own, and closes.
    #[tokio::test]
    async fn tc_ship_cmi_001_a_server_answers_an_invalid_cmi_and_closes() {
        for invalid in INVALID_CMI {
            let tool = ShipTls::new(identity("i:46925_u:T"));
            let dut = node(identity("i:46925_u:S"), [tool.ski()]);
            let (listener, address) = listener().await;
            let accepted = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                dut.accept(stream).await.map(drop)
            });
            let stream = TcpStream::connect(address).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("ship.local").unwrap();
            let stream = tokio_rustls::TlsConnector::from(tool.client_config().unwrap())
                .connect(name, stream)
                .await
                .unwrap();
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            let mut request = "wss://ship.local/ship/".into_client_request().unwrap();
            request
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", SUBPROTOCOL.parse().unwrap());
            let (mut socket, _) =
                tokio_tungstenite::client_async(request, tokio_rustls::TlsStream::Client(stream))
                    .await
                    .unwrap();

            let early = tokio::time::timeout(Duration::from_millis(200), socket.next()).await;
            assert!(early.is_err(), "the server waits: {early:?}");
            socket
                .send(Message::Binary(invalid.to_vec().into()))
                .await
                .unwrap();
            assert_eq!(frames_until_closed(&mut socket).await, [[0x00, 0x00]]);
            assert!(accepted.await.unwrap().is_err());
        }
    }

    /// TC_SHIP_CMI_002: a client sends its CMI message, and on an invalid answer closes
    /// without another word.
    #[tokio::test]
    async fn tc_ship_cmi_002_a_client_closes_on_an_invalid_cmi() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        for invalid in INVALID_CMI {
            let tool = ShipTls::new(identity("i:46925_u:T"));
            let dut = node(identity("i:46925_u:C"), [tool.ski()]);
            let (listener, address) = listener().await;
            let dialled = tokio::spawn(async move { dut.connect(address).await.map(drop) });
            let (stream, _) = listener.accept().await.unwrap();
            let stream = tokio_rustls::TlsAcceptor::from(tool.server_config().unwrap())
                .accept(stream)
                .await
                .unwrap();
            #[allow(clippy::result_large_err)]
            let agree = |_: &Request, mut response: Response| {
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", SUBPROTOCOL.parse().unwrap());
                Ok(response)
            };
            let mut socket =
                tokio_tungstenite::accept_hdr_async(tokio_rustls::TlsStream::Server(stream), agree)
                    .await
                    .unwrap();
            let first = socket.next().await.unwrap().unwrap();
            assert_eq!(first, Message::Binary([0x00, 0x00].to_vec().into()));
            socket
                .send(Message::Binary(invalid.to_vec().into()))
                .await
                .unwrap();
            assert!(frames_until_closed(&mut socket).await.is_empty());
            assert!(dialled.await.unwrap().is_err());
        }
    }

    /// Addresses are tried in turn, and one that refuses does not end the attempt.
    #[tokio::test]
    async fn an_endpoint_falls_back_to_its_next_address() {
        let (gone, dead) = listener().await;
        drop(gone);
        let (_listener, alive) = listener().await;
        let endpoint = Endpoint {
            addresses: alloc::vec![dead, alive],
            ..Endpoint::from(dead)
        };
        assert_eq!(endpoint.open().await.unwrap().1, alive);
    }
}
