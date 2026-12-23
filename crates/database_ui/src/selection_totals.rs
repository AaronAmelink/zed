//! The count, sum and average of selected cells, in exact decimal arithmetic.

use gpui::SharedString;

/// Digits after the point that an average has beyond those of the values.
const EXTRA_AVERAGE_SCALE: u32 = 2;
/// More digits than this don't fit the arithmetic.
const MAX_SCALE: u32 = 36;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionTotals {
    pub label: String,
    pub tooltip: String,
}

/// The number `units / 10^scale`.
#[derive(Clone, Copy)]
struct Decimal {
    units: i128,
    scale: u32,
}

impl Decimal {
    fn parse(text: &str) -> Option<Self> {
        let (number, exponent) = match text.split_once(['e', 'E']) {
            Some((number, exponent)) => (number, exponent.parse::<i32>().ok()?),
            None => (text, 0),
        };
        let unsigned = number.strip_prefix(['+', '-']).unwrap_or(number);
        let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
        let mut digits = integer.bytes().chain(fraction.bytes()).peekable();
        digits.peek()?;
        let mut units = 0i128;
        for digit in digits {
            if !digit.is_ascii_digit() {
                return None;
            }
            units = units
                .checked_mul(10)?
                .checked_add(i128::from(digit - b'0'))?;
        }
        if number.starts_with('-') {
            units = -units;
        }
        let scale = i32::try_from(fraction.len()).ok()?.checked_sub(exponent)?;
        let number = match u32::try_from(scale) {
            Ok(scale) => Self { units, scale },
            Err(_) => Self {
                units: units.checked_mul(10i128.checked_pow(scale.unsigned_abs())?)?,
                scale: 0,
            },
        };
        (number.scale <= MAX_SCALE).then_some(number)
    }

    fn rescaled(self, scale: u32) -> Option<Self> {
        let factor = 10i128.checked_pow(scale.checked_sub(self.scale)?)?;
        Some(Self {
            units: self.units.checked_mul(factor)?,
            scale,
        })
    }

    /// Rounded half away from zero.
    fn divided_by(self, divisor: i128) -> Option<Self> {
        let quotient = self.units.checked_div(divisor)?;
        let remainder = self.units.checked_rem(divisor)?;
        let is_rounded_away = remainder.unsigned_abs() * 2 >= divisor.unsigned_abs();
        let units = if is_rounded_away {
            quotient + self.units.signum()
        } else {
            quotient
        };
        Some(Self {
            units,
            scale: self.scale,
        })
    }

    fn without_trailing_zeros(mut self) -> Self {
        while self.scale > 0 && self.units % 10 == 0 {
            self.units /= 10;
            self.scale -= 1;
        }
        self
    }

    /// With a comma between each three digits before the point.
    fn text(self) -> String {
        let scale = self.scale as usize;
        let digits = format!("{:0>width$}", self.units.unsigned_abs(), width = scale + 1);
        let (integer, fraction) = digits.split_at(digits.len() - scale);
        let mut text = String::from(if self.units < 0 { "-" } else { "" });
        for (index, digit) in integer.chars().enumerate() {
            if index > 0 && (integer.len() - index).is_multiple_of(3) {
                text.push(',');
            }
            text.push(digit);
        }
        if !fraction.is_empty() {
            text.push('.');
            text.push_str(fraction);
        }
        text
    }
}

struct NumberTotals {
    sum: Decimal,
    average: Decimal,
    minimum: Decimal,
    maximum: Decimal,
}

/// `None` if there is no number, something else than numbers, or too many digits.
fn number_totals<'values>(values: impl Iterator<Item = &'values str>) -> Option<NumberTotals> {
    let numbers = values.map(Decimal::parse).collect::<Option<Vec<_>>>()?;
    let scale = numbers.iter().map(|number| number.scale).max()?;
    let count = i128::try_from(numbers.len()).ok()?;
    let mut sum = 0i128;
    let mut minimum = i128::MAX;
    let mut maximum = i128::MIN;
    for number in numbers {
        let units = number.rescaled(scale)?.units;
        sum = sum.checked_add(units)?;
        minimum = minimum.min(units);
        maximum = maximum.max(units);
    }
    let decimal = |units| Decimal { units, scale };
    let average = decimal(sum)
        .rescaled(scale + EXTRA_AVERAGE_SCALE)?
        .divided_by(count)?
        .without_trailing_zeros();
    Some(NumberTotals {
        sum: decimal(sum),
        average,
        minimum: decimal(minimum),
        maximum: decimal(maximum),
    })
}

/// `None` values are nulls, which count as cells but not towards the sum.
pub fn selection_totals(values: &[Option<SharedString>]) -> SelectionTotals {
    let present = values.iter().flatten().map(|value| value.as_ref());
    let null_count = values.iter().filter(|value| value.is_none()).count();
    let nulls = format!(
        "{null_count} {}",
        if null_count == 1 { "NULL" } else { "NULLs" }
    );
    let cells = format!("{} cells", values.len());
    match number_totals(present) {
        Some(totals) => SelectionTotals {
            label: format!(
                "{cells} · sum {} · avg {}",
                totals.sum.text(),
                totals.average.text()
            ),
            tooltip: format!(
                "min {} · max {} · {nulls}",
                totals.minimum.text(),
                totals.maximum.text()
            ),
        },
        None => SelectionTotals {
            label: cells,
            tooltip: nulls,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn totals(values: &[&str]) -> SelectionTotals {
        let values = values
            .iter()
            .map(|value| (*value != "null").then(|| SharedString::from(value.to_string())))
            .collect::<Vec<_>>();
        selection_totals(&values)
    }

    #[test]
    fn test_sums_exactly() {
        assert_eq!(
            totals(&["0.1", "0.2"]).label,
            "2 cells · sum 0.3 · avg 0.15"
        );
        assert_eq!(
            totals(&["200", "210", "220", "200", "200", "210"]).label,
            "6 cells · sum 1,240 · avg 206.67"
        );
        assert_eq!(
            totals(&["-1.50", "-2", "null"]),
            SelectionTotals {
                label: "3 cells · sum -3.50 · avg -1.75".into(),
                tooltip: "min -2.00 · max -1.50 · 1 NULL".into(),
            }
        );
        assert_eq!(
            totals(&["1e3", "2.5E-1"]).label,
            "2 cells · sum 1,000.25 · avg 500.125"
        );
        assert_eq!(
            totals(&["12345678901234567890.1", "0.2"]).label,
            "2 cells · sum 12,345,678,901,234,567,890.3 · avg 6,172,839,450,617,283,945.15"
        );
        assert_eq!(totals(&["1", "1", "2"]).label, "3 cells · sum 4 · avg 1.33");
        assert_eq!(
            totals(&["-1", "-1", "0"]).label,
            "3 cells · sum -2 · avg -0.67"
        );
    }

    #[test]
    fn test_only_counts_what_is_not_all_numbers() {
        for values in [
            ["1", "a"],
            ["1", ""],
            ["1", "NaN"],
            ["1", " 2"],
            ["1", "2026-01-01"],
            ["1", "."],
            ["null", "null"],
            ["1", "999999999999999999999999999999999999999999"],
            ["1e40", "1"],
        ] {
            assert_eq!(totals(&values).label, "2 cells", "{values:?}");
        }
        assert_eq!(totals(&["null", "a"]).tooltip, "1 NULL");
    }
}
