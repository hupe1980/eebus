//! Bindings and subscriptions: who may write, and who gets told.
//!
//! Both are relations between a client feature and a server feature, requested by the
//! client and granted or refused by the server (Protocol Specification §7.3, §7.4).
//! They answer different questions:
//!
//! * a **binding** grants permission to write. A write without one is refused with
//!   `errorNumber` 9, which is what stops a second energy manager from overriding the
//!   first one's limit.
//! * a **subscription** asks to be notified when data changes, so that a client does not
//!   have to poll. The use-case implementation guide §3.2.2 makes subscriptions the
//!   primary mechanism and polling an error-handling fallback.
//!
//! Both are kept on the primary NodeManagement instance, and both are dropped when the
//! connection to the peer they belong to goes away.

use alloc::vec::Vec;

use crate::model::{BindingId, FeatureAddress, SubscriptionId};

use super::ack::ErrorNumber;
use super::address::{entity_path, is_node_management, same_entity, same_feature};

/// How many clients may bind to one server feature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BindingPolicy {
    /// One binding partner per feature, and the first to ask keeps it.
    ///
    /// The default, because SPINE 1.4.0 makes it the rule and the LPC implementation
    /// guide §3.5 asks implementers to apply it already. Without it, two energy managers
    /// can each hold a binding on the same `LoadControl` feature and fight over the
    /// limit, which SPINE gives no way to resolve.
    ///
    /// Features declared with [`Relations::bind_together`] share one partner rather than
    /// holding one each.
    #[default]
    SinglePerFeature,
    /// Several clients may bind to the same feature.
    ///
    /// Correct where a feature carries entries belonging to different use cases, each
    /// controlled by a different peer; the server is then responsible for keeping them
    /// apart (LPC implementation guide §3.5).
    MultiplePerFeature,
}

/// How many bindings, and how many subscriptions, one peer device may hold on this node.
///
/// A relation is memory the *peer* allocates: it asks, and the entry lives until it or the
/// connection goes away. SPINE caps neither, and a peer that has completed a SHIP handshake
/// can ask from any client address it likes — a fresh entity path per request — so without
/// a bound the two tables grow on the word of whoever is on the wire. Thirty-two of each
/// is far beyond what a use case needs: the Energy Guard of LPC holds two bindings and
/// three subscriptions, and an energy manager watching a large inverter a dozen. Beyond it
/// the answer is `errorNumber` 3 — overload — which is what §5.2.5 defines it for.
///
/// The same number bounds the relations this device *holds* on one peer, counted
/// separately: those are memory this device chose to allocate, and one peer's greed must
/// not stop this node asking another for what it needs.
pub const MAX_RELATIONS_PER_PEER: usize = 32;

/// One binding or subscription this device is party to.
///
/// §7.3 and §7.4.1 rule 4 are explicit that a relation belongs to **both** partners —
/// "Subscription information SHALL be kept persistently by both subscription partners" —
/// and §7.4.3 says the table exchanged with a peer holds "the relation of an own feature to
/// one feature of a subscription partner", in either direction. So one type covers both,
/// and [`held`](Self::held) says which way round it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Relation {
    /// The identifier the **server** assigned.
    ///
    /// [`None`] for a relation this device holds on a peer. Table 18 makes
    /// `subscriptionId` optional — "MAY be present. If present it SHALL contain a
    /// *server's* unique ID" — and that number is the peer's to assign: a node learns it
    /// only by reading the peer's own table, which nothing here needs to do.
    pub id: Option<u32>,
    /// The client feature that asked.
    pub client: FeatureAddress,
    /// The server feature it relates to.
    pub server: FeatureAddress,
    /// Whether **this** device is the client: it asked, and a peer granted.
    ///
    /// `false` for the other direction — a peer asked and this device granted — which is
    /// the one that decides whether a write is permitted and who gets notified.
    pub held: bool,
}

impl Relation {
    /// Whether this relation concerns `device` — either end of it.
    ///
    /// §7.4.3: "between two devices A and B only those subscription entries are exchanged
    /// that concern the devices A and B. I.e. no subscription entries of a third device C
    /// are exchanged between A and B."
    pub fn concerns(&self, device: &crate::model::AddressDevice) -> bool {
        self.client.device.as_ref() == Some(device) || self.server.device.as_ref() == Some(device)
    }
}

/// The bindings and subscriptions a local device holds.
#[derive(Clone, Debug)]
pub struct Relations {
    bindings: Vec<Relation>,
    subscriptions: Vec<Relation>,
    groups: Vec<Vec<FeatureAddress>>,
    next_binding: u32,
    next_subscription: u32,
    policy: BindingPolicy,
}

