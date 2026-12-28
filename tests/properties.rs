//! Properties that have to hold for every input, not just the ones we thought of.
//!
//! Everything in this file is reached by a peer on the local network, which means every
//! byte of it is untrusted. Two kinds of property are checked:
//!
//! * **Round trips.** What this crate writes, it must read back unchanged — otherwise a
//!   value drifts every time it crosses the wire, and a power limit is not a value that
//!   may drift.
//! * **Robustness.** Arbitrary bytes must produce an error, never a panic. A parser that
//!   panics on a malformed frame is a denial of service that any device on the subnet can
//!   trigger, and on a heat pump controller a panic is a reboot.
//!
//! These complement the fuzz targets in `fuzz/`: the same properties, driven by a
//! coverage-guided engine rather than by a random one, for the cases a random one will
//! not find.

use core::time::Duration;

use eebus::model::rfe;
use eebus::model::{
    self, CmdData, Datagram, LoadControlLimitData, LoadControlLimitId, LoadControlLimitListData,
    MeasurementData, MeasurementId, MeasurementListData, ScaledNumber,
};
use eebus::ship::{ShipMessage, Ski};
use eebus::usecases::limitation::{
    ControllableSystem, CsConfig, LimitWrite, LimitationState, LocalDecision, RejectReason,
};
use proptest::prelude::*;

// ---- strategies --------------------------------------------------------------

/// A scaled number in the range SPINE actually carries.
///
/// The scale is bounded because a `scale` of 300 is not a value any device sends and the
/// property under test is about arithmetic, not about `f64`'s limits.
fn scaled_number() -> impl Strategy<Value = ScaledNumber> {
    (any::<i32>(), -6i16..=6i16).prop_map(|(n, s)| ScaledNumber::new(i64::from(n), s))
}

/// One entry of a `loadControlLimitListData`.
fn limit_entry() -> impl Strategy<Value = LoadControlLimitData> {
    (1u32..64, any::<bool>(), any::<bool>(), scaled_number()).prop_map(
        |(id, active, changeable, value)| LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(id)),
            is_limit_changeable: Some(changeable),
            is_limit_active: Some(active),
            value: Some(value),
            ..Default::default()
        },
    )
}

/// A `measurementListData` with distinct identifiers.
fn measurement_list() -> impl Strategy<Value = MeasurementListData> {
    proptest::collection::vec((1u32..32, scaled_number()), 0..8).prop_map(|entries| {
        let mut seen = Vec::new();
        let data: Vec<_> = entries
            .into_iter()
            .filter(|(id, _)| {
                let fresh = !seen.contains(id);
                seen.push(*id);
                fresh
            })
            .map(|(id, value)| MeasurementData {
                measurement_id: Some(MeasurementId(id)),
                value: Some(value),
                ..Default::default()
            })
            .collect();
        MeasurementListData {
            measurement_data: Some(data),
        }
    })
}

// ---- round trips -------------------------------------------------------------

proptest! {
    /// The wire format is a bijection on the values this crate produces.
    ///
    /// If it were not, a limit would change every time it crossed the network, and the
    /// direction it changed in would be nobody's decision.
    #[test]
    fn a_datagram_survives_the_wire(entries in proptest::collection::vec(limit_entry(), 0..6)) {
        let datagram = Datagram {
            header: Some(model::Header {
                specification_version: Some(model::SpecificationVersion::from("1.3.0")),
                msg_counter: Some(model::MsgCounter(7)),
                cmd_classifier: Some(model::CmdClassifier::Notify),
                ..Default::default()
            }),
            payload: Some(model::Payload {
                cmd: Some(vec![model::Cmd::with_data(CmdData::LoadControlLimitListData(
                    LoadControlLimitListData {
                        load_control_limit_data: Some(entries),
                    },
                ))]),
            }),
        };

        let json = model::to_json(&datagram).expect("encode");
        let back = model::from_json_str(&json).expect("decode");
        prop_assert_eq!(&back, &datagram);

        // And encoding is stable: the same value always produces the same bytes, which
        // is what makes a captured exchange comparable with a replayed one.
        prop_assert_eq!(model::to_json(&back).expect("re-encode"), json);
    }

    /// A `scaledNumber` means the same number after a round trip through `f64`.
    #[test]
    fn a_scaled_number_keeps_its_value(number in -1_000_000i64..1_000_000, scale in -3i16..=3) {
        let original = ScaledNumber::new(number, scale);
        let value = original.to_f64().expect("in range");
        let rebuilt = ScaledNumber::from_f64(value, 3).expect("a finite value");
        prop_assert!(
            (rebuilt.to_f64().expect("in range") - value).abs() < 1e-6,
            "{original:?} became {rebuilt:?}"
        );
    }

    /// `from_f64` never loses more than the decimal limit it was given.
    #[test]
    fn from_f64_respects_its_decimal_limit(value in -100_000.0f64..100_000.0, decimals in 0u8..=4) {
        let approximated = ScaledNumber::from_f64(value, decimals)
            .and_then(|number| number.to_f64())
            .expect("in range");
        let tolerance = 0.5 * 10f64.powi(-i32::from(decimals)) + 1e-9;
        prop_assert!(
            (approximated - value).abs() <= tolerance,
            "{value} became {approximated}, further than {tolerance}"
        );
    }

    /// An ISO 8601 duration reads back as the duration it was written from.
    #[test]
    fn a_duration_survives_iso_8601(seconds in 0u64..100_000_000) {
        let original = Duration::from_secs(seconds);
        let text = model::format_iso8601_duration(original);
        let back = model::parse_iso8601_duration(&text)
            .unwrap_or_else(|| panic!("{text:?} did not parse"));
        prop_assert_eq!(back, original);
    }

    /// A SKI is forty hex digits, however it was written.
    #[test]
    fn a_ski_round_trips_through_its_text_forms(bytes in any::<[u8; 20]>()) {
        let ski = Ski::from_bytes(bytes);
        prop_assert_eq!(ski.to_string().parse::<Ski>().unwrap(), ski);
        prop_assert_eq!(ski.to_txt_value().parse::<Ski>().unwrap(), ski);
        // The display form groups the digits in fours for a human to read off a label.
        prop_assert_eq!(ski.to_display_string().replace(' ', "").parse::<Ski>().unwrap(), ski);
    }
}

