+++
title = "LPC and LPP"
description = "Limit power consumption (LPC) and production (LPP) for § 14a EnWG and § 9 EEG: scenarios, failsafe state machine, Energy Guard and Controllable System."
weight = 80
[extra]
seo_title = "LPC and LPP: § 14a EnWG power limits in Rust"
group = "Use cases"
+++

In **Limitation of Power Consumption** an Energy Guard tells a Controllable System how much
power it may draw, and the system honours it. **Limitation of Power Production** is
the same thing for feed-in. Together they are the technical basis for §14a EnWG and §9 EEG.

## The exchange, end to end

From a fresh connection to an acknowledged limit. The binding grants the right to write,
the subscription makes the heartbeat arrive, and §2.11 evaluates a limit only with a recent
heartbeat behind it — from the Energy Guard entity that holds both bindings (the feature
the Controllable System subscribed to under §3.8), not from any other peer.

```mermaid
sequenceDiagram
  autonumber
  participant EG as Energy Guard<br>(control box)
  participant CS as Controllable System<br>(heat pump)

  rect rgb(230, 245, 239)
    Note over EG,CS: pre-scenario communication (§3.3)
    EG->>CS: read nodeManagementDetailedDiscoveryData
    CS-->>EG: entities, features, roles
    EG->>CS: read nodeManagementUseCaseData
    CS-->>EG: LPC · ControllableSystem · scenarios 1–4
    EG->>CS: bindingRequest LoadControl
    EG->>CS: bindingRequest DeviceConfiguration
    CS-->>EG: granted
    EG->>CS: read loadControlLimitDescriptionListData
    CS-->>EG: limitId 7 · obligation · consume · W
    EG->>CS: read loadControlLimitListData
    CS-->>EG: limitId 7 · isLimitChangeable true
    EG->>CS: read deviceConfigurationKeyValueDescriptionListData
    CS-->>EG: failsafe keys 5 and 6
    EG->>CS: subscriptionRequest ×4 · LoadControl · DeviceConfiguration<br>DeviceDiagnosis · ElectricalConnection
    CS-->>EG: granted
    CS->>EG: subscriptionRequest DeviceDiagnosis
    EG-->>CS: granted
  end

  EG->>CS: notify deviceDiagnosisHeartbeatData
  Note right of CS: §2.11 — a limit is evaluated only<br>with a heartbeat inside 60 s
  EG->>CS: write loadControlLimitListData limitId 7 · 4200 W
  Note left of CS: the appliance decides:<br>can it follow this?
  CS-->>EG: result errorNumber 0
  Note over EG,CS: under §14a EnWG that acknowledgement<br>*is* the record the operator must produce
  EG->>CS: write deviceConfigurationKeyValueListData key 5 · 4200 W
  EG->>CS: write deviceConfigurationKeyValueListData key 6 · PT2H
  CS-->>EG: result errorNumber 0, for each
  Note left of EG: the failsafe values follow the<br>first acknowledged limit (§2.11)
```

## The four scenarios

1. **Control the active power limit** — the limit itself, with an optional duration,
   acknowledged or refused.
2. **Failsafe values** — what applies when the Energy Guard falls silent, and for how long
   at minimum.
3. **Heartbeat** — a message every sixty seconds in each direction; its absence is what
   triggers the failsafe.
4. **Constraints** — the nominal maxima, so the Energy Guard knows what it is limiting.

## The state machine

A Controllable System is always in one of these states:

```mermaid
stateDiagram-v2
  direction LR
  [*] --> init

  init: init
  note right of init
    A restart begins limited by the
    failsafe value, not unlimited.
  end note

  unlctrl: unlimited/controlled
  limited: limited
  failsafe: failsafe state
  unlauto: unlimited/autonomous

  init --> limited: limit written, heartbeat recent
  init --> unlctrl: limit refused, or deactivated
  init --> unlauto: nothing arrives within 120 s

  unlctrl --> limited: an active limit
  limited --> unlctrl: deactivated, or the duration runs out
  limited --> failsafe: no heartbeat for 120 s
  unlctrl --> failsafe: no heartbeat for 120 s
  failsafe --> limited: heartbeat, then an active limit
  failsafe --> unlctrl: heartbeat, then a refusal
  failsafe --> unlauto: the failsafe duration elapses
  unlauto --> limited: heartbeat, then an active limit
  unlauto --> unlctrl: heartbeat, then a refusal
```

