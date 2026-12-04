//! Deterministic contract exporter (`infra-cli export-contracts`).
//!
//! Generates:
//! - `http-v1.schema.json` (schemars Draft-07 RootSchema)
//! - `http-v1.openapi.json` (OpenAPI 3.0.3 specification)
//! - `solver-http.ts` (TypeScript contract types derived from the same RootSchema)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use infra_core::contracts::HttpV1ContractBundle;
use infra_core::Error;
use schemars::gen::SchemaSettings;
use schemars::schema::{
    ArrayValidation, InstanceType, ObjectValidation, RootSchema, Schema, SchemaObject, SingleOrVec,
    SubschemaValidation,
};
use serde_json::{json, Value};

pub fn export_contracts_cmd(args: &[String]) -> Result<(), Error> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_usage();
        return Ok(());
    }

    let mut out_dir = PathBuf::from("contracts");
    let mut ts_out: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out-dir" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| Error::msg("missing value for --out-dir"))?;
                out_dir = PathBuf::from(value);
                i += 2;
            }
            "--ts-out" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| Error::msg("missing value for --ts-out"))?;
                ts_out = Some(PathBuf::from(value));
                i += 2;
            }
            other => {
                return Err(Error::msg(format!(
                    "unknown argument for export-contracts: {other:?}"
                )));
            }
        }
    }

    fs::create_dir_all(&out_dir)?;

    let root_schema = SchemaSettings::draft07()
        .into_generator()
        .into_root_schema_for::<HttpV1ContractBundle>();
    let schema_json = format!("{}\n", serde_json::to_string_pretty(&root_schema)?);
    write_if_changed(&out_dir.join("http-v1.schema.json"), &schema_json)?;

    let openapi_doc = build_openapi_document();
    let openapi_json = format!("{}\n", serde_json::to_string_pretty(&openapi_doc)?);
    write_if_changed(&out_dir.join("http-v1.openapi.json"), &openapi_json)?;

    let ts_source = render_typescript_contracts(&root_schema);
    write_if_changed(&out_dir.join("solver-http.ts"), &ts_source)?;
    if let Some(extra_ts_path) = ts_out {
        if let Some(parent) = extra_ts_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        write_if_changed(&extra_ts_path, &ts_source)?;
    }

    Ok(())
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  infra-cli export-contracts [--out-dir <dir>] [--ts-out <file>]");
}

fn write_if_changed(path: &Path, content: &str) -> Result<(), Error> {
    if let Ok(existing) = fs::read_to_string(path) {
        if existing == content {
            return Ok(());
        }
    }
    fs::write(path, content)?;
    Ok(())
}

