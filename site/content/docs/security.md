+++
title = "Security model"
description = "How eebus establishes trust: self-signed certificates identified by SKI, mutual TLS 1.2, PIN and pairing, certificate rotation, and the threat model."
weight = 130
[extra]
seo_title = "EEBUS security: SKI trust, TLS 1.2 and certificate rotation"
group = "Deployment"
+++

## Trust is a list of SKIs

There is no certificate authority in EEBUS and no central directory. Each node holds a
self-signed ECDSA P-256 certificate, and its identity is the **Subject Key Identifier** —
twenty bytes derived from the public key. Pairing means each side records the other's SKI.
Nobody has to be online, and no vendor can revoke it.

A custom `rustls` verifier enforces this on both sides. There is no root store to validate
against; the presented certificate must carry the approved SKI, and that SKI must be derived
from the key that completed the handshake.

## …and trust is a *number*, not a yes

§12.3.2 gives trust three independent categories — **user**, **PKI**, **second factor** —
and Table 10 maps every way a key can be accepted onto values in them. Three rules read those
numbers, each a SHALL:

| | |
|---|---|
| user trust < 8 | "the communication SHALL be aborted" |
| user trust < 32 | §12.5: "the SHIP node PIN SHALL NOT be transmitted" to this peer |
| commissioning over SHIP | needs 32 in user trust **or** second factor |

```rust
TrustLevel::USER_VERIFIED.permits_pin_transmission();   // true — a person said yes
TrustLevel::AUTO_ACCEPT.permits_pin_transmission();     // false — it is only trusted at 8
```

A node that auto-accepts needs a second factor, so sending the PIN to a peer admitted by
auto-accept alone would give it to whoever answered the socket. `Handshake::send_pin`
holds it back and raises `Event::PinWithheld`.

Categories do not add up: a key verified by auto-accept *and* by a user is at 32, not 40 —
"only the mechanism which offers the highest trust level in this category SHALL be accounted
for". PKI trust alone opens nothing, being "no verification mode, as it does not offer the
necessary user trust".

Proving the PIN earns a second factor. §12.5 lets only the first peer since a factory
default reach 32, which permits it to act as a commissioning tool, and caps every later one
at 16. `TrustStore::award_pin_trust` applies it, since only the store outlives the
connection; `Node::eebus_reset` re-opens it, and forgetting one peer does not.

§12.3.2 invites a layer above SHIP to use these numbers — for example a §14a box deciding
whether a peer may set a grid limit.

## TLS 1.2, mutual, no resumption

* **1.2 only**, because SHIP §9 says 1.3 "is not considered in this version".
* **Mutual authentication** always: both sides present certificates.
* **Session resumption is off.** §9.6 makes it a SHOULD, but a resumed session skips the
  certificate exchange, and the certificate is what identifies a SHIP peer.
* **AES-GCM first.** §9.1 makes `TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256` mandatory, and
  some peers offer nothing else. `rustls` has no CBC suite, so the crate brings its own; it
  is chosen only when the peer offers no AEAD suite, whatever order the peer lists them in.
  CBC in TLS 1.2 is MAC-then-encrypt, the construction behind Lucky Thirteen: padding and
  MAC are checked in time that depends on the record's public length alone, and every
  failure is the same `bad_record_mac` alert.

## The cryptography provider is the consumer's choice

`rustls` 0.23 can be backed by `ring` or by `aws-lc-rs`, and this crate names neither.
`cert`, `tls` and `runtime` require exactly one of the `ring` and `aws-lc-rs` features, and
a build that names both — or neither — stops with a `compile_error!` that says why.

`rustls`' provider is process-global and linking both panics on first use, so the binary
chooses, not a library.

```sh
cargo add eebus --features runtime,ring
# or, for a build that must not contain `ring`:
cargo add eebus --no-default-features --features std,runtime,aws-lc-rs
```

The crate never reads the process default. It builds its provider explicitly, with exactly
the cipher suites above and the one key-exchange group §9 permits — dropping the
post-quantum hybrids `aws-lc-rs` offers by default — so a consumer's own installed default
is untouched. `eebus::tls::CRYPTO_PROVIDER` names the backend a running binary got.

## Forgetting a peer

SHIP §12.2.2 says two things about the trust list. Persisting it is "STRONGLY
RECOMMENDED": `TrustStore::to_json` and `from_json` save and load it, and `TrustedPeer`
carries the name and SHIP ID that tell entries apart. The store also changes without a user:
a peer renews its key, or guesses a PIN. `TrustStore::watch` is the signal to save it.

