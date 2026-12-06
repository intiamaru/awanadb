# Benchmarks

Everything here runs with the scripts in this directory. Read the conditions before the numbers.

## Conditions

- One laptop: Apple M-series, 16 GB of memory, macOS. Not a server.
- Timings were taken while the machine ran nothing else heavy (a long job was paused for each measurement).
- awanadb and Kuzu/LadybugDB run on the host. Neo4j and FalkorDB run in Docker (a Linux VM on macOS), which costs them some speed.
- "in process" means the engine is a library inside the benchmark program: no socket, no JSON. Kuzu and LadybugDB are measured that way too, through their Python packages. "HTTP" is awanadb as a server, comparable with Neo4j (Bolt) and FalkorDB (Redis protocol).
- Each query runs several times; the table shows the median. Queries marked ×N run with N different parameters.
- Default settings for every engine, except Neo4j's heap (2 GB).
- Small graphs. Nothing here says how any engine behaves at a billion edges.

## Query latency: social graph

100,000 people, 2.34 million `FOLLOWS` edges, cities and interests (`bench/gen_social.py`). Median milliseconds; lower is better.

| Query | awanadb (in process) | awanadb (HTTP) | Kuzu | LadybugDB | Neo4j | FalkorDB |
|---|---:|---:|---:|---:|---:|---:|
| q1 top-3 most followed | 56.3 | **42.7** | 110 | 104 | 646 | 553 |
| q2 city of the most followed | 35.2 | **31.1** | 147 | 149 | 636 | 484 |
| q3 youngest cities of a country | **2.47** | 2.53 | 11.7 | 11.4 | 20.3 | 20.5 |
| q4 people aged 30-40 by country | 4.52 | 4.51 | **2.95** | 3.16 | 36.2 | 8.18 |
| q5 women with an interest in a city | **0.78** | 0.82 | 6.93 | 6.96 | 74.8 | 2.94 |
| q6 cities with most women with an interest | **0.66** | 0.73 | 6.70 | 6.66 | 14.7 | 2.62 |
| q7 count all 2-hop follow paths | 3.81 | **2.35** | 5.60 | 6.12 | 6996 | 1434 |
| q8 count filtered 2-hop follow paths | 28.1 | **20.7** | 55.3 | 56.9 | 4435 | 1173 |
| q9 point lookup by key (x1000) | **0.003** | 0.061 | 1.56 | 1.56 | 0.91 | 0.34 |
| q10 who a person follows (x1000) | **0.005** | 0.065 | 0.93 | 0.96 | 1.41 | 0.38 |
| q11 followers of a person (x200) | **0.004** | 0.063 | 0.34 | 0.36 | 0.79 | 0.33 |
| q12 distinct friends of friends (x200) | **0.030** | 0.092 | 2.23 | 2.40 | 0.98 | 0.36 |
| q13 count 3-hop paths from a person (x50) | **0.059** | 0.11 | 7.17 | 7.16 | 6.70 | 0.69 |
| q14 shortest follow path (x100) | **0.29** | 0.35 | 2.69 | 3.42 | 1.47 | 0.43 |

- awanadb (HTTP): same answers as awanadb on every query.
- Kuzu: answers differ on q10 (row order of ties or of unordered results).
- LadybugDB: answers differ on q10 (row order of ties or of unordered results).
- Neo4j: answers differ on q10 (row order of ties or of unordered results).
- FalkorDB: same answers as awanadb on every query.

### Load, disk and memory

| | Version | Load (s) | On disk (MB) | Memory after load (MB) | Memory after queries (MB) |
|---|---|---:|---:|---:|---:|
| awanadb (HTTP) | 0.1.0 | 1.16 | 52.9 | 2.1 | 189.7 |
| Kuzu | 0.11.3 | 0.64 | 49.2 | 391.1 | 401.6 |
| LadybugDB | 0.15.3 | 0.7 | 47.0 | 401.0 | 498.0 |
| Neo4j | 5.26.34 | 85.36 | 1459.3 | 1018.0 | 1151.0 |
| FalkorDB | 6.2.1 | 131.52 | 49.8 | 493.1 | 380.1 |

Load is each engine's fastest documented path that we could script: CSV import for awanadb and Kuzu/LadybugDB, batched `UNWIND` over the driver for Neo4j and FalkorDB (their offline bulk importers would be faster).
Memory is the process's resident memory for awanadb, peak resident memory of the benchmark process for the embedded engines, and the container's memory for the Docker engines.

## Many small tenants

