//! Announcing a SHIP node on the local network, and finding the ones that announce.
//!
//! SHIP nodes find each other with DNS-SD over multicast DNS: a node registers
//! `_ship._tcp` with a TXT record naming its SKI, its SHIP ID and what kind of device it
//! is, and anything looking for a peer browses for the same service type. There is no
//! central registry and no cloud — a heat pump and a control box on the same subnet
//! discover each other and nothing else needs to be running.
//!
//! [`ShipTxtRecord`] already knows the record's contents and the rules for reading it;
//! this module is the part that puts it on the wire and takes it off again. What it adds
//! on top is refusal: a service whose TXT record is malformed, or whose SKI cannot be
//! read, is dropped rather than reported with the missing pieces guessed at, because a
//! SKI is the one thing a trust decision rests on.
//!
//! # Which addresses are announced
//!
//! Every announcement says where the node can be dialled, and [`Addresses`] says how that
//! is decided — explicitly, because the two answers fail differently:
//!
//! * [`Addresses::auto()`] — the host's own addresses, **kept current**. SHIP leaves address
//!   assignment to DHCP, SLAAC "or any other appropriate means" (SHIP TS 1.1.0 §6), so a
//!   lease renewal or a new IPv6 prefix changes what a peer must dial. The responder
//!   re-reads the interfaces every few seconds and updates the A and AAAA records
//!   (§7.3.1) on its own; each address is announced only on the interface it belongs to,
//!   so a loopback address reaches peers on the same host and never the LAN.
//!   [`Addresses::auto_on`] restricts this to the interfaces the device is installed on.
//! * [`Addresses::fixed`] — exactly the addresses given, and they never change on their
//!   own. For a node behind address translation, a container, or a test.
//!
//! ```no_run
//! # fn demo(record: &eebus::ship::ShipTxtRecord) -> Result<(), eebus::mdns::MdnsError> {
//! use eebus::mdns::{Addresses, Interface, Mdns};
//!
//! let mut mdns = Mdns::new()?;
//! mdns.announce("i:46925_u:HeatPump-1", record, 4712, Addresses::auto())?;
//! // or only on the installation network:
//! mdns.announce("i:46925_u:HeatPump-1", record, 4712, Addresses::auto_on([Interface::name("eth0")]))?;
//! # Ok(()) }
//! ```
//!
//! Requires the `mdns` feature.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::net::{IpAddr, SocketAddr, SocketAddrV6};

use crate::ship::{DiscoveryError, PAIRING_SERVICE_TYPE, SERVICE_TYPE, ShipTxtRecord, Ski};

/// What a [`PairingBrowse`] reported.
///
/// The TXT record comes back as it was announced, unread: the rules for reading it are
/// the Pairing Service's (§5.4), an invalid record is a *refusal* that an installer may
/// need to hear about rather than a service to skip in silence, and the evaluation needs
/// the secret — all of which is [`Receiver`](crate::ship::pairing::Receiver)'s. The host
/// name and port of the service are deliberately not carried: §5.3 forbids using either.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PairingEvent {
    /// A `_shippairing._tcp` request appeared, or was re-announced.
    Announced {
        /// The instance name, which is what identifies the request to mDNS.
        instance: String,
        /// The TXT record, key by key, in the order it was announced.
        pairs: Vec<(String, String)>,
    },
    /// A request was withdrawn.
    Withdrawn {
        /// The instance name that has gone.
        instance: String,
    },
}

/// Where an announced node can be dialled. See [the module documentation](self#which-addresses-are-announced).
///
/// A bare address, slice, `Vec` or array converts into [`Addresses::fixed`], so
/// `announce(…, &addresses[..])` keeps meaning what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addresses(Mode);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Auto(Vec<Interface>),
    Fixed(Vec<IpAddr>),
}

impl Addresses {
    /// The host's own addresses on every interface, kept current as they change.
    pub fn auto() -> Self {
        Self(Mode::Auto(Vec::new()))
    }