impl Default for Relations {
    fn default() -> Self {
        Self::new(BindingPolicy::default())
    }
}

impl Relations {
    /// An empty set of relations.
    pub fn new(policy: BindingPolicy) -> Self {
        Self {
            bindings: Vec::new(),
            subscriptions: Vec::new(),
            groups: Vec::new(),
            next_binding: 1,
            next_subscription: 1,
            policy,
        }
    }

    /// Declares that these features belong to one use case and share a binding partner.
    ///
    /// The LPC implementation guide §3.5 (version 1.1.0) describes the race this closes.
    /// LPC needs a binding on `LoadControl` *and* on `DeviceConfiguration`; with a
    /// per-feature lock alone, two energy managers coming up together can each win one
    /// of them, after which neither can run the use case and neither can recover. Locking
    /// the group means the first device to bind any of them holds all of them.
    pub fn bind_together(&mut self, features: impl IntoIterator<Item = FeatureAddress>) {
        let group: Vec<FeatureAddress> = features.into_iter().collect();
        if group.len() > 1 {
            self.groups.push(group);
        }
    }

    /// The features that share a binding partner with `server`, `server` included.
    fn group_of<'a>(&'a self, server: &'a FeatureAddress) -> &'a [FeatureAddress] {
        self.groups
            .iter()
            .find(|group| group.iter().any(|f| same_feature(f, server)))
            .map_or(core::slice::from_ref(server), Vec::as_slice)
    }

    /// The binding policy in force.
    pub fn policy(&self) -> BindingPolicy {
        self.policy
    }

    /// Replaces the binding policy.
    pub fn set_policy(&mut self, policy: BindingPolicy) {
        self.policy = policy;
    }

    /// The bindings held.
    pub fn bindings(&self) -> &[Relation] {
        &self.bindings
    }

    /// The subscriptions held.
    pub fn subscriptions(&self) -> &[Relation] {
        &self.subscriptions
    }

    /// Grants a binding, or says why not.
    ///
    /// ```
    /// use eebus::spine::{device_address, feature_address, Relations};
    ///
    /// let client = feature_address(&device_address("i:1", "ControlBox").unwrap(), &[1], 1);
    /// let server = feature_address(&device_address("i:2", "HeatPump").unwrap(), &[1], 1);
    ///
    /// let mut relations = Relations::default();
    /// let id = relations.add_binding(&client, &server).unwrap();
    /// assert!(relations.is_bound(&client, &server));
    ///
    /// // Asking again returns the binding that already exists rather than a second one.
    /// assert_eq!(relations.add_binding(&client, &server), Ok(id));
    /// ```
    pub fn add_binding(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
    ) -> Result<BindingId, ErrorNumber> {
        // `TC_SPINE_BIND_001`: NodeManagement carries the binding machinery itself and
        // is never a binding target.
        if is_node_management(server) {
            return Err(ErrorNumber::CommandRejected);
        }

        if let Some(existing) = self
            .bindings
            .iter()
            .find(|b| !b.held && same_feature(&b.client, client) && same_feature(&b.server, server))
        {
            return Ok(BindingId(
                existing.id.expect("a granted relation carries its id"),
            ));
        }

        if self.policy == BindingPolicy::SinglePerFeature {
            let group = self.group_of(server);
            let taken = self.bindings.iter().any(|b| {
                group.iter().any(|f| same_feature(&b.server, f)) && !same_entity(&b.client, client)
            });
            if taken {
                return Err(ErrorNumber::CommandRejected);
            }
        }
        if granted_to(&self.bindings, client) >= MAX_RELATIONS_PER_PEER {
            return Err(ErrorNumber::Overload);
        }

        let id = self.next_binding;
        self.next_binding += 1;
        self.bindings.push(Relation {
            id: Some(id),
            client: client.clone(),
            server: server.clone(),
            held: false,
        });
        Ok(BindingId(id))
    }

    /// Releases every binding between `client` and `server`, and returns them.
    ///
    /// Either address may be a scope rather than one feature (§7.3.4): without its feature
    /// it covers an entity and everything beneath it, without its entity the whole device.
    /// Either partner may release (§7.3.1 rule 6), so this covers the bindings granted to a
    /// peer and the ones held on it alike.
    ///
    /// Releasing one that does not exist returns nothing and is no error: the caller's
    /// intent is met, and a peer may repeat a delete after a reconnection.
    pub fn release_bindings(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
    ) -> Vec<Relation> {
        release(&mut self.bindings, client, server)
    }

