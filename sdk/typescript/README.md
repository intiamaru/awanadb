# awanadb (TypeScript client)

Client for [awanadb](https://github.com/intiamaru/awanadb), the multi-tenant graph database.
One file, no dependencies, uses `fetch`: Node 18+, Deno, Bun, edge runtimes.

```ts
import { Admin, Awana } from "awanadb";

const admin = new Admin({ url: "http://localhost:7474", key: "the-admin-key" });
const key = await admin.createTenant("acme");          // the tenant's own key, shown once

const db = new Awana({ url: "http://localhost:7474", tenant: "acme", key });
await db.query("CREATE (:Person {name: $name})", { name: "Ana" });
for (const row of await db.query<{ name: string }>("MATCH (p:Person) RETURN p.name AS name")) console.log(row.name);
```

| Method | What it does |
|---|---|
| `query(cypher, params?)` | one statement, one transaction; returns a `Result` (`columns`, `rows`, `stats`, `records()`, `scalar()`) |
| `batch([cypher or [cypher, params], ...])` | several statements, all or nothing |
| `schema()`, `setSchema({nodes, edges})` | read or declare the tenant's schema |
| `vectorSearch(label, prop, vector, k)` | nearest nodes by cosine similarity |
| `textSearch(label, prop, text, k)` | best BM25 matches |
| `retrieve({label, vector, text, link, ...})` | GraphRAG retrieval in one call |
| `checkpoint()`, `stats()` | fold recent writes into the segment; sizes |

Errors throw `AwanaError` with `kind` and `status`.

Tests start a real server: `npm test` (set `AWANA_BIN` to the server binary if it is not in `target/release`).
