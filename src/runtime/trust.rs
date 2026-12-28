//! Whom a node trusts, and at what level.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::sync::Mutex;

use tokio::sync::watch;

use crate::ship::{
    COMMISSIONING_TRUST, Fingerprint, KeyMaterialState, KeyUpdate, PeerKeys, Ski, TrustLevel,
};

/// One remembered peer.
///
/// One record is one device. The SKIs in [`keys`](Self::keys) are what the trust decision is
/// made on, and a certificate renewal adds to them rather than making a second record, so
/// whatever the device was trusted with — its level, its name, a revocation — covers every
/// key it uses. The rest is what SHIP §12.2.2.1 calls optional storage, and is here because a
/// person deciding whether to revoke something needs to see which box it was.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrustedPeer {
    /// The SKIs this peer is trusted under, and its key-material counter (§12.1.3.3).
    #[serde(flatten)]
    pub keys: PeerKeys,
    /// What the user calls it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub name: Option<String>,
    /// The SHIP ID it announced over mDNS, `<IANA PEN>_<vendor product ID>`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ship_id: Option<String>,
    /// When trust was established, ISO 8601, where the device had a clock to read.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub trusted_at: Option<String>,
    /// The SHA-256 fingerprint of the certificate it presented last.
    ///
    /// Recorded when it is known — a peer paired through the Pairing Service announces
    /// it, and every peer that completes a handshake proves it — and used for nothing on its
    /// own: the trust decision for this record is the SKI. It is here because §10.4 asks
    /// a store to carry what it has learned about a peer, and because a person auditing
    /// a pairing is owed the value that was on the sticker.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fingerprint: Option<Fingerprint>,
    /// What this key is trusted **at** (SHIP §12.3.2, Table 10).
    ///
    /// A level, not a boolean: §12.3.2 and §12.5 state rules about the numbers, among them
    /// "the SHIP node PIN SHALL NOT be transmitted if the public key of the corresponding
    /// communication partner has a user trust level that is less than '32'".
    ///
    /// [`TrustLevel::USER_VERIFIED`] is the default because it is what
    /// [`TrustStore::trust`] means: a person compared the SKI with the label and said yes.
    /// It is also the value when stored JSON has no such field.
    #[serde(default = "default_trust_level")]
    pub trust: TrustLevel,
    /// How many invalid PINs this peer has sent in a row.
    ///
    /// §13.4.4.3.4: neither a reconnection nor a power cut may weaken the penalty a wrong
    /// PIN has earned, so the count is kept here and persisted with the rest.
    #[serde(skip_serializing_if = "is_zero", default)]
    pub invalid_pins: u32,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

fn default_trust_level() -> TrustLevel {
    TrustLevel::USER_VERIFIED
}

impl TrustedPeer {
    /// A peer known only by its SKI, which is all trust actually requires.
    ///
    /// There is deliberately no [`Default`]: a trust record with no SKI in it is not a
    /// record of trusting anything.
    pub fn new(ski: Ski) -> Self {
        Self {
            keys: PeerKeys::new(ski),
            name: None,
            ship_id: None,
            trusted_at: None,
            fingerprint: None,
            trust: TrustLevel::USER_VERIFIED,
            invalid_pins: 0,
        }
    }

    /// The SKI it presents, which is the one to show and to dial it by.
    pub fn ski(&self) -> Ski {
        self.keys.ski()
    }

    /// Records what this key is trusted at (§12.3.2, Table 10).
    ///
    /// Use it where the mechanism was not a person comparing forty hex digits: a device
    /// admitted by a commissioning tool is [`TrustLevel::commissioned`], one whose key a
    /// person typed in is [`TrustLevel::USER_INPUT`].
    #[must_use]
    pub fn at_level(mut self, trust: TrustLevel) -> Self {
        self.trust = trust;
        self
    }

    /// Names it, so a user can tell one line of the store from the next.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Records the SHIP ID it announced.
    #[must_use]
    pub fn with_ship_id(mut self, ship_id: impl Into<String>) -> Self {
        self.ship_id = Some(ship_id.into());
        self
    }

