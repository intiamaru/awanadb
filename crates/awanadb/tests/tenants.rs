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