// ---- restricted function exchange laws ----------------------------------------

proptest! {
    /// Applying the same partial update twice is applying it once.
    ///
    /// The implementation guide §3.3 defines a merge, and a merge that is not idempotent
    /// would make a retransmission — which SHIP gives no way to rule out — change the
    /// result.
    #[test]
    fn a_partial_update_is_idempotent(
        stored in measurement_list(),
        update in measurement_list(),
    ) {
        let mut once = stored.clone();
        rfe::apply_partial(&mut once, update.clone());

        let mut twice = stored;
        rfe::apply_partial(&mut twice, update.clone());
        rfe::apply_partial(&mut twice, update);

        prop_assert_eq!(once, twice);
    }

    /// A partial update never removes an entry.
    ///
    /// "Omitted means unchanged" all the way down: an update that mentions one
    /// measurement must not take the others with it. Removing is what `delete` is for.
    #[test]
    fn a_partial_update_never_loses_an_entry(
        stored in measurement_list(),
        update in measurement_list(),
    ) {
        use rfe::ListData;

        let before: Vec<_> = stored
            .entries()
            .unwrap_or_default()
            .iter()
            .map(|e| e.measurement_id)
            .collect();

        let mut merged = stored;
        rfe::apply_partial(&mut merged, update);

        let after: Vec<_> = merged
            .entries()
            .unwrap_or_default()
            .iter()
            .map(|e| e.measurement_id)
            .collect();

        for id in before {
            prop_assert!(after.contains(&id), "{id:?} was lost");
        }
    }

    /// Deleting what was just written leaves what was there before.
    #[test]
    fn a_delete_undoes_the_entries_it_names(stored in measurement_list()) {
        let data = CmdData::MeasurementListData(stored);
        let mut emptied = data.clone();
        emptied.delete_restricted(&data, &[], None).unwrap();
        prop_assert_eq!(emptied.entry_count(), 0);
    }

    /// A restricted read returns a subset, never something that was not stored.
    #[test]
    fn a_restricted_read_only_returns_what_was_there(stored in measurement_list(), wanted in 1u32..32) {
        use rfe::ListData;

        let selectors = model::FilterSelectors::MeasurementListDataSelectors(
            model::MeasurementListDataSelectors {
                measurement_id: Some(MeasurementId(wanted)),
                ..Default::default()
            },
        );
        let data = CmdData::MeasurementListData(stored.clone());
        let CmdData::MeasurementListData(narrowed) = data
            .restrict(core::slice::from_ref(&selectors), None)
            .expect("the selector addresses this function")
        else {
            panic!("the function changed under a filter");
        };

        let kept = narrowed.entries().unwrap_or_default();
        prop_assert!(kept.len() <= stored.entries().unwrap_or_default().len());
        for entry in kept {
            prop_assert_eq!(entry.measurement_id, Some(MeasurementId(wanted)));
            prop_assert!(
                stored.entries().unwrap_or_default().contains(entry),
                "an entry came back that was never stored"
            );
        }
    }
}

// ---- robustness ---------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// A SHIP frame off the network never panics, whatever it holds.
    #[test]
    fn ship_framing_survives_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = ShipMessage::decode(&bytes);
    }

    /// Nor does one that starts with a valid type byte and continues with nonsense.
    #[test]
    fn ship_framing_survives_a_plausible_prefix(
        kind in 0u8..=3,
        body in proptest::collection::vec(any::<u8>(), 0..256),
    ) {
        let mut frame = vec![kind];
        frame.extend_from_slice(&body);
        let _ = ShipMessage::decode(&frame);
    }

    /// The SPINE decoder never panics on arbitrary text.
    #[test]
    fn the_codec_survives_arbitrary_text(text in ".{0,256}") {
        let _ = model::from_json_str(&text);
    }

    /// Nor on JSON that is well-formed but means nothing.
    #[test]
    fn the_codec_survives_well_formed_nonsense(value in json_value()) {
        let text = serde_json::to_string(&value).expect("serialisable");
        let _ = model::from_json_str(&text);
    }

    /// The installation QR payload parser never panics.
    #[test]
    fn the_qr_parser_survives_arbitrary_text(text in ".{0,256}") {
        let _ = text.parse::<eebus::ship::ShipQr>();
    }

    /// Nor does one that looks like a QR payload.
    #[test]
    fn the_qr_parser_survives_a_plausible_payload(fields in ".{0,120}") {
        let _ = alloc_format(&fields).parse::<eebus::ship::ShipQr>();
    }

    /// A payload that parses is one this crate can write back unchanged.
    ///
    /// An installer's tool reads a code and re-renders it — onto a screen after a
    /// certificate update, say — so a field that survives the parser and not the writer
    /// is a field that disappears off the sticker.
    #[test]
    fn a_qr_payload_that_parses_round_trips(text in qr_payload()) {
        if let Ok(qr) = text.parse::<eebus::ship::ShipQr>() {
            let written = qr.to_payload();
            let back = written
                .parse::<eebus::ship::ShipQr>()
                .expect("what we wrote does not parse");
            prop_assert_eq!(back, qr, "unstable payload: {}", written);
        }
    }

    /// The `_ship._tcp` TXT record parser never panics.
    #[test]
    fn the_txt_parser_survives_arbitrary_pairs(
        pairs in proptest::collection::vec((".{0,16}", ".{0,32}"), 0..12),
    ) {
        let borrowed: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let _ = eebus::ship::ShipTxtRecord::from_pairs(&borrowed);
    }

    /// A duration string off the wire never panics.
    #[test]
    fn the_duration_parser_survives_arbitrary_text(text in ".{0,64}") {
        let _ = model::parse_iso8601_duration(&text);
    }

    /// A device address off the wire never panics.
    #[test]
    fn the_address_validator_survives_arbitrary_text(text in ".{0,300}") {
        let _ = eebus::spine::validate_device_address(&text);
    }
}