    /// The host's own addresses on the named interfaces only, kept current.
    ///
    /// An empty selection is refused at the announcement with [`MdnsError::NoAddress`]: it
    /// could announce nothing.
    pub fn auto_on(interfaces: impl IntoIterator<Item = Interface>) -> Self {
        let interfaces: Vec<Interface> = interfaces.into_iter().collect();
        if interfaces.is_empty() {
            return Self(Mode::Fixed(Vec::new()));
        }
        Self(Mode::Auto(interfaces))
    }

    /// Exactly these addresses, which never change on their own.
    ///
    /// An empty list is refused at the announcement with [`MdnsError::NoAddress`].
    pub fn fixed<A: Into<IpAddr>>(addresses: impl IntoIterator<Item = A>) -> Self {
        Self(Mode::Fixed(addresses.into_iter().map(Into::into).collect()))
    }

    /// Whether the addresses follow the host.
    pub fn is_auto(&self) -> bool {
        matches!(self.0, Mode::Auto(_))
    }
}

impl From<IpAddr> for Addresses {
    fn from(address: IpAddr) -> Self {
        Self::fixed([address])
    }
}

impl From<&[IpAddr]> for Addresses {
    fn from(addresses: &[IpAddr]) -> Self {
        Self::fixed(addresses.iter().copied())
    }
}

impl From<&Vec<IpAddr>> for Addresses {
    fn from(addresses: &Vec<IpAddr>) -> Self {
        Self::fixed(addresses.iter().copied())
    }
}

impl From<Vec<IpAddr>> for Addresses {
    fn from(addresses: Vec<IpAddr>) -> Self {
        Self(Mode::Fixed(addresses))
    }
}

impl<const N: usize> From<&[IpAddr; N]> for Addresses {
    fn from(addresses: &[IpAddr; N]) -> Self {
        Self::fixed(addresses.iter().copied())
    }
}

impl<const N: usize> From<[IpAddr; N]> for Addresses {
    fn from(addresses: [IpAddr; N]) -> Self {
        Self::fixed(addresses)
    }
}

/// An interface [`Addresses::auto_on`] announces on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Interface {
    /// By name, as the operating system reports it: `eth0`, `en0`, `wlan0`.
    Name(String),
    /// Every interface's IPv4 addresses.
    Ipv4,
    /// Every interface's IPv6 addresses.
    Ipv6,
}

impl Interface {
    /// [`Interface::Name`].
    pub fn name(name: impl Into<String>) -> Self {
        Self::Name(name.into())
    }

    fn if_kind(&self) -> mdns_sd::IfKind {
        match self {
            Self::Name(name) => mdns_sd::IfKind::Name(name.clone()),
            Self::Ipv4 => mdns_sd::IfKind::IPv4,
            Self::Ipv6 => mdns_sd::IfKind::IPv6,
        }
    }
}

/// How long a peer may believe a record it has not heard again.
const TTL_SECONDS: u32 = 120;

/// The SRV port of a pairing request (Pairing Service §5.3): required by DNS-SD, and to be
/// one nothing listens on. IANA reserves this one, so no service is assigned to it.
#[cfg(feature = "pairing")]
const UNUSED_PORT: u16 = 1023;

/// The longest DNS label, in bytes, and so the longest instance name.
#[cfg(feature = "pairing")]
const MAX_LABEL: usize = 63;

/// The domain mDNS-SD service types live in.
const LOCAL: &str = ".local.";

/// Why announcing or browsing failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MdnsError {
    /// The mDNS daemon failed.
    #[error("mDNS failed: {0}")]
    Daemon(#[from] mdns_sd::Error),
    /// The TXT record could not be built.
    #[error("the TXT record is invalid: {0}")]
    Record(#[from] DiscoveryError),
    /// The announcement can name no address to reach the node at: an empty
    /// [`Addresses::fixed`] list, or an [`Addresses::auto_on`] with no interface.
    ///
    /// DNS-SD resolves an instance to a host name and a port, and the host name to an
    /// address. With no address there is no last step: a peer finds the service, reads
    /// the SKI, and has nowhere to dial — which looks from the announcing side exactly
    /// like never having been found at all.
    #[error("an announcement with no address is a service no peer can dial")]
    NoAddress,
}

/// What a [`Browse`] reported.
///
/// A node that leaves is news too: an application that dials what it discovers would
/// otherwise keep a departed peer in its redial schedule for the life of the process.
// Boxing the arrival would make every caller dereference to reach the fields it wants,
// for a stack frame nobody is short of: these arrive one at a time off a channel.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BrowseEvent {
    /// A SHIP node announced itself, or changed what it announces.
    Found(Discovered),
    /// A SHIP node withdrew its announcement.
    ///
    /// Only the instance name comes with it: the TXT record that carried the SKI is what
    /// has been withdrawn. [`Hub::forget_discovered`](crate::runtime::Hub::forget_discovered)
    /// takes it from here.
    Lost {
        /// The instance name that has gone.
        instance: String,
    },
}

