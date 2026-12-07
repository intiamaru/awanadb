//! Secondary indexes stored inside the segment: hash lookups, HNSW vectors and BM25 text.
//! Rows changed since the last checkpoint are not in them yet; searches cover those rows
//! by scanning the (small) delta, so results are always current.
pub mod hnsw;
pub mod ppr;
pub mod text;

use crate::catalog::IndexKind;
use crate::error::{Error, Result};
use crate::store::graph::Graph;
use crate::store::segment::{as_bytes, Col, ColKind, Sec, SegWriter, Segment};
use crate::value::{NodeId, Value};
use ahash::AHashMap;
use serde_json::{json, Value as J};
use std::sync::Arc;

#[derive(Clone)]
pub struct VecIx {
    pub levels: Sec,
    pub l0: Sec,
    pub norms: Sec,
    pub upper: Vec<(Sec, Sec)>,
    pub entry: Option<(u32, usize)>,
    pub dim: u32,
}

#[derive(Clone)]
pub struct TextIx {
    pub term_bytes: Sec,
    pub term_offs: Sec,
    pub post_offs: Sec,
    pub posts: Sec,
    pub doclen: Sec,
    pub docs: u64,
    pub avgdl: f32,
}

#[derive(Default)]
pub struct Indexes {
    /// (label, prop) → sorted `(hash, offset)` pairs.
    pub hash: AHashMap<(u16, u16), Sec>,
    pub vector: AHashMap<(u16, u16), VecIx>,
    pub text: AHashMap<(u16, u16), TextIx>,
}

impl Indexes {
    pub fn load(seg: &Segment) -> Result<Indexes> {
        let mut ix = Indexes::default();
        let bad = || Error::Corrupt("bad index meta".into());
        for d in seg.meta["indexes"].as_array().cloned().unwrap_or_default() {
            let key = (d["label"].as_u64().unwrap_or(0) as u16, d["prop"].as_u64().unwrap_or(0) as u16);
            let sec = |k: &str| Sec::parse(&d[k]).ok_or_else(bad);
            match d["kind"].as_str().unwrap_or("") {
                "hash" => {
                    ix.hash.insert(key, sec("pairs")?);
                }
                "vector" => {
                    let mut upper = Vec::new();
                    for u in d["upper"].as_array().cloned().unwrap_or_default() {
                        upper.push((Sec::parse(&u[0]).ok_or_else(bad)?, Sec::parse(&u[1]).ok_or_else(bad)?));
                    }
                    let entry = d["entry"].as_array().map(|e| (e[0].as_u64().unwrap_or(0) as u32, e[1].as_u64().unwrap_or(0) as usize));
                    ix.vector.insert(key, VecIx { levels: sec("levels")?, l0: sec("l0")?, norms: sec("norms")?, upper, entry, dim: d["dim"].as_u64().unwrap_or(0) as u32 });
                }
                "text" => {
                    ix.text.insert(key, TextIx {
                        term_bytes: sec("term_bytes")?,
                        term_offs: sec("term_offs")?,
                        post_offs: sec("post_offs")?,
                        posts: sec("posts")?,
                        doclen: sec("doclen")?,
                        docs: d["docs"].as_u64().unwrap_or(0),
                        avgdl: d["avgdl"].as_f64().unwrap_or(1.0) as f32,
                    });
                }
                _ => {}
            }
        }
        Ok(ix)
    }
}

enum VRow<'a> {
    None,
    Base(&'a [f32]),
    Owned(Arc<[f32]>),
}

struct Merged<'a> {
    rows: Vec<VRow<'a>>,
    norms: Vec<f32>,
}

impl<'a> hnsw::Vectors for Merged<'a> {
    #[inline]
    fn vec(&self, i: u32) -> &[f32] {
        match &self.rows[i as usize] {
            VRow::Base(s) => s,
            VRow::Owned(a) => a,
            VRow::None => &[],
        }
    }
    #[inline]
    fn norm(&self, i: u32) -> f32 {
        self.norms[i as usize]
    }
}

struct BaseVecs<'a> {
    seg: &'a Segment,
    col: &'a Col,
    norms: &'a [f32],
}

