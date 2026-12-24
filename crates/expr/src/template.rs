//! `{key}` templates: `str.format` that can only read data.
//!
//! A field looks up keys of an object (`{a.b}` and `{a[b]}` are the same) and
//! indexes a list or string. Anything else, a name starting with `_` included,
//! renders empty. A malformed template (unbalanced braces) is returned as is.

use std::borrow::Cow;

use carrier_core::model::DataRef;
use serde_json::Value;

use crate::format_spec::{self, BadSpec};
use crate::value::{ascii, Fuel, Val};
use crate::Object;

/// Format specs may contain fields, whose specs may contain fields, and there
/// it ends.
const MAX_NESTING: u32 = 2;

/// Renders templates. `{env.NAME}` reads only the values given to [`new`]
/// (a state key called `env` is never visible).
///
/// [`new`]: Renderer::new
#[derive(Debug, Clone)]
pub struct Renderer {
    env: Value,
    strict_spec: bool,
}

/// The template is malformed and stays as it is.
struct Malformed;

impl From<BadSpec> for Malformed {
    fn from(_: BadSpec) -> Self {
        Self
    }
}

/// What a field refers to.
enum Field<'a> {
    Missing,
    Data(Val<'a>),
    /// A data source result: shown as one line, its counts readable.
    Stream(Box<DataRef>),
}

impl Default for Renderer {
    /// Templates see no environment.
    fn default() -> Self {
        Self::new([])
    }
}

impl Renderer {
    /// `env` is what an operator allows templates to see. The caller must leave
    /// out secrets; names starting with `_` are never readable.
    pub fn new(env: impl IntoIterator<Item = (String, String)>) -> Self {
        let env = env.into_iter().map(|(name, value)| (name, Value::String(value))).collect();
        Self { env: Value::Object(env), strict_spec: false }
    }

    /// Leave the whole template alone when a *missing* field has an invalid
    /// format spec. A JSON document used as a template,
    /// `{"channel": "{c}"}`, survives a rendering pass that way.
    #[must_use]
    pub fn strict_spec(mut self) -> Self {
        self.strict_spec = true;
        self
    }

    /// See [`crate::render`].
    pub fn render(&self, template: &str, state: &Object) -> String {
        if !template.contains(['{', '}']) {
            return template.to_owned();
        }
        let chars: Vec<char> = template.chars().collect();
        let mut pass = Pass { renderer: self, state, numbering: Numbering::Unknown };
        pass.expand(&chars, MAX_NESTING).unwrap_or_else(|Malformed| template.to_owned())
    }

    /// See [`crate::render_value`].
    pub fn render_value(&self, value: &Value, state: &Object) -> Value {
        match value {
            Value::String(template) => match whole_object(template, state) {
                Some(object) => object.clone(),
                None => Value::String(self.render(template, state)),
            },
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), self.render_value(v, state))).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| self.render_value(v, state)).collect()),
            other => other.clone(),
        }
    }
}

/// `{}` and `{0}` name positional arguments. There are none, but mixing the
/// two styles is an error.
#[derive(Clone, Copy, PartialEq)]
enum Numbering {
    Unknown,
    Automatic,
    Manual,
}

/// One rendering of one template.
struct Pass<'a> {
    renderer: &'a Renderer,
    state: &'a Object,
    numbering: Numbering,
}

impl<'a> Pass<'a> {
    fn expand(&mut self, template: &[char], nesting: u32) -> Result<String, Malformed> {
        let mut out = String::new();
        let mut at = 0;
        while let Some(&c) = template.get(at) {
            at += 1;
            if c != '{' && c != '}' {
                out.push(c);
            } else if template.get(at) == Some(&c) {
                out.push(c);
                at += 1;
            } else if c == '}' {
                return Err(Malformed);
            } else {
                let replacement = Replacement::parse(template, &mut at)?;
                self.replace(&replacement, nesting, &mut out)?;
            }
        }
        Ok(out)
    }

