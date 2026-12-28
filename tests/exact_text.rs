//! Exact quantities in and out: the printed form is the value on the wire, the parsed form
//! is the value in the text, and every constructor takes whatever number the caller holds.

use core::time::Duration;

use eebus::model::{CmdData, IntoScaled, ParseScaledNumberError, ScaledNumber};
use eebus::usecases::cob::{Bounds, CobConfig, Frame, InverterKind, SetpointWrite};
use eebus::usecases::limitation::{CsConfig, EffectiveLimit, LimitWrite, NominalMax};
use eebus::usecases::mgcp::{self, CURTAILMENT_KEY, FeedInLimit};

fn text(number: i64, scale: i16) -> String {
    ScaledNumber::new(number, scale).to_string()
}

/// 022-exact-by-default/SR-026: the printed text is the decimal the value denotes, including
/// a mantissa no `f64` holds and a magnitude an `f64` underflows.
#[test]
fn a_quantity_prints_as_the_decimal_it_denotes() {
    assert_eq!(text(42_005, -1), "4200.5");
    assert_eq!(text(42, 2), "4200");
    assert_eq!(text(4_200, 0), "4200");
    assert_eq!(text(-25, -2), "-0.25");
    assert_eq!(text(0, 7), "0");
    assert_eq!(text(123_456_789_123_456_789, -9), "123456789.123456789");
    assert_eq!(text((1 << 53) + 1, 0), "9007199254740993");
    assert_eq!(text(1, -400), "1e-400");
    assert_eq!(text(1, 19), "10000000000000000000");
    assert_eq!(text(1, 21), "1e21");
    assert_eq!(text(1, -6), "0.000001");
    assert_eq!(text(1, -7), "1e-7");
    assert_eq!(text(15, -41), "1.5e-40");
    assert_eq!(text(i64::MIN, 0), "-9223372036854775808");
    // An absent scale is zero, as everywhere else.
    let mut no_scale = ScaledNumber::whole(7);
    no_scale.scale = None;
    assert_eq!(no_scale.to_string(), "7");
}

/// 022-exact-by-default/SR-026: `<unset>` means exactly "no number".
#[test]
fn only_an_absent_number_prints_as_unset() {
    assert_eq!(ScaledNumber::default().to_string(), "<unset>");
    assert_ne!(text(i64::MAX, i16::MAX), "<unset>");
    assert_ne!(text(1, i16::MIN), "<unset>");
}

/// 022-exact-by-default/SR-027: however hostile the scale, the text stays short, and it is
/// still exact.
#[test]
fn the_printed_form_is_bounded() {
    for (number, scale) in [
        (i64::MIN, i16::MIN),
        (i64::MAX, i16::MAX),
        (i64::MIN + 1, i16::MIN),
        (1, i16::MAX),
        (-1_234_567_890_123_456_789, -25),
        (1_234_567_890_123_456_789, -24),
        (i64::MAX, 2),
    ] {
        let value = ScaledNumber::new(number, scale);
        let printed = value.to_string();
        assert!(
            printed.len() <= ScaledNumber::MAX_TEXT_LEN,
            "{printed} is {} characters",
            printed.len()
        );
        assert_eq!(printed.parse(), Ok(value.canonical()), "{printed}");
    }
    assert_eq!(text(i64::MIN, i16::MIN), "-9.223372036854775808e-32750");
    assert_eq!(text(1, i16::MAX), "1e32767");
}

/// Width, fill and alignment line quantities up in a table.
#[test]
fn printing_honours_width_and_alignment() {
    let value = ScaledNumber::new(-25, -2);
    assert_eq!(format!("[{value:>8}]"), "[   -0.25]");
    assert_eq!(format!("[{value:<8}]"), "[-0.25   ]");
    assert_eq!(format!("[{value:*^9}]"), "[**-0.25**]");
    assert_eq!(format!("[{:>9}]", ScaledNumber::default()), "[  <unset>]");
}

/// 022-exact-by-default/SR-026: a status or audit line shows the exact value it is about.
#[test]
fn writes_and_effective_limits_print_exactly() {
    let exact = ScaledNumber::new(123_456_789_123_456_789, -9);
    assert_eq!(
        LimitWrite::active(exact).to_string(),
        "123456789.123456789 W"
    );
    assert_eq!(
        LimitWrite::active_for(4_200.5, Duration::from_secs(900)).to_string(),
        "4200.5 W for 900 s"
    );
    assert_eq!(
        LimitWrite::active_for(1, Duration::from_millis(1_500)).to_string(),
        "1 W for 1.5s"
    );
    assert_eq!(LimitWrite::deactivated().to_string(), "deactivated");
    assert_eq!(SetpointWrite::active(-2_500.5).to_string(), "-2500.5 W");
    assert_eq!(SetpointWrite::deactivated().to_string(), "deactivated");
    assert_eq!(
        EffectiveLimit::failsafe(ScaledNumber::new(1, -400)).to_string(),
        "1e-400 W (failsafe)"
    );
}