    /// Whether a peer's client feature may write to one of this device's server features.
    ///
    /// Granted relations only. A relation this device *holds* is permission somebody gave
    /// **it**, and reading it as permission granted would let a peer write to a feature of
    /// ours because we happen to write to one of theirs.
    pub fn is_bound(&self, client: &FeatureAddress, server: &FeatureAddress) -> bool {
        self.bindings
            .iter()
            .any(|b| !b.held && same_feature(&b.client, client) && same_feature(&b.server, server))
    }

    /// Whether *this* device holds a binding on a peer's feature.
    ///
    /// The other direction, and the question an actor asks before it writes: §7.3 requires
    /// the binding first, and a write sent without one comes back `errorNumber` 9.
    pub fn holds_binding(&self, client: &FeatureAddress, server: &FeatureAddress) -> bool {
        self.bindings
            .iter()
            .any(|b| b.held && same_feature(&b.client, client) && same_feature(&b.server, server))
    }

    /// Whether *this* device holds a subscription on a peer's feature.
    pub fn holds_subscription(&self, client: &FeatureAddress, server: &FeatureAddress) -> bool {
        self.subscriptions
            .iter()
            .any(|s| s.held && same_feature(&s.client, client) && same_feature(&s.server, server))
    }

    /// Records a relation a peer has just granted this device.
    ///
    /// §7.4.1 rule 4 — "Subscription information SHALL be kept persistently by both
    /// subscription partners" — and §7.3 says the same of bindings. The engine calls this
    /// when the `result` for its own request comes back clean; the identifier stays
    /// [`None`] because it is the peer's to assign.
    ///
    /// Returns whether it was recorded. A duplicate is not, and neither is one beyond
    /// [`MAX_RELATIONS_PER_PEER`] for that peer.
    pub fn record_binding(&mut self, client: &FeatureAddress, server: &FeatureAddress) -> bool {
        Self::record(&mut self.bindings, client, server)
    }

    /// The same, for a subscription a peer has granted this device.
    pub fn record_subscription(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
    ) -> bool {
        Self::record(&mut self.subscriptions, client, server)
    }

    fn record(into: &mut Vec<Relation>, client: &FeatureAddress, server: &FeatureAddress) -> bool {
        if into
            .iter()
            .any(|r| r.held && same_feature(&r.client, client) && same_feature(&r.server, server))
        {
            return false;
        }
        if held_on(into, server) >= MAX_RELATIONS_PER_PEER {
            return false;
        }
        into.push(Relation {
            id: None,
            client: client.clone(),
            server: server.clone(),
            held: true,
        });
        true
    }

