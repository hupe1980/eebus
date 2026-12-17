//! The §14a exchange over a real network connection.
//!
//! `grid_limit` runs the same protocol against a virtual clock with no socket, which is
//! how every rule in it is tested. This one runs it over loopback: TCP, TLS 1.2 with
//! mutual authentication, a WebSocket upgrade, the SHIP handshake, and then SPINE
//! datagrams carrying a limit and the acknowledgement that answers it.
//!
//! ```sh
//! cargo run --example networked --features runtime,ring
//! ```
//!
//! Both sides are a [`Hub`] driving a [`Engine`](eebus::spine::Engine) and one use-case
//! actor. The loop is the same on each: ask the hub what happened, hand it to the actor,
//! tell the hub when the actor next wants waking. Discovery, routing, keep-alives and
//! the double-connection rule are the hub's business and do not appear here.
//!
//! Two nodes are created with fresh certificates and told to trust each other, which is
//! what an installer scanning two QR codes amounts to. Everything after that is what the
//! devices would do on a real network.

use core::time::Duration;

use eebus::cert::{self, CertParams};
use eebus::model::{DeviceType, EntityType};
use eebus::runtime::{Hub, HubEvent, Node, TrustStore};
use eebus::spine::{Engine, LocalDevice, LocalEntity};
use eebus::tls::ShipTls;
use eebus::usecases::limitation::{
    self, ControllableSystem, ControllableSystemActor, ControllableSystemBuilder, CsConfig,
    CsEvent, CsFeatures, EnergyGuardActor, FailsafeValues, GuardEvent, LimitWrite,
};
use eebus::usecases::lpc;

const FAILSAFE_WATTS: f64 = 4_200.0;
const REQUIRED_WATTS: f64 = 3_000.0;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // ---- Commissioning: two identities, and a user approving each ------------
    let control_box_trust = TrustStore::new();
    let heat_pump_trust = TrustStore::new();

    let control_box = Node::new(
        "i:46925_u:ControlBox-1",
        ShipTls::new(cert::self_signed(CertParams::new(
            "i:46925_u:ControlBox-1",
        ))?),
        control_box_trust.clone(),
    );
    let heat_pump = Node::new(
        "i:46925_u:HeatPump-1",
        ShipTls::new(cert::self_signed(CertParams::new("i:46925_u:HeatPump-1"))?),
        heat_pump_trust.clone(),
    );

    println!("control box  {}", control_box.ski().to_display_string());
    println!("heat pump    {}", heat_pump.ski().to_display_string());
    println!("             — the numbers an installer reads off each label\n");

    control_box_trust.trust(heat_pump.ski());
    heat_pump_trust.trust(control_box.ski());

    // ---- The heat pump: listens, applies limits, and answers for them --------
    let (engine, actor) = build_heat_pump();
    let mut pump_hub = Hub::new(heat_pump, engine);
    let address = pump_hub.listen("127.0.0.1:0").await?;
    println!("heat pump listening on {address}\n");
    let now = pump_hub.now();
    let mut actor = actor.install(pump_hub.engine_mut(), now);

    let appliance = tokio::spawn(async move {
        let mut hub = pump_hub;
        loop {
            let now = hub.now();
            let event = match hub.next().await {
                Ok(event) => event,
                Err(_) => break,
            };
            match event {
                HubEvent::Connected { ski, .. } => {
                    println!("[pump] {ski} completed the handshake");
                }
                HubEvent::Spine(event) => {
                    if let Some(CsEvent::LimitDecided { write, outcome, .. }) =
                        actor.handle_event(hub.engine_mut(), &event, now)
                    {
                        println!(
                            "[pump] a {:.0} W limit was {}; now {:?} at {:?}",
                            write.watts(),
                            if outcome.is_accepted() {
                                "accepted"
                            } else {
                                "refused"
                            },
                            actor.system().state(),
                            actor.system().effective_limit(),
                        );
                    }
                }
                HubEvent::Tick => {
                    actor.handle_timeout(hub.engine_mut(), now);
                }
                HubEvent::Disconnected { .. } => break,
                _ => {}
            }
            let next = actor.poll_timeout();
            hub.wake_at(next);
        }
        println!("[pump] the connection ended");
    });

    // ---- The control box: dials, discovers, binds, and sends a limit -----------
    let (engine, client, diagnosis) = build_control_box();
    // What the heat pump falls back to if this box goes silent: the § 14a minimum for at
    // least two hours. The guard writes it after the first acknowledged limit (§2.11).
    let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600)).consumption(4_200);
    let mut guard = EnergyGuardActor::new(client, diagnosis, failsafe, Duration::ZERO)?;
    let mut hub = Hub::new(control_box, engine);

    // The dial runs in the background; `Connected` arrives as an event.
    hub.dial(address);

    // The grid needs 3 kW. Everything from here — the heartbeat that has to precede the
    // limit, the binding it needs first — belongs to the actor.
    let mut required = Some(LimitWrite::active(REQUIRED_WATTS));

    for _ in 0..64 {
        let now = hub.now();
        // A deadline goes to `wake_at`, which the hub folds into its own and answers with a
        // `Tick`, so the loop cannot hang. (`timeout(.., hub.next())` would do as well:
        // `next` is cancel-safe.)
        hub.wake_at(now + Duration::from_secs(5));
        let event = hub.next().await?;
        let mut reports = Vec::new();

        match event {
            HubEvent::Connected { ski, .. } => println!("[box]  connected to {ski}\n"),
            HubEvent::HandshakeFailed { error, .. } => {
                return Err(format!("the dial failed: {error}").into());
            }
            HubEvent::PeerDiscovered { device, .. } => {
                let remote = hub.engine().peer(&device).expect("the peer we just heard");
                assert!(
                    limitation::locate(remote, lpc::DIRECTION).is_some(),
                    "it plays the Controllable System"
                );
                println!(
                    "[box]  discovered {} playing the Controllable System",
                    device.as_str()
                );
                // The guard has already attached itself: §2.11's opening write goes out
                // as soon as the bindings settle, and waiting to be told would leave a
                // conformant appliance in `init`.
                if let Some(limit) = required.take() {
                    guard
                        .require(&device, lpc::DIRECTION, Some(limit))
                        .expect("a valid limit");
                }
            }
            HubEvent::Spine(event) => {
                reports.extend(guard.handle_event(hub.engine_mut(), &event, now));
            }
            HubEvent::Tick => reports = guard.handle_timeout(hub.engine_mut(), now),
            HubEvent::Disconnected { .. } => break,
            _ => {}
        }

        let mut done = false;
        for report in reports {
            match report {
                GuardEvent::Ready { .. } => println!("[box]  writable consumption limit ready"),
                GuardEvent::ConstraintsLearned { nominal_max, .. } => println!(
                    "[box]  it can draw at most {:.0} W — scenario 4",
                    nominal_max.watts()
                ),
                GuardEvent::LimitAccepted { limit, request, .. } => {
                    println!(
                        "[box]  {:.0} W accepted, answering msgCounter {} — the §14a evidence",
                        limit.watts(),
                        request.get()
                    );
                    done = true;
                }
                GuardEvent::LimitRefused { limit, error, .. } => {
                    println!("[box]  {:.0} W refused: {error}", limit.watts());
                    done = true;
                }
                GuardEvent::PeerHeartbeatLost { .. } => {}
                GuardEvent::LimitUnavailable { reason, .. } => {
                    println!("[box]  cannot commission the consumption limit: {reason}");
                    done = true;
                }
                GuardEvent::PeerUnresponsive { outstanding, .. } => {
                    println!("[box]  the pump stopped answering ({outstanding:?})");
                }
                // The crate keeps adding events; a consumer that does not need them says so.
                _ => {}
            }
        }
        if done {
            break;
        }
        hub.wake_at(guard.poll_timeout());
    }

    hub.shutdown(eebus::ship::ConnectionCloseReason::Unspecific)
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), appliance).await;
    println!("\ndone — the whole stack, over a socket");
    Ok(())
}

