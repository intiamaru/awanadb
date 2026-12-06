//! One tenant's graph: an immutable mapped base segment, an in-memory delta of what changed
//! since the last checkpoint, and a write-ahead log that makes the delta durable.
use crate::catalog::{Catalog, IndexDef, IndexKind};
use crate::error::{Error, Result};
use crate::index::Indexes;
use crate::store::segment::{write_column, Sec, SegWriter, Segment};
use crate::store::wal::{Op, Props, Wal};
use crate::value::{EdgeProps, EdgeVal, NodeId, Value};
use ahash::{AHashMap, AHashSet};
use serde_json::{json, Value as J};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    Out,
    In,
    Both,
}

#[derive(Clone, Debug)]
pub struct DEdge {
    pub ty: u16,
    pub other: NodeId,
    pub props: Option<Arc<Props>>,
}

#[derive(Default)]
pub struct Delta {
    /// Rows created since the checkpoint, per label, placed after the base rows. `None` = deleted.
    pub new_nodes: Vec<Vec<Option<Props>>>,
    /// Changed properties of base nodes (`Null` = removed).
    pub overrides: AHashMap<NodeId, Props>,
    pub del_nodes: AHashSet<NodeId>,
    pub out: AHashMap<NodeId, Vec<DEdge>>,
    pub inn: AHashMap<NodeId, Vec<DEdge>>,
    /// Base edges removed: every parallel (src, type, dst) edge of the base is hidden.
    pub del_edges: AHashSet<(NodeId, u16, NodeId)>,
    /// Lookup-index entries for rows touched since the checkpoint. May hold stale entries;
    /// readers verify the current value.
    pub lookup: AHashMap<(u16, u16), AHashMap<u64, Vec<NodeId>>>,
    pub ops: u64,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// fsync the log on every commit.
    pub sync: bool,
    /// Checkpoint automatically once the log is larger than this.
    pub checkpoint_bytes: u64,
    /// Quotas; 0 = unlimited.
    pub max_nodes: u64,
    pub max_edges: u64,
    pub max_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options { sync: true, checkpoint_bytes: 64 << 20, max_nodes: 0, max_edges: 0, max_bytes: 0 }
    }
}

pub struct Graph {
    dir: PathBuf,
    pub cat: Catalog,
    pub seg: Arc<Segment>,
    pub delta: Delta,
    wal: Wal,
    seq: u64,
    pending: Vec<Op>,
    pub opts: Options,
    pub live_nodes: u64,
    pub live_edges: u64,
    pub label_live: Vec<u64>,
    pub type_edges: Vec<u64>,
    pub ix: Indexes,
    wal_off: bool,
}

fn find<'a>(p: &'a Props, k: u16) -> Option<&'a Value> {
    p.iter().find(|(x, _)| *x == k).map(|(_, v)| v)
}

fn merge(into: &mut Props, from: &Props) {
    for (k, v) in from {
        match into.iter_mut().find(|(x, _)| x == k) {
            Some(e) => e.1 = v.clone(),
            None => into.push((*k, v.clone())),
        }
    }
}

