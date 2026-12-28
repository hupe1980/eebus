//! The SPINE engine: routing datagrams to and from the local device.
//!
//! Like the SHIP handshake, this is a state machine with no I/O. You hand it datagrams
//! and the current time; it tells you what to send, when to come back, and what
//! happened. That is what lets a whole conversation — discovery, binding, subscription,
//! a limit write and its acknowledgement — run in a unit test with a virtual clock.
//!
//! What the engine is responsible for:
//!
//! * **Validation.** A datagram whose header is incomplete is discarded in silence,
//!   because the SPINE implementation guide §2.1 says a reply would have nowhere to go.
//!   What passes has a source with a device and a destination that is completed with this
//!   one, so an address compares by equality everywhere behind that point.
//! * **Routing.** Addresses resolve to features of the [`LocalDevice`]; an address that
//!   names nothing is answered with `errorNumber` 4.
//! * **Permission.** A write without a binding is refused with `errorNumber` 9.
//! * **Acknowledgement.** Whether a `result` is owed, and what it says, follows the
//!   classifier table of §5.2.4.
//! * **Notification.** A local change is pushed to every subscriber.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use crate::model::{
    AddressDevice, BindingId, Cmd, CmdClassifier, CmdData, Datagram, FeatureAddress, Filter,
    Function, Header, MsgCounter, NodeManagementBindingData, NodeManagementBindingDataBindingEntry,
    NodeManagementBindingRequestCall, NodeManagementSubscriptionData,
    NodeManagementSubscriptionDataSubscriptionEntry, NodeManagementSubscriptionRequestCall,
    Payload, ResultData, SpecificationVersion, SubscriptionId,
};

use super::ack::{DEFAULT_MAX_RESPONSE_DELAY, ErrorNumber, owes_ack};
use super::address::{
    self, is_node_management, node_management, node_management_without_device, same_feature,
};
use super::counter::MsgCounterSource;
use super::device::{DeviceError, LocalDevice, LocalEntity, WriteApproval};
use super::discovery::{
    LocalUseCase, RemoteDevice, SPINE_VERSION, detailed_discovery, use_case_data,
};
use super::exchange::Exchange;
use super::relations::{BindingPolicy, Relation, Relations, within};
use crate::usecases::UseCaseDescriptor;

/// Something the application needs to know about.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SpineEvent {
    /// A peer's detailed discovery data arrived or changed.
    DiscoveryUpdated {
        /// The peer.
        device: AddressDevice,
    },
    /// A peer's use-case data arrived or changed.
    UseCasesUpdated {
        /// The peer.
        device: AddressDevice,
    },
    /// The engine discarded a peer's discovery data, requests and bindings.
    PeerRemoved {
        /// The device whose session ended or whose discovery record was evicted.
        device: AddressDevice,
    },
    /// A deferred write went unanswered long enough that the peer has stopped waiting.
    ///
    /// The application was handed a [`WriteRequest`] and never called
    /// [`accept_write`](Engine::accept_write) or
    /// [`reject_write`](Engine::reject_write). Its token no longer resolves, and nothing
    /// further will go to the peer — §5.2.5's maximum response delay has passed, so an
    /// answer now would arrive after the peer gave up.
    ///
    /// Under §14a EnWG this is worth logging rather than ignoring: a limit that was never
    /// decided is a limit that cannot be shown to have been honoured.
    WriteAbandoned {
        /// The token that will no longer resolve.
        token: WriteToken,
        /// The feature the write addressed.
        feature: FeatureAddress,
        /// The peer that is no longer waiting.
        from: FeatureAddress,
    },
    /// A peer wrote to one of this device's features, and the engine applied it.
    DataWritten {
        /// The feature that was written.
        feature: FeatureAddress,
        /// The peer that wrote it.
        from: FeatureAddress,
        /// The function that changed.
        function: Function,
    },
    /// A peer wrote to a feature whose writes the application decides on.
    ///
    /// Nothing has been stored and nothing has been answered. Call
    /// [`Engine::accept_write`] or [`Engine::reject_write`] with the token; until then
    /// the peer is waiting, and the maximum response delay of ten seconds is running.
    ///
    /// Boxed because it is by far the largest thing an event can carry, and every event
    /// queued behind it would otherwise be sized for it.
    WriteRequested(Box<WriteRequest>),
    /// A peer notified data this device is subscribed to.
    ///
    /// **Read [`resolved`](Self::DataNotified::resolved), not `data`**, for the same
    /// reason [`WriteRequested`](Self::WriteRequested) hands over both: a notification may
    /// be *partial*, and an omitted element then means *unchanged* rather than absent
    /// (SPINE IG §3.3). A measurement notified as a bare `number` with its `scale` left
    /// out is off by whatever the stored scale was.
    DataNotified {
        /// Whether the peer sent a partial or delete update. A fresh reader needs a
        /// complete initial snapshot before treating merged fields as current.
        is_partial: bool,
        /// The feature the data came from.
        feature: FeatureAddress,
        /// The payload, exactly as it arrived — a fragment, if the notification was
        /// partial.
        data: CmdData,
        /// What that function now holds: `data` merged into what this peer had sent
        /// before.
        resolved: CmdData,
    },
    /// A peer sent a restricted update that cannot be applied to what it sent before.
    ///
    /// Raised in place of [`DataNotified`](Self::DataNotified) and
    /// [`ReplyReceived`](Self::ReplyReceived), because there is no resolved state to report:
    /// the update selects entries this device has never been sent, or by a selector it
    /// cannot match. What is known of the function is now out of date, so the engine reads
    /// it whole, and [`ReplyReceived`](Self::ReplyReceived) brings it back.
    UpdateUnresolved {
        /// The feature the update came from.
        feature: FeatureAddress,
        /// The payload, exactly as it arrived.
        data: CmdData,
    },
    /// A reply to one of this device's reads arrived.
    ///
    /// A reply to a *partial* read is a fragment too (§5.3.4.5), so this carries both
    /// payloads for the same reason [`DataNotified`](Self::DataNotified) does.
    ReplyReceived {
        /// Whether the peer sent a partial or delete update. A fresh reader needs a
        /// complete initial snapshot before treating merged fields as current.
        is_partial: bool,
        /// The feature that replied.
        feature: FeatureAddress,
        /// The payload, exactly as it arrived.
        data: CmdData,
        /// What that function now holds: `data` merged into what this peer had sent
        /// before.
        resolved: CmdData,
    },
    /// A request this device sent was acknowledged, positively or not.
    ResultReceived {
        /// The counter of the request this answers.
        request: MsgCounter,
        /// What the peer reported.
        error: ErrorNumber,
    },
    /// A peer was granted a binding on one of this device's features.
    ///
    /// The LPC implementation guide §3.8 turns this into a decision point: an energy
    /// manager may expose several entities, and which of them is actually in control is
    /// only settled once the bindings arrive.
    BindingGranted {
        /// The peer feature that asked.
        client: FeatureAddress,
        /// The local feature it may now write.
        server: FeatureAddress,
    },
    /// A peer released a binding, one event for each its call covered.
    ///
    /// Either partner may (§7.3.1 rule 6): the client is the peer's feature where this
    /// device granted the binding, and this device's own where it held one on the peer.
    BindingReleased {
        /// The feature that may no longer write.
        client: FeatureAddress,
        /// The feature it could write.
        server: FeatureAddress,
    },
    /// A peer was granted a subscription to one of this device's features.
    SubscriptionGranted {
        /// The peer feature that asked.
        client: FeatureAddress,
        /// The local feature it now watches.
        server: FeatureAddress,
    },
    /// A peer released a subscription, one event for each its call covered.
    ///
    /// The client is this device's own feature where it is the peer that stops notifying.
    SubscriptionReleased {
        /// The feature that is no longer notified.
        client: FeatureAddress,
        /// The feature it watched.
        server: FeatureAddress,
    },
    /// A request went unanswered, and is being sent again ([`RETRY_SCHEDULE`]).
    ///
    /// Informational: the request is still live and its acknowledgement still arrives under
    /// the counter the caller was handed. It exists for the implementation guide §2.6.4 —
    /// "notify the user about degraded states" — which needs the degradation visible before
    /// it is permanent.
    RequestRetried {
        /// The counter of the request being retried.
        request: MsgCounter,
        /// Where it is being sent.
        destination: FeatureAddress,
        /// Which retry this is, counting from one.
        attempt: usize,
    },
    /// A request stayed unanswered through the whole of [`RETRY_SCHEDULE`].
    ///
    /// The implementation guide §2.6.1 distinguishes this from a refusal: a refusal is a
    /// completed exchange, and silence is an unresponsive peer. The escalation path is
    /// exhausted by the time this is raised, so an actor may safely release whatever it
    /// held for this request.
    ///
    /// §2.6.2's last step, closing the SHIP connection, is the application's: an engine
    /// owns none, and §2.6.4 says one unresponsive use case is not a reason to drop a
    /// connection carrying others.
    RequestTimedOut {
        /// The counter of the request that went unanswered.
        request: MsgCounter,
        /// Where it was sent.
        destination: FeatureAddress,
    },
}

/// A peer's write, waiting on the application's decision.
///
/// Carried by [`SpineEvent::WriteRequested`]. Resolve it with [`Engine::accept_write`] or
/// [`Engine::reject_write`], naming the [`token`](Self::token).
#[derive(Clone, Debug, PartialEq)]
pub struct WriteRequest {
    /// Identifies this write when resolving it.
    pub token: WriteToken,
    /// The `msgCounter` of the write, which the acknowledgement will reference.
    ///
    /// Under §14a EnWG the pair — this counter and the answer that names it — is the
    /// operator's evidence that a limit was received and applied (LPC implementation
    /// guide §4.1.5), so an application that has to keep a record needs it here.
    pub request: MsgCounter,
    /// The feature that was written.
    pub feature: FeatureAddress,
    /// The peer that wrote it.
    pub from: FeatureAddress,
    /// What the peer sent, with every entry naming the stored entry it applies to.
    ///
    /// This is the record of what was *asked for*, which under §14a EnWG is half of the
    /// evidence, and it is what says *which* entries the write addresses: a peer that
    /// selects them with a filter instead of identifying them has the identifiers filled
    /// in here. To decide what those entries become, use [`resolved`](Self::resolved).
    pub data: CmdData,
    /// What the function would hold if this write were accepted: [`data`](Self::data)
    /// merged into what is stored.
    ///
    /// A partial write carries only what changed and an omitted element means *unchanged*
    /// (SPINE IG §3.3), so `data` alone does not describe the state the peer is asking
    /// for — a limit update that adjusts only `value` leaves `isLimitActive` out, and
    /// reading that as `false` turns a curtailment into a release back to full power.
    /// Decide with both: `data` for the entries addressed, `resolved` for their values.
    pub resolved: CmdData,
    /// Whether the write is partial.
    pub partial: bool,
    /// Whether the write is a delete.
    pub delete: bool,
}

/// Whether a command produced an answer now, or handed the decision to the application.
enum CmdOutcome {
    Answer(ErrorNumber),
    Deferred,
}

/// Identifies a write whose acceptance the application has yet to decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WriteToken(u64);

/// Why [`Engine::accept_write`] could not do what the application decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WriteError {
    /// The token names no write that is still waiting: it was resolved already, abandoned
    /// after the peer stopped waiting ([`SpineEvent::WriteAbandoned`]), or never issued.
    #[error("the token names no write that is still waiting for a decision")]
    UnknownToken,
    /// The application accepted, and the feature could not store the result. The peer has
    /// been answered with this error rather than with an acknowledgement.
    #[error("the accepted write could not be stored: {0}")]
    NotStored(#[from] super::device::FeatureError),
}

/// A write that has been reported and not yet resolved.
#[derive(Clone, Debug)]
struct DeferredWrite {
    token: WriteToken,
    feature: FeatureAddress,
    peer: FeatureAddress,
    data: CmdData,
    exchange: Exchange,
    reference: MsgCounter,
    ack_request: bool,
    /// When the peer stops waiting for an answer (§5.2.5, the maximum response delay).
    deadline: Duration,
}

