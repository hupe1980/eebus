//! This crate against `eebus-go`, over a real socket.
//!
//! The device corpus in `tests/real_devices.rs` proves this crate can *read* what other
//! implementations write. It cannot prove anything about a conversation: the SHIP
//! handshake against a peer we did not write, the double-connection rule this crate and
//! `ship-go` deliberately resolve differently, binding and subscription negotiation, or a
//! limit written by something that did not agree in advance what a limit is.
//!
//! This does. A container runs `eebus-go`'s own examples at a pinned revision, and this crate
//! stands up the other end: TLS 1.2 with mutual authentication, the SHIP handshake, SPINE
//! discovery, bindings, subscriptions, and LPC and LPP limits and failsafe values written,
//! applied and acknowledged in both roles. `tests/interop/Dockerfile` lists the few changes
//! made to their examples, and why.
//!
//! Three tests. Two have this crate dial a container that listens. The third,
//! `eebus_go_dials_this_crate_listening`, is the way round §14a describes: their control box
//! discovers this crate's `Hub::listen` over mDNS and dials in. That needs `--network host`,
//! which only a native Linux Docker daemon honours; elsewhere the test says why it skipped.
//!
//! # Why not `testcontainers`
//!
//! It is the obvious tool and it was the wrong one here. This crate's dependency set is
//! small and auditable on purpose — that is most of what it offers a device manufacturer
//! facing the Cyber Resilience Act — and `testcontainers` brings a Docker API client and
//! its transitive HTTP stack into `cargo test` for every contributor, including the ones
//! who will never run this. Driving the `docker` CLI is forty lines of `Command`, adds
//! **no dependency at all**, and does not couple the test to an async runtime it does not
//! otherwise need.
//!
//! # Running it
//!
//! ```sh
//! cargo test --features interop,full --test interop -- --nocapture
//! ```
//!
//! It is behind `required-features` so it never runs by accident: an ordinary `cargo test`
//! stays hermetic, needs no network and finishes in seconds, and a contributor without
//! Docker is not blocked. The image is built from a **pinned** `eebus-go` revision, so a
//! failure here means "we broke" rather than "they changed" — which is the only thing that
//! makes an interop test worth reading.

#![cfg(all(feature = "interop", feature = "runtime"))]

use std::process::Command;
use std::time::{Duration, Instant};

use eebus::cert::{self, CertParams};
use eebus::model::{DeviceType, EntityType};
use eebus::runtime::{ConnectionError, Hub, HubEvent, Node, TrustStore};
use eebus::ship::Ski;
use eebus::spine::{Engine, LocalDevice, LocalEntity};
use eebus::tls::ShipTls;
use eebus::usecases::limitation::{
    self, ControllableSystem, ControllableSystemActor, ControllableSystemBuilder, CsConfig,
    CsEvent, CsFeatures, Direction, EnergyGuardActor, FailsafeValue, FailsafeValues, GuardEvent,
    LimitWrite, LimitationState,
};
use eebus::usecases::{lpc, lpp};

const IMAGE: &str = "eebus-interop-controlbox:pinned";
const FAILSAFE_WATTS: f64 = 4_200.0;
const NOMINAL_MAX_WATTS: f64 = 11_000.0;
const INVERTER_NOMINAL_MAX_WATTS: f64 = 10_000.0;
const FEED_IN_FAILSAFE_WATTS: f64 = 3_000.0;

/// A container, stopped when the test ends however it ends.
struct Peer {
    id: String,
    port: u16,
    ski: Ski,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.id]).output();
    }
}