fn build_openapi_document() -> Value {
    let mut settings = SchemaSettings::openapi3();
    settings.definitions_path = "#/components/schemas/".to_string();
    let generator = settings.into_generator();
    let root = generator.into_root_schema_for::<HttpV1ContractBundle>();

    let mut schemas = BTreeMap::<String, Value>::new();
    for (name, schema) in &root.definitions {
        schemas.insert(
            name.clone(),
            sanitize_openapi3_schema(serde_json::to_value(schema).unwrap_or(Value::Null)),
        );
    }
    if let Some(title) = root.schema.metadata.as_ref().and_then(|m| m.title.clone()) {
        schemas.insert(
            title,
            sanitize_openapi3_schema(serde_json::to_value(&root.schema).unwrap_or(Value::Null)),
        );
    }

    let mut paths = BTreeMap::<String, Value>::new();
    paths.insert(
        "/healthz".to_string(),
        json!({
            "get": {
                "operationId": "getHealthz",
                "summary": "Liveness and readiness probe",
                "responses": {
                    "200": json_response("Service healthy", "HealthResponse"),
                    "413": payload_too_large_response(),
                    "503": json_response("Service unavailable", "ApiErrorResponse")
                }
            }
        }),
    );
    paths.insert(
        "/v1/capabilities".to_string(),
        json!({
            "get": {
                "operationId": "getCapabilities",
                "summary": "Negotiate solver protocol versions, fingerprints, and lane capacities",
                "responses": {
                    "200": json_response("Capabilities and lane metrics", "CapabilitiesResponse"),
                    "413": payload_too_large_response(),
                    "500": json_response("Internal error", "ApiErrorResponse")
                }
            }
        }),
    );
    paths.insert(
        "/v1/solve".to_string(),
        json!({
            "post": {
                "operationId": "postSolve",
                "summary": "Synchronous bounded automatic rotation solve",
                "requestBody": json_request_body("SolveRequest"),
                "responses": {
                    "200": json_response("Solve completed", "SolveResponse"),
                    "400": json_response("Invalid JSON or protocol envelope", "ApiErrorResponse"),
                    "408": json_response("Solve request timed out or cancelled", "ApiErrorResponse"),
                    "413": payload_too_large_response(),
                    "415": json_response("Unsupported Media Type (expected application/json)", "ApiErrorResponse"),
                    "422": json_response("Domain or schema validation failed", "ApiErrorResponse"),
                    "429": json_response("Slow lane queue limit exceeded", "ApiErrorResponse"),
                    "500": json_response("Internal solver error", "ApiErrorResponse"),
                    "503": json_response("Solver overloaded or shutting down", "ApiErrorResponse")
                }
            }
        }),
    );
    paths.insert(
        "/v1/jobs".to_string(),
        json!({
            "post": {
                "operationId": "postJob",
                "summary": "Submit an asynchronous automatic rotation solve job",
                "description": "Idempotently maps `client_job_key` (required format `task:<task_id>:attempt:<attempt>`) 1-to-1 with `(task_id, attempt)` to a dedicated `job_id`. Resubmitting the same `client_job_key` returns the existing `job_id` and current status without dispatching duplicate work; a new `attempt` receives a distinct `job_id`.",
                "requestBody": json_request_body("JobSubmitRequest"),
                "responses": {
                    "202": json_response("Job accepted (or idempotent replay returning existing job_id for client_job_key)", "JobSubmitResponse"),
                    "400": json_response("Invalid JSON or protocol envelope", "ApiErrorResponse"),
                    "408": json_response("Request body read timed out", "ApiErrorResponse"),
                    "413": payload_too_large_response(),
                    "415": json_response("Unsupported Media Type (expected application/json)", "ApiErrorResponse"),
                    "422": json_response("Domain or schema validation failed", "ApiErrorResponse"),
                    "429": json_response("Slow lane queue limit exceeded", "ApiErrorResponse"),
                    "500": json_response("Internal solver error", "ApiErrorResponse"),
                    "503": json_response("Solver overloaded or shutting down", "ApiErrorResponse")
                }
            }
        }),
    );
    paths.insert(
        "/v1/jobs/{id}".to_string(),
        json!({
            "get": {
                "operationId": "getJobStatus",
                "summary": "Poll asynchronous job status and result",
                "description": "Queries status and result for the single unique `job_id` mapped 1-to-1 from `(task_id, attempt)` via `client_job_key`.",
                "parameters": [{
                    "name": "id",
                    "in": "path",
                    "required": true,
                    "description": "Unique backend job_id mapped 1-to-1 from `(task_id, attempt)` via `client_job_key`",
                    "schema": { "type": "string" }
                }],
                "responses": {
                    "200": json_response("Job status", "JobStatusResponse"),
                    "404": json_response("Job not found", "ApiErrorResponse"),
                    "413": payload_too_large_response(),
                    "500": json_response("Internal solver error", "ApiErrorResponse")
                }
            },
            "delete": {
                "operationId": "cancelJob",
                "summary": "Cancel an asynchronous job and abort underlying computation",
                "description": "Cancels only the specified unique `job_id` and aborts its underlying computation. When optional `x-expected-client-job-key` header or `client_job_key` query parameter is supplied, verifies identity atomically against the target `job_id` and returns `409 JOB_IDENTITY_MISMATCH` if inconsistent. If that `job_id` is already in a terminal state (`succeeded`, `failed`, or `cancelled`), returns idempotently with its current `JobStatusResponse`. Never cancels or affects any other `attempt` or `job_id` of the same `task_id`.",
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "description": "Unique backend job_id to cancel; never affects other attempts of the same task_id",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "x-expected-client-job-key",
                        "in": "header",
                        "required": false,
                        "description": "Optional expected `client_job_key` (`task:<task_id>:attempt:<attempt>`); returns `409 JOB_IDENTITY_MISMATCH` if it disagrees with the target job or query parameter",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "client_job_key",
                        "in": "query",
                        "required": false,
                        "description": "Optional expected `client_job_key` query parameter; returns `409 JOB_IDENTITY_MISMATCH` if it disagrees with the target job or header",
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": json_response("Job cancellation status (idempotent if already in terminal state)", "JobStatusResponse"),
                    "400": json_response("Invalid query parameter, request body, or x-expected-client-job-key header", "ApiErrorResponse"),
                    "404": json_response("Job not found", "ApiErrorResponse"),
                    "408": json_response("Request body read timed out", "ApiErrorResponse"),
                    "409": json_response("Expected client_job_key conflicts with target job identity (`JOB_IDENTITY_MISMATCH`)", "ApiErrorResponse"),
                    "413": payload_too_large_response(),
                    "500": json_response("Internal solver error", "ApiErrorResponse"),
                    "503": json_response("Service unavailable or shutting down", "ApiErrorResponse")
                }
            }
        }),
    );
    paths.insert(
        "/v1/manual/evaluate".to_string(),
        json!({
            "post": {
                "operationId": "postManualEvaluate",
                "summary": "Evaluate manual schedule in schedule or efficiency mode and export MAA plan",
                "requestBody": json_request_body("ManualEvaluateRequest"),
                "responses": {
                    "200": json_response("Manual evaluation completed", "ManualEvaluateResponse"),
                    "400": json_response("Invalid JSON or protocol envelope", "ApiErrorResponse"),
                    "408": json_response("Request timed out or cancelled", "ApiErrorResponse"),
                    "413": payload_too_large_response(),
                    "415": json_response("Unsupported Media Type (expected application/json)", "ApiErrorResponse"),
                    "422": json_response("Domain validation failed", "ApiErrorResponse"),
                    "429": json_response("Fast lane queue limit exceeded", "ApiErrorResponse"),
                    "500": json_response("Internal solver error", "ApiErrorResponse"),
                    "501": json_response("Manual evaluation unsupported (`UNSUPPORTED`)", "ApiErrorResponse"),
                    "503": json_response("Solver overloaded or shutting down", "ApiErrorResponse")
                }
            }
        }),
    );
    paths.insert(
        "/v1/mood/simulate".to_string(),
        json!({
            "post": {
                "operationId": "postMoodSimulate",
                "summary": "Simulate multi-cycle mood trajectory and rate ledgers",
                "requestBody": json_request_body("MoodSimulateRequest"),
                "responses": {
                    "200": json_response("Mood simulation completed", "MoodSimulateResponse"),
                    "400": json_response("Invalid JSON or protocol envelope", "ApiErrorResponse"),
                    "408": json_response("Request timed out or cancelled", "ApiErrorResponse"),
                    "413": payload_too_large_response(),
                    "415": json_response("Unsupported Media Type (expected application/json)", "ApiErrorResponse"),
                    "422": json_response("Domain validation failed", "ApiErrorResponse"),
                    "429": json_response("Fast lane queue limit exceeded", "ApiErrorResponse"),
                    "500": json_response("Internal solver error", "ApiErrorResponse"),
                    "501": json_response("Mood simulation unsupported (`UNSUPPORTED`)", "ApiErrorResponse"),
                    "503": json_response("Solver overloaded or shutting down", "ApiErrorResponse")
                }
            }
        }),
    );

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "ArkInfraCalc Solver HTTP API",
            "version": infra_core::contracts::HTTP_API_VERSION,
            "description": "Generated deterministically from Rust DTOs in infra_core::contracts."
        },
        "paths": paths,
        "components": {
            "schemas": schemas
        }
    })
}

