use rustpython_parser::ast::{self, fold::Fold, Expr, Ranged, Stmt};
use rustpython_parser::text_size::TextRange;
use rustpython_parser::Parse;

use carrier_core::{Error, Result};

use crate::text::py_repr_list;

/// Quoted in the prompt and in rejections alike.
pub(crate) const SIGNATURE: &str = "def transform(records: list[dict], params: dict) -> Any";
pub(super) const ALLOWED_IMPORTS: [&str; 3] = ["datetime", "math", "re"];

const ENTRY: &str = "transform";
const PARAMS: [&str; 2] = ["records", "params"];
const MAX_CHARS: usize = 20_000;
const MAX_NODES: usize = 2_500;
/// Deeply nested source recurses as deep; only touched pages cost memory.
const PARSER_STACK: usize = 256 * 1024 * 1024;

/// Reflection and code execution. `getattr` would defeat the rule on
/// attribute names.
const DENIED_NAMES: [&str; 20] = [
    "eval",
    "exec",
    "compile",
    "__import__",
    "globals",
    "locals",
    "vars",
    "getattr",
    "setattr",
    "delattr",
    "open",
    "input",
    "breakpoint",
    "memoryview",
    "exit",
    "quit",
    "help",
    "dir",
    "super",
    "type",
];

/// Attributes that lead to a stack frame, and from there to the module.
const DENIED_ATTRIBUTES: [&str; 10] = [
    "f_globals",
    "f_locals",
    "f_builtins",
    "f_back",
    "f_code",
    "gi_frame",
    "cr_frame",
    "ag_frame",
    "tb_frame",
    "func_globals",
];

fn refuse<T>(message: String) -> Result<T> {
    Err(Error::Invalid(message))
}

/// Accept only a small pure function. The sandbox is the security boundary;
/// this refuses earlier and names the line, for the person who reviews the
/// code and the model that tries again.
pub(super) fn validate(code: &str) -> Result<()> {
    if code.trim().is_empty() {
        return refuse("the transform is empty".into());
    }
    let length = code.chars().count();
    if length > MAX_CHARS {
        return refuse(format!(
            "the transform is {length} characters, over the {MAX_CHARS} limit — a binding's computation should be small \
             enough to read in one screen"
        ));
    }
    std::thread::scope(|scope| {
        let parser = std::thread::Builder::new().stack_size(PARSER_STACK).spawn_scoped(scope, || check(code));
        let parser = parser.map_err(|e| Error::Unavailable(format!("the transform could not be checked: {e}")))?;
        parser.join().unwrap_or_else(|_| refuse("the transform does not parse".into()))
    })
}

fn check(code: &str) -> Result<()> {
    let line = |offset: usize| code.get(..offset).map_or(1, |before| before.matches('\n').count() + 1);
    let body = ast::Suite::parse(code, "<transform>").map_err(|error| {
        let at = line(error.offset.to_usize());
        Error::Invalid(format!("the transform does not parse: {} (line {at})", error.error))
    })?;
    let mut gate = Gate { code, nodes: 0 };
    check_entry_point(&body, &gate)?;
    for statement in body {
        gate.fold_stmt(statement)?;
    }
    Ok(())
}

/// One `def transform(records, params)`, and beside it only definitions and
/// constants: other statements would act before any check sees a result.
fn check_entry_point(body: &[Stmt], gate: &Gate<'_>) -> Result<()> {
    let mut entry = None;
    for statement in body {
        match statement {
            Stmt::FunctionDef(function) if function.name.as_str() == ENTRY => {
                if entry.replace(function).is_some() {
                    return refuse(format!("'{ENTRY}' is defined more than once"));
                }
            }
            Stmt::FunctionDef(_)
            | Stmt::ClassDef(_)
            | Stmt::Import(_)
            | Stmt::ImportFrom(_)
            | Stmt::Assign(_)
            | Stmt::AnnAssign(_) => {}
            other => {
                return refuse(format!(
                    "a top-level statement like '{}' is not allowed{}: put the work inside '{ENTRY}', which is the only \
                     thing that is called",
                    gate.first_word(other.range()),
                    gate.at(other.range())
                ));
            }
        }
    }
    let Some(entry) = entry else {
        return refuse(format!(
            "the transform must define an entry point with the exact signature '{SIGNATURE}'; no '{ENTRY}' function was \
             found"
        ));
    };
    let args = &entry.args;
    let names: Vec<&str> = args.posonlyargs.iter().chain(&args.args).map(|a| a.def.arg.as_str()).collect();
    if names != PARAMS {
        return refuse(format!(
            "'{ENTRY}' must take exactly [{}], got [{}] — the signature is fixed: '{SIGNATURE}'",
            py_repr_list(&PARAMS),
            py_repr_list(&names)
        ));
    }
    if args.vararg.is_some() || args.kwarg.is_some() || !args.kwonlyargs.is_empty() {
        return refuse(format!("'{ENTRY}' must not take *args or **kwargs — the signature is fixed: '{SIGNATURE}'"));
    }
    Ok(())
}

