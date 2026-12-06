# Limits and known gaps (0.1)

Stated plainly, so nobody finds them in production.

## Data model
- A node has exactly one label.
- Two edges of the same type between the same two nodes are told apart only by their
  properties. `DELETE` on one of several identical parallel edges removes all of them.
- Changing a property of an edge rewrites the edge (delete + add).
- No temporal or spatial types. Store timestamps as integers or ISO strings.

## Query language
- See "Not supported yet" in [cypher.md](cypher.md): no list comprehensions, pattern predicates,
  `UNION`, `FOREACH`, subqueries or regular expressions.
- No multi-request transactions. One statement, or one HTTP batch, is one transaction.
- A query is stopped after 30 seconds. There is no memory limit per query yet.

## Storage
- A checkpoint rewrites the tenant's whole segment and holds its write lock. Readers of other
  tenants are not affected. Sized for tenants up to a few gigabytes.
- Writes since the last checkpoint live in memory (and in the log). The server checkpoints a
  tenant on its own when its log passes 64 MB. A bulk load needs memory in
  proportion to the load: about 1.6 GB at peak for 500,000 nodes and 13.7 million edges.
- One writer at a time per tenant. Many readers.
- Vector and text indexes cover new rows after the next checkpoint; until then new rows are
  searched by scan, so results stay correct and get slower as unindexed rows pile up.
- No replication, no online backup command. A tenant is a directory: copy it after a checkpoint.

## Server
- No TLS; put a reverse proxy in front.
- Node ids are exact in JavaScript while a tenant has fewer than 8192 labels.
- Vectors travel as JSON arrays.

## Tested scale
- 500,000 nodes and 13.7 million edges per tenant in the query benchmark; 290,000 nodes with
  768-dimension vectors in the retrieval benchmark. Larger sizes should work and are not measured yet.
- Durable single-statement commits run at a few hundred per second on a laptop SSD (one disk sync
  each); batch the writes (`UNWIND`) for bulk work.
- After large aggregations the server keeps the memory it allocated instead of returning it to the system.
