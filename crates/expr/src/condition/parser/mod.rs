use super::ast::{BinaryOp, CompareOp, Expr, SyntaxError, UnaryOp};
use super::lexer::{tokenize, Spanned, Token};

/// How deep expressions may nest while parsing.
const MAX_DEPTH: usize = 60;

/// How deep the finished tree may be: chains like `a + b + c` nest it, too.
const MAX_TREE_DEPTH: usize = 100;

/// Most `for` clauses of one comprehension.
const MAX_CLAUSES: usize = 8;

/// Longest accepted source.
const MAX_LENGTH: usize = 10_000;

/// Words of Python that cannot be names.
const KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
    "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "nonlocal",
    "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
];

mod atoms;

type Parsed<T> = Result<T, SyntaxError>;

pub(super) fn parse(source: &str) -> Parsed<Expr> {
    if source.len() > MAX_LENGTH {
        return Err(SyntaxError::new(0, format!("longer than {MAX_LENGTH} characters")));
    }
    let mut parser = Parser { tokens: tokenize(source)?, next: 0, depth: 0 };
    let mut expr = parser.expression()?;
    if parser.is_symbol(",") {
        expr = parser.tuple_after(expr, &Token::End)?;
    }
    match parser.peek() {
        Token::End if expr.depth() > MAX_TREE_DEPTH => {
            Err(SyntaxError::new(0, "the expression is too long; split it up"))
        }
        Token::End => Ok(expr),
        _ => Err(parser.unexpected()),
    }
}

struct Parser {
    tokens: Vec<Spanned>,
    next: usize,
    depth: usize,
}

impl Parser {
    // The last token is `End` and is never passed.

    fn peek(&self) -> &Token {
        &self.tokens[self.next].token
    }

    fn peek_second(&self) -> &Token {
        &self.tokens[(self.next + 1).min(self.tokens.len() - 1)].token
    }

    fn at(&self) -> usize {
        self.tokens[self.next].at
    }

    fn advance(&mut self) {
        self.next = (self.next + 1).min(self.tokens.len() - 1);
    }

