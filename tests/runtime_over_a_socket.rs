//! The whole stack over a real socket.
//!
//! TCP, TLS 1.2 with mutual authentication, the WebSocket upgrade, the SHIP handshake and
//! a SPINE datagram — on loopback, between two nodes that have never met. Everything
//! below the socket is a state machine tested against a virtual clock elsewhere; this is
//! the test that says the state machines are wired to a socket correctly.

#![cfg(feature = "runtime")]

use core::time::Duration;

use eebus::cert::{self, CertParams};
use eebus::model::{
    CmdClassifier, Datagram, DeviceType, EntityType, FeatureType, Function, Header, MsgCounter,
    Role, SpecificationVersion,
};
use eebus::runtime::{Node, TrustStore, reconnect_delay};
use eebus::ship::Ski;
use eebus::spine::{Engine, LocalDevice, LocalEntity, LocalFeature, node_management};
use eebus::tls::ShipTls;

/// A node with a fresh identity.
fn node(ship_id: &str, trust: TrustStore) -> Node {
    let identity = cert::self_signed(CertParams::new(ship_id)).expect("a certificate");
    Node::new(ship_id, ShipTls::new(identity), trust)
}

/// Two `Node`s that are the **same** node: one identity, one SKI, one trust store.
///
/// This exists because its absence hid a defect. Every other party in this file comes
/// from [`node`], which mints a fresh key on every call, so "the peer is us" was a state
/// the harness could not express and therefore a state nothing tested — while a hub that
/// announced `_ship._tcp` and browsed for it reached that state on its own, on the first
/// run, without anybody doing anything unusual.
fn twins(ship_id: &str, trust: TrustStore) -> (Node, Node) {
    let identity = cert::self_signed(CertParams::new(ship_id)).expect("a certificate");
    let again = cert::Identity::from_pem(&identity.certificate_pem(), &identity.key_pem())
        .expect("the same identity, restored");
    assert_eq!(identity.ski, again.ski, "the same node has the same SKI");
    assert_eq!(
        identity.fingerprint(),
        again.fingerprint(),
        "and the same certificate"
    );
    (
        Node::new(ship_id, ShipTls::new(identity), trust.clone()),
        Node::new(ship_id, ShipTls::new(again), trust),
    )
}

/// Two nodes that already trust each other, as after commissioning.
fn pair() -> (Node, Node) {
    let box_trust = TrustStore::new();
    let pump_trust = TrustStore::new();
    let control_box = node("i:46925_u:ControlBox-1", box_trust.clone());
    let heat_pump = node("i:46925_u:HeatPump-1", pump_trust.clone());
    box_trust.trust(heat_pump.ski());
    pump_trust.trust(control_box.ski());
    (control_box, heat_pump)
}

fn a_read() -> Datagram {
    let device = eebus::spine::device_address("i:46925", "ControlBox-1").unwrap();
    let source = node_management(&device);
    Datagram {
        header: Some(Header {
            specification_version: Some(SpecificationVersion::from("1.3.0")),
            address_source: Some(source),
            msg_counter: Some(MsgCounter(1)),
            cmd_classifier: Some(CmdClassifier::Read),
            ..Default::default()
        }),
        payload: Some(Default::default()),
    }
}

/// The whole stack, end to end, on loopback.
#[tokio::test]
async fn two_nodes_meet_over_a_socket_and_exchange_a_datagram() {
    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let box_ski = control_box.ski();
    let pump_ski = heat_pump.ski();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = heat_pump.accept(stream).await.expect("the handshake");
        assert_eq!(
            connection.peer(),
            box_ski,
            "the dialling node identified itself"
        );
        let received = connection.recv().await.expect("a datagram");
        connection.send(&received).await.expect("the echo");
        connection
    });

    let mut client = control_box.connect(address).await.expect("the handshake");
    assert_eq!(client.peer(), pump_ski, "and so did the answering one");
    assert_eq!(
        client.peer_ship_id(),
        None,
        "the access-methods answer has not arrived yet, and the implementation guide \
         §2.1 forbids waiting for it"
    );

    let sent = a_read();
    client.send(&sent).await.expect("the read");
    let echoed = client.recv().await.expect("the answer");
    assert_eq!(echoed, sent, "the datagram survived the whole stack");

    assert_eq!(
        client.peer_ship_id(),
        Some("i:46925_u:HeatPump-1"),
        "and by now it has: SHIP 1.1.0 makes `accessMethods.id` the peer's SHIP ID"
    );

    server.await.unwrap();
}

/// `ShipConnection::recv` in a `select!` loses nothing.
///
/// The ordinary shape of a single-session driver: `recv` raced against a shutdown signal and
/// a deadline. Every call here is cut short after a few microseconds while two hundred
/// datagrams arrive at an uneven pace, so most calls are dropped while waiting. A message
/// taken off the socket is returned in the same poll — nothing awaits after it — so each
/// datagram arrives once and in order.
#[tokio::test]
async fn recv_in_a_select_loses_nothing() {
    const DATAGRAMS: u64 = 200;
    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = heat_pump.accept(stream).await.expect("the handshake");
        for counter in 1..=DATAGRAMS {
            let mut datagram = a_read();
            datagram.header.as_mut().unwrap().msg_counter = Some(MsgCounter(counter));
            connection.send(&datagram).await.expect("sent");
            if counter % 3 == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        // Hold the connection open until the client has read everything.
        let _ = connection.recv().await;
    });

    let mut client = control_box.connect(address).await.expect("the handshake");
    let mut next = 1;
    let mut cancelled = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while next <= DATAGRAMS {
        assert!(std::time::Instant::now() < deadline, "stuck at {next}");
        let shutdown = core::future::pending::<()>();
        tokio::select! {
            received = client.recv() => {
                let counter = received.expect("a datagram").header.unwrap().msg_counter;
                assert_eq!(counter, Some(MsgCounter(next)), "in order, none missing");
                next += 1;
            }
            _ = tokio::time::sleep(Duration::from_micros(50)) => cancelled += 1,
            _ = shutdown => unreachable!(),
        }
    }
    assert!(cancelled > 10, "only {cancelled} calls were cut short");

    client
        .close(
            eebus::ship::ConnectionCloseReason::Unspecific,
            Duration::from_millis(100),
        )
        .await
        .ok();
    server.abort();
}

/// A SPINE engine driven over the socket, rather than a hand-built datagram: the control
/// box discovers what the heat pump is, across TLS and a WebSocket.
#[tokio::test]
async fn discovery_runs_across_a_real_connection() {
    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = heat_pump.accept(stream).await.expect("the handshake");

        let mut device =
            LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::HeatPumpAppliance)
                    .with_feature(LocalFeature::new(1, FeatureType::LoadControl, Role::Server)),
            )
            .unwrap();
        let mut engine = Engine::new(device);

        // One read in, one reply out.
        let datagram = connection.recv().await.expect("the read");
        engine.handle_datagram(&datagram, Duration::ZERO);
        while let Some(answer) = engine.poll_transmit() {
            connection.send(&answer).await.expect("the reply");
        }
    });

    let mut client = control_box.connect(address).await.expect("the handshake");

    let mut device = LocalDevice::new(
        "i:46925",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::CEM).with_feature(LocalFeature::new(
                1,
                FeatureType::Generic,
                Role::Client,
            )),
        )
        .unwrap();
    let mut engine = Engine::new(device);

    let peer = eebus::spine::device_address("i:46925", "HeatPump-1").unwrap();
    let source = node_management(engine.device().address());
    engine.read(
        &node_management(&peer),
        &source,
        Function::NodeManagementDetailedDiscoveryData,
        Duration::ZERO,
    );
    while let Some(datagram) = engine.poll_transmit() {
        client.send(&datagram).await.unwrap();
    }

    let reply = client.recv().await.expect("the discovery reply");
    engine.handle_datagram(&reply, Duration::ZERO);

    let remote = engine.peer(&peer).expect("the heat pump was discovered");
    let entity = remote.entity(&[1]).expect("its appliance entity");
    assert!(
        entity
            .feature(&FeatureType::LoadControl, Role::Server)
            .is_some(),
        "and the feature a limit would be written to"
    );

    server.await.unwrap();
}

/// A peer nobody has approved does not get to exchange data. The connection is made — it
/// has to be, so a user can be shown the SKI — but the handshake holds in the pending
/// state until its timer runs out.
#[tokio::test]
async fn an_unapproved_peer_does_not_reach_the_data_phase() {
    let control_box = node("i:46925_u:ControlBox-1", TrustStore::new());
    let pump_trust = TrustStore::new();
    let heat_pump = node("i:46925_u:HeatPump-1", pump_trust.clone());
    // The heat pump trusts the control box; the control box has approved nobody.
    pump_trust.trust(control_box.ski());

    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        heat_pump.accept(stream).await
    });

    let opened =
        tokio::time::timeout(Duration::from_millis(500), control_box.connect(address)).await;
    assert!(
        opened.is_err(),
        "an unapproved peer waits rather than exchanging data"
    );
    server.abort();
}

/// [B1] A consumer driving `accept` itself can see, and answer, the peer that is waiting.
///
/// The SKI is proved by then — the peer completed TLS — and the SHIP pending state exists
/// so that a person can compare it with the label on the box. A driver that owns its own
/// engine, because it has to be testable without a socket, cannot use `Hub` to learn it;
/// this is the same thing without one.
#[tokio::test]
async fn a_pending_peer_is_reported_and_can_be_approved_without_a_hub() {
    use std::sync::Arc;

    let control_box = node("i:46925_u:ControlBox-1", TrustStore::new());
    let pump_trust = TrustStore::new();
    let heat_pump = Arc::new(node("i:46925_u:HeatPump-1", pump_trust.clone()));
    let box_ski = control_box.ski();
    let box_fingerprint = control_box.fingerprint();
    // The control box has approved the pump; the pump has approved nobody, so the only
    // outstanding decision is the one a person is about to be asked.
    control_box.trust_store().trust(heat_pump.ski());

    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let node = heat_pump.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        node.accept_reporting(
            stream,
            Some(Box::new(move |peer| {
                let _ = tx.send(peer);
            })),
        )
        .await
    });

    let dialling = tokio::spawn(async move { control_box.connect(address).await });

    let reported = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the waiting peer was reported")
        .expect("a peer");
    assert_eq!(reported.ski, box_ski, "the SKI its certificate proved");
    assert_eq!(
        reported.fingerprint, box_fingerprint,
        "and the fingerprint a QR code would carry"
    );

    // The same peer is listed for as long as it waits, for a caller that would rather ask.
    assert_eq!(
        heat_pump.pending_peers(),
        vec![reported],
        "an installer's screen reads this"
    );

    // A person says yes.
    pump_trust.trust(box_ski);
    let connection = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the handshake completed")
        .expect("the task did not panic")
        .expect("approving it let it through");
    assert_eq!(connection.peer(), box_ski);
    assert!(
        heat_pump.pending_peers().is_empty(),
        "and it is no longer waiting on anybody"
    );
    dialling.abort();
}

/// A peer that gives up while waiting leaves nothing behind.
#[tokio::test]
async fn a_pending_peer_that_goes_away_is_not_listed_for_ever() {
    use std::sync::Arc;

    let control_box = node("i:46925_u:ControlBox-1", TrustStore::new());
    let heat_pump = Arc::new(node("i:46925_u:HeatPump-1", TrustStore::new()));

    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let node = heat_pump.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = node
            .accept_reporting(
                stream,
                Some(Box::new(move |peer| {
                    let _ = tx.send(peer);
                })),
            )
            .await;
    });

    let dialling = tokio::spawn(async move { control_box.connect(address).await });
    let reported = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("reported")
        .expect("a peer");
    assert_eq!(heat_pump.pending_peers(), vec![reported]);

    // The far end walks away mid-decision.
    dialling.abort();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    assert!(
        heat_pump.pending_peers().is_empty(),
        "a decision nobody is waiting for is worse than no list at all"
    );
}

/// The trust store is what a user approving a SKI amounts to.
#[test]
fn the_trust_store_holds_what_a_user_approved() {
    let ski: Ski = "5555AAAAFFFF1111CCCC3333EEEEDDDD99992222".parse().unwrap();
    let store = TrustStore::new();
    assert!(!store.is_trusted(&ski));

    store.trust(ski);
    assert!(store.is_trusted(&ski));
    assert_eq!(store.get(&ski).map(|peer| peer.ski()), Some(ski));

    store.forget(&ski);
    assert!(!store.is_trusted(&ski));

    // And a store restored from disk trusts what it held.
    assert!(TrustStore::with([ski]).is_trusted(&ski));
}