**`unlimited/controlled`** means an Energy Guard is present and asking for nothing; a
refusal also leads here, because it proves a controller is there.
**`unlimited/autonomous`** means nobody is in control and the device runs its own logic,
which it may do only once the failsafe duration has elapsed.

The failsafe is mandatory. §14a fixes 4.2 kW as the floor an installation must keep
available, and the failsafe duration has a minimum.

```rust
use core::time::Duration;
use eebus::usecases::limitation::{ControllableSystem, CsConfig};

// A heat pump that falls back to the 4.2 kW §14a leaves it, for at least two hours.
let system = ControllableSystem::new(
    CsConfig::new(4_200.0, Duration::from_secs(2 * 3_600)).with_nominal_max(11_000.0),
    Duration::ZERO,
)?;
```

`new` refuses a configuration the appliance could not hold: a failsafe limit that is
negative or not finite, a duration outside 2–24 hours, or a longest duration below the
configured one.

A guard that asks for a longer failsafe duration than the appliance accepts is refused, and
the appliance then holds its own maximum ([LPC-022/5]).

## One appliance, both directions

A storage inverter draws from the grid and feeds into it. It is one actor with one state
machine per direction, on one `LoadControl`, one `DeviceConfiguration` and one heartbeat:

```rust
let storage = ControllableSystemActor::builder(features)
    .consumption(ControllableSystem::new(CsConfig::new(4_200, two_hours), now)?)
    .production(ControllableSystem::new(CsConfig::new(0, two_hours), now)?)
    .install(&mut engine, now)?;

let drawing = storage.system(Direction::Consumption);   // Option<&ControllableSystem>
```

* Each limit moves its own state machine. One guard's silence moves both, with one
  `CsEvent::StateChanged` each.
* A write that carries both limits has one answer, so both are applied or neither is. The
  same holds for the failsafe values.
* The failsafe duration is one value for the appliance. It is writable while either
  direction permits it, and `install` refuses two systems that start with different ones.
* An appliance limited in one direction gives the builder one system.

## The application decides

Pass each event to the Controllable System actor. For a readable limit, the policy receives
the merged state of the addressed entry and decides whether the appliance can apply it.
The actor handles the result message and audit record.

```rust
for event in pump.handle_event_with(&mut engine, &event, now, decide) {
    if let CsEvent::LimitDecided { direction, write, outcome, .. } = event {
        println!("{direction}: {} W, active={}: {outcome:?}", write.watts(), write.is_active);
    }
}
```

A policy for an inverter receives a positive magnitude for a nonzero production cap.
Use `write.is_active` to distinguish an active zero from a release. Applications that
always follow valid limits can use `handle_event`.

## Refusing a limit by policy

Only the peer holding the `LoadControl` binding can write a limit. Use
`handle_event_with` to apply device policy. LPC §2.2 permits an appliance to refuse
for self-protection, safety or a regulatory requirement. An energy manager may also
refuse if uncontrolled loads prevent it from meeting the limit.

The following example assumes a directly controlled heat pump with a configured
4,200 W minimum. Use the floor applicable to the installation.

```rust
use eebus::usecases::limitation::{Direction, LimitWrite, LocalDecision, RejectReason};

/// Configured minimum for this installation.
const FLOOR_WATTS: f64 = 4_200.0;

fn policy(_: Direction, write: &LimitWrite) -> LocalDecision {
    if write.is_active && write.watts() < FLOOR_WATTS {
        LocalDecision::Reject(RejectReason::Regulatory)
    } else {
        LocalDecision::Apply
    }
}

pump.handle_event_with(&mut engine, &event, now, policy);
```

The refusal goes to the guard as `errorNumber` 7 with no reason attached ([LPC-003]). It is
recorded in `pump.audit()` as `Refused(CannotApply(Regulatory))`, with the device address
of the peer that sent it. The heartbeat gate is checked first: a write with no recent
heartbeat is `NoRecentHeartbeat` whatever the policy answers.

An energy manager can allocate its total limit among several appliances, including
a 0 W allocation. Apply a site-wide floor at the manager. A refusal keeps a
`limited` system limited. In `init` or `failsafe`, a policy refusal transitions
to `unlimited/controlled` (LPC-902, LPC-907, LPC-918).

