//! Certificate updates: telling a peer this node's key has changed, without losing trust
//! (SHIP 1.1.0 §12.1.3).
//!
//! Trust is a pinned SKI and a SKI follows a key, so replacing a certificate would
//! otherwise break every trust relationship a device has. The way out is a transition
//! rather than a switch. Per curve a node has a **current** certificate, the one TLS is
//! using; optionally a **successor**, announced ahead of time; and optionally a
//! **predecessor**, just retired. An update announces the successor to trusted peers over
//! connections the current certificate still secures and lasts at least a month
//! ([`TRANSITION_STAGE`]); only then do the two move up.
//!
//! An `updateCounter` carries the whole state in one number, and rides in every `hello`,
//! so a peer that has been away notices at once that it is behind.
//!
//! ```
//! use eebus::ship::{KeyState, OwnKeys, Ski};
//!
//! let original: Ski = "1111111111111111111111111111111111111111".parse()?;
//! let renewed: Ski = "2222222222222222222222222222222222222222".parse()?;
//!
//! let mut keys = OwnKeys::new(original);
//! assert_eq!(keys.current(), Some(original));
//! assert_eq!(keys.update_counter(), 1);
//!
//! // The month-long transition: peers learn the new SKI while the old one still works.
//! keys.begin_update(renewed)?;
//! assert_eq!(keys.current(), Some(original), "TLS still uses the old one");
//! assert_eq!(keys.state_of(&renewed), Some(KeyState::Successor));
//! assert_eq!(keys.update_counter(), 2, "and peers can see something changed");
//!
//! // Afterwards the successor takes over and the old key is retired.
//! keys.complete_update();
//! assert_eq!(keys.current(), Some(renewed));
//! assert_eq!(keys.state_of(&original), Some(KeyState::Predecessor));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use alloc::vec::Vec;
use core::time::Duration;

use super::ski::Ski;
use super::{KeyMaterialStateCurrentState, KeyMaterialStateEntry};

/// The IANA "TLS Supported Groups" number of secp256r1, which SHIP §9.3 makes a SHALL.
///
/// The `curve` element of a key-material entry is this registry's number, so that a node
/// supporting more than one curve can say which certificate belongs to which.
pub const CURVE_SECP256R1: u16 = 23;

/// How long a successor is announced before it replaces the current certificate.
///
/// SHIP §12.1.3.1 sets the floor at one month and suggests a quarter of the certificate's
/// lifetime. The point of the wait is that a peer which is switched off for a fortnight
/// still learns the new key before the old one stops working.
pub const TRANSITION_STAGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long to wait for a `keyMaterialStateResponse` before sending the state again.
///
/// §12.1.3.2: resend after thirty seconds; if the second attempt is also unanswered,
/// close the connection and try again on a fresh one.
pub const STATE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Which of a node's certificates an entry describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyState {
    /// Retired. A peer that still trusts it SHALL stop.
    Predecessor,
    /// In use by TLS now.
    Current,
    /// Announced, not yet in use.
    Successor,
}

impl KeyState {
    fn to_model(self) -> KeyMaterialStateCurrentState {
        match self {
            KeyState::Predecessor => KeyMaterialStateCurrentState::Predecessor,
            KeyState::Current => KeyMaterialStateCurrentState::Current,
            KeyState::Successor => KeyMaterialStateCurrentState::Successor,
        }
    }

    fn from_model(state: &KeyMaterialStateCurrentState) -> Self {
        match state {
            KeyMaterialStateCurrentState::Predecessor => KeyState::Predecessor,
            KeyMaterialStateCurrentState::Current => KeyState::Current,
            KeyMaterialStateCurrentState::Successor => KeyState::Successor,
        }
    }
}

/// One certificate of one curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEntry {
    /// Which certificate this is.
    pub state: KeyState,
    /// The curve, by its IANA number.
    pub curve: u16,
    /// The Subject Key Identifier, which is what a peer pins.
    pub ski: Ski,
}

/// Why a key-material change was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    /// An update is already running; finish it before starting another.
    #[error("a certificate update is already in progress")]
    UpdateInProgress,
    /// The successor is the certificate already in use.
    #[error("the successor is the current certificate")]
    NotAChange,
    /// There is no current certificate for that curve to succeed.
    #[error("no current certificate for that curve")]
    UnknownCurve,
}

