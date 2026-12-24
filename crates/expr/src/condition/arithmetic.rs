//! The operators `+ - * / // % ** & | ^`.

use std::rc::Rc;

use super::ast::BinaryOp;
use super::functions::integer;
use crate::number::Number;
use crate::value::{Eval, Fuel, SetVal, Val};

pub(super) fn add<'a>(a: &Val<'a>, b: &Val<'a>, fuel: &Fuel) -> Eval<Val<'a>> {
    apply(BinaryOp::Add, a, b, fuel)
}

pub(super) fn apply<'a>(op: BinaryOp, a: &Val<'a>, b: &Val<'a>, fuel: &Fuel) -> Eval<Val<'a>> {
    let unsupported = || format!("cannot compute {op:?} of {} and {}", a.type_name(), b.type_name());
    if let (Some(x), Some(y)) = (a.number(), b.number()) {
        return match (x, y, op) {
            (Number::Int(x), Number::Int(y), _) => {
                let result = ints(op, x, y)?;
                let both_bool = matches!((a, b), (Val::Bool(_), Val::Bool(_)));
                Ok(match result {
                    Val::Int(i) if both_bool && is_bitwise(op) => Val::Bool(i != 0),
                    other => other,
                })
            }
            (_, _, op) if is_bitwise(op) => Err(unsupported()),
            _ => floats(op, x.as_f64(), y.as_f64()).map(Val::Float),
        };
    }
    match (a, b, op) {
        (Val::Str(x), Val::Str(y), BinaryOp::Add) => {
            fuel.spend_text(x.len() + y.len())?;
            Ok(Val::text(format!("{x}{y}")))
        }
        (items, n, BinaryOp::Mul) if is_sequence(items) && !is_sequence(n) => repeat(items, integer(n)?, fuel),
        (n, items, BinaryOp::Mul) if is_sequence(items) && !is_sequence(n) => repeat(items, integer(n)?, fuel),
        (Val::Set(x), Val::Set(y), _) => sets(op, x, y, fuel).ok_or_else(unsupported)?,
        (x, y, BinaryOp::Add) if x.type_name() == y.type_name() && !matches!(x, Val::View(_)) => {
            let (Some(x_items), Some(y_items)) = (x.sequence(fuel), y.sequence(fuel)) else {
                return Err(unsupported());
            };
            let mut items = x_items?;
            items.extend(y_items?);
            Ok(if matches!(x, Val::Tuple(_)) { Val::Tuple(Rc::new(items)) } else { Val::list(items) })
        }
        _ => Err(unsupported()),
    }
}

fn is_sequence(value: &Val) -> bool {
    matches!(value, Val::Str(_) | Val::Array(_) | Val::List(_) | Val::Tuple(_))
}

/// `sequence * times`
fn repeat<'a>(sequence: &Val<'a>, times: i128, fuel: &Fuel) -> Eval<Val<'a>> {
    let times = usize::try_from(times.max(0)).map_err(|_| "the result gets too long")?;
    if let Val::Str(text) = sequence {
        fuel.spend_text(text.len().saturating_mul(times))?;
        return Ok(Val::text(text.repeat(times)));
    }
    let once = sequence.collect(fuel)?;
    fuel.spend(once.len().saturating_mul(times))?;
    let all = std::iter::repeat_n(once, times).flatten().collect();
    Ok(if matches!(sequence, Val::Tuple(_)) { Val::Tuple(Rc::new(all)) } else { Val::list(all) })
}

fn is_bitwise(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor)
}

fn ints<'a>(op: BinaryOp, a: i128, b: i128) -> Eval<Val<'a>> {
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Sub => a.checked_sub(b),
        BinaryOp::Mul => a.checked_mul(b),
        BinaryOp::Div => return floats(op, a as f64, b as f64).map(Val::Float),
        BinaryOp::FloorDiv | BinaryOp::Mod if b == 0 => return Err("division by zero".into()),
        // Rounds down, and the remainder has the sign of the divisor.
        BinaryOp::FloorDiv => {
            let inexact = a.checked_rem(b).is_some_and(|r| r != 0 && (r < 0) != (b < 0));
            a.checked_div(b).map(|q| q - i128::from(inexact))
        }
        BinaryOp::Mod => a.checked_rem(b).map(|r| if r != 0 && (r < 0) != (b < 0) { r + b } else { r }),
        BinaryOp::Pow if b < 0 => return floats(op, a as f64, b as f64).map(Val::Float),
        BinaryOp::Pow => match a {
            0 | 1 => Some(if b == 0 { 1 } else { a }),
            -1 => Some(if b % 2 == 0 { 1 } else { -1 }),
            _ => u32::try_from(b).ok().and_then(|b| a.checked_pow(b)),
        },
        BinaryOp::BitAnd => Some(a & b),
        BinaryOp::BitOr => Some(a | b),
        BinaryOp::BitXor => Some(a ^ b),
    };
    result.map(Val::Int).ok_or_else(|| "integer overflow".into())
}

fn floats(op: BinaryOp, a: f64, b: f64) -> Eval<f64> {
    if b == 0.0 && matches!(op, BinaryOp::Div | BinaryOp::FloorDiv | BinaryOp::Mod) {
        return Err("division by zero".into());
    }
    Ok(match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
        BinaryOp::FloorDiv => ((a - modulo(a, b)) / b).round_ties_even(),
        BinaryOp::Mod => modulo(a, b),
        BinaryOp::Pow => {
            let result = a.powf(b);
            if (a == 0.0 && b < 0.0) || (result.is_nan() && !a.is_nan() && !b.is_nan()) {
                return Err("the power is not a real number".into());
            }
            if result.is_infinite() && a.is_finite() && b.is_finite() {
                return Err("the result is too large".into());
            }
            result
        }
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => return Err("floats have no bits".into()),
    })
}

fn modulo(a: f64, b: f64) -> f64 {
    let rest = a % b;
    if rest == 0.0 {
        0.0_f64.copysign(b)
    } else if (rest < 0.0) != (b < 0.0) {
        rest + b
    } else {
        rest
    }
}

/// `None` when sets do not have the operator.
fn sets<'a>(op: BinaryOp, a: &SetVal<'a>, b: &SetVal<'a>, fuel: &Fuel) -> Option<Eval<Val<'a>>> {
    let (in_both, only_a, only_b) = match op {
        BinaryOp::BitAnd => (true, false, false),
        BinaryOp::BitOr => (true, true, true),
        BinaryOp::Sub => (false, true, false),
        BinaryOp::BitXor => (false, true, true),
        _ => return None,
    };
    let build = || {
        fuel.spend(a.items.len() + b.items.len())?;
        let mut out = SetVal::default();
        for item in &a.items {
            if if b.contains(item)? { in_both } else { only_a } {
                out.insert(item.clone())?;
            }
        }
        for item in b.items.iter().filter(|_| only_b) {
            if !a.contains(item)? {
                out.insert(item.clone())?;
            }
        }
        Ok(Val::Set(Rc::new(out)))
    };
    Some(build())
}
