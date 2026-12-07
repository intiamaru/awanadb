//! HNSW approximate nearest-neighbour index (cosine), stored as flat arrays inside the segment
//! and searched in place from the mapped file.
use std::cmp::Ordering;
use std::collections::BinaryHeap;

pub const M: usize = 16;
pub const M0: usize = 32;
pub const EF_BUILD: usize = 128;
/// Level marker for rows that have no vector.
pub const ABSENT: u8 = 255;

#[inline]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let mut acc = [0f32; 8];
    let chunks = n / 8;
    for c in 0..chunks {
        let (x, y) = (&a[c * 8..c * 8 + 8], &b[c * 8..c * 8 + 8]);
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    let mut s: f32 = acc.iter().sum();
    for i in chunks * 8..n {
        s += a[i] * b[i];
    }
    s
}

pub fn norm(a: &[f32]) -> f32 {
    dot(a, a).sqrt()
}

#[derive(PartialEq, Clone, Copy)]
struct Cand(f32, u32);
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Cand {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.total_cmp(&o.0).then(self.1.cmp(&o.1))
    }
}

/// Read access to the link structure, implemented by the builder and by the mapped view.
pub trait Links {
    fn nbrs(&self, level: usize, node: u32) -> &[u32];
    fn entry(&self) -> Option<(u32, usize)>;
}

/// Vectors and their norms.
pub trait Vectors {
    fn vec(&self, i: u32) -> &[f32];
    fn norm(&self, i: u32) -> f32;
}

#[inline]
fn dist<V: Vectors>(v: &V, q: &[f32], qn: f32, i: u32) -> f32 {
    let n = v.norm(i);
    if n == 0.0 || qn == 0.0 {
        return 1.0;
    }
    1.0 - dot(q, v.vec(i)) / (qn * n)
}

fn search_layer<L: Links, V: Vectors>(l: &L, v: &V, q: &[f32], qn: f32, eps: &[Cand], ef: usize, level: usize, visited: &mut Vec<u32>, stamp: u32) -> Vec<Cand> {
    let mut cands: BinaryHeap<std::cmp::Reverse<Cand>> = BinaryHeap::new();
    let mut best: BinaryHeap<Cand> = BinaryHeap::new();
    for e in eps {
        if visited[e.1 as usize] != stamp {
            visited[e.1 as usize] = stamp;
            cands.push(std::cmp::Reverse(*e));
            best.push(*e);
        }
    }
    while let Some(std::cmp::Reverse(c)) = cands.pop() {
        if best.len() >= ef && c.0 > best.peek().unwrap().0 {
            break;
        }
        for &n in l.nbrs(level, c.1) {
            if visited[n as usize] == stamp {
                continue;
            }
            visited[n as usize] = stamp;
            let d = dist(v, q, qn, n);
            if best.len() < ef || d < best.peek().unwrap().0 {
                cands.push(std::cmp::Reverse(Cand(d, n)));
                best.push(Cand(d, n));
                if best.len() > ef {
                    best.pop();
                }
            }
        }
    }
    let mut out = best.into_vec();
    out.sort();
    out
}

/// Top `k` (row, cosine similarity), best first.
pub fn search<L: Links, V: Vectors>(l: &L, v: &V, n: usize, q: &[f32], k: usize, ef: usize) -> Vec<(u32, f32)> {
    let Some((ep, top)) = l.entry() else { return vec![] };
    let qn = norm(q);
    let mut visited = vec![0u32; n];
    let mut cur = vec![Cand(dist(v, q, qn, ep), ep)];
    let mut stamp = 1;
    for level in (1..=top).rev() {
        cur = search_layer(l, v, q, qn, &cur, 1, level, &mut visited, stamp);
        stamp += 1;
    }
    let res = search_layer(l, v, q, qn, &cur, ef.max(k), 0, &mut visited, stamp);
    res.into_iter().take(k).map(|c| (c.1, 1.0 - c.0)).collect()
}

/// The index while it is being built or extended.
pub struct Builder {
    pub levels: Vec<u8>,
    /// `n * (M0 + 1)`: count, then neighbours.
    pub l0: Vec<u32>,
    /// Per level ≥ 1: node → neighbours.
    pub upper: Vec<ahash::AHashMap<u32, Vec<u32>>>,
    pub entry: Option<(u32, usize)>,
    rng: u64,
}

impl Links for Builder {
    #[inline]
    fn nbrs(&self, level: usize, node: u32) -> &[u32] {
        if level == 0 {
            let b = node as usize * (M0 + 1);
            &self.l0[b + 1..b + 1 + self.l0[b] as usize]
        } else {
            self.upper.get(level - 1).and_then(|m| m.get(&node)).map(|v| v.as_slice()).unwrap_or(&[])
        }
    }
    fn entry(&self) -> Option<(u32, usize)> {
        self.entry
    }
}

impl Builder {
    pub fn new() -> Builder {
        Builder { levels: vec![], l0: vec![], upper: vec![], entry: None, rng: 0x9E3779B97F4A7C15 }
    }

    /// Rebuilds a builder from the stored arrays so new rows can be added to it.
    pub fn from_view(v: &View) -> Builder {
        let mut b = Builder::new();
        b.levels = v.levels.to_vec();
        b.l0 = v.l0.to_vec();
        for (nodes, links) in &v.upper {
            let mut m = ahash::AHashMap::new();
            for (i, n) in nodes.iter().enumerate() {
                let s = i * (M + 1);
                m.insert(*n, links[s + 1..s + 1 + links[s] as usize].to_vec());
            }
            b.upper.push(m);
        }
        b.entry = v.entry;
        b
    }