/// This node's own key material, and the state of any update in progress.
///
/// Named for the specification's own distinction (§3): key material is "own" when it
/// belongs to this node's certificates and "foreign" when it belongs to a peer's — see
/// [`PeerKeys`] for the other half.
#[derive(Clone, Debug)]
pub struct OwnKeys {
    update_counter: u16,
    entries: Vec<KeyEntry>,
}

impl OwnKeys {
    /// Factory-new: one current certificate on secp256r1, and no history.
    pub fn new(current: Ski) -> Self {
        Self::for_curve(current, CURVE_SECP256R1)
    }

    /// Factory-new on a particular curve.
    pub fn for_curve(current: Ski, curve: u16) -> Self {
        Self {
            // Counters start at one, so that a peer with nothing stored — which reads as
            // zero — sees the first announcement as an increase.
            update_counter: 1,
            entries: alloc::vec![KeyEntry {
                state: KeyState::Current,
                curve,
                ski: current,
            }],
        }
    }

    /// The `updateCounter` a peer compares against what it has stored.
    pub fn update_counter(&self) -> u16 {
        self.update_counter
    }

    /// Every certificate held.
    pub fn entries(&self) -> &[KeyEntry] {
        &self.entries
    }

    /// The certificate TLS is using, on secp256r1.
    pub fn current(&self) -> Option<Ski> {
        self.current_for(CURVE_SECP256R1)
    }

    /// The certificate TLS is using on a given curve.
    pub fn current_for(&self, curve: u16) -> Option<Ski> {
        self.find(KeyState::Current, curve).map(|e| e.ski)
    }

    /// The announced successor on a given curve, if an update is running.
    pub fn successor_for(&self, curve: u16) -> Option<Ski> {
        self.find(KeyState::Successor, curve).map(|e| e.ski)
    }

    /// Whether a certificate update is in its transition stage.
    pub fn update_in_progress(&self) -> bool {
        self.entries.iter().any(|e| e.state == KeyState::Successor)
    }

    /// What this node calls one of its own SKIs.
    pub fn state_of(&self, ski: &Ski) -> Option<KeyState> {
        self.entries.iter().find(|e| &e.ski == ski).map(|e| e.state)
    }

    /// Announces a successor, starting the transition stage.
    ///
    /// TLS keeps using the current certificate throughout: the point of the stage is that
    /// peers learn the new SKI over connections the old one still secures. Add a curve
    /// that has no current certificate with [`add_curve`](Self::add_curve) instead —
    /// §12.1.3.1 permits that at any time, because a new curve breaks nothing.
    pub fn begin_update(&mut self, successor: Ski) -> Result<(), KeyError> {
        self.begin_update_for(successor, CURVE_SECP256R1)
    }

    /// Announces a successor on a particular curve.
    pub fn begin_update_for(&mut self, successor: Ski, curve: u16) -> Result<(), KeyError> {
        if self.update_in_progress() {
            return Err(KeyError::UpdateInProgress);
        }
        let Some(current) = self.find(KeyState::Current, curve) else {
            return Err(KeyError::UnknownCurve);
        };
        if current.ski == successor {
            return Err(KeyError::NotAChange);
        }
        self.entries.push(KeyEntry {
            state: KeyState::Successor,
            curve,
            ski: successor,
        });
        self.bump();
        Ok(())
    }

    /// Ends the transition stage: the successor takes over and the old key is retired.
    ///
    /// Call it once [`TRANSITION_STAGE`] has passed since [`begin_update`](Self::begin_update).
    /// Afterwards the secp256r1 SKI in the `_ship._tcp` TXT record has to be updated too
    /// (§7.3.2), or a peer looking for this node by SKI will not find it.
    ///
    /// Returns whether anything changed.
    pub fn complete_update(&mut self) -> bool {
        if !self.update_in_progress() {
            return false;
        }
        // A curve keeps at most one predecessor: the one before last is of no use to
        // anybody, and §12.1.3.3 has peers untrusting it in any case.
        let succeeded: Vec<u16> = self
            .entries
            .iter()
            .filter(|e| e.state == KeyState::Successor)
            .map(|e| e.curve)
            .collect();
        self.entries
            .retain(|e| !(e.state == KeyState::Predecessor && succeeded.contains(&e.curve)));
        for entry in &mut self.entries {
            if !succeeded.contains(&entry.curve) {
                continue;
            }
            entry.state = match entry.state {
                KeyState::Current => KeyState::Predecessor,
                KeyState::Successor => KeyState::Current,
                other => other,
            };
        }
        self.bump();
        true
    }

