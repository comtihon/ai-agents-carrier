use super::functions::Function;
use super::methods::Method;

/// What is wrong with a condition, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SyntaxError {
    /// Character offset, from 0.
    pub at: usize,
    pub message: String,
}

impl SyntaxError {
    pub fn new(at: usize, message: impl Into<String>) -> Self {
        Self { at, message: message.into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    NotIn,
    Is,
    IsNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnaryOp {
    Not,
    Neg,
    Pos,
}

/// The types `isinstance` can test for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TypeName {
    Str,
    Int,
    Float,
    Bool,
    List,
    Dict,
    Tuple,
    Set,
}

impl TypeName {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "str" => Self::Str,
            "int" => Self::Int,
            "float" => Self::Float,
            "bool" => Self::Bool,
            "list" => Self::List,
            "dict" => Self::Dict,
            "tuple" => Self::Tuple,
            "set" => Self::Set,
            _ => return None,
        })
    }
}

/// `for a, b in items if test ...`
#[derive(Debug, Clone)]
pub(super) struct Clause {
    pub targets: Targets,
    pub items: Expr,
    pub tests: Vec<Expr>,
}

#[derive(Debug, Clone)]
pub(super) enum Targets {
    One(String),
    Unpack(Vec<String>),
}

impl Targets {
    pub fn names(&self) -> &[String] {
        match self {
            Self::One(name) => std::slice::from_ref(name),
            Self::Unpack(names) => names,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Collection {
    List,
    Tuple,
    Set,
}

/// What a comprehension builds.
#[derive(Debug, Clone)]
pub(super) enum Output {
    List(Expr),
    Set(Expr),
    Dict(Expr, Expr),
    Generator(Expr),
}

impl Output {
    fn parts(&self) -> impl Iterator<Item = &Expr> {
        let (first, second) = match self {
            Self::List(item) | Self::Set(item) | Self::Generator(item) => (item, None),
            Self::Dict(key, value) => (key, Some(value)),
        };
        std::iter::once(first).chain(second)
    }
}

#[derive(Debug, Clone)]
pub(super) enum Expr {
    None,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    Name(String),
    Display(Collection, Vec<Expr>),
    Dict(Vec<(Expr, Expr)>),
    Comprehension(Box<Output>, Vec<Clause>),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    /// `a < b <= c`
    Compare(Box<Expr>, Vec<(CompareOp, Expr)>),
    IfElse {
        test: Box<Expr>,
        then: Box<Expr>,
        otherwise: Box<Expr>,
    },
    Index(Box<Expr>, Box<Expr>),
    /// `value[from:to:step]`
    Slice(Box<Expr>, [Option<Box<Expr>>; 3]),
    Call {
        function: Function,
        args: Vec<Expr>,
        option: Option<Box<Expr>>,
    },
    IsInstance(Box<Expr>, Vec<TypeName>),
    Method {
        target: Box<Expr>,
        method: Method,
        args: Vec<Expr>,
    },
}

impl Expr {
    /// Names that are not bound by a comprehension, in order of appearance.
    pub fn free_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        self.visit(&mut Vec::new(), &mut names);
        names
    }

    fn visit(&self, bound: &mut Vec<String>, names: &mut Vec<String>) {
        match self {
            Self::Name(name) => {
                if !bound.contains(name) && !names.contains(name) {
                    names.push(name.clone());
                }
            }
            Self::Comprehension(output, clauses) => {
                let outer = bound.len();
                for clause in clauses {
                    clause.items.visit(bound, names);
                    bound.extend_from_slice(clause.targets.names());
                    clause.tests.iter().for_each(|e| e.visit(bound, names));
                }
                output.parts().for_each(|e| e.visit(bound, names));
                bound.truncate(outer);
            }
            _ => self.each_child(&mut |child| child.visit(bound, names)),
        }
    }

    /// Longest path to a leaf: what evaluating the tree needs of the stack.
    pub fn depth(&self) -> usize {
        let mut deepest = 0;
        self.each_child(&mut |child| deepest = deepest.max(child.depth()));
        deepest + 1
    }

    fn each_child(&self, f: &mut dyn FnMut(&Expr)) {
        match self {
            Self::None | Self::Bool(_) | Self::Int(_) | Self::Float(_) | Self::Str(_) | Self::Name(_) => {}
            Self::Display(_, items) | Self::And(items) | Self::Or(items) => items.iter().for_each(f),
            Self::Dict(entries) => entries.iter().flat_map(|(k, v)| [k, v]).for_each(f),
            Self::Unary(_, value) | Self::IsInstance(value, _) => f(value),
            Self::Binary(_, a, b) | Self::Index(a, b) => [a, b].into_iter().for_each(|e| f(e)),
            Self::Compare(first, rest) => {
                f(first);
                rest.iter().for_each(|(_, e)| f(e));
            }
            Self::IfElse { test, then, otherwise } => [test, then, otherwise].into_iter().for_each(|e| f(e)),
            Self::Slice(value, bounds) => {
                f(value);
                bounds.iter().flatten().for_each(|e| f(e));
            }
            Self::Call { args, option, .. } => {
                args.iter().for_each(&mut *f);
                option.iter().for_each(|e| f(e));
            }
            Self::Method { target, args, .. } => {
                f(target);
                args.iter().for_each(f);
            }
            Self::Comprehension(output, clauses) => {
                for clause in clauses {
                    f(&clause.items);
                    clause.tests.iter().for_each(&mut *f);
                }
                output.parts().for_each(f);
            }
        }
    }
}
