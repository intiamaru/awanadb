# ADR-002: A tenant is a directory with its own graph, schema and indexes

**Date:** 2026-12-05 · **Status:** accepted

## Context
Multi-tenant graph products usually share one store and filter by a tenant column or a label
prefix. One missing filter leaks data, tenants share one schema, and a large tenant slows the
small ones. Graph databases that do offer separate databases (Neo4j Enterprise) carry tens of
megabytes of fixed cost for each one.

## Decision
Each tenant is one directory: `graph.seg` (immutable segment), `graph.wal` (log) and
`tenant.json` (key hash and quotas). It has its own catalog of labels, edge types, properties,
schema rules and indexes. The server opens a tenant on first use, keeps at most `max_open`
tenants open and closes the least recently used. A closed tenant costs no memory.

## Consequences
- Isolation holds by construction: a query runs against one tenant's files and has no way to name another.
- Each tenant has its own schema, quotas (nodes, edges, bytes) and API key.
- Backup, export, move and delete are file operations on one directory.
- Opening a tenant maps one file and replays its log; an empty tenant uses a few kilobytes.
- A query across tenants is not possible. That is the intent.
- Many open tenants mean many memory maps and file descriptors; `max_open` bounds both.
