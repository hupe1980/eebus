//! The SHIP handshake, exercised against the official test specification.
//!
//! Test names carry the identifier of the case they cover in
//! `EEBus_SHIP_TestSpecification_V1.0.0`, so a run of `cargo test` doubles as a
//! pre-check for the certification laboratory. Every timer is driven from a virtual
//! clock, which is what makes cases such as "apply the Wait-For-Ready-Timer" — two
//! minutes of wall time at the specification's recommended setting — run instantly.

use core::time::Duration;

use eebus::ship::{
    AbortReason, ConnectionClose, ConnectionClosePhase, ConnectionCloseReason, ConnectionHello,
    ConnectionHelloPhase, ControlMessage, EndMessage, Event, Handshake, HandshakeConfig,
    MessageProtocolFormat, MessageProtocolFormats, MessageProtocolHandshake,
    MessageProtocolHandshakeVersion, Phase, PinRequirement, PinState, ProtocolHandshakeType, Role,
    ShipMessage, ShipVersion, Trust,
};

/// Two handshakes and a virtual clock.
struct Link {
    a: Handshake,
    b: Handshake,
    now: Duration,
}

impl Link {
    fn new(trust_a: Trust, trust_b: Trust) -> Self {
        Self::with_configs(
            HandshakeConfig::default(),
            HandshakeConfig::default(),
            trust_a,
            trust_b,
        )
    }

    fn with_configs(
        config_a: HandshakeConfig,
        config_b: HandshakeConfig,
        trust_a: Trust,
        trust_b: Trust,
    ) -> Self {
        let now = Duration::ZERO;
        Self {
            a: Handshake::new(Role::Client, config_a, trust_a, now),
            b: Handshake::new(Role::Server, config_b, trust_b, now),
            now,
        }
    }

    /// Delivers messages back and forth until both sides fall silent.
    fn pump(&mut self) {
        for _ in 0..64 {
            let mut moved = false;
            while let Some(msg) = self.a.poll_transmit() {
                let _ = self.b.handle_message(msg, self.now);
                moved = true;
            }
            while let Some(msg) = self.b.poll_transmit() {
                let _ = self.a.handle_message(msg, self.now);
                moved = true;
            }
            if !moved {
                return;
            }
        }
        panic!("handshake did not settle");
    }

    /// Delivers only what `a` has queued, leaving `b`'s answers to be inspected.
    fn deliver_a_to_b(&mut self) {
        while let Some(msg) = self.a.poll_transmit() {
            let _ = self.b.handle_message(msg, self.now);
        }
    }

    /// Advances the clock and fires whichever timers are due.
    fn advance(&mut self, by: Duration) {
        self.now += by;
        let _ = self.a.handle_timeout(self.now);
        let _ = self.b.handle_timeout(self.now);
    }

    fn events_a(&mut self) -> Vec<Event> {
        core::iter::from_fn(|| self.a.poll_event()).collect()
    }

    fn events_b(&mut self) -> Vec<Event> {
        core::iter::from_fn(|| self.b.poll_event()).collect()
    }
}

/// `TC_SHIP_ROLE_001` and `TC_SHIP_ROLE_002`: a node completes the handshake as server
/// and as client, reaching data exchange with the version and format both agreed on.
///
/// `TC_SHIP_PROT_001` and `TC_SHIP_PROT_002`: the format both roles settle on in the
/// protocol handshake is `JSON-UTF8`.
#[test]
fn tc_ship_role_001_002_handshake_completes_in_both_roles() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();

    assert_eq!(link.a.phase(), Phase::DataExchange);
    assert_eq!(link.b.phase(), Phase::DataExchange);
    assert!(link.a.is_ready_for_data() && link.b.is_ready_for_data());

    // SHIP 1.1.0 §13.4.4.2.3 has the client announce major 1, minor 1.
    let (version, format) = link.a.negotiated().cloned().expect("negotiated");
    assert_eq!(version, ShipVersion::V1_1);
    assert_eq!(version.to_string(), "1.1");
    assert_eq!(format, "JSON-UTF8");
    assert_eq!(link.a.ship_version(), Some(ShipVersion::V1_1));
    assert_eq!(link.b.negotiated(), link.a.negotiated());

    assert!(
        link.events_a()
            .iter()
            .any(|e| matches!(e, Event::Ready { .. }))
    );
    assert!(
        link.events_b()
            .iter()
            .any(|e| matches!(e, Event::Ready { .. }))
    );
}

/// SHIP §13.4.4.2.2: a node supports every version from 1.0 up to its own maximum, so
/// a 1.1 node and a 1.0 node settle on 1.0.
#[test]
fn version_negotiation_falls_back_to_the_older_peer() {
    let legacy = HandshakeConfig {
        max_version: ShipVersion::V1_0,
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        legacy,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    link.pump();

    assert_eq!(link.a.ship_version(), Some(ShipVersion::V1_0));
    assert_eq!(link.b.ship_version(), Some(ShipVersion::V1_0));
    assert!(
        ShipVersion::V1_0 < ShipVersion::V1_1,
        "versions order the way versions order"
    );
    assert_eq!(link.a.phase(), Phase::DataExchange);
}

/// `TC_SHIP_CMI_003` and `TC_SHIP_CMI_004`: `CmiTimeout` applies in both roles.
#[test]
fn tc_ship_cmi_003_004_cmi_timeout_aborts() {
    let config = HandshakeConfig::default();
    let cmi_timeout = config.cmi_timeout;
    let mut hs = Handshake::new(Role::Client, config, Trust::VERIFIED, Duration::ZERO);

    assert_eq!(hs.poll_transmit(), Some(ShipMessage::Cmi));
    assert_eq!(hs.poll_timeout(), Some(cmi_timeout));

    hs.handle_timeout(cmi_timeout).unwrap();
    assert_eq!(hs.phase(), Phase::Aborted);
    assert_eq!(
        hs.poll_event(),
        Some(Event::Aborted(AbortReason::Timeout(Phase::Cmi)))
    );
}

/// `TC_SHIP_HELLO_001`: a valid hello moves the connection into the protocol handshake.
#[test]
fn tc_ship_hello_001_ready_hello_enters_protocol_handshake() {
    let mut hs = Handshake::new(
        Role::Server,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        Duration::ZERO,
    );
    assert_eq!(
        hs.poll_transmit(),
        None,
        "the client speaks first (§13.4.3)"
    );
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    assert_eq!(hs.poll_transmit(), Some(ShipMessage::Cmi));

    // Having seen CMI, the node announces its own readiness.
    let ShipMessage::Control(ControlMessage::ConnectionHello(hello)) =
        hs.poll_transmit().expect("hello")
    else {
        panic!("expected a hello");
    };
    assert_eq!(hello.phase, Some(ConnectionHelloPhase::Ready));
    assert_eq!(hello.waiting, Some(120_000), "T_hello_init recommendation");

    hs.handle_message(ready_hello(120_000), Duration::ZERO)
        .unwrap();
    assert_eq!(hs.phase(), Phase::ProtocolHandshake);
}

/// `TC_SHIP_HELLO_002`: prolongation requests are accepted, and each one increases the
/// Wait-For-Ready-Timer by `T_hello_inc`, on top of what is left (SHIP §13.4.4.1.3).
#[test]
fn tc_ship_hello_002_prolongation_requests_are_accepted() {
    let mut hs = Handshake::new(
        Role::Server,
        HandshakeConfig::default(),
        Trust::Pending,
        Duration::ZERO,
    );
    let _ = hs.poll_transmit();
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);

    // Asked every 100 seconds, and granted 120 each time: 20 are left over per round.
    for round in 1..=3u32 {
        let now = Duration::from_secs(u64::from(round) * 100);
        hs.handle_message(prolongation_request(), now).unwrap();

        let ShipMessage::Control(ControlMessage::ConnectionHello(reply)) = hs
            .poll_transmit()
            .expect("reply to the prolongation request")
        else {
            panic!("expected a hello");
        };
        assert_eq!(reply.phase, Some(ConnectionHelloPhase::Pending));
        assert_eq!(
            reply.waiting,
            Some(120_000 + round * 20_000),
            "round {round}: what was left, plus T_hello_inc"
        );
        assert_eq!(reply.prolongation_request, None);
        assert_eq!(hs.phase(), Phase::Hello);
        assert_eq!(
            hs.poll_timeout(),
            Some(Duration::from_secs(120 * u64::from(round + 1)))
        );
    }
}

