//! Turns a MATCH clause into an ordered list of steps: where to start, how to expand,
//! and after which step each WHERE condition can be checked.
use super::ast::*;
use crate::store::graph::{Dir, Graph};

pub enum LabelReq {
    Any,
    Is(u16),
    /// The label does not exist in this graph: nothing can match.
    Missing,
}

pub struct CNode {
    pub slot: usize,
    pub label: LabelReq,
    /// `None` = the property name is unknown, so the pattern cannot match.
    pub props: Vec<(Option<u16>, Expr)>,
}

pub struct CRel {
    pub slot: Option<usize>,
    /// `None` = any type. An empty list = a named type that does not exist.
    pub types: Option<Vec<u16>>,
    pub dir: Dir,
    pub props: Vec<(Option<u16>, Expr)>,
    pub hops: Option<(u32, u32)>,
}

pub enum Seek {
    Bound,
    Index(u16, Expr),
    /// `id(n) = <value>`: the node is addressed directly.
    Id(Expr),
    Label(u16),
    All,
    Never,
}

pub enum Step {
    Start { node: CNode, seek: Seek },
    Expand { from: usize, rel: CRel, to: CNode, to_bound: bool, count_tail: bool },
    Shortest { from: usize, rel: CRel, to: usize, path: Option<usize> },
    Path { slot: usize, first: usize, rels: Vec<usize> },
}

pub struct MatchPlan {
    pub steps: Vec<Step>,
    /// Conditions checked right after step `i`.
    pub filters: Vec<Vec<Expr>>,
    /// Conditions that only use variables bound before the clause.
    pub pre: Vec<Expr>,
    /// The whole plan is one unfiltered label scan whose rows are only counted.
    pub count_start: bool,
}

pub fn vars(e: &Expr, out: &mut Vec<usize>) {
    match e {
        Expr::Var(i) => out.push(*i),
        Expr::Lit(_) | Expr::Param(_) => {}
        Expr::Prop(b, ..) | Expr::Not(b) | Expr::Neg(b) | Expr::IsNull(b, _) => vars(b, out),
        Expr::Agg(_, _, _, b) => vars(b, out),
        Expr::Bin(_, a, b) | Expr::Index(a, b) => {
            vars(a, out);
            vars(b, out)
        }
        Expr::List(l) | Expr::Func(_, l) => l.iter().for_each(|x| vars(x, out)),
        Expr::Map(m) => m.iter().for_each(|(_, x)| vars(x, out)),
        Expr::Case(o, w, e) => {
            if let Some(o) = o {
                vars(o, out)
            }
            for (a, b) in w {
                vars(a, out);
                vars(b, out)
            }
            if let Some(e) = e {
                vars(e, out)
            }
        }
        Expr::Slice(a, b, c) => {
            vars(a, out);
            if let Some(b) = b {
                vars(b, out)
            }
            if let Some(c) = c {
                vars(c, out)
            }
        }
    }
}

fn conjuncts(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Bin(BinOp::And, a, b) => {
            conjuncts(a, out);
            conjuncts(b, out)
        }
        other => out.push(other.clone()),
    }
}

fn cnode(g: &Graph, n: &NodePat) -> CNode {
    CNode {
        slot: n.slot,
        label: match &n.label {
            None => LabelReq::Any,
            Some(l) => g.cat.label(l).map(LabelReq::Is).unwrap_or(LabelReq::Missing),
        },
        props: n.props.iter().map(|(k, e)| (g.cat.prop(k), e.clone())).collect(),
    }
}

fn crel(g: &Graph, r: &RelPat, dir: Dir) -> CRel {
    CRel {
        slot: r.slot,
        types: if r.types.is_empty() { None } else { Some(r.types.iter().filter_map(|t| g.cat.etype(t)).collect()) },
        dir,
        props: r.props.iter().map(|(k, e)| (g.cat.prop(k), e.clone())).collect(),
        hops: r.hops,
    }
}

fn flip(d: Dir) -> Dir {
    match d {
        Dir::Out => Dir::In,
        Dir::In => Dir::Out,
        Dir::Both => Dir::Both,
    }
}