    fn is_symbol(&self, symbol: &str) -> bool {
        matches!(self.peek(), Token::Symbol(s) if *s == symbol)
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Token::Name(s) if s == word)
    }

    fn accept(&mut self, symbol: &str) -> bool {
        let found = self.is_symbol(symbol);
        if found {
            self.advance();
        }
        found
    }

    fn accept_word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, symbol: &str) -> Parsed<()> {
        if self.accept(symbol) {
            return Ok(());
        }
        Err(SyntaxError::new(self.at(), format!("expected '{symbol}'")))
    }

    fn error<T>(&self, message: impl Into<String>) -> Parsed<T> {
        Err(SyntaxError::new(self.at(), message))
    }

    fn unexpected(&self) -> SyntaxError {
        let message = match self.peek() {
            Token::End => "the expression is incomplete".to_owned(),
            Token::Name(word) if KEYWORDS.contains(&word.as_str()) => format!("'{word}' is not supported here"),
            Token::Name(word) => format!("unexpected '{word}'"),
            Token::Symbol("=") => "unexpected '='; compare with '=='".to_owned(),
            Token::Symbol(symbol) => format!("unexpected '{symbol}'"),
            Token::Compare(_) => "unexpected comparison".to_owned(),
            Token::Int(_) | Token::Float(_) => "unexpected number".to_owned(),
            Token::Str(_) => "unexpected string".to_owned(),
        };
        SyntaxError::new(self.at(), message)
    }

    /// Run `parse` one nesting level deeper.
    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        if self.depth >= MAX_DEPTH {
            return self.error("the expression is nested too deeply");
        }
        self.depth += 1;
        let result = parse(self);
        self.depth -= 1;
        result
    }

    // ── operators, loosest first ────────────────────────────────────────

    /// `then if test else otherwise`
    fn expression(&mut self) -> Parsed<Expr> {
        self.nested(|p| {
            let then = p.or()?;
            if !p.accept_word("if") {
                return Ok(then);
            }
            let test = p.or()?;
            if !p.accept_word("else") {
                return p.error("expected 'else'");
            }
            let otherwise = p.expression()?;
            Ok(Expr::IfElse { test: Box::new(test), then: Box::new(then), otherwise: Box::new(otherwise) })
        })
    }

    fn or(&mut self) -> Parsed<Expr> {
        let first = self.and()?;
        let mut all = vec![first];
        while self.accept_word("or") || self.accept("||") {
            all.push(self.and()?);
        }
        Ok(if all.len() == 1 { all.remove(0) } else { Expr::Or(all) })
    }

    fn and(&mut self) -> Parsed<Expr> {
        let first = self.not()?;
        let mut all = vec![first];
        while self.accept_word("and") || self.accept("&&") {
            all.push(self.not()?);
        }
        Ok(if all.len() == 1 { all.remove(0) } else { Expr::And(all) })
    }

    fn not(&mut self) -> Parsed<Expr> {
        if self.accept_word("not") {
            let value = self.nested(Self::not)?;
            return Ok(Expr::Unary(UnaryOp::Not, Box::new(value)));
        }
        let first = self.binary(0)?;
        let mut rest = Vec::new();
        while let Some(op) = self.comparison()? {
            rest.push((op, self.binary(0)?));
        }
        Ok(if rest.is_empty() { first } else { Expr::Compare(Box::new(first), rest) })
    }

    fn comparison(&mut self) -> Parsed<Option<CompareOp>> {
        let op = match self.peek() {
            Token::Compare(op) => *op,
            Token::Name(word) => match word.as_str() {
                "in" => CompareOp::In,
                "not" => {
                    self.advance();
                    if !self.is_word("in") {
                        return self.error("expected 'in' after 'not'");
                    }
                    CompareOp::NotIn
                }
                "is" => {
                    self.advance();
                    let negated = self.accept_word("not");
                    return Ok(Some(if negated { CompareOp::IsNot } else { CompareOp::Is }));
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        self.advance();
        Ok(Some(op))
    }

    fn binary_op(&self) -> Option<(BinaryOp, u8)> {
        let Token::Symbol(symbol) = self.peek() else { return None };
        Some(match *symbol {
            "|" => (BinaryOp::BitOr, 1),
            "^" => (BinaryOp::BitXor, 2),
            "&" => (BinaryOp::BitAnd, 3),
            "+" => (BinaryOp::Add, 4),
            "-" => (BinaryOp::Sub, 4),
            "*" => (BinaryOp::Mul, 5),
            "/" => (BinaryOp::Div, 5),
            "//" => (BinaryOp::FloorDiv, 5),
            "%" => (BinaryOp::Mod, 5),
            _ => return None,
        })
    }

    /// Left-associative operators binding at least as tightly as `level`.
    fn binary(&mut self, level: u8) -> Parsed<Expr> {
        let mut left = self.unary()?;
        let mut chain = 0;
        while let Some((op, binds)) = self.binary_op().filter(|(_, binds)| *binds >= level) {
            // Every link of a chain nests the tree one level deeper.
            chain += 1;
            if chain + self.depth > MAX_DEPTH {
                return self.error("the expression is too long; use sum() or split it up");
            }
            self.advance();
            let right = self.binary(binds + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Parsed<Expr> {
        let op = match self.peek() {
            Token::Symbol("-") => UnaryOp::Neg,
            Token::Symbol("+") => UnaryOp::Pos,
            _ => return self.power(),
        };
        self.advance();
        let value = self.nested(Self::unary)?;
        Ok(Expr::Unary(op, Box::new(value)))
    }

    fn power(&mut self) -> Parsed<Expr> {
        let base = self.postfix()?;
        if !self.accept("**") {
            return Ok(base);
        }
        let exponent = self.nested(Self::unary)?;
        Ok(Expr::Binary(BinaryOp::Pow, Box::new(base), Box::new(exponent)))
    }
}
