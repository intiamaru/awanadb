use awanadb::{Graph, Options, Params, Value};

fn open(d: &std::path::Path) -> Graph {
    Graph::open(d, Options { sync: false, ..Default::default() }).unwrap()
}

fn p(pairs: &[(&str, Value)]) -> Params {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

/// Runs a query and renders the rows as compact text, to keep assertions readable.
fn run(g: &mut Graph, q: &str) -> String {
    runp(g, q, &Params::default())
}
fn runp(g: &mut Graph, q: &str, params: &Params) -> String {
    let r = g.query(q, params).unwrap_or_else(|e| panic!("{q}\n→ {e}"));
    r.rows.iter().map(|row| row.iter().map(|v| awanadb::json::to_json(g, v).to_string()).collect::<Vec<_>>().join(" | ")).collect::<Vec<_>>().join("\n")
}

fn social(g: &mut Graph) {
    run(g, "CREATE (a:Person {name:'Ana', age:30}), (b:Person {name:'Beto', age:41}), (c:Person {name:'Caro', age:25}), (d:Person {name:'Dani', age:41}),
            (cu:City {name:'Cusco'}), (li:City {name:'Lima'}),
            (a)-[:KNOWS {since:2019}]->(b), (b)-[:KNOWS {since:2020}]->(c), (c)-[:KNOWS {since:2021}]->(d), (a)-[:KNOWS {since:2022}]->(c),
            (a)-[:LIVES_IN]->(cu), (b)-[:LIVES_IN]->(cu), (c)-[:LIVES_IN]->(li), (d)-[:LIVES_IN]->(li)");
}

/// Every query is checked on the in-memory delta, after a checkpoint, and after a reopen.
fn each_state(test: impl Fn(&mut Graph)) {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    social(&mut g);
    test(&mut g);
    g.checkpoint().unwrap();
    test(&mut g);
    drop(g);
    test(&mut open(d.path()));
}

#[test]
fn match_filter_order_limit() {
    each_state(|g| {
        assert_eq!(run(g, "MATCH (p:Person) WHERE p.age > 26 RETURN p.name ORDER BY p.name"), "\"Ana\"\n\"Beto\"\n\"Dani\"");
        assert_eq!(run(g, "MATCH (p:Person) RETURN p.name AS n, p.age ORDER BY p.age DESC, n LIMIT 2"), "\"Beto\" | 41\n\"Dani\" | 41");
        assert_eq!(run(g, "MATCH (p:Person {name:'Caro'}) RETURN p.age"), "25");
        assert_eq!(run(g, "MATCH (p:Person) WHERE p.name STARTS WITH 'B' OR p.name IN ['Dani','Zed'] RETURN p.name ORDER BY p.name SKIP 1"), "\"Dani\"");
        assert_eq!(run(g, "MATCH (p:Nobody) RETURN p"), "");
        assert_eq!(runp(g, "MATCH (p:Person) WHERE p.age = $age RETURN count(*)", &p(&[("age", 41.into())])), "2");
    });
}

#[test]
fn expansions_in_every_direction() {
    each_state(|g| {
        assert_eq!(run(g, "MATCH (a:Person {name:'Ana'})-[:KNOWS]->(b) RETURN b.name ORDER BY b.name"), "\"Beto\"\n\"Caro\"");
        assert_eq!(run(g, "MATCH (a)<-[:KNOWS]-(b) WHERE a.name = 'Caro' RETURN b.name ORDER BY b.name"), "\"Ana\"\n\"Beto\"");
        assert_eq!(run(g, "MATCH (a:Person {name:'Caro'})-[:KNOWS]-(b) RETURN b.name ORDER BY b.name"), "\"Ana\"\n\"Beto\"\n\"Dani\"");
        assert_eq!(run(g, "MATCH (a:Person {name:'Ana'})-[r:KNOWS]->(b) WHERE r.since > 2020 RETURN b.name, r.since"), "\"Caro\" | 2022");
        assert_eq!(run(g, "MATCH (a:Person)-[:KNOWS]->(b)-[:LIVES_IN]->(c:City {name:'Lima'}) RETURN a.name, b.name ORDER BY a.name, b.name"), "\"Ana\" | \"Caro\"\n\"Beto\" | \"Caro\"\n\"Caro\" | \"Dani\"");
        // The planner starts from the selective end; the answer must not change.
        assert_eq!(run(g, "MATCH (a)-[:KNOWS]->(b)-[:KNOWS]->(c:Person {name:'Dani'}) RETURN a.name ORDER BY a.name"), "\"Ana\"\n\"Beto\"");
        assert_eq!(run(g, "MATCH (a:Person)-[:LIVES_IN]->(c)<-[:LIVES_IN]-(b:Person) WHERE a.name < b.name RETURN a.name, b.name ORDER BY a.name"), "\"Ana\" | \"Beto\"\n\"Caro\" | \"Dani\"");
        assert_eq!(run(g, "MATCH (a:Person {name:'Ana'})-[r]->(x) RETURN type(r), count(*) ORDER BY type(r)"), "\"KNOWS\" | 2\n\"LIVES_IN\" | 1");
    });
}

#[test]
fn counts_use_degrees_and_agree_with_walking() {
    each_state(|g| {
        assert_eq!(run(g, "MATCH (p:Person) RETURN count(*)"), "4");
        assert_eq!(run(g, "MATCH (n) RETURN count(*)"), "6");
        assert_eq!(run(g, "MATCH (a:Person)-[:KNOWS]->(b) RETURN count(*)"), "4");
        assert_eq!(run(g, "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN count(*)"), "3");
        assert_eq!(run(g, "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN count(c)"), "3");
        assert_eq!(run(g, "MATCH (a)-[]->(b) RETURN count(*)"), "8");
        assert_eq!(run(g, "MATCH (a)-[]-(b) RETURN count(*)"), "16");
        assert_eq!(run(g, "MATCH (a:Person)-[:KNOWS]-(b)-[:KNOWS]-(c) RETURN count(*)"), "10");
    });
}

#[test]
fn aggregation_grouping_distinct() {
    each_state(|g| {
        assert_eq!(run(g, "MATCH (p:Person)-[:LIVES_IN]->(c) RETURN c.name, count(*) AS n, avg(p.age), collect(p.name) ORDER BY c.name"), "\"Cusco\" | 2 | 35.5 | [\"Ana\",\"Beto\"]\n\"Lima\" | 2 | 33.0 | [\"Caro\",\"Dani\"]");
        assert_eq!(run(g, "MATCH (p:Person) RETURN min(p.age), max(p.age), sum(p.age), count(DISTINCT p.age)"), "25 | 41 | 137 | 3");
        assert_eq!(run(g, "MATCH (p:Person) RETURN DISTINCT p.age ORDER BY p.age"), "25\n30\n41");
        assert_eq!(run(g, "MATCH (p:Person)-[:KNOWS]->(f) WITH p, count(f) AS friends WHERE friends > 1 RETURN p.name, friends"), "\"Ana\" | 2");
        assert_eq!(run(g, "MATCH (p:Person) WHERE p.age > 100 RETURN count(*), sum(p.age)"), "0 | 0");
        assert_eq!(run(g, "MATCH (p:Person) RETURN p.age, count(*) AS n ORDER BY n DESC, p.age LIMIT 1"), "41 | 2");
    });
}

#[test]
fn optional_unwind_with_case_and_functions() {
    each_state(|g| {
        assert_eq!(run(g, "MATCH (p:Person) OPTIONAL MATCH (p)-[:KNOWS]->(f) RETURN p.name, count(f) ORDER BY p.name"), "\"Ana\" | 2\n\"Beto\" | 1\n\"Caro\" | 1\n\"Dani\" | 0");
        assert_eq!(run(g, "UNWIND [1,2,3] AS x RETURN x * 2 AS y ORDER BY y DESC"), "6\n4\n2");
        assert_eq!(run(g, "UNWIND ['Ana','Dani'] AS n MATCH (p:Person {name:n}) RETURN p.age ORDER BY p.age"), "30\n41");
        assert_eq!(run(g, "MATCH (p:Person {name:'Ana'}) RETURN CASE WHEN p.age < 18 THEN 'minor' ELSE 'adult' END, toUpper(p.name), size(p.name), labels(p), coalesce(p.nope, 7)"), "\"adult\" | \"ANA\" | 3 | [\"Person\"] | 7");
        assert_eq!(run(g, "RETURN 1 + 2 * 3, 7 / 2, 7.0 / 2, 2 ^ 10, 'a' + 'b', [1,2,3][1], [1,2,3,4][1..3], null IS NULL, 5 % 3"), "7 | 3 | 3.5 | 1024.0 | \"ab\" | 2 | [2,3] | true | 2");
        assert_eq!(run(g, "MATCH (p:Person {name:'Ana'}) RETURN p"), "{\"_id\":0,\"_label\":\"Person\",\"name\":\"Ana\",\"age\":30}");
        assert_eq!(run(g, "MATCH (p:Person {name:'Caro'}) RETURN outDegree(p), inDegree(p, 'KNOWS'), degree(p)"), "2 | 2 | 4");
    });
}

#[test]
fn variable_length_and_shortest_paths() {
    each_state(|g| {
        assert_eq!(run(g, "MATCH (a:Person {name:'Ana'})-[:KNOWS*1..3]->(b) RETURN b.name, count(*) ORDER BY b.name"), "\"Beto\" | 1\n\"Caro\" | 2\n\"Dani\" | 2");
        assert_eq!(run(g, "MATCH (a:Person {name:'Ana'})-[:KNOWS*2]->(b) RETURN DISTINCT b.name ORDER BY b.name"), "\"Caro\"\n\"Dani\"");
        assert_eq!(run(g, "MATCH (a:Person {name:'Ana'}), (d:Person {name:'Dani'}) MATCH p = shortestPath((a)-[:KNOWS*..5]->(d)) RETURN length(p), nodes(p)[0].name, size(relationships(p))"), "2 | \"Ana\" | 2");
        assert_eq!(run(g, "MATCH (a:Person {name:'Dani'}), (d:Person {name:'Ana'}) MATCH p = shortestPath((a)-[:KNOWS*..5]->(d)) RETURN length(p)"), "");
        assert_eq!(run(g, "MATCH p = (a:Person {name:'Ana'})-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN length(p), size(nodes(p)) ORDER BY c.name"), "2 | 3\n2 | 3");
    });
}

#[test]
fn writes_are_atomic_and_visible() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    social(&mut g);
    g.checkpoint().unwrap();
    assert_eq!(run(&mut g, "MATCH (p:Person {name:'Ana'}) SET p.age = p.age + 1, p.nick = 'ani' RETURN p.age, p.nick"), "31 | \"ani\"");
    assert_eq!(run(&mut g, "MATCH (p:Person {name:'Ana'}) REMOVE p.nick RETURN p.nick"), "null");
    assert_eq!(run(&mut g, "MERGE (p:Person {name:'Ana'}) ON MATCH SET p.seen = true ON CREATE SET p.new = true RETURN p.seen, p.new"), "true | null");
    assert_eq!(run(&mut g, "MERGE (p:Person {name:'Eva'}) ON MATCH SET p.seen = true ON CREATE SET p.new = true RETURN p.seen, p.new"), "null | true");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'}), (e:Person {name:'Eva'}) MERGE (a)-[r:KNOWS]->(e) ON CREATE SET r.since = 2026 RETURN r.since"), "2026");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'}), (e:Person {name:'Eva'}) MERGE (a)-[r:KNOWS]->(e) RETURN count(*)"), "1");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'})-[:KNOWS]->(b) RETURN count(*)"), "3");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'})-[r:KNOWS]->(b:Person {name:'Beto'}) SET r.since = 1999 RETURN r.since"), "1999");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'})-[r:KNOWS]->(b:Person {name:'Beto'}) DELETE r"), "");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'})-[:KNOWS]->(b) RETURN b.name ORDER BY b.name"), "\"Caro\"\n\"Eva\"");
    // A failing statement leaves nothing behind.
    let before = run(&mut g, "MATCH (n) RETURN count(*)");
    assert!(g.query("CREATE (x:Person {name:'Tmp'}) WITH x MATCH (p:Person {name:'Caro'}) DELETE p", &Params::default()).is_err());
    assert_eq!(run(&mut g, "MATCH (n) RETURN count(*)"), before);
    assert_eq!(run(&mut g, "MATCH (p:Person {name:'Caro'}) DETACH DELETE p"), "");
    assert_eq!(run(&mut g, "MATCH (p:Person) RETURN count(*)"), "4");
    assert_eq!(run(&mut g, "MATCH (a)-[:KNOWS]->(b) RETURN count(*)"), "1");
    assert_eq!(run(&mut g, "UNWIND range(1, 100) AS i CREATE (:Num {v: i})"), "");
    assert_eq!(run(&mut g, "MATCH (n:Num) WHERE n.v % 10 = 0 RETURN sum(n.v)"), "550");
    drop(g);
    let mut g = open(d.path());
    assert_eq!(run(&mut g, "MATCH (p:Person) RETURN count(*)"), "4");
    assert_eq!(run(&mut g, "MATCH (n:Num) RETURN count(*)"), "100");
    assert_eq!(run(&mut g, "MATCH (a:Person {name:'Ana'}) RETURN a.age"), "31");
}