/// Backing off after a failure: quick at first, then not hammering a device that is down.
#[test]
fn reconnecting_backs_off_and_stops_growing() {
    assert_eq!(reconnect_delay(0), Duration::from_secs(1));
    assert_eq!(reconnect_delay(1), Duration::from_secs(2));
    assert_eq!(reconnect_delay(4), Duration::from_secs(16));
    assert_eq!(reconnect_delay(7), Duration::from_secs(120), "capped");
    assert_eq!(
        reconnect_delay(1_000),
        Duration::from_secs(120),
        "and stays capped rather than overflowing"
    );
}

// ---- the Hub ---------------------------------------------------------------------

use eebus::runtime::{ConnectionError, Disconnect, Hub, HubEvent, Origin};
use eebus::ship::ConnectionCloseReason;

/// Drives `hub` until `pick` accepts an event, or `budget` runs out.
///
/// The deadline goes to `wake_at`. A tick that arrives early — the hub uses `wake_at` for
/// its own arbitration too — is re-armed rather than mistaken for the deadline.
async fn wait_for<T>(
    hub: &mut Hub,
    budget: Duration,
    mut pick: impl FnMut(&mut Hub, HubEvent) -> Option<T>,
) -> T {
    let deadline = hub.now() + budget;
    loop {
        hub.wake_at(deadline);
        let event = hub.next().await.expect("no transport error");
        if let HubEvent::Tick = event
            && hub.now() >= deadline
        {
            panic!("nothing acceptable happened within {budget:?}");
        }
        if let Some(found) = pick(hub, event) {
            return found;
        }
    }
}

/// The heat pump, with the features LPC asks of a Controllable System.
fn pump_engine() -> Engine {
    use eebus::usecases::{limitation, lpc};

    let mut device =
        LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance)
                .with_feature(limitation::load_control_feature(1))
                .with_feature(limitation::device_configuration_feature(2))
                .with_feature(limitation::device_diagnosis_feature(3))
                .with_feature(limitation::device_diagnosis_client_feature(5)),
        )
        .unwrap();
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
    engine
}

/// The control box, with the Energy Guard's single `Generic` client feature.
fn box_engine() -> Engine {
    use eebus::usecases::{limitation, lpc};

    let mut device = LocalDevice::new(
        "i:46925",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::GridGuard)
                .with_feature(limitation::client_feature(1))
                .with_feature(limitation::device_diagnosis_feature(2)),
        )
        .unwrap();
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);
    engine
}

/// Runs a hub's loop in the background for as long as the test needs it.
fn serve(mut hub: Hub) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if hub.next().await.is_err() {
                return;
            }
        }
    })
}

/// The hub does the pre-scenario work an application would otherwise write by hand:
/// listen, dial, run the handshakes off the loop, discover, learn the peer's device
/// address, and route by it.
#[tokio::test]
async fn the_hub_discovers_a_peer_and_routes_to_it() {
    let (control_box, heat_pump) = pair();
    let pump_ski = heat_pump.ski();

    let mut server = Hub::new(heat_pump, pump_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();
    let server = serve(server);

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);

    let ski = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::Connected { ski, .. } => Some(ski),
        HubEvent::HandshakeFailed { error, .. } => panic!("the handshake failed: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(ski, pump_ski, "the answering node identified itself");

    let device = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerDiscovered { device, .. } => Some(device),
        HubEvent::Disconnected { .. } => panic!("the connection ended early"),
        _ => None,
    })
    .await;

    assert_eq!(device.as_str(), "d:_i:46925_HeatPump-1");
    assert_eq!(hub.ski_of(&device), Some(ski));
    assert_eq!(hub.device_of(&ski), Some(&device));

    let remote = hub.engine().peer(&device).expect("the peer");
    assert!(
        remote
            .use_case("limitationOfPowerConsumption", "ControllableSystem")
            .is_some(),
        "use-case discovery ran too, not just detailed discovery"
    );

    hub.shutdown(ConnectionCloseReason::Unspecific).await;
    server.abort();
}

/// A link with no traffic stays up: the keep-alive pings, the peer pongs (SHIP §10.4).
///
/// The sockets are real; time is paused and stepped by hand, since Tokio's auto-advance
/// could fire the pong timeout while a pong is still in the loopback.
#[tokio::test]
async fn a_quiet_link_survives_its_keepalives() {
    use eebus::runtime::{KEEPALIVE_INTERVAL, PONG_TIMEOUT};

    /// Runs a hub in the background, reporting why any of its connections ended.
    fn watch(
        mut hub: Hub,
        side: &'static str,
        dropped: tokio::sync::mpsc::UnboundedSender<(&'static str, Disconnect)>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok(event) = hub.next().await {
                if let HubEvent::Disconnected { reason, .. } = event {
                    let _ = dropped.send((side, reason));
                }
            }
        })
    }

    /// Lets real I/O catch up with the paused clock. Yielding keeps the runtime busy, so
    /// it polls the sockets without advancing the clock on its own.
    async fn settle() {
        let until = std::time::Instant::now() + Duration::from_millis(20);
        while std::time::Instant::now() < until {
            tokio::task::yield_now().await;
        }
    }

    let (control_box, heat_pump) = pair();
    let mut server = Hub::new(heat_pump, pump_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);
    let (dropped, mut drops) = tokio::sync::mpsc::unbounded_channel();
    let server = watch(server, "heat pump", dropped.clone());
    wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerDiscovered { .. } => Some(()),
        HubEvent::HandshakeFailed { error, .. } => panic!("the handshake failed: {error}"),
        HubEvent::Disconnected { .. } => panic!("the connection ended early"),
        _ => None,
    })
    .await;
    let client = watch(hub, "control box", dropped);

    tokio::time::pause();
    let step = Duration::from_secs(5);
    let rounds = (KEEPALIVE_INTERVAL + PONG_TIMEOUT) * 3;
    for _ in 0..rounds.as_secs() / step.as_secs() {
        tokio::time::advance(step).await;
        settle().await;
        if let Ok((side, reason)) = drops.try_recv() {
            panic!("the {side} dropped the quiet link: {reason:?}");
        }
    }

    client.abort();
    server.abort();
}

/// A peer nobody has approved is reported, and approving it completes the handshake it
/// is waiting in — no reconnection, no timeout, no forty hex digits typed in advance.
///
/// This is the commissioning flow SHIP §13.4.4.1 describes: the peer completes TLS so its
/// SKI is proven, is told `hello: pending`, and a person decides. The heat pump here is
/// fresh out of the box and trusts nobody; the control box already trusts it.
#[tokio::test]
async fn an_unapproved_peer_is_reported_and_approved_interactively() {
    let pump_trust = TrustStore::new();
    let heat_pump = node("i:46925_u:HeatPump-1", pump_trust.clone());
    let control_box = node(
        "i:46925_u:ControlBox-1",
        TrustStore::with([heat_pump.ski()]),
    );
    let box_ski = control_box.ski();

    let mut pump = Hub::new(heat_pump, pump_engine());
    let address = pump.listen("127.0.0.1:0").await.unwrap();

    let mut control = Hub::new(control_box, box_engine());
    control.dial(address);
    let control = serve(control);

    let (asked, origin) = wait_for(&mut pump, Duration::from_secs(5), |_, event| match event {
        HubEvent::TrustRequested { peer, origin } => Some((peer, origin)),
        HubEvent::Connected { .. } => panic!("an unapproved peer reached the data phase"),
        _ => None,
    })
    .await;
    assert_eq!(
        asked.ski, box_ski,
        "the SKI the certificate proved, not a claim"
    );
    assert!(matches!(origin, Origin::Accepted { .. }), "it dialled us");
    assert!(
        !pump_trust.is_trusted(&box_ski),
        "nothing was decided by the hub"
    );

    // The user says yes. The handshake that was waiting continues on the same socket.
    pump.approve(box_ski);
    assert!(
        pump_trust.is_trusted(&box_ski),
        "and the store records it, for persisting"
    );

    let connected = wait_for(&mut pump, Duration::from_secs(5), |_, event| match event {
        HubEvent::Connected { ski, .. } => Some(ski),
        HubEvent::HandshakeFailed { error, .. } => panic!("the handshake failed: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(connected, box_ski);
    let _ = wait_for(&mut pump, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerDiscovered { device, .. } => Some(device),
        _ => None,
    })
    .await;

    pump.shutdown(ConnectionCloseReason::Unspecific).await;
    control.abort();
}

/// The other answer: a refused peer is told `hello: aborted`, and both sides report the
/// handshake as failed rather than letting it time out.
#[tokio::test]
async fn a_refused_peer_is_told_so_and_the_handshake_ends() {
    let heat_pump = node("i:46925_u:HeatPump-1", TrustStore::new());
    let control_box = node(
        "i:46925_u:ControlBox-1",
        TrustStore::with([heat_pump.ski()]),
    );
    let box_ski = control_box.ski();

    let mut pump = Hub::new(heat_pump, pump_engine());
    let address = pump.listen("127.0.0.1:0").await.unwrap();
    let mut control = Hub::new(control_box, box_engine());
    control.dial(address);

    // Drive both hubs from one task, so the refusal can be observed on each side.
    let mut asked = false;
    let mut pump_failed = None;
    let mut box_failed = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while (pump_failed.is_none() || box_failed.is_none()) && std::time::Instant::now() < deadline {
        pump.wake_at(pump.now() + Duration::from_millis(50));
        match pump.next().await.expect("no error") {
            HubEvent::TrustRequested { peer, .. } => {
                assert_eq!(peer.ski, box_ski);
                asked = true;
                pump.refuse(peer.ski);
            }
            HubEvent::HandshakeFailed { error, ski, .. } => {
                assert_eq!(
                    ski,
                    Some(box_ski),
                    "the failure names the peer that was refused: it proved an identity \
                     in TLS, and without it the event cannot be told from a peer that \
                     never presented a certificate"
                );
                pump_failed = Some(error);
            }
            HubEvent::Connected { .. } => panic!("a refused peer reached the data phase"),
            _ => {}
        }
        control.wake_at(control.now() + Duration::from_millis(50));
        match control.next().await.expect("no error") {
            HubEvent::HandshakeFailed { error, .. } => box_failed = Some(error),
            HubEvent::Connected { .. } => panic!("the refusing peer opened data exchange"),
            _ => {}
        }
    }

    assert!(asked, "the pump was asked");
    let pump_failed = pump_failed.expect("the pump reported the refusal");
    assert!(
        matches!(
            *pump_failed,
            ConnectionError::Aborted(eebus::ship::AbortReason::TrustRejected)
        ),
        "the pump's own refusal: {pump_failed}"
    );
    let box_failed = box_failed.expect("the control box heard about it");
    assert!(
        matches!(
            *box_failed,
            ConnectionError::Aborted(eebus::ship::AbortReason::PeerAborted)
        ),
        "the control box was told, not left to time out: {box_failed}"
    );
    assert!(
        !pump.node().trust_store().is_trusted(&box_ski),
        "and nothing was recorded"
    );
}

/// A remembered peer is dialled, and dialled again when the connection drops.
///
/// This is what keeps a §14a installation working across a router reboot: nothing tells
/// the hub the peer is back, so it has to keep asking — with a backoff, so it does not
/// hammer a device that is genuinely gone. And it dials in the background: a peer that is
/// down never holds up the connections that are up.
#[tokio::test]
async fn a_remembered_peer_is_dialled_and_redialled() {
    let (control_box, heat_pump) = pair();
    let pump_ski = heat_pump.ski();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // The first connection is dropped without a word, which is what a reboot looks
        // like from the far end. The second is held open.
        let (stream, _) = listener.accept().await.expect("a caller");
        drop(heat_pump.accept(stream).await.expect("the handshake"));

        let (stream, _) = listener.accept().await.expect("a second caller");
        let held = heat_pump.accept(stream).await.expect("the handshake again");
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(held);
    });

    let mut hub = Hub::new(control_box, box_engine());
    hub.remember(pump_ski, address);
    assert_eq!(hub.remembered().count(), 1);

    let mut connections = 0;
    let mut disconnections = 0;
    let deadline = hub.now() + Duration::from_secs(20);
    while connections < 2 && hub.now() < deadline {
        hub.wake_at(deadline);
        match hub.next().await {
            Ok(HubEvent::Connected { ski, version }) => {
                assert_eq!(ski, pump_ski);
                assert_eq!(
                    version,
                    Some(eebus::ship::ShipVersion::V1_1),
                    "a reconnection reports the version it settled on"
                );
                connections += 1;
            }
            Ok(HubEvent::Disconnected { .. }) => disconnections += 1,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    assert_eq!(
        connections, 2,
        "the hub dialled, lost the peer, and dialled again"
    );
    assert!(disconnections >= 1, "and noticed the loss in between");

    hub.forget_peer(&pump_ski);
    assert_eq!(hub.remembered().count(), 0);
    hub.shutdown(ConnectionCloseReason::Unspecific).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

/// A dial that finds nobody is reported, not waited for.
#[tokio::test]
async fn a_dial_that_finds_nobody_is_reported() {
    let (control_box, _) = pair();
    let mut hub = Hub::new(control_box, box_engine());
    // A port nothing listens on: bind one, learn it, and let it go.
    let unused = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    hub.dial(unused);
    let (origin, error) = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::HandshakeFailed { origin, error, .. } => Some((origin, error)),
        _ => None,
    })
    .await;
    assert_eq!(origin, Origin::Dialed { address: unused });
    assert!(matches!(*error, ConnectionError::Io(_)), "{error}");
}

/// SHIP §12.1.3 over a real connection: a peer renews its certificate, and the trust
/// follows without anybody rescanning a QR code.
///
/// This is the whole point of the mechanism. Certificate lifetimes are shortening; a
/// stack that cannot carry a renewal turns every renewal into a site visit.
#[tokio::test]
async fn a_certificate_renewal_updates_the_trust_store() {
    use eebus::ship::OwnKeys;

    let (control_box, heat_pump) = pair();
    let pump_ski = heat_pump.ski();
    let successor = Ski::from_bytes([0x5A; 20]);

    // The heat pump is mid-renewal: it still uses the certificate the control box
    // trusts, and announces the one it will move to.
    let mut keys = OwnKeys::new(pump_ski);
    keys.begin_update(successor).unwrap();
    let heat_pump = heat_pump.key_material(keys.clone());

    let mut server = Hub::new(heat_pump, pump_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();
    let server = serve(server);

    let trust = control_box.trust_store().clone();
    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);

    let updated = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerKeysUpdated { ski, trusted, .. } => Some((ski, trusted)),
        HubEvent::Disconnected { .. } => panic!("the connection ended early"),
        _ => None,
    })
    .await;

    assert_eq!(updated.0, pump_ski);
    assert!(
        updated.1.contains(&successor),
        "the successor arrived: {:?}",
        updated.1
    );
    assert!(
        trust.is_trusted(&successor),
        "and the trust store took it up, so the next connection works"
    );
    assert!(
        trust.is_trusted(&pump_ski),
        "while the certificate in use is still trusted"
    );
    assert_eq!(
        trust.get(&pump_ski).map(|peer| peer.keys.update_counter()),
        Some(keys.update_counter()),
        "and the counter is stored, so a restart does not ask again"
    );

    hub.shutdown(ConnectionCloseReason::Unspecific).await;
    server.abort();
}

