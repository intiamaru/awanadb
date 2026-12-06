"""What many small tenants cost: disk, memory, and the latency of reaching a cold one.

    python bench/tenants.py awana    N OUT.json [--data DIR]
    python bench/tenants.py falkordb N OUT.json          (container awana-bench-falkordb on port 6390)

Every tenant gets the same small graph: 200 people, 1,000 KNOWS edges, an index on the key.
Then 5,000 point traversals hit tenants picked at random, which is the access pattern of a
product whose customers come and go.
"""
import json, os, random, shutil, socket, statistics, subprocess, sys, time

engine, n, out = sys.argv[1], int(sys.argv[2]), sys.argv[3]
data = sys.argv[sys.argv.index("--data") + 1] if "--data" in sys.argv else "/tmp/awana-tenants"
HERE = os.path.dirname(os.path.abspath(__file__))
rnd = random.Random(5)
people = [{"id": i, "name": f"p{i}", "age": 18 + i % 60} for i in range(200)]
knows = [[rnd.randrange(200), rnd.randrange(200)] for _ in range(1000)]
ASK = "MATCH (a:Person {id: $id})-[:KNOWS]->(b:Person) RETURN count(b), max(b.age)"
info = {"engine": engine, "tenants": n, "graph": "200 nodes, 1000 edges per tenant"}


def lat(fn, picks):
    ts = []
    for t in picks:
        s = time.perf_counter()
        fn(t)
        ts.append((time.perf_counter() - s) * 1000)
    ts.sort()
    return {"p50_ms": round(statistics.median(ts), 3), "p95_ms": round(ts[int(len(ts) * 0.95)], 3), "p99_ms": round(ts[int(len(ts) * 0.99)], 3), "max_ms": round(ts[-1], 2)}


if engine == "awana":
    sys.path.insert(0, os.path.join(HERE, "..", "sdk", "python"))
    from awanadb import Admin
    binary = os.environ.get("AWANA_BIN", os.path.join(HERE, "..", "target", "release", "awana"))
    shutil.rmtree(data, ignore_errors=True)
    sk = socket.socket(); sk.bind(("127.0.0.1", 0)); port = sk.getsockname()[1]; sk.close()

    def start():
        p = subprocess.Popen([binary, "serve", "--data", data, "--port", str(port), "--max-open", "256"], env={**os.environ, "AWANA_ADMIN_KEY": "bench"}, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.2).close(); break
            except OSError:
                time.sleep(0.02)
        return p

    rss = lambda p: round(int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(p.pid)]).split()[0]) / 1024, 1)
    srv = start()
    admin = Admin(f"http://127.0.0.1:{port}", "bench", timeout=600)
    info["idle_mb_no_tenants"] = rss(srv)
    t0 = time.time()
    for i in range(n):
        admin.create_tenant(f"t{i}")
        db = admin.connect(f"t{i}")
        db.batch(["CREATE UNIQUE INDEX ON :Person(id)",
                  ("UNWIND $rows AS r CREATE (p:Person) SET p = r", {"rows": people}),
                  ("UNWIND $rows AS r MATCH (a:Person {id: r[0]}), (b:Person {id: r[1]}) CREATE (a)-[:KNOWS]->(b)", {"rows": knows})])
        db.checkpoint()
        db.close()
    info["create_seconds"] = round(time.time() - t0, 1)
    info["mb_after_creating_all"] = rss(srv)
    srv.terminate(); srv.wait()
    info["disk_mb"] = round(sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(data) for f in fs) / 2**20, 1)
    t0 = time.time()
    srv = start()
    info["restart_seconds"] = round(time.time() - t0, 3)
    info["idle_mb_after_restart"] = rss(srv)
    admin = Admin(f"http://127.0.0.1:{port}", "bench", timeout=600)
    conn = admin.connect("t0")

    def ask(t):
        conn._path = f"/v1/t/t{t}"   # one connection, any tenant (admin key)
        return conn.query(ASK, id=t % 200).rows

    first = list(range(n)); rnd.shuffle(first)
    info["first_query_per_tenant"] = lat(ask, first[:min(n, 5000)])        # every hit opens a closed tenant
    info["mb_after_first_touch"] = rss(srv)
    info["random_tenant"] = lat(ask, [rnd.randrange(n) for _ in range(5000)])  # mixed: 256 stay open
    hot = [rnd.randrange(min(n, 200)) for _ in range(5000)]
    lat(ask, hot[:500])
    info["hot_tenants"] = lat(ask, hot)                                     # all open
    info["mb_at_end"] = rss(srv)
    srv.terminate(); srv.wait()
    shutil.rmtree(data, ignore_errors=True)
elif engine == "falkordb":
    from falkordb import FalkorDB
    db = FalkorDB(host="localhost", port=6390)
    mem = lambda: round(int(db.connection.info("memory")["used_memory"]) / 2**20, 1)
    info["idle_mb_no_tenants"] = mem()
    t0 = time.time()
    for i in range(n):
        g = db.select_graph(f"t{i}")
        g.query("CREATE INDEX FOR (p:Person) ON (p.id)")
        g.query("UNWIND $rows AS r CREATE (p:Person) SET p = r", {"rows": people})
        g.query("UNWIND $rows AS r MATCH (a:Person {id: r[0]}), (b:Person {id: r[1]}) CREATE (a)-[:KNOWS]->(b)", {"rows": knows})
    info["create_seconds"] = round(time.time() - t0, 1)
    info["mb_after_creating_all"] = mem()
    s = subprocess.run(["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", "awana-bench-falkordb"], capture_output=True, text=True).stdout.split("/")[0].strip()
    info["container_memory"] = s
    graphs = {}

    def ask(t):
        g = graphs.get(t) or graphs.setdefault(t, db.select_graph(f"t{t}"))
        return g.query(ASK, {"id": t % 200}).result_set

    first = list(range(n)); rnd.shuffle(first)
    info["first_query_per_tenant"] = lat(ask, first[:min(n, 5000)])
    info["random_tenant"] = lat(ask, [rnd.randrange(n) for _ in range(5000)])
    hot = [rnd.randrange(min(n, 200)) for _ in range(5000)]
    info["hot_tenants"] = lat(ask, hot)
    info["mb_at_end"] = mem()
else:
    sys.exit("unknown engine")
json.dump(info, open(out, "w"), indent=1)
print(json.dumps(info, indent=1))