/// 022-exact-by-default/SR-028: decimal text becomes the exact canonical value.
#[test]
fn decimal_text_parses_exactly() {
    let parse = |s: &str| s.parse::<ScaledNumber>();
    assert_eq!(parse("4200.5"), Ok(ScaledNumber::new(42_005, -1)));
    assert_eq!(parse("-0.25"), Ok(ScaledNumber::new(-25, -2)));
    assert_eq!(parse("+7"), Ok(ScaledNumber::whole(7)));
    assert_eq!(parse("1e30"), Ok(ScaledNumber::new(1, 30).canonical()));
    assert_eq!(parse("1.5E-3"), Ok(ScaledNumber::new(15, -4)));
    assert_eq!(parse("1e+3"), Ok(ScaledNumber::whole(1_000)));
    assert_eq!(parse(".5"), Ok(ScaledNumber::new(5, -1)));
    assert_eq!(parse("5."), Ok(ScaledNumber::whole(5)));
    assert_eq!(parse("4200.000"), Ok(ScaledNumber::whole(4_200)));
    assert_eq!(parse("42e2"), Ok(ScaledNumber::whole(4_200)));
    assert_eq!(parse("0004200"), Ok(ScaledNumber::whole(4_200)));
    assert_eq!(parse("-0"), Ok(ScaledNumber::whole(0)));
    assert_eq!(parse("0e99999999"), Ok(ScaledNumber::whole(0)));
    assert_eq!(
        parse("-9223372036854775808"),
        Ok(ScaledNumber::whole(i64::MIN))
    );
    assert_eq!(
        parse("1e32785"),
        Ok(ScaledNumber::new(1_000_000_000_000_000_000, i16::MAX))
    );
    assert_eq!(
        parse(&format!("1{}", "0".repeat(10_000))),
        Ok(ScaledNumber::new(1, 10_000).canonical())
    );
    assert_eq!(
        parse(&format!("0.{}1", "0".repeat(10_000))),
        Ok(ScaledNumber::new(1, -10_001))
    );
}

/// 022-exact-by-default/SR-028: what is not an exact quantity is refused, with the reason,
/// and never rounded.
#[test]
fn text_that_is_not_an_exact_quantity_is_refused() {
    use ParseScaledNumberError::{Malformed, OutOfRange, TooPrecise};
    let parse = |s: &str| s.parse::<ScaledNumber>();
    for malformed in [
        "", "+", "-", ".", "-.", "e5", "1e", "1e+", "1x", "1.2.3", " 1", "1 ", "inf", "nan",
        "1_000", "0x10", "--1", "1e5.0",
    ] {
        assert_eq!(parse(malformed), Err(Malformed), "{malformed:?}");
    }
    assert_eq!(parse("4200.00000000000000001"), Err(TooPrecise));
    assert_eq!(parse("9223372036854775808"), Err(TooPrecise));
    assert_eq!(parse("12345678901234567891"), Err(TooPrecise));
    assert_eq!(
        parse("12345678901234567890"),
        Ok(ScaledNumber::new(1_234_567_890_123_456_789, 1))
    );
    assert_eq!(parse("1e99999999999999999999"), Err(OutOfRange));
    assert_eq!(parse("1e-32769"), Err(OutOfRange));
    assert_eq!(parse("1e32786"), Err(OutOfRange));
    assert_eq!(
        parse(&format!("1{}1", "0".repeat(1_000_000))),
        Err(TooPrecise)
    );
}

/// A consumer's own exact power type, converting itself.
struct DecaWatts(i64);

impl IntoScaled for DecaWatts {
    fn into_scaled(self) -> ScaledNumber {
        ScaledNumber::new(self.0, 1)
    }
}