/// `count_refs`: set when the rows of this clause are only counted. It lists the variables the
/// rest of the query still reads; every other end-of-path node can then be counted through
/// stored degrees instead of being visited ("leaf" expansions).
pub fn plan_match(g: &Graph, paths: &[PathPat], wher: Option<&Expr>, pre_bound: usize, width: usize, count_refs: Option<&[usize]>) -> MatchPlan {
    let mut bound = vec![false; width.max(pre_bound) + 1];
    for b in bound.iter_mut().take(pre_bound) {
        *b = true;
    }
    let mut conj = Vec::new();
    if let Some(w) = wher {
        conjuncts(w, &mut conj);
    }
    // `var.prop = <expression without variables>` can drive an index seek.
    let mut eqs: Vec<(usize, String, Expr)> = Vec::new();
    for c in &conj {
        if let Expr::Bin(BinOp::Eq, a, b) = c {
            for (l, r) in [(a, b), (b, a)] {
                if let Expr::Prop(base, name, _) = l.as_ref() {
                    if let Expr::Var(s) = base.as_ref() {
                        let mut vs = Vec::new();
                        vars(r, &mut vs);
                        if vs.is_empty() {
                            eqs.push((*s, name.clone(), r.as_ref().clone()));
                        }
                    }
                }
            }
        }
    }
    // `id(var) = <expression without variables>` addresses the node directly.
    let mut ideqs: Vec<(usize, Expr)> = Vec::new();
    for c in &conj {
        if let Expr::Bin(BinOp::Eq, a, b) = c {
            for (l, r) in [(a, b), (b, a)] {
                if let Expr::Func(name, args) = l.as_ref() {
                    if let (true, [Expr::Var(s)]) = (name.eq_ignore_ascii_case("id"), args.as_slice()) {
                        let mut vs = Vec::new();
                        vars(r, &mut vs);
                        if vs.is_empty() {
                            ideqs.push((*s, r.as_ref().clone()));
                        }
                    }
                }
            }
        }
    }
    let mut leafable: Vec<usize> = Vec::new();
    if let Some(refs) = count_refs {
        let mut in_where = Vec::new();
        for c in &conj {
            vars(c, &mut in_where);
        }
        let uses = |slot: usize| paths.iter().map(|p| p.nodes.iter().filter(|n| n.slot == slot).count()).sum::<usize>();
        for p in paths.iter().filter(|p| !p.rels.is_empty() && !p.shortest && p.var.is_none()) {
            for (n, r) in [(&p.nodes[0], &p.rels[0]), (&p.nodes[p.nodes.len() - 1], &p.rels[p.rels.len() - 1])] {
                if n.slot >= pre_bound && n.props.is_empty() && !refs.contains(&n.slot) && !in_where.contains(&n.slot) && uses(n.slot) == 1 && r.slot.is_none() && r.props.is_empty() && r.hops.is_none() && r.dir != Dir::Both {
                    leafable.push(n.slot);
                }
            }
        }
    }
    let seek_of = |n: &NodePat, bound: &[bool]| -> (Seek, f64) {
        if bound[n.slot] {
            return (Seek::Bound, 0.0);
        }
        if let Some((_, e)) = ideqs.iter().find(|(s, _)| *s == n.slot) {
            return (Seek::Id(e.clone()), 0.5);
        }
        let label = match &n.label {
            Some(l) => match g.cat.label(l) {
                Some(id) => Some(id),
                None => return (Seek::Never, 0.0),
            },
            None => None,
        };
        let Some(l) = label else { return (Seek::All, g.live_nodes as f64 + 1e6) };
        let n_live = g.label_live.get(l as usize).copied().unwrap_or(0) as f64;
        let mut filtered = !n.props.is_empty();
        for (k, e) in n.props.iter().map(|(k, e)| (k, e)).chain(eqs.iter().filter(|(s, ..)| *s == n.slot).map(|(_, k, e)| (k, e))) {
            filtered = true;
            if let Some(p) = g.cat.prop(k) {
                if g.cat.has_lookup(l, p) {
                    return (Seek::Index(p, e.clone()), 1.0);
                }
            }
        }
        (Seek::Label(l), if filtered { n_live / 10.0 + 2.0 } else { n_live + 2.0 })
    };

    let mut steps: Vec<Step> = Vec::new();
    let mut filters: Vec<Vec<Expr>> = Vec::new();
    let mut pre = Vec::new();
    let mut done = vec![false; conj.len()];
    for (i, c) in conj.iter().enumerate() {
        let mut vs = Vec::new();
        vars(c, &mut vs);
        if vs.iter().all(|v| *v < pre_bound) {
            pre.push(c.clone());
            done[i] = true;
        }
    }
    let attach = |bound: &[bool], done: &mut Vec<bool>| -> Vec<Expr> {
        let mut out = Vec::new();
        for (i, c) in conj.iter().enumerate() {
            if done[i] {
                continue;
            }
            let mut vs = Vec::new();
            vars(c, &mut vs);
            if vs.iter().all(|v| bound.get(*v).copied().unwrap_or(false)) {
                out.push(c.clone());
                done[i] = true;
            }
        }
        out
    };

    for p in paths {
        if p.shortest {
            for n in [&p.nodes[0], &p.nodes[1]] {
                let (seek, _) = seek_of(n, &bound);
                steps.push(Step::Start { node: cnode(g, n), seek });
                bound[n.slot] = true;
                filters.push(attach(&bound, &mut done));
            }
            let rel = crel(g, &p.rels[0], p.rels[0].dir);
            if let Some(s) = rel.slot {
                bound[s] = true;
            }
            if let Some(s) = p.var {
                bound[s] = true;
            }
            steps.push(Step::Shortest { from: p.nodes[0].slot, rel, to: p.nodes[1].slot, path: p.var });
            filters.push(attach(&bound, &mut done));
            continue;
        }
        let mut best = 0;
        let mut best_cost = f64::MAX;
        for (i, n) in p.nodes.iter().enumerate() {
            let (_, mut cost) = seek_of(n, &bound);
            // Starting from a node that could be a leaf would force walking its edges.
            if leafable.contains(&n.slot) {
                cost = cost * 4.0 + 1.0;
            }
            if cost < best_cost {
                best_cost = cost;
                best = i;
            }
        }
        let (seek, _) = seek_of(&p.nodes[best], &bound);
        steps.push(Step::Start { node: cnode(g, &p.nodes[best]), seek });
        bound[p.nodes[best].slot] = true;
        filters.push(attach(&bound, &mut done));
        let order: Vec<(usize, usize, usize, bool)> = (best..p.rels.len()).map(|i| (i, i, i + 1, false)).chain((0..best).rev().map(|i| (i, i + 1, i, true))).collect();
        for (ri, from, to, rev) in order {
            let r = &p.rels[ri];
            let rel = crel(g, r, if rev { flip(r.dir) } else { r.dir });
            let to_n = &p.nodes[to];
            let to_bound = bound[to_n.slot];
            if let Some(s) = rel.slot {
                bound[s] = true;
            }
            bound[to_n.slot] = true;
            steps.push(Step::Expand { from: p.nodes[from].slot, rel, to: cnode(g, to_n), to_bound, count_tail: false });
            filters.push(attach(&bound, &mut done));
        }
        if let Some(s) = p.var {
            bound[s] = true;
            steps.push(Step::Path { slot: s, first: p.nodes[0].slot, rels: p.rels.iter().filter_map(|r| r.slot).collect() });
            filters.push(attach(&bound, &mut done));
        }
    }
    // Anything left (it should not happen) is checked at the end.
    if let Some(last) = filters.last_mut() {
        for (i, c) in conj.iter().enumerate() {
            if !done[i] {
                last.push(c.clone());
            }
        }
    }
    let mut plan = MatchPlan { steps, filters, pre, count_start: false };
    if let Some(refs) = count_refs {
        // A suffix of leaf expansions: nothing after them needs their rows.
        // (from, direction, type) of the leaves marked so far.
        let mut marked: Vec<(usize, Dir, Option<u16>)> = Vec::new();
        for i in (0..plan.steps.len()).rev() {
            // Two leaves of one node in one direction must cover the same edges (then the second
            // has one edge less) or disjoint edges. "Any type" next to another leaf is neither.
            if let Step::Expand { from, rel, .. } = &plan.steps[i] {
                let ty = rel.types.as_ref().and_then(|t| t.first().copied());
                if marked.iter().any(|(f, d, t)| f == from && *d == rel.dir && (t.is_none() || ty.is_none())) {
                    break;
                }
            }
            let ok = match &plan.steps[i] {
                Step::Expand { rel, to, to_bound, .. } => !*to_bound && leafable.contains(&to.slot) && !matches!(to.label, LabelReq::Missing) && to.props.is_empty() && rel.slot.is_none() && rel.props.is_empty() && rel.hops.is_none() && rel.dir != Dir::Both && rel.types.as_ref().map(|t| t.len() == 1).unwrap_or(true) && plan.filters[i].is_empty(),
                _ => false,
            };
            if !ok {
                break;
            }
            if let Step::Expand { count_tail, from, rel, .. } = &mut plan.steps[i] {
                *count_tail = true;
                marked.push((*from, rel.dir, rel.types.as_ref().and_then(|t| t.first().copied())));
            }
        }
        if plan.steps.len() == 1 && plan.pre.is_empty() && plan.filters[0].is_empty() {
            if let Step::Start { node, seek: Seek::Label(_) | Seek::All } = &plan.steps[0] {
                plan.count_start = node.props.is_empty() && node.slot >= pre_bound && !refs.contains(&node.slot);
            }
        }
    }
    plan
}
