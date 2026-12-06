"""Kills the server with SIGKILL while it is writing, many times, and checks after every restart
that nothing acknowledged was lost and nothing half-written is visible.

    python tests/crash.py [ROUNDS]

A writer adds events one transaction at a time (some transactions add an event and an edge to
the previous one), with checkpoints mixed in. After each kill the server restarts on the same
directory and the checks are:

  - every acknowledged event is there; at most one more (the one in flight) may be;
  - sequence numbers have no gaps and no duplicates;
  - the unique index agrees with the data (lookups by key find exactly one node);
  - the chain of NEXT edges is complete: an event never exists without the edge of its transaction.

SIGKILL tests a crash of the process. It does not test power loss (that needs the disk to lose
unsynced writes), which the log's checksums and `fsync` on commit are designed for.
"""
import os, random, signal, socket, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "sdk", "python"))
from awanadb import Admin, AwanaError

BIN = os.environ.get("AWANA_BIN", os.path.join(HERE, "..", "target", "release", "awana"))
rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 40
rnd = random.Random(7)
data = tempfile.mkdtemp(prefix="awana-crash-")
sk = socket.socket(); sk.bind(("127.0.0.1", 0)); port = sk.getsockname()[1]; sk.close()


def start():
    p = subprocess.Popen([BIN, "serve", "--data", data, "--port", str(port)], env={**os.environ, "AWANA_ADMIN_KEY": "k"}, stderr=subprocess.DEVNULL)
    for _ in range(400):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close(); return p
        except OSError:
            time.sleep(0.01)
    raise SystemExit("server did not start")


srv = start()
admin = Admin(f"http://127.0.0.1:{port}", "k", timeout=30)
admin.create_tenant("log")
admin.connect("log").query("CREATE UNIQUE INDEX ON :Evt(seq)")
acked, total_kills, checkpoints = -1, 0, 0
for r in range(rounds):
    stop = threading.Event()

    def writer():
        global acked, checkpoints
        db = Admin(f"http://127.0.0.1:{port}", "k", timeout=30).connect("log")
        while not stop.is_set():
            i = acked + 1
            try:
                if i == 0:
                    db.query("CREATE (:Evt {seq: 0, pad: $p})", p="x" * rnd.randrange(200))
                else:
                    db.query("MATCH (a:Evt {seq: $prev}) CREATE (a)-[:NEXT]->(:Evt {seq: $i, pad: $p})", prev=i - 1, i=i, p="x" * rnd.randrange(200))
                acked = i
                if rnd.random() < 0.01:
                    db.checkpoint(); checkpoints += 1
            except (AwanaError, OSError, Exception):
                return

    t = threading.Thread(target=writer); t.start()
    time.sleep(rnd.uniform(0.05, 0.6))
    srv.send_signal(signal.SIGKILL); srv.wait(); total_kills += 1
    stop.set(); t.join()
    srv = start()
    db = Admin(f"http://127.0.0.1:{port}", "k", timeout=30).connect("log")
    count, top, low = db.query("MATCH (e:Evt) RETURN count(*), max(e.seq), min(e.seq)").rows[0]
    edges = db.query("MATCH (:Evt)-[n:NEXT]->(:Evt) RETURN count(*)").scalar()
    assert count in (acked + 1, acked + 2), f"round {r}: {count} events, {acked + 1} acknowledged"
    assert (count == 0 and top is None) or (low == 0 and top == count - 1), f"round {r}: gaps or duplicates: count {count}, min {low}, max {top}"
    assert edges == max(count - 1, 0), f"round {r}: {count} events but {edges} NEXT edges"
    for s in [0, top, rnd.randrange(top + 1)] if count else []:
        got = db.query("MATCH (e:Evt {seq: $s}) RETURN count(*)", s=s).scalar()
        assert got == 1, f"round {r}: lookup of seq {s} by index found {got}"
    if count:
        hops = db.query("MATCH (a:Evt {seq: $a})-[:NEXT*5]->(b:Evt) RETURN b.seq", a=max(top - 5, 0)).rows
        assert top < 5 or hops == [[top]], f"round {r}: the chain near the end is broken: {hops}"
    acked = count - 1   # the transaction in flight may have committed
srv.terminate(); srv.wait()
import shutil; shutil.rmtree(data, ignore_errors=True)
print(f"ok: {total_kills} kills, {acked + 1} events, {checkpoints} checkpoints, no acknowledged write lost, no partial transaction visible")
