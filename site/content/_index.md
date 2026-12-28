+++
title = "eebus"
template = "index.html"
[extra]
landing = true
lede = "Connect appliances and energy managers with the SHIP transport, SPINE device model and 28 energy use cases."
status = "Rust 1.88+ · MIT or Apache-2.0"

hero_code = """
```rust
// One control box, both directions, failsafe values for each.
let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600))
    .consumption(4_200)
    .production(0);
let mut guard = EnergyGuardActor::new(client, diagnosis, failsafe, now)?;

// Every appliance, also one that connects later: at most 4.2 kW.
guard.require_all(Direction::Consumption, Some(LimitWrite::active(4_200)))?;
// One device: cap a 10 kW inverter at 40% of rated output, −4,000 W over SPINE.
guard.require(&inverter, Direction::Production, Some(LimitWrite::active(4_000)))?;
for event in guard.handle_event(&mut engine, &event, now) {
    if let GuardEvent::LimitAccepted { direction, limit, .. } = event {
        println!("{direction} {limit} accepted"); // "production 4000 W accepted"
    }
}
```
"""

[[extra.stats]]
value = "830"
label = "SPINE types, generated"
[[extra.stats]]
value = "28"
label = "use cases, both actors"
[[extra.stats]]
value = "no_std"
label = "core, run on Cortex-M4F in CI"
[[extra.stats]]
value = "TLS 1.2"
label = "mutual auth, SKI-pinned"

[[extra.features]]
title = "Embedded or networked"
body = "Drive SHIP and SPINE with your own clock and transport, or use the Tokio runtime for TLS, WebSocket and mDNS. CI runs the core on a Cortex-M4F."

[[extra.features]]
title = "A § 14a control box in one type"
body = "One Energy Guard limits consumption and feed-in under one heartbeat, and cannot be built without failsafe values. It writes in the order the implementation guide requires and says when each write goes out."

[[extra.features]]
title = "Exact power, one sign rule"
body = "Limits and battery setpoints keep the exact value from the wire. One table states the sign convention for every use case."

[[extra.features]]
title = "Measured conformance"
body = "Library tests exercise 189 of 203 abstract test cases for the grid use cases. CI exchanges LPC and LPP limits with eebus-go and pairs with ship-go, in both roles."

[[extra.faq]]
q = "What is EEBUS?"
a = "EEBUS is an open standard that connects heat pumps, wallboxes, batteries and inverters with energy managers and the grid operator. SHIP is its transport, SPINE its information model, and use cases such as LPC say what devices do. See [What EEBUS is](@/docs/introduction.md)."

[[extra.faq]]
q = "What are LPC and LPP?"
a = "Limitation of Power Consumption and Limitation of Power Production: the EEBUS use cases with which a control box or energy manager caps what a device draws or feeds in. They are the technical basis for § 14a EnWG and § 9 EEG. See [LPC and LPP](@/docs/limitation.md)."

[[extra.faq]]
q = "Does eebus implement the § 14a EnWG control box (Steuerbox)?"
a = "Yes. The Energy Guard of LPC and LPP limits consumption and feed-in with mandatory failsafe values, as the VDE FNN Hinweis on the control box's interfaces requires. The appliance side, the Controllable System, is included."

[[extra.faq]]
q = "Is eebus EEBUS-certified?"
a = "No. It drives 189 of 203 abstract test cases of LPC, LPP, MPC and MGCP and is tested against eebus-go, but no test lab has run it. The [Status](@/docs/status.md) page lists what is proven."

[[extra.faq]]
q = "Does eebus work with eebus-go?"
a = "Yes. CI runs eebus-go at a pinned revision and exchanges LPC and LPP limits and failsafe values in both roles, over TLS. It also pairs with ship-go, the SHIP library of eebus-go, from a QR code."

[[extra.faq]]
q = "How do EEBUS devices pair?"
a = "Either a person approves the other device's SKI, or a control unit scans the device's QR code and the SHIP Pairing Service establishes trust in both directions. With eebus the second is one call, `Hub::request_pairing`. See [On a network](@/docs/networking.md)."

[[extra.faq]]
q = "Can EEBUS control a battery?"
a = "Yes, with the use case Control of Battery (COB): an energy manager sets charge and discharge power, and the inverter falls back to a failsafe setpoint when the manager goes silent. eebus implements both sides. See [Inverters, PV and batteries](@/docs/storage.md)."

[[extra.faq]]
q = "Can eebus run on a microcontroller?"
a = "Yes. The protocol core is `no_std` with `alloc`, and CI runs it on a Cortex-M4F under QEMU. Sockets, TLS and mDNS are optional features."

[[extra.faq]]
q = "Which EEBUS use cases does eebus support?"
a = "28, each with both actors: LPC and LPP, MPC and MGCP, and the e-mobility, inverter, battery and heat-pump use cases. See [Use cases](@/docs/use-cases.md)."

+++

## The exchange, end to end

A control box discovers a heat pump, establishes trust and writes a power limit.
The appliance acknowledges the write over the same connection.

```mermaid
flowchart LR
  mdns["mDNS-SD<br><small>find it</small>"]
  tcp["TCP<br><small>connect</small>"]
  tls["TLS 1.2<br><small>mutual auth</small>"]
  ws["WebSocket<br><small>framing</small>"]
  ship["SHIP<br><small>handshake, trust</small>"]
  spine["SPINE<br><small>model, bindings</small>"]
  uc["use case<br><small>the decision</small>"]

  mdns --> tcp --> tls --> ws --> ship --> spine --> uc

  classDef s fill:#e6f5ef,stroke:#0b8f63,color:#101620;
  classDef d fill:#0b8f63,stroke:#0b8f63,color:#fff;
  class mdns,tcp,tls,ws,ship,spine s
  class uc d
```

## Who it is for

| You are building | You need | Start at |
|---|---|---|
| A heat pump, wallbox, battery or inverter that must accept a §14a limit | the Controllable System actors, the tester hooks, `no_std` | [Getting started](@/docs/getting-started.md), then [LPC and LPP](@/docs/limitation.md) |
| An energy manager or grid control box that issues limits | the Energy Guard and Monitoring Appliance actors, `Hub` with its listener, browse and pairing | [On a network](@/docs/networking.md) |
| A gateway, simulator or test harness | the sans-IO core, without sockets | [Architecture](@/docs/architecture.md) |