/// A SHIP node found on the network.
///
/// Everything here came off the wire, so treat it as a claim rather than a fact — the
/// only part that is verified is the SKI, and only once TLS has proved the peer holds the
/// matching key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovered {
    /// The node's SKI, as it advertised it.
    ///
    /// It is checked against the peer's certificate when a connection is made; until
    /// then it is only what the node says about itself.
    pub ski: Ski,
    /// The rest of the TXT record: SHIP ID, brand, model, device categories.
    pub record: ShipTxtRecord,
    /// Where it can be reached: every address it announced, with the port SHIP listens on,
    /// in the order to try them.
    ///
    /// IPv4 first, then routable IPv6, then link-local IPv6 with the scope of the interface
    /// it was heard on, without which it cannot be dialled. The order is the same every time
    /// the same addresses are announced.
    pub addresses: Vec<SocketAddr>,
    /// The host name it announced, as in `HeatPump-1.local`.
    ///
    /// SHIP §9.4 and §10.2 have a client name the server by it;
    /// [`Endpoint`](crate::runtime::Endpoint) converts from this type and does.
    pub host: String,
    /// The instance name, which is what identifies the service to mDNS.
    pub instance: String,
}

/// Announces this node, and browses for others.
///
/// One daemon serves both directions; drop it and the announcement is withdrawn.
pub struct Mdns {
    daemon: mdns_sd::ServiceDaemon,
    /// The full name of every `_ship._tcp` registration.
    announced: Vec<String>,
    /// The instance name and addresses last announced.
    ship: Option<(String, Addresses)>,
    /// How many pairing requests have been announced: the counter in their names.
    #[cfg(feature = "pairing")]
    pairings: u32,
}

/// A pairing request on the air. Dropping it withdraws the request, with a goodbye.
#[cfg(feature = "pairing")]
#[cfg_attr(docsrs, doc(cfg(feature = "pairing")))]
#[must_use = "dropping it withdraws the request"]
pub struct AnnouncedPairing {
    daemon: mdns_sd::ServiceDaemon,
    fullname: String,
}

#[cfg(feature = "pairing")]
impl AnnouncedPairing {
    /// The instance name it is announced under.
    pub fn instance(&self) -> String {
        instance_of(&self.fullname)
    }
}

#[cfg(feature = "pairing")]
impl core::fmt::Debug for AnnouncedPairing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("AnnouncedPairing")
            .field(&self.instance())
            .finish()
    }
}

#[cfg(feature = "pairing")]
impl Drop for AnnouncedPairing {
    fn drop(&mut self) {
        // The daemon has stopped, and the announcement with it, or it says goodbye.
        let _ = self.daemon.unregister(&self.fullname);
    }
}

impl core::fmt::Debug for Mdns {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Mdns")
            .field("announced", &self.announced)
            .finish_non_exhaustive()
    }
}

impl Mdns {
    /// Starts the mDNS responder.
    pub fn new() -> Result<Self, MdnsError> {
        Ok(Self {
            daemon: mdns_sd::ServiceDaemon::new()?,
            announced: Vec::new(),
            ship: None,
            #[cfg(feature = "pairing")]
            pairings: 0,
        })
    }

