"""Runs against a real server: starts the `awana` binary on a temporary directory.

    AWANA_BIN=target/release/awana python -m unittest discover sdk/python/tests
"""
import os, socket, subprocess, sys, tempfile, time, unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from awanadb import Admin, Awana, AwanaError

BIN = os.environ.get("AWANA_BIN", os.path.join(os.path.dirname(__file__), "../../../target/release/awana"))


class ClientTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        cls.port = s.getsockname()[1]
        s.close()
        cls.dir = tempfile.TemporaryDirectory()
        cls.proc = subprocess.Popen([BIN, "serve", "--data", cls.dir.name, "--port", str(cls.port)],
                                    env={**os.environ, "AWANA_ADMIN_KEY": "admin-test-key"}, stderr=subprocess.DEVNULL)
        cls.url = f"http://127.0.0.1:{cls.port}"
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", cls.port), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.05)
        cls.admin = Admin(cls.url, "admin-test-key")

    @classmethod
    def tearDownClass(cls):
        cls.proc.terminate()
        cls.proc.wait()
        cls.dir.cleanup()

    def test_query_batch_schema_and_search(self):
        key = self.admin.create_tenant("docs")
        db = Awana(self.url, "docs", key)
        db.set_schema(nodes=[{"name": "Chunk", "props": [{"name": "emb", "type": "VECTOR(3)"}]}])
        db.query("CREATE VECTOR INDEX ON :Chunk(emb)")
        db.query("CREATE TEXT INDEX ON :Chunk(text)")
        r = db.query("UNWIND $rows AS r CREATE (c:Chunk) SET c = r", rows=[
            {"id": 1, "text": "Cusco was the Inca capital", "emb": [1, 0, 0]},
            {"id": 2, "text": "Lima is on the coast", "emb": [0, 1, 0]},
        ])
        self.assertEqual(r.stats["nodes_created"], 2)
        self.assertEqual(db.query("MATCH (c:Chunk) RETURN count(*)").scalar(), 2)
        self.assertEqual([row["id"] for row in db.query("MATCH (c:Chunk) RETURN c.id AS id ORDER BY id")], [1, 2])
        for _ in range(2):  # before and after the indexes are built
            self.assertEqual(db.vector_search("Chunk", "emb", [0.9, 0.1, 0], k=1, returning="node.id").rows[0][0], 1)
            self.assertEqual(db.text_search("Chunk", "text", "coast", returning="node.id").rows[0][0], 2)
            self.assertEqual(db.retrieve("Chunk", text={"property": "text", "query": "inca"}, returning="node.id").rows[0][0], 1)
            db.checkpoint()
        self.assertEqual(db.stats()["nodes"], 2)
        # A batch is atomic: the second statement fails, so the first leaves no trace.
        with self.assertRaises(AwanaError) as e:
            db.batch(["CREATE (:Chunk {id: 3})", ("CREATE (:Chunk {emb: $e})", {"e": [1, 2]})])
        self.assertEqual(e.exception.kind, "schema")
        self.assertEqual(db.query("MATCH (c:Chunk) RETURN count(*)").scalar(), 2)
        with self.assertRaises(AwanaError) as e:
            db.query("MATCH (c RETURN c")
        self.assertEqual(e.exception.kind, "syntax")

    def test_keys_open_one_tenant_only(self):
        k1 = self.admin.create_tenant("one")
        self.admin.create_tenant("two")
        Awana(self.url, "one", k1).query("CREATE (:X)")
        with self.assertRaises(AwanaError) as e:
            Awana(self.url, "two", k1).query("MATCH (n) RETURN n")
        self.assertEqual(e.exception.status, 401)
        self.assertEqual(self.admin.connect("two").query("MATCH (n) RETURN count(*)").scalar(), 0)
        self.assertIn("one", self.admin.tenants())
        self.admin.drop_tenant("two")
        self.assertNotIn("two", self.admin.tenants())


if __name__ == "__main__":
    unittest.main()
