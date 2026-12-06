//! Personalized PageRank by forward push (Andersen, Chung, Lang): work is proportional to the
//! size of the neighbourhood that receives rank, not to the size of the graph.
use crate::store::graph::{Dir, Graph};
use crate::value::{EdgeVal, NodeId};
use ahash::AHashMap;
use std::collections::VecDeque;

pub struct PprOptions {
    /// Probability of jumping back to a seed at each step.
    pub alpha: f64,
    /// A node is processed while its residual is above `eps × degree`.
    pub eps: f64,
    /// Upper bound on edge visits, which bounds latency.
    pub max_work: u64,
    pub dir: Dir,
    pub types: Option<Vec<u16>>,
    /// Edge property used as weight (missing = 1).
    pub weight: Option<u16>,
}

impl Default for PprOptions {
    fn default() -> Self {
        PprOptions { alpha: 0.5, eps: 1e-7, max_work: 20_000_000, dir: Dir::Both, types: None, weight: None }
    }
}

fn each_edge(g: &Graph, u: NodeId, o: &PprOptions, f: &mut dyn FnMut(NodeId, f64)) {
    let dirs: &[Dir] = match o.dir {
        Dir::Out => &[Dir::Out],
        Dir::In => &[Dir::In],
        Dir::Both => &[Dir::Out, Dir::In],
    };
    for &dir in dirs {
        let mut run = |ty: Option<u16>| {
            g.edges(u, dir, ty, &mut |t, other, ep| {
                let w = match o.weight {
                    Some(p) => {
                        let (s, d) = if dir == Dir::Out { (u, other) } else { (other, u) };
                        g.edge_prop(&EdgeVal { src: s, dst: d, ty: t, props: ep }, p).as_f64().unwrap_or(1.0).max(0.0)
                    }
                    None => 1.0,
                };
                f(other, w);
                true
            });
        };
        match &o.types {
            None => run(None),
            Some(ts) => ts.iter().for_each(|t| run(Some(*t))),
        }
    }
}

/// Returns node → rank. Ranks sum to (almost) 1 when the residual threshold is small.
pub fn ppr(g: &Graph, seeds: &[(NodeId, f64)], o: &PprOptions) -> AHashMap<NodeId, f64> {
    let mut p: AHashMap<NodeId, f64> = AHashMap::new();
    let mut r: AHashMap<NodeId, f64> = AHashMap::new();
    let total: f64 = seeds.iter().map(|s| s.1.max(0.0)).sum();
    if total <= 0.0 {
        return p;
    }
    let mut queue: VecDeque<NodeId> = VecDeque::new();
    let mut queued: ahash::AHashSet<NodeId> = ahash::AHashSet::new();
    for (n, w) in seeds {
        if *w > 0.0 && g.alive(*n) {
            *r.entry(*n).or_insert(0.0) += w / total;
            if queued.insert(*n) {
                queue.push_back(*n);
            }
        }
    }
    let mut work = 0u64;
    let mut nbrs: Vec<(NodeId, f64)> = Vec::new();
    while let Some(u) = queue.pop_front() {
        queued.remove(&u);
        let ru = r.get(&u).copied().unwrap_or(0.0);
        if ru <= 0.0 {
            continue;
        }
        nbrs.clear();
        let mut wsum = 0.0;
        each_edge(g, u, o, &mut |v, w| {
            if w > 0.0 {
                nbrs.push((v, w));
                wsum += w;
            }
        });
        if ru < o.eps * (nbrs.len().max(1) as f64) {
            continue;
        }
        r.insert(u, 0.0);
        if nbrs.is_empty() || wsum == 0.0 {
            // A dead end keeps all of its rank.
            *p.entry(u).or_insert(0.0) += ru;
            continue;
        }
        *p.entry(u).or_insert(0.0) += o.alpha * ru;
        let push = (1.0 - o.alpha) * ru / wsum;
        work += nbrs.len() as u64;
        for (v, w) in &nbrs {
            let e = r.entry(*v).or_insert(0.0);
            *e += push * w;
            if queued.insert(*v) {
                queue.push_back(*v);
            }
        }
        if work > o.max_work {
            break;
        }
    }
    // What is still waiting counts where it sits, so nothing is lost when the work limit hits.
    for (n, rv) in r {
        if rv > 0.0 {
            *p.entry(n).or_insert(0.0) += o.alpha * rv;
        }
    }
    p
}