#[test]
fn indexes_change_the_plan_not_the_answer() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    run(&mut g, "UNWIND range(1, 2000) AS i CREATE (:Item {sku: 'S' + toString(i), n: i})");
    let q = "MATCH (i:Item) WHERE i.sku = 'S1500' RETURN i.n";
    assert_eq!(run(&mut g, q), "1500");
    run(&mut g, "CREATE UNIQUE INDEX ON :Item(sku)");
    assert_eq!(run(&mut g, q), "1500");
    assert!(g.query("CREATE (:Item {sku:'S7'})", &Params::default()).is_err());
    run(&mut g, "CHECKPOINT");
    assert_eq!(run(&mut g, q), "1500");
    run(&mut g, "MATCH (i:Item {sku:'S1500'}) SET i.sku = 'moved'");
    assert_eq!(run(&mut g, q), "");
    assert_eq!(run(&mut g, "MATCH (i:Item {sku:'moved'}) RETURN i.n"), "1500");
    assert_eq!(run(&mut g, "CALL db.labels() YIELD label, count RETURN label, count"), "\"Item\" | 2000");
}

#[test]
fn syntax_errors_are_explained() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    for bad in ["MATCH (a RETURN a", "RETURN x", "MATCH (a) RETURN", "FOO", "CREATE (a)", "CREATE (a:A)-[:A|B]->(b:B)", "CREATE (a:A)-[]->(b:B)"] {
        assert!(g.query(bad, &Params::default()).is_err(), "{bad} should fail");
    }
}

