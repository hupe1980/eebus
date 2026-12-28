+++
title = "Scope and non-goals"
description = "What the eebus crate implements, and what it leaves out: JSON-UTF16, Brainpool curves, enhanced-mode routing and persistence."
weight = 35
[extra]
seo_title = "Scope and non-goals"
group = "Foundations"
+++

## What it sets out to do

1. **Certifiable** implementations of LPC, LPP, MPC and MGCP on **both** sides of each.
   Every other use case likewise ships both sides.
2. **Correct where the reference implementations deviate**, and explicit about the
   difference. Each departure is listed under [Conformance](@/docs/conformance.md).
3. **Implementation-guide compliant by construction.** The 2026 guides' rules — mandatory
   `scale`, the heartbeat-then-limit sequence gate, no auto accept, the binding lock — live
   in types and defaults, not in an integrator's checklist.
4. **A sans-IO core**, so every timer in the standard is an ordinary unit test and the same
   code runs under Tokio, in a simulator, or on a microcontroller.
5. **`no_std + alloc`** for everything below the socket.
6. **No `unsafe`** anywhere (`#![forbid(unsafe_code)]`), and every parser the network can
   reach behind a fuzz target.

## What it deliberately does not do

**Being an energy manager.** The crate provides actors and events. What limit the grid
needs, and whether a device can follow one, are the application's only decisions.

**The JSON-UTF16 message format.** Negotiated away during the handshake; UTF-8 only.

**SHIP commissioning** (`commissioningRequest`, `keyMaterialRequest`, …). The Installation
Requirements Annex A.6 does not require it.

**Brainpool curves.** secp256r1 only, unless a regulator demands otherwise. The API does
not hard-code the curve.

**Enhanced-mode SPINE routing** — destination lists, forwarding on another node's behalf.
A datagram addressed elsewhere is answered with `errorNumber` 5.

**Persistence.** Everything that must survive a restart is reachable —
`Identity::certificate_pem` and `key_pem` (restored with `Identity::from_pem`),
`TrustStore::to_json`, `AuditLog::drain`, `CsConfig`. Where and how long
it is kept is the application's decision.

**A telemetry module, a CLI, C FFI, language bindings.** Each is a product of its own.
