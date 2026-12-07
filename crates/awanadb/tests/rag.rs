use awanadb::index::ppr::{ppr, PprOptions};
use awanadb::index::vector_search;
use awanadb::{Graph, NodeId, Options, Params, Value};

fn open(d: &std::path::Path) -> Graph {
    Graph::open(d, Options { sync: false, ..Default::default() }).unwrap()
}

/// Deterministic pseudo-random vectors grouped around a few centres, like real embeddings.
fn vectors(n: usize, dim: usize) -> Vec<Vec<f32>> {
    let mut s = 42u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        ((s >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5
    };
    let centres: Vec<Vec<f32>> = (0..20).map(|_| (0..dim).map(|_| rnd()).collect()).collect();
    (0..n).map(|i| centres[i % 20].iter().map(|c| c + 0.35 * rnd()).collect()).collect()
}

fn exact(vs: &[Vec<f32>], q: &[f32], k: usize) -> Vec<u64> {
    let mut s: Vec<(f32, u64)> = vs.iter().enumerate().map(|(i, v)| (awanadb::cypher::expr::cosine(q, v), i as u64)).collect();
    s.sort_by(|a, b| b.0.total_cmp(&a.0));
    s.into_iter().take(k).map(|x| x.1).collect()
}

#[test]
fn vector_search_is_exact_on_the_delta_and_accurate_on_the_index() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    let vs = vectors(3000, 48);
    g.query("CREATE VECTOR INDEX ON :Doc(emb)", &Params::default()).unwrap();
    let (doc, emb, n) = (g.cat.label("Doc").unwrap(), g.cat.prop("emb").unwrap(), g.intern_prop("n").unwrap());
    for (i, v) in vs.iter().enumerate().take(2500) {
        g.create_node(doc, vec![(emb, v.clone().into()), (n, (i as i64).into())]).unwrap();
    }
    g.commit().unwrap();
    let recall = |g: &Graph, upto: usize| -> f64 {
        let mut hit = 0;
        for qi in (0..upto).step_by(upto / 50) {
            let want = exact(&vs[..upto], &vs[qi], 10);
            let got: Vec<u64> = vector_search(g, doc, emb, &vs[qi], 10, 100).into_iter().map(|(id, _)| id.offset()).collect();
            hit += want.iter().filter(|w| got.contains(w)).count();
        }
        hit as f64 / 500.0
    };
    assert_eq!(recall(&g, 2500), 1.0, "rows not yet checkpointed are scanned exactly");
    g.checkpoint().unwrap();
    assert!(g.ix.vector.contains_key(&(doc, emb)));
    let r = recall(&g, 2500);
    assert!(r > 0.95, "HNSW recall@10 was {r}");
    // New rows extend the stored index instead of rebuilding it; results stay current in between.
    for (i, v) in vs.iter().enumerate().skip(2500) {
        g.create_node(doc, vec![(emb, v.clone().into()), (n, (i as i64).into())]).unwrap();
    }
    g.commit().unwrap();
    assert!(recall(&g, 3000) > 0.95);
    g.checkpoint().unwrap();
    drop(g);
    let mut g = open(d.path());
    let r = recall(&g, 3000);
    assert!(r > 0.95, "after extend + reopen recall@10 was {r}");
    // Deleted and changed rows never come back stale.
    g.query("MATCH (d:Doc {n: 7}) DETACH DELETE d", &Params::default()).unwrap();
    g.query("MATCH (d:Doc {n: 8}) SET d.emb = $v", &[("v".to_string(), Value::from(vs[100].clone()))].into_iter().collect()).unwrap();
    let got: Vec<u64> = vector_search(&g, doc, emb, &vs[7], 5, 100).into_iter().map(|(id, _)| id.offset()).collect();
    assert!(!got.contains(&7));
    let got = vector_search(&g, doc, emb, &vs[100], 2, 100);
    assert!(got.iter().any(|(id, s)| id.offset() == 8 && *s > 0.999), "the updated vector is found at its new position");
    // The same search through Cypher.
    let r = g.query("CALL vector.search('Doc', 'emb', $q, 3) YIELD node, score RETURN node.n, score", &[("q".to_string(), Value::from(vs[42].clone()))].into_iter().collect()).unwrap();
    assert_eq!(r.rows[0][0].as_i64(), Some(42));
    assert!(r.rows[0][1].as_f64().unwrap() > 0.999);
}