/// `SHIP;…;ENDSHIP;` around whatever was generated.
fn alloc_format(fields: &str) -> String {
    format!("SHIP;{fields};ENDSHIP;")
}

/// A QR payload carrying a real SKI, so the round trip is actually reached.
///
/// Random text almost never contains forty hexadecimal digits, and without them the
/// parser refuses the payload before any of it is exercised.
fn qr_payload() -> impl Strategy<Value = String> {
    (
        any::<[u8; 20]>(),
        proptest::collection::vec((".{0,12}", ".{0,24}"), 0..6),
    )
        .prop_map(|(ski, extra)| {
            let mut out = format!("SHIP;SKI:{};", Ski::from_bytes(ski).to_txt_value());
            for (key, value) in extra {
                out.push_str(&format!("{key}:{value};"));
            }
            out.push_str("ENDSHIP;");
            out
        })
}

/// Arbitrary JSON, up to a few levels deep.
fn json_value() -> impl Strategy<Value = serde_json::Value> {
    let leaf = prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::Bool),
        any::<i32>().prop_map(|n| serde_json::Value::Number(n.into())),
        ".{0,12}".prop_map(serde_json::Value::String),
    ];
    leaf.prop_recursive(4, 32, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
            proptest::collection::vec((".{0,8}", inner), 0..4)
                .prop_map(|pairs| { serde_json::Value::Object(pairs.into_iter().collect()) }),
        ]
    })
}

proptest! {
    /// A `scaledNumber` never reads as a value that is not a number.
    ///
    /// `scale` is signed 16-bit, so a peer can pair a `number` near `i64::MAX` with a
    /// scale of a few hundred and overflow `f64` in one message.
    #[test]
    fn a_scaled_number_never_reads_as_infinity(number: i64, scale: i16) {
        if let Some(value) = ScaledNumber::new(number, scale).to_f64() {
            prop_assert!(value.is_finite(), "{number}e{scale} read as {value}");
        }
    }

    /// A duration string yields a usable timer or nothing: never a panic, and never a
    /// span pointing backwards.
    #[test]
    fn a_duration_string_never_panics_and_never_runs_backwards(s in ".{0,32}") {
        if let Some(parsed) = model::parse_iso8601_duration(&s)
            && s.starts_with('-')
        {
            prop_assert_eq!(parsed, Duration::ZERO, "{:?} pointed backwards", s);
        }
    }
}

/// A limit whose value is present but unrepresentable is refused, not approximated:
/// substituting `0.0` would apply a limit the peer never asked for.
#[test]
fn an_unrepresentable_limit_value_is_refused() {
    let data = CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(vec![LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(1)),
            is_limit_active: Some(true),
            value: Some(ScaledNumber::new(i64::MAX, 308)),
            ..Default::default()
        }]),
    });
    assert_eq!(
        eebus::usecases::limitation::read_limit_write(
            &data,
            LoadControlLimitId(1),
            eebus::usecases::lpc::DIRECTION
        ),
        None,
        "an overflowing value makes the whole write unusable"
    );
}

/// And a duration that is present but not a relative time is refused for the same reason,
/// where reading it as "no duration" would be the *dangerous* half of the mistake.
///
/// LPC §3.1.8.2: "Durations used within this Use Case SHALL be presented as relative
/// times. The same holds for the `endTime` Element used for the duration of validity
/// ([LPC-004])." The schema's own union permits `xs:dateTime` there, so a guard written
/// against the schema rather than the use case sends one in good faith — and an
/// `endTime` read as absent means *no expiry*, so a limit meant to lift after two hours
/// would stay until something else replaced it.
#[test]
fn a_limit_duration_that_is_not_a_relative_time_is_refused() {
    let with_end_time = |end_time: &str| {
        CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(1)),
                is_limit_active: Some(true),
                value: ScaledNumber::from_f64(4_200.0, 0),
                time_period: Some(eebus::model::TimePeriod {
                    end_time: Some(end_time.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
        })
    };

    for unreadable in ["2026-09-05T10:00:00Z", "", "P1M", "two hours"] {
        assert_eq!(
            eebus::usecases::limitation::read_limit_write(
                &with_end_time(unreadable),
                LoadControlLimitId(1),
                eebus::usecases::lpc::DIRECTION
            ),
            None,
            "{unreadable:?} is not a relative time, so the write is unusable"
        );
    }

    // A relative one is read, and `PT0S` — the expired duration [LPC-004] permits a peer
    // to leave in place — is a duration and not an absence.
    let read = eebus::usecases::limitation::read_limit_write(
        &with_end_time("PT2H"),
        LoadControlLimitId(1),
        eebus::usecases::lpc::DIRECTION,
    )
    .expect("a well-formed write");
    assert_eq!(read.duration, Some(Duration::from_secs(7_200)));
    let expired = eebus::usecases::limitation::read_limit_write(
        &with_end_time("PT0S"),
        LoadControlLimitId(1),
        eebus::usecases::lpc::DIRECTION,
    )
    .expect("a well-formed write");
    assert_eq!(expired.duration, Some(Duration::ZERO));
}

