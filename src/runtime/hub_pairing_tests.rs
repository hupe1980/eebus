//! The SHIP Pairing Service between two hubs: real sockets and handshakes, and mDNS carried
//! by hand, so that a test decides who hears what and when.

use super::*;
use crate::cert::{self, CertParams};
use crate::mdns::{Mdns, PairingEvent};
use crate::model::DeviceType;
use crate::ship::pairing::{PairingSecret, PairingTarget, Receiver, SETTLED_AFTER};
use crate::ship::{Fingerprint, ShipId, ShipTxtRecord};

use super::super::TrustStore;

const SECRET: &str = "7A37DCF81BDB50F8E92CFA4160CCB3DE";
const MINUTE: Duration = Duration::from_secs(60);
/// Longer than any exchange on loopback, shorter than a SHIP hello.
const SOON: Duration = Duration::from_secs(5);
/// Long enough for a connection that is going to be let in to be let in.
const A_WHILE: Duration = Duration::from_millis(400);

/// A hub that listens on loopback.
struct Party {
    hub: Hub,
    address: SocketAddr,
}

impl Party {
    async fn new(product: &str) -> Self {
        let ship_id = ShipId::new("46925", product);
        let identity = cert::self_signed(CertParams::new(ship_id.as_str())).unwrap();
        let tls = crate::tls::ShipTls::new(identity);
        let node = Node::new(ship_id.as_str(), tls, TrustStore::new());
        let device =
            crate::spine::LocalDevice::new("i:46925", product, DeviceType::HeatGenerationSystem);
        let mut hub = Hub::new(node, Engine::new(device.unwrap()));
        let address = hub.listen("127.0.0.1:0").await.unwrap();
        // Two hours of uptime, so that a test can move events into the past.
        hub.clock = hub.clock.checked_sub(120 * MINUTE).unwrap();
        Self { hub, address }
    }

    /// `devA`: takes requests signed with [`SECRET`].
    async fn appliance(product: &str) -> Self {
        let mut party = Self::new(product).await;
        party.hub.accept_pairing_requests(Receiver::new(
            party.hub.ship_id(),
            party.hub.fingerprint(),
            secret(),
        ));
        party
    }

    fn ski(&self) -> Ski {
        self.hub.node().ski()
    }

    fn trust(&self) -> TrustStore {
        self.hub.node().trust_store().clone()
    }

    fn target(&self) -> PairingTarget {
        PairingTarget::new(
            self.hub.ship_id().parse().unwrap(),
            self.hub.fingerprint(),
            secret(),
        )
    }

    /// Hears the `_ship._tcp` announcement of `other`.
    fn finds(&self, other: &Party) {
        let ski = other.ski();
        let found = crate::mdns::Discovered {
            ski,
            record: ShipTxtRecord::new(other.hub.ship_id().parse().unwrap(), ski),
            addresses: alloc::vec![other.address],
            host: "x.local".into(),
            instance: other.hub.ship_id().into(),
        };
        self.hub
            .inbox_tx
            .send(Inbound::Found(Box::new(found)))
            .unwrap();
    }

    /// Hears every pairing request `other` has on the air.
    fn hears(&self, other: &Party) {
        for event in requests(&other.hub) {
            self.hub.inbox_tx.send(Inbound::Pairing(event)).unwrap();
        }
    }

    fn is_connected_to(&self, other: &Party) -> bool {
        self.hub.links.iter().any(|link| link.ski == other.ski())
    }

    /// Makes the last exchange with the paired unit this much older.
    fn silent_for(&mut self, span: Duration) {
        self.hub.pairing.as_mut().unwrap().last_exchange = Some(self.hub.now() - span);
    }

    /// Lets time pass for the requests on the air, not for the sockets.
    fn age_requests(&mut self, span: Duration) {
        self.hub.clock = self.hub.clock.checked_sub(span).unwrap();
        let now = self.hub.now();
        for link in &mut self.hub.links {
            link.last_seen = now;
        }
    }
}