/// SHIP §12.1.3.2: a certificate update begins while the node runs, and reaches a peer over
/// the connection the current certificate secures.
#[tokio::test]
async fn an_update_that_begins_on_an_open_connection_reaches_the_peer() {
    use eebus::ship::OwnKeys;

    let (control_box, heat_pump) = pair();
    let (pump_ski, successor) = (heat_pump.ski(), Ski::from_bytes([0x5A; 20]));
    let trust = control_box.trust_store().clone();
    let mut keys = OwnKeys::new(pump_ski);
    let mut hub = Hub::new(heat_pump.key_material(keys.clone()), pump_engine());
    let address = hub.listen("127.0.0.1:0").await.unwrap();
    let mut peer = Hub::new(control_box, box_engine());
    peer.dial(address);
    let peer = serve(peer);
    wait_for(&mut hub, Duration::from_secs(5), |_, event| {
        matches!(event, HubEvent::Connected { .. }).then_some(())
    })
    .await;
    assert!(!trust.is_trusted(&successor));

    keys.begin_update(successor).unwrap();
    hub.announce_key_material(&keys);
    hub.flush().await.unwrap();
    let mut changed = trust.watch();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !trust.is_trusted(&successor) {
            changed.changed().await.unwrap();
        }
    })
    .await
    .expect("the peer trusts the successor");
    assert!(trust.is_trusted(&pump_ski), "and still the one in use");
    peer.abort();
}

/// Two peers cannot hold the same SPINE device address on one hub.
///
/// Routing is by that address, so the second claimant would take delivery of the first
/// one's datagrams — a limit meant for one heat pump arriving at another. Two devices
/// sharing a vendor and serial produce it without any malice, so it is reported.
#[tokio::test]
async fn a_second_peer_cannot_claim_the_first_peer_s_device_address() {
    let box_trust = TrustStore::new();
    let control_box = node("i:46925_u:ControlBox-1", box_trust.clone());

    // Two heat pumps with distinct identities but — the misconfiguration — the same SPINE
    // device address, which is what `pump_engine` builds.
    let mut addresses = Vec::new();
    let mut servers = Vec::new();
    for name in ["i:46925_u:HeatPump-A", "i:46925_u:HeatPump-B"] {
        let trust = TrustStore::new();
        let pump = node(name, trust.clone());
        trust.trust(control_box.ski());
        box_trust.trust(pump.ski());
        let mut server = Hub::new(pump, pump_engine());
        addresses.push(server.listen("127.0.0.1:0").await.unwrap());
        servers.push(serve(server));
    }

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(addresses[0]);
    hub.dial(addresses[1]);

    // Which of the two answers discovery first is a race, and immaterial: whichever
    // binds the address keeps it, and the other is closed.
    let mut connected = Vec::new();
    let mut discovered = Vec::new();
    let mut conflicted = Vec::new();
    let deadline = hub.now() + Duration::from_secs(5);
    while (discovered.is_empty() || conflicted.is_empty()) && hub.now() < deadline {
        hub.wake_at(deadline);
        match hub.next().await {
            Ok(HubEvent::Connected { ski, .. }) => connected.push(ski),
            Ok(HubEvent::PeerDiscovered { ski, device }) => discovered.push((ski, device)),
            Ok(HubEvent::Disconnected { ski, reason }) => {
                if reason == Disconnect::AddressConflict {
                    conflicted.push(ski);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    assert_eq!(connected.len(), 2, "both handshakes completed");
    assert_eq!(
        discovered.len(),
        1,
        "exactly one peer holds the address, saw {discovered:?}"
    );
    assert_eq!(
        conflicted.len(),
        1,
        "and the other was reported as a conflict, saw {conflicted:?}"
    );
    let (holder, device) = &discovered[0];
    assert_ne!(conflicted[0], *holder, "the holder was not the one closed");
    assert!(connected.contains(holder));
    assert!(connected.contains(&conflicted[0]));
    assert_eq!(
        hub.ski_of(device),
        Some(*holder),
        "the address still routes to the peer that bound it"
    );

    hub.shutdown(ConnectionCloseReason::Unspecific).await;
    for server in servers {
        server.abort();
    }
}

// ---- the §14a exchange, over a socket -----------------------------------------

/// From a socket to an accepted limit write.
///
/// Everything else in this file checks one layer. This checks the thing a consumer
/// actually wants and cannot assemble from the parts: a control box dials a household
/// appliance, discovery runs, the bindings and the heartbeat subscription settle, and a
/// limit is written and *accepted* — not accepted because the test arranged the
/// preconditions, but because the two actors arranged them between themselves over a real
/// connection.
///
/// It is deliberately the whole path. The in-memory pair in `limitation_both_actors.rs`
/// checks the same rules with the transport removed; if that passes and this does not,
/// what is wrong is the wiring, and the wiring is where a subscription silently not
/// arriving would hide.
#[tokio::test]
async fn a_limit_arrives_over_a_socket_and_is_accepted() {
    use eebus::usecases::limitation::{
        self, ControllableSystem, ControllableSystemActor, CsConfig, CsEvent, CsFeatures,
        EnergyGuardActor, FailsafeValues, GuardEvent, LimitWrite, LimitationState,
    };
    use eebus::usecases::lpc;

    let (control_box, heat_pump) = pair();

    // ---- the appliance: listens, and applies what it is sent ------------------
    let mut device =
        LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance)
                .with_feature(limitation::load_control_feature(1))
                .with_feature(limitation::device_configuration_feature(2))
                .with_feature(limitation::device_diagnosis_feature(3))
                .with_feature(limitation::device_diagnosis_client_feature(5))
                .with_feature(limitation::electrical_connection_feature(4)),
        )
        .unwrap();
    let load_control = device.address_of(&[1], 1);
    let configuration = device.address_of(&[1], 2);
    let diagnosis = device.address_of(&[1], 3);
    let diagnosis_client = device.address_of(&[1], 5);
    let electrical = device.address_of(&[1], 4);

    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
    let actor = ControllableSystemActor::builder(CsFeatures {
        load_control,
        device_configuration: configuration,
        device_diagnosis: diagnosis,
        device_diagnosis_client: diagnosis_client,
    })
    .serving(
        lpc::DIRECTION,
        ControllableSystem::new(
            CsConfig::new(4_200.0, Duration::from_secs(2 * 3_600)).with_nominal_max(11_000.0),
            Duration::ZERO,
        )
        .unwrap(),
    )
    .with_electrical_connection(electrical);

    let mut hub = Hub::new(heat_pump, engine);
    let address = hub.listen("127.0.0.1:0").await.unwrap();
    let now = hub.now();
    let mut actor = actor.install(hub.engine_mut(), now).unwrap();

    let appliance = tokio::spawn(async move {
        let mut decided = None;
        for _ in 0..256 {
            hub.wake_at(actor.poll_timeout());
            let now = hub.now();
            let Ok(event) = hub.next().await else { break };
            match event {
                HubEvent::Spine(event) => {
                    for event in actor.handle_event(hub.engine_mut(), &event, now) {
                        if let CsEvent::LimitDecided { write, outcome, .. } = event {
                            // Deciding is not answering: the acknowledgement is queued on the
                            // engine, and the loop has to keep going for it to reach the wire.
                            // Breaking here is how a real application loses an ACK.
                            decided = Some((write, outcome));
                        }
                    }
                }
                HubEvent::Tick => {
                    actor.handle_timeout(hub.engine_mut(), now);
                }
                HubEvent::Disconnected { .. } => break,
                _ => {}
            }
        }
        let system = actor.system(lpc::DIRECTION).unwrap();
        (decided, system.state(), system.effective_limit())
    });

    // ---- the control box: dials, and writes the limit -------------------------
    let mut device = LocalDevice::new(
        "i:46925",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::GridGuard)
                .with_feature(limitation::client_feature(1))
                .with_feature(limitation::device_diagnosis_feature(2)),
        )
        .unwrap();
    let client = device.address_of(&[1], 1);
    let diagnosis = device.address_of(&[1], 2);
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);

    let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600)).consumption(4_200);
    let mut guard = EnergyGuardActor::new(client, diagnosis, failsafe, Duration::ZERO)
        .expect("valid failsafe values");
    let mut hub = Hub::new(control_box, engine);
    hub.dial(address);

    let mut accepted = None;
    let mut refusals = 0;
    for _ in 0..256 {
        hub.wake_at(guard.poll_timeout());
        let now = hub.now();
        let Ok(event) = hub.next().await else { break };
        let mut reports = Vec::new();
        match event {
            HubEvent::PeerDiscovered { device, .. } => {
                let remote = hub.engine().peer(&device).expect("just discovered");
                assert!(
                    limitation::locate(remote, lpc::DIRECTION).is_some(),
                    "it plays the use case"
                );
                guard
                    .require(&device, lpc::DIRECTION, Some(LimitWrite::active(3_000.0)))
                    .expect("a valid limit");
            }
            HubEvent::Spine(event) => {
                reports.extend(guard.handle_event(hub.engine_mut(), &event, now))
            }
            HubEvent::Tick => reports = guard.handle_timeout(hub.engine_mut(), now),
            HubEvent::HandshakeFailed { error, .. } => panic!("the dial failed: {error}"),
            HubEvent::Disconnected { .. } => break,
            _ => {}
        }
        for report in reports {
            match report {
                GuardEvent::LimitAccepted { limit, .. } if limit.is_active => {
                    accepted = Some(limit);
                }
                GuardEvent::LimitRefused { .. } => refusals += 1,
                _ => {}
            }
        }
        if accepted.is_some() {
            break;
        }
    }

    let accepted = accepted.expect("the limit was never accepted over the socket");
    assert_eq!(accepted.watts(), 3_000.0);
    assert_eq!(
        refusals, 0,
        "the actors arrange the heartbeat and the bindings themselves; a refusal here \
         means one of them wrote before the other could hear it"
    );

    hub.shutdown(ConnectionCloseReason::Unspecific).await;
    let (decided, state, effective) = tokio::time::timeout(Duration::from_secs(5), appliance)
        .await
        .expect("the appliance finished")
        .expect("without panicking");

    let (write, outcome) = decided.expect("the appliance decided a limit");
    assert_eq!(write.watts(), 3_000.0);
    assert!(outcome.is_accepted());
    assert_eq!(state, LimitationState::Limited);
    assert_eq!(
        effective,
        eebus::usecases::limitation::EffectiveLimit::active(3_000.0)
    );
}

