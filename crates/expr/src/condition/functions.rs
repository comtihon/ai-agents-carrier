//! The functions a condition may call.

use std::cmp::Ordering;
use std::rc::Rc;

use crate::number::{self, Number};
use crate::value::{DictVal, Eval, Fuel, SetVal, Val};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Function {
    Abs,
    All,
    Any,
    Bool,
    Dict,
    Enumerate,
    Float,
    Int,
    Len,
    List,
    Max,
    Min,
    Range,
    Reversed,
    Round,
    Set,
    Sorted,
    Str,
    Sum,
    Tuple,
    Zip,
}

impl Function {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "abs" => Self::Abs,
            "all" => Self::All,
            "any" => Self::Any,
            "bool" => Self::Bool,
            "dict" => Self::Dict,
            "enumerate" => Self::Enumerate,
            "float" => Self::Float,
            "int" => Self::Int,
            "len" => Self::Len,
            "list" => Self::List,
            "max" => Self::Max,
            "min" => Self::Min,
            "range" => Self::Range,
            "reversed" => Self::Reversed,
            "round" => Self::Round,
            "set" => Self::Set,
            "sorted" => Self::Sorted,
            "str" => Self::Str,
            "sum" => Self::Sum,
            "tuple" => Self::Tuple,
            "zip" => Self::Zip,
            _ => return None,
        })
    }

    /// Fewest and most positional arguments.
    pub fn arity(self) -> (usize, usize) {
        match self {
            Self::Abs | Self::All | Self::Any | Self::Len | Self::Reversed | Self::Sorted => (1, 1),
            Self::Bool | Self::Dict | Self::Float | Self::Int | Self::List | Self::Set | Self::Str | Self::Tuple => {
                (0, 1)
            }
            Self::Enumerate | Self::Round | Self::Sum => (1, 2),
            Self::Max | Self::Min => (1, usize::MAX),
            Self::Range => (1, 3),
            Self::Zip => (0, usize::MAX),
        }
    }

    /// The one named argument supported.
    pub fn option(self) -> Option<&'static str> {
        match self {
            Self::Sorted => Some("reverse"),
            Self::Max | Self::Min => Some("default"),
            _ => None,
        }
    }

    pub fn call<'a>(self, args: Vec<Val<'a>>, option: Option<Val<'a>>, fuel: &Fuel) -> Eval<Val<'a>> {
        let mut rest = args.into_iter();
        let Some(first) = rest.next() else {
            return Ok(match self {
                Self::Bool => Val::Bool(false),
                Self::Dict => Val::Dict(Rc::default()),
                Self::Float => Val::Float(0.0),
                Self::Int => Val::Int(0),
                Self::List => Val::list(Vec::new()),
                Self::Set => Val::Set(Rc::default()),
                Self::Str => Val::text(""),
                Self::Tuple => Val::Tuple(Rc::default()),
                _ => Val::Iter(Rc::default()),
            });
        };
        Ok(match self {
            Self::Abs => match first.number() {
                Some(Number::Int(i)) => Val::Int(i.checked_abs().ok_or("integer overflow")?),
                Some(Number::Float(f)) => Val::Float(f.abs()),
                None => return Err(format!("abs() of a {}", first.type_name())),
            },
            Self::All => Val::Bool(first.collect(fuel)?.iter().all(Val::truthy)),
            Self::Any => Val::Bool(first.collect(fuel)?.iter().any(Val::truthy)),
            Self::Bool => Val::Bool(first.truthy()),
            Self::Dict => to_dict(&first, fuel)?,
            Self::Enumerate => {
                let mut at = rest.next().map_or(Ok(0), |start| integer(&start))?;
                let mut pairs = Vec::new();
                for item in first.collect(fuel)? {
                    pairs.push(Val::Tuple(Rc::new(vec![Val::Int(at), item])));
                    at = at.checked_add(1).ok_or("integer overflow")?;
                }
                Val::Iter(Rc::new(pairs))
            }
            Self::Float => Val::Float(to_float(&first)?),
            Self::Int => Val::Int(to_int(&first)?),
            Self::Len => Val::Int(first.len(fuel)? as i128),
            Self::List => Val::list(first.collect(fuel)?),
            Self::Max => extreme(first, rest, option, Ordering::Greater, fuel)?,
            Self::Min => extreme(first, rest, option, Ordering::Less, fuel)?,
            Self::Range => range(&first, rest.next(), rest.next(), fuel)?,
            Self::Reversed => {
                if matches!(first, Val::Set(_) | Val::Iter(_)) {
                    return Err(format!("reversed() of a {}", first.type_name()));
                }
                let mut items = first.collect(fuel)?;
                items.reverse();
                Val::Iter(Rc::new(items))
            }
            Self::Round => round(&first, rest.next().filter(|n| !matches!(n, Val::None)))?,
            Self::Set => Val::Set(Rc::new(to_set(&first, fuel)?)),
            Self::Sorted => Val::list(sorted(first.collect(fuel)?, option.is_some_and(|v| v.truthy()), fuel)?),
            Self::Str => {
                let text = first.to_text().into_owned();
                fuel.spend_text(text.len())?;
                Val::text(text)
            }
            Self::Sum => {
                let mut total = rest.next().unwrap_or(Val::Int(0));
                if matches!(total, Val::Str(_)) {
                    return Err("sum() cannot add strings; use ''.join()".into());
                }
                for item in first.collect(fuel)? {
                    total = super::arithmetic::add(&total, &item, fuel)?;
                }
                total
            }
            Self::Tuple => Val::Tuple(Rc::new(first.collect(fuel)?)),
            Self::Zip => {
                let mut columns = vec![first.collect(fuel)?.into_iter()];
                for column in rest {
                    columns.push(column.collect(fuel)?.into_iter());
                }
                let rows = std::iter::from_fn(|| columns.iter_mut().map(Iterator::next).collect::<Option<Vec<_>>>());
                Val::Iter(Rc::new(rows.map(|row| Val::Tuple(Rc::new(row))).collect()))
            }
        })
    }
}

