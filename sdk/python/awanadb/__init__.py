"""Python client for awanadb.

    from awanadb import Awana

    db = Awana("http://localhost:7474", tenant="demo", key="awk_...")
    db.query("CREATE (:Person {name: $name})", name="Ana")
    for row in db.query("MATCH (p:Person) RETURN p.name AS name"):
        print(row["name"])

It uses only the standard library and keeps one HTTP connection open per client.
"""
from .client import Admin, Awana, AwanaError, Result

__all__ = ["Awana", "Admin", "AwanaError", "Result"]
__version__ = "0.1.0"
