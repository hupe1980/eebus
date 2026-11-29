//! Working with SPINE's scalar value types.
//!
//! The generated model mirrors the schemas exactly, which leaves one everyday job to
//! hand-written code: turning a [`ScaledNumber`] into a number you can compute with, and
//! back. The times SPINE carries as strings are the other job, and they are read by
//! [`parse_xs_date_time`](super::parse_xs_date_time) and
//! [`parse_iso8601_duration`](super::parse_iso8601_duration).

use crate::model::{Number, Scale, ScaledNumber};

/// The powers of ten that are exactly representable in `f64`.
///
/// `10^n` is exact up to `n = 22`; beyond that the nearest `f64` is not a power of ten at
/// all. Scaling by an entry of this table rather than by a magnitude built up from
/// repeated multiplication is what keeps [`ScaledNumber::to_f64`] correctly rounded over
/// the whole range a `scale` can name — see [`scaled_to_f64`] and [`pow10`].
const POW10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// The largest exponent [`POW10`] holds, and so the largest step that scales a value by
/// an exact power of ten.
const MAX_EXACT_POW10: i32 = POW10.len() as i32 - 1;

/// The first exponent for which `10^exp` is not a finite `f64`.
///
/// `f64::MAX` is about `1.798 · 10^308`, so `10^308` is the last one that fits and
/// everything from here up is infinity — the correctly rounded answer for a product that
/// large, and zero for the reciprocal.
const POW10_OVERFLOWS_AT: u32 = 309;

impl ScaledNumber {
    /// A scaled number with both elements set.
    ///
    /// SPINE IG §3.2.1 makes `scale` mandatory on the wire; this constructor always sets
    /// it.
    ///
    /// ```
    /// use eebus::model::ScaledNumber;
    ///
    /// let watts = ScaledNumber::new(42, 2); // 42 · 10² = 4200 W
    /// assert_eq!(watts.to_f64(), Some(4200.0));
    /// assert_eq!(serde_json::to_string(&watts).unwrap(), r#"[{"number":42},{"scale":2}]"#);
    /// ```
    pub fn new(number: i64, scale: i16) -> Self {
        Self {
            number: Some(Number(number)),
            scale: Some(Scale(scale)),
        }
    }

    /// A scaled number with an implicit scale of zero, written out explicitly.
    pub fn whole(number: i64) -> Self {
        Self::new(number, 0)
    }

    /// The value as `number × 10^scale`, or [`None`] if no `f64` is that value.
    ///
    /// An absent `scale` is read as zero, which is what the Resource Specification says
    /// and what peers written against it send.
    ///
    /// A product that overflows `f64` is [`None`] rather than infinity: `scale` is signed
    /// 16-bit, so a `number` near [`i64::MAX`] reaches infinity in one well-formed
    /// message, and an unrepresentable value is not a value. Saying so lets the caller
    /// refuse the message instead of acting on a number nobody sent.
    ///
    /// The same goes for a `number` the `f64` mantissa cannot hold: every integer up to
    /// 2⁵³ fits, and above it only some do. `2⁵³ + 1` would otherwise arrive as `2⁵³` — a
    /// different quantity, presented as the one that was sent.
    ///
    /// ```
    /// use eebus::model::ScaledNumber;
    ///
    /// assert_eq!(ScaledNumber::new(42, 2).to_f64(), Some(4200.0));
    /// assert_eq!(ScaledNumber::new(i64::MAX, 308).to_f64(), None, "overflows f64");
    /// assert_eq!(ScaledNumber::new((1 << 53) + 1, 0).to_f64(), None, "not an f64 mantissa");
    /// ```
    pub fn to_f64(&self) -> Option<f64> {
        let number = self.number?.get();
        let scale = self.scale.unwrap_or(Scale(0)).get();
        scaled_to_f64(number, scale)
    }

    /// The value as a whole number, or [`None`] unless it is exactly one that fits `i64`.
    ///
    /// Integer arithmetic only, so a consumer that refuses binary floats for power can ask
    /// "is this a whole number of watts, and which?" without going through `f64`:
    ///
    /// ```
    /// use eebus::model::ScaledNumber;
    ///
    /// assert_eq!(ScaledNumber::new(4, 3).to_i64(), Some(4_000));
    /// assert_eq!(ScaledNumber::new(-30_000, -1).to_i64(), Some(-3_000));
    /// assert_eq!(ScaledNumber::new(25_005, -1).to_i64(), None, "2 500.5 W is not whole");
    /// assert_eq!(ScaledNumber::new(1, 19).to_i64(), None, "10¹⁹ does not fit i64");
    /// ```
    pub fn to_i64(&self) -> Option<i64> {
        let canonical = self.canonical();
        match (canonical.number, canonical.scale) {
            // `canonical` takes every whole value that fits to scale 0, so any other scale
            // is a fraction or a magnitude beyond `i64`.
            (Some(number), Some(Scale(0))) => Some(number.get()),
            _ => None,
        }
    }