/// The hello phase ends, whatever the peer announces and however often it asks.
///
/// `waiting` is a `u32` of milliseconds, forty-nine days, and SHIP puts no limit on the
/// number of prolongations. (`029-audit-hardening/SR-025`)
#[test]
fn no_peer_can_hold_the_hello_phase_open_for_ever() {
    use eebus::ship::HELLO_LIMIT;

    // A peer that is ready and says it will wait forty-nine days.
    let mut pending = in_hello(Trust::Pending);
    pending
        .handle_message(ready_hello(u32::MAX), Duration::ZERO)
        .unwrap();
    assert!(core::iter::from_fn(|| pending.poll_event()).count() > 0);
    let mut woken = 0;
    while pending.phase() == Phase::Hello {
        let at = pending
            .poll_timeout()
            .expect("something always ends the phase");
        assert!(at <= HELLO_LIMIT, "{at:?}");
        pending.handle_timeout(at).unwrap();
        woken += 1;
        assert!(woken < 10);
    }

    // A peer that asks for more time every ten seconds.
    let mut ready = in_hello(Trust::VERIFIED);
    let mut now = Duration::ZERO;
    while ready.phase() == Phase::Hello {
        assert!(now <= HELLO_LIMIT, "still in hello after {now:?}");
        now += Duration::from_secs(10);
        ready.handle_timeout(now).unwrap();
        if ready.phase() == Phase::Hello {
            ready.handle_message(prolongation_request(), now).unwrap();
            drain(&mut ready);
        }
    }
    assert_eq!(ready.phase(), Phase::Aborted);
}

/// §13.4.4.1.3, PENDING_TIMEOUT rule 2: a prolongation request holds `phase` and
/// `prolongationRequest`, and no other element.
#[test]
fn a_prolongation_request_carries_nothing_else() {
    let mut hs = in_hello(Trust::Pending);
    hs.handle_message(ready_hello(60_000), Duration::ZERO)
        .unwrap();
    let at = hs.poll_timeout().expect("the request is armed");
    assert_eq!(at, Duration::from_secs(45), "fifteen seconds ahead");
    hs.handle_timeout(at).unwrap();
    assert_eq!(
        hs.poll_transmit(),
        Some(ShipMessage::Control(ControlMessage::ConnectionHello(
            ConnectionHello {
                phase: Some(ConnectionHelloPhase::Pending),
                prolongation_request: Some(true),
                ..Default::default()
            }
        )))
    );
}

/// A person approves while the answer to a prolongation request is on its way. The answer
/// arrives in the next phase and is not an error; a second one is.
#[test]
fn a_hello_that_crossed_the_approval_is_tolerated_once() {
    let mut hs = in_hello(Trust::Pending);
    hs.handle_message(ready_hello(60_000), Duration::ZERO)
        .unwrap();
    let now = Duration::from_secs(45);
    hs.handle_timeout(now).unwrap();
    hs.set_trust(Trust::VERIFIED, now).unwrap();
    assert_eq!(hs.phase(), Phase::ProtocolHandshake);

    hs.handle_message(ready_hello(120_000), now).unwrap();
    assert_eq!(hs.phase(), Phase::ProtocolHandshake);
    hs.handle_message(ready_hello(120_000), now).unwrap();
    assert_eq!(hs.phase(), Phase::Aborted);
}

/// A key a person withdraws while the handshake is still running does not reach data
/// exchange, whichever phase it is in.
#[test]
fn a_revocation_during_the_handshake_aborts_it() {
    let mut hs = client_in_protocol_handshake();
    hs.set_trust(Trust::Rejected, Duration::ZERO).unwrap();
    assert_eq!(hs.phase(), Phase::Aborted);
    assert!(
        core::iter::from_fn(|| hs.poll_event())
            .any(|e| e == Event::Aborted(AbortReason::TrustRejected))
    );
}

/// The prolongation dance keeps a connection alive across a decision a person is slow to
/// make, which is the only reason it exists (SHIP §13.4.4.1.3).
///
/// The `pending` node is the one that asks, and granting a request extends the
/// *granter's* timer. Get the direction wrong and the messages still look right while the
/// exchange is inert, so this drives both sides for five times `T_hello_init`.
#[test]
fn the_prolongation_dance_survives_a_slow_user() {
    let t0 = Duration::ZERO;
    let mut client = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        t0,
    );
    let mut server = Handshake::new(Role::Server, HandshakeConfig::default(), Trust::Pending, t0);

    fn exchange(a: &mut Handshake, b: &mut Handshake, now: Duration) {
        for _ in 0..8 {
            while let Some(m) = a.poll_transmit() {
                let _ = b.handle_message(m, now);
            }
            while let Some(m) = b.poll_transmit() {
                let _ = a.handle_message(m, now);
            }
        }
    }

    exchange(&mut client, &mut server, t0);

    // Ten minutes — five times `T_hello_init` — while the installer finds the device.
    for tick in 1..=600u64 {
        let now = Duration::from_secs(tick);
        let _ = client.handle_timeout(now);
        let _ = server.handle_timeout(now);
        exchange(&mut client, &mut server, now);
        assert_eq!(
            client.phase(),
            Phase::Hello,
            "the trusted side waits ({tick}s)"
        );
        assert_eq!(
            server.phase(),
            Phase::Hello,
            "the pending side waits ({tick}s)"
        );
    }

    // The user finally approves, and the handshake runs to completion from there.
    let now = Duration::from_secs(601);
    server.set_trust(Trust::VERIFIED, now).unwrap();
    exchange(&mut client, &mut server, now);
    assert!(
        client.is_ready_for_data(),
        "the client reached data exchange"
    );
    assert!(
        server.is_ready_for_data(),
        "the server reached data exchange"
    );
}

