# ADR-006: Cypher subset, compiled to slots, executed as a streaming depth-first search

**Date:** 2026-12-05 · **Status:** accepted

## Context
Cypher is what graph users and LLMs already write. A full implementation is large; most
workloads use a small core. Engines differ mainly in how they execute a pattern: Kuzu is
columnar and vectorized with factorized joins (best for scans over everything), Neo4j is a
tuple-at-a-time interpreter over a pointer store.

## Decision
- Supported: `MATCH`, `OPTIONAL MATCH`, `WHERE`, `UNWIND`, `WITH`, `RETURN` (`DISTINCT`,
  `ORDER BY`, `SKIP`, `LIMIT`, aggregates), `CREATE`, `MERGE` (`ON CREATE` / `ON MATCH`), `SET`,
  `REMOVE`, `DELETE`, `DETACH DELETE`, variable-length paths, `shortestPath`, `CALL` procedures,
  index and checkpoint statements, parameters.
- The parser resolves each variable to a slot in a fixed-width row; there are no name lookups at run time.
- The planner picks the cheapest start node (index seek, then smallest label), orders
  expansions from it and pushes each `WHERE` condition down to the first step where it can be checked.
- The executor walks the pattern depth-first and hands each complete row to a sink (projection,
  aggregation, write). No intermediate results are materialized.
- Counting uses stored degrees: when the rows of a pattern are only counted, expansions at the
  end of a path are not walked; their degree multiplies the count. A randomized test checks
  this against walked counts, including self-loops, deletions and mixed base/delta states.
- Aggregations over a label scan are split across threads.

## Consequences
- Point queries and traversals from a few start nodes cost what they touch: microseconds.
- Counting paths costs one pass over the middle nodes, not one visit per path.
- Whole-graph aggregations that must look at every edge are single-pass but row-at-a-time;
  a vectorized engine can still be faster on those (measured in `bench/RESULTS.md`).
- Not supported yet: list comprehensions, pattern predicates in `WHERE`, `UNION`, `FOREACH`,
  subqueries, multiple labels.
