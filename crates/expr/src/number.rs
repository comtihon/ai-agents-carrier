//! Python numbers: exact int/float comparison and the text of a float.

use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Number {
    Int(i128),
    Float(f64),
}

/// 2^127, the first float beyond `i128`.
const INT_LIMIT: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;

/// `f` truncated to an int; `None` when it does not fit.
pub(crate) fn truncate(f: f64) -> Option<i128> {
    (f.is_finite() && f.abs() < INT_LIMIT).then_some(f as i128)
}

/// The int equal to `f`, if any.
pub(crate) fn exact_int(f: f64) -> Option<i128> {
    truncate(f).filter(|_| f.fract() == 0.0)
}

impl Number {
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Int(i) => i as f64,
            Self::Float(f) => f,
        }
    }

    /// Exact, also where an int has more digits than a float.
    pub fn compare(self, other: Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(&b)),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(&b),
            (Self::Int(_), Self::Float(_)) => other.compare(self).map(Ordering::reverse),
            (Self::Float(a), Self::Int(b)) => match truncate(a) {
                Some(whole) => Some(whole.cmp(&b).then(a.fract().partial_cmp(&0.0)?)),
                None => a.partial_cmp(&0.0),
            },
        }
    }
}

/// `repr(f)`: the shortest text that reads back as `f`.
pub(crate) fn float_repr(f: f64) -> String {
    if !f.is_finite() {
        return non_finite(f);
    }
    let (digits, point) = decimal(&shortest(f.abs()));
    let text = if point <= -4 || point > 16 { scientific(&digits, point) } else { plain(&digits, point, true) };
    format!("{}{text}", if f.is_sign_negative() { "-" } else { "" })
}

/// The fewest digits that read back as `f`. When two candidates are equally
/// close, Python takes the one rounded half to even.
fn shortest(f: f64) -> String {
    let text = format!("{f:e}");
    let decimals = text.find('e').unwrap_or(0).saturating_sub(2);
    let rounded = format!("{f:.decimals$e}");
    if rounded.parse() == Ok(f) {
        rounded
    } else {
        text
    }
}

pub(crate) fn non_finite(f: f64) -> String {
    if f.is_nan() {
        "nan"
    } else if f > 0.0 {
        "inf"
    } else {
        "-inf"
    }
    .to_owned()
}

/// `f` (not negative) like `%g` with `precision` significant digits.
/// `keep_float` is the presentation without a type letter: `100.0`, not `100`.
pub(crate) fn general(f: f64, precision: usize, keep_float: bool) -> String {
    let precision = precision.max(1);
    let (digits, point) = decimal(&format!("{f:.*e}", precision - 1));
    let digits = match digits.trim_end_matches('0') {
        "" => "0",
        digits => digits,
    };
    let limit = precision as i32 - i32::from(keep_float);
    if point <= -4 || point > limit {
        scientific(digits, point)
    } else {
        plain(digits, point, keep_float)
    }
}

/// `1.5e7` with Python's exponent, `1.5e+07`.
pub(crate) fn exponent(text: &str) -> String {
    let (mantissa, exp) = text.split_once('e').unwrap_or((text, "0"));
    let (sign, exp) = exp.strip_prefix('-').map_or(('+', exp), |e| ('-', e));
    format!("{mantissa}e{sign}{exp:0>2}")
}

/// Splits `1.234e5` into its digits and the place of the decimal point: `0.1234 * 10^6`.
fn decimal(text: &str) -> (String, i32) {
    let (mantissa, exp) = text.split_once('e').unwrap_or((text, "0"));
    (mantissa.replace('.', ""), exp.parse::<i32>().unwrap_or(0) + 1)
}

fn scientific(digits: &str, point: i32) -> String {
    let (first, rest) = digits.split_at(1);
    let dot = if rest.is_empty() { "" } else { "." };
    exponent(&format!("{first}{dot}{rest}e{}", point - 1))
}

fn plain(digits: &str, point: i32, keep_float: bool) -> String {
    let point = usize::try_from(point).map_err(|_| point.unsigned_abs() as usize);
    match point {
        Err(zeros) => format!("0.{}{digits}", "0".repeat(zeros)),
        Ok(0) => format!("0.{digits}"),
        Ok(point) if point >= digits.len() => {
            format!("{digits:0<point$}{}", if keep_float { ".0" } else { "" })
        }
        Ok(point) => format!("{}.{}", &digits[..point], &digits[point..]),
    }
}