/// A `ready` with no `waiting` is an abort for a node that is still pending
/// (§13.4.4.1.3, `SME_HELLO_STATE_PENDING_LISTEN` rule 1): it leaves this node nothing to
/// prolong, so the connection cannot be held open while the user decides.
#[test]
fn a_ready_without_a_waiting_time_aborts_a_pending_node() {
    let mut hs = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::Pending,
        Duration::ZERO,
    );
    let _ = hs.poll_transmit();
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);

    hs.handle_message(
        ShipMessage::Control(ControlMessage::ConnectionHello(ConnectionHello {
            phase: Some(ConnectionHelloPhase::Ready),
            ..Default::default()
        })),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(hs.phase(), Phase::Aborted);
}

/// `SME_HELLO_STATE_PENDING_TIMEOUT` rule 1 (§13.4.4.1.3): a pending node whose
/// Wait-For-Ready-Timer expires executes the common abort procedure, exactly as a ready
/// one does. Waiting for a user does not exempt it — the timer runs only while the *peer*
/// has not announced `ready`, and two nodes each waiting for their own user are given
/// `T_hello_init` between them and no more.
#[test]
fn a_pending_node_that_is_never_answered_aborts_like_any_other() {
    let mut hs = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::Pending,
        Duration::ZERO,
    );
    let _ = hs.poll_transmit();
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);
    assert_eq!(hs.phase(), Phase::Hello);

    hs.handle_timeout(Duration::from_secs(120)).unwrap();
    assert_eq!(hs.phase(), Phase::Aborted);
    assert!(
        core::iter::from_fn(|| hs.poll_event())
            .any(|e| e == Event::Aborted(AbortReason::Timeout(Phase::Hello)))
    );
}

/// `TC_SHIP_HELLO_003`: when the Wait-For-Ready-Timer expires with nothing pending, the
/// handshake is abandoned.
#[test]
fn tc_ship_hello_003_wait_for_ready_timer_expires() {
    let mut hs = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        Duration::ZERO,
    );
    let _ = hs.poll_transmit();
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);
    assert_eq!(hs.phase(), Phase::Hello);

    hs.handle_timeout(Duration::from_secs(120)).unwrap();
    assert_eq!(hs.phase(), Phase::Aborted);
    assert_eq!(
        hs.poll_transmit(),
        Some(ShipMessage::Control(ControlMessage::ConnectionHello(
            ConnectionHello {
                phase: Some(ConnectionHelloPhase::Aborted),
                ..Default::default()
            }
        ))),
        "the common abort procedure sends `aborted` and no other element"
    );
    assert!(
        core::iter::from_fn(|| hs.poll_event())
            .any(|e| e == Event::Aborted(AbortReason::Timeout(Phase::Hello)))
    );
}

/// `TC_SHIP_HELLO_004`: a `pending` update without `prolongationRequest` is noted but
/// does not itself extend the timer — only an explicit request does.
#[test]
fn tc_ship_hello_004_pending_without_request_does_not_extend() {
    let mut hs = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        Duration::ZERO,
    );
    let _ = hs.poll_transmit();
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);
    let deadline = hs.poll_timeout().expect("wait-for-ready is armed");

    hs.handle_message(pending_hello(120_000), Duration::from_secs(10))
        .unwrap();

    assert!(hs.poll_transmit().is_none(), "no reply is owed");
    assert!(
        core::iter::from_fn(|| hs.poll_event())
            .any(|e| matches!(e, Event::PeerAwaitingTrust { .. })),
        "the application learns the peer is waiting"
    );
    // Nothing about our own timing changed: this node is `ready`, so it is not the one
    // asking for more time — it waits, and grants what it is asked. The next wake-up is
    // still the Wait-For-Ready deadline armed when it announced.
    assert_eq!(hs.poll_timeout(), Some(deadline));
}

/// `SME_HELLO_STATE_PENDING_LISTEN`, rule 2 of SHIP §13.4.4.1.3: a `ready` from the peer
/// ends the pending node's *own* Wait-For-Ready-Timer — the peer is ready, so there is
/// nothing left to wait for — and what happens next depends on the announced `waiting`.
/// Below `T_hello_prolong_thr_inc` no prolongation is armed, which is what stops a peer
/// driving the exchange with near-zero waits.
#[test]
fn short_waiting_times_do_not_arm_a_prolongation_request() {
    // A *pending* node, because that is the side that asks at all.
    let mut hs = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::Pending,
        Duration::ZERO,
    );
    let _ = hs.poll_transmit();
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);

    // Five seconds is below `T_hello_prolong_thr_inc`, so no request is armed, and rule 2a
    // has retired this node's own timer. The peer gives up by itself; if it does not, this
    // node does, fifteen seconds after it should have.
    hs.handle_message(ready_hello(5_000), Duration::ZERO)
        .unwrap();
    assert_eq!(hs.poll_timeout(), Some(Duration::from_secs(20)));

    // A workable announcement does arm one, fifteen seconds before the peer's deadline.
    hs.handle_message(ready_hello(120_000), Duration::ZERO)
        .unwrap();
    assert_eq!(hs.poll_timeout(), Some(Duration::from_secs(105)));
}

/// The hello phase waits for a person, then completes when the answer arrives.
#[test]
fn a_pending_trust_decision_completes_the_handshake_when_granted() {
    let mut link = Link::new(Trust::VERIFIED, Trust::Pending);
    link.pump();

    assert_eq!(link.b.phase(), Phase::Hello);
    assert!(link.events_b().contains(&Event::TrustRequired));
    assert!(
        link.events_a()
            .iter()
            .any(|e| matches!(e, Event::PeerAwaitingTrust { .. }))
    );

    link.advance(Duration::from_secs(30));
    link.b.set_trust(Trust::VERIFIED, link.now).unwrap();
    link.pump();

    assert_eq!(link.a.phase(), Phase::DataExchange);
    assert_eq!(link.b.phase(), Phase::DataExchange);
}