fn json_request_body(schema_name: &str) -> Value {
    json!({
        "required": true,
        "content": {
            "application/json": {
                "schema": {
                    "$ref": format!("#/components/schemas/{schema_name}")
                }
            }
        }
    })
}

fn solver_identity_headers() -> Value {
    json!({
        "x-solver-executable-sha256": {
            "description": "SHA-256 hex digest of the running solver executable",
            "required": false,
            "schema": { "type": "string" }
        },
        "x-solver-data-fingerprint": {
            "description": "SHA-256 fingerprint of the active solver runtime datasets",
            "required": false,
            "schema": { "type": "string" }
        },
        "x-solver-git-commit": {
            "description": "Git commit SHA compiled into the solver binary",
            "required": false,
            "schema": { "type": "string" }
        }
    })
}

fn payload_too_large_response() -> Value {
    json!({
        "description": "Request body exceeded the 8 MiB limit",
        "headers": solver_identity_headers()
    })
}

fn json_response(description: &str, schema_name: &str) -> Value {
    json!({
        "description": description,
        "headers": solver_identity_headers(),
        "content": {
            "application/json": {
                "schema": {
                    "$ref": format!("#/components/schemas/{schema_name}")
                }
            }
        }
    })
}

fn is_oas3_schema_keyword(key: &str) -> bool {
    key.starts_with("x-")
        || matches!(
            key,
            "title"
                | "multipleOf"
                | "maximum"
                | "exclusiveMaximum"
                | "minimum"
                | "exclusiveMinimum"
                | "maxLength"
                | "minLength"
                | "pattern"
                | "maxItems"
                | "minItems"
                | "uniqueItems"
                | "maxProperties"
                | "minProperties"
                | "required"
                | "enum"
                | "type"
                | "not"
                | "allOf"
                | "oneOf"
                | "anyOf"
                | "items"
                | "properties"
                | "additionalProperties"
                | "description"
                | "format"
                | "default"
                | "nullable"
                | "discriminator"
                | "readOnly"
                | "writeOnly"
                | "example"
                | "externalDocs"
                | "deprecated"
                | "xml"
        )
}