impl Graph {
    pub fn open(dir: impl AsRef<Path>, opts: Options) -> Result<Graph> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let seg_path = dir.join("graph.seg");
        let seg = if seg_path.exists() { Segment::open(&seg_path)? } else { Segment::empty() };
        let (wal, txs) = Wal::open(&dir.join("graph.wal"), seg.seq)?;
        let mut g = Graph {
            dir: dir.to_path_buf(),
            cat: Catalog::default(),
            seq: seg.seq,
            seg: Arc::new(seg),
            delta: Delta::default(),
            wal,
            pending: vec![],
            opts,
            live_nodes: 0,
            live_edges: 0,
            label_live: vec![],
            type_edges: vec![],
            ix: Indexes::default(),
            wal_off: false,
        };
        g.load_base()?;
        for (seq, ops) in txs {
            for op in &ops {
                g.apply(op)?;
            }
            g.seq = seq;
        }
        Ok(g)
    }

    /// Resets the in-memory state to what the base segment holds.
    fn load_base(&mut self) -> Result<()> {
        let m = &self.seg.meta;
        self.cat = if m["catalog"].is_object() { Catalog::from_json(&m["catalog"])? } else { Catalog::default() };
        self.delta = Delta::default();
        self.live_nodes = m["live_nodes"].as_u64().unwrap_or(0);
        self.live_edges = m["live_edges"].as_u64().unwrap_or(0);
        let nums = |k: &str| -> Vec<u64> { m[k].as_array().map(|a| a.iter().map(|x| x.as_u64().unwrap_or(0)).collect()).unwrap_or_default() };
        self.label_live = nums("label_live");
        self.type_edges = nums("type_edges");
        self.ix = Indexes::load(&self.seg)?;
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn seq(&self) -> u64 {
        self.seq
    }
    pub fn wal_bytes(&self) -> u64 {
        self.wal.bytes
    }
    pub fn disk_bytes(&self) -> u64 {
        self.seg.file_len + self.wal.bytes
    }

    // ───────────────────────────── reads ─────────────────────────────

    /// Number of row slots of a label (live or deleted).
    #[inline]
    pub fn slots(&self, label: u16) -> u64 {
        self.seg.count(label) + self.delta.new_nodes.get(label as usize).map(|v| v.len() as u64).unwrap_or(0)
    }

    #[inline]
    pub fn alive(&self, id: NodeId) -> bool {
        let (l, o) = (id.label(), id.offset());
        let base = self.seg.count(l);
        if o < base {
            !self.seg.is_deleted(l, o) && (self.delta.del_nodes.is_empty() || !self.delta.del_nodes.contains(&id))
        } else {
            self.delta.new_nodes.get(l as usize).and_then(|v| v.get((o - base) as usize)).map(|r| r.is_some()).unwrap_or(false)
        }
    }

    pub fn prop(&self, id: NodeId, p: u16) -> Value {
        let (l, o) = (id.label(), id.offset());
        let base = self.seg.count(l);
        if o < base {
            if !self.delta.overrides.is_empty() {
                if let Some(v) = self.delta.overrides.get(&id).and_then(|ps| find(ps, p)) {
                    return v.clone();
                }
            }
            match self.seg.col(l, p) {
                Some(c) => c.get(&self.seg, o as usize),
                None => Value::Null,
            }
        } else {
            match self.delta.new_nodes.get(l as usize).and_then(|v| v.get((o - base) as usize)) {
                Some(Some(ps)) => find(ps, p).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            }
        }
    }

    pub fn props(&self, id: NodeId) -> Props {
        let (l, o) = (id.label(), id.offset());
        let base = self.seg.count(l);
        if o < base {
            let mut out: Props = Vec::new();
            if let Some(t) = self.seg.tables.get(l as usize) {
                for c in &t.cols {
                    let v = c.get(&self.seg, o as usize);
                    if !v.is_null() {
                        out.push((c.prop, v));
                    }
                }
            }
            if let Some(ov) = self.delta.overrides.get(&id) {
                merge(&mut out, ov);
                out.retain(|(_, v)| !v.is_null());
            }
            out
        } else {
            match self.delta.new_nodes.get(l as usize).and_then(|v| v.get((o - base) as usize)) {
                Some(Some(ps)) => ps.clone(),
                _ => vec![],
            }
        }
    }

    /// Calls `f` for every live node of a label until it returns false.
    pub fn scan(&self, label: u16, f: &mut dyn FnMut(NodeId) -> bool) -> bool {
        self.scan_range(label, 0, u64::MAX, f)
    }

    /// Like `scan`, restricted to row offsets in `[lo, hi)`; lets a scan be split across threads.
    pub fn scan_range(&self, label: u16, lo: u64, hi: u64, f: &mut dyn FnMut(NodeId) -> bool) -> bool {
        let base = self.seg.count(label);
        let no_del = self.delta.del_nodes.is_empty() && self.seg.tables.get(label as usize).map(|t| t.deleted.is_none()).unwrap_or(true);
        for o in lo..base.min(hi) {
            let id = NodeId::new(label, o);
            if (no_del || self.alive(id)) && !f(id) {
                return false;
            }
        }
        if let Some(rows) = self.delta.new_nodes.get(label as usize) {
            for (i, r) in rows.iter().enumerate() {
                let o = base + i as u64;
                if o >= lo && o < hi && r.is_some() && !f(NodeId::new(label, o)) {
                    return false;
                }
            }
        }
        true
    }

    /// The one label every `ty` neighbour of `label` nodes has in direction `dir`, when that is
    /// known for certain (declared endpoints, or the checkpointed adjacency with no newer edges).
    pub fn nbr_single_label(&self, ty: u16, dir: Dir, label: u16) -> Option<u16> {
        if let Some(s) = self.cat.edge_schema.get(&ty) {
            if !s.endpoints.is_empty() {
                let mut it = s.endpoints.iter().filter(|(a, b)| if dir == Dir::Out { *a == label } else { *b == label }).map(|(a, b)| if dir == Dir::Out { *b } else { *a });
                let first = it.next()?;
                return if it.all(|x| x == first) { Some(first) } else { None };
            }
        }
        if !self.delta.out.is_empty() || dir == Dir::Both {
            return None;
        }
        let a = self.seg.adj.get(ty as usize)?[(dir == Dir::In) as usize].get(label as usize)?.as_ref()?;
        if a.single == u16::MAX { None } else { Some(a.single) }
    }

    /// Calls `f(type, neighbour, edge properties)` for the edges of a node until it returns false.
    pub fn edges(&self, id: NodeId, dir: Dir, ty: Option<u16>, f: &mut dyn FnMut(u16, NodeId, EdgeProps) -> bool) -> bool {
        if dir == Dir::Both {
            return self.edges(id, Dir::Out, ty, f) && self.edges(id, Dir::In, ty, f);
        }
        let d = (dir == Dir::In) as usize;
        let (l, o) = (id.label(), id.offset());
        if o < self.seg.count(l) {
            let (t0, t1) = match ty {
                Some(t) => (t as usize, t as usize + 1),
                None => (0, self.seg.adj.len()),
            };
            let check_del = !self.delta.del_edges.is_empty();
            for t in t0..t1.min(self.seg.adj.len()) {
                let t = t as u16;
                let (nb, start, adj) = self.seg.neighbors(t, d, l, o);
                if nb.is_empty() {
                    continue;
                }
                let fpos = adj.and_then(|a| a.fpos).map(|s| self.seg.u64s(s));
                for (i, &n) in nb.iter().enumerate() {
                    let other = NodeId(n);
                    if check_del {
                        let key = if d == 0 { (id, t, other) } else { (other, t, id) };
                        if self.delta.del_edges.contains(&key) {
                            continue;
                        }
                    }
                    let props = if d == 0 {
                        if self.seg.has_eprops(t, l) {
                            EdgeProps::Base(l, start + i as u64)
                        } else {
                            EdgeProps::None
                        }
                    } else {
                        match fpos {
                            Some(fp) if self.seg.has_eprops(t, other.label()) => EdgeProps::Base(other.label(), fp[(start as usize) + i]),
                            _ => EdgeProps::None,
                        }
                    };
                    if !f(t, other, props) {
                        return false;
                    }
                }
            }
        }
        let m = if d == 0 { &self.delta.out } else { &self.delta.inn };
        if !m.is_empty() {
            if let Some(es) = m.get(&id) {
                for e in es {
                    if ty.map(|t| t == e.ty).unwrap_or(true) {
                        let p = match &e.props {
                            Some(a) => EdgeProps::Delta(a.clone()),
                            None => EdgeProps::None,
                        };
                        if !f(e.ty, e.other, p) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Number of edges of a node, without touching the edges when nothing was deleted.
    pub fn degree(&self, id: NodeId, dir: Dir, ty: Option<u16>) -> u64 {
        if dir == Dir::Both {
            return self.degree(id, Dir::Out, ty) + self.degree(id, Dir::In, ty);
        }
        if !self.delta.del_edges.is_empty() {
            let mut n = 0;
            self.edges(id, dir, ty, &mut |_, _, _| {
                n += 1;
                true
            });
            return n;
        }
        let d = (dir == Dir::In) as usize;
        let (l, o) = (id.label(), id.offset());
        let mut n = 0u64;
        if o < self.seg.count(l) {
            let (t0, t1) = match ty {
                Some(t) => (t as usize, t as usize + 1),
                None => (0, self.seg.adj.len()),
            };
            for t in t0..t1.min(self.seg.adj.len()) {
                n += self.seg.neighbors(t as u16, d, l, o).0.len() as u64;
            }
        }
        let m = if d == 0 { &self.delta.out } else { &self.delta.inn };
        if let Some(es) = m.get(&id) {
            n += es.iter().filter(|e| ty.map(|t| t == e.ty).unwrap_or(true)).count() as u64;
        }
        n
    }

    /// Whether a node has an edge to itself.
    pub fn has_self_loop(&self, id: NodeId) -> bool {
        let mut found = false;
        if id.offset() < self.seg.count(id.label()) {
            for t in 0..self.seg.adj.len() {
                if self.seg.neighbors(t as u16, 0, id.label(), id.offset()).0.binary_search(&id.0).is_ok() {
                    found = true;
                }
            }
        }
        found || self.delta.out.get(&id).map(|es| es.iter().any(|e| e.other == id)).unwrap_or(false)
    }

    pub fn edge_prop(&self, e: &EdgeVal, p: u16) -> Value {
        match &e.props {
            EdgeProps::None => Value::Null,
            EdgeProps::Base(sl, pos) => self.seg.edge_prop(e.ty, *sl, *pos, p),
            EdgeProps::Delta(a) => find(a, p).cloned().unwrap_or(Value::Null),
        }
    }
    pub fn edge_props(&self, ty: u16, p: &EdgeProps) -> Props {
        match p {
            EdgeProps::None => vec![],
            EdgeProps::Base(sl, pos) => self.seg.edge_props(ty, *sl, *pos),
            EdgeProps::Delta(a) => a.as_ref().clone(),
        }
    }

    /// Nodes of `label` whose `prop` equals `v`. Uses the lookup index when one exists.
    pub fn lookup(&self, label: u16, prop: u16, v: &Value, f: &mut dyn FnMut(NodeId) -> bool) -> bool {
        if v.is_null() {
            return true;
        }
        if !self.cat.has_lookup(label, prop) {
            return self.scan(label, &mut |id| if self.prop(id, prop).eq3(v) == Some(true) { f(id) } else { true });
        }
        let h = v.hash64();
        let mut seen: Vec<NodeId> = Vec::new();
        if let Some(sec) = self.ix.hash.get(&(label, prop)) {
            let pairs = self.seg.u64s(*sec);
            let n = pairs.len() / 2;
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if pairs[mid * 2] < h {
                    lo = mid + 1
                } else {
                    hi = mid
                }
            }
            while lo < n && pairs[lo * 2] == h {
                let id = NodeId::new(label, pairs[lo * 2 + 1]);
                if self.alive(id) && self.prop(id, prop).eq3(v) == Some(true) {
                    seen.push(id);
                    if !f(id) {
                        return false;
                    }
                }
                lo += 1;
            }
        }
        if let Some(ids) = self.delta.lookup.get(&(label, prop)).and_then(|m| m.get(&h)) {
            for &id in ids {
                if !seen.contains(&id) && self.alive(id) && self.prop(id, prop).eq3(v) == Some(true) {
                    seen.push(id);
                    if !f(id) {
                        return false;
                    }
                }
            }
        }
        true
    }

    // ───────────────────────────── writes ─────────────────────────────

    pub fn intern_label(&mut self, name: &str) -> Result<u16> {
        if let Some(i) = self.cat.label(name) {
            return Ok(i);
        }
        self.log(Op::Label(name.to_string()))?;
        Ok(self.cat.label(name).unwrap())
    }
    pub fn intern_type(&mut self, name: &str) -> Result<u16> {
        if let Some(i) = self.cat.etype(name) {
            return Ok(i);
        }
        self.log(Op::Type(name.to_string()))?;
        Ok(self.cat.etype(name).unwrap())
    }
    pub fn intern_prop(&mut self, name: &str) -> Result<u16> {
        if let Some(i) = self.cat.prop(name) {
            return Ok(i);
        }
        self.log(Op::Prop(name.to_string()))?;
        Ok(self.cat.prop(name).unwrap())
    }

    fn log(&mut self, op: Op) -> Result<()> {
        self.apply(&op)?;
        if !self.wal_off {
            self.pending.push(op);
        }
        Ok(())
    }

    fn check_unique(&self, label: u16, props: &Props, me: Option<NodeId>) -> Result<()> {
        for (p, v) in props {
            if v.is_null() || self.cat.index(label, *p, &[IndexKind::Unique]).is_none() {
                continue;
            }
            let mut clash = false;
            self.lookup(label, *p, v, &mut |id| {
                if Some(id) != me {
                    clash = true;
                }
                !clash
            });
            if clash {
                return Err(Error::Schema(format!(
                    "{}.{} must be unique: a node with this value already exists",
                    self.cat.labels[label as usize], self.cat.props[*p as usize]
                )));
            }
        }
        Ok(())
    }

    fn normalize(&self, label_or_type: u16, node: bool, props: &mut Props) {
        // Lists of numbers become vectors where the schema or a vector index says so.
        for (p, v) in props.iter_mut() {
            if !matches!(v, Value::List(_)) {
                continue;
            }
            let declared = if node { self.cat.node_schema.get(&label_or_type) } else { self.cat.edge_schema.get(&label_or_type) }
                .and_then(|s| s.props.iter().find(|d| d.0 == *p))
                .map(|d| matches!(d.1, crate::catalog::PType::Vector(_)))
                .unwrap_or(false);
            let indexed = node && self.cat.index(label_or_type, *p, &[IndexKind::Vector]).is_some();
            if declared || indexed {
                if let Some(x) = crate::value::to_vector(v) {
                    *v = Value::Vector(x);
                }
            }
        }
    }

    pub fn create_node(&mut self, label: u16, mut props: Props) -> Result<NodeId> {
        if self.opts.max_nodes > 0 && self.live_nodes >= self.opts.max_nodes {
            return Err(Error::Quota(format!("node limit of {} reached", self.opts.max_nodes)));
        }
        props.retain(|(_, v)| !v.is_null());
        self.normalize(label, true, &mut props);
        self.cat.check(true, label, &props, true)?;
        self.check_unique(label, &props, None)?;
        let id = NodeId::new(label, self.slots(label));
        self.log(Op::CreateNode { id, props })?;
        Ok(id)
    }

    /// Creates a node without the uniqueness check; for bulk loads whose keys are known to be distinct.
    pub fn create_node_unchecked(&mut self, label: u16, mut props: Props) -> Result<NodeId> {
        if self.opts.max_nodes > 0 && self.live_nodes >= self.opts.max_nodes {
            return Err(Error::Quota(format!("node limit of {} reached", self.opts.max_nodes)));
        }
        props.retain(|(_, v)| !v.is_null());
        self.normalize(label, true, &mut props);
        self.cat.check(true, label, &props, true)?;
        let id = NodeId::new(label, self.slots(label));
        self.log(Op::CreateNode { id, props })?;
        Ok(id)
    }

    pub fn set_props(&mut self, id: NodeId, mut props: Props) -> Result<()> {
        if !self.alive(id) {
            return Err(Error::Query("cannot set properties of a deleted node".into()));
        }
        self.normalize(id.label(), true, &mut props);
        self.cat.check(true, id.label(), &props, false)?;
        self.check_unique(id.label(), &props, Some(id))?;
        self.log(Op::SetProps { id, props })
    }

    pub fn delete_node(&mut self, id: NodeId, detach: bool) -> Result<()> {
        if !self.alive(id) {
            return Ok(());
        }
        let mut es: Vec<(NodeId, u16, NodeId)> = Vec::new();
        self.edges(id, Dir::Out, None, &mut |t, o, _| {
            es.push((id, t, o));
            true
        });
        self.edges(id, Dir::In, None, &mut |t, o, _| {
            es.push((o, t, id));
            true
        });
        if !es.is_empty() && !detach {
            return Err(Error::Query("cannot delete a node that still has edges; use DETACH DELETE".into()));
        }
        es.sort();
        es.dedup();
        for (s, t, d) in es {
            self.log(Op::DeleteEdge { src: s, ty: t, dst: d })?;
        }
        self.log(Op::DeleteNode { id })
    }

    pub fn add_edge(&mut self, src: NodeId, ty: u16, dst: NodeId, mut props: Props) -> Result<()> {
        if self.opts.max_edges > 0 && self.live_edges >= self.opts.max_edges {
            return Err(Error::Quota(format!("edge limit of {} reached", self.opts.max_edges)));
        }
        if !self.alive(src) || !self.alive(dst) {
            return Err(Error::Query("cannot create an edge to or from a missing node".into()));
        }
        props.retain(|(_, v)| !v.is_null());
        self.normalize(ty, false, &mut props);
        self.cat.check(false, ty, &props, true)?;
        if let Some(s) = self.cat.edge_schema.get(&ty) {
            if !s.endpoints.is_empty() && !s.endpoints.contains(&(src.label(), dst.label())) {
                return Err(Error::Schema(format!(
                    "{} cannot connect {} to {}",
                    self.cat.types[ty as usize],
                    self.cat.labels[src.label() as usize],
                    self.cat.labels[dst.label() as usize]
                )));
            }
        }
        self.log(Op::AddEdge { src, ty, dst, props })
    }

    /// Removes every `ty` edge from `src` to `dst`.
    pub fn delete_edge(&mut self, src: NodeId, ty: u16, dst: NodeId) -> Result<()> {
        self.log(Op::DeleteEdge { src, ty, dst })
    }

    pub fn set_schema(&mut self, node: bool, schema: &J) -> Result<()> {
        // Validate on a copy first so a bad schema leaves no trace.
        self.cat.clone().apply_schema(node, schema)?;
        self.log(Op::Schema { node, json: schema.to_string() })
    }

    pub fn create_index(&mut self, kind: IndexKind, label: u16, prop: u16) -> Result<()> {
        if self.cat.indexes.iter().any(|d| d.label == label && d.prop == prop && d.kind == kind) {
            return Ok(());
        }
        if kind == IndexKind::Unique {
            let mut seen: AHashSet<crate::value::Key> = AHashSet::new();
            let mut dup = false;
            self.scan(label, &mut |id| {
                let v = self.prop(id, prop);
                if !v.is_null() && !seen.insert(crate::value::Key(vec![v])) {
                    dup = true;
                }
                !dup
            });
            if dup {
                return Err(Error::Schema("cannot create a unique index: duplicate values exist".into()));
            }
        }
        self.log(Op::Index { kind: kind as u8, label, prop, drop: false })
    }
    pub fn drop_index(&mut self, kind: IndexKind, label: u16, prop: u16) -> Result<()> {
        self.log(Op::Index { kind: kind as u8, label, prop, drop: true })
    }

    fn index_row(&mut self, id: NodeId, props: &Props) {
        for (p, v) in props {
            if !v.is_null() && self.cat.has_lookup(id.label(), *p) {
                self.delta.lookup.entry((id.label(), *p)).or_default().entry(v.hash64()).or_default().push(id);
            }
        }
    }

    /// Applies one operation to the in-memory state. Shared by live writes and log replay.
    fn apply(&mut self, op: &Op) -> Result<()> {
        self.delta.ops += 1;
        match op {
            Op::Label(s) => {
                self.cat.add_label(s);
            }
            Op::Type(s) => {
                self.cat.add_type(s);
            }
            Op::Prop(s) => {
                self.cat.add_prop(s);
            }
            Op::Schema { node, json } => {
                let j: J = serde_json::from_str(json).map_err(|e| Error::Schema(e.to_string()))?;
                self.cat.apply_schema(*node, &j)?;
            }
            Op::Index { kind, label, prop, drop } => {
                let kind = match kind {
                    0 => IndexKind::Hash,
                    1 => IndexKind::Unique,
                    2 => IndexKind::Vector,
                    _ => IndexKind::Text,
                };
                let def = IndexDef { kind, label: *label, prop: *prop };
                self.cat.indexes.retain(|d| *d != def);
                if !*drop {
                    self.cat.indexes.push(def);
                    if matches!(kind, IndexKind::Hash | IndexKind::Unique) && !self.ix.hash.contains_key(&(*label, *prop)) {
                        // No base index yet: cover every existing row from the delta index.
                        let mut rows: Vec<(u64, NodeId)> = Vec::new();
                        self.scan(*label, &mut |id| {
                            let v = self.prop(id, *prop);
                            if !v.is_null() {
                                rows.push((v.hash64(), id));
                            }
                            true
                        });
                        let m = self.delta.lookup.entry((*label, *prop)).or_default();
                        for (h, id) in rows {
                            m.entry(h).or_default().push(id);
                        }
                    }
                }
            }
            Op::CreateNode { id, props } => {
                let l = id.label() as usize;
                if self.delta.new_nodes.len() <= l {
                    self.delta.new_nodes.resize_with(l + 1, Vec::new);
                }
                let base = self.seg.count(id.label());
                let i = (id.offset() - base) as usize;
                let rows = &mut self.delta.new_nodes[l];
                if rows.len() <= i {
                    rows.resize_with(i + 1, || None);
                }
                rows[i] = Some(props.clone());
                self.index_row(*id, props);
                self.live_nodes += 1;
                if self.label_live.len() <= l {
                    self.label_live.resize(l + 1, 0);
                }
                self.label_live[l] += 1;
            }
            Op::SetProps { id, props } => {
                let base = self.seg.count(id.label());
                if id.offset() < base {
                    merge(self.delta.overrides.entry(*id).or_default(), props);
                } else if let Some(Some(row)) = self.delta.new_nodes.get_mut(id.label() as usize).and_then(|v| v.get_mut((id.offset() - base) as usize)) {
                    merge(row, props);
                    row.retain(|(_, v)| !v.is_null());
                }
                self.index_row(*id, props);
            }
            Op::DeleteNode { id } => {
                if self.alive(*id) {
                    let base = self.seg.count(id.label());
                    if id.offset() < base {
                        self.delta.del_nodes.insert(*id);
                        self.delta.overrides.remove(id);
                    } else {
                        self.delta.new_nodes[id.label() as usize][(id.offset() - base) as usize] = None;
                    }
                    self.live_nodes -= 1;
                    self.label_live[id.label() as usize] -= 1;
                }
            }
            Op::AddEdge { src, ty, dst, props } => {
                let p = if props.is_empty() { None } else { Some(Arc::new(props.clone())) };
                self.delta.out.entry(*src).or_default().push(DEdge { ty: *ty, other: *dst, props: p.clone() });
                self.delta.inn.entry(*dst).or_default().push(DEdge { ty: *ty, other: *src, props: p });
                self.live_edges += 1;
                if self.type_edges.len() <= *ty as usize {
                    self.type_edges.resize(*ty as usize + 1, 0);
                }
                self.type_edges[*ty as usize] += 1;
            }
            Op::DeleteEdge { src, ty, dst } => {
                let mut removed = 0u64;
                if let Some(v) = self.delta.out.get_mut(src) {
                    let before = v.len();
                    v.retain(|e| !(e.ty == *ty && e.other == *dst));
                    removed += (before - v.len()) as u64;
                }
                if let Some(v) = self.delta.inn.get_mut(dst) {
                    v.retain(|e| !(e.ty == *ty && e.other == *src));
                }
                if src.offset() < self.seg.count(src.label()) && !self.delta.del_edges.contains(&(*src, *ty, *dst)) {
                    let (nb, _, _) = self.seg.neighbors(*ty, 0, src.label(), src.offset());
                    let lo = nb.partition_point(|x| *x < dst.0);
                    let hi = nb.partition_point(|x| *x <= dst.0);
                    if hi > lo {
                        removed += (hi - lo) as u64;
                        self.delta.del_edges.insert((*src, *ty, *dst));
                    }
                }
                self.live_edges -= removed;
                if let Some(c) = self.type_edges.get_mut(*ty as usize) {
                    *c -= removed.min(*c);
                }
            }
        }
        Ok(())
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Makes the pending operations durable as one atomic transaction.
    pub fn commit(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.opts.max_bytes > 0 && self.disk_bytes() > self.opts.max_bytes {
            self.rollback()?;
            return Err(Error::Quota(format!("storage limit of {} bytes reached", self.opts.max_bytes)));
        }
        self.seq += 1;
        if !self.wal_off {
            let ops = std::mem::take(&mut self.pending);
            self.wal.append(self.seq, &ops, self.opts.sync)?;
        } else {
            self.pending.clear();
        }
        if !self.wal_off && self.opts.checkpoint_bytes > 0 && self.wal.bytes > self.opts.checkpoint_bytes {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Drops the pending operations: the state is rebuilt from the segment and the log.
    pub fn rollback(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.wal_off {
            return Err(Error::Query("a bulk load cannot be rolled back".into()));
        }
        self.pending.clear();
        self.load_base()?;
        self.seq = self.seg.seq;
        let (wal, txs) = Wal::open(&self.dir.join("graph.wal"), self.seg.seq)?;
        self.wal = wal;
        for (seq, ops) in txs {
            for op in &ops {
                self.apply(op)?;
            }
            self.seq = seq;
        }
        Ok(())
    }

    /// Runs a bulk load: nothing is logged, and one checkpoint at the end makes it durable.
    pub fn bulk<T>(&mut self, f: impl FnOnce(&mut Graph) -> Result<T>) -> Result<T> {
        self.commit()?;
        self.wal_off = true;
        let r = f(self);
        self.pending.clear();
        self.wal_off = false;
        self.seq += 1;
        self.checkpoint()?;
        r
    }

    /// Inside `bulk`: folds what was loaded so far into the segment, so the delta (which lives in
    /// memory) stays small during a large load. Node ids stay valid.
    pub fn bulk_flush(&mut self) -> Result<()> {
        if !self.wal_off {
            return Err(Error::Query("bulk_flush is only for bulk loads".into()));
        }
        self.pending.clear();
        self.seq += 1;
        self.checkpoint()
    }

    /// Merges the base segment and the delta into a new segment, swaps it in atomically
    /// and empties the log.
    pub fn checkpoint(&mut self) -> Result<()> {
        if !self.pending.is_empty() {
            return Err(Error::Query("cannot checkpoint inside a transaction".into()));
        }
        let tmp = self.dir.join("graph.seg.tmp");
        let mut w = SegWriter::create(&tmp)?;
        let nl = self.cat.labels.len();
        let nt = self.cat.types.len();

        let mut tables = Vec::new();
        for l in 0..nl as u16 {
            let n = self.slots(l) as usize;
            let mut bm = vec![0u64; n.div_ceil(64)];
            let mut nd = 0u64;
            for o in 0..n {
                if !self.alive(NodeId::new(l, o as u64)) {
                    bm[o / 64] |= 1 << (o % 64);
                    nd += 1;
                }
            }
            let deleted = if nd > 0 { Some(w.u64s(&bm)?) } else { None };
            let mut props: BTreeSet<u16> = self.seg.tables.get(l as usize).map(|t| t.cols.iter().map(|c| c.prop).collect()).unwrap_or_default();
            if let Some(rows) = self.delta.new_nodes.get(l as usize) {
                for r in rows.iter().flatten() {
                    props.extend(r.iter().map(|(k, _)| *k));
                }
            }
            for (id, ps) in &self.delta.overrides {
                if id.label() == l {
                    props.extend(ps.iter().map(|(k, _)| *k));
                }
            }
            let mut cols = Vec::new();
            let mut vals: Vec<Value> = Vec::with_capacity(n);
            for p in props {
                vals.clear();
                for o in 0..n {
                    let id = NodeId::new(l, o as u64);
                    vals.push(if nd > 0 && bm[o / 64] >> (o % 64) & 1 == 1 { Value::Null } else { self.prop(id, p) });
                }
                if let Some(c) = write_column(&mut w, p, &vals)? {
                    cols.push(c.json());
                }
            }
            tables.push(json!({"count": n, "deleted": deleted.map(|s| s.json()), "n_deleted": nd, "cols": cols}));
        }

        let mut type_props = vec![false; nt];
        for (t, has) in type_props.iter_mut().enumerate() {
            *has = (0..nl as u16).any(|l| self.seg.has_eprops(t as u16, l));
        }
        for es in self.delta.out.values() {
            for e in es {
                if e.props.is_some() {
                    type_props[e.ty as usize] = true;
                }
            }
        }

        let mut adj = Vec::new();
        let mut eprops = Vec::new();
        let mut tmp_edges: Vec<(NodeId, EdgeProps)> = Vec::new();
        for t in 0..nt as u16 {
            if self.type_edges.get(t as usize).copied().unwrap_or(0) == 0 {
                continue;
            }
            let with_props = type_props[t as usize];
            let mut back: Vec<(u64, u64, u64)> = Vec::new();
            for l in 0..nl as u16 {
                let n = self.slots(l) as usize;
                let mut offs: Vec<u64> = Vec::with_capacity(n + 1);
                let mut nbr: Vec<u64> = Vec::new();
                let mut rows: Vec<EdgeProps> = Vec::new();
                for o in 0..n {
                    offs.push(nbr.len() as u64);
                    let id = NodeId::new(l, o as u64);
                    tmp_edges.clear();
                    self.edges(id, Dir::Out, Some(t), &mut |_, other, p| {
                        tmp_edges.push((other, p));
                        true
                    });
                    if tmp_edges.len() > 1 {
                        tmp_edges.sort_by_key(|x| x.0);
                    }
                    for (other, p) in tmp_edges.drain(..) {
                        back.push((other.0, id.0, nbr.len() as u64));
                        nbr.push(other.0);
                        if with_props {
                            rows.push(p);
                        }
                    }
                }
                offs.push(nbr.len() as u64);
                if nbr.is_empty() {
                    continue;
                }
                let so = w.u64s(&offs)?;
                let sn = w.u64s(&nbr)?;
                adj.push(json!({"type": t, "dir": 0, "label": l, "offs": so.json(), "nbr": sn.json(), "fpos": J::Null, "single": single_label(&nbr)}));
                if with_props {
                    let mut keys: BTreeSet<u16> = BTreeSet::new();
                    if let Some(Some(et)) = self.seg.eprops.get(t as usize).map(|v| v.get(l as usize).and_then(|e| e.as_ref())) {
                        keys.extend(et.cols.iter().map(|c| c.prop));
                    }
                    for r in &rows {
                        if let EdgeProps::Delta(a) = r {
                            keys.extend(a.iter().map(|(k, _)| *k));
                        }
                    }
                    let mut cols = Vec::new();
                    let mut vals: Vec<Value> = Vec::with_capacity(rows.len());
                    for p in keys {
                        vals.clear();
                        for r in &rows {
                            vals.push(match r {
                                EdgeProps::None => Value::Null,
                                EdgeProps::Base(sl, pos) => self.seg.edge_prop(t, *sl, *pos, p),
                                EdgeProps::Delta(a) => find(a, p).cloned().unwrap_or(Value::Null),
                            });
                        }
                        if let Some(c) = write_column(&mut w, p, &vals)? {
                            cols.push(c.json());
                        }
                    }
                    if !cols.is_empty() {
                        eprops.push(json!({"type": t, "label": l, "count": rows.len(), "cols": cols}));
                    }
                }
            }
            back.sort_unstable();
            let mut i = 0;
            while i < back.len() {
                let l = NodeId(back[i].0).label();
                let mut j = i;
                while j < back.len() && NodeId(back[j].0).label() == l {
                    j += 1;
                }
                let n = self.slots(l) as usize;
                let mut offs = vec![0u64; n + 1];
                for e in &back[i..j] {
                    offs[NodeId(e.0).offset() as usize + 1] += 1;
                }
                for k in 0..n {
                    offs[k + 1] += offs[k];
                }
                let nbr: Vec<u64> = back[i..j].iter().map(|e| e.1).collect();
                let so = w.u64s(&offs)?;
                let sn = w.u64s(&nbr)?;
                let sf = if with_props {
                    let fp: Vec<u64> = back[i..j].iter().map(|e| e.2).collect();
                    Some(w.u64s(&fp)?)
                } else {
                    None
                };
                adj.push(json!({"type": t, "dir": 1, "label": l, "offs": so.json(), "nbr": sn.json(), "fpos": sf.map(|s| s.json()), "single": single_label(&nbr)}));
                i = j;
            }
        }

        let indexes = crate::index::write_indexes(self, &mut w)?;
        let meta = json!({
            "format": 1, "seq": self.seq, "catalog": self.cat.to_json(),
            "live_nodes": self.live_nodes, "live_edges": self.live_edges,
            "label_live": self.label_live, "type_edges": self.type_edges,
            "n_types": nt, "tables": tables, "adj": adj, "eprops": eprops, "indexes": indexes,
        });
        w.finish(&meta)?;
        let seg_path = self.dir.join("graph.seg");
        std::fs::rename(&tmp, &seg_path)?;
        if let Ok(d) = std::fs::File::open(&self.dir) {
            let _ = d.sync_all();
        }
        self.seg = Arc::new(Segment::open(&seg_path)?);
        let seq = self.seq;
        self.load_base()?;
        self.seq = seq;
        self.wal.reset()?;
        Ok(())
    }

    pub fn stats(&self) -> J {
        json!({
            "nodes": self.live_nodes, "edges": self.live_edges,
            "labels": self.cat.labels.iter().enumerate().map(|(i, n)| (n.clone(), json!(self.label_live.get(i).copied().unwrap_or(0)))).collect::<serde_json::Map<_, _>>(),
            "types": self.cat.types.iter().enumerate().map(|(i, n)| (n.clone(), json!(self.type_edges.get(i).copied().unwrap_or(0)))).collect::<serde_json::Map<_, _>>(),
            "segment_bytes": self.seg.file_len, "wal_bytes": self.wal.bytes, "delta_ops": self.delta.ops, "seq": self.seq,
        })
    }
}

/// The label shared by every node id in the list, or `u16::MAX` when they differ.
fn single_label(nbr: &[u64]) -> u16 {
    let Some(first) = nbr.first().map(|n| NodeId(*n).label()) else { return u16::MAX };
    if nbr.iter().all(|n| NodeId(*n).label() == first) {
        first
    } else {
        u16::MAX
    }
}

/// Used by index builders.
pub fn sec_of(j: &J) -> Option<Sec> {
    Sec::parse(j)
}
