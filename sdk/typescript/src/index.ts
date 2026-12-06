/**
 * TypeScript client for awanadb. Works in Node 18+, Deno, Bun and edge runtimes (uses `fetch`).
 *
 *   const db = new Awana({ url: "http://localhost:7474", tenant: "demo", key: "awk_..." });
 *   await db.query("CREATE (:Person {name: $name})", { name: "Ana" });
 *   for (const row of (await db.query("MATCH (p:Person) RETURN p.name AS name")).records()) console.log(row.name);
 */

export type Params = Record<string, unknown>;
export type ErrorKind = "syntax" | "query" | "schema" | "quota" | "not_found" | "auth" | "request" | "io" | "corrupt";

/** An error reported by the server. */
export class AwanaError extends Error {
  constructor(public kind: ErrorKind, message: string, public status: number) {
    super(message);
    this.name = "AwanaError";
  }
}

/** Rows of a query. */
export class Result<Row = Record<string, unknown>> {
  columns: string[];
  rows: unknown[][];
  stats: Record<string, number>;
  ms?: number;

  constructor(data: any) {
    this.columns = data.columns ?? [];
    this.rows = data.rows ?? [];
    this.stats = data.stats ?? {};
    this.ms = data.ms;
  }

  /** One object per row, keyed by column name. */
  records(): Row[] {
    return this.rows.map((r) => Object.fromEntries(this.columns.map((c, i) => [c, r[i]])) as Row);
  }

  /** The single value of a one-row, one-column result (undefined when there are no rows). */
  scalar<T = unknown>(): T | undefined {
    return this.rows[0]?.[0] as T | undefined;
  }

  [Symbol.iterator](): Iterator<Row> {
    return this.records()[Symbol.iterator]();
  }
}

export interface Options {
  url?: string;
  key: string;
  /** Replaces the global `fetch` (tests, proxies). */
  fetch?: typeof fetch;
}

class Http {
  private base: string;
  constructor(private o: Options) {
    this.base = (o.url ?? "http://localhost:7474").replace(/\/+$/, "");
  }