    /// Approximates `value` with at most `max_decimals` decimal places.
    ///
    /// The scale is chosen as the smallest that represents `value` without loss up to
    /// that limit, so whole numbers come out as `scale = 0` rather than as a needlessly
    /// precise fraction.
    ///
    /// ```
    /// use eebus::model::ScaledNumber;
    ///
    /// assert_eq!(ScaledNumber::from_f64(4200.0, 2), Some(ScaledNumber::new(4200, 0)));
    /// assert_eq!(ScaledNumber::from_f64(23.5, 2), Some(ScaledNumber::new(235, -1)));
    /// assert_eq!(ScaledNumber::from_f64(f64::NAN, 2), None);
    /// ```
    ///
    /// [`None`] for NaN and ±∞, which are not quantities. Every field this goes into is
    /// optional, so the honest translation of "no value" is an absent element — never a
    /// zero, which on a limit is a full curtailment nobody asked for.
    pub fn from_f64(value: f64, max_decimals: u8) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        // A value too large for `i64` at scale 0 is still perfectly representable — that
        // is what the scale is for. Raising it until the mantissa fits is the honest
        // answer; `value as i64` would saturate to `i64::MAX` and put a number nobody
        // asked for on the wire.
        let (value, base_scale) = fit_to_i64(value);
        if base_scale > 0 {
            return Some(Self::new(round_half_away(value) as i64, base_scale));
        }

        let max_decimals = i16::from(max_decimals.min(9));
        for decimals in 0..=max_decimals {
            let scaled = shift_decimal(value, decimals);
            let rounded = round_half_away(scaled);
            // The fewest decimals whose decimal *is* this float — reads back as exactly
            // `value` — which is the float's shortest spelling when it has that few. No
            // tolerance: a relative one drops real digits of a large value, and float
            // noise (`0.1 + 0.2`) has no short spelling, so the rounding at
            // `max_decimals` below removes it.
            if fits_i64(rounded) && scaled_to_f64(rounded as i64, -decimals) == Some(value) {
                return Some(Self::new(rounded as i64, -decimals));
            }
        }
        // No short spelling: round at `max_decimals`, and drop the zeros that leaves
        // (`0.1 + 0.2` is `300 × 10⁻³` here, `3 × 10⁻¹` returned).
        let scaled = shift_decimal(value, max_decimals);
        let (scaled, extra) = fit_to_i64(scaled);
        Some(Self::new(round_half_away(scaled) as i64, extra - max_decimals).canonical())
    }

    /// The same value in its one canonical spelling: a whole value at scale 0
    /// (`42 × 10²` is `4200 × 10⁰`), a fraction with no superfluous decimals
    /// (`42050 × 10⁻¹` is `4205 × 10⁰`, `42005 × 10⁻¹` stays), zero as `0 × 10⁰`.
    ///
    /// Two exact quantities therefore compare equal exactly when they are the same number,
    /// and a whole number of watts goes out the way every device expects it. A value too
    /// large for scale 0 keeps the smallest scale that fits. An absent element stays absent.
    #[must_use]
    pub fn canonical(self) -> Self {
        let (Some(number), scale) = (self.number, self.scale) else {
            return self;
        };
        let mut number = number.get();
        let mut scale = scale.map_or(0, Scale::get);
        if number == 0 {
            return Self::new(0, 0);
        }
        while scale < 0 && number % 10 == 0 {
            number /= 10;
            scale += 1;
        }
        while scale > 0 {
            let Some(widened) = number.checked_mul(10) else {
                break;
            };
            number = widened;
            scale -= 1;
        }
        Self::new(number, scale)
    }

    /// `self × other`, exactly, or [`None`] when either is absent or the mantissa or the
    /// scale overflows.
    ///
    /// ```
    /// use eebus::model::ScaledNumber;
    ///
    /// // 7 % of 9 900 W is 693 W — not 693.0000000000001.
    /// let percent = ScaledNumber::new(7, -2);
    /// let watts = ScaledNumber::whole(9_900).checked_mul(&percent).unwrap();
    /// assert_eq!(watts.canonical(), ScaledNumber::whole(693));
    /// ```
    pub fn checked_mul(&self, other: &Self) -> Option<Self> {
        let number = self.number?.get().checked_mul(other.number?.get())?;
        let scale = self
            .scale
            .map_or(0, Scale::get)
            .checked_add(other.scale.map_or(0, Scale::get))?;
        Some(Self::new(number, scale).canonical())
    }

    /// True when both elements are present, as the implementation guide requires for a
    /// message that is not a partial (Restricted Function Exchange) update.
    pub fn is_complete(&self) -> bool {
        self.number.is_some() && self.scale.is_some()
    }

    /// Fills in an absent `scale` with zero.
    ///
    /// Call this before sending a full — non-partial — message. In a partial message an
    /// omitted element means "unchanged", so normalising there would overwrite the
    /// peer's stored scale; the SPINE engine therefore applies this only where the
    /// implementation guide's table says a missing element would be invalid.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        if self.number.is_some() && self.scale.is_none() {
            self.scale = Some(Scale(0));
        }
        self
    }
}