    /// Announces this node as `_ship._tcp`.
    ///
    /// `instance` is the service instance name, which SHIP leaves to the implementation;
    /// the SHIP ID makes a good one, being unique and meaningful to a person reading a
    /// packet capture. `addresses` says where the node accepts connections:
    /// [`Addresses::auto()`] unless there is a reason to pin them — see
    /// [`MdnsError::NoAddress`] for the one way to get it wrong.
    pub fn announce(
        &mut self,
        instance: &str,
        record: &ShipTxtRecord,
        port: u16,
        addresses: impl Into<Addresses>,
    ) -> Result<(), MdnsError> {
        let addresses = addresses.into();
        let service = service_info(
            SERVICE_TYPE,
            instance,
            &record.to_pairs()?,
            port,
            &addresses,
        )?;
        let fullname = service.get_fullname().to_string();
        self.daemon.register(service)?;
        self.announced.push(fullname);
        self.ship = Some((instance.to_string(), addresses));
        Ok(())
    }

    /// Announces a signed pairing request as `_shippairing._tcp` (Pairing Service §5), for as
    /// long as the result is kept.
    ///
    /// [`Hub::request_pairing`](crate::runtime::Hub::request_pairing) is `devZ`'s whole side
    /// and calls this; use it directly only without a hub.
    ///
    /// Each request gets a name of its own, the SHIP instance with a counter (§5.2), so a
    /// corrected one is never taken for the one it replaces (§5.5). It is announced on the
    /// addresses of the `_ship._tcp` announcement, or on the host's own.
    #[cfg(feature = "pairing")]
    #[cfg_attr(docsrs, doc(cfg(feature = "pairing")))]
    pub fn announce_pairing(
        &mut self,
        announcement: &crate::ship::pairing::PairingAnnouncement,
    ) -> Result<AnnouncedPairing, MdnsError> {
        self.pairings += 1;
        let ship = self.ship.as_ref();
        let instance = numbered(
            ship.map_or(announcement.request.trust_id.as_str(), |(name, _)| name),
            self.pairings,
        );
        let service = service_info(
            PAIRING_SERVICE_TYPE,
            &instance,
            &announcement.to_pairs(),
            UNUSED_PORT,
            &ship.map_or_else(Addresses::auto, |(_, addresses)| addresses.clone()),
        )?;
        let fullname = service.get_fullname().to_string();
        self.daemon.register(service)?;
        Ok(AnnouncedPairing {
            daemon: self.daemon.clone(),
            fullname,
        })
    }

    /// Withdraws the `_ship._tcp` announcement. A pairing request stays up: it is withdrawn
    /// by dropping its [`AnnouncedPairing`].
    ///
    /// SHIP asks a node to stop announcing while it cannot accept another connection, so
    /// this is called when the connection table fills as well as at shutdown.
    pub fn withdraw(&mut self) -> Result<(), MdnsError> {
        for fullname in self.announced.drain(..) {
            self.daemon.unregister(&fullname)?;
        }
        Ok(())
    }

    /// Browses for SHIP nodes, reporting each as it resolves.
    ///
    /// The receiver stays open until it is dropped; a node that leaves and comes back
    /// arrives again, so the caller decides how long a sighting stays interesting.
    pub fn browse(&self) -> Result<Browse, MdnsError> {
        Ok(Browse {
            events: self
                .daemon
                .browse(&alloc::format!("{SERVICE_TYPE}{LOCAL}"))?,
        })
    }

    /// Browses for `_shippairing._tcp` requests: `devA`'s side of the Pairing Service.
    ///
    /// [`Hub::browse_pairing`](crate::runtime::Hub::browse_pairing) runs one of these and
    /// evaluates what it finds; this is for an application that drives its own.
    pub fn browse_pairing(&self) -> Result<PairingBrowse, MdnsError> {
        Ok(PairingBrowse {
            events: self
                .daemon
                .browse(&alloc::format!("{PAIRING_SERVICE_TYPE}{LOCAL}"))?,
        })
    }
}

impl Drop for Mdns {
    fn drop(&mut self) {
        // Withdrawing on the way out is what stops a peer trying to reach a node that has
        // gone; failing to withdraw is not worth a panic in a destructor.
        let _ = self.withdraw();
    }
}

/// An open browse, delivering nodes as they are found.
pub struct Browse {
    events: mdns_sd::Receiver<mdns_sd::ServiceEvent>,
}

impl core::fmt::Debug for Browse {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Browse")
    }
}