/// A hub with no room turns a connection away instead of taking it.
///
/// SHIP puts no cap on connections, and the omission is exploitable: a device on the LAN
/// that dials in repeatedly takes the memory of every node that answers, and the node
/// that runs out is the one that stops serving the peers it already had. The cap counts
/// handshakes in progress as well as connections held, because a peer sitting in the
/// pending state has taken a slot too.
#[tokio::test]
async fn a_full_hub_refuses_a_connection_rather_than_growing() {
    let (control_box, heat_pump) = pair();
    let mut server = Hub::new(heat_pump, pump_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();
    let server = serve(server);

    let mut hub = Hub::new(control_box, box_engine());
    hub.set_max_connections(1);
    assert_eq!(hub.max_connections(), 1);

    hub.dial(address);
    wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::Connected { .. } => Some(()),
        HubEvent::HandshakeFailed { error, .. } => panic!("the first dial failed: {error}"),
        _ => None,
    })
    .await;

    // The second is refused by this side.
    hub.dial(address);
    let error = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::HandshakeFailed { error, .. } => Some(error),
        HubEvent::Connected { .. } => panic!("a full hub took a second connection"),
        _ => None,
    })
    .await;
    assert!(
        matches!(*error, ConnectionError::TooManyConnections),
        "{error}"
    );
    assert_eq!(hub.peers().count(), 1, "the refused dial was not adopted");

    // And so is a socket accepted with no room for it: dropped before TLS, so it costs
    // the hub nothing.
    let (stream, _) = tokio::io::duplex(1);
    drop(stream);
    let extra = tokio::net::TcpStream::connect(address).await.unwrap();
    hub.accept(extra);
    let error = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::HandshakeFailed { error, .. } => Some(error),
        _ => None,
    })
    .await;
    assert!(matches!(*error, ConnectionError::TooManyConnections));

    hub.shutdown(ConnectionCloseReason::Unspecific).await;
    server.abort();
}

/// Cancelling `Hub::next` under traffic loses nothing, reorders nothing and closes
/// nothing.
///
/// Every call here is cut short — most after a single poll — while two hundred reads and
/// their replies are in flight. A message leaves a connection's queue only in the poll in
/// which the socket accepted it, and accepted bytes wait in the WebSocket layer's buffer
/// for the next poll, so however often the future is dropped every read is answered once,
/// no request is retried, and the connection is never closed.
#[tokio::test]
async fn cancelling_next_under_traffic_loses_nothing() {
    use eebus::spine::SpineEvent;

    let (control_box, heat_pump) = pair();
    let mut server = Hub::new(heat_pump, pump_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();
    let server = serve(server);

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);
    let device = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerDiscovered { device, .. } => Some(device),
        _ => None,
    })
    .await;

    // One in flight at a time. After every read is issued, `next` is polled exactly once
    // and dropped: that poll hands the new datagram to the socket and, unless something
    // else is already waiting, has nothing to read yet — so the future is abandoned in the
    // middle of its work.
    const READS: usize = 200;
    const IN_FLIGHT: usize = 1;
    let target = eebus::spine::feature_address(&device, &[1], 1);
    let source = hub.engine().device().address_of(&[1], 1);
    let mut issued = 0;
    let mut replies = 0;
    let mut cancelled = 0;
    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while replies < READS {
        assert!(
            std::time::Instant::now() < deadline,
            "only {replies} of {READS} reads were answered"
        );
        while issued < READS && issued - replies < IN_FLIGHT {
            let now = hub.now();
            hub.engine_mut().read(
                &target,
                &source,
                eebus::model::Function::LoadControlLimitListData,
                now,
            );
            issued += 1;
            match futures_util::FutureExt::now_or_never(hub.next()) {
                Some(event) => events.push(event),
                None => cancelled += 1,
            }
        }
        let event = match events.pop() {
            Some(event) => event,
            None => match tokio::time::timeout(Duration::from_millis(5), hub.next()).await {
                Ok(event) => event,
                Err(_) => {
                    cancelled += 1;
                    continue;
                }
            },
        };
        match event.expect("no transport error") {
            HubEvent::Spine(SpineEvent::ReplyReceived { .. }) => replies += 1,
            HubEvent::Spine(event @ SpineEvent::RequestRetried { .. })
            | HubEvent::Spine(event @ SpineEvent::RequestTimedOut { .. }) => {
                panic!("a request was lost on the way: {event:?}")
            }
            HubEvent::Disconnected { reason, .. } => {
                panic!("cancelling `next` closed the connection: {reason:?}")
            }
            _ => {}
        }
    }
    assert!(
        cancelled >= READS / 4,
        "only {cancelled} calls were cut short, so the test proves little"
    );
    assert_eq!(hub.peers().count(), 1, "and the connection is still up");

    server.abort();
}

/// A peer that stops reading is dropped as unresponsive, and costs the others nothing.
///
/// The heat pump answers discovery and then never reads again, so the control box's
/// queue for it fills. Writes progress on every connection at once rather than one
/// connection at a time, so the second heat pump keeps answering throughout; the stalled
/// one is dropped the moment its queue reaches `MAX_OUTBOX`, rather than holding the
/// memory, or the loop, for as long as it likes.
#[tokio::test]
async fn a_peer_that_stops_reading_is_dropped_and_delays_nobody() {
    use eebus::spine::SpineEvent;

    let box_trust = TrustStore::new();
    let control_box = node("i:46925_u:ControlBox-1", box_trust.clone());
    let stalled_trust = TrustStore::new();
    let stalled_pump = node("i:46925_u:HeatPump-1", stalled_trust.clone());
    let healthy_trust = TrustStore::new();
    let healthy_pump = node("i:46925_u:HeatPump-2", healthy_trust.clone());
    box_trust.trust(stalled_pump.ski());
    box_trust.trust(healthy_pump.ski());
    stalled_trust.trust(control_box.ski());
    healthy_trust.trust(control_box.ski());
    let stalled_ski = stalled_pump.ski();
    let healthy_ski = healthy_pump.ski();

    // Answers discovery, then never reads again; the socket stays open.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let mut stalled = Hub::new(stalled_pump, pump_engine());
    let stalled_address = stalled.listen("127.0.0.1:0").await.unwrap();
    let stalled = tokio::spawn(async move {
        while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
            stalled.wake_at(stalled.now() + Duration::from_millis(20));
            if stalled.next().await.is_err() {
                break;
            }
        }
        core::future::pending::<()>().await;
    });

    let mut healthy_device =
        LocalDevice::new("i:46925", "HeatPump-2", DeviceType::HeatGenerationSystem).unwrap();
    healthy_device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance)
                .with_feature(eebus::usecases::limitation::load_control_feature(1)),
        )
        .unwrap();
    let mut healthy = Hub::new(healthy_pump, Engine::new(healthy_device));
    let healthy_address = healthy.listen("127.0.0.1:0").await.unwrap();
    let healthy = serve(healthy);

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(stalled_address);
    hub.dial(healthy_address);
    let mut devices = Vec::new();
    while devices.len() < 2 {
        let found = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
            HubEvent::PeerDiscovered { ski, device } => Some((ski, device)),
            HubEvent::Disconnected { .. } => panic!("a connection ended early"),
            _ => None,
        })
        .await;
        devices.push(found);
    }
    let device_of = |ski| {
        devices
            .iter()
            .find(|(s, _)| *s == ski)
            .map(|(_, d)| d.clone())
            .unwrap()
    };
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // One-way notifications fill the transport queue without consuming the engine's
    // bounded pending-request slots. The hub dispatches this batch before polling sockets.
    let source = hub.engine().device().address_of(&[1], 1);
    let server = node_management(hub.engine().device().address());
    let subscriber = node_management(&device_of(stalled_ski));
    hub.engine_mut().insert_subscription(&subscriber, &server);
    let now = hub.now();
    for _ in 0..=eebus::runtime::MAX_OUTBOX {
        hub.engine_mut().notify(
            &server,
            &eebus::model::Function::NodeManagementDetailedDiscoveryData,
            now,
        );
    }
    let healthy_target = eebus::spine::feature_address(&device_of(healthy_ski), &[1], 1);
    let now = hub.now();
    hub.engine_mut().read(
        &healthy_target,
        &source,
        eebus::model::Function::LoadControlLimitListData,
        now,
    );

    let mut dropped = false;
    let mut answered = false;
    while !(dropped && answered) {
        let event = tokio::time::timeout(Duration::from_secs(5), hub.next())
            .await
            .expect("the loop never waits on the stalled peer")
            .expect("no transport error");
        match event {
            HubEvent::Disconnected { ski, reason } => {
                assert_eq!(ski, stalled_ski, "only the stalled peer goes");
                assert_eq!(reason, Disconnect::Unresponsive);
                dropped = true;
            }
            HubEvent::Spine(SpineEvent::ReplyReceived { feature, .. })
                if feature.device.as_ref() == Some(&device_of(healthy_ski)) =>
            {
                answered = true;
            }
            _ => {}
        }
    }
    assert_eq!(hub.peers().collect::<Vec<_>>(), vec![healthy_ski]);

    stalled.abort();
    healthy.abort();
}

/// A socket that never says anything gives its accept slot back.
///
/// TLS and the WebSocket upgrade have no timers of their own, and SHIP's start only after
/// them, so a device that opens a connection and stays silent — no key, no pairing, no
/// SKI — used to hold a slot of the connection cap for as long as it liked. Sixteen of
/// them closed the node to everybody.
#[tokio::test]
async fn a_silent_socket_gives_its_slot_back() {
    let (_, heat_pump) = pair();
    let mut hub = Hub::new(heat_pump, pump_engine());
    let address = hub.listen("127.0.0.1:0").await.unwrap();

    let silent = tokio::net::TcpStream::connect(address).await.unwrap();
    let started = std::time::Instant::now();
    let error = wait_for(
        &mut hub,
        eebus::runtime::CONNECT_TIMEOUT + Duration::from_secs(5),
        |_, event| match event {
            HubEvent::HandshakeFailed { error, .. } => Some(error),
            _ => None,
        },
    )
    .await;
    assert!(matches!(*error, ConnectionError::Timeout), "{error:?}");
    assert!(started.elapsed() >= eebus::runtime::CONNECT_TIMEOUT - Duration::from_millis(100));
    drop(silent);
}

// ---- the SHIP Pairing Service ------------------------------------------------------

/// A control unit paired by certificate reaches the data phase without anybody having
/// approved a SKI.
///
/// Pairing Service §10.2 in one assertion: "the fingerprint of the certificate received
/// during the TLS handshake will be calculated instead and verified with the expected
/// fingerprint of the shippairing request. If the fingerprints match, this SHALL be seen
/// like a successful trust in an SKI". Nothing about `devZ`'s SKI is known to `devA`
/// beforehand — it cannot be, since it is not in the request — so a store that admitted
/// only SKIs would leave this connection in the pending state until it timed out.
#[tokio::test]
async fn a_unit_paired_by_certificate_is_let_through_without_its_ski() {
    use eebus::ship::pairing::{PairingRequest, PairingSecret, Receiver};

    // `devA`: the household energy manager, with a secret printed on its label.
    let secret = PairingSecret::from_hex("7A37DCF81BDB50F8E92CFA4160CCB3DE").unwrap();
    let manager_trust = TrustStore::new();
    let manager = node("i:46925_u:HeatPump-1", manager_trust.clone());

    // `devZ`: the control unit an installer has configured from `devA`'s QR code.
    let unit_trust = TrustStore::new();
    let unit = node("i:983327_u:ControlUnit-1", unit_trust.clone());
    unit_trust.trust(manager.ski());
    let (manager_fingerprint, unit_fingerprint) = (manager.fingerprint(), unit.fingerprint());

    let request = PairingRequest::new(
        manager.ship_id(),
        manager.fingerprint(),
        unit.ship_id(),
        unit.fingerprint(),
        "BDCEE427FA7208DF3C1F2A749BA6F4D4".parse().unwrap(),
    );
    let pairs = request.sign(&secret).unwrap().to_pairs();

    // `devA` evaluates the announcement it would have heard over mDNS…
    let mut receiver = Receiver::new(manager.ship_id(), manager.fingerprint(), secret);
    let accepted = receiver.evaluate(&pairs).expect("an authentic request");
    assert_eq!(accepted.trust_id, unit.ship_id());
    assert!(
        !manager_trust.is_trusted(&unit.ski()),
        "the request never named a SKI, and none was invented"
    );
    manager_trust.trust_unit(eebus::runtime::PairedUnit::from_request(&accepted));

    // …and the unit is admitted on the strength of the certificate alone.
    let listener = manager.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let unit_ski = unit.ski();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        manager.accept(stream).await.expect("the handshake")
    });
    let client = unit.connect(address).await.expect("the handshake");
    let served = server.await.unwrap();
    assert_eq!(served.peer(), unit_ski);
    assert_eq!(
        served.peer_fingerprint(),
        unit_fingerprint,
        "the certificate the request named is the one that turned up"
    );
    assert_eq!(client.peer_fingerprint(), manager_fingerprint);

    // §10.2's note: the SKI is recorded once it has been proved, so that everything else
    // — routing, the redial schedule, what a user is shown — can name the unit.
    assert_eq!(manager_trust.unit().unwrap().ski, Some(unit_ski));
    assert!(manager_trust.is_trusted(&unit_ski));
}