    /// The bindings that concern one peer, in either direction (§7.4.3).
    pub fn bindings_with<'a>(
        &'a self,
        device: &'a crate::model::AddressDevice,
    ) -> impl Iterator<Item = &'a Relation> + 'a {
        self.bindings.iter().filter(move |b| b.concerns(device))
    }

    /// The subscriptions that concern one peer, in either direction (§7.4.3).
    pub fn subscriptions_with<'a>(
        &'a self,
        device: &'a crate::model::AddressDevice,
    ) -> impl Iterator<Item = &'a Relation> + 'a {
        self.subscriptions
            .iter()
            .filter(move |s| s.concerns(device))
    }

    /// Grants a subscription, or says why not.
    pub fn add_subscription(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
    ) -> Result<SubscriptionId, ErrorNumber> {
        if let Some(existing) = self
            .subscriptions
            .iter()
            .find(|s| !s.held && same_feature(&s.client, client) && same_feature(&s.server, server))
        {
            return Ok(SubscriptionId(
                existing.id.expect("a granted relation carries its id"),
            ));
        }
        if granted_to(&self.subscriptions, client) >= MAX_RELATIONS_PER_PEER {
            return Err(ErrorNumber::Overload);
        }
        let id = self.next_subscription;
        self.next_subscription += 1;
        self.subscriptions.push(Relation {
            id: Some(id),
            client: client.clone(),
            server: server.clone(),
            held: false,
        });
        Ok(SubscriptionId(id))
    }

    /// Releases every subscription between `client` and `server`, and returns them.
    ///
    /// The scopes are those of [`release_bindings`](Self::release_bindings) (§7.4.4), and so
    /// is the idempotence, which `TC_SPINE_SUBS_002` asks for.
    pub fn release_subscriptions(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
    ) -> Vec<Relation> {
        release(&mut self.subscriptions, client, server)
    }

    /// Whether a peer's client feature is subscribed to one of this device's features.
    ///
    /// Granted relations only — see [`is_bound`](Self::is_bound). The held direction is
    /// [`holds_subscription`](Self::holds_subscription).
    pub fn is_subscribed(&self, client: &FeatureAddress, server: &FeatureAddress) -> bool {
        self.subscriptions
            .iter()
            .any(|s| !s.held && same_feature(&s.client, client) && same_feature(&s.server, server))
    }

    /// The clients to notify when a server feature's data changes.
    pub fn subscribers_of<'a>(
        &'a self,
        server: &'a FeatureAddress,
    ) -> impl Iterator<Item = &'a FeatureAddress> + 'a {
        self.subscriptions
            .iter()
            .filter(move |s| !s.held && same_feature(&s.server, server))
            .map(|s| &s.client)
    }

    /// Drops everything that names a feature `scope` covers, at either end.
    ///
    /// The counterpart of [`remove_device`](Self::remove_device) for the local side: SPINE
    /// §7.1.5 lets a device remove an entity or a feature at runtime, and a relation to a
    /// feature that no longer exists is a promise this device cannot keep.
    pub(crate) fn remove_within(&mut self, scope: &FeatureAddress) {
        let kept = |r: &Relation| !within(&r.client, scope) && !within(&r.server, scope);
        self.bindings.retain(kept);
        self.subscriptions.retain(kept);
    }

    /// Drops everything belonging to a peer.
    ///
    /// Called when a connection ends. The LPC implementation guide §2.17 is worth
    /// remembering here: discarding these is right, but it says nothing about the use
    /// case's own state, which survives a reconnection.
    pub fn remove_device(&mut self, device: &crate::model::AddressDevice) {
        let belongs = |address: &FeatureAddress| address.device.as_ref() == Some(device);
        self.bindings
            .retain(|b| !belongs(&b.client) && !belongs(&b.server));
        self.subscriptions
            .retain(|s| !belongs(&s.client) && !belongs(&s.server));
    }
}

/// Whether `address` lies in `scope`: the same feature, or — where the scope names no
/// feature — anything at or beneath the entity it names, or anything of the device.
pub(super) fn within(address: &FeatureAddress, scope: &FeatureAddress) -> bool {
    match scope.feature {
        Some(_) => same_feature(address, scope),
        None => {
            address.device == scope.device && entity_path(address).starts_with(&entity_path(scope))
        }
    }
}

fn release(
    relations: &mut Vec<Relation>,
    client: &FeatureAddress,
    server: &FeatureAddress,
) -> Vec<Relation> {
    let (released, kept) = core::mem::take(relations)
        .into_iter()
        .partition(|r| within(&r.client, client) && within(&r.server, server));
    *relations = kept;
    released
}

/// How many relations this device has **granted** to the peer `client` belongs to.
fn granted_to(relations: &[Relation], client: &FeatureAddress) -> usize {
    relations
        .iter()
        .filter(|relation| !relation.held && relation.client.device == client.device)
        .count()
}