    /// Records when trust was established.
    #[must_use]
    pub fn at_time(mut self, timestamp: impl Into<String>) -> Self {
        self.trusted_at = Some(timestamp.into());
        self
    }

    /// Records the fingerprint of the certificate it presented.
    #[must_use]
    pub fn with_fingerprint(mut self, fingerprint: Fingerprint) -> Self {
        self.fingerprint = Some(fingerprint);
        self
    }
}

/// A control unit trusted through the SHIP Pairing Service.
///
/// The Pairing Service trusts a **certificate**, not a key identifier: what `devZ`
/// announces is the SHA-256 fingerprint of the certificate it will present, and §10.2
/// says that matching it at the TLS handshake "SHALL be seen like a successful trust in
/// an SKI". So it is stored as what it is, rather than as a `TrustedPeer` with an
/// invented SKI — the SKI is not known until the unit connects, and §10.4 makes the SHIP
/// ID the primary identifier instead.
///
/// A node holds at most one of these: §10.3 is explicit that "devA will never consider
/// more than one SHIP node as devZ", and accepting a new request untrusts the previous
/// unit.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PairedUnit {
    /// The unit's SHIP ID, from the request's `trustId`. §10.4 calls this the primary
    /// identifier throughout a node's lifetime.
    pub ship_id: String,
    /// The fingerprint of the certificate it will present, from `trustPar`.
    pub fingerprint: Fingerprint,
    /// Its SKI, once a connection has proved one. §10.2 makes recording it optional and
    /// explicitly not part of the authentication; it is kept so that everything else in
    /// this crate — routing, the redial schedule, a user interface — can name the unit
    /// the way it names every other peer.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ski: Option<Ski>,
    /// When the request was accepted, ISO 8601, where the device had a clock to read.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub paired_at: Option<String>,
}

impl PairedUnit {
    /// The unit an accepted request describes.
    #[cfg(feature = "pairing")]
    #[cfg_attr(docsrs, doc(cfg(feature = "pairing")))]
    pub fn from_request(request: &crate::ship::pairing::PairingRequest) -> Self {
        Self {
            ship_id: request.trust_id.clone(),
            fingerprint: request.trust_par,
            ski: None,
            paired_at: None,
        }
    }

    /// A unit trusted by SHIP ID and certificate fingerprint.
    ///
    /// [`from_request`](Self::from_request) is the ordinary source; this is for a store
    /// restored from disk, and for a device whose pairing was configured some other way.
    pub fn new(ship_id: impl Into<String>, fingerprint: Fingerprint) -> Self {
        Self {
            ship_id: ship_id.into(),
            fingerprint,
            ski: None,
            paired_at: None,
        }
    }

    /// The trust record of this unit under a SKI it has proved.
    fn as_peer(&self, ski: Ski) -> TrustedPeer {
        proved(&self.ship_id, self.fingerprint, ski)
    }

    /// Records when the pairing was accepted.
    #[must_use]
    pub fn at_time(mut self, timestamp: impl Into<String>) -> Self {
        self.paired_at = Some(timestamp.into());
        self
    }
}

/// A node trusted by its certificate, which has not presented it yet.
///
/// What a control unit holds about a device it has scanned but never met: see
/// [`TrustStore::trust_certificate`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ExpectedNode {
    ship_id: String,
    fingerprint: Fingerprint,
}

/// The record of a node that has proved a trusted certificate. Table 10 calls a key
/// admitted by a scanned QR code `commissioned`.
fn proved(ship_id: &str, fingerprint: Fingerprint, ski: Ski) -> TrustedPeer {
    TrustedPeer::new(ski)
        .with_ship_id(ship_id)
        .with_fingerprint(fingerprint)
        .at_level(TrustLevel::commissioned(COMMISSIONING_TRUST))
}

