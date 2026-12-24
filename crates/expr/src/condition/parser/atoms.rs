//! Subscripts, calls, displays and comprehensions.

use super::{Parsed, Parser, KEYWORDS, MAX_CLAUSES, MAX_DEPTH};
use crate::condition::ast::{Clause, Collection, Expr, Output, SyntaxError, Targets, TypeName};
use crate::condition::functions::Function;
use crate::condition::lexer::Token;
use crate::condition::methods::Method;

/// A call argument: positional or `name=value`.
struct Argument {
    name: Option<String>,
    value: Expr,
    at: usize,
}

impl Parser {
    pub(super) fn postfix(&mut self) -> Parsed<Expr> {
        let mut value = self.atom()?;
        let mut chain = 0;
        loop {
            chain += 1;
            if chain + self.depth > MAX_DEPTH {
                return self.error("the expression is nested too deeply");
            }
            if self.accept("[") {
                value = self.subscript(value)?;
            } else if self.accept(".") {
                value = self.method(value)?;
            } else if self.is_symbol("(") {
                return self.error("only named functions can be called");
            } else {
                return Ok(value);
            }
        }
    }

    fn subscript(&mut self, value: Expr) -> Parsed<Expr> {
        let mut bounds = [None, None, None];
        let mut colons = 0;
        loop {
            if self.is_symbol("]") {
                break;
            }
            if self.accept(":") {
                colons += 1;
                if colons > 2 {
                    return self.error("a slice has at most three parts");
                }
                continue;
            }
            if bounds[colons].is_some() {
                return Err(self.unexpected());
            }
            bounds[colons] = Some(Box::new(self.expression()?));
        }
        if colons > 0 {
            self.expect("]")?;
            return Ok(Expr::Slice(Box::new(value), bounds));
        }
        let [index, ..] = bounds;
        let Some(index) = index else { return self.error("the subscript is empty") };
        self.expect("]")?;
        Ok(Expr::Index(Box::new(value), index))
    }

    fn method(&mut self, target: Expr) -> Parsed<Expr> {
        let at = self.at();
        let Token::Name(name) = self.peek().clone() else { return Err(self.unexpected()) };
        self.advance();
        if !self.is_symbol("(") {
            return Err(SyntaxError::new(
                at,
                format!("attributes cannot be read; write ['{name}'] instead of .{name}"),
            ));
        }
        let Some(method) = Method::parse(&name) else {
            return Err(SyntaxError::new(at, format!("method '{name}' is not supported")));
        };
        let mut args = Vec::new();
        for argument in self.arguments()? {
            if let Some(keyword) = argument.name {
                return Err(SyntaxError::new(argument.at, format!("{name}() takes no argument named '{keyword}'")));
            }
            args.push(argument.value);
        }
        check_count(at, &name, args.len(), method.arity())?;
        Ok(Expr::Method { target: Box::new(target), method, args })
    }

