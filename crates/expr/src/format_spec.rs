//! `format(value, spec)`: Python's format specification mini-language.

use crate::number::{self, Number};
use crate::value::Val;

/// Wider or more precise output is refused: a template must not be able to
/// allocate gigabytes.
const MAX_WIDTH: usize = 10_000;

/// The spec is malformed or does not fit the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BadSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
    /// Padding goes between the sign and the digits.
    AfterSign,
}

#[derive(Debug, Clone, Copy)]
struct Spec {
    fill: char,
    align: Option<Align>,
    sign: Option<char>,
    alternate: bool,
    width: usize,
    grouping: Option<char>,
    precision: Option<usize>,
    kind: Option<char>,
}

fn align_of(c: char) -> Option<Align> {
    Some(match c {
        '<' => Align::Left,
        '>' => Align::Right,
        '^' => Align::Center,
        '=' => Align::AfterSign,
        _ => return None,
    })
}

impl Spec {
    fn parse(spec: &str, numeric: bool) -> Result<Self, BadSpec> {
        let chars: Vec<char> = spec.chars().collect();
        let mut at = 0;
        let next_is = |at: usize, c: char| chars.get(at) == Some(&c);
        let mut fill = None;
        let mut align = None;
        if let Some(found) = chars.get(1).copied().and_then(align_of) {
            (fill, align, at) = (Some(chars[0]), Some(found), 2);
        } else if let Some(found) = chars.first().copied().and_then(align_of) {
            (align, at) = (Some(found), 1);
        }
        let sign = chars.get(at).copied().filter(|c| matches!(c, '+' | '-' | ' '));
        at += usize::from(sign.is_some());
        let alternate = next_is(at, '#');
        at += usize::from(alternate);
        if fill.is_none() && next_is(at, '0') {
            fill = Some('0');
            if align.is_none() && numeric {
                align = Some(Align::AfterSign);
            }
            at += 1;
        }
        let width = digits(&chars, &mut at)?.unwrap_or(0);
        let grouping = chars.get(at).copied().filter(|c| matches!(c, ',' | '_'));
        at += usize::from(grouping.is_some());
        let mut precision = None;
        if next_is(at, '.') {
            at += 1;
            precision = Some(digits(&chars, &mut at)?.ok_or(BadSpec)?);
        }
        let kind = chars.get(at).copied();
        if chars.len() > at + 1 {
            return Err(BadSpec);
        }
        Ok(Self { fill: fill.unwrap_or(' '), align, sign, alternate, width, grouping, precision, kind })
    }

    fn pad(&self, sign: &str, body: &str, default: Align) -> String {
        let missing = self.width.saturating_sub(sign.chars().count() + body.chars().count());
        let fill = |n: usize| self.fill.to_string().repeat(n);
        match self.align.unwrap_or(default) {
            Align::Left => format!("{sign}{body}{}", fill(missing)),
            Align::Right => format!("{}{sign}{body}", fill(missing)),
            Align::Center => format!("{}{sign}{body}{}", fill(missing / 2), fill(missing - missing / 2)),
            Align::AfterSign => format!("{sign}{}{body}", fill(missing)),
        }
    }

    /// Lay out a number: `whole` digits, then `tail` (fraction, exponent, `%`).
    fn number(&self, negative: bool, prefix: &str, whole: &str, tail: &str) -> String {
        let sign = match (negative, self.sign) {
            (true, _) => "-",
            (false, Some('+')) => "+",
            (false, Some(' ')) => " ",
            _ => "",
        };
        let sign = format!("{sign}{prefix}");
        let Some(separator) = self.grouping else {
            return self.pad(&sign, &format!("{whole}{tail}"), Align::Right);
        };
        let size = if matches!(self.kind, Some('b' | 'o' | 'x' | 'X')) { 4 } else { 3 };
        let mut body = group(whole, separator, size);
        if self.fill == '0' && self.align == Some(Align::AfterSign) {
            // The filling zeros are grouped with the digits.
            let mut whole = whole.to_owned();
            while sign.len() + body.len() + tail.len() < self.width {
                whole.insert(0, '0');
                body = group(&whole, separator, size);
            }
        }
        self.pad(&sign, &format!("{body}{tail}"), Align::Right)
    }
}

