//! The immutable base segment: one file holding every node table as typed columns and every
//! adjacency list as CSR arrays. It is memory-mapped and read in place, so an open tenant costs
//! almost no heap, and the OS page cache decides what stays in RAM.
//!
//! Layout: `magic | sections (8-byte aligned) | meta JSON | footer`.
//! All integers are little-endian.
use crate::codec::{self, Reader};
use crate::error::{Error, Result};
use crate::value::Value;
use memmap2::Mmap;
use serde_json::{json, Value as J};
use std::fs::File;
use std::io::{BufWriter, Seek, Write};
use std::path::Path;
use std::sync::Arc;

const MAGIC: &[u8; 8] = b"AWNSEG01";
const END: &[u8; 8] = b"AWNEND01";

/// A byte range inside the segment file.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sec {
    pub off: u64,
    pub len: u64,
}

impl Sec {
    pub fn json(&self) -> J {
        json!([self.off, self.len])
    }
    pub fn parse(j: &J) -> Option<Sec> {
        let a = j.as_array()?;
        Some(Sec { off: a.first()?.as_u64()?, len: a.get(1)?.as_u64()? })
    }
}

pub struct SegWriter {
    f: BufWriter<File>,
    pos: u64,
}

impl SegWriter {
    pub fn create(path: &Path) -> Result<SegWriter> {
        let mut f = BufWriter::with_capacity(1 << 20, File::create(path)?);
        f.write_all(MAGIC)?;
        Ok(SegWriter { f, pos: 8 })
    }
    fn align(&mut self) -> Result<()> {
        let pad = (8 - self.pos % 8) % 8;
        if pad > 0 {
            self.f.write_all(&[0u8; 8][..pad as usize])?;
            self.pos += pad;
        }
        Ok(())
    }
    pub fn bytes(&mut self, b: &[u8]) -> Result<Sec> {
        self.align()?;
        let s = Sec { off: self.pos, len: b.len() as u64 };
        self.f.write_all(b)?;
        self.pos += b.len() as u64;
        Ok(s)
    }
    pub fn u64s(&mut self, v: &[u64]) -> Result<Sec> {
        self.bytes(as_bytes(v))
    }
    pub fn u32s(&mut self, v: &[u32]) -> Result<Sec> {
        self.bytes(as_bytes(v))
    }
    pub fn f32s(&mut self, v: &[f32]) -> Result<Sec> {
        self.bytes(as_bytes(v))
    }
    /// Writes the meta JSON and the footer, then syncs the file to disk.
    pub fn finish(mut self, meta: &J) -> Result<()> {
        let m = serde_json::to_vec(meta).map_err(|e| Error::Corrupt(e.to_string()))?;
        let sec = self.bytes(&m)?;
        self.align()?;
        self.f.write_all(&sec.off.to_le_bytes())?;
        self.f.write_all(&sec.len.to_le_bytes())?;
        self.f.write_all(&crc32fast::hash(&m).to_le_bytes())?;
        self.f.write_all(&[0u8; 4])?;
        self.f.write_all(END)?;
        self.f.flush()?;
        self.f.get_mut().sync_all()?;
        let _ = self.f.get_mut().stream_position();
        Ok(())
    }
}

pub fn as_bytes<T: Copy>(v: &[T]) -> &[u8] {
    // Only used with u32, u64, i64, f32, f64: plain-old-data with no padding.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ColKind {
    Int,
    Float,
    Bool,
    Str,
    Vector(u32),
    Mixed,
}

/// One property column of a node table or of an edge table.
#[derive(Clone, Debug)]
pub struct Col {
    pub prop: u16,
    pub kind: ColKind,
    /// Validity bitmap (bit set = has a value). `None` = every row has a value.
    pub nulls: Option<Sec>,
    pub data: Sec,
    /// Row → byte offset into `data`, for strings and mixed values.
    pub offs: Option<Sec>,
}