impl<'a> hnsw::Vectors for BaseVecs<'a> {
    #[inline]
    fn vec(&self, i: u32) -> &[f32] {
        self.col.vec_at(self.seg, i as usize).unwrap_or(&[])
    }
    #[inline]
    fn norm(&self, i: u32) -> f32 {
        self.norms[i as usize]
    }
}

fn overridden(g: &Graph, label: u16, prop: u16) -> Vec<NodeId> {
    g.delta.overrides.iter().filter(|(id, ps)| id.label() == label && ps.iter().any(|(k, _)| *k == prop)).map(|(id, _)| *id).collect()
}

fn view_of<'a>(seg: &'a Segment, ix: &VecIx) -> hnsw::View<'a> {
    hnsw::View { levels: seg.raw(ix.levels), l0: seg.u32s(ix.l0), upper: ix.upper.iter().map(|(a, b)| (seg.u32s(*a), seg.u32s(*b))).collect(), entry: ix.entry }
}

/// Builds every declared index over the merged (base + delta) state.
pub fn write_indexes(g: &Graph, w: &mut SegWriter) -> Result<J> {
    let mut out = Vec::new();
    for d in &g.cat.indexes {
        match d.kind {
            IndexKind::Hash | IndexKind::Unique => {
                let mut pairs: Vec<(u64, u64)> = Vec::new();
                g.scan(d.label, &mut |id: NodeId| {
                    let v = g.prop(id, d.prop);
                    if !v.is_null() {
                        pairs.push((v.hash64(), id.offset()));
                    }
                    true
                });
                pairs.sort_unstable();
                let flat: Vec<u64> = pairs.iter().flat_map(|(h, o)| [*h, *o]).collect();
                let s = w.u64s(&flat)?;
                out.push(json!({"kind": "hash", "label": d.label, "prop": d.prop, "pairs": s.json()}));
            }
            IndexKind::Vector => {
                let n = g.slots(d.label) as usize;
                let base_n = g.seg.count(d.label) as usize;
                let col = g.seg.col(d.label, d.prop);
                let changed = overridden(g, d.label, d.prop);
                let mut m = Merged { rows: Vec::with_capacity(n), norms: Vec::with_capacity(n) };
                let mut dim = 0usize;
                for o in 0..n {
                    let id = NodeId::new(d.label, o as u64);
                    let row = if !g.alive(id) {
                        VRow::None
                    } else if o < base_n && !changed.contains(&id) {
                        match col.and_then(|c| c.vec_at(&g.seg, o)) {
                            Some(s) => VRow::Base(s),
                            None => VRow::None,
                        }
                    } else {
                        match g.prop(id, d.prop) {
                            Value::Vector(a) => VRow::Owned(a),
                            _ => VRow::None,
                        }
                    };
                    let v: &[f32] = match &row {
                        VRow::Base(s) => s,
                        VRow::Owned(a) => a,
                        VRow::None => &[],
                    };
                    // One index holds vectors of one size; others are left out.
                    if !v.is_empty() && dim == 0 {
                        dim = v.len();
                    }
                    let keep = !v.is_empty() && v.len() == dim;
                    m.norms.push(if keep { hnsw::norm(v) } else { 0.0 });
                    m.rows.push(if keep { row } else { VRow::None });
                }
                // Extend the stored graph when only new rows arrived; rebuild when vectors changed.
                let old = g.ix.vector.get(&(d.label, d.prop));
                let mut b = match old {
                    Some(ix) if changed.is_empty() && ix.dim as usize == dim && g.seg.raw(ix.levels).len() <= n => hnsw::Builder::from_view(&view_of(&g.seg, ix)),
                    _ => hnsw::Builder::new(),
                };
                let mut visited = vec![0u32; n];
                let mut stamp = 0u32;
                for o in b.levels.len()..n {
                    if matches!(m.rows[o], VRow::None) {
                        b.skip();
                    } else {
                        b.insert(&m, o as u32, &mut visited, &mut stamp);
                    }
                }
                let levels = w.bytes(&b.levels)?;
                let l0 = w.u32s(&b.l0)?;
                let norms = w.f32s(&m.norms)?;
                let mut upper = Vec::new();
                for (nodes, links) in b.flat_upper() {
                    let a = w.u32s(&nodes)?;
                    let l = w.u32s(&links)?;
                    upper.push(json!([a.json(), l.json()]));
                }
                out.push(json!({"kind": "vector", "label": d.label, "prop": d.prop, "dim": dim,
                    "levels": levels.json(), "l0": l0.json(), "norms": norms.json(), "upper": upper,
                    "entry": b.entry.map(|(e, l)| json!([e, l]))}));
            }
            IndexKind::Text => {
                let n = g.slots(d.label) as usize;
                let mut b = text::Builder::default();
                for o in 0..n {
                    let id = NodeId::new(d.label, o as u64);
                    match if g.alive(id) { g.prop(id, d.prop) } else { Value::Null } {
                        Value::Str(s) => b.add(Some(&s)),
                        _ => b.add(None),
                    }
                }
                let mut terms: Vec<&String> = b.posts.keys().collect();
                terms.sort_unstable();
                let mut term_bytes: Vec<u8> = Vec::new();
                let mut term_offs: Vec<u64> = Vec::with_capacity(terms.len() + 1);
                let mut post_offs: Vec<u64> = Vec::with_capacity(terms.len() + 1);
                let mut posts: Vec<u32> = Vec::new();
                for t in terms {
                    term_offs.push(term_bytes.len() as u64);
                    term_bytes.extend_from_slice(t.as_bytes());
                    post_offs.push((posts.len() / 2) as u64);
                    for (doc, tf) in &b.posts[t] {
                        posts.push(*doc);
                        posts.push(*tf);
                    }
                }
                term_offs.push(term_bytes.len() as u64);
                post_offs.push((posts.len() / 2) as u64);
                let avgdl = if b.docs > 0 { b.total as f64 / b.docs as f64 } else { 1.0 };
                let (tb, to, po, ps, dl) = (w.bytes(&term_bytes)?, w.u64s(&term_offs)?, w.u64s(&post_offs)?, w.bytes(as_bytes(&posts))?, w.u32s(&b.doclen)?);
                out.push(json!({"kind": "text", "label": d.label, "prop": d.prop, "docs": b.docs, "avgdl": avgdl,
                    "term_bytes": tb.json(), "term_offs": to.json(), "post_offs": po.json(), "posts": ps.json(), "doclen": dl.json()}));
            }
        }
    }
    Ok(J::Array(out))
}