fn secret() -> PairingSecret {
    PairingSecret::from_hex(SECRET).unwrap()
}

/// The requests a hub has on the air, as the network carries them.
fn requests(hub: &Hub) -> Vec<PairingEvent> {
    hub.requests
        .iter()
        .map(|request| PairingEvent::Announced {
            instance: request._announced.instance(),
            pairs: request.requester.announcement().to_pairs(),
        })
        .collect()
}

fn instances(hub: &Hub) -> Vec<String> {
    let instance = |request: &Request| request._announced.instance();
    hub.requests.iter().map(instance).collect()
}

/// A responder, on a machine that has one.
fn responder() -> Option<Mdns> {
    let mdns = Mdns::new().ok();
    if mdns.is_none() {
        eprintln!("no mDNS on this machine; skipping");
    }
    mdns
}

/// Runs the hubs until `done` holds or `limit` is over, and returns what each reported.
async fn run<const N: usize>(
    mut parties: [&mut Party; N],
    limit: Duration,
    done: impl Fn(&[&mut Party; N]) -> bool,
) -> [Vec<HubEvent>; N] {
    let mut seen = [const { Vec::new() }; N];
    let end = Instant::now() + limit;
    while !done(&parties) && Instant::now() < end {
        for (party, seen) in parties.iter_mut().zip(&mut seen) {
            let slice = Duration::from_millis(5);
            while let Ok(event) = tokio::time::timeout(slice, party.hub.next()).await {
                seen.push(event.unwrap());
            }
        }
    }
    seen
}

async fn connected(unit: &mut Party, appliance: &mut Party) -> bool {
    run([&mut *unit, &mut *appliance], SOON, |[unit, appliance]| {
        unit.is_connected_to(appliance) && appliance.is_connected_to(unit)
    })
    .await;
    unit.is_connected_to(appliance)
}

/// A control unit and an appliance that have completed the pairing.
async fn paired(mdns: &mut Mdns) -> (Party, Party) {
    let (mut unit, mut appliance) = (
        Party::new("Unit-1").await,
        Party::appliance("HeatPump-1").await,
    );
    unit.finds(&appliance);
    unit.hub.request_pairing(mdns, appliance.target()).unwrap();
    appliance.hears(&unit);
    assert!(connected(&mut unit, &mut appliance).await);
    (unit, appliance)
}

/// `TC_SPS_DISC_001`, `TC_SPS_PROC_007`, `TC_SPS_TXT_001`, `TC_SPS_TXT_008`,
/// `TC_SPS_PARA_002`: configuring the request trusts and dials the device, then announces a
/// complete `addCu` record that names both ends and says nothing of the secret.
///
/// 030-complete-the-engine/SR-023.
#[tokio::test]
async fn a_request_follows_trust_and_a_connection_attempt() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let appliance = Party::appliance("HeatPump-1").await;
    unit.finds(&appliance);
    run([&mut unit], A_WHILE, |[unit]| {
        !unit.hub.sightings.is_empty()
    })
    .await;

    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    assert_eq!(unit.hub.in_flight_dialed, 1, "dialled before it was asked");
    assert!(
        unit.trust()
            .is_certificate_trusted(&appliance.hub.fingerprint())
    );

    let [PairingEvent::Announced { instance, pairs }] = &requests(&unit.hub)[..] else {
        panic!("one request");
    };
    assert!(instance.ends_with("#1"), "{instance}");
    assert_eq!(pairs[0], ("txtvers".into(), "1".into()));
    assert_eq!(pairs.len(), 11);
    let value = |key| crate::ship::pairing::value_of(pairs, key).unwrap();
    assert_eq!(value("type"), "addCu");
    assert_eq!(value("forId"), appliance.hub.ship_id());
    assert_eq!(value("forPar"), appliance.hub.fingerprint().to_hex());
    assert_eq!(value("trustId"), unit.hub.ship_id());
    assert_eq!(value("trustPar"), unit.hub.fingerprint().to_hex());
    let on_the_air = alloc::format!("{pairs:?}").to_uppercase();
    assert!(!on_the_air.contains(SECRET));
    assert!(!alloc::format!("{:?}", unit.hub).contains(SECRET));

    let mut receiver = Receiver::new(
        appliance.hub.ship_id(),
        appliance.hub.fingerprint(),
        secret(),
    );
    assert!(receiver.evaluate(pairs).is_ok(), "and the digest is right");
}