    fn replace(&mut self, field: &Replacement, nesting: u32, out: &mut String) -> Result<(), Malformed> {
        let name: String = field.name.iter().collect();
        self.check_numbering(&name)?;
        let found = self.find(&name)?;
        let spec = self.expand(field.spec, nesting.checked_sub(1).ok_or(Malformed)?)?;
        let value = match found {
            Field::Missing => {
                if self.renderer.strict_spec {
                    out.push_str(&format_spec::format(&Val::text(""), &spec)?);
                }
                return Ok(());
            }
            Field::Data(value) => value,
            Field::Stream(stream) => match field.conversion {
                None => {
                    out.push_str(&stream.summary());
                    return Ok(());
                }
                Some(_) => Val::text(stream.summary()),
            },
        };
        let value = match field.conversion {
            None => value,
            Some('s') => Val::text(value.to_text()),
            Some('r') => Val::text(value.repr()),
            Some('a') => Val::text(ascii(&value.repr())),
            Some(_) => return Err(Malformed),
        };
        let text = format_spec::format(&value, &spec).unwrap_or_else(|BadSpec| value.to_text().into_owned());
        out.push_str(&text);
        Ok(())
    }

    fn check_numbering(&mut self, name: &str) -> Result<(), Malformed> {
        let style = match name {
            "" => Numbering::Automatic,
            name if name.chars().all(|c| c.is_ascii_digit()) => Numbering::Manual,
            _ => return Ok(()),
        };
        if self.numbering != Numbering::Unknown && self.numbering != style {
            return Err(Malformed);
        }
        self.numbering = style;
        Ok(())
    }

    fn find(&self, name: &str) -> Result<Field<'a>, Malformed> {
        let split = name.find(['.', '[']).unwrap_or(name.len());
        let (first, mut rest) = name.split_at(split);
        if first.starts_with("__") {
            return Ok(Field::Missing);
        }
        let positional = integer(first)?.is_some();
        let top = match first {
            _ if positional => None,
            "env" => Some(&self.renderer.env),
            _ => self.state.get(first),
        };
        let mut found = match top {
            None => Field::Missing,
            Some(value) => match DataRef::of(value) {
                Some(stream) => Field::Stream(Box::new(stream)),
                None => Field::Data(Val::from(value)),
            },
        };
        while let Some(step) = Step::next(&mut rest)? {
            found = match found {
                Field::Missing => break,
                Field::Data(value) => step.into_data(&value)?,
                Field::Stream(stream) => step.into_stream(&stream),
            };
        }
        Ok(found)
    }
}

/// The parts of `{name!conversion:spec}`.
struct Replacement<'t> {
    name: &'t [char],
    conversion: Option<char>,
    spec: &'t [char],
}

impl<'t> Replacement<'t> {
    /// Parse after the opening brace, leaving `at` after the closing one.
    fn parse(template: &'t [char], at: &mut usize) -> Result<Self, Malformed> {
        let start = *at;
        let mut next = || {
            let c = template.get(*at).copied();
            *at += usize::from(c.is_some());
            c.ok_or(Malformed)
        };
        let mut length = 0;
        let mut in_brackets = false;
        let end = loop {
            match next()? {
                ']' => in_brackets = false,
                _ if in_brackets => {}
                '[' => in_brackets = true,
                '{' => return Err(Malformed),
                c @ ('}' | ':' | '!') => break c,
                _ => {}
            }
            length += 1;
        };
        let name = &template[start..start + length];
        let mut field = Self { name, conversion: None, spec: &[] };
        if end == '}' {
            return Ok(field);
        }
        if end == '!' {
            field.conversion = Some(next()?);
            match next()? {
                '}' => return Ok(field),
                ':' => {}
                _ => return Err(Malformed),
            }
        }
        let mut open = 1;
        let mut length = 0;
        loop {
            match next()? {
                '{' => open += 1,
                '}' => open -= 1,
                _ => {}
            }
            if open == 0 {
                break;
            }
            length += 1;
        }
        let end = *at - 1;
        field.spec = &template[end - length..end];
        Ok(field)
    }
}

/// One `.name` or `[key]` of a field name.
enum Step<'n> {
    Name(&'n str),
    Index(usize),
}

/// A field-name part made of digits is an index. One too long to be a number
/// makes the template malformed.
fn integer(text: &str) -> Result<Option<usize>, Malformed> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    text.parse().ok().filter(|n| *n <= isize::MAX as usize).map(Some).ok_or(Malformed)
}

