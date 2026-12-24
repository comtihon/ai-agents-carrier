//! The Python values a condition or template computes with.

use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::{Map, Value};

use crate::number;

/// Work an evaluation may still do. Every element looked at costs one unit, so
/// a condition cannot hang the server or exhaust its memory.
pub(crate) struct Fuel(Cell<usize>);

pub(crate) type Eval<T> = Result<T, String>;

/// Characters handled for one unit of [`Fuel`].
const CHARS_PER_UNIT: usize = 16;

impl Fuel {
    pub fn new(units: usize) -> Self {
        Self(Cell::new(units))
    }

    /// For code whose work is bounded by its input.
    pub fn unlimited() -> Self {
        Self::new(usize::MAX)
    }

    pub fn spend(&self, units: usize) -> Eval<()> {
        let left = self.0.get().checked_sub(units).ok_or("the condition does too much work")?;
        self.0.set(left);
        Ok(())
    }

    pub fn spend_text(&self, bytes: usize) -> Eval<()> {
        self.spend(bytes / CHARS_PER_UNIT + 1)
    }
}

/// `Array` and `Object` borrow run state; `List` and `Dict` were computed.
#[derive(Debug, Clone)]
pub(crate) enum Val<'a> {
    None,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(Cow<'a, str>),
    Array(&'a [Value]),
    Object(&'a Map<String, Value>),
    List(Rc<Vec<Val<'a>>>),
    Tuple(Rc<Vec<Val<'a>>>),
    Set(Rc<SetVal<'a>>),
    Dict(Rc<DictVal<'a>>),
    /// `range` and the views of a dict: sized, but not a list.
    View(Rc<Vec<Val<'a>>>),
    /// A generator, `zip`, `enumerate` or `reversed`: only good for iterating.
    Iter(Rc<Vec<Val<'a>>>),
}

/// What a hashable value is looked up by; `1`, `1.0` and `True` are one key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    None,
    Int(i128),
    Float(u64),
    Str(String),
    Tuple(Vec<Key>),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SetVal<'a> {
    pub items: Vec<Val<'a>>,
    keys: HashSet<Key>,
}

impl<'a> SetVal<'a> {
    pub fn insert(&mut self, value: Val<'a>) -> Eval<()> {
        if self.keys.insert(value.key()?) {
            self.items.push(value);
        }
        Ok(())
    }

    pub fn contains(&self, value: &Val) -> Eval<bool> {
        Ok(self.keys.contains(&value.key()?))
    }

    pub fn is_subset(&self, other: &SetVal<'_>) -> bool {
        self.keys.is_subset(&other.keys)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DictVal<'a> {
    pub entries: Vec<(Val<'a>, Val<'a>)>,
    index: HashMap<Key, usize>,
}

impl<'a> DictVal<'a> {
    pub fn insert(&mut self, key: Val<'a>, value: Val<'a>) -> Eval<()> {
        match self.index.get(&key.key()?) {
            Some(&at) => self.entries[at].1 = value,
            None => {
                self.index.insert(key.key()?, self.entries.len());
                self.entries.push((key, value));
            }
        }
        Ok(())
    }

    fn get(&self, key: &Val) -> Eval<Option<Val<'a>>> {
        Ok(self.index.get(&key.key()?).map(|&at| self.entries[at].1.clone()))
    }
}

impl<'a> From<&'a Value> for Val<'a> {
    fn from(value: &'a Value) -> Self {
        match value {
            Value::Null => Self::None,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => match n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)) {
                Some(i) => Self::Int(i),
                None => Self::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            Value::String(s) => Self::Str(Cow::Borrowed(s)),
            Value::Array(items) => Self::Array(items),
            Value::Object(map) => Self::Object(map),
        }
    }
}

impl<'a> Val<'a> {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Str(Cow::Owned(text.into()))
    }

    pub fn list(items: Vec<Val<'a>>) -> Self {
        Self::List(Rc::new(items))
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::Array(_) | Self::List(_) => "list",
            Self::Object(_) | Self::Dict(_) => "dict",
            Self::Tuple(_) => "tuple",
            Self::Set(_) => "set",
            Self::View(_) => "view",
            Self::Iter(_) => "iterator",
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            Self::Float(f) => *f != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::Iter(_) => true,
            other => other.size().is_some_and(|n| n > 0),
        }
    }

    /// Elements of a container; bytes of a string.
    fn size(&self) -> Option<usize> {
        Some(match self {
            Self::Str(s) => s.len(),
            Self::Array(items) => items.len(),
            Self::Object(map) => map.len(),
            Self::List(items) | Self::Tuple(items) | Self::View(items) | Self::Iter(items) => items.len(),
            Self::Set(set) => set.items.len(),
            Self::Dict(dict) => dict.entries.len(),
            Self::None | Self::Bool(_) | Self::Int(_) | Self::Float(_) => return None,
        })
    }

    /// `len(self)`.
    pub fn len(&self, fuel: &Fuel) -> Eval<usize> {
        match self {
            Self::Str(s) => fuel.spend_text(s.len()).map(|()| s.chars().count()),
            Self::Iter(_) => Err("an iterator has no len()".into()),
            other => other.size().ok_or_else(|| format!("{} has no len()", other.type_name())),
        }
    }

    pub fn iter<'s>(&'s self) -> Eval<Box<dyn Iterator<Item = Val<'a>> + 's>> {
        Ok(match self {
            Self::Str(s) => Box::new(s.chars().map(Val::text)),
            Self::Array(items) => Box::new(items.iter().map(Val::from)),
            Self::Object(map) => Box::new(map.keys().map(|k| Val::Str(Cow::Borrowed(k)))),
            Self::List(items) | Self::Tuple(items) | Self::View(items) | Self::Iter(items) => {
                Box::new(items.iter().cloned())
            }
            Self::Set(set) => Box::new(set.items.iter().cloned()),
            Self::Dict(dict) => Box::new(dict.entries.iter().map(|(k, _)| k.clone())),
            other => return Err(format!("{} is not iterable", other.type_name())),
        })
    }

    /// Every element, paid for.
    pub fn collect(&self, fuel: &Fuel) -> Eval<Vec<Val<'a>>> {
        fuel.spend(self.size().unwrap_or(0))?;
        Ok(self.iter()?.collect())
    }

    /// The elements of a list or tuple, for indexing and concatenation.
    pub fn sequence(&self, fuel: &Fuel) -> Option<Eval<Vec<Val<'a>>>> {
        matches!(self, Self::Array(_) | Self::List(_) | Self::Tuple(_) | Self::View(_)).then(|| self.collect(fuel))
    }

    /// `(key, value)` pairs when this is a dict.
    pub fn entries(&self) -> Option<Vec<(Val<'a>, Val<'a>)>> {
        match self {
            Self::Object(map) => Some(map.iter().map(|(k, v)| (Val::Str(Cow::Borrowed(k)), Val::from(v))).collect()),
            Self::Dict(dict) => Some(dict.entries.clone()),
            _ => None,
        }
    }

    /// `self.get(key)` of a dict; the outer `None` means this is no dict.
    pub fn dict_get(&self, key: &Val) -> Option<Eval<Option<Val<'a>>>> {
        match self {
            Self::Object(map) => Some(Ok(match key {
                Val::Str(name) => map.get(name.as_ref()).map(Val::from),
                other => return Some(other.key().map(|_| None)),
            })),
            Self::Dict(dict) => Some(dict.get(key)),
            _ => None,
        }
    }

    /// `self[key]`.
    pub fn index(&self, key: &Val, fuel: &Fuel) -> Eval<Val<'a>> {
        if let Some(found) = self.dict_get(key) {
            return found?.ok_or_else(|| format!("key {} not found", key.repr()));
        }
        let at = match key {
            Val::Int(i) => *i,
            Val::Bool(b) => i128::from(*b),
            other => return Err(format!("{} cannot be indexed with {}", self.type_name(), other.type_name())),
        };
        let place = |len: usize| {
            let at = if at < 0 { at + len as i128 } else { at };
            usize::try_from(at).ok().filter(|at| *at < len).ok_or_else(|| "index out of range".to_owned())
        };
        match self {
            Self::Str(s) => {
                let at = place(self.len(fuel)?)?;
                s.chars().nth(at).map(Val::text).ok_or_else(|| "index out of range".to_owned())
            }
            Self::Array(items) => Ok(Val::from(&items[place(items.len())?])),
            Self::List(items) | Self::Tuple(items) | Self::View(items) => Ok(items[place(items.len())?].clone()),
            other => Err(format!("{} is not subscriptable", other.type_name())),
        }
    }

    pub fn key(&self) -> Eval<Key> {
        Ok(match self {
            Self::None => Key::None,
            Self::Bool(b) => Key::Int(i128::from(*b)),
            Self::Int(i) => Key::Int(*i),
            Self::Float(f) => match number::exact_int(*f) {
                Some(i) => Key::Int(i),
                None => Key::Float(f.to_bits()),
            },
            Self::Str(s) => Key::Str(s.to_string()),
            Self::Tuple(items) => Key::Tuple(items.iter().map(Val::key).collect::<Eval<_>>()?),
            other => return Err(format!("unhashable type: {}", other.type_name())),
        })
    }

    /// `self == other`.
    pub fn equals(&self, other: &Val, fuel: &Fuel) -> Eval<bool> {
        fuel.spend(1)?;
        if let (Some(a), Some(b)) = (self.number(), other.number()) {
            return Ok(a.compare(b) == Some(Ordering::Equal));
        }
        if self.size() != other.size() || self.type_name() != other.type_name() {
            return Ok(false);
        }
        Ok(match (self, other) {
            (Self::None, Val::None) => true,
            (Self::Str(a), Val::Str(b)) => fuel.spend_text(a.len()).map(|()| a == b)?,
            (Self::Set(a), Val::Set(b)) => a.is_subset(b),
            (Self::View(_) | Self::Iter(_), _) => false,
            _ => {
                if let Some(entries) = self.entries() {
                    for (key, value) in entries {
                        let Some(Some(theirs)) = other.dict_get(&key).transpose()? else { return Ok(false) };
                        if !value.equals(&theirs, fuel)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                for (a, b) in self.iter()?.zip(other.iter()?) {
                    if !a.equals(&b, fuel)? {
                        return Ok(false);
                    }
                }
                true
            }
        })
    }

    /// Order for `<` and sorting; `None` when a NaN is involved.
    pub fn compare(&self, other: &Val, fuel: &Fuel) -> Eval<Option<Ordering>> {
        fuel.spend(1)?;
        if let (Some(a), Some(b)) = (self.number(), other.number()) {
            return Ok(a.compare(b));
        }
        match (self, other) {
            (Self::Str(a), Val::Str(b)) => fuel.spend_text(a.len().min(b.len())).map(|()| Some(a.cmp(b))),
            (Self::Array(_) | Self::List(_), Val::Array(_) | Val::List(_)) | (Self::Tuple(_), Val::Tuple(_)) => {
                for (a, b) in self.iter()?.zip(other.iter()?) {
                    if !a.equals(&b, fuel)? {
                        return a.compare(&b, fuel);
                    }
                }
                Ok(Some(self.size().cmp(&other.size())))
            }
            _ => Err(format!("{} and {} have no order", self.type_name(), other.type_name())),
        }
    }

    /// `item in self`.
    pub fn contains(&self, item: &Val, fuel: &Fuel) -> Eval<bool> {
        if let Some(found) = self.dict_get(item) {
            return Ok(found?.is_some());
        }
        match (self, item) {
            (Self::Str(text), Val::Str(part)) => fuel.spend_text(text.len()).map(|()| text.contains(part.as_ref())),
            (Self::Str(_), other) => Err(format!("cannot look for {} in a str", other.type_name())),
            (Self::Set(set), item) => set.contains(item),
            _ => {
                for element in self.iter()? {
                    if element.equals(item, fuel)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    pub fn number(&self) -> Option<number::Number> {
        match self {
            Self::Bool(b) => Some(number::Number::Int(i128::from(*b))),
            Self::Int(i) => Some(number::Number::Int(*i)),
            Self::Float(f) => Some(number::Number::Float(*f)),
            _ => None,
        }
    }

    /// `str(self)`.
    pub fn to_text(&self) -> Cow<'_, str> {
        match self {
            Self::Str(s) => Cow::Borrowed(s.as_ref()),
            other => Cow::Owned(other.repr()),
        }
    }

    /// `repr(self)`.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_repr(&mut out);
        out
    }

    fn write_repr(&self, out: &mut String) {
        match self {
            Self::None => out.push_str("None"),
            Self::Bool(b) => out.push_str(if *b { "True" } else { "False" }),
            Self::Int(i) => out.push_str(&i.to_string()),
            Self::Float(f) => out.push_str(&number::float_repr(*f)),
            Self::Str(s) => write_str_repr(s, out),
            Self::Array(items) => write_items(items.iter().map(Val::from), "[", "]", out),
            Self::List(items) | Self::View(items) | Self::Iter(items) => {
                write_items(items.iter().cloned(), "[", "]", out);
            }
            Self::Tuple(items) => {
                write_items(items.iter().cloned(), "(", if items.len() == 1 { ",)" } else { ")" }, out);
            }
            Self::Set(set) if set.items.is_empty() => out.push_str("set()"),
            Self::Set(set) => write_items(set.items.iter().cloned(), "{", "}", out),
            Self::Object(_) | Self::Dict(_) => {
                out.push('{');
                for (i, (key, value)) in self.entries().unwrap_or_default().iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    key.write_repr(out);
                    out.push_str(": ");
                    value.write_repr(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_items<'a>(items: impl Iterator<Item = Val<'a>>, open: &str, close: &str, out: &mut String) {
    out.push_str(open);
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        item.write_repr(out);
    }
    out.push_str(close);
}

fn write_str_repr(text: &str, out: &mut String) {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => out.push_str(&escape(c)),
        }
    }
    out.push(quote);
}

/// `ascii(text)`: the repr with everything beyond ASCII escaped.
pub(crate) fn ascii(repr: &str) -> String {
    let mut out = String::new();
    for c in repr.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            out.push_str(&escape(c));
        }
    }
    out
}

fn escape(c: char) -> String {
    match u32::from(c) {
        code @ 0..=0xff => format!("\\x{code:02x}"),
        code @ 0x100..=0xffff => format!("\\u{code:04x}"),
        code => format!("\\U{code:08x}"),
    }
}

fn is_printable(c: char) -> bool {
    if c.is_ascii() {
        return !c.is_ascii_control();
    }
    // Invisible, but printable to Python: joiners, fillers and the variation
    // selectors in emoji.
    if matches!(u32::from(c), 0x34f | 0x115f | 0x1160 | 0x17b4 | 0x17b5 | 0x180b..=0x180d | 0x180f | 0x3164
        | 0xfe00..=0xfe0f | 0xffa0 | 0xe0100..=0xe01ef)
    {
        return true;
    }
    // This escapes exactly what Unicode calls not printable, and a combining
    // mark at the start of the text; hence the `a`.
    !format!("a{c}").escape_debug().any(|c| c == '\\')
}
