//! "Only additive changes after the freeze": compares the current schema
//! with a frozen one.
//!
//! Allowed: new types, methods, optional fields, enum values, union
//! variants; changed descriptions. Everything else is a break:
//! a removed type, method, field, enum value or variant; a field that
//! became required; a changed type, format or reference; another major
//! version.

use serde_json::{Map, Value};

pub fn check(old: &Value, new: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    let (ov, nv) = (
        old["x-api-version"].as_str().unwrap_or(""),
        new["x-api-version"].as_str().unwrap_or(""),
    );
    if wrangle_api::major(ov) != wrangle_api::major(nv) {
        errs.push(format!("major version changed: {ov} -> {nv}"));
    }
    let empty = Map::new();
    let od = old["$defs"].as_object().unwrap_or(&empty);
    let nd = new["$defs"].as_object().unwrap_or(&empty);
    for (name, o) in od {
        match nd.get(name) {
            Some(n) => cmp(o, n, name, &mut errs),
            None => errs.push(format!("type {name} was removed")),
        }
    }
    let methods = |v: &Value| -> Map<String, Value> {
        v["x-methods"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["name"].as_str()?.to_string(), m.clone())))
            .collect()
    };
    let (om, nm) = (methods(old), methods(new));
    for (name, o) in &om {
        match nm.get(name) {
            Some(n) => {
                cmp(
                    &o["params"],
                    &n["params"],
                    &format!("{name} params"),
                    &mut errs,
                );
                cmp(
                    &o["result"],
                    &n["result"],
                    &format!("{name} result"),
                    &mut errs,
                );
            }
            None => errs.push(format!("method {name} was removed")),
        }
    }
    errs
}

/// Identity of a union variant: its tag value, its const, its single key,
/// or its shape.
fn variant_key(v: &Value) -> String {
    if let Some(c) = v.get("const").and_then(Value::as_str) {
        return format!("const {c}");
    }
    if let Some(p) = v.get("properties").and_then(Value::as_object) {
        if let Some((k, c)) = p
            .iter()
            .find_map(|(k, x)| Some((k, x.get("const")?.as_str()?)))
        {
            return format!("{k}={c}");
        }
        if p.len() == 1 {
            return format!("key {}", p.keys().next().expect("one"));
        }
    }
    if let Some(r) = v.get("$ref").and_then(Value::as_str) {
        return format!("ref {r}");
    }
    if let Some(e) = v.get("enum") {
        return format!("enum {e}");
    }
    format!("type {}", v.get("type").cloned().unwrap_or(Value::Null))
}

fn cmp(o: &Value, n: &Value, at: &str, errs: &mut Vec<String>) {
    for k in ["$ref", "type", "format", "const"] {
        if o.get(k) != n.get(k) {
            errs.push(format!(
                "{at}: {k} changed from {} to {}",
                o.get(k).unwrap_or(&Value::Null),
                n.get(k).unwrap_or(&Value::Null)
            ));
        }
    }
    if let Some(oe) = o.get("enum").and_then(Value::as_array) {
        let ne = n.get("enum").and_then(Value::as_array);
        for v in oe {
            if !ne.is_some_and(|ne| ne.contains(v)) {
                errs.push(format!("{at}: enum value {v} was removed"));
            }
        }
    }
    if let Some(op) = o.get("properties").and_then(Value::as_object) {
        let empty = Map::new();
        let np = n
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        for (k, ov) in op {
            match np.get(k) {
                Some(nv) => cmp(ov, nv, &format!("{at}.{k}"), errs),
                None => errs.push(format!("{at}: field {k} was removed")),
            }
        }
        let req = |v: &Value| -> Vec<String> {
            v.get("required")
                .and_then(Value::as_array)
                .map(|r| {
                    r.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        let oreq = req(o);
        for r in req(n) {
            if !oreq.contains(&r) {
                errs.push(format!("{at}: field {r} is now required"));
            }
        }
    }
    for k in ["items", "additionalProperties"] {
        if let (Some(ov), Some(nv)) = (o.get(k), n.get(k)) {
            cmp(ov, nv, &format!("{at}[{k}]"), errs);
        }
    }
    for k in ["oneOf", "anyOf"] {
        if let Some(ov) = o.get(k).and_then(Value::as_array) {
            let nv: Vec<&Value> = n
                .get(k)
                .and_then(Value::as_array)
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            for v in ov {
                let key = variant_key(v);
                match nv.iter().find(|x| variant_key(x) == key) {
                    Some(x) => cmp(v, x, &format!("{at}<{key}>"), errs),
                    None => errs.push(format!("{at}: variant {key} was removed")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(defs: Value) -> Value {
        json!({"x-api-version": "1.0.0", "$defs": defs, "x-methods": []})
    }

    #[test]
    fn additive_changes_pass() {
        let old = doc(
            json!({"A": {"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]},
                             "E": {"type": "string", "enum": ["a"]}}),
        );
        let new = doc(
            json!({"A": {"type": "object", "properties": {"x": {"type": "string", "description": "d"}, "y": {"type": ["string", "null"]}}, "required": ["x"]},
                             "E": {"type": "string", "enum": ["a", "b"]},
                             "B": {"type": "string"}}),
        );
        assert!(check(&old, &new).is_empty(), "{:?}", check(&old, &new));
        assert!(check(&wrangle_api::schema(), &wrangle_api::schema()).is_empty());
    }

    #[test]
    fn breaking_changes_fail() {
        let old = doc(
            json!({"A": {"type": "object", "properties": {"x": {"type": "string"}, "z": {"type": "integer"}}, "required": ["x"]},
                             "E": {"oneOf": [{"type": "string", "const": "a"}, {"type": "string", "const": "b"}]}}),
        );
        let new = doc(
            json!({"A": {"type": "object", "properties": {"x": {"type": "integer"}, "w": {"type": "string"}}, "required": ["x", "w"]},
                             "E": {"oneOf": [{"type": "string", "const": "a"}]}}),
        );
        let e = check(&old, &new);
        assert!(e.iter().any(|x| x.contains("A.x: type changed")), "{e:?}");
        assert!(e.iter().any(|x| x.contains("field z was removed")), "{e:?}");
        assert!(
            e.iter().any(|x| x.contains("field w is now required")),
            "{e:?}"
        );
        assert!(
            e.iter().any(|x| x.contains("variant const b was removed")),
            "{e:?}"
        );
    }
}