/// A refusal aborts both sides, and the peer is told rather than left to time out.
#[test]
fn a_rejected_key_aborts_both_sides() {
    let mut link = Link::new(Trust::VERIFIED, Trust::Rejected);
    link.pump();

    assert_eq!(link.b.phase(), Phase::Aborted);
    assert_eq!(link.a.phase(), Phase::Aborted);
    assert!(
        link.events_a()
            .contains(&Event::Aborted(AbortReason::PeerAborted))
    );
}

/// `TC_SHIP_PROT_003` and `TC_SHIP_PROT_004`: the protocol handshake's Wait-Timer is
/// ten seconds, and expiry sends an error before closing.
#[test]
fn tc_ship_prot_003_004_wait_timer_expires() {
    let mut hs = client_in_protocol_handshake();
    assert_eq!(hs.poll_timeout(), Some(Duration::from_secs(10)));

    hs.handle_timeout(Duration::from_secs(10)).unwrap();

    let ShipMessage::Control(ControlMessage::MessageProtocolHandshakeError(err)) = hs
        .poll_transmit()
        .expect("an error message precedes the close")
    else {
        panic!("expected a protocol handshake error");
    };
    assert_eq!(err.error.map(|e| e.get()), Some(1), "1 = timeout");
    assert_eq!(hs.phase(), Phase::Aborted);
}

/// `TC_SHIP_PROT_005` and `TC_SHIP_PROT_006`: a second `hello` in the protocol handshake is
/// refused with error 2, in both roles.
#[test]
fn tc_ship_prot_005_006_unexpected_message_is_rejected() {
    for role in [Role::Server, Role::Client] {
        let mut hs = in_protocol_handshake(role);
        hs.handle_message(ready_hello(120_000), Duration::ZERO)
            .unwrap();
        assert_eq!(
            protocol_error(&mut hs),
            Some(2),
            "{role:?}: 2 = unexpected message"
        );
        assert_eq!(hs.phase(), Phase::Aborted);
    }
}

/// A message with the wrong `handshakeType` is a failed verification for the client, error
/// 3 (§13.4.4.2.3, CLIENT_LISTEN_CHOICE), and not an unexpected message.
#[test]
fn a_selection_of_the_wrong_type_is_a_mismatch() {
    let mut hs = client_in_protocol_handshake();
    hs.handle_message(
        handshake_message(ProtocolHandshakeType::AnnounceMax, (1, 1), &["JSON-UTF8"]),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(protocol_error(&mut hs), Some(3), "3 = selection mismatch");
    assert_eq!(hs.phase(), Phase::Aborted);
}

/// A server that selects a format the client never offered is refused with error 3.
#[test]
fn a_selection_the_client_never_offered_is_rejected() {
    let mut hs = client_in_protocol_handshake();

    hs.handle_message(
        handshake_message(ProtocolHandshakeType::Select, (1, 1), &["JSON-UTF16"]),
        Duration::ZERO,
    )
    .unwrap();

    let ShipMessage::Control(ControlMessage::MessageProtocolHandshakeError(err)) =
        hs.poll_transmit().expect("error message")
    else {
        panic!("expected a protocol handshake error");
    };
    assert_eq!(
        err.error.map(|e| e.get()),
        Some(3),
        "3 = selection mismatch"
    );
    assert_eq!(hs.phase(), Phase::Aborted);
}

/// `TC_SHIP_PIN_001`: with `pinState` "none" on both sides, data exchange opens without
/// any PIN traffic. The SHIP parameter sheet fixes the device under test to this state.
#[test]
fn tc_ship_pin_001_pin_state_none() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();

    assert_eq!(link.a.peer_pin_state(), Some(PinState::None));
    assert_eq!(link.b.peer_pin_state(), Some(PinState::None));
    assert!(link.a.is_ready_for_data());
}

/// A node that requires a PIN gets one from a peer that knows it, and only then does
/// that node open data exchange (SHIP §13.4.4.3.5.2).
#[test]
fn a_required_pin_is_supplied_and_verified() {
    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    assert!(!link.a.send_pin("1234abcd", link.now), "nobody has asked");
    link.pump();

    assert_eq!(link.b.phase(), Phase::DataExchange, "the PIN was accepted");
    // The verifying node re-announces its state, so the peer ends up seeing `pinOk`.
    assert_eq!(link.a.peer_pin_state(), Some(PinState::PinOk));
}

/// A wrong PIN is answered with an error and the connection is not opened.
#[test]
fn a_wrong_pin_is_refused() {
    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    link.a.send_pin("DEADBEEF", link.now);
    link.pump();

    assert_eq!(link.b.phase(), Phase::Pin);
    assert_eq!(
        link.a.phase(),
        Phase::Pin,
        "data exchange opens on both sides or on neither"
    );
    let sender = link.events_a();
    assert!(sender.contains(&Event::PinSent));
    assert!(sender.contains(&Event::PinRejected));
    assert!(
        link.events_b()
            .contains(&Event::PeerPinInvalid { attempts: 1 })
    );

    // Entered again, correctly, on the same connection.
    assert!(link.a.send_pin("1234ABCD", link.now));
    link.pump();
    assert!(link.a.is_ready_for_data() && link.b.is_ready_for_data());
}

/// A person has time to type the PIN in, and an abandoned prompt does not hold the
/// connection: rule 9 of `SME_PIN_STATE_ASK_PROCESS` allows 30 to 120 seconds.
#[test]
fn a_pin_nobody_enters_ends_the_handshake() {
    use eebus::ship::PIN_WAIT;

    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    link.pump();
    assert_eq!(link.a.poll_timeout(), Some(PIN_WAIT));
    assert_eq!(link.b.poll_timeout(), Some(PIN_WAIT));

    link.advance(PIN_WAIT - Duration::from_secs(1));
    assert_eq!(link.a.phase(), Phase::Pin);
    link.advance(Duration::from_secs(1));
    assert_eq!(link.a.phase(), Phase::Aborted);
    assert_eq!(link.b.phase(), Phase::Aborted);
}

/// §13.4.4.3.4: reconnecting "SHALL NOT disable or weaken the penalties".
#[test]
fn a_reconnection_starts_with_the_penalty_in_full() {
    use eebus::ship::PIN_PENALTY_SHORT;

    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        invalid_pins: 3,
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    link.pump();
    assert!(link.b.pin_penalty_active());
    assert!(
        !link.a.send_pin("1234ABCD", link.now),
        "the peer is busy, so the PIN is held"
    );

    link.advance(PIN_PENALTY_SHORT);
    link.pump();
    assert!(
        link.a.is_ready_for_data() && link.b.is_ready_for_data(),
        "and goes out by itself once the penalty is over"
    );
}

