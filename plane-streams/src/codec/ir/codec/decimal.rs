// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Exact decimal comparisons for JSON numbers. The coefficient borrows its digits, with
//! insignificant zeroes removed. The exponent never determines how much work or storage we use.

pub(crate) struct Decimal<'a> {
    negative: bool,
    coefficient: &'a str,
    exponent: &'a str,
    shift: i128,
    /// The coefficient's digit count (its decimal point not counted), counted once at parse.
    digits: i128,
}

impl<'a> Decimal<'a> {
    pub(crate) fn parse(raw: &'a str) -> Option<Self> {
        let negative = raw.starts_with('-');
        let magnitude = raw.strip_prefix('-').unwrap_or(raw);
        let (mantissa, exponent) = magnitude.split_once(['e', 'E']).unwrap_or((magnitude, "0"));
        let digits = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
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
        let coefficient = mantissa.trim_matches(['0', '.']);
        let coefficient_digits = coefficient.bytes().filter(|&b| b != b'.').count() as i128;
        Some(Self {
            negative,
            coefficient,
            exponent,
            digits: coefficient_digits,
            shift: trailing as i128 - fraction.len() as i128,
        })
    }

    /// Match exact decimal values when serde has changed between fixed and scientific notation.
    pub(crate) fn equivalent(left: &serde_json::Number, right: &serde_json::Number) -> bool {
        Self::equivalent_str(left.as_str(), right.as_str())
    }

    /// Match exact decimal strings without building `serde_json::Number` wrappers.
    pub(crate) fn equivalent_str(left: &str, right: &str) -> bool {
        if left == right {
            return true;
        }
        let (Some(a), Some(b)) = (Decimal::parse(left), Decimal::parse(right)) else {
            return false;
        };
        if a.coefficient.is_empty() || b.coefficient.is_empty() {
            return a.coefficient.is_empty() && b.coefficient.is_empty();
        }
        a.negative == b.negative
            && a.equal_power(&b)
            && a.coefficient
                .bytes()
                .filter(|&b| b != b'.')
                .eq(b.coefficient.bytes().filter(|&b| b != b'.'))
    }

    /// Compare the normalized powers without materializing either exponent. Each column must
    /// cancel after adding the difference between the two mantissa shifts to the low column.
    fn equal_power(&self, other: &Self) -> bool {
        let mut left = signed_digits(self.exponent).rev();
        let mut right = signed_digits(other.exponent).rev();
        let mut carry = self.shift - other.shift;
        loop {
            let column = match (left.next(), right.next()) {
                (None, None) => return carry == 0,
                (a, b) => carry + a.unwrap_or(0) - b.unwrap_or(0),
            };
            if column % 10 != 0 {
                return false;
            }
            carry = column / 10;
        }
    }

    /// Saturation suffices for the bounded u64 and unit interval queries: even the largest
    /// possible mantissa shift fits in isize, far below the saturated exponent's magnitude.
    fn power(&self) -> i128 {
        signed_digits(self.exponent)
            .fold(0i128, |power, digit| {
                power.saturating_mul(10).saturating_add(digit)
            })
            .saturating_add(self.shift)
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        if self.coefficient.is_empty() {
            return Some(0);
        }
        if self.negative {
            return None;
        }
        let factor = 10u64.checked_pow(u32::try_from(self.power()).ok()?)?;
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
        let digits = self.digits;
        let power = self.power();
        !self.negative
            && (digits.saturating_add(power) <= 0 || (self.coefficient == "1" && power == 0))
    }
}

/// The signed base-ten digits of an exponent already validated by Decimal::parse.
fn signed_digits(exponent: &str) -> impl DoubleEndedIterator<Item = i128> + '_ {
    let sign = if exponent.starts_with('-') { -1 } else { 1 };
    exponent
        .strip_prefix(['-', '+'])
        .unwrap_or(exponent)
        .bytes()
        .map(move |b| sign * i128::from(b - b'0'))
}

#[cfg(test)]
mod tests {
    use super::Decimal;

    #[test]
    fn equivalent_compares_digits_and_exponent_without_binary_rounding() {
        let number = |s: &str| s.parse::<serde_json::Number>().unwrap();
        for (a, b) in [
            ("0.00500", "5e-3"),
            ("1e-9223372036854775810", "10e-9223372036854775811"),
            (
                "1e-99999999999999999999999999999999999999999",
                "10e-100000000000000000000000000000000000000000",
            ),
            (
                "1e100000000000000000000000000000000000000000",
                "10e99999999999999999999999999999999999999999",
            ),
        ] {
            assert!(Decimal::equivalent(&number(a), &number(b)), "{a} vs {b}");
            assert!(Decimal::equivalent(&number(b), &number(a)), "{b} vs {a}");
        }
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
