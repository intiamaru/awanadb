# awanadb

**A graph database where every customer gets their own graph.**

awanadb is an open-source graph database written in Rust. Each tenant is its own graph with
its own schema and indexes; a tenant nobody is querying uses no memory; vector search, text
search and personalized PageRank run inside the engine, so a GraphRAG retrieval is one call.

- **Multi-tenant by construction.** A tenant is a directory. Isolation, per-tenant schema,
  quotas, backup and deletion all follow from that.
- **Small.** The server is one 1.5 MB binary that idles under 3 MB of memory.
- **Fast where applications are.** Point lookups and traversals cost what they touch:
  microseconds in process, a fraction of a millisecond over HTTP.
- **Built for GraphRAG.** HNSW vectors, BM25 text and PageRank as Cypher procedures, and
  `graph.retrieve`, which chains them.
- **Cypher.** A documented subset; unsupported syntax fails instead of running with another meaning.

Version 0.1 is new. Read [what it does not do](docs/limits.md) before relying on it.

*Awana* is Quechua for loom: every weaver works their own cloth on the same kind of frame.

## Quickstart

```sh
cargo build --release          # produces target/release/awana
export AWANA_ADMIN_KEY=change-me
./target/release/awana serve --data ./data
```

```sh
KEY=$(curl -s localhost:7474/v1/tenants -H "Authorization: Bearer $AWANA_ADMIN_KEY" \
        -d '{"name": "acme"}' | jq -r .key)

curl -s localhost:7474/v1/t/acme/query -H "Authorization: Bearer $KEY" -d '{
  "query": "CREATE (a:Person {name: $n})-[:KNOWS]->(:Person {name: \"Bea\"})",
  "params": {"n": "Ana"}}'

curl -s localhost:7474/v1/t/acme/query -H "Authorization: Bearer $KEY" \
  -d '{"query": "MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name"}'
```

### Python

```python
from awanadb import Admin

admin = Admin("http://localhost:7474", key="change-me")
admin.create_tenant("acme")
db = admin.connect("acme")

db.query("CREATE VECTOR INDEX ON :Chunk(emb)")
db.query("UNWIND $rows AS r CREATE (c:Chunk) SET c = r", rows=[
    {"id": 1, "text": "Cusco was the Inca capital", "emb": [1, 0, 0]},
    {"id": 2, "text": "Lima is on the coast", "emb": [0, 1, 0]},
])
print(db.vector_search("Chunk", "emb", [0.9, 0.1, 0], k=1, returning="node.text").rows)
```

### TypeScript

```ts
import { Admin } from "awanadb";

const admin = new Admin({ url: "http://localhost:7474", key: "change-me" });
await admin.createTenant("acme");
const db = admin.connect("acme");
await db.query("CREATE (:Person {name: $name})", { name: "Ana" });
console.log((await db.query("MATCH (p:Person) RETURN p.name AS name")).records());
```

### Rust (embedded, no server)

```rust
use awanadb::{Graph, Options, Params};

let mut g = Graph::open("./acme", Options::default())?;
g.query("CREATE (:Person {name: 'Ana'})-[:KNOWS]->(:Person {name: 'Bea'})", &Params::default())?;
let r = g.query("MATCH (a)-[:KNOWS]->(b) RETURN a.name, b.name", &Params::default())?;
```

The clients live in [`sdk/python`](sdk/python) and [`sdk/typescript`](sdk/typescript); both are
single files with no dependencies. They are not on PyPI or npm yet.

## GraphRAG in one call

```cypher
CALL graph.retrieve({
  label: 'Passage', limit: 5,
  link:   {label: 'Fact', property: 'emb', k: 5, via: 'ABOUT', keep: 5, rarity: 'MENTIONS'},
  vector: {property: 'emb', value: $question, k: 200, weight: 0.05, scores: true},
  types: ['MENTIONS', 'REL', 'SAME_AS'], weight: 'w'
}) YIELD node, score RETURN node.text, score
```

The facts nearest to the question name the entities to start from, passages add a little
weight of their own, and personalized PageRank ranks the passages: the HippoRAG 2 pipeline,
inside the database. You bring the embeddings and the extracted facts; awanadb stores, indexes
and searches them.