/// The control box: an Energy Guard on a `GridGuard` entity.
fn build_control_box() -> (
    Engine,
    eebus::model::FeatureAddress,
    eebus::model::FeatureAddress,
) {
    let mut device = LocalDevice::new(
        "i:46925",
        "ControlBox-1",
        DeviceType::ElectricitySupplySystem,
    )
    .expect("a valid address");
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
    (engine, client, diagnosis)
}

/// The heat pump: a Controllable System with the features LPC asks of it.
fn build_heat_pump() -> (Engine, ControllableSystemBuilder) {
    let mut device = LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem)
        .expect("a valid address");
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance)
                .with_feature(limitation::load_control_feature(1))
                .with_feature(limitation::device_configuration_feature(2))
                .with_feature(limitation::device_diagnosis_feature(3))
                .with_feature(limitation::device_diagnosis_client_feature(5))
                .with_feature(limitation::electrical_connection_feature(4)),
        )
        .expect("a fresh entity");

    let load_control = device.address_of(&[1], 1);
    let configuration = device.address_of(&[1], 2);
    let diagnosis = device.address_of(&[1], 3);
    let diagnosis_client = device.address_of(&[1], 5);
    let electrical = device.address_of(&[1], 4);

    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);

    let actor = ControllableSystemActor::builder(
        ControllableSystem::new(
            CsConfig::new(FAILSAFE_WATTS, Duration::from_secs(2 * 3_600))
                .with_nominal_max(11_000.0),
            Duration::ZERO,
        ),
        lpc::DIRECTION,
        CsFeatures {
            load_control,
            device_configuration: configuration,
            device_diagnosis: diagnosis,
            device_diagnosis_client: diagnosis_client,
        },
    )
    .with_electrical_connection(electrical);
    (engine, actor)
}