    /// Adds a certificate on a curve this node did not support before.
    ///
    /// §12.1.3.1 allows this without a transition stage: an added curve takes nothing
    /// away, and a peer that does not want it simply carries on with the one it has.
    pub fn add_curve(&mut self, ski: Ski, curve: u16) -> Result<(), KeyError> {
        if self.find(KeyState::Current, curve).is_some() {
            return Err(KeyError::UpdateInProgress);
        }
        self.entries.push(KeyEntry {
            state: KeyState::Current,
            curve,
            ski,
        });
        self.bump();
        Ok(())
    }

    /// Drops a curve entirely.
    ///
    /// §12.1.3.1 counts this as a certificate update: after it, `keyMaterialState`
    /// carries nothing for that curve, and a peer that trusted this node only there loses
    /// the relationship.
    pub fn drop_curve(&mut self, curve: u16) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.curve != curve);
        if self.entries.len() == before {
            return false;
        }
        self.bump();
        true
    }

    /// The `keyMaterialState` message announcing all of this.
    ///
    /// §12.1.3.2: every certificate held goes in exactly one message, and no foreign SKI
    /// ever does.
    pub fn to_message(&self) -> super::KeyMaterialState {
        super::KeyMaterialState {
            update_counter: Some(self.update_counter),
            entry: Some(
                self.entries
                    .iter()
                    .map(|entry| KeyMaterialStateEntry {
                        current_state: Some(entry.state.to_model()),
                        curve: Some(entry.curve),
                        ski: Some(entry.ski.to_txt_value()),
                        public_key: None,
                    })
                    .collect(),
            ),
        }
    }

    fn find(&self, state: KeyState, curve: u16) -> Option<&KeyEntry> {
        self.entries
            .iter()
            .find(|e| e.state == state && e.curve == curve)
    }

    fn bump(&mut self) {
        // §12.1.3.4: a counter that went down is not trustworthy, so it never does — it
        // saturates instead, and a node that has renewed sixty-five thousand times has
        // other problems.
        self.update_counter = self.update_counter.saturating_add(1);
    }
}

/// What changed about a peer's key material.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyUpdate {
    /// SKIs now trusted for this peer.
    pub trust: Vec<Ski>,
    /// SKIs no longer trusted: retired, or simply gone from the announcement.
    pub untrust: Vec<Ski>,
}

/// The SKIs one peer is trusted under, and how current that knowledge is.
///
/// A peer is one device, and a renewal gives it a second SKI for a while. Holding both here,
/// in the peer's own trust record, is what makes the renewal inherit everything the peer was
/// trusted *with*: §12.1.3.3 has foreign SKIs "stored together with the trust level of the
/// sender". It is persisted with the record, so a device switched off for a month still
/// recognises the peer when it comes back.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerKeys {
    ski: Ski,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    other_ski: Option<Ski>,
    #[serde(default)]
    update_counter: u16,
}

impl PeerKeys {
    /// A peer known by one SKI, whose key-material announcement has not been seen.
    pub fn new(ski: Ski) -> Self {
        Self {
            ski,
            other_ski: None,
            update_counter: 0,
        }
    }

    /// The SKI the peer presents.
    pub fn ski(&self) -> Ski {
        self.ski
    }

    /// Every SKI trusted for this peer: the one it presents, and during a renewal the other
    /// one, successor or outgoing.
    pub fn skis(&self) -> impl Iterator<Item = Ski> + use<> {
        [Some(self.ski), self.other_ski].into_iter().flatten()
    }

    /// Whether a SKI is one of this peer's.
    pub fn contains(&self, ski: &Ski) -> bool {
        self.skis().any(|held| held == *ski)
    }

    /// The `updateCounter` last accepted from this peer, zero before the first.
    ///
    /// §12.1.3.4: a higher one in a `hello` is the signal to ask for the rest with a
    /// `keyMaterialStateRequest` once data exchange opens.
    pub fn update_counter(&self) -> u16 {
        self.update_counter
    }

    /// Records which of its SKIs the peer has just proved, and whether that is a change.
    ///
    /// A peer that finishes its renewal presents the successor from then on. Both stay
    /// trusted until it says otherwise.
    pub fn present(&mut self, ski: &Ski) -> bool {
        if self.other_ski != Some(*ski) {
            return false;
        }
        self.other_ski = Some(core::mem::replace(&mut self.ski, *ski));
        true
    }