// ---- the limitation state machine, driven at random ---------------------------

/// One thing that can happen to a Controllable System.
#[derive(Clone, Copy, Debug)]
enum CsStep {
    Heartbeat,
    Write {
        active: bool,
        watts: f64,
        duration: Option<u64>,
    },
    Reject,
    Interrupt,
    FailsafeLimit(f64),
    FailsafeDuration(u64),
    Tick,
    /// Jump to whatever the machine said its next deadline was.
    Deadline,
}

fn cs_step() -> impl Strategy<Value = (CsStep, u64)> {
    let step = prop_oneof![
        2 => Just(CsStep::Heartbeat),
        3 => (any::<bool>(), 0.0f64..50_000.0, proptest::option::of(0u64..7_200))
            .prop_map(|(active, watts, duration)| CsStep::Write { active, watts, duration }),
        1 => Just(CsStep::Reject),
        1 => Just(CsStep::Interrupt),
        1 => (0.0f64..20_000.0).prop_map(CsStep::FailsafeLimit),
        1 => (0u64..30 * 3_600).prop_map(CsStep::FailsafeDuration),
        2 => Just(CsStep::Tick),
        3 => Just(CsStep::Deadline),
    ];
    (step, 0u64..400)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The invariant the whole sans-IO contract rests on: a caller that only ever waits
    /// for [`ControllableSystem::poll_timeout`] must still reach every timed transition.
    /// `None` is returned in exactly one state — `unlimited/autonomous`, where nothing is
    /// pending — so a `None` anywhere else would make the failsafe of [LPC/LPP-911]
    /// unreachable from a caller that waits on it.
    #[test]
    fn poll_timeout_is_none_only_when_nothing_is_pending(
        steps in proptest::collection::vec(cs_step(), 1..40),
    ) {
        let mut cs = ControllableSystem::new(
            CsConfig::new(4_200.0, Duration::from_secs(2 * 3_600)),
            Duration::ZERO,
        ).unwrap();
        let mut now = Duration::ZERO;

        for (step, advance) in steps {
            now += Duration::from_secs(advance);
            match step {
                CsStep::Heartbeat => cs.on_heartbeat(now),
                CsStep::Write { active, watts, duration } => {
                    let write = LimitWrite {
                        is_active: active,
                        value: LimitWrite::active(watts).value,
                        duration: duration.map(Duration::from_secs),
                    };
                    cs.on_limit_write(&write, LocalDecision::Apply, now);
                }
                CsStep::Reject => {
                    cs.on_limit_write(
                        &LimitWrite::active(1_000.0),
                        LocalDecision::Reject(RejectReason::SelfProtection),
                        now,
                    );
                }
                CsStep::Interrupt => {
                    cs.interrupt(RejectReason::SafetyRelated, now);
                }
                CsStep::FailsafeLimit(watts) => {
                    cs.on_failsafe_limit_write(eebus::model::ScaledNumber::from_f64(watts, 3).unwrap_or_default(), now);
                }
                CsStep::FailsafeDuration(secs) => {
                    cs.on_failsafe_duration_write(Duration::from_secs(secs), now);
                }
                CsStep::Tick => cs.handle_timeout(now),
                CsStep::Deadline => {
                    if let Some(deadline) = cs.poll_timeout() {
                        now = now.max(deadline);
                        cs.handle_timeout(now);
                    }
                }
            }

            let pending = cs.poll_timeout();
            let autonomous = cs.state() == LimitationState::UnlimitedAutonomous;
            prop_assert_eq!(
                pending.is_none(),
                autonomous,
                "state {:?} reported {:?} as its next deadline",
                cs.state(),
                pending
            );
        }
    }

    /// Waiting on the deadline, and doing nothing else, always ends somewhere quiet.
    ///
    /// This is the shape of every caller: sleep until `poll_timeout`, call
    /// `handle_timeout`, repeat. It has to terminate — a deadline that reproduces itself
    /// unchanged would spin a real event loop at full speed.
    #[test]
    fn following_the_deadlines_terminates(watts in 0.0f64..20_000.0, hold in 0u64..7_200) {
        let mut cs = ControllableSystem::new(
            CsConfig::new(4_200.0, Duration::from_secs(2 * 3_600)),
            Duration::ZERO,
        ).unwrap();
        cs.on_heartbeat(Duration::from_secs(1));
        cs.on_limit_write(
            &LimitWrite {
                is_active: true,
                value: LimitWrite::active(watts).value,
                duration: Some(Duration::from_secs(hold)),
            },
            LocalDecision::Apply,
            Duration::from_secs(2),
        );

        // Five is generous: limited → unlimited/controlled → failsafe → autonomous.
        let mut steps = 0;
        while let Some(deadline) = cs.poll_timeout() {
            cs.handle_timeout(deadline);
            steps += 1;
            prop_assert!(steps <= 8, "the deadlines did not settle: {:?}", cs.state());
        }
        prop_assert_eq!(cs.state(), LimitationState::UnlimitedAutonomous);
    }

    /// The number an appliance acts on is never above the Energy Guard's limit and never
    /// above the contract ([LPC/LPP-042]) — including when the Energy Guard says nothing.
    #[test]
    fn the_power_ceiling_never_exceeds_either_bound(
        limit in 0.0f64..30_000.0,
        contract in 0.0f64..30_000.0,
    ) {
        let mut cs = ControllableSystem::new(
            CsConfig::new(4_200.0, Duration::from_secs(2 * 3_600))
                .with_contractual_max(contract),
            Duration::ZERO,
        ).unwrap();
        cs.on_heartbeat(Duration::from_secs(1));
        cs.on_limit_write(
            &LimitWrite::active(limit),
            LocalDecision::Apply,
            Duration::from_secs(2),
        );

        // The contract as configured: `with_contractual_max` keeps it to a milliwatt, and
        // that exact value is the bound the device publishes and honours.
        let contract = cs.config().contractual_max.and_then(|c| c.to_f64()).expect("a contract");
        let ceiling = cs.power_ceiling().expect("a contract is always a ceiling");
        prop_assert!(ceiling <= contract, "{ceiling} above the contract");
        if let Some(effective) = cs.effective_limit().watts() {
            prop_assert!(ceiling <= effective + f64::EPSILON, "{ceiling} above the limit");
        }
    }
}