fn is_null_only_schema(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) == Some("null") {
        return true;
    }
    if obj.get("enum").and_then(Value::as_array) == Some(&vec![Value::Null]) {
        return true;
    }
    false
}

fn oas3_null_branch() -> Value {
    json!({
        "type": "string",
        "nullable": true,
        "enum": [null]
    })
}

fn push_nullable_any_of(map: &mut serde_json::Map<String, Value>, non_null: Value) {
    let nullable_any_of = vec![non_null, oas3_null_branch()];
    if map.contains_key("anyOf") {
        let mut all_of = match map.remove("allOf") {
            Some(Value::Array(arr)) => arr,
            _ => Vec::new(),
        };
        all_of.push(json!({ "anyOf": nullable_any_of }));
        map.insert("allOf".to_string(), Value::Array(all_of));
    } else {
        map.insert("anyOf".to_string(), Value::Array(nullable_any_of));
    }
}

fn sanitize_openapi3_schema(schema: Value) -> Value {
    match schema {
        Value::Bool(true) => json!({}),
        Value::Bool(false) => json!({ "not": {} }),
        Value::Object(mut map) => {
            // In OpenAPI 3.0.3, a Reference Object may only contain `$ref`.
            if let Some(ref_val) = map.remove("$ref") {
                if map.is_empty() {
                    let mut out = serde_json::Map::new();
                    out.insert("$ref".to_string(), ref_val);
                    return Value::Object(out);
                }
                let mut ref_obj = serde_json::Map::new();
                ref_obj.insert("$ref".to_string(), ref_val);
                let mut all_of = match map.remove("allOf") {
                    Some(Value::Array(arr)) => arr,
                    _ => Vec::new(),
                };
                all_of.insert(0, Value::Object(ref_obj));
                map.insert("allOf".to_string(), Value::Array(all_of));
            }

            // Convert JSON Schema `const` to OAS 3.0.3 single-value `enum`.
            if let Some(const_val) = map.remove("const") {
                map.entry("enum".to_string())
                    .or_insert_with(|| Value::Array(vec![const_val]));
            }

            // Strip JSON Schema keywords unsupported by OpenAPI 3.0.3 Schema Object.
            map.retain(|k, _| is_oas3_schema_keyword(k));

            // OAS 3.0.3 forbids empty `required: []`.
            if map
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                map.remove("required");
            }

            // Normalize `type` (forbids `"null"` and type arrays in OAS 3.0.3).
            match map.get("type").cloned() {
                Some(Value::String(ty)) if ty == "null" => {
                    map.remove("type");
                    map.insert("type".to_string(), Value::String("string".to_string()));
                    map.insert("nullable".to_string(), Value::Bool(true));
                    map.entry("enum".to_string())
                        .or_insert_with(|| Value::Array(vec![Value::Null]));
                }
                Some(Value::Array(types)) => {
                    let mut non_null = Vec::new();
                    let mut saw_null = false;
                    for ty in types {
                        if let Some(s) = ty.as_str() {
                            if s == "null" {
                                saw_null = true;
                            } else {
                                non_null.push(s.to_string());
                            }
                        }
                    }
                    match non_null.len() {
                        0 => {
                            map.remove("type");
                            if saw_null {
                                map.insert("type".to_string(), Value::String("string".to_string()));
                                map.insert("nullable".to_string(), Value::Bool(true));
                                map.entry("enum".to_string())
                                    .or_insert_with(|| Value::Array(vec![Value::Null]));
                            }
                        }
                        1 => {
                            map.insert(
                                "type".to_string(),
                                Value::String(non_null.into_iter().next().expect("checked len")),
                            );
                            if saw_null {
                                map.insert("nullable".to_string(), Value::Bool(true));
                            }
                        }
                        _ => {
                            map.remove("type");
                            let mut branches: Vec<Value> =
                                non_null.into_iter().map(|t| json!({ "type": t })).collect();
                            if saw_null {
                                branches.push(oas3_null_branch());
                            }
                            if map.contains_key("anyOf") {
                                let mut all_of = match map.remove("allOf") {
                                    Some(Value::Array(arr)) => arr,
                                    _ => Vec::new(),
                                };
                                all_of.push(json!({ "anyOf": branches }));
                                map.insert("allOf".to_string(), Value::Array(all_of));
                            } else {
                                map.insert("anyOf".to_string(), Value::Array(branches));
                            }
                        }
                    }
                }
                _ => {}
            }

            if let Some(not_val) = map.remove("not") {
                map.insert("not".to_string(), sanitize_openapi3_schema(not_val));
            }

            if let Some(Value::Object(props)) = map.remove("properties") {
                let sanitized_props = props
                    .into_iter()
                    .map(|(k, v)| (k, sanitize_openapi3_schema(v)))
                    .collect();
                map.insert("properties".to_string(), Value::Object(sanitized_props));
            }

            if let Some(add_props) = map.remove("additionalProperties") {
                let sanitized = match add_props {
                    Value::Bool(b) => Value::Bool(b),
                    other => sanitize_openapi3_schema(other),
                };
                map.insert("additionalProperties".to_string(), sanitized);
            }

            if let Some(items_val) = map.remove("items") {
                let sanitized_items = match items_val {
                    Value::Array(tuple_items) => {
                        let mut unique = Vec::<Value>::new();
                        for elem in tuple_items {
                            let s = sanitize_openapi3_schema(elem);
                            if !unique.contains(&s) {
                                unique.push(s);
                            }
                        }
                        match unique.len() {
                            0 => json!({}),
                            1 => unique.into_iter().next().expect("checked len"),
                            _ => json!({ "anyOf": unique }),
                        }
                    }
                    other => sanitize_openapi3_schema(other),
                };
                map.insert("items".to_string(), sanitized_items);
            }

            if let Some(Value::Array(all_of)) = map.remove("allOf") {
                let sanitized: Vec<Value> =
                    all_of.into_iter().map(sanitize_openapi3_schema).collect();
                map.insert("allOf".to_string(), Value::Array(sanitized));
            }

            for key in ["anyOf", "oneOf"] {
                if let Some(Value::Array(variants)) = map.remove(key) {
                    let mut saw_null = false;
                    let mut kept = Vec::new();
                    for variant in variants {
                        if is_null_only_schema(&variant) {
                            saw_null = true;
                        } else {
                            kept.push(sanitize_openapi3_schema(variant));
                        }
                    }
                    match kept.len() {
                        0 => {
                            if saw_null {
                                if map.contains_key("type") {
                                    map.insert("nullable".to_string(), Value::Bool(true));
                                } else {
                                    map.insert(
                                        "type".to_string(),
                                        Value::String("string".to_string()),
                                    );
                                    map.insert("nullable".to_string(), Value::Bool(true));
                                    map.entry("enum".to_string())
                                        .or_insert_with(|| Value::Array(vec![Value::Null]));
                                }
                            }
                        }
                        1 if saw_null => {
                            let single = kept.into_iter().next().expect("checked len");
                            let can_merge = single.as_object().is_some_and(|obj| {
                                !obj.contains_key("$ref")
                                    && (obj.is_empty()
                                        || obj.contains_key("type")
                                        || map.contains_key("type"))
                                    && obj.keys().all(|k| k != "nullable" && !map.contains_key(k))
                            });
                            if can_merge {
                                map.insert("nullable".to_string(), Value::Bool(true));
                                if let Value::Object(obj) = single {
                                    for (k, v) in obj {
                                        map.insert(k, v);
                                    }
                                }
                            } else {
                                push_nullable_any_of(&mut map, single);
                            }
                        }
                        _ => {
                            if saw_null {
                                if map.contains_key("type") {
                                    map.insert("nullable".to_string(), Value::Bool(true));
                                } else {
                                    kept.push(oas3_null_branch());
                                }
                            }
                            map.insert(key.to_string(), Value::Array(kept));
                        }
                    }
                }
            }

            // OAS 3.0.3 `nullable: true` is only effective when `type` is explicitly set
            // on the same Schema Object; never leave `allOf: [$ref]` + `nullable: true`.
            if map.get("nullable").and_then(Value::as_bool) == Some(true)
                && !map.contains_key("type")
                && map.contains_key("allOf")
            {
                if let Some(Value::Array(all_of)) = map.remove("allOf") {
                    map.remove("nullable");
                    let non_null = match all_of.len() {
                        0 => json!({}),
                        1 => all_of.into_iter().next().expect("checked len"),
                        _ => json!({ "allOf": all_of }),
                    };
                    push_nullable_any_of(&mut map, non_null);
                }
            }

            Value::Object(map)
        }
        other => other,
    }
}