    fn random_level(&mut self) -> usize {
        // xorshift; level ~ floor(-ln(u) / ln(M))
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let u = ((self.rng >> 11) as f64 + 1.0) / (1u64 << 53) as f64;
        ((-u.ln()) / (M as f64).ln()).floor().min(12.0) as usize
    }

    fn set(&mut self, level: usize, node: u32, list: &[u32]) {
        if level == 0 {
            let b = node as usize * (M0 + 1);
            self.l0[b] = list.len() as u32;
            self.l0[b + 1..b + 1 + list.len()].copy_from_slice(list);
        } else {
            self.upper[level - 1].insert(node, list.to_vec());
        }
    }

    /// Keeps neighbours that are closer to the node than to any neighbour already kept.
    fn select<V: Vectors>(v: &V, cands: &[Cand], m: usize) -> Vec<u32> {
        let mut out: Vec<Cand> = Vec::with_capacity(m);
        for c in cands {
            if out.len() >= m {
                break;
            }
            let cv = v.vec(c.1);
            let cn = v.norm(c.1);
            if out.iter().all(|o| dist(v, cv, cn, o.1) > c.0) {
                out.push(*c);
            }
        }
        // Fill up with the nearest leftovers so sparse regions stay connected.
        if out.len() < m {
            for c in cands {
                if out.len() >= m {
                    break;
                }
                if !out.iter().any(|o| o.1 == c.1) {
                    out.push(*c);
                }
            }
        }
        out.into_iter().map(|c| c.1).collect()
    }

    /// Marks a row as having no vector.
    pub fn skip(&mut self) {
        self.levels.push(ABSENT);
        self.l0.extend(std::iter::repeat(0).take(M0 + 1));
    }

    /// Adds row `id` (it must be the next row).
    pub fn insert<V: Vectors>(&mut self, v: &V, id: u32, visited: &mut Vec<u32>, stamp: &mut u32) {
        debug_assert_eq!(id as usize, self.levels.len());
        let level = self.random_level();
        self.levels.push(level as u8);
        self.l0.extend(std::iter::repeat(0).take(M0 + 1));
        while self.upper.len() < level {
            self.upper.push(ahash::AHashMap::new());
        }
        for l in 1..=level {
            self.upper[l - 1].insert(id, vec![]);
        }
        if visited.len() <= id as usize {
            visited.resize(id as usize + 1, 0);
        }
        let Some((ep, top)) = self.entry else {
            self.entry = Some((id, level));
            return;
        };
        let q = v.vec(id);
        let qn = v.norm(id);
        let mut cur = vec![Cand(dist(v, q, qn, ep), ep)];
        for l in (level + 1..=top).rev() {
            *stamp += 1;
            cur = search_layer(self, v, q, qn, &cur, 1, l, visited, *stamp);
        }
        for l in (0..=level.min(top)).rev() {
            *stamp += 1;
            let found = search_layer(self, v, q, qn, &cur, EF_BUILD, l, visited, *stamp);
            let cap = if l == 0 { M0 } else { M };
            let chosen = Self::select(v, &found, M);
            self.set(l, id, &chosen);
            for &n in &chosen {
                let mut list: Vec<u32> = self.nbrs(l, n).to_vec();
                list.push(id);
                if list.len() > cap {
                    let nv = v.vec(n);
                    let nn = v.norm(n);
                    let mut cs: Vec<Cand> = list.iter().map(|x| Cand(dist(v, nv, nn, *x), *x)).collect();
                    cs.sort();
                    list = Self::select(v, &cs, cap);
                }
                self.set(l, n, &list);
            }
            cur = found;
        }
        if level > top {
            self.entry = Some((id, level));
        }
    }

    /// Upper layers as sorted node lists plus fixed-width link rows.
    pub fn flat_upper(&self) -> Vec<(Vec<u32>, Vec<u32>)> {
        self.upper
            .iter()
            .map(|m| {
                let mut nodes: Vec<u32> = m.keys().copied().collect();
                nodes.sort_unstable();
                let mut links = vec![0u32; nodes.len() * (M + 1)];
                for (i, n) in nodes.iter().enumerate() {
                    let l = &m[n];
                    let s = i * (M + 1);
                    links[s] = l.len().min(M) as u32;
                    links[s + 1..s + 1 + l.len().min(M)].copy_from_slice(&l[..l.len().min(M)]);
                }
                (nodes, links)
            })
            .collect()
    }
}

impl Default for Builder {
    fn default() -> Self {
        Builder::new()
    }
}

/// The index as stored: slices into the mapped segment.
pub struct View<'a> {
    pub levels: &'a [u8],
    pub l0: &'a [u32],
    pub upper: Vec<(&'a [u32], &'a [u32])>,
    pub entry: Option<(u32, usize)>,
}

impl<'a> Links for View<'a> {
    #[inline]
    fn nbrs(&self, level: usize, node: u32) -> &[u32] {
        if level == 0 {
            let b = node as usize * (M0 + 1);
            &self.l0[b + 1..b + 1 + self.l0[b] as usize]
        } else {
            let Some((nodes, links)) = self.upper.get(level - 1) else { return &[] };
            match nodes.binary_search(&node) {
                Ok(i) => {
                    let s = i * (M + 1);
                    &links[s + 1..s + 1 + links[s] as usize]
                }
                Err(_) => &[],
            }
        }
    }
    fn entry(&self) -> Option<(u32, usize)> {
        self.entry
    }
}