// ---- restoring a stored identity -------------------------------------------------

/// The identity files are not reached by a peer, but they are read at every boot from
/// storage that may be corrupt or half-written, and a panic there is a device that does
/// not start.
#[cfg(feature = "cert")]
mod restore {
    use eebus::cert::{self, CertParams, Identity};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn restore_never_panics_from_pem(certificate in ".{0,512}", key in ".{0,512}") {
            let _ = Identity::from_pem(&certificate, &key);
        }

        #[test]
        fn restore_never_panics_from_der(
            certificate in proptest::collection::vec(any::<u8>(), 0..512),
            key in proptest::collection::vec(any::<u8>(), 0..256),
        ) {
            let _ = Identity::from_der(&certificate, &key);
        }

        /// One half real and the other arbitrary is where a parser that trusts the first
        /// half to vouch for the second would go wrong.
        #[test]
        fn restore_never_panics_with_one_half_real(
            noise in proptest::collection::vec(any::<u8>(), 0..256),
        ) {
            let identity = cert::self_signed(CertParams::new("i:46925_u:A")).unwrap();
            let _ = Identity::from_der(identity.certificate_der(), &noise);
            let _ = Identity::from_der(&noise, &identity.key_der());
        }
    }
}

/// 018-limitation-commissioning/SR-020. Validate the mantissa before a floating-point
/// view can erase its sign; an unrepresentable reciprocal sign is an error.
#[test]
fn production_limit_sign_is_exact_at_the_numeric_boundaries() {
    use eebus::usecases::{
        limitation::{LimitWrite, read_limit_write},
        lpp,
    };
    let wire_value = |value| {
        CmdData::LoadControlLimitListData(LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(7)),
                is_limit_active: Some(true),
                value: Some(value),
                ..Default::default()
            }]),
        })
    };
    let decode =
        |value| read_limit_write(&wire_value(value), LoadControlLimitId(7), lpp::DIRECTION);
    assert!(LimitWrite::active(-0.0001).check().is_err());
    assert!(
        LimitWrite::active_for(-0.0001, Duration::from_secs(5))
            .check()
            .is_err()
    );
    assert!(
        LimitWrite::active(ScaledNumber::new(-1, i16::MIN))
            .check()
            .is_err()
    );
    assert_eq!(decode(ScaledNumber::new(1, i16::MIN)), None);
    assert_eq!(decode(ScaledNumber::whole(i64::MIN)), None);
    assert_eq!(decode(ScaledNumber::new(-1, i16::MAX)), None);
    for (number, scale) in [(1, i16::MIN), (4000123456, -6), (1 << 53, 0)] {
        assert_eq!(
            decode(ScaledNumber::new(-number, scale)).unwrap().value,
            ScaledNumber::new(number, scale)
        );
    }
}

// ---- exact power at the edges (021) ---------------------------------------------------

