"""GraphRAG retrieval on awanadb, on the same data and metric as quipu's benchmark.

Loads HippoRAG 2's split of a dataset (passages, the cached LLM extraction and the cached
bge-base embeddings from a quipu checkout), builds the graph in awanadb over HTTP and measures
recall@k of several retrieval designs:

  bm25, dense      passage-only baselines
  hipporag2        dense facts -> entity seeds, dense passage seeds, personalized PageRank
  graph            the same with a larger fact pool (quipu's default shape, dense only)

  python bench/graphrag.py 2wikimultihopqa --quipu ~/dev/inti/quipu --data /tmp/awana-rag

Run with a Python that has numpy. The server binary is started by this script.
"""
import argparse, json, os, socket, statistics, subprocess, sys, time
from pathlib import Path

HERE = Path(__file__).parent
sys.path.insert(0, str(HERE.parent / "sdk" / "python"))
from awanadb import Admin  # noqa: E402

import numpy as np  # noqa: E402


def rss_mb(pid):
    return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)]).split()[0]) / 1024


def load_inputs(dataset, quipu, n, queries=None):
    sys.path.insert(0, str(quipu / "bench"))
    from datasets import load
    qs, passages = load(dataset, n)
    ex = {}
    for line in open(quipu / "bench" / "cache" / f"extract_{dataset}.jsonl"):
        try:
            d = json.loads(line)
            ex[d["pid"]] = d
        except ValueError:
            pass
    pids = [k for k in passages if k in ex]
    z = np.load(quipu / "bench" / "cache" / "emb_bge_base_en_v1_5.npz", allow_pickle=True)
    idx = {t: i for i, t in enumerate(z["keys"])}
    vec = z["vec"]

    def emb(kind, texts):
        return np.stack([vec[idx[f"{kind}\x00{t}"]] for t in texts])

    ptext = [f"{passages[k]['title']}\n{passages[k]['text']}" for k in pids]
    names = {}
    for k in pids:
        for e in ex[k]["entities"]:
            names.setdefault(e["name"].lower().strip(), e["name"])
        for r in ex[k]["relations"]:
            for s in ("source", "target"):
                names.setdefault(r[s].lower().strip(), r[s])
    facts = sorted({r["fact"] for k in pids for r in ex[k]["relations"]})
    try:
        qvec = np.load(queries) if queries else emb("query", [q["question"] for q in qs])
    except KeyError:
        qvec = None  # the questions are not embedded yet: the graph can be built, not evaluated
    out = {
        "qs": qs, "pids": pids, "ptext": ptext, "pvec": emb("passage", ptext),
        "ekeys": list(names), "evec": emb("entity", list(names.values())),
        "facts": facts, "fvec": emb("fact", facts),
        "qvec": qvec, "ex": ex,
    }
    del vec, z, idx
    return out


def build(db, d, proc):
    t0 = time.time()
    db.query("CREATE UNIQUE INDEX ON :Passage(pid)")
    db.query("CREATE UNIQUE INDEX ON :Entity(key)")
    db.query("CREATE UNIQUE INDEX ON :Fact(text)")
    db.query("CREATE VECTOR INDEX ON :Passage(emb)")
    db.query("CREATE VECTOR INDEX ON :Fact(emb)")
    db.query("CREATE VECTOR INDEX ON :Entity(emb)")
    db.query("CREATE TEXT INDEX ON :Passage(text)")
    B = 500

    def rows(q, items):
        for i in range(0, len(items), B):
            db.query(q, rows=items[i:i + B])

    r5 = lambda v: [round(float(x), 5) for x in v]
    mentions, rel, about = {}, {}, set()
    for k in d["pids"]:
        e = d["ex"][k]
        ents = {x["name"].lower().strip() for x in e["entities"]}
        for r in e["relations"]:
            s, t = r["source"].lower().strip(), r["target"].lower().strip()
            ents |= {s, t}
            if s != t:
                rel[(s, t)] = rel.get((s, t), 0) + 1
            about.add((r["fact"], s))
            about.add((r["fact"], t))
        for x in ents:
            mentions.setdefault(x, set()).add(k)
    rows("UNWIND $rows AS r CREATE (:Passage {pid: r.pid, text: r.text, emb: r.emb})",
         [{"pid": k, "text": t, "emb": r5(v)} for k, t, v in zip(d["pids"], d["ptext"], d["pvec"])])
    rows("UNWIND $rows AS r CREATE (:Entity {key: r.key, np: r.np, emb: r.emb})",
         [{"key": k, "np": len(mentions.get(k, ())), "emb": r5(v)} for k, v in zip(d["ekeys"], d["evec"])])
    rows("UNWIND $rows AS r CREATE (:Fact {text: r.text, emb: r.emb})",
         [{"text": t, "emb": r5(v)} for t, v in zip(d["facts"], d["fvec"])])
    print(f"  nodes loaded ({time.time() - t0:.0f}s, server {rss_mb(proc.pid):.0f} MB)", flush=True)
    B = 5000
    rows("UNWIND $rows AS r MATCH (p:Passage {pid: r[0]}), (e:Entity {key: r[1]}) CREATE (p)-[:MENTIONS]->(e)",
         [[k, x] for x, ks in mentions.items() for k in ks])
    rows("UNWIND $rows AS r MATCH (a:Entity {key: r[0]}), (b:Entity {key: r[1]}) CREATE (a)-[:REL {w: r[2]}]->(b)",
         [[s, t, n] for (s, t), n in rel.items()])
    rows("UNWIND $rows AS r MATCH (f:Fact {text: r[0]}), (e:Entity {key: r[1]}) CREATE (f)-[:ABOUT]->(e)",
         [list(x) for x in about])
    print(f"  edges loaded ({time.time() - t0:.0f}s)", flush=True)
    t1 = time.time()
    db.checkpoint()
    print(f"  checkpoint with vector and text indexes ({time.time() - t1:.0f}s, server {rss_mb(proc.pid):.0f} MB)", flush=True)
    # Synonym edges, as in HippoRAG: entities whose embeddings are near-identical share rank.
    t1 = time.time()
    n, total = 0, len(d["ekeys"])
    for i in range(0, total, 2000):
        r = db.query("""UNWIND $keys AS k MATCH (a:Entity {key: k})
                        CALL vector.search('Entity', 'emb', a.emb, 11) YIELD node, score
                        WHERE score >= 0.8 AND id(node) > id(a)
                        CREATE (a)-[:SAME_AS {w: score}]->(node)""", keys=d["ekeys"][i:i + 2000])
        n += r.stats.get("edges_created", 0)
    print(f"  synonym edges {n} ({time.time() - t1:.0f}s)", flush=True)
    db.checkpoint()
    return time.time() - t0


