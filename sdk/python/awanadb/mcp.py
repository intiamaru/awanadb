"""An MCP server for one awanadb tenant, so an agent (Claude Code, Claude Desktop, Cursor, ...)
can read and write a graph with tools. Standard library only; speaks MCP over stdio.

    AWANA_URL=http://localhost:7474 AWANA_TENANT=acme AWANA_KEY=... python -m awanadb.mcp

Claude Code:  claude mcp add awana -e AWANA_URL=... -e AWANA_TENANT=acme -e AWANA_KEY=... -- python -m awanadb.mcp

Set AWANA_READ_ONLY=1 to refuse statements that write.
"""
import json
import os
import re
import sys

from .client import Awana, AwanaError

PROTOCOL = "2025-06-18"
WRITES = re.compile(r"\b(CREATE|MERGE|SET|DELETE|REMOVE|CHECKPOINT|DROP)\b", re.I)

TOOLS = [
    {"name": "schema",
     "description": "The graph's labels, edge types, properties and indexes, with node and edge counts. Call this first.",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "query",
     "description": "Run one Cypher statement (awanadb's subset: MATCH, WHERE, WITH, UNWIND, RETURN, ORDER BY, LIMIT, "
                    "aggregates, CREATE, MERGE, SET, DELETE, variable-length paths, shortestPath, CALL procedures). "
                    "Pass values as params ($name), not inside the text. Returns columns and rows.",
     "inputSchema": {"type": "object", "required": ["cypher"],
                     "properties": {"cypher": {"type": "string"}, "params": {"type": "object"}}}},
    {"name": "text_search",
     "description": "Find nodes of a label whose text property best matches the words (BM25). Needs a text index on that property.",
     "inputSchema": {"type": "object", "required": ["label", "property", "text"],
                     "properties": {"label": {"type": "string"}, "property": {"type": "string"}, "text": {"type": "string"},
                                    "k": {"type": "integer", "default": 10}}}},
    {"name": "neighbours",
     "description": "The nodes around one node, up to `hops` edges away (default 1, at most 3).",
     "inputSchema": {"type": "object", "required": ["id"],
                     "properties": {"id": {"type": "integer", "description": "a node's _id"}, "hops": {"type": "integer", "default": 1},
                                    "limit": {"type": "integer", "default": 50}}}},
]


def call(db, read_only, name, a):
    if name == "schema":
        return {"schema": db.schema(), "stats": db.stats()}
    if name == "query":
        if read_only and WRITES.search(a["cypher"]):
            raise AwanaError("request", "this connection is read-only", 403)
        r = db.query(a["cypher"], a.get("params") or {})
        return {"columns": r.columns, "rows": r.rows[:500], "truncated": len(r.rows) > 500, "stats": r.stats}
    if name == "text_search":
        r = db.text_search(a["label"], a["property"], a["text"], int(a.get("k", 10)))
        return {"hits": [{"node": n, "score": s} for n, s in r.rows]}
    if name == "neighbours":
        hops = max(1, min(int(a.get("hops", 1)), 3))
        r = db.query(f"MATCH (a)-[*1..{hops}]-(b) WHERE id(a) = $id RETURN DISTINCT b LIMIT $limit", id=int(a["id"]), limit=int(a.get("limit", 50)))
        return {"nodes": [row[0] for row in r.rows]}
    raise AwanaError("request", f"unknown tool {name}", 400)


def serve(db, read_only=False, stdin=sys.stdin, stdout=sys.stdout):
    def send(msg):
        stdout.write(json.dumps(msg) + "\n")
        stdout.flush()

    for line in stdin:
        line = line.strip()
        if not line:
            continue
        try:
            m = json.loads(line)
        except ValueError:
            continue
        mid, method = m.get("id"), m.get("method")
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": m.get("params", {}).get("protocolVersion", PROTOCOL),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "awanadb", "version": "0.1.0"},
                "instructions": f"A graph database tenant ({db.tenant}). Call `schema` first, then `query` with Cypher."}})
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
        elif method == "tools/call":
            p = m.get("params", {})
            try:
                out = call(db, read_only, p.get("name"), p.get("arguments") or {})
                send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": json.dumps(out, ensure_ascii=False)}]}})
            except (AwanaError, KeyError, ValueError, OSError) as e:
                send({"jsonrpc": "2.0", "id": mid, "result": {"isError": True, "content": [{"type": "text", "text": str(e) if isinstance(e, AwanaError) else f"error: {e}"}]}})
        elif method == "ping":
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"method not found: {method}"}})
        # notifications (no id) need no answer


def main():
    env = os.environ
    db = Awana(env.get("AWANA_URL", "http://localhost:7474"), env.get("AWANA_TENANT", "default"), env.get("AWANA_KEY", ""))
    serve(db, read_only=env.get("AWANA_READ_ONLY", "") not in ("", "0"))


if __name__ == "__main__":
    main()