#[test]
fn text_search_ranks_by_bm25_before_and_after_checkpoint() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    let q = |g: &mut Graph, s: &str| g.query(s, &Params::default()).unwrap();
    q(&mut g, "CREATE TEXT INDEX ON :Note(body)");
    q(&mut g, "CREATE (:Note {id: 1, body: 'The quipu was a recording device made of knotted cords'}),
                      (:Note {id: 2, body: 'Awana means to weave. Weaving cords into cloth takes a loom'}),
                      (:Note {id: 3, body: 'A database stores records'}),
                      (:Note {id: 4, body: 'Cords, cords and more cords: knots on cords'})");
    let ids = |g: &mut Graph, query: &str| -> Vec<i64> {
        let r = g.query("CALL text.search('Note', 'body', $q, 10) YIELD node, score RETURN node.id", &[("q".to_string(), Value::from(query))].into_iter().collect()).unwrap();
        r.rows.iter().map(|r| r[0].as_i64().unwrap()).collect()
    };
    for round in 0..2 {
        assert_eq!(ids(&mut g, "knotted cords"), vec![1, 4, 2], "round {round}");
        assert_eq!(ids(&mut g, "WEAVE loom"), vec![2]);
        assert_eq!(ids(&mut g, "nothing here"), Vec::<i64>::new());
        q(&mut g, "CHECKPOINT");
    }
    q(&mut g, "CREATE (:Note {id: 5, body: 'a loom, a loom, my kingdom for a loom'})");
    q(&mut g, "MATCH (n:Note {id: 2}) SET n.body = 'rewritten'");
    assert_eq!(ids(&mut g, "loom"), vec![5]);
}

#[test]
fn personalized_pagerank_matches_power_iteration() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    // A ring of 40 nodes with a few chords.
    g.query("UNWIND range(0, 39) AS i CREATE (:N {i: i})", &Params::default()).unwrap();
    g.query("MATCH (a:N), (b:N) WHERE b.i = (a.i + 1) % 40 OR (a.i % 7 = 0 AND b.i = (a.i * 3 + 5) % 40) CREATE (a)-[:E]->(b)", &Params::default()).unwrap();
    let l = g.cat.label("N").unwrap();
    let seeds = vec![(NodeId::new(l, 3), 2.0), (NodeId::new(l, 20), 1.0)];
    let alpha = 0.5;
    // Reference: dense power iteration on the undirected graph.
    let n = 40;
    let mut adj = vec![vec![]; n];
    for u in 0..n {
        g.edges(NodeId::new(l, u as u64), awanadb::Dir::Both, None, &mut |_, o, _| {
            adj[u].push(o.offset() as usize);
            true
        });
    }
    let mut s = vec![0.0; n];
    s[3] = 2.0 / 3.0;
    s[20] = 1.0 / 3.0;
    let mut p = s.clone();
    for _ in 0..200 {
        let mut next: Vec<f64> = s.iter().map(|x| alpha * x).collect();
        for u in 0..n {
            for &v in &adj[u] {
                next[v] += (1.0 - alpha) * p[u] / adj[u].len() as f64;
            }
        }
        p = next;
    }
    for (round, g) in [&g].iter().enumerate() {
        let got = ppr(g, &seeds, &PprOptions { alpha, eps: 1e-10, ..Default::default() });
        let total: f64 = got.values().sum();
        assert!((total - 1.0).abs() < 1e-3, "ranks sum to {total}");
        for u in 0..n {
            let x = got.get(&NodeId::new(l, u as u64)).copied().unwrap_or(0.0);
            assert!((x - p[u]).abs() < 1e-4, "round {round} node {u}: push {x} vs power {}", p[u]);
        }
    }
    g.checkpoint().unwrap();
    let got = ppr(&g, &seeds, &PprOptions { alpha, eps: 1e-10, ..Default::default() });
    assert!((got[&NodeId::new(l, 3)] - p[3]).abs() < 1e-4);
    let r = g.query("MATCH (a:N {i: 3}) WITH collect(a) AS s CALL graph.ppr(s, {limit: 3}) YIELD node, score RETURN node.i, score", &Params::default()).unwrap();
    assert_eq!(r.rows[0][0].as_i64(), Some(3));
    assert_eq!(r.rows.len(), 3);
}