proptest! {
    /// `to_i64` is integer arithmetic: a whole number comes back as itself, at any spelling.
    #[test]
    fn to_i64_returns_every_whole_number_at_any_spelling(n in any::<i32>(), shift in 0i16..=6) {
        let n = i64::from(n);
        prop_assert_eq!(ScaledNumber::whole(n).to_i64(), Some(n));
        // The same value with trailing zeros moved into the scale: n·10^shift / 10^shift.
        let mantissa = n * 10i64.pow(u32::from(shift.unsigned_abs()));
        prop_assert_eq!(ScaledNumber::new(mantissa, -shift).to_i64(), Some(n));
    }

    /// …and a value with a fractional part is never reported as a whole number.
    #[test]
    fn to_i64_refuses_every_fraction(n in any::<i32>(), shift in 1i16..=6) {
        let n = i64::from(n);
        let mantissa = n * 10i64.pow(u32::from(shift.unsigned_abs())) + 1;
        prop_assert_eq!(ScaledNumber::new(mantissa, -shift).to_i64(), None);
    }

    /// 021-trustworthy-edges/SR-020 (SC-003): every representable setpoint survives the
    /// whole trip — CEM payload, inverter reader, state machine, published data, reader —
    /// with its canonical mantissa and scale unchanged.
    #[test]
    fn a_cob_setpoint_keeps_its_exact_value_end_to_end(value in scaled_number(), minutes in 0u64..1_000) {
        use eebus::usecases::cob::{
            self, BatteryControl, Bounds, CobConfig, ControlMode, EffectiveControl, Frame, InverterKind,
            SetpointWrite,
        };
        let write = SetpointWrite::active_for(value, Duration::from_secs(60 * minutes + 60));
        let mut inverter = BatteryControl::new(
            CobConfig::new(
                InverterKind::Battery,
                Duration::from_secs(2 * 3_600),
                Bounds::new(-1e16, 1e16),
                Bounds::new(-1e16, 1e16),
            ),
            Duration::ZERO,
        );
        inverter.on_heartbeat(Duration::from_secs(1));
        inverter.on_control_mode(ControlMode::Power, true, Duration::from_secs(2));

        let received = cob::read_setpoint_write(
            &cob::setpoint_write_data(&write, cob::POWER_SETPOINT_ID),
            cob::POWER_SETPOINT_ID,
        )
            .expect("a representable value is read");
        prop_assert_eq!(received, write);
        prop_assert!(inverter.on_setpoint(Frame::Power, &received, true, Duration::from_secs(3)).is_accepted());
        prop_assert_eq!(inverter.effective(), EffectiveControl::Setpoint(value.canonical()));

        let published = cob::read_setpoint_write(&cob::setpoint_data(&inverter, Duration::from_secs(3)), cob::POWER_SETPOINT_ID).expect("published");
        prop_assert_eq!(published.scaled(), value.canonical());
    }
}

// ---- exact text and one way in (022) --------------------------------------------------

proptest! {
    /// 022-exact-by-default/SR-026, SR-027 (SC-001): over every mantissa and every scale, the
    /// printed text is short and reads back as the same quantity.
    #[test]
    fn every_quantity_prints_short_and_parses_back(number in any::<i64>(), scale in any::<i16>()) {
        let value = ScaledNumber::new(number, scale);
        let printed = value.to_string();
        prop_assert!(printed.len() <= ScaledNumber::MAX_TEXT_LEN, "{} is too long", printed);
        prop_assert_eq!(printed.parse::<ScaledNumber>(), Ok(value.canonical()));
    }

    /// 022-exact-by-default/SR-028: arbitrary text never panics the parser, and whatever it
    /// accepts prints back to something that parses to the same value.
    #[test]
    fn arbitrary_text_never_panics_the_parser(text in "[-+.eE0-9a-z ]{0,40}|\\PC{0,40}") {
        if let Ok(value) = text.parse::<ScaledNumber>() {
            prop_assert_eq!(value, value.canonical());
            prop_assert_eq!(value.to_string().parse::<ScaledNumber>(), Ok(value));
        }
    }

    /// 022-exact-by-default/SR-030: a decimal with at most three decimals, read as a float and
    /// converted, is that decimal — below 10¹², where such a decimal names one float only.
    #[test]
    fn a_float_converts_to_the_decimal_it_was_written_as(
        mantissa in -999_999_999_999_999i64..=999_999_999_999_999,
        decimals in 0i16..=3,
    ) {
        use eebus::model::IntoScaled;
        let exact = ScaledNumber::new(mantissa, -decimals);
        let float: f64 = exact.to_string().parse().unwrap();
        prop_assert_eq!(float.into_scaled(), exact.canonical());
    }

    /// `round_half_away` agrees with `f64::round` everywhere, including above 2⁵² and 2⁶³.
    #[test]
    fn round_half_away_agrees_with_std(v in any::<f64>()) {
        let ours = eebus::model::round_half_away(v);
        let std = v.round();
        prop_assert!(ours == std || (ours.is_nan() && std.is_nan()), "{} → {} vs {}", v, ours, std);
    }
}

/// The inputs a shift-and-cast rounding gets wrong: just below ½, above 2⁵², above 2⁶³.
#[test]
fn round_half_away_is_exact_at_its_old_failures() {
    use eebus::model::round_half_away;
    assert_eq!(round_half_away(0.499_999_999_999_999_94), 0.0);
    assert_eq!(round_half_away(-0.499_999_999_999_999_94), 0.0);
    assert_eq!(
        round_half_away(4_503_599_627_370_497.0),
        4_503_599_627_370_497.0
    );
    assert_eq!(round_half_away(1e30), 1e30);
    assert_eq!(round_half_away(2.5), 3.0);
    assert_eq!(round_half_away(-2.5), -3.0);
}

/// A datagram whose payload carries an unknown element nested `depth` arrays deep.
fn deeply_nested_datagram(depth: usize) -> String {
    format!(
        r#"{{"datagram":[{{"header":[{{"specificationVersion":"1.3.0"}}]}},{{"payload":[{{"cmd":[[{{"unknown":{}{}}}]]}}]}}]}}"#,
        "[".repeat(depth),
        "]".repeat(depth)
    )
}

