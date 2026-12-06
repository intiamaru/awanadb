# ADR-004: A node id is its label and its position; a node has one label

**Date:** 2026-12-05 · **Status:** accepted

## Context
Most graph databases give nodes an opaque id and look it up in an index to find the record.
That lookup is on the path of every hop of every traversal.

## Decision
A node id is 64 bits: the label in the upper 24, the row position within that label in the
lower 40. Reading a property is an array access into that label's column. Positions are stable:
a deleted node leaves a tombstone, and its position is not reused until the label is compacted.
A node has exactly one label.

## Consequences
- A hop needs no index lookup; neighbour lists hold ids that are already addresses.
- An adjacency list is split by neighbour label, so `(a:Person)-[:LIVES_IN]->(c:City)` reads only city neighbours.
- Counting the edges of a node toward one label is a subtraction of two offsets. The planner
  uses this to count paths without walking them (ADR-006).
- Multiple labels per node are not supported. Model them as a property or as an edge to a
  category node. This is the main difference from Neo4j's data model.
