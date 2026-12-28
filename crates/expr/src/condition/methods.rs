//! The methods a condition may call on strings, lists, dicts and sets.

use std::rc::Rc;

use super::functions::{integer, to_set};
use crate::value::{Eval, Fuel, Val};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    Capitalize,
    Casefold,
    Count,
    EndsWith,
    Find,
    Get,
    Index,
    Intersection,
    IsAlnum,
    IsAlpha,
    IsDigit,
    IsDisjoint,
    IsLower,
    IsSpace,
    IsSubset,
    IsSuperset,
    IsUpper,
    Items,
    Join,
    Keys,
    Lower,
    Lstrip,
    RemovePrefix,
    RemoveSuffix,
    Replace,
    Rstrip,
    Split,
    SplitLines,
    StartsWith,
    Strip,
    Title,
    Union,
    Upper,
    Values,
}

impl Method {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "capitalize" => Self::Capitalize,
            "casefold" => Self::Casefold,
            "count" => Self::Count,
            "endswith" => Self::EndsWith,
            "find" => Self::Find,
            "get" => Self::Get,
            "index" => Self::Index,
            "intersection" => Self::Intersection,
            "isalnum" => Self::IsAlnum,
            "isalpha" => Self::IsAlpha,
            "isdigit" => Self::IsDigit,
            "isdisjoint" => Self::IsDisjoint,
            "islower" => Self::IsLower,
            "isspace" => Self::IsSpace,
            "issubset" => Self::IsSubset,
            "issuperset" => Self::IsSuperset,
            "isupper" => Self::IsUpper,
            "items" => Self::Items,
            "join" => Self::Join,
            "keys" => Self::Keys,
            "lower" => Self::Lower,
            "lstrip" => Self::Lstrip,
            "removeprefix" => Self::RemovePrefix,
            "removesuffix" => Self::RemoveSuffix,
            "replace" => Self::Replace,
            "rstrip" => Self::Rstrip,
            "split" => Self::Split,
            "splitlines" => Self::SplitLines,
            "startswith" => Self::StartsWith,
            "strip" => Self::Strip,
            "title" => Self::Title,
            "union" => Self::Union,
            "upper" => Self::Upper,
            "values" => Self::Values,
            _ => return None,
        })
    }

    /// Fewest and most arguments.
    pub fn arity(self) -> (usize, usize) {
        match self {
            Self::Count
            | Self::EndsWith
            | Self::Find
            | Self::Index
            | Self::Intersection
            | Self::IsDisjoint
            | Self::IsSubset
            | Self::IsSuperset
            | Self::Join
            | Self::RemovePrefix
            | Self::RemoveSuffix
            | Self::StartsWith
            | Self::Union => (1, 1),
            Self::Get => (1, 2),
            Self::Lstrip | Self::Rstrip | Self::Strip => (0, 1),
            Self::Replace => (2, 3),
            Self::Split => (0, 2),
            _ => (0, 0),
        }
    }

    pub fn call<'a>(self, target: &Val<'a>, args: &[Val<'a>], fuel: &Fuel) -> Eval<Val<'a>> {
        let found = match target {
            Val::Str(text) => {
                fuel.spend_text(text.len())?;
                self.on_text(text, args, fuel)?
            }
            Val::Object(_) | Val::Dict(_) => self.on_dict(target, args, fuel)?,
            Val::Array(_) | Val::List(_) | Val::Tuple(_) => self.on_list(target, args, fuel)?,
            Val::Set(_) => self.on_set(target, args, fuel)?,
            _ => None,
        };
        found.ok_or_else(|| format!("{} has no method {self:?}", target.type_name()))
    }

    fn on_dict<'a>(self, dict: &Val<'a>, args: &[Val<'a>], fuel: &Fuel) -> Eval<Option<Val<'a>>> {
        if self == Self::Get {
            let found = args.first().and_then(|key| dict.dict_get(key)).transpose()?.flatten();
            return Ok(Some(found.or_else(|| args.get(1).cloned()).unwrap_or(Val::None)));
        }
        if !matches!(self, Self::Keys | Self::Values | Self::Items) {
            return Ok(None);
        }
        let entries = dict.entries().unwrap_or_default();
        fuel.spend(entries.len())?;
        let entries = entries.into_iter();
        Ok(Some(Val::View(Rc::new(match self {
            Self::Keys => entries.map(|(k, _)| k).collect(),
            Self::Values => entries.map(|(_, v)| v).collect(),
            _ => entries.map(|(k, v)| Val::Tuple(Rc::new(vec![k, v]))).collect(),
        }))))
    }

    fn on_list<'a>(self, list: &Val<'a>, args: &[Val<'a>], fuel: &Fuel) -> Eval<Option<Val<'a>>> {
        let (Self::Count | Self::Index, Some(wanted)) = (self, args.first()) else { return Ok(None) };
        let mut count = 0;
        for (i, item) in list.iter()?.enumerate() {
            if item.equals(wanted, fuel)? {
                if self == Self::Index {
                    return Ok(Some(Val::Int(i as i128)));
                }
                count += 1;
            }
        }
        if self == Self::Index {
            Err(format!("{} is not in the list", wanted.repr()))
        } else {
            Ok(Some(Val::Int(count)))
        }
    }

    fn on_set<'a>(self, set: &Val<'a>, args: &[Val<'a>], fuel: &Fuel) -> Eval<Option<Val<'a>>> {
        use super::arithmetic::apply;
        use super::ast::BinaryOp;
        let (Val::Set(mine), Some(other)) = (set, args.first()) else { return Ok(None) };
        let theirs = Rc::new(to_set(other, fuel)?);
        Ok(Some(match self {
            Self::Union => apply(BinaryOp::BitOr, set, &Val::Set(theirs), fuel)?,
            Self::Intersection => apply(BinaryOp::BitAnd, set, &Val::Set(theirs), fuel)?,
            Self::IsDisjoint => Val::Bool(!apply(BinaryOp::BitAnd, set, &Val::Set(theirs), fuel)?.truthy()),
            Self::IsSubset => Val::Bool(mine.is_subset(&theirs)),
            Self::IsSuperset => Val::Bool(theirs.is_subset(mine)),
            _ => return Ok(None),
        }))
    }

    fn on_text<'a>(self, text: &str, args: &[Val<'a>], fuel: &Fuel) -> Eval<Option<Val<'a>>> {
        let arg = |i: usize| match args.get(i) {
            Some(Val::Str(s)) => Ok(s.as_ref()),
            Some(other) => Err(format!("expected a str, got a {}", other.type_name())),
            None => Err("an argument is missing".to_owned()),
        };
        let char_index = |found: Option<usize>| found.map(|at| Val::Int(text[..at].chars().count() as i128));
        Ok(Some(match self {
            Self::Lower => Val::text(text.to_lowercase()),
            // Full case folding differs for a handful of letters only.
            Self::Casefold => Val::text(text.to_lowercase().replace('ß', "ss").replace('ς', "σ")),
            Self::Upper => Val::text(text.to_uppercase()),
            Self::Title => Val::text(title(text)),
            Self::Capitalize => {
                let mut chars = text.chars();
                let first = chars.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
                Val::text(first + &chars.as_str().to_lowercase())
            }
            Self::Strip | Self::Lstrip | Self::Rstrip => {
                let set = match args.first() {
                    None | Some(Val::None) => None,
                    Some(_) => Some(arg(0)?),
                };
                let strips = |c: char| set.map_or_else(|| is_space(c), |set| set.contains(c));
                Val::text(match self {
                    Self::Strip => text.trim_matches(strips),
                    Self::Lstrip => text.trim_start_matches(strips),
                    _ => text.trim_end_matches(strips),
                })
            }
            Self::StartsWith | Self::EndsWith => {
                let options = match args.first() {
                    Some(Val::Tuple(options)) => options.as_slice(),
                    _ => args,
                };
                fuel.spend(options.len())?;
                let mut found = false;
                for option in options {
                    let Val::Str(option) = option else { return Err("expected a str or a tuple of str".into()) };
                    let option = option.as_ref();
                    found |= if self == Self::StartsWith { text.starts_with(option) } else { text.ends_with(option) };
                }
                Val::Bool(found)
            }
            Self::RemovePrefix => Val::text(text.strip_prefix(arg(0)?).unwrap_or(text)),
            Self::RemoveSuffix => Val::text(text.strip_suffix(arg(0)?).unwrap_or(text)),
            Self::Count => Val::Int(text.matches(arg(0)?).count() as i128),
            Self::Find => char_index(text.find(arg(0)?)).unwrap_or(Val::Int(-1)),
            Self::Index => char_index(text.find(arg(0)?)).ok_or("the text was not found")?,
            Self::Replace => {
                let (from, to) = (arg(0)?, arg(1)?);
                let limit = args.get(2).map(integer).transpose()?.and_then(|n| usize::try_from(n).ok());
                let count = text.matches(from).take(limit.unwrap_or(usize::MAX)).count();
                fuel.spend_text(count.saturating_mul(to.len()))?;
                Val::text(text.replacen(from, to, count))
            }
            Self::Split => split(text, args, fuel)?,
            Self::SplitLines => {
                let lines: Vec<_> = text.replace("\r\n", "\n").replace('\r', "\n").lines().map(Val::text).collect();
                fuel.spend(lines.len())?;
                Val::list(lines)
            }
            Self::Join => {
                let parts = args.first().map(|a| a.collect(fuel)).transpose()?.unwrap_or_default();
                let mut out = String::new();
                for (i, part) in parts.iter().enumerate() {
                    let Val::Str(part) = part else { return Err("join() needs strings".into()) };
                    let glue = if i > 0 { text } else { "" };
                    fuel.spend_text(glue.len() + part.len())?;
                    out.push_str(glue);
                    out.push_str(part);
                }
                Val::text(out)
            }
            Self::IsAlnum => Val::Bool(!text.is_empty() && text.chars().all(char::is_alphanumeric)),
            Self::IsAlpha => Val::Bool(!text.is_empty() && text.chars().all(char::is_alphabetic)),
            Self::IsDigit => Val::Bool(!text.is_empty() && text.chars().all(|c| c.is_ascii_digit())),
            Self::IsSpace => Val::Bool(!text.is_empty() && text.chars().all(is_space)),
            Self::IsLower => Val::Bool(text.contains(char::is_lowercase) && !text.contains(char::is_uppercase)),
            Self::IsUpper => Val::Bool(text.contains(char::is_uppercase) && !text.contains(char::is_lowercase)),
            _ => return Ok(None),
        }))
    }
}

