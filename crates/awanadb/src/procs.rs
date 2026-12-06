//! Built-in procedures, callable with `CALL name(args) YIELD columns`.
use crate::error::{q, Error, Result};
use crate::index::ppr::{ppr, PprOptions};
use crate::index::{text_search, vector_search};
use crate::store::graph::{Dir, Graph};
use crate::value::{to_vector, NodeId, Value};

pub type ProcOut = (Vec<&'static str>, Vec<Vec<Value>>);

fn opt<'a>(m: &'a Value, k: &str) -> Option<&'a Value> {
    match m {
        Value::Map(m) => m.iter().find(|(x, _)| x == k).map(|(_, v)| v).filter(|v| !v.is_null()),
        _ => None,
    }
}

fn label_prop(g: &Graph, name: &str, l: &Value, p: &Value) -> Result<Option<(u16, u16)>> {
    let (Some(l), Some(p)) = (l.as_str(), p.as_str()) else { return q(format!("{name} needs a label and a property name")) };
    Ok(match (g.cat.label(l), g.cat.prop(p)) {
        (Some(l), Some(p)) => Some((l, p)),
        _ => None,
    })
}

/// Seeds given as nodes, `[node, weight]` pairs or `{node, score}` maps.
fn seeds_of(v: &Value) -> Result<Vec<(NodeId, f64)>> {
    let Value::List(l) = v else { return q("seeds must be a list of nodes or [node, weight] pairs") };
    let mut out = Vec::with_capacity(l.len());
    for s in l {
        match s {
            Value::Node(n) => out.push((*n, 1.0)),
            Value::List(p) if p.len() == 2 => match (&p[0], p[1].as_f64()) {
                (Value::Node(n), Some(w)) => out.push((*n, w)),
                _ => return q("a seed pair is [node, weight]"),
            },
            Value::Map(_) => match (opt(s, "node"), opt(s, "score").or(opt(s, "weight")).and_then(|x| x.as_f64())) {
                (Some(Value::Node(n)), w) => out.push((*n, w.unwrap_or(1.0))),
                _ => return q("a seed map is {node, score}"),
            },
            Value::Null => {}
            _ => return q("seeds must be a list of nodes or [node, weight] pairs"),
        }
    }
    Ok(out)
}

pub fn ppr_options(g: &Graph, o: &Value) -> Result<(PprOptions, Option<u16>, usize)> {
    let mut p = PprOptions::default();
    if let Some(a) = opt(o, "alpha").and_then(|x| x.as_f64()) {
        p.alpha = a.clamp(0.01, 0.99);
    }
    if let Some(e) = opt(o, "eps").and_then(|x| x.as_f64()) {
        p.eps = e.max(1e-12);
    }
    if let Some(w) = opt(o, "max_work").and_then(|x| x.as_i64()) {
        p.max_work = w.max(1) as u64;
    }
    if let Some(d) = opt(o, "direction").and_then(|x| x.as_str()) {
        p.dir = match d.to_ascii_lowercase().as_str() {
            "out" => Dir::Out,
            "in" => Dir::In,
            _ => Dir::Both,
        };
    }
    if let Some(Value::List(ts)) = opt(o, "types") {
        p.types = Some(ts.iter().filter_map(|t| t.as_str().and_then(|t| g.cat.etype(t))).collect());
    }
    if let Some(w) = opt(o, "weight").and_then(|x| x.as_str()) {
        p.weight = g.cat.prop(w);
    }
    let label = match opt(o, "label").and_then(|x| x.as_str()) {
        Some(l) => Some(g.cat.label(l).ok_or_else(|| Error::Query(format!("unknown label {l}")))?),
        None => None,
    };
    let limit = opt(o, "limit").and_then(|x| x.as_i64()).unwrap_or(20).max(1) as usize;
    Ok((p, label, limit))
}

fn ranked(scores: ahash::AHashMap<NodeId, f64>, label: Option<u16>, limit: usize) -> Vec<Vec<Value>> {
    let mut v: Vec<(NodeId, f64)> = scores.into_iter().filter(|(n, _)| label.map(|l| n.label() == l).unwrap_or(true)).collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    v.truncate(limit);
    v.into_iter().map(|(n, s)| vec![Value::Node(n), Value::Float(s)]).collect()
}

