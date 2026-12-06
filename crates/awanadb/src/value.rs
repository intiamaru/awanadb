//! Values, node ids and their ordering.
use std::cmp::Ordering;
use std::sync::Arc;

/// A node id: label in the top 24 bits, row offset inside the label's table in the low 40.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct NodeId(pub u64);

pub const OFFSET_BITS: u32 = 40;
pub const OFFSET_MASK: u64 = (1 << OFFSET_BITS) - 1;

impl NodeId {
    #[inline]
    pub fn new(label: u16, offset: u64) -> Self {
        NodeId(((label as u64) << OFFSET_BITS) | offset)
    }
    #[inline]
    pub fn label(self) -> u16 {
        (self.0 >> OFFSET_BITS) as u16
    }
    #[inline]
    pub fn offset(self) -> u64 {
        self.0 & OFFSET_MASK
    }
}

/// Where an edge's properties live.
#[derive(Clone, Debug)]
pub enum EdgeProps {
    /// No properties.
    None,
    /// Stored in the base segment: (source label, forward position).
    Base(u16, u64),
    /// Stored in the in-memory delta.
    Delta(Arc<Vec<(u16, Value)>>),
}

#[derive(Clone, Debug)]
pub struct EdgeVal {
    pub src: NodeId,
    pub dst: NodeId,
    pub ty: u16,
    pub props: EdgeProps,
}

impl EdgeVal {
    /// Identity used for "an edge is not walked twice in one pattern".
    pub fn same(&self, o: &EdgeVal) -> bool {
        if self.src != o.src || self.dst != o.dst || self.ty != o.ty {
            return false;
        }
        match (&self.props, &o.props) {
            (EdgeProps::Base(_, a), EdgeProps::Base(_, b)) => a == b,
            (EdgeProps::Delta(a), EdgeProps::Delta(b)) => Arc::ptr_eq(a, b),
            (EdgeProps::None, EdgeProps::None) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Vector(Arc<[f32]>),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
    Node(NodeId),
    Edge(Box<EdgeVal>),
    Path(Vec<Value>),
}

impl Value {
    pub fn str(s: &str) -> Value {
        Value::Str(Arc::from(s))
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn truthy(&self) -> bool {
        matches!(self, Value::Bool(true))
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Float(f) => Some(*f as i64),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    fn rank(&self) -> u8 {
        match self {
            Value::Null => 9,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Float(_) => 2,
            Value::Str(_) => 3,
            Value::Vector(_) => 4,
            Value::List(_) => 5,
            Value::Map(_) => 6,
            Value::Node(_) => 7,
            Value::Edge(_) => 8,
            Value::Path(_) => 8,
        }
    }
    /// Cypher equality: `None` when either side is null.
    pub fn eq3(&self, o: &Value) -> Option<bool> {
        if self.is_null() || o.is_null() {
            return None;
        }
        Some(self.total_cmp(o) == Ordering::Equal)
    }
    /// A total order used by ORDER BY, DISTINCT and grouping. Nulls sort last.
    pub fn total_cmp(&self, o: &Value) -> Ordering {
        use Value::*;
        match (self, o) {
            (Int(a), Int(b)) => a.cmp(b),
            (Int(a), Float(b)) => (*a as f64).total_cmp(b),
            (Float(a), Int(b)) => a.total_cmp(&(*b as f64)),
            (Float(a), Float(b)) => a.total_cmp(b),
            (Bool(a), Bool(b)) => a.cmp(b),
            (Str(a), Str(b)) => a.as_ref().cmp(b.as_ref()),
            (Node(a), Node(b)) => a.cmp(b),
            (List(a), List(b)) | (Path(a), Path(b)) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    let c = x.total_cmp(y);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                a.len().cmp(&b.len())
            }
            (Vector(a), Vector(b)) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    let c = x.total_cmp(y);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                a.len().cmp(&b.len())
            }
            (Map(a), Map(b)) => {
                for ((ka, va), (kb, vb)) in a.iter().zip(b.iter()) {
                    let c = ka.cmp(kb).then_with(|| va.total_cmp(vb));
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                a.len().cmp(&b.len())
            }
            (Edge(a), Edge(b)) => (a.src, a.ty, a.dst).cmp(&(b.src, b.ty, b.dst)),
            (Null, Null) => Ordering::Equal,
            _ => self.rank().cmp(&o.rank()),
        }
    }
    /// A hash consistent with `total_cmp == Equal` (ints and equal floats collide on purpose).
    pub fn hash64(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        // This hash is written to disk (lookup indexes), so it must never change between
        // processes or builds: a fixed FNV-1a with a final mix, not a seeded hasher.
        let mut h = StableHasher(0xcbf29ce484222325);
        self.hash_into(&mut h);
        let _ = 0u8.hash(&mut h);
        h.finish()
    }
    pub fn hash_into<H: std::hash::Hasher>(&self, h: &mut H) {
        use std::hash::Hash;
        match self {
            Value::Null => 0u8.hash(h),
            Value::Bool(b) => (1u8, b).hash(h),
            Value::Int(i) => (2u8, (*i as f64).to_bits()).hash(h),
            Value::Float(f) => (2u8, f.to_bits()).hash(h),
            Value::Str(s) => (3u8, s.as_ref()).hash(h),
            Value::Vector(v) => {
                4u8.hash(h);
                for x in v.iter() {
                    x.to_bits().hash(h)
                }
            }
            Value::List(l) | Value::Path(l) => {
                5u8.hash(h);
                for x in l {
                    x.hash_into(h)
                }
            }
            Value::Map(m) => {
                6u8.hash(h);
                for (k, v) in m {
                    k.hash(h);
                    v.hash_into(h)
                }
            }
            Value::Node(n) => (7u8, n.0).hash(h),
            Value::Edge(e) => (8u8, e.src.0, e.ty, e.dst.0).hash(h),
        }
    }
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOL",
            Value::Int(_) => "INT",
            Value::Float(_) => "FLOAT",
            Value::Str(_) => "STRING",
            Value::Vector(_) => "VECTOR",
            Value::List(_) => "LIST",
            Value::Map(_) => "MAP",
            Value::Node(_) => "NODE",
            Value::Edge(_) => "EDGE",
            Value::Path(_) => "PATH",
        }
    }
}

pub struct StableHasher(pub u64);
impl std::hash::Hasher for StableHasher {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }
    fn finish(&self) -> u64 {
        let mut x = self.0;
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51afd7ed558ccd);
        x ^= x >> 33;
        x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
        x ^ (x >> 33)
    }
}

