# awanadb (Python client)

Client for [awanadb](https://github.com/intiamaru/awanadb), the multi-tenant graph database.
One file, standard library only, Python 3.9+.

```python
from awanadb import Admin, Awana

admin = Admin("http://localhost:7474", key="the-admin-key")
key = admin.create_tenant("acme")            # the tenant's own key, shown once

db = Awana("http://localhost:7474", tenant="acme", key=key)
db.query("CREATE (:Person {name: $name})", name="Ana")
for row in db.query("MATCH (p:Person) RETURN p.name AS name"):
    print(row["name"])
```

| Method | What it does |
|---|---|
| `query(cypher, params=None, **kwargs)` | one statement, one transaction; returns a `Result` (`columns`, `rows`, `stats`, iterable as dicts, `scalar()`) |
| `batch([cypher or (cypher, params), ...])` | several statements, all or nothing |
| `schema()`, `set_schema(nodes=..., edges=...)` | read or declare the tenant's schema |
| `vector_search(label, prop, vector, k)` | nearest nodes by cosine similarity |
| `text_search(label, prop, text, k)` | best BM25 matches |
| `retrieve(label, vector=..., text=..., link=..., **ppr)` | GraphRAG retrieval in one call |
| `checkpoint()`, `stats()` | fold recent writes into the segment; sizes |

Errors raise `AwanaError` with `kind` (`syntax`, `query`, `schema`, `quota`, `auth`, `not_found`, ...) and `status`.

Tests start a real server: `AWANA_BIN=target/release/awana python -m unittest discover sdk/python/tests`.