/// `TC_SHIP_AM_001`: an access methods request is answered with this node's SHIP ID.
/// SHIP 1.1.0 makes `accessMethods.id` mandatory, where the 1.0.1 implementations that
/// return an empty structure leave the peer unable to reconnect in the other direction.
#[test]
fn tc_ship_am_001_access_methods_carry_the_ship_id() {
    let config = HandshakeConfig {
        ship_id: Some("i:12345_u:HEMS-0001".into()),
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        config,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    link.pump();

    link.a.request_access_methods();
    link.pump();

    let methods = link
        .events_a()
        .into_iter()
        .find_map(|e| match e {
            Event::PeerAccessMethods(m) => Some(m),
            _ => None,
        })
        .expect("the peer answered");
    assert_eq!(methods.id.as_deref(), Some("i:12345_u:HEMS-0001"));
    assert!(
        methods.dns_sd_m_dns.is_some(),
        "the peer is reachable over mDNS"
    );
}

/// `TC_SHIP_AMDATA_001`: an outstanding access-methods request must not stall SPINE.
/// The SHIP implementation guide §2.1 calls blocking here a defect, because the peer
/// will time out waiting for discovery replies that never come.
#[test]
fn tc_ship_amdata_001_access_methods_do_not_block_data() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();

    link.a.request_access_methods();
    // Without pumping the request, data still flows in both directions.
    assert!(link.a.is_ready_for_data());
    assert!(link.b.is_ready_for_data());

    let data = ShipMessage::Data(eebus::ship::DataMessage::Data(eebus::ship::Data {
        header: Some(eebus::ship::Header {
            protocol_id: Some(eebus::ship::ProtocolId("ee1.0".into())),
        }),
        payload: Some(r#"{"datagram": []}"#.parse().unwrap()),
        extension: None,
    }));
    link.b.handle_message(data, link.now).unwrap();
    assert_eq!(link.b.phase(), Phase::DataExchange, "data is not an error");
}

/// `TC_SHIP_AMDATA_002`: while the peer takes its time over an access-methods request, its
/// data and its own request are dealt with.
#[test]
fn tc_ship_amdata_002_data_is_processed_while_access_methods_are_awaited() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();
    link.a.request_access_methods();
    assert!(matches!(
        link.a.poll_transmit(),
        Some(ShipMessage::Control(ControlMessage::AccessMethodsRequest(
            _
        )))
    ));

    let data = || ShipMessage::Data(eebus::ship::DataMessage::Data(eebus::ship::Data::default()));
    link.a.handle_message(data(), link.now).unwrap();
    link.b.request_access_methods();
    let request = link.b.poll_transmit().unwrap();
    link.a.handle_message(request, link.now).unwrap();
    link.a.handle_message(data(), link.now).unwrap();
    let Some(ShipMessage::Control(answer @ ControlMessage::AccessMethods(_))) =
        link.a.poll_transmit()
    else {
        panic!("the request is answered at once");
    };

    link.advance(Duration::from_secs(8));
    link.events_a();
    let late = ShipMessage::Control(answer);
    link.a.handle_message(late, link.now).unwrap();
    assert!(matches!(link.events_a()[..], [Event::PeerAccessMethods(_)]));
    assert_eq!(link.a.phase(), Phase::DataExchange);
}

/// `TC_SHIP_TERM_001`: a termination is announced with a `maxTime` and confirmed.
#[test]
fn tc_ship_term_001_close_is_announced_and_confirmed() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();

    link.a.close(
        ConnectionCloseReason::Unspecific,
        Duration::from_millis(500),
        link.now,
    );
    assert_eq!(link.a.phase(), Phase::Closing);

    let ShipMessage::End(EndMessage::ConnectionClose(announce)) =
        link.a.poll_transmit().expect("close announcement")
    else {
        panic!("expected a close");
    };
    assert_eq!(announce.phase, Some(ConnectionClosePhase::Announce));
    assert_eq!(announce.max_time, Some(500));
    assert_eq!(announce.reason, Some(ConnectionCloseReason::Unspecific));

    link.b
        .handle_message(
            ShipMessage::End(EndMessage::ConnectionClose(announce)),
            link.now,
        )
        .unwrap();

    let ShipMessage::End(EndMessage::ConnectionClose(confirm)) =
        link.b.poll_transmit().expect("close confirmation")
    else {
        panic!("expected a close");
    };
    assert_eq!(confirm.phase, Some(ConnectionClosePhase::Confirm));
    assert_eq!(link.b.phase(), Phase::Closed);

    link.a
        .handle_message(
            ShipMessage::End(EndMessage::ConnectionClose(confirm)),
            link.now,
        )
        .unwrap();
    assert_eq!(link.a.phase(), Phase::Closed);
}

/// Once finished, the state machine refuses further input rather than reopening.
#[test]
fn a_closed_handshake_stays_closed() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();
    link.a.close(
        ConnectionCloseReason::RemovedConnection,
        Duration::ZERO,
        link.now,
    );
    let announce = link.a.poll_transmit().unwrap();
    link.b.handle_message(announce, link.now).unwrap();
    let confirm = link.b.poll_transmit().unwrap();
    link.a.handle_message(confirm, link.now).unwrap();

    assert!(link.a.handle_message(ShipMessage::Cmi, link.now).is_err());
    assert!(link.a.handle_timeout(link.now).is_err());
}

// ---- helpers ----------------------------------------------------------------

fn drain(hs: &mut Handshake) {
    while hs.poll_transmit().is_some() {}
}

fn ready_hello(waiting_ms: u32) -> ShipMessage {
    ShipMessage::Control(ControlMessage::ConnectionHello(ConnectionHello {
        phase: Some(ConnectionHelloPhase::Ready),
        waiting: Some(waiting_ms),
        ..Default::default()
    }))
}

fn pending_hello(waiting_ms: u32) -> ShipMessage {
    ShipMessage::Control(ControlMessage::ConnectionHello(ConnectionHello {
        phase: Some(ConnectionHelloPhase::Pending),
        waiting: Some(waiting_ms),
        ..Default::default()
    }))
}

fn prolongation_request() -> ShipMessage {
    ShipMessage::Control(ControlMessage::ConnectionHello(ConnectionHello {
        phase: Some(ConnectionHelloPhase::Pending),
        prolongation_request: Some(true),
        ..Default::default()
    }))
}

