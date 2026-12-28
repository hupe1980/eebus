+++
title = "The wire format"
description = "EEBUS JSON-UTF8 explained: why every sequence is an array of single-key objects, how scaled numbers and times are written, and how the codec reads them."
weight = 40
[extra]
seo_title = "EEBUS JSON wire format: SHIP § 11.4 explained"
group = "Foundations"
+++

SPINE is specified in XML Schema, but on the wire over SHIP it is JSON, through an unusual
projection (SHIP §11.4).

## Arrays of single-key objects

XML sequences are ordered and may repeat an element name; JSON objects are neither. So
EEBUS represents **every sequence as an array of single-key objects**:

```json
{"datagram":[
  {"header":[{"specificationVersion":"1.3.0"},{"msgCounter":7},{"cmdClassifier":"notify"}]},
  {"payload":[{"cmd":[[
    {"function":"deviceDiagnosisHeartbeatData"},
    {"deviceDiagnosisHeartbeatData":[{"heartbeatCounter":12},{"heartbeatTimeout":"PT1M"}]}
  ]]}]}
]}
```

Note the double bracket after `"cmd"`: `cmd` is a list, and each command is itself a
sequence, so an array of arrays.

## Encoded directly

The codec encodes the format directly through `serde` in a single streaming pass — no
intermediate `Value`, no allocation for field names. A SHIP data frame's payload, which SHIP
declares `xs:anyType`, is held as `codec::RawJson`, the JSON text it arrived in, and decoded
once, straight into a datagram, by `ship::spine_datagram`. Round trips of a schema-valid message
are byte for byte; the fixtures are the specification's own example datagrams.

The model is generated from the XSDs, so a field the schema does not define is dropped.
`eebus-go` sends one: a `device` inside detailed discovery's *restricted* address type,
which carries only the entity path. Dropping it is harmless — the enclosing
`deviceInformation` already names the device — and the device captures in the test suite
hold the crate to exactly that one exception.

```rust
use eebus::model::{from_json_str, to_json, CmdData, Function};

let datagram = from_json_str(message)?;
let cmd = &datagram.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0];

if let Some(CmdData::DeviceDiagnosisHeartbeatData(hb)) = &cmd.data {
    println!("heartbeat #{:?}", hb.heartbeat_counter);
}

assert_eq!(to_json(&datagram)?, message);   // byte for byte
```

## Numbers that are not floats

SPINE carries physical quantities as a `ScaledNumber`: an integer `number` and a power-of-ten
`scale`. 4200 W is `{"number": 42, "scale": 2}`. No floating-point type takes part, so a
limit round-trips exactly. The rules:

* **A whole number may arrive written as a float.** Some peers print a large integer as
  `9.00719925474099e+15`. An integer element accepts such a token when it is exactly whole
  and fits, digit for digit; `4200.5` is refused.
* **`scale` is always sent.** The SPINE implementation guide §3.2.1 erratum says so, and
  a peer that assumes a missing scale means zero will be wrong by orders of magnitude.
