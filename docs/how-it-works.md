# How awanadb works

```
 client ── HTTP/JSON ──▶ awana server ──▶ Database ──▶ tenant "acme"  ──▶ graph.seg  (mmap, immutable)
                                              │                          graph.wal  (log)
                                              │                          delta      (memory)
                                              └──────▶ tenant "globex" ──▶ ...
```

## A tenant
A tenant is a directory. Opening it maps `graph.seg` into memory and replays `graph.wal` into
the delta. Nothing is read until a query touches it; the operating system pages in what is used.
The server keeps the most recently used tenants open and closes the rest.

## The segment
One file, made of sections, with a JSON catalog in the footer:

- **Columns.** For each label, one column per property: integers, floats and booleans as fixed-width
  arrays with a null bitmap; strings as offsets + bytes; vectors as one flat float array;
  anything else as encoded values.
- **Adjacency.** For each (edge type, direction, node label): an offsets array and a neighbours
  array (CSR). The neighbours of a node are contiguous, sorted, and grouped by neighbour label.
  Edge properties are stored once, in outgoing order.
- **Indexes.** Hash and unique indexes (open addressing over a fixed hash function), HNSW
  graphs for vectors, BM25 postings for text.

A node id is `label << 40 | row`. Reading `n.age` is `column[row]`. Following an edge is
reading a slice.

## Writes
A statement runs against the delta: new nodes and edges, changed properties, deletions. On
commit, one checksummed record goes to the log. A failed statement rolls back by rebuilding
the delta from the log. A checkpoint merges segment and delta into a new file and renames it into
place; a crash at any point leaves either the old segment with its log or the new one.

## Queries
1. **Parse** to an AST with every variable resolved to a slot of a fixed-width row.
2. **Plan**: choose the start node by cost (unique index, hash index, smallest label), order
   the expansions from it, attach each `WHERE` condition to the first step that can check it.
3. **Execute** depth-first, streaming rows into a sink. Aggregations keep only their groups.
   When rows are only counted, end-of-path expansions are replaced by stored degrees.

## Retrieval
`graph.retrieve` runs in one pass over one snapshot:

1. vector search (HNSW over the mapped vectors) and/or text search (BM25) give scored hits;
2. `link` turns hits on linking nodes (facts) into weighted seed nodes (entities);
3. personalized PageRank spreads the seed weights over the chosen edge types by forward push,
   touching only the neighbourhood that receives rank;
4. the best nodes of the requested label come back.