/// Merges a §7.5.4 runtime update into the use cases a peer announced before.
///
/// Entries are addressed by `(address, actor)`, which is what §7.5.2 keys them by — "the
/// Actor SHALL be denoted in the Element `nodeManagementUseCaseData.useCaseInformation.
/// actor`", one entry per actor per entity. The address is compared as the peer sent it,
/// including *absent*: a peer that names no address has one `useCaseInformation` per
/// actor, and a peer that names one has one per (entity, actor). Both are consistent
/// within a peer, which is all this needs.
///
/// `removing` is a `cmdClassifier: delete`. §7.5.4 does not say how a use case is
/// withdrawn — the implementation guide §2.2 has a *client* actor set
/// `useCaseAvailable: false` instead — but a delete unambiguously names entries to drop,
/// and the alternative reading, which the generic path would take, is "I play no use cases
/// at all".
fn merge_use_cases(
    stored: &mut crate::model::NodeManagementUseCaseData,
    update: &crate::model::NodeManagementUseCaseData,
    removing: bool,
) {
    use crate::model::NodeManagementUseCaseDataUseCaseInformation as Information;

    let key = |entry: &Information| (entry.address.clone(), entry.actor.clone());
    let mut held = stored.use_case_information.take().unwrap_or_default();

    for entry in update.use_case_information.iter().flatten() {
        if entry.actor.is_none() {
            // Nothing to address: §7.5.2 makes the actor the one element that says which
            // entry this is, and an entry without one can neither replace nor remove.
            continue;
        }
        let at = held.iter().position(|other| key(other) == key(entry));
        match (removing, at) {
            (true, Some(index)) => {
                held.remove(index);
            }
            (true, None) => {}
            (false, Some(index)) => held[index] = entry.clone(),
            // The peer decides how many actors it announces, so the list it can make this
            // device hold is bounded the same way a notified list is.
            (false, None) if held.len() < super::device::MAX_LIST_ENTRIES => {
                held.push(entry.clone());
            }
            (false, None) => {}
        }
    }

    stored.use_case_information = Some(held);
}

/// Marks every entity and feature a payload names as removed.
///
/// What a `cmdClassifier: delete` on detailed discovery has to mean. §7.1.5 does not use
/// one — it prescribes `lastStateChange: removed` inside a notify — but a peer that sends
/// one is unambiguously saying "these are gone", and the alternative reading, which the
/// generic delete path would take, is "I have no entities at all".
fn mark_removed(data: &mut crate::model::NodeManagementDetailedDiscoveryData) {
    use crate::model::NetworkManagementStateChange::Removed;
    for entry in data.entity_information.iter_mut().flatten() {
        if let Some(description) = entry.description.as_mut() {
            description.last_state_change = Some(Removed);
        }
    }
    for entry in data.feature_information.iter_mut().flatten() {
        if let Some(description) = entry.description.as_mut() {
            description.last_state_change = Some(Removed);
        }
    }
}

/// The staggered retry of the SPINE implementation guide §2.6.2.
///
/// > If a peer is considered unresponsive (timeout), the device SHOULD implement a
/// > staggered retry mechanism rather than immediately dropping the connection.
///
/// These are delays *before* each retry rather than response deadlines: an answer is awaited
/// for the peer's `maxResponseDelay` (§5.2.5.3) first, ten seconds unless it says otherwise.
/// The first retry therefore goes out thirty seconds after the request, as the guide has it
/// and `TC_SPINE_DDISC_002` measures it, and [`SpineEvent::RequestTimedOut`] gives up after a
/// little over twenty minutes.
pub const RETRY_SCHEDULE: [Duration; 3] = [
    Duration::from_secs(20),
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
];

/// What a [`Pending`] request's deadline is counting down to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Awaiting {
    /// A transmission is in flight and the peer has until the deadline to answer it.
    Answer,
    /// The peer did not answer, and the next retry goes out at the deadline.
    Retry,
}

/// A request this device sent and is still waiting on.
///
/// A *request* outlives the transmissions that carry it. SPINE has no retransmission of its
/// own, and §5.2.3.1 has every message carry a `msgCounter` its sender has not used
/// before, so each retry goes out under a counter of its own while the request keeps the
/// first as its name. That is what makes §2.6.2's escalation path invisible to a caller.
#[derive(Clone, Debug)]
struct Pending {
    /// The counter the caller was handed, and the request's identity for its whole life.
    request: MsgCounter,
    /// Every counter this request has gone out under, oldest first.
    ///
    /// An answer to an earlier attempt is still an answer: a peer that was merely slow
    /// rather than absent replies to the transmission it saw, and dropping that reply
    /// because a retry has since gone out would turn a working exchange into a timeout.
    transmissions: Vec<MsgCounter>,
    destination: FeatureAddress,
    /// The datagram to send again, its `msgCounter` rewritten for each attempt.
    datagram: Datagram,
    /// How many retries have gone out. Zero is the original transmission.
    retries: usize,
    deadline: Duration,
    awaiting: Awaiting,
}

#[derive(Clone, Debug)]
struct RemoteFunction {
    feature: FeatureAddress,
    data: CmdData,
    /// A full value has been received, and every update since then was applied to it.
    complete: bool,
}

/// What this device knows about one peer.
#[derive(Clone, Debug)]
struct Peer {
    remote: RemoteDevice,
    /// The merged state of every function this peer has sent, newest last.
    ///
    /// A partial notification is a fragment, and reading a fragment needs the value it is
    /// a fragment *of*. See [`MAX_REMOTE_FUNCTIONS`].
    data: Vec<RemoteFunction>,
    /// The peer's detailed discovery document, merged by §7.1.5's rules.
    ///
    /// Deliberately not in `data`. Two reasons, and each on its own would be enough:
    /// the generic partial merge cannot address this function's entries — it replaces
    /// `entityInformation` wholesale, so a conformant update naming one entity would take
    /// every other entity with it — and the table above evicts, which would leave the next
    /// fragment merging into nothing and the device tree replaced by whatever that
    /// fragment happened to carry. What bounds this one is
    /// [`MAX_LIST_ENTRIES`](super::device::MAX_LIST_ENTRIES), inside the merge.
    ///
    /// Held as a `CmdData` so that [`Engine::remote_data`] can hand it back like any other
    /// merged function; it is always the `NodeManagementDetailedDiscoveryData` alternative.
    discovery: CmdData,
    /// The peer's use-case document, merged by §7.5.4's rules.
    ///
    /// Outside the table for the same two reasons discovery is. Its entries are keyed by
    /// `(address, actor)` and the *address is optional on the wire* — absent from every
    /// SPINE 1.1.1 peer in `tests/fixtures/devices` — so the generic identifier merge
    /// cannot address them and replaces the list instead. §7.5.4 lets a device
    /// "add/remove/modify one or more use cases" at runtime and says a device that uses
    /// use-case discovery "should always subscribe" to it, so a partial update is a shape
    /// this has to survive rather than a curiosity.
    use_cases: CmdData,
}

/// How many of a peer's functions one engine keeps the merged state of.
///
/// SPINE lets a server notify a *partial* update, and the implementation guide §3.2.2 asks
/// clients to subscribe rather than poll — so a fragment is the normal shape a measurement
/// arrives in, and an omitted `scale` means "the one you already have". Somebody has to
/// hold that value, and holding it once in the engine is what stops every use case holding
/// it differently.
///
/// The peer chooses how many functions it sends, so the table is bounded and the
/// least-recently-updated entry is evicted. A function whose state has been evicted starts
/// its next merge from empty, which is the same position the very first notification is in;
/// the number is far above what a real device notifies — the largest use case here watches
/// four functions on two features.
pub const MAX_REMOTE_FUNCTIONS: usize = 32;

/// How many requests one engine waits on at a time.
///
/// [`RETRY_SCHEDULE`] keeps an unanswered request for twenty minutes, and each entry holds
/// the datagram it may have to send again, so this is a memory budget rather than a count —
/// the one to revisit first on a device with tighter limits than this crate assumes.
///
/// It is grown by *this* device rather than by a peer, so reaching the cap means the
/// application is asking faster than the peers are answering. The oldest request is given
/// up on and reported through [`SpineEvent::RequestTimedOut`] — the same event it would
/// have raised on its own a little later.
pub const MAX_PENDING_REQUESTS: usize = 64;

/// How many peers one engine tracks.
///
/// A SPINE device on a home network talks to a handful of others; the cap exists because
/// a peer's device address arrives in the header of every datagram, and a node that
/// allocated an entry for each one it was told about would grow without bound on the word
/// of whoever is on the wire. SHIP's own connection limit is ten.
pub const MAX_PEERS: usize = 32;

/// How many writes may be waiting on the application at once.
///
/// A deferred write is memory the *peer* allocates: it writes, the engine raises
/// [`SpineEvent::WriteRequested`], and the entry lives until the application answers. An
/// application that is slow — or a peer that writes faster than any application could
/// answer — must not be able to grow that queue without bound on a device with a few
/// kilobytes to spare.
///
/// Sixteen is far more than a use case produces: LPC writes one limit at a time, and the
/// implementation guide's own rate limit is one write per five minutes. Reaching this cap
/// means something is wrong on the wire, and the answer is `errorNumber` 3 — overload —
/// which is exactly what §5.2.5 defines it for.
pub const MAX_DEFERRED_WRITES: usize = 16;

/// The SPINE engine of one device.
#[derive(Debug)]
pub struct Engine {
    device: LocalDevice,
    relations: Relations,
    use_cases: Vec<LocalUseCase>,
    counters: MsgCounterSource,
    peers: Vec<Peer>,
    outbox: VecDeque<Datagram>,
    events: VecDeque<SpineEvent>,
    pending: Vec<Pending>,
    deferred: Vec<DeferredWrite>,
    next_token: u64,
    max_response_delay: Duration,
}

impl Engine {
    /// An engine serving `device`.
    pub fn new(device: LocalDevice) -> Self {
        Self {
            device,
            relations: Relations::new(BindingPolicy::SinglePerFeature),
            use_cases: Vec::new(),
            counters: MsgCounterSource::default(),
            peers: Vec::new(),
            outbox: VecDeque::new(),
            events: VecDeque::new(),
            pending: Vec::new(),
            deferred: Vec::new(),
            next_token: 1,
            max_response_delay: DEFAULT_MAX_RESPONSE_DELAY,
        }
    }

    /// Declares that an entity plays a use case, implementing what it requires.
    ///
    /// The scenarios announced are the ones the specification does not leave optional. A
    /// device that implements optional scenarios too has to say so — see
    /// [`add_use_case_scenarios`](Self::add_use_case_scenarios) — because a peer decides
    /// what to ask for from this list, and will not look for what is not in it.
    ///
    /// Subscribers are told, so an entity added while peers are connected can be given its use
    /// cases afterwards. [`set_scenarios`](Self::set_scenarios) changes one that is declared.
    pub fn add_use_case(
        &mut self,
        entity: impl Into<Vec<u32>>,
        feature: u32,
        descriptor: &'static UseCaseDescriptor,
    ) {
        self.declare(LocalUseCase::new(entity, feature, descriptor));
    }

    /// Declares that an entity plays a use case, implementing exactly these scenarios.
    ///
    /// Numbers the use case does not define for this actor are dropped rather than
    /// announced: `useCaseScenarioSupport` is what a peer plans against, and a scenario
    /// that does not exist would send it looking for functions nobody serves.
    pub fn add_use_case_scenarios(
        &mut self,
        entity: impl Into<Vec<u32>>,
        feature: u32,
        descriptor: &'static UseCaseDescriptor,
        scenarios: &[u32],
    ) {
        self.declare(LocalUseCase::new(entity, feature, descriptor).with_scenarios(scenarios));
    }

    fn declare(&mut self, use_case: LocalUseCase) {
        self.use_cases.push(use_case);
        // A notification awaits no answer, so no deadline is reckoned from the time.
        self.notify_use_cases(Duration::ZERO);
    }

    /// The use cases this device's entities play, including the ones withdrawn for now.
    pub fn use_cases(&self) -> &[LocalUseCase] {
        &self.use_cases
    }