/// Python counts the separator control characters as white space.
fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

fn title(text: &str) -> String {
    let mut out = String::new();
    let mut in_word = false;
    for c in text.chars() {
        if in_word {
            out.extend(c.to_lowercase());
        } else {
            out.extend(c.to_uppercase());
        }
        in_word = c.is_alphabetic();
    }
    out
}

fn split<'a>(text: &str, args: &[Val<'a>], fuel: &Fuel) -> Eval<Val<'a>> {
    let limit = args.get(1).map(integer).transpose()?.and_then(|n| usize::try_from(n).ok()).unwrap_or(usize::MAX);
    let parts: Vec<Val> = match args.first() {
        None | Some(Val::None) => {
            let mut parts = Vec::new();
            let mut rest = text.trim_start_matches(is_space);
            while !rest.is_empty() {
                let end = if parts.len() < limit { rest.find(is_space) } else { None };
                let (word, tail) = rest.split_at(end.unwrap_or(rest.len()));
                parts.push(Val::text(word));
                rest = tail.trim_start_matches(is_space);
            }
            parts
        }
        Some(Val::Str(separator)) if separator.is_empty() => return Err("the separator is empty".into()),
        Some(Val::Str(separator)) => text.splitn(limit.saturating_add(1), separator.as_ref()).map(Val::text).collect(),
        Some(other) => return Err(format!("cannot split by a {}", other.type_name())),
    };
    fuel.spend(parts.len())?;
    Ok(Val::list(parts))
}
