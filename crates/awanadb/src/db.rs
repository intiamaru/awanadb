//! A database is a directory of tenants. Each tenant is one self-contained graph (its own files,
//! schema, indexes and quotas), opened on first use and closed again when idle, so thousands of
//! mostly-idle tenants cost only disk.
use crate::cypher::expr::Params;
use crate::cypher::parse::parse;
use crate::error::{Error, Result};
use crate::store::graph::{Graph, Options};
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value as J};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Tenant {
    pub name: String,
    pub graph: RwLock<Graph>,
    last_used: AtomicU64,
    /// Set when a request panicked while it held this tenant: its memory can no longer be trusted.
    broken: AtomicBool,
}

impl Tenant {
    /// Call after taking the graph lock: refuses to touch a tenant that is being reloaded.
    pub fn check(&self) -> Result<()> {
        if self.broken.load(Ordering::Acquire) {
            return Err(Error::Internal("the tenant is being reloaded after an internal error; retry".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct DbOptions {
    /// How many tenants may be open at once; the least recently used idle ones are closed.
    pub max_open: usize,
    pub sync: bool,
    pub checkpoint_bytes: u64,
    pub query_timeout: Option<Duration>,
}

impl Default for DbOptions {
    fn default() -> Self {
        DbOptions { max_open: 256, sync: true, checkpoint_bytes: 64 << 20, query_timeout: Some(Duration::from_secs(30)) }
    }
}

pub struct Database {
    root: PathBuf,
    open: Mutex<HashMap<String, Arc<Tenant>>>,
    clock: AtomicU64,
    pub opts: DbOptions,
}

/// A query result ready for the wire.
#[derive(Debug)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<J>>,
    pub stats: J,
}

impl Rows {
    pub fn to_json(&self) -> J {
        json!({"columns": self.columns, "rows": self.rows, "stats": self.stats})
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') && !name.starts_with('-')
}

impl Database {
    pub fn open(root: &Path, opts: DbOptions) -> Result<Database> {
        std::fs::create_dir_all(root.join("tenants"))?;
        Ok(Database { root: root.to_path_buf(), open: Mutex::new(HashMap::new()), clock: AtomicU64::new(1), opts })
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join("tenants").join(name)
    }

    fn config(&self, name: &str) -> Result<J> {
        let p = self.dir(name).join("tenant.json");
        if !p.exists() {
            return Err(Error::NotFound(format!("tenant {name}")));
        }
        serde_json::from_slice(&std::fs::read(p)?).map_err(|e| Error::Corrupt(e.to_string()))
    }

    /// Creates a tenant. `config` may carry `max_nodes`, `max_edges`, `max_bytes` and anything
    /// the caller wants to keep with it (for example API key hashes).
    pub fn create_tenant(&self, name: &str, config: &J) -> Result<()> {
        if !valid_name(name) {
            return Err(Error::Query("tenant names use a-z, 0-9, _ and -, up to 64 characters".into()));
        }
        let dir = self.dir(name);
        if dir.join("tenant.json").exists() {
            return Err(Error::Query(format!("tenant {name} already exists")));
        }
        std::fs::create_dir_all(&dir)?;
        self.write_config(name, config)
    }

    pub fn write_config(&self, name: &str, config: &J) -> Result<()> {
        let dir = self.dir(name);
        let tmp = dir.join("tenant.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(config).unwrap())?;
        std::fs::rename(tmp, dir.join("tenant.json"))?;
        self.open.lock().remove(name);
        Ok(())
    }

    pub fn tenant_config(&self, name: &str) -> Result<J> {
        if !valid_name(name) {
            return Err(Error::NotFound(format!("tenant {name}")));
        }
        self.config(name)
    }

    pub fn drop_tenant(&self, name: &str) -> Result<()> {
        if !valid_name(name) || !self.dir(name).exists() {
            return Err(Error::NotFound(format!("tenant {name}")));
        }
        self.open.lock().remove(name);
        std::fs::remove_dir_all(self.dir(name))?;
        Ok(())
    }

    pub fn list_tenants(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(self.root.join("tenants"))? {
            let e = e?;
            if e.path().join("tenant.json").exists() {
                out.push(e.file_name().to_string_lossy().to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn open_count(&self) -> usize {
        self.open.lock().len()
    }

    /// Returns the tenant, opening it if needed.
    pub fn tenant(&self, name: &str) -> Result<Arc<Tenant>> {
        if !valid_name(name) {
            return Err(Error::NotFound(format!("tenant {name}")));
        }
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut open = self.open.lock();
        if let Some(t) = open.get(name) {
            t.last_used.store(now, Ordering::Relaxed);
            return Ok(t.clone());
        }
        let cfg = self.config(name)?;
        let num = |k: &str| cfg[k].as_u64().unwrap_or(0);
        let g = Graph::open(&self.dir(name), Options { sync: self.opts.sync, checkpoint_bytes: self.opts.checkpoint_bytes, max_nodes: num("max_nodes"), max_edges: num("max_edges"), max_bytes: num("max_bytes") })?;
        let t = Arc::new(Tenant { name: name.to_string(), graph: RwLock::new(g), last_used: AtomicU64::new(now), broken: AtomicBool::new(false) });
        open.insert(name.to_string(), t.clone());
        // Close the least recently used tenants nobody is holding.
        while open.len() > self.opts.max_open.max(1) {
            let victim = open.iter().filter(|(k, v)| k.as_str() != name && Arc::strong_count(v) == 1).min_by_key(|(_, v)| v.last_used.load(Ordering::Relaxed)).map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    open.remove(&k);
                }
                None => break,
            }
        }
        Ok(t)
    }

    /// Runs `f` on a tenant and contains a panic inside it. One tenant's bug must not take the
    /// server, or the other tenants, down: the tenant is closed, the caller gets an `internal`
    /// error, and the next request reopens the tenant from disk, at its last committed state.
    pub fn guarded<T>(&self, name: &str, f: impl FnOnce(&Tenant) -> Result<T>) -> Result<T> {
        let t = self.tenant(name)?;
        match catch_unwind(AssertUnwindSafe(|| f(&t))) {
            Ok(r) => r,
            Err(p) => {
                t.broken.store(true, Ordering::Release);
                let mut open = self.open.lock();
                if open.get(name).map(|x| Arc::ptr_eq(x, &t)).unwrap_or(false) {
                    open.remove(name);
                }
                let what = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
                Err(Error::Internal(format!("the engine hit a bug while serving this request ({what}); the tenant was reloaded from its last committed state")))
            }
        }
    }

    /// Runs one query against a tenant: shared lock for reads, exclusive lock for writes.
    pub fn query(&self, tenant: &str, text: &str, params: &Params) -> Result<Rows> {
        let q = parse_guarded(text)?;
        self.guarded(tenant, |t| {
            if q.is_write {
                let mut g = t.graph.write();
                t.check()?;
                let r = g.run(&q, params, self.opts.query_timeout)?;
                Ok(render(&g, r))
            } else {
                let g = t.graph.read();
                t.check()?;
                let r = crate::cypher::exec::execute(crate::cypher::exec::Access::Ro(&g), &q, params, self.opts.query_timeout)?;
                Ok(render(&g, r))
            }
        })
    }

    /// Runs several statements as one atomic transaction and returns each result.
    pub fn batch(&self, tenant: &str, statements: &[(String, Params)]) -> Result<Vec<Rows>> {
        let mut parsed = Vec::with_capacity(statements.len());
        for (text, _) in statements {
            parsed.push(parse_guarded(text)?);
        }
        self.guarded(tenant, |t| {
        let mut g = t.graph.write();
        t.check()?;
        let mut out = Vec::with_capacity(parsed.len());
        let mut checkpoint = false;
        for (q, (_, params)) in parsed.iter().zip(statements) {
            match g.run_in_tx(q, params) {
                Ok(r) => {
                    checkpoint |= r.checkpoint;
                    out.push(render(&g, r))
                }
                Err(e) => {
                    g.rollback()?;
                    return Err(e);
                }
            }
        }
        g.commit()?;
        if checkpoint {
            g.checkpoint()?;
        }
        Ok(out)
        })
    }

    pub fn checkpoint(&self, tenant: &str) -> Result<()> {
        self.guarded(tenant, |t| {
            let mut g = t.graph.write();
            t.check()?;
            g.checkpoint()
        })
    }
}

/// Parsing touches no tenant, so a panic in the parser only needs to become an error.
fn parse_guarded(text: &str) -> Result<crate::cypher::ast::Query> {
    catch_unwind(|| parse(text)).unwrap_or_else(|_| Err(Error::Internal("the parser hit a bug on this statement".into())))
}

fn render(g: &Graph, r: crate::cypher::exec::QueryResult) -> Rows {
    let rows = r.rows.iter().map(|row| row.iter().map(|v| crate::json::to_json(g, v)).collect()).collect();
    let s = &r.stats;
    Rows {
        columns: r.columns,
        rows,
        stats: json!({"nodes_created": s.nodes_created, "nodes_deleted": s.nodes_deleted, "edges_created": s.edges_created, "edges_deleted": s.edges_deleted, "props_set": s.props_set}),
    }
}

pub fn params_from_json(j: &J) -> Params {
    match j {
        J::Object(m) => m.iter().map(|(k, v)| (k.clone(), crate::value::from_json(v))).collect(),
        _ => Params::default(),
    }
}
