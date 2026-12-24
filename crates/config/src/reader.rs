//! Reads typed values out of variables and collects every problem.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::ops::RangeInclusive;
use std::str::FromStr;
use std::time::Duration;

use carrier_core::Value;
use serde::de::DeserializeOwned;

use crate::env::Vars;
use crate::Secret;

pub(crate) struct Reader<'a> {
    vars: &'a Vars,
    /// Names are matched case-insensitively when there is no exact match.
    folded: BTreeMap<String, &'a str>,
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

/// serde's message without the values it quotes: they may be secrets.
fn explain(error: &serde_json::Error) -> String {
    let text = error.to_string();
    match (text.find("string \""), text.rfind('"')) {
        (Some(start), Some(end)) if end > start + 8 => format!("{}string{}", &text[..start], &text[end + 1..]),
        _ => text,
    }
}

fn drop_nulls(value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.retain(|_, field| !field.is_null());
        fields.values_mut().for_each(drop_nulls);
    }
}

impl<'a> Reader<'a> {
    pub fn new(vars: &'a Vars) -> Self {
        let folded = vars.iter().map(|(k, v)| (k.to_uppercase(), v.as_str())).collect();
        Self { vars, folded, problems: Vec::new(), warnings: Vec::new() }
    }

    pub fn vars(&self) -> &'a Vars {
        self.vars
    }

    fn raw(&self, name: &str) -> Option<&'a str> {
        self.vars.get(name).map(String::as_str).or_else(|| self.folded.get(name).copied())
    }

    fn problem(&mut self, name: &str, why: impl Display) {
        self.problems.push(format!("{name}: {why}"));
    }

    /// A set but blank value is `None`: that is how a deployment turns a
    /// defaulted option off.
    pub fn optional(&mut self, name: &str) -> Option<String> {
        self.raw(name).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned)
    }

    pub fn optional_or(&mut self, name: &str, default: &str) -> Option<String> {
        if self.raw(name).is_none() {
            Some(default.to_owned())
        } else {
            self.optional(name)
        }
    }

    /// Kept as given, so an empty value stays empty.
    pub fn text(&mut self, name: &str, default: &str) -> String {
        self.raw(name).map_or(default, str::trim).to_owned()
    }

    pub fn secret(&mut self, name: &str) -> Option<Secret> {
        self.optional(name).map(Secret::new)
    }

    pub fn secret_or(&mut self, name: &str, default: &str) -> Secret {
        self.secret(name).unwrap_or_else(|| Secret::new(default))
    }

    pub fn flag(&mut self, name: &str, default: bool) -> bool {
        self.optional_flag(name).unwrap_or(default)
    }

    pub fn optional_flag(&mut self, name: &str) -> Option<bool> {
        let text = self.optional(name)?;
        match text.to_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
            "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
            _ => {
                self.problem(name, format!("'{text}' is not a boolean (use true or false)"));
                None
            }
        }
    }

    /// A number within `range`.
    pub fn number<T: FromStr + PartialOrd + Display>(&mut self, name: &str, default: T, range: RangeInclusive<T>) -> T {
        let Some(text) = self.optional(name) else { return default };
        // "10.0" is a whole number too.
        let whole = text.strip_suffix(".0").unwrap_or(&text);
        match whole.parse::<T>().or_else(|_| text.parse::<T>()) {
            Ok(value) if range.contains(&value) => value,
            Ok(value) => {
                self.problem(name, format!("{value} is out of range ({} to {})", range.start(), range.end()));
                default
            }
            Err(_) => {
                self.problem(name, format!("'{text}' is not a valid number"));
                default
            }
        }
    }

    /// A duration in (fractional) seconds, at least `min`.
    pub fn seconds(&mut self, name: &str, default: f64, min: f64) -> Duration {
        // Ten years: long enough for any setting, short enough for date arithmetic.
        Duration::from_secs_f64(self.number(name, default, min..=315_360_000.0))
    }

    /// A JSON array of strings or a comma-separated list; blanks are dropped.
    pub fn list(&mut self, name: &str, default: &[&str]) -> Vec<String> {
        let Some(text) = self.optional(name) else {
            return default.iter().map(|s| (*s).to_owned()).collect();
        };
        let items = if text.starts_with('[') {
            match serde_json::from_str::<Vec<Value>>(&text) {
                Ok(items) => items.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).collect(),
                Err(e) => {
                    self.problem(name, format!("not a JSON array: {}", explain(&e)));
                    Vec::new()
                }
            }
        } else {
            text.split(',').map(str::to_owned).collect()
        };
        items.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_owned).collect()
    }

    /// `None` when unset, unlike an empty list.
    pub fn optional_list(&mut self, name: &str) -> Option<Vec<String>> {
        self.optional(name).map(|_| self.list(name, &[]))
    }

    /// A JSON document; the default when unset. `expected` describes its shape.
    pub fn json<T: DeserializeOwned + Default>(&mut self, name: &str, expected: &str) -> T {
        let Some(text) = self.optional(name) else { return T::default() };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            self.problem(name, format!("must be {expected}: {}", explain(&e)));
            T::default()
        })
    }

    /// A JSON object whose entries stand alone: one that cannot be used is
    /// left out with a warning, so that it does not stop the deployment.
    /// `null` in an entry counts as unset.
    pub fn json_entries<T: DeserializeOwned>(&mut self, name: &str, expected: &str) -> BTreeMap<String, T> {
        let mut entries = BTreeMap::new();
        for (key, mut entry) in self.json::<BTreeMap<String, Value>>(name, expected) {
            drop_nulls(&mut entry);
            match serde_json::from_value(entry) {
                Ok(entry) => drop(entries.insert(key, entry)),
                Err(e) => {
                    self.warnings.push(format!("{name}: the entry '{key}' is unusable and ignored: {}", explain(&e)));
                }
            }
        }
        entries
    }

    /// One of a closed set of names.
    pub fn choice<T: DeserializeOwned + Default>(&mut self, name: &str, allowed: &str) -> T {
        let Some(text) = self.optional(name) else { return T::default() };
        serde_json::from_value(Value::String(text.to_lowercase())).unwrap_or_else(|_| {
            self.problem(name, format!("'{text}' is not one of {allowed}"));
            T::default()
        })
    }
}

