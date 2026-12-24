//! Route conditions: a state key, `!key`, or a Python expression that can only
//! compute with state.

mod arithmetic;
mod ast;
mod eval;
mod functions;
mod lexer;
mod methods;
mod parser;

use ast::{Expr, SyntaxError};

use crate::{truthy, Object};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("condition '{source_text}': {message}")]
pub struct ConditionError {
    pub source_text: String,
    pub message: String,
}

/// How a condition reads a name that is not in state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// The expression fails and falls back to a plain key lookup (routes).
    Fallback,
    /// The name reads as `None` (`on_finish`).
    AsNone,
}

#[derive(Debug, Clone)]
enum Kind {
    Key(String),
    NotKey(String),
    Expression(Expr),
}

/// A parsed route condition: a key, `!key`, or a Python expression.
///
/// `&&`, `||`, `===` and `!==` are accepted for `and`, `or`, `==` and `!=`.
#[derive(Debug, Clone)]
pub struct Condition {
    source: String,
    kind: Kind,
}

impl Condition {
    /// Syntax the evaluator does not support is an error here, on save.
    pub fn parse(source: &str) -> Result<Self, ConditionError> {
        let text = source.trim();
        let error = |SyntaxError { at, message }| ConditionError {
            source_text: source.to_owned(),
            message: format!("{message} (at character {})", at + 1),
        };
        if text.is_empty() {
            return Err(error(SyntaxError::new(0, "the condition is empty")));
        }
        let kind = if let Some(key) = text.strip_prefix('!').map(str::trim) {
            if !is_key(key) {
                return Err(error(SyntaxError::new(0, "'!' only negates a state key; use 'not (...)'")));
            }
            Kind::NotKey(key.to_owned())
        } else {
            match parser::parse(text) {
                Ok(expr) => Kind::Expression(expr),
                // A key may be a word Python reserves (`pass`, `class`).
                Err(_) if is_key(text) => Kind::Key(text.to_owned()),
                Err(syntax) => return Err(error(syntax)),
            }
        };
        Ok(Self { source: text.to_owned(), kind })
    }

    /// Whether the condition holds. An expression that fails, for example
    /// because it names a key that is not in state, reads as the state key
    /// spelled like the whole condition (`my-key`), which is usually absent.
    pub fn eval(&self, state: &Object, missing: Missing) -> bool {
        self.try_eval(state, missing).unwrap_or_else(|_| state.get(&self.source).is_some_and(truthy))
    }

    /// Like [`Condition::eval`], but tells why an expression failed.
    pub fn try_eval(&self, state: &Object, missing: Missing) -> Result<bool, ConditionError> {
        let holds = |key: &str| state.get(key).is_some_and(truthy);
        match &self.kind {
            Kind::Key(key) => Ok(holds(key)),
            Kind::NotKey(key) => Ok(!holds(key)),
            Kind::Expression(expr) => eval::truth(expr, state, missing)
                .map_err(|message| ConditionError { source_text: self.source.clone(), message }),
        }
    }

    /// Top-level state keys the condition may read.
    pub fn names(&self) -> Vec<String> {
        match &self.kind {
            Kind::Key(key) | Kind::NotKey(key) => vec![key.clone()],
            Kind::Expression(expr) => {
                let mut names = expr.free_names();
                if is_key(&self.source) && !matches!(expr, Expr::Name(_)) {
                    names.push(self.source.clone());
                }
                names
            }
        }
    }
}

impl std::fmt::Display for Condition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.source)
    }
}

/// Text that can only be a state key: a name, dashes allowed.
fn is_key(text: &str) -> bool {
    text.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}
