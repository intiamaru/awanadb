"""Write throughput of the awanadb server, with every commit synced to disk.

    python bench/writes.py OUT.json [--data DIR]

  - single transactions: one CREATE per request, one client, then eight clients on eight tenants;
  - batches: UNWIND of 5,000 rows per request (nodes with three properties, then edges);
  - concurrent reads: point lookups from 1 and from 8 clients.
"""
import json, os, shutil, socket, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "sdk", "python"))
from awanadb import Admin

out = sys.argv[1]
data = sys.argv[sys.argv.index("--data") + 1] if "--data" in sys.argv else "/tmp/awana-writes"
binary = os.environ.get("AWANA_BIN", os.path.join(HERE, "..", "target", "release", "awana"))
shutil.rmtree(data, ignore_errors=True)
sk = socket.socket(); sk.bind(("127.0.0.1", 0)); port = sk.getsockname()[1]; sk.close()
srv = subprocess.Popen([binary, "serve", "--data", data, "--port", str(port)], env={**os.environ, "AWANA_ADMIN_KEY": "k"}, stderr=subprocess.DEVNULL)
for _ in range(200):
    try:
        socket.create_connection(("127.0.0.1", port), timeout=0.2).close(); break
    except OSError:
        time.sleep(0.02)
url = f"http://127.0.0.1:{port}"
admin = Admin(url, "k", timeout=600)
info = {}


def parallel(n, code):
    """Runs `code` in n separate Python processes (client threads would share one interpreter
    lock and measure the client, not the server). `I` is the process number."""
    pre = f"import sys; sys.path.insert(0, {os.path.join(HERE, '..', 'sdk', 'python')!r}); from awanadb import Admin; url={url!r}; I=int(sys.argv[1])\n"
    t0 = time.perf_counter()
    ps = [subprocess.Popen([sys.executable, "-c", pre + code, str(i)]) for i in range(n)]
    [p.wait() for p in ps]
    return time.perf_counter() - t0


# single durable transactions
admin.create_tenant("one")
db = admin.connect("one")
db.query("CREATE UNIQUE INDEX ON :Evt(id)")
N = 1500
t0 = time.perf_counter()
for i in range(N):
    db.query("CREATE (:Evt {id: $i, kind: 'click', at: $t})", i=i, t=1700000000 + i)
info["single_tx_per_s_one_client"] = round(N / (time.perf_counter() - t0))
for i in range(8):
    admin.create_tenant(f"w{i}")


writer = f"""c = Admin(url, "k", timeout=600).connect(f"w{{I}}")
for j in range({N // 3}):
    c.query("CREATE (:Evt {{id: $i, kind: 'click', at: $t}})", i=j, t=1700000000 + j)
"""
info["single_tx_per_s_eight_tenants"] = round(8 * (N // 3) / parallel(8, writer))

# batches
admin.create_tenant("bulk")
b = admin.connect("bulk")
b.query("CREATE UNIQUE INDEX ON :P(id)")
rows = 200_000
t0 = time.perf_counter()
for s in range(0, rows, 5000):
    b.query("UNWIND $rows AS r CREATE (:P {id: r[0], name: r[1], age: r[2]})", rows=[[i, f"p{i}", 18 + i % 60] for i in range(s, s + 5000)])
info["batched_nodes_per_s"] = round(rows / (time.perf_counter() - t0))
t0 = time.perf_counter()
for s in range(0, rows, 5000):
    b.query("UNWIND $rows AS r MATCH (a:P {id: r[0]}), (c:P {id: r[1]}) CREATE (a)-[:KNOWS]->(c)", rows=[[i, (i * 7919 + 13) % rows] for i in range(s, s + 5000)])
info["batched_edges_per_s"] = round(rows / (time.perf_counter() - t0))
t0 = time.perf_counter()
b.checkpoint()
info["checkpoint_s_400k_rows"] = round(time.perf_counter() - t0, 2)

# reads from several clients
M = 20000


reader = f"""c = Admin(url, "k", timeout=600).connect("bulk")
for j in range({M}):
    c.query("MATCH (p:P {{id: $i}})-[:KNOWS]->(q) RETURN q.name", i=(j * 31 + I * 977) % {rows})
"""
info["reads_per_s_one_client"] = round(M / parallel(1, reader))
info["reads_per_s_eight_clients"] = round(8 * M / parallel(8, reader))
info["server_mb"] = round(int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(srv.pid)]).split()[0]) / 1024, 1)
srv.terminate(); srv.wait()
shutil.rmtree(data, ignore_errors=True)
json.dump(info, open(out, "w"), indent=1)
print(json.dumps(info, indent=1))