/// How many relations this device **holds** on the peer `server` belongs to.
fn held_on(relations: &[Relation], server: &FeatureAddress) -> usize {
    relations
        .iter()
        .filter(|relation| relation.held && relation.server.device == server.device)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spine::{device_address, feature_address, node_management};

    /// Nothing a peer can grow is unbounded: a peer that keeps asking from fresh client
    /// addresses is told it has had enough, rather than served until the memory runs out.
    #[test]
    fn a_peer_cannot_hold_more_relations_than_the_cap() {
        let heat_pump = device_address("i:67890", "HeatPump").unwrap();
        let cem = device_address("i:12345", "Cem").unwrap();
        let mut relations = Relations::new(BindingPolicy::MultiplePerFeature);

        for entity in 1..=MAX_RELATIONS_PER_PEER as u32 {
            let client = feature_address(&cem, &[entity], 1);
            relations
                .add_subscription(&client, &feature_address(&heat_pump, &[1], 1))
                .expect("within the cap");
            relations
                .add_binding(&client, &feature_address(&heat_pump, &[1], 1))
                .expect("within the cap");
        }
        let one_more = feature_address(&cem, &[99], 1);
        let server = feature_address(&heat_pump, &[1], 1);
        assert_eq!(
            relations.add_subscription(&one_more, &server),
            Err(ErrorNumber::Overload)
        );
        assert_eq!(
            relations.add_binding(&one_more, &server),
            Err(ErrorNumber::Overload)
        );

        // The cap is per peer: another device starts from nothing.
        let other = feature_address(&device_address("i:99999", "Other").unwrap(), &[1], 1);
        assert!(relations.add_subscription(&other, &server).is_ok());

        // And a relation that already exists is answered with its identifier, not refused.
        let first = feature_address(&cem, &[1], 1);
        assert!(relations.add_subscription(&first, &server).is_ok());
    }

    fn addresses() -> (FeatureAddress, FeatureAddress) {
        let control_box = device_address("i:12345", "ControlBox").unwrap();
        let heat_pump = device_address("i:67890", "HeatPump").unwrap();
        (
            feature_address(&control_box, &[1], 1),
            feature_address(&heat_pump, &[1], 1),
        )
    }

    /// NodeManagement refuses to be bound to.
    #[test]
    fn node_management_denies_bindings() {
        let (client, _) = addresses();
        let heat_pump = device_address("i:67890", "HeatPump").unwrap();
        let mut relations = Relations::default();
        assert_eq!(
            relations.add_binding(&client, &node_management(&heat_pump)),
            Err(ErrorNumber::CommandRejected)
        );
    }

    /// NodeManagement accepts subscriptions — that is how a peer
    /// learns of changes to the discovery data itself.
    #[test]
    fn node_management_accepts_subscriptions() {
        let (client, _) = addresses();
        let heat_pump = device_address("i:67890", "HeatPump").unwrap();
        let mut relations = Relations::default();
        assert!(
            relations
                .add_subscription(&client, &node_management(&heat_pump))
                .is_ok()
        );
    }

    /// Deleting a subscription that is not there is not an error.
    #[test]
    fn subscription_deletion_is_idempotent() {
        let (client, server) = addresses();
        let mut relations = Relations::default();
        assert!(relations.release_subscriptions(&client, &server).is_empty());
        relations.add_subscription(&client, &server).unwrap();
        assert_eq!(relations.release_subscriptions(&client, &server).len(), 1);
        assert!(relations.release_subscriptions(&client, &server).is_empty());
        assert!(!relations.is_subscribed(&client, &server));
    }

    /// SPINE 1.4.0 and LPC implementation guide §3.5: one binding partner per feature.
    #[test]
    fn a_second_client_cannot_bind_to_the_same_feature() {
        let (client, server) = addresses();
        let other = feature_address(&device_address("i:99999", "OtherCem").unwrap(), &[1], 1);

        let mut relations = Relations::default();
        relations.add_binding(&client, &server).unwrap();
        assert_eq!(
            relations.add_binding(&other, &server),
            Err(ErrorNumber::CommandRejected),
            "the first binder keeps the feature"
        );
        assert!(relations.is_bound(&client, &server));
        assert!(!relations.is_bound(&other, &server));
    }

    /// LPC implementation guide §3.5 (1.1.0): features one use case needs together are
    /// locked to one partner, so two energy managers racing cannot win one each.
    #[test]
    fn features_bound_together_go_to_one_partner() {
        let heat_pump = device_address("i:67890", "HeatPump").unwrap();
        let load_control = feature_address(&heat_pump, &[1], 1);
        let configuration = feature_address(&heat_pump, &[1], 2);

        let first = feature_address(&device_address("i:12345", "CemA").unwrap(), &[1], 1);
        let second = feature_address(&device_address("i:99999", "CemB").unwrap(), &[1], 1);

        let mut relations = Relations::default();
        relations.bind_together([load_control.clone(), configuration.clone()]);

        // The race the guide describes: A takes LoadControl, B goes for
        // DeviceConfiguration a moment later.
        relations.add_binding(&first, &load_control).unwrap();
        assert_eq!(
            relations.add_binding(&second, &configuration),
            Err(ErrorNumber::CommandRejected),
            "the group is A's now"
        );
        assert!(relations.add_binding(&first, &configuration).is_ok());
    }

    /// §3.8: the two bindings may come from different features of the same entity —
    /// which feature an actor writes from is its own business.
    #[test]
    fn one_entity_may_bind_a_group_from_two_of_its_features() {
        let heat_pump = device_address("i:67890", "HeatPump").unwrap();
        let load_control = feature_address(&heat_pump, &[1], 1);
        let configuration = feature_address(&heat_pump, &[1], 2);

        let cem = device_address("i:12345", "Cem").unwrap();
        let generic = feature_address(&cem, &[1], 1);
        let other = feature_address(&cem, &[1], 7);
        let elsewhere = feature_address(&cem, &[2], 1);

        let mut relations = Relations::default();
        relations.bind_together([load_control.clone(), configuration.clone()]);
        relations.add_binding(&generic, &load_control).unwrap();
        assert!(relations.add_binding(&other, &configuration).is_ok());
        assert_eq!(
            relations.add_binding(&elsewhere, &configuration),
            Err(ErrorNumber::CommandRejected),
            "a second entity of the same device is still a second entity"
        );
    }

    /// Where a feature carries entries for several use cases, the server may allow more
    /// than one binding and keep them apart itself.
    #[test]
    fn the_policy_can_allow_several_binding_partners() {
        let (client, server) = addresses();
        let other = feature_address(&device_address("i:99999", "OtherCem").unwrap(), &[1], 1);

        let mut relations = Relations::new(BindingPolicy::MultiplePerFeature);
        relations.add_binding(&client, &server).unwrap();
        assert!(relations.add_binding(&other, &server).is_ok());
        assert_eq!(relations.bindings().len(), 2);
    }

    #[test]
    fn identifiers_are_assigned_once_and_reused_on_a_repeat_request() {
        let (client, server) = addresses();
        let mut relations = Relations::default();
        let first = relations.add_binding(&client, &server).unwrap();
        assert_eq!(relations.add_binding(&client, &server), Ok(first));
        assert_eq!(relations.bindings().len(), 1);

        let subscription = relations.add_subscription(&client, &server).unwrap();
        assert_eq!(
            relations.add_subscription(&client, &server),
            Ok(subscription)
        );
    }

    #[test]
    fn subscribers_are_found_by_server_feature() {
        let (client, server) = addresses();
        let other = feature_address(&device_address("i:99999", "Display").unwrap(), &[1], 1);
        let elsewhere = feature_address(&device_address("i:67890", "HeatPump").unwrap(), &[1], 2);

        let mut relations = Relations::default();
        relations.add_subscription(&client, &server).unwrap();
        relations.add_subscription(&other, &server).unwrap();
        relations.add_subscription(&client, &elsewhere).unwrap();

        let subscribers: Vec<_> = relations.subscribers_of(&server).collect();
        assert_eq!(subscribers.len(), 2);
        assert_eq!(relations.subscribers_of(&elsewhere).count(), 1);
    }

    /// §7.3.4: without a feature a release covers the entity and its sub-entities, without
    /// an entity the whole device — and never anybody else's.
    #[test]
    fn a_release_covers_the_scope_it_names() {
        let peer = device_address("i:12345", "ControlBox").unwrap();
        let other = device_address("i:99999", "Other").unwrap();
        let ours = device_address("i:67890", "HeatPump").unwrap();
        let scope = |device: &crate::model::AddressDevice, entity: &[u32]| FeatureAddress {
            entity: (!entity.is_empty())
                .then(|| feature_address(device, entity, 0).entity.unwrap()),
            feature: None,
            ..feature_address(device, entity, 0)
        };
        let filled = || {
            let mut relations = Relations::new(BindingPolicy::MultiplePerFeature);
            for (client, server) in [(&[1][..], &[1][..]), (&[1, 2], &[1, 1]), (&[3], &[2])] {
                for device in [&peer, &other] {
                    let client = feature_address(device, client, 1);
                    let server = feature_address(&ours, server, 1);
                    relations.add_binding(&client, &server).unwrap();
                }
            }
            relations
        };

        let mut relations = filled();
        let released = relations.release_bindings(&scope(&peer, &[1]), &scope(&ours, &[1]));
        assert_eq!(released.len(), 2, "the entity and its sub-entity");
        assert_eq!(relations.bindings().len(), 4);

        let mut relations = filled();
        let released = relations.release_bindings(&scope(&peer, &[]), &scope(&ours, &[]));
        assert_eq!(released.len(), 3, "everything between the two devices");
        assert!(relations.bindings().iter().all(|b| b.concerns(&other)));
    }

    #[test]
    fn a_disconnect_drops_everything_belonging_to_the_peer() {
        let (client, server) = addresses();
        let mut relations = Relations::default();
        relations.add_binding(&client, &server).unwrap();
        relations.add_subscription(&client, &server).unwrap();

        relations.remove_device(&device_address("i:12345", "ControlBox").unwrap());
        assert!(relations.bindings().is_empty());
        assert!(relations.subscriptions().is_empty());
    }
}