* **A partial update merges into the stored value.** Send a `scaledNumber` carrying only
  `number` and the stored `scale` must survive. Replace instead of merge and a 4.2 kW limit
  becomes 42 MW. See [Restricted Function Exchange](@/docs/spine.md#restricted-function-exchange).
* **A value that overflows `f64` is not a value.** `scale` is signed 16-bit, so a `number`
  near `i64::MAX` reaches infinity in one well-formed message. `to_f64` answers `None`, and
  a use case handed a present-but-unreadable value NACKs the write rather than substituting
  a number the peer never sent.
* **A negative scale divides; it does not multiply.** No negative power of ten is exact in
  binary, so `12345 × 10⁻⁴` rounds twice and gives `1.2345000000000002`; dividing by the
  exact `1e4` rounds once. Two spellings of a quantity must agree, whatever scale a peer
  picks.
* **A scale past `10²²` is applied in steps.** Only the first twenty-three powers of ten are
  exact `f64` values, so a bigger scale is applied in steps of the largest exact one, which
  rounds once per step rather than once per decade and gets `10²³` exactly right.
* **A value too large for an `i64` raises the scale.** `1e30 as i64` is `i64::MAX`, a
  different number by a factor of nine; `ScaledNumber::from_f64` answers `number = 1,
  scale = 30` instead, which is what the scale is for.

### In and out of your code

* **One way in.** Every limit, setpoint, failsafe, maximum and factor takes
  `impl IntoScaled`: an integer is whole, a `ScaledNumber` is taken as it is, an `f64` keeps
  three decimals, and NaN, ±∞ or a negative that rounds to zero become an absent value the
  use case refuses. Implement `IntoScaled` for your own exact type to pass it straight in.
* **Printed exactly.** `ScaledNumber`'s `Display` uses integer arithmetic: `4200.5`,
  `123456789.123456789`, `1e-400`. Scientific form starts at `1e21` and `1e-7`, so no value
  prints longer than 28 characters. `<unset>` means the number is absent.
* **Parsed exactly.** `"4200.5".parse::<ScaledNumber>()` is `42005 × 10⁻¹`. Text with more
  precision than an `i64` mantissa or a scale outside `i16` is refused, never rounded.

## Times

`AbsoluteOrRelativeTimeType` is defined as `xs:union memberTypes="xs:duration xs:dateTime"`,
so one element carries either a span or an instant and nothing in the element says which.
`AbsoluteOrRelativeTime::parse` returns whichever arrived; `is_absolute()` says which form
the peer *meant*, which stays answerable even when the value cannot be read.

**Durations** — `PT1M`, `PT2H`, `P1DT30M` — are parsed and emitted without a calendar
library; only the fixed-length part of the grammar occurs in SPINE.

Months and years are refused rather than approximated, since LPC's failsafe duration is a
safety-relevant timer. So are durations with no components (`P`, `PT`). A negative duration
reads as zero, not as its magnitude — `Duration` is unsigned.

On a measurement a duration is an **age**: the value was taken that long before the message
carrying it, so the instant is `arrived − duration`. That subtraction is
`Reading::taken_at_relative_to`, against the same monotonic clock the engine is given.

**Timestamps** are `xs:dateTime`, which is not RFC 3339. Three differences carry meaning:

* **The offset is optional.** `2026-09-05T08:15:00` is well formed and names a wall-clock
  reading in an unstated zone, so it fixes no instant. `DateTime` keeps that distinction:
  `unix_seconds()` is `None`, and `unix_seconds_at(offset)` makes the caller name the zone
  to assume rather than defaulting to UTC.
* **`24:00:00` is legal**, and denotes midnight ending that day (XML Schema Part 2 §3.2.7).
  It is normalised to `00:00:00` of the next.
* **The year may be negative and may exceed four digits.** Both are accepted.

Invalid values are refused: a thirteenth month, a 29 February in a common year, a sixtieth
second, an offset past ±14:00, a `+0200` without its colon. A wrong timestamp would be
silently believed; an absent one is visibly missing.

The crate does **not** decide clock policy: how far a peer's clock may be off before its
timestamps are worth less than the arrival time is a product decision.

### Where a use case is narrower than the schema, the use case wins

The union is what the *schema* permits, which is often wider than what a given element may
carry. Two cases:

* **LPC, LPP and COB fix their durations as relative.** §3.1.8.2 of each: "Durations used
  within this Use Case SHALL be presented as relative times. The same holds for the
  `endTime` Element used for the duration of validity." So a limit's `endTime` is a span,
  and one that cannot be read as a span makes the write unusable — reading it as *absent*
  would mean "no expiry".
* **`SmartEnergyManagementPs` restricts `schedule.startTime` to `xs:duration`** by
  `xs:restriction` on the `PowerSequences` type that uses the union. So a heat-pump
  compressor's start time is "in this long", never "at this instant", and `ohpcf::activate`
  takes a `Duration` so the wider spelling cannot be built.

Both are enforced rather than documented: the value is refused, and the refusal reaches the
peer as a NACK.
