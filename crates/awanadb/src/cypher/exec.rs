//! Query execution. Reading clauses stream rows depth-first with no intermediate tables;
//! projections (WITH / RETURN) and writing clauses are the only points where rows are collected.
use super::ast::*;
use super::expr::{Env, Params};
use super::plan::*;
use crate::error::{q, Error, Result};
use crate::store::graph::{Dir, Graph};
use crate::store::wal::Props;
use crate::value::{EdgeProps, EdgeVal, Key, NodeId, Value};
use ahash::{AHashMap, AHashSet};
use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default, Debug, Clone)]
pub struct WriteStats {
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub edges_created: u64,
    pub edges_deleted: u64,
    pub props_set: u64,
}

#[derive(Default, Debug)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub stats: WriteStats,
    pub checkpoint: bool,
}

type Row = Vec<Value>;
/// (src, type, dst, discriminator) of an edge already walked in the current MATCH.
type Used = (NodeId, u16, NodeId, u64);

enum CClause<'q> {
    Match { plan: MatchPlan, optional: bool, new_slots: &'q [usize] },
    Unwind { expr: &'q Expr, slot: usize },
    Call { name: &'q str, args: &'q [Expr], yields: &'q [(String, usize)], wher: Option<&'q Expr> },
}

struct Run<'a> {
    env: Env<'a>,
    width: usize,
    /// How many identical rows the current emission stands for (degree shortcut).
    mult: Cell<u64>,
    deadline: Option<Instant>,
    ticks: Cell<u32>,
    /// Row range of the first scan, when the query is split across threads.
    range: (u64, u64),
}

/// How many threads one aggregation query may use (0 = decide from the machine).
pub static PARALLELISM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn threads() -> usize {
    match PARALLELISM.load(std::sync::atomic::Ordering::Relaxed) {
        0 => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8),
        n => n,
    }
}

/// Collects grouped aggregates; one per thread, merged at the end.
struct AggSink<'p> {
    p: &'p Projection,
    specs: Vec<Option<(AggKind, bool, &'p Expr)>>,
    key_items: Vec<usize>,
    pure_count: bool,
    /// All aggregates are counts of always-present variables, so rows may arrive pre-multiplied.
    count_mode: bool,
    total: u64,
    /// Groups keyed by a single node skip building a generic key.
    by_node: AHashMap<u64, usize>,
    by_owner: AHashMap<u64, usize>,
    index: AHashMap<Key, usize>,
    groups: Vec<(Vec<Agg>, Row, Vec<Value>)>,
}

