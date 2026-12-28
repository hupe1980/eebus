+++
title = "Embedded targets"
description = "eebus on a microcontroller: the no_std + alloc protocol core, run on a Cortex-M4F in CI with flash, RAM, heap and stack budgets."
weight = 120
[extra]
seo_title = "EEBUS on microcontrollers: no_std on Cortex-M"
group = "Deployment"
+++

Everything below `runtime` builds for `no_std + alloc`:

```sh
cargo build --no-default-features --target thumbv7em-none-eabihf
```

## What is measured on the target

`embedded/` in the repository is a firmware image of the protocol core for ARM's MPS2 AN386
board (Cortex-M4F). `cargo run --release` in that directory builds it and runs it under
`qemu-system-arm`:

- every example datagram from the SPINE specification decodes, re-encodes and decodes equal,
  and a SPINE engine takes each one;
- a datagram round-trips through a SHIP data frame;
- an unknown element nested 10,000 levels deep decodes, directly and inside a SHIP frame;
- flash, static RAM, peak heap and peak stack are printed, and each is held to a budget.

The budgets are constants at the top of `embedded/src/main.rs`; the run prints the current
figures next to them. Raising one is a reviewed one-line change.

## Nesting and the stack

A peer chooses how deeply its JSON nests. Known content recurses once per schema level, and
neither schema defines a recursive type, so that depth is fixed. Unknown content is skipped
without recursion at any depth. A SHIP frame's payload is held as `codec::RawJson`, the JSON
text it arrived in, and decoded once, straight into a datagram, so no JSON tree is built for
it.

## What you get

The codec, the model, the SHIP framing and handshake, the SPINE engine and every use case:
the whole protocol.

## What you supply

You own the TCP stack — smoltcp, a vendor library, whatever the part provides — and the timer.
The sans-IO core asks for both through its ordinary interface:

```rust
engine.handle_datagram(&datagram, now);   // bytes you read from your stack
while let Some(out) = engine.poll_transmit() { /* write it back */ }
let deadline = engine.poll_timeout();     // arm your timer for this
```

`now` is whatever monotonic instant your platform offers.

## What is not available

`std` brings in `serde/std`, `serde_json/std` and `thiserror/std`; without it, errors
implement `core::fmt::Display` rather than `std::error::Error`. TLS is not available in
`no_std` — `rustls` needs `std` — so on a controller you supply a TLS implementation from
your platform's stack and hand the crate the plaintext.

## Why the fuzzing matters here

Five `cargo fuzz` targets cover everything reachable from the network: SHIP framing, the
JSON codec, the QR payload, the TXT record, and a whole datagram through the engine. On a
controller a panic is a reboot, and a reboot during a grid event is what §14a exists to
prevent.
