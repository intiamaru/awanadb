# Cypher in awanadb

awanadb runs a subset of openCypher. This page lists what is supported; anything else fails
with a `syntax` error instead of running with another meaning.

## Reading

```cypher
MATCH (p:Person {city: "Cusco"})-[:FOLLOWS]->(q:Person)
WHERE q.age >= 30 AND q.name STARTS WITH "A"
RETURN q.name AS name, q.age
ORDER BY q.age DESC SKIP 10 LIMIT 5
```

- `MATCH`, `OPTIONAL MATCH`, several comma-separated patterns, `WHERE`.
- Directions `-[]->`, `<-[]-`, `-[]-`; several types `[:A|B]`; properties on nodes and edges.
- Variable length `-[:FOLLOWS*1..3]->` and `shortestPath((a)-[:FOLLOWS*..6]->(b))`.
- `WITH` (with `WHERE`, `ORDER BY`, `SKIP`, `LIMIT`), `UNWIND`, `RETURN DISTINCT`.
- Aggregates: `count(*)`, `count(x)`, `count(DISTINCT x)`, `sum`, `avg`, `min`, `max`, `collect`.
- Parameters: `$name`.

An edge is used at most once in a match, as in Cypher.

## Writing

```cypher
MERGE (p:Person {email: $email})
  ON CREATE SET p.created = $now
  ON MATCH  SET p.seen = $now
WITH p
MATCH (c:City {name: $city})
CREATE (p)-[:LIVES_IN {since: 2024}]->(c)
```

- `CREATE`, `MERGE` (`ON CREATE SET`, `ON MATCH SET`), `SET n.p = v`, `SET n = {map}`, `SET n += {map}`,
  `REMOVE n.p`, `DELETE`, `DETACH DELETE`.
- One statement is one transaction. Over HTTP, a batch of statements is one transaction.
- Bulk writes: `UNWIND $rows AS r CREATE (:Label {id: r.id, ...})`.

## Expressions

- Arithmetic `+ - * / % ^`, comparison, `AND OR XOR NOT`, `IN`, `IS NULL`, `IS NOT NULL`,
  `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `CASE WHEN ... THEN ... ELSE ... END`.
- Lists `[1, 2]`, indexing `l[0]`, maps `{a: 1}`, property access.
- Functions: `id`, `label`, `labels`, `type`, `startNode`, `endNode`, `properties`, `keys`,
  `degree`, `outDegree`, `inDegree`, `size`, `length`, `nodes`, `relationships`, `head`, `last`,
  `range`, `coalesce`, `exists`, `toLower`, `toUpper`, `trim`, `substring`, `toString`,
  `toInteger`, `toFloat`, `abs`, `round`, `floor`, `ceil`, `sqrt`, `log`, `exp`.

## Schema and indexes

```cypher
CREATE INDEX ON :Person(city)          -- equality lookups
CREATE UNIQUE INDEX ON :Person(email)  -- equality lookups + uniqueness
CREATE VECTOR INDEX ON :Chunk(emb)     -- nearest neighbours (cosine)
CREATE TEXT INDEX ON :Chunk(text)      -- BM25
CHECKPOINT
```

Property types for declared schemas: `BOOL`, `INT`, `FLOAT`, `STRING`, `LIST`, `MAP`,
`VECTOR(n)`, `ANY`. Declarations go through `PUT /schema` (see [http-api.md](http-api.md)).

## Procedures

| Call | Yields | What it does |
|---|---|---|
| `vector.search(label, property, vector, k [, ef])` | `node, score` | nearest nodes by cosine similarity; `ef` is the search width (default 256, or 4 × k if larger) |
| `text.search(label, property, query, k)` | `node, score` | best BM25 matches |
| `graph.ppr(seeds, {options})` | `node, score` | personalized PageRank from the seeds |
| `graph.retrieve({options})` | `node, score` | vector + text seeds, PageRank, top nodes of a label |
| `db.labels()`, `db.types()`, `db.propertyKeys()` | names and counts | what the tenant contains |
| `db.stats()`, `db.schema()` | one map | sizes; the catalog |

`graph.ppr` seeds are nodes, node ids, or `[node, weight]` pairs. Options: `alpha` (restart
probability, default 0.5), `eps` (residual threshold, default 1e-6; larger is faster and less exact), `direction` (`out`, `in`, `both`; default `both`), `types` (edge
types to follow), `weight` (edge property used as weight), `label` (return only this label),
`limit`, `max_work`.

`graph.retrieve` options: `label` (required), `vector: {property, value, k, weight, scores, ef}`,
`text: {property, query, k, weight, scores}`, `link`, `seeds`, `limit`, `ppr: false` to skip
PageRank, and the `graph.ppr` options. Vector and text hits are fused by rank; with
`scores: true` a hit weighs `weight` × its score scaled to 0..1 within its list.

`link: {label, property, value, k, via, keep, rarity, ef}` finds seeds through linking nodes. The
`k` nodes of `label` nearest to the vector (default: the one in `vector`) pass their scaled
score to their neighbours over `via` edges; a neighbour's weight is the mean of what it
received divided by its number of `rarity` edges; the best `keep` neighbours become seeds.
With facts that point at entities this is HippoRAG 2's retrieval in one call:

```cypher
CALL graph.retrieve({
  label: 'Passage', limit: 5,
  link:   {label: 'Fact', property: 'emb', k: 5, via: 'ABOUT', keep: 5, rarity: 'MENTIONS'},
  vector: {property: 'emb', value: $q, k: 200, weight: 0.05, scores: true},
  types: ['MENTIONS', 'REL', 'SAME_AS'], weight: 'w'
}) YIELD node, score RETURN node.pid, score
```

```cypher
CALL vector.search('Fact', 'emb', $q, 5) YIELD node, score
MATCH (node)-[:ABOUT]->(e:Entity)
RETURN e.name, max(score) AS s ORDER BY s DESC
```

## Not supported yet

List comprehensions, pattern predicates in `WHERE` (`WHERE (a)-->(b)`), `UNION`, `FOREACH`,
`CALL { subquery }`, `EXISTS { }`, regular expressions (`=~`), several labels on one node, temporal and spatial types.