  async call(method: string, path: string, body?: unknown): Promise<any> {
    const f = this.o.fetch ?? fetch;
    const res = await f(this.base + path, {
      method,
      headers: { Authorization: `Bearer ${this.o.key}`, "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    let data: any = {};
    try {
      data = text ? JSON.parse(text) : {};
    } catch {
      throw new AwanaError("request", `the server answered with something that is not JSON (HTTP ${res.status})`, res.status);
    }
    if (!res.ok) throw new AwanaError(data.error?.kind ?? "request", data.error?.message ?? `HTTP ${res.status}`, res.status);
    return data;
  }
}

export interface PropSpec { name: string; type?: string; required?: boolean }
export interface NodeSpec { name: string; strict?: boolean; props?: PropSpec[] }
export interface EdgeSpec { name: string; strict?: boolean; props?: PropSpec[]; endpoints?: [string, string][] }
export type Statement = string | [string, Params];

export interface RetrieveOptions {
  /** Label of the nodes to return. */
  label: string;
  /** `scores: true` weighs hits by their score (scaled to 0..1) instead of by their rank. */
  vector?: { property: string; value: number[]; k?: number; weight?: number; scores?: boolean };
  text?: { property: string; query: string; k?: number; weight?: number; scores?: boolean };
  /** Seeds reached through linking nodes: the `k` nearest nodes of `label` pass their score over `via` edges. */
  link?: { label: string; property: string; value?: number[]; via?: string | string[]; k?: number; keep?: number; rarity?: string };
  /** Extra seeds: node ids (from `id(n)`) or `[id, weight]` pairs. */
  seeds?: (number | [number, number])[];
  limit?: number;
  /** PageRank options. */
  alpha?: number;
  types?: string[];
  weight?: string;
  direction?: "out" | "in" | "both";
  /** `false` skips PageRank and returns the fused seeds. */
  ppr?: boolean;
  /** What to return for each hit (a Cypher expression over `node`). Default `node`. */
  returning?: string;
}

/** A connection to one tenant. */
export class Awana {
  readonly tenant: string;
  private http: Http;
  private path: string;

  constructor(o: Options & { tenant: string }) {
    this.tenant = o.tenant;
    this.http = new Http(o);
    this.path = `/v1/t/${encodeURIComponent(o.tenant)}`;
  }

  /** Runs one Cypher statement. A statement that writes is one atomic transaction. */
  async query<Row = Record<string, unknown>>(cypher: string, params: Params = {}): Promise<Result<Row>> {
    return new Result<Row>(await this.http.call("POST", `${this.path}/query`, { query: cypher, params }));
  }

  /** Runs several statements as one atomic transaction. */
  async batch(statements: Statement[]): Promise<Result[]> {
    const body = statements.map((s) => (typeof s === "string" ? { query: s, params: {} } : { query: s[0], params: s[1] }));
    const data = await this.http.call("POST", `${this.path}/batch`, { statements: body });
    return data.results.map((r: any) => new Result(r));
  }

  schema(): Promise<any> {
    return this.http.call("GET", `${this.path}/schema`);
  }

  setSchema(schema: { nodes?: NodeSpec[]; edges?: EdgeSpec[] }): Promise<any> {
    return this.http.call("PUT", `${this.path}/schema`, { nodes: schema.nodes ?? [], edges: schema.edges ?? [] });
  }

  stats(): Promise<any> {
    return this.http.call("GET", `${this.path}/stats`);
  }

  /** Folds recent writes into the stored segment and rebuilds the indexes over them. */
  checkpoint(): Promise<any> {
    return this.http.call("POST", `${this.path}/checkpoint`, {});
  }

  /** The `k` nodes whose `prop` vector is closest (cosine) to `vector`. */
  vectorSearch(label: string, prop: string, vector: number[], k = 10, returning = "node"): Promise<Result> {
    return this.query(`CALL vector.search($label, $prop, $vector, $k) YIELD node, score RETURN ${returning}, score`, { label, prop, vector, k });
  }

  /** The `k` nodes whose `prop` text best matches `text` (BM25). */
  textSearch(label: string, prop: string, text: string, k = 10, returning = "node"): Promise<Result> {
    return this.query(`CALL text.search($label, $prop, $text, $k) YIELD node, score RETURN ${returning}, score`, { label, prop, text, k });
  }

  /** GraphRAG retrieval: vector and text hits (fused by rank) seed a personalized PageRank over the graph. */
  retrieve(o: RetrieveOptions): Promise<Result> {
    const { returning = "node", ...opts } = o;
    return this.query(`CALL graph.retrieve($opts) YIELD node, score RETURN ${returning}, score`, { opts });
  }
}

/** Tenant management with the server's admin key. */
export class Admin {
  private http: Http;
  constructor(private o: Options) {
    this.http = new Http(o);
  }

  /** Creates a tenant and returns its API key (shown only this once). */
  async createTenant(name: string, quota: { maxNodes?: number; maxEdges?: number; maxBytes?: number } = {}): Promise<string> {
    const body: Params = { name };
    if (quota.maxNodes !== undefined) body.max_nodes = quota.maxNodes;
    if (quota.maxEdges !== undefined) body.max_edges = quota.maxEdges;
    if (quota.maxBytes !== undefined) body.max_bytes = quota.maxBytes;
    return (await this.http.call("POST", "/v1/tenants", body)).key;
  }

  async tenants(): Promise<string[]> {
    return (await this.http.call("GET", "/v1/tenants")).tenants;
  }

  async dropTenant(name: string): Promise<void> {
    await this.http.call("DELETE", `/v1/tenants/${encodeURIComponent(name)}`);
  }

  /** A client for any tenant, using the admin key. */
  connect(tenant: string): Awana {
    return new Awana({ ...this.o, tenant });
  }
}
