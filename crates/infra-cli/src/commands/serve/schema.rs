use std::fs;

use infra_core::Error;
use jsonschema::{Draft, JSONSchema};
use sha2::{Digest, Sha256};

pub(super) const PLAN_SCHEMA_VERSION: u32 = 8;

pub(super) const PLAN_COMPUTE_SCHEMA_V1_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v1.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V2_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v2.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V3_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v3.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V4_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v4.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V5_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v5.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V6_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v6.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V7_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v7.schema.json");
pub(super) const PLAN_COMPUTE_SCHEMA_V8_JSON: &str =
    include_str!("../../../../../contracts/plan-compute-v8.schema.json");

pub(super) fn compile_plan_compute_schema(schema_json: &str) -> Result<JSONSchema, Error> {
    let schema: serde_json::Value = serde_json::from_str(schema_json)
        .map_err(|err| Error::msg(format!("invalid embedded plan.compute schema: {err}")))?;
    JSONSchema::options()
        .with_draft(Draft::Draft202012)
        .compile(&schema)
        .map_err(|err| Error::msg(format!("invalid embedded plan.compute schema: {err}")))
}

pub(super) fn plan_contract_sha256(schema_json: &str) -> String {
    format!("{:x}", Sha256::digest(schema_json.as_bytes()))
}

pub(super) fn solver_executable_sha256() -> Result<String, Error> {
    let path = std::env::current_exe()?;
    let bytes = fs::read(&path)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn validate_plan_compute_params(
    schema: &JSONSchema,
    params: &serde_json::Value,
    schema_version: u32,
) -> Result<(), Error> {
    let Err(errors) = schema.validate(params) else {
        return Ok(());
    };
    let details = errors
        .take(3)
        .map(|error| {
            let path = error.instance_path.to_string();
            let path = if path.is_empty() { "/" } else { &path };
            format!("{path}: {error}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(Error::msg(format!(
        "plan.compute params do not match schema v{schema_version}: {details}"
    )))
}

pub(crate) fn validate_recorded_plan_compute_params(
    params: &serde_json::Value,
) -> Result<(), Error> {
    let schema_version = params
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| Error::msg("plan.compute params require schema_version"))?
        as u32;
    let schema_json = match schema_version {
        1 => PLAN_COMPUTE_SCHEMA_V1_JSON,
        2 => PLAN_COMPUTE_SCHEMA_V2_JSON,
        3 => PLAN_COMPUTE_SCHEMA_V3_JSON,
        4 => PLAN_COMPUTE_SCHEMA_V4_JSON,
        5 => PLAN_COMPUTE_SCHEMA_V5_JSON,
        6 => PLAN_COMPUTE_SCHEMA_V6_JSON,
        7 => PLAN_COMPUTE_SCHEMA_V7_JSON,
        8 => PLAN_COMPUTE_SCHEMA_V8_JSON,
        other => {
            return Err(Error::msg(format!(
                "unsupported plan schema version {other}; expected 1 through {PLAN_SCHEMA_VERSION}"
            )))
        }
    };
    let schema = compile_plan_compute_schema(schema_json)?;
    validate_plan_compute_params(&schema, params, schema_version)
}