#[test]
fn retrieve_fuses_vector_text_and_graph() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    let q = |g: &mut Graph, s: &str| g.query(s, &Params::default()).unwrap();
    q(&mut g, "CREATE VECTOR INDEX ON :Chunk(emb)");
    q(&mut g, "CREATE TEXT INDEX ON :Chunk(text)");
    q(&mut g, "CREATE (c1:Chunk {id: 1, text: 'Cusco was the capital of the Inca empire', emb: [1.0, 0.0, 0.0]}),
                      (c2:Chunk {id: 2, text: 'Pachacuti rebuilt the city in stone', emb: [0.0, 1.0, 0.0]}),
                      (c3:Chunk {id: 3, text: 'Lima is on the coast', emb: [0.0, 0.0, 1.0]}),
                      (e1:Entity {name: 'Cusco'}), (e2:Entity {name: 'Pachacuti'}),
                      (c1)-[:MENTIONS]->(e1), (c2)-[:MENTIONS]->(e1), (c2)-[:MENTIONS]->(e2), (e2)-[:RULED]->(e1)");
    for _ in 0..2 {
        // Chunk 2 shares no word and no direction with the query; only the graph links it to chunk 1.
        let r = q(&mut g, "CALL graph.retrieve({label: 'Chunk', vector: {property: 'emb', value: [0.9, 0.1, 0.0], k: 1}, text: {property: 'text', query: 'Inca capital', k: 1}, limit: 3}) YIELD node, score RETURN node.id, score");
        let ids: Vec<i64> = r.rows.iter().map(|r| r[0].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![1, 2]);
        q(&mut g, "CHECKPOINT");
    }
}

/// `link` reaches seeds through linking nodes: the fact nearest to the question points at an
/// entity, and the passage that mentions that entity wins although its own vector is far.
#[test]
fn retrieve_links_through_facts() {
    let d = tempfile::tempdir().unwrap();
    let mut g = open(d.path());
    for q in [
        "CREATE VECTOR INDEX ON :Fact(emb)",
        "CREATE VECTOR INDEX ON :Passage(emb)",
        "CREATE (:Passage {pid: 'near', emb: [0.9, 0.1, 0.0]}), (:Passage {pid: 'far', emb: [0.0, 0.1, 0.9]}), (:Passage {pid: 'other', emb: [0.0, 1.0, 0.0]})",
        "CREATE (:Entity {name: 'cusco'}), (:Entity {name: 'lima'})",
        "CREATE (:Fact {text: 'cusco was the capital', emb: [1.0, 0.0, 0.0]}), (:Fact {text: 'lima is on the coast', emb: [0.0, 1.0, 0.0]})",
        "MATCH (f:Fact {text: 'cusco was the capital'}), (e:Entity {name: 'cusco'}) CREATE (f)-[:ABOUT]->(e)",
        "MATCH (f:Fact {text: 'lima is on the coast'}), (e:Entity {name: 'lima'}) CREATE (f)-[:ABOUT]->(e)",
        "MATCH (p:Passage {pid: 'far'}), (e:Entity {name: 'cusco'}) CREATE (p)-[:MENTIONS]->(e)",
        "MATCH (p:Passage {pid: 'other'}), (e:Entity {name: 'lima'}) CREATE (p)-[:MENTIONS]->(e)",
    ] {
        g.query(q, &Params::default()).unwrap();
    }
    let ask = "CALL graph.retrieve({label: 'Passage', limit: 1, types: ['MENTIONS'],
                 link: {label: 'Fact', property: 'emb', k: 1, via: 'ABOUT', keep: 1, rarity: 'MENTIONS'},
                 vector: {property: 'emb', value: [1.0, 0.0, 0.0], k: 3, weight: 0.05, scores: true}})
               YIELD node RETURN node.pid";
    for stage in ["delta", "checkpointed"] {
        let r = g.query(ask, &Params::default()).unwrap();
        assert_eq!(format!("{:?}", r.rows[0][0]).contains("far"), true, "{stage}: {:?}", r.rows);
        g.checkpoint().unwrap();
    }
}
