# eebus

[![crates.io](https://img.shields.io/crates/v/eebus.svg)](https://crates.io/crates/eebus)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

An unofficial Rust implementation of EEBUS for heat pumps, wallboxes, inverters,
batteries, energy managers and § 14a EnWG control boxes (Steuerbox). It implements the SHIP
transport, the SPINE information model and both actors of 28 energy use cases, including LPC
and LPP.

[Getting started](https://hupe1980.github.io/eebus/docs/getting-started/) ·
[Use cases](https://hupe1980.github.io/eebus/docs/use-cases/) ·
[API reference](https://docs.rs/eebus) ·
[Changelog](https://github.com/hupe1980/eebus/blob/main/CHANGELOG.md)

## Install

Rust 1.88 or later is required. Choose the features for your target.

```sh
cargo add eebus --features full         # Tokio sockets, TLS with ring, and mDNS
cargo add eebus --no-default-features   # no_std protocol core with alloc
```

The default features are `std`, `pairing` and `conformance`. For a networked build with
the alternative TLS provider, use `--features runtime,mdns,aws-lc-rs`. TLS requires exactly
one provider. [Feature flags](https://hupe1980.github.io/eebus/docs/architecture/#feature-flags)

## Run a power limit exchange

From the repository root, run a control box and a heat pump against a virtual clock or over
loopback.

```sh
cargo run --example grid_limit
cargo run --example networked --features runtime,ring
```

An Energy Guard is one control box. Build it from its failsafe values, the limits a device
falls back on when the box goes silent. It serves each direction it has a value for, LPC
for consumption and LPP for production, under one heartbeat.

```rust
let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600))
    .consumption(4_200)
    .production(0);
let mut guard = EnergyGuardActor::new(client, diagnosis, failsafe, now)?;

// Every appliance, also one that connects later: at most 4.2 kW.
guard.require_all(Direction::Consumption, Some(LimitWrite::active(4_200)))?;

// One device: cap a 10 kW inverter at 40% of rated output. −4,000 W goes over SPINE.
guard.require(&inverter, Direction::Production, Some(LimitWrite::active(4_000)))?;
```

Request a limit as a nonnegative magnitude; the direction decides the sign on the wire. An
active zero caps the direction at zero, and `None` releases it. The guard writes its
failsafe values to every device after the first acknowledged limit, and reports each answer
as a `GuardEvent` that names the device and the direction. `next_limit_write` and
`next_failsafe_write` say when each write goes out, and what holds it.
[LPC and LPP guide](https://hupe1980.github.io/eebus/docs/limitation/)

`cargo run --example steuerbox --features runtime,mdns,ring` runs a § 14a control box that
limits a heat pump and an inverter over the network.

## Integrate

| Task | Guide |
|---|---|
| Pair devices by SKI, PIN or QR code, announce with `Addresses::auto()`, discover peers and run a network loop | [Networking](https://hupe1980.github.io/eebus/docs/networking/) |
| Know what a positive number means in every use case | [Sign conventions](https://hupe1980.github.io/eebus/docs/sign-conventions/) |
| Embed SHIP and SPINE in your own event loop | [Architecture](https://hupe1980.github.io/eebus/docs/architecture/) · [Embedded targets](https://hupe1980.github.io/eebus/docs/embedded/) |
| Discover features and apply partial updates | [SPINE engine](https://hupe1980.github.io/eebus/docs/spine/) |
| Regenerate the model from the EEBUS schemas | [Code generation](https://hupe1980.github.io/eebus/docs/codegen/) |

## Status

Pre-1.0: minor releases may break the Rust API. What is proven, and how:

- **The abstract test cases.** 189 of 203 LPC, LPP, MPC and MGCP cases run in
  `cargo test --test conformance`; the remaining 14 need a device. The protocol tests cite
  32/33 SHIP cases, 31/31 SPINE cases and 37/40 Pairing Service cases by identifier.
  [Coverage and test methods](https://hupe1980.github.io/eebus/docs/conformance/)
- **The § 14a control box.** `cargo test --test steuerbox` drives one Energy Guard serving
  LPC and LPP through the scenarios of the VDE FNN Hinweis on the control box's interfaces:
  limits, failsafe values, refusal, reconnection, a silent box and a silent household.
- **Another implementation.** CI runs `eebus-go` at a pinned revision: its control box
  limits a heat pump (LPC) and an inverter (LPP) built on this crate, and this crate's
  control box limits both directions of an `eebus-go` device, failsafe values included.
- **Pairing from a QR code.** CI pairs with `ship-go` through the SHIP Pairing Service, once
  as the device and once as the control unit, with nothing but the QR code.
- **Hostile input.** CI fuzzes SHIP frames, SPINE datagrams and the engine on every pull
  request and nightly, seeded with the specification's examples and real-device captures.
- **The embedded core.** CI runs the `no_std` core on a Cortex-M4F under QEMU, with its
  flash, RAM, heap and stack held to a budget.

What is not proven:

- **Certification.** No test lab has run this crate, and it carries no EEBUS certificate.
- **Breadth.** One independent peer, for pairing, LPC and LPP only. MPC, MGCP and the other
  use cases have no interop evidence, and no real Steuerbox, heat pump or inverter is in CI.
- **The FNN test cases.** The FNN *Testfallspezifikation Steuerbox* is available to members
  or for purchase, and has not been run. For protocol conformance it defers to the EEBUS
  test specifications, counted above.

```sh
cargo test --workspace --features eebus/full
```

## License

MIT or Apache-2.0, at your option. EEBUS® is a trademark of EEBus Initiative e.V.
This project is independent of the Initiative.
