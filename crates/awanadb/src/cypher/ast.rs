use crate::store::graph::Dir;
use crate::value::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Or,
    Xor,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    StartsWith,
    EndsWith,
    Contains,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AggKind {
    Count,
    CountStar,
    Sum,
    Avg,
    Min,
    Max,
    Collect,
}

#[derive(Clone, Debug)]
pub enum Expr {
    Lit(Value),
    Param(String),
    Var(usize),
    /// Property access; the id is resolved against the catalog before execution (`u16::MAX` = unknown).
    Prop(Box<Expr>, String, u16),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    IsNull(Box<Expr>, bool),
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    Func(String, Vec<Expr>),
    /// An aggregate inside a projection: (index in the projection, kind, distinct, argument).
    Agg(usize, AggKind, bool, Box<Expr>),
    Case(Option<Box<Expr>>, Vec<(Expr, Expr)>, Option<Box<Expr>>),
    Index(Box<Expr>, Box<Expr>),
    Slice(Box<Expr>, Option<Box<Expr>>, Option<Box<Expr>>),
}

#[derive(Clone, Debug)]
pub struct NodePat {
    pub slot: usize,
    pub label: Option<String>,
    pub props: Vec<(String, Expr)>,
}

#[derive(Clone, Debug)]
pub struct RelPat {
    pub slot: Option<usize>,
    pub types: Vec<String>,
    pub dir: Dir,
    pub props: Vec<(String, Expr)>,
    /// Variable length: (min, max) hops.
    pub hops: Option<(u32, u32)>,
}

#[derive(Clone, Debug)]
pub struct PathPat {
    pub var: Option<usize>,
    pub nodes: Vec<NodePat>,
    pub rels: Vec<RelPat>,
    pub shortest: bool,
}

#[derive(Clone, Debug)]
pub struct Projection {
    pub distinct: bool,
    pub items: Vec<(Expr, String)>,
    pub n_aggs: usize,
    /// Sort keys, evaluated on the incoming row extended with the projected values.
    pub order: Vec<(Expr, bool)>,
    pub skip: Option<Expr>,
    pub limit: Option<Expr>,
    pub wher: Option<Expr>,
    /// Width of the scope the items are evaluated in.
    pub in_width: usize,
}

#[derive(Clone, Debug)]
pub enum SetItem {
    Prop(usize, String, Expr),
    /// `n += {map}` (false) or `n = {map}` (true).
    Map(usize, Expr, bool),
}

#[derive(Clone, Debug)]
pub enum Clause {
    Match { optional: bool, paths: Vec<PathPat>, wher: Option<Expr>, pre_bound: usize, new_slots: Vec<usize> },
    Unwind { expr: Expr, slot: usize },
    With(Projection),
    Return(Projection),
    Create(Vec<PathPat>, usize),
    Merge { path: PathPat, pre_bound: usize, on_create: Vec<SetItem>, on_match: Vec<SetItem> },
    Set(Vec<SetItem>),
    Remove(Vec<(usize, String)>),
    Delete { detach: bool, exprs: Vec<Expr> },
    Call { name: String, args: Vec<Expr>, yields: Vec<(String, usize)>, wher: Option<Expr> },
    /// `CREATE [UNIQUE|VECTOR|TEXT] INDEX ON :Label(prop)` / `DROP ... INDEX ON :Label(prop)`
    Index { kind: crate::catalog::IndexKind, label: String, prop: String, drop: bool },
    Checkpoint,
}

#[derive(Clone, Debug)]
pub struct Query {
    pub clauses: Vec<Clause>,
    pub width: usize,
    pub is_write: bool,
}
