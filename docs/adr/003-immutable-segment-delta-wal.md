# ADR-003: Immutable memory-mapped segment + in-memory delta + write-ahead log

**Date:** 2026-12-05 · **Status:** accepted

## Context
Graph reads are dominated by "the neighbours of this node". The fastest layout for that is
compressed sparse row (CSR): one contiguous, sorted list per node. CSR is expensive to update
in place. LSM trees and B-trees update cheaply but scatter a node's neighbours over pages
(the LiveGraph paper measures the cost of that for adjacency scans).

## Decision
- **Base segment**, immutable and memory-mapped: typed columns per label, and CSR adjacency per
  (edge type, direction, node label), with sorted neighbour lists. Edge properties are stored
  once, in outgoing order; the incoming list carries the position.
- **Delta**, in memory: nodes, edges, property changes and deletions made since the last checkpoint.
- **Log**: one checksummed record per transaction. A transaction is durable when its record is written.
- **Checkpoint**: merges base and delta into a new segment, renames it over the old one and
  empties the log. Recovery is: map the segment, replay the log.
- `bulk()` skips the log and ends with one checkpoint, for initial loads.

## Consequences
- Reads over the base touch memory in order, with no decoding and no locks.
- Reads merge base and delta; the delta is small between checkpoints.
- A crash loses nothing that was committed, and never leaves a half-written segment (rename is atomic).
- A checkpoint rewrites the whole segment and holds the tenant's write lock while it runs.
  That is right for tenants up to a few gigabytes. Larger tenants need several segments and
  background merges; the file format reserves room for that (segments are self-describing).
- The delta lives in memory until a checkpoint, so a bulk load needs memory in proportion to the load.