/// Both elements are `Copy`, so the whole is: an exact quantity can be passed by value like
/// the `f64` it stands beside.
impl Copy for ScaledNumber {}

/// `4200.5`, `-0.25`, `1e30`, `1.5e-40`, `<unset>`: the decimal the value denotes, exactly.
///
/// Computed from `number` and `scale` with integer arithmetic only, so a value no `f64` can
/// hold prints as itself rather than as a neighbour of it. The form is plain decimal when the
/// leading digit's power of ten `e` satisfies `-7 < e < 21` — every watt, ampere and
/// percentage a device sends — and Rust's `LowerExp` spelling outside that window, so no
/// value prints longer than [`ScaledNumber::MAX_TEXT_LEN`] characters however large its
/// scale. Width, fill and alignment are honoured; [`FromStr`](core::str::FromStr) reads the
/// text back to the same quantity.
///
/// ```
/// use eebus::model::ScaledNumber;
///
/// assert_eq!(ScaledNumber::new(42_005, -1).to_string(), "4200.5");
/// assert_eq!(ScaledNumber::new(42, 2).to_string(), "4200");
/// assert_eq!(ScaledNumber::new(123_456_789_123_456_789, -9).to_string(), "123456789.123456789");
/// assert_eq!(ScaledNumber::new(1, -400).to_string(), "1e-400");
/// assert_eq!(ScaledNumber::default().to_string(), "<unset>");
/// assert_eq!(format!("[{:>8}]", ScaledNumber::new(-25, -2)), "[   -0.25]");
/// ```
impl core::fmt::Display for ScaledNumber {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Some(number) = self.number else {
            return f.pad("<unset>");
        };
        let mut text = Text::default();
        write_exact(&mut text, number.get(), self.scale.map_or(0, Scale::get));
        f.pad(text.as_str())
    }
}

impl ScaledNumber {
    /// The longest text [`Display`](core::fmt::Display) produces: a sign, nineteen digits,
    /// a point and a five-digit negative exponent (`-9.223372036854775808e-32750`).
    pub const MAX_TEXT_LEN: usize = 28;
}

/// A fixed buffer the printed form is assembled in, so printing allocates nothing.
#[derive(Default)]
struct Text {
    bytes: [u8; 32],
    len: usize,
}

impl Text {
    fn push(&mut self, byte: u8) {
        // `MAX_TEXT_LEN` < 32, so this never fills; the guard keeps a mistake from panicking.
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    fn push_all(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&b| self.push(b));
    }

