//! Values ↔ JSON for the wire and the CLI.
use crate::store::graph::Graph;
use crate::value::Value;
use serde_json::{json, Map, Value as J};

fn num(f: f64) -> J {
    serde_json::Number::from_f64(f).map(J::Number).unwrap_or(J::Null)
}

/// JSON without catalog access: nodes become their ids.
pub fn to_json_plain(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => json!(i),
        Value::Float(f) => num(*f),
        Value::Str(s) => J::String(s.to_string()),
        Value::Vector(x) => J::Array(x.iter().map(|f| num(*f as f64)).collect()),
        Value::List(l) | Value::Path(l) => J::Array(l.iter().map(to_json_plain).collect()),
        Value::Map(m) => J::Object(m.iter().map(|(k, v)| (k.clone(), to_json_plain(v))).collect()),
        Value::Node(n) => json!({"_id": n.0}),
        Value::Edge(e) => json!({"_src": e.src.0, "_dst": e.dst.0}),
    }
}

/// JSON with nodes and edges expanded: `{"_id", "_label", ...props}` / `{"_src", "_dst", "_type", ...props}`.
pub fn to_json(g: &Graph, v: &Value) -> J {
    match v {
        Value::Node(n) => {
            let mut m = Map::new();
            m.insert("_id".into(), json!(n.0));
            m.insert("_label".into(), json!(g.cat.labels.get(n.label() as usize)));
            for (k, v) in g.props(*n) {
                m.insert(g.cat.props[k as usize].clone(), to_json(g, &v));
            }
            J::Object(m)
        }
        Value::Edge(e) => {
            let mut m = Map::new();
            m.insert("_src".into(), json!(e.src.0));
            m.insert("_dst".into(), json!(e.dst.0));
            m.insert("_type".into(), json!(g.cat.types.get(e.ty as usize)));
            for (k, v) in g.edge_props(e.ty, &e.props) {
                m.insert(g.cat.props[k as usize].clone(), to_json(g, &v));
            }
            J::Object(m)
        }
        Value::List(l) | Value::Path(l) => J::Array(l.iter().map(|x| to_json(g, x)).collect()),
        Value::Map(m) => J::Object(m.iter().map(|(k, v)| (k.clone(), to_json(g, v))).collect()),
        other => to_json_plain(other),
    }
}
