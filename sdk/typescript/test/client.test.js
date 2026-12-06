// Runs against a real server: starts the `awana` binary on a temporary directory.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "node:net";
import { Admin, Awana, AwanaError } from "../dist/index.js";

const here = dirname(fileURLToPath(import.meta.url));
const BIN = process.env.AWANA_BIN ?? join(here, "../../../target/release/awana");
let proc, dir, url, admin;

before(async () => {
  const port = await new Promise((ok) => {
    const s = createServer().listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => ok(p)); });
  });
  dir = mkdtempSync(join(tmpdir(), "awana-ts-"));
  proc = spawn(BIN, ["serve", "--data", dir, "--port", String(port)], { env: { ...process.env, AWANA_ADMIN_KEY: "admin-test-key" }, stdio: "ignore" });
  url = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 100; i++) {
    try { if ((await fetch(url + "/health")).ok) break; } catch { await new Promise((r) => setTimeout(r, 50)); }
  }
  admin = new Admin({ url, key: "admin-test-key" });
});

after(() => { proc.kill(); rmSync(dir, { recursive: true, force: true }); });

test("query, batch, schema and search", async () => {
  const key = await admin.createTenant("docs");
  const db = new Awana({ url, tenant: "docs", key });
  await db.setSchema({ nodes: [{ name: "Chunk", props: [{ name: "emb", type: "VECTOR(3)" }] }] });
  await db.query("CREATE VECTOR INDEX ON :Chunk(emb)");
  await db.query("CREATE TEXT INDEX ON :Chunk(text)");
  const r = await db.query("UNWIND $rows AS r CREATE (c:Chunk) SET c = r", { rows: [
    { id: 1, text: "Cusco was the Inca capital", emb: [1, 0, 0] },
    { id: 2, text: "Lima is on the coast", emb: [0, 1, 0] },
  ] });
  assert.equal(r.stats.nodes_created, 2);
  assert.equal((await db.query("MATCH (c:Chunk) RETURN count(*)")).scalar(), 2);
  assert.deepEqual((await db.query("MATCH (c:Chunk) RETURN c.id AS id ORDER BY id")).records(), [{ id: 1 }, { id: 2 }]);
  for (let i = 0; i < 2; i++) {
    assert.equal((await db.vectorSearch("Chunk", "emb", [0.9, 0.1, 0], 1, "node.id")).rows[0][0], 1);
    assert.equal((await db.textSearch("Chunk", "text", "coast", 5, "node.id")).rows[0][0], 2);
    assert.equal((await db.retrieve({ label: "Chunk", text: { property: "text", query: "inca" }, returning: "node.id" })).rows[0][0], 1);
    await db.checkpoint();
  }
  assert.equal((await db.stats()).nodes, 2);
  await assert.rejects(db.batch(["CREATE (:Chunk {id: 3})", ["CREATE (:Chunk {emb: $e})", { e: [1, 2] }]]), (e) => e instanceof AwanaError && e.kind === "schema");
  assert.equal((await db.query("MATCH (c:Chunk) RETURN count(*)")).scalar(), 2);
  await assert.rejects(db.query("MATCH (c RETURN c"), (e) => e.kind === "syntax");
});

test("a key opens one tenant only", async () => {
  const k1 = await admin.createTenant("one");
  await admin.createTenant("two");
  await new Awana({ url, tenant: "one", key: k1 }).query("CREATE (:X)");
  await assert.rejects(new Awana({ url, tenant: "two", key: k1 }).query("MATCH (n) RETURN n"), (e) => e.status === 401);
  assert.equal((await admin.connect("two").query("MATCH (n) RETURN count(*)")).scalar(), 0);
  await admin.dropTenant("two");
  assert.ok(!(await admin.tenants()).includes("two"));
});