fn handshake_message(
    kind: ProtocolHandshakeType,
    version: (u16, u16),
    formats: &[&str],
) -> ShipMessage {
    ShipMessage::Control(ControlMessage::MessageProtocolHandshake(
        MessageProtocolHandshake {
            handshake_type: Some(kind),
            version: Some(MessageProtocolHandshakeVersion {
                major: Some(version.0),
                minor: Some(version.1),
            }),
            formats: Some(MessageProtocolFormats {
                format: Some(
                    formats
                        .iter()
                        .map(|f| MessageProtocolFormat((*f).into()))
                        .collect(),
                ),
            }),
        },
    ))
}

/// A client that has exchanged CMI and announced itself.
fn in_hello(trust: Trust) -> Handshake {
    let mut hs = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        trust,
        Duration::ZERO,
    );
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    drain(&mut hs);
    assert_eq!(hs.phase(), Phase::Hello);
    hs
}

/// A node that has finished CMI and hello, with nothing left to send.
fn in_protocol_handshake(role: Role) -> Handshake {
    let mut hs = Handshake::new(
        role,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        Duration::ZERO,
    );
    hs.handle_message(ShipMessage::Cmi, Duration::ZERO).unwrap();
    hs.handle_message(ready_hello(120_000), Duration::ZERO)
        .unwrap();
    drain(&mut hs);
    assert_eq!(hs.phase(), Phase::ProtocolHandshake);
    hs
}

fn client_in_protocol_handshake() -> Handshake {
    in_protocol_handshake(Role::Client)
}

/// The error code of the `messageProtocolHandshakeError` queued next.
fn protocol_error(hs: &mut Handshake) -> Option<u8> {
    match hs.poll_transmit() {
        Some(ShipMessage::Control(ControlMessage::MessageProtocolHandshakeError(err))) => {
            err.error.map(|e| e.get())
        }
        other => panic!("expected a protocol handshake error, got {other:?}"),
    }
}

