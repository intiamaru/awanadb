//! Lexer and recursive-descent parser for the supported Cypher subset.
//! Variables are resolved to row slots while parsing, because Cypher scoping is linear.
use super::ast::*;
use crate::catalog::IndexKind;
use crate::error::{Error, Result};
use crate::store::graph::Dir;
use crate::value::Value;

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),
    Param(String),
    P(&'static str),
    Eof,
}

const PUNCT: &[&str] = &[
    "<>", "<=", ">=", "+=", "..", "=~", "(", ")", "[", "]", "{", "}", ",", ":", ".", "|", "*", "+", "-", "/", "%", "^", "=", "<", ">", ";",
];

fn lex(s: &str) -> Result<Vec<(Tok, usize, usize)>> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let st = i;
        if c.is_ascii_digit() || (c == '.' && i + 1 < b.len() && (b[i + 1] as char).is_ascii_digit() && !matches!(out.last(), Some((Tok::Ident(_), _, _)) | Some((Tok::P(")"), _, _)) | Some((Tok::P("]"), _, _)) | Some((Tok::P("."), _, _)))) {
            let mut float = false;
            while i < b.len() {
                let d = b[i] as char;
                if d.is_ascii_digit() {
                    i += 1;
                } else if d == '.' && i + 1 < b.len() && (b[i + 1] as char).is_ascii_digit() && !float {
                    float = true;
                    i += 1;
                } else if (d == 'e' || d == 'E') && i + 1 < b.len() && ((b[i + 1] as char).is_ascii_digit() || ((b[i + 1] == b'-' || b[i + 1] == b'+') && i + 2 < b.len() && (b[i + 2] as char).is_ascii_digit())) {
                    float = true;
                    i += 2;
                } else {
                    break;
                }
            }
            let t = &s[st..i];
            out.push((
                if float {
                    Tok::Float(t.parse().map_err(|_| Error::Syntax(format!("bad number {t}")))?)
                } else {
                    Tok::Int(t.parse().map_err(|_| Error::Syntax(format!("bad number {t}")))?)
                },
                st,
                i,
            ));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            while i < b.len() && ((b[i] as char).is_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            out.push((Tok::Ident(s[st..i].to_string()), st, i));
            continue;
        }
        if c == '`' {
            i += 1;
            let a = i;
            while i < b.len() && b[i] != b'`' {
                i += 1;
            }
            if i >= b.len() {
                return Err(Error::Syntax("unterminated ` name".into()));
            }
            out.push((Tok::Ident(s[a..i].to_string()), st, i + 1));
            i += 1;
            continue;
        }
        if c == '$' {
            i += 1;
            let a = i;
            while i < b.len() && ((b[i] as char).is_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push((Tok::Param(s[a..i].to_string()), st, i));
            continue;
        }
        if c == '\'' || c == '"' {
            i += 1;
            let mut v = String::new();
            loop {
                if i >= b.len() {
                    return Err(Error::Syntax("unterminated string".into()));
                }
                let d = s[i..].chars().next().unwrap();
                if d == c {
                    i += 1;
                    break;
                }
                if d == '\\' && i + 1 < b.len() {
                    let e = b[i + 1] as char;
                    v.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        o => o,
                    });
                    i += 2;
                    continue;
                }
                v.push(d);
                i += d.len_utf8();
            }
            out.push((Tok::Str(v), st, i));
            continue;
        }
        let mut hit = false;
        for p in PUNCT {
            if s[i..].starts_with(p) {
                out.push((Tok::P(p), st, i + p.len()));
                i += p.len();
                hit = true;
                break;
            }
        }
        if !hit {
            return Err(Error::Syntax(format!("unexpected character '{c}' at {i}")));
        }
    }
    out.push((Tok::Eof, s.len(), s.len()));
    Ok(out)
}

