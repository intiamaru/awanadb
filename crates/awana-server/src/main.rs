//! `awana`: the multi-tenant HTTP server and command-line tool.
use awanadb::db::{params_from_json, valid_name, Database, DbOptions};
use awanadb::{Error, Params};
use serde_json::{json, Value as J};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tiny_http::{Header, Method, Request, Response, Server};

const USAGE: &str = "awana — a multi-tenant graph database

USAGE
  awana serve  --data DIR [--bind 127.0.0.1] [--port 7474] [--threads 8] [--max-open 256]
  awana tenant create NAME --data DIR [--max-nodes N] [--max-edges N] [--max-bytes N]
  awana tenant list --data DIR
  awana tenant drop NAME --data DIR
  awana query TENANT 'CYPHER' --data DIR [--params '{\"k\": 1}']
  awana import TENANT --data DIR --nodes Label=file.csv[,Label=file.csv] --edges TYPE:From:To=file.csv[,...]
  awana bench TENANT queries.json --data DIR

The server reads the admin key from AWANA_ADMIN_KEY. Tenant keys are printed once, when a tenant is created.";

fn sha(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn random_key(prefix: &str) -> String {
    let mut b = [0u8; 24];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("cannot read /dev/urandom");
    format!("{prefix}_{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

struct Args {
    pos: Vec<String>,
    flags: std::collections::HashMap<String, String>,
}

fn args() -> Args {
    let mut pos = Vec::new();
    let mut flags = std::collections::HashMap::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if let Some(k) = a.strip_prefix("--") {
            flags.insert(k.to_string(), it.next().unwrap_or_default());
        } else {
            pos.push(a);
        }
    }
    Args { pos, flags }
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2)
}

fn create_tenant(db: &Database, name: &str, body: &J) -> Result<String, Error> {
    let key = random_key("awk");
    let mut cfg = json!({"key_hashes": [sha(&key)]});
    for k in ["max_nodes", "max_edges", "max_bytes"] {
        if let Some(v) = body[k].as_u64() {
            cfg[k] = json!(v);
        }
    }
    db.create_tenant(name, &cfg)?;
    Ok(key)
}

fn main() {
    let a = args();
    let cmd = a.pos.first().map(|s| s.as_str()).unwrap_or("");
    if cmd.is_empty() || cmd == "help" || a.flags.contains_key("help") {
        println!("{USAGE}");
        return;
    }
    let data = PathBuf::from(a.flags.get("data").cloned().or_else(|| std::env::var("AWANA_DATA").ok()).unwrap_or_else(|| die("missing --data DIR")));
    let num = |k: &str, d: u64| a.flags.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    let opts = DbOptions { max_open: num("max-open", 256) as usize, ..Default::default() };
    let db = Database::open(&data, opts).unwrap_or_else(|e| die(&format!("cannot open {}: {e}", data.display())));
    match cmd {
        "tenant" => match (a.pos.get(1).map(|s| s.as_str()), a.pos.get(2)) {
            (Some("create"), Some(name)) => {
                let body = json!({"max_nodes": a.flags.get("max-nodes").and_then(|v| v.parse::<u64>().ok()), "max_edges": a.flags.get("max-edges").and_then(|v| v.parse::<u64>().ok()), "max_bytes": a.flags.get("max-bytes").and_then(|v| v.parse::<u64>().ok())});
                match create_tenant(&db, name, &body) {
                    Ok(key) => println!("{}", json!({"tenant": name, "key": key})),
                    Err(e) => die(&e.to_string()),
                }
            }
            (Some("list"), _) => {
                for t in db.list_tenants().unwrap_or_default() {
                    println!("{t}");
                }
            }
            (Some("drop"), Some(name)) => db.drop_tenant(name).unwrap_or_else(|e| die(&e.to_string())),
            _ => die(USAGE),
        },
        "query" => {
            let (Some(t), Some(q)) = (a.pos.get(1), a.pos.get(2)) else { die(USAGE) };
            let params: Params = a.flags.get("params").map(|p| params_from_json(&serde_json::from_str(p).unwrap_or_else(|e| die(&format!("bad --params: {e}"))))).unwrap_or_default();
            match db.query(t, q, &params) {
                Ok(r) => println!("{}", serde_json::to_string_pretty(&r.to_json()).unwrap()),
                Err(e) => die(&e.to_string()),
            }
        }
        "import" => {
            let Some(t) = a.pos.get(1) else { die(USAGE) };
            if db.tenant_config(t).is_err() {
                db.create_tenant(t, &json!({})).unwrap_or_else(|e| die(&e.to_string()));
            }
            let nodes_arg = a.flags.get("nodes").cloned().unwrap_or_default();
            let edges_arg = a.flags.get("edges").cloned().unwrap_or_default();
            let nodes: Vec<(String, PathBuf)> = nodes_arg.split(',').filter(|s| !s.is_empty()).map(|s| s.split_once('=').map(|(l, p)| (l.to_string(), PathBuf::from(p))).unwrap_or_else(|| die("--nodes takes Label=file.csv"))).collect();
            let edges: Vec<(Vec<String>, PathBuf)> = edges_arg.split(',').filter(|s| !s.is_empty()).map(|s| s.split_once('=').map(|(l, p)| (l.split(':').map(String::from).collect::<Vec<_>>(), PathBuf::from(p))).filter(|(l, _)| l.len() == 3).unwrap_or_else(|| die("--edges takes TYPE:From:To=file.csv"))).collect();
            let nf: Vec<awanadb::import::NodeFile> = nodes.iter().map(|(l, p)| awanadb::import::NodeFile { label: l, path: p }).collect();
            let ef: Vec<awanadb::import::EdgeFile> = edges.iter().map(|(l, p)| awanadb::import::EdgeFile { ty: &l[0], from: &l[1], to: &l[2], path: p }).collect();
            let started = Instant::now();
            let tenant = db.tenant(t).unwrap_or_else(|e| die(&e.to_string()));
            let mut g = tenant.graph.write();
            match awanadb::import::import(&mut g, &nf, &ef) {
                Ok((n, e)) => println!("{}", json!({"nodes": n, "edges": e, "seconds": started.elapsed().as_secs_f64(), "segment_bytes": g.seg.file_len})),
                Err(e) => die(&e.to_string()),
            }
        }
        "bench" => {
            let (Some(t), Some(file)) = (a.pos.get(1), a.pos.get(2)) else { die(USAGE) };
            let spec: J = serde_json::from_slice(&std::fs::read(file).unwrap_or_else(|e| die(&e.to_string()))).unwrap_or_else(|e| die(&e.to_string()));
            let mut out = Vec::new();
            for q in spec.as_array().cloned().unwrap_or_default() {
                let text = q["query"].as_str().unwrap_or("");
                let sets: Vec<Params> = q["params"].as_array().map(|a| a.iter().map(params_from_json).collect()).unwrap_or_else(|| vec![Params::default()]);
                let repeat = q["repeat"].as_u64().unwrap_or(1).max(1);
                let mut times = Vec::new();
                let mut first = J::Null;
                let mut err = J::Null;
                for _ in 0..repeat {
                    for p in &sets {
                        let s = Instant::now();
                        match db.query(t, text, p) {
                            Ok(r) => {
                                times.push(s.elapsed().as_secs_f64() * 1000.0);
                                if first.is_null() {
                                    first = json!(r.rows.iter().take(5).collect::<Vec<_>>());
                                }
                            }
                            Err(e) => err = json!(e.to_string()),
                        }
                    }
                }
                times.sort_by(|a, b| a.total_cmp(b));
                let pick = |f: f64| times.get(((times.len() as f64 - 1.0) * f).round() as usize).copied();
                out.push(json!({"name": q["name"], "runs": times.len(), "min_ms": pick(0.0), "median_ms": pick(0.5), "p95_ms": pick(0.95), "total_ms": times.iter().sum::<f64>(), "result": first, "error": err}));
            }
            println!("{}", serde_json::to_string(&out).unwrap());
        }
        "serve" => serve(db, &a),
        _ => die(USAGE),
    }
}

fn reply(req: Request, status: u16, body: J) {
    let data = serde_json::to_vec(&body).unwrap_or_default();
    let h = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
    let _ = req.respond(Response::from_data(data).with_status_code(status).with_header(h));
}

fn fail(e: &Error) -> (u16, J) {
    let status = match e {
        Error::NotFound(_) => 404,
        Error::Quota(_) => 403,
        Error::Io(_) | Error::Corrupt(_) | Error::Internal(_) => 500,
        _ => 400,
    };
    (status, json!({"error": {"kind": e.kind(), "message": e.to_string()}}))
}

fn serve(db: Database, a: &Args) {
    let bind = a.flags.get("bind").cloned().unwrap_or_else(|| "127.0.0.1".into());
    let port = a.flags.get("port").cloned().unwrap_or_else(|| "7474".into());
    let threads: usize = a.flags.get("threads").and_then(|v| v.parse().ok()).unwrap_or(8);
    let admin = match std::env::var("AWANA_ADMIN_KEY") {
        Ok(k) if !k.is_empty() => k,
        _ => {
            let k = random_key("awa");
            eprintln!("AWANA_ADMIN_KEY is not set; using a one-time admin key for this run:\n  {k}");
            k
        }
    };
    let admin_hash = sha(&admin);
    let server = Arc::new(Server::http(format!("{bind}:{port}")).unwrap_or_else(|e| die(&format!("cannot listen on {bind}:{port}: {e}"))));
    let db = Arc::new(db);
    eprintln!("awana {} listening on http://{bind}:{port}", env!("CARGO_PKG_VERSION"));
    let mut handles = Vec::new();
    for _ in 0..threads.max(1) {
        let (server, db, admin_hash) = (server.clone(), db.clone(), admin_hash.clone());
        handles.push(std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                // Last line of defence: a panic outside a tenant costs one request, not a worker.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(&db, &admin_hash, req)));
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

fn handle(db: &Database, admin_hash: &str, mut req: Request) {
    let started = Instant::now();
    let url = req.url().split('?').next().unwrap_or("").to_string();
    let parts: Vec<&str> = url.trim_matches('/').split('/').collect();
    let method = req.method().clone();
    if parts == ["health"] {
        return reply(req, 200, json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "open_tenants": db.open_count()}));
    }
    let key = req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().trim_start_matches("Bearer ").trim().to_string()).unwrap_or_default();
    let key_hash = sha(&key);
    let is_admin = !key.is_empty() && key_hash == admin_hash;
    let mut body = J::Null;
    if matches!(method, Method::Post | Method::Put) {
        let mut raw = Vec::new();
        if req.as_reader().take(256 << 20).read_to_end(&mut raw).is_err() {
            return reply(req, 400, json!({"error": {"kind": "request", "message": "cannot read the request body"}}));
        }
        if !raw.is_empty() {
            match serde_json::from_slice(&raw) {
                Ok(j) => body = j,
                Err(e) => return reply(req, 400, json!({"error": {"kind": "request", "message": format!("the body is not valid JSON: {e}")}})),
            }
        }
    }
    let unauthorized = |req: Request| reply(req, 401, json!({"error": {"kind": "auth", "message": "missing or wrong API key"}}));
    let out: Result<J, Error> = match (&method, parts.as_slice()) {
        (Method::Post, ["v1", "tenants"]) => {
            if !is_admin {
                return unauthorized(req);
            }
            let name = body["name"].as_str().unwrap_or("");
            create_tenant(db, name, &body).map(|key| json!({"tenant": name, "key": key}))
        }
        (Method::Get, ["v1", "tenants"]) => {
            if !is_admin {
                return unauthorized(req);
            }
            db.list_tenants().map(|t| json!({"tenants": t}))
        }
        (Method::Delete, ["v1", "tenants", name]) => {
            if !is_admin {
                return unauthorized(req);
            }
            db.drop_tenant(name).map(|_| json!({"dropped": name}))
        }
        (_, ["v1", "t", tenant, rest @ ..]) => {
            if !valid_name(tenant) {
                return reply(req, 404, json!({"error": {"kind": "not_found", "message": "no such tenant"}}));
            }
            // A tenant key opens exactly one tenant; a wrong key and a missing tenant look the same.
            let allowed = is_admin
                || db.tenant_config(tenant).map(|c| c["key_hashes"].as_array().map(|a| a.iter().any(|h| h.as_str() == Some(key_hash.as_str()))).unwrap_or(false)).unwrap_or(false);
            if !allowed || key.is_empty() {
                return unauthorized(req);
            }
            match (&method, rest) {
                (Method::Post, ["query"]) => match body["query"].as_str() {
                    Some(q) => db.query(tenant, q, &params_from_json(&body["params"])).map(|r| r.to_json()),
                    None => Err(Error::Query("the body needs {\"query\": \"...\"}".into())),
                },
                (Method::Post, ["batch"]) => {
                    let stmts: Vec<(String, Params)> = body["statements"].as_array().map(|a| a.iter().map(|s| (s["query"].as_str().unwrap_or("").to_string(), params_from_json(&s["params"]))).collect()).unwrap_or_default();
                    db.batch(tenant, &stmts).map(|rs| json!({"results": rs.iter().map(|r| r.to_json()).collect::<Vec<_>>()}))
                }
                (Method::Get, ["schema"]) => db.guarded(tenant, |t| {
                    let g = t.graph.read();
                    t.check()?;
                    Ok(g.cat.to_json())
                }),
                (Method::Put, ["schema"]) => db.guarded(tenant, |t| {
                    let mut g = t.graph.write();
                    t.check()?;
                    let r = (|| {
                        for s in body["nodes"].as_array().cloned().unwrap_or_default() {
                            g.set_schema(true, &s)?;
                        }
                        for s in body["edges"].as_array().cloned().unwrap_or_default() {
                            g.set_schema(false, &s)?;
                        }
                        Ok(())
                    })();
                    match r {
                        Ok(()) => {
                            g.commit()?;
                            Ok(g.cat.to_json())
                        }
                        Err(e) => {
                            g.rollback()?;
                            Err(e)
                        }
                    }
                }),
                (Method::Get, ["stats"]) => db.guarded(tenant, |t| {
                    let g = t.graph.read();
                    t.check()?;
                    Ok(g.stats())
                }),
                (Method::Post, ["checkpoint"]) => db.checkpoint(tenant).map(|_| json!({"ok": true})),
                _ => Err(Error::NotFound("route".into())),
            }
        }
        _ => Err(Error::NotFound("route".into())),
    };
    match out {
        Ok(mut j) => {
            if let Some(o) = j.as_object_mut() {
                o.insert("ms".into(), json!((started.elapsed().as_micros() as f64) / 1000.0));
            }
            reply(req, 200, j)
        }
        Err(e) => {
            let (s, j) = fail(&e);
            reply(req, s, j)
        }
    }
}
