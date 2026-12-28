+++
title = "Inverters, PV and batteries"
description = "MOI, MPS and MOB report what an inverter, a PV string and a battery do. COB controls the battery: setpoints, failsafe values and the grid frame."
weight = 95
[extra]
seo_title = "EEBUS for inverters, PV and batteries: MOI, MPS, MOB, COB"
group = "Use cases"
+++

Four use cases cover the generation side of a building, nested the way the hardware is: an
**inverter** with **PV strings** on one DC bus and a **battery** on another, presenting one
AC connection to the house.

| Use case | Actor | What it answers |
|---|---|---|
| **MOI** — Monitoring of Inverter | Inverter | apparent and reactive power, yields, cos φ |
| **MPS** — Monitoring of PV String | PVString | what each string is producing, on its DC side |
| **MOB** — Monitoring of Battery | Battery | power, current, voltage, energy, state of charge |
| **COB** — Control of Battery | Inverter | what the battery *should* do |

## Layering, not repetition

MOI §2.5.1: an inverter **SHALL** also support
[MPC](@/docs/monitoring.md), which carries the ordinary AC values — active power, current,
voltage, frequency. MOI adds only what is specific to a machine converting DC into AC:
apparent and reactive power, the power factor, the four yield counters, the nameplate, and
a component temperature.

The same nesting appears in the entity tree. A `PVString` and a `Battery` are sub-entities
of an `Inverter`, and an installation with two roofs has two `PVString` entities under one
inverter, so MPS shows a shaded or failing string that a building's total hides.

## One measurement layer, eleven use cases

MOI, MPS and MOB are built on the same `usecases::monitoring` machinery as MPC, MGCP,
EVCEM, EVSOC, COB and the three HVAC thermometers:

```rust
use eebus::usecases::mob;
use eebus::usecases::monitoring::{Measurand, Quantity};

let mut battery = mob::monitored_unit(1)
    .with(Measurand::unphased(Quantity::DcPower))
    .with(Measurand::unphased(Quantity::StateOfCharge));
```

`Measurand::unphased` is the DC counterpart of `total` and `on`. A direct-current
measurement has no phases, and the parameter description **omits** `acMeasuredPhases`
rather than defaulting it to `abc`. `mob::monitored_unit` and `mps::monitored_unit` are
direct-current connections, and say so: `powerSupplyType` and every `voltageType` are `dc`,
as the MOB and MPS tables require (`MonitoredUnit::direct_current`).

Signs follow the load convention ([MOB-001], [MPS-001], [MOI-001]): a charging battery is
positive, a discharging one negative, a producing PV string negative, and an inverter's
yields negative. [Sign conventions](@/docs/sign-conventions.md) has every use case.

Three of a battery's values are easy to confuse and are separate quantities:

* `stateOfCharge` is a **percentage** — how full.
* `stateOfEnergy` is **watt-hours** — how much is in there.
* `useableCapacity` is **watt-hours** — how much it could hold, after ageing.

## COB — the other control use case

Everything above reads; COB writes. It has the same safety shape as the
[LPC/LPP pair](@/docs/limitation.md): a heartbeat, a failsafe state, a Failsafe Duration
Minimum between two and twenty-four hours, and a state machine that fails *towards* a
known-safe number rather than towards the last thing it was told.

A manager may control a battery in either of two frames. On the state machine,
`BatteryControl`:

```rust
use eebus::usecases::cob::{ControlMode, Frame, SetpointWrite};

// "Charge at 3 kW."
inverter.on_control_mode(ControlMode::Power, true, now);
inverter.on_setpoint(Frame::Power, &SetpointWrite::active(3_000), true, now);

// Or: "hold the grid connection at zero, and work the rest out yourself."
inverter.on_control_mode(ControlMode::Pcc, true, now);
inverter.on_setpoint(Frame::Pcc, &SetpointWrite::active(0), true, now);
```

Each frame has a setpoint, a default, a failsafe value and constraints of its own, because a
number that is right in one is wrong in the other: 0 W at the battery idles it, and 0 W at the
grid connection has it follow the house. A setpoint written for the frame that is not in force
applies once that frame is. A manager may not choose `auto`, the inverter's own logic.