pub fn call(g: &Graph, name: &str, args: Vec<Value>) -> Result<ProcOut> {
    let arg = |i: usize| -> &Value { args.get(i).unwrap_or(&Value::Null) };
    Ok(match name {
        "db.labels" => (vec!["label", "count"], g.cat.labels.iter().enumerate().map(|(i, l)| vec![Value::str(l), Value::Int(g.label_live.get(i).copied().unwrap_or(0) as i64)]).collect()),
        "db.types" | "db.relationshiptypes" => (vec!["type", "count"], g.cat.types.iter().enumerate().map(|(i, l)| vec![Value::str(l), Value::Int(g.type_edges.get(i).copied().unwrap_or(0) as i64)]).collect()),
        "db.propertykeys" => (vec!["key"], g.cat.props.iter().map(|p| vec![Value::str(p)]).collect()),
        "db.stats" => (vec!["stats"], vec![vec![crate::value::from_json(&g.stats())]]),
        "db.schema" => (vec!["schema"], vec![vec![crate::value::from_json(&g.cat.to_json())]]),
        // vector.search(label, property, vector, k [, ef]) → node, score (cosine similarity)
        "vector.search" => {
            let Some(qv) = to_vector(arg(2)) else { return q("vector.search(label, property, vector, k): the vector must be a list of numbers") };
            let k = arg(3).as_i64().unwrap_or(10).max(1) as usize;
            let ef = arg(4).as_i64().unwrap_or(0).max(0) as usize;
            let rows = match label_prop(g, name, arg(0), arg(1))? {
                Some((l, p)) => vector_search(g, l, p, &qv, k, if ef == 0 { (k * 4).max(64) } else { ef }),
                None => vec![],
            };
            (vec!["node", "score"], rows.into_iter().map(|(n, s)| vec![Value::Node(n), Value::Float(s as f64)]).collect())
        }
        // text.search(label, property, query, k) → node, score (BM25)
        "text.search" => {
            let Some(query) = arg(2).as_str() else { return q("text.search(label, property, query, k): the query must be a string") };
            let k = arg(3).as_i64().unwrap_or(10).max(1) as usize;
            let rows = match label_prop(g, name, arg(0), arg(1))? {
                Some((l, p)) => text_search(g, l, p, query, k),
                None => vec![],
            };
            (vec!["node", "score"], rows.into_iter().map(|(n, s)| vec![Value::Node(n), Value::Float(s as f64)]).collect())
        }
        // graph.ppr(seeds, {alpha, eps, direction, types, weight, label, limit}) → node, score
        "graph.ppr" => {
            let seeds = seeds_of(arg(0))?;
            let (o, label, limit) = ppr_options(g, arg(1))?;
            (vec!["node", "score"], ranked(ppr(g, &seeds, &o), label, limit))
        }
        // graph.retrieve({label, vector: {property, value, k}, text: {property, query, k}, seeds, ...ppr options})
        // Seeds come from vector and text search (reciprocal-rank fusion) plus any given seeds;
        // personalized PageRank then spreads them over the graph.
        "graph.retrieve" => {
            let o = arg(0);
            let Some(lname) = opt(o, "label").and_then(|x| x.as_str()) else { return q("graph.retrieve needs {label: ...}") };
            let Some(l) = g.cat.label(lname) else { return Ok((vec!["node", "score"], vec![])) };
            let mut fused: ahash::AHashMap<NodeId, f64> = ahash::AHashMap::new();
            let mut add = |hits: Vec<(NodeId, f32)>, weight: f64| {
                for (rank, (n, _)) in hits.into_iter().enumerate() {
                    *fused.entry(n).or_insert(0.0) += weight / (60.0 + rank as f64 + 1.0);
                }
            };
            if let Some(v) = opt(o, "vector") {
                let prop = opt(v, "property").and_then(|x| x.as_str()).and_then(|p| g.cat.prop(p));
                let qv = opt(v, "value").and_then(to_vector);
                let k = opt(v, "k").and_then(|x| x.as_i64()).unwrap_or(20).max(1) as usize;
                if let (Some(p), Some(qv)) = (prop, qv) {
                    add(vector_search(g, l, p, &qv, k, (k * 4).max(64)), opt(v, "weight").and_then(|x| x.as_f64()).unwrap_or(1.0));
                }
            }
            if let Some(t) = opt(o, "text") {
                let prop = opt(t, "property").and_then(|x| x.as_str()).and_then(|p| g.cat.prop(p));
                let k = opt(t, "k").and_then(|x| x.as_i64()).unwrap_or(20).max(1) as usize;
                if let (Some(p), Some(query)) = (prop, opt(t, "query").and_then(|x| x.as_str())) {
                    add(text_search(g, l, p, query, k), opt(t, "weight").and_then(|x| x.as_f64()).unwrap_or(1.0));
                }
            }
            let mut seeds: Vec<(NodeId, f64)> = fused.into_iter().collect();
            if let Some(s) = opt(o, "seeds") {
                seeds.extend(seeds_of(s)?);
            }
            let (po, _, limit) = ppr_options(g, o)?;
            let scores = if opt(o, "ppr").map(|x| matches!(x, Value::Bool(false))).unwrap_or(false) { seeds.into_iter().collect() } else { ppr(g, &seeds, &po) };
            (vec!["node", "score"], ranked(scores, Some(l), limit))
        }
        _ => return q(format!("unknown procedure {name}")),
    })
}