    fn arguments(&mut self) -> Parsed<Vec<Argument>> {
        self.expect("(")?;
        let mut arguments = Vec::<Argument>::new();
        while !self.is_symbol(")") {
            let at = self.at();
            let name = match (self.peek(), self.peek_second()) {
                (Token::Name(name), Token::Symbol("=")) => Some(name.clone()),
                _ => None,
            };
            if name.is_some() {
                self.advance();
                self.advance();
            } else if arguments.iter().any(|a| a.name.is_some()) {
                return self.error("positional argument after a named one");
            }
            let mut value = self.expression()?;
            if self.is_word("for") {
                let clauses = self.clauses()?;
                if name.is_some() || !arguments.is_empty() || !self.is_symbol(")") {
                    return Err(SyntaxError::new(at, "put the generator expression in parentheses"));
                }
                value = Expr::Comprehension(Box::new(Output::Generator(value)), clauses);
            }
            arguments.push(Argument { name, value, at });
            if !self.accept(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(arguments)
    }

    fn call(&mut self, name: &str, at: usize) -> Parsed<Expr> {
        if name == "isinstance" {
            return self.is_instance();
        }
        let Some(function) = Function::parse(name) else {
            return Err(SyntaxError::new(at, format!("function '{name}' is not supported")));
        };
        let mut args = Vec::new();
        let mut option = None;
        for argument in self.arguments()? {
            match argument.name {
                None => args.push(argument.value),
                Some(keyword) if function.option() == Some(keyword.as_str()) && option.is_none() => {
                    option = Some(Box::new(argument.value));
                }
                Some(keyword) => {
                    let message = format!("{name}() does not support the argument '{keyword}'");
                    return Err(SyntaxError::new(argument.at, message));
                }
            }
        }
        check_count(at, name, args.len(), function.arity())?;
        Ok(Expr::Call { function, args, option })
    }

    /// `isinstance(value, type)` or `isinstance(value, (type, ...))`
    fn is_instance(&mut self) -> Parsed<Expr> {
        self.expect("(")?;
        let value = self.expression()?;
        self.expect(",")?;
        let grouped = self.accept("(");
        let mut types = Vec::new();
        loop {
            let found = match self.peek() {
                Token::Name(name) => TypeName::parse(name),
                _ => None,
            };
            let Some(found) = found else {
                return self.error("expected str, int, float, bool, list, dict, tuple or set");
            };
            types.push(found);
            self.advance();
            if !grouped || !self.accept(",") || self.is_symbol(")") {
                break;
            }
        }
        if grouped {
            self.expect(")")?;
        }
        self.accept(",");
        self.expect(")")?;
        Ok(Expr::IsInstance(Box::new(value), types))
    }

    fn atom(&mut self) -> Parsed<Expr> {
        let at = self.at();
        let token = self.peek().clone();
        let expr = match token {
            Token::Int(i) => Expr::Int(i),
            Token::Float(f) => Expr::Float(f),
            Token::Str(mut text) => {
                // Adjacent literals are one string.
                while let Token::Str(more) = self.peek_second() {
                    text.push_str(more);
                    self.advance();
                }
                Expr::Str(text)
            }
            Token::Symbol("(") => return self.parenthesized(),
            Token::Symbol("[") => return self.list(),
            Token::Symbol("{") => return self.braces(),
            Token::Name(name) => match name.as_str() {
                "None" => Expr::None,
                "True" => Expr::Bool(true),
                "False" => Expr::Bool(false),
                word if KEYWORDS.contains(&word) => return Err(self.unexpected()),
                _ => {
                    self.advance();
                    return if self.is_symbol("(") { self.call(&name, at) } else { Ok(Expr::Name(name)) };
                }
            },
            _ => return Err(self.unexpected()),
        };
        self.advance();
        Ok(expr)
    }

    fn parenthesized(&mut self) -> Parsed<Expr> {
        self.advance();
        if self.accept(")") {
            return Ok(Expr::Display(Collection::Tuple, Vec::new()));
        }
        let first = self.expression()?;
        let expr = if self.is_word("for") {
            Expr::Comprehension(Box::new(Output::Generator(first)), self.clauses()?)
        } else if self.is_symbol(",") {
            self.tuple_after(first, &Token::Symbol(")"))?
        } else {
            first
        };
        self.expect(")")?;
        Ok(expr)
    }

    /// The rest of a tuple, up to but without `close`.
    pub(super) fn tuple_after(&mut self, first: Expr, close: &Token) -> Parsed<Expr> {
        let mut items = vec![first];
        while self.accept(",") && self.peek() != close {
            items.push(self.expression()?);
        }
        Ok(Expr::Display(Collection::Tuple, items))
    }

    fn list(&mut self) -> Parsed<Expr> {
        self.advance();
        if self.accept("]") {
            return Ok(Expr::Display(Collection::List, Vec::new()));
        }
        let first = self.expression()?;
        self.items_after(first, "]", Collection::List, Output::List)
    }

    /// The rest of a list or set, whose first element is known.
    fn items_after(
        &mut self,
        first: Expr,
        close: &str,
        collection: Collection,
        output: fn(Expr) -> Output,
    ) -> Parsed<Expr> {
        let expr = if self.is_word("for") {
            Expr::Comprehension(Box::new(output(first)), self.clauses()?)
        } else {
            let mut items = vec![first];
            while self.accept(",") && !self.is_symbol(close) {
                items.push(self.expression()?);
            }
            Expr::Display(collection, items)
        };
        self.expect(close)?;
        Ok(expr)
    }

    /// A dict or a set.
    fn braces(&mut self) -> Parsed<Expr> {
        self.advance();
        if self.accept("}") {
            return Ok(Expr::Dict(Vec::new()));
        }
        let first = self.expression()?;
        if !self.accept(":") {
            return self.items_after(first, "}", Collection::Set, Output::Set);
        }
        let value = self.expression()?;
        let expr = if self.is_word("for") {
            Expr::Comprehension(Box::new(Output::Dict(first, value)), self.clauses()?)
        } else {
            let mut entries = vec![(first, value)];
            while self.accept(",") && !self.is_symbol("}") {
                let key = self.expression()?;
                self.expect(":")?;
                entries.push((key, self.expression()?));
            }
            Expr::Dict(entries)
        };
        self.expect("}")?;
        Ok(expr)
    }

    fn clauses(&mut self) -> Parsed<Vec<Clause>> {
        let mut clauses = Vec::new();
        while self.accept_word("for") {
            if clauses.len() == MAX_CLAUSES {
                return self.error("too many 'for' clauses");
            }
            let targets = self.targets()?;
            if !self.accept_word("in") {
                return self.error("expected 'in'");
            }
            // Not `expression`: an `if` after the items starts a filter.
            let items = self.nested(Self::or)?;
            let mut tests = Vec::new();
            while self.accept_word("if") {
                tests.push(self.nested(Self::or)?);
            }
            clauses.push(Clause { targets, items, tests });
        }
        Ok(clauses)
    }

    fn targets(&mut self) -> Parsed<Targets> {
        let grouped = self.accept("(");
        let mut names = Vec::new();
        let mut unpack = false;
        loop {
            match self.peek() {
                Token::Name(name) if !KEYWORDS.contains(&name.as_str()) => names.push(name.clone()),
                _ => return self.error("expected a variable name"),
            }
            self.advance();
            if !self.accept(",") {
                break;
            }
            unpack = true;
            if self.is_word("in") || self.is_symbol(")") {
                break;
            }
        }
        if grouped {
            self.expect(")")?;
        }
        Ok(if unpack { Targets::Unpack(names) } else { Targets::One(names.remove(0)) })
    }
}

fn check_count(at: usize, name: &str, count: usize, (min, max): (usize, usize)) -> Parsed<()> {
    if (min..=max).contains(&count) {
        return Ok(());
    }
    Err(SyntaxError::new(at, format!("{name}() does not take {count} argument{}", if count == 1 { "" } else { "s" })))
}