fn top(mut v: Vec<(NodeId, f32)>, k: usize) -> Vec<(NodeId, f32)> {
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    v.truncate(k);
    v
}

/// The `k` nodes of `label` whose `prop` vector is most similar (cosine) to `q`.
/// Uses the HNSW index for checkpointed rows and scans the rows changed since.
pub fn vector_search(g: &Graph, label: u16, prop: u16, q: &[f32], k: usize, ef: usize) -> Vec<(NodeId, f32)> {
    let qn = hnsw::norm(q);
    let score = |v: &[f32]| -> f32 {
        let n = hnsw::norm(v);
        if n == 0.0 || qn == 0.0 || v.len() != q.len() {
            0.0
        } else {
            hnsw::dot(q, v) / (qn * n)
        }
    };
    let base_n = g.seg.count(label) as usize;
    let changed = overridden(g, label, prop);
    let mut out: Vec<(NodeId, f32)> = Vec::new();
    let col = g.seg.col(label, prop);
    match (g.ix.vector.get(&(label, prop)), col) {
        (Some(ix), Some(col)) if ix.dim as usize == q.len() && matches!(col.kind, ColKind::Vector(_)) => {
            let view = view_of(&g.seg, ix);
            let vecs = BaseVecs { seg: &g.seg, col, norms: g.seg.f32s(ix.norms) };
            let dead = g.delta.del_nodes.len() + changed.len();
            for (row, s) in hnsw::search(&view, &vecs, base_n, q, k + dead.min(4 * k + 64), ef.max(k)) {
                let id = NodeId::new(label, row as u64);
                if g.alive(id) && !changed.contains(&id) {
                    out.push((id, s));
                }
            }
        }
        _ => {
            if let Some(col) = col {
                for o in 0..base_n {
                    let id = NodeId::new(label, o as u64);
                    if let Some(v) = col.vec_at(&g.seg, o) {
                        if g.alive(id) && !changed.contains(&id) {
                            out.push((id, score(v)));
                        }
                    }
                }
            }
        }
    }
    for id in changed {
        if let Value::Vector(v) = g.prop(id, prop) {
            if g.alive(id) {
                out.push((id, score(&v)));
            }
        }
    }
    if let Some(rows) = g.delta.new_nodes.get(label as usize) {
        for (i, r) in rows.iter().enumerate() {
            if let Some(Value::Vector(v)) = r.as_ref().and_then(|ps| ps.iter().find(|(p, _)| *p == prop).map(|(_, v)| v)) {
                out.push((NodeId::new(label, (base_n + i) as u64), score(v)));
            }
        }
    }
    top(out, k)
}

