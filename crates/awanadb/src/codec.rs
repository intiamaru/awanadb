//! Compact binary encoding of values, used by the WAL and by mixed-type columns.
use crate::error::{Error, Result};
use crate::value::{NodeId, Value};
use std::sync::Arc;

pub fn put_u8(b: &mut Vec<u8>, v: u8) {
    b.push(v)
}
pub fn put_u16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes())
}
pub fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes())
}
pub fn put_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes())
}
pub fn put_str(b: &mut Vec<u8>, s: &str) {
    put_u32(b, s.len() as u32);
    b.extend_from_slice(s.as_bytes())
}

pub fn put_value(b: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => b.push(0),
        Value::Bool(false) => b.push(1),
        Value::Bool(true) => b.push(2),
        Value::Int(i) => {
            b.push(3);
            b.extend_from_slice(&i.to_le_bytes())
        }
        Value::Float(f) => {
            b.push(4);
            b.extend_from_slice(&f.to_le_bytes())
        }
        Value::Str(s) => {
            b.push(5);
            put_str(b, s)
        }
        Value::Vector(v) => {
            b.push(6);
            put_u32(b, v.len() as u32);
            for x in v.iter() {
                b.extend_from_slice(&x.to_le_bytes())
            }
        }
        Value::List(l) | Value::Path(l) => {
            b.push(7);
            put_u32(b, l.len() as u32);
            for x in l {
                put_value(b, x)
            }
        }
        Value::Map(m) => {
            b.push(8);
            put_u32(b, m.len() as u32);
            for (k, x) in m {
                put_str(b, k);
                put_value(b, x)
            }
        }
        Value::Node(n) => {
            b.push(9);
            put_u64(b, n.0)
        }
        // Edges are never stored as property values.
        Value::Edge(_) => b.push(0),
    }
}

pub struct Reader<'a> {
    pub b: &'a [u8],
    pub p: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Reader { b, p: 0 }
    }
    pub fn done(&self) -> bool {
        self.p >= self.b.len()
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.p + n > self.b.len() {
            return Err(Error::Corrupt("unexpected end of record".into()));
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn str(&mut self) -> Result<&'a str> {
        let n = self.u32()? as usize;
        std::str::from_utf8(self.take(n)?).map_err(|_| Error::Corrupt("bad utf8".into()))
    }
    pub fn value(&mut self) -> Result<Value> {
        Ok(match self.u8()? {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => Value::Int(i64::from_le_bytes(self.take(8)?.try_into().unwrap())),
            4 => Value::Float(f64::from_le_bytes(self.take(8)?.try_into().unwrap())),
            5 => Value::str(self.str()?),
            6 => {
                let n = self.u32()? as usize;
                let raw = self.take(n * 4)?;
                let v: Vec<f32> = raw.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
                Value::Vector(Arc::from(v))
            }
            7 => {
                let n = self.u32()? as usize;
                let mut l = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    l.push(self.value()?)
                }
                Value::List(l)
            }
            8 => {
                let n = self.u32()? as usize;
                let mut m = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    let k = self.str()?.to_string();
                    m.push((k, self.value()?))
                }
                Value::Map(m)
            }
            9 => Value::Node(NodeId(self.u64()?)),
            t => return Err(Error::Corrupt(format!("unknown value tag {t}"))),
        })
    }
}

pub fn decode_value(b: &[u8]) -> Result<Value> {
    Reader::new(b).value()
}