/// Checks every node. A fold and not a visitor: the parser's visitor leaves
/// out call keywords, argument defaults and comprehensions, where a denied
/// name would then pass.
struct Gate<'a> {
    code: &'a str,
    nodes: usize,
}

impl Gate<'_> {
    fn text(&self, range: TextRange) -> &str {
        self.code.get(range.start().to_usize()..range.end().to_usize()).unwrap_or_default()
    }

    fn first_word(&self, range: TextRange) -> &str {
        self.text(range).split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default()
    }

    fn at(&self, range: TextRange) -> String {
        let before = self.code.get(..range.start().to_usize()).unwrap_or_default();
        format!(" (line {})", before.matches('\n').count() + 1)
    }

    fn count(&mut self) -> Result<()> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return refuse(format!("the transform has more than {MAX_NODES} syntax nodes; make it smaller"));
        }
        Ok(())
    }

    fn denied(&self, what: &str, range: TextRange) -> Result<()> {
        refuse(format!("{what} is not allowed in a transform{}", self.at(range)))
    }

    fn check_import(&self, module: &str, what: &str, range: TextRange) -> Result<()> {
        if ALLOWED_IMPORTS.contains(&module.split('.').next().unwrap_or_default()) {
            return Ok(());
        }
        refuse(format!(
            "import {what} '{module}' is not allowed{}: a transform may import only {}",
            self.at(range),
            ALLOWED_IMPORTS.join(", ")
        ))
    }

    fn check_statement(&self, statement: &Stmt) -> Result<()> {
        let range = statement.range();
        match statement {
            Stmt::Global(_) => self.denied("Global", range),
            Stmt::Nonlocal(_) => self.denied("Nonlocal", range),
            Stmt::AsyncFunctionDef(_) => self.denied("AsyncFunctionDef", range),
            Stmt::AsyncFor(_) => self.denied("AsyncFor", range),
            Stmt::AsyncWith(_) => self.denied("AsyncWith", range),
            Stmt::Import(import) => {
                import.names.iter().try_for_each(|alias| self.check_import(&alias.name, "of", range))
            }
            Stmt::ImportFrom(import) => {
                let relative = import.level.is_some_and(|level| level.to_u32() > 0);
                let module = import.module.as_ref().filter(|_| !relative).map_or(".", |m| m.as_str());
                self.check_import(module, "from", range)
            }
            Stmt::While(statement) => match statement.test.as_ref() {
                Expr::Constant(test) if constant_is_true(&test.value) => refuse(format!(
                    "'while {}' never terminates on its own{}: iterate over 'records' with a for loop",
                    self.text(test.range),
                    self.at(range)
                )),
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }

    fn check_expression(&self, expression: &Expr) -> Result<()> {
        let range = expression.range();
        let dunder = |name: &str| name.starts_with("__") && name.ends_with("__");
        match expression {
            Expr::Await(_) => self.denied("Await", range),
            Expr::Yield(_) => self.denied("Yield", range),
            Expr::YieldFrom(_) => self.denied("YieldFrom", range),
            Expr::Name(name) if DENIED_NAMES.contains(&name.id.as_str()) || dunder(&name.id) => {
                self.denied(&format!("'{}'", name.id), range)
            }
            Expr::Attribute(attribute) if dunder(&attribute.attr) => refuse(format!(
                "attribute '{}' is not allowed{}: dunder access is how sandboxed code reaches the interpreter",
                attribute.attr,
                self.at(range)
            )),
            Expr::Attribute(attribute) if DENIED_ATTRIBUTES.contains(&attribute.attr.as_str()) => refuse(format!(
                "attribute '{}' is not allowed{}: it reaches a stack frame, and through it the enclosing module",
                attribute.attr,
                self.at(range)
            )),
            _ => Ok(()),
        }
    }
}

fn constant_is_true(value: &ast::Constant) -> bool {
    match value {
        ast::Constant::None => false,
        ast::Constant::Bool(b) => *b,
        ast::Constant::Str(text) => !text.is_empty(),
        ast::Constant::Bytes(bytes) => !bytes.is_empty(),
        ast::Constant::Int(n) => n.to_string() != "0",
        ast::Constant::Float(n) => *n != 0.0,
        ast::Constant::Complex { real, imag } => *real != 0.0 || *imag != 0.0,
        ast::Constant::Tuple(items) => !items.is_empty(),
        ast::Constant::Ellipsis => true,
    }
}

impl Fold<TextRange> for Gate<'_> {
    type TargetU = TextRange;
    type Error = Error;
    type UserContext = ();

    fn will_map_user(&mut self, _: &TextRange) {}

    fn map_user(&mut self, range: TextRange, (): ()) -> Result<TextRange> {
        Ok(range)
    }

    fn fold_stmt(&mut self, statement: Stmt) -> Result<Stmt> {
        self.count()?;
        self.check_statement(&statement)?;
        ast::fold::fold_stmt(self, statement)
    }

    fn fold_expr(&mut self, expression: Expr) -> Result<Expr> {
        self.count()?;
        self.check_expression(&expression)?;
        ast::fold::fold_expr(self, expression)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(line: &str) -> String {
        format!("def transform(records, params):\n    {line}\n    return records\n")
    }

    #[test]
    fn accepts_a_real_transform() {
        validate(
            r#"
import re
from datetime import date

RATES = {"a": 1.5}

def _num(value):
    try:
        return float(str(value).replace(",", ""))
    except ValueError:
        return 0.0

def transform(records, params):
    totals = {}
    for row in records:
        if row.get("status") == params.get("status", "open"):
            totals[row["owner"]] = totals.get(row["owner"], 0) + _num(row["hours"])
    return [{"owner": o, "hours": f"{h:.1f}"} for o, h in sorted(totals.items())]
"#,
        )
        .unwrap();
    }

    #[test]
    fn refuses_what_is_no_pure_transform() {
        for (code, expected) in [
            (String::new(), "the transform is empty"),
            ("def transform(records, params:\n  pass".into(), "does not parse"),
            ("x = 1".into(), "no 'transform' function was found"),
            ("def transform(rows, params):\n  return 1".into(), "got ['rows', 'params']"),
            ("def transform(records, params, *a):\n  return 1".into(), "*args or **kwargs"),
            ("def transform(records, params, *, a=1):\n  return 1".into(), "*args or **kwargs"),
            (body("pass") + &body("pass"), "more than once"),
            (body("pass") + "print(1)\n", "a top-level statement like 'print' is not allowed (line 4)"),
            (body("import os"), "import of 'os' is not allowed (line 2)"),
            (body("from os import path"), "import from 'os' is not allowed"),
            (body("from . import x"), "import from '.' is not allowed"),
            (body("eval('1')"), "'eval' is not allowed in a transform (line 2)"),
            (body("x = ().__class__"), "attribute '__class__' is not allowed (line 2)"),
            (body("x = __builtins__"), "'__builtins__' is not allowed"),
            (body("x = (i for i in []).gi_frame"), "attribute 'gi_frame'"),
            (body("yield 1"), "Yield is not allowed"),
            (body("global x"), "Global is not allowed"),
            (body("while True: pass"), "'while True' never terminates on its own (line 2)"),
            (body("while 1: pass"), "'while 1' never terminates"),
            ("async ".to_owned() + &body("pass"), "a top-level statement like 'async'"),
        ] {
            let error = validate(&code).unwrap_err().to_string();
            assert!(error.contains(expected), "{code}\n{error}");
        }
    }

    #[test]
    fn a_denied_name_has_no_place_to_hide() {
        for line in [
            "sorted(records, key=eval)",
            "x = lambda a=open: a",
            "x = [y for y in records if vars]",
            "x = f'{getattr}'",
            "x = {**globals()}",
            "x = f'{1:{exec}}'",
            "x = [i async for i in dir]",
        ] {
            assert!(validate(&body(line)).is_err(), "{line}");
        }
        for line in
            ["with open('x') as f: pass", "def f(a=type): pass", "x: compile = 1", "try: pass\n    except eval: pass"]
        {
            assert!(validate(&body(line)).is_err(), "{line}");
        }
    }

    #[test]
    fn size_and_depth_are_bounded() {
        assert!(validate(&"#".repeat(MAX_CHARS + 1)).unwrap_err().to_string().contains("over the 20000 limit"));
        let long = body(&format!("x = [{}]", "1,".repeat(3_000)));
        assert!(validate(&long).unwrap_err().to_string().contains("more than 2500 syntax nodes"));
        let deep = body(&format!("x = {}1", "-".repeat(15_000)));
        assert!(validate(&deep).is_err());
    }
}