fn digits(chars: &[char], at: &mut usize) -> Result<Option<usize>, BadSpec> {
    let text: String = chars[*at..].iter().take_while(|c| c.is_ascii_digit()).collect();
    *at += text.len();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().ok().filter(|n| *n <= MAX_WIDTH).map(Some).ok_or(BadSpec)
}

fn group(digits: &str, separator: char, size: usize) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % size == 0 {
            out.push(separator);
        }
        out.push(c);
    }
    out
}

pub(crate) fn format(value: &Val, spec: &str) -> Result<String, BadSpec> {
    if spec.is_empty() {
        return Ok(value.to_text().into_owned());
    }
    match (value, value.number()) {
        (Val::Str(text), _) => format_str(text, &Spec::parse(spec, false)?),
        (_, Some(Number::Int(i))) => format_int(i, &Spec::parse(spec, true)?),
        (_, Some(Number::Float(f))) => format_float(f, &Spec::parse(spec, true)?),
        _ => Err(BadSpec),
    }
}

fn format_str(text: &str, spec: &Spec) -> Result<String, BadSpec> {
    if !matches!(spec.kind, None | Some('s'))
        || spec.sign.is_some()
        || spec.alternate
        || spec.grouping.is_some()
        || spec.align == Some(Align::AfterSign)
    {
        return Err(BadSpec);
    }
    let text: String = text.chars().take(spec.precision.unwrap_or(usize::MAX)).collect();
    Ok(spec.pad("", &text, Align::Left))
}

fn format_int(i: i128, spec: &Spec) -> Result<String, BadSpec> {
    let size = i.unsigned_abs();
    let (prefix, digits) = match spec.kind {
        Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | '%') => return format_float(i as f64, spec),
        _ if spec.precision.is_some() => return Err(BadSpec),
        None | Some('d') => ("", size.to_string()),
        Some('n') if spec.grouping.is_none() => ("", size.to_string()),
        Some('c') if spec.sign.is_none() && !spec.alternate && spec.grouping.is_none() => {
            let c = u32::try_from(i).ok().and_then(char::from_u32).ok_or(BadSpec)?;
            return Ok(spec.pad("", &c.to_string(), Align::Right));
        }
        Some('b') => ("0b", format!("{size:b}")),
        Some('o') => ("0o", format!("{size:o}")),
        Some('x') => ("0x", format!("{size:x}")),
        Some('X') => ("0X", format!("{size:X}")),
        _ => return Err(BadSpec),
    };
    if spec.grouping == Some(',') && !prefix.is_empty() {
        return Err(BadSpec);
    }
    Ok(spec.number(i < 0, if spec.alternate { prefix } else { "" }, &digits, ""))
}

fn format_float(f: f64, spec: &Spec) -> Result<String, BadSpec> {
    // `#` keeps a trailing point; nobody needs it in a prompt.
    if spec.alternate {
        return Err(BadSpec);
    }
    let size = f.abs();
    let precision = spec.precision.unwrap_or(6);
    let mut text = match spec.kind {
        None | Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | 'n' | '%') if !f.is_finite() => number::non_finite(size),
        None => match spec.precision {
            None => number::float_repr(size),
            Some(precision) => number::general(size, precision, true),
        },
        Some('f' | 'F') => format!("{size:.precision$}"),
        Some('%') => format!("{:.precision$}", size * 100.0),
        Some('e' | 'E') => number::exponent(&format!("{size:.precision$e}")),
        Some('g' | 'G') => number::general(size, precision, false),
        Some('n') if spec.grouping.is_none() => number::general(size, precision, false),
        _ => return Err(BadSpec),
    };
    if spec.kind == Some('%') {
        text.push('%');
    }
    if matches!(spec.kind, Some('E' | 'F' | 'G')) {
        text = text.to_uppercase();
    }
    let whole = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (whole, tail) = text.split_at(whole);
    Ok(spec.number(f.is_sign_negative() && !f.is_nan(), "", whole, tail))
}
