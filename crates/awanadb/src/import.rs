//! Bulk CSV import. Node files: the first column is the key (it gets a unique index), the other
//! columns are properties. Edge files: the first two columns are the keys of the endpoints, the
//! other columns are edge properties. Column types are inferred: integer, then float, then text.
use crate::catalog::IndexKind;
use crate::error::{Error, Result};
use crate::store::graph::Graph;
use crate::value::{NodeId, Value};
use ahash::AHashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// Splits one CSV line (double quotes may wrap fields that contain commas; `""` is a quote).
pub fn split(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn value(s: &str) -> Value {
    if s.is_empty() {
        return Value::Null;
    }
    if let Ok(i) = s.parse::<i64>() {
        return Value::Int(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        return Value::Float(f);
    }
    match s {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::str(s),
    }
}

pub struct NodeFile<'a> {
    pub label: &'a str,
    pub path: &'a Path,
}
pub struct EdgeFile<'a> {
    pub ty: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub path: &'a Path,
}

/// Loads the files in one bulk transaction. Returns (nodes, edges) created.
pub fn import(g: &mut Graph, nodes: &[NodeFile], edges: &[EdgeFile]) -> Result<(u64, u64)> {
    import_chunked(g, nodes, edges, FLUSH_EVERY)
}

/// Rows loaded between two flushes of a bulk load. The delta holds a few hundred bytes per row,
/// so this bounds the memory of an import whatever the size of the files.
pub const FLUSH_EVERY: u64 = 4_000_000;

/// `import` with a chosen number of rows between flushes to the segment.
pub fn import_chunked(g: &mut Graph, nodes: &[NodeFile], edges: &[EdgeFile], flush_every: u64) -> Result<(u64, u64)> {
    g.bulk(|g| {
        let mut since_flush = 0u64;
        let mut keys: AHashMap<u16, AHashMap<String, NodeId>> = AHashMap::new();
        let (mut nn, mut ne) = (0u64, 0u64);
        for nf in nodes {
            let label = g.intern_label(nf.label)?;
            let mut lines = BufReader::new(std::fs::File::open(nf.path)?).lines();
            let header = split(&lines.next().ok_or_else(|| Error::Query(format!("{} is empty", nf.path.display())))??);
            let mut props = Vec::with_capacity(header.len());
            for h in &header {
                props.push(g.intern_prop(h.trim())?);
            }
            g.create_index(IndexKind::Unique, label, props[0])?;
            let map = keys.entry(label).or_default();
            for line in lines {
                let line = line?;
                if line.is_empty() {
                    continue;
                }
                let f = split(&line);
                let ps = f.iter().zip(&props).map(|(v, p)| (*p, value(v))).collect();
                let id = g.create_node_unchecked(label, ps)?;
                map.insert(f[0].clone(), id);
                nn += 1;
                since_flush += 1;
                if since_flush >= flush_every {
                    g.bulk_flush()?;
                    since_flush = 0;
                }
            }
        }
        for ef in edges {
            let ty = g.intern_type(ef.ty)?;
            let (Some(fl), Some(tl)) = (g.cat.label(ef.from), g.cat.label(ef.to)) else { return Err(Error::Query(format!("edge file {} refers to a label with no node file", ef.path.display()))) };
            let mut lines = BufReader::new(std::fs::File::open(ef.path)?).lines();
            let header = split(&lines.next().ok_or_else(|| Error::Query(format!("{} is empty", ef.path.display())))??);
            let mut props = Vec::new();
            for h in header.iter().skip(2) {
                props.push(g.intern_prop(h.trim())?);
            }
            let (fm, tm) = (keys.get(&fl), keys.get(&tl));
            for line in lines {
                let line = line?;
                if line.is_empty() {
                    continue;
                }
                let f = split(&line);
                let (Some(a), Some(b)) = (fm.and_then(|m| m.get(&f[0])), tm.and_then(|m| m.get(&f[1]))) else {
                    return Err(Error::Query(format!("{}: no node for edge {} → {}", ef.path.display(), f[0], f[1])));
                };
                let ps = f.iter().skip(2).zip(&props).map(|(v, p)| (*p, value(v))).filter(|(_, v)| !v.is_null()).collect();
                g.add_edge(*a, ty, *b, ps)?;
                ne += 1;
                since_flush += 1;
                if since_flush >= flush_every {
                    g.bulk_flush()?;
                    since_flush = 0;
                }
            }
        }
        Ok((nn, ne))
    })
}
