# ADR-001: Rust, one static binary, no runtime

**Date:** 2026-12-05 · **Status:** accepted

## Context
The engine has to run next to an application on the smallest machine available, and answer
point queries in microseconds. The two candidates were Rust and Elixir.

- The hot paths are tight loops over memory-mapped arrays (adjacency lists, columns, vectors).
  They need control over layout and no garbage collector pauses.
- The BEAM gives excellent supervision and distribution, but its data model (immutable terms,
  per-process heaps) copies data that a storage engine must read in place. A BEAM engine would
  end up with its core in native code anyway (NIFs), which loses the BEAM's isolation.

## Decision
The engine is a Rust library (`awanadb`) with a thin HTTP server (`awana`). Few dependencies:
`memmap2`, `ahash`, `crc32fast`, `parking_lot` and `serde_json` in the engine; `tiny_http` and `sha2` in
the server. Parallel work uses scoped threads from `std`.

## Consequences
- The server is a 1.4 MB binary that idles at under 3 MB of memory.
- The library can be embedded (Rust today; Python and Node bindings can wrap the same crate).
- Clustering, which the BEAM would have given cheaply, has to be designed separately. Tenants
  are independent directories, so the first step is placing tenants on nodes, not sharding a graph.
