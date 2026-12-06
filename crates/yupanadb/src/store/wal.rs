//! Write-ahead log. One record per committed transaction: `len u32 | crc u32 | seq u64 | ops`.
//! A torn or corrupt tail is cut off at open; everything before it is replayed.
use crate::codec::{self, Reader};
use crate::error::{Error, Result};
use crate::value::{NodeId, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"YUPWAL01";
pub type Props = Vec<(u16, Value)>;

#[derive(Clone, Debug)]
pub enum Op {
    Label(String),
    Type(String),
    Prop(String),
    Schema { node: bool, json: String },
    Index { kind: u8, label: u16, prop: u16, drop: bool },
    CreateNode { id: NodeId, props: Props },
    SetProps { id: NodeId, props: Props },
    DeleteNode { id: NodeId },
    AddEdge { src: NodeId, ty: u16, dst: NodeId, props: Props },
    DeleteEdge { src: NodeId, ty: u16, dst: NodeId },
}

fn put_props(b: &mut Vec<u8>, p: &Props) {
    codec::put_u32(b, p.len() as u32);
    for (k, v) in p {
        codec::put_u16(b, *k);
        codec::put_value(b, v);
    }
}
fn get_props(r: &mut Reader) -> Result<Props> {
    let n = r.u32()? as usize;
    let mut p = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let k = r.u16()?;
        p.push((k, r.value()?));
    }
    Ok(p)
}

impl Op {
    pub fn encode(&self, b: &mut Vec<u8>) {
        match self {
            Op::Label(s) => {
                b.push(1);
                codec::put_str(b, s)
            }
            Op::Type(s) => {
                b.push(2);
                codec::put_str(b, s)
            }
            Op::Prop(s) => {
                b.push(3);
                codec::put_str(b, s)
            }
            Op::Schema { node, json } => {
                b.push(4);
                b.push(*node as u8);
                codec::put_str(b, json)
            }
            Op::Index { kind, label, prop, drop } => {
                b.push(5);
                b.push(*kind);
                codec::put_u16(b, *label);
                codec::put_u16(b, *prop);
                b.push(*drop as u8)
            }
            Op::CreateNode { id, props } => {
                b.push(6);
                codec::put_u64(b, id.0);
                put_props(b, props)
            }
            Op::SetProps { id, props } => {
                b.push(7);
                codec::put_u64(b, id.0);
                put_props(b, props)
            }
            Op::DeleteNode { id } => {
                b.push(8);
                codec::put_u64(b, id.0)
            }
            Op::AddEdge { src, ty, dst, props } => {
                b.push(9);
                codec::put_u64(b, src.0);
                codec::put_u16(b, *ty);
                codec::put_u64(b, dst.0);
                put_props(b, props)
            }
            Op::DeleteEdge { src, ty, dst } => {
                b.push(10);
                codec::put_u64(b, src.0);
                codec::put_u16(b, *ty);
                codec::put_u64(b, dst.0)
            }
        }
    }
    pub fn decode(r: &mut Reader) -> Result<Op> {
        Ok(match r.u8()? {
            1 => Op::Label(r.str()?.to_string()),
            2 => Op::Type(r.str()?.to_string()),
            3 => Op::Prop(r.str()?.to_string()),
            4 => Op::Schema { node: r.u8()? != 0, json: r.str()?.to_string() },
            5 => Op::Index { kind: r.u8()?, label: r.u16()?, prop: r.u16()?, drop: r.u8()? != 0 },
            6 => Op::CreateNode { id: NodeId(r.u64()?), props: get_props(r)? },
            7 => Op::SetProps { id: NodeId(r.u64()?), props: get_props(r)? },
            8 => Op::DeleteNode { id: NodeId(r.u64()?) },
            9 => Op::AddEdge { src: NodeId(r.u64()?), ty: r.u16()?, dst: NodeId(r.u64()?), props: get_props(r)? },
            10 => Op::DeleteEdge { src: NodeId(r.u64()?), ty: r.u16()?, dst: NodeId(r.u64()?) },
            t => return Err(Error::Corrupt(format!("unknown wal op {t}"))),
        })
    }
}

pub struct Wal {
    path: PathBuf,
    f: File,
    pub bytes: u64,
}

impl Wal {
    /// Opens the log and returns every intact transaction with a sequence number above `after`.
    pub fn open(path: &Path, after: u64) -> Result<(Wal, Vec<(u64, Vec<Op>)>)> {
        let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        let mut txs = Vec::new();
        let mut good = 8usize;
        if buf.len() < 8 || &buf[..8] != MAGIC {
            f.set_len(0)?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(MAGIC)?;
            f.sync_all()?;
        } else {
            let mut p = 8usize;
            while p + 16 <= buf.len() {
                let len = u32::from_le_bytes(buf[p..p + 4].try_into().unwrap()) as usize;
                let crc = u32::from_le_bytes(buf[p + 4..p + 8].try_into().unwrap());
                if p + 8 + len > buf.len() || len < 8 {
                    break;
                }
                let body = &buf[p + 8..p + 8 + len];
                if crc32fast::hash(body) != crc {
                    break;
                }
                let seq = u64::from_le_bytes(body[..8].try_into().unwrap());
                let mut r = Reader::new(&body[8..]);
                let mut ops = Vec::new();
                let mut ok = true;
                while !r.done() {
                    match Op::decode(&mut r) {
                        Ok(op) => ops.push(op),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    break;
                }
                p += 8 + len;
                good = p;
                if seq > after {
                    txs.push((seq, ops));
                }
            }
            if good < buf.len() {
                f.set_len(good as u64)?;
                f.sync_all()?;
            }
        }
        let bytes = good.max(8) as u64;
        f.seek(SeekFrom::Start(bytes))?;
        Ok((Wal { path: path.to_path_buf(), f, bytes }, txs))
    }

    pub fn append(&mut self, seq: u64, ops: &[Op], sync: bool) -> Result<()> {
        let mut body = Vec::with_capacity(64 * ops.len() + 8);
        body.extend_from_slice(&seq.to_le_bytes());
        for op in ops {
            op.encode(&mut body);
        }
        let mut rec = Vec::with_capacity(body.len() + 8);
        rec.extend_from_slice(&(body.len() as u32).to_le_bytes());
        rec.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        rec.extend_from_slice(&body);
        self.f.write_all(&rec)?;
        if sync {
            self.f.sync_data()?;
        }
        self.bytes += rec.len() as u64;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<()> {
        Ok(self.f.sync_data()?)
    }

    /// Empties the log after a checkpoint made its contents part of the segment.
    pub fn reset(&mut self) -> Result<()> {
        self.f.set_len(8)?;
        self.f.seek(SeekFrom::Start(8))?;
        self.f.sync_all()?;
        self.bytes = 8;
        Ok(())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}