    /// Applies a peer's `keyMaterialState`, and says what changed.
    ///
    /// `negotiated_curve` is the curve of the TLS connection it arrived on, and only that
    /// curve's certificates are taken up: §12.1.3.3 says SKIs of other curves SHOULD NOT be
    /// trusted. Its current and successor SKIs are trusted from here on and every other one
    /// is not, the one the connection itself runs on included: that connection stays up,
    /// and the next one has to present a listed key.
    ///
    /// Returns [`None`], and changes nothing, for a message that cannot be acted on: a
    /// counter that has gone backwards, which §12.1.3.4 says SHALL be ignored, or no current
    /// certificate on the curve the peer is using at this moment.
    ///
    /// An announcement at the counter already held is applied: a peer that restates an
    /// unchanged key set re-synchronises a node that lost part of its store.
    pub fn apply(
        &mut self,
        message: &super::KeyMaterialState,
        negotiated_curve: u16,
    ) -> Option<KeyUpdate> {
        let announced = message.update_counter?;
        if announced < self.update_counter {
            return None;
        }
        let find = |wanted: KeyState| {
            message
                .entry
                .iter()
                .flatten()
                .filter(|entry| entry.curve == Some(negotiated_curve))
                .filter(|entry| {
                    entry.current_state.as_ref().map(KeyState::from_model) == Some(wanted)
                })
                .find_map(|entry| entry.ski.as_deref()?.parse::<Ski>().ok())
        };
        let current = find(KeyState::Current)?;
        let successor = find(KeyState::Successor).filter(|ski| *ski != current);

        let mut keys = Self {
            ski: current,
            other_ski: successor,
            update_counter: announced,
        };
        // Which of the two the peer presents is what it proved, not what it announces.
        keys.present(&self.ski);
        let update = KeyUpdate {
            trust: keys.skis().filter(|ski| !self.contains(ski)).collect(),
            untrust: self.skis().filter(|ski| !keys.contains(ski)).collect(),
        };
        *self = keys;
        Some(update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ski(byte: u8) -> Ski {
        Ski::from_bytes([byte; 20])
    }

    /// §12.1.3.2: the transition announces a successor while the current key stays in use.
    #[test]
    fn a_transition_announces_before_it_switches() {
        let mut keys = OwnKeys::new(ski(1));
        assert!(!keys.update_in_progress());

        keys.begin_update(ski(2)).unwrap();
        assert!(keys.update_in_progress());
        assert_eq!(keys.current(), Some(ski(1)), "TLS still uses the old key");
        assert_eq!(keys.successor_for(CURVE_SECP256R1), Some(ski(2)));

        assert!(keys.complete_update());
        assert_eq!(keys.current(), Some(ski(2)));
        assert_eq!(keys.state_of(&ski(1)), Some(KeyState::Predecessor));
        assert!(!keys.update_in_progress());
    }

    /// The counter only ever goes up, because §12.1.3.4 treats a decrease as untrustworthy.
    #[test]
    fn the_update_counter_only_advances() {
        let mut keys = OwnKeys::new(ski(1));
        let start = keys.update_counter();
        keys.begin_update(ski(2)).unwrap();
        keys.complete_update();
        keys.begin_update(ski(3)).unwrap();
        assert!(keys.update_counter() > start + 1);
    }

    #[test]
    fn a_second_update_before_the_first_finishes_is_refused() {
        let mut keys = OwnKeys::new(ski(1));
        keys.begin_update(ski(2)).unwrap();
        assert_eq!(keys.begin_update(ski(3)), Err(KeyError::UpdateInProgress));
        assert_eq!(keys.begin_update(ski(2)), Err(KeyError::UpdateInProgress));
    }

    #[test]
    fn succeeding_a_key_with_itself_is_not_an_update() {
        let mut keys = OwnKeys::new(ski(1));
        assert_eq!(keys.begin_update(ski(1)), Err(KeyError::NotAChange));
    }

    /// A second renewal does not leave the first predecessor lying around.
    #[test]
    fn only_one_predecessor_is_kept_per_curve() {
        let mut keys = OwnKeys::new(ski(1));
        keys.begin_update(ski(2)).unwrap();
        keys.complete_update();
        keys.begin_update(ski(3)).unwrap();
        keys.complete_update();

        assert_eq!(keys.current(), Some(ski(3)));
        assert_eq!(keys.state_of(&ski(2)), Some(KeyState::Predecessor));
        assert_eq!(keys.state_of(&ski(1)), None, "the oldest is gone");
    }

    /// §12.1.3.2: everything held goes in one message, and no foreign SKI ever does.
    #[test]
    fn the_message_carries_every_certificate_and_the_counter() {
        let mut keys = OwnKeys::new(ski(1));
        keys.begin_update(ski(2)).unwrap();

        let message = keys.to_message();
        assert_eq!(message.update_counter, Some(keys.update_counter()));
        let entries = message.entry.as_ref().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.curve == Some(CURVE_SECP256R1)));
        assert!(
            entries
                .iter()
                .any(|e| e.current_state == Some(KeyMaterialStateCurrentState::Successor))
        );
    }