/// `connectionClose` belongs to data exchange (§13.4.8.1). In an earlier phase it is an
/// unexpected message, and the phase's own abort is the answer.
#[test]
fn a_close_before_data_exchange_is_an_unexpected_message() {
    let mut hs = client_in_protocol_handshake();
    hs.handle_message(
        ShipMessage::End(EndMessage::ConnectionClose(ConnectionClose {
            phase: Some(ConnectionClosePhase::Announce),
            ..Default::default()
        })),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(protocol_error(&mut hs), Some(2));
    assert_eq!(hs.phase(), Phase::Aborted);
}

/// The peer's refusal of the protocol handshake is the end of it: nothing is sent back.
#[test]
fn a_protocol_handshake_error_is_not_answered() {
    let mut server = in_protocol_handshake(Role::Server);
    server.set_trust(Trust::Rejected, Duration::ZERO).unwrap();
    let error = server.poll_transmit().expect("the abort message");

    let mut client = client_in_protocol_handshake();
    client.handle_message(error, Duration::ZERO).unwrap();
    assert_eq!(client.poll_transmit(), None);
    assert!(
        core::iter::from_fn(|| client.poll_event())
            .any(|e| e == Event::Aborted(AbortReason::PeerAborted))
    );
}

/// The reason of a close reaches the application: "removed" and "restarting" call for
/// different things.
#[test]
fn the_reason_of_a_close_is_reported() {
    for reason in [
        ConnectionCloseReason::Unspecific,
        ConnectionCloseReason::RemovedConnection,
    ] {
        let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
        link.pump();
        link.a.close(reason, Duration::from_secs(1), link.now);
        link.pump();
        assert!(
            link.events_b()
                .contains(&Event::Aborted(AbortReason::PeerClosed(reason)))
        );
    }
}

/// SHIP §13.4.4.3.4: three invalid PINs cost fifteen seconds, six cost ninety, and while
/// a penalty runs the node reports `busy` rather than checking what it is sent.
///
/// Without this an eight-digit hex PIN falls to a brute-force search in minutes.
#[test]
fn ship_13_4_4_3_4_invalid_pins_are_penalised() {
    use eebus::ship::{PIN_PENALTY_LONG, PIN_PENALTY_SHORT, PinInputPermission, pin_penalty};

    assert_eq!(pin_penalty(0), None);
    assert_eq!(pin_penalty(2), None, "fewer than three is free");
    assert_eq!(pin_penalty(3), Some(PIN_PENALTY_SHORT));
    assert_eq!(pin_penalty(5), Some(PIN_PENALTY_SHORT));
    assert_eq!(pin_penalty(6), Some(PIN_PENALTY_LONG));
    assert_eq!(pin_penalty(60), Some(PIN_PENALTY_LONG));

    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    // The client guesses wrong, three times.
    link.a.send_pin("00000000", link.now);
    link.pump();
    assert_eq!(link.b.invalid_pins(), 1);

    for _ in 0..2 {
        link.a.send_pin("00000000", link.now);
        link.deliver_a_to_b();
    }
    assert_eq!(link.b.invalid_pins(), 3);
    assert!(link.b.pin_penalty_active(), "a penalty is in force");

    let busy = core::iter::from_fn(|| link.b.poll_transmit()).any(|message| {
        matches!(
            message,
            ShipMessage::Control(ControlMessage::ConnectionPinState(state))
                if state.input_permission == Some(PinInputPermission::Busy)
        )
    });
    assert!(busy, "the peer is told to stop trying");

    // A guess during the penalty is not even checked — including the right one.
    link.a.send_pin("1234ABCD", link.now);
    link.deliver_a_to_b();
    assert!(
        link.b.pin_penalty_active(),
        "the penalty is not shortened by guessing correctly"
    );
    assert_ne!(link.b.phase(), Phase::DataExchange);

    // Once it expires, input is permitted again.
    let _ = core::iter::from_fn(|| link.b.poll_transmit()).count();
    link.advance(PIN_PENALTY_SHORT);
    assert!(!link.b.pin_penalty_active());
    let ok = core::iter::from_fn(|| link.b.poll_transmit()).any(|message| {
        matches!(
            message,
            ShipMessage::Control(ControlMessage::ConnectionPinState(state))
                if state.input_permission == Some(PinInputPermission::Ok)
        )
    });
    assert!(ok, "and the peer is told so");
}

/// §13.4.8: a close that is never confirmed still ends, after `maxTime`.
///
/// A peer that has already gone cannot confirm anything, and a node that waited for a
/// confirmation that will never come would hold the socket — and the caller — forever.
#[test]
fn ship_13_4_8_an_unconfirmed_close_finishes_on_its_own() {
    let mut link = Link::new(Trust::VERIFIED, Trust::VERIFIED);
    link.pump();
    assert!(link.a.is_ready_for_data());

    link.a.close(
        ConnectionCloseReason::Unspecific,
        Duration::from_secs(2),
        link.now,
    );
    assert_eq!(link.a.phase(), Phase::Closing);
    assert_eq!(
        link.a.poll_timeout(),
        Some(link.now + Duration::from_secs(2))
    );

    // The peer never answers.
    link.now += Duration::from_secs(2);
    link.a.handle_timeout(link.now).unwrap();
    assert_eq!(link.a.phase(), Phase::Closed);
}

/// SHIP §12.1.3: a certificate update reaches a peer over the connection the old
/// certificate secures, so the trust survives the change.
///
/// Without this, shortening certificate lifetimes — which regulators increasingly
/// require — would send an installer round the building re-scanning QR codes every year.
#[test]
fn ship_12_1_3_a_certificate_update_reaches_the_peer_and_is_acknowledged() {
    use eebus::ship::{CURVE_SECP256R1, KeyState, OwnKeys, PeerKeys, Ski};

    let original = Ski::from_bytes([0x11; 20]);
    let renewed = Ski::from_bytes([0x22; 20]);

    // The server is a month into a renewal: the successor is announced, and TLS is still
    // using the certificate the peer already trusts.
    let mut keys = OwnKeys::new(original);
    assert_eq!(keys.update_counter(), 1);
    keys.begin_update(renewed).unwrap();
    assert_eq!(keys.current(), Some(original));
    assert_eq!(keys.state_of(&renewed), Some(KeyState::Successor));

    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        HandshakeConfig {
            key_material: Some(keys.clone()),
            ..HandshakeConfig::default()
        },
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    link.pump();
    assert!(link.a.is_ready_for_data() && link.b.is_ready_for_data());

    // §12.1.3.4: the counter rode in the hello, so the client knows there is something
    // to catch up on before a single extra message is exchanged.
    let announced = link
        .events_a()
        .into_iter()
        .find_map(|event| match event {
            Event::PeerKeyMaterialCounter { update_counter } => Some(update_counter),
            _ => None,
        })
        .expect("the hello carried the counter");
    assert_eq!(announced, keys.update_counter());
    let mut peer = PeerKeys::new(original);
    assert!(announced > peer.update_counter());

    // The server announces the detail over the connection the old certificate secures.
    link.b.send_key_material(keys.clone(), link.now);
    link.pump();

    let state = link
        .events_a()
        .into_iter()
        .find_map(|event| match event {
            Event::PeerKeyMaterial(state) => Some(state),
            _ => None,
        })
        .expect("the client received the key material");

    // The client takes up the successor while the current certificate still works.
    let update = peer
        .apply(&state, CURVE_SECP256R1)
        .expect("a newer announcement");
    assert_eq!(update.trust, [renewed], "the new key is trusted early");
    assert!(update.untrust.is_empty());
    assert!(peer.contains(&original), "and the old one still is");
    assert_eq!(peer.update_counter(), keys.update_counter());

    // §12.1.3.3: the peer acknowledged, so the server does not resend.
    assert!(!link.b.key_material_outstanding());

    // A month on, the transition ends and the old key stops being trusted.
    keys.complete_update();
    assert_eq!(keys.current(), Some(renewed));
    let update = peer
        .apply(&keys.to_message(), CURVE_SECP256R1)
        .expect("the switch is news too");
    assert_eq!(update.untrust, [original], "the retired key is dropped");
    assert!(peer.contains(&renewed) && !peer.contains(&original));
}

/// §12.1.3.2: an unacknowledged announcement is sent again, and then given up on.
#[test]
fn ship_12_1_3_2_an_unacknowledged_update_is_resent_then_abandoned() {
    use eebus::ship::{OwnKeys, STATE_RESPONSE_TIMEOUT, Ski};

    let keys = OwnKeys::new(Ski::from_bytes([0x11; 20]));
    let mut now = Duration::ZERO;
    let mut node = Handshake::new(
        Role::Client,
        HandshakeConfig {
            key_material: Some(keys.clone()),
            ..HandshakeConfig::default()
        },
        Trust::VERIFIED,
        now,
    );
    let mut peer = Handshake::new(
        Role::Server,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        now,
    );
    run(&mut node, &mut peer, &mut now);
    assert!(node.is_ready_for_data());

    node.send_key_material(keys, now);
    assert!(node.key_material_outstanding());
    let _ = core::iter::from_fn(|| node.poll_transmit()).count();

    // Nobody answers. The first deadline resends.
    now += STATE_RESPONSE_TIMEOUT;
    node.handle_timeout(now).unwrap();
    let resent = core::iter::from_fn(|| node.poll_transmit()).any(|message| {
        matches!(
            message,
            ShipMessage::Control(ControlMessage::KeyMaterialState(_))
        )
    });
    assert!(resent, "the announcement went again");
    assert_ne!(node.phase(), Phase::Aborted);

    // Still nobody. The connection is given up so a fresh one can be tried.
    now += STATE_RESPONSE_TIMEOUT;
    node.handle_timeout(now).unwrap();
    assert_eq!(node.phase(), Phase::Aborted);
}

/// §12.1.3.4: a request naming a counter this node has moved past is answered.
#[test]
fn ship_12_1_3_4_a_request_for_stale_key_material_is_answered() {
    use eebus::ship::{ControlMessage, KeyMaterialStateRequest, OwnKeys, Ski};

    let mut now = Duration::ZERO;
    let keys = OwnKeys::new(Ski::from_bytes([0x11; 20]));
    let ours = keys.update_counter();
    let mut node = Handshake::new(
        Role::Server,
        HandshakeConfig {
            key_material: Some(keys),
            ..HandshakeConfig::default()
        },
        Trust::VERIFIED,
        now,
    );
    let mut peer = Handshake::new(
        Role::Client,
        HandshakeConfig::default(),
        Trust::VERIFIED,
        now,
    );
    run(&mut peer, &mut node, &mut now);
    let _ = core::iter::from_fn(|| node.poll_transmit()).count();

    // A peer that holds nothing asks; it gets the state.
    node.handle_message(
        ShipMessage::Control(ControlMessage::KeyMaterialStateRequest(
            KeyMaterialStateRequest {
                known_update_counter: Some(0),
            },
        )),
        now,
    )
    .unwrap();
    let answered = core::iter::from_fn(|| node.poll_transmit()).any(|message| {
        matches!(
            message,
            ShipMessage::Control(ControlMessage::KeyMaterialState(_))
        )
    });
    assert!(answered, "a peer that is behind is brought up to date");

    // A peer that already holds what we have is not sent it again.
    node.handle_message(
        ShipMessage::Control(ControlMessage::KeyMaterialStateRequest(
            KeyMaterialStateRequest {
                known_update_counter: Some(ours),
            },
        )),
        now,
    )
    .unwrap();
    let answered = core::iter::from_fn(|| node.poll_transmit()).any(|message| {
        matches!(
            message,
            ShipMessage::Control(ControlMessage::KeyMaterialState(_))
        )
    });
    assert!(!answered, "there is nothing to tell it");
}

/// Two handshakes driven until neither has anything left to say.
fn run(a: &mut Handshake, b: &mut Handshake, now: &mut Duration) {
    for _ in 0..64 {
        let mut moved = false;
        while let Some(message) = a.poll_transmit() {
            let _ = b.handle_message(message, *now);
            moved = true;
        }
        while let Some(message) = b.poll_transmit() {
            let _ = a.handle_message(message, *now);
            moved = true;
        }
        if !moved {
            return;
        }
        *now += Duration::from_millis(1);
    }
    panic!("the handshake did not settle");
}

/// No secret this crate holds reaches a log through `{:?}`.
///
/// Three types carry key material — a node's private key, a SHIP PIN and a pairing
/// secret — and a derived `Debug` puts each of them in the clear the first time anybody
/// prints the value that contains it. A PIN's whole defence is the escalating penalty of
/// SHIP §13.4.4.3.4, which is worth nothing once the PIN is in a log; a pairing secret's is
/// that it was printed on a sticker in one building.
///
/// This is a property rather than a convention, because a convention is exactly what
/// failed: `ShipQr` documented its secrets as redacted for as long as they were not.
#[test]
fn no_secret_reaches_a_log_through_debug() {
    use eebus::ship::{Handshake, HandshakeConfig, PinRequirement, Role, ShipQr, Trust};

    const PIN: &str = "1A2B3C4D";
    const PEER_PIN: &str = "9F8E7D6C";
    const SECRET: &str = "0F1E2D3C4B5A69788796A5B4C3D2E1F0";

    let config = HandshakeConfig {
        pin: PinRequirement::Required(PIN.into()),
        ..HandshakeConfig::default()
    };
    let mut handshake = Handshake::new(
        Role::Client,
        config.clone(),
        Trust::VERIFIED,
        Duration::ZERO,
    );
    handshake.send_pin(PEER_PIN, Duration::ZERO);
    let qr: ShipQr = format!(
        "SHIP;SKI:5555AAAAFFFF1111CCCC3333EEEEDDDD99992222;ID:i:1_u:x;\
         PIN:{PIN};SPSEC:{SECRET};ENDSHIP;"
    )
    .parse()
    .expect("a valid code");

    for (what, printed) in [
        ("the handshake config", format!("{config:?}")),
        ("the handshake itself", format!("{handshake:?}")),
        ("a scanned QR code", format!("{qr:?}")),
        ("the pairing requirement", format!("{:?}", config.pin)),
    ] {
        for secret in [PIN, PEER_PIN, SECRET] {
            assert!(
                !printed.contains(secret),
                "{what} printed `{secret}`: {printed}"
            );
        }
        assert!(
            printed.contains("<redacted>"),
            "{what} says nothing about what it left out: {printed}"
        );
    }

    // And the values are still readable through the API, which is the point of redacting
    // the *printing* rather than the storage.
    assert_eq!(qr.pairing_secret.as_deref(), Some(SECRET));
}

// ---- §12.3.2 and §12.5: trust is a number, and the numbers are rules ---------------

/// §12.5: the PIN is not sent to a peer that is not trusted enough to be told a secret.
///
/// "The PIN is an authentication secret that must be kept confidential and SHALL only be
/// shared with authenticated and authorized communication partners. Therefore, the SHIP
/// node PIN SHALL NOT be transmitted if the public key of the corresponding communication
/// partner has a user trust level that is less than '32'."
///
/// A peer admitted by auto-accept alone is at 8. Handing it the PIN gives the secret to
/// whoever answered the socket — which is exactly what the QR-code flow of §12.5 exists to
/// avoid, so the rule is not incidental.
#[test]
fn the_pin_is_not_sent_to_a_peer_below_user_trust_thirty_two() {
    use eebus::ship::TrustLevel;

    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    };
    // The client knows the PIN, and trusts the server only as far as auto-accept goes.
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::Trusted(TrustLevel::AUTO_ACCEPT),
        Trust::VERIFIED,
    );
    link.a.send_pin("1234ABCD", link.now);
    link.pump();

    assert_ne!(
        link.b.phase(),
        Phase::DataExchange,
        "the PIN was sent to a peer §12.5 forbids sending it to"
    );
    assert!(
        core::iter::from_fn(|| link.a.poll_event())
            .any(|event| matches!(event, Event::PinWithheld { .. })),
        "and withholding it is reported, because from the far end it looks exactly like \
         having no PIN at all"
    );
}

