"""Runs the benchmark workload on another graph engine and writes the same JSON shape that
`awana bench` prints, so the report can put them side by side.

    python bench/run_engines.py kuzu|ladybug|neo4j|falkordb CSV_DIR OUT.json

kuzu and ladybug run inside this process (embedded). neo4j and falkordb must already be
running in Docker (see bench/README.md); their memory is read with `docker stats`.
"""
import json, os, resource, shutil, statistics, subprocess, sys, time
sys.path.insert(0, os.path.dirname(__file__))
from queries import workload

engine, csv, out = sys.argv[1], os.path.abspath(sys.argv[2]), sys.argv[3]
work = os.path.join(os.path.dirname(out) or ".", f"{engine}-db")

def dir_bytes(p):
    return sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(p) for f in fs) if os.path.isdir(p) else os.path.getsize(p)

def docker_mem(name):
    s = subprocess.run(["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", name], capture_output=True, text=True).stdout.split("/")[0].strip()
    n = float("".join(c for c in s if c.isdigit() or c == "."))
    return n * {"KiB": 1 / 1024, "MiB": 1, "GiB": 1024}.get("".join(c for c in s if c.isalpha()), 1)

def rows(path):
    with open(path) as f:
        head = f.readline().strip().split(",")
        for line in f:
            v = line.rstrip("\n").split(",")
            yield {h: (int(x) if x.lstrip("-").isdigit() else x) for h, x in zip(head, v)}

def batches(it, n=20000):
    b = []
    for x in it:
        b.append(x)
        if len(b) == n:
            yield b
            b = []
    if b:
        yield b

info = {"engine": engine}
t0 = time.time()
if engine in ("kuzu", "ladybug"):
    if engine == "kuzu":
        import kuzu as k
    else:
        import real_ladybug as k
    info["version"] = k.__version__
    shutil.rmtree(work, ignore_errors=True)
    if os.path.exists(work):
        os.remove(work)
    db = k.Database(work)
    conn = k.Connection(db)
    for ddl in ["CREATE NODE TABLE Person(id INT64, name STRING, age INT64, gender STRING, PRIMARY KEY(id))",
                "CREATE NODE TABLE City(id INT64, name STRING, country STRING, PRIMARY KEY(id))",
                "CREATE NODE TABLE Interest(id INT64, name STRING, PRIMARY KEY(id))",
                "CREATE REL TABLE FOLLOWS(FROM Person TO Person)",
                "CREATE REL TABLE LIVES_IN(FROM Person TO City)",
                "CREATE REL TABLE HAS_INTEREST(FROM Person TO Interest)"]:
        conn.execute(ddl)
    for table, f in [("Person", "person"), ("City", "city"), ("Interest", "interest"), ("FOLLOWS", "follows"), ("LIVES_IN", "lives_in"), ("HAS_INTEREST", "has_interest")]:
        conn.execute(f"COPY {table} FROM '{csv}/{f}.csv' (header=true)")
    conn.execute("CHECKPOINT")
    def run(q, p):
        r = conn.execute(q, p) if p else conn.execute(q)
        out_rows = []
        while r.has_next():
            out_rows.append(r.get_next())
        return out_rows
    dialect = "kuzu"
    size = lambda: dir_bytes(work)
    mem = lambda: resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / (1024 * 1024)
elif engine == "awana-http":
    # awanadb as a server, measured the way the other servers are: a client, a socket, JSON.
    import socket
    sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "sdk", "python"))
    from awanadb import Admin
    binary = os.environ.get("AWANA_BIN", os.path.join(os.path.dirname(__file__), "..", "target", "release", "awana"))
    shutil.rmtree(work, ignore_errors=True)
    subprocess.run([binary, "import", "social", "--data", work,
                    "--nodes", ",".join(f"{l}={csv}/{f}.csv" for l, f in [("Person", "person"), ("City", "city"), ("Interest", "interest")]),
                    "--edges", ",".join(f"{t}={csv}/{f}.csv" for t, f in [("FOLLOWS:Person:Person", "follows"), ("LIVES_IN:Person:City", "lives_in"), ("HAS_INTEREST:Person:Interest", "has_interest")])],
                   check=True, stdout=subprocess.DEVNULL)
    sk = socket.socket(); sk.bind(("127.0.0.1", 0)); port = sk.getsockname()[1]; sk.close()
    server = subprocess.Popen([binary, "serve", "--data", work, "--port", str(port)], env={**os.environ, "AWANA_ADMIN_KEY": "bench"}, stderr=subprocess.DEVNULL)
    import atexit
    atexit.register(server.terminate)
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close(); break
        except OSError:
            time.sleep(0.05)
    import urllib.request
    info["version"] = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/health"))["version"]
    info["idle_mb"] = round(int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(server.pid)]).split()[0]) / 1024, 1)
    client = Admin(f"http://127.0.0.1:{port}", "bench", timeout=600).connect("social")
    def run(q, p):
        return client.query(q, p).rows
    dialect = "awana"
    size = lambda: dir_bytes(work)
    mem = lambda: int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(server.pid)]).split()[0]) / 1024
