//! Exact decimal ordering, including identifiers beyond the precision of f64.
//! Comparison borrows the cell and never expands a scientific exponent.

use std::cmp::Ordering;

/// Append a prefix-free byte ordering for the same decimal representation
/// that filters compare. A negative magnitude reverses both the biased
/// exponent and the digit terminator. All spellings of zero tie.
pub(crate) fn sort_number(text: &str, out: &mut Vec<u8>) -> bool {
    let Some(value) = Decimal::parse(text) else {
        return false;
    };
    out.push((value.sign + 1) as u8);
    if value.sign != 0 {
        let start = out.len();
        let biased = (value.order as u64) ^ (1 << 63);
        out.extend_from_slice(&biased.to_be_bytes());
        out.extend(value.digits.bytes().filter(|&b| b != b'.'));
        out.push(0);
        if value.sign < 0 {
            for byte in &mut out[start..] {
                *byte = !*byte;
            }
        }
    }
    true
}

pub(super) struct Decimal<S> {
    sign: i8,
    order: i64,
    digits: S,
}

impl<'a> Decimal<&'a str> {
    pub(super) fn parse(text: &'a str) -> Option<Self> {
        let text = text.trim();
        let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((base, power)) => (base, power.parse::<i32>().ok()?),
            None => (unsigned, 0),
        };
        let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if integer.is_empty() && fraction.is_empty()
            || !integer
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let significant = mantissa.trim_start_matches(['0', '.']);
        let digits = significant.trim_end_matches(['0', '.']);
        if digits.is_empty() {
            return Some(Self {
                sign: 0,
                order: 0,
                digits,
            });
        }
        let leading = mantissa.len() - significant.len();
        let order = if leading > integer.len() {
            1 + integer.len() as i64 - leading as i64
        } else {
            integer.len() as i64 - leading as i64
        };
        Some(Self {
            sign: if text.starts_with('-') { -1 } else { 1 },
            order: order + i64::from(exponent),
            digits,
        })
    }

    pub(super) fn into_owned(self) -> Decimal<String> {
        Decimal {
            sign: self.sign,
            order: self.order,
            digits: self.digits.to_owned(),
        }
    }

    pub(super) fn compare(&self, rhs: &Decimal<String>) -> Ordering {
        self.sign.cmp(&rhs.sign).then_with(|| {
            let magnitude = self.order.cmp(&rhs.order).then_with(|| {
                self.digits
                    .bytes()
                    .filter(|&b| b != b'.')
                    .cmp(rhs.digits.bytes().filter(|&b| b != b'.'))
            });
            if self.sign < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        })
    }
}
