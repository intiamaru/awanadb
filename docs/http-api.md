# HTTP API

All bodies are JSON. Every request carries `Authorization: Bearer <key>`: a tenant's key for
`/v1/t/{tenant}/...`, the admin key (`AWANA_ADMIN_KEY`) for `/v1/tenants`. The admin key also
works on any tenant.

| Method | Path | Body | Answer |
|---|---|---|---|
| GET | `/health` | | `{ok, version, open_tenants}` (no key needed) |
| POST | `/v1/tenants` | `{name, max_nodes?, max_edges?, max_bytes?}` | `{tenant, key}`; the key is shown only here |
| GET | `/v1/tenants` | | `{tenants: [...]}` |
| DELETE | `/v1/tenants/{name}` | | `{dropped}` |
| POST | `/v1/t/{tenant}/query` | `{query, params?}` | `{columns, rows, stats, ms}` |
| POST | `/v1/t/{tenant}/batch` | `{statements: [{query, params?}, ...]}` | `{results: [...]}`; all or nothing |
| GET | `/v1/t/{tenant}/schema` | | the tenant's labels, edge types, properties and indexes |
| PUT | `/v1/t/{tenant}/schema` | `{nodes: [...], edges: [...]}` | the new schema |
| GET | `/v1/t/{tenant}/stats` | | node and edge counts, bytes, pending writes |
| POST | `/v1/t/{tenant}/checkpoint` | | `{ok}` |

## Values

| Cypher | JSON |
|---|---|
| integer, float, string, boolean, null | the same |
| list, map | array, object |
| vector | array of numbers |
| node | `{"_id": 123, "_label": "Person", ...properties}` |
| edge | `{"_type": "KNOWS", "_src": 1, "_dst": 2, ...properties}` |

`id(n)` returns the number in `_id`. Procedures that take nodes (`graph.ppr` seeds) accept those numbers.
An id stays below 2^53 (exact in JavaScript) while a tenant has fewer than 8192 labels.

## Errors

A failed request answers with a 4xx or 5xx status and `{"error": {"kind", "message"}}`.

| kind | status | meaning |
|---|---|---|
| `syntax` | 400 | the statement does not parse |
| `query` | 400 | the statement is valid Cypher but cannot run (unknown procedure, wrong argument) |
| `schema` | 400 | a write breaks the tenant's schema or a unique index |
| `quota` | 403 | the tenant reached its node, edge or byte limit |
| `auth` | 401 | missing or wrong key |
| `not_found` | 404 | no such tenant |
| `request` | 400 | the body is not what the endpoint expects |
| `io`, `corrupt` | 500 | the server could not read or write its files |

## Example

```sh
export AWANA_ADMIN_KEY=change-me
awana serve --data ./data &

KEY=$(curl -s localhost:7474/v1/tenants -H "Authorization: Bearer $AWANA_ADMIN_KEY" \
        -d '{"name": "demo"}' | jq -r .key)

curl -s localhost:7474/v1/t/demo/query -H "Authorization: Bearer $KEY" \
  -d '{"query": "CREATE (a:Person {name: $n})-[:KNOWS]->(b:Person {name: \"Bea\"})", "params": {"n": "Ana"}}'

curl -s localhost:7474/v1/t/demo/query -H "Authorization: Bearer $KEY" \
  -d '{"query": "MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name"}'
```