## Benchmarks

Full tables, scripts and caveats: [bench/RESULTS.md](bench/RESULTS.md). One laptop, small graphs.

<!-- bench:start -->
**Query latency**, 100,000 people and 2.34 million edges, median ms:

| | awanadb (in process) | awanadb (HTTP) | Kuzu | Neo4j | FalkorDB |
|---|---:|---:|---:|---:|---:|
| Point lookup by key | **0.003** | 0.061 | 1.56 | 0.91 | 0.34 |
| Who a person follows | **0.005** | 0.065 | 0.93 | 1.41 | 0.38 |
| Count 3-hop paths from a person | **0.045** | 0.11 | 7.17 | 6.70 | 0.69 |
| Shortest path | **0.28** | 0.35 | 2.69 | 1.47 | 0.43 |
| Count every 2-hop path (55.9 M) | 2.97 | **2.35** | 5.60 | 6996 | 1434 |
| Top 3 most followed | 45.3 | **42.7** | 110 | 646 | 553 |
| People aged 30–40 by country | 4.64 | 4.51 | **2.95** | 36.2 | 8.18 |

awanadb is the fastest on 13 of the 14 queries of the benchmark; the last row is one it loses.

**2,000 small tenants**: awanadb uses 17 MB of memory (FalkorDB: 360 MB), 55 MB of disk, restarts in 30 ms, and answers the first query on a closed tenant in 0.395 ms.

**GraphRAG retrieval** on the HippoRAG 2 splits (recall@5, bge-base embeddings, no LLM at question time):

| | awanadb, one call | p50 | quipu (Postgres), same data | p50 | dense only (awanadb) |
|---|---:|---:|---:|---:|---:|
| 2wikimultihopqa | **83.3** | 5.42 ms | 77.2 | 1,354 ms | 71.0 |
| hotpotqa | **90.7** | 5.95 ms | — | 1,308 ms | 88.2 |
| musique | **60.5** | 6.22 ms | 57.4 | 1,260 ms | 53.8 |
<!-- bench:end -->

## How it works

```
 client ── HTTP/JSON ──▶ awana ──▶ tenant "acme"   ──▶ graph.seg  immutable, memory-mapped:
                              │                                   typed columns, CSR adjacency, indexes
                              │                        graph.wal  one checksummed record per transaction
                              │                        delta      writes since the last checkpoint (memory)
                              └──▶ tenant "globex" ──▶ ...        (closed when idle)
```

- A node id is its label and its row, so reading a property is an array access and following
  an edge is reading a slice: no index lookup per hop.
- Writes go to the delta and the log. A checkpoint merges them into a new segment and renames it into place.
- Queries are planned from the cheapest start node and executed as a streaming depth-first
  search. When rows are only counted, the ends of a path are counted from stored degrees.

More: [docs/how-it-works.md](docs/how-it-works.md) and the decision records in [docs/adr](docs/adr).

## Documentation

- [Cypher reference](docs/cypher.md): what is supported, procedures, indexes
- [HTTP API](docs/http-api.md)
- [Limits and known gaps](docs/limits.md)
- [Benchmarks](bench/RESULTS.md) and how to rerun them ([bench/README.md](bench/README.md))

## Command line

```
awana serve  --data DIR [--bind 127.0.0.1] [--port 7474] [--threads 8] [--max-open 256]
awana tenant create NAME --data DIR [--max-nodes N] [--max-edges N] [--max-bytes N]
awana tenant list|drop ...
awana query TENANT 'CYPHER' --data DIR [--params '{"k": 1}']
awana import TENANT --data DIR --nodes Label=file.csv[,...] --edges TYPE:From:To=file.csv[,...]
awana bench TENANT queries.json --data DIR
```

## Development

```sh
cargo test                                             # engine: storage, Cypher, retrieval, tenants
python -m unittest discover sdk/python/tests           # Python client against a real server
(cd sdk/typescript && npm install && npm test)         # TypeScript client against a real server
```

## License

Apache-2.0.