/// The `k` nodes of `label` whose `prop` text best matches the query words (BM25).
pub fn text_search(g: &Graph, label: u16, prop: u16, query: &str, k: usize) -> Vec<(NodeId, f32)> {
    let terms = text::tokens(query);
    if terms.is_empty() {
        return vec![];
    }
    let base_n = g.seg.count(label);
    let changed = overridden(g, label, prop);
    let mut out: Vec<(NodeId, f32)> = Vec::new();
    // Rows the stored index does not cover (or covers with old text).
    let mut loose: Vec<NodeId> = changed.clone();
    if let Some(rows) = g.delta.new_nodes.get(label as usize) {
        loose.extend(rows.iter().enumerate().filter(|(_, r)| r.is_some()).map(|(i, _)| NodeId::new(label, base_n + i as u64)));
    }
    let (docs, avgdl, view) = match g.ix.text.get(&(label, prop)) {
        Some(ix) => {
            let v = text::View {
                term_bytes: g.seg.raw(ix.term_bytes),
                term_offs: g.seg.u64s(ix.term_offs),
                post_offs: g.seg.u64s(ix.post_offs),
                posts: g.seg.u32s(ix.posts),
                doclen: g.seg.u32s(ix.doclen),
                docs: ix.docs,
                avgdl: ix.avgdl,
            };
            let mut acc: AHashMap<u32, f32> = AHashMap::new();
            v.score(&terms, &mut acc);
            for (row, s) in acc {
                let id = NodeId::new(label, row as u64);
                if g.alive(id) && !changed.contains(&id) {
                    out.push((id, s));
                }
            }
            (ix.docs as f64, ix.avgdl, Some(v))
        }
        None => {
            g.scan(label, &mut |id| {
                if id.offset() < base_n && !changed.contains(&id) {
                    loose.push(id);
                }
                true
            });
            (0.0, 0.0, None)
        }
    };
    if !loose.is_empty() {
        // Term frequencies of the loose rows, then BM25 with the stored statistics
        // (or with statistics of the loose rows themselves when there is no stored index).
        let mut rows: Vec<(NodeId, u32, Vec<u32>)> = Vec::new();
        let mut df = vec![0u64; terms.len()];
        let mut total = 0u64;
        for id in loose {
            let Value::Str(s) = g.prop(id, prop) else { continue };
            let mut tf = vec![0u32; terms.len()];
            let mut dl = 0u32;
            text::tokenize(&s, |t| {
                dl += 1;
                for (i, q) in terms.iter().enumerate() {
                    if q == t {
                        tf[i] += 1;
                    }
                }
            });
            for (i, f) in tf.iter().enumerate() {
                if *f > 0 {
                    df[i] += 1;
                }
            }
            total += dl as u64;
            rows.push((id, dl, tf));
        }
        let n_docs = docs + rows.len() as f64;
        let avg = if view.is_some() { avgdl } else { total as f32 / rows.len().max(1) as f32 };
        for (id, dl, tf) in rows {
            let mut s = 0.0;
            for (i, f) in tf.iter().enumerate() {
                if *f > 0 {
                    let base_df = view.as_ref().map(|v| v.postings(&terms[i]).len() / 2).unwrap_or(0) as f64;
                    s += text::bm25(*f as f32, dl as f32, avg, text::idf(n_docs, base_df + df[i] as f64));
                }
            }
            if s > 0.0 {
                out.push((id, s));
            }
        }
    }
    top(out, k)
}
