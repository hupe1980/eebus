+++
title = "Conformance"
description = "Which EEBUS test cases the tests cover, how eebus is run against eebus-go and OpenSSL, and where it departs from other implementations."
weight = 140
[extra]
seo_title = "EEBUS conformance and interoperability with eebus-go"
group = "Project"
+++

## Tests carry the certification's identifiers

`TC_SHIP_HELLO_002`, `TC_SPINE_COMP_006`, `TC_SPINE_RTS_005` and their siblings name the
tests that cover them, so `cargo test` is a pre-check for the laboratory and a failing
conformance test names its published test case.

All 203 abstract test cases of the LPC, LPP, MPC and MGCP High-Level Test Specifications are
carried as data and driven; `cargo test` prints 189/203, and the fourteen not covered are
exactly the device-level ones, listed with the reason and held to that by a test. See
[Certification](@/docs/certification.md).

## SHIP, SPINE and the Pairing Service, counted

The three test specifications below the use cases are carried in
`eebus::conformance::protocol`: every case of SHIP TS 1.0.0, SPINE TS 1.0.0 and the SHIP
Pairing Service TestSpec 1.0.0, with its heading, the requirements it verifies and the
conditions under which it applies. A case counts as covered when the doc comment of a
`#[test]` names it — a module doc or a code comment does not — and `cargo test` prints the
figure per specification and asserts the uncovered cases by name, in both directions:

| Test specification | Named by a test |
|---|---|
| SHIP TS 1.0.0 | 32/33 |
| SPINE TS 1.0.0 | 31/31 |
| SHIP Pairing Service TestSpec 1.0.0 | 37/40 |

```sh
cargo test --test conformance -- --nocapture protocol
```

prints the table and the uncovered cases, each with its reason. Three cover an option of the
parameter sheet this implementation does not take, and one is the device's to answer. Every
case in these three specifications is mandatory *where it applies*, and the parameter sheet
decides where: a SHIP case that needs an announced SHIP server applies only where
`PAR_shipSvc` is `"yes"`, a SPINE case about the Energy Guard only to a device whose `DUT
Actor` includes `EG`.

```rust
use eebus::conformance::protocol::{ParameterSheet, Specification};

let sheet = ParameterSheet::new()
    .declare("PAR_dutRole", "devA")
    .declare("PAR_eccOfDevA - brainpoolP384r1", "no");
assert!(sheet.unknown(Specification::PairingService).is_empty());
for case in Specification::PairingService.mandatory(&sheet) {
    println!("{} {}", case.id, case.title);
}
```

`ParameterSheet::unknown` reports a parameter the specification's sheet does not define,
because a misspelt one would quietly select fewer cases than the laboratory will run. The
one case no library can answer — the Pairing Service's ring buffer surviving a power cycle
— is in `protocol::DEVICE_LEVEL` with the reason and a procedure for the device's harness.

## The fourteen the library cannot answer

A factory reset, a power cut, a start-up duration, what the appliance actually draws: no
library can answer those for the device it is linked into. `eebus::conformance::harness`
provides seven procedures — each covering the LPC case and its LPP twin — carrying the
High-Level Test Specification's own steps, driven against a consumer's running binary.

```rust
use eebus::conformance::harness::{DeviceObservation, DeviceParameters, DeviceRun};

// §6.11.8: the start-up duration is not a number the specification fixes. It is one the
// manufacturer commits to in the parameter sheet, and is then held to.
let mut run = DeviceRun::new(
    DeviceParameters::new(Duration::from_secs(45))
        .failsafe(4_200.0, Duration::from_secs(2 * 3_600)),
);
run.observe(DeviceObservation::FactoryReset {
    limit_active: false,
    failsafe_watts: 4_200.0,
    failsafe_duration: Duration::from_secs(2 * 3_600),
});
println!("{}", run.report());
```

It judges against what the device declared — the failsafe defaults a reset must restore,
the `StartUpDur` a black start must return inside, the sixty seconds a rebooted Energy Guard
has to send a heartbeat and the limit after it. It does not press the button.

`Inconclusive` covers a run that proves nothing either way, such as a persistence test that
wrote back the value the device already held. `Skipped` is allowed only where the case is
not mandatory for this device — the two black starts are `r`, mandatory only for a device
that declares itself black-start capable.

`report().coverage()` gives the fourteen as a `Coverage`, to add to the 189 of 203 this
crate's own suite covers.

## Every claim points at a sentence

Citations live next to the code that satisfies them. To find them:

```sh
rg 'SHIP §|SPINE §|\[LPC-|\[OPEV-' src/
```