One record is one device, with every SKI it is trusted under. `TrustStore::forget` takes any of
them and removes the device: a handshake still running with it is aborted, and an open
connection stays until `Hub::close` ends it.

Deleting all of it is a SHALL: *"at least the SHIP node SHALL offer a possibility to delete
all stored foreign public keys (e.g. via factory reset)."* That is `Node::eebus_reset`, which
an "EEBUS reset" in a device's user interface calls. It returns how many peers were
forgotten and does not restore the node's own certificate — §12.1.1 asks a factory reset to
bring back the identity printed on the label, and only the device knows where that is
stored.

## Keeping an identity across restarts

A node is known by two values, and they follow different things. The **SKI** follows the
key: every certificate issued over the same key has the same one. The **fingerprint**
follows the certificate: it is the SHA-256 of the whole thing, and it is what the SHIP
Pairing Service trusts (§10.2) and what the installation QR code carries as `FPH256`.

A device stores both halves at first boot, `Identity::certificate_pem` and
`Identity::key_pem`, and restores them on every start with `Identity::from_pem`. Re-issuing
from the stored key with `self_signed_with` keeps the SKI but changes the fingerprint, which
makes the QR code on the label wrong.

`Identity::from_pem` refuses a pair that does not belong together: a key from another
device, a certificate or key on a curve other than secp256r1, or a certificate whose
Subject Key Identifier was not computed SHIP's way. Each would otherwise fail later, as a
handshake no peer can complete or as an announced SKI that differs from the certificate's.

Re-issuing from the same key — for a longer validity or a corrected name — is deliberate,
and peers are told through the procedure below.

## Rotating a certificate

Replacing a certificate changes the node's name, so SHIP §12.1.3 defines a procedure: the
new material is announced with an `updateCounter`, the peer records it, and the relationship
survives. The crate implements it end to end, and the `Hub` follows updates itself.

```rust
let mut keys = OwnKeys::new(hub.node().ski());   // stored with the identity
keys.begin_update(successor.ski)?;
hub.announce_key_material(&keys);                // connected peers now, the others later
```

When the transition stage (`TRANSITION_STAGE`) is over, `keys.complete_update()` retires the
old key, and the node restarts on the new certificate with `Node::key_material(keys)`.

The new SKI joins the peer's trust record, so it is trusted at the level the peer has, and
revoking the peer revokes both. A peer speaks for its own keys: an announcement that names
another record's SKI is ignored whole. The hub keeps dialling the peer where it was, under
the SKI it presents now, and reports `PeerKeysUpdated`.

## Pairing

Two paths, both deliberate acts:

* **Manual** — the user is shown the peer's SKI and approves it. The handshake stays
  `pending` meanwhile, prolonging its wait for as long as the peer allows, and the
  approval completes it in place: `Hub::approve`, or adding the SKI to the `TrustStore`
  the handshake is watching. `Hub::refuse` ends it with `hello: aborted` instead. See
  [Pairing](@/docs/networking.md#pairing).
* **Pairing Service** — an installer configures a control unit from a QR code carrying a
  shared secret, and the digest exchange (Pairing Service 1.0.0 §7) establishes trust
  with nobody asked anything. What is trusted is a **certificate fingerprint**, which
  §10.2 makes equivalent to a trusted SKI. A replay guard (§11) refuses a captured
  exchange, one unit is trusted at a time (§10.3), and a working pairing is not
  replaceable until it has been unreachable for fifteen minutes (§4.3). See
  [Pairing](@/docs/networking.md#or-nobody-is-asked-at-all).

There is no third path. `register` is never advertised as `true` and there is no
"auto accept" mode, both of which SHIP IG §2.3 forbids.

## Threat model

The attacker is on the building's LAN. They can send SHIP frames, malformed JSON, oversized
datagrams and bad certificates at any node.

* **Parsing** — the framing, the codec, the QR payload, the TXT record and a whole datagram
  through the engine are each a `cargo fuzz` target, run nightly in CI.
* **Impersonation** — requires the peer's private key. A SKI is a hash of the public key;
  a certificate that claims another node's fails the TLS handshake as
  `ConnectionError::CertificateRefused`.
* **Spoofed discovery** — mDNS is unauthenticated, so an attacker can announce another
  node's SHIP ID, SKI or address, and keep two nodes from finding each other. It does not get
  them in: the hub checks who answered, and where a device is expected by its certificate, any
  other is refused as `ConnectionError::UnexpectedCertificate` without asking the user.
* **Replay** — TLS refuses a replayed record, so nothing above it has to. SPINE counters
  are not a guard: a lower one is a restarted peer, and is processed. The Pairing Service
  has its own guard.
* **A stolen pairing secret** — printed, so photographable. The digest covers *both*
  certificate fingerprints, so a captured announcement cannot be re-signed for another
  certificate; the replay guard refuses it verbatim; and §4.3 means a working pairing is
  not replaceable at all. An attacker with the secret and fifteen minutes of the real unit
  being offline can pair, which is the model the specification chose.
* **A timing oracle on a short secret** — a SHIP PIN and a pairing secret are compared in
  constant time. The escalating penalty of SHIP §13.4.4.3.4 counts *attempts*, in the peer's
  trust record, where a reconnection does not clear them; a comparison that leaked where it
  stops would let the digits be guessed one at a time.
* **Resource exhaustion** — every table a peer can grow is bounded; see
  [below](#resource-exhaustion).
* **A paired peer acting in another's name** — a binding or subscription call names its
  ends in the payload. The engine grants a relation only to the device SHIP authenticated as
  the sender, and lets only a relation's own two partners release it. Discovery is filed
  under the header's source, not the device the payload describes. A heartbeat keeps a Controllable System out of failsafe only when it comes from
  the Energy Guard it subscribed to.
* **A paired peer that is compromised** — EEBUS authorises a limit by the binding and by
  nothing finer, so a compromised control box that holds the binding may write any limit.
  The application decides whether the appliance follows it, in
  `ControllableSystemActor::handle_event_with`, and can refuse what the regulation does not
  let a grid operator impose, such as a limit below the §14a minimum. It cannot refuse a
  lawful limit: a control box can hold a building at that minimum for as long as it likes,
  and the audit log is what shows it. See
  [Refusing a limit by policy](@/docs/limitation.md#refusing-a-limit-by-policy).

What is *not* defended: an attacker with the private key is the node, and an attacker who
can make the user approve their SKI is paired. Both are the intended semantics of the
standard. Nor is a paired control box that writes lawful limits: whether to follow one
is not left to the appliance.

### Resource exhaustion

SHIP and SPINE cap none of these; unbounded, a device that dials in a thousand times takes
the memory of every node that answers.

| Constant | Bounds | At the limit |
|---|---|---|
| `DEFAULT_MAX_CONNECTIONS` = 16 | connections per hub, handshakes still running included; `Hub::set_max_connections` changes it | socket dropped before TLS, or `connectionClose`; `TooManyConnections` |
| `MAX_CONNECTIONS_PER_PEER` = 2 | connections to one peer, while §12.2.3 arbitrates, and handshakes with one | as above; a further handshake ends the oldest |
| `HELLO_LIMIT` = 30 min | the hello phase, prolongations and announced waits included | `hello: aborted` |
| `MAX_PENDING_TRUST` = 4 | peers waiting on an approval, one slot per SKI | `hello: aborted` at once, so it retries rather than squats |
| `MAX_PEERS` = 32 | device addresses the engine tracks | the one that has told it least is evicted, with everything filed under it |
| `MAX_REMOTE_FUNCTIONS` = 32 | functions remembered per peer | least recently updated is evicted |
| `MAX_RELATIONS_PER_PEER` = 32 | bindings, and as many subscriptions, from each peer | `errorNumber` 3, overload |
| `MAX_DEFERRED_WRITES` = 16 | writes waiting on the application | `errorNumber` 3 |
| `MAX_LIST_ENTRIES` = 128 | entries in one function's list | `errorNumber` 3 |
| `MAX_DEVICE_ADDRESS_LEN` = 256 | a device address, which must also be printable | datagram discarded |
| `MAX_OUTBOX` = 256 | messages waiting for one peer that has stopped reading | `Disconnect::Unresponsive` |
| `WRITE_STALL_TIMEOUT` = 10 s | how long output may wait without the socket taking any | `Disconnect::Unresponsive` |
| `CONNECT_TIMEOUT` = 10 s | TCP connect of a dial; TLS and WebSocket upgrade of every connection | `ConnectionError::Timeout`, slot returned |
