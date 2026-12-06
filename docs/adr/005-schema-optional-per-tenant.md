# ADR-005: Schema is per tenant and optional

**Date:** 2026-12-05 · **Status:** accepted

## Context
Users bring their own graph shapes. Some want to start writing with no declarations (LLM
extraction pipelines produce new edge types on the fly); others want the database to reject
anything outside an ontology.

## Decision
Each tenant has a catalog. By default a label, edge type or property is created the first time
it is written, and columns take the type of their values (falling back to a mixed column).
A tenant can declare a label or edge type with property types, required properties and allowed
endpoints, and mark it `strict`; writes that break the declaration fail with a `schema` error.
Indexes are part of the catalog: hash, unique, vector (HNSW) and text (BM25).

## Consequences
- Zero setup for exploration; the same engine enforces an ontology when one is declared.
- Vectors are a property type (`VECTOR(n)`), stored as flat float columns.
- The catalog travels inside the segment, so a tenant directory is self-contained.
