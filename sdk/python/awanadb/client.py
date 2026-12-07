import http.client
import json
from urllib.parse import urlparse


class AwanaError(Exception):
    """An error reported by the server. `kind` is one of: syntax, query, schema, quota,
    not_found, auth, request, io, corrupt."""

    def __init__(self, kind, message, status):
        super().__init__(message)
        self.kind, self.message, self.status = kind, message, status


class Result:
    """Rows of a query. Iterating yields one dict per row; `rows` holds the raw lists."""

    def __init__(self, data):
        self.columns = data.get("columns", [])
        self.rows = data.get("rows", [])
        self.stats = data.get("stats", {})
        self.ms = data.get("ms")

    def __iter__(self):
        return (dict(zip(self.columns, r)) for r in self.rows)

    def __len__(self):
        return len(self.rows)

    def records(self):
        return list(self)

    def scalar(self):
        """The single value of a one-row, one-column result (None when there are no rows)."""
        return self.rows[0][0] if self.rows else None

    def __repr__(self):
        return f"Result(columns={self.columns}, rows={len(self.rows)})"


class _Http:
    def __init__(self, url, key, timeout):
        u = urlparse(url)
        self._https = u.scheme == "https"
        self._host, self._port = u.hostname, u.port or (443 if self._https else 80)
        self._base = u.path.rstrip("/")
        self._key, self._timeout, self._conn = key, timeout, None

    def _connect(self):
        cls = http.client.HTTPSConnection if self._https else http.client.HTTPConnection
        self._conn = cls(self._host, self._port, timeout=self._timeout)

    def call(self, method, path, body=None):
        payload = None if body is None else json.dumps(body).encode()
        headers = {"Authorization": f"Bearer {self._key}", "Content-Type": "application/json"}
        for attempt in (0, 1):
            if self._conn is None:
                self._connect()
            try:
                self._conn.request(method, self._base + path, body=payload, headers=headers)
                resp = self._conn.getresponse()
                raw = resp.read()
                break
            except (http.client.HTTPException, ConnectionError, BrokenPipeError):
                # The server closed an idle connection: reconnect once.
                self._conn = None
                if attempt:
                    raise
        try:
            data = json.loads(raw) if raw else {}
        except ValueError:
            raise AwanaError("request", f"the server answered with something that is not JSON (HTTP {resp.status})", resp.status)
        if resp.status >= 400:
            err = data.get("error", {})
            raise AwanaError(err.get("kind", "request"), err.get("message", f"HTTP {resp.status}"), resp.status)
        return data

    def close(self):
        if self._conn is not None:
            self._conn.close()
            self._conn = None


class Awana:
    """A connection to one tenant."""

    def __init__(self, url="http://localhost:7474", tenant="default", key="", timeout=60):
        self.tenant = tenant
        self._http = _Http(url, key, timeout)
        self._path = f"/v1/t/{tenant}"

    def query(self, cypher, params=None, **kwargs):
        """Runs one Cypher statement. Parameters go in `params` or as keyword arguments.
        A statement that writes is one atomic transaction."""
        p = dict(params or {})
        p.update(kwargs)
        return Result(self._http.call("POST", self._path + "/query", {"query": cypher, "params": p}))

    def batch(self, statements):
        """Runs several statements as one atomic transaction.
        Each item is a Cypher string or a `(cypher, params)` pair."""
        body = [{"query": s, "params": {}} if isinstance(s, str) else {"query": s[0], "params": s[1]} for s in statements]
        data = self._http.call("POST", self._path + "/batch", {"statements": body})
        return [Result(r) for r in data["results"]]

    def schema(self):
        return self._http.call("GET", self._path + "/schema")

    def set_schema(self, nodes=(), edges=()):
        """Declares node labels and edge types, for example
        `nodes=[{"name": "Person", "strict": True, "props": [{"name": "age", "type": "INT"}]}]`,
        `edges=[{"name": "KNOWS", "endpoints": [["Person", "Person"]]}]`."""
        return self._http.call("PUT", self._path + "/schema", {"nodes": list(nodes), "edges": list(edges)})

    def stats(self):
        return self._http.call("GET", self._path + "/stats")

    def checkpoint(self):
        """Folds recent writes into the stored segment and rebuilds the indexes over them."""
        return self._http.call("POST", self._path + "/checkpoint", {})

    # ── search helpers ──

    def vector_search(self, label, prop, vector, k=10, returning="node"):
        """The `k` nodes whose `prop` vector is closest (cosine) to `vector`."""
        return self.query(f"CALL vector.search($label, $prop, $vector, $k) YIELD node, score RETURN {returning}, score",
                          label=label, prop=prop, vector=list(vector), k=k)

    def text_search(self, label, prop, text, k=10, returning="node"):
        """The `k` nodes whose `prop` text best matches `text` (BM25)."""
        return self.query(f"CALL text.search($label, $prop, $text, $k) YIELD node, score RETURN {returning}, score",
                          label=label, prop=prop, text=text, k=k)

    def retrieve(self, label, vector=None, text=None, link=None, seeds=None, limit=10, returning="node", **ppr):
        """GraphRAG retrieval: vector and text hits (fused by rank) seed a personalized PageRank
        over the graph, and the best nodes of `label` come back.

        `vector` = {"property": ..., "value": [...], "k": 20}; `text` = {"property": ..., "query": ..., "k": 20};
        `link` = {"label": ..., "property": ..., "via": ..., "k": 5, "keep": 5, "rarity": ...} reaches seeds
        through linking nodes (facts that point at entities);
        extra keyword arguments are PageRank options (alpha, types, weight, direction, ...)."""
        opts = {"label": label, "limit": limit, **ppr}
        if vector:
            opts["vector"] = vector
        if text:
            opts["text"] = text
        if link:
            opts["link"] = link
        if seeds:
            opts["seeds"] = seeds
        return self.query(f"CALL graph.retrieve($opts) YIELD node, score RETURN {returning}, score", opts=opts)

    def close(self):
        self._http.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


class Admin:
    """Tenant management with the server's admin key."""

    def __init__(self, url="http://localhost:7474", key="", timeout=60):
        self._url, self._key, self._timeout = url, key, timeout
        self._http = _Http(url, key, timeout)

    def create_tenant(self, name, max_nodes=None, max_edges=None, max_bytes=None):
        """Creates a tenant and returns its API key (shown only this once)."""
        body = {"name": name, "max_nodes": max_nodes, "max_edges": max_edges, "max_bytes": max_bytes}
        return self._http.call("POST", "/v1/tenants", {k: v for k, v in body.items() if v is not None})["key"]

    def tenants(self):
        return self._http.call("GET", "/v1/tenants")["tenants"]

    def drop_tenant(self, name):
        self._http.call("DELETE", f"/v1/tenants/{name}")

    def connect(self, tenant):
        """A client for any tenant, using the admin key."""
        return Awana(self._url, tenant, self._key, self._timeout)