/// A unit paired by certificate that restarts **before** its first connection still gets
/// in, because it comes back with the certificate it was paired with, not a re-issue.
///
/// This is the window issue #5 opens. Once a paired unit has connected, the store records
/// its SKI (§10.2's note) and admits it by that from then on, so a re-issue goes unnoticed
/// between two `eebus` nodes. Before that first connection the fingerprint is all the
/// manager has, and a unit that re-issued its certificate on restart would stay pending.
#[tokio::test]
async fn a_unit_paired_by_certificate_survives_a_restart_before_it_first_connects() {
    use eebus::cert::Identity;
    use eebus::runtime::PairedUnit;

    let unit_id = "i:983327_u:ControlUnit-1";
    let manager_trust = TrustStore::new();
    let manager = node("i:46925_u:HeatPump-1", manager_trust.clone());

    // The unit's identity, as it was when the pairing request named its fingerprint.
    let paired = cert::self_signed(CertParams::new(unit_id)).expect("a certificate");
    manager_trust.trust_unit(PairedUnit::new(unit_id, paired.fingerprint()));
    assert!(
        !manager_trust.is_trusted(&paired.ski),
        "no SKI is known yet"
    );

    // It powers off with its identity on disk…
    let (certificate_pem, key_pem) = (paired.certificate_pem(), paired.key_pem());
    let paired_fingerprint = paired.fingerprint();

    // …and the negative control: re-issuing from the stored key, as the crate used to
    // advise, would come back as a certificate the manager has never been told about.
    // (A pending handshake would only end in a timeout, so this is asserted on the store.)
    let reissued = cert::self_signed_with(
        CertParams::new(unit_id),
        cert::key_from_pem(&key_pem).expect("the stored key"),
    )
    .expect("a re-issue");
    assert!(!manager_trust.is_certificate_trusted(&reissued.fingerprint()));

    // It restarts by restoring what it stored.
    let restored = Identity::from_pem(&certificate_pem, &key_pem).expect("the stored identity");
    let unit_trust = TrustStore::new();
    unit_trust.trust(manager.ski());
    let unit = Node::new(unit_id, ShipTls::new(restored), unit_trust);
    assert_eq!(unit.fingerprint(), paired_fingerprint);

    let listener = manager.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        manager.accept(stream).await.expect("the handshake")
    });
    let _client = unit.connect(address).await.expect("the handshake");
    let served = server.await.unwrap();
    assert_eq!(
        served.peer_fingerprint(),
        paired_fingerprint,
        "the restored unit presents the certificate it was paired with"
    );
}

/// §10.3: a node considers at most one control unit, and pairing a second revokes the
/// first — including the SKI it had been reached under, or the old unit would still be
/// able to connect.
#[test]
fn pairing_a_second_control_unit_untrusts_the_first() {
    use eebus::runtime::PairedUnit;
    use eebus::ship::Fingerprint;

    let first_ski: Ski = "1111111111111111111111111111111111111111".parse().unwrap();
    let store = TrustStore::new();
    let first = PairedUnit {
        ship_id: "i:983327_u:Old".into(),
        fingerprint: Fingerprint::from_bytes([1; 32]),
        ski: Some(first_ski),
        paired_at: None,
    };
    store.trust_unit(first.clone());
    assert!(store.is_trusted(&first_ski));

    let second = PairedUnit {
        ship_id: "i:983327_u:New".into(),
        fingerprint: Fingerprint::from_bytes([2; 32]),
        ski: None,
        paired_at: None,
    };
    let displaced = store.trust_unit(second.clone());

    assert_eq!(displaced, Some(first));
    assert_eq!(store.unit(), Some(second));
    assert!(
        !store.is_trusted(&first_ski),
        "the replaced unit is untrusted, SKI included"
    );
}

/// §10.4: removing the trust is what reactivates the pairing process, so forgetting the
/// SKI a unit was reached under must not leave its certificate trusted.
#[test]
fn forgetting_a_paired_unit_by_ski_removes_the_certificate_trust() {
    use eebus::runtime::PairedUnit;
    use eebus::ship::Fingerprint;

    let ski: Ski = "2222222222222222222222222222222222222222".parse().unwrap();
    let fingerprint = Fingerprint::from_bytes([3; 32]);
    let store = TrustStore::new();
    store.trust_unit(PairedUnit {
        ship_id: "i:983327_u:Unit".into(),
        fingerprint,
        ski: Some(ski),
        paired_at: None,
    });
    assert!(store.is_certificate_trusted(&fingerprint));

    store.forget(&ski);
    assert!(
        !store.is_certificate_trusted(&fingerprint),
        "the pairing is gone, not just the SKI it was reached under"
    );
    assert!(store.unit().is_none());
}

/// The whole store round-trips, both halves of it: §10.4 asks the Pairing Service's trust
/// to live in the same store as SHIP's, and a device writes one file.
#[test]
fn a_paired_unit_survives_a_round_trip_through_json() {
    use eebus::runtime::PairedUnit;
    use eebus::ship::Fingerprint;

    let ski: Ski = "3333333333333333333333333333333333333333".parse().unwrap();
    let store = TrustStore::new();
    store.trust(ski);
    let unit = PairedUnit {
        ship_id: "i:983327_u:Unit".into(),
        fingerprint: Fingerprint::from_bytes([4; 32]),
        ski: None,
        paired_at: Some("2026-09-03T10:00:00Z".into()),
    };
    store.trust_unit(unit.clone());

    let restored = TrustStore::from_json(&store.to_json().unwrap()).unwrap();
    assert!(restored.is_trusted(&ski));
    assert_eq!(restored.unit(), Some(unit));
}

/// An EEBUS reset forgets the pairing too: SHIP §12.2.2 says *all* stored foreign key
/// material, and a certificate a control unit is admitted on is exactly that.
#[test]
fn an_eebus_reset_forgets_the_paired_unit() {
    use eebus::runtime::PairedUnit;
    use eebus::ship::Fingerprint;

    let store = TrustStore::new();
    store.trust("4444444444444444444444444444444444444444".parse().unwrap());
    store.trust_unit(PairedUnit {
        ship_id: "i:983327_u:Unit".into(),
        fingerprint: Fingerprint::from_bytes([5; 32]),
        ski: None,
        paired_at: None,
    });

    assert_eq!(store.forget_all(), 2, "the peer and the unit");
    assert!(store.is_empty());
    assert!(store.unit().is_none());
}

/// A refused peer gives its slot back.
///
/// The cap only bounds anything if the slots are returned. They are released when a
/// handshake *ends* — and an accepted handshake that fails reports no SKI, so a cap keyed
/// on the SKI would never release one: after four refusals a node would refuse every
/// pairing for the rest of its life, which is a denial of service the node does to
/// itself. Refusing more peers in a row than the cap holds is the check.
#[tokio::test]
async fn refusing_a_peer_returns_the_slot_it_was_holding() {
    use eebus::runtime::MAX_PENDING_TRUST;

    let pump_trust = TrustStore::new();
    let heat_pump = node("i:46925_u:HeatPump-1", pump_trust.clone());
    let mut hub = Hub::new(heat_pump, pump_engine());
    let address = hub.listen("127.0.0.1:0").await.unwrap();

    // Twice the cap, one at a time, each refused before the next arrives.
    for index in 0..(MAX_PENDING_TRUST * 2) {
        let caller = node(&format!("i:46925_u:Caller-{index}"), TrustStore::new());
        let dial = tokio::spawn(async move { caller.connect(address).await });

        let refused = wait_for(
            &mut hub,
            Duration::from_secs(10),
            |hub, event| match event {
                HubEvent::TrustRequested { peer, .. } => {
                    hub.refuse(peer.ski);
                    None
                }
                HubEvent::HandshakeFailed { error, .. } => Some(error),
                _ => None,
            },
        )
        .await;
        assert!(
            !matches!(*refused, ConnectionError::TooManyPendingPairings),
            "caller {index} was turned away although every earlier one had been \
             refused and its slot released: {refused}"
        );
        dial.abort();
    }
}

/// Unapproved peers cannot fill the connection table between them.
///
/// A peer held in `hello: pending` occupies a slot for minutes on nobody's authority, so
/// past [`MAX_PENDING_TRUST`] a peer is answered `hello: aborted` at once rather than
/// queued behind the four already waiting.
#[tokio::test]
async fn only_so_many_peers_may_wait_for_approval_at_once() {
    use eebus::runtime::MAX_PENDING_TRUST;

    // A hub that trusts nobody, so every dial arrives as a trust request.
    let pump_trust = TrustStore::new();
    let heat_pump = node("i:46925_u:HeatPump-1", pump_trust.clone());
    let mut hub = Hub::new(heat_pump, pump_engine());
    hub.set_max_connections(64);
    let address = hub.listen("127.0.0.1:0").await.unwrap();

    // Each caller is a node of its own, because the cap counts distinct peers: one peer
    // asking twice is one decision.
    let mut callers = Vec::new();
    for index in 0..=MAX_PENDING_TRUST {
        let caller = node(&format!("i:46925_u:Caller-{index}"), TrustStore::with([]));
        callers.push(tokio::spawn(async move { caller.connect(address).await }));
    }

    let mut waiting = Vec::new();
    let error = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::TrustRequested { peer, .. } => {
            waiting.push(peer.ski);
            None
        }
        HubEvent::HandshakeFailed { error, .. } => Some(error),
        _ => None,
    })
    .await;

    assert!(
        matches!(*error, ConnectionError::TooManyPendingPairings),
        "the peer past the cap is turned away, not left pending: {error}"
    );
    assert_eq!(
        waiting.len(),
        MAX_PENDING_TRUST,
        "and exactly the cap were asked about"
    );

    for caller in callers {
        caller.abort();
    }
}

/// One peer cannot fill the pending-trust table by dialling repeatedly.
///
/// The cap is what stops unapproved peers occupying the connection table, and it is only
/// worth having if it cannot be spent by one device: a peer asking four times is still one
/// decision, because answering it releases every handshake that SKI is holding. So each SKI
/// gets one slot, and the rest of the table stays available for peers a user might actually
/// want to approve.
///
/// Keying on the SKI is what makes the rule safe to enforce — it came out of a completed
/// TLS handshake, so the peer proved it holds the key. An address would prove nothing.
#[tokio::test]
async fn one_peer_dialling_repeatedly_holds_one_pending_slot() {
    use eebus::runtime::MAX_PENDING_TRUST;
    use std::sync::Arc;

    let pump_trust = TrustStore::new();
    let heat_pump = node("i:46925_u:HeatPump-1", pump_trust.clone());
    let mut hub = Hub::new(heat_pump, pump_engine());
    hub.set_max_connections(64);
    let address = hub.listen("127.0.0.1:0").await.unwrap();

    // One caller, dialling more times than the whole table would hold.
    let caller = Arc::new(node("i:46925_u:Caller-1", TrustStore::with([])));
    let greedy = caller.ski();
    let mut dials = Vec::new();
    for _ in 0..(MAX_PENDING_TRUST + 2) {
        let caller = caller.clone();
        dials.push(tokio::spawn(async move { caller.connect(address).await }));
    }

    // …and one other peer, which must still be able to ask.
    let other = node("i:46925_u:Caller-2", TrustStore::with([]));
    let other_ski = other.ski();
    let second = tokio::spawn(async move { other.connect(address).await });

    let mut asked = Vec::new();
    let _ = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::TrustRequested { peer, .. } => {
            asked.push(peer.ski);
            (asked.len() == 2).then_some(())
        }
        _ => None,
    })
    .await;

    assert_eq!(
        asked.iter().filter(|ski| **ski == greedy).count(),
        1,
        "one peer is one decision, however many times it dials: {asked:?}"
    );
    assert!(
        asked.contains(&other_ski),
        "and the table still had room for somebody else: {asked:?}"
    );

    for dial in dials {
        dial.abort();
    }
    second.abort();
}

