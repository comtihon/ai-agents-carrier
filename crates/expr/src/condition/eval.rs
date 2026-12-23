use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::ControlFlow;
use std::rc::Rc;

use super::ast::{Clause, Collection, CompareOp, Expr, Output, Targets, TypeName, UnaryOp};
use super::functions::{integer, Function};
use super::{arithmetic, Missing};
use crate::number::Number;
use crate::value::{DictVal, Eval, Fuel, SetVal, Val};
use crate::Object;

/// Steps one evaluation may take: well under a second.
const MAX_WORK: usize = 3_000_000;

pub(super) fn truth(expr: &Expr, state: &Object, missing: Missing) -> Eval<bool> {
    let mut scope = Scope { state, missing, bound: Vec::new(), fuel: Fuel::new(MAX_WORK) };
    scope.eval(expr).map(|value| value.truthy())
}

struct Scope<'a> {
    state: &'a Object,
    missing: Missing,
    /// Variables of the comprehensions being evaluated, innermost last.
    bound: Vec<(&'a str, Val<'a>)>,
    fuel: Fuel,
}

/// Takes the elements a comprehension yields; may end it early.
type Sink<'s, 'a> = &'s mut dyn FnMut(&mut Scope<'a>) -> Eval<ControlFlow<()>>;

impl<'a> Scope<'a> {
    fn eval(&mut self, expr: &'a Expr) -> Eval<Val<'a>> {
        self.fuel.spend(1)?;
        Ok(match expr {
            Expr::None => Val::None,
            Expr::Bool(b) => Val::Bool(*b),
            Expr::Int(i) => Val::Int(*i),
            Expr::Float(f) => Val::Float(*f),
            Expr::Str(s) => Val::Str(Cow::Borrowed(s)),
            Expr::Name(name) => self.name(name)?,
            Expr::Display(kind, items) => {
                let items = self.eval_all(items)?;
                match kind {
                    Collection::List => Val::list(items),
                    Collection::Tuple => Val::Tuple(Rc::new(items)),
                    Collection::Set => {
                        let mut set = SetVal::default();
                        items.into_iter().try_for_each(|item| set.insert(item))?;
                        Val::Set(Rc::new(set))
                    }
                }
            }
            Expr::Dict(entries) => {
                let mut dict = DictVal::default();
                for (key, value) in entries {
                    dict.insert(self.eval(key)?, self.eval(value)?)?;
                }
                Val::Dict(Rc::new(dict))
            }
            Expr::Comprehension(output, clauses) => self.comprehension(output, clauses)?,
            Expr::Unary(op, value) => unary(*op, &self.eval(value)?)?,
            Expr::Binary(op, a, b) => {
                let (a, b) = (self.eval(a)?, self.eval(b)?);
                arithmetic::apply(*op, &a, &b, &self.fuel)?
            }
            Expr::And(items) => self.first_where(items, |v| !v.truthy())?,
            Expr::Or(items) => self.first_where(items, |v| v.truthy())?,
            Expr::Compare(first, rest) => {
                let mut left = self.eval(first)?;
                for (op, right) in rest {
                    let right = self.eval(right)?;
                    if !self.compare(*op, &left, &right)? {
                        return Ok(Val::Bool(false));
                    }
                    left = right;
                }
                Val::Bool(true)
            }
            Expr::IfElse { test, then, otherwise } => {
                let chosen = if self.eval(test)?.truthy() { then } else { otherwise };
                self.eval(chosen)?
            }
            Expr::Index(value, index) => {
                let (value, index) = (self.eval(value)?, self.eval(index)?);
                value.index(&index, &self.fuel)?
            }
            Expr::Slice(value, bounds) => self.slice(value, bounds)?,
            Expr::Call { function, args, option } => {
                if let (Function::Any | Function::All, [Expr::Comprehension(output, clauses)]) = (function, &args[..]) {
                    if let Output::Generator(item) = output.as_ref() {
                        return self.any_or_all(*function == Function::Any, item, clauses);
                    }
                }
                let args = self.eval_all(args)?;
                let option = option.as_ref().map(|o| self.eval(o)).transpose()?;
                function.call(args, option, &self.fuel)?
            }
            Expr::IsInstance(value, types) => {
                let value = self.eval(value)?;
                Val::Bool(types.iter().any(|t| is_instance(&value, *t)))
            }
            Expr::Method { target, method, args } => {
                let target = self.eval(target)?;
                let args = self.eval_all(args)?;
                method.call(&target, &args, &self.fuel)?
            }
        })
    }

    fn eval_all(&mut self, items: &'a [Expr]) -> Eval<Vec<Val<'a>>> {
        items.iter().map(|e| self.eval(e)).collect()
    }

    fn name(&self, name: &str) -> Eval<Val<'a>> {
        if let Some((_, value)) = self.bound.iter().rev().find(|(bound, _)| *bound == name) {
            return Ok(value.clone());
        }
        match (self.state.get(name), self.missing) {
            (Some(value), _) => Ok(Val::from(value)),
            (None, Missing::AsNone) => Ok(Val::None),
            (None, Missing::Fallback) => Err(format!("'{name}' is not in state")),
        }
    }

    /// `and` / `or` yield the operand that decides, not a bool.
    fn first_where(&mut self, items: &'a [Expr], decides: fn(&Val) -> bool) -> Eval<Val<'a>> {
        let mut last = Val::None;
        for item in items {
            last = self.eval(item)?;
            if decides(&last) {
                break;
            }
        }
        Ok(last)
    }

    fn compare(&self, op: CompareOp, a: &Val, b: &Val) -> Eval<bool> {
        let fuel = &self.fuel;
        Ok(match op {
            CompareOp::Eq => a.equals(b, fuel)?,
            CompareOp::Ne => !a.equals(b, fuel)?,
            CompareOp::In => b.contains(a, fuel)?,
            CompareOp::NotIn => !b.contains(a, fuel)?,
            CompareOp::Is => same(a, b),
            CompareOp::IsNot => !same(a, b),
            CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge => {
                if let (Val::Set(a), Val::Set(b)) = (a, b) {
                    fuel.spend(a.items.len() + b.items.len())?;
                    let (small, large) = if matches!(op, CompareOp::Lt | CompareOp::Le) { (a, b) } else { (b, a) };
                    let proper = matches!(op, CompareOp::Lt | CompareOp::Gt);
                    return Ok(small.is_subset(large) && !(proper && large.is_subset(small)));
                }
                let order = a.compare(b, fuel)?;
                match op {
                    CompareOp::Lt => order == Some(Ordering::Less),
                    CompareOp::Le => order.is_some_and(Ordering::is_le),
                    CompareOp::Gt => order == Some(Ordering::Greater),
                    _ => order.is_some_and(Ordering::is_ge),
                }
            }
        })
    }

    fn slice(&mut self, value: &'a Expr, bounds: &'a [Option<Box<Expr>>; 3]) -> Eval<Val<'a>> {
        let value = self.eval(value)?;
        let mut limits = [None; 3];
        for (limit, bound) in limits.iter_mut().zip(bounds) {
            if let Some(bound) = bound {
                *limit = match self.eval(bound)? {
                    Val::None => None,
                    other => Some(integer(&other)?),
                };
            }
        }
        if let Val::Str(text) = &value {
            self.fuel.spend_text(text.len())?;
            let chars: Vec<char> = text.chars().collect();
            return Ok(Val::text(slice_places(chars.len(), limits)?.map(|i| chars[i]).collect::<String>()));
        }
        let items = value.sequence(&self.fuel).ok_or_else(|| format!("{} cannot be sliced", value.type_name()))??;
        let items = slice_places(items.len(), limits)?.map(|i| items[i].clone()).collect();
        Ok(if matches!(value, Val::Tuple(_)) { Val::Tuple(Rc::new(items)) } else { Val::list(items) })
    }

    // ── comprehensions ──────────────────────────────────────────────────

    fn comprehension(&mut self, output: &'a Output, clauses: &'a [Clause]) -> Eval<Val<'a>> {
        let mut list = Vec::new();
        let mut set = SetVal::default();
        let mut dict = DictVal::default();
        let _ = self.each(clauses, &mut |scope| {
            match output {
                Output::List(item) | Output::Generator(item) => list.push(scope.eval(item)?),
                Output::Set(item) => set.insert(scope.eval(item)?)?,
                Output::Dict(key, value) => dict.insert(scope.eval(key)?, scope.eval(value)?)?,
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(match output {
            Output::List(_) => Val::list(list),
            Output::Generator(_) => Val::Iter(Rc::new(list)),
            Output::Set(_) => Val::Set(Rc::new(set)),
            Output::Dict(..) => Val::Dict(Rc::new(dict)),
        })
    }

    /// `any(...)` / `all(...)` of a generator stop at the element that decides,
    /// so a later element cannot fail the condition.
    fn any_or_all(&mut self, any: bool, item: &'a Expr, clauses: &'a [Clause]) -> Eval<Val<'a>> {
        let ended = self.each(clauses, &mut |scope| {
            let decides = scope.eval(item)?.truthy() == any;
            Ok(if decides { ControlFlow::Break(()) } else { ControlFlow::Continue(()) })
        })?;
        Ok(Val::Bool(ended.is_break() == any))
    }

    /// Call `sink` with the variables of `clauses` bound to every combination.
    fn each(&mut self, clauses: &'a [Clause], sink: Sink<'_, 'a>) -> Eval<ControlFlow<()>> {
        let Some((clause, inner)) = clauses.split_first() else { return sink(self) };
        let items = self.eval(&clause.items)?;
        for item in items.iter()? {
            self.fuel.spend(1)?;
            let outer = self.bound.len();
            self.bind(&clause.targets, item)?;
            let mut passes = true;
            for test in &clause.tests {
                passes = passes && self.eval(test)?.truthy();
            }
            let flow = if passes { self.each(inner, sink)? } else { ControlFlow::Continue(()) };
            self.bound.truncate(outer);
            if flow.is_break() {
                return Ok(flow);
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn bind(&mut self, targets: &'a Targets, item: Val<'a>) -> Eval<()> {
        match targets {
            Targets::One(name) => self.bound.push((name, item)),
            Targets::Unpack(names) => {
                let values = item.collect(&self.fuel)?;
                if values.len() != names.len() {
                    return Err(format!("cannot unpack {} values into {} names", values.len(), names.len()));
                }
                self.bound.extend(names.iter().map(String::as_str).zip(values));
            }
        }
        Ok(())
    }
}

fn unary<'a>(op: UnaryOp, value: &Val<'a>) -> Eval<Val<'a>> {
    Ok(match (op, value.number()) {
        (UnaryOp::Not, _) => Val::Bool(!value.truthy()),
        (UnaryOp::Pos, Some(Number::Int(i))) => Val::Int(i),
        (UnaryOp::Pos, Some(Number::Float(f))) => Val::Float(f),
        (UnaryOp::Neg, Some(Number::Int(i))) => Val::Int(i.checked_neg().ok_or("integer overflow")?),
        (UnaryOp::Neg, Some(Number::Float(f))) => Val::Float(-f),
        (_, None) => return Err(format!("{} has no sign", value.type_name())),
    })
}

/// `is`: scalars of one type are the same object when they are equal.
fn same(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::None, Val::None) => true,
        (Val::Bool(a), Val::Bool(b)) => a == b,
        (Val::Int(a), Val::Int(b)) => a == b,
        (Val::Float(a), Val::Float(b)) => a == b,
        (Val::Str(a), Val::Str(b)) => a == b,
        _ => false,
    }
}

fn is_instance(value: &Val, wanted: TypeName) -> bool {
    match wanted {
        TypeName::Str => matches!(value, Val::Str(_)),
        TypeName::Int => matches!(value, Val::Int(_) | Val::Bool(_)),
        TypeName::Float => matches!(value, Val::Float(_)),
        TypeName::Bool => matches!(value, Val::Bool(_)),
        TypeName::List => matches!(value, Val::Array(_) | Val::List(_)),
        TypeName::Dict => matches!(value, Val::Object(_) | Val::Dict(_)),
        TypeName::Tuple => matches!(value, Val::Tuple(_)),
        TypeName::Set => matches!(value, Val::Set(_)),
    }
}

/// The places `[from:to:step]` picks out of `len` elements.
fn slice_places(len: usize, [from, to, step]: [Option<i128>; 3]) -> Eval<impl Iterator<Item = usize>> {
    let len = len as i128;
    let step = step.unwrap_or(1);
    if step == 0 {
        return Err("the slice step must not be 0".into());
    }
    let (low, high) = if step > 0 { (0, len) } else { (-1, len - 1) };
    let place = |bound: Option<i128>, default: i128| match bound {
        None => default,
        Some(i) if i < 0 => i.saturating_add(len).clamp(low, high),
        Some(i) => i.clamp(low, high),
    };
    let (start, stop) =
        if step > 0 { (place(from, low), place(to, high)) } else { (place(from, high), place(to, low)) };
    let mut at = Some(start);
    Ok(std::iter::from_fn(move || {
        let current = at.filter(|at| if step > 0 { *at < stop } else { *at > stop })?;
        at = current.checked_add(step);
        usize::try_from(current).ok()
    }))
}