/// `TC_SPS_DISC_002`: a device that is not there yet is asked all the same, and connects once
/// it is.
#[tokio::test]
async fn a_request_waits_for_a_device_that_is_not_there_yet() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let mut appliance = Party::appliance("HeatPump-1").await;
    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    assert_eq!(unit.hub.in_flight_dialed, 0, "nobody to dial");
    assert_eq!(unit.hub.requests.len(), 1);

    unit.finds(&appliance);
    appliance.hears(&unit);
    assert!(connected(&mut unit, &mut appliance).await);
    assert!(unit.trust().is_trusted(&appliance.ski()));
}

/// `TC_SPS_PROC_008`: the device may dial first. It is let in on its certificate, with nobody
/// asked.
#[tokio::test]
async fn a_requested_device_that_dials_in_is_let_in() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let mut appliance = Party::appliance("HeatPump-1").await;
    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    appliance.trust().trust(unit.ski());
    appliance.finds(&unit);

    let [seen, _] = run([&mut unit, &mut appliance], SOON, |[unit, appliance]| {
        unit.is_connected_to(appliance)
    })
    .await;
    assert!(unit.is_connected_to(&appliance));
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, HubEvent::TrustRequested { .. }))
    );
}

/// `TC_SPS_DISC_004`, `TC_SPS_DISC_005`: the request stays up until **one** connection has
/// held for fifteen minutes, and is then withdrawn and reported.
#[tokio::test]
async fn a_request_is_withdrawn_after_fifteen_uninterrupted_minutes() {
    let Some(mut mdns) = responder() else { return };
    let (mut unit, mut appliance) = paired(&mut mdns).await;

    unit.age_requests(SETTLED_AFTER - 2 * MINUTE);
    unit.hub
        .close(&appliance.ski(), ConnectionCloseReason::Unspecific);
    run([&mut unit, &mut appliance], SOON, |[unit, appliance]| {
        !appliance.is_connected_to(unit)
    })
    .await;
    assert!(connected(&mut unit, &mut appliance).await);

    // Two connections of thirteen minutes are not one of fifteen.
    unit.age_requests(SETTLED_AFTER - 2 * MINUTE);
    run([&mut unit, &mut appliance], A_WHILE, |_| false).await;
    assert_eq!(unit.hub.requests.len(), 1);

    unit.age_requests(4 * MINUTE);
    let [seen, _] = run([&mut unit, &mut appliance], SOON, |[unit, _]| {
        unit.hub.requests.is_empty()
    })
    .await;
    let id = appliance.hub.ship_id();
    assert!(
        seen.iter()
            .any(|e| matches!(e, HubEvent::PairingSettled { ship_id } if ship_id == id))
    );
    assert!(unit.is_connected_to(&appliance), "the pairing stays");
}

/// `TC_SPS_DISC_006`, `TC_SPS_DISC_007`, 030-complete-the-engine/SR-021: withdrawing trust
/// takes the request off the air in the same call, and the device does not get back in.
#[tokio::test]
async fn revoking_trust_withdraws_the_request_and_the_connection() {
    let Some(mut mdns) = responder() else { return };
    let (mut unit, mut appliance) = paired(&mut mdns).await;
    let id: String = appliance.hub.ship_id().into();

    assert!(unit.hub.cancel_pairing(&id));
    assert!(unit.hub.requests.is_empty());
    assert!(!unit.is_connected_to(&appliance));
    assert!(!unit.trust().is_trusted(&appliance.ski()));
    assert!(!unit.hub.cancel_pairing(&id), "nothing left to withdraw");

    // It still trusts the unit, finds it, and tries.
    appliance.finds(&unit);
    run([&mut unit, &mut appliance], A_WHILE, |_| false).await;
    assert!(!unit.is_connected_to(&appliance));
}

