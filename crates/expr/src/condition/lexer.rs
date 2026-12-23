use super::ast::{CompareOp, SyntaxError};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Token {
    Name(String),
    Int(i128),
    Float(f64),
    Str(String),
    Compare(CompareOp),
    /// Any other operator or bracket.
    Symbol(&'static str),
    End,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Spanned {
    pub token: Token,
    /// Character offset in the source, from 0.
    pub at: usize,
}

/// Longest first, so that `===` is not read as `==` and `=`.
const COMPARISONS: [(&str, CompareOp); 8] = [
    ("===", CompareOp::Eq),
    ("!==", CompareOp::Ne),
    ("==", CompareOp::Eq),
    ("!=", CompareOp::Ne),
    ("<=", CompareOp::Le),
    (">=", CompareOp::Ge),
    ("<", CompareOp::Lt),
    (">", CompareOp::Gt),
];

const SYMBOLS: [&str; 22] =
    ["&&", "||", "**", "//", "+", "-", "*", "/", "%", "(", ")", "[", "]", "{", "}", ",", ":", ".", "&", "|", "^", "="];

pub(super) fn tokenize(source: &str) -> Result<Vec<Spanned>, SyntaxError> {
    let mut lexer = Lexer { chars: source.chars().collect(), at: 0 };
    let mut tokens = Vec::new();
    loop {
        while lexer.peek(0).is_some_and(char::is_whitespace) {
            lexer.at += 1;
        }
        let at = lexer.at;
        let token = lexer.token()?;
        let done = token == Token::End;
        tokens.push(Spanned { token, at });
        if done {
            return Ok(tokens);
        }
    }
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(i, c)| self.peek(i) == Some(c))
    }

    fn take_while(&mut self, test: impl Fn(char) -> bool) -> String {
        let text: String = self.chars[self.at..].iter().take_while(|c| test(**c)).collect();
        self.at += text.chars().count();
        text
    }

    fn token(&mut self) -> Result<Token, SyntaxError> {
        let Some(c) = self.peek(0) else { return Ok(Token::End) };
        if c.is_ascii_digit() || (c == '.' && self.peek(1).is_some_and(|c| c.is_ascii_digit())) {
            return self.number();
        }
        if matches!(c, '\'' | '"') {
            return self.string(false);
        }
        if c.is_alphabetic() || c == '_' {
            return self.word();
        }
        for (text, op) in COMPARISONS {
            if self.starts_with(text) {
                self.at += text.len();
                return Ok(Token::Compare(op));
            }
        }
        for symbol in SYMBOLS {
            if self.starts_with(symbol) {
                self.at += symbol.len();
                return Ok(Token::Symbol(symbol));
            }
        }
        let hint = if c == '!' { "; write 'not' inside an expression" } else { "" };
        Err(SyntaxError::new(self.at, format!("unexpected '{c}'{hint}")))
    }

    fn word(&mut self) -> Result<Token, SyntaxError> {
        let start = self.at;
        let word = self.take_while(|c| c.is_alphanumeric() || c == '_');
        if !matches!(self.peek(0), Some('\'' | '"')) {
            return Ok(Token::Name(word));
        }
        match word.to_ascii_lowercase().as_str() {
            "r" => self.string(true),
            "u" => self.string(false),
            "f" | "rf" | "fr" => Err(SyntaxError::new(start, "f-strings are not supported")),
            "b" | "rb" | "br" => Err(SyntaxError::new(start, "bytes are not supported")),
            _ => Err(SyntaxError::new(self.at, "unexpected string")),
        }
    }

    fn number(&mut self) -> Result<Token, SyntaxError> {
        let start = self.at;
        let bad = || SyntaxError::new(start, "invalid number");
        let mut text = self.take_while(|c| c.is_ascii_digit() || c == '_');
        let mut float = false;
        if self.peek(0) == Some('.') {
            float = true;
            self.at += 1;
            text.push('.');
            text += &self.take_while(|c| c.is_ascii_digit() || c == '_');
        }
        if matches!(self.peek(0), Some('e' | 'E')) {
            float = true;
            self.at += 1;
            text.push('e');
            if let Some(sign @ ('+' | '-')) = self.peek(0) {
                self.at += 1;
                text.push(sign);
            }
            text += &self.take_while(|c| c.is_ascii_digit());
        }
        if self.peek(0).is_some_and(|c| c.is_alphanumeric() || c == '_') {
            return Err(bad());
        }
        let digits = without_underscores(&text).ok_or_else(bad)?;
        if float {
            return digits.parse().map(Token::Float).map_err(|_| bad());
        }
        if digits.len() > 1 && digits.starts_with('0') && digits.contains(|c| c != '0') {
            return Err(SyntaxError::new(start, "a number must not start with 0"));
        }
        digits.parse().map(Token::Int).map_err(|_| SyntaxError::new(start, "the number is too large"))
    }

    fn string(&mut self, raw: bool) -> Result<Token, SyntaxError> {
        let start = self.at;
        let Some(quote) = self.peek(0) else { return Ok(Token::End) };
        let triple = self.peek(1) == Some(quote) && self.peek(2) == Some(quote);
        let width = if triple { 3 } else { 1 };
        self.at += width;
        let mut text = String::new();
        loop {
            let Some(c) = self.peek(0) else { return Err(SyntaxError::new(start, "the string is not closed")) };
            if (0..width).all(|i| self.peek(i) == Some(quote)) {
                self.at += width;
                return Ok(Token::Str(text));
            }
            self.at += 1;
            if c != '\\' {
                text.push(c);
            } else if raw {
                text.push(c);
                text.extend(self.peek(0));
                self.at += 1;
            } else {
                self.escape(&mut text)?;
            }
        }
    }

    /// The escape sequence after a backslash.
    fn escape(&mut self, text: &mut String) -> Result<(), SyntaxError> {
        let start = self.at - 1;
        let Some(c) = self.peek(0) else { return Err(SyntaxError::new(start, "the string is not closed")) };
        self.at += 1;
        let code_digits = match c {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        if code_digits > 0 {
            let hex: String = (0..code_digits).filter_map(|i| self.peek(i)).collect();
            let valid = hex.len() == code_digits && hex.bytes().all(|b| b.is_ascii_hexdigit());
            let c = valid.then(|| u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)).flatten();
            text.push(c.ok_or_else(|| SyntaxError::new(start, "invalid character escape"))?);
            self.at += code_digits;
            return Ok(());
        }
        match c {
            '\n' => {}
            '\\' | '\'' | '"' => text.push(c),
            'n' => text.push('\n'),
            'r' => text.push('\r'),
            't' => text.push('\t'),
            'a' => text.push('\u{7}'),
            'b' => text.push('\u{8}'),
            'f' => text.push('\u{c}'),
            'v' => text.push('\u{b}'),
            '0'..='7' | 'N' => return Err(SyntaxError::new(start, format!("the escape '\\{c}' is not supported"))),
            // Python keeps the backslash of an unknown escape.
            other => text.extend(['\\', other]),
        }
        Ok(())
    }
}

/// `1_000` is fine, `_1`, `1__0` and `1_` are not.
fn without_underscores(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |i: Option<usize>| i.and_then(|i| bytes.get(i)).is_some_and(u8::is_ascii_digit);
    let valid = bytes.iter().enumerate().all(|(i, b)| *b != b'_' || (digit(i.checked_sub(1)) && digit(Some(i + 1))));
    valid.then(|| text.replace('_', ""))
}