def minmax(xs):
    lo, hi = min(xs), max(xs)
    return [1.0] * len(xs) if hi == lo else [(x - lo) / (hi - lo) for x in xs]


def retrieve(db, cfg, question, qv, k=5):
    mode = cfg["mode"]
    if mode == "dense":
        return [r[0] for r in db.query("CALL vector.search('Passage', 'emb', $q, $k, $ef) YIELD node RETURN node.pid", q=qv, k=k, ef=cfg.get("ef", 0)).rows]
    if mode == "bm25":
        return [r[0] for r in db.query("CALL text.search('Passage', 'text', $t, $k) YIELD node RETURN node.pid", t=question, k=k).rows]
    if mode == "engine":
        # The HippoRAG 2 pipeline as one call: facts link the question to entities, passages
        # add a little weight of their own, PageRank ranks the passages.
        return [r[0] for r in db.retrieve(
            "Passage", vector={"property": "emb", "value": qv, "k": cfg.get("seed_pool", 200), "weight": cfg["passage_weight"], "scores": True},
            link={"label": "Fact", "property": "emb", "k": cfg["fact_k"], "via": "ABOUT", "keep": cfg["link_k"], "rarity": "MENTIONS"},
            types=["MENTIONS", "REL", "SAME_AS"], weight="w", limit=k, returning="node.pid", **cfg.get("ppr", {})).rows]
    if mode == "one":
        # The whole pipeline as one statement: fused vector + text seeds, then PageRank.
        return [r[0] for r in db.retrieve("Passage", vector={"property": "emb", "value": qv, "k": cfg.get("seed_k", 20)},
                                          text={"property": "text", "query": question, "k": cfg.get("seed_k", 20)},
                                          types=["MENTIONS", "REL", "SAME_AS"], weight="w", limit=k, returning="node.pid").rows]
    # Facts closest to the question name the entities to start from.
    fr = db.query("""CALL vector.search('Fact', 'emb', $q, $k) YIELD node, score
                     MATCH (node)-[:ABOUT]->(e:Entity) RETURN id(node), score, id(e), e.np""", q=qv, k=cfg["fact_k"]).rows
    seeds = []
    if fr:
        fs = {}
        for f, s, _, _ in fr:
            fs[f] = s
        norm = dict(zip(fs, minmax(list(fs.values()))))
        ent = {}
        for f, _, e, np_ in fr:
            ent.setdefault(e, [[], np_])[0].append(norm[f])
        w = sorted(((sum(v) / len(v) / max(1, np_ or 1), e) for e, (v, np_) in ent.items()), reverse=True)[:cfg["link_k"]]
        seeds += [[e, x] for x, e in w if x > 0]
    pr = db.query("CALL vector.search('Passage', 'emb', $q, $k) YIELD node, score RETURN id(node), score", q=qv, k=cfg.get("seed_pool", 200)).rows
    if pr:
        seeds += [[p, cfg["passage_weight"] * s] for (p, _), s in zip(pr, minmax([r[1] for r in pr])) if s > 0]
    if not seeds:
        return []
    return [r[0] for r in db.query(
        "CALL graph.ppr($seeds, {label: 'Passage', limit: $k, types: ['MENTIONS', 'REL', 'SAME_AS'], weight: 'w', alpha: $alpha}) YIELD node RETURN node.pid",
        seeds=seeds, k=k, alpha=cfg.get("alpha", 0.5)).rows]


