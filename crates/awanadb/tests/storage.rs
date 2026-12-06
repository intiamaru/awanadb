use awanadb::store::wal::Props;
use awanadb::{Dir, Graph, IndexKind, NodeId, Options, Value};

fn opts() -> Options {
    Options { sync: false, ..Default::default() }
}

fn names(g: &Graph, id: NodeId, dir: Dir, ty: Option<u16>) -> Vec<String> {
    let name = g.cat.prop("name").unwrap();
    let mut v = Vec::new();
    g.edges(id, dir, ty, &mut |_, o, _| {
        v.push(g.prop(o, name).as_str().unwrap().to_string());
        true
    });
    v.sort();
    v
}

fn build(g: &mut Graph) -> (NodeId, NodeId, NodeId) {
    let person = g.intern_label("Person").unwrap();
    let city = g.intern_label("City").unwrap();
    let knows = g.intern_type("KNOWS").unwrap();
    let lives = g.intern_type("LIVES_IN").unwrap();
    let name = g.intern_prop("name").unwrap();
    let age = g.intern_prop("age").unwrap();
    let since = g.intern_prop("since").unwrap();
    let a = g.create_node(person, vec![(name, "Ana".into()), (age, 30.into())]).unwrap();
    let b = g.create_node(person, vec![(name, "Beto".into()), (age, 41.into())]).unwrap();
    let c = g.create_node(city, vec![(name, "Cusco".into())]).unwrap();
    g.add_edge(a, knows, b, vec![(since, 2019.into())]).unwrap();
    g.add_edge(a, lives, c, vec![]).unwrap();
    g.add_edge(b, lives, c, vec![]).unwrap();
    g.commit().unwrap();
    (a, b, c)
}

#[test]
fn delta_then_checkpoint_then_reopen_agree() {
    let d = tempfile::tempdir().unwrap();
    let mut g = Graph::open(d.path(), opts()).unwrap();
    let (a, b, c) = build(&mut g);
    let check = |g: &Graph| {
        let (name, age, since) = (g.cat.prop("name").unwrap(), g.cat.prop("age").unwrap(), g.cat.prop("since").unwrap());
        let knows = g.cat.etype("KNOWS").unwrap();
        assert_eq!(g.live_nodes, 3);
        assert_eq!(g.live_edges, 3);
        assert_eq!(g.prop(a, name).as_str(), Some("Ana"));
        assert_eq!(g.prop(b, age).as_i64(), Some(41));
        assert_eq!(names(g, a, Dir::Out, None), vec!["Beto", "Cusco"]);
        assert_eq!(names(g, c, Dir::In, None), vec!["Ana", "Beto"]);
        assert_eq!(names(g, b, Dir::In, Some(knows)), vec!["Ana"]);
        assert_eq!(g.degree(c, Dir::In, None), 2);
        // Edge properties are reachable from both directions.
        for (n, dir) in [(a, Dir::Out), (b, Dir::In)] {
            let mut got = Value::Null;
            g.edges(n, dir, Some(knows), &mut |t, o, p| {
                let (src, dst) = if dir == Dir::Out { (n, o) } else { (o, n) };
                got = g.edge_prop(&awanadb::value::EdgeVal { src, dst, ty: t, props: p }, since);
                true
            });
            assert_eq!(got.as_i64(), Some(2019));
        }
    };
    check(&g);
    g.checkpoint().unwrap();
    assert_eq!(g.delta.ops, 0);
    check(&g);
    drop(g);
    let g = Graph::open(d.path(), opts()).unwrap();
    check(&g);
}

#[test]
fn log_is_replayed_after_a_crash_and_a_torn_tail_is_dropped() {
    let d = tempfile::tempdir().unwrap();
    {
        let mut g = Graph::open(d.path(), opts()).unwrap();
        build(&mut g);
        // No checkpoint: dropping the handle is the "crash".
    }
    // A half-written record at the end of the log.
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(d.path().join("graph.wal")).unwrap();
        f.write_all(&[200, 0, 0, 0, 1, 2, 3, 4, 9, 9, 9]).unwrap();
    }
    let mut g = Graph::open(d.path(), opts()).unwrap();
    assert_eq!((g.live_nodes, g.live_edges), (3, 3));
    // The log is usable again after the cut.
    let person = g.cat.label("Person").unwrap();
    let name = g.cat.prop("name").unwrap();
    g.create_node(person, vec![(name, "Caro".into())]).unwrap();
    g.commit().unwrap();
    drop(g);
    let g = Graph::open(d.path(), opts()).unwrap();
    assert_eq!(g.live_nodes, 4);
}

#[test]
fn rollback_restores_the_last_commit() {
    let d = tempfile::tempdir().unwrap();
    let mut g = Graph::open(d.path(), opts()).unwrap();
    let (a, b, _) = build(&mut g);
    let name = g.cat.prop("name").unwrap();
    let knows = g.cat.etype("KNOWS").unwrap();
    g.set_props(a, vec![(name, "Changed".into())]).unwrap();
    g.delete_edge(a, knows, b).unwrap();
    let l = g.intern_label("Temp").unwrap();
    g.create_node(l, vec![]).unwrap();
    g.rollback().unwrap();
    assert_eq!(g.prop(a, name).as_str(), Some("Ana"));
    assert_eq!((g.live_nodes, g.live_edges), (3, 3));
    assert!(g.cat.label("Temp").is_none());
}