/// 030-complete-the-engine/SR-021: a user interface that revokes in the trust store reaches
/// the request as well, whatever the hub is waiting for.
#[tokio::test]
async fn revoking_trust_in_the_store_withdraws_the_request() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let appliance = Party::appliance("HeatPump-1").await;
    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    let store = unit.trust();
    let id: String = appliance.hub.ship_id().into();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        store.forget_ship_id(&id);
    });
    // One wait, which nothing but the store can end.
    let _ = tokio::time::timeout(A_WHILE, unit.hub.next()).await;
    assert!(unit.hub.requests.is_empty());
}

/// `TC_SPS_DISC_009`, `TC_SPS_PARA_003`, `TC_SPS_PARA_005`, 030-complete-the-engine/SR-022: a
/// request is corrected by a new one, with a new name and a new nonce, and never two at a
/// time.
#[tokio::test]
async fn a_corrected_request_replaces_the_wrong_one() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let mut appliance = Party::appliance("HeatPump-1").await;
    let id: ShipId = appliance.hub.ship_id().parse().unwrap();
    let mut names = Vec::new();
    let mut nonces = Vec::new();
    for attempt in 0..5u8 {
        let target = if attempt < 4 {
            let wrong = PairingSecret::new([attempt; 16]);
            PairingTarget::new(id.clone(), appliance.hub.fingerprint(), wrong)
        } else {
            appliance.target()
        };
        unit.hub.request_pairing(&mut mdns, target).unwrap();
        assert_eq!(unit.hub.requests.len(), 1, "never two for one device");
        names.extend(instances(&unit.hub));
        nonces.push(
            unit.hub.requests[0]
                .requester
                .announcement()
                .request
                .trust_nonce
                .to_string(),
        );

        appliance.hears(&unit);
        let [seen] = run([&mut appliance], SOON, |[appliance]| {
            appliance.hub.inbox.is_empty()
        })
        .await;
        let refused = matches!(&seen[..], [HubEvent::PairingRefused { .. }]);
        let accepted = matches!(&seen[..], [HubEvent::Paired { .. }]);
        assert_eq!((refused, accepted), (attempt < 4, attempt == 4), "{seen:?}");
    }
    names.dedup();
    assert_eq!(names.len(), 5, "{names:?}");
    nonces.sort();
    nonces.dedup();
    assert_eq!(nonces.len(), 5);
}

/// `TC_SPS_PROC_005`: requests for two devices are up side by side, under two names.
#[tokio::test]
async fn two_devices_are_asked_at_once() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let pump = Party::appliance("HeatPump-1").await;
    let charger = Party::appliance("Wallbox-1").await;
    unit.hub.request_pairing(&mut mdns, pump.target()).unwrap();
    unit.hub
        .request_pairing(&mut mdns, charger.target())
        .unwrap();
    let names = instances(&unit.hub);
    assert!(names[0].ends_with("#1") && names[1].ends_with("#2"));
    let ids: Vec<&str> = unit
        .hub
        .requests
        .iter()
        .map(|r| r.ship_id.as_str())
        .collect();
    assert_eq!(ids, [pump.hub.ship_id(), charger.hub.ship_id()]);
}

/// `TC_SPS_FP_001`, 030-complete-the-engine/SR-020: the SHIP ID finds the device and only its
/// certificate admits it.
#[tokio::test]
async fn a_device_with_another_certificate_is_not_let_in() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let mut appliance = Party::appliance("HeatPump-1").await;
    let id = appliance.hub.ship_id().parse().unwrap();
    let elsewhere = Fingerprint::from_bytes([7; 32]);
    unit.hub
        .request_pairing(&mut mdns, PairingTarget::new(id, elsewhere, secret()))
        .unwrap();
    appliance.trust().trust(unit.ski());
    unit.finds(&appliance);
    appliance.finds(&unit);
    run([&mut unit, &mut appliance], 2 * A_WHILE, |_| false).await;
    assert!(!unit.is_connected_to(&appliance));
    assert!(!appliance.is_connected_to(&unit));
    assert!(!unit.trust().is_trusted(&appliance.ski()));
}