/// Counting through stored degrees must give exactly what walking every path gives.
/// `sum(1)` is not a count, so it forces the walk and serves as the reference.
#[test]
fn factorized_counts_equal_walked_counts() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    let mut s = 99u64;
    let mut rnd = |n: u64| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s % n
    };
    run(&mut g, "UNWIND range(0, 39) AS i CREATE (:A {v: i})");
    run(&mut g, "UNWIND range(40, 59) AS i CREATE (:B {v: i})");
    let mut seen = std::collections::HashSet::new();
    let mut add = |g: &mut Graph, n: usize, seen: &mut std::collections::HashSet<(u64, u64, &str)>, rnd: &mut dyn FnMut(u64) -> u64| {
        for _ in 0..n {
            let (a, b, t) = (rnd(60), rnd(60), if rnd(3) == 0 { "U" } else { "T" });
            // Self-loops are included on purpose; parallel edges are not (see docs/limits).
            if seen.insert((a, b, t)) {
                run(g, &format!("MATCH (a {{v: {a}}}), (b {{v: {b}}}) CREATE (a)-[:{t}]->(b)"));
            }
        }
    };
    add(&mut g, 260, &mut seen, &mut rnd);
    let patterns = [
        "(a:A)-[:T]->(b:A)-[:T]->(c:A)",
        "(a)-[:T]->(b)-[:T]->(c)",
        "(a)-[:T]->(b)<-[:T]-(c)",
        "(a)<-[:T]-(b)-[:T]->(c)",
        "(a)-[:T]->(b)-[:U]->(c)",
        "(a)<-[:U]-(b)-[:T]->(c)",
        "(a:A)-[:T]->(b)-[:T]->(c)-[:T]->(d)",
        "(a)-[]->(b)-[]->(c)",
        "(a)<-[]-(b)-[:T]->(c)",
        "(a:A)-[:T]->(b:B)",
        "(a:B)<-[:T]-(b)",
        "(a)-[:T]->(b), (b)-[:U]->(c)",
        "(a)-[:T]->(b)-[:T]->(c) WHERE b.v > 20",
        "(a)-[:T]->(b)-[:T]->(c) WHERE c.v > 20 AND a.v < 50",
        "(a:A)-[:T]->(b)-[:T]->(a)",
    ];
    let check = |g: &mut Graph, stage: &str| {
        for p in patterns {
            let fast = run(g, &format!("MATCH {p} RETURN count(*)"));
            let slow = run(g, &format!("MATCH {p} RETURN sum(1)"));
            assert_eq!(fast, slow, "{stage}: MATCH {p}");
            assert_ne!(fast, "", "{stage}: {p}");
        }
        for (key, counted) in [("b", "a"), ("a", "b"), ("b", "c")] {
            let p = "(a)-[:T]->(b)-[:T]->(c)";
            let fast = run(g, &format!("MATCH {p} RETURN {key}.v AS k, count({counted}) AS n ORDER BY k"));
            let slow = run(g, &format!("MATCH {p} RETURN {key}.v AS k, sum(1) AS n ORDER BY k"));
            assert_eq!(fast, slow, "{stage}: group by {key} count {counted}");
        }
        let fast = run(g, "MATCH (f)-[:T]->(p:A) WITH p, count(f) AS n ORDER BY n DESC, p.v LIMIT 3 RETURN p.v, n");
        let slow = run(g, "MATCH (f)-[:T]->(p:A) WITH p, sum(1) AS n ORDER BY n DESC, p.v LIMIT 3 RETURN p.v, n");
        assert_eq!(fast, slow, "{stage}: top followed");
    };
    check(&mut g, "delta");
    g.checkpoint().unwrap();
    check(&mut g, "checkpointed");
    add(&mut g, 60, &mut seen, &mut rnd);
    run(&mut g, "MATCH (a {v: 3})-[r:T]->(b) DELETE r");
    run(&mut g, "MATCH (a {v: 41}) DETACH DELETE a");
    check(&mut g, "base + delta");
    g.checkpoint().unwrap();
    check(&mut g, "re-checkpointed");
}