/// Picks the tightest encoding for a column and writes it. Returns `None` when all values are null.
pub fn write_column(w: &mut SegWriter, prop: u16, vals: &[Value]) -> Result<Option<Col>> {
    let n = vals.len();
    let mut kind: Option<ColKind> = None;
    let mut any_null = false;
    let mut mixed = false;
    for v in vals {
        let k = match v {
            Value::Null => {
                any_null = true;
                continue;
            }
            Value::Int(_) => ColKind::Int,
            Value::Float(_) => ColKind::Float,
            Value::Bool(_) => ColKind::Bool,
            Value::Str(_) => ColKind::Str,
            Value::Vector(x) => ColKind::Vector(x.len() as u32),
            _ => ColKind::Mixed,
        };
        match kind {
            None => kind = Some(k),
            Some(p) if p != k => mixed = true,
            _ => {}
        }
    }
    let Some(mut kind) = kind else { return Ok(None) };
    if mixed {
        kind = ColKind::Mixed;
    }
    let nulls = if any_null {
        let mut bm = vec![0u64; n.div_ceil(64)];
        for (i, v) in vals.iter().enumerate() {
            if !v.is_null() {
                bm[i / 64] |= 1 << (i % 64);
            }
        }
        Some(w.u64s(&bm)?)
    } else {
        None
    };
    let mut offs = None;
    let data = match kind {
        ColKind::Int => {
            let d: Vec<i64> = vals.iter().map(|v| if let Value::Int(i) = v { *i } else { 0 }).collect();
            w.bytes(as_bytes(&d))?
        }
        ColKind::Float => {
            let d: Vec<f64> = vals.iter().map(|v| if let Value::Float(f) = v { *f } else { 0.0 }).collect();
            w.bytes(as_bytes(&d))?
        }
        ColKind::Bool => {
            let d: Vec<u8> = vals.iter().map(|v| matches!(v, Value::Bool(true)) as u8).collect();
            w.bytes(&d)?
        }
        ColKind::Vector(dim) => {
            let mut d: Vec<f32> = Vec::with_capacity(n * dim as usize);
            for v in vals {
                match v {
                    Value::Vector(x) => d.extend_from_slice(x),
                    _ => d.extend(std::iter::repeat(0.0).take(dim as usize)),
                }
            }
            w.f32s(&d)?
        }
        ColKind::Str | ColKind::Mixed => {
            let mut o: Vec<u64> = Vec::with_capacity(n + 1);
            let mut d: Vec<u8> = Vec::new();
            for v in vals {
                o.push(d.len() as u64);
                match (kind, v) {
                    (_, Value::Null) => {}
                    (ColKind::Str, Value::Str(s)) => d.extend_from_slice(s.as_bytes()),
                    (_, v) => codec::put_value(&mut d, v),
                }
            }
            o.push(d.len() as u64);
            offs = Some(w.u64s(&o)?);
            w.bytes(&d)?
        }
    };
    Ok(Some(Col { prop, kind, nulls, data, offs }))
}

impl Col {
    pub fn json(&self) -> J {
        let (k, dim) = match self.kind {
            ColKind::Int => ("int", 0),
            ColKind::Float => ("float", 0),
            ColKind::Bool => ("bool", 0),
            ColKind::Str => ("str", 0),
            ColKind::Vector(d) => ("vec", d),
            ColKind::Mixed => ("mixed", 0),
        };
        json!({"prop": self.prop, "kind": k, "dim": dim,
               "nulls": self.nulls.map(|s| s.json()), "data": self.data.json(), "offs": self.offs.map(|s| s.json())})
    }
    pub fn parse(j: &J) -> Result<Col> {
        let bad = || Error::Corrupt("bad column meta".into());
        let kind = match j["kind"].as_str().ok_or_else(bad)? {
            "int" => ColKind::Int,
            "float" => ColKind::Float,
            "bool" => ColKind::Bool,
            "str" => ColKind::Str,
            "vec" => ColKind::Vector(j["dim"].as_u64().ok_or_else(bad)? as u32),
            "mixed" => ColKind::Mixed,
            _ => return Err(bad()),
        };
        Ok(Col {
            prop: j["prop"].as_u64().ok_or_else(bad)? as u16,
            kind,
            nulls: Sec::parse(&j["nulls"]),
            data: Sec::parse(&j["data"]).ok_or_else(bad)?,
            offs: Sec::parse(&j["offs"]),
        })
    }
    #[inline]
    pub fn present(&self, seg: &Segment, row: usize) -> bool {
        match self.nulls {
            None => true,
            Some(s) => seg.u64s(s)[row / 64] >> (row % 64) & 1 == 1,
        }
    }
    pub fn get(&self, seg: &Segment, row: usize) -> Value {
        if !self.present(seg, row) {
            return Value::Null;
        }
        match self.kind {
            ColKind::Int => Value::Int(seg.i64s(self.data)[row]),
            ColKind::Float => Value::Float(seg.f64s(self.data)[row]),
            ColKind::Bool => Value::Bool(seg.raw(self.data)[row] != 0),
            ColKind::Vector(d) => {
                let d = d as usize;
                Value::Vector(Arc::from(&seg.f32s(self.data)[row * d..(row + 1) * d]))
            }
            ColKind::Str => Value::str(self.str_at(seg, row)),
            ColKind::Mixed => {
                let o = seg.u64s(self.offs.unwrap());
                let b = &seg.raw(self.data)[o[row] as usize..o[row + 1] as usize];
                Reader::new(b).value().unwrap_or(Value::Null)
            }
        }
    }
    /// The string at `row`, borrowed from the mapped file (only for `Str` columns).
    #[inline]
    pub fn str_at<'a>(&self, seg: &'a Segment, row: usize) -> &'a str {
        let o = seg.u64s(self.offs.unwrap());
        let b = &seg.raw(self.data)[o[row] as usize..o[row + 1] as usize];
        // Written from `&str`, and the meta checksum guards the layout.
        unsafe { std::str::from_utf8_unchecked(b) }
    }
    /// The vector at `row`, borrowed from the mapped file (only for `Vector` columns).
    #[inline]
    pub fn vec_at<'a>(&self, seg: &'a Segment, row: usize) -> Option<&'a [f32]> {
        match self.kind {
            ColKind::Vector(d) if self.present(seg, row) => {
                let d = d as usize;
                Some(&seg.f32s(self.data)[row * d..(row + 1) * d])
            }
            _ => None,
        }
    }
}

