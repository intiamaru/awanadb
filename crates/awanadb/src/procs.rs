//! Built-in procedures, callable with `CALL name(args) YIELD columns`.
use crate::error::{q, Result};
use crate::store::graph::Graph;
use crate::value::Value;

pub type ProcOut = (Vec<&'static str>, Vec<Vec<Value>>);

pub fn call(g: &Graph, name: &str, args: Vec<Value>) -> Result<ProcOut> {
    let _ = &args;
    Ok(match name {
        "db.labels" => (vec!["label", "count"], g.cat.labels.iter().enumerate().map(|(i, l)| vec![Value::str(l), Value::Int(g.label_live.get(i).copied().unwrap_or(0) as i64)]).collect()),
        "db.types" | "db.relationshiptypes" => (vec!["type", "count"], g.cat.types.iter().enumerate().map(|(i, l)| vec![Value::str(l), Value::Int(g.type_edges.get(i).copied().unwrap_or(0) as i64)]).collect()),
        "db.propertykeys" => (vec!["key"], g.cat.props.iter().map(|p| vec![Value::str(p)]).collect()),
        "db.stats" => (vec!["stats"], vec![vec![crate::value::from_json(&g.stats())]]),
        "db.schema" => (vec!["schema"], vec![vec![crate::value::from_json(&g.cat.to_json())]]),
        _ => return q(format!("unknown procedure {name}")),
    })
}