impl<'p> AggSink<'p> {
    fn new(p: &'p Projection, count_mode: bool) -> AggSink<'p> {
        let mut specs: Vec<Option<(AggKind, bool, &Expr)>> = vec![None; p.n_aggs];
        for e in p.items.iter().map(|(e, _)| e).chain(p.order.iter().map(|(e, _)| e)) {
            collect_aggs(e, &mut specs);
        }
        let key_items: Vec<usize> = (0..p.items.len()).filter(|i| !has_agg(&p.items[*i].0)).collect();
        let pure_count = key_items.is_empty() && p.items.len() == 1 && matches!(p.items[0].0, Expr::Agg(_, AggKind::CountStar, ..)) && p.order.is_empty();
        AggSink { p, specs, key_items, pure_count, count_mode, total: 0, by_node: AHashMap::new(), by_owner: AHashMap::new(), index: AHashMap::new(), groups: Vec::new() }
    }
    fn fresh(&self) -> Vec<Agg> {
        self.specs.iter().map(|s| Agg::new(s.as_ref().map(|x| (x.0, x.1)))).collect()
    }
    fn group(&mut self, key: Vec<Value>, first: &Row) -> usize {
        if let [Value::Node(n)] = key.as_slice() {
            if let Some(i) = self.by_node.get(&n.0) {
                return *i;
            }
            self.by_node.insert(n.0, self.groups.len());
        } else {
            if let Some(i) = self.index.get(&Key(key.clone())) {
                return *i;
            }
            self.index.insert(Key(key.clone()), self.groups.len());
        }
        let aggs = self.fresh();
        self.groups.push((aggs, first.clone(), key));
        self.groups.len() - 1
    }
    fn accept(&mut self, run: &Run, g: &Graph, r: &Row) -> Result<bool> {
        if self.pure_count {
            self.total += run.mult.get();
            return Ok(true);
        }
        let gi = if self.key_items.len() == 1 {
            // Look up before allocating a key: most rows land in an existing group.
            let e = &self.p.items[self.key_items[0]].0;
            // `node.property` as the key: remember the group of each node, so the property is
            // read once per node instead of once per row.
            let owner = match e {
                Expr::Prop(b, ..) => match b.as_ref() {
                    Expr::Var(i) => match r.get(*i) {
                        Some(Value::Node(n)) => Some(n.0),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            };
            match owner.and_then(|n| self.by_owner.get(&n).copied()) {
                Some(gi) => gi,
                None => {
                    let v = run.env.eval(g, e, r)?;
                    let gi = match &v {
                        Value::Node(n) if self.by_node.contains_key(&n.0) => self.by_node[&n.0],
                        _ => self.group(vec![v], r),
                    };
                    if let Some(n) = owner {
                        self.by_owner.insert(n, gi);
                    }
                    gi
                }
            }
        } else {
            let mut key = Vec::with_capacity(self.key_items.len());
            for i in &self.key_items {
                key.push(run.env.eval(g, &self.p.items[*i].0, r)?);
            }
            self.group(key, r)
        };
        for ai in 0..self.specs.len() {
            if let Some((kind, _, arg)) = self.specs[ai] {
                if self.count_mode {
                    // Every aggregate is a plain count; leaves report how many rows this one stands for.
                    self.groups[gi].0[ai].n += run.mult.get();
                    continue;
                }
                let v = if kind == AggKind::CountStar { Value::Null } else { run.env.eval(g, arg, r)? };
                self.groups[gi].0[ai].add(v);
            }
        }
        Ok(true)
    }
    fn merge(&mut self, other: AggSink<'p>) {
        self.total += other.total;
        for (aggs, first, key) in other.groups {
            let gi = self.group(key, &first);
            for (mine, theirs) in self.groups[gi].0.iter_mut().zip(aggs) {
                mine.merge(theirs);
            }
        }
    }
}

/// Marks a leaf expansion in the list of used edges (`LEAF` = outgoing, `LEAF - 1` = incoming).
const LEAF: u64 = u64::MAX - 1;

fn disc(p: &EdgeProps) -> u64 {
    match p {
        EdgeProps::Base(_, pos) => *pos,
        EdgeProps::Delta(a) => Arc::as_ptr(a) as u64,
        EdgeProps::None => u64::MAX,
    }
}

type K<'k> = dyn FnMut(&mut Row, &mut Vec<Used>) -> Result<bool> + 'k;

impl<'a> Run<'a> {
    #[inline]
    fn tick(&self) -> Result<()> {
        let t = self.ticks.get().wrapping_add(1);
        self.ticks.set(t);
        if t % 8192 == 0 {
            if let Some(d) = self.deadline {
                if Instant::now() > d {
                    return q("query timed out");
                }
            }
        }
        Ok(())
    }

    fn node_ok(&self, g: &Graph, n: &CNode, id: NodeId, row: &Row) -> Result<bool> {
        match n.label {
            LabelReq::Is(l) if id.label() != l => return Ok(false),
            LabelReq::Missing => return Ok(false),
            _ => {}
        }
        for (p, e) in &n.props {
            let Some(p) = p else { return Ok(false) };
            if g.prop(id, *p).eq3(&self.env.eval(g, e, row)?) != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn pass(&self, g: &Graph, fs: &[Expr], row: &Row) -> Result<bool> {
        for f in fs {
            if !self.env.truthy(g, f, row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn steps(&self, g: &Graph, plan: &MatchPlan, si: usize, row: &mut Row, used: &mut Vec<Used>, base: usize, k: &mut K) -> Result<bool> {
        if si == plan.steps.len() {
            return k(row, used);
        }
        match &plan.steps[si] {
            Step::Start { node, seek } => {
                let slot = node.slot;
                let visit = |id: NodeId, row: &mut Row, used: &mut Vec<Used>, k: &mut K| -> Result<bool> {
                    self.tick()?;
                    if !self.node_ok(g, node, id, row)? {
                        return Ok(true);
                    }
                    let old = std::mem::replace(&mut row[slot], Value::Node(id));
                    let c = if self.pass(g, &plan.filters[si], row)? { self.steps(g, plan, si + 1, row, used, base, k)? } else { true };
                    row[slot] = old;
                    Ok(c)
                };
                match seek {
                    Seek::Never => Ok(true),
                    Seek::Bound => match row[slot] {
                        Value::Node(id) => {
                            if self.node_ok(g, node, id, row)? && self.pass(g, &plan.filters[si], row)? {
                                self.steps(g, plan, si + 1, row, used, base, k)
                            } else {
                                Ok(true)
                            }
                        }
                        _ => Ok(true),
                    },
                    Seek::Id(e) => match self.env.eval(g, e, row)? {
                        Value::Int(i) if i >= 0 && g.alive(NodeId(i as u64)) => visit(NodeId(i as u64), row, used, k),
                        Value::Node(id) if g.alive(id) => visit(id, row, used, k),
                        _ => Ok(true),
                    },
                    Seek::Index(p, e) => {
                        let LabelReq::Is(l) = node.label else { return Ok(true) };
                        let v = self.env.eval(g, e, row)?;
                        let mut ids = Vec::new();
                        g.lookup(l, *p, &v, &mut |id| {
                            ids.push(id);
                            true
                        });
                        for id in ids {
                            if !visit(id, row, used, k)? {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }
                    Seek::Label(_) | Seek::All => {
                        // Counting a whole label needs no scan.
                        if plan.count_start {
                            let n = match seek {
                                Seek::Label(l) => g.label_live.get(*l as usize).copied().unwrap_or(0),
                                _ => g.live_nodes,
                            };
                            let prev = self.mult.get();
                            self.mult.set(prev.saturating_mul(n));
                            let c = if n > 0 { k(row, used)? } else { true };
                            self.mult.set(prev);
                            return Ok(c);
                        }
                        let labels: Vec<u16> = match seek {
                            Seek::Label(l) => vec![*l],
                            _ => (0..g.cat.labels.len() as u16).collect(),
                        };
                        let mut err = None;
                        for l in labels {
                            let cont = g.scan(l, &mut |id| match visit(id, row, used, k) {
                                Ok(c) => c,
                                Err(e) => {
                                    err = Some(e);
                                    false
                                }
                            });
                            if let Some(e) = err {
                                return Err(e);
                            }
                            if !cont {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }
                }
            }
            Step::Expand { from, rel, to, to_bound, count_tail } => {
                let Value::Node(src) = row[*from] else { return Ok(true) };
                if let Some((lo, hi)) = rel.hops {
                    let mut trail: Vec<Value> = Vec::new();
                    return self.var_expand(g, plan, si, row, used, base, k, src, 0, lo, hi, &mut trail);
                }
                let dirs: &[Dir] = match rel.dir {
                    Dir::Out => &[Dir::Out],
                    Dir::In => &[Dir::In],
                    Dir::Both => &[Dir::Out, Dir::In],
                };
                let any = [None];
                let named: Vec<Option<u16>>;
                let types: &[Option<u16>] = match &rel.types {
                    None => &any,
                    Some(ts) => {
                        named = ts.iter().map(|t| Some(*t)).collect();
                        &named
                    }
                };
                // The degree shortcut needs every neighbour to satisfy the label, which is known
                // when the adjacency holds a single label.
                let label_free = match to.label {
                    LabelReq::Is(l) => rel.types.is_some() && types.iter().all(|t| g.nbr_single_label(t.unwrap(), rel.dir, src.label()).map(|x| x == l).unwrap_or(g.degree(src, rel.dir, *t) == 0)),
                    _ => true,
                };
                // A self-loop can be picked by two expansions of the same node; such nodes are walked.
                if *count_tail && label_free && !g.has_self_loop(src) {
                    // A leaf: only the number of edges matters, so read it from the stored degrees.
                    // An earlier leaf from the same node over the same edges used one of them;
                    // opposite directions can only collide on a self-loop, which takes the slow path.
                    let leaf_ty = types[0].unwrap_or(u16::MAX);
                    let marker = LEAF - (rel.dir == Dir::In) as u64;
                    let mut n = 0u64;
                    for ty in types {
                        n += g.degree(src, rel.dir, *ty);
                    }
                    let mut exact = true;
                    for u in &used[base..] {
                        if u.3 == LEAF || u.3 == LEAF - 1 {
                            if u.0 != src {
                                continue;
                            }
                            let overlap = u.1 == leaf_ty || u.1 == u16::MAX || leaf_ty == u16::MAX;
                            if u.3 == marker {
                                if u.1 == leaf_ty {
                                    n = n.saturating_sub(1);
                                } else if overlap {
                                    exact = false;
                                }
                            } else if overlap && g.has_self_loop(src) {
                                exact = false;
                            }
                        } else {
                            let hit = if rel.dir == Dir::Out { u.0 == src } else { u.2 == src };
                            if hit && types.iter().any(|t| t.map(|t| t == u.1).unwrap_or(true)) {
                                n = n.saturating_sub(1);
                            }
                        }
                    }
                    if exact {
                        if n == 0 {
                            return Ok(true);
                        }
                        let prev = self.mult.get();
                        self.mult.set(prev.saturating_mul(n));
                        used.push((src, leaf_ty, src, marker));
                        let c = self.steps(g, plan, si + 1, row, used, base, k);
                        used.pop();
                        self.mult.set(prev);
                        return c;
                    }
                }
                let mut err = None;
                for &dir in dirs {
                    for ty in types {
                        let cont = g.edges(src, dir, *ty, &mut |t, other, ep| {
                            if dir == Dir::In && rel.dir == Dir::Both && other == src {
                                return true; // a self-loop was already seen going out
                            }
                            match self.on_edge(g, plan, si, row, used, base, k, src, dir, t, other, ep, rel, to, *to_bound) {
                                Ok(c) => c,
                                Err(e) => {
                                    err = Some(e);
                                    false
                                }
                            }
                        });
                        if let Some(e) = err {
                            return Err(e);
                        }
                        if !cont {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Step::Shortest { from, rel, to, path } => {
                let (Value::Node(a), Value::Node(b)) = (&row[*from], &row[*to]) else { return Ok(true) };
                let (a, b) = (*a, *b);
                let (lo, hi) = rel.hops.unwrap_or((1, 1));
                let Some(p) = self.bfs(g, a, b, rel, lo, hi)? else { return Ok(true) };
                let old_r = rel.slot.map(|s| std::mem::replace(&mut row[s], Value::List(p.iter().skip(1).step_by(2).cloned().collect())));
                let old_p = path.map(|s| std::mem::replace(&mut row[s], Value::Path(p)));
                let c = if self.pass(g, &plan.filters[si], row)? { self.steps(g, plan, si + 1, row, used, base, k)? } else { true };
                if let (Some(s), Some(o)) = (rel.slot, old_r) {
                    row[s] = o;
                }
                if let (Some(s), Some(o)) = (*path, old_p) {
                    row[s] = o;
                }
                Ok(c)
            }
            Step::Path { slot, first, rels } => {
                let Value::Node(mut cur) = row[*first] else { return Ok(true) };
                let mut p = vec![Value::Node(cur)];
                for r in rels {
                    let es: Vec<Value> = match &row[*r] {
                        Value::List(l) => l.clone(),
                        e @ Value::Edge(_) => vec![e.clone()],
                        _ => vec![],
                    };
                    for e in es {
                        if let Value::Edge(ev) = &e {
                            cur = if ev.src == cur { ev.dst } else { ev.src };
                            p.push(e.clone());
                            p.push(Value::Node(cur));
                        }
                    }
                }
                let old = std::mem::replace(&mut row[*slot], Value::Path(p));
                let c = if self.pass(g, &plan.filters[si], row)? { self.steps(g, plan, si + 1, row, used, base, k)? } else { true };
                row[*slot] = old;
                Ok(c)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_edge(&self, g: &Graph, plan: &MatchPlan, si: usize, row: &mut Row, used: &mut Vec<Used>, base: usize, k: &mut K, src: NodeId, dir: Dir, t: u16, other: NodeId, ep: EdgeProps, rel: &CRel, to: &CNode, to_bound: bool) -> Result<bool> {
        self.tick()?;
        if to_bound {
            match row[to.slot] {
                Value::Node(x) if x == other => {}
                _ => return Ok(true),
            }
        }
        if let LabelReq::Is(l) = to.label {
            if other.label() != l {
                return Ok(true);
            }
        }
        let (s, d) = if dir == Dir::Out { (src, other) } else { (other, src) };
        let key = (s, t, d, disc(&ep));
        if used.len() > base && used[base..].contains(&key) {
            return Ok(true);
        }
        if !self.node_ok(g, to, other, row)? {
            return Ok(true);
        }
        let need_edge = rel.slot.is_some() || !rel.props.is_empty();
        let ev = if need_edge { Some(EdgeVal { src: s, dst: d, ty: t, props: ep }) } else { None };
        if let Some(ev) = &ev {
            for (p, e) in &rel.props {
                let Some(p) = p else { return Ok(true) };
                if g.edge_prop(ev, *p).eq3(&self.env.eval(g, e, row)?) != Some(true) {
                    return Ok(true);
                }
            }
        }
        let old_n = if to_bound { None } else { Some(std::mem::replace(&mut row[to.slot], Value::Node(other))) };
        let old_r = match (rel.slot, ev) {
            (Some(rs), Some(ev)) => Some(std::mem::replace(&mut row[rs], Value::Edge(Box::new(ev)))),
            _ => None,
        };
        used.push(key);
        let c = if self.pass(g, &plan.filters[si], row)? { self.steps(g, plan, si + 1, row, used, base, k)? } else { true };
        used.pop();
        if let Some(o) = old_n {
            row[to.slot] = o;
        }
        if let (Some(rs), Some(o)) = (rel.slot, old_r) {
            row[rs] = o;
        }
        Ok(c)
    }

    #[allow(clippy::too_many_arguments)]
    fn var_expand(&self, g: &Graph, plan: &MatchPlan, si: usize, row: &mut Row, used: &mut Vec<Used>, base: usize, k: &mut K, cur: NodeId, depth: u32, lo: u32, hi: u32, trail: &mut Vec<Value>) -> Result<bool> {
        let Step::Expand { rel, to, to_bound, .. } = &plan.steps[si] else { unreachable!() };
        if depth >= lo {
            let ok = (!*to_bound || matches!(row[to.slot], Value::Node(x) if x == cur)) && self.node_ok(g, to, cur, row)?;
            if ok {
                let old_n = if *to_bound { None } else { Some(std::mem::replace(&mut row[to.slot], Value::Node(cur))) };
                let old_r = rel.slot.map(|rs| std::mem::replace(&mut row[rs], Value::List(trail.clone())));
                let c = if self.pass(g, &plan.filters[si], row)? { self.steps(g, plan, si + 1, row, used, base, k)? } else { true };
                if let Some(o) = old_n {
                    row[to.slot] = o;
                }
                if let (Some(rs), Some(o)) = (rel.slot, old_r) {
                    row[rs] = o;
                }
                if !c {
                    return Ok(false);
                }
            }
        }
        if depth >= hi {
            return Ok(true);
        }
        let dirs: &[Dir] = match rel.dir {
            Dir::Out => &[Dir::Out],
            Dir::In => &[Dir::In],
            Dir::Both => &[Dir::Out, Dir::In],
        };
        let mut next: Vec<(Used, EdgeProps, NodeId)> = Vec::new();
        for &dir in dirs {
            let mut each = |ty: Option<u16>| {
                g.edges(cur, dir, ty, &mut |t, other, ep| {
                    if dir == Dir::In && rel.dir == Dir::Both && other == cur {
                        return true;
                    }
                    let (s, d) = if dir == Dir::Out { (cur, other) } else { (other, cur) };
                    next.push(((s, t, d, disc(&ep)), ep, other));
                    true
                });
            };
            match &rel.types {
                None => each(None),
                Some(ts) => ts.iter().for_each(|t| each(Some(*t))),
            }
        }
        for (key, ep, other) in next {
            self.tick()?;
            if used[base..].contains(&key) {
                continue;
            }
            let ev = EdgeVal { src: key.0, dst: key.2, ty: key.1, props: ep };
            let mut ok = true;
            for (p, e) in &rel.props {
                match p {
                    Some(p) if g.edge_prop(&ev, *p).eq3(&self.env.eval(g, e, row)?) == Some(true) => {}
                    _ => ok = false,
                }
            }
            if !ok {
                continue;
            }
            used.push(key);
            trail.push(Value::Edge(Box::new(ev)));
            let c = self.var_expand(g, plan, si, row, used, base, k, other, depth + 1, lo, hi, trail)?;
            trail.pop();
            used.pop();
            if !c {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Breadth-first shortest path from `a` to `b`; returns `[node, edge, node, ...]`.
    fn bfs(&self, g: &Graph, a: NodeId, b: NodeId, rel: &CRel, lo: u32, hi: u32) -> Result<Option<Vec<Value>>> {
        if a == b {
            return Ok(if lo == 0 { Some(vec![Value::Node(a)]) } else { None });
        }
        let mut prev: AHashMap<NodeId, (NodeId, EdgeVal)> = AHashMap::new();
        let mut frontier = vec![a];
        let dirs: &[Dir] = match rel.dir {
            Dir::Out => &[Dir::Out],
            Dir::In => &[Dir::In],
            Dir::Both => &[Dir::Out, Dir::In],
        };
        let types: Vec<Option<u16>> = match &rel.types {
            None => vec![None],
            Some(ts) => ts.iter().map(|t| Some(*t)).collect(),
        };
        let mut found = false;
        'outer: for _ in 0..hi {
            let mut next = Vec::new();
            for &cur in &frontier {
                self.tick()?;
                for &dir in dirs {
                    for ty in &types {
                        g.edges(cur, dir, *ty, &mut |t, other, ep| {
                            if other != a && !prev.contains_key(&other) {
                                let (s, d) = if dir == Dir::Out { (cur, other) } else { (other, cur) };
                                prev.insert(other, (cur, EdgeVal { src: s, dst: d, ty: t, props: ep }));
                                next.push(other);
                            }
                            other != b
                        });
                        if prev.contains_key(&b) {
                            found = true;
                            break 'outer;
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        if !found {
            return Ok(None);
        }
        let mut rev = vec![Value::Node(b)];
        let mut cur = b;
        while cur != a {
            let (p, e) = prev.remove(&cur).unwrap();
            rev.push(Value::Edge(Box::new(e)));
            rev.push(Value::Node(p));
            cur = p;
        }
        rev.reverse();
        Ok(Some(rev))
    }

    fn stream(&self, g: &Graph, cl: &[CClause], ci: usize, row: &mut Row, used: &mut Vec<Used>, sink: &mut dyn FnMut(&mut Row) -> Result<bool>) -> Result<bool> {
        if ci == cl.len() {
            return sink(row);
        }
        match &cl[ci] {
            CClause::Match { plan, optional, new_slots } => {
                if !self.pass(g, &plan.pre, row)? {
                    if !*optional {
                        return Ok(true);
                    }
                    for s in new_slots.iter() {
                        row[*s] = Value::Null;
                    }
                    return self.stream(g, cl, ci + 1, row, used, sink);
                }
                let base = used.len();
                let mut matched = false;
                let c = self.steps(g, plan, 0, row, used, base, &mut |row, used| {
                    matched = true;
                    self.stream(g, cl, ci + 1, row, used, sink)
                })?;
                if !c {
                    return Ok(false);
                }
                if *optional && !matched {
                    for s in new_slots.iter() {
                        row[*s] = Value::Null;
                    }
                    return self.stream(g, cl, ci + 1, row, used, sink);
                }
                Ok(true)
            }
            CClause::Unwind { expr, slot } => {
                let items = match self.env.eval(g, expr, row)? {
                    Value::List(l) => l,
                    Value::Null => vec![],
                    v => vec![v],
                };
                for it in items {
                    let old = std::mem::replace(&mut row[*slot], it);
                    let c = self.stream(g, cl, ci + 1, row, used, sink)?;
                    row[*slot] = old;
                    if !c {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            CClause::Call { name, args, yields, wher } => {
                let mut a = Vec::with_capacity(args.len());
                for x in args.iter() {
                    a.push(self.env.eval(g, x, row)?);
                }
                let (cols, out) = crate::procs::call(g, name, a)?;
                let mut map = Vec::with_capacity(yields.len());
                for (f, slot) in yields.iter() {
                    match cols.iter().position(|c| c == f) {
                        Some(i) => map.push((i, *slot)),
                        None => return q(format!("{name} does not yield {f}; it yields {}", cols.join(", "))),
                    }
                }
                for r in out {
                    let old: Vec<Value> = map.iter().map(|(i, s)| std::mem::replace(&mut row[*s], r[*i].clone())).collect();
                    let c = match wher {
                        Some(w) if !self.env.truthy(g, w, row)? => true,
                        _ => self.stream(g, cl, ci + 1, row, used, sink)?,
                    };
                    for ((_, s), o) in map.iter().zip(old) {
                        row[*s] = o;
                    }
                    if !c {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    /// `stream`, with the first clause's scan limited to `self.range`.
    fn stream_split(&self, g: &Graph, cl: &[CClause], row: &mut Row, used: &mut Vec<Used>, sink: &mut dyn FnMut(&mut Row) -> Result<bool>) -> Result<bool> {
        let CClause::Match { plan, .. } = &cl[0] else { return self.stream(g, cl, 0, row, used, sink) };
        let base = used.len();
        self.steps_split(g, plan, row, used, base, &mut |row, used| self.stream(g, cl, 1, row, used, sink))
    }

    fn steps_split(&self, g: &Graph, plan: &MatchPlan, row: &mut Row, used: &mut Vec<Used>, base: usize, k: &mut K) -> Result<bool> {
        let Step::Start { node, seek: Seek::Label(l) } = &plan.steps[0] else { return self.steps(g, plan, 0, row, used, base, k) };
        let slot = node.slot;
        let mut err = None;
        let cont = g.scan_range(*l, self.range.0, self.range.1, &mut |id| {
            let r = (|| -> Result<bool> {
                self.tick()?;
                if !self.node_ok(g, node, id, row)? {
                    return Ok(true);
                }
                let old = std::mem::replace(&mut row[slot], Value::Node(id));
                let c = if self.pass(g, &plan.filters[0], row)? { self.steps(g, plan, 1, row, used, base, k)? } else { true };
                row[slot] = old;
                Ok(c)
            })();
            match r {
                Ok(c) => c,
                Err(e) => {
                    err = Some(e);
                    false
                }
            }
        });
        match err {
            Some(e) => Err(e),
            None => Ok(cont),
        }
    }

    /// Runs the streaming clauses over every input row and applies the projection.
    fn part(&self, g: &Graph, cl: &[CClause], proj: Option<&Projection>, input: Vec<Row>, count_mode: bool) -> Result<Vec<Row>> {
        let mut used: Vec<Used> = Vec::new();
        let Some(p) = proj else {
            let mut out = Vec::new();
            for mut row in input {
                self.stream(g, cl, 0, &mut row, &mut used, &mut |r| {
                    out.push(r.clone());
                    Ok(true)
                })?;
            }
            return Ok(out);
        };
        let limit = match &p.limit {
            Some(e) => Some(self.env.eval(g, e, &[])?.as_i64().ok_or_else(|| Error::Query("LIMIT needs a number".into()))?.max(0) as usize),
            None => None,
        };
        let skip = match &p.skip {
            Some(e) => self.env.eval(g, e, &[])?.as_i64().ok_or_else(|| Error::Query("SKIP needs a number".into()))?.max(0) as usize,
            None => 0,
        };
        let w = p.in_width;
        // (sort keys, projected values)
        let mut out: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
        let ext = |row: &Row, vals: &[Value]| -> Row {
            let mut e: Row = row[..w.min(row.len())].to_vec();
            e.resize(w, Value::Null);
            e.extend_from_slice(vals);
            e
        };

        if p.n_aggs == 0 {
            let mut seen: AHashSet<Key> = AHashSet::new();
            let stop_at = if p.order.is_empty() { limit.map(|l| l + skip) } else { None };
            for mut row in input {
                let c = self.stream(g, cl, 0, &mut row, &mut used, &mut |r| {
                    let mut vals = Vec::with_capacity(p.items.len());
                    for (e, _) in &p.items {
                        vals.push(self.env.eval(g, e, r)?);
                    }
                    if p.distinct && !seen.insert(Key(vals.clone())) {
                        return Ok(true);
                    }
                    let mut keys = Vec::new();
                    if !p.order.is_empty() {
                        let e = ext(r, &vals);
                        for (o, _) in &p.order {
                            keys.push(self.env.eval(g, o, &e)?);
                        }
                    }
                    out.push((keys, vals));
                    Ok(stop_at.map(|s| out.len() < s).unwrap_or(true))
                })?;
                if !c {
                    break;
                }
            }
        } else {
            let mut sink = AggSink::new(p, count_mode);
            let pure_count = sink.pure_count;
            let key_items = sink.key_items.clone();
            let specs = sink.specs.clone();
            // A big label scan feeding an aggregate is split across threads: each thread scans
            // its own row ranges into its own groups, and the groups are merged at the end.
            let split = match cl.first() {
                Some(CClause::Match { plan, optional: false, .. }) if input.len() == 1 && plan.pre.is_empty() && !plan.count_start => match plan.steps.first() {
                    Some(Step::Start { seek: Seek::Label(l), .. }) => Some((*l, g.slots(*l))),
                    _ => None,
                },
                _ => None,
            };
            let n_threads = threads();
            match split {
                Some((_, slots)) if slots >= 1024 && n_threads > 1 && cl.iter().all(|c| !matches!(c, CClause::Call { .. })) => {
                    let chunk = (slots / (n_threads as u64 * 8)).max(64);
                    let next = std::sync::atomic::AtomicU64::new(0);
                    let row0 = &input[0];
                    let (params, width, deadline) = (self.env.params, self.width, self.deadline);
                    let results: Vec<Result<AggSink>> = std::thread::scope(|sc| {
                        let handles: Vec<_> = (0..n_threads)
                            .map(|_| {
                                sc.spawn(|| -> Result<AggSink> {
                                    let mut run = Run { env: Env { params, aggs: None }, width, mult: Cell::new(1), deadline, ticks: Cell::new(0), range: (0, 0) };
                                    let mut sink = AggSink::new(p, count_mode);
                                    let mut used: Vec<Used> = Vec::new();
                                    loop {
                                        let lo = next.fetch_add(chunk, std::sync::atomic::Ordering::Relaxed);
                                        if lo >= slots {
                                            break;
                                        }
                                        run.range = (lo, lo + chunk);
                                        let mut row = row0.clone();
                                        run.stream_split(g, cl, &mut row, &mut used, &mut |r| sink.accept(&run, g, r))?;
                                    }
                                    Ok(sink)
                                })
                            })
                            .collect();
                        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(Error::Query("a query thread panicked".into())))).collect()
                    });
                    for r in results {
                        sink.merge(r?);
                    }
                }
                _ => {
                    for mut row in input {
                        self.stream(g, cl, 0, &mut row, &mut used, &mut |r| sink.accept(self, g, r))?;
                    }
                }
            }
            let total = sink.total;
            let mut groups: Vec<(Vec<Agg>, Row)> = sink.groups.into_iter().map(|(a, r, _)| (a, r)).collect();
            if pure_count {
                out.push((vec![], vec![Value::Int(total as i64)]));
            } else {
                if groups.is_empty() && key_items.is_empty() {
                    groups.push((specs.iter().map(|s| Agg::new(s.as_ref().map(|x| (x.0, x.1)))).collect(), vec![Value::Null; self.width]));
                }
                for (aggs, first) in groups {
                    let vals: Vec<Value> = aggs.into_iter().map(|a| a.finish()).collect();
                    let env = Env { params: self.env.params, aggs: Some(&vals) };
                    let mut item_vals = Vec::with_capacity(p.items.len());
                    for (e, _) in &p.items {
                        item_vals.push(env.eval(g, e, &first)?);
                    }
                    let mut keys = Vec::new();
                    if !p.order.is_empty() {
                        let e = ext(&first, &item_vals);
                        for (o, _) in &p.order {
                            keys.push(env.eval(g, o, &e)?);
                        }
                    }
                    out.push((keys, item_vals));
                }
                if p.distinct {
                    let mut seen: AHashSet<Key> = AHashSet::new();
                    out.retain(|(_, v)| seen.insert(Key(v.clone())));
                }
            }
        }
        if !p.order.is_empty() {
            out.sort_by(|a, b| {
                for (i, (_, desc)) in p.order.iter().enumerate() {
                    let c = a.0[i].total_cmp(&b.0[i]);
                    if c != std::cmp::Ordering::Equal {
                        return if *desc { c.reverse() } else { c };
                    }
                }
                std::cmp::Ordering::Equal
            });
        }
        let mut rows: Vec<Row> = Vec::new();
        for (_, mut vals) in out.into_iter().skip(skip).take(limit.unwrap_or(usize::MAX)) {
            vals.resize(self.width.max(vals.len()), Value::Null);
            if let Some(wh) = &p.wher {
                if !self.env.truthy(g, wh, &vals)? {
                    continue;
                }
            }
            rows.push(vals);
        }
        Ok(rows)
    }
}

fn has_agg(e: &Expr) -> bool {
    let mut v = vec![None; 64];
    collect_aggs(e, &mut v);
    v.iter().any(|x| x.is_some())
}

fn collect_aggs<'e>(e: &'e Expr, out: &mut Vec<Option<(AggKind, bool, &'e Expr)>>) {
    match e {
        Expr::Agg(i, k, d, a) => {
            if *i >= out.len() {
                out.resize(*i + 1, None);
            }
            out[*i] = Some((*k, *d, a.as_ref()));
        }
        Expr::Lit(_) | Expr::Param(_) | Expr::Var(_) => {}
        Expr::Prop(b, ..) | Expr::Not(b) | Expr::Neg(b) | Expr::IsNull(b, _) => collect_aggs(b, out),
        Expr::Bin(_, a, b) | Expr::Index(a, b) => {
            collect_aggs(a, out);
            collect_aggs(b, out)
        }
        Expr::List(l) | Expr::Func(_, l) => l.iter().for_each(|x| collect_aggs(x, out)),
        Expr::Map(m) => m.iter().for_each(|(_, x)| collect_aggs(x, out)),
        Expr::Case(o, w, el) => {
            if let Some(o) = o {
                collect_aggs(o, out)
            }
            for (a, b) in w {
                collect_aggs(a, out);
                collect_aggs(b, out)
            }
            if let Some(x) = el {
                collect_aggs(x, out)
            }
        }
        Expr::Slice(a, b, c) => {
            collect_aggs(a, out);
            if let Some(b) = b {
                collect_aggs(b, out)
            }
            if let Some(c) = c {
                collect_aggs(c, out)
            }
        }
    }
}

struct Agg {
    kind: AggKind,
    seen: Option<AHashSet<Key>>,
    n: u64,
    isum: i64,
    fsum: f64,
    float: bool,
    best: Value,
    list: Vec<Value>,
}

impl Agg {
    fn new(spec: Option<(AggKind, bool)>) -> Agg {
        let (kind, distinct) = spec.unwrap_or((AggKind::CountStar, false));
        Agg { kind, seen: if distinct { Some(AHashSet::new()) } else { None }, n: 0, isum: 0, fsum: 0.0, float: false, best: Value::Null, list: vec![] }
    }
    fn add(&mut self, v: Value) {
        if self.kind == AggKind::CountStar {
            self.n += 1;
            return;
        }
        if v.is_null() {
            return;
        }
        if let Some(s) = &mut self.seen {
            if !s.insert(Key(vec![v.clone()])) {
                return;
            }
        }
        self.n += 1;
        match self.kind {
            AggKind::Sum | AggKind::Avg => match v {
                Value::Int(i) => {
                    self.isum = self.isum.wrapping_add(i);
                    self.fsum += i as f64
                }
                Value::Float(f) => {
                    self.float = true;
                    self.fsum += f
                }
                _ => {}
            },
            AggKind::Min => {
                if self.best.is_null() || v.total_cmp(&self.best) == std::cmp::Ordering::Less {
                    self.best = v
                }
            }
            AggKind::Max => {
                if self.best.is_null() || v.total_cmp(&self.best) == std::cmp::Ordering::Greater {
                    self.best = v
                }
            }
            AggKind::Collect => self.list.push(v),
            _ => {}
        }
    }
    fn merge(&mut self, o: Agg) {
        if self.seen.is_some() {
            // Distinct: replay the other side's values through the set.
            if let Some(vals) = o.seen {
                for k in vals {
                    for v in k.0 {
                        self.add(v);
                    }
                }
            }
            return;
        }
        self.n += o.n;
        self.isum = self.isum.wrapping_add(o.isum);
        self.fsum += o.fsum;
        self.float |= o.float;
        if !o.best.is_null() {
            let c = o.best.total_cmp(&self.best);
            let better = self.best.is_null() || (self.kind == AggKind::Min && c == std::cmp::Ordering::Less) || (self.kind == AggKind::Max && c == std::cmp::Ordering::Greater);
            if better {
                self.best = o.best;
            }
        }
        self.list.extend(o.list);
    }
    fn finish(self) -> Value {
        match self.kind {
            AggKind::Count | AggKind::CountStar => Value::Int(self.n as i64),
            AggKind::Sum => {
                if self.float {
                    Value::Float(self.fsum)
                } else {
                    Value::Int(self.isum)
                }
            }
            AggKind::Avg => {
                if self.n == 0 {
                    Value::Null
                } else {
                    Value::Float(self.fsum / self.n as f64)
                }
            }
            AggKind::Min | AggKind::Max => self.best,
            AggKind::Collect => Value::List(self.list),
        }
    }
}

// ───────────────────────────── writes ─────────────────────────────

fn eval_props(run: &Run, g: &mut Graph, props: &[(String, Expr)], row: &Row) -> Result<Props> {
    let mut out = Vec::with_capacity(props.len());
    for (k, e) in props {
        let v = run.env.eval(g, e, row)?;
        out.push((g.intern_prop(k)?, v));
    }
    Ok(out)
}

fn create_path(run: &Run, g: &mut Graph, p: &PathPat, row: &mut Row, st: &mut WriteStats) -> Result<()> {
    for n in &p.nodes {
        if matches!(row[n.slot], Value::Node(_)) {
            continue;
        }
        let Some(label) = &n.label else { return q("a new node needs a label, e.g. (n:Person)") };
        let l = g.intern_label(label)?;
        let props = eval_props(run, g, &n.props, row)?;
        st.props_set += props.len() as u64;
        row[n.slot] = Value::Node(g.create_node(l, props)?);
        st.nodes_created += 1;
    }
    for (i, r) in p.rels.iter().enumerate() {
        if r.types.len() != 1 || r.hops.is_some() {
            return q("a new relationship needs exactly one type, e.g. -[:KNOWS]->");
        }
        let (Value::Node(a), Value::Node(b)) = (&row[p.nodes[i].slot], &row[p.nodes[i + 1].slot]) else { return q("relationship endpoints are not nodes") };
        let (src, dst) = if r.dir == Dir::In { (*b, *a) } else { (*a, *b) };
        let ty = g.intern_type(&r.types[0])?;
        let props = eval_props(run, g, &r.props, row)?;
        st.props_set += props.len() as u64;
        g.add_edge(src, ty, dst, props)?;
        st.edges_created += 1;
        if let Some(s) = r.slot {
            let mut ep = EdgeProps::None;
            g.edges(src, Dir::Out, Some(ty), &mut |_, o, p| {
                if o == dst {
                    ep = p;
                }
                true
            });
            row[s] = Value::Edge(Box::new(EdgeVal { src, dst, ty, props: ep }));
        }
    }
    Ok(())
}

fn set_on(g: &mut Graph, target: &mut Value, props: Props, st: &mut WriteStats) -> Result<()> {
    st.props_set += props.len() as u64;
    match target {
        Value::Node(id) => g.set_props(*id, props),
        Value::Edge(e) => {
            let mut cur = g.edge_props(e.ty, &e.props);
            for (k, v) in props {
                cur.retain(|(x, _)| *x != k);
                if !v.is_null() {
                    cur.push((k, v));
                }
            }
            g.delete_edge(e.src, e.ty, e.dst)?;
            g.add_edge(e.src, e.ty, e.dst, cur)?;
            let (src, dst, ty) = (e.src, e.dst, e.ty);
            let mut ep = EdgeProps::None;
            g.edges(src, Dir::Out, Some(ty), &mut |_, o, p| {
                if o == dst {
                    ep = p;
                }
                true
            });
            e.props = ep;
            Ok(())
        }
        Value::Null => Ok(()),
        v => q(format!("cannot SET properties on a {}", v.type_name())),
    }
}

fn apply_sets(run: &Run, g: &mut Graph, items: &[SetItem], row: &mut Row, st: &mut WriteStats) -> Result<()> {
    for it in items {
        match it {
            SetItem::Prop(slot, key, e) => {
                let v = run.env.eval(g, e, row)?;
                let p = g.intern_prop(key)?;
                let mut t = std::mem::replace(&mut row[*slot], Value::Null);
                let r = set_on(g, &mut t, vec![(p, v)], st);
                row[*slot] = t;
                r?;
            }
            SetItem::Map(slot, e, replace) => {
                let m = match run.env.eval(g, e, row)? {
                    Value::Map(m) => m,
                    Value::Node(n) => g.props(n).into_iter().map(|(k, v)| (g.cat.props[k as usize].clone(), v)).collect(),
                    Value::Null => continue,
                    v => return q(format!("SET needs a map, got {}", v.type_name())),
                };
                let mut props: Props = Vec::new();
                for (k, v) in m {
                    props.push((g.intern_prop(&k)?, v));
                }
                if *replace {
                    let existing: Vec<u16> = match &row[*slot] {
                        Value::Node(n) => g.props(*n).into_iter().map(|(k, _)| k).collect(),
                        Value::Edge(e) => g.edge_props(e.ty, &e.props).into_iter().map(|(k, _)| k).collect(),
                        _ => vec![],
                    };
                    for k in existing {
                        if !props.iter().any(|(x, _)| *x == k) {
                            props.push((k, Value::Null));
                        }
                    }
                }
                let mut t = std::mem::replace(&mut row[*slot], Value::Null);
                let r = set_on(g, &mut t, props, st);
                row[*slot] = t;
                r?;
            }
        }
    }
    Ok(())
}

fn delete_value(g: &mut Graph, v: &Value, detach: bool, st: &mut WriteStats) -> Result<()> {
    match v {
        Value::Node(id) => {
            if g.alive(*id) {
                let before = g.live_edges;
                g.delete_node(*id, detach)?;
                st.nodes_deleted += 1;
                st.edges_deleted += before - g.live_edges;
            }
        }
        Value::Edge(e) => {
            let before = g.live_edges;
            g.delete_edge(e.src, e.ty, e.dst)?;
            st.edges_deleted += before - g.live_edges;
        }
        Value::List(l) | Value::Path(l) => {
            for x in l.iter().filter(|x| matches!(x, Value::Edge(_))) {
                delete_value(g, x, detach, st)?;
            }
            for x in l.iter().filter(|x| !matches!(x, Value::Edge(_))) {
                delete_value(g, x, detach, st)?;
            }
        }
        Value::Null => {}
        v => return q(format!("cannot DELETE a {}", v.type_name())),
    }
    Ok(())
}

fn write(run: &Run, g: &mut Graph, c: &Clause, mut rows: Vec<Row>, st: &mut WriteStats, width: usize) -> Result<Vec<Row>> {
    match c {
        Clause::Create(paths, _) => {
            for row in rows.iter_mut() {
                for p in paths {
                    create_path(run, g, p, row, st)?;
                }
            }
        }
        Clause::Merge { path, pre_bound, on_create, on_match } => {
            let mut out = Vec::new();
            for mut row in rows {
                let plan = plan_match(g, std::slice::from_ref(path), None, *pre_bound, width, None);
                let mut hits: Vec<Row> = Vec::new();
                let mut used = Vec::new();
                run.steps(g, &plan, 0, &mut row, &mut used, 0, &mut |r, _| {
                    hits.push(r.clone());
                    Ok(true)
                })?;
                if hits.is_empty() {
                    create_path(run, g, path, &mut row, st)?;
                    apply_sets(run, g, on_create, &mut row, st)?;
                    out.push(row);
                } else {
                    for mut h in hits {
                        apply_sets(run, g, on_match, &mut h, st)?;
                        out.push(h);
                    }
                }
            }
            rows = out;
        }
        Clause::Set(items) => {
            for row in rows.iter_mut() {
                apply_sets(run, g, items, row, st)?;
            }
        }
        Clause::Remove(items) => {
            for row in rows.iter_mut() {
                for (slot, key) in items {
                    if let Some(p) = g.cat.prop(key) {
                        let mut t = std::mem::replace(&mut row[*slot], Value::Null);
                        let r = set_on(g, &mut t, vec![(p, Value::Null)], st);
                        row[*slot] = t;
                        r?;
                    }
                }
            }
        }
        Clause::Delete { detach, exprs } => {
            let mut targets = Vec::new();
            for row in rows.iter() {
                for e in exprs {
                    targets.push(run.env.eval(g, e, row)?);
                }
            }
            for t in targets.iter().filter(|t| matches!(t, Value::Edge(_))) {
                delete_value(g, t, *detach, st)?;
            }
            for t in targets.iter().filter(|t| !matches!(t, Value::Edge(_))) {
                delete_value(g, t, *detach, st)?;
            }
        }
        Clause::Index { kind, label, prop, drop } => {
            let l = g.intern_label(label)?;
            let p = g.intern_prop(prop)?;
            if *drop {
                g.drop_index(*kind, l, p)?;
            } else {
                g.create_index(*kind, l, p)?;
            }
        }
        _ => return q("unsupported clause"),
    }
    Ok(rows)
}

pub enum Access<'g> {
    Ro(&'g Graph),
    Rw(&'g mut Graph),
}

impl<'g> Access<'g> {
    fn g(&self) -> &Graph {
        match self {
            Access::Ro(g) => g,
            Access::Rw(g) => g,
        }
    }
}

fn resolve(e: &mut Expr, g: &Graph) {
    match e {
        Expr::Prop(b, name, id) => {
            *id = g.cat.prop(name).unwrap_or(u16::MAX);
            resolve(b, g)
        }
        Expr::Lit(_) | Expr::Param(_) | Expr::Var(_) => {}
        Expr::Not(b) | Expr::Neg(b) | Expr::IsNull(b, _) | Expr::Agg(_, _, _, b) => resolve(b, g),
        Expr::Bin(_, a, b) | Expr::Index(a, b) => {
            resolve(a, g);
            resolve(b, g)
        }
        Expr::List(l) | Expr::Func(_, l) => l.iter_mut().for_each(|x| resolve(x, g)),
        Expr::Map(m) => m.iter_mut().for_each(|(_, x)| resolve(x, g)),
        Expr::Case(o, w, el) => {
            if let Some(o) = o {
                resolve(o, g)
            }
            for (a, b) in w {
                resolve(a, g);
                resolve(b, g)
            }
            if let Some(x) = el {
                resolve(x, g)
            }
        }
        Expr::Slice(a, b, c) => {
            resolve(a, g);
            if let Some(b) = b {
                resolve(b, g)
            }
            if let Some(c) = c {
                resolve(c, g)
            }
        }
    }
}

fn resolve_proj(p: &mut Projection, g: &Graph) {
    p.items.iter_mut().for_each(|(e, _)| resolve(e, g));
    p.order.iter_mut().for_each(|(e, _)| resolve(e, g));
    if let Some(w) = &mut p.wher {
        resolve(w, g)
    }
}

pub fn execute(mut acc: Access, query: &Query, params: &Params, timeout: Option<Duration>) -> Result<QueryResult> {
    if query.is_write && matches!(acc, Access::Ro(_)) {
        return q("this query writes; run it in a write transaction");
    }
    let run = Run { env: Env { params, aggs: None }, width: query.width, mult: Cell::new(1), deadline: timeout.map(|t| Instant::now() + t), ticks: Cell::new(0), range: (0, u64::MAX) };
    let width = query.width;
    let mut rows: Vec<Row> = vec![vec![Value::Null; width]];
    let mut res = QueryResult::default();
    let cls = &query.clauses;
    let n = cls.len();
    let mut i = 0;
    while i < n {
        let mut j = i;
        while j < n && matches!(cls[j], Clause::Match { .. } | Clause::Unwind { .. } | Clause::Call { .. }) {
            j += 1;
        }
        let mut proj = match cls.get(j) {
            Some(Clause::With(p)) | Some(Clause::Return(p)) => Some(p.clone()),
            _ => None,
        };
        if j > i || proj.is_some() {
            let g = acc.g();
            // A trailing CALL without YIELD returns the procedure's own columns.
            let tail_call = proj.is_none() && j == n && matches!(&cls[j - 1], Clause::Call { yields, .. } if yields.is_empty());
            let end = if tail_call { j - 1 } else { j };
            let mut owned: Vec<Clause> = cls[i..end].to_vec();
            for c in owned.iter_mut() {
                match c {
                    Clause::Match { wher, paths, .. } => {
                        if let Some(w) = wher {
                            resolve(w, g)
                        }
                        for p in paths.iter_mut() {
                            p.nodes.iter_mut().for_each(|n| n.props.iter_mut().for_each(|(_, e)| resolve(e, g)));
                            p.rels.iter_mut().for_each(|r| r.props.iter_mut().for_each(|(_, e)| resolve(e, g)));
                        }
                    }
                    Clause::Unwind { expr, .. } => resolve(expr, g),
                    Clause::Call { args, wher, .. } => {
                        args.iter_mut().for_each(|a| resolve(a, g));
                        if let Some(w) = wher {
                            resolve(w, g)
                        }
                    }
                    _ => {}
                }
            }
            if let Some(p) = &mut proj {
                resolve_proj(p, g);
            }
            // When the projection only counts rows of the last MATCH, tell its planner which
            // variables are still read, so the rest can be counted through degrees.
            let mut count_refs: Option<Vec<usize>> = None;
            if let (Some(p), Some(Clause::Match { optional: false, new_slots, .. })) = (&proj, owned.last()) {
                if p.n_aggs > 0 {
                    let mut specs: Vec<Option<(AggKind, bool, &Expr)>> = vec![None; p.n_aggs];
                    let mut refs = Vec::new();
                    for e in p.items.iter().map(|(e, _)| e).chain(p.order.iter().map(|(e, _)| e)) {
                        collect_aggs(e, &mut specs);
                        if !has_agg(e) {
                            vars(e, &mut refs);
                        }
                    }
                    let mixed = p.items.iter().any(|(e, _)| has_agg(e) && !matches!(e, Expr::Agg(..)));
                    let counts = specs.iter().all(|s| match s {
                        Some((AggKind::CountStar, _, _)) => true,
                        Some((AggKind::Count, false, a)) => matches!(a, Expr::Var(v) if new_slots.contains(v)),
                        _ => false,
                    });
                    if counts && !mixed {
                        count_refs = Some(refs);
                    }
                }
            }
            let last = owned.len().saturating_sub(1);
            let mut compiled: Vec<CClause> = Vec::with_capacity(owned.len());
            for (ci, c) in owned.iter().enumerate() {
                compiled.push(match c {
                    Clause::Match { optional, paths, wher, pre_bound, new_slots } => CClause::Match { plan: plan_match(g, paths, wher.as_ref(), *pre_bound, width, if ci == last { count_refs.as_deref() } else { None }), optional: *optional, new_slots },
                    Clause::Unwind { expr, slot } => CClause::Unwind { expr, slot: *slot },
                    Clause::Call { name, args, yields, wher } => CClause::Call { name, args, yields, wher: wher.as_ref() },
                    _ => unreachable!(),
                });
            }
            rows = run.part(g, &compiled, proj.as_ref(), rows, count_refs.is_some())?;
            if tail_call {
                let Clause::Call { name, args, .. } = &cls[j - 1] else { unreachable!() };
                let mut out = Vec::new();
                for row in &rows {
                    let mut a = Vec::new();
                    for x in args {
                        a.push(run.env.eval(g, x, row)?);
                    }
                    let (cols, r) = crate::procs::call(g, name, a)?;
                    res.columns = cols.iter().map(|c| c.to_string()).collect();
                    out.extend(r);
                }
                res.rows = out;
                return Ok(res);
            }
            if let Some(Clause::Return(p)) = cls.get(j) {
                res.columns = p.items.iter().map(|(_, a)| a.clone()).collect();
                let k = res.columns.len();
                res.rows = rows.into_iter().map(|mut r| {
                    r.truncate(k);
                    r
                }).collect();
                return Ok(res);
            }
            i = j + proj.is_some() as usize;
            continue;
        }
        match (&cls[i], &mut acc) {
            (Clause::Checkpoint, _) => res.checkpoint = true,
            (c, Access::Rw(g)) => rows = write(&run, g, c, rows, &mut res.stats, width)?,
            _ => return q("this query writes; run it in a write transaction"),
        }
        i += 1;
    }
    Ok(res)
}

impl Graph {
    /// Runs a query. A writing query is one atomic transaction: committed on success,
    /// rolled back on any error.
    pub fn query(&mut self, text: &str, params: &Params) -> Result<QueryResult> {
        let query = super::parse::parse(text)?;
        self.run(&query, params, None)
    }

    pub fn run(&mut self, query: &Query, params: &Params, timeout: Option<Duration>) -> Result<QueryResult> {
        if !query.is_write {
            return execute(Access::Ro(self), query, params, timeout);
        }
        match execute(Access::Rw(self), query, params, timeout) {
            Ok(r) => {
                self.commit()?;
                if r.checkpoint {
                    self.checkpoint()?;
                }
                Ok(r)
            }
            Err(e) => {
                self.rollback()?;
                Err(e)
            }
        }
    }

    /// Runs a query as part of a larger transaction: the caller commits or rolls back.
    pub fn run_in_tx(&mut self, query: &Query, params: &Params) -> Result<QueryResult> {
        execute(Access::Rw(self), query, params, None)
    }

    /// Runs a read-only query on a shared reference.
    pub fn read(&self, text: &str, params: &Params) -> Result<QueryResult> {
        let query = super::parse::parse(text)?;
        execute(Access::Ro(self), &query, params, None)
    }
}
