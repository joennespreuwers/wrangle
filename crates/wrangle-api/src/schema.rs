//! The JSON Schema document of the API (source: the Rust types).

use crate::{method_table, EventEnvelope, RpcError, API_VERSION, EVENT_NOTIFICATION};
use schemars::generate::SchemaSettings;
use serde_json::{json, Map, Value};

/// The whole API as one JSON Schema 2020-12 document: every type under
/// `$defs`, plus `x-methods` (name, params, result) and `x-notifications`.
pub fn schema() -> Value {
    let mut g = SchemaSettings::draft2020_12()
        .for_deserialize()
        .into_generator();
    let methods: Vec<Value> = method_table(&mut g)
        .into_iter()
        .map(|(name, doc, params, result)| {
            json!({
                "name": name,
                "description": doc,
                "params": params,
                "result": result,
            })
        })
        .collect();
    let event = g.subschema_for::<EventEnvelope>();
    let error = g.subschema_for::<RpcError>();
    let defs: Map<String, Value> = g.take_definitions(true).into_iter().collect();
    // Sorted, so the file only changes when the API does.
    let defs: std::collections::BTreeMap<String, Value> = defs.into_iter().collect();
    let codes: Map<String, Value> = [
        ("parse_error", crate::code::PARSE_ERROR),
        ("invalid_request", crate::code::INVALID_REQUEST),
        ("method_not_found", crate::code::METHOD_NOT_FOUND),
        ("invalid_params", crate::code::INVALID_PARAMS),
        ("internal_error", crate::code::INTERNAL_ERROR),
        ("not_found", crate::code::NOT_FOUND),
        ("bad_request", crate::code::BAD_REQUEST),
        ("version_mismatch", crate::code::VERSION_MISMATCH),
        ("busy", crate::code::BUSY),
        ("cannot_resume", crate::code::CANNOT_RESUME),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), json!(v)))
    .collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://github.com/joennespreuwers/wrangle/blob/main/api/wrangle-api.schema.json",
        "title": "Wrangle daemon API",
        "description": "JSON-RPC 2.0, one JSON object per line, over a local socket. Generated from the wrangle-api crate; do not edit.",
        "x-api-version": API_VERSION,
        "x-methods": methods,
        "x-notifications": [{
            "name": EVENT_NOTIFICATION,
            "description": "Sent after `subscribe`. Clients must ignore event types they don't know.",
            "params": event,
        }],
        "x-error": error,
        "x-error-codes": codes,
        "$defs": defs,
    })
}