    /// §12.1.3.3: current and successor are trusted; a predecessor is untrusted.
    #[test]
    fn a_peer_takes_up_the_new_key_and_drops_the_retired_one() {
        let mut peer = PeerKeys::new(ski(1));
        let mut theirs = OwnKeys::new(ski(1));

        let update = peer.apply(&theirs.to_message(), CURVE_SECP256R1).unwrap();
        assert_eq!(update, KeyUpdate::default(), "nothing new");
        assert_eq!(peer.update_counter(), 1);

        theirs.begin_update(ski(2)).unwrap();
        let update = peer.apply(&theirs.to_message(), CURVE_SECP256R1).unwrap();
        assert_eq!(
            update.trust,
            alloc::vec![ski(2)],
            "the successor is trusted early"
        );
        assert!(update.untrust.is_empty(), "the current key still works");
        assert_eq!(peer.ski(), ski(1), "and is still the one presented");

        theirs.complete_update();
        let update = peer.apply(&theirs.to_message(), CURVE_SECP256R1).unwrap();
        assert!(update.trust.is_empty(), "nothing new");
        assert_eq!(
            update.untrust,
            alloc::vec![ski(1)],
            "the predecessor is dropped"
        );
        assert_eq!(peer.skis().collect::<Vec<_>>(), [ski(2)]);
    }

    /// A peer that reconnects with its successor is presenting it from then on.
    #[test]
    fn the_presented_key_follows_what_the_peer_proves() {
        let mut theirs = OwnKeys::new(ski(1));
        theirs.begin_update(ski(2)).unwrap();
        let mut peer = PeerKeys::new(ski(1));
        peer.apply(&theirs.to_message(), CURVE_SECP256R1).unwrap();

        assert!(peer.present(&ski(2)));
        assert_eq!(peer.ski(), ski(2));
        assert!(peer.contains(&ski(1)), "until the peer retires it");
        assert!(!peer.present(&ski(2)), "no change");
        assert!(!peer.present(&ski(9)), "and not one of its keys");
    }

    /// §12.1.3.3: a certificate for a curve this connection is not using is not taken up.
    #[test]
    fn a_key_for_another_curve_is_not_trusted() {
        const BRAINPOOL_P256R1: u16 = 26;

        let mut theirs = OwnKeys::new(ski(1));
        theirs.add_curve(ski(9), BRAINPOOL_P256R1).unwrap();

        let mut peer = PeerKeys::new(ski(1));
        peer.apply(&theirs.to_message(), CURVE_SECP256R1).unwrap();
        assert!(!peer.contains(&ski(9)), "only the negotiated curve's key");
    }

    /// §12.1.3.4: a counter that went backwards is what a replay looks like.
    #[test]
    fn an_older_announcement_is_refused() {
        let mut theirs = OwnKeys::new(ski(1));
        theirs.begin_update(ski(2)).unwrap();

        let mut peer = PeerKeys::new(ski(1));
        peer.apply(&theirs.to_message(), CURVE_SECP256R1).unwrap();

        let stale = OwnKeys::new(ski(3)).to_message();
        assert!(
            peer.apply(&stale, CURVE_SECP256R1).is_none(),
            "a replayed announcement is not a certificate update"
        );
        assert!(!peer.contains(&ski(3)));
    }

    /// A message with nothing for the curve it arrived over contradicts the connection that
    /// carried it, and is not acted on.
    #[test]
    fn an_announcement_without_the_negotiated_curve_changes_nothing() {
        let mut theirs = OwnKeys::new(ski(1));
        let mut peer = PeerKeys::new(ski(1));
        assert!(theirs.drop_curve(CURVE_SECP256R1));
        assert!(peer.apply(&theirs.to_message(), CURVE_SECP256R1).is_none());
        assert_eq!(peer, PeerKeys::new(ski(1)));
    }
}
