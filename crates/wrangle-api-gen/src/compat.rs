//! "Only additive changes after the freeze": compares the current schema
//! with a frozen one.
//!
//! Allowed: new types, methods, optional fields, enum values, union
//! variants; changed descriptions. Everything else is a break:
//! a removed type, method, notification, error code, field, enum value or
//! variant; a changed error code; a field that became required, or stopped
//! being required (types are shared by params and results, and a client
//! decodes a required result field as non-optional); a type that starts
//! refusing unknown fields; a changed type, format or reference; another
//! major version.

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
            Some(n) => cmp(o, n, name, &mut errs, (od, nd)),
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
                    (od, nd),
                );
                cmp(
                    &o["result"],
                    &n["result"],
                    &format!("{name} result"),
                    &mut errs,
                    (od, nd),
                );
            }
            None => errs.push(format!("method {name} was removed")),
        }
    }
    let empty = Map::new();
    let oc = old["x-error-codes"].as_object().unwrap_or(&empty);
    let nc = new["x-error-codes"].as_object().unwrap_or(&empty);
    for (name, o) in oc {
        match nc.get(name) {
            Some(n) if n == o => {}
            Some(n) => errs.push(format!("error code {name} changed from {o} to {n}")),
            None => errs.push(format!("error code {name} was removed")),
        }
    }
    let notes = |v: &Value| -> Map<String, Value> {
        v["x-notifications"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["name"].as_str()?.to_string(), m.clone())))
            .collect()
    };
    let (on, nn) = (notes(old), notes(new));
    for (name, o) in &on {
        match nn.get(name) {
            Some(n) => cmp(
                &o["params"],
                &n["params"],
                &format!("notification {name} params"),
                &mut errs,
                (od, nd),
            ),
            None => errs.push(format!("notification {name} was removed")),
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

type Defs<'a> = (&'a Map<String, Value>, &'a Map<String, Value>);

fn cmp(o: &Value, n: &Value, at: &str, errs: &mut Vec<String>, defs: Defs) {
    // A field or parameter that now names another type: fine when that type
    // accepts and gives everything the old one did.
    if let (Some(or), Some(nr)) = (
        o.get("$ref").and_then(Value::as_str),
        n.get("$ref").and_then(Value::as_str),
    ) {
        let def = |r: &str, m: &Map<String, Value>| -> Option<Value> {
            m.get(r.strip_prefix("#/$defs/")?).cloned()
        };
        if or != nr {
            match (def(or, defs.0), def(nr, defs.1)) {
                (Some(ot), Some(nt)) => cmp(&ot, &nt, &format!("{at}({or} -> {nr})"), errs, defs),
                _ => errs.push(format!("{at}: $ref changed from {or:?} to {nr:?}")),
            }
            return;
        }
    }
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
                Some(nv) => cmp(ov, nv, &format!("{at}.{k}"), errs, defs),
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
        let (oreq, nreq) = (req(o), req(n));
        for r in &nreq {
            if !oreq.contains(r) {
                errs.push(format!("{at}: field {r} is now required"));
            }
        }
        for r in &oreq {
            if !nreq.contains(r) && np.contains_key(r) {
                errs.push(format!("{at}: field {r} is no longer required"));
            }
        }
    }
    let closed = |v: &Value| v.get("additionalProperties") == Some(&Value::Bool(false));
    if closed(n) && !closed(o) {
        errs.push(format!("{at}: unknown fields are now refused"));
    }
    for k in ["items", "additionalProperties"] {
        if let (Some(ov), Some(nv)) = (o.get(k), n.get(k)) {
            cmp(ov, nv, &format!("{at}[{k}]"), errs, defs);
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
                    Some(x) => cmp(v, x, &format!("{at}<{key}>"), errs, defs),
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

    #[test]
    fn a_parameter_type_that_only_grows_passes() {
        let mut old = doc(json!({
            "R": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
            "R2": {"type": "object", "properties": {"id": {"type": "string"}, "more": {"type": "string"}}, "required": ["id"]},
            "R3": {"type": "object", "properties": {"other": {"type": "string"}}, "required": ["other"]}
        }));
        old["x-methods"] =
            json!([{"name": "m", "params": {"$ref": "#/$defs/R"}, "result": {"type": "null"}}]);
        let mut grows = old.clone();
        grows["x-methods"][0]["params"] = json!({"$ref": "#/$defs/R2"});
        assert!(check(&old, &grows).is_empty(), "{:?}", check(&old, &grows));
        let mut other = old.clone();
        other["x-methods"][0]["params"] = json!({"$ref": "#/$defs/R3"});
        let e = check(&old, &other);
        assert!(
            e.iter().any(|x| x.contains("field id was removed")),
            "{e:?}"
        );
    }

    // ---------------------------------------------------------------
    // Review (Jonas): mutations of the real schema that must each be
    // reported as a break.
    // ---------------------------------------------------------------

    fn real() -> Value {
        wrangle_api::schema()
    }

    fn method_mut<'a>(s: &'a mut Value, name: &str) -> &'a mut Value {
        s["x-methods"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|m| m["name"] == name)
            .unwrap()
    }

    #[test]
    fn nested_optional_field_becoming_required_is_caught() {
        let old = real();
        let mut new = real();
        // Progress is nested inside JobDetail / JobInfo / events.
        new["$defs"]["Progress"]["required"]
            .as_array_mut()
            .unwrap()
            .push(json!("limiting_stage"));
        let e = check(&old, &new);
        assert!(
            e.iter()
                .any(|x| x.contains("limiting_stage is now required")),
            "{e:?}"
        );
    }

    #[test]
    fn removed_enum_value_is_caught() {
        let old = real();
        let mut new = real();
        let js = &mut new["$defs"]["JobState"];
        let removed = if let Some(a) = js.get_mut("enum").and_then(Value::as_array_mut) {
            a.retain(|v| v != "pausing");
            true
        } else if let Some(a) = js.get_mut("oneOf").and_then(Value::as_array_mut) {
            a.retain(|v| v.get("const") != Some(&json!("pausing")));
            true
        } else {
            false
        };
        assert!(removed, "JobState shape changed: {js}");
        assert!(!check(&old, &new).is_empty());
    }

    #[test]
    fn changed_method_result_type_is_caught() {
        let old = real();
        let mut new = real();
        method_mut(&mut new, "job.get")["result"] = json!({"$ref": "#/$defs/JobInfo"});
        let e = check(&old, &new);
        assert!(e.iter().any(|x| x.contains("job.get result")), "{e:?}");
    }

    #[test]
    fn changed_error_code_is_a_break() {
        let old = real();
        let mut new = real();
        new["x-error-codes"]["busy"] = json!(-32010);
        assert!(!check(&old, &new).is_empty());
    }

    #[test]
    fn changed_event_notification_is_a_break() {
        let old = real();
        let mut new = real();
        new["x-notifications"][0]["name"] = json!("evt");
        new["x-notifications"][0]["params"] = json!({"$ref": "#/$defs/JobInfo"});
        assert!(!check(&old, &new).is_empty());
    }

    #[test]
    fn result_field_no_longer_required_is_a_break() {
        let old = real();
        let mut new = real();
        new["$defs"]["JobDetail"]["required"]
            .as_array_mut()
            .unwrap()
            .retain(|v| v != "notes");
        assert!(!check(&old, &new).is_empty());
    }

    #[test]
    fn params_starting_to_reject_unknown_fields_is_a_break() {
        let old = real();
        let mut new = real();
        new["$defs"]["OffloadRequest"]["additionalProperties"] = json!(false);
        assert!(!check(&old, &new).is_empty());
    }
}