// ---- a node is not its own peer -------------------------------------------------

/// A hub that is handed its own SKI and its own address does not connect to itself.
///
/// The realistic route to this is mDNS and takes no misconfiguration at all: a node
/// announces `_ship._tcp`, browses for `_ship._tcp`, and finds its own announcement. What
/// follows is decided by whether it trusts that SKI, and it takes one `y` at a prompt
/// naming the device in front of the installer to make it so — after which the answer is
/// on disk.
///
/// `remember` is the same call `remember_discovered` makes for a trusted announcement, so
/// driving it directly is the discovery path without the multicast.
///
/// Left unrefused this is not a harmless loop: TLS *passes*, because the certificate, the
/// key and the SKI are the very ones the verifier was told to demand, and the node then
/// holds two connections to itself, shares both ends of a message counter, and hands the
/// engine a peer whose device address is its own.
#[tokio::test]
async fn a_hub_will_not_connect_to_itself() {
    let trust = TrustStore::new();
    let (node, _twin) = twins("i:46925_u:Selfy-1", trust.clone());
    // Exactly what answering `y` to a self-pairing prompt used to leave behind.
    trust.trust(node.ski());
    let own = node.ski();

    let mut hub = Hub::new(node, pump_engine());
    let bound = hub.listen("127.0.0.1:0").await.unwrap();

    assert!(
        !hub.remember(own, bound),
        "a hub does not take up its own SKI, however it is offered one"
    );
    assert_eq!(
        hub.remembered().count(),
        0,
        "and nothing is left on the dial schedule to retry for ever"
    );

    // Nothing should happen at all. A `Tick` past the deadline is the pass.
    let deadline = hub.now() + Duration::from_secs(3);
    loop {
        hub.wake_at(deadline);
        match hub.next().await.expect("no transport error") {
            HubEvent::Tick if hub.now() >= deadline => break,
            HubEvent::Tick => {}
            HubEvent::Connected { ski, .. } => panic!("the hub connected to itself as {ski}"),
            other => panic!("an unexpected event: {other:?}"),
        }
    }
}

/// And if something dials it anyway, the refusal happens where the SKI becomes a fact.
///
/// `remember` is one door; a hand-configured address is another, and `Hub::dial` takes an
/// address with no SKI to check. So the invariant lives at the point TLS has proved who
/// answered — which is also the only point at which it *can* live, because until then the
/// peer's identity is a claim.
#[tokio::test]
async fn a_connection_that_turns_out_to_be_us_is_refused() {
    let trust = TrustStore::new();
    let (node, _twin) = twins("i:46925_u:Selfy-1", trust.clone());
    trust.trust(node.ski());
    let own = node.ski();

    let mut hub = Hub::new(node, pump_engine());
    let bound = hub.listen("127.0.0.1:0").await.unwrap();
    hub.dial(bound);

    let (ski, error) = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::HandshakeFailed { ski, error, .. } => Some((ski, error)),
        HubEvent::Connected { ski, .. } => panic!("the hub connected to itself as {ski}"),
        _ => None,
    })
    .await;

    assert_eq!(ski, Some(own), "the refusal names the peer TLS proved");
    assert!(
        matches!(*error, ConnectionError::SelfConnection),
        "refused for being ourselves, not for some downstream symptom: {error}"
    );
    assert_eq!(
        hub.peers().count(),
        0,
        "and no link was kept from either end of it"
    );
    assert_eq!(
        hub.remembered().count(),
        0,
        "nor is a redial scheduled, which is what made this a hot loop"
    );
}

/// Approving this node's own SKI is not a decision anybody can usefully make.
#[tokio::test]
async fn a_hub_will_not_approve_itself() {
    let trust = TrustStore::new();
    let (node, _twin) = twins("i:46925_u:Selfy-1", trust.clone());
    let own = node.ski();
    let mut hub = Hub::new(node, pump_engine());

    hub.approve(own);

    assert!(
        !trust.is_trusted(&own),
        "a trust store that holds this node's own SKI is a dial loop that survives a restart"
    );
}

// ---- SHIP §8.1: a slot is reserved in each direction ----------------------------

/// §628: *"it SHALL always reserve one connection for the TCP server port"*.
///
/// A gateway that has dialled every peer it knows about must still be able to accept the
/// Steuerbox that turns up afterwards. With a cap of `x`, at most `x-1` connections may be
/// ones this node dialled — and the mirror rule in §632 says the same of accepted ones, so
/// a node cannot be filled from either side alone.
#[tokio::test]
async fn a_dial_leaves_the_accepting_slot_free() {
    let guard_trust = TrustStore::new();
    let first_trust = TrustStore::new();
    let second_trust = TrustStore::new();

    let guard = node("i:46925_u:ControlBox-1", guard_trust.clone());
    let first = node("i:46925_u:HeatPump-1", first_trust.clone());
    let second = node("i:46925_u:HeatPump-2", second_trust.clone());

    for peer in [first.ski(), second.ski()] {
        guard_trust.trust(peer);
    }
    first_trust.trust(guard.ski());
    second_trust.trust(guard.ski());
    let second_ski = second.ski();

    let mut first_hub = Hub::new(first, pump_engine());
    let first_address = first_hub.listen("127.0.0.1:0").await.unwrap();
    let _first = serve(first_hub);

    let mut second_hub = Hub::new(second, pump_engine());
    let second_address = second_hub.listen("127.0.0.1:0").await.unwrap();

    let mut hub = Hub::new(guard, box_engine());
    // Two connections: one may be dialled, one must stay free to accept.
    hub.set_max_connections(2);
    let guard_address = hub.listen("127.0.0.1:0").await.unwrap();

    hub.dial(first_address);
    wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::Connected { .. } => Some(()),
        HubEvent::HandshakeFailed { error, .. } => panic!("the first dial failed: {error}"),
        _ => None,
    })
    .await;

    // The second dial is refused although the hub holds only one of its two connections.
    hub.dial(second_address);
    let error = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::HandshakeFailed { error, .. } => Some(error),
        HubEvent::Connected { ski, .. } => {
            panic!("a second dial took the slot §628 reserves for the server: {ski}")
        }
        _ => None,
    })
    .await;
    assert!(
        matches!(*error, ConnectionError::TooManyConnections),
        "refused for want of a slot: {error}"
    );

    // And the slot it was refused for is genuinely there: the second node dials in.
    second_hub.dial(guard_address);
    let serving = serve(second_hub);
    let ski = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::Connected { ski, .. } => Some(ski),
        _ => None,
    })
    .await;
    assert_eq!(
        ski, second_ski,
        "the reserved slot accepted the peer that dialled in"
    );

    serving.abort();
    hub.shutdown(ConnectionCloseReason::Unspecific).await;
}

/// §623: *"A SHIP node MUST support a minimum of '1' simultaneously active connection."*
#[tokio::test]
async fn a_cap_of_nothing_is_raised_to_the_floor_the_specification_sets() {
    let trust = TrustStore::new();
    let mut hub = Hub::new(node("i:46925_u:ControlBox-1", trust), box_engine());

    hub.set_max_connections(0);

    assert_eq!(
        hub.max_connections(),
        1,
        "a node that can hold no connection cannot take part at all, which is never meant"
    );
}

/// A peer that claims **this node's own** SPINE device address is disconnected too.
///
/// The existing conflict test pits one peer against another, and the scan behind it looked
/// only at the other links — so the collision it missed was the one the innocent cause
/// produces most directly. Two devices shipped with the same vendor and serial give the
/// *same* address, and there is no reason the second of them should be a stranger rather
/// than this node.
///
/// Routing is by this address, and an address this node answers to cannot also name
/// somewhere to send. Below the transport the engine refuses the datagram outright (it
/// cannot close a socket it has never seen); here the socket is closed and the application
/// is told which peer and why.
#[tokio::test]
async fn a_peer_cannot_claim_this_node_s_own_device_address() {
    let box_trust = TrustStore::new();
    let pump_trust = TrustStore::new();

    let control_box = node("i:46925_u:ControlBox-1", box_trust.clone());
    let impostor = node("i:46925_u:Impostor-1", pump_trust.clone());
    box_trust.trust(impostor.ski());
    pump_trust.trust(control_box.ski());
    let impostor_ski = impostor.ski();

    // The impostor runs `box_engine()` — the *control box's* device — so the address it
    // announces in discovery is the one the dialling hub already answers to.
    let mut server = Hub::new(impostor, box_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();
    let serving = serve(server);

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);

    let (ski, reason) = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::Disconnected { ski, reason } => Some((ski, reason)),
        HubEvent::PeerDiscovered { device, .. } => {
            panic!("a peer was admitted under this node's own address: {device:?}")
        }
        _ => None,
    })
    .await;

    assert_eq!(ski, impostor_ski);
    assert_eq!(
        reason,
        Disconnect::AddressConflict,
        "closed for the address, and named as such"
    );
    assert_eq!(hub.peers().count(), 0, "and nothing was kept");

    serving.abort();
}

/// SPINE IG §2.6.2's fourth step, and §2.6.3's, as two calls an application can make.
///
/// The engine walks the escalation path and stops before the last rung on purpose: §2.6.4
/// says one unresponsive use case is not a reason to drop a connection carrying others, and
/// only the application knows which it has. It reported `RequestTimedOut` and had
/// nowhere to send the answer — `forget_peer` documented itself as leaving any connection
/// up, `adopt` took one in, and nothing handed one back.
///
/// Closing alone is "this session is no good", and the peer is redialled. Forgetting first
/// is §2.6.3's "block the peer", and it is not.
#[tokio::test]
async fn a_peer_can_be_closed_and_can_be_blocked() {
    use eebus::ship::ConnectionCloseReason;

    let (control_box, heat_pump) = pair();
    let pump_ski = heat_pump.ski();

    let mut server = Hub::new(heat_pump, pump_engine());
    let address = server.listen("127.0.0.1:0").await.unwrap();
    let serving = serve(server);

    let mut hub = Hub::new(control_box, box_engine());
    hub.remember(pump_ski, address);

    wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::Connected { .. } => Some(()),
        _ => None,
    })
    .await;

    // §2.6.2 step four. The peer is still remembered, so it comes back — which is the
    // point: a wedged peer needs a fresh session, not a divorce.
    assert_eq!(hub.close(&pump_ski, ConnectionCloseReason::Unspecific), 1);
    let reason = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::Disconnected { reason, .. } => Some(reason),
        _ => None,
    })
    .await;
    assert_eq!(
        reason,
        Disconnect::Local,
        "closed by us, and reported as such"
    );

    wait_for(&mut hub, Duration::from_secs(20), |_, event| match event {
        HubEvent::Connected { .. } => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        hub.peers().count(),
        1,
        "a closed peer is not a forgotten one"
    );

    // §2.6.3. Forgetting first is what makes it stick: between the two calls the redial
    // schedule is still live, and a peer closed while remembered is a peer being dialled.
    hub.forget_peer(&pump_ski);
    assert_eq!(
        hub.close(&pump_ski, ConnectionCloseReason::RemovedConnection),
        1
    );
    wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::Disconnected { .. } => Some(()),
        _ => None,
    })
    .await;

    let deadline = hub.now() + Duration::from_secs(8);
    loop {
        hub.wake_at(deadline);
        match hub.next().await.expect("no transport error") {
            HubEvent::Tick if hub.now() >= deadline => break,
            HubEvent::Connected { ski, .. } => panic!("a blocked peer was dialled again: {ski}"),
            _ => {}
        }
    }

    // And trust is untouched: blocking is about this session, not about whose device it is.
    assert!(
        hub.node().trust_store().is_trusted(&pump_ski),
        "closing a connection is not a revocation"
    );

    serving.abort();
}

// ---- two connections to one peer (SHIP §12.2.3) ----------------------------------

/// [`pair`], with the control box's SKI the larger one or the smaller one: which side it is
/// decides who settles a double connection.
fn pair_ordered(box_is_larger: bool) -> (Node, Node) {
    loop {
        let (control_box, heat_pump) = pair();
        if (control_box.ski() > heat_pump.ski()) == box_is_larger {
            return (control_box, heat_pump);
        }
    }
}