elif engine == "neo4j":
    from neo4j import GraphDatabase
    drv = GraphDatabase.driver("bolt://localhost:7688", auth=("neo4j", "benchbench"))
    s = drv.session()
    info["version"] = s.run("CALL dbms.components() YIELD versions RETURN versions[0] AS v").single()["v"]
    s.run("MATCH (n) CALL (n) { DETACH DELETE n } IN TRANSACTIONS OF 20000 ROWS").consume()
    for label in ("Person", "City", "Interest"):
        s.run(f"CREATE CONSTRAINT IF NOT EXISTS FOR (n:{label}) REQUIRE n.id IS UNIQUE").consume()
    s.run("CALL db.awaitIndexes()").consume()
    for label, f in [("Person", "person"), ("City", "city"), ("Interest", "interest")]:
        for b in batches(rows(f"{csv}/{f}.csv")):
            s.run(f"UNWIND $rows AS r CREATE (n:{label}) SET n = r", rows=b).consume()
    for ty, a, b_, f in [("FOLLOWS", "Person", "Person", "follows"), ("LIVES_IN", "Person", "City", "lives_in"), ("HAS_INTEREST", "Person", "Interest", "has_interest")]:
        for b in batches(rows(f"{csv}/{f}.csv")):
            s.run(f"UNWIND $rows AS r MATCH (a:{a} {{id: r.from}}), (b:{b_} {{id: r.to}}) CREATE (a)-[:{ty}]->(b)", rows=b).consume()
    def run(q, p):
        return [list(r.values()) for r in s.run(q, **p)]
    dialect = "neo4j"
    size = lambda: int(subprocess.run(["docker", "exec", "awana-bench-neo4j", "du", "-sb", "/data"], capture_output=True, text=True).stdout.split()[0])
    mem = lambda: docker_mem("awana-bench-neo4j")
elif engine == "falkordb":
    from falkordb import FalkorDB
    db = FalkorDB(host="localhost", port=6390)
    g = db.select_graph("social")
    try:
        g.delete()
    except Exception:
        pass
    g = db.select_graph("social")
    info["version"] = "falkordb " + str(db.connection.execute_command("MODULE", "LIST")[0])
    for label in ("Person", "City", "Interest"):
        g.query(f"CREATE INDEX FOR (n:{label}) ON (n.id)")
    for label, f in [("Person", "person"), ("City", "city"), ("Interest", "interest")]:
        for b in batches(rows(f"{csv}/{f}.csv"), 5000):
            g.query(f"UNWIND $rows AS r CREATE (n:{label}) SET n = r", {"rows": b})
    for ty, a, b_, f in [("FOLLOWS", "Person", "Person", "follows"), ("LIVES_IN", "Person", "City", "lives_in"), ("HAS_INTEREST", "Person", "Interest", "has_interest")]:
        for b in batches(rows(f"{csv}/{f}.csv"), 5000):
            g.query(f"UNWIND $rows AS r MATCH (a:{a} {{id: r.from}}), (b:{b_} {{id: r.to}}) CREATE (a)-[:{ty}]->(b)", {"rows": b})
    def run(q, p):
        return g.query(q, p, timeout=600000).result_set
    dialect = "falkordb"
    def size():
        db.connection.execute_command("SAVE")
        return int(subprocess.run(["docker", "exec", "awana-bench-falkordb", "du", "-sb", "/var/lib/falkordb/data"], capture_output=True, text=True).stdout.split()[0])
    mem = lambda: docker_mem("awana-bench-falkordb")
else:
    sys.exit("unknown engine")
info["load_seconds"] = round(time.time() - t0, 2)
info["disk_mb"] = round(size() / 1e6, 1)
info["mem_after_load_mb"] = round(mem(), 1)

results = []
for q in workload(int(os.environ.get("BENCH_PERSONS", "100000"))):
    text = q["dialects"].get(dialect, q["query"])
    times, first, err = [], None, None
    for _ in range(q["repeat"]):
        for p in q["params"]:
            t = time.perf_counter()
            try:
                r = run(text, p)
                times.append((time.perf_counter() - t) * 1000)
                if first is None:
                    first = r[:5]
            except Exception as e:
                err = str(e)[:300]
                break
        if err:
            break
    times.sort()
    pick = lambda f: times[round((len(times) - 1) * f)] if times else None
    results.append({"name": q["name"], "runs": len(times), "min_ms": pick(0), "median_ms": pick(0.5), "p95_ms": pick(0.95), "total_ms": sum(times), "result": first, "error": err})
    print(f"{engine:9} {q['name'][:42]:42} median={pick(0.5) and round(pick(0.5), 3)} total={round(sum(times), 1)} {json.dumps(first, default=str)[:50]} {err or ''}", flush=True)
info["mem_after_queries_mb"] = round(mem(), 1)
info["queries"] = results
json.dump(info, open(out, "w"), default=str, indent=1)
print(json.dumps({k: v for k, v in info.items() if k != "queries"}))