/// The peers a node is willing to exchange data with.
///
/// SHIP's whole trust model is this list. A peer whose SKI is not in it may still connect
/// and complete TLS — it has to, so that its SKI can be shown to a user — but the SHIP
/// handshake will hold it in the pending state rather than open the data phase. **Adding
/// the SKI while that handshake is waiting is what lets it through**: every change to the
/// store wakes the handshakes that are pending on it, so a user approving a SKI off a
/// screen is a pairing completed, not a reconnection owed.
///
/// The store is shared: clones refer to the same list, so the one a [`Node`](super::Node) was built
/// with and the one an application keeps a handle on are one store.
///
/// # Persistence
///
/// SHIP §12.2.2 is emphatic that this list should survive a restart: "to avoid
/// re-verification by user interaction, persistent storage of mandatory key material is
/// STRONGLY RECOMMENDED". Nothing here writes to disk — where a device keeps its state is
/// the device's business — but [`to_json`](Self::to_json) and
/// [`from_json`](Self::from_json) are the two calls that make saving it a one-liner:
///
/// ```no_run
/// use eebus::runtime::TrustStore;
///
/// let store = TrustStore::from_json(&std::fs::read_to_string("trust.json")?)?;
/// // … a user approves another box …
/// std::fs::write("trust.json", store.to_json()?)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Resetting
///
/// SHIP §12.2.2 also states a hard requirement: "a SHIP node SHALL offer a possibility to
/// delete all stored foreign public keys (e.g. via factory reset)". That is
/// [`forget_all`](Self::forget_all), and it is what an "EEBUS reset" on a device's user
/// interface has to reach.
#[derive(Clone, Debug)]
pub struct TrustStore {
    inner: Arc<Mutex<Trusted>>,
    /// Bumped on every change, so a handshake waiting for a decision is woken by it.
    changed: watch::Sender<u64>,
}

/// What a store holds: peers trusted by SKI, the one unit trusted by certificate, and the
/// certificates nobody has presented yet.
///
/// No SKI is in two records: a key names one device.
#[derive(Debug, Default)]
struct Trusted {
    peers: Vec<TrustedPeer>,
    /// §10.3: at most one, ever.
    unit: Option<PairedUnit>,
    /// One per SHIP ID; an entry becomes a peer when its certificate is presented.
    expected: Vec<ExpectedNode>,
    /// Whether §12.5's one second factor of 32 has been given out since the last reset.
    pin_awarded: bool,
}

impl Trusted {
    fn find(&mut self, ski: &Ski) -> Option<&mut TrustedPeer> {
        self.peers.iter_mut().find(|peer| peer.keys.contains(ski))
    }

    /// Drops the record that holds this SKI, and what else would let the same node back in: a
    /// certificate it is still expected to present.
    fn remove(&mut self, ski: &Ski) {
        let Some(index) = self.peers.iter().position(|peer| peer.keys.contains(ski)) else {
            return;
        };
        let peer = self.peers.remove(index);
        self.expected.retain(|node| {
            Some(&node.ship_id) != peer.ship_id.as_ref()
                && Some(node.fingerprint) != peer.fingerprint
        });
    }

    /// Takes a peer up: into the record that already holds its SKI, or as a new one.
    fn merge(&mut self, mut peer: TrustedPeer) {
        self.pin_awarded |= peer.trust.second_factor >= TrustLevel::SECOND_FACTOR_PIN_FIRST;
        let ski = peer.ski();
        if let Some(known) = self.find(&ski) {
            known.name = peer.name.or(known.name.take());
            known.ship_id = peer.ship_id.or(known.ship_id.take());
            known.trusted_at = peer.trusted_at.or(known.trusted_at.take());
            known.fingerprint = peer.fingerprint.or(known.fingerprint);
            known.trust = known.trust.merged(peer.trust);
            return;
        }
        if peer.keys.skis().any(|ski| self.find(&ski).is_some()) {
            peer.keys = PeerKeys::new(ski);
        }
        self.peers.push(peer);
    }
}

/// The persisted form of a [`TrustStore`].
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct StoredTrust {
    peers: Vec<TrustedPeer>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    unit: Option<PairedUnit>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    expected: Vec<ExpectedNode>,
    #[serde(default)]
    pin_awarded: bool,
}

impl Default for TrustStore {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            changed: watch::Sender::new(0),
        }
    }
}

impl TrustStore {
    /// An empty store: nothing is trusted yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// A store that already trusts these peers, as loaded from disk at start-up.
    pub fn with(skis: impl IntoIterator<Item = Ski>) -> Self {
        let store = Self::new();
        for ski in skis {
            store.trust(ski);
        }
        store
    }