    fn as_str(&self) -> &str {
        // Only ASCII digits, `-`, `.` and `e` are ever pushed.
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

/// The decimal digits of `n`, most significant first, and how many there are.
fn decimal_digits(mut n: u64) -> ([u8; 20], usize) {
    let mut reversed = [0u8; 20];
    let mut len = 0;
    loop {
        reversed[len] = b'0' + (n % 10) as u8;
        len += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let mut digits = [0u8; 20];
    for i in 0..len {
        digits[i] = reversed[len - 1 - i];
    }
    (digits, len)
}

/// `number × 10^scale` as exact text; see the `Display` impl for the form.
fn write_exact(text: &mut Text, number: i64, scale: i16) {
    let mut magnitude = number.unsigned_abs();
    if magnitude == 0 {
        text.push(b'0');
        return;
    }
    let mut exponent = i32::from(scale);
    while magnitude.is_multiple_of(10) {
        magnitude /= 10;
        exponent += 1;
    }
    let (digits, len) = decimal_digits(magnitude);
    let digits = &digits[..len];
    let len = len as i32;
    // The power of ten of the leading digit.
    let adjusted = exponent + len - 1;
    if number < 0 {
        text.push(b'-');
    }
    if -7 < adjusted && adjusted < 21 {
        if exponent >= 0 {
            text.push_all(digits);
            (0..exponent).for_each(|_| text.push(b'0'));
        } else {
            let point = len + exponent;
            if point > 0 {
                let (whole, fraction) = digits.split_at(point as usize);
                text.push_all(whole);
                text.push(b'.');
                text.push_all(fraction);
            } else {
                text.push_all(b"0.");
                (0..-point).for_each(|_| text.push(b'0'));
                text.push_all(digits);
            }
        }
    } else {
        text.push(digits[0]);
        if digits.len() > 1 {
            text.push(b'.');
            text.push_all(&digits[1..]);
        }
        text.push(b'e');
        if adjusted < 0 {
            text.push(b'-');
        }
        let (exp_digits, exp_len) = decimal_digits(u64::from(adjusted.unsigned_abs()));
        text.push_all(&exp_digits[..exp_len]);
    }
}

/// Why a text is not an exact quantity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ParseScaledNumberError {
    /// Not a decimal number: empty, a stray character, no digit, a lone sign, point or
    /// exponent marker, or a word such as `inf` or `nan`.
    #[error("not a decimal number")]
    Malformed,
    /// More significant digits than an `i64` mantissa holds. Refused, never rounded.
    #[error("more significant digits than the mantissa holds")]
    TooPrecise,
    /// A power of ten outside the signed 16-bit `scale`.
    #[error("the exponent is outside the scale's range")]
    OutOfRange,
}

/// Reads a decimal text — `4200.5`, `-0.25`, `+7`, `1e30`, `1.5E-3`, `.5`, `5.` — exactly.
///
/// The inverse of [`Display`](core::fmt::Display): the result is in canonical form, and
/// `x.to_string().parse()` is `x.canonical()` for every `x` with a number. Leading zeros
/// and trailing zeros cost nothing; anything an `i64` mantissa and an `i16` scale cannot
/// hold is refused rather than rounded. One pass, no allocation, and no input — however
/// long — makes it panic.
///
/// ```
/// use eebus::model::{ParseScaledNumberError, ScaledNumber};
///
/// assert_eq!("4200.5".parse(), Ok(ScaledNumber::new(42_005, -1)));
/// assert_eq!("4200.000".parse(), Ok(ScaledNumber::whole(4_200)));
/// assert_eq!("1.5E-3".parse(), Ok(ScaledNumber::new(15, -4)));
/// assert_eq!("4200.00000000000000001".parse::<ScaledNumber>(), Err(ParseScaledNumberError::TooPrecise));
/// assert_eq!("nan".parse::<ScaledNumber>(), Err(ParseScaledNumberError::Malformed));
/// ```
impl core::str::FromStr for ScaledNumber {
    type Err = ParseScaledNumberError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        use ParseScaledNumberError::{Malformed, OutOfRange, TooPrecise};

        let bytes = text.as_bytes();
        let (negative, mut at) = match bytes.first() {
            Some(b'-') => (true, 1),
            Some(b'+') => (false, 1),
            _ => (false, 0),
        };

        let mut magnitude: u64 = 0;
        // Zeros after the last nonzero digit, not yet multiplied in: they either become
        // digits, when another nonzero digit follows, or fold into the exponent.
        let mut pending_zeros: i64 = 0;
        let mut exponent: i64 = 0;
        let mut any_digit = false;
        let mut seen_point = false;
        while let Some(&byte) = bytes.get(at) {
            match byte {
                b'.' if !seen_point => seen_point = true,
                b'0'..=b'9' => {
                    any_digit = true;
                    if seen_point {
                        exponent = exponent.saturating_sub(1);
                    }
                    let digit = u64::from(byte - b'0');
                    if digit == 0 {
                        if magnitude != 0 {
                            pending_zeros = pending_zeros.saturating_add(1);
                        }
                    } else {
                        // Bounded: the nineteenth multiplication overflows, so a long run
                        // of zeros is refused after at most nineteen steps.
                        for _ in 0..pending_zeros {
                            magnitude = magnitude.checked_mul(10).ok_or(TooPrecise)?;
                        }
                        pending_zeros = 0;
                        magnitude = magnitude
                            .checked_mul(10)
                            .and_then(|m| m.checked_add(digit))
                            .ok_or(TooPrecise)?;
                    }
                }
                _ => break,
            }
            at += 1;
        }
        if !any_digit {
            return Err(Malformed);
        }
        exponent = exponent.saturating_add(pending_zeros);

        if let Some(b'e' | b'E') = bytes.get(at) {
            at += 1;
            let exponent_negative = match bytes.get(at) {
                Some(b'-') => {
                    at += 1;
                    true
                }
                Some(b'+') => {
                    at += 1;
                    false
                }
                _ => false,
            };
            let start = at;
            let mut written: i64 = 0;
            while let Some(&byte @ b'0'..=b'9') = bytes.get(at) {
                written = written
                    .saturating_mul(10)
                    .saturating_add(i64::from(byte - b'0'));
                at += 1;
            }
            if at == start {
                return Err(Malformed);
            }
            exponent = if exponent_negative {
                exponent.saturating_sub(written)
            } else {
                exponent.saturating_add(written)
            };
        }
        if at != bytes.len() {
            return Err(Malformed);
        }

        if magnitude == 0 {
            return Ok(Self::whole(0));
        }
        // A negative mantissa reaches one further than a positive one: `i64::MIN`.
        let limit = if negative {
            1u64 << 63
        } else {
            i64::MAX.unsigned_abs()
        };
        if magnitude > limit {
            return Err(TooPrecise);
        }
        // An exponent above the scale's range may still be held by widening the mantissa,
        // as canonical form does: `1e32785` is `10¹⁸ × 10³²⁷⁶⁷`.
        while exponent > i64::from(i16::MAX) {
            magnitude = magnitude
                .checked_mul(10)
                .filter(|&m| m <= limit)
                .ok_or(OutOfRange)?;
            exponent -= 1;
        }
        let scale = i16::try_from(exponent).map_err(|_| OutOfRange)?;
        let number = if negative {
            0i64.checked_sub_unsigned(magnitude)
        } else {
            i64::try_from(magnitude).ok()
        }
        .ok_or(TooPrecise)?;
        Ok(Self::new(number, scale).canonical())
    }
}

/// The one way a caller's number becomes an exact quantity.
///
/// Every constructor and setter in this crate that takes a limit, setpoint, failsafe,
/// maximum or factor takes `impl IntoScaled`, so a caller passes whatever it holds:
///
/// - a [`ScaledNumber`], as it is (the constructor stores its canonical form);
/// - an integer (`i8` to `i64`, `u8` to `u32`), as a whole value;
/// - an `f64` or `f32`, to three decimals — a milliwatt, a milliampere, a thousandth of a
///   percent. NaN and ±∞ convert to an absent value, which every use case refuses, never to
///   a zero. A negative value that is zero at three decimals converts to an absent value
///   too: rounding it to `0` would turn a refusable negative limit into a full curtailment.
///
/// It is open: a crate with its own exact power type implements it once and passes that
/// type straight in.
///
/// ```
/// use eebus::model::{IntoScaled, ScaledNumber};
/// use eebus::usecases::limitation::LimitWrite;
///
/// assert_eq!(LimitWrite::active(4_200), LimitWrite::active(4_200.0));
/// assert_eq!(LimitWrite::active(4_200.5).scaled(), ScaledNumber::new(42_005, -1));
/// assert_eq!((1.0_f64 / 3.0).into_scaled(), ScaledNumber::new(333, -3));
/// assert_eq!(f64::NAN.into_scaled(), ScaledNumber::default());
///
/// /// A consumer's own exact type: decawatts, say.
/// struct DecaWatts(i64);
/// impl IntoScaled for DecaWatts {
///     fn into_scaled(self) -> ScaledNumber {
///         ScaledNumber::new(self.0, 1)
///     }
/// }
/// assert_eq!(LimitWrite::active(DecaWatts(420)), LimitWrite::active(4_200));
/// ```
pub trait IntoScaled {
    /// The exact quantity this value stands for.
    fn into_scaled(self) -> ScaledNumber;
}

impl IntoScaled for ScaledNumber {
    fn into_scaled(self) -> ScaledNumber {
        self
    }
}

macro_rules! whole_into_scaled {
    ($($t:ty),*) => {$(
        impl IntoScaled for $t {
            fn into_scaled(self) -> ScaledNumber {
                ScaledNumber::whole(i64::from(self))
            }
        }
    )*};
}
whole_into_scaled!(i8, i16, i32, i64, u8, u16, u32);

/// The decimals a float keeps on its way to an exact value (D110).
const FLOAT_DECIMALS: u8 = 3;

impl IntoScaled for f64 {
    fn into_scaled(self) -> ScaledNumber {
        let Some(value) = ScaledNumber::from_f64(self, FLOAT_DECIMALS) else {
            return ScaledNumber::default();
        };
        let value = value.canonical();
        if self < 0.0 && value.number.is_some_and(|number| number.get() == 0) {
            return ScaledNumber::default();
        }
        value
    }
}

impl IntoScaled for f32 {
    fn into_scaled(self) -> ScaledNumber {
        f64::from(self).into_scaled()
    }
}

/// The largest magnitude that survives `as i64` without saturating: `2^63`, less one
/// step, so every `f64` below it converts exactly.
const I64_LIMIT: f64 = 9.223_372_036_854_775e18;

/// `number × 10^scale`, correctly rounded, or [`None`] when that is not a finite `f64`.
///
/// **Multiplying by a negative power of ten is not the same as dividing by a positive
/// one, and only the second is correct.** No negative power of ten is representable in
/// binary, so `10^-4` is already wrong before the multiplication, and the product rounds
/// a second time: `12345 × 10⁻⁴` gives `1.2345000000000002` rather than `1.2345`.
/// Dividing by the exact `1e4` rounds once, which is the correctly rounded answer.
///
/// **A scale beyond the exact table is applied in steps, never through a built-up power
/// of ten.** Only the first twenty-three powers of ten are `f64` values; `10^23` is not,
/// so scaling by it in one multiplication rounds the magnitude *and* the product. Taking
/// `10^22` and then `10^1` — each an exact factor — rounds once per step and gets `10^23`
/// exactly right. `scale` is a signed 16-bit integer, so a peer reaches that seam in one
/// schema-valid message.
///
/// **A `number` the mantissa cannot hold is [`None`].** Every integer up to 2⁵³ is an
/// `f64`; above it, `number as f64` rounds to a neighbour, and that neighbour would then be
/// scaled as if it had been sent. Compared in `i128`, because `i64::MAX as f64` is 2⁶³ and
/// casting that back to `i64` saturates into a false match.
fn scaled_to_f64(number: i64, scale: i16) -> Option<f64> {
    if number == 0 {
        return Some(0.0);
    }
    let mut value = number as f64;
    if value as i128 != i128::from(number) {
        return None;
    }
    let mut remaining = i32::from(scale);
    while remaining != 0 {
        // Every step scales by an entry of the exact table, so it rounds once. `scale`
        // has one sign, so the steps all pull the same way and no intermediate result
        // overshoots a final answer that would have been representable.
        let step = remaining.clamp(-MAX_EXACT_POW10, MAX_EXACT_POW10);
        let magnitude = POW10[step.unsigned_abs() as usize];
        value = if step > 0 {
            value * magnitude
        } else {
            value / magnitude
        };
        if !value.is_finite() {
            // Overflowed on the way up. An unrepresentable value is not a value, and
            // saying so lets the caller refuse the message.
            return None;
        }
        if value == 0.0 {
            // Underflowed on the way down, which is the correctly rounded answer for a
            // quantity that small rather than a failure.
            return Some(0.0);
        }
        remaining -= step;
    }
    Some(value)
}

/// `10^exp` for a non-negative exponent, exact wherever `f64` allows it.
///
/// Up to `10^22` the value is read from [`POW10`], where each entry is the exact power.
/// Above that no `f64` is a power of ten, so the rest is assembled *one exact factor of
/// `10^22` at a time* rather than by multiplying by ten `exp - 22` times.
///
/// The difference is not cosmetic. Each multiplication rounds, so a chain of them
/// accumulates: building `10^308` a decade at a time lands 3·10¹⁷ ulps from the true
/// value, while multiplying by the largest exact power lands within 2 — the bound
/// `every_power_of_ten_is_within_two_ulps_of_the_correctly_rounded_value` holds it to.
/// `f64::powi` would do the same and lives in `std`, which the bare-metal build does not
/// have.
fn pow10(exp: u32) -> f64 {
    if let Some(exact) = POW10.get(exp as usize) {
        return *exact;
    }
    if exp >= POW10_OVERFLOWS_AT {
        return f64::INFINITY;
    }
    POW10[MAX_EXACT_POW10 as usize] * pow10(exp - MAX_EXACT_POW10 as u32)
}

/// `value × 10^decimals`, using the exact table so the shift rounds once.
fn shift_decimal(value: f64, decimals: i16) -> f64 {
    value * pow10(decimals.unsigned_abs().into())
}

/// True when `value` converts to `i64` without saturating.
fn fits_i64(value: f64) -> bool {
    abs_f64(value) < I64_LIMIT
}

/// Divides `value` down by tens until it fits an `i64`, returning the scale that buys.
///
/// `1e30` becomes `(1.0, 30)` — `number = 1, scale = 30` — rather than a saturated
/// `i64::MAX` at scale 0.
fn fit_to_i64(value: f64) -> (f64, i16) {
    if fits_i64(value) {
        return (value, 0);
    }
    // Each attempt divides the *original* by one exact power of ten, so the result
    // rounds once. Dividing by ten repeatedly rounds once per step, and thirty steps
    // make `1e30` into `1.0000000000000004e30`.
    let mut scale = 1i16;
    while scale < 300 {
        let shifted = value / pow10(u32::from(scale.unsigned_abs()));
        if fits_i64(shifted) {
            return (shifted, scale);
        }
        scale += 1;
    }
    (value / pow10(300), 300)
}

fn abs_f64(v: f64) -> f64 {
    if v < 0.0 { -v } else { v }
}

/// Rounds halfway cases away from zero, as `f64::round` does.
///
/// `f64::round` is a `std` method and this crate builds without it, so every rounding in
/// the crate goes through here. Public because the use cases round too — a setpoint step
/// size, say.
///
/// Exact for every input: a value of magnitude 2⁵² or more is already whole and comes back
/// unchanged (adding ½ to it would round to even, and a cast would saturate above 2⁶³), and
/// below that the fractional part is measured, not shifted (`0.49999999999999994 + 0.5` is
/// `1.0` in binary). NaN and ±∞ come back as they are.
pub fn round_half_away(v: f64) -> f64 {
    /// 2⁵²: from here on every `f64` is a whole number.
    const WHOLE_FROM: f64 = 4_503_599_627_370_496.0;
    if !v.is_finite() || abs_f64(v) >= WHOLE_FROM {
        return v;
    }
    // Below 2⁵² the cast is exact truncation toward zero, and `v - truncated` is exact.
    let truncated = (v as i64) as f64;
    let fraction = v - truncated;
    if fraction >= 0.5 {
        truncated + 1.0
    } else if fraction <= -0.5 {
        truncated - 1.0
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_numbers_convert_both_ways() {
        assert_eq!(ScaledNumber::new(42, 2).to_f64(), Some(4_200.0));
        assert_eq!(ScaledNumber::new(235, -1).to_f64(), Some(23.5));
        assert_eq!(
            ScaledNumber::from_f64(4_200.0, 2),
            Some(ScaledNumber::new(4_200, 0))
        );
        assert_eq!(
            ScaledNumber::from_f64(23.5, 2),
            Some(ScaledNumber::new(235, -1))
        );
        assert_eq!(
            ScaledNumber::from_f64(0.125, 3),
            Some(ScaledNumber::new(125, -3))
        );
    }

    /// NaN and infinity are not quantities, and none of them becomes a zero.
    ///
    /// The old answer was `0 × 10⁰`, which on a limit is a full curtailment: an
    /// application that divided by zero would have switched a building off.
    #[test]
    fn a_value_that_is_not_a_number_is_not_converted() {
        assert_eq!(ScaledNumber::from_f64(f64::NAN, 2), None);
        assert_eq!(ScaledNumber::from_f64(f64::INFINITY, 0), None);
        assert_eq!(ScaledNumber::from_f64(f64::NEG_INFINITY, 0), None);
    }

    #[test]
    fn exact_values_have_one_spelling_and_multiply_exactly() {
        assert_eq!(
            ScaledNumber::new(42, 2).canonical(),
            ScaledNumber::new(4_200, 0)
        );
        assert_eq!(
            ScaledNumber::new(42_050, -1).canonical(),
            ScaledNumber::new(4_205, 0)
        );
        assert_eq!(
            ScaledNumber::new(i64::MAX, 1).canonical(),
            ScaledNumber::new(i64::MAX, 1),
            "too large for scale 0"
        );
        assert_eq!(
            ScaledNumber::new(0, -3).canonical(),
            ScaledNumber::new(0, 0)
        );
        assert_eq!(
            ScaledNumber::new(42_005, -1).canonical(),
            ScaledNumber::new(42_005, -1)
        );
        let ceiling = ScaledNumber::whole(9_900)
            .checked_mul(&ScaledNumber::new(7, -2))
            .unwrap();
        assert_eq!(ceiling.to_f64(), Some(693.0));
        assert_eq!(
            ScaledNumber::whole(i64::MAX).checked_mul(&ScaledNumber::whole(2)),
            None
        );
    }

    /// A mantissa `f64` cannot hold reads as no value, not as its neighbour.
    #[test]
    fn a_mantissa_beyond_the_f64_grid_is_not_rounded() {
        let edge = 1i64 << 53;
        assert_eq!(ScaledNumber::new(edge, 0).to_f64(), Some(edge as f64));
        assert_eq!(ScaledNumber::new(edge + 1, 0).to_f64(), None);
        assert_eq!(ScaledNumber::new(-(edge + 1), 0).to_f64(), None);
        assert_eq!(
            ScaledNumber::new(1 << 60, 0).to_f64(),
            Some((1u64 << 60) as f64)
        );
        assert_eq!(
            ScaledNumber::new(i64::MAX, 0).to_f64(),
            None,
            "2⁶³ − 1 is not an f64, however the cast back saturates"
        );
        assert_eq!(
            ScaledNumber::new(i64::MIN, 0).to_f64(),
            Some(-(2f64.powi(63)))
        );
    }

    #[test]
    fn an_absent_scale_reads_as_zero_but_is_incomplete() {
        let partial = ScaledNumber {
            number: Some(Number(7)),
            scale: None,
        };
        assert_eq!(partial.to_f64(), Some(7.0));
        assert!(!partial.is_complete());
        assert!(partial.normalized().is_complete());
    }

    /// A negative scale divides by an exact power of ten rather than multiplying by an
    /// inexact one.
    ///
    /// `10⁻⁴` is not representable, so multiplying by it rounds twice. Both spellings of
    /// the same quantity have to agree, or a limit changes when a peer chooses a different
    /// scale for it.
    #[test]
    fn a_negative_scale_is_correctly_rounded() {
        assert_eq!(ScaledNumber::new(12_345, -4).to_f64(), Some(1.2345));
        assert_eq!(ScaledNumber::new(1, -7).to_f64(), Some(1e-7));
        assert_eq!(ScaledNumber::new(235, -1).to_f64(), Some(23.5));
        assert_eq!(ScaledNumber::new(4_200_000, -3).to_f64(), Some(4200.0));

        // The same number written at four different scales is the same number.
        for scale in 0..=6i16 {
            let number = 42 * 10i64.pow(u32::from(scale as u16));
            assert_eq!(
                ScaledNumber::new(number, -scale).to_f64(),
                Some(42.0),
                "42 written at scale -{scale}"
            );
        }
    }

    /// A value too large for `i64` raises the scale instead of saturating.
    ///
    /// `1e30 as i64` is `i64::MAX`, which is a different number by a factor of nine —
    /// and it would reach the wire as a limit nobody asked for.
    #[test]
    fn a_huge_value_raises_the_scale_rather_than_saturating() {
        let big = ScaledNumber::from_f64(1e30, 2).expect("finite");
        assert_eq!(big.to_f64(), Some(1e30));
        assert!(
            big.number.expect("a number").get() < i64::MAX,
            "saturated instead of scaling: {big:?}"
        );

        let negative = ScaledNumber::from_f64(-1e25, 2).expect("finite");
        assert_eq!(negative.to_f64(), Some(-1e25));
    }

    /// Every quantity a device sends survives `f64` and comes back unchanged.
    ///
    /// This is the round trip the use-case layer depends on: it works in watts and
    /// amperes as `f64`, and the wire is exact, so the two only agree if the conversion
    /// is a bijection over the domain that can occur.
    #[test]
    fn realistic_quantities_round_trip_exactly() {
        let watts = [0.0, 1.0, 4200.0, 11_000.0, 23.5, 0.001, 16.0, 6.0, 3_333.33];
        for value in watts {
            let round_tripped = ScaledNumber::from_f64(value, 3)
                .and_then(|number| number.to_f64())
                .expect("a finite quantity");
            assert_eq!(round_tripped, value, "{value} did not survive the wire");
        }
    }

    /// How far `a` is from `b`, counted in representable `f64` values between them.
    fn ulps_apart(a: f64, b: f64) -> i64 {
        (a.to_bits() as i64 - b.to_bits() as i64).abs()
    }

    /// Every power of ten `f64` can hold, against the correctly rounded answer.
    ///
    /// The oracle is the decimal-to-binary conversion in `str::parse`, which is correctly
    /// rounded by definition. Building the powers past the exact table a decade at a time
    /// put `10^308` 3·10¹⁷ ulps out, and — worse, because it is reachable — put `10^23`
    /// out by a whole factor of ten.
    #[test]
    fn every_power_of_ten_is_within_two_ulps_of_the_correctly_rounded_value() {
        for exp in 0..=308u32 {
            let exact: f64 = format!("1e{exp}").parse().expect("a finite power of ten");
            let ours = pow10(exp);
            let ulps = ulps_apart(exact, ours);
            assert!(
                ulps <= 2,
                "10^{exp}: {ours:e} is {ulps} ulps from {exact:e}"
            );
        }
        assert_eq!(pow10(309), f64::INFINITY, "past what an f64 can hold");
        assert_eq!(pow10(u32::MAX), f64::INFINITY);
    }

    /// The seam in the exact table is not a seam on the wire.
    ///
    /// `scale` is a signed 16-bit integer, so a peer crosses `10^22` in one schema-valid
    /// message. Scaling in exact steps keeps every scale that multiplies exact, and holds
    /// the ones that divide to a single rounding — where building `10^23` first and
    /// dividing by that lost a decimal digit as well as an ulp.
    #[test]
    fn a_scale_past_the_exact_table_is_still_that_scale() {
        for exp in 0..=30i16 {
            let exact: f64 = format!("1e{exp}").parse().expect("finite");
            assert_eq!(
                ScaledNumber::new(1, exp).to_f64(),
                Some(exact),
                "scale {exp} multiplies exactly"
            );
        }
        for exp in 0..=30i16 {
            let exact: f64 = format!("1e-{exp}").parse().expect("finite");
            let ours = ScaledNumber::new(1, -exp).to_f64().expect("finite");
            assert!(
                ulps_apart(exact, ours) <= 1,
                "scale -{exp}: {ours:e} against {exact:e}"
            );
        }
    }

    /// An overflowing scale is not a value, and a vanishing one is zero.
    #[test]
    fn unrepresentable_scales_are_reported_rather_than_approximated() {
        assert_eq!(ScaledNumber::new(i64::MAX, 308).to_f64(), None, "overflows");
        assert_eq!(ScaledNumber::new(i64::MAX, i16::MAX).to_f64(), None);
        // Below the smallest subnormal the answer really is zero, not "unreadable".
        assert_eq!(ScaledNumber::new(1, i16::MIN).to_f64(), Some(0.0));
        assert_eq!(ScaledNumber::new(0, i16::MAX).to_f64(), Some(0.0));
    }
}