/// Wrapper giving `Value` the `Eq + Hash + Ord` needed for grouping keys.
#[derive(Clone, Debug)]
pub struct Key(pub Vec<Value>);
impl PartialEq for Key {
    fn eq(&self, o: &Self) -> bool {
        self.0.len() == o.0.len() && self.0.iter().zip(&o.0).all(|(a, b)| a.total_cmp(b) == Ordering::Equal)
    }
}
impl Eq for Key {}
impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        for v in &self.0 {
            v.hash_into(h)
        }
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Float(v)
    }
}
impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::str(v)
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::Str(Arc::from(v))
    }
}
impl From<Vec<f32>> for Value {
    fn from(v: Vec<f32>) -> Self {
        Value::Vector(Arc::from(v))
    }
}

/// JSON → Value. Arrays made only of numbers stay lists; use `to_vector` where a vector is wanted.
pub fn from_json(j: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match j {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else {
                Value::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        J::String(s) => Value::str(s),
        J::Array(a) => Value::List(a.iter().map(from_json).collect()),
        J::Object(o) => Value::Map(o.iter().map(|(k, v)| (k.clone(), from_json(v))).collect()),
    }
}

/// A list of numbers (or a vector) as a float vector.
pub fn to_vector(v: &Value) -> Option<Arc<[f32]>> {
    match v {
        Value::Vector(v) => Some(v.clone()),
        Value::List(l) => {
            let mut out = Vec::with_capacity(l.len());
            for x in l {
                out.push(x.as_f64()? as f32);
            }
            Some(Arc::from(out))
        }
        _ => None,
    }
}