/// Who answers for an expected device with another certificate is turned away before SHIP
/// starts, and nobody is asked to trust it.
#[tokio::test]
async fn an_impostor_is_never_offered_for_approval() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let mut impostor = Party::new("HeatPump-1").await;
    let id = impostor.hub.ship_id().parse().unwrap();
    let genuine = Fingerprint::from_bytes([7; 32]);
    unit.finds(&impostor);
    unit.hub
        .request_pairing(&mut mdns, PairingTarget::new(id, genuine, secret()))
        .unwrap();
    let [seen, _] = run([&mut unit, &mut impostor], A_WHILE, |_| false).await;
    let refused = |event: &HubEvent| {
        matches!(event, HubEvent::HandshakeFailed { error, .. }
            if matches!(**error, ConnectionError::UnexpectedCertificate { .. }))
    };
    assert!(seen.iter().any(refused), "{seen:?}");
    let asked = |event: &HubEvent| matches!(event, HubEvent::TrustRequested { .. });
    assert!(!seen.iter().any(asked), "{seen:?}");
}

/// The installer is standing in front of the device: a new request dials it at once, also
/// after the device removed this node, and after an earlier request was cancelled.
#[tokio::test]
async fn a_new_request_dials_whatever_came_before() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let appliance = Party::appliance("HeatPump-1").await;
    let id: String = appliance.hub.ship_id().into();
    unit.trust()
        .remember(super::super::TrustedPeer::new(appliance.ski()).with_ship_id(id.as_str()));
    unit.finds(&appliance);
    run([&mut unit], SOON, |[unit]| !unit.hub.known.is_empty()).await;
    unit.hub.known[0].next_attempt = None;
    unit.hub.known[0].dialing = None;
    let before = unit.hub.in_flight_dialed;
    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    assert_eq!(unit.hub.in_flight_dialed, before + 1);

    assert!(unit.hub.cancel_pairing(&id));
    run([&mut unit], A_WHILE, |_| false).await;
    assert_eq!(unit.hub.remembered().count(), 0);
    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    assert_eq!(unit.hub.remembered().collect::<Vec<_>>(), [appliance.ski()]);
}

/// Anybody may announce a SHIP ID, so what is dialled on the strength of one is bounded, and
/// dropped once the certificate has turned up.
#[tokio::test]
async fn impostors_of_an_expected_device_are_bounded_and_dropped() {
    let mut unit = Party::new("Unit-1").await;
    let id = ShipId::new("46925", "HeatPump-1");
    let fingerprint = Fingerprint::from_bytes([7; 32]);
    unit.trust().trust_certificate(id.as_str(), fingerprint);
    for n in 1..=32 {
        let ski = Ski::from_bytes([n; 20]);
        unit.hub.remember_discovered(&crate::mdns::Discovered {
            ski,
            record: ShipTxtRecord::new(id.clone(), ski),
            addresses: alloc::vec!["127.0.0.1:9".parse().unwrap()],
            host: "x.local".into(),
            instance: alloc::format!("x{n}"),
        });
    }
    assert_eq!(unit.hub.known.len(), MAX_UNPROVED);

    let genuine = Ski::from_bytes([3; 20]);
    assert!(unit.trust().admit(genuine, &fingerprint).is_some());
    unit.hub.settle_unproved();
    let known: Vec<Ski> = unit.hub.remembered().collect();
    assert_eq!(known, [genuine]);
}