struct Parser<'a> {
    src: &'a str,
    t: Vec<(Tok, usize, usize)>,
    p: usize,
    scope: Vec<String>,
    width: usize,
    /// Aggregates collected for the projection being parsed.
    aggs: Option<usize>,
    is_write: bool,
}

const AGGS: &[(&str, AggKind)] = &[("count", AggKind::Count), ("sum", AggKind::Sum), ("avg", AggKind::Avg), ("min", AggKind::Min), ("max", AggKind::Max), ("collect", AggKind::Collect)];

pub fn parse(src: &str) -> Result<Query> {
    let mut p = Parser { src, t: lex(src)?, p: 0, scope: vec![], width: 0, aggs: None, is_write: false };
    let mut clauses = Vec::new();
    while !matches!(p.peek(), Tok::Eof) {
        if p.eat_p(";") {
            continue;
        }
        clauses.push(p.clause()?);
    }
    if clauses.is_empty() {
        return Err(Error::Syntax("empty query".into()));
    }
    Ok(Query { clauses, width: p.width.max(1), is_write: p.is_write })
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &Tok {
        &self.t[self.p].0
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.t[(self.p + n).min(self.t.len() - 1)].0
    }
    fn next(&mut self) -> Tok {
        let t = self.t[self.p].0.clone();
        if self.p < self.t.len() - 1 {
            self.p += 1;
        }
        t
    }
    fn err<T>(&self, what: &str) -> Result<T> {
        let (tok, st, _) = &self.t[self.p];
        let near: String = self.src[*st..].chars().take(24).collect();
        Err(Error::Syntax(format!("{what}, found {} near `{near}`", match tok {
            Tok::Eof => "end of query".to_string(),
            t => format!("{t:?}"),
        })))
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }
    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.p += 1;
            true
        } else {
            false
        }
    }
    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            self.err(&format!("expected {kw}"))
        }
    }
    fn is_p(&self, p: &str) -> bool {
        matches!(self.peek(), Tok::P(x) if *x == p)
    }
    fn eat_p(&mut self, p: &str) -> bool {
        if self.is_p(p) {
            self.p += 1;
            true
        } else {
            false
        }
    }
    fn expect_p(&mut self, p: &str) -> Result<()> {
        if self.eat_p(p) {
            Ok(())
        } else {
            self.err(&format!("expected '{p}'"))
        }
    }
    fn ident(&mut self) -> Result<String> {
        match self.next() {
            Tok::Ident(s) => Ok(s),
            _ => {
                self.p -= 1;
                self.err("expected a name")
            }
        }
    }
    fn slot(&mut self, name: &str) -> usize {
        if !name.is_empty() {
            if let Some(i) = self.scope.iter().rposition(|n| n == name) {
                return i;
            }
        }
        self.scope.push(name.to_string());
        self.width = self.width.max(self.scope.len());
        self.scope.len() - 1
    }
    fn lookup(&self, name: &str) -> Option<usize> {
        self.scope.iter().rposition(|n| n == name)
    }

    fn clause(&mut self) -> Result<Clause> {
        if self.eat_kw("OPTIONAL") {
            self.expect_kw("MATCH")?;
            return self.match_clause(true);
        }
        if self.eat_kw("MATCH") {
            return self.match_clause(false);
        }
        if self.eat_kw("UNWIND") {
            let expr = self.expr()?;
            self.expect_kw("AS")?;
            let n = self.ident()?;
            let slot = self.slot(&n);
            return Ok(Clause::Unwind { expr, slot });
        }
        if self.eat_kw("WITH") {
            return Ok(Clause::With(self.projection(true)?));
        }
        if self.eat_kw("RETURN") {
            return Ok(Clause::Return(self.projection(false)?));
        }
        if self.is_kw("CREATE") || self.is_kw("DROP") {
            let drop = self.is_kw("DROP");
            let mut n = 1;
            let mut kind = IndexKind::Hash;
            for (kw, k) in [("UNIQUE", IndexKind::Unique), ("VECTOR", IndexKind::Vector), ("TEXT", IndexKind::Text)] {
                if self.is_kw_at(1, kw) {
                    kind = k;
                    n = 2;
                }
            }
            if self.is_kw_at(n, "INDEX") {
                self.p += n + 1;
                self.expect_kw("ON")?;
                self.expect_p(":")?;
                let label = self.ident()?;
                self.expect_p("(")?;
                let prop = self.ident()?;
                self.expect_p(")")?;
                self.is_write = true;
                return Ok(Clause::Index { kind, label, prop, drop });
            }
        }
        if self.eat_kw("CREATE") {
            self.is_write = true;
            let pre = self.scope.len();
            let mut paths = vec![self.path()?];
            while self.eat_p(",") {
                paths.push(self.path()?);
            }
            return Ok(Clause::Create(paths, pre));
        }
        if self.eat_kw("MERGE") {
            self.is_write = true;
            let pre_bound = self.scope.len();
            let path = self.path()?;
            let (mut on_create, mut on_match) = (vec![], vec![]);
            while self.eat_kw("ON") {
                if self.eat_kw("CREATE") {
                    self.expect_kw("SET")?;
                    on_create.extend(self.set_items()?);
                } else {
                    self.expect_kw("MATCH")?;
                    self.expect_kw("SET")?;
                    on_match.extend(self.set_items()?);
                }
            }
            return Ok(Clause::Merge { path, pre_bound, on_create, on_match });
        }
        if self.eat_kw("SET") {
            self.is_write = true;
            return Ok(Clause::Set(self.set_items()?));
        }
        if self.eat_kw("REMOVE") {
            self.is_write = true;
            let mut items = Vec::new();
            loop {
                let v = self.ident()?;
                let slot = self.lookup(&v).ok_or_else(|| Error::Syntax(format!("unknown variable {v}")))?;
                self.expect_p(".")?;
                items.push((slot, self.ident()?));
                if !self.eat_p(",") {
                    break;
                }
            }
            return Ok(Clause::Remove(items));
        }
        if self.is_kw("DETACH") || self.is_kw("DELETE") {
            self.is_write = true;
            let detach = self.eat_kw("DETACH");
            self.expect_kw("DELETE")?;
            let mut exprs = vec![self.expr()?];
            while self.eat_p(",") {
                exprs.push(self.expr()?);
            }
            return Ok(Clause::Delete { detach, exprs });
        }
        if self.eat_kw("CHECKPOINT") {
            self.is_write = true;
            return Ok(Clause::Checkpoint);
        }
        if self.eat_kw("CALL") {
            let mut name = self.ident()?;
            while self.eat_p(".") {
                name.push('.');
                name.push_str(&self.ident()?);
            }
            let mut args = Vec::new();
            if self.eat_p("(") {
                if !self.is_p(")") {
                    loop {
                        args.push(self.expr()?);
                        if !self.eat_p(",") {
                            break;
                        }
                    }
                }
                self.expect_p(")")?;
            }
            let mut yields = Vec::new();
            let mut wher = None;
            if self.eat_kw("YIELD") {
                loop {
                    let f = self.ident()?;
                    let alias = if self.eat_kw("AS") { self.ident()? } else { f.clone() };
                    let s = self.slot(&alias);
                    yields.push((f, s));
                    if !self.eat_p(",") {
                        break;
                    }
                }
                if self.eat_kw("WHERE") {
                    wher = Some(self.expr()?);
                }
            }
            return Ok(Clause::Call { name: name.to_ascii_lowercase(), args, yields, wher });
        }
        self.err("expected a clause (MATCH, CREATE, MERGE, RETURN, ...)")
    }

    fn match_clause(&mut self, optional: bool) -> Result<Clause> {
        let pre_bound = self.scope.len();
        let mut paths = vec![self.path()?];
        while self.eat_p(",") {
            paths.push(self.path()?);
        }
        let wher = if self.eat_kw("WHERE") { Some(self.expr()?) } else { None };
        let new_slots = (pre_bound..self.scope.len()).collect();
        Ok(Clause::Match { optional, paths, wher, pre_bound, new_slots })
    }

    fn set_items(&mut self) -> Result<Vec<SetItem>> {
        let mut items = Vec::new();
        loop {
            let v = self.ident()?;
            let slot = self.lookup(&v).ok_or_else(|| Error::Syntax(format!("unknown variable {v}")))?;
            if self.eat_p(".") {
                let k = self.ident()?;
                self.expect_p("=")?;
                items.push(SetItem::Prop(slot, k, self.expr()?));
            } else if self.eat_p("+=") {
                items.push(SetItem::Map(slot, self.expr()?, false));
            } else {
                self.expect_p("=")?;
                items.push(SetItem::Map(slot, self.expr()?, true));
            }
            if !self.eat_p(",") {
                break;
            }
        }
        Ok(items)
    }

    fn path(&mut self) -> Result<PathPat> {
        let mut var = None;
        if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::P("=")) {
            let n = self.ident()?;
            self.p += 1;
            var = Some(self.slot(&n));
        }
        let mut shortest = false;
        if self.is_kw("shortestPath") && matches!(self.peek_at(1), Tok::P("(")) {
            self.p += 2;
            shortest = true;
        }
        let mut nodes = vec![self.node()?];
        let mut rels = Vec::new();
        while self.is_p("-") || self.is_p("<") {
            rels.push(self.rel()?);
            nodes.push(self.node()?);
        }
        if shortest {
            self.expect_p(")")?;
            if rels.len() != 1 {
                return Err(Error::Syntax("shortestPath takes exactly one relationship pattern".into()));
            }
        }
        if var.is_some() || shortest {
            // A path value needs every edge, so anonymous relationships get hidden slots.
            for r in rels.iter_mut() {
                if r.slot.is_none() {
                    r.slot = Some(self.slot(""));
                }
            }
        }
        Ok(PathPat { var, nodes, rels, shortest })
    }

    fn props(&mut self) -> Result<Vec<(String, Expr)>> {
        let mut out = Vec::new();
        if self.eat_p("{") {
            if !self.is_p("}") {
                loop {
                    let k = match self.next() {
                        Tok::Ident(s) | Tok::Str(s) => s,
                        _ => {
                            self.p -= 1;
                            return self.err("expected a property name");
                        }
                    };
                    self.expect_p(":")?;
                    out.push((k, self.expr()?));
                    if !self.eat_p(",") {
                        break;
                    }
                }
            }
            self.expect_p("}")?;
        }
        Ok(out)
    }

    fn node(&mut self) -> Result<NodePat> {
        self.expect_p("(")?;
        let name = if matches!(self.peek(), Tok::Ident(_)) { self.ident()? } else { String::new() };
        let label = if self.eat_p(":") { Some(self.ident()?) } else { None };
        let props = self.props()?;
        self.expect_p(")")?;
        let slot = self.slot(&name);
        Ok(NodePat { slot, label, props })
    }

    fn rel(&mut self) -> Result<RelPat> {
        let left = self.eat_p("<");
        self.expect_p("-")?;
        let mut r = RelPat { slot: None, types: vec![], dir: Dir::Both, props: vec![], hops: None };
        if self.eat_p("[") {
            if matches!(self.peek(), Tok::Ident(_)) {
                let n = self.ident()?;
                r.slot = Some(self.slot(&n));
            }
            if self.eat_p(":") {
                r.types.push(self.ident()?);
                while self.eat_p("|") {
                    self.eat_p(":");
                    r.types.push(self.ident()?);
                }
            }
            if self.eat_p("*") {
                let mut lo = 1u32;
                let mut hi = 15u32;
                if let Tok::Int(i) = self.peek().clone() {
                    self.p += 1;
                    lo = i as u32;
                    hi = lo;
                    if self.eat_p("..") {
                        hi = 15;
                        if let Tok::Int(j) = self.peek().clone() {
                            self.p += 1;
                            hi = j as u32;
                        }
                    }
                } else if self.eat_p("..") {
                    if let Tok::Int(j) = self.peek().clone() {
                        self.p += 1;
                        hi = j as u32;
                    }
                }
                r.hops = Some((lo, hi));
            }
            r.props = self.props()?;
            self.expect_p("]")?;
        }
        self.expect_p("-")?;
        let right = self.eat_p(">");
        r.dir = match (left, right) {
            (true, false) => Dir::In,
            (false, true) => Dir::Out,
            _ => Dir::Both,
        };
        Ok(r)
    }

    fn projection(&mut self, with: bool) -> Result<Projection> {
        let in_width = self.scope.len();
        let distinct = self.eat_kw("DISTINCT");
        let mut items: Vec<(Expr, String)> = Vec::new();
        let mut texts: Vec<String> = Vec::new();
        self.aggs = Some(0);
        if self.eat_p("*") {
            for (i, n) in self.scope.clone().iter().enumerate() {
                if !n.is_empty() && self.lookup(n) == Some(i) {
                    items.push((Expr::Var(i), n.clone()));
                    texts.push(n.clone());
                }
            }
            if self.eat_p(",") {
                self.p -= 1;
            }
        }
        while items.is_empty() || self.eat_p(",") {
            let st = self.t[self.p].1;
            let e = self.expr()?;
            let en = self.t[self.p - 1].2;
            let text = self.src[st..en].trim().to_string();
            let alias = if self.eat_kw("AS") { self.ident()? } else { text.clone() };
            items.push((e, alias));
            texts.push(text);
        }
        // ORDER BY sees the old variables plus the new aliases.
        let saved = self.scope.clone();
        for (_, a) in &items {
            self.scope.push(a.clone());
        }
        self.width = self.width.max(self.scope.len());
        let mut order = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let st = self.t[self.p].1;
                let mut e = self.expr()?;
                let en = self.t[self.p - 1].2;
                let text = self.src[st..en].trim();
                if let Some(i) = texts.iter().position(|t| t == text) {
                    e = Expr::Var(in_width + i);
                }
                let desc = if self.eat_kw("DESC") || self.eat_kw("DESCENDING") {
                    true
                } else {
                    let _ = self.eat_kw("ASC") || self.eat_kw("ASCENDING");
                    false
                };
                order.push((e, desc));
                if !self.eat_p(",") {
                    break;
                }
            }
        }
        let n_aggs = self.aggs.take().unwrap_or(0);
        let skip = if self.eat_kw("SKIP") { Some(self.expr()?) } else { None };
        let limit = if self.eat_kw("LIMIT") { Some(self.expr()?) } else { None };
        // The next clauses see only the projected names.
        self.scope = items.iter().map(|(_, a)| a.clone()).collect();
        let _ = saved;
        let wher = if with && self.eat_kw("WHERE") { Some(self.expr()?) } else { None };
        Ok(Projection { distinct, items, n_aggs, order, skip, limit, wher, in_width })
    }

    // ── expressions ──

    fn expr(&mut self) -> Result<Expr> {
        let mut l = self.xor()?;
        while self.eat_kw("OR") {
            l = Expr::Bin(BinOp::Or, Box::new(l), Box::new(self.xor()?));
        }
        Ok(l)
    }
    fn xor(&mut self) -> Result<Expr> {
        let mut l = self.and()?;
        while self.eat_kw("XOR") {
            l = Expr::Bin(BinOp::Xor, Box::new(l), Box::new(self.and()?));
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<Expr> {
        let mut l = self.not()?;
        while self.eat_kw("AND") {
            l = Expr::Bin(BinOp::And, Box::new(l), Box::new(self.not()?));
        }
        Ok(l)
    }
    fn not(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.cmp()
    }
    fn cmp(&mut self) -> Result<Expr> {
        let mut l = self.add()?;
        loop {
            let op = if self.eat_p("=") {
                BinOp::Eq
            } else if self.eat_p("<>") {
                BinOp::Ne
            } else if self.eat_p("<=") {
                BinOp::Le
            } else if self.eat_p(">=") {
                BinOp::Ge
            } else if self.eat_p("<") {
                BinOp::Lt
            } else if self.eat_p(">") {
                BinOp::Gt
            } else if self.eat_kw("IN") {
                BinOp::In
            } else if self.is_kw("STARTS") && self.is_kw_at(1, "WITH") {
                self.p += 2;
                BinOp::StartsWith
            } else if self.is_kw("ENDS") && self.is_kw_at(1, "WITH") {
                self.p += 2;
                BinOp::EndsWith
            } else if self.eat_kw("CONTAINS") {
                BinOp::Contains
            } else if self.is_kw("IS") {
                self.p += 1;
                let neg = self.eat_kw("NOT");
                self.expect_kw("NULL")?;
                l = Expr::IsNull(Box::new(l), neg);
                continue;
            } else {
                break;
            };
            l = Expr::Bin(op, Box::new(l), Box::new(self.add()?));
        }
        Ok(l)
    }
    fn add(&mut self) -> Result<Expr> {
        let mut l = self.mul()?;
        loop {
            let op = if self.eat_p("+") {
                BinOp::Add
            } else if self.eat_p("-") {
                BinOp::Sub
            } else {
                break;
            };
            l = Expr::Bin(op, Box::new(l), Box::new(self.mul()?));
        }
        Ok(l)
    }
    fn mul(&mut self) -> Result<Expr> {
        let mut l = self.pow()?;
        loop {
            let op = if self.eat_p("*") {
                BinOp::Mul
            } else if self.eat_p("/") {
                BinOp::Div
            } else if self.eat_p("%") {
                BinOp::Mod
            } else {
                break;
            };
            l = Expr::Bin(op, Box::new(l), Box::new(self.pow()?));
        }
        Ok(l)
    }
    fn pow(&mut self) -> Result<Expr> {
        let l = self.unary()?;
        if self.eat_p("^") {
            return Ok(Expr::Bin(BinOp::Pow, Box::new(l), Box::new(self.pow()?)));
        }
        Ok(l)
    }
    fn unary(&mut self) -> Result<Expr> {
        if self.eat_p("-") {
            return Ok(match self.unary()? {
                Expr::Lit(Value::Int(i)) => Expr::Lit(Value::Int(-i)),
                Expr::Lit(Value::Float(f)) => Expr::Lit(Value::Float(-f)),
                e => Expr::Neg(Box::new(e)),
            });
        }
        if self.eat_p("+") {
            return self.unary();
        }
        self.postfix()
    }
    fn postfix(&mut self) -> Result<Expr> {
        let mut e = self.atom()?;
        loop {
            if self.is_p(".") && matches!(self.peek_at(1), Tok::Ident(_)) {
                self.p += 1;
                let k = self.ident()?;
                e = Expr::Prop(Box::new(e), k, u16::MAX);
            } else if self.eat_p("[") {
                if self.eat_p("..") {
                    let hi = self.expr()?;
                    self.expect_p("]")?;
                    e = Expr::Slice(Box::new(e), None, Some(Box::new(hi)));
                    continue;
                }
                let i = self.expr()?;
                if self.eat_p("..") {
                    let hi = if self.is_p("]") { None } else { Some(Box::new(self.expr()?)) };
                    self.expect_p("]")?;
                    e = Expr::Slice(Box::new(e), Some(Box::new(i)), hi);
                } else {
                    self.expect_p("]")?;
                    e = Expr::Index(Box::new(e), Box::new(i));
                }
            } else {
                break;
            }
        }
        Ok(e)
    }
    fn atom(&mut self) -> Result<Expr> {
        match self.next() {
            Tok::Int(i) => Ok(Expr::Lit(Value::Int(i))),
            Tok::Float(f) => Ok(Expr::Lit(Value::Float(f))),
            Tok::Str(s) => Ok(Expr::Lit(Value::str(&s))),
            Tok::Param(p) => Ok(Expr::Param(p)),
            Tok::P("(") => {
                let e = self.expr()?;
                self.expect_p(")")?;
                Ok(e)
            }
            Tok::P("[") => {
                let mut items = Vec::new();
                if !self.is_p("]") {
                    loop {
                        items.push(self.expr()?);
                        if !self.eat_p(",") {
                            break;
                        }
                    }
                }
                self.expect_p("]")?;
                Ok(Expr::List(items))
            }
            Tok::P("{") => {
                self.p -= 1;
                Ok(Expr::Map(self.props()?))
            }
            Tok::Ident(name) => {
                let up = name.to_ascii_uppercase();
                match up.as_str() {
                    "TRUE" => return Ok(Expr::Lit(Value::Bool(true))),
                    "FALSE" => return Ok(Expr::Lit(Value::Bool(false))),
                    "NULL" => return Ok(Expr::Lit(Value::Null)),
                    "CASE" => return self.case(),
                    _ => {}
                }
                // A dotted name followed by "(" is a namespaced function, e.g. vector.cosine(a, b).
                let mut fname = name.clone();
                let mut q = self.p;
                while matches!(self.t[q].0, Tok::P(".")) && matches!(self.t[q + 1].0, Tok::Ident(_)) {
                    if let Tok::Ident(part) = &self.t[q + 1].0 {
                        fname.push('.');
                        fname.push_str(part);
                    }
                    q += 2;
                }
                let is_call = matches!(self.t[q].0, Tok::P("(")) && (q == self.p || self.lookup(&name).is_none());
                if is_call {
                    self.p = q + 1;
                    let lower = fname.to_ascii_lowercase();
                    if let Some((_, kind)) = AGGS.iter().find(|(n, _)| *n == lower) {
                        let Some(idx) = self.aggs else {
                            return Err(Error::Syntax(format!("{lower}() is only allowed in WITH and RETURN")));
                        };
                        self.aggs = None; // no nested aggregates
                        let (kind, distinct, arg) = if *kind == AggKind::Count && self.eat_p("*") {
                            (AggKind::CountStar, false, Expr::Lit(Value::Null))
                        } else {
                            let d = self.eat_kw("DISTINCT");
                            (*kind, d, self.expr()?)
                        };
                        self.expect_p(")")?;
                        self.aggs = Some(idx + 1);
                        return Ok(Expr::Agg(idx, kind, distinct, Box::new(arg)));
                    }
                    let mut args = Vec::new();
                    if !self.is_p(")") {
                        loop {
                            args.push(self.expr()?);
                            if !self.eat_p(",") {
                                break;
                            }
                        }
                    }
                    self.expect_p(")")?;
                    return Ok(Expr::Func(lower, args));
                }
                match self.lookup(&name) {
                    Some(i) => Ok(Expr::Var(i)),
                    None => Err(Error::Syntax(format!("unknown variable {name}"))),
                }
            }
            _ => {
                self.p -= 1;
                self.err("expected an expression")
            }
        }
    }
    fn case(&mut self) -> Result<Expr> {
        let operand = if self.is_kw("WHEN") { None } else { Some(Box::new(self.expr()?)) };
        let mut whens = Vec::new();
        while self.eat_kw("WHEN") {
            let c = self.expr()?;
            self.expect_kw("THEN")?;
            whens.push((c, self.expr()?));
        }
        let els = if self.eat_kw("ELSE") { Some(Box::new(self.expr()?)) } else { None };
        self.expect_kw("END")?;
        Ok(Expr::Case(operand, whens, els))
    }
}
