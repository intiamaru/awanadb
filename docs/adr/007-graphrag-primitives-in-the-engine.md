# ADR-007: Vector search, text search and personalized PageRank live inside the engine

**Date:** 2026-12-05 · **Status:** accepted

## Context
The retrieval designs with the best published multi-hop recall (HippoRAG 2 and its family) do
three things per question: find seed nodes by embedding or text, spread their relevance over
the graph with personalized PageRank, and rank passages. Systems built on a general graph
database run those as separate round trips to separate stores, or as whole-graph iterations.

## Decision
- **Vector index**: HNSW (M 16, build width 128, cosine) stored flat in the segment and searched
  in place from the memory map. New rows are searched exactly until the next checkpoint adds them to the graph.
- **Text index**: BM25 postings in the segment.
- **Personalized PageRank**: forward push. Work is proportional to the neighbourhood that
  receives rank, not to the graph. Edge types, direction and a weight property are options.
- All three are procedures usable inside Cypher (`vector.search`, `text.search`, `graph.ppr`),
  and `graph.retrieve` chains them in one call: seeds from vector and text hits, seeds reached
  through linking nodes (`link`: facts that point at entities, as in HippoRAG 2), PageRank, top nodes of a label.

## Consequences
- A retrieval is one request to one process over one consistent snapshot.
- A full retrieval (fact search, passage search, PageRank, ranking) takes single-digit milliseconds on a
  graph of 145,000 nodes, where the same pipeline in SQL takes about two seconds (`bench/RESULTS.md`).
- The PageRank threshold (`eps`, default 1e-6) trades time for exactness; on the benchmark 1e-5 costs 0.1 points of recall and halves the time.
- The default search width is 256, not the usual 40–64. In multi-hop retrieval the passages a question
  needs sit in different regions of the vector space, and a narrow search settles in one region: on
  2WikiMultihopQA, dense recall@5 is 63.6 at width 40, 66.6 at 64, 71.0 at 256 and 71.4 exhaustive.
- Embeddings are computed by the caller; the engine stores and searches vectors, it does not run models.
- HNSW is rebuilt incrementally only at checkpoint; a tenant that never checkpoints searches its recent rows by scan.