Run the example policy with `cargo run --example heat_pump --features full -- --floor 4200`.

## Exact values

The local API accepts a nonnegative magnitude for both directions. A 10 kW inverter
limited to 40% of rated output receives a −4,000 W active production limit. Its local
policy sees 4,000 W and its SPINE readback reports −4,000 W.

| Grid request | Local `require` argument | LPC wire value | LPP wire value | `isLimitActive` |
|---|---|---:|---:|---|
| Limit to 4 kW | `Some(LimitWrite::active(4_000))` | +4,000 W | −4,000 W | `true` |
| Limit to zero | `Some(LimitWrite::active(0.0))` | 0 W | 0 W | `true` |
| Release the limit | `None` | 0 W | 0 W | `false` |

The sign applies specifically to the Active Power Production Limit. Failsafe Production
Active Power Limit, Power Production Nominal Max and Contractual Production Nominal Max
all use nonnegative wire values. The tester signal `lpp:limit` follows the active limit’s
wire sign. Application policies and audit records report the magnitude. When
`isLimitActive` is false the peer ignores the numeric limit. See §2.8.1 and Tables 22–23 of
the [LPP technical specification](https://www.eebus.org/specifications/).

Every constructor takes `impl IntoScaled`: whole watts, an exact `ScaledNumber`, or an
`f64` kept to three decimals. Values are held exactly through the guard, the appliance's
policy and the audit log, and print exactly. Every use case's sign rule is on
[one page](@/docs/sign-conventions.md).

```rust
let config = CsConfig::new(ScaledNumber::new(42_005, -1), failsafe_duration);
guard.require(&device, Direction::Consumption, Some(LimitWrite::active(3_000)))?;
let pump = actor.system(Direction::Consumption).expect("a heat pump is limited in what it draws");
let applied = pump.effective_limit();            // prints "3000 W (active)"
```

## The other half: the Energy Guard

One `EnergyGuardActor` is one control box. It plays the Energy Guard of every direction it
has failsafe values for, and sends one heartbeat for all of them: a § 14a box that limits a
heat pump and an inverter speaks LPC and LPP through the same guard.

```rust
let failsafe = FailsafeValues::new(Duration::from_secs(2 * 3_600))
    .consumption(4_200)   // LPC: what the household may draw while the box is silent
    .production(0);       // LPP: what it may feed in
let mut guard = EnergyGuardActor::new(client, diagnosis, failsafe, now)?;

// What the grid requires right now, before the first connection. None is a release.
guard.require_all(Direction::Consumption, Some(LimitWrite::active(4_200)))?;
guard.require_all(Direction::Production, None)?;
```

The failsafe values are required: a device that is never sent them falls back on its
factory values when the box goes silent, and some lift the limit entirely. The guard
cannot be built without a value for at least one direction, and it serves exactly the
directions it has a value for. Announce the matching use cases, `lpc::ENERGY_GUARD` and
`lpp::ENERGY_GUARD`, on the guard's entity.

### State the grid situation first

Call `require_all` for every direction before the hub starts, with the limit in force from
the application's own storage. The guard owes every device an opening limit write as soon as
it is commissioned (§2.11). With nothing stated, that write is a deactivation, so a box that
restarts during a curtailment would release its devices. `GuardEvent::RequirementMissing`
reports a device taken up with nothing stated; the opening write follows within a few
messages.

`require_all` covers the devices attached now, those that are away and those that appear
later. `require` states an exception for one device, until the next `require_all`. Both are
kept across a reconnection, and the opening write then carries the requirement (§2.13).
`GuardEvent::LimitAccepted` reports the acknowledgment; every event names its device and its
direction. A direction the guard does not serve returns `RequireError::NotServed`; an invalid
value returns `RequireError::Invalid` and keeps the existing requirement.

A duration (`LimitWrite::active_for`) runs from the first write to the device, or from the
call for a device that is not attached. Any later write, after a refusal or a reconnection,
carries what is left. When the duration is over the requirement ends with it: the device
deactivates the limit itself, and nothing is renewed.

Writes to one feature of a device go one at a time: the next leaves when the previous one is
answered, so a device that serves both limits from one feature and approves each write per
use case does not lose one to the other. A device that announces `write` without `partial`
is sent its complete list, with only the guard's own entries changed.

### When the limit goes out

`next_limit_write` answers from the same decision the write path makes:

```rust
match guard.next_limit_write(&device, Direction::Consumption, now) {
    NextWrite::Held { until, by } => println!("goes out at {until:?}, held by {by:?}"),
    NextWrite::Due => println!("goes out at the next handle_timeout"),
    other => println!("{other:?}"), // Idle, NotReady or AwaitingAnswer
}
```

`Hold` names the rule: `SubscriptionGrace` (the peer has not subscribed to the heartbeat
yet; ten seconds at most), `RefusalBackoff` (§2.5, a minute more per refusal) or `RateLimit`
(§2.10, five minutes between writes). `poll_timeout` is the earliest such instant over all
peers, and never earlier than the last `now` passed in.

A changed limit does not wait behind a failure. It replaces an unanswered write once the
device's response time is over (ten seconds unless it announces another), and it goes out at
once after a refusal. Only a change that follows an accepted limit waits out the five
minutes. §2.10 is a recommendation, and `expedite` lifts it for one write when a tightening
cannot wait:

```rust
guard.require(&device, Direction::Consumption, Some(LimitWrite::active(1_500)))?;
guard.expedite(&device, Direction::Consumption);
```

`audit` keeps a record of every write and its `LimitAnswer`: `Accepted`, `Refused`, or
`Unanswered` when the device stayed silent, the connection ended first, or a newer limit
replaced the write. After an unanswered write the device may or may not follow the limit, so
the guard writes the requirement again, a release included.

A device that refuses a binding, usually because another energy manager holds it (§3.5), is
reported as `GuardEvent::BindingRefused`. The request is repeated, a minute later each time.

### Failsafe values

The guard writes its failsafe values to every device it attaches, to the peer's own key
IDs, once per session, and only after a limit write has been acknowledged: §2.11 lets the
device refuse any other data point before that. Each value is answered on its own, as
`GuardEvent::FailsafeAccepted` or `FailsafeRefused` (§2.16). A refused value is retried
only after the next acknowledged limit write, a different value, or a reconnection. A value
the device later reports differently (it can be changed at the appliance, [LPC-024]) is
written again, at most once every five minutes. `applied_failsafe` reads what is in force.
A device whose key description lacks a failsafe key is reported once, as
`GuardEvent::FailsafeUnavailable`.

One device can need other values than the rest, a larger heat pump for instance.
`require_failsafe` states them for that device; a direction the override leaves out keeps
the guard's value. State it before the device is commissioned: once the guard's values have
gone out, the override waits out the five-minute spacing of §2.10 like any other change.

```rust
guard.require_failsafe(&large_heat_pump, FailsafeValues::new(Duration::from_secs(2 * 3_600)).consumption(6_000))?;
```

LPC and LPP share one failsafe duration key ([LPP-TS-041]). On a device that plays both on
one entity, the consumption side writes it and the production side reads it; the device
gets one duration, not two writes that undo each other.

`next_failsafe_write` says when each value goes out, in the same `NextWrite` vocabulary as
the limit and from the same decision the write path makes:

```rust
let next = guard.next_failsafe_write(&device, Direction::Consumption, now);
for (name, answer) in [("limit", next.limit), ("duration", next.duration_minimum)] {
    match answer {
        NextWrite::AwaitingLimit => println!("{name}: waits for this session's limit (§2.11)"),
        NextWrite::Refused => println!("{name}: refused by the device"),
        NextWrite::Held { until, .. } => println!("{name}: goes out at {until:?} (§2.10)"),
        other => println!("{name}: {other:?}"),
    }
}
```

Two answers belong to the failsafe values alone. `AwaitingLimit` means no limit write has
been acknowledged in this session yet; it ends by itself and starts again on every
reconnection. `NotReady` on a commissioned device is a fault instead: the configuration
binding or the value's key is missing. `Refused` means the device refused the stated value;
it is retried as described above. The only hold is `RateLimit`, five minutes per value.

### Commissioning a writable limit

When a request names a device, discovery must identify a single eligible Controllable
System for the selected direction. Its `LoadControl` feature must advertise write access
to `loadControlLimitListData`. The guard reads two lists on that feature.

1. **Descriptions.** Exactly one entry must specify `signDependentAbsValueLimit`,
   `obligation`, the requested direction and `activePowerLimit`. It must declare unit
   `W` and have a `limitId` used once in this feature's descriptions.
2. **Current limits.** Exactly one entry must carry that ID, with
   `isLimitChangeable = true`. A read-only entry, a missing flag or a duplicate leaves
   the target unavailable.

List order has no effect. Commissioning starts from a complete snapshot of each list.
Later partial updates are merged into those snapshots. If the engine has evicted a
snapshot, the guard reads the missing list again before accepting a partial update as
evidence of writability. The guard waits for both bindings
before the opening write. It learns the two failsafe key IDs separately, from the complete
`DeviceConfiguration` description, so a fragment never erases them. `is_ready` reports
readiness for the limit and `peer_ids` exposes the discovered identifiers.

A controller that already has both resolved lists for one feature can call the resolver
directly.

```rust
use eebus::usecases::limitation::{Direction, resolve_writable_limit};

let id = resolve_writable_limit(&descriptions, &current, Direction::Production)?;
```

It then writes with `limit_write_data`, `limit_withdrawals` and
[`write_entries`](@/docs/spine.md#change-one-entry-of-a-peer-s-list), which withdraw the end
time of the limit before (§3.4.1.4) and work for a peer without partial writes too.

A failed lookup returns `LimitResolutionError`. The guard reports an unusable limit as
`GuardEvent::LimitUnavailable { device, reason }`. Surface the reason to the installer.
If refreshed lists invalidate a previously writable limit, the guard suspends limit writes
until it can resolve a writable target again.

When the engine removes a peer, forward `SpineEvent::PeerRemoved` to the guard with
`handle_event`. The guard retains the grid requirement and repeats commissioning on
reconnection. To stop controlling a peer and discard the requirement, call
`guard.detach(&mut engine, &device)`. To lift the limit on a connected appliance, call
`guard.require(&device, direction, None)` and wait for its acknowledgment.

### The duration is a relative time, and an unreadable one is refused

§3.1.8.2: "Durations used within this Use Case SHALL be presented as relative times. The
same holds for the `endTime` Element used for the duration of validity ([LPC-004])." The
schema allows more: `timePeriod.endTime` is the `AbsoluteOrRelativeTimeType` union, so
`2026-09-05T10:00:00Z` is schema-valid and use-case-invalid.

For custom integrations, `limit_data(&systems, now)` publishes the duration
remaining at the supplied monotonic time. A three-minute limit has two minutes left
when read one minute after acceptance. A partial write updating only the wattage
retains that deadline.

`read_limit_write` refuses an `endTime` it cannot read as a relative duration, and the
refusal reaches the guard as a NACK; reading it as absent would mean no expiry. The same
rule covers a `scaledNumber` whose scale overflows, and
[COB](https://docs.rs/eebus/latest/eebus/usecases/cob/index.html) applies it to its own
setpoint duration, whose §3.1.8.2 says the same thing. See
[Where a use case is narrower than the schema](@/docs/wire-format.md#where-a-use-case-is-narrower-than-the-schema-the-use-case-wins).

## Scenario 4: what the Energy Guard is limiting

Scenario 4 publishes what the Controllable System is, as one of two mutually exclusive
values:

* **Power Consumption Nominal Max** ([LPC-041]) — the nameplate, what the appliance can
  physically draw. UC TS §2.6.4.1: for a device, and *not* for an energy manager.
* **Contractual Consumption Nominal Max** ([LPC-042]) — what the customer's contract
  allows. For an energy manager, and not for a device.

Which one is published follows from the configuration:

```rust
let device = ControllableSystem::new(
    CsConfig::new(4_200.0, failsafe_duration).with_nominal_max(11_000.0),
    now,
)?;
let manager = ControllableSystem::new(
    CsConfig::new(4_200.0, failsafe_duration).with_contractual_max(30_000.0).on_cem(),
    now,
)?;
```

An Energy Guard reads it in the pre-scenario exchange and hears about it as
`GuardEvent::ConstraintsLearned`. LPP names the same two values
`powerProductionNominalMax` and `contractualProductionNominalMax`.

## The §14a record

Every limit is recorded with its timestamp, value and outcome — accepted, refused or
unanswered — which is the evidence the regulation asks for.

```rust
guard.audit().records();   // what was asked, what was answered, when
```