impl Browse {
    /// Waits for the next arrival or departure.
    ///
    /// Services whose TXT record cannot be read are skipped rather than reported: a
    /// record without a readable SKI names nothing a trust decision could be made about.
    /// An application that only cares about arrivals matches [`BrowseEvent::Found`].
    pub fn recv(&self) -> Option<BrowseEvent> {
        loop {
            if let Some(event) = interpret(self.events.recv().ok()?) {
                return event;
            }
        }
    }

    /// The next arrival or departure, or [`None`] if nothing has happened yet.
    pub fn try_recv(&self) -> Option<BrowseEvent> {
        loop {
            if let Some(event) = interpret(self.events.try_recv().ok()?) {
                return event;
            }
        }
    }

    /// The next arrival or departure, giving up after `timeout`.
    pub fn recv_timeout(&self, timeout: core::time::Duration) -> Option<BrowseEvent> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            if let Some(event) = interpret(self.events.recv_timeout(left).ok()?) {
                return event;
            }
        }
    }
}

/// An open browse for pairing requests.
pub struct PairingBrowse {
    events: mdns_sd::Receiver<mdns_sd::ServiceEvent>,
}

impl core::fmt::Debug for PairingBrowse {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PairingBrowse")
    }
}

impl PairingBrowse {
    /// Waits for the next request or withdrawal.
    pub fn recv(&self) -> Option<PairingEvent> {
        loop {
            if let Some(event) = interpret_pairing(self.events.recv().ok()?) {
                return event;
            }
        }
    }

    /// The next request or withdrawal, or [`None`] if nothing has happened yet.
    pub fn try_recv(&self) -> Option<PairingEvent> {
        loop {
            if let Some(event) = interpret_pairing(self.events.try_recv().ok()?) {
                return event;
            }
        }
    }

    /// The next request or withdrawal, giving up after `timeout`.
    pub fn recv_timeout(&self, timeout: core::time::Duration) -> Option<PairingEvent> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            if let Some(event) = interpret_pairing(self.events.recv_timeout(left).ok()?) {
                return event;
            }
        }
    }
}

/// Turns one mDNS event into a [`PairingEvent`], with the same conventions as
/// [`interpret`].
fn interpret_pairing(event: mdns_sd::ServiceEvent) -> Option<Option<PairingEvent>> {
    match event {
        mdns_sd::ServiceEvent::ServiceResolved(service) => Some(Some(PairingEvent::Announced {
            instance: instance_of(&service.fullname),
            pairs: service
                .txt_properties
                .iter()
                .map(|property| (property.key().to_string(), property.val_str().to_string()))
                .collect(),
        })),
        mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => Some(Some(PairingEvent::Withdrawn {
            instance: instance_of(&fullname),
        })),
        mdns_sd::ServiceEvent::SearchStopped(_) => Some(None),
        _ => None,
    }
}

/// Turns one mDNS event into a [`BrowseEvent`].
///
/// `None` means "nothing to report, keep waiting"; `Some(None)` means the search itself
/// has ended and the caller should stop.
fn interpret(event: mdns_sd::ServiceEvent) -> Option<Option<BrowseEvent>> {
    match event {
        mdns_sd::ServiceEvent::ServiceResolved(service) => {
            read(&service).map(|found| Some(BrowseEvent::Found(found)))
        }
        mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => Some(Some(BrowseEvent::Lost {
            instance: instance_of(&fullname),
        })),
        mdns_sd::ServiceEvent::SearchStopped(_) => Some(None),
        _ => None,
    }
}

/// The instance part of a DNS-SD full name, which is what identifies one service. An
/// instance name may hold dots (`L.A.R.A Hub`); on the wire they are escaped.
fn instance_of(fullname: &str) -> String {
    mdns_sd::instance_name_unescaped(fullname)
}

/// Turns a resolved service into a [`Discovered`], or nothing if it is not usable.
fn read(service: &mdns_sd::ResolvedService) -> Option<Discovered> {
    let pairs: Vec<(String, String)> = service
        .txt_properties
        .iter()
        .map(|property| (property.key().to_string(), property.val_str().to_string()))
        .collect();
    let record = ShipTxtRecord::from_pairs(&pairs).ok()?;

    Some(Discovered {
        ski: record.ski,
        record,
        addresses: dialable(&service.addresses, service.port),
        host: service.host.trim_end_matches('.').to_string(),
        instance: instance_of(&service.fullname),
    })
}