/// 022-exact-by-default/SR-030: one constructor per quantity, whatever the caller holds.
#[test]
fn one_way_in_takes_integers_floats_exact_values_and_consumer_types() {
    let exact = LimitWrite::active(ScaledNumber::whole(4_200));
    assert_eq!(LimitWrite::active(4_200), exact);
    assert_eq!(LimitWrite::active(4_200_i64), exact);
    assert_eq!(LimitWrite::active(4_200_u32), exact);
    assert_eq!(LimitWrite::active(4_200.0), exact);
    assert_eq!(LimitWrite::active(4_200.0_f32), exact);
    assert_eq!(LimitWrite::active(DecaWatts(420)), exact);
    assert_eq!(
        LimitWrite::active(ScaledNumber::new(42, 2)),
        exact,
        "canonical"
    );

    assert_eq!(
        LimitWrite::active(4_200.5).scaled(),
        ScaledNumber::new(42_005, -1)
    );
    assert_eq!(
        LimitWrite::active(1.0 / 3.0).scaled(),
        ScaledNumber::new(333, -3),
        "a float keeps a milliwatt"
    );
    assert_eq!(
        (0.1_f64 + 0.2).into_scaled(),
        ScaledNumber::new(3, -1),
        "float noise is not a decimal"
    );
    assert_eq!(1.1_f32.into_scaled(), ScaledNumber::new(11, -1));
    assert_eq!((-0.0_f64).into_scaled(), ScaledNumber::whole(0));
    assert_eq!(0.0004_f64.into_scaled(), ScaledNumber::whole(0));
    assert_eq!(1e30_f64.into_scaled(), ScaledNumber::new(1, 30).canonical());

    assert_eq!(
        CsConfig::new(DecaWatts(420), Duration::from_secs(7_200)).failsafe,
        ScaledNumber::whole(4_200)
    );
    assert_eq!(
        CsConfig::new(4_200, Duration::from_secs(7_200))
            .with_nominal_max(ScaledNumber::new(110, 2))
            .nominal_max,
        Some(ScaledNumber::whole(11_000))
    );
    assert_eq!(NominalMax::device(11_000), NominalMax::device(11_000.0));
    assert_eq!(
        EffectiveLimit::active(4_200),
        EffectiveLimit::active(4_200.0)
    );
    assert_eq!(
        SetpointWrite::active(DecaWatts(-250)),
        SetpointWrite::active(-2_500)
    );
    let cob = CobConfig::new(
        InverterKind::Battery,
        Duration::from_secs(7_200),
        Bounds::new(-5_000, 5_000.0),
        Bounds::new(DecaWatts(-1_500), 15_000),
    )
    .with_failsafe(Frame::Pcc, -500)
    .with_default(Frame::Pcc, ScaledNumber::new(1_234_567, -3));
    let pcc = cob.frame(Frame::Pcc);
    assert_eq!(pcc.failsafe, ScaledNumber::whole(-500));
    assert_eq!(pcc.default, ScaledNumber::new(1_234_567, -3));
    assert_eq!(pcc.bounds.min, ScaledNumber::whole(-15_000));
    assert_eq!(FeedInLimit::new(70, 12_000).watts(), 8_400.0);
    assert_eq!(
        FeedInLimit::new(7, DecaWatts(990)).scaled(),
        Some(ScaledNumber::whole(693))
    );
}

/// 022-exact-by-default/SR-029: a negative or absent value is refused, never made zero.
#[test]
fn a_negative_or_absent_limit_is_refused_by_the_check() {
    for refused in [
        LimitWrite::active(-1),
        LimitWrite::active(-0.0004),
        LimitWrite::active(-1e-12),
        LimitWrite::active(f64::NAN),
        LimitWrite::active(f64::NEG_INFINITY),
        LimitWrite::active(ScaledNumber::new(-1, i16::MIN)),
        LimitWrite::active(ScaledNumber::new(1, i16::MAX)),
    ] {
        let error = refused.check().expect_err("refused");
        assert_eq!(error.value, refused.scaled());
    }
    assert_eq!(
        LimitWrite::active(-0.0004).scaled(),
        ScaledNumber::default(),
        "absent, not zero"
    );
    assert!(LimitWrite::active(0).check().is_ok());
    assert!(LimitWrite::active(0.0004).check().is_ok());
    assert!(LimitWrite::deactivated().check().is_ok());
}

/// 022-exact-by-default/SR-030: MGCP's factor keeps three decimals, as every other float
/// this crate writes.
#[test]
fn the_mgcp_factor_keeps_three_decimals() {
    let read = |data: &CmdData| mgcp::read_curtailment_scaled(data, CURTAILMENT_KEY);
    assert_eq!(
        read(&mgcp::curtailment_value(33.3333)),
        Some(ScaledNumber::new(33_333, -3))
    );
    assert_eq!(
        read(&mgcp::curtailment_value(70)),
        Some(ScaledNumber::whole(70))
    );
    assert_eq!(
        read(&mgcp::curtailment_value(-5)),
        Some(ScaledNumber::whole(0))
    );
    assert_eq!(read(&mgcp::curtailment_value(f64::NAN)), None);
}

/// The types an LPC/LPP converter maps are all in the prelude.
#[test]
fn the_prelude_names_the_limit_types() {
    use eebus::prelude::*;

    let direction = Direction::Production;
    let limit = LimitWrite::active(4_200);
    let effective = EffectiveLimit::active(4_200);
    assert_eq!(limit.scaled(), 4_200.into_scaled());
    assert_eq!(effective.scaled(), Some(limit.scaled()));
    assert_eq!(direction, Direction::Production);
}