def E(eps=None, **kw):
    c = {"mode": "engine", "fact_k": 5, "link_k": 5, "passage_weight": 0.05, **kw}
    if eps:
        c["ppr"] = {"eps": eps}
    return c


CONFIGS = {
    "bm25": {"mode": "bm25"},
    "dense": {"mode": "dense"},
    "dense_ef40": {"mode": "dense", "ef": 40}, "dense_exact": {"mode": "dense", "ef": 1000000},
    "hipporag2": {"mode": "graph", "fact_k": 5, "link_k": 5, "passage_weight": 0.05},
    "graph": {"mode": "graph", "fact_k": 10, "link_k": 5, "passage_weight": 0.05},
    "one_call": {"mode": "one"},
    "engine": E(),
    "engine_eps6": E(1e-6), "engine_eps5": E(1e-5), "engine_eps4": E(1e-4),
    "engine_f10": E(fact_k=10), "engine_pool50": E(seed_pool=50),
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dataset")
    ap.add_argument("--quipu", type=Path, required=True)
    ap.add_argument("--data", type=Path, required=True)
    ap.add_argument("--bin", default=str(HERE.parent / "target" / "release" / "awana"))
    ap.add_argument("--n", type=int, default=1000)
    ap.add_argument("--configs", default="bm25,dense,hipporag2,graph,one_call")
    ap.add_argument("--out", type=Path, default=None)
    ap.add_argument("--queries", type=Path, default=None, help="question vectors (.npy), when they are not in the embedding cache")
    ap.add_argument("--dump-queries", type=Path, default=None, help="save the question vectors (.npy) for other harnesses")
    a = ap.parse_args()

    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    fresh = not (a.data / "tenants" / a.dataset).exists()
    proc = subprocess.Popen([a.bin, "serve", "--data", str(a.data), "--port", str(port)], env={**os.environ, "AWANA_ADMIN_KEY": "bench"})
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.2).close(); break
            except OSError:
                time.sleep(0.05)
        admin = Admin(f"http://127.0.0.1:{port}", "bench", timeout=3600)
        d = load_inputs(a.dataset, a.quipu, a.n, a.queries)
        print(f"{a.dataset}: {len(d['pids'])} passages, {len(d['ekeys'])} entities, {len(d['facts'])} facts, {len(d['qs'])} questions", flush=True)
        if a.dump_queries and d["qvec"] is not None:
            np.save(a.dump_queries, d["qvec"])
        report = {"dataset": a.dataset, "embedder": "BAAI/bge-base-en-v1.5", "idle_rss_mb": round(rss_mb(proc.pid), 1)}
        if a.out and a.out.exists():  # an evaluation of a graph built earlier keeps that build's numbers
            report.update({k: v for k, v in json.loads(a.out.read_text()).items() if k in ("build_s", "idle_rss_mb")})
        if fresh:
            admin.create_tenant(a.dataset)
        db = admin.connect(a.dataset)
        if fresh:
            report["build_s"] = round(build(db, d, proc), 1)
        report["stats"] = db.stats()
        report["disk_mb"] = round(sum(f.stat().st_size for f in (a.data / "tenants" / a.dataset).rglob("*") if f.is_file()) / 2**20, 1)
        report["configs"] = {}
        if d["qvec"] is None:
            print("  the question embeddings are not in the cache yet: built, not evaluated", flush=True)
        for name in (a.configs.split(",") if d["qvec"] is not None else []):
            cfg, hit, lat = CONFIGS[name], {2: 0.0, 5: 0.0}, []
            for q, qv in zip(d["qs"], d["qvec"]):
                qv = [float(x) for x in qv]
                t = time.perf_counter()
                got = retrieve(db, cfg, q["question"], qv)
                lat.append((time.perf_counter() - t) * 1000)
                for k in hit:
                    hit[k] += len(set(got[:k]) & set(q["gold"])) / max(1, len(q["gold"]))
            lat.sort()
            report["configs"][name] = {"recall@2": round(100 * hit[2] / len(d["qs"]), 1), "recall@5": round(100 * hit[5] / len(d["qs"]), 1),
                                       "p50_ms": round(statistics.median(lat), 2), "p95_ms": round(lat[int(len(lat) * 0.95)], 2), "n": len(d["qs"])}
            print(f"  {name:10} {report['configs'][name]}", flush=True)
        report["serving_rss_mb"] = round(rss_mb(proc.pid), 1)
        print(json.dumps(report, indent=1))
        if a.out:
            a.out.write_text(json.dumps(report, indent=1))
    finally:
        proc.terminate()
        proc.wait()


if __name__ == "__main__":
    main()