    /// Changes the scenarios an entity supports for a use case while peers are connected,
    /// and tells subscribers (§7.5.4).
    ///
    /// With no scenarios the use case is withdrawn: peers no longer see it, the entity and
    /// its data stay, and a later call resumes it. Returns whether anything changed; an
    /// unchanged list notifies nobody, and neither does a use case the entity was never
    /// declared to play.
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use eebus::prelude::*;
    /// # use eebus::usecases::lpc;
    /// # let mut device = LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem)?;
    /// # device.add_entity(LocalEntity::new([1], EntityType::HeatPumpAppliance))?;
    /// # let mut engine = Engine::new(device);
    /// # let now = Duration::ZERO;
    /// engine.add_use_case([1], 1, &lpc::CONTROLLABLE_SYSTEM);
    ///
    /// assert!(engine.set_scenarios(&[1], &lpc::CONTROLLABLE_SYSTEM, &[], now));
    /// assert!(engine.set_scenarios(&[1], &lpc::CONTROLLABLE_SYSTEM, &[1, 2, 3, 4], now));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn set_scenarios(
        &mut self,
        entity: &[u32],
        descriptor: &'static UseCaseDescriptor,
        scenarios: &[u32],
        now: Duration,
    ) -> bool {
        self.change_use_case(entity, descriptor, now, |use_case| {
            use_case.scenarios = use_case.defined(scenarios);
        })
    }

    /// States whether a client actor can act now, and tells subscribers.
    ///
    /// Sent as `useCaseAvailable`. Only a client actor has it (SPINE implementation guide
    /// §2.2): for a server actor nothing changes, and
    /// [`set_scenarios`](Self::set_scenarios) is the call. Returns whether anything changed.
    pub fn set_available(
        &mut self,
        entity: &[u32],
        descriptor: &'static UseCaseDescriptor,
        available: bool,
        now: Duration,
    ) -> bool {
        matches!(descriptor.role, crate::usecases::ActorRole::Client)
            && self.change_use_case(entity, descriptor, now, |use_case| {
                use_case.available = available;
            })
    }

    fn change_use_case(
        &mut self,
        entity: &[u32],
        descriptor: &UseCaseDescriptor,
        now: Duration,
        change: impl Fn(&mut LocalUseCase),
    ) -> bool {
        let mut changed = false;
        for use_case in self.use_cases.iter_mut().filter(|played| {
            played.entity == entity
                && played.descriptor.name == descriptor.name
                && played.descriptor.actor == descriptor.actor
        }) {
            let before = use_case.clone();
            change(use_case);
            changed |= *use_case != before;
        }
        if changed {
            self.notify_use_cases(now);
        }
        changed
    }

    /// The local device.
    pub fn device(&self) -> &LocalDevice {
        &self.device
    }

    /// The local device, for publishing data.
    pub fn device_mut(&mut self) -> &mut LocalDevice {
        &mut self.device
    }

    /// Adds an entity while peers are connected, and tells them (§7.1.5).
    ///
    /// [`LocalDevice::add_entity`] changes the model; this also announces the change, and
    /// the two are worth keeping apart — a device built before the first connection has
    /// nobody to tell.
    ///
    /// The announcement is a **partial notify** of
    /// `nodeManagementDetailedDiscoveryData` carrying this entity with
    /// `lastStateChange: added` and all of its features, which is what rule 5 asks for.
    /// Every subscriber of the primary NodeManagement instance gets it; a peer that never
    /// subscribed is told nothing, which is the specification's shape — discovery is
    /// subscribed to, not pushed.
    pub fn add_entity(&mut self, entity: LocalEntity, now: Duration) -> Result<(), DeviceError> {
        let address = entity.address().to_vec();
        self.device.add_entity(entity)?;
        let entity = self.device.entity(&address).expect("just added").clone();
        let data = super::discovery::entities_added(&[entity]);
        self.notify_discovery_change(data, now);
        Ok(())
    }

    /// Changes an entity's features while peers are connected, and tells them (§7.1.5
    /// rule 6).
    ///
    /// `change` adds, removes or redeclares features, and subscribers are notified of
    /// exactly the ones that are different afterwards, each with its own
    /// `lastStateChange`. A change of stored data is not a change of the entity, and
    /// announces nothing.
    ///
    /// The bindings and subscriptions of a removed feature go with it, and so do the use
    /// cases anchored on it.
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use eebus::prelude::*;
    /// # let mut device = LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem)?;
    /// # device.add_entity(LocalEntity::new([1], EntityType::HeatPumpAppliance))?;
    /// # let mut engine = Engine::new(device);
    /// engine.modify_entity(
    ///     &[1],
    ///     |entity| entity.add_feature(LocalFeature::new(1, FeatureType::Measurement, Role::Server)),
    ///     Duration::ZERO,
    /// )??;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`DeviceError::UnknownEntity`] where there is nothing at `address`; `change` has then
    /// not run.
    pub fn modify_entity<R>(
        &mut self,
        address: &[u32],
        change: impl FnOnce(&mut LocalEntity) -> R,
        now: Duration,
    ) -> Result<R, DeviceError> {
        let entity = self
            .device
            .entity_mut(address)
            .ok_or(DeviceError::UnknownEntity)?;
        let before = super::discovery::feature_descriptions(entity);
        let result = change(entity);
        let Some((data, removed)) = super::discovery::entity_modified(entity, before) else {
            return Ok(result);
        };

        for feature in &removed {
            let scope = self.device.address_of(address, *feature);
            self.relations.remove_within(&scope);
        }
        let announced = self.use_cases.len();
        self.use_cases
            .retain(|played| played.entity != address || !removed.contains(&played.feature));
        self.notify_discovery_change(data, now);
        if self.use_cases.len() != announced {
            self.notify_use_cases(now);
        }
        Ok(result)
    }

    /// Asks a peer to tell this device when its entities or use cases change.
    ///
    /// One subscription covers both: §7.4.1 permits a subscription only "on a whole
    /// feature", and detailed discovery and use-case discovery are two functions of the
    /// same primary NodeManagement instance. §7.5.4 asks for it in as many words — "a
    /// device that uses use case discovery **should always subscribe** to use case
    /// discovery" — and §7.1.5 gives it teeth: a peer's *departing* entity is announced
    /// only to subscribers, so a node that never asks can watch a car drive away and never
    /// hear about it.
    ///
    /// The peer's device address has to be known, which it is once the opening reads have
    /// been answered — the two reads of [`start_discovery`](Self::start_discovery) are
    /// addressed without one, so this cannot be folded into them.
    /// [`Hub`](crate::runtime::Hub) does it for you when it raises
    /// [`PeerDiscovered`](crate::runtime::HubEvent::PeerDiscovered).
    ///
    /// A peer may decline (§7.4.1 rule 3), and the refusal arrives as a
    /// [`SpineEvent::ResultReceived`] like any other. Nothing else changes: discovery
    /// still works, it is only the *changes* that go unheard.
    pub fn subscribe_to_discovery(&mut self, peer: &AddressDevice, now: Duration) -> MsgCounter {
        let ours = node_management(self.device.address());
        let theirs = node_management(peer);
        self.request_subscription(&ours, &theirs, now)
    }

    /// Removes an entity while peers are connected, and tells them (§7.1.5).
    ///
    /// Three things happen, and leaving out any of them leaves a peer holding something
    /// this device can no longer honour:
    ///
    /// 1. The entity and everything beneath it go from the model
    ///    ([`LocalDevice::remove_entity`]).
    /// 2. Every binding and subscription naming one of their features is released, and so
    ///    is every use case that entity announced. A subscription to a feature that is
    ///    gone would be a notification addressed to nothing.
    /// 3. Subscribers are sent a partial notify with `lastStateChange: removed` and no
    ///    `featureInformation`, per rule 4 — and, where the entity announced use cases, a
    ///    fresh `nodeManagementUseCaseData` as well.
    ///
    /// Returns what was removed, the named entity first.
    ///
    /// **This is the one message an arrival is not.** A peer learns of a new entity from
    /// any discovery re-read; it learns of a *departure* only from a device that sends
    /// this, because a merged discovery document cannot shrink on its own. EVCC scenario 8
    /// — the car that drove away — is unobservable without it, in this crate and in a
    /// simulator built on it alike.
    pub fn remove_entity(
        &mut self,
        address: &[u32],
        now: Duration,
    ) -> Result<Vec<LocalEntity>, DeviceError> {
        let removed = self.device.remove_entity(address)?;

        let device = self.device.address().clone();
        self.relations.remove_within(&FeatureAddress {
            device: Some(device),
            entity: Some(super::device::entity_addresses(address)),
            feature: None,
        });
        let announced = self.use_cases.len();
        self.use_cases
            .retain(|played| !played.entity.starts_with(address));

        let data = super::discovery::entities_removed(&removed);
        self.notify_discovery_change(data, now);
        if self.use_cases.len() != announced {
            self.notify_use_cases(now);
        }
        Ok(removed)
    }

    /// Re-sends the use cases this device plays, whole: a partial update can only add.
    fn notify_use_cases(&mut self, now: Duration) {
        let source = node_management(self.device.address());
        self.notify(&source, &Function::NodeManagementUseCaseData, now);
    }

    /// Sends one §7.1.5 change to every subscriber of the primary NodeManagement feature.
    ///
    /// Partial, because rule 3 says unchanged entities stay out and a full document would
    /// say nothing about what *went*: a receiver merging a shorter document into a longer
    /// one keeps the difference. Rule 2 asks for a restricted function exchange for
    /// exactly that reason.
    fn notify_discovery_change(
        &mut self,
        data: crate::model::NodeManagementDetailedDiscoveryData,
        now: Duration,
    ) {
        let source = super::address::node_management(self.device.address());
        let subscribers: Vec<FeatureAddress> =
            self.relations.subscribers_of(&source).cloned().collect();
        for subscriber in subscribers {
            let counter = self.counters.next();
            self.send(
                Datagram {
                    header: Some(self.header(
                        &source,
                        &subscriber,
                        counter,
                        CmdClassifier::Notify,
                        false,
                        None,
                    )),
                    payload: Some(Payload {
                        cmd: Some(vec![
                            Cmd::with_data(CmdData::NodeManagementDetailedDiscoveryData(
                                data.clone(),
                            ))
                            .with_filter(Filter::partial()),
                        ]),
                    }),
                },
                None,
                now,
            );
        }
    }

    /// The bindings and subscriptions held.
    pub fn relations(&self) -> &Relations {
        &self.relations
    }

    /// Declares that these features belong to one use case and share a binding partner.
    ///
    /// See [`Relations::bind_together`]: it is what stops two energy managers each
    /// winning one half of the pair LPC needs, after which neither can run the use case.
    pub fn bind_features_together(&mut self, features: impl IntoIterator<Item = FeatureAddress>) {
        self.relations.bind_together(features);
    }

    /// Replaces the binding policy, for a device whose features carry entries belonging
    /// to several use cases with different controllers (LPC IG §3.5).
    pub fn set_binding_policy(&mut self, policy: BindingPolicy) {
        self.relations.set_policy(policy);
    }

    /// What this device knows about a peer.
    pub fn peer(&self, device: &AddressDevice) -> Option<&RemoteDevice> {
        self.peers
            .iter()
            .find(|p| p.remote.address.as_ref() == Some(device))
            .map(|p| &p.remote)
    }

    /// Every peer this device has discovered.
    pub fn peers(&self) -> impl Iterator<Item = &RemoteDevice> {
        self.peers.iter().map(|p| &p.remote)
    }

    /// The next datagram to send.
    pub fn poll_transmit(&mut self) -> Option<Datagram> {
        self.outbox.pop_front()
    }

    /// The request a datagram this device sent belongs to, while it is unanswered.
    ///
    /// Every retry goes out under a counter of its own ([`RETRY_SCHEDULE`]), and the peer
    /// answers whichever transmission it saw. This maps any of them to the counter the
    /// caller was handed.
    pub fn request_for(&self, transmission: MsgCounter) -> Option<MsgCounter> {
        self.pending
            .iter()
            .find(|p| p.transmissions.contains(&transmission))
            .map(|p| p.request)
    }

    /// Stops retrying an obsolete request and drops its queued transmissions.
    ///
    /// Transmissions already taken by [`poll_transmit`](Self::poll_transmit) cannot be
    /// recalled. An unknown counter changes nothing.
    pub fn cancel_request(&mut self, request: MsgCounter) {
        if let Some(index) = self.pending.iter().position(|p| p.request == request) {
            let pending = self.pending.remove(index);
            self.discard_transmissions(&pending);
        }
    }

    /// Has a request end with [`SpineEvent::RequestTimedOut`] after its first response
    /// deadline. For an actor whose message is out of date by the time of a retry, and which
    /// therefore writes it anew on the same [`RETRY_SCHEDULE`].
    pub(crate) fn expect_first_answer(&mut self, request: MsgCounter) {
        if let Some(pending) = self.pending.iter_mut().find(|p| p.request == request) {
            pending.retries = RETRY_SCHEDULE.len();
        }
    }

    fn discard_transmissions(&mut self, pending: &Pending) {
        self.outbox.retain(|datagram| {
            !datagram
                .header
                .as_ref()
                .and_then(|h| h.msg_counter)
                .is_some_and(|counter| pending.transmissions.contains(&counter))
        });
    }

    /// The next thing that happened.
    pub fn poll_event(&mut self) -> Option<SpineEvent> {
        self.events.pop_front()
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    ///
    /// Both kinds of deadline are folded in: a request this device is waiting on, and a
    /// write it has put to the application and not been answered about. The second one
    /// matters more than it looks — a device that only ever *serves* writes has no
    /// requests outstanding, so leaving the deferred writes out reported "no deadline",
    /// nothing ever called [`handle_timeout`](Self::handle_timeout), and the queue that
    /// [`MAX_DEFERRED_WRITES`] bounds filled up and stayed full.
    pub fn poll_timeout(&self) -> Option<Duration> {
        self.pending
            .iter()
            .map(|p| p.deadline)
            .chain(self.deferred.iter().map(|w| w.deadline))
            .min()
    }

    /// Retries requests that went unanswered, and gives up on the ones that stay that way.
    ///
    /// The escalation path is [`RETRY_SCHEDULE`]. A request whose response deadline passes
    /// is re-sent after a growing delay rather than abandoned, so a lost datagram recovers
    /// on its own and [`SpineEvent::RequestTimedOut`] is reserved for the peer that answers
    /// none of the attempts.
    pub fn handle_timeout(&mut self, now: Duration) {
        let mut still_pending = Vec::with_capacity(self.pending.len());
        let mut abandoned = Vec::new();
        let due: Vec<Pending> = core::mem::take(&mut self.pending);
        for mut request in due {
            if now < request.deadline {
                still_pending.push(request);
                continue;
            }
            match request.awaiting {
                // The peer did not answer in time. §2.6.2 waits rather than retrying at
                // once: an immediate retry against a peer that is busy or gone is what
                // "clog the network" names.
                Awaiting::Answer => match RETRY_SCHEDULE.get(request.retries) {
                    Some(delay) => {
                        request.awaiting = Awaiting::Retry;
                        request.deadline = now.saturating_add(*delay);
                        still_pending.push(request);
                    }
                    None => abandoned.push(request),
                },
                // The delay has run out: the same request, under a counter of its own.
                Awaiting::Retry => {
                    let counter = self.counters.next();
                    request.retries += 1;
                    request.transmissions.push(counter);
                    if let Some(header) = request.datagram.header.as_mut() {
                        header.msg_counter = Some(counter);
                    }
                    request.awaiting = Awaiting::Answer;
                    request.deadline =
                        now.saturating_add(self.response_delay_of(&request.destination));
                    self.outbox.push_back(request.datagram.clone());
                    self.events.push_back(SpineEvent::RequestRetried {
                        request: request.request,
                        destination: request.destination.clone(),
                        attempt: request.retries,
                    });
                    still_pending.push(request);
                }
            }
        }
        self.pending = still_pending;
        for request in abandoned {
            self.discard_transmissions(&request);
            self.events.push_back(SpineEvent::RequestTimedOut {
                request: request.request,
                destination: request.destination,
            });
        }

        // A write the application never decided. The peer stopped waiting a long time
        // ago — §5.2.5's maximum response delay is ten seconds — so holding the entry
        // buys nothing and holding all of them is how a queue grows without bound. The
        // application is told the decision is no longer wanted, and the token it holds
        // stops resolving.
        self.abandon_writes(|write| now >= write.deadline);
    }

    // ---- sending ---------------------------------------------------------------

    /// Runs the opening exchange of a fresh connection: who are you, and what do you do?
    ///
    /// Every SHIP connection starts the same way, and it is the same two reads every time:
    /// `nodeManagementDetailedDiscoveryData` for the peer's device, entities and features,
    /// and `nodeManagementUseCaseData` for the actors it plays. Until both have come back
    /// there is nothing to bind to and nothing to subscribe to — the addresses a use case
    /// needs are in the first reply and the use case itself is in the second.
    ///
    /// [`runtime::Hub`](crate::runtime::Hub) calls this for you when a connection opens.
    /// **This is the supported way for an application that owns its own [`Engine`]** —
    /// a driver that has to be testable without a socket, a different transport, a
    /// gateway — to run the same opening exchange. There is nothing else to reproduce:
    /// call it once per connection, and route the two replies back in.
    ///
    /// Both reads are addressed *without* a device part, which the SPINE implementation
    /// guide §2.7 permits for exactly this message and no other: the peer's device address
    /// is what the answer contains, so it cannot be in the question. That makes it
    /// meaningful only on a connection whose far end is a single peer — which is what a
    /// SHIP connection is. Use [`discover`](Self::discover) where the address is already
    /// known, as it is on a reconnection.
    ///
    /// Returns the two `msgCounter`s, in that order, so a caller can tell the replies from
    /// anything else it has outstanding.
    ///
    /// ```
    /// use core::time::Duration;
    /// use eebus::prelude::*;
    ///
    /// let mut device = LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem)?;
    /// device.add_entity(LocalEntity::new([1], EntityType::HeatPumpAppliance))?;
    /// let mut engine = Engine::new(device);
    ///
    /// // A connection just opened. Ask what is on the other end of it.
    /// let [discovery, use_cases] = engine.start_discovery(Duration::ZERO);
    /// assert_ne!(discovery, use_cases);
    ///
    /// // Two datagrams to put on the wire, and nothing else queued.
    /// assert!(engine.poll_transmit().is_some());
    /// assert!(engine.poll_transmit().is_some());
    /// assert!(engine.poll_transmit().is_none());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn start_discovery(&mut self, now: Duration) -> [MsgCounter; 2] {
        self.discovery_reads(&node_management_without_device(), now)
    }

    /// The opening exchange, addressed to a peer whose device address is already known.
    ///
    /// The same two reads as [`start_discovery`](Self::start_discovery), for the case the
    /// guide's §2.7 exception does not cover: re-reading a peer that announced a change,
    /// or a transport that carries more than one peer.
    pub fn discover(&mut self, peer: &AddressDevice, now: Duration) -> [MsgCounter; 2] {
        self.discovery_reads(&node_management(peer), now)
    }

    fn discovery_reads(&mut self, destination: &FeatureAddress, now: Duration) -> [MsgCounter; 2] {
        let source = node_management(self.device().address());
        [
            self.read(
                destination,
                &source,
                Function::NodeManagementDetailedDiscoveryData,
                now,
            ),
            self.read(
                destination,
                &source,
                Function::NodeManagementUseCaseData,
                now,
            ),
        ]
    }

    /// Reads a function from a peer.
    pub fn read(
        &mut self,
        destination: &FeatureAddress,
        source: &FeatureAddress,
        function: Function,
        now: Duration,
    ) -> MsgCounter {
        self.read_filtered(destination, source, function, Vec::new(), now)
    }

    /// Reads *part* of a function from a peer (§5.3.4.5).
    ///
    /// A **selector** says which entries, an **elements filter** which of their fields.
    /// The specification asks for this in two places by name, and both are questions a
    /// client wants to ask a large device without pulling its whole tree across:
    ///
    /// * §7.1.3, partial detailed discovery — "where is your `LoadControl` feature?" is a
    ///   few hundred bytes rather than every entity a heat pump has.
    /// * §7.5.3, partial use-case discovery — "do you play the Controllable System?"
    ///   Every device that supports it "SHALL support the selectors `actor` and
    ///   `useCaseName`".
    ///
    /// The peer answers with a subset marked partial, and the engine merges it into what
    /// that peer has already said — so asking a narrow question does not discard the answer
    /// to a wide one. A peer that does not announce `read.partial` for the function
    /// answers `errorNumber` 8 instead, which is why
    /// [`RemoteFeature::supports_partial_read`](super::RemoteFeature::supports_partial_read)
    /// is worth asking first.
    ///
    /// ```
    /// # use core::time::Duration;
    /// # use eebus::prelude::*;
    /// use eebus::model::{Filter, FilterSelectors, NodeManagementUseCaseDataSelectors,
    ///     NodeManagementUseCaseDataSelectorsUseCaseInformation, UseCaseActor};
    /// # let device = LocalDevice::new("i:1", "Cem", DeviceType::EnergyManagementSystem)?;
    /// # let mut engine = Engine::new(device);
    /// # let peer = eebus::spine::device_address("i:2", "HeatPump")?;
    /// # let theirs = eebus::spine::node_management(&peer);
    /// # let ours = eebus::spine::node_management(engine.device().address());
    /// let only_controllable_systems = Filter::partial().select(
    ///     FilterSelectors::NodeManagementUseCaseDataSelectors(
    ///         NodeManagementUseCaseDataSelectors {
    ///             use_case_information: Some(NodeManagementUseCaseDataSelectorsUseCaseInformation {
    ///                 actor: Some(UseCaseActor::from("ControllableSystem")),
    ///                 ..Default::default()
    ///             }),
    ///         },
    ///     ),
    /// );
    /// engine.read_filtered(
    ///     &theirs,
    ///     &ours,
    ///     Function::NodeManagementUseCaseData,
    ///     vec![only_controllable_systems],
    ///     Duration::ZERO,
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// An empty `filters` is a whole-function read, which is what [`read`](Self::read) is.
    pub fn read_filtered(
        &mut self,
        destination: &FeatureAddress,
        source: &FeatureAddress,
        function: Function,
        filters: Vec<Filter>,
        now: Duration,
    ) -> MsgCounter {
        let counter = self.counters.next();
        let mut cmd = Cmd::read(function);
        for filter in filters {
            cmd = cmd.with_filter(filter);
        }
        self.send(
            Datagram {
                header: Some(self.header(
                    source,
                    destination,
                    counter,
                    CmdClassifier::Read,
                    false,
                    None,
                )),
                payload: Some(Payload {
                    cmd: Some(vec![cmd]),
                }),
            },
            Some((destination.clone(), counter)),
            now,
        );
        counter
    }

    /// Writes to a peer's feature, asking for an acknowledgement.
    ///
    /// A write always requests one: the acknowledgement is the only thing that tells the
    /// sender whether the peer accepted, and under §14a it is also the evidence the
    /// operator has to be able to produce.
    pub fn write(
        &mut self,
        destination: &FeatureAddress,
        source: &FeatureAddress,
        data: CmdData,
        partial: bool,
        now: Duration,
    ) -> MsgCounter {
        let filters = if partial {
            alloc::vec![Filter::partial()]
        } else {
            Vec::new()
        };
        self.write_filtered(destination, source, data, filters, now)
    }

    /// Writes to a peer's feature with filters of the caller's choosing.
    ///
    /// What [`write`](Self::write) cannot express: a command that **withdraws** an
    /// element and writes new data in the same breath. A partial write can only ever set
    /// elements, because an absent element means "unchanged" — so removing one takes a
    /// `delete` filter, and LPC §3.4.1.4 gives the worked example of doing both at once:
    ///
    /// > Special care must be taken by the Actor Energy Guard in case a previous limit
    /// > WITH the Element endTime set is overwritten with a new limit WITHOUT the Element
    /// > endTime. […] the Energy Guard has to delete the old endTime Element with a
    /// > partial delete command (that can be part of the write command that includes the
    /// > new limit).
    ///
    /// Filters are applied in the order given, so the delete comes first and the partial
    /// update after it. One command, one acknowledgement, and no window in which the peer
    /// holds a limit with neither the old duration nor the new value.
    pub fn write_filtered(
        &mut self,
        destination: &FeatureAddress,
        source: &FeatureAddress,
        data: CmdData,
        filters: Vec<Filter>,
        now: Duration,
    ) -> MsgCounter {
        let counter = self.counters.next();
        let mut cmd = Cmd::with_data(data);
        for filter in filters {
            cmd = cmd.with_filter(filter);
        }
        self.send(
            Datagram {
                header: Some(self.header(
                    source,
                    destination,
                    counter,
                    CmdClassifier::Write,
                    true,
                    None,
                )),
                payload: Some(Payload {
                    cmd: Some(vec![cmd]),
                }),
            },
            Some((destination.clone(), counter)),
            now,
        );
        counter
    }

    /// Notifies every subscriber of a local feature that its data changed.
    ///
    /// The SPINE implementation guide §2.4 asks implementations to keep this quiet:
    /// notifying unchanged data, or notifying a volatile measurement every few
    /// milliseconds, can overload an energy manager talking to a dozen devices. The
    /// engine sends what it is told to; the rate limiting belongs to the caller, which
    /// knows what "changed enough" means for its data.
    pub fn notify(&mut self, feature: &FeatureAddress, function: &Function, now: Duration) {
        // NodeManagement's own functions are computed rather than stored — the same
        // rule [`handle_read`](Self::handle_read) follows. Reading only the stored data
        // here made a subscription to NodeManagement unserviceable: it is granted, the
        // peer waits for the entity list to change, and no notification can ever be
        // built for it (§7.1.3, §7.3.2, §7.4.2).
        let node_management = is_node_management(feature);
        let stored = self
            .device
            .resolve(feature)
            .and_then(|f| f.data(function))
            .cloned();
        if !node_management && stored.is_none() {
            return;
        }
        let subscribers: Vec<FeatureAddress> =
            self.relations.subscribers_of(feature).cloned().collect();

        for subscriber in subscribers {
            // The relation tables are tailored to their recipient (§7.4.3), so a
            // NodeManagement notification is built per subscriber rather than once. The
            // other two functions of this feature — detailed and use-case discovery —
            // are the same for everybody, and cost one clone each.
            let data = if node_management {
                match self.node_management_data(function, subscriber.device.as_ref()) {
                    Some(data) => Some(data),
                    None => stored.clone(),
                }
            } else {
                stored.clone()
            };
            let Some(data) = data else {
                continue;
            };
            let counter = self.counters.next();
            self.send(
                Datagram {
                    header: Some(self.header(
                        feature,
                        &subscriber,
                        counter,
                        CmdClassifier::Notify,
                        false,
                        None,
                    )),
                    payload: Some(Payload {
                        cmd: Some(vec![Cmd::with_data(data)]),
                    }),
                },
                None,
                now,
            );
        }
    }

    /// Asks a peer for a binding on one of its features.
    pub fn request_binding(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
        now: Duration,
    ) -> MsgCounter {
        let call = CmdData::NodeManagementBindingRequestCall(NodeManagementBindingRequestCall {
            binding_request: Some(
                crate::model::NodeManagementBindingRequestCallBindingRequest {
                    client_address: Some(client.clone()),
                    server_address: Some(server.clone()),
                    server_feature_type: self.peer_feature_type(server).or_else(|| {
                        self.device
                            .resolve(server)
                            .map(|f| f.feature_type().clone())
                    }),
                },
            ),
        });
        self.call(call, server, now)
    }

    /// Asks a peer for a subscription to one of its features.
    pub fn request_subscription(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
        now: Duration,
    ) -> MsgCounter {
        let call =
            CmdData::NodeManagementSubscriptionRequestCall(NodeManagementSubscriptionRequestCall {
                subscription_request: Some(
                    crate::model::NodeManagementSubscriptionRequestCallSubscriptionRequest {
                        client_address: Some(client.clone()),
                        server_address: Some(server.clone()),
                        server_feature_type: self.peer_feature_type(server).or_else(|| {
                            self.device
                                .resolve(server)
                                .map(|f| f.feature_type().clone())
                        }),
                    },
                ),
            });
        self.call(call, server, now)
    }

    /// Sends a call to the peer's primary NodeManagement instance.
    ///
    /// The SPINE implementation guide §2.3 fixes the addressing: a binding or
    /// subscription request goes to entity 0, feature 0, and should come from ours.
    fn call(&mut self, data: CmdData, server: &FeatureAddress, now: Duration) -> MsgCounter {
        let counter = self.counters.next();
        let source = address::node_management(self.device.address());
        let destination = match &server.device {
            Some(device) => address::node_management(device),
            None => address::node_management_without_device(),
        };
        self.send(
            Datagram {
                header: Some(self.header(
                    &source,
                    &destination,
                    counter,
                    CmdClassifier::Call,
                    true,
                    None,
                )),
                payload: Some(Payload {
                    cmd: Some(vec![Cmd::with_data(data)]),
                }),
            },
            Some((destination, counter)),
            now,
        );
        counter
    }

    fn peer_feature_type(&self, address: &FeatureAddress) -> Option<crate::model::FeatureType> {
        let device = address.device.as_ref()?;
        let remote = self.peer(device)?;
        let path = address::entity_path(address);
        remote
            .entity(&path)?
            .features
            .iter()
            .find(|f| f.address.feature == address.feature)
            .map(|f| f.feature_type.clone())
    }

    fn send(
        &mut self,
        datagram: Datagram,
        awaiting: Option<(FeatureAddress, MsgCounter)>,
        now: Duration,
    ) {
        if let Some((destination, counter)) = awaiting {
            let deadline = now.saturating_add(self.response_delay_of(&destination));
            // The oldest first, so that what is dropped is what was closest to being
            // given up on anyway.
            while self.pending.len() >= MAX_PENDING_REQUESTS {
                let oldest = self.pending.remove(0);
                self.discard_transmissions(&oldest);
                self.events.push_back(SpineEvent::RequestTimedOut {
                    request: oldest.request,
                    destination: oldest.destination,
                });
            }
            self.pending.push(Pending {
                request: counter,
                transmissions: alloc::vec![counter],
                destination,
                // Kept so §2.6.2's retry is the *same* request rather than a new one the
                // peer has no reason to connect to the first.
                datagram: datagram.clone(),
                retries: 0,
                deadline,
                awaiting: Awaiting::Answer,
            });
        }
        self.outbox.push_back(datagram);
    }

    /// How long to wait for an answer from `destination`.
    ///
    /// §5.2.5.3 lets a feature announce a `maxResponseDelay` longer than the ten-second
    /// default in its detailed discovery, and a client is meant to honour it. Ignoring it
    /// reports a conformant peer as unresponsive — which the implementation guide §2.6.1
    /// distinguishes from a refusal precisely because §2.6.2's staggered retry follows the
    /// first and not the second. So the guess would not merely be wrong; it would retry
    /// against a peer that is answering as fast as it said it would.
    fn response_delay_of(&self, destination: &FeatureAddress) -> Duration {
        destination
            .device
            .as_ref()
            .and_then(|device| self.peer(device))
            .and_then(|remote| remote.feature_at(destination))
            .and_then(|feature| feature.max_response_delay)
            .unwrap_or(self.max_response_delay)
    }

    /// Fills in the device part of an address of this device, which a peer may leave out.
    ///
    /// Done once, on the way in: what is routed, stored and answered from there on carries
    /// a complete address.
    fn local_address(&self, addressed: &FeatureAddress) -> FeatureAddress {
        FeatureAddress {
            device: Some(self.device.address().clone()),
            ..addressed.clone()
        }
    }

    fn header(
        &self,
        source: &FeatureAddress,
        destination: &FeatureAddress,
        counter: MsgCounter,
        classifier: CmdClassifier,
        ack_request: bool,
        reference: Option<MsgCounter>,
    ) -> Header {
        Header {
            specification_version: Some(SpecificationVersion::from(SPINE_VERSION)),
            address_source: Some(source.clone()),
            address_destination: Some(destination.clone()),
            msg_counter: Some(counter),
            msg_counter_reference: reference,
            cmd_classifier: Some(classifier),
            ack_request: ack_request.then_some(true),
            ..Default::default()
        }
    }

    // ---- receiving -------------------------------------------------------------

    /// Processes a received datagram.
    ///
    /// Returns `false` when the datagram was discarded without a response, which the
    /// implementation guide §2.1 requires for a malformed or incomplete header: there is
    /// no reliable place to send an error, so silence is the only safe answer.
    ///
    /// The **source has to name its device**. A peer in simple mode may leave that out
    /// (Protocol Specification §5.2.2.1), and it is then the peer at the other end of the
    /// connection the datagram arrived on — which only the transport knows, so the
    /// transport fills it in. [`Hub`](crate::runtime::Hub) does.
    ///
    /// Counters are not judged. §5.2.3.1 has a receiver process a datagram whose counter
    /// is lower than the last one, since that is what a restarted peer looks like, and a
    /// SHIP connection delivers in order and once.
    pub fn handle_datagram(&mut self, datagram: &Datagram, now: Duration) -> bool {
        let Some(header) = &datagram.header else {
            return false;
        };
        let (Some(counter), Some(classifier), Some(source)) = (
            header.msg_counter,
            header.cmd_classifier,
            header.address_source.as_ref(),
        ) else {
            return false;
        };
        let Some(destination) = header.address_destination.as_ref() else {
            return false;
        };

        // Every reply goes back to `source`, and the peer record, the relations and the
        // § 14a audit entry are all filed under its device. One that names none, or none
        // this node can key on, is a header §2.1 has discarded in silence.
        //
        // So is one that names *this* device. Two devices sharing a vendor and serial
        // produce it without malice; a peer can also choose it, and an answer would then go
        // to an impostor or in a circle. `Hub` knows which socket it arrived on and closes
        // that.
        let Some(sender) = source.device.as_ref().filter(|device| {
            address::is_usable_device_address(device.as_str()) && *device != self.device.address()
        }) else {
            return false;
        };

        // Implementation guide §2.5: a version string that does not match the pattern,
        // or a major this implementation does not speak, is refused. `TC_SPINE_COMP_006`
        // calls that the recommended behaviour — answering a datagram whose header
        // cannot be trusted is how a peer ends up acting on a misread limit.
        let version =
            super::version::check(header.specification_version.as_ref().map(|v| v.as_str()));
        if !version.is_acceptable() {
            if owes_ack(classifier, true, ErrorNumber::General) {
                self.send_result(source, destination, counter, ErrorNumber::General, now);
            }
            return false;
        }

        // §7.1.1.5: a datagram addressed to another device is not ours to serve.
        // Enhanced-mode routing, where a node forwards on another's behalf, is not
        // implemented, so `errorNumber` 5 — destination unreachable — is the truth.
        if let Some(device) = &destination.device
            && device != self.device.address()
        {
            if owes_ack(classifier, true, ErrorNumber::DestinationUnreachable) {
                self.send_result(
                    source,
                    destination,
                    counter,
                    ErrorNumber::DestinationUnreachable,
                    now,
                );
            }
            return false;
        }
        let destination = &self.local_address(destination);
        self.peer_entry(sender);

        let ack_request = header.ack_request.unwrap_or(false);
        let reference = header.msg_counter_reference;
        let mut error = ErrorNumber::None;
        let mut deferred = false;

        // SPINE §5.3.2: "each instance of a payload element SHALL contain exactly one
        // cmd instance". Several are refused whole rather than executed in part, because
        // one acknowledgement cannot report two outcomes; none asked for nothing, and
        // acknowledging that would report a write the peer never made.
        let mut commands = datagram.payload.iter().flat_map(|p| p.cmd.iter().flatten());
        match (commands.next(), commands.next()) {
            (Some(cmd), None) => {
                match self.handle_cmd(
                    cmd,
                    source,
                    destination,
                    classifier,
                    counter,
                    reference,
                    ack_request,
                    now,
                ) {
                    CmdOutcome::Deferred => deferred = true,
                    CmdOutcome::Answer(outcome) if !outcome.is_success() => error = outcome,
                    CmdOutcome::Answer(_) => {}
                }
            }
            (Some(_), Some(_)) => error = ErrorNumber::General,
            (None, _) => {
                if matches!(
                    classifier,
                    CmdClassifier::Read | CmdClassifier::Write | CmdClassifier::Call
                ) {
                    error = ErrorNumber::General;
                }
            }
        }

        // A deferred write is answered when the application decides, not now.
        if !deferred && owes_ack(classifier, ack_request, error) {
            self.send_result(source, destination, counter, error, now);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_cmd(
        &mut self,
        cmd: &Cmd,
        source: &FeatureAddress,
        destination: &FeatureAddress,
        classifier: CmdClassifier,
        counter: MsgCounter,
        reference: Option<MsgCounter>,
        ack_request: bool,
        now: Duration,
    ) -> CmdOutcome {
        match classifier {
            CmdClassifier::Read => {
                CmdOutcome::Answer(self.handle_read(cmd, source, destination, counter, now))
            }
            CmdClassifier::Write => {
                self.handle_write(cmd, source, destination, counter, ack_request, now)
            }
            CmdClassifier::Call => CmdOutcome::Answer(self.handle_call(cmd, source, destination)),
            CmdClassifier::Reply | CmdClassifier::Notify => {
                self.resolve_pending(reference, source);
                CmdOutcome::Answer(self.handle_incoming_data(
                    cmd,
                    source,
                    destination,
                    classifier,
                    now,
                ))
            }
            CmdClassifier::Result => {
                self.handle_result(cmd, reference, source);
                CmdOutcome::Answer(ErrorNumber::None)
            }
        }
    }

    /// Clears the request a response answers, so it does not later time out.
    ///
    /// `msgCounterReference` is what ties the two together (`TC_SPINE_DATA_004`); a
    /// response without one cannot be matched and leaves the request to expire.
    ///
    /// **And it has to come from the peer the request went to.** `msgCounter` is
    /// allocated per *engine*, not per peer, so a device on the same LAN — paired but
    /// misbehaving, or simply confused — can otherwise name a counter belonging to a
    /// conversation with somebody else and have its answer filed under that request.
    /// Under §14a EnWG that is an acknowledgement attributed to a limit it never
    /// answered. The one address that may be absent is the opening discovery read's,
    /// which §2.7 permits precisely because a SHIP connection has one peer on it.
    fn resolve_pending(
        &mut self,
        reference: Option<MsgCounter>,
        from: &FeatureAddress,
    ) -> Option<Pending> {
        let reference = reference?;
        let index = self.pending.iter().position(|p| {
            p.transmissions.contains(&reference)
                && p.destination
                    .device
                    .as_ref()
                    .is_none_or(|peer| Some(peer) == from.device.as_ref())
        })?;
        let pending = self.pending.remove(index);
        if pending.retries > 0 {
            // A late answer to the original send can cross a retry still in the outbox.
            self.discard_transmissions(&pending);
        }
        Some(pending)
    }

    fn handle_read(
        &mut self,
        cmd: &Cmd,
        source: &FeatureAddress,
        destination: &FeatureAddress,
        counter: MsgCounter,
        now: Duration,
    ) -> ErrorNumber {
        // A read names the function it wants in either of two ways: the explicit `function`
        // element, or an empty instance of the data element. `spine-go`, and therefore most
        // of the deployed base, sends only the second.
        let function = match cmd.function.clone() {
            Some(function) => function,
            None => match &cmd.data {
                Some(data) => Function::from(data.key()),
                // Neither, or a data element of a function this device has never heard of.
                None => return ErrorNumber::CommandNotSupported,
            },
        };

        // §5.3.4.4: a read considers at most one filter. Two would have to be combined,
        // and the specification does not say how, so the honest answer is number 8.
        let mut filters = cmd.filter.iter().flatten();
        let filter = filters.next();
        if filters.next().is_some() {
            return ErrorNumber::RestrictedExchangeNotSupported;
        }

        // NodeManagement is resolved like any other feature — it *is* one — so a function
        // it does not declare is refused rather than answered with an empty payload. Only
        // its data differs: discovery, the use-case table and the two relation tables are
        // computed rather than stored (§7.1.3, §7.3.2, §7.4.2, §7.5.3).
        let Some(feature) = self.device.resolve(destination) else {
            return ErrorNumber::DestinationUnknown;
        };
        let (stored, partial_offered) = match feature.function(&function) {
            None => return ErrorNumber::CommandNotSupported,
            Some(entry) if !entry.operations.read => {
                return ErrorNumber::CommandNotSupported;
            }
            Some(entry) => {
                let operations = entry.operations;
                let stored = entry.data.clone();
                let computed = if is_node_management(destination) {
                    self.node_management_data(&function, source.device.as_ref())
                } else {
                    None
                };
                (computed.or(stored), operations.read_partial)
            }
        };

        // The function exists but holds nothing yet. An empty payload of the right
        // function is a truthful answer, and it is an answer: a read left unanswered
        // makes the peer wait out its whole response deadline for no reason.
        let Some(data) = stored.or_else(|| CmdData::empty(function.as_str())) else {
            return ErrorNumber::CommandNotSupported;
        };

        let (data, partial) = match filter {
            None => (data, false),
            Some(_) if !partial_offered => {
                return ErrorNumber::RestrictedExchangeNotSupported;
            }
            Some(filter) => {
                let selectors = filter.selectors.as_deref().unwrap_or_default();
                match data.restrict(selectors, filter.elements.as_ref()) {
                    Ok(data) => (data, true),
                    Err(error) => return error.error_number(),
                }
            }
        };

        let mut reply = Cmd::with_data(data);
        if partial {
            // §5.3.4.5: a partial reply says so, so the client knows the answer is a
            // subset rather than the whole function.
            reply = reply.with_filter(Filter::partial());
        }

        let reply_counter = self.counters.next();
        self.send(
            Datagram {
                header: Some(self.header(
                    destination,
                    source,
                    reply_counter,
                    CmdClassifier::Reply,
                    false,
                    Some(counter),
                )),
                payload: Some(Payload {
                    cmd: Some(vec![reply]),
                }),
            },
            None,
            now,
        );
        ErrorNumber::None
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_write(
        &mut self,
        cmd: &Cmd,
        source: &FeatureAddress,
        destination: &FeatureAddress,
        counter: MsgCounter,
        ack_request: bool,
        now: Duration,
    ) -> CmdOutcome {
        let Some(data) = cmd.data.clone() else {
            return CmdOutcome::Answer(ErrorNumber::General);
        };
        let Some(feature) = self.device.resolve(destination) else {
            return CmdOutcome::Answer(ErrorNumber::DestinationUnknown);
        };
        // `TC_SPINE_BIND_002`: a write without a binding is refused — **where the feature
        // requires one**. The test case says so ("if the target feature requires a binding
        // (e.g. LoadControl)") and §7.3 says why: "some feature types define requirements
        // for binding". Refusing every unbound write instead would make the whole HVAC
        // family unusable, since CDT, CDSF, CRHT, CRCT, CRHSF and CRCSF each say "Binding
        // SHOULD NOT be used for this Scenario" — the setpoint write a conformant
        // Configuration Appliance sends carries no binding and never will.
        if feature.write_binding() == crate::spine::WriteBinding::Required
            && !self.relations.is_bound(source, destination)
        {
            return CmdOutcome::Answer(ErrorNumber::BindingRequired);
        }

        let function = Function::from(data.key());
        let exchange = Exchange::of(cmd);
        // A write the feature would refuse regardless is refused now, rather than put to
        // the application only to be turned down.
        let (data, resolved) = match feature.preview_write(&exchange, data) {
            Ok(preview) => preview,
            Err(e) => return CmdOutcome::Answer(e.error_number()),
        };

        if feature.write_approval() == WriteApproval::Deferred {
            // The queue is the peer's to fill and the application's to drain. A peer that
            // writes faster than the application answers is told it is being turned away
            // rather than silently costing memory.
            if self.deferred.len() >= MAX_DEFERRED_WRITES {
                return CmdOutcome::Answer(ErrorNumber::Overload);
            }
            // The peer waits as long as this feature announced it might take, which is
            // the same figure §5.2.5.3 put in discovery — so a feature that said it needs
            // a minute is not abandoned after ten seconds.
            let decision_window = feature
                .max_response_delay()
                .unwrap_or(self.max_response_delay);
            let token = WriteToken(self.next_token);
            self.next_token += 1;
            let (partial, delete) = (exchange.partial, !exchange.deletes.is_empty());
            self.deferred.push(DeferredWrite {
                token,
                feature: destination.clone(),
                peer: source.clone(),
                data: data.clone(),
                exchange,
                reference: counter,
                ack_request,
                deadline: now.saturating_add(decision_window),
            });
            self.events
                .push_back(SpineEvent::WriteRequested(Box::new(WriteRequest {
                    token,
                    request: counter,
                    feature: destination.clone(),
                    from: source.clone(),
                    data,
                    resolved,
                    partial,
                    delete,
                })));
            return CmdOutcome::Deferred;
        }

        let stored = self
            .device
            .resolve_mut(destination)
            .expect("resolved a moment ago")
            .set_data(resolved);
        if let Err(e) = stored {
            return CmdOutcome::Answer(e.error_number());
        }
        self.events.push_back(SpineEvent::DataWritten {
            feature: destination.clone(),
            from: source.clone(),
            function: function.clone(),
        });
        // §7.4: a subscriber asked to be told when this feature's data changes, and a peer's
        // write is a change. Without this a client that subscribed instead of polling —
        // which the use-case implementation guide §3.2.2 asks it to do — would never learn
        // what the write did.
        self.notify(destination, &function, now);
        CmdOutcome::Answer(ErrorNumber::None)
    }

    /// Applies a deferred write and acknowledges it.
    ///
    /// ```ignore
    /// SpineEvent::WriteRequested(write) => {
    ///     match use_case.decide(&write.resolved) {
    ///         Accept => engine.accept_write(write.token, now),
    ///         Reject => engine.reject_write(write.token, ErrorNumber::CommandRejected, now),
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// The application's *decision* is to accept; whether the engine can then *store* the
    /// write is a second question, and the two can disagree — the merged list would exceed
    /// [`MAX_LIST_ENTRIES`](super::MAX_LIST_ENTRIES), say. When they do, the peer has been
    /// answered with the error, **not** with an acknowledgement, and this says so: a use
    /// case that had already moved its state machine and written "accepted" into a §14a
    /// record would otherwise be holding evidence of an acknowledgement that never went
    /// out. An unknown token — already resolved, abandoned, or never issued — is
    /// [`WriteError::UnknownToken`].
    pub fn accept_write(&mut self, token: WriteToken, now: Duration) -> Result<(), WriteError> {
        self.finish_write(token, None, now)
    }

    /// Whether an application decision can still answer this request.
    pub(crate) fn can_answer_write(&self, token: WriteToken, now: Duration) -> bool {
        self.deferred
            .iter()
            .any(|write| write.token == token && now < write.deadline)
    }

    /// Resolve this pending write against the application's current state. A snapshot
    /// taken when it was queued may predate an earlier write's decision or a timer.
    pub(crate) fn resolve_pending_write(
        &self,
        token: WriteToken,
        current: CmdData,
    ) -> Option<CmdData> {
        let write = self.deferred.iter().find(|write| write.token == token)?;
        write.exchange.resolve(Some(&current), &write.data).ok()
    }

    /// Accepts a deferred write, and stores what the *application* decided rather than
    /// what the peer sent.
    ///
    /// For a function whose document belongs to the application rather than to the peer
    /// that wrote into it. [OHPCF](crate::usecases::ohpcf) is the shape:
    /// `smartEnergyManagementPsData` is one value rather than a list SPINE can address
    /// entries within, so a partial write — which Table 10 makes **mandatory** for that
    /// use case — replaces the compressor's whole `alternatives` element with the CEM's
    /// two-field fragment. Accepting it and storing that leaves the feature publishing a
    /// compressor with no power value and no interrupt options, and §7.4.1 then notifies
    /// every subscriber of it, the writer included.
    ///
    /// So the application hands back the document the write *results in*, and that is what
    /// is stored and notified. One notification, and it says what the device now is.
    ///
    /// ```no_run
    /// # use core::time::Duration;
    /// # use eebus::spine::{Engine, SpineEvent};
    /// # use eebus::usecases::ohpcf::Flexibility;
    /// # fn example(engine: &mut Engine, compressor: &mut Flexibility, event: SpineEvent, now: Duration) {
    /// if let SpineEvent::WriteRequested(write) = event {
    ///     match compressor.apply(&write.resolved, now) {
    ///         // The compressor's own document, not the fragment that produced it.
    ///         Ok(_) => { let _ = engine.accept_write_with(write.token, compressor.data(now), now); }
    ///         Err(refused) => { engine.reject_write(write.token, refused.error_number(), now); }
    ///     }
    /// }
    /// # }
    /// ```
    ///
    /// The peer is acknowledged exactly as [`accept_write`](Self::accept_write)
    /// acknowledges it: what it asked for was accepted, and what the device now holds is
    /// what it notifies. `data` has to be the same function the write addressed, or the
    /// store is refused and the peer answered with an error.
    pub fn accept_write_with(
        &mut self,
        token: WriteToken,
        data: CmdData,
        now: Duration,
    ) -> Result<(), WriteError> {
        self.finish_write(token, Some(data), now)
    }

    fn finish_write(
        &mut self,
        token: WriteToken,
        replacement: Option<CmdData>,
        now: Duration,
    ) -> Result<(), WriteError> {
        let Some(write) = self.take_deferred(token) else {
            return Err(WriteError::UnknownToken);
        };
        let function = Function::from(write.data.key());
        let outcome = match (self.device.resolve_mut(&write.feature), replacement) {
            (None, _) => Err(super::device::FeatureError::UnknownFunction),
            // The application's own document replaces what is stored outright: it is the
            // result of the write, not a fragment to merge into one.
            (Some(feature), Some(data)) if data.key() == write.data.key() => {
                feature.set_data(data).map(|_| ())
            }
            (Some(_), Some(_)) => Err(super::device::FeatureError::UnknownFunction),
            (Some(feature), None) => feature
                .resolve_write(&write.exchange, &write.data)
                .and_then(|resolved| feature.set_data(resolved))
                .map(|_| ()),
        };

        let error = match &outcome {
            Ok(()) => {
                self.events.push_back(SpineEvent::DataWritten {
                    feature: write.feature.clone(),
                    from: write.peer.clone(),
                    function: function.clone(),
                });
                self.notify(&write.feature, &function, now);
                ErrorNumber::None
            }
            Err(e) => e.error_number(),
        };
        self.answer_deferred(
            &write.peer,
            &write.feature,
            write.reference,
            write.ack_request,
            error,
            now,
        );
        outcome.map_err(WriteError::NotStored)
    }

    /// Refuses a deferred write, storing nothing and reporting `error`.
    ///
    /// `ErrorNumber::CommandRejected` is the one a use case means when it declines a
    /// value it cannot follow — LPC's NACK.
    ///
    /// Returns whether the token named a write still waiting; a refusal of a write that was
    /// already resolved or abandoned changes nothing.
    pub fn reject_write(&mut self, token: WriteToken, error: ErrorNumber, now: Duration) -> bool {
        let Some(write) = self.take_deferred(token) else {
            return false;
        };
        let error = if error.is_success() {
            // A refusal that reports success would tell the peer its limit was applied.
            ErrorNumber::CommandRejected
        } else {
            error
        };
        self.answer_deferred(
            &write.peer,
            &write.feature,
            write.reference,
            write.ack_request,
            error,
            now,
        );
        true
    }

    fn take_deferred(&mut self, token: WriteToken) -> Option<DeferredWrite> {
        let index = self.deferred.iter().position(|w| w.token == token)?;
        Some(self.deferred.remove(index))
    }

    fn answer_deferred(
        &mut self,
        peer: &FeatureAddress,
        feature: &FeatureAddress,
        reference: MsgCounter,
        ack_request: bool,
        error: ErrorNumber,
        now: Duration,
    ) {
        if owes_ack(CmdClassifier::Write, ack_request, error) {
            self.send_result(peer, feature, reference, error, now);
        }
    }

    /// The two ends of a relation a peer *requests*: a client of its own, a server of ours.
    ///
    /// The payload names them, but the peer that sent the datagram is the one SHIP
    /// authenticated, and the two have to agree. A call naming a client on another device
    /// would let one paired peer grant itself a relation in another's name.
    fn requested_ends(
        &self,
        sender: Option<&AddressDevice>,
        client: Option<&FeatureAddress>,
        server: Option<&FeatureAddress>,
    ) -> Result<(FeatureAddress, FeatureAddress), ErrorNumber> {
        let (Some(client), Some(server)) = (client, server) else {
            return Err(ErrorNumber::General);
        };
        if client.device.is_some() && client.device.as_ref() != sender {
            return Err(ErrorNumber::CommandRejected);
        }
        let client = FeatureAddress {
            device: sender.cloned(),
            ..client.clone()
        };
        if self.device.resolve(server).is_none() {
            return Err(ErrorNumber::DestinationUnknown);
        }
        Ok((client, self.local_address(server)))
    }

    /// The two ends of the relations a peer *releases*, each a feature or a scope (§7.3.4).
    ///
    /// Either partner may release, so the client may be on either device. One missing device
    /// is the partner of the one that is named, and with both missing the sender is the
    /// client. A relation with a third device is nobody's to release but its own partners'.
    fn released_ends(
        &self,
        sender: Option<&AddressDevice>,
        client: Option<&FeatureAddress>,
        server: Option<&FeatureAddress>,
    ) -> Result<(FeatureAddress, FeatureAddress), ErrorNumber> {
        let (Some(client), Some(server)) = (client, server) else {
            return Err(ErrorNumber::General);
        };
        if [client, server]
            .iter()
            .any(|scope| scope.entity.is_none() && scope.feature.is_some())
        {
            return Err(ErrorNumber::General);
        }
        let ours = Some(self.device.address());
        let partner_of =
            |device: Option<&AddressDevice>| if device == ours { sender } else { ours };
        let (client_device, server_device) = match (client.device.as_ref(), server.device.as_ref())
        {
            (None, None) => (sender, ours),
            (None, named) => (partner_of(named), named),
            (named, None) => (named, partner_of(named)),
            both => both,
        };
        if (client_device, server_device) != (sender, ours)
            && (client_device, server_device) != (ours, sender)
        {
            return Err(ErrorNumber::CommandRejected);
        }
        let on = |device: Option<&AddressDevice>, scope: &FeatureAddress| FeatureAddress {
            device: device.cloned(),
            ..scope.clone()
        };
        Ok((on(client_device, client), on(server_device, server)))
    }

    fn handle_call(
        &mut self,
        cmd: &Cmd,
        source: &FeatureAddress,
        destination: &FeatureAddress,
    ) -> ErrorNumber {
        if self.device.resolve(destination).is_none() {
            return ErrorNumber::DestinationUnknown;
        }
        // Every call this device serves is one of the primary NodeManagement instance.
        if !is_node_management(destination) {
            return ErrorNumber::CommandNotSupported;
        }
        self.serve_call(cmd, source.device.as_ref())
            .err()
            .unwrap_or(ErrorNumber::None)
    }

    fn serve_call(&mut self, cmd: &Cmd, sender: Option<&AddressDevice>) -> Result<(), ErrorNumber> {
        let incomplete = ErrorNumber::General;
        match &cmd.data {
            Some(CmdData::NodeManagementBindingRequestCall(call)) => {
                let request = call.binding_request.as_ref().ok_or(incomplete)?;
                let (client, server) = self.requested_ends(
                    sender,
                    request.client_address.as_ref(),
                    request.server_address.as_ref(),
                )?;
                self.relations.add_binding(&client, &server)?;
                self.events
                    .push_back(SpineEvent::BindingGranted { client, server });
            }
            Some(CmdData::NodeManagementSubscriptionRequestCall(call)) => {
                let request = call.subscription_request.as_ref().ok_or(incomplete)?;
                let (client, server) = self.requested_ends(
                    sender,
                    request.client_address.as_ref(),
                    request.server_address.as_ref(),
                )?;
                self.relations.add_subscription(&client, &server)?;
                self.events
                    .push_back(SpineEvent::SubscriptionGranted { client, server });
            }
            Some(CmdData::NodeManagementBindingDeleteCall(call)) => {
                let delete = call.binding_delete.as_ref().ok_or(incomplete)?;
                let (client, server) = self.released_ends(
                    sender,
                    delete.client_address.as_ref(),
                    delete.server_address.as_ref(),
                )?;
                let released = self.relations.release_bindings(&client, &server);
                self.events.extend(released.into_iter().map(
                    |Relation { client, server, .. }| SpineEvent::BindingReleased {
                        client,
                        server,
                    },
                ));
            }
            Some(CmdData::NodeManagementSubscriptionDeleteCall(call)) => {
                let delete = call.subscription_delete.as_ref().ok_or(incomplete)?;
                let (client, server) = self.released_ends(
                    sender,
                    delete.client_address.as_ref(),
                    delete.server_address.as_ref(),
                )?;
                let released = self.relations.release_subscriptions(&client, &server);
                self.events.extend(released.into_iter().map(
                    |Relation { client, server, .. }| SpineEvent::SubscriptionReleased {
                        client,
                        server,
                    },
                ));
            }
            _ => return Err(ErrorNumber::CommandNotSupported),
        }
        Ok(())
    }

    fn handle_incoming_data(
        &mut self,
        cmd: &Cmd,
        source: &FeatureAddress,
        destination: &FeatureAddress,
        classifier: CmdClassifier,
        now: Duration,
    ) -> ErrorNumber {
        let Some(data) = cmd.data.clone() else {
            return ErrorNumber::General;
        };

        let exchange = Exchange::of(cmd);

        // The peer may have sent a *fragment*: a partial notification, a partial reply, or
        // a delete. What the application needs is the value that fragment is a fragment
        // of, and computing it once here is the same rule the write path follows — the
        // reference implementations pass the fragment alone, and every consumer then
        // reimplements the merge.
        //
        // Detailed discovery is merged by its own rules and kept outside the bounded
        // table — see [`absorb_discovery`](Self::absorb_discovery). Those rules address by the
        // payload alone, so an update addressed by selectors is one they cannot apply.
        let resolved = match &data {
            CmdData::NodeManagementDetailedDiscoveryData(_)
            | CmdData::NodeManagementUseCaseData(_)
                if exchange.has_selectors() =>
            {
                None
            }
            CmdData::NodeManagementDetailedDiscoveryData(update) => {
                Some(self.absorb_discovery(source, update, &exchange))
            }
            CmdData::NodeManagementUseCaseData(update) => {
                Some(self.absorb_use_cases(source, update, &exchange))
            }
            _ => self.resolve_remote(source, &data, &exchange),
        };

        // Only for a notification: a peer whose *reply* cannot be applied would be asked
        // again for ever.
        if resolved.is_none() && classifier == CmdClassifier::Notify {
            self.read_again(source, destination, Function::from(data.key()), now);
        }

        let is_partial = exchange.is_restricted();
        let feature = source.clone();
        self.events.push_back(match (resolved, classifier) {
            (None, _) => SpineEvent::UpdateUnresolved { feature, data },
            (Some(resolved), CmdClassifier::Reply) => SpineEvent::ReplyReceived {
                is_partial,
                feature,
                data,
                resolved,
            },
            (Some(resolved), _) => SpineEvent::DataNotified {
                is_partial,
                feature,
                data,
                resolved,
            },
        });
        ErrorNumber::None
    }

    /// Reads a whole function a peer's update could not be applied to, unless a read of it is
    /// already waiting for its answer.
    fn read_again(
        &mut self,
        remote: &FeatureAddress,
        local: &FeatureAddress,
        function: Function,
        now: Duration,
    ) {
        let asked = self.pending.iter().any(|pending| {
            let header = pending.datagram.header.as_ref();
            let cmd = pending
                .datagram
                .payload
                .as_ref()
                .and_then(|payload| payload.cmd.as_deref()?.first());
            same_feature(&pending.destination, remote)
                && header.and_then(|header| header.cmd_classifier.as_ref())
                    == Some(&CmdClassifier::Read)
                && cmd.is_some_and(|cmd| {
                    cmd.filter.is_none() && cmd.function.as_ref() == Some(&function)
                })
        });
        if !asked {
            self.read(remote, local, function, now);
        }
    }

    /// Takes a peer's `nodeManagementDetailedDiscoveryData`, whole or as a §7.1.5 update.
    ///
    /// The one function in SPINE whose partial exchange the generic merge cannot express.
    /// It is not a list — it is three parallel lists inside one value — so a partial
    /// update *replaces* `entityInformation` rather than addressing entries within it,
    /// and §7.1.5 rule 3 has a device send only what changed. Merged the generic way, a
    /// device announcing one new entity would erase every other entity it had announced.
    ///
    /// So three shapes are told apart here:
    ///
    /// * **A full document** replaces what was held. That is the reply to the opening
    ///   read, and a re-send of the whole tree.
    /// * **A partial update** is merged by
    ///   [`merge_detailed_discovery`](super::discovery::merge_detailed_discovery), which
    ///   is where `lastStateChange: removed` takes an entity out.
    /// * **A delete** removes what its payload addresses. §7.1.5 prescribes
    ///   `lastStateChange` rather than a delete filter, so nothing conformant arrives this
    ///   way — but a delete that fell through to the generic path would clear the whole
    ///   document, and a peer that means "this entity is gone" would be read as "I have
    ///   no entities at all".
    ///
    /// Returns the merged document, which is what the event carries and what the peer
    /// record is rebuilt from.
    fn absorb_discovery(
        &mut self,
        source: &FeatureAddress,
        update: &crate::model::NodeManagementDetailedDiscoveryData,
        exchange: &Exchange,
    ) -> CmdData {
        use super::discovery::merge_detailed_discovery;

        // Filed under the address the *header* carries, which is the one SHIP
        // authenticated and the one every reply goes back to. The payload names one too,
        // and a peer whose payload disagreed with its header would otherwise have its
        // discovery filed under a device that never sent it.
        let device = source.device.clone().expect("checked on the way in");

        let deletes = !exchange.deletes.is_empty();
        let peer = self.peer_entry(&device);
        let CmdData::NodeManagementDetailedDiscoveryData(stored) = &mut peer.discovery else {
            unreachable!("the peer's discovery is always that alternative");
        };
        if deletes {
            // Everything the payload names, as if it had said `lastStateChange: removed`.
            let mut removal = update.clone();
            mark_removed(&mut removal);
            merge_detailed_discovery(stored, &removal);
        } else if exchange.partial {
            merge_detailed_discovery(stored, update);
        } else {
            *stored = update.clone();
        }

        let merged = stored.clone();
        let before = core::mem::take(&mut peer.remote.entities);
        peer.remote.apply_detailed_discovery(&merged);
        let gone = super::discovery::removed_from(&device, &before, &peer.remote.entities);
        let resolved = peer.discovery.clone();
        self.forget_features(&gone);
        self.events
            .push_back(SpineEvent::DiscoveryUpdated { device });
        resolved
    }

    /// Drops what this device holds about parts of a peer that the peer has removed: their
    /// cached data, the bindings and subscriptions with them, and the undecided writes they
    /// sent.
    ///
    /// The next entity at that address is a different one. A second car on the same
    /// charging point must not start with the first one's data or its write permission.
    /// Requests in flight stay: each still ends in its answer or its timeout.
    fn forget_features(&mut self, gone: &[FeatureAddress]) {
        for scope in gone {
            for peer in &mut self.peers {
                peer.data.retain(|held| !within(&held.feature, scope));
            }
            self.relations.remove_within(scope);
            self.abandon_writes(|write| within(&write.peer, scope));
        }
    }

    /// Gives up the undecided writes `stale` picks, and tells the application so.
    fn abandon_writes(&mut self, stale: impl Fn(&DeferredWrite) -> bool) {
        let (gone, live): (Vec<_>, Vec<_>) = self.deferred.drain(..).partition(|w| stale(w));
        self.deferred = live;
        for write in gone {
            self.events.push_back(SpineEvent::WriteAbandoned {
                token: write.token,
                feature: write.feature,
                from: write.peer,
            });
        }
    }

    /// Takes a peer's `nodeManagementUseCaseData`, whole or as a §7.5.4 update.
    ///
    /// The sibling of [`absorb_discovery`](Self::absorb_discovery), for the same reason: a
    /// `useCaseInformation` entry is keyed by its `address` and `actor`, the address is
    /// optional on the wire — no peer in `tests/fixtures/devices` older than SPINE 1.3
    /// sends one — and `actor` is not an identifier type. So the generic merge cannot
    /// address entries here and replaces the whole list, which would have a device that
    /// announces one changed use case erase every other use case it plays.
    ///
    /// §7.5.4 is one sentence and it is the reason this matters: "During runtime, a device
    /// MAY add/remove/modify one or more use cases. Therefore, a device that uses use case
    /// discovery should always subscribe to use case discovery." A subscriber that cannot
    /// survive a partial notification is worse off subscribed than not.
    fn absorb_use_cases(
        &mut self,
        source: &FeatureAddress,
        update: &crate::model::NodeManagementUseCaseData,
        exchange: &Exchange,
    ) -> CmdData {
        let device = source.device.clone().expect("checked on the way in");
        let peer = self.peer_entry(&device);
        let CmdData::NodeManagementUseCaseData(stored) = &mut peer.use_cases else {
            unreachable!("the peer's use cases are always that alternative");
        };

        if exchange.is_restricted() {
            merge_use_cases(stored, update, !exchange.deletes.is_empty());
        } else {
            *stored = update.clone();
        }

        let merged = stored.clone();
        peer.remote.apply_use_case_data(&merged);
        let resolved = peer.use_cases.clone();
        self.events
            .push_back(SpineEvent::UseCasesUpdated { device });
        resolved
    }

    /// Merges an incoming payload into what this peer has sent before, and answers with
    /// the result — or with [`None`] for an update that cannot be applied to it.
    ///
    /// The table is per peer and bounded by [`MAX_REMOTE_FUNCTIONS`], with the
    /// least-recently-updated entry evicted — the peer decides how many functions it
    /// sends, so this is memory it would otherwise allocate on this device.
    fn resolve_remote(
        &mut self,
        source: &FeatureAddress,
        data: &CmdData,
        exchange: &Exchange,
    ) -> Option<CmdData> {
        let peer = self.peer_entry(source.device.as_ref()?);
        let previous = peer
            .data
            .iter()
            .position(|entry| {
                same_feature(&entry.feature, source) && entry.data.key() == data.key()
            })
            .map(|index| peer.data.remove(index));

        let fits = |data: &CmdData| data.entry_count() <= super::device::MAX_LIST_ENTRIES;
        let full = !exchange.is_restricted();
        if full && !fits(data) {
            // Whole and true, but more than is worth keeping for a later fragment.
            return Some(data.clone());
        }

        let stored = previous.as_ref().map(|entry| &entry.data);
        let mut update = data.clone();
        // A peer that notifies a list can grow it one entry at a time, exactly as a peer
        // with a binding can grow a stored one, so the same bound applies.
        let addressed = fits(&update) && exchange.address(stored, &mut update).is_ok();
        // Only here: a compressor is *sent* a partial value as a command, and has to see what
        // the command says and no more.
        if exchange.partial
            && let CmdData::SmartEnergyManagementPsData(update) = &mut update
            && let Some(CmdData::SmartEnergyManagementPsData(stored)) = stored
        {
            crate::model::complete_sequences(stored, update);
        }
        let resolved = addressed
            .then(|| exchange.resolve(stored, &update).ok())
            .flatten()
            .filter(fits);
        let held = match (&resolved, previous) {
            (Some(resolved), previous) => RemoteFunction {
                feature: source.clone(),
                data: resolved.clone(),
                complete: full || previous.is_some_and(|entry| entry.complete),
            },
            (None, Some(previous)) => RemoteFunction {
                complete: false,
                ..previous
            },
            (None, None) => return None,
        };
        if peer.data.len() >= MAX_REMOTE_FUNCTIONS {
            peer.data.remove(0);
        }
        peer.data.push(held);
        resolved
    }

    /// The merged state of one of a peer's functions, as far as this engine has seen it.
    ///
    /// This is what [`SpineEvent::DataNotified`] reports as `resolved`, kept so that an
    /// application can ask again rather than having to hold the last event.
    pub fn remote_data(&self, feature: &FeatureAddress, function: &Function) -> Option<&CmdData> {
        let device = feature.device.as_ref()?;
        let peer = self
            .peers
            .iter()
            .find(|p| p.remote.address.as_ref() == Some(device))?;
        // Both kept outside the bounded table and merged by their own sections' rules
        // rather than by the generic partial merge — see `absorb_discovery` and
        // `absorb_use_cases`.
        if function == &Function::NodeManagementDetailedDiscoveryData {
            return Some(&peer.discovery);
        }
        if function == &Function::NodeManagementUseCaseData {
            return Some(&peer.use_cases);
        }
        Self::cached_function(peer, feature, function).map(|entry| &entry.data)
    }

    fn cached_function<'a>(
        peer: &'a Peer,
        feature: &FeatureAddress,
        function: &Function,
    ) -> Option<&'a RemoteFunction> {
        peer.data.iter().find(|entry| {
            same_feature(&entry.feature, feature) && &Function::from(entry.data.key()) == function
        })
    }

    /// A function whose partial updates still have their complete baseline.
    pub(crate) fn complete_remote_data(
        &self,
        feature: &FeatureAddress,
        function: &Function,
    ) -> Option<&CmdData> {
        let device = feature.device.as_ref()?;
        let peer = self
            .peers
            .iter()
            .find(|p| p.remote.address.as_ref() == Some(device))?;
        Self::cached_function(peer, feature, function)
            .filter(|entry| entry.complete)
            .map(|entry| &entry.data)
    }

    fn handle_result(&mut self, cmd: &Cmd, reference: Option<MsgCounter>, from: &FeatureAddress) {
        let error = match &cmd.data {
            Some(CmdData::ResultData(ResultData { error_number, .. })) => {
                error_number.unwrap_or(ErrorNumber::None)
            }
            _ => ErrorNumber::General,
        };
        // `msgCounterReference` says which request this answers. A result that names
        // none cannot be attributed — and under §14a, an acknowledgement that cannot be
        // attributed to a limit is no evidence at all — so it is dropped.
        let Some(request) = self.resolve_pending(reference, from) else {
            return;
        };
        // §7.3 and §7.4.1 rule 4: a relation is kept by **both** partners. This is where
        // this device learns its own request was granted — the `result` is the only answer
        // a request call gets — and the request itself says which relation it was.
        if error.is_success() {
            self.record_relation(&request.datagram);
        }
        self.events.push_back(SpineEvent::ResultReceived {
            request: request.request,
            error,
        });
    }

    /// Records the relation a granted request call asked for.
    ///
    /// The identifier stays unknown: a `result` carries an `errorNumber` and nothing else,
    /// and the id is the server's to assign. Table 18 makes it optional for exactly this
    /// reason.
    fn record_relation(&mut self, request: &Datagram) {
        let data = request
            .payload
            .iter()
            .flat_map(|p| p.cmd.iter().flatten())
            .find_map(|cmd| cmd.data.as_ref());
        match data {
            Some(CmdData::NodeManagementBindingRequestCall(call)) => {
                if let Some(r) = &call.binding_request
                    && let (Some(client), Some(server)) = (&r.client_address, &r.server_address)
                {
                    self.relations.record_binding(client, server);
                }
            }
            Some(CmdData::NodeManagementSubscriptionRequestCall(call)) => {
                if let Some(r) = &call.subscription_request
                    && let (Some(client), Some(server)) = (&r.client_address, &r.server_address)
                {
                    self.relations.record_subscription(client, server);
                }
            }
            _ => {}
        }
    }

    fn send_result(
        &mut self,
        source: &FeatureAddress,
        destination: &FeatureAddress,
        reference: MsgCounter,
        error: ErrorNumber,
        now: Duration,
    ) {
        let counter = self.counters.next();
        let result_source = self.local_address(destination);
        self.send(
            Datagram {
                header: Some(self.header(
                    &result_source,
                    source,
                    counter,
                    CmdClassifier::Result,
                    false,
                    Some(reference),
                )),
                payload: Some(Payload {
                    cmd: Some(vec![Cmd::with_data(CmdData::ResultData(ResultData {
                        error_number: Some(error),
                        description: None,
                    }))]),
                }),
            },
            None,
            now,
        );
    }

    /// The NodeManagement functions, which are computed rather than stored.
    fn node_management_data(
        &self,
        function: &Function,
        recipient: Option<&AddressDevice>,
    ) -> Option<CmdData> {
        match function {
            Function::NodeManagementDetailedDiscoveryData => Some(
                CmdData::NodeManagementDetailedDiscoveryData(detailed_discovery(&self.device)),
            ),
            Function::NodeManagementUseCaseData => Some(CmdData::NodeManagementUseCaseData(
                use_case_data(&self.device, &self.use_cases),
            )),
            // §7.3.2 and §7.4.2: the tables report the relations actually held, not a
            // stored copy that would answer an empty list.
            //
            // **Tailored to the recipient.** §7.4.3: "between two devices A and B only
            // those subscription entries are exchanged that concern the devices A and B.
            // I.e. no subscription entries of a third device C are exchanged between A
            // and B." Sending the whole table tells every peer which other peers this
            // device is talking to, and how — which on a §14a box is the grid operator's
            // relationship with the household, handed to whatever else is on the LAN.
            Function::NodeManagementBindingData => {
                let entries: Vec<_> = self
                    .relations_with(recipient, |relations, device| {
                        relations.bindings_with(device).cloned().collect()
                    })
                    .into_iter()
                    .map(|relation| NodeManagementBindingDataBindingEntry {
                        binding_id: relation.id.map(BindingId),
                        client_address: Some(relation.client),
                        server_address: Some(relation.server),
                        ..Default::default()
                    })
                    .collect();
                Some(CmdData::NodeManagementBindingData(
                    NodeManagementBindingData {
                        // Table 18: the list "SHALL be present if [...] entries are
                        // available for the recipient. Otherwise, it SHALL not be
                        // present." An empty list is not the same message as no list.
                        binding_entry: (!entries.is_empty()).then_some(entries),
                    },
                ))
            }
            Function::NodeManagementSubscriptionData => {
                let entries: Vec<_> = self
                    .relations_with(recipient, |relations, device| {
                        relations.subscriptions_with(device).cloned().collect()
                    })
                    .into_iter()
                    .map(|relation| NodeManagementSubscriptionDataSubscriptionEntry {
                        subscription_id: relation.id.map(SubscriptionId),
                        client_address: Some(relation.client),
                        server_address: Some(relation.server),
                        ..Default::default()
                    })
                    .collect();
                Some(CmdData::NodeManagementSubscriptionData(
                    NodeManagementSubscriptionData {
                        subscription_entry: (!entries.is_empty()).then_some(entries),
                    },
                ))
            }
            _ => None,
        }
    }

    /// The relations that concern one recipient, or none where the recipient is unknown.
    ///
    /// A read that carries no device part in its source is the §2.7 opening exception and
    /// nothing else; answering it with every relation this device holds would be the leak
    /// §7.4.3 forbids, so the honest answer is the empty table.
    fn relations_with(
        &self,
        recipient: Option<&AddressDevice>,
        pick: impl Fn(&Relations, &AddressDevice) -> Vec<super::relations::Relation>,
    ) -> Vec<super::relations::Relation> {
        recipient.map_or_else(Vec::new, |device| pick(&self.relations, device))
    }

    fn peer_entry(&mut self, device: &AddressDevice) -> &mut Peer {
        if let Some(index) = self
            .peers
            .iter()
            .position(|p| p.remote.address.as_ref() == Some(device))
        {
            return &mut self.peers[index];
        }
        if self.peers.len() >= MAX_PEERS {
            // Drop the one that has told us least: a peer that never completed discovery
            // is either gone or was never real, and keeping it would let whoever is
            // sending addresses evict the peers that matter. Everything else filed under
            // it goes too — its relations, the requests outstanding against it and the
            // writes it has waiting — because an entry that outlives its peer record is
            // an entry nothing can ever clean up.
            let index = self
                .peers
                .iter()
                .position(|p| p.remote.entities.is_empty() && p.remote.use_cases.is_empty())
                .unwrap_or(0);
            if let Some(evicted) = self.peers[index].remote.address.clone() {
                self.remove_peer(&evicted);
            } else {
                self.peers.remove(index);
            }
        }
        self.peers.push(Peer {
            remote: RemoteDevice {
                address: Some(device.clone()),
                ..RemoteDevice::default()
            },
            data: Vec::new(),
            discovery: CmdData::NodeManagementDetailedDiscoveryData(Default::default()),
            use_cases: CmdData::NodeManagementUseCaseData(Default::default()),
        });
        self.peers.last_mut().expect("just pushed")
    }

    /// Forgets a peer and everything that belonged to it.
    ///
    /// A write that peer had put to the application goes with it: the answer had nowhere
    /// to go the moment the connection did, and holding the slot would spend one of
    /// [`MAX_DEFERRED_WRITES`] on a peer that is gone. The application is told, so a
    /// decision it is still holding a token for is not simply lost — under §14a EnWG a
    /// limit that was never decided is worth a line in the record.
    pub fn remove_peer(&mut self, device: &AddressDevice) {
        self.relations.remove_device(device);
        if let Some(index) = self
            .peers
            .iter()
            .position(|p| p.remote.address.as_ref() == Some(device))
        {
            self.peers.remove(index);
            self.events.push_back(SpineEvent::PeerRemoved {
                device: device.clone(),
            });
        }
        self.pending
            .retain(|p| p.destination.device.as_ref() != Some(device));
        self.outbox.retain(|datagram| {
            datagram
                .header
                .as_ref()
                .and_then(|h| h.address_destination.as_ref())
                .and_then(|address| address.device.as_ref())
                != Some(device)
        });

        self.abandon_writes(|write| write.peer.device.as_ref() == Some(device));
    }

    /// Grants a binding locally, without a request having arrived.
    ///
    /// For tests and for a device that persists its bindings across a restart, which
    /// §7.3 rule 4 recommends.
    pub fn insert_binding(&mut self, client: &FeatureAddress, server: &FeatureAddress) {
        let _ = self.relations.add_binding(client, server);
    }

    /// Records a subscription locally.
    pub fn insert_subscription(&mut self, client: &FeatureAddress, server: &FeatureAddress) {
        let _ = self.relations.add_subscription(client, server);
    }
}