fn render_typescript_contracts(root: &RootSchema) -> String {
    let mut out = String::new();
    out.push_str("// GENERATED BY `infra-cli export-contracts` FROM `infra_core::contracts`.\n");
    out.push_str("// DO NOT EDIT MANUALLY.\n\n");
    out.push_str("export const SOLVER_HTTP_API_VERSION = \"v1\" as const;\n\n");
    out.push_str("export type SolverJsonValue =\n");
    out.push_str("  | null\n");
    out.push_str("  | boolean\n");
    out.push_str("  | number\n");
    out.push_str("  | string\n");
    out.push_str("  | SolverJsonValue[]\n");
    out.push_str("  | { [key: string]: SolverJsonValue };\n\n");

    for (name, schema) in &root.definitions {
        render_ts_definition(&mut out, name, schema);
        out.push('\n');
    }

    if let Some(title) = root
        .schema
        .metadata
        .as_ref()
        .and_then(|m| m.title.as_deref())
    {
        render_ts_definition(&mut out, title, &Schema::Object(root.schema.clone()));
    }

    out
}

fn render_ts_definition(out: &mut String, name: &str, schema: &Schema) {
    match schema {
        Schema::Bool(true) => {
            out.push_str(&format!("export type {name} = SolverJsonValue;\n"));
        }
        Schema::Bool(false) => {
            out.push_str(&format!("export type {name} = never;\n"));
        }
        Schema::Object(obj) => {
            if is_plain_interface_object(obj) {
                let object = obj.object.as_ref().expect("checked object");
                out.push_str(&format!("export interface {name} {{\n"));
                render_ts_object_body(out, object, 1);
                out.push_str("}\n");
            } else {
                let ts_expr = schema_object_to_ts(obj, 0);
                out.push_str(&format!("export type {name} = {ts_expr};\n"));
            }
        }
    }
}

