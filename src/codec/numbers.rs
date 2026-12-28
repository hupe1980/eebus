//! Integers written in floating-point notation.
//!
//! JSON has one number type, and an encoder that holds every number as a double writes a
//! large integer as `9.00719925474099e+15`. SPINE's `number`, `scale` and identifiers are
//! integers, so [`serde_json`] refuses that token for them, and the whole datagram with it.

use alloc::string::ToString;
use alloc::vec::Vec;

use serde::de::DeserializeOwned;

/// Decodes `json`, taking a floating-point token that is exactly an integer for one.
///
/// Decoding is attempted as it stands first, so a message without such a token costs
/// nothing extra. No value is rounded: `4200.5` where an integer belongs stays an error.
pub(crate) fn from_slice<T: DeserializeOwned>(json: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(json).or_else(|error| match with_plain_integers(json) {
        Some(plain) => serde_json::from_slice(&plain),
        None => Err(error),
    })
}

/// Rewrites every integral floating-point token of `json`, or [`None`] if it has none.
fn with_plain_integers(json: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    // How much of `json` is in `out` already.
    let mut copied = 0;
    let mut at = 0;
    while at < json.len() {
        match json[at] {
            b'"' => {
                at += 1;
                while at < json.len() && json[at] != b'"' {
                    at += if json[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = at;
                while at < json.len()
                    && matches!(json[at], b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')
                {
                    at += 1;
                }
                if let Some(integer) = integral(&json[start..at]) {
                    let out = out.get_or_insert_with(|| Vec::with_capacity(json.len()));
                    out.extend_from_slice(&json[copied..start]);
                    out.extend_from_slice(integer.to_string().as_bytes());
                    copied = at;
                }
            }
            _ => at += 1,
        }
    }
    let mut out = out?;
    out.extend_from_slice(&json[copied..]);
    Some(out)
}

/// The integer a token with a fraction or an exponent stands for, computed from its digits.
///
/// [`None`] for a token that is not integral, or has more digits than any integer here.
fn integral(token: &[u8]) -> Option<i128> {
    let token = core::str::from_utf8(token).ok()?;
    if !token.contains(['.', 'e', 'E']) {
        return None;
    }
    let (mantissa, exponent) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(mantissa) => (true, mantissa),
        None => (false, mantissa),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let shift = exponent.parse::<i32>().ok()?;

    // The digits as one integer times a power of ten, without its trailing zeros.
    let digits = [whole, fraction].concat();
    let significant = digits.trim_end_matches('0');
    let leading = significant.trim_start_matches('0');
    if leading.is_empty() {
        return Some(0);
    }
    let dropped = i32::try_from(digits.len() - significant.len()).ok()?;
    let power = shift
        .checked_sub(i32::try_from(fraction.len()).ok()?)?
        .checked_add(dropped)?;
    let power = usize::try_from(power).ok()?;
    // Twenty digits hold every `u64`; the decoder judges the range of its own type.
    if leading.len().checked_add(power)? > 20 {
        return None;
    }
    let magnitude = leading.parse::<i128>().ok()? * 10_i128.pow(u32::try_from(power).ok()?);
    Some(if negative { -magnitude } else { magnitude })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_integer_is_taken_for_one() {
        let cases = [
            ("9.00719925474099e+15", Some(9_007_199_254_740_990)),
            ("4.2E3", Some(4_200)),
            ("4200.0", Some(4_200)),
            ("-1.0", Some(-1)),
            ("-0.0", Some(0)),
            ("0e999999999", Some(0)),
            ("1200e-2", Some(12)),
            ("9.223372036854775807e18", Some(i128::from(i64::MAX))),
            ("4200.5", None),
            ("1e-1", None),
            ("1205e-2", None),
            ("1e21", None),
            ("1e99999999999", None),
            // Already plain: nothing to rewrite.
            ("4200", None),
        ];
        for (token, expected) in cases {
            assert_eq!(integral(token.as_bytes()), expected, "{token}");
        }
    }

    #[test]
    fn a_number_inside_a_string_is_text() {
        let json = br#"[{"label":"1.0 \" 2.0"},{"number":3.0}]"#;
        assert_eq!(
            with_plain_integers(json).unwrap(),
            br#"[{"label":"1.0 \" 2.0"},{"number":3}]"#
        );
        assert_eq!(with_plain_integers(br#"{"a":"1.0"}"#), None);
        assert_eq!(
            with_plain_integers(br#"{"a":1.0,"b\"#),
            Some(br#"{"a":1,"b\"#.to_vec())
        );
    }
}