`CobConfig::new` takes the `Bounds` of both frames; `with_default(frame, watts)` and
`with_failsafe(frame, watts)` set the values the inverter falls back to, 0 W otherwise.

`pcc` suits self-consumption optimisation: the inverter, which reacts to the grid
connection in milliseconds, does the arithmetic.

Two details:

**The sign convention is passive** ([COB-001/1]): positive is consumption, negative is
production. A setpoint of −3 000 W is discharging at three kilowatts. Every use case's rule
is on [one page](@/docs/sign-conventions.md).

**Every power is exact.** The setpoint, default and failsafe values are stored as the
`ScaledNumber` that was written or configured, and published back unchanged.
`SetpointWrite::active` takes whole watts, a `ScaledNumber` or an `f64` (kept to a
milliwatt). `ScaledNumber::to_i64()` returns whole watts without float arithmetic.

### Both sides on an engine

`InverterActor` publishes the inverter, answers the manager's writes and watches its
heartbeat:

```rust
let mut inverter = InverterActor::install(features, config, &mut engine, now);

for event in inverter.handle_event(&mut engine, &spine_event, now) {
    if let InverterEvent::Decided { .. } = event {
        store(inverter.control().config());     // §2.6.4.1: kept over a restart
    }
}
drive_battery(inverter.control().effective());
```

One manager controls an inverter: it holds the bindings on both features, and only its
heartbeat counts. A write is applied whole or not at all. One outside the constraints, or for
the mode `auto`, is refused. `handle_event_with` also asks your code whether the machine can
follow.

`CemActor` finds the inverters, binds, reads what they offer, and writes:

```rust
for peer in cob::locate_all(engine.peer(&device).unwrap()) {
    cem.attach(&mut engine, peer, now);
}
// Discharge at 2.5 kW for a quarter of an hour.
cem.control(&mut engine, &unit, Frame::Power, SetpointWrite::active_for(-2_500, quarter), now)?;
cem.require(&mut engine, &unit, Change::Failsafe(Frame::Power, ScaledNumber::whole(0)), now)?;
```

A requirement stands: it is written once the inverter can take it, after a heartbeat, and
again after a reconnection or a failsafe. What goes unanswered is written anew with the
duration that is left. `CemEvent` reports each answer. `bounds_of` gives the range the
inverter accepts.

An inverter may choose `auto` on its own, and the manager leaves it there
(`CemEvent::ModeChanged`). A failsafe that only the inverter noticed ends in `auto` too. The
manager tells them apart by an active setpoint the inverter dropped; where you require none,
require the mode again.

Without an actor, `cob::setpoint_write_data` and `setpoint_withdrawals` build the write for
[`write_entries`](@/docs/spine.md#change-one-entry-of-a-peer-s-list), `read_setpoint_write` reads it, and `configured_power_payload` and `read_configured_power` do so for the default and
failsafe keys.

**Which setpoint `power` mode uses depends on the machine.** A *battery inverter* has only
an AC side, so [COB-011] sets AC power. A *hybrid inverter* also has PV strings on its DC
bus, so [COB-012] sets DC power and the AC side is whatever the sun leaves over.
`InverterKind` is therefore a constructor argument.

## Deactivated is not zero

[COB-917]: a deactivated setpoint hands the inverter to its **default setpoint**, a configured number: not zero, and not the last thing the manager
said. The frame in force decides which default. `EffectiveControl` names what is driving the
machine:

```rust
EffectiveControl::Setpoint(value)   // the manager's number, exactly
EffectiveControl::Default(value)    // deactivated or expired  [COB-917]
EffectiveControl::Failsafe(value)   // the manager went quiet  [COB-913]
EffectiveControl::Autonomous        // the inverter's own logic

inverter.effective().scaled()       // Some(ScaledNumber), or None when autonomous
inverter.effective().watts()        // the f64 view
```

Which of the four applies is not visible on the wire.
