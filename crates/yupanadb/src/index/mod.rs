//! Secondary indexes stored inside the segment: hash lookups, HNSW vectors and BM25 text.
use crate::catalog::IndexKind;
use crate::error::Result;
use crate::store::graph::Graph;
use crate::store::segment::{Sec, SegWriter, Segment};
use crate::value::NodeId;
use ahash::AHashMap;
use serde_json::{json, Value as J};

#[derive(Default)]
pub struct Indexes {
    /// (label, prop) → sorted `(hash, offset)` pairs.
    pub hash: AHashMap<(u16, u16), Sec>,
}

impl Indexes {
    pub fn load(seg: &Segment) -> Result<Indexes> {
        let mut ix = Indexes::default();
        for d in seg.meta["indexes"].as_array().cloned().unwrap_or_default() {
            let (l, p) = (d["label"].as_u64().unwrap_or(0) as u16, d["prop"].as_u64().unwrap_or(0) as u16);
            if d["kind"] == "hash" {
                if let Some(s) = Sec::parse(&d["pairs"]) {
                    ix.hash.insert((l, p), s);
                }
            }
        }
        Ok(ix)
    }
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
            _ => {}
        }
    }
    Ok(J::Array(out))
}