fn docker(args: &[&str]) -> Result<String, String> {
    let out = Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| format!("docker {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "docker {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Builds the peer and returns its tag: the revision the Dockerfile pins, or the one
/// `EEBUS_GO_REV` names. CI's scheduled job names upstream's `dev` head, so the pin's age
/// shows as a divergence report rather than not at all.
fn build_image() -> Result<String, String> {
    let Some(rev) = std::env::var("EEBUS_GO_REV")
        .ok()
        .filter(|rev| !rev.is_empty())
    else {
        docker(&["build", "-q", "-t", IMAGE, "tests/interop"])?;
        return Ok(IMAGE.to_owned());
    };
    let arg = format!("EEBUS_GO_REV={rev}");
    let tag = format!("eebus-interop-controlbox:{rev}");
    docker(&[
        "build",
        "-q",
        "--build-arg",
        &arg,
        "-t",
        &tag,
        "tests/interop",
    ])?;
    Ok(tag)
}

/// Builds the image and starts one side of `eebus-go`, trusting `ours`.
///
/// `role` is the binary the image carries: `controlbox` for their Energy Guard, `evse`
/// for their Controllable System.
fn start_peer(role: &str, ours: &Ski) -> Result<Peer, String> {
    let image = build_image()?;

    let ski = ours.to_string();
    let id = docker(&[
        // Deliberately not `--rm`: if the peer exits, its log is the only evidence of
        // why, and `--rm` deletes it at exactly the moment it becomes interesting. `Drop`
        // removes the container instead.
        "run",
        "-d",
        "-p",
        "127.0.0.1:0:4712",
        &image,
        role,
        "-port",
        "4712",
        "-remoteski",
        &ski,
    ])?
    .trim()
    .to_string();
    let peer_id = id.clone();

    // The port Docker chose, and the SKI the control box generated for itself. Both are
    // only knowable after it has started, which is why neither is hard-coded.
    let mapped = docker(&["port", &id, "4712/tcp"])?;
    let port: u16 = mapped
        .lines()
        .next()
        .and_then(|line| line.rsplit(':').next())
        .and_then(|p| p.trim().parse().ok())
        .ok_or_else(|| format!("cannot read the mapped port from {mapped:?}"))?;

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let logs = docker(&["logs", &peer_id]).unwrap_or_default();
        if let Some(hex) = logs
            .lines()
            .find_map(|line| line.split("Local SKI:").nth(1))
            .map(str::trim)
        {
            // The control box's own certificate is generated at start-up, so its SKI is
            // different every run. Reading it back is also this crate's SKI derivation
            // agreeing with `ship-go`'s about the same key.
            let ski: Ski = hex
                .parse()
                .map_err(|e| format!("`{hex}` is not a SKI this crate can read: {e:?}"))?;
            if listening(&peer_id) {
                return Ok(Peer {
                    id: peer_id,
                    port,
                    ski,
                });
            }
        }
        if Instant::now() > deadline {
            let _ = Command::new("docker").args(["rm", "-f", &peer_id]).output();
            return Err(format!("the peer never listened with a SKI:\n{logs}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether the peer's port 4712 (0x1268) is in LISTEN state (0A) inside its container.
///
/// The SKI is logged before `ship-go` starts its listener in a goroutine, and Docker's port
/// proxy accepts a dial in that gap only to close it, which reads as a TLS EOF.
fn listening(id: &str) -> bool {
    docker(&[
        "exec",
        id,
        "sh",
        "-c",
        "awk '$2 ~ /:1268$/ && $4 == \"0A\" { found = 1 } END { exit !found }' /proc/net/tcp /proc/net/tcp6",
    ])
    .is_ok()
}

/// Starts one side of `eebus-go` on the **host's** network, so it can reach a listener
/// outside the container.
///
/// The other direction from [`start_peer`], and the one a household device is actually in:
/// §14a has the control box dial and the household appliance listen, so the peer has to be
/// able to reach a `hemsd`-shaped process on the host rather than the other way round.
///
/// `eebus-go`'s examples find their peer over **mDNS** — `-remoteski` says which SKI to
/// trust, not where it is — and multicast does not cross Docker's bridge network. So this
/// needs `--network host`, which is Linux only in practice: on Docker Desktop the
/// container runs inside a VM whose network is not the host's, `host.docker.internal`
/// resolves to the VM's gateway, and no amount of it carries multicast. Where that is not
/// available the test skips rather than failing, and says which of the two it was.
fn start_peer_on_host_network(role: &str, ours: &Ski) -> Result<Peer, String> {
    let image = build_image()?;

    let ski = ours.to_string();
    let id = docker(&[
        "run",
        "-d",
        // The whole point: the peer sees the host's interfaces, so the host's mDNS
        // announcement reaches it and the port it dials is the host's.
        "--network",
        "host",
        &image,
        role,
        "-port",
        "4713",
        "-remoteski",
        &ski,
    ])?
    .trim()
    .to_string();
    let peer_id = id.clone();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let logs = docker(&["logs", &peer_id]).unwrap_or_default();
        if let Some(hex) = logs
            .lines()
            .find_map(|line| line.split("Local SKI:").nth(1))
            .map(str::trim)
        {
            let ski: Ski = hex
                .parse()
                .map_err(|e| format!("`{hex}` is not a SKI this crate can read: {e:?}"))?;
            return Ok(Peer {
                id: peer_id,
                // Nothing dials it: it is the one dialling.
                port: 0,
                ski,
            });
        }
        if Instant::now() > deadline {
            let _ = Command::new("docker").args(["rm", "-f", &peer_id]).output();
            return Err(format!("the peer never announced a SKI:\n{logs}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether `--network host` actually shares the host's network on this machine.
///
/// Docker accepts the flag everywhere and honours it only on a native Linux daemon;
/// elsewhere the container lands in the VM's network and the mDNS this test turns on
/// never leaves it. Asking the daemon what it is is the only reliable answer.
fn has_host_networking() -> bool {
    let out = Command::new("docker")
        .args(["info", "--format", "{{.OSType}}/{{.OperatingSystem}}"])
        .output();
    let Ok(out) = out else {
        return false;
    };
    let info = String::from_utf8_lossy(&out.stdout).to_lowercase();
    info.starts_with("linux/") && !info.contains("docker desktop")
}

/// Whether this host can see its own `_ship._tcp` announcement.
///
/// Asked only once the exchange has already failed, to say which half of it did: a browse
/// that resolves `ours` proves a multicast query left this machine and its answer came
/// back, which is what the container has to do one namespace over. Not a precondition —
/// this exchange has worked on the runner, so an announcement nothing can see is a finding
/// rather than a reason to opt out.
fn announcement_is_visible(mdns: &eebus::mdns::Mdns, ours: &Ski) -> bool {
    use eebus::mdns::BrowseEvent;

    let Ok(browse) = mdns.browse() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match browse.recv_timeout(left) {
            Some(BrowseEvent::Found(found)) if &found.ski == ours => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

/// [`Hub::next`], bounded by what is left of a test's budget.
///
/// Each loop below checks its deadline *between* events, which is no deadline at all
/// against a peer that never connects: `next()` waits on the socket, nothing arrives, and
/// the test sits there until the harness kills it with no log to read. `None` is the budget
/// running out, and the caller turns it into a failure carrying the container's own output.
async fn next_within(
    hub: &mut Hub,
    started: Instant,
    budget: Duration,
) -> Option<Result<HubEvent, ConnectionError>> {
    let left = budget.checked_sub(started.elapsed())?;
    tokio::time::timeout(left, hub.next()).await.ok()
}

/// A household device: a heat pump playing LPC on entity 1 and an inverter playing LPP on
/// entity 2, each with the four features its use case asks of a Controllable System.
fn household(name: &str) -> (Engine, Vec<ControllableSystemBuilder>) {
    let mut device = LocalDevice::new("i:46925", name, DeviceType::HeatGenerationSystem)
        .expect("a valid device address");
    let mut builders = Vec::new();
    let mut announce = Vec::new();
    for (entity, kind, direction, nominal_max) in [
        (
            1,
            EntityType::HeatPumpAppliance,
            lpc::DIRECTION,
            NOMINAL_MAX_WATTS,
        ),
        (
            2,
            EntityType::Inverter,
            lpp::DIRECTION,
            INVERTER_NOMINAL_MAX_WATTS,
        ),
    ] {
        device
            .add_entity(
                LocalEntity::new([entity], kind)
                    .with_feature(limitation::load_control_feature(1))
                    .with_feature(limitation::device_configuration_feature(2))
                    .with_feature(limitation::device_diagnosis_feature(3))
                    .with_feature(limitation::electrical_connection_feature(4))
                    .with_feature(limitation::device_diagnosis_client_feature(5)),
            )
            .expect("a fresh entity");
        let at = |feature| device.address_of(&[entity], feature);
        let features = CsFeatures {
            load_control: at(1),
            device_configuration: at(2),
            device_diagnosis: at(3),
            device_diagnosis_client: at(5),
        };
        builders.push(
            ControllableSystemActor::builder(features)
                .serving(
                    direction,
                    ControllableSystem::new(
                        CsConfig::new(FAILSAFE_WATTS, Duration::from_secs(2 * 3_600))
                            .with_nominal_max(nominal_max),
                        Duration::ZERO,
                    )
                    .unwrap(),
                )
                .with_electrical_connection(at(4)),
        );
        announce.push((entity, direction));
    }

    let mut engine = Engine::new(device);
    for (entity, direction) in announce {
        let use_case = match direction {
            Direction::Consumption => &lpc::CONTROLLABLE_SYSTEM,
            Direction::Production => &lpp::CONTROLLABLE_SYSTEM,
        };
        engine.add_use_case([entity], 1, use_case);
    }
    (engine, builders)
}

/// `eebus-go` limits this crate's heat pump and its inverter.
///
/// The whole path, against an implementation that shares no code with this one: TLS 1.2
/// with mutual authentication, the SHIP handshake, SPINE discovery, the binding and
/// subscription `eebus-go` asks for, its heartbeat, and then a
/// `loadControlLimitListData` write per use case: LPC to the heat pump, LPP to the
/// inverter. Both are applied and acknowledged, and the production limit, which `eebus-go`
/// writes as −100 W, is applied as a 100 W magnitude: the wire sign of §2.8.1 agreed on by
/// two implementations, not by one with itself.
#[tokio::test(flavor = "multi_thread")]
async fn eebus_go_limits_our_heat_pump_and_our_inverter() {
    if Command::new("docker").arg("info").output().is_err() {
        eprintln!("skipping: docker is not available");
        return;
    }

    let identity = cert::self_signed(CertParams::new("i:46925_Home-1")).expect("a certificate");
    let trust = TrustStore::new();
    let node = Node::new("i:46925_Home-1", ShipTls::new(identity), trust.clone());
    let ours = node.ski();

    let peer = start_peer("controlbox", &ours).expect("the control box started");
    println!("control box SKI {} on port {}", peer.ski, peer.port);
    trust.trust(peer.ski);

    let (engine, builders) = household("Home-1");
    let mut hub = Hub::new(node, engine);
    let mut actors: Vec<ControllableSystemActor> = builders
        .into_iter()
        .map(|builder| builder.install(hub.engine_mut(), Duration::ZERO).unwrap())
        .collect();
    hub.dial(std::net::SocketAddr::from(([127, 0, 0, 1], peer.port)));

    let mut limited: [Option<LimitWrite>; 2] = [None, None];
    let started = std::time::Instant::now();
    let budget = Duration::from_secs(60);
    while limited.iter().any(Option::is_none) {
        let Some(next) = next_within(&mut hub, started, budget).await else {
            break;
        };
        let event = match next {
            Ok(event) => event,
            Err(e) => panic!("the session ended after {:?}: {e}", started.elapsed()),
        };
        let now = hub.now();
        match event {
            HubEvent::Spine(event) => {
                for (index, actor) in actors.iter_mut().enumerate() {
                    for event in actor.handle_event(hub.engine_mut(), &event, now) {
                        if let CsEvent::LimitDecided { write, outcome, .. } = event
                            && outcome.is_accepted()
                        {
                            limited[index] = Some(write);
                        }
                    }
                }
            }
            HubEvent::Tick => {
                for actor in &mut actors {
                    actor.handle_timeout(hub.engine_mut(), now);
                }
            }
            HubEvent::Disconnected { reason, .. } => {
                let logs = docker(&["logs", &peer.id]).unwrap_or_default();
                panic!("the control box hung up: {reason:?}\n--- peer log ---\n{logs}");
            }
            HubEvent::HandshakeFailed { error, .. } => {
                let logs = docker(&["logs", &peer.id]).unwrap_or_default();
                panic!("the control box refused the connection: {error}\n--- peer log ---\n{logs}");
            }
            _ => {}
        }
        let next = hub.now() + Duration::from_millis(200);
        hub.wake_at(next);
    }

    for (actor, limit) in actors.iter().zip(limited) {
        let direction = served(actor);
        let limit = limit.unwrap_or_else(|| {
            let logs = docker(&["logs", &peer.id]).unwrap_or_default();
            panic!("no {direction} limit arrived from eebus-go within {budget:?}.\n--- peer log ---\n{logs}");
        });
        println!("eebus-go wrote {limit:?}; the {direction} side accepted it");
        assert_eq!(
            actor.system(direction).unwrap().state(),
            LimitationState::Limited,
            "{direction}: a limit was accepted but the state machine did not move"
        );
        assert!(limit.is_active, "{direction}: the limit is active");
        // `eebus-go`'s example asks for 100 W in both directions: +100 for LPC, −100 for
        // LPP. Either side reading the other's sign wrongly shows up here.
        assert_eq!(
            limit.watts(),
            100.0,
            "{direction}: the magnitude eebus-go asked for"
        );
        // The §14a record, produced against a real Energy Guard.
        assert!(
            actor.audit().records().next().is_some(),
            "{direction}: nothing was recorded for the operator"
        );
    }
}

/// A control box serving LPC and LPP: one Energy Guard, both use cases, one heartbeat.
fn control_box() -> (Engine, EnergyGuardActor) {
    let mut device = LocalDevice::new(
        "i:46925",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .expect("a valid device address");
    device
        .add_entity(
            LocalEntity::new([1], EntityType::GridGuard)
                .with_feature(limitation::client_feature(1))
                .with_feature(limitation::device_diagnosis_feature(2)),
        )
        .expect("a fresh entity");

    let client = device.address_of(&[1], 1);
    let diagnosis = device.address_of(&[1], 2);
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::ENERGY_GUARD);
    engine.add_use_case([1], 1, &lpp::ENERGY_GUARD);

    let guard = EnergyGuardActor::new(client, diagnosis, box_failsafe(), Duration::ZERO)
        .expect("valid failsafe values");
    (engine, guard)
}

/// What the box's devices fall back on while it is silent.
fn box_failsafe() -> FailsafeValues {
    FailsafeValues::new(Duration::from_secs(3 * 3_600))
        .consumption(FAILSAFE_WATTS)
        .production(FEED_IN_FAILSAFE_WATTS)
}

/// This crate's control box limits both directions of a device `eebus-go` plays, and leaves
/// it holding the box's failsafe values.
///
/// The more demanding direction: the 2026 implementation guides spend most of their pages
/// on the *controlling* side. `eebus-go`'s `evse` plays LPC and LPP on its one entity — the
/// shape in which the two use cases share one failsafe duration key ([LPP-TS-041]) — and
/// approves every write it is asked to approve.
///
/// Behind `guard.require(…)`: a heartbeat immediately before the write and only once the
/// peer has subscribed to it (§2.11), an opening write as soon as the bindings settle,
/// never a zero duration on an activated limit (§2.2), the failsafe values after the first
/// acknowledged limit (§2.11), each in its own write (§2.16), and the shared duration
/// written once, by the consumption side.
#[tokio::test(flavor = "multi_thread")]
async fn our_box_limits_both_directions_of_an_eebus_go_device() {
    if Command::new("docker").arg("info").output().is_err() {
        eprintln!("skipping: docker is not available");
        return;
    }

    let identity =
        cert::self_signed(CertParams::new("i:46925_ControlBox-1")).expect("a certificate");
    let trust = TrustStore::new();
    let node = Node::new(
        "i:46925_ControlBox-1",
        ShipTls::new(identity),
        trust.clone(),
    );
    let ours = node.ski();

    let peer = start_peer("evse", &ours).expect("the EVSE started");
    println!("EVSE SKI {} on port {}", peer.ski, peer.port);
    trust.trust(peer.ski);

    let (engine, mut guard) = control_box();
    let mut hub = Hub::new(node, engine);
    hub.dial(std::net::SocketAddr::from(([127, 0, 0, 1], peer.port)));

    let grid = [
        (Direction::Consumption, LimitWrite::active(4_200)),
        (Direction::Production, LimitWrite::active(6_000)),
    ];
    let mut reports = Vec::new();
    let started = std::time::Instant::now();
    let budget = Duration::from_secs(90);
    let mut asked = false;
    let mut peer_device = None;
    let done = |reports: &[GuardEvent]| {
        let limits = grid.iter().all(|(direction, limit)| {
            reports.iter().any(|r| {
                matches!(r, GuardEvent::LimitAccepted { direction: d, limit: l, .. }
                    if d == direction && l == limit)
            })
        });
        let failsafe = reports
            .iter()
            .filter(|r| matches!(r, GuardEvent::FailsafeAccepted { .. }))
            .count();
        limits && failsafe == 3
    };

    while !done(&reports) {
        let Some(next) = next_within(&mut hub, started, budget).await else {
            break;
        };
        let event = match next {
            Ok(event) => event,
            Err(e) => {
                let logs = docker(&["logs", &peer.id]).unwrap_or_default();
                let elapsed = started.elapsed();
                panic!("the session ended after {elapsed:?}: {e}\n--- peer log ---\n{logs}");
            }
        };
        let now = hub.now();
        match event {
            HubEvent::PeerDiscovered { device, .. } => {
                peer_device = Some(device);
            }
            HubEvent::Spine(event) => {
                reports.extend(guard.handle_event(hub.engine_mut(), &event, now));
            }
            HubEvent::Tick => {
                reports.extend(guard.handle_timeout(hub.engine_mut(), now));
            }
            HubEvent::Disconnected { reason, .. } => {
                let logs = docker(&["logs", &peer.id]).unwrap_or_default();
                panic!("the EVSE hung up: {reason:?}\n--- peer log ---\n{logs}");
            }
            HubEvent::HandshakeFailed { error, .. } => {
                let logs = docker(&["logs", &peer.id]).unwrap_or_default();
                panic!("the EVSE refused the connection: {error}\n--- peer log ---\n{logs}");
            }
            _ => {}
        }

        // What the grid requires, and the only thing this test says. The guard attaches
        // itself to each use case the peer announces; everything §2.11 requires before a
        // limit reaches the wire is its problem.
        if !asked && let Some(device) = peer_device.clone() {
            for (direction, limit) in grid {
                guard
                    .require(&device, direction, Some(limit))
                    .expect("a valid limit");
            }
            asked = true;
        }

        let next = hub.now() + Duration::from_millis(200);
        hub.wake_at(next);
    }

    assert!(
        asked,
        "the peer never announced a Controllable System, so nothing was asked of it"
    );
    if !done(&reports) {
        let logs = docker(&["logs", &peer.id]).unwrap_or_default();
        panic!(
            "eebus-go did not acknowledge everything within {budget:?}: {reports:#?}\n--- peer log ---\n{logs}"
        );
    }
    let device = peer_device.expect("discovered");
    for (direction, limit) in grid {
        assert_eq!(
            guard.applied_limit(&device, direction),
            Some(limit),
            "{direction}"
        );
        assert_eq!(
            guard.applied_failsafe(&device, direction),
            box_failsafe().get(direction),
            "{direction}: the device holds the box's failsafe values"
        );
    }
    let duration_writes = reports
        .iter()
        .filter(|r| {
            matches!(
                r,
                GuardEvent::FailsafeAccepted {
                    value: FailsafeValue::DurationMinimum(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(duration_writes, 1, "one entity, one duration: {reports:#?}");
    assert!(
        !reports.iter().any(|r| matches!(
            r,
            GuardEvent::LimitRefused { .. }
                | GuardEvent::FailsafeRefused { .. }
                | GuardEvent::PeerUnresponsive { .. }
        )),
        "nothing refused or left unanswered: {reports:#?}"
    );

    // The §14a record, produced against a real Controllable System, names each direction.
    for (direction, _) in grid {
        assert!(
            guard
                .audit()
                .records()
                .any(|r| r.direction == Some(direction) && r.outcome.is_accepted()),
            "{direction}: nothing was recorded for the operator"
        );
    }
}

/// [F4] The other direction: **this crate listens** and `eebus-go` dials in.
///
/// Both tests above have this crate dialling a container that listens, and that is the
/// wrong way round for the installation §14a actually describes: the control box goes to
/// the household appliance, and the appliance is the one holding a listener open. A test
/// suite that only ever dials has never exercised its own accept path against anything it
/// did not write — which is the blind spot this closes, and the same one a consumer has one
/// level up when both ends of its session test are the same crate.
///
/// Two things have to be true for `eebus-go` to reach a listener outside its container,
/// and neither is Docker's default:
///
/// * **mDNS has to cross the boundary.** The `eebus-go` examples take `-remoteski` and
///   then *discover* where that SKI is; there is no address to give them. Multicast does
///   not traverse Docker's bridge, so the container needs the host's own network stack.
/// * **The announcement has to exist.** `Hub::listen` opens a socket and says nothing;
///   this crate announces `_ship._tcp` through [`eebus::mdns`], and without that the peer
///   has nothing to find.
///
/// `--network host` gives the first, and is honoured only by a native Linux daemon. On
/// Docker Desktop the container is inside a VM: `host.docker.internal` reaches the VM's
/// gateway, which is enough for a TCP dial to a known address and not enough for
/// discovery. The test says which case it skipped for rather than reporting a pass.
#[cfg(feature = "mdns")]
#[tokio::test(flavor = "multi_thread")]
async fn eebus_go_dials_this_crate_listening() {
    use eebus::mdns::Mdns;
    use eebus::ship::{ShipId, ShipTxtRecord};

    if Command::new("docker").arg("info").output().is_err() {
        eprintln!("skipping: docker is not available");
        return;
    }
    if !has_host_networking() {
        eprintln!(
            "skipping: `--network host` does not share the host's network on this daemon, \
             so the container's mDNS cannot see a listener on it. Run this on a native \
             Linux Docker daemon."
        );
        return;
    }

    let ship_id = "i:46925_HeatPump-2";
    let identity = cert::self_signed(CertParams::new(ship_id)).expect("a certificate");
    let trust = TrustStore::new();
    let node = Node::new(ship_id, ShipTls::new(identity), trust.clone());
    let ours = node.ski();

    let (engine, builders) = household("HeatPump-2");
    let mut hub = Hub::new(node, engine);
    let address = hub.listen("0.0.0.0:4712").await.expect("a listener");
    let mut actors: Vec<ControllableSystemActor> = builders
        .into_iter()
        .map(|builder| builder.install(hub.engine_mut(), Duration::ZERO).unwrap())
        .collect();

    // The announcement, without which `-remoteski` has nothing to resolve.
    let mut mdns = Mdns::new().expect("mDNS is available");
    let record = ShipTxtRecord::new(ship_id.parse::<ShipId>().expect("a SHIP ID"), ours);
    // The composition the documentation recommends: the host's own addresses, kept
    // current. `--network host` puts the container in this namespace, so it sees the
    // loopback record on `lo` and the routable one on the LAN interface — `ship-go` picks
    // from what it resolves and need not pick loopback.
    mdns.announce(
        ship_id,
        &record,
        address.port(),
        eebus::mdns::Addresses::auto(),
    )
    .expect("the announcement went out");

    let peer = start_peer_on_host_network("controlbox", &ours).expect("the control box started");
    println!("control box SKI {} dialling us on {address}", peer.ski);
    trust.trust(peer.ski);

    // A tick from the first turn of the loop, so the actor's own timeouts run while we
    // wait to be found rather than only after the first event arrives.
    let first = hub.now() + Duration::from_millis(200);
    hub.wake_at(first);

    let mut limited = None;
    let started = std::time::Instant::now();
    // Longer than the dialling tests: the peer has to discover us first, and mDNS
    // announcements are not instantaneous.
    let budget = Duration::from_secs(120);
    while limited.is_none() {
        let Some(next) = next_within(&mut hub, started, budget).await else {
            break;
        };
        let event = match next {
            Ok(event) => event,
            Err(e) => panic!("the session ended after {:?}: {e}", started.elapsed()),
        };
        let now = hub.now();
        match event {
            HubEvent::Spine(event) => {
                for (index, actor) in actors.iter_mut().enumerate() {
                    for event in actor.handle_event(hub.engine_mut(), &event, now) {
                        if let CsEvent::LimitDecided { write, outcome, .. } = event
                            && outcome.is_accepted()
                        {
                            limited = Some((index, write));
                        }
                    }
                }
            }
            HubEvent::Tick => {
                for actor in &mut actors {
                    actor.handle_timeout(hub.engine_mut(), now);
                }
            }
            HubEvent::HandshakeFailed { error, .. } => {
                let logs = docker(&["logs", &peer.id]).unwrap_or_default();
                panic!("the control box was refused: {error}\n--- peer log ---\n{logs}");
            }
            _ => {}
        }
        let next = hub.now() + Duration::from_millis(200);
        hub.wake_at(next);
    }
    let limit = limited.unwrap_or_else(|| {
        // Which half failed is the first thing to know, and this side can answer for
        // itself: if our own responder cannot resolve the record we just published, the
        // container never had anything to find and the peer's log is beside the point.
        let seen = if announcement_is_visible(&mdns, &ours) {
            "could resolve"
        } else {
            "could NOT resolve"
        };
        let logs = docker(&["logs", &peer.id]).unwrap_or_default();
        panic!(
            "eebus-go never found us within {budget:?}. It discovers its peer over mDNS, \
             and this host {seen} its own announcement.\n--- peer log ---\n{logs}"
        );
    });
    let _ = mdns.withdraw();

    let (index, limit) = limit;
    let actor = &actors[index];
    let direction = served(actor);
    println!("eebus-go dialled in and wrote {limit:?} to the {direction} side");
    assert_eq!(
        actor.system(direction).unwrap().state(),
        LimitationState::Limited,
        "a limit was accepted but the state machine did not move"
    );
    assert!(limit.watts() > 0.0);
}

/// The direction one of these single-direction machines is limited in.
fn served(actor: &ControllableSystemActor) -> Direction {
    actor
        .directions()
        .next()
        .expect("a machine serves a direction")
}