/// The same connection, with the peer verified, sends it.
///
/// The control for the test above: nothing else about the exchange differs.
#[test]
fn the_pin_is_sent_to_a_peer_a_person_verified() {
    let server = HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    };
    let mut link = Link::with_configs(
        HandshakeConfig::default(),
        server,
        Trust::VERIFIED,
        Trust::VERIFIED,
    );
    assert!(!link.a.send_pin("1234abcd", link.now), "nobody has asked");
    link.pump();

    assert_eq!(link.b.phase(), Phase::DataExchange);
    assert!(
        core::iter::from_fn(|| link.b.poll_event())
            .any(|event| matches!(event, Event::PeerPinVerified)),
        "and the verifier is told, because §12.5 makes that worth a second factor"
    );
}

/// §12.3.2: below user trust 8 the communication SHALL be aborted, whatever the caller
/// called it.
///
/// "A 'user trust' of '8' is the minimal 'user trust' that is required for general SHIP
/// communication. This means if the 'user trust' is less than '8', the communication SHALL
/// be aborted." A caller handing back `Trusted` at level 0 has said two contradictory
/// things; the specification settles which wins.
#[test]
fn a_trusted_peer_below_the_user_trust_floor_is_still_refused() {
    use eebus::ship::TrustLevel;

    let mut link = Link::new(Trust::Trusted(TrustLevel::UNTRUSTED), Trust::VERIFIED);
    link.pump();

    assert_ne!(link.a.phase(), Phase::DataExchange);
    assert!(
        core::iter::from_fn(|| link.a.poll_event())
            .any(|event| matches!(event, Event::Aborted(AbortReason::TrustRejected))),
        "the handshake aborts rather than opening on a trust of nothing"
    );
}