/// `TC_SPS_TRUST_001`: once a request is accepted either end may open the connection. In the
/// first run the control unit does not, and the appliance finds it by its SHIP ID.
#[tokio::test]
async fn an_accepted_unit_is_dialled_or_dials() {
    let Some(mut mdns) = responder() else { return };
    for unit_dials in [false, true] {
        let mut unit = Party::new("Unit-1").await;
        let mut appliance = Party::appliance("HeatPump-1").await;
        unit.hub
            .request_pairing(&mut mdns, appliance.target())
            .unwrap();
        if unit_dials {
            unit.finds(&appliance);
        } else {
            appliance.finds(&unit);
        }
        appliance.hears(&unit);
        assert!(
            connected(&mut unit, &mut appliance).await,
            "unit dials: {unit_dials}"
        );
        let paired = appliance.trust().unit().unwrap();
        assert_eq!(paired.ski, Some(unit.ski()));
    }
}

/// `TC_SPS_FP_002`: a unit that presents another certificate than the one its request named is
/// not let in.
#[tokio::test]
async fn a_unit_with_another_certificate_is_not_let_in() {
    let mut unit = Party::new("Unit-1").await;
    let mut appliance = Party::appliance("HeatPump-1").await;
    let request = appliance
        .target()
        .request(
            unit.hub.ship_id(),
            Fingerprint::from_bytes([7; 32]),
            crate::ship::pairing::Nonce::from_bytes([1; 16]),
        )
        .unwrap();
    appliance.hub.evaluate_pairing(PairingEvent::Announced {
        instance: "x#1".into(),
        pairs: request.to_pairs(),
    });
    assert!(appliance.trust().unit().is_some());
    unit.trust().trust(appliance.ski());
    unit.finds(&appliance);
    appliance.finds(&unit);
    run([&mut unit, &mut appliance], 2 * A_WHILE, |_| false).await;
    assert!(!appliance.is_connected_to(&unit));
}

/// `TC_SPS_PROC_001`, `TC_SPS_PROC_002`, `TC_SPS_PROC_003`, `TC_SPS_TRUST_002`: a second unit
/// waits while the first is reachable and for fifteen minutes after. Then it takes over, and
/// the first is locked out.
#[tokio::test]
async fn a_second_unit_replaces_the_first_only_after_fifteen_silent_minutes() {
    let Some(mut mdns) = responder() else { return };
    let (mut first, mut appliance) = paired(&mut mdns).await;
    appliance.finds(&first);
    let mut second = Party::new("Unit-2").await;
    second.finds(&appliance);
    second
        .hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    appliance.hears(&second);
    run([&mut first, &mut second, &mut appliance], A_WHILE, |_| {
        false
    })
    .await;
    assert!(appliance.is_connected_to(&first));
    assert!(!appliance.is_connected_to(&second));

    // The first goes away. Thirteen minutes are too few.
    let first_ski = first.ski();
    drop(first);
    run([&mut appliance], SOON, |[appliance]| {
        appliance.hub.links.is_empty()
    })
    .await;
    appliance.silent_for(13 * MINUTE);
    run([&mut second, &mut appliance], A_WHILE, |_| false).await;
    assert!(!appliance.is_connected_to(&second));

    appliance.silent_for(15 * MINUTE);
    assert!(connected(&mut second, &mut appliance).await);
    assert!(!appliance.trust().is_trusted(&first_ski));
    assert!(
        appliance.hub.remembered().all(|ski| ski != first_ski),
        "and is not dialled any more"
    );
    assert_eq!(appliance.trust().unit().unwrap().ski, Some(second.ski()));
}

/// `TC_SPS_PROC_009`: the first unit is back before a second is accepted, and the gate shuts.
#[tokio::test]
async fn a_unit_that_returns_in_time_is_kept() {
    let Some(mut mdns) = responder() else { return };
    let (mut first, mut appliance) = paired(&mut mdns).await;
    first
        .hub
        .close(&appliance.ski(), ConnectionCloseReason::Unspecific);
    run([&mut first, &mut appliance], SOON, |[_, appliance]| {
        appliance.hub.links.is_empty()
    })
    .await;
    appliance.silent_for(18 * MINUTE);
    assert!(connected(&mut first, &mut appliance).await);

    let mut second = Party::new("Unit-2").await;
    second.finds(&appliance);
    second
        .hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    appliance.hears(&second);
    run([&mut first, &mut second, &mut appliance], A_WHILE, |_| {
        false
    })
    .await;
    assert!(appliance.is_connected_to(&first));
    assert!(!appliance.is_connected_to(&second));
}