fn is_plain_interface_object(obj: &SchemaObject) -> bool {
    obj.reference.is_none()
        && obj.enum_values.is_none()
        && obj.const_value.is_none()
        && obj.subschemas.is_none()
        && obj.array.is_none()
        && obj
            .object
            .as_ref()
            .is_some_and(|o| !o.properties.is_empty() && o.additional_properties.is_none())
}

fn render_ts_object_body(out: &mut String, object: &ObjectValidation, indent: usize) {
    let pad = "  ".repeat(indent);
    let required: BTreeSet<&str> = object.required.iter().map(String::as_str).collect();
    for (prop, prop_schema) in &object.properties {
        let opt = if required.contains(prop.as_str()) {
            ""
        } else {
            "?"
        };
        let prop_ts = schema_to_ts(prop_schema, indent);
        let key = format_ts_prop_name(prop);
        out.push_str(&format!("{pad}{key}{opt}: {prop_ts};\n"));
    }
}

fn format_ts_prop_name(name: &str) -> String {
    let valid_ident = !name.is_empty()
        && name.chars().enumerate().all(|(idx, ch)| {
            if idx == 0 {
                ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
            } else {
                ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
            }
        });
    if valid_ident {
        name.to_string()
    } else {
        serde_json::to_string(name).unwrap_or_else(|_| format!("{name:?}"))
    }
}

