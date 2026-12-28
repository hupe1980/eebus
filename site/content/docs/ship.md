+++
title = "SHIP: the transport"
description = "SHIP, the EEBUS transport: mDNS discovery, mutual TLS 1.2, the five-phase handshake, trust by Subject Key Identifier, and double connections."
weight = 50
[extra]
seo_title = "SHIP protocol explained: discovery, TLS and handshake"
group = "Protocol"
+++

SHIP — *Smart Home IP* — takes two devices from "on the same LAN" to "exchanging SPINE
datagrams": discovery, transport security, trust establishment and framing.

## Finding a peer

A SHIP node announces itself over mDNS-SD as `_ship._tcp.local`, with a TXT record
carrying its identity and state:

```text
id=Demo-HeatPump-123456    the SHIP ID
ski=43c9da85a18329d6…      the Subject Key Identifier, 40 hex characters
path=/ship/                the WebSocket path
register=false             whether it is inviting pairing
```

`register` is **never** `true` in this crate: SHIP IG §2.3 forbids advertising open
registration and an "auto accept" mode.

With the `mdns` feature the crate both announces and browses; without it you supply the
address yourself.

## Identity is the certificate

There is no central authority and no PKI. A node holds a self-signed ECDSA P-256
certificate, and its name is the **Subject Key Identifier** — twenty bytes derived from the
public key, written as forty hex characters. Two devices are paired when each has recorded
the other's SKI.

* Trust is per-node and symmetric, with nobody to revoke it centrally.
* Replacing the certificate changes the node's name, so SHIP §12.1.3 defines a rotation
  procedure with an `updateCounter`.
* TLS session resumption is off, because it skips the certificate exchange — see
  [Security](@/docs/security.md#tls-1-2-mutual-no-resumption).

## TLS 1.2, and only 1.2

SHIP §9 says TLS 1.3 "is not considered in this version", so the crate offers 1.2 with
mutual authentication. It prefers an AEAD suite (AES-GCM or ChaCha20-Poly1305) and falls
back to `TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256`, the one suite §9.1 makes mandatory and
some peers offer alone.

The `cert` feature generates conforming node certificates. `rcgen` writes the Subject Key
Identifier extension only for certificate authorities, so the crate writes it by hand for
the leaf a SHIP node uses; without it a peer cannot identify the node (§12.2).

## The handshake

Once the WebSocket is up, five phases run before any SPINE datagram may cross (§13.4.3–13.4.8):

1. **`init`** — two bytes in each direction, the client first.
2. **`hello`** — each side declares whether it is `ready`, `pending` or `aborted`, with a
   waiting time. An untrusted peer stays `pending`; the pending node sends prolongation
   requests, and each grant adds `T_hello_inc` to the granter's Wait-For-Ready timer
   (§13.4.4.1.3), up to thirty minutes in all. The
   `Hub` reports it as `TrustRequested` — [Pairing](@/docs/networking.md#pairing).
3. **`protocolHandshake`** — agree the SHIP version and the message format. JSON-UTF8 in
   practice; the specification allows others. §13.4.4.2.2 requires support for every version
   from 1.0 up to a node's own maximum, so two peers settle on the lower. `Node::handshake_config`
   sets the ceiling — `ShipVersion::V1_0` pins a device to the certification minimum — and
   `ShipConnection::ship_version`, `Hub::ship_version` and `HubEvent::Connected` report the
   result. 1.0 has no `accessMethods.id`, so a 1.0 peer cannot be dialled back.
4. **`pinVerification`** — optional, with penalties for wrong attempts that a reconnection
   does not shorten. See [PINs](@/docs/networking.md#when-the-peer-requires-its-pin).
5. **`accessMethods`** — exchange identities. `accessMethods.id` is populated: SHIP 1.1.0
   makes it mandatory, and a peer needs it to dial back.

```mermaid
sequenceDiagram
  autonumber
  participant C as Client
  participant S as Server
  Note over C,S: TCP · TLS 1.2 mutual auth · WebSocket upgrade

  C->>S: init (two bytes)
  S->>C: init (two bytes)

  rect rgb(230, 245, 239)
    Note over C,S: hello — trust is settled here
    C->>S: connectionHello: pending
    S->>C: connectionHello: pending
    loop while a person decides, thirty minutes at most
      C->>S: prolongationRequest
      S->>C: granted — extends the granter's own timer
    end
    C->>S: connectionHello: ready
    S->>C: connectionHello: ready
  end

  C->>S: protocolHandshake: announceMax 1.1, JSON-UTF8
  S->>C: protocolHandshake: select 1.1, JSON-UTF8
  C->>S: protocolHandshake: select (echoed back)

  C->>S: connectionPinState: none
  S->>C: connectionPinState: none

  C->>S: accessMethodsRequest
  S->>C: accessMethods: id
  Note over C,S: data exchange — SPINE datagrams may now cross
```

The close handshake (§13.4.8) is symmetric and equally required; dropping the socket is not
a close. It belongs to data exchange, and carries a reason: `removedConnection` says the peer
has unpaired this node. Before data exchange a node ends a connection by the abort its current
phase defines.

```rust
handshake.handle_message(&msg, now);   // a frame arrived
handshake.poll_transmit();             // frames to send
handshake.poll_timeout();              // when the next SHIP timer fires
handshake.poll_event();                // "trust needed", "ready", "closed"
```

## The Pairing Service

The Pairing Service 1.0.0 lets an installer configure a control unit from a QR code and
have trust established with nobody asked anything. It is behind the `pairing` feature, on
by default, and both roles are implemented: `devA`, the
household device that evaluates requests (§9), and `devZ`, the control unit that announces
them (§8). The digest is an HMAC-SHA256 over the TXT record's fields in the order §7 fixes,
keyed by the printed secret and a fresh nonce, and a replay guard (§11) refuses a captured
announcement twice.

What is trusted is a **certificate fingerprint** rather than a SKI: §10.2 has it checked at
the TLS handshake and treated as equivalent, and §10.3 allows one control unit at a time.
Trust lives in the same store as SHIP's (§10.4). The timing rules — when a request is on
the air (§4.2) and when a node will consider one (§4.3) — are covered in
[Pairing](@/docs/networking.md#or-nobody-is-asked-at-all).

`Fingerprint` is the SHA-256 of the DER certificate in the 64-uppercase-hex wire form, and
is strict about case: the digest covers the text as sent.

Unknown QR payload keys are skipped on the way in (`SRIP-310/15`) and written back out
unchanged, so a tool that re-renders a code keeps fields it does not understand.

## Two nodes that dial each other at once

If both peers discover each other simultaneously, both dial, and two connections exist
where one should. SHIP §12.2.3 resolves it deterministically: the node with the **larger
SKI** keeps the **most recent** connection and drops the older; the node with the smaller
SKI waits three seconds, and then pings both and closes the older one itself. The most recent
is the one whose socket was opened last. The older is closed once the peer has answered on the
newer, or after two seconds, which gives the peer time to take the newer one up first.

Each node judges "most recent" by its own clock, so both can close and leave none
([enbility, 2025](https://enbility.net/blog/20250704-analysis-documents/)). The hazard is the
specification's, and `ship-go` applies the same rule. It is bounded here by one ping round, a
decision, then a redial.

## Framing

Each SHIP message is one binary WebSocket message whose first byte names its type
(§13.4.3); text frames are refused with 1003 (§10.3). The framing layer is a fuzz target.