2,000 tenants, each with its own graph of 200 nodes and 1,000 edges and an index on the key (`bench/tenants.py`). Then point traversals against tenants picked at random. awanadb keeps at most 256 tenants open (its default).

| | awanadb | FalkorDB |
|---|---:|---:|
| Memory with every tenant created (MB) | 16.6 | 360.4 |
| Memory per tenant (KB) | 8 | 185 |
| Disk (MB) | 55.1 | not measured |
| Server restart (s) | 0.03 | not measured |
| First query on each tenant, p50 / p99 (ms) | 0.395 / 1.23 | 0.426 / 1.683 |
| Query on a random tenant, p50 / p99 (ms) | 0.125 / 0.161 | 0.342 / 1.537 |
| Query on 200 busy tenants, p50 / p99 (ms) | 0.061 / 0.072 | 0.348 / 1.428 |

- For awanadb, the first query on a tenant includes opening it from disk: every one of those queries hits a closed tenant.
- awanadb's memory grows with the number of open tenants, not with the number of tenants. FalkorDB keeps every graph in memory, as it is designed to; its figure is the server's own `used_memory`.
- Neo4j Community has one user database, so this test cannot run on it; several databases need the Enterprise edition. Kuzu and LadybugDB are embedded, one database per directory, and leave tenancy to the application.

## Retrieval for GraphRAG

The 1,000-question splits and corpora of HippoRAG 2 (arXiv:2502.14802). Metric: recall@5, the share of a question's supporting passages found in the top 5.
Embeddings: `BAAI/bge-base-en-v1.5` (110 M parameters), computed beforehand. Entities and facts: extracted once by an LLM and cached; the same extraction feeds awanadb and quipu.
Latency is one retrieval, end to end over HTTP, one client, including sending the 768-number question vector as JSON.

### 2wikimultihopqa

143,703 nodes, 385,654 edges, three vector indexes (768 dimensions) and one text index. Build: 240.2 s over HTTP. On disk: 465.6 MB. Server memory while serving: 300.4 MB.

| Retrieval on awanadb | recall@2 | recall@5 | p50 ms | p95 ms |
|---|---:|---:|---:|---:|
| BM25 over passages (`text.search`) | 55.8 | 66.1 | 0.3 | 0.36 |
| Dense over passages (`vector.search`) | 59.6 | 66.6 | 0.39 | 0.44 |
| Passage seeds (vector + text) → PageRank | 58.6 | 70.5 | 3.68 | 4.48 |
| HippoRAG 2 pipeline, three calls from the client | 70.2 | 82.8 | 5.3 | 7.77 |
| **HippoRAG 2 pipeline, one `graph.retrieve` call** | 70.2 | 82.8 | 4.66 | 5.7 |
| same, `eps: 1e-5` | 70.1 | 82.7 | 1.94 | 2.29 |

| Same data and vectors on quipu (Postgres + pgvector, PageRank in plpgsql) | recall@5 | p50 ms | p95 ms |
|---|---:|---:|---:|
| hipporag2 | 77.2 | 1354.1 | 1980.9 |

quipu's recall is over the 1,000 questions; its latency is one client on the first 100 questions, with nothing else running, like awanadb's.

| Published (HippoRAG 2 paper, other models) | recall@5 |
|---|---:|
| BM25 | 65.3 |
| Contriever | 57.5 |
| NV-Embed-v2 (7B) | 76.5 |
| RAPTOR | 66.2 |
| HippoRAG | 90.4 |
| HippoRAG 2 | 90.4 |

Reading these honestly:

- The published HippoRAG 2 row uses a 7-billion-parameter embedder (NV-Embed-v2) and an LLM that filters facts for every question. The awanadb rows use a 110 M embedder and no LLM at question time. The gap to that row is the model, not the database; the comparison that isolates the engine is against quipu, which runs the same pipeline on the same vectors.
- Our BM25 row lands within a point of the published BM25 row, which says the data and the metric match the paper's.
- Search width matters more for multi-hop questions than usual: the passages a question needs sit in different regions of the vector space, and a narrow search settles in one. That is why awanadb's default width is 256. At width 40 awanadb's dense row matches quipu's, whose pgvector index searches at that width.
- The pipeline's lead over quipu is not explained by search width (at quipu's widths awanadb still scores 82.5 on 2WikiMultihopQA). quipu bounds PageRank to a neighbourhood of the seeds and awanadb runs it over the whole graph; we have not isolated how much of the difference that accounts for.
- Recall depends on the extraction and the embedder. The engine's part is doing the whole pipeline in milliseconds.