fn schema_to_ts(schema: &Schema, indent: usize) -> String {
    match schema {
        Schema::Bool(true) => "SolverJsonValue".to_string(),
        Schema::Bool(false) => "never".to_string(),
        Schema::Object(obj) => schema_object_to_ts(obj, indent),
    }
}

fn schema_object_to_ts(obj: &SchemaObject, indent: usize) -> String {
    if let Some(reference) = &obj.reference {
        return reference
            .rsplit('/')
            .next()
            .unwrap_or("SolverJsonValue")
            .to_string();
    }
    if let Some(const_val) = &obj.const_value {
        return json_literal_to_ts(const_val);
    }
    if let Some(enum_vals) = &obj.enum_values {
        let parts: Vec<String> = enum_vals.iter().map(json_literal_to_ts).collect();
        return if parts.is_empty() {
            "never".to_string()
        } else {
            parts.join(" | ")
        };
    }
    if let Some(sub) = &obj.subschemas {
        return subschema_to_ts(sub, indent);
    }
    if let Some(array) = &obj.array {
        return array_to_ts(array, indent);
    }
    if let Some(object) = &obj.object {
        return object_to_ts(object, indent);
    }
    if let Some(instance_type) = &obj.instance_type {
        return instance_type_to_ts(instance_type);
    }
    "SolverJsonValue".to_string()
}

