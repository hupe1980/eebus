+++
title = "Status"
description = "What eebus has proven, the test or CI job behind each claim, and what is not proven."
weight = 133
[extra]
seo_title = "Status: what is proven"
group = "Project"
+++

eebus is pre-1.0: a minor release may break the Rust API. This page states what is proven,
the command or CI job that proves it, and what is not proven.

## Proven

| Claim | Evidence |
|---|---|
| The LPC, LPP, MPC and MGCP abstract test cases are covered, except those that need a device | `cargo test --test conformance` prints the count and lists the device-level remainder. See [Conformance](@/docs/conformance.md) |
| SHIP, SPINE and Pairing Service test cases are covered where they apply to a library | Tests carry the published identifiers; the counted table is on [Conformance](@/docs/conformance.md) |
| A § 14a control box speaks LPC and LPP at once | `cargo test --test steuerbox`, described below |
| Another implementation accepts what this crate sends, and the reverse | CI runs `eebus-go` at a pinned revision over TLS: its control box limits this crate's heat pump (LPC) and inverter (LPP), and this crate's control box limits both directions of an `eebus-go` device and leaves it holding the box's failsafe values |
| A QR code is enough to pair with another implementation | CI runs `tests/interop/pairing.sh`: `ship-go` at a pinned revision and this crate find each other by mDNS and pair through the SHIP Pairing Service, in both roles |
| Malformed input does not crash the stack | CI fuzzes SHIP frames, SPINE datagrams and the engine: briefly on every pull request, for ten minutes per target every night |
| The core runs on a microcontroller | CI runs the `no_std` core on a Cortex-M4F under QEMU, with flash, RAM, heap and stack held to a budget. See [Embedded targets](@/docs/embedded.md) |
| The merge rules and the limitation state machine are pinned by their tests | `scripts/mutants-check.sh` changes the code of both and compares what no test notices with a committed list, each entry with its reason |
| The examples work over real sockets | CI runs `cargo xtask simulators`: a control box and a heat pump exchange limits and failsafe values over TLS |

### The control box suite

`tests/steuerbox.rs` puts one Energy Guard serving LPC and LPP in front of a household with
a heat pump (LPC) and an inverter (LPP), and drives what a § 14a control box goes through:

- the opening sequence, with one heartbeat for both use cases;
- each limit to its own use case, an expiring limit, and a release;
- the failsafe values for consumption and feed-in, written to both devices, and a
  per-device override;
- a device that refuses a limit, and the backoff after it;
- a reconnection, and a box that restarts;
- a silent box, after which both devices hold the box's failsafe values rather than their
  factory values;
- a silent household, reported per direction and recorded in the audit log;
- a device that plays both use cases on one entity, which gets one failsafe duration.

The scenarios follow the VDE FNN Hinweis *Schnittstellen der Steuerungseinrichtung* (2025),
which requires the failsafe values for consumption and feed-in and the logging of a
communication fault, and the EEBUS test cases for the Energy Guard. Each test names the
`ATC_*` cases it covers.

## Not proven

- **Certification.** No test lab has run this crate, and it carries no EEBUS certificate.
  [Certification](@/docs/certification.md) describes what a lab would run.
- **Breadth of interoperability.** One independent implementation, and only for pairing, LPC
  and LPP. MPC, MGCP and the other use cases have no interop evidence. No real control box,
  heat pump or inverter is in CI.
- **The FNN test cases.** The FNN *Testfallspezifikation Steuerbox* is available to members
  or for purchase, and has not been run. For protocol conformance it defers to the EEBUS
  test specifications; [Conformance](@/docs/conformance.md) counts what is covered.