pub(super) fn integer(value: &Val) -> Eval<i128> {
    match value.number() {
        Some(Number::Int(i)) => Ok(i),
        _ => Err(format!("expected an int, got a {}", value.type_name())),
    }
}

fn to_int(value: &Val) -> Eval<i128> {
    match (value, value.number()) {
        (_, Some(Number::Int(i))) => Ok(i),
        (_, Some(Number::Float(f))) => number::truncate(f).ok_or_else(|| "the float has no int value".into()),
        (Val::Str(text), _) => {
            digits(text).and_then(|t| t.parse().ok()).ok_or_else(|| format!("{} is not an int", value.repr()))
        }
        _ => Err(format!("int() of a {}", value.type_name())),
    }
}

fn to_float(value: &Val) -> Eval<f64> {
    match (value, value.number()) {
        (_, Some(n)) => Ok(n.as_f64()),
        (Val::Str(text), _) => {
            digits(text).and_then(|t| t.parse().ok()).ok_or_else(|| format!("{} is not a float", value.repr()))
        }
        _ => Err(format!("float() of a {}", value.type_name())),
    }
}

/// `text` without the spaces and underscores Python allows in numbers.
fn digits(text: &str) -> Option<String> {
    let text = text.trim();
    let valid = !text.starts_with('_') && !text.ends_with('_') && !text.contains("__");
    valid.then(|| text.replace('_', ""))
}

pub(super) fn to_set<'a>(value: &Val<'a>, fuel: &Fuel) -> Eval<SetVal<'a>> {
    let mut set = SetVal::default();
    for item in value.collect(fuel)? {
        set.insert(item)?;
    }
    Ok(set)
}