    /// A store holding these records, as loaded from disk at start-up.
    pub fn restored(peers: impl IntoIterator<Item = TrustedPeer>) -> Self {
        let store = Self::new();
        for peer in peers {
            store.remember(peer);
        }
        store
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Trusted> {
        // Every change is complete before the lock is released, so a panic elsewhere
        // leaves nothing half-written behind.
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds a peer, which is what a user approving a SKI amounts to.
    ///
    /// A handshake held in the pending state for this SKI proceeds at once. A peer already
    /// in the store keeps its record; approving adds [`TrustLevel::USER_VERIFIED`] to it.
    pub fn trust(&self, ski: Ski) {
        self.remember(TrustedPeer::new(ski));
    }

    /// Adds a peer, with whatever else is known about it.
    ///
    /// For a peer already in the store the details given replace the ones held, the details
    /// left out stay, and the trust levels are [merged](TrustLevel::merged): §12.3.2 counts
    /// the strongest mechanism in each category. To trust a peer *less*, [`forget`](Self::forget)
    /// it first.
    pub fn remember(&self, peer: TrustedPeer) {
        self.lock().merge(peer);
        self.touch();
    }

    /// Trusts a control unit's certificate: the outcome of an accepted pairing request.
    ///
    /// §10.3: a node considers at most one unit at a time, so this replaces any previous
    /// one and removes the trust record that unit was reached under, every SKI in it
    /// included. Returns the unit it displaced.
    pub fn trust_unit(&self, unit: PairedUnit) -> Option<PairedUnit> {
        let displaced = {
            let mut trusted = self.lock();
            let displaced = trusted.unit.take();
            if let Some(ski) = displaced.as_ref().and_then(|unit| unit.ski)
                && unit.ski != Some(ski)
            {
                trusted.remove(&ski);
            }
            // A unit restored from disk already knows the SKI it presents.
            if let Some(ski) = unit.ski {
                trusted.merge(unit.as_peer(ski));
            }
            trusted.unit = Some(unit);
            displaced
        };
        self.touch();
        displaced
    }

    /// The control unit trusted through the Pairing Service, if there is one.
    pub fn unit(&self) -> Option<PairedUnit> {
        self.lock().unit.clone()
    }

    /// Forgets the paired control unit, and the trust record it was reached under.
    ///
    /// §10.4: removing this trust is what reactivates the processing of pairing
    /// requests, which is why it is a call of its own rather than a `forget` of a SKI.
    pub fn forget_unit(&self) -> Option<PairedUnit> {
        let unit = {
            let mut trusted = self.lock();
            let unit = trusted.unit.take();
            if let Some(ski) = unit.as_ref().and_then(|unit| unit.ski) {
                trusted.remove(&ski);
            }
            unit
        };
        self.touch();
        unit
    }

    /// Trusts a node by its SHIP ID and certificate, before it has ever connected.
    ///
    /// Pairing Service §4.2 step 1: what a control unit does with a scanned device before it
    /// asks that device for trust; [`Hub::request_pairing`](super::Hub::request_pairing)
    /// calls it. Only this certificate admits the node. When it is presented, the node gets
    /// an ordinary record under the SKI it proved (§10.2). A second call for the same SHIP
    /// ID replaces the first.
    pub fn trust_certificate(&self, ship_id: impl Into<String>, fingerprint: Fingerprint) {
        let ship_id = ship_id.into();
        {
            let mut trusted = self.lock();
            trusted.expected.retain(|node| node.ship_id != ship_id);
            trusted.expected.push(ExpectedNode {
                ship_id,
                fingerprint,
            });
        }
        self.touch();
    }

    /// Withdraws every trust in the node with this SHIP ID: the certificate it has yet to
    /// present, the records it was reached under, and the pairing if it is the paired unit.
    ///
    /// Returns the SKIs that were trusted for it.
    pub fn forget_ship_id(&self, ship_id: &str) -> Vec<Ski> {
        let skis = {
            let mut trusted = self.lock();
            trusted.expected.retain(|node| node.ship_id != ship_id);
            let mut skis = Vec::new();
            if let Some(unit) = trusted.unit.take_if(|unit| unit.ship_id == ship_id)
                && let Some(ski) = unit.ski
                && let Some(peer) = trusted.find(&ski)
            {
                skis.extend(peer.keys.skis());
                trusted.remove(&ski);
            }
            trusted.peers.retain(|peer| {
                let named = peer.ship_id.as_deref() == Some(ship_id);
                if named {
                    skis.extend(peer.keys.skis());
                }
                !named
            });
            skis
        };
        self.touch();
        skis
    }

    /// Whether a certificate is trusted on its own account (§10.2): the paired unit's, or
    /// one [`trust_certificate`](Self::trust_certificate) named that nobody has presented yet.
    pub fn is_certificate_trusted(&self, fingerprint: &Fingerprint) -> bool {
        let trusted = self.lock();
        let unit = trusted.unit.iter().map(|unit| &unit.fingerprint);
        let expected = trusted.expected.iter().map(|node| &node.fingerprint);
        unit.chain(expected).any(|held| held == fingerprint)
    }

    /// The certificate the node with this SHIP ID is trusted by and has yet to present. Its
    /// SKI is unknown until then, so its SHIP ID is what it is found by (§4.1).
    #[cfg(feature = "mdns")]
    pub(crate) fn expected(&self, ship_id: &str) -> Option<Fingerprint> {
        let trusted = self.lock();
        let node = trusted.expected.iter().find(|node| node.ship_id == ship_id);
        let unit = trusted
            .unit
            .as_ref()
            .filter(|unit| unit.ski.is_none() && unit.ship_id == ship_id);
        node.map(|node| node.fingerprint)
            .or(unit.map(|unit| unit.fingerprint))
    }

    /// Every SKI trusted for the node with this SHIP ID.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    pub(crate) fn skis_of(&self, ship_id: &str) -> Vec<Ski> {
        let trusted = self.lock();
        let named = |peer: &&TrustedPeer| peer.ship_id.as_deref() == Some(ship_id);
        let peers = trusted.peers.iter().filter(named);
        peers.flat_map(|peer| peer.keys.skis()).collect()
    }

    /// Whether any trust in the node with this SHIP ID is left.
    #[cfg(all(feature = "mdns", feature = "pairing"))]
    pub(crate) fn knows(&self, ship_id: &str) -> bool {
        let trusted = self.lock();
        trusted.expected.iter().any(|node| node.ship_id == ship_id)
            || trusted
                .peers
                .iter()
                .any(|peer| peer.ship_id.as_deref() == Some(ship_id))
            || trusted
                .unit
                .as_ref()
                .is_some_and(|unit| unit.ship_id == ship_id)
    }

    /// What a peer that has just proved these two identities is trusted at, if at all.
    ///
    /// By SKI (§12.2), or by a certificate, which Pairing Service §10.2 says "SHALL be seen
    /// like a successful trust in an SKI". Matching the certificate records the SKI, so that
    /// everything keyed by SKI can name the node.
    pub(crate) fn admit(&self, ski: Ski, fingerprint: &Fingerprint) -> Option<TrustLevel> {
        let mut trusted = self.lock();
        let paired = trusted
            .unit
            .as_mut()
            .filter(|unit| &unit.fingerprint == fingerprint && unit.ski != Some(ski));
        if let Some(unit) = paired {
            unit.ski = Some(ski);
            let peer = unit.as_peer(ski);
            trusted.merge(peer);
            drop(trusted);
            self.touch();
            trusted = self.lock();
        }
        let expected = trusted
            .expected
            .iter()
            .position(|node| &node.fingerprint == fingerprint);
        if let Some(index) = expected {
            let node = trusted.expected.remove(index);
            trusted.merge(proved(&node.ship_id, node.fingerprint, ski));
            drop(trusted);
            self.touch();
            trusted = self.lock();
        }
        trusted.find(&ski).map(|peer| peer.trust)
    }

    /// Records what a trusted peer presented on a connection that is now open.
    pub(crate) fn presented(&self, ski: &Ski, fingerprint: Fingerprint) {
        let changed = {
            let mut trusted = self.lock();
            let Some(peer) = trusted.find(ski) else {
                return;
            };
            let moved = peer.keys.present(ski);
            moved | (peer.fingerprint.replace(fingerprint) != Some(fingerprint))
        };
        if changed {
            self.touch();
        }
    }

    /// Applies a peer's `keyMaterialState` to its trust record (§12.1.3.3).
    ///
    /// `ski` is one the peer has proved, and `negotiated_curve` the curve it proved it on.
    /// The SKIs it announces join the peer's record, and so are trusted at the level that
    /// record has. Returns what changed; [`None`] for an unknown peer, for a message
    /// [`PeerKeys::apply`] ignores, and for one that names a SKI belonging to **another**
    /// record: a peer speaks for its own keys only.
    pub fn update_keys(
        &self,
        ski: &Ski,
        message: &KeyMaterialState,
        negotiated_curve: u16,
    ) -> Option<KeyUpdate> {
        let update = {
            let mut trusted = self.lock();
            let mut keys = trusted.find(ski)?.keys.clone();
            let update = keys.apply(message, negotiated_curve)?;
            if update.trust.iter().any(|new| trusted.find(new).is_some()) {
                return None;
            }
            if let Some(unit) = &mut trusted.unit
                && unit.ski.is_some_and(|held| update.untrust.contains(&held))
            {
                unit.ski = Some(keys.ski());
            }
            trusted.find(ski)?.keys = keys;
            update
        };
        self.touch();
        Some(update)
    }

    /// Counts an invalid PIN against a peer (§13.4.4.3.4).
    pub(crate) fn count_invalid_pin(&self, ski: &Ski) {
        if let Some(peer) = self.lock().find(ski) {
            peer.invalid_pins = peer.invalid_pins.saturating_add(1);
        }
        self.touch();
    }

    /// Removes a peer, named by any of its SKIs, with all of them.
    ///
    /// A handshake still running with it is aborted. An open connection is not torn down by
    /// this; that is [`Hub::close`](super::Hub::close).
    ///
    /// A peer that was trusted through the Pairing Service is untrusted *there* as well:
    /// §10.4 makes removing the trust the thing that reactivates the pairing process, and
    /// leaving the certificate trusted would let the unit straight back in.
    pub fn forget(&self, ski: &Ski) {
        {
            let mut trusted = self.lock();
            let unit = trusted.unit.as_ref().and_then(|unit| unit.ski);
            if let Some(unit) = unit
                && (unit == *ski
                    || trusted
                        .find(ski)
                        .is_some_and(|peer| peer.keys.contains(&unit)))
            {
                trusted.unit = None;
            }
            trusted.remove(ski);
        }
        self.touch();
    }

    /// Forgets every peer: the "delete all stored foreign public keys" of SHIP §12.2.2.
    ///
    /// This is half of an EEBUS reset. The other half is the device's own — restoring the
    /// original certificate and private key, so that the SKI printed on the label is the
    /// one the node presents again (SHIP §12.1.1) — and this crate cannot do that for it,
    /// because it never chose where the identity was stored.
    ///
    /// Returns how many were forgotten, for the log entry a user-initiated reset deserves.
    /// Existing connections are not torn down: SHIP re-checks trust on the next handshake,
    /// and dropping a live limitation exchange mid-reset would be its own hazard. A device
    /// that means to disconnect as well should say so through its [`Hub`](super::Hub).
    pub fn forget_all(&self) -> usize {
        let Trusted {
            peers,
            unit,
            expected,
            ..
        } = core::mem::take(&mut *self.lock());
        let count = peers.len() + usize::from(unit.is_some()) + expected.len();
        self.touch();
        count
    }

    /// Awards a peer the second-factor trust it earned by proving it holds this node's
    /// PIN (§12.5), and reports how much.
    ///
    /// The rule is once-only and the store is the only thing that can apply it: "The first
    /// communication partner after factory default that sends the SHIP node PIN MAY gain a
    /// higher second factor trust level of '32' […] In SHIP, it is not possible that two
    /// SHIP nodes may gain a second factor trust of '32' with the SHIP node PIN. Any SHIP
    /// node that sends the PIN afterwards SHALL only get a second factor trust of '16'."
    ///
    /// So the first caller since a reset gets
    /// [`TrustLevel::SECOND_FACTOR_PIN_FIRST`] and every later one
    /// [`TrustLevel::SECOND_FACTOR_PIN_LATER`] — and the "after factory reset" half is
    /// [`forget_all`](Self::forget_all), which is what an EEBUS reset calls. Forgetting the
    /// one peer that has it does not make it available again.
    ///
    /// A peer that is not in the store gains nothing: a second factor is trust *added* to a
    /// key, not a way in on its own.
    ///
    /// Answer [`Event::PeerPinVerified`](crate::ship::Event::PeerPinVerified) with this.
    pub fn award_pin_trust(&self, ski: &Ski) -> Option<TrustLevel> {
        let level = {
            let mut trusted = self.lock();
            let taken = trusted.pin_awarded;
            let peer = trusted.find(ski)?;
            // Merging never takes 32 away from the peer that already has it.
            peer.trust = peer
                .trust
                .merged(TrustLevel::UNTRUSTED.with_second_factor(if taken {
                    TrustLevel::SECOND_FACTOR_PIN_LATER
                } else {
                    TrustLevel::SECOND_FACTOR_PIN_FIRST
                }));
            peer.invalid_pins = 0;
            let level = peer.trust;
            trusted.pin_awarded = true;
            level
        };
        self.touch();
        Some(level)
    }

    /// Whether a SKI is trusted, as any of a peer's.
    pub fn is_trusted(&self, ski: &Ski) -> bool {
        self.lock().find(ski).is_some()
    }

    /// What is known about one trusted peer, named by any of its SKIs.
    pub fn get(&self, ski: &Ski) -> Option<TrustedPeer> {
        self.lock().find(ski).cloned()
    }

    /// How many peers are trusted.
    pub fn len(&self) -> usize {
        self.lock().peers.len()
    }

    /// Whether nothing is trusted — a node fresh out of the box, or freshly reset.
    pub fn is_empty(&self) -> bool {
        let trusted = self.lock();
        trusted.peers.is_empty() && trusted.unit.is_none() && trusted.expected.is_empty()
    }

    /// Every record, in SKI order, for persisting or for showing a user.
    pub fn peers(&self) -> Vec<TrustedPeer> {
        let mut peers = self.lock().peers.clone();
        peers.sort_by_key(TrustedPeer::ski);
        peers
    }

    /// The store as JSON, for writing to disk.
    ///
    /// All of it: the peers trusted by SKI, and the nodes trusted by certificate. The one
    /// file a device writes, since the Pairing Service needs no store of its own (§10.4).
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        let stored = {
            let trusted = self.lock();
            let mut peers = trusted.peers.clone();
            peers.sort_by_key(TrustedPeer::ski);
            StoredTrust {
                peers,
                unit: trusted.unit.clone(),
                expected: trusted.expected.clone(),
                pin_awarded: trusted.pin_awarded,
            }
        };
        serde_json::to_string_pretty(&stored)
    }

    /// A store read back from [`to_json`](Self::to_json).
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let stored: StoredTrust = serde_json::from_str(json)?;
        let store = Self::restored(stored.peers);
        if let Some(unit) = stored.unit {
            store.trust_unit(unit);
        }
        for node in stored.expected {
            store.trust_certificate(node.ship_id, node.fingerprint);
        }
        store.lock().pin_awarded |= stored.pin_awarded;
        Ok(store)
    }

    /// A receiver that is woken by every change to the store.
    ///
    /// This is how a SHIP handshake held in the pending state learns that the user has
    /// decided: it waits on this rather than polling, and re-reads the store when it
    /// wakes. It is also the signal to persist the store, whose contents a connection
    /// changes too — a renewed key, a wrong PIN. The value is a change counter and carries
    /// no meaning of its own.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Wakes everything waiting on [`watch`](Self::watch).
    ///
    /// Every mutating method calls it; a [`Node`] calls it too when a pairing is refused,
    /// which is a decision about a peer that leaves the store itself unchanged.
    pub(crate) fn touch(&self) {
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}
