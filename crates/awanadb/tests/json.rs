//! Numbers that arrive as JSON must be stored and returned exactly.
use awanadb::{Graph, Options};
use serde_json::{json, Value as J};

/// Sends each number as JSON text, stores it, closes the graph, and reads it back as JSON text.
#[test]
fn json_floats_survive_exactly() {
    let mut xs: Vec<f64> = vec![1198.1401291776, 0.1, 1e-7, 123456789.123456789, f64::MAX, f64::MIN_POSITIVE, 5e-324, -2.5];
    let mut s = 42u64;
    while xs.len() < 5000 {
        // xorshift over the bit patterns: every exponent, not just everyday numbers
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let x = f64::from_bits(s);
        if x.is_finite() {
            xs.push(x);
        }
        xs.push((s >> 11) as f64 / (1u64 << 53) as f64 * 20000.0);
    }
    let text = serde_json::to_string(&json!({ "xs": xs })).unwrap();
    let params = awanadb::db::params_from_json(&serde_json::from_str::<J>(&text).unwrap());

    let dir = tempfile::tempdir().unwrap();
    let mut g = Graph::open(dir.path(), Options::default()).unwrap();
    g.query("UNWIND $xs AS x CREATE (:N {x: x})", &params).unwrap();
    drop(g);
    let mut g = Graph::open(dir.path(), Options::default()).unwrap();
    let r = g.query("MATCH (n:N) RETURN n.x ORDER BY id(n)", &Default::default()).unwrap();
    assert_eq!(r.rows.len(), xs.len());
    let changed: Vec<_> = r.rows.iter().zip(&xs).filter_map(|(row, x)| {
        let back: f64 = awanadb::json::to_json(&g, &row[0]).to_string().parse().unwrap();
        (back.to_bits() != x.to_bits()).then_some((*x, back))
    }).collect();
    assert!(changed.is_empty(), "{} of {} numbers changed, first: {:?}", changed.len(), xs.len(), changed.first());
}
