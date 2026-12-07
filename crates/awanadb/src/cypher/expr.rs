//! Expression evaluation.
use super::ast::*;
use crate::error::{q, Error, Result};
use crate::store::graph::{Dir, Graph};
use crate::value::{to_vector, Value};
use ahash::AHashMap;
use std::cmp::Ordering;

pub type Params = AHashMap<String, Value>;

pub struct Env<'a> {
    pub params: &'a Params,
    /// Finished aggregate values, while a grouped projection is being finalized.
    pub aggs: Option<&'a [Value]>,
}

fn cmp(a: &Value, b: &Value) -> Option<Ordering> {
    use Value::*;
    match (a, b) {
        (Null, _) | (_, Null) => None,
        (Int(_) | Float(_), Int(_) | Float(_)) | (Str(_), Str(_)) | (Bool(_), Bool(_)) | (List(_), List(_)) => Some(a.total_cmp(b)),
        _ => None,
    }
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut d, mut na, mut nb) = (0f32, 0f32, 0f32);
    for (x, y) in a.iter().zip(b.iter()) {
        d += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        d / (na.sqrt() * nb.sqrt())
    }
}

impl<'a> Env<'a> {
    pub fn eval(&self, g: &Graph, e: &Expr, row: &[Value]) -> Result<Value> {
        Ok(match e {
            Expr::Lit(v) => v.clone(),
            Expr::Param(p) => match self.params.get(p) {
                Some(v) => v.clone(),
                None => return q(format!("missing parameter ${p}")),
            },
            Expr::Var(i) => row.get(*i).cloned().unwrap_or(Value::Null),
            Expr::Prop(base, name, id) => {
                // Fast path: a property of a node variable.
                if let Expr::Var(i) = base.as_ref() {
                    if let Some(Value::Node(n)) = row.get(*i) {
                        let pid = if *id != u16::MAX { Some(*id) } else { g.cat.prop(name) };
                        return Ok(match pid {
                            Some(p) => g.prop(*n, p),
                            None => Value::Null,
                        });
                    }
                }
                match self.eval(g, base, row)? {
                    Value::Node(n) => match g.cat.prop(name) {
                        Some(p) => g.prop(n, p),
                        None => Value::Null,
                    },
                    Value::Edge(ed) => match g.cat.prop(name) {
                        Some(p) => g.edge_prop(&ed, p),
                        None => Value::Null,
                    },
                    Value::Map(m) => m.into_iter().find(|(k, _)| k == name).map(|(_, v)| v).unwrap_or(Value::Null),
                    Value::Null => Value::Null,
                    v => return q(format!("cannot read .{name} of a {}", v.type_name())),
                }
            }
            Expr::Not(x) => match self.eval(g, x, row)? {
                Value::Bool(b) => Value::Bool(!b),
                Value::Null => Value::Null,
                v => return q(format!("NOT needs a boolean, got {}", v.type_name())),
            },
            Expr::Neg(x) => match self.eval(g, x, row)? {
                Value::Int(i) => Value::Int(-i),
                Value::Float(f) => Value::Float(-f),
                Value::Null => Value::Null,
                v => return q(format!("cannot negate a {}", v.type_name())),
            },
            Expr::IsNull(x, neg) => Value::Bool(self.eval(g, x, row)?.is_null() != *neg),
            Expr::List(xs) => {
                let mut out = Vec::with_capacity(xs.len());
                for x in xs {
                    out.push(self.eval(g, x, row)?);
                }
                Value::List(out)
            }
            Expr::Map(kv) => {
                let mut out = Vec::with_capacity(kv.len());
                for (k, x) in kv {
                    out.push((k.clone(), self.eval(g, x, row)?));
                }
                Value::Map(out)
            }
            Expr::Agg(i, ..) => match self.aggs {
                Some(a) => a[*i].clone(),
                None => return q("aggregate used outside a projection"),
            },
            Expr::Case(op, whens, els) => {
                let operand = match op {
                    Some(o) => Some(self.eval(g, o, row)?),
                    None => None,
                };
                for (c, r) in whens {
                    let cv = self.eval(g, c, row)?;
                    let hit = match &operand {
                        Some(o) => o.eq3(&cv) == Some(true),
                        None => cv.truthy(),
                    };
                    if hit {
                        return self.eval(g, r, row);
                    }
                }
                match els {
                    Some(x) => self.eval(g, x, row)?,
                    None => Value::Null,
                }
            }
            Expr::Index(b, i) => match (self.eval(g, b, row)?, self.eval(g, i, row)?) {
                (Value::List(l) | Value::Path(l), Value::Int(i)) => {
                    let n = l.len() as i64;
                    let k = if i < 0 { n + i } else { i };
                    if k < 0 || k >= n {
                        Value::Null
                    } else {
                        l[k as usize].clone()
                    }
                }
                (Value::Vector(v), Value::Int(i)) => v.get(i as usize).map(|x| Value::Float(*x as f64)).unwrap_or(Value::Null),
                (Value::Map(m), Value::Str(k)) => m.into_iter().find(|(x, _)| x.as_str() == k.as_ref()).map(|(_, v)| v).unwrap_or(Value::Null),
                (Value::Node(n), Value::Str(k)) => g.cat.prop(&k).map(|p| g.prop(n, p)).unwrap_or(Value::Null),
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (a, b) => return q(format!("cannot index a {} with a {}", a.type_name(), b.type_name())),
            },
            Expr::Slice(b, lo, hi) => {
                let Value::List(l) = self.eval(g, b, row)? else { return Ok(Value::Null) };
                let n = l.len() as i64;
                let fix = |v: Option<i64>, d: i64| -> usize {
                    let x = v.unwrap_or(d);
                    (if x < 0 { n + x } else { x }).clamp(0, n) as usize
                };
                let lo = match lo {
                    Some(x) => self.eval(g, x, row)?.as_i64(),
                    None => None,
                };
                let hi = match hi {
                    Some(x) => self.eval(g, x, row)?.as_i64(),
                    None => None,
                };
                let (a, z) = (fix(lo, 0), fix(hi, n));
                Value::List(if a < z { l[a..z].to_vec() } else { vec![] })
            }
            Expr::Bin(op, l, r) => {
                let a = self.eval(g, l, row)?;
                // Short-circuit the logical operators (three-valued).
                match op {
                    BinOp::And => {
                        if matches!(a, Value::Bool(false)) {
                            return Ok(Value::Bool(false));
                        }
                        let b = self.eval(g, r, row)?;
                        return Ok(match (a, b) {
                            (_, Value::Bool(false)) => Value::Bool(false),
                            (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                            _ => Value::Null,
                        });
                    }
                    BinOp::Or => {
                        if matches!(a, Value::Bool(true)) {
                            return Ok(Value::Bool(true));
                        }
                        let b = self.eval(g, r, row)?;
                        return Ok(match (a, b) {
                            (_, Value::Bool(true)) => Value::Bool(true),
                            (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                            _ => Value::Null,
                        });
                    }
                    _ => {}
                }
                let b = self.eval(g, r, row)?;
                match op {
                    BinOp::Xor => match (a, b) {
                        (Value::Bool(x), Value::Bool(y)) => Value::Bool(x ^ y),
                        _ => Value::Null,
                    },
                    BinOp::Eq => a.eq3(&b).map(Value::Bool).unwrap_or(Value::Null),
                    BinOp::Ne => a.eq3(&b).map(|x| Value::Bool(!x)).unwrap_or(Value::Null),
                    BinOp::Lt => cmp(&a, &b).map(|o| Value::Bool(o == Ordering::Less)).unwrap_or(Value::Null),
                    BinOp::Le => cmp(&a, &b).map(|o| Value::Bool(o != Ordering::Greater)).unwrap_or(Value::Null),
                    BinOp::Gt => cmp(&a, &b).map(|o| Value::Bool(o == Ordering::Greater)).unwrap_or(Value::Null),
                    BinOp::Ge => cmp(&a, &b).map(|o| Value::Bool(o != Ordering::Less)).unwrap_or(Value::Null),
                    BinOp::In => match (&a, &b) {
                        (Value::Null, _) | (_, Value::Null) => Value::Null,
                        (_, Value::List(l)) => Value::Bool(l.iter().any(|x| x.eq3(&a) == Some(true))),
                        _ => return q("IN needs a list on the right"),
                    },
                    BinOp::StartsWith | BinOp::EndsWith | BinOp::Contains => match (&a, &b) {
                        (Value::Str(x), Value::Str(y)) => Value::Bool(match op {
                            BinOp::StartsWith => x.starts_with(y.as_ref()),
                            BinOp::EndsWith => x.ends_with(y.as_ref()),
                            _ => x.contains(y.as_ref()),
                        }),
                        _ => Value::Null,
                    },
                    BinOp::Add => match (a, b) {
                        (Value::Null, _) | (_, Value::Null) => Value::Null,
                        (Value::Int(x), Value::Int(y)) => Value::Int(x.wrapping_add(y)),
                        (Value::Str(x), Value::Str(y)) => Value::from(format!("{x}{y}")),
                        (Value::Str(x), y @ (Value::Int(_) | Value::Float(_))) => Value::from(format!("{x}{}", display(&y))),
                        (x @ (Value::Int(_) | Value::Float(_)), Value::Str(y)) => Value::from(format!("{}{y}", display(&x))),
                        (Value::List(mut x), Value::List(y)) => {
                            x.extend(y);
                            Value::List(x)
                        }
                        (Value::List(mut x), y) => {
                            x.push(y);
                            Value::List(x)
                        }
                        (x, y) => match (x.as_f64(), y.as_f64()) {
                            (Some(x), Some(y)) => Value::Float(x + y),
                            _ => return q("cannot add these values"),
                        },
                    },
                    BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow => match (&a, &b) {
                        (Value::Null, _) | (_, Value::Null) => Value::Null,
                        (Value::Int(x), Value::Int(y)) if *op != BinOp::Pow => match op {
                            BinOp::Sub => Value::Int(x.wrapping_sub(*y)),
                            BinOp::Mul => Value::Int(x.wrapping_mul(*y)),
                            BinOp::Div => {
                                if *y == 0 {
                                    return q("division by zero");
                                }
                                Value::Int(x.wrapping_div(*y))
                            }
                            _ => {
                                if *y == 0 {
                                    return q("division by zero");
                                }
                                Value::Int(x.wrapping_rem(*y))
                            }
                        },
                        _ => match (a.as_f64(), b.as_f64()) {
                            (Some(x), Some(y)) => Value::Float(match op {
                                BinOp::Sub => x - y,
                                BinOp::Mul => x * y,
                                BinOp::Div => x / y,
                                BinOp::Mod => x % y,
                                _ => x.powf(y),
                            }),
                            _ => return q("arithmetic needs numbers"),
                        },
                    },
                    BinOp::And | BinOp::Or => unreachable!(),
                }
            }
            Expr::Func(name, args) => {
                let mut a = Vec::with_capacity(args.len());
                for x in args {
                    a.push(self.eval(g, x, row)?);
                }
                func(g, name, a)?
            }
        })
    }

    pub fn truthy(&self, g: &Graph, e: &Expr, row: &[Value]) -> Result<bool> {
        Ok(self.eval(g, e, row)?.truthy())
    }
}

pub fn display(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Str(s) => s.to_string(),
        other => crate::json::to_json_plain(other).to_string(),
    }
}

fn func(g: &Graph, name: &str, mut a: Vec<Value>) -> Result<Value> {
    let arg = |i: usize| -> &Value { a.get(i).unwrap_or(&Value::Null) };
    let need = |n: usize| -> Result<()> {
        if a.len() == n {
            Ok(())
        } else {
            Err(Error::Query(format!("{name}() takes {n} argument(s), got {}", a.len())))
        }
    };
    Ok(match name {
        "id" => match arg(0) {
            Value::Node(n) => Value::Int(n.0 as i64),
            _ => Value::Null,
        },
        "labels" => match arg(0) {
            Value::Node(n) => Value::List(vec![Value::str(&g.cat.labels[n.label() as usize])]),
            _ => Value::Null,
        },
        "label" => match arg(0) {
            Value::Node(n) => Value::str(&g.cat.labels[n.label() as usize]),
            _ => Value::Null,
        },
        "type" => match arg(0) {
            Value::Edge(e) => Value::str(&g.cat.types[e.ty as usize]),
            _ => Value::Null,
        },
        "startnode" => match arg(0) {
            Value::Edge(e) => Value::Node(e.src),
            _ => Value::Null,
        },
        "endnode" => match arg(0) {
            Value::Edge(e) => Value::Node(e.dst),
            _ => Value::Null,
        },
        "properties" => match arg(0) {
            Value::Node(n) => Value::Map(g.props(*n).into_iter().map(|(k, v)| (g.cat.props[k as usize].clone(), v)).collect()),
            Value::Edge(e) => Value::Map(g.edge_props(e.ty, &e.props).into_iter().map(|(k, v)| (g.cat.props[k as usize].clone(), v)).collect()),
            Value::Map(m) => Value::Map(m.clone()),
            _ => Value::Null,
        },
        "keys" => match arg(0) {
            Value::Node(n) => Value::List(g.props(*n).into_iter().map(|(k, _)| Value::str(&g.cat.props[k as usize])).collect()),
            Value::Edge(e) => Value::List(g.edge_props(e.ty, &e.props).into_iter().map(|(k, _)| Value::str(&g.cat.props[k as usize])).collect()),
            Value::Map(m) => Value::List(m.iter().map(|(k, _)| Value::str(k)).collect()),
            _ => Value::Null,
        },
        "degree" | "outdegree" | "indegree" => match arg(0) {
            Value::Node(n) => {
                let ty = match arg(1) {
                    Value::Str(s) => match g.cat.etype(s) {
                        Some(t) => Some(t),
                        None => return Ok(Value::Int(0)),
                    },
                    _ => None,
                };
                let d = match name {
                    "outdegree" => Dir::Out,
                    "indegree" => Dir::In,
                    _ => Dir::Both,
                };
                Value::Int(g.degree(*n, d, ty) as i64)
            }
            _ => Value::Null,
        },
        "size" | "length" => match arg(0) {
            Value::List(l) => Value::Int(l.len() as i64),
            Value::Path(p) => Value::Int((p.len() / 2) as i64),
            Value::Str(s) => Value::Int(s.chars().count() as i64),
            Value::Vector(v) => Value::Int(v.len() as i64),
            Value::Map(m) => Value::Int(m.len() as i64),
            _ => Value::Null,
        },
        "nodes" => match arg(0) {
            Value::Path(p) => Value::List(p.iter().step_by(2).cloned().collect()),
            _ => Value::Null,
        },
        "relationships" | "rels" => match arg(0) {
            Value::Path(p) => Value::List(p.iter().skip(1).step_by(2).cloned().collect()),
            _ => Value::Null,
        },
        "head" => match arg(0) {
            Value::List(l) => l.first().cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
        "last" => match arg(0) {
            Value::List(l) => l.last().cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
        "range" => {
            let (s, e, st) = (arg(0).as_i64().unwrap_or(0), arg(1).as_i64().unwrap_or(0), arg(2).as_i64().unwrap_or(1).max(1));
            Value::List((s..=e).step_by(st as usize).map(Value::Int).collect())
        }
        "coalesce" => a.into_iter().find(|v| !v.is_null()).unwrap_or(Value::Null),
        "exists" => Value::Bool(!arg(0).is_null()),
        "tolower" | "lower" => arg(0).as_str().map(|s| Value::from(s.to_lowercase())).unwrap_or(Value::Null),
        "toupper" | "upper" => arg(0).as_str().map(|s| Value::from(s.to_uppercase())).unwrap_or(Value::Null),
        "trim" => arg(0).as_str().map(|s| Value::from(s.trim())).unwrap_or(Value::Null),
        "tostring" => match arg(0) {
            Value::Null => Value::Null,
            v => Value::from(display(v)),
        },
        "tointeger" | "toint" => match arg(0) {
            Value::Str(s) => s.trim().parse::<i64>().map(Value::Int).unwrap_or(Value::Null),
            v => v.as_i64().map(Value::Int).unwrap_or(Value::Null),
        },
        "tofloat" => match arg(0) {
            Value::Str(s) => s.trim().parse::<f64>().map(Value::Float).unwrap_or(Value::Null),
            v => v.as_f64().map(Value::Float).unwrap_or(Value::Null),
        },
        "abs" => match arg(0) {
            Value::Int(i) => Value::Int(i.abs()),
            Value::Float(f) => Value::Float(f.abs()),
            _ => Value::Null,
        },
        "round" | "floor" | "ceil" | "sqrt" | "log" | "exp" => match arg(0).as_f64() {
            Some(f) => Value::Float(match name {
                "round" => f.round(),
                "floor" => f.floor(),
                "ceil" => f.ceil(),
                "sqrt" => f.sqrt(),
                "log" => f.ln(),
                _ => f.exp(),
            }),
            None => Value::Null,
        },
        "substring" => match arg(0) {
            Value::Str(s) => {
                let st = arg(1).as_i64().unwrap_or(0).max(0) as usize;
                let len = arg(2).as_i64().map(|x| x.max(0) as usize).unwrap_or(usize::MAX);
                Value::from(s.chars().skip(st).take(len).collect::<String>())
            }
            _ => Value::Null,
        },
        "split" => match (arg(0), arg(1)) {
            (Value::Str(s), Value::Str(d)) => Value::List(s.split(d.as_ref()).map(Value::str).collect()),
            _ => Value::Null,
        },
        "replace" => match (arg(0), arg(1), arg(2)) {
            (Value::Str(s), Value::Str(x), Value::Str(y)) => Value::from(s.replace(x.as_ref(), y)),
            _ => Value::Null,
        },
        "timestamp" => Value::Int(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)),
        "vector" => {
            need(1)?;
            match to_vector(&a.remove(0)) {
                Some(v) => Value::Vector(v),
                None => return q("vector() needs a list of numbers"),
            }
        }
        "vector.cosine" | "cosine" => match (to_vector(arg(0)), to_vector(arg(1))) {
            (Some(x), Some(y)) => Value::Float(cosine(&x, &y) as f64),
            _ => Value::Null,
        },
        _ => return q(format!("unknown function {name}()")),
    })
}