impl<'n> Step<'n> {
    fn next(rest: &mut &'n str) -> Result<Option<Self>, Malformed> {
        let step = if let Some(after) = rest.strip_prefix('.') {
            let (name, tail) = after.split_at(after.find(['.', '[']).unwrap_or(after.len()));
            *rest = tail;
            (name, None)
        } else if let Some(after) = rest.strip_prefix('[') {
            let (name, tail) = after.split_once(']').ok_or(Malformed)?;
            *rest = tail;
            (name, integer(name)?)
        } else if rest.is_empty() {
            return Ok(None);
        } else {
            return Err(Malformed);
        };
        match step {
            ("", _) => Err(Malformed),
            (_, Some(index)) => Ok(Some(Self::Index(index))),
            (name, None) => Ok(Some(Self::Name(name))),
        }
    }

    fn key(&self) -> Cow<'n, str> {
        match self {
            Self::Name(name) => Cow::Borrowed(name),
            Self::Index(index) => Cow::Owned(index.to_string()),
        }
    }

    fn into_data<'a>(self, value: &Val<'a>) -> Result<Field<'a>, Malformed> {
        if matches!(&self, Self::Name(name) if name.starts_with('_')) {
            return Ok(Field::Missing);
        }
        Ok(match value {
            Val::Object(map) => map.get(self.key().as_ref()).map_or(Field::Missing, |v| Field::Data(Val::from(v))),
            Val::Array(_) | Val::Str(_) => {
                let index = match self {
                    Self::Index(index) => index as i128,
                    Self::Name(name) => {
                        let digits = name.trim_start_matches('-');
                        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                            return Ok(Field::Missing);
                        }
                        name.parse().map_err(|_| Malformed)?
                    }
                };
                value.index(&Val::Int(index), &Fuel::unlimited()).map_or(Field::Missing, Field::Data)
            }
            _ => Field::Missing,
        })
    }

    /// The counts and names of a stream, never its records.
    fn into_stream<'a>(self, stream: &DataRef) -> Field<'a> {
        let number = |n: u64| Val::Int(i128::from(n));
        Field::Data(match self.key().as_ref() {
            "id" => Val::text(stream.id.as_str()),
            "version" => number(u64::from(stream.version)),
            "shape" => Val::text(match stream.shape {
                carrier_core::model::DataShape::List => "list",
                carrier_core::model::DataShape::Value => "value",
            }),
            "items" => number(stream.items),
            "bytes" => number(stream.bytes),
            "truncated" => Val::Bool(stream.truncated),
            "source_id" => Val::text(stream.source_id.as_str()),
            "operation" => Val::text(stream.operation.as_str()),
            _ => return Field::Missing,
        })
    }
}

/// The list or object `template` names when it is exactly one placeholder.
/// Scalars render as text, and a data source result is never inlined.
fn whole_object<'a>(template: &str, state: &'a Object) -> Option<&'a Value> {
    let name = template.strip_suffix('\n').unwrap_or(template).strip_prefix('{')?.strip_suffix('}')?;
    let (first, mut rest) = name.split_at(name.find(['.', '[']).unwrap_or(name.len()));
    if !is_identifier(first) || first == "env" {
        return None;
    }
    let mut current = state.get(first)?;
    while !rest.is_empty() {
        let dotted = rest.starts_with('.');
        // Keep the text as written: `[01]` is the key "01" of an object.
        let before = rest;
        Step::next(&mut rest).ok()??;
        let part = &before[1..before.len() - rest.len() - usize::from(!dotted)];
        if part.starts_with('_') || (dotted && !is_identifier(part)) {
            return None;
        }
        current = child(current, part)?;
    }
    let is_object = matches!(current, Value::Array(_) | Value::Object(_));
    (is_object && DataRef::of(current).is_none()).then_some(current)
}

fn is_identifier(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `value[part]`: a key of an object, a possibly negative index of a list.
fn child<'a>(value: &'a Value, part: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(part),
        Value::Array(items) => {
            let index: i64 = part.parse().ok().filter(|_| !part.starts_with('+'))?;
            let index = if index < 0 { index + items.len() as i64 } else { index };
            items.get(usize::try_from(index).ok()?)
        }
        _ => None,
    }
}

/// See [`crate::lookup`].
pub(crate) fn walk<'a>(state: &'a Object, path: &str) -> Option<&'a Value> {
    let path = path.trim();
    let path = match path.strip_prefix("state.") {
        Some(rest) if !state.contains_key("state") => rest,
        _ => path,
    };
    let mut parts = path.split(['.', '[', ']']).map(str::trim).filter(|part| !part.is_empty());
    let first = state.get(parts.next()?)?;
    parts.try_fold(first, child).filter(|found| !found.is_null())
}