/// `TC_SPS_PROC_004`: a request with a wrong secret is refused, and the corrected one after it
/// is honoured.
#[tokio::test]
async fn a_corrected_request_is_honoured_after_a_refused_one() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let mut appliance = Party::appliance("HeatPump-1").await;
    let id = appliance.hub.ship_id().parse().unwrap();
    let wrong = PairingTarget::new(id, appliance.hub.fingerprint(), PairingSecret::new([1; 16]));
    unit.finds(&appliance);
    unit.hub.request_pairing(&mut mdns, wrong).unwrap();
    appliance.hears(&unit);
    run([&mut unit, &mut appliance], A_WHILE, |_| false).await;
    assert!(!appliance.is_connected_to(&unit));

    let withdrawn = instances(&unit.hub).remove(0);
    unit.hub
        .request_pairing(&mut mdns, appliance.target())
        .unwrap();
    appliance.hub.evaluate_pairing(PairingEvent::Withdrawn {
        instance: withdrawn,
    });
    appliance.hears(&unit);
    assert!(connected(&mut unit, &mut appliance).await);
}

/// `TC_SPS_PROC_006`: of two units that ask at the same moment, one is accepted.
#[tokio::test]
async fn one_of_two_simultaneous_requests_is_accepted() {
    let Some(mut mdns) = responder() else { return };
    let mut appliance = Party::appliance("HeatPump-1").await;
    let mut first = Party::new("Unit-1").await;
    let mut second = Party::new("Unit-2").await;
    for unit in [&mut first, &mut second] {
        unit.finds(&appliance);
        unit.hub
            .request_pairing(&mut mdns, appliance.target())
            .unwrap();
        appliance.hears(unit);
    }
    run(
        [&mut first, &mut second, &mut appliance],
        2 * A_WHILE,
        |_| false,
    )
    .await;
    assert!(appliance.is_connected_to(&first));
    assert!(!appliance.is_connected_to(&second));
}

/// `TC_SPS_PARA_001`, `TC_SPS_PARA_004`: an appliance announces no request of its own, and an
/// accepted one gives it nothing to dial: the event carries neither host nor port.
#[tokio::test]
async fn an_appliance_only_listens() {
    let mut appliance = Party::appliance("HeatPump-1").await;
    let pairs = appliance
        .target()
        .request(
            "i:46925_u:Unit-1",
            Fingerprint::from_bytes([7; 32]),
            crate::ship::pairing::Nonce::from_bytes([1; 16]),
        )
        .unwrap()
        .to_pairs();
    let event = PairingEvent::Announced {
        instance: "Unit-1#1".into(),
        pairs,
    };
    appliance
        .hub
        .inbox_tx
        .send(Inbound::Pairing(event))
        .unwrap();
    let [seen] = run([&mut appliance], A_WHILE, |_| false).await;
    assert!(matches!(&seen[..], [HubEvent::Paired { .. }]));
    assert!(appliance.hub.requests.is_empty());
    assert_eq!(appliance.hub.in_flight_dialed, 0);
    assert_eq!(appliance.hub.remembered().count(), 0);
}

/// A node that scans its own code is told so.
#[tokio::test]
async fn a_node_does_not_ask_itself() {
    let Some(mut mdns) = responder() else { return };
    let mut unit = Party::new("Unit-1").await;
    let target = unit.target();
    assert!(matches!(
        unit.hub.request_pairing(&mut mdns, target),
        Err(RequestPairingError::OwnCode)
    ));
    assert!(unit.trust().is_empty() && unit.hub.requests.is_empty());
}