/// Serves a hub in the background and passes on its connection events.
fn observe(mut hub: Hub) -> tokio::sync::mpsc::UnboundedReceiver<HubEvent> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(event) = hub.next().await {
            let told = match event {
                HubEvent::Spine(_) | HubEvent::Tick => Ok(()),
                event => tx.send(event),
            };
            if told.is_err() {
                return;
            }
        }
    });
    rx
}

/// Events until `quiet` has passed without one.
async fn settle(hub: &mut Hub, quiet: Duration) -> Vec<HubEvent> {
    let mut seen = Vec::new();
    while let Ok(event) = tokio::time::timeout(quiet, hub.next()).await {
        match event.expect("no transport error") {
            HubEvent::Spine(_) | HubEvent::Tick => {}
            event => seen.push(event),
        }
    }
    seen
}

/// Two connections to one peer are one peer: they are not a device-address conflict, the
/// newer one survives, and the application hears `Connected` once and `Disconnected` never.
#[tokio::test]
async fn a_second_connection_to_a_peer_is_settled_without_losing_it() {
    for box_is_larger in [true, false] {
        let (control_box, heat_pump) = pair_ordered(box_is_larger);
        let pump_ski = heat_pump.ski();
        let mut server = Hub::new(heat_pump, pump_engine());
        let address = server.listen("127.0.0.1:0").await.unwrap();
        let mut server = observe(server);

        let mut hub = Hub::new(control_box, box_engine());
        hub.dial(address);
        wait_for(&mut hub, Duration::from_secs(5), |_, event| {
            matches!(event, HubEvent::PeerDiscovered { .. }).then_some(())
        })
        .await;
        hub.dial(address);
        // The larger SKI closes the older one at once, whichever side it is on.
        let seen = settle(&mut hub, Duration::from_secs(2)).await;

        assert!(
            !seen.iter().any(|event| matches!(
                event,
                HubEvent::Connected { .. }
                    | HubEvent::Disconnected { .. }
                    | HubEvent::HandshakeFailed { .. }
            )),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|event| matches!(event, HubEvent::PeerDiscovered { .. })),
            "the session has moved, which starts it over: {seen:?}"
        );
        assert_eq!(hub.peers().collect::<Vec<_>>(), [pump_ski]);
        let device = hub.device_of(&pump_ski).expect("still bound").clone();
        assert!(hub.engine().peer(&device).is_some(), "and still known");

        let mut connected = 0;
        while let Ok(event) = server.try_recv() {
            match event {
                HubEvent::Connected { .. } => connected += 1,
                HubEvent::Disconnected { reason, .. } => panic!("the pump lost it: {reason}"),
                HubEvent::HandshakeFailed { error, .. } => panic!("{error}"),
                _ => {}
            }
        }
        assert_eq!(connected, 1);
        hub.shutdown(ConnectionCloseReason::Unspecific).await;
    }
}

/// A redial that reaches somebody else, who is connected already, leaves that connection
/// alone: the wrong peer is turned away as soon as TLS has named it.
#[tokio::test]
async fn a_stale_address_does_not_disturb_the_peer_that_has_it_now() {
    for box_is_larger in [true, false] {
        let (control_box, heat_pump) = pair_ordered(box_is_larger);
        let pump_ski = heat_pump.ski();
        let absent = Ski::from_bytes([0x42; 20]);
        control_box.trust_store().trust(absent);
        let mut server = Hub::new(heat_pump, pump_engine());
        let address = server.listen("127.0.0.1:0").await.unwrap();
        let mut server = observe(server);

        let mut hub = Hub::new(control_box, box_engine());
        hub.remember(pump_ski, address);
        wait_for(&mut hub, Duration::from_secs(5), |_, event| {
            matches!(event, HubEvent::PeerDiscovered { .. }).then_some(())
        })
        .await;

        hub.remember(absent, address);
        let (ski, error) = wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
            HubEvent::HandshakeFailed { ski, error, .. } => Some((ski, error)),
            HubEvent::Disconnected { reason, .. } => panic!("lost the live link: {reason}"),
            _ => None,
        })
        .await;
        assert_eq!(ski, Some(pump_ski), "the peer that did answer");
        assert!(
            matches!(*error, ConnectionError::UnexpectedPeer { expected, found }
                if expected == absent && found == pump_ski),
            "{error}"
        );
        hub.forget_peer(&absent);
        let seen = settle(&mut hub, Duration::from_secs(1)).await;
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, HubEvent::Disconnected { .. })),
            "{seen:?}"
        );
        assert_eq!(hub.peers().collect::<Vec<_>>(), [pump_ski]);
        while let Ok(event) = server.try_recv() {
            assert!(
                !matches!(event, HubEvent::Disconnected { .. }),
                "nor does the pump drop it: {event:?}"
            );
        }
    }
}

/// A peer's third handshake replaces its first: a device that lost power twice has left two
/// dead ones behind, and each of them could wait for minutes.
#[tokio::test]
async fn a_third_handshake_supersedes_the_first() {
    use std::sync::Arc;

    let heat_pump = Arc::new(node("i:46925_u:HeatPump-1", TrustStore::new()));
    let caller = Arc::new(node("i:46925_u:Caller-1", TrustStore::new()));
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let mut accepts = Vec::new();
    for waiting in [1, 2, 2] {
        let caller = caller.clone();
        tokio::spawn(async move { caller.connect(address).await });
        let (stream, _) = listener.accept().await.unwrap();
        let heat_pump_ = heat_pump.clone();
        let accept = tokio::spawn(async move { heat_pump_.accept(stream).await });
        let started = std::time::Instant::now();
        accepts.push(accept);
        while heat_pump.pending_peers().len() != waiting
            || accepts
                .iter()
                .filter(|accept| !accept.is_finished())
                .count()
                != waiting
        {
            assert!(started.elapsed() < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let first = accepts.remove(0).await.unwrap().unwrap_err();
    assert!(
        matches!(first, ConnectionError::TooManyConnections),
        "{first}"
    );
    assert!(accepts.iter().all(|accept| !accept.is_finished()));
}

// ---- redialling ------------------------------------------------------------------

/// A peer that opens a connection and closes it again is dialled on a growing delay, not as
/// fast as it hangs up (§13.4.8.1.2: an immediate reconnection "SHOULD be avoided").
#[tokio::test]
async fn a_peer_that_hangs_up_at_once_is_not_dialled_in_a_loop() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (control_box, heat_pump) = pair();
    let pump_ski = heat_pump.ski();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let dials = Arc::new(AtomicUsize::new(0));
    let counted = dials.clone();
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            counted.fetch_add(1, Ordering::Relaxed);
            if let Ok(connection) = heat_pump.accept(stream).await {
                let _ = connection
                    .close(ConnectionCloseReason::Unspecific, Duration::from_secs(1))
                    .await;
            }
        }
    });

    let mut hub = Hub::new(control_box, box_engine());
    hub.remember(pump_ski, address);
    let until = hub.now() + Duration::from_secs(6);
    while hub.now() < until {
        hub.wake_at(until);
        hub.next().await.expect("no transport error");
    }
    // At 0, 1, 3 and 7 seconds, give or take the spread.
    let dials = dials.load(Ordering::Relaxed);
    assert!((2..=4).contains(&dials), "{dials} dials in six seconds");
    server.abort();
}

/// `removedConnection` is not a hang-up: the peer has unpaired this node, the application is
/// told so, and the hub stops dialling it.
#[tokio::test]
async fn a_peer_that_removed_this_node_is_not_dialled_again() {
    let (control_box, heat_pump) = pair();
    let (box_ski, pump_ski) = (control_box.ski(), heat_pump.ski());
    let mut pump = Hub::new(heat_pump, pump_engine());
    let address = pump.listen("127.0.0.1:0").await.unwrap();

    let mut hub = Hub::new(control_box, box_engine());
    hub.remember(pump_ski, address);
    let mut events = observe(hub);
    wait_for(&mut pump, Duration::from_secs(5), |_, event| {
        matches!(event, HubEvent::PeerDiscovered { .. }).then_some(())
    })
    .await;
    pump.close(&box_ski, ConnectionCloseReason::RemovedConnection);
    // Four seconds hold the first two redials of a peer that merely went away.
    let seen = settle(&mut pump, Duration::from_secs(4)).await;
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, HubEvent::Connected { .. })),
        "it was dialled again: {seen:?}"
    );
    let reason = core::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        HubEvent::Disconnected { reason, .. } => Some(reason),
        _ => None,
    });
    assert_eq!(reason, Some(Disconnect::Removed));
}

/// A peer that renews its certificate stays the same remembered peer: it is dialled where it
/// was, under its new SKI, once.
#[tokio::test]
async fn a_remembered_peer_is_followed_through_a_certificate_renewal() {
    use eebus::ship::OwnKeys;

    let old = cert::self_signed(CertParams::new("i:46925_u:HeatPump-1")).unwrap();
    let new = cert::self_signed(CertParams::new("i:46925_u:HeatPump-1")).unwrap();
    let (old_ski, new_ski) = (old.ski, new.ski);
    let box_trust = TrustStore::with([old_ski]);
    let control_box = node("i:46925_u:ControlBox-1", box_trust.clone());
    let pump_trust = TrustStore::with([control_box.ski()]);
    let mut keys = OwnKeys::new(old_ski);
    keys.begin_update(new_ski).unwrap();
    let pump = |identity, keys: &OwnKeys| {
        let tls = ShipTls::new(identity);
        let node = Node::new("i:46925_u:HeatPump-1", tls, pump_trust.clone());
        Hub::new(node.key_material(keys.clone()), pump_engine())
    };

    let mut before = pump(old, &keys);
    let address = before.listen("127.0.0.1:0").await.unwrap();
    let before = serve(before);
    let mut hub = Hub::new(control_box, box_engine());
    hub.remember(old_ski, address);
    wait_for(&mut hub, Duration::from_secs(5), |_, event| {
        matches!(event, HubEvent::PeerKeysUpdated { .. }).then_some(())
    })
    .await;

    // The transition ends with a restart, on the new certificate.
    before.abort();
    let _ = before.await;
    keys.complete_update();
    let mut after = pump(new, &keys);
    after.listen(address).await.expect("the same port");
    let after = serve(after);

    let ski = wait_for(&mut hub, Duration::from_secs(10), |_, event| match event {
        HubEvent::Connected { ski, .. } => Some(ski),
        _ => None,
    })
    .await;
    assert_eq!(ski, new_ski);
    wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerKeysUpdated { untrusted, .. } => {
            assert_eq!(untrusted, [old_ski]);
            Some(())
        }
        _ => None,
    })
    .await;
    assert_eq!(hub.remembered().collect::<Vec<_>>(), [new_ski]);
    assert_eq!(box_trust.len(), 1);
    assert!(!box_trust.is_trusted(&old_ski));
    after.abort();
}

// ---- PINs (SHIP §13.4.4.3) ---------------------------------------------------------

/// A control box that is trusted by a heat pump requiring a PIN.
fn pin_pair() -> (Node, Node) {
    use eebus::ship::{HandshakeConfig, PinRequirement};

    let (control_box, heat_pump) = pair();
    let heat_pump = heat_pump.handshake_config(HandshakeConfig {
        pin: PinRequirement::Required("1234ABCD".into()),
        ..HandshakeConfig::default()
    });
    (control_box, heat_pump)
}

/// The person is asked for the PIN while the peer waits, asked again after a typing error,
/// and the wrong one is counted where a reconnection cannot shake it off.
#[tokio::test]
async fn a_required_pin_is_asked_for_and_entered_while_the_peer_waits() {
    let (control_box, heat_pump) = pin_pair();
    let (box_ski, pump_ski) = (control_box.ski(), heat_pump.ski());
    let pump_trust = heat_pump.trust_store().clone();
    let mut pump = Hub::new(heat_pump, pump_engine());
    let address = pump.listen("127.0.0.1:0").await.unwrap();
    let mut pump = observe(pump);

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);
    let asked = |_: &mut Hub, event| match event {
        HubEvent::PinRequested { peer, .. } => Some(peer.ski),
        HubEvent::Connected { .. } => panic!("data exchange opened without the PIN"),
        _ => None,
    };
    assert_eq!(
        wait_for(&mut hub, Duration::from_secs(5), asked).await,
        pump_ski
    );
    hub.enter_pin(pump_ski, "00000000");
    assert_eq!(
        wait_for(&mut hub, Duration::from_secs(5), asked).await,
        pump_ski,
        "asked again"
    );
    let count = || pump_trust.get(&box_ski).unwrap().invalid_pins;
    assert_eq!(count(), 1);

    hub.enter_pin(pump_ski, "1234abcd");
    wait_for(&mut hub, Duration::from_secs(5), |_, event| {
        matches!(event, HubEvent::Connected { .. }).then_some(())
    })
    .await;
    let verified = async {
        loop {
            if let HubEvent::PinVerified { ski, level } = pump.recv().await.unwrap() {
                return (ski, level.unwrap());
            }
        }
    };
    let (ski, level) = tokio::time::timeout(Duration::from_secs(5), verified)
        .await
        .expect("the pump reports it");
    assert_eq!(ski, box_ski);
    assert!(level.permits_ship_commissioning());
    assert_eq!(count(), 0);
    hub.shutdown(ConnectionCloseReason::Unspecific).await;
}

