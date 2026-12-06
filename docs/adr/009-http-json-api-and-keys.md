# ADR-009: HTTP + JSON API, one key per tenant

**Date:** 2026-12-06 · **Status:** accepted

## Context
The engine should be usable from any language without a driver project per language, and from
edge runtimes that only have `fetch`.

## Decision
The server speaks HTTP with JSON bodies: `POST /v1/t/{tenant}/query` and `/batch`, schema,
stats and checkpoint endpoints, and admin endpoints for tenants. Each tenant has an API key;
only its SHA-256 is stored. An admin key from the environment can manage tenants and act on
any of them. A statement, or a batch of statements, is one atomic transaction. The Python and
TypeScript clients are single files with no dependencies.

## Consequences
- Any HTTP client is a driver. `curl` is enough to use the database.
- JSON costs more than a binary protocol for large vector payloads; at 768 dimensions a query
  vector is about 8 KB. A binary encoding for vectors can be added without changing the model.
- There are no multi-request transactions. Work that must be atomic goes in one batch.
- TLS is left to a reverse proxy.