/// A node table: the rows of one label.
#[derive(Clone, Debug, Default)]
pub struct NodeTable {
    pub count: u64,
    /// Tombstone bitmap (bit set = deleted).
    pub deleted: Option<Sec>,
    pub n_deleted: u64,
    pub cols: Vec<Col>,
}

/// CSR adjacency of one (edge type, direction, node label).
#[derive(Clone, Copy, Debug)]
pub struct Adj {
    /// `count + 1` offsets into `nbr`.
    pub offs: Sec,
    /// Neighbour node ids, sorted inside each list.
    pub nbr: Sec,
    /// For incoming lists of types that carry properties: position of the edge in the
    /// source label's outgoing list, which is where its properties are stored.
    pub fpos: Option<Sec>,
    /// The label of every neighbour in these lists when they all share one, else `u16::MAX`.
    pub single: u16,
}

#[derive(Clone, Debug, Default)]
pub struct EdgeTable {
    pub count: u64,
    pub cols: Vec<Col>,
}

pub struct Segment {
    map: Option<Mmap>,
    pub meta: J,
    pub seq: u64,
    pub tables: Vec<NodeTable>,
    /// [type][dir][label]
    pub adj: Vec<[Vec<Option<Adj>>; 2]>,
    /// [type][source label]
    pub eprops: Vec<Vec<Option<EdgeTable>>>,
    pub file_len: u64,
}

impl Segment {
    pub fn empty() -> Segment {
        Segment { map: None, meta: json!({}), seq: 0, tables: vec![], adj: vec![], eprops: vec![], file_len: 0 }
    }