## Deliberate departures

Each of these differs from a reference implementation and follows the specification text
or the 2026 implementation guides.

**No "auto accept" mode, and `register` is never `true`.** SHIP IG §2.3 forbids both.

**Every table a peer can grow is capped**, where SHIP and SPINE cap none —
[Security](@/docs/security.md#resource-exhaustion) lists the bounds.

**A binding or subscription call acts only on the sender's own relations.** The client a
request names has to belong to the device SHIP authenticated, and a release has to come from
one of the relation's two partners; anything else is refused with `errorNumber` 7. A device
part left out is completed from the header. The reference implementation checks nothing,
which lets one paired peer release another's binding.

**Discovery is filed under the header's source, not the payload's device.** A peer's
detailed discovery describes the device the *header* says sent it; a payload naming another
device cannot file itself under that device, nor rename a record already held.

**A heartbeat counts only from the Energy Guard that holds the bindings.** A Controllable
System subscribes to the diagnosis feature of the entity that bound both its features
(LPC IG §3.8), and a heartbeat from any other peer on the network does not keep its
failsafe at bay.

**A pairing is decided while the peer waits.** An unapproved peer is held in the SHIP
`hello: pending` state and reported; approving its SKI completes the handshake it is
waiting in, refusing it answers `hello: aborted`.

**The SHIP Pairing Service trusts a certificate.** Its request names no SKI, so the trust
store holds a `PairedUnit` beside its SKI records and admits a peer whose fingerprint
matches — which §10.2 says "SHALL be seen like a successful trust in an SKI".

**A write the application never decides is abandoned** once §5.2.5's maximum response delay
has passed, and reported as `SpineEvent::WriteAbandoned`: an answer after that would reach a
peer that has already given up.

**`accessMethods.id` is populated**, which SHIP 1.1.0 makes mandatory and which a peer needs
in order to dial back in the other direction.

**TLS 1.2 only**, because §9 says 1.3 "is not considered in this version".

**Session resumption is off**, against §9.6's SHOULD —
[Security](@/docs/security.md#tls-1-2-mutual-no-resumption).

**`scale` is always sent**, per the SPINE IG §3.2.1 erratum, and a partial update merges into
the stored value rather than replacing it.

**Unsupported selectors are refused, not approximated** — `errorNumber` 8 rather than the
wrong entries.

**A deferred write is decided on the merged state.** The application is handed both: `data`
for the entries the write addresses, `resolved` for what they become (SPINE IG §3.3). The
reference implementations pass the fragment alone.

**A list entry without its identifiers is refused** — use-case IG §3.1 — rather than
appended as a new entry, which is what the reference implementations do. Which elements
*are* the identifiers comes from the Resource Specification's own Annex B.7, not from a
naming convention.

**The binding and subscription tables are served from the live relations** (§7.3.2, §7.4.2)
and **tailored to their recipient** (§7.4.3) — absent rather than empty when nothing concerns
them (Table 18). The whole table would tell every peer which other peers this device talks
to.

**Discovery is subscribed to** (§7.5.4), which is the only way a peer's *departing* entity
is ever heard about.

**A `scaledNumber` that overflows `f64` reads as nothing, not as infinity**, and a value
that is present but unrepresentable makes the whole write unusable rather than approximate.

**A negative ISO 8601 duration reads as zero**, not as its magnitude; a duration with no
components — bare `P` or `PT` — is refused.

**A SPINE device address belongs to one connection.** Routing is by that address, so a peer
that restates a different one, or claims one another connection holds, is disconnected.

**The `hello` prolongation is driven by the `pending` node** (§13.4.4.1.3): it is the side
holding the connection up, and granting a request restarts the granter's own
Wait-For-Ready-Timer.

**A malformed `specificationVersion` is refused**, which `TC_SPINE_COMP_006` calls the
recommended behaviour, while tolerating the one deviation it permits: a leading `v`.

**Unchanged data is not notified** (SPINE IG §2.4).

**The Subject Key Identifier extension is written by hand.** `rcgen` emits it only for
certificate authorities, and a SHIP node certificate is a leaf; without it a peer cannot
identify the node by the extension §12.2 expects.

## Interoperability, measured

**Recorded traffic.** `tests/fixtures/devices` carries fifteen datagrams captured from
eight devices — evcc and hardware by Elli, Kostal, Porsche, SMA, Spelsberg, Vaillant and
Viessmann — recorded with `eebus-go` and published as MIT-licensed
[`enbility/devices`](https://github.com/enbility/devices). Every one must parse, carry a
header this crate would accept off a socket, and resolve into a device model; between them
they name a dozen use cases and exercise eight feature types. They also seed the fuzz
corpora with shapes real hardware produces.

**A live peer, in both directions.** An opt-in suite runs `eebus-go`'s own examples in a
container at a **pinned** revision and drives the whole §14a exchange against them:

| Their example | Their role | This crate's role | Use cases | Who dials |
|---|---|---|---|---|
| `examples/controlbox` | Energy Guard | Controllable System: a heat pump and an inverter | LPC, LPP | this crate |
| `examples/evse` | Controllable System, both use cases on one entity | Energy Guard serving both directions | LPC, LPP | this crate |
| `examples/controlbox` | Energy Guard | Controllable System | LPC, LPP | **`eebus-go`** |

Each run asserts the lot: TLS 1.2 with mutual authentication, the five-phase SHIP
handshake, SPINE discovery, the binding and the subscription, and every limit written,
accepted and recorded. The production limit `eebus-go` writes as −100 W is applied as
100 W, and the box's failsafe values for both directions are acknowledged, with the shared
duration written once.

The image changes nothing in `eebus-go` but its examples, each change explained and
checked in `tests/interop/Dockerfile`. It starts the control box's heartbeat and fixes its
LPP scenario check. It adds `eebus-go`'s own LPP Controllable System to the EVSE, and has
the EVSE approve failsafe writes.

The third row is the direction §14a describes — the control box dials, the household
appliance listens — and exercises this crate's accept path. `eebus-go` discovers its peer
over mDNS, so it needs the host's network stack; the test skips with the reason where the
Docker daemon cannot provide it.

**Pointing the peer at a daemon of your own.** The same image runs against a listener
outside the container, such as a household daemon under development:

```sh
docker run --rm --network host eebus-interop-controlbox:pinned \
    controlbox -port 4713 -remoteski <the listener's SKI>
```

The comment block at the foot of `tests/interop/Dockerfile` is the recipe and lists the
three common pitfalls — mDNS rather than an address, an announcement that names its
addresses, and both SKIs exchanged first.

```sh
cargo test --features interop,full --test interop -- --nocapture
```

It is behind `required-features` and runs as its own CI job, so an ordinary `cargo test`
stays hermetic and needs no Docker. Because the peer is pinned, a failure means this crate
changed.

## How the crate is checked

| | |
|---|---|
| Unit and integration tests | `cargo test --workspace --features eebus/full` |
| Examples, end to end | `cargo run --example grid_limit`, `--example networked` |
| Both cryptography providers | the whole suite runs on `ring` and on `aws-lc-rs` |
| Property tests | round trips, the RFE merge laws and the wire arithmetic, via `proptest` |
| Real devices | fifteen datagrams from eight devices by seven manufacturers, parsed and resolved |
| A live peer, both ways | `eebus-go`'s own control box and EVSE in a container, at a pinned revision, doing the §14a exchange for LPC and LPP in each direction, and once with the peer dialling *in* to this crate's listener — opt-in, `--features interop` |
| Device-level conformance | `eebus::conformance::harness` — the fourteen cases a library cannot answer, as procedures a consumer runs against its own binary |
| What identifies a list entry | `tests/list_identifiers.rs` — derived from the Resource Spec's Annex B.7 and pinned per entry type |
| Actors against their own descriptors | `tests/use_case_delivery.rs` — every actor's subscriptions are what its scenario tables name, and the sweep is held to the source so a new use case cannot skip it |
| Fuzzing | five `cargo fuzz` targets, run nightly, seeded from the specification's examples **and** the device captures; their compilation checked on every push |
| Lints | `cargo clippy --workspace --all-targets --features eebus/full` with `-D warnings` |
| Documentation | `cargo doc` with `RUSTDOCFLAGS=-D warnings` |
| Documented counts | the generated model's size, held to the number the docs quote |
| Wire arithmetic | `cargo xtask check-floats` — no hand-rolled powers of ten or float casts where the wire meets a number |
| Minimum Rust version | `cargo +1.88.0 check` |
| TLS against another stack | `tests/interop_tls.rs`: the mandatory CBC suite with OpenSSL, in both roles |
| Embedded | `cargo build --no-default-features --target thumbv7em-none-eabihf`, then `cargo run --release` in `embedded/`: the core on a Cortex-M4F under QEMU, with flash, RAM, heap and stack budgets |

`--workspace` covers the code generator in `xtask/`; the fuzz targets are a separate
workspace. `--all-features` is not used: the two cryptography providers are mutually
exclusive, and `full` is everything on `ring`.

CI runs all of it on every push, and the long fuzzing nightly.
