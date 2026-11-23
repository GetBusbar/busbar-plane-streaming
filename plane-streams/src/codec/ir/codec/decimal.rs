// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Exact decimal comparisons for JSON numbers. The coefficient borrows its digits, with
//! insignificant zeroes removed. The exponent never determines how much work or storage we use.

pub(crate) struct Decimal<'a> {
    negative: bool,
    coefficient: &'a str,
    power: i128,
}

impl<'a> Decimal<'a> {
    pub(crate) fn parse(raw: &'a str) -> Option<Self> {
        let negative = raw.starts_with('-');
        let magnitude = raw.strip_prefix('-').unwrap_or(raw);
        let (mantissa, exponent) = match magnitude.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, decimal_exponent(exponent)?),
            None => (magnitude, 0),
        };
        let (integer, fraction) = match mantissa.split_once('.') {
            Some((_, "")) => return None,
            parts => parts.unwrap_or((mantissa, "")),
        };
        if integer.is_empty()
            || (integer.len() > 1 && integer.starts_with('0'))
            || !integer
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let trailing = fraction
            .bytes()
            .rev()
            .chain(integer.bytes().rev())
            .take_while(|&b| b == b'0')
            .count();
        Some(Self {
            negative,
            coefficient: mantissa.trim_matches(['0', '.']),
            power: exponent.saturating_add(trailing as i128 - fraction.len() as i128),
        })
    }

    /// Match exact decimal values when serde has changed between fixed and scientific notation.
    /// Exponents too large to normalize can still match by their original spelling.
    pub(crate) fn equivalent(left: &serde_json::Number, right: &serde_json::Number) -> bool {
        if left == right {
            return true;
        }
        let (Some(a), Some(b)) = (
            Decimal::parse(left.as_str()),
            Decimal::parse(right.as_str()),
        ) else {
            return false;
        };
        if a.coefficient.is_empty() || b.coefficient.is_empty() {
            return a.coefficient.is_empty() && b.coefficient.is_empty();
        }
        // Exponents within i64 cannot have saturated while we normalized in i128.
        a.negative == b.negative
            && i64::try_from(a.power).is_ok()
            && a.power == b.power
            && a.coefficient
                .bytes()
                .filter(|&b| b != b'.')
                .eq(b.coefficient.bytes().filter(|&b| b != b'.'))
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        if self.coefficient.is_empty() {
            return Some(0);
        }
        if self.negative {
            return None;
        }
        let factor = 10u64.checked_pow(u32::try_from(self.power).ok()?)?;
        let coefficient = self
            .coefficient
            .bytes()
            .filter(|&b| b != b'.')
            .try_fold(0u64, |n, b| {
                n.checked_mul(10)?.checked_add(u64::from(b - b'0'))
            })?;
        coefficient.checked_mul(factor)
    }

    /// Whether this number is in the closed interval from zero to one.
    pub(crate) fn in_unit_interval(&self) -> bool {
        if self.coefficient.is_empty() {
            return true;
        }
        let digits = self.coefficient.bytes().filter(|&b| b != b'.').count() as i128;
        !self.negative
            && (digits.saturating_add(self.power) <= 0
                || (self.coefficient == "1" && self.power == 0))
    }
}

fn decimal_exponent(text: &str) -> Option<i128> {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if digits.is_empty() {
        return None;
    }
    let magnitude = digits.bytes().try_fold(0i128, |n, b| {
        b.is_ascii_digit()
            .then(|| n.saturating_mul(10).saturating_add(i128::from(b - b'0')))
    })?;
    Some(if text.starts_with('-') {
        -magnitude
    } else {
        magnitude
    })
}

#[cfg(test)]
mod tests {
    use super::Decimal;

    #[test]
    fn equivalent_compares_digits_and_exponent_without_binary_rounding() {
        let number = |s: &str| s.parse::<serde_json::Number>().unwrap();
        assert!(Decimal::equivalent(&number("0.00500"), &number("5e-3")));
        assert!(!Decimal::equivalent(
            &number("1e-999999999999999999999999999999999999999999"),
            &number("1e-888888888888888888888888888888888888888888")
        ));
    }

    #[test]
    fn exact_unit_interval_includes_both_endpoints() {
        for (raw, inside) in [
            ("0.999999999999999999999", true),
            ("100.000e-2", true),
            ("1.000000000000000000001", false),
            ("-0.0", true),
            ("-1e-99999999999999999999999", false),
            ("1e-99999999999999999999999", true),
        ] {
            assert_eq!(
                Decimal::parse(raw).unwrap().in_unit_interval(),
                inside,
                "{raw}"
            );
        }
    }
}