/// The announced addresses as sockets, in the order to try them.
fn dialable<'a>(
    addresses: impl IntoIterator<Item = &'a mdns_sd::ScopedIp>,
    port: u16,
) -> Vec<SocketAddr> {
    let mut sockets: Vec<SocketAddr> = addresses
        .into_iter()
        .map(|address| match address {
            // Only a link-local address is ambiguous without its interface.
            mdns_sd::ScopedIp::V6(v6) if v6.addr().is_unicast_link_local() => {
                SocketAddrV6::new(*v6.addr(), port, 0, v6.scope_id().index).into()
            }
            other => SocketAddr::new(other.to_ip_addr(), port),
        })
        .collect();
    sockets.sort_by_key(|socket| {
        let link_local = matches!(socket, SocketAddr::V6(v6) if v6.ip().is_unicast_link_local());
        (link_local, *socket)
    });
    sockets
}

/// The registration for one announcement, before it is handed to the responder.
fn service_info(
    service_type: &str,
    instance: &str,
    properties: &[(String, String)],
    port: u16,
    addresses: &Addresses,
) -> Result<mdns_sd::ServiceInfo, MdnsError> {
    let host = alloc::format!("{}.local.", sanitise(instance));
    let fixed: &[IpAddr] = match &addresses.0 {
        Mode::Fixed(list) if list.is_empty() => return Err(MdnsError::NoAddress),
        Mode::Fixed(list) => list,
        Mode::Auto(_) => &[],
    };
    let mut service = mdns_sd::ServiceInfo::new(
        &alloc::format!("{service_type}{LOCAL}"),
        instance,
        &host,
        fixed,
        port,
        properties,
    )?;
    // SHIP §7: "DNS-SD records SHOULD have a TTL of 2 minutes." The responder's default for
    // the PTR and TXT records is seventy-five.
    service.set_other_ttl(TTL_SECONDS)?;
    service.set_host_ttl(TTL_SECONDS)?;
    if let Mode::Auto(interfaces) = &addresses.0 {
        // An empty selection means every interface, which is the responder's default.
        if !interfaces.is_empty() {
            service.set_interfaces(interfaces.iter().map(Interface::if_kind).collect());
        }
        service = service.enable_addr_auto();
    }
    Ok(service)
}

/// `<SHIP instance>#<counter>` (Pairing Service §5.2), with the name cut to fit a label.
#[cfg(feature = "pairing")]
fn numbered(instance: &str, counter: u32) -> String {
    let suffix = alloc::format!("#{counter}");
    let mut end = instance.len().min(MAX_LABEL - suffix.len());
    while !instance.is_char_boundary(end) {
        end -= 1;
    }
    alloc::format!("{}{suffix}", &instance[..end])
}