/// Trust withdrawn while the handshake is held up in a later phase ends the handshake.
#[tokio::test]
async fn a_revocation_reaches_a_handshake_that_is_past_hello() {
    use eebus::runtime::Awaiting;
    use std::sync::Arc;

    let (control_box, heat_pump) = pin_pair();
    let control_box = Arc::new(control_box);
    let box_ski = control_box.ski();
    let pump_trust = heat_pump.trust_store().clone();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        heat_pump.accept(stream).await.unwrap_err()
    });
    let mut waiting = control_box.watch_pending();
    let dialling = control_box.clone();
    let dial = tokio::spawn(async move { dialling.connect(address).await });
    tokio::time::timeout(
        Duration::from_secs(5),
        waiting.wait_for(|_| {
            control_box
                .pending_peers()
                .iter()
                .any(|peer| peer.awaiting == Awaiting::Pin)
        }),
    )
    .await
    .expect("the PIN phase")
    .unwrap();

    pump_trust.forget(&box_ski);
    let error = tokio::time::timeout(Duration::from_secs(5), accept)
        .await
        .expect("it ends now, not when a timer does")
        .unwrap();
    assert!(
        matches!(
            error,
            ConnectionError::Aborted(eebus::ship::AbortReason::TrustRejected)
        ),
        "{error}"
    );
    assert!(dial.await.unwrap().is_err());
}

// ---- refusing and closing ----------------------------------------------------------

/// A refusal answers the peer that is waiting. With nobody waiting it is no decision at
/// all, and the next attempt is asked about as usual.
#[tokio::test]
async fn a_refusal_with_nobody_waiting_decides_nothing() {
    let heat_pump = node("i:46925_u:HeatPump-1", TrustStore::new());
    let caller = node("i:46925_u:Caller-1", TrustStore::new());
    let caller_ski = caller.ski();
    assert!(!heat_pump.refuse_pairing(caller_ski));

    let mut hub = Hub::new(heat_pump, pump_engine());
    let address = hub.listen("127.0.0.1:0").await.unwrap();
    let dial = tokio::spawn(async move { caller.connect(address).await });
    wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::TrustRequested { .. } => Some(()),
        HubEvent::HandshakeFailed { error, .. } => panic!("turned away: {error}"),
        _ => None,
    })
    .await;
    assert!(hub.node().refuse_pairing(caller_ski), "now one is");
    dial.abort();
}

/// Closing is a handshake: the peer's confirmation arrives, so neither side waits for the
/// time allowed, and the peer reads the reason.
#[tokio::test]
async fn a_close_is_confirmed_and_its_reason_is_read() {
    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = heat_pump.accept(stream).await.unwrap();
        connection.recv().await.unwrap_err()
    });
    let client = control_box.connect(address).await.unwrap();
    let started = std::time::Instant::now();
    client
        .close(
            ConnectionCloseReason::RemovedConnection,
            Duration::from_secs(8),
        )
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the confirmation never came"
    );
    let error = server.await.unwrap();
    assert!(
        matches!(
            error,
            ConnectionError::ClosedByPeer(ConnectionCloseReason::RemovedConnection)
        ),
        "{error}"
    );
}

/// A peer with the larger SKI that never settles the double connection: after three seconds
/// this node pings both, waits for the pongs, and closes the older one itself.
#[tokio::test]
async fn a_peer_that_never_arbitrates_is_settled_for() {
    use eebus::runtime::PONG_TIMEOUT;
    use eebus::ship::ARBITRATION_DELAY;

    let (control_box, heat_pump) = pair_ordered(false);
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // Reads, and so answers pings, but closes nothing.
    let (ended, mut ends) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = heat_pump.accept(stream).await.unwrap();
            let ended = ended.clone();
            tokio::spawn(async move {
                while connection.recv().await.is_ok() {}
                let _ = ended.send(index);
            });
        }
        core::future::pending::<()>().await;
    });

    let mut hub = Hub::new(control_box, box_engine());
    for _ in 0..2 {
        hub.dial(address);
        settle(&mut hub, Duration::from_millis(300)).await;
    }
    let started = std::time::Instant::now();
    let first = loop {
        settle(&mut hub, Duration::from_millis(100)).await;
        if let Ok(index) = ends.try_recv() {
            break index;
        }
        assert!(started.elapsed() < Duration::from_secs(20));
    };
    assert_eq!(first, 0, "the older one");
    let fair = ARBITRATION_DELAY + PONG_TIMEOUT - Duration::from_secs(1);
    assert!(
        started.elapsed() > fair,
        "both were given time to answer: {:?}",
        started.elapsed()
    );
    assert_eq!(hub.peers().count(), 1);
    server.abort();
}

/// TC_SHIP_CONN_001: the device under test has the larger SKI and dials (connection A); the
/// tool dials back at once (connection B). B is kept and A is closed within 30 seconds.
///
/// "Most recent" is the one opened last, so it is B whichever handshake finishes first.
#[tokio::test]
async fn tc_ship_conn_001_the_larger_ski_keeps_the_most_recent_connection() {
    for b_finishes_first in [true, false] {
        let (dut, tool) = pair_ordered(true);
        let (dut_ski, tool_ski) = (dut.ski(), tool.ski());
        let tool_listener = tool.listen("127.0.0.1:0").await.unwrap();
        let mut hub = Hub::new(dut, box_engine());
        let dut_address = hub.listen("127.0.0.1:0").await.unwrap();
        hub.remember(tool_ski, tool_listener.local_addr().unwrap());
        let mut events = observe(hub);

        let (stream, _) = tool_listener.accept().await.unwrap();
        let (mut a, mut b) = if b_finishes_first {
            let b = tool.connect(dut_address).await.expect("connection B");
            let a = tool.accept(stream).await.expect("connection A");
            (a, b)
        } else {
            let (a, b) = tokio::join!(tool.accept(stream), tool.connect(dut_address));
            (a.expect("connection A"), b.expect("connection B"))
        };
        assert_eq!((a.peer(), b.peer()), (dut_ski, dut_ski));

        let closed = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    end = a.recv() => if let Err(error) = end { return ("A", error) },
                    end = b.recv() => if let Err(error) = end { return ("B", error) },
                }
            }
        })
        .await
        .expect("one of them is closed");
        assert_eq!(closed.0, "A", "{}", closed.1);
        assert!(matches!(closed.1, ConnectionError::ClosedByPeer(_)));

        // B stays: what arrives on it is SPINE, never an end.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                b.recv().await.expect("SPINE goes on over connection B");
            }
        })
        .await;
        assert!(b.is_open());
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, HubEvent::Disconnected { .. }), "{event:?}");
        }
    }
}

/// The opening reads are retried when they go unanswered (SPINE IG §2.6.2). A retry has a
/// counter of its own, and both its route and its answer belong to the request.
///
/// From its second answer on this peer also leaves its own address out of the header. The
/// connection says who it is.
#[tokio::test]
async fn a_peer_that_answers_only_the_retries_is_discovered() {
    async fn catch_up() {
        let until = std::time::Instant::now() + Duration::from_millis(20);
        while std::time::Instant::now() < until {
            tokio::task::yield_now().await;
        }
    }

    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = heat_pump.accept(stream).await.unwrap();
        let mut engine = pump_engine();
        for _ in 0..2 {
            connection.recv().await.expect("an opening read");
        }
        let mut answers = 0;
        while let Ok(datagram) = connection.recv().await {
            engine.handle_datagram(&datagram, Duration::ZERO);
            while let Some(mut answer) = engine.poll_transmit() {
                answers += 1;
                if answers > 1
                    && let Some(header) = &mut answer.header
                    && let Some(source) = &mut header.address_source
                {
                    source.device = None;
                }
                connection.send(&answer).await.unwrap();
            }
        }
    });

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);
    wait_for(&mut hub, Duration::from_secs(5), |_, event| {
        matches!(event, HubEvent::Connected { .. }).then_some(())
    })
    .await;
    let (found, mut finds) = tokio::sync::mpsc::unbounded_channel();
    let client = tokio::spawn(async move {
        while let Ok(event) = hub.next().await {
            if let HubEvent::PeerDiscovered { device, .. } = event {
                let _ = found.send(device);
            }
        }
    });

    catch_up().await;
    tokio::time::pause();
    let mut discovered = None;
    for _ in 0..24 {
        tokio::time::advance(Duration::from_secs(5)).await;
        catch_up().await;
        if let Ok(device) = finds.try_recv() {
            discovered = Some(device);
            break;
        }
    }
    assert!(discovered.is_some(), "the retries were answered");
    client.abort();
    server.abort();
}

/// A connection that ends before its opening reads are answered takes them along. They would
/// otherwise be retried for twenty minutes, to nobody.
#[tokio::test]
async fn a_connection_that_ends_takes_its_opening_reads_along() {
    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = heat_pump.accept(stream).await.unwrap();
        connection.recv().await.expect("an opening read");
    });

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);
    wait_for(&mut hub, Duration::from_secs(5), |hub, event| {
        if matches!(event, HubEvent::Connected { .. }) {
            assert!(hub.engine().poll_timeout().is_some(), "the reads are out");
        }
        matches!(event, HubEvent::Disconnected { .. }).then_some(())
    })
    .await;
    assert_eq!(hub.engine().poll_timeout(), None, "nothing left to retry");
    server.abort();
}

/// `TC_SHIP_AMDATA_003`: a peer that owes the discovery reply is answered its access-methods
/// request meanwhile, and its late reply still counts.
#[tokio::test]
async fn tc_ship_amdata_003_access_methods_are_answered_while_data_is_awaited() {
    let (control_box, heat_pump) = pair();
    let listener = heat_pump.listen("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // The tool asks for the access methods as soon as the data phase opens.
        let mut connection = heat_pump.accept(stream).await.unwrap();
        let mut engine = pump_engine();
        let read = connection.recv().await.expect("the discovery read");
        let next = connection.recv().await.expect("the use-case read");
        // Nothing more comes until the replies are sent, but the answer does.
        let quiet = tokio::time::timeout(Duration::from_millis(300), connection.recv()).await;
        assert!(quiet.is_err(), "{quiet:?}");
        assert_eq!(connection.peer_ship_id(), Some("i:46925_u:ControlBox-1"));
        for datagram in [read, next] {
            engine.handle_datagram(&datagram, Duration::ZERO);
            while let Some(answer) = engine.poll_transmit() {
                connection.send(&answer).await.unwrap();
            }
        }
        while connection.recv().await.is_ok() {}
    });

    let mut hub = Hub::new(control_box, box_engine());
    hub.dial(address);
    wait_for(&mut hub, Duration::from_secs(5), |_, event| match event {
        HubEvent::PeerDiscovered { .. } => Some(()),
        HubEvent::Disconnected { reason, .. } => panic!("{reason}"),
        _ => None,
    })
    .await;
    assert!(!server.is_finished(), "the connection stands");
    server.abort();
}

/// `TC_SHIP_ROLE_003`: server on one connection and client on another, both handshakes at the
/// same time.
#[tokio::test]
async fn tc_ship_role_003_a_node_is_server_and_client_at_once() {
    let trust = TrustStore::new();
    let dut = node("i:46925_u:HeatPump-1", trust.clone());
    let peer = |name: &str| {
        let peer = node(name, TrustStore::with([dut.ski()]));
        trust.trust(peer.ski());
        (peer.ski(), Hub::new(peer, box_engine()))
    };
    let (dials, mut a) = peer("i:46925_u:A");
    let (listens, mut b) = peer("i:46925_u:B");
    let to_b = b.listen("127.0.0.1:0").await.unwrap();

    let mut hub = Hub::new(dut, pump_engine());
    let to_dut = hub.listen("127.0.0.1:0").await.unwrap();
    hub.dial(to_b);
    a.dial(to_dut);
    let (a, b) = (serve(a), serve(b));
    let mut connected = Vec::new();
    wait_for(&mut hub, Duration::from_secs(5), |_, event| {
        if let HubEvent::Connected { ski, .. } = event {
            connected.push(ski);
        }
        (connected.len() == 2).then_some(())
    })
    .await;
    assert!(connected.contains(&dials) && connected.contains(&listens));
    a.abort();
    b.abort();
}