/// Declares a settings group: each field with the variable it is read from, so
/// the two cannot drift apart.
macro_rules! settings {
    ($(#[$meta:meta])* $name:ident { $( $(#[$fmeta:meta])* $field:ident: $ty:ty = $read:ident($($arg:expr),*) ),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone)]
        pub struct $name { $( $(#[$fmeta])* pub $field: $ty, )* }

        impl $name {
            pub(crate) fn read(r: &mut $crate::reader::Reader<'_>) -> Self {
                Self { $( $field: r.$read($($arg),*), )* }
            }
        }
    };
}
pub(crate) use settings;

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(items: &[(&str, &str)]) -> Vars {
        items.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn reads_the_accepted_formats() {
        let vars = vars(&[
            ("YES", "On"),
            ("NO", "0"),
            ("INT", " 10.0 "),
            ("JSON_LIST", r#"["a", " b ", "", 3]"#),
            ("CSV", "a, b,,"),
            ("EMPTY_LIST", "[]"),
            ("BLANK", " "),
            ("lower_case", "x"),
            ("SECS", "1.5"),
        ]);
        let mut r = Reader::new(&vars);
        assert!(r.flag("YES", false) && !r.flag("NO", true) && r.flag("BLANK", true));
        assert_eq!(r.number("INT", 1_u32, 0..=100), 10);
        assert_eq!(r.list("JSON_LIST", &[]), ["a", "b", "3"]);
        assert_eq!(r.list("CSV", &[]), ["a", "b"]);
        assert!(r.list("EMPTY_LIST", &["default"]).is_empty());
        assert_eq!(r.list("BLANK", &["default"]), ["default"]);
        assert_eq!(r.optional("LOWER_CASE").as_deref(), Some("x"));
        assert_eq!(r.optional_or("BLANK", "default"), None);
        assert_eq!(r.optional_or("ABSENT", "default").as_deref(), Some("default"));
        assert_eq!(r.text("BLANK", "default"), "");
        assert_eq!(r.seconds("SECS", 9.0, 0.0), Duration::from_millis(1500));
        assert!(r.problems.is_empty(), "{:?}", r.problems);
    }

    #[test]
    fn collects_problems_without_quoting_secrets() {
        let vars = vars(&[
            ("FLAG", "maybe"),
            ("INT", "ten"),
            ("LOW", "0"),
            ("LIST", r#"["a""#),
            ("MAP", r#"{"KEY": "super-secret-value"}"#),
        ]);
        let mut r = Reader::new(&vars);
        r.flag("FLAG", false);
        r.number("INT", 1_u32, 0..=9);
        r.seconds("LOW", 1.0, f64::MIN_POSITIVE);
        r.list("LIST", &[]);
        r.json::<BTreeMap<String, u32>>("MAP", "an object");
        assert_eq!(r.problems.len(), 5, "{:?}", r.problems);
        assert!(!r.problems.join("\n").contains("super-secret-value"), "{:?}", r.problems);
    }
}