/// Makes an instance name usable as a host name.
///
/// A SHIP ID contains colons and underscores, and a host label may contain neither.
fn sanitise(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ship::{DeviceCategory, ShipId};

    fn a_record() -> ShipTxtRecord {
        ShipTxtRecord::new(
            ShipId::new("46925", "HeatPump-1"),
            "5555AAAAFFFF1111CCCC3333EEEEDDDD99992222".parse().unwrap(),
        )
        .with_brand("ExampleBrand")
        .with_model("HP-3000")
        .with_categories([DeviceCategory::Hvac])
    }

    #[test]
    fn an_instance_name_keeps_its_dots() {
        assert_eq!(
            instance_of(r"L\.A\.R\.A Hub._ship._tcp.local."),
            "L.A.R.A Hub"
        );
        assert_eq!(
            instance_of("Wolf-HP-1234._ship._tcp.local."),
            "Wolf-HP-1234"
        );
    }

    /// 021-trustworthy-edges/SR-024: the mode is explicit, and the two ways to name no
    /// address at all are refused.
    #[test]
    fn an_announcement_that_names_no_address_is_refused() {
        let pairs = a_record().to_pairs().unwrap();
        for nothing in [
            Addresses::fixed::<IpAddr>([]),
            Addresses::auto_on([]),
            Vec::new().into(),
        ] {
            assert!(matches!(
                service_info(SERVICE_TYPE, "i:1_u:A", &pairs, 4712, &nothing),
                Err(MdnsError::NoAddress)
            ));
        }
    }

    /// 021-trustworthy-edges/SR-023: automatic mode tracks the host, restricted to the
    /// selected interfaces; fixed mode announces exactly what it was given.
    #[test]
    fn automatic_mode_follows_the_host_and_fixed_mode_does_not() {
        let pairs = a_record().to_pairs().unwrap();
        let auto = service_info(SERVICE_TYPE, "i:1_u:A", &pairs, 4712, &Addresses::auto()).unwrap();
        assert!(auto.is_addr_auto());
        assert!(
            auto.get_addresses().is_empty(),
            "filled in by the responder"
        );

        let on = Addresses::auto_on([Interface::name("eth0"), Interface::Ipv6]);
        assert!(on.is_auto());
        let Mode::Auto(selected) = &on.0 else {
            panic!("automatic")
        };
        let kinds: Vec<_> = selected.iter().map(Interface::if_kind).collect();
        assert!(matches!(
            kinds.as_slice(),
            [mdns_sd::IfKind::Name(name), mdns_sd::IfKind::IPv6] if name == "eth0"
        ));
        assert!(
            service_info(SERVICE_TYPE, "i:1_u:A", &pairs, 4712, &on)
                .unwrap()
                .is_addr_auto()
        );

        let pinned: IpAddr = [192, 0, 2, 7].into();
        let fixed = service_info(SERVICE_TYPE, "i:1_u:A", &pairs, 4712, &pinned.into()).unwrap();
        assert!(!fixed.is_addr_auto());
        assert_eq!(fixed.get_addresses().len(), 1);
        assert!(fixed.get_addresses().iter().any(|a| *a == pinned));
    }

    /// SHIP §7: "DNS-SD records SHOULD have a TTL of 2 minutes" — every record of them.
    #[test]
    fn every_record_lives_two_minutes() {
        let pairs = a_record().to_pairs().unwrap();
        for service_type in [SERVICE_TYPE, PAIRING_SERVICE_TYPE] {
            let service =
                service_info(service_type, "i:1_u:A", &pairs, 4712, &Addresses::auto()).unwrap();
            assert_eq!(service.get_other_ttl(), 120);
            assert_eq!(service.get_host_ttl(), 120);
        }
    }

    /// The order does not depend on how the responder's set iterates, and the addresses most
    /// likely to be reachable come first.
    #[test]
    fn addresses_are_tried_in_a_fixed_order() {
        let announced: Vec<mdns_sd::ScopedIp> =
            ["fe80::7", "2001:db8::1", "192.0.2.9", "192.0.2.1"]
                .iter()
                .map(|address| address.parse::<IpAddr>().unwrap().into())
                .collect();
        let expected = [
            "192.0.2.1:4712",
            "192.0.2.9:4712",
            "[2001:db8::1]:4712",
            "[fe80::7]:4712",
        ]
        .map(|address| address.parse::<SocketAddr>().unwrap());
        assert_eq!(dialable(&announced, 4712), expected);
        assert_eq!(dialable(announced.iter().rev(), 4712), expected);
    }

    #[test]
    fn a_ship_id_becomes_a_usable_host_label() {
        assert_eq!(sanitise("i:46925_u:HeatPump-1"), "i-46925-u-HeatPump-1");
    }

    #[test]
    fn the_record_a_node_announces_is_the_one_a_peer_reads_back() {
        // The wire form is the pair list; this is the round trip that browsing performs,
        // without needing a network.
        let record = a_record();
        let pairs = record.to_pairs().unwrap();
        let read_back = ShipTxtRecord::from_pairs(&pairs).unwrap();
        assert_eq!(read_back.ski, record.ski);
        assert_eq!(read_back.id, record.id);
        assert_eq!(read_back.brand, record.brand);
    }
}