#[test]
fn updates_and_deletes_over_a_checkpointed_base() {
    let d = tempfile::tempdir().unwrap();
    let mut g = Graph::open(d.path(), opts()).unwrap();
    let (a, b, c) = build(&mut g);
    g.checkpoint().unwrap();
    let (name, age) = (g.cat.prop("name").unwrap(), g.cat.prop("age").unwrap());
    let (knows, lives) = (g.cat.etype("KNOWS").unwrap(), g.cat.etype("LIVES_IN").unwrap());
    let person = g.cat.label("Person").unwrap();
    g.set_props(a, vec![(age, 31.into()), (name, Value::Null)]).unwrap();
    g.delete_edge(a, knows, b).unwrap();
    assert!(g.delete_node(b, false).is_err());
    g.delete_node(b, true).unwrap();
    let e = g.create_node(person, vec![(name, "Eva".into())]).unwrap();
    g.add_edge(e, lives, c, vec![]).unwrap();
    g.commit().unwrap();
    let check = |g: &Graph| {
        assert_eq!(g.prop(a, age).as_i64(), Some(31));
        assert!(g.prop(a, name).is_null());
        assert!(!g.alive(b));
        assert_eq!((g.live_nodes, g.live_edges), (3, 2));
        assert_eq!(g.degree(a, Dir::Out, None), 1);
        assert_eq!(g.degree(c, Dir::In, None), 2);
        let mut seen = 0;
        g.scan(person, &mut |_| {
            seen += 1;
            true
        });
        assert_eq!(seen, 2);
    };
    check(&g);
    g.checkpoint().unwrap();
    check(&g);
    drop(g);
    check(&Graph::open(d.path(), opts()).unwrap());
}

#[test]
fn lookup_index_and_unique_constraint() {
    let d = tempfile::tempdir().unwrap();
    let mut g = Graph::open(d.path(), opts()).unwrap();
    let (a, _, _) = build(&mut g);
    let (person, name) = (g.cat.label("Person").unwrap(), g.cat.prop("name").unwrap());
    g.create_index(IndexKind::Unique, person, name).unwrap();
    g.commit().unwrap();
    let find = |g: &Graph, v: &str| {
        let mut out = vec![];
        g.lookup(person, name, &v.into(), &mut |id| {
            out.push(id);
            true
        });
        out
    };
    assert_eq!(find(&g, "Ana"), vec![a]);
    assert!(g.create_node(person, vec![(name, "Ana".into())]).is_err());
    g.checkpoint().unwrap();
    assert_eq!(find(&g, "Ana"), vec![a]);
    let z = g.create_node(person, vec![(name, "Zoe".into())]).unwrap();
    g.set_props(a, vec![(name, "Anita".into())]).unwrap();
    g.commit().unwrap();
    assert_eq!(find(&g, "Zoe"), vec![z]);
    assert_eq!(find(&g, "Ana"), vec![]);
    assert_eq!(find(&g, "Anita"), vec![a]);
}

#[test]
fn schema_is_enforced_per_tenant() {
    let d = tempfile::tempdir().unwrap();
    let mut g = Graph::open(d.path(), opts()).unwrap();
    g.set_schema(true, &serde_json::json!({"name": "Doc", "strict": true,
        "props": [{"name": "title", "type": "STRING", "required": true}, {"name": "emb", "type": "VECTOR(3)"}]})).unwrap();
    g.set_schema(true, &serde_json::json!({"name": "Tag"})).unwrap();
    g.set_schema(false, &serde_json::json!({"name": "HAS_TAG", "endpoints": [["Doc", "Tag"]]})).unwrap();
    g.commit().unwrap();
    let (doc, tag, has) = (g.cat.label("Doc").unwrap(), g.cat.label("Tag").unwrap(), g.cat.etype("HAS_TAG").unwrap());
    let (title, emb) = (g.cat.prop("title").unwrap(), g.cat.prop("emb").unwrap());
    let other = g.intern_prop("other").unwrap();
    assert!(g.create_node(doc, vec![]).is_err(), "title is required");
    assert!(g.create_node(doc, vec![(title, 5.into())]).is_err(), "title must be a string");
    assert!(g.create_node(doc, vec![(title, "a".into()), (other, 1.into())]).is_err(), "strict");
    assert!(g.create_node(doc, vec![(title, "a".into()), (emb, vec![1.0f32, 2.0].into())]).is_err(), "vector size");
    let list: Props = vec![(title, "a".into()), (emb, Value::List(vec![1.into(), 2.into(), 3.into()]))];
    let dnode = g.create_node(doc, list).unwrap();
    assert!(matches!(g.prop(dnode, emb), Value::Vector(_)));
    let t = g.create_node(tag, vec![]).unwrap();
    g.add_edge(dnode, has, t, vec![]).unwrap();
    assert!(g.add_edge(t, has, dnode, vec![]).is_err(), "wrong endpoints");
    g.commit().unwrap();
    g.checkpoint().unwrap();
    drop(g);
    let mut g = Graph::open(d.path(), opts()).unwrap();
    assert!(g.create_node(doc, vec![]).is_err(), "schema survives a restart");
    assert!(matches!(g.prop(dnode, emb), Value::Vector(v) if v.len() == 3));
}

#[test]
fn value_hashes_are_stable_because_they_are_stored_on_disk() {
    // Lookup indexes persist these hashes. A seeded hasher passed every in-process test and
    // broke every index on the next process start, so the values are pinned here.
    assert_eq!(Value::Int(5).hash64(), PIN_INT);
    assert_eq!(Value::from("Ana").hash64(), PIN_STR);
    assert_eq!(Value::Int(5).hash64(), Value::Float(5.0).hash64());
}
const PIN_INT: u64 = 0x71e809d599c81e2;
const PIN_STR: u64 = 0x3fc643096cbf2504;