/// Unknown content is skipped, not recursed into (`TC_SPINE_COMP_003` asks that it be
/// ignored): 10,000 levels decode on a 128 KiB stack, directly and inside a SHIP data frame,
/// which holds its payload as text. 128 KiB is what one shallow decode needs in an unoptimised
/// build; recursing 10,000 levels would need megabytes. The same input runs on the embedded
/// target, where the whole run fits in 8 KiB.
/// 005-embedded-test-run/SR-042
#[test]
fn deep_unknown_nesting_decodes_on_a_small_stack() {
    const DEEP: usize = 10_000;
    let worker = std::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(|| {
            let datagram = deeply_nested_datagram(DEEP);
            assert!(eebus::model::from_json_str(&datagram).is_ok(), "direct");

            let mut frame = vec![2u8];
            frame.extend_from_slice(br#"{"data":[{"header":[{"protocolId":"ee1.0"}]},{"payload":"#);
            frame.extend_from_slice(datagram.as_bytes());
            frame.extend_from_slice(b"}]}");
            let eebus::ship::ShipMessage::Data(data) =
                eebus::ship::ShipMessage::decode(&frame).expect("a data frame")
            else {
                panic!("a data frame");
            };
            assert!(
                eebus::ship::spine_datagram(&data).expect("SPINE").is_some(),
                "in a SHIP frame"
            );
        })
        .expect("a thread");
    worker.join().expect("no stack overflow");
}

// ---- e-mobility: what a peer says about a charging current ---------------------------

/// A number no device should send, about as often as one that a device would.
fn any_number() -> impl Strategy<Value = Option<ScaledNumber>> {
    prop_oneof![
        3 => (-40i64..400, -1i16..=0).prop_map(|(n, s)| Some(ScaledNumber::new(n, s))),
        1 => (any::<i64>(), any::<i16>()).prop_map(|(n, s)| Some(ScaledNumber::new(n, s))),
        1 => Just(None),
    ]
}

/// One of the four lists a car's charging limits are made of, with small identifiers so
/// that entries of different lists meet.
fn charging_payload() -> impl Strategy<Value = CmdData> {
    use eebus::model::{
        ElectricalConnectionId, ElectricalConnectionParameterDescriptionData,
        ElectricalConnectionParameterDescriptionListData, ElectricalConnectionParameterId,
        ElectricalConnectionPermittedValueSetData, ElectricalConnectionPermittedValueSetListData,
        ElectricalConnectionPhaseName as Phase, LoadControlLimitDescriptionData,
        LoadControlLimitDescriptionListData, LoadControlLimitType, ScaledNumberRange,
        ScaledNumberSet, ScopeType,
    };
    use eebus::usecases::emobility::charging::Purpose;

    let id = || proptest::option::weighted(0.9, 0u32..5);
    let purpose = prop_oneof![
        Just(Purpose::OverloadProtection),
        Just(Purpose::SelfConsumption)
    ];
    let phase = prop_oneof![
        Just(None),
        Just(Some(Phase::A)),
        Just(Some(Phase::B)),
        Just(Some(Phase::C)),
        Just(Some(Phase::Abc)),
    ];
    let limits = (id(), any::<Option<bool>>(), any_number()).prop_map(|(id, active, value)| {
        LoadControlLimitData {
            limit_id: id.map(LoadControlLimitId),
            is_limit_active: active,
            value,
            ..Default::default()
        }
    });
    let descriptions = (id(), id(), purpose).prop_map(|(id, measurement, purpose)| {
        LoadControlLimitDescriptionData {
            limit_id: id.map(LoadControlLimitId),
            measurement_id: measurement.map(MeasurementId),
            limit_type: Some(LoadControlLimitType::MaxValueLimit),
            limit_category: Some(purpose.limit_category()),
            scope_type: Some(purpose.scope_type()),
            ..Default::default()
        }
    });
    let parameters =
        (id(), id(), id(), phase).prop_map(|(connection, parameter, measurement, phase)| {
            ElectricalConnectionParameterDescriptionData {
                electrical_connection_id: connection.map(ElectricalConnectionId),
                parameter_id: parameter.map(ElectricalConnectionParameterId),
                measurement_id: measurement.map(MeasurementId),
                ac_measured_phases: phase,
                scope_type: Some(ScopeType::AcCurrent),
                ..Default::default()
            }
        });
    let permitted =
        (id(), id(), any_number(), any_number()).prop_map(|(connection, parameter, min, max)| {
            ElectricalConnectionPermittedValueSetData {
                electrical_connection_id: connection.map(|id| ElectricalConnectionId(id % 2)),
                parameter_id: parameter.map(ElectricalConnectionParameterId),
                permitted_value_set: Some(vec![ScaledNumberSet {
                    range: Some(vec![ScaledNumberRange { min, max }]),
                    ..Default::default()
                }]),
            }
        });
    use proptest::collection::vec;
    prop_oneof![
        vec(limits, 0..5).prop_map(|entries| {
            CmdData::LoadControlLimitListData(LoadControlLimitListData {
                load_control_limit_data: Some(entries),
            })
        }),
        vec(descriptions, 0..5).prop_map(|entries| {
            CmdData::LoadControlLimitDescriptionListData(LoadControlLimitDescriptionListData {
                load_control_limit_description_data: Some(entries),
            })
        }),
        vec(parameters, 0..5).prop_map(|entries| {
            CmdData::ElectricalConnectionParameterDescriptionListData(
                ElectricalConnectionParameterDescriptionListData {
                    electrical_connection_parameter_description_data: Some(entries),
                },
            )
        }),
        vec(permitted, 0..5).prop_map(|entries| {
            CmdData::ElectricalConnectionPermittedValueSetListData(
                ElectricalConnectionPermittedValueSetListData {
                    electrical_connection_permitted_value_set_data: Some(entries),
                },
            )
        }),
    ]
}

proptest! {
    /// Nothing a car publishes makes the guard panic, and nothing it publishes makes the
    /// guard ask for more current than the supply can carry.
    #[test]
    fn no_data_from_a_car_panics_the_guard_or_raises_a_ceiling(
        payloads in proptest::collection::vec((any::<bool>(), charging_payload()), 0..12),
        amperes in proptest::option::of(prop_oneof![-10.0f64..100.0, any::<f64>()]),
    ) {
        use eebus::model::{DeviceType, EntityType, FeatureType, Role};
        use eebus::spine::{
            Engine, ErrorNumber, LocalDevice, LocalEntity, LocalFeature, SpineEvent,
            device_address, feature_address,
        };
        use eebus::usecases::UnitId;
        use eebus::usecases::emobility::charging::{
            self, ChargingCurrents, EvPeer, OverloadGuardActor, Purpose,
        };

        let mut device =
            LocalDevice::new("i:12345", "CEM-1", DeviceType::EnergyManagementSystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::CEM)
                    .with_feature(LocalFeature::new(1, FeatureType::Generic, Role::Client))
                    .with_feature(OverloadGuardActor::device_diagnosis_feature(2)),
            )
            .unwrap();
        let (client, diagnosis) = (device.address_of(&[1], 1), device.address_of(&[1], 2));
        let mut engine = Engine::new(device);
        let mut guard = OverloadGuardActor::new(client, diagnosis, Duration::ZERO);

        let car = device_address("i:67890", "Wallbox-1").unwrap();
        let [load_control, electrical_connection] =
            [1, 2].map(|feature| feature_address(&car, &[1, 1], feature));
        let unit = UnitId::of(&load_control).unwrap();
        guard.attach(
            &mut engine,
            EvPeer {
                unit: unit.clone(),
                load_control: load_control.clone(),
                electrical_connection: electrical_connection.clone(),
                purposes: vec![Purpose::OverloadProtection, Purpose::SelfConsumption],
            },
            Duration::ZERO,
        );
        // Every request is granted, the binding among them.
        for datagram in core::iter::from_fn(|| engine.poll_transmit()).collect::<Vec<_>>() {
            let granted = SpineEvent::ResultReceived {
                request: datagram.header.unwrap().msg_counter.unwrap(),
                error: ErrorNumber::None,
            };
            guard.handle_event(&mut engine, &granted, Duration::ZERO);
        }

        let currents = ChargingCurrents { a: amperes, b: amperes, c: amperes };
        for purpose in [Purpose::OverloadProtection, Purpose::SelfConsumption] {
            guard.require(&mut engine, &unit, purpose, currents, Duration::ZERO).unwrap();
        }
        // A car that is described, and then says anything at all.
        let described = [
            (true, charging::limit_descriptions(Purpose::OverloadProtection, &charging::PHASES)),
            (false, charging::parameter_descriptions(&charging::PHASES)),
        ];
        for (on_load_control, data) in described.into_iter().chain(payloads) {
            let feature = if on_load_control { &load_control } else { &electrical_connection };
            let event = SpineEvent::DataNotified {
                is_partial: false,
                feature: feature.clone(),
                resolved: data.clone(),
                data,
            };
            guard.handle_event(&mut engine, &event, Duration::ZERO);
        }
        guard.handle_timeout(&mut engine, Duration::from_secs(20));

        let ceiling = amperes.filter(|amperes| *amperes > 0.0).unwrap_or(0.0);
        while let Some(datagram) = engine.poll_transmit() {
            for cmd in datagram.payload.unwrap().cmd.into_iter().flatten() {
                let Some(CmdData::LoadControlLimitListData(list)) = cmd.data else {
                    continue;
                };
                for entry in list.load_control_limit_data.iter().flatten() {
                    prop_assert_eq!(entry.is_limit_active, Some(amperes.is_some()));
                    let sent = entry.value.as_ref().and_then(ScaledNumber::to_f64);
                    prop_assert!(sent.unwrap_or(0.0) <= ceiling, "{sent:?} for {amperes:?}");
                }
            }
        }
    }

    /// Nothing a manager writes makes a car panic or charge above what was written.
    #[test]
    fn no_write_panics_a_car_or_is_raised(
        written in charging_payload(),
        resolved in charging_payload(),
        described in proptest::collection::vec(charging_payload(), 0..6),
        band in (any::<f64>(), any::<f64>()),
    ) {
        use eebus::usecases::emobility::charging::{
            self, ChargingCurrents, EvCharging, PhaseLimits, Purpose, read_limits,
            read_permitted_range,
        };

        let mut limits = PhaseLimits::new();
        let own = [
            charging::limit_descriptions(Purpose::OverloadProtection, &charging::PHASES),
            charging::parameter_descriptions(&charging::PHASES),
        ];
        for data in own.iter().chain(&described) {
            limits.learn(data, Purpose::OverloadProtection);
        }
        let declared = read_permitted_range(&resolved, &limits);
        for data in [&written, &resolved] {
            let Ok(Some(currents)) = read_limits(data, data, &limits, ChargingCurrents::same(6.0))
            else {
                continue;
            };
            let mut car = EvCharging::new(ChargingCurrents::same(6.0), Duration::ZERO)
                .with_range(band.0, band.1);
            car.on_heartbeat(Duration::ZERO);
            car.on_limit(currents, Duration::ZERO);
            for followed in [car.effective_currents(), currents.within(&declared)] {
                for (phase, amperes) in currents.phases() {
                    let followed = followed.get(phase).expect("a limit stays a limit");
                    prop_assert!(followed <= amperes.max(0.0), "{followed} for {amperes}");
                }
            }
        }
    }
}
