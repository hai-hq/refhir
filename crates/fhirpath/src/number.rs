//! FHIR decimals in JSON. The digits a decimal is written with say how precise it is, so `38.60`
//! is not `38.6` (R4, datatypes: "0.010 is regarded as different to 0.01"), and a number is kept as
//! the text it was read from (`arbitrary_precision` in the workspace's `Cargo.toml`). Two numbers
//! can then have one value and not be the same text, so what asks whether they are *equal* asks
//! here, and not with the `==` of `serde_json`.

use rust_decimal::Decimal;
use serde_json::{Number, Value as Json};

use crate::value::format_decimal;

/// The value of a number's text, whose scale is the digits it has after the point: 2 for `38.60`,
/// 0 for `1.5e3`. Digits past the 28 a [`Decimal`] holds are rounded off. `None` where the value
/// does not fit.
pub fn decimal_of(text: &str) -> Option<Decimal> {
    if text.contains(['e', 'E']) {
        return Decimal::from_scientific(text).ok();
    }
    text.parse().ok()
}

/// Whether two numbers have one value: `38.6` and `38.60` do, and so do `100` and `1e2`.
pub fn same_number(left: &Number, right: &Number) -> bool {
    if left == right {
        return true;
    }
    match (exact_decimal(left.as_str()), exact_decimal(right.as_str())) {
        (Some(left), Some(right)) => left == right,
        _ => match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        },
    }
}

/// Like [`decimal_of`], but `None` for a number with more digits than a [`Decimal`] holds.
fn exact_decimal(text: &str) -> Option<Decimal> {
    if text.contains(['e', 'E']) {
        return Decimal::from_scientific(text).ok();
    }
    Decimal::from_str_exact(text).ok()
}

/// Whether two values are equal where a number is its value, at any depth.
pub fn same_json(left: &Json, right: &Json) -> bool {
    match (left, right) {
        (Json::Number(left), Json::Number(right)) => same_number(left, right),
        (Json::Array(left), Json::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_json(left, right))
        }
        (Json::Object(left), Json::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|((name, left), (other, right))| name == other && same_json(left, right))
        }
        _ => left == right,
    }
}

/// `value` as a JSON number with `scale` digits after the point: `38.60` for 38.6 at scale 2, and
/// `92` for 92 at scale 0. A value that has more digits than `scale` is one that was worked out,
/// such as `10 / 3`: it is not rounded to `scale`, and is written as the nearest `f64` is.
pub fn number_of_decimal(value: Decimal, scale: u32) -> Number {
    if value.normalize().scale() <= scale {
        if let Ok(number) = format_decimal(value, scale).parse() {
            return number;
        }
    }
    let nearest = value.to_string().parse().ok().and_then(Number::from_f64);
    nearest.unwrap_or_else(|| Number::from(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_has_the_digits_it_is_given() {
        for text in [
            "38.60",
            "0.010",
            "5.00",
            "100",
            "0.0",
            "-1.50",
            "3.14159265358979323846",
        ] {
            let value = decimal_of(text).unwrap();
            assert_eq!(number_of_decimal(value, value.scale()).as_str(), text);
        }
        let of = |text: &str, scale: u32| number_of_decimal(decimal_of(text).unwrap(), scale);
        assert_eq!(of("92", 0).as_str(), "92");
        assert_eq!(of("92", 2).as_str(), "92.00");
        assert_eq!(of("1.5e3", 0).as_str(), "1500");
        // Worked out, and not rounded to the digits of what it was worked out from.
        assert_eq!(
            of("3.3333333333333333333333333333", 1).as_str(),
            "3.3333333333333335"
        );
        assert!(decimal_of("1e999").is_none());
    }
}