fn subschema_to_ts(sub: &SubschemaValidation, indent: usize) -> String {
    if let Some(variants) = sub.one_of.as_ref().or(sub.any_of.as_ref()) {
        let parts: Vec<String> = variants.iter().map(|s| schema_to_ts(s, indent)).collect();
        return if parts.is_empty() {
            "never".to_string()
        } else {
            parts.join(" | ")
        };
    }
    if let Some(all_of) = &sub.all_of {
        let parts: Vec<String> = all_of.iter().map(|s| schema_to_ts(s, indent)).collect();
        return if parts.is_empty() {
            "SolverJsonValue".to_string()
        } else {
            parts.join(" & ")
        };
    }
    "SolverJsonValue".to_string()
}

fn array_to_ts(array: &ArrayValidation, indent: usize) -> String {
    match &array.items {
        Some(SingleOrVec::Single(item_schema)) => {
            let item_ts = schema_to_ts(item_schema, indent);
            if let (Some(min), Some(max)) = (array.min_items, array.max_items) {
                if min == max && min > 0 && min <= 8 {
                    let tuple = vec![item_ts; min as usize].join(", ");
                    return format!("[{tuple}]");
                }
            }
            if item_ts.contains('|') || item_ts.contains('&') {
                format!("Array<{item_ts}>")
            } else {
                format!("{item_ts}[]")
            }
        }
        Some(SingleOrVec::Vec(tuple_items)) => {
            let elems: Vec<String> = tuple_items
                .iter()
                .map(|s| schema_to_ts(s, indent))
                .collect();
            format!("[{}]", elems.join(", "))
        }
        None => "SolverJsonValue[]".to_string(),
    }
}

fn object_to_ts(object: &ObjectValidation, indent: usize) -> String {
    if object.properties.is_empty() {
        let key_ts = object
            .property_names
            .as_ref()
            .map(|s| schema_to_ts(s, indent))
            .unwrap_or_else(|| "string".to_string());
        let val_ts = object
            .additional_properties
            .as_ref()
            .map(|s| schema_to_ts(s, indent))
            .unwrap_or_else(|| "SolverJsonValue".to_string());
        return format!("Record<{key_ts}, {val_ts}>");
    }

    let mut s = String::from("{\n");
    render_ts_object_body(&mut s, object, indent + 1);
    if let Some(additional) = &object.additional_properties {
        let pad = "  ".repeat(indent + 1);
        let val_ts = schema_to_ts(additional, indent + 1);
        s.push_str(&format!("{pad}[key: string]: {val_ts};\n"));
    }
    s.push_str(&"  ".repeat(indent));
    s.push('}');
    s
}

fn instance_type_to_ts(instance_type: &SingleOrVec<InstanceType>) -> String {
    match instance_type {
        SingleOrVec::Single(ty) => single_instance_type_to_ts(**ty).to_string(),
        SingleOrVec::Vec(types) => types
            .iter()
            .map(|ty| single_instance_type_to_ts(*ty))
            .collect::<Vec<_>>()
            .join(" | "),
    }
}

fn single_instance_type_to_ts(ty: InstanceType) -> &'static str {
    match ty {
        InstanceType::Null => "null",
        InstanceType::Boolean => "boolean",
        InstanceType::Object => "Record<string, SolverJsonValue>",
        InstanceType::Array => "SolverJsonValue[]",
        InstanceType::Number | InstanceType::Integer => "number",
        InstanceType::String => "string",
    }
}

fn json_literal_to_ts(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}")),
        _ => "SolverJsonValue".to_string(),
    }
}