    pub fn open(path: &Path) -> Result<Segment> {
        let f = File::open(path)?;
        let len = f.metadata()?.len();
        if len < 48 {
            return Err(Error::Corrupt("segment too short".into()));
        }
        let map = unsafe { Mmap::map(&f)? };
        let b = &map[..];
        let foot = &b[b.len() - 32..];
        if &b[..8] != MAGIC || &foot[24..32] != END {
            return Err(Error::Corrupt("not a awanadb segment".into()));
        }
        let off = u64::from_le_bytes(foot[0..8].try_into().unwrap()) as usize;
        let mlen = u64::from_le_bytes(foot[8..16].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(foot[16..20].try_into().unwrap());
        if off + mlen > b.len() || crc32fast::hash(&b[off..off + mlen]) != crc {
            return Err(Error::Corrupt("segment meta checksum mismatch".into()));
        }
        let meta: J = serde_json::from_slice(&b[off..off + mlen]).map_err(|e| Error::Corrupt(e.to_string()))?;
        let bad = || Error::Corrupt("bad segment meta".into());
        let mut tables = Vec::new();
        for t in meta["tables"].as_array().ok_or_else(bad)? {
            let mut cols = Vec::new();
            for c in t["cols"].as_array().ok_or_else(bad)? {
                cols.push(Col::parse(c)?);
            }
            tables.push(NodeTable {
                count: t["count"].as_u64().ok_or_else(bad)?,
                deleted: Sec::parse(&t["deleted"]),
                n_deleted: t["n_deleted"].as_u64().unwrap_or(0),
                cols,
            });
        }
        let n_types = meta["n_types"].as_u64().unwrap_or(0) as usize;
        let n_labels = tables.len();
        let mut adj: Vec<[Vec<Option<Adj>>; 2]> = (0..n_types).map(|_| [vec![None; n_labels], vec![None; n_labels]]).collect();
        for a in meta["adj"].as_array().ok_or_else(bad)? {
            let (t, d, l) = (a["type"].as_u64().ok_or_else(bad)? as usize, a["dir"].as_u64().ok_or_else(bad)? as usize, a["label"].as_u64().ok_or_else(bad)? as usize);
            if t >= n_types || d > 1 || l >= n_labels {
                return Err(bad());
            }
            adj[t][d][l] = Some(Adj {
                offs: Sec::parse(&a["offs"]).ok_or_else(bad)?,
                nbr: Sec::parse(&a["nbr"]).ok_or_else(bad)?,
                fpos: Sec::parse(&a["fpos"]),
                single: a["single"].as_u64().unwrap_or(u16::MAX as u64) as u16,
            });
        }
        let mut eprops: Vec<Vec<Option<EdgeTable>>> = (0..n_types).map(|_| vec![None; n_labels]).collect();
        for e in meta["eprops"].as_array().ok_or_else(bad)? {
            let (t, l) = (e["type"].as_u64().ok_or_else(bad)? as usize, e["label"].as_u64().ok_or_else(bad)? as usize);
            let mut cols = Vec::new();
            for c in e["cols"].as_array().ok_or_else(bad)? {
                cols.push(Col::parse(c)?);
            }
            if t >= n_types || l >= n_labels {
                return Err(bad());
            }
            eprops[t][l] = Some(EdgeTable { count: e["count"].as_u64().unwrap_or(0), cols });
        }
        let seq = meta["seq"].as_u64().unwrap_or(0);
        Ok(Segment { map: Some(map), meta, seq, tables, adj, eprops, file_len: len })
    }

    #[inline]
    pub fn raw(&self, s: Sec) -> &[u8] {
        match &self.map {
            Some(m) => &m[s.off as usize..(s.off + s.len) as usize],
            None => &[],
        }
    }
    #[inline]
    fn cast<T>(&self, s: Sec) -> &[T] {
        let b = self.raw(s);
        debug_assert!(b.as_ptr() as usize % std::mem::align_of::<T>() == 0);
        unsafe { std::slice::from_raw_parts(b.as_ptr() as *const T, b.len() / std::mem::size_of::<T>()) }
    }
    #[inline]
    pub fn u64s(&self, s: Sec) -> &[u64] {
        self.cast(s)
    }
    #[inline]
    pub fn u32s(&self, s: Sec) -> &[u32] {
        self.cast(s)
    }
    #[inline]
    pub fn i64s(&self, s: Sec) -> &[i64] {
        self.cast(s)
    }
    #[inline]
    pub fn f64s(&self, s: Sec) -> &[f64] {
        self.cast(s)
    }
    #[inline]
    pub fn f32s(&self, s: Sec) -> &[f32] {
        self.cast(s)
    }

    #[inline]
    pub fn count(&self, label: u16) -> u64 {
        self.tables.get(label as usize).map(|t| t.count).unwrap_or(0)
    }
    #[inline]
    pub fn is_deleted(&self, label: u16, off: u64) -> bool {
        match self.tables.get(label as usize).and_then(|t| t.deleted) {
            Some(s) => self.u64s(s)[(off / 64) as usize] >> (off % 64) & 1 == 1,
            None => false,
        }
    }
    #[inline]
    pub fn col(&self, label: u16, prop: u16) -> Option<&Col> {
        self.tables.get(label as usize)?.cols.iter().find(|c| c.prop == prop)
    }
    /// The neighbour list of a base node for one edge type and direction (0 = out, 1 = in),
    /// plus the position of its first edge.
    #[inline]
    pub fn neighbors(&self, ty: u16, dir: usize, label: u16, off: u64) -> (&[u64], u64, Option<&Adj>) {
        let Some(a) = self.adj.get(ty as usize).and_then(|t| t[dir].get(label as usize)).and_then(|a| a.as_ref()) else {
            return (&[], 0, None);
        };
        let o = self.u64s(a.offs);
        if off as usize + 1 >= o.len() {
            return (&[], 0, Some(a));
        }
        let (s, e) = (o[off as usize], o[off as usize + 1]);
        (&self.u64s(a.nbr)[s as usize..e as usize], s, Some(a))
    }
    pub fn edge_prop(&self, ty: u16, src_label: u16, pos: u64, prop: u16) -> Value {
        match self.eprops.get(ty as usize).and_then(|t| t.get(src_label as usize)).and_then(|e| e.as_ref()) {
            Some(t) => t.cols.iter().find(|c| c.prop == prop).map(|c| c.get(self, pos as usize)).unwrap_or(Value::Null),
            None => Value::Null,
        }
    }
    pub fn edge_props(&self, ty: u16, src_label: u16, pos: u64) -> Vec<(u16, Value)> {
        match self.eprops.get(ty as usize).and_then(|t| t.get(src_label as usize)).and_then(|e| e.as_ref()) {
            Some(t) => t.cols.iter().map(|c| (c.prop, c.get(self, pos as usize))).filter(|(_, v)| !v.is_null()).collect(),
            None => vec![],
        }
    }
    pub fn has_eprops(&self, ty: u16, src_label: u16) -> bool {
        self.eprops.get(ty as usize).and_then(|t| t.get(src_label as usize)).map(|e| e.is_some()).unwrap_or(false)
    }
}