fn to_dict<'a>(value: &Val<'a>, fuel: &Fuel) -> Eval<Val<'a>> {
    let mut dict = DictVal::default();
    if let Some(entries) = value.entries() {
        fuel.spend(entries.len())?;
        for (key, value) in entries {
            dict.insert(key, value)?;
        }
    } else {
        for pair in value.collect(fuel)? {
            match <[Val; 2]>::try_from(pair.collect(fuel)?) {
                Ok([key, value]) => dict.insert(key, value)?,
                Err(_) => return Err("dict() needs pairs".into()),
            }
        }
    }
    Ok(Val::Dict(Rc::new(dict)))
}

fn extreme<'a>(
    first: Val<'a>,
    rest: impl Iterator<Item = Val<'a>>,
    default: Option<Val<'a>>,
    wanted: Ordering,
    fuel: &Fuel,
) -> Eval<Val<'a>> {
    let mut items: Vec<Val> = rest.collect();
    if items.is_empty() {
        items = first.collect(fuel)?;
    } else if default.is_some() {
        return Err("'default' needs a single list".into());
    } else {
        items.insert(0, first);
    }
    let mut items = items.into_iter();
    let Some(mut best) = items.next() else { return default.ok_or_else(|| "the list is empty".into()) };
    for item in items {
        if item.compare(&best, fuel)? == Some(wanted) {
            best = item;
        }
    }
    Ok(best)
}

fn range<'a>(first: &Val, second: Option<Val>, step: Option<Val>, fuel: &Fuel) -> Eval<Val<'a>> {
    let (start, stop) = match second {
        Some(stop) => (integer(first)?, integer(&stop)?),
        None => (0, integer(first)?),
    };
    let step = step.map_or(Ok(1), |s| integer(&s))?;
    if step == 0 {
        return Err("range() step must not be 0".into());
    }
    let mut items = Vec::new();
    let mut at = start;
    while if step > 0 { at < stop } else { at > stop } {
        fuel.spend(1)?;
        items.push(Val::Int(at));
        at = at.checked_add(step).ok_or("integer overflow")?;
    }
    Ok(Val::View(Rc::new(items)))
}

fn round<'a>(value: &Val, digits: Option<Val>) -> Eval<Val<'a>> {
    let digits = digits.map(|n| integer(&n)).transpose()?;
    match (value.number(), digits) {
        (Some(Number::Int(i)), None) => Ok(Val::Int(i)),
        (Some(Number::Int(i)), Some(n)) if n >= 0 => Ok(Val::Int(i)),
        (Some(Number::Float(f)), None) => {
            number::truncate(f.round_ties_even()).map(Val::Int).ok_or_else(|| "the float has no int value".into())
        }
        (Some(Number::Float(f)), Some(n)) if n >= 0 => {
            // Formatting rounds the exact binary value, as Python does. A float
            // has no digits beyond the 1074th.
            let places = usize::try_from(n).unwrap_or(usize::MAX).min(1100);
            format!("{f:.places$}").parse().map(Val::Float).map_err(|_| "round() failed".into())
        }
        (Some(_), Some(_)) => Err("round() to tens is not supported".into()),
        (None, _) => Err(format!("round() of a {}", value.type_name())),
    }
}

/// Merge sort, because comparing can fail.
fn sorted<'a>(items: Vec<Val<'a>>, reverse: bool, fuel: &Fuel) -> Eval<Vec<Val<'a>>> {
    if items.len() < 2 {
        return Ok(items);
    }
    let mut left = items;
    let right = left.split_off(left.len() / 2);
    let mut left = sorted(left, reverse, fuel)?.into_iter().peekable();
    let mut right = sorted(right, reverse, fuel)?.into_iter().peekable();
    let mut out = Vec::new();
    let moves_ahead = if reverse { Ordering::Greater } else { Ordering::Less };
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        let from_right = b.compare(a, fuel)? == Some(moves_ahead);
        out.extend(if from_right { right.next() } else { left.next() });
    }
    out.extend(left);
    out.extend(right);
    Ok(out)
}
