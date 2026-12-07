# ADR-008: Every hash that reaches disk comes from a fixed function

**Date:** 2026-12-06 · **Status:** accepted

## Context
Hash indexes are stored in the segment. The first version hashed keys with the default hasher
of the `ahash` crate, which picks a random seed in each process. Everything passed in tests,
because tests build and read an index in one process. After a restart every indexed lookup
returned nothing: the stored positions had been computed with another seed.

## Decision
Hashes that are persisted use `StableHasher` (FNV-1a with a final mix), with no seed. A test
pins the hash of known values to constants, so a change of function fails the build. Hash
maps that live only in memory keep the fast seeded hasher.

## Consequences
- Indexes survive restarts and can be read by any build of the engine.
- Tests that cross a process boundary matter: the storage tests reopen files, and the SDK tests run against a real server process.
