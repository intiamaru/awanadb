# Running the benchmarks

Results of the last run: [RESULTS.md](RESULTS.md). Everything below reproduces them.

## Query latency (social graph)

```sh
cargo build --release
python3 bench/gen_social.py /tmp/social                 # CSV files: 100k people, 2.34M follows
python3 -c "import sys; sys.path.insert(0, 'bench'); import json, queries; json.dump(queries.workload(), open('/tmp/q.json', 'w'))"

# awanadb, in process
./target/release/awana import social --data /tmp/awana-bench \
  --nodes Person=/tmp/social/person.csv,City=/tmp/social/city.csv,Interest=/tmp/social/interest.csv \
  --edges FOLLOWS:Person:Person=/tmp/social/follows.csv,LIVES_IN:Person:City=/tmp/social/lives_in.csv,HAS_INTEREST:Person:Interest=/tmp/social/has_interest.csv
./target/release/awana bench social /tmp/q.json --data /tmp/awana-bench > bench/out/awana.json

# the others (python -m venv bench/.venv; pip install kuzu real_ladybug neo4j falkordb)
python bench/run_engines.py awana-http /tmp/social bench/out/awana-http.json
python bench/run_engines.py kuzu       /tmp/social bench/out/kuzu.json
python bench/run_engines.py ladybug    /tmp/social bench/out/ladybug.json    # separate process from kuzu

docker run -d --name awana-bench-neo4j -p 127.0.0.1:7688:7687 -e NEO4J_AUTH=neo4j/benchbench \
  -e NEO4J_server_memory_heap_max__size=2G neo4j:5-community
python bench/run_engines.py neo4j /tmp/social bench/out/neo4j.json

docker run -d --name awana-bench-falkordb -p 127.0.0.1:6390:6379 falkordb/falkordb:latest
python bench/run_engines.py falkordb /tmp/social bench/out/falkordb.json

python bench/report.py                                    # writes bench/RESULTS.md
```

The queries are in `bench/queries.py`: the same Cypher for every engine, except shortest
path, where Kuzu and FalkorDB have their own syntax.

## Retrieval (GraphRAG)

`bench/graphrag.py` needs three inputs that this repository does not contain: the HippoRAG 2
question splits and corpora, an LLM extraction of entities and facts for every passage, and
embeddings. It reads them from a checkout of [quipu](https://github.com/intiamaru/quipu),
whose benchmark downloads the splits and caches the extraction and the embeddings
(`bench/data`, `bench/cache`).

```sh
python bench/graphrag.py 2wikimultihopqa --quipu ../quipu --data /tmp/awana-rag \
  --out bench/out/graphrag_2wikimultihopqa.json
```

The script starts the server, builds the graph over HTTP, links synonym entities with
`vector.search`, and evaluates each retrieval design on the 1,000 questions.
