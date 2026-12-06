//! The per-tenant catalog: names ↔ ids, declared schema and indexes.
//! It is tiny, lives in memory and is persisted as JSON inside the segment footer.
use crate::error::{Error, Result};
use crate::value::Value;
use ahash::AHashMap;
use serde_json::{json, Value as J};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PType {
    Any,
    Bool,
    Int,
    Float,
    Str,
    Vector(u32),
    List,
    Map,
}

impl PType {
    pub fn parse(s: &str) -> Result<PType> {
        let u = s.trim().to_ascii_uppercase();
        Ok(match u.as_str() {
            "ANY" => PType::Any,
            "BOOL" | "BOOLEAN" => PType::Bool,
            "INT" | "INTEGER" | "INT64" => PType::Int,
            "FLOAT" | "DOUBLE" => PType::Float,
            "STRING" | "TEXT" => PType::Str,
            "LIST" => PType::List,
            "MAP" => PType::Map,
            _ => {
                if let Some(d) = u.strip_prefix("VECTOR(").and_then(|r| r.strip_suffix(')')) {
                    PType::Vector(d.trim().parse().map_err(|_| Error::Schema(format!("bad vector size in {s}")))?)
                } else if u == "VECTOR" {
                    PType::Vector(0)
                } else {
                    return Err(Error::Schema(format!("unknown type {s}")));
                }
            }
        })
    }
    pub fn name(&self) -> String {
        match self {
            PType::Any => "ANY".into(),
            PType::Bool => "BOOL".into(),
            PType::Int => "INT".into(),
            PType::Float => "FLOAT".into(),
            PType::Str => "STRING".into(),
            PType::Vector(0) => "VECTOR".into(),
            PType::Vector(d) => format!("VECTOR({d})"),
            PType::List => "LIST".into(),
            PType::Map => "MAP".into(),
        }
    }
    /// Checks a value against the type; ints are accepted where floats are declared.
    pub fn accepts(&self, v: &Value) -> bool {
        match (self, v) {
            (_, Value::Null) | (PType::Any, _) => true,
            (PType::Bool, Value::Bool(_)) => true,
            (PType::Int, Value::Int(_)) => true,
            (PType::Float, Value::Float(_) | Value::Int(_)) => true,
            (PType::Str, Value::Str(_)) => true,
            (PType::Vector(d), Value::Vector(x)) => *d == 0 || *d as usize == x.len(),
            (PType::Vector(d), Value::List(l)) => (*d == 0 || *d as usize == l.len()) && l.iter().all(|x| x.as_f64().is_some()),
            (PType::List, Value::List(_)) => true,
            (PType::Map, Value::Map(_)) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TableSchema {
    /// Reject properties that are not declared.
    pub strict: bool,
    /// (property, type, required)
    pub props: Vec<(u16, PType, bool)>,
    /// For edge types: allowed (from label, to label) pairs. Empty = any.
    pub endpoints: Vec<(u16, u16)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IndexKind {
    /// Equality lookups.
    Hash,
    /// Equality lookups, and at most one node per value.
    Unique,
    /// Approximate nearest neighbours (cosine).
    Vector,
    /// BM25 full text.
    Text,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IndexDef {
    pub kind: IndexKind,
    pub label: u16,
    pub prop: u16,
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub labels: Vec<String>,
    pub types: Vec<String>,
    pub props: Vec<String>,
    label_ix: AHashMap<String, u16>,
    type_ix: AHashMap<String, u16>,
    prop_ix: AHashMap<String, u16>,
    pub node_schema: AHashMap<u16, TableSchema>,
    pub edge_schema: AHashMap<u16, TableSchema>,
    pub indexes: Vec<IndexDef>,
}

impl Catalog {
    pub fn label(&self, name: &str) -> Option<u16> {
        self.label_ix.get(name).copied()
    }
    pub fn etype(&self, name: &str) -> Option<u16> {
        self.type_ix.get(name).copied()
    }
    pub fn prop(&self, name: &str) -> Option<u16> {
        self.prop_ix.get(name).copied()
    }
    pub fn add_label(&mut self, name: &str) -> u16 {
        if let Some(i) = self.label(name) {
            return i;
        }
        let i = self.labels.len() as u16;
        self.labels.push(name.to_string());
        self.label_ix.insert(name.to_string(), i);
        i
    }
    pub fn add_type(&mut self, name: &str) -> u16 {
        if let Some(i) = self.etype(name) {
            return i;
        }
        let i = self.types.len() as u16;
        self.types.push(name.to_string());
        self.type_ix.insert(name.to_string(), i);
        i
    }
    pub fn add_prop(&mut self, name: &str) -> u16 {
        if let Some(i) = self.prop(name) {
            return i;
        }
        let i = self.props.len() as u16;
        self.props.push(name.to_string());
        self.prop_ix.insert(name.to_string(), i);
        i
    }
    pub fn index(&self, label: u16, prop: u16, kinds: &[IndexKind]) -> Option<IndexDef> {
        self.indexes.iter().find(|d| d.label == label && d.prop == prop && kinds.contains(&d.kind)).copied()
    }
    pub fn has_lookup(&self, label: u16, prop: u16) -> bool {
        self.index(label, prop, &[IndexKind::Hash, IndexKind::Unique]).is_some()
    }

    /// Validates a full property set for a new node / edge, or a partial one for an update.
    pub fn check(&self, node: bool, table: u16, props: &[(u16, Value)], full: bool) -> Result<()> {
        let sch = if node { self.node_schema.get(&table) } else { self.edge_schema.get(&table) };
        let Some(s) = sch else { return Ok(()) };
        let tname = if node { &self.labels[table as usize] } else { &self.types[table as usize] };
        for (p, v) in props {
            match s.props.iter().find(|d| d.0 == *p) {
                Some((_, t, req)) => {
                    if !t.accepts(v) {
                        return Err(Error::Schema(format!(
                            "{tname}.{} expects {} but got {}",
                            self.props[*p as usize],
                            t.name(),
                            v.type_name()
                        )));
                    }
                    if *req && v.is_null() {
                        return Err(Error::Schema(format!("{tname}.{} is required", self.props[*p as usize])));
                    }
                }
                None if s.strict => {
                    return Err(Error::Schema(format!("{tname} is strict and has no property {}", self.props[*p as usize])))
                }
                None => {}
            }
        }
        if full {
            for (p, _, req) in &s.props {
                if *req && !props.iter().any(|(k, v)| k == p && !v.is_null()) {
                    return Err(Error::Schema(format!("{tname}.{} is required", self.props[*p as usize])));
                }
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> J {
        let sch = |m: &AHashMap<u16, TableSchema>, names: &Vec<String>| -> J {
            let mut keys: Vec<_> = m.keys().copied().collect();
            keys.sort();
            J::Array(
                keys.iter()
                    .map(|k| {
                        let s = &m[k];
                        json!({
                            "name": names[*k as usize],
                            "strict": s.strict,
                            "props": s.props.iter().map(|(p,t,r)| json!({"name": self.props[*p as usize], "type": t.name(), "required": r})).collect::<Vec<_>>(),
                            "endpoints": s.endpoints.iter().map(|(a,b)| json!([self.labels[*a as usize], self.labels[*b as usize]])).collect::<Vec<_>>(),
                        })
                    })
                    .collect(),
            )
        };
        json!({
            "labels": self.labels, "types": self.types, "props": self.props,
            "node_schema": sch(&self.node_schema, &self.labels),
            "edge_schema": sch(&self.edge_schema, &self.types),
            "indexes": self.indexes.iter().map(|d| json!({
                "kind": match d.kind { IndexKind::Hash => "hash", IndexKind::Unique => "unique", IndexKind::Vector => "vector", IndexKind::Text => "text" },
                "label": self.labels[d.label as usize], "prop": self.props[d.prop as usize]})).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(j: &J) -> Result<Catalog> {
        let mut c = Catalog::default();
        let names = |k: &str| -> Vec<String> {
            j[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
        };
        for n in names("labels") {
            c.add_label(&n);
        }
        for n in names("types") {
            c.add_type(&n);
        }
        for n in names("props") {
            c.add_prop(&n);
        }
        for (key, node) in [("node_schema", true), ("edge_schema", false)] {
            for s in j[key].as_array().cloned().unwrap_or_default() {
                c.apply_schema(node, &s)?;
            }
        }
        for d in j["indexes"].as_array().cloned().unwrap_or_default() {
            let kind = match d["kind"].as_str().unwrap_or("") {
                "hash" => IndexKind::Hash,
                "unique" => IndexKind::Unique,
                "vector" => IndexKind::Vector,
                "text" => IndexKind::Text,
                k => return Err(Error::Schema(format!("unknown index kind {k}"))),
            };
            let label = c.add_label(d["label"].as_str().unwrap_or(""));
            let prop = c.add_prop(d["prop"].as_str().unwrap_or(""));
            c.indexes.push(IndexDef { kind, label, prop });
        }
        Ok(c)
    }

    /// Declares (or replaces) the schema of one node label or edge type from its JSON form:
    /// `{"name": "Person", "strict": true, "props": [{"name":"age","type":"INT","required":false}], "endpoints": [["Person","City"]]}`
    pub fn apply_schema(&mut self, node: bool, s: &J) -> Result<()> {
        let name = s["name"].as_str().ok_or_else(|| Error::Schema("schema needs a name".into()))?;
        let id = if node { self.add_label(name) } else { self.add_type(name) };
        let mut t = TableSchema { strict: s["strict"].as_bool().unwrap_or(false), ..Default::default() };
        for p in s["props"].as_array().cloned().unwrap_or_default() {
            let pn = p["name"].as_str().ok_or_else(|| Error::Schema("property needs a name".into()))?;
            let ty = PType::parse(p["type"].as_str().unwrap_or("ANY"))?;
            t.props.push((self.add_prop(pn), ty, p["required"].as_bool().unwrap_or(false)));
        }
        for e in s["endpoints"].as_array().cloned().unwrap_or_default() {
            let a = e[0].as_str().ok_or_else(|| Error::Schema("endpoint needs [from, to]".into()))?;
            let b = e[1].as_str().ok_or_else(|| Error::Schema("endpoint needs [from, to]".into()))?;
            t.endpoints.push((self.add_label(a), self.add_label(b)));
        }
        if node {
            self.node_schema.insert(id, t);
        } else {
            self.edge_schema.insert(id, t);
        }
        Ok(())
    }
}
