use awanadb::{Database, DbOptions, Params};
use serde_json::json;

#[test]
fn tenants_are_isolated_limited_and_closed_when_idle() {
    let d = tempfile::tempdir().unwrap();
    let db = Database::open(d.path(), DbOptions { max_open: 2, sync: false, ..Default::default() }).unwrap();
    for t in ["acme", "globex", "initech"] {
        db.create_tenant(t, &json!({"max_nodes": 3})).unwrap();
    }
    assert!(db.create_tenant("acme", &json!({})).is_err());
    assert!(db.create_tenant("../evil", &json!({})).is_err());
    let none = Params::default();
    // Each tenant has its own schema: the same label means different things.
    db.query("acme", "CREATE (:Thing {kind: 'invoice', total: 10})", &none).unwrap();
    db.query("globex", "CREATE (:Thing {kind: 'rocket'}), (:Other {x: 1})", &none).unwrap();
    assert_eq!(db.query("acme", "MATCH (n) RETURN count(*)", &none).unwrap().rows[0][0], json!(1));
    assert_eq!(db.query("globex", "MATCH (n) RETURN count(*)", &none).unwrap().rows[0][0], json!(2));
    assert_eq!(db.query("initech", "MATCH (n) RETURN count(*)", &none).unwrap().rows[0][0], json!(0));
    assert_eq!(db.query("acme", "CALL db.labels() YIELD label RETURN label", &none).unwrap().rows.len(), 1);
    assert!(db.query("nobody", "RETURN 1", &none).is_err());
    // Only two tenants stay open; the data of the closed one is still there.
    assert!(db.open_count() <= 2);
    assert_eq!(db.query("acme", "MATCH (t:Thing) RETURN t.kind", &none).unwrap().rows[0][0], json!("invoice"));
    // Quota: the fourth node is refused and the failed statement leaves nothing behind.
    db.query("acme", "CREATE (:Thing), (:Thing)", &none).unwrap();
    let e = db.query("acme", "CREATE (:Thing {kind: 'one too many'})", &none).unwrap_err();
    assert_eq!(e.kind(), "quota");
    assert_eq!(db.query("acme", "MATCH (n) RETURN count(*)", &none).unwrap().rows[0][0], json!(3));
    // A batch is all-or-nothing.
    let stmts = vec![("MATCH (t:Thing {kind: 'invoice'}) SET t.total = 99".to_string(), none.clone()), ("CREATE (:Thing)".to_string(), none.clone())];
    assert!(db.batch("acme", &stmts).is_err());
    assert_eq!(db.query("acme", "MATCH (t:Thing {kind: 'invoice'}) RETURN t.total", &none).unwrap().rows[0][0], json!(10));
    db.drop_tenant("globex").unwrap();
    assert_eq!(db.list_tenants().unwrap(), vec!["acme", "initech"]);
    assert!(db.query("globex", "RETURN 1", &none).is_err());
}

/// A bug in the engine (a panic) while serving one tenant must not take the process down or
/// leave that tenant half-written: the caller gets an error, the tenant comes back at its last
/// committed state, and the other tenants never notice.
/// Debug builds only: the procedure that provokes the panic does not exist in a release build.
#[cfg(debug_assertions)]
#[test]
fn a_panic_is_contained_to_one_request() {
    let d = tempfile::tempdir().unwrap();
    let db = Database::open(d.path(), DbOptions { sync: false, ..Default::default() }).unwrap();
    for t in ["a", "b"] {
        db.create_tenant(t, &serde_json::json!({})).unwrap();
        db.query(t, "CREATE (:Kept {v: 1})", &Params::default()).unwrap();
    }
    // (The two panics below print their message to the test output; that is expected.)
    // A read that panics.
    let e = db.query("a", "CALL debug.panic()", &Params::default()).unwrap_err();
    assert_eq!(e.kind(), "internal", "{e}");
    // A transaction that panics after its first statement was applied.
    let e = db.batch("a", &[("CREATE (:Lost {v: 2})".to_string(), Params::default()), ("CALL debug.panic()".to_string(), Params::default())]).unwrap_err();
    assert_eq!(e.kind(), "internal", "{e}");
    let count = |t: &str, l: &str| db.query(t, &format!("MATCH (n:{l}) RETURN count(*)"), &Params::default()).unwrap().rows[0][0].as_i64().unwrap();
    assert_eq!(count("a", "Kept"), 1);
    assert_eq!(count("a", "Lost"), 0, "the half-done transaction must be gone");
    assert_eq!(count("b", "Kept"), 1);
    // The tenant is usable again, and what it writes now is durable.
    db.query("a", "CREATE (:Kept {v: 3})", &Params::default()).unwrap();
    drop(db);
    let db = Database::open(d.path(), DbOptions { sync: false, ..Default::default() }).unwrap();
    assert_eq!(db.query("a", "MATCH (n:Kept) RETURN count(*)", &Params::default()).unwrap().rows[0][0].as_i64().unwrap(), 2);
}