/// Whatever text arrives, the parser answers with a query or an error. It never panics, and
/// a statement that parses also runs or fails cleanly on a small graph.
#[test]
fn random_statements_never_panic() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    social(&mut g);
    let words = [
        "MATCH", "OPTIONAL", "WHERE", "RETURN", "WITH", "UNWIND", "AS", "CREATE", "MERGE", "SET", "DELETE", "DETACH", "REMOVE", "ORDER", "BY", "LIMIT", "SKIP",
        "DISTINCT", "AND", "OR", "NOT", "IN", "IS", "NULL", "CALL", "YIELD", "ON", "INDEX", "UNIQUE", "CASE", "WHEN", "THEN", "ELSE", "END", "DESC", "count", "collect",
        "sum", "shortestPath", "vector.search", "graph.ppr", "db.labels", "(", ")", "[", "]", "{", "}", ",", ":", ".", "|", "*", "+", "-", "/", "%", "=", "<>", "<", ">",
        "<=", ">=", "..", "->", "<-", "--", "$p", "a", "b", "r", "n", "Person", "City", "KNOWS", "LIVES_IN", "name", "age", "'x'", "\"y", "'", "1", "2.5", "-3", "1e999",
        "99999999999999999999", "true", "null", ";", "\n", "é", "\u{0}", "`", "//", "/*",
    ];
    let mut s = 2024u64;
    let mut rnd = |n: usize| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % n as u64) as usize
    };
    let starts = ["MATCH (a:Person)", "MATCH (a)-[r:KNOWS]->(b)", "RETURN", "UNWIND [1, 2] AS n", "CREATE (n:Person {name: 'z'})", "CALL db.labels()", "MATCH (a) WHERE a.age >", ""];
    let params = p(&[("p", Value::Int(1))]);
    let (mut parsed, mut ran) = (0, 0);
    for i in 0..6000 {
        let mut q = String::from(starts[rnd(starts.len())]);
        for _ in 0..rnd(14) {
            q.push(' ');
            q.push_str(words[rnd(words.len())]);
        }
        if let Ok(_) = awanadb::parse(&q) {
            parsed += 1;
            // Writes are rolled back by the graph itself when a statement fails; successful
            // ones are fine too. Every 500 statements the graph must still answer.
            if g.query(&q, &params).is_ok() {
                ran += 1;
            }
        }
        if i % 500 == 0 {
            assert!(run(&mut g, "MATCH (n) RETURN count(*)").parse::<i64>().is_ok());
        }
    }
    assert!(parsed > 50 && ran > 20, "the generator should produce some valid statements: parsed {parsed}, ran {ran}");
}
