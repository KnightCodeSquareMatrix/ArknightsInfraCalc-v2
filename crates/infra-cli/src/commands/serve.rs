mod handlers;
mod protocol;
mod schema;

use std::io::{self, BufRead, Write};
use std::time::Instant;

use infra_core::instances::{default_instances_path, OperatorInstances};
use infra_core::skill_table::{default_skill_table_path, SkillTable};
use infra_core::training_advice::{
    default_training_advice_knowledge_path, load_training_advice_knowledge, TrainingAdviceKnowledge,
};
use infra_core::Error;
use jsonschema::JSONSchema;
use serde::Serialize;

#[allow(unused_imports)]
pub(super) use handlers::build_training_advice_from_room_lines;
use handlers::{handle_plan, handle_plan_compute};
#[allow(unused_imports)]
pub(super) use protocol::PlanComputeResult;
#[allow(unused_imports)]
use protocol::RotationShiftSummary;
use protocol::{
    coded_error_response, coded_error_response_with_result, error_response,
    plan_compute_error_result, ServeError, ServeRequest, ServeResponse,
};
pub(super) use schema::validate_recorded_plan_compute_params;
use schema::{
    compile_plan_compute_schema, plan_contract_sha256, solver_executable_sha256,
    PLAN_COMPUTE_SCHEMA_V1_JSON, PLAN_COMPUTE_SCHEMA_V2_JSON, PLAN_COMPUTE_SCHEMA_V3_JSON,
    PLAN_COMPUTE_SCHEMA_V4_JSON, PLAN_COMPUTE_SCHEMA_V5_JSON, PLAN_COMPUTE_SCHEMA_V6_JSON,
    PLAN_COMPUTE_SCHEMA_V7_JSON, PLAN_COMPUTE_SCHEMA_V8_JSON,
};

const COMPAT_PLAN_SCHEMA_VERSION: u32 = 1;
const PROTOCOL_VERSION: u32 = 1;
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

mod solver_build_info {
    include!(concat!(env!("OUT_DIR"), "/solver_build_info.rs"));
}

pub fn serve_cmd(args: &[String]) -> Result<(), Error> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_serve_usage();
        return Ok(());
    }

    let state = ServeState {
        instances: OperatorInstances::load(&default_instances_path()?)?,
        table: SkillTable::load(&default_skill_table_path()?)?,
        training_advice_knowledge: load_training_advice_knowledge(
            &default_training_advice_knowledge_path()?,
        )?,
        plan_schema_v1: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V1_JSON)?,
        plan_schema_v2: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V2_JSON)?,
        plan_schema_v3: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V3_JSON)?,
        plan_schema_v4: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V4_JSON)?,
        plan_schema_v5: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V5_JSON)?,
        plan_schema_v6: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V6_JSON)?,
        plan_schema_v7: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V7_JSON)?,
        plan_schema_v8: compile_plan_compute_schema(PLAN_COMPUTE_SCHEMA_V8_JSON)?,
        plan_contract_sha256_v1: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V1_JSON),
        plan_contract_sha256_v2: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V2_JSON),
        plan_contract_sha256_v3: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V3_JSON),
        plan_contract_sha256_v4: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V4_JSON),
        plan_contract_sha256_v5: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V5_JSON),
        plan_contract_sha256_v6: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V6_JSON),
        plan_contract_sha256_v7: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V7_JSON),
        plan_contract_sha256_v8: plan_contract_sha256(PLAN_COMPUTE_SCHEMA_V8_JSON),
        solver_executable_sha256: solver_executable_sha256().unwrap_or_else(|err| {
            eprintln!("infra-cli serve: could not fingerprint executable: {err}");
            String::new()
        }),
        solver: SolverBuildInfo::current(),
    };

    eprintln!("infra-cli serve ready: line-delimited JSON on stdin/stdout");
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut stdout = io::stdout().lock();
    loop {
        let Some(frame) = read_ndjson_frame(&mut input, MAX_FRAME_BYTES)? else {
            break;
        };
        let response = match frame {
            NdjsonFrame::Line(line) if line.trim().is_empty() => continue,
            NdjsonFrame::Line(line) => handle_request(&state, &line),
            NdjsonFrame::TooLarge => coded_error_response(
                serde_json::Value::Null,
                0,
                "FRAME_TOO_LARGE",
                "protocol",
                format!("request frame exceeds {MAX_FRAME_BYTES} bytes"),
            ),
            NdjsonFrame::InvalidUtf8 => coded_error_response(
                serde_json::Value::Null,
                0,
                "INVALID_UTF8",
                "protocol",
                "request frame must be UTF-8".to_string(),
            ),
        };
        write_response(&mut stdout, response)?;
    }
    Ok(())
}

fn print_serve_usage() {
    eprintln!(
        "  plan.compute v8: options.rotation accepts a legacy profile, topology + shift_hours, or auto"
    );
    eprintln!("  plan: support_combinations_enable boolean, default false");
    eprintln!("Usage:");
    eprintln!("  infra-cli serve");
    eprintln!("Protocol:");
    eprintln!("  stdin:  one JSON request per line");
    eprintln!("  stdout: one JSON response per line");
    eprintln!("Methods:");
    eprintln!(
        "  plan: params {{ operbox, layout?, baseline?, top?, rotation?, profile_out?, maa_out?, output_dir?, maa_title? }}"
    );
    eprintln!("  plan.compute: params {{ schema_version, layout, operbox, labels?, options? }}");
}

enum NdjsonFrame {
    Line(String),
    TooLarge,
    InvalidUtf8,
}

fn read_ndjson_frame(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> io::Result<Option<NdjsonFrame>> {
    let mut bytes = Vec::new();
    let mut too_large = false;
    let mut saw_input = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !saw_input {
                return Ok(None);
            }
            break;
        }
        saw_input = true;

        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(available.len(), |index| index + 1);
        if !too_large {
            if bytes.len().saturating_add(consumed) > max_bytes {
                too_large = true;
                bytes.clear();
            } else {
                bytes.extend_from_slice(&available[..consumed]);
            }
        }
        reader.consume(consumed);
        if newline.is_some() {
            break;
        }
    }

    if too_large {
        return Ok(Some(NdjsonFrame::TooLarge));
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    Ok(Some(match String::from_utf8(bytes) {
        Ok(line) => NdjsonFrame::Line(line),
        Err(_) => NdjsonFrame::InvalidUtf8,
    }))
}

fn write_response(
    stdout: &mut impl Write,
    response: ServeResponse<serde_json::Value>,
) -> Result<(), Error> {
    let id = response.id.clone();
    let mut encoded = serde_json::to_vec(&response)?;
    if encoded.len().saturating_add(1) > MAX_FRAME_BYTES {
        encoded = serde_json::to_vec(&coded_error_response(
            id,
            response.elapsed_ms,
            "RESPONSE_TOO_LARGE",
            "protocol",
            format!("response frame exceeds {MAX_FRAME_BYTES} bytes"),
        ))?;
    }
    stdout.write_all(&encoded)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

pub(super) struct ServeState {
    pub(super) instances: OperatorInstances,
    pub(super) table: SkillTable,
    pub(super) training_advice_knowledge: TrainingAdviceKnowledge,
    pub(super) plan_schema_v1: JSONSchema,
    pub(super) plan_schema_v2: JSONSchema,
    pub(super) plan_schema_v3: JSONSchema,
    pub(super) plan_schema_v4: JSONSchema,
    pub(super) plan_schema_v5: JSONSchema,
    pub(super) plan_schema_v6: JSONSchema,
    pub(super) plan_schema_v7: JSONSchema,
    pub(super) plan_schema_v8: JSONSchema,
    plan_contract_sha256_v1: String,
    plan_contract_sha256_v2: String,
    plan_contract_sha256_v3: String,
    plan_contract_sha256_v4: String,
    plan_contract_sha256_v5: String,
    plan_contract_sha256_v6: String,
    plan_contract_sha256_v7: String,
    plan_contract_sha256_v8: String,
    solver_executable_sha256: String,
    solver: SolverBuildInfo,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct SolverBuildInfo {
    git_commit: Option<String>,
    built_at: Option<String>,
}

impl SolverBuildInfo {
    pub(super) fn current() -> Self {
        Self {
            git_commit: solver_build_info::GIT_COMMIT.map(str::to_string),
            built_at: solver_build_info::BUILT_AT.map(str::to_string),
        }
    }
}

fn handle_request(state: &ServeState, line: &str) -> ServeResponse<serde_json::Value> {
    let start = Instant::now();
    let _trace = infra_core::profile::start_solver_perf_trace("request", "unparsed");
    let request: ServeRequest = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(err) => {
            infra_core::profile::emit_solver_stage(
                "serve_request",
                "request_parse",
                "error",
                start.elapsed(),
                infra_core::profile::solver_perf_snapshot(),
                infra_core::profile::solver_perf_snapshot(),
            );
            return error_response(
                serde_json::Value::Null,
                start.elapsed().as_millis(),
                format!("invalid request json: {err}"),
            );
        }
    };
    let id = request.id.clone();
    let request_label = id.to_string();
    infra_core::profile::update_solver_perf_trace_labels(
        "request",
        &format!("{}:{request_label}", request.method),
    );
    let plan_compute_request = request.method == "plan.compute";
    let plan_compute_asserts = request
        .params
        .get("options")
        .and_then(|options| options.get("assert_invariants"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let plan_compute_schema_version = request
        .params
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .map(|version| version as u32);
    let request_before = infra_core::profile::solver_perf_snapshot();
    let (result, error_code, error_stage) = match request.method.as_str() {
        "plan" => (handle_plan(state, request.params), None, None),
        "plan.compute" => (
            handle_plan_compute(state, request.params),
            Some("PLAN_FAILED"),
            Some("plan.compute"),
        ),
        "ping" => (
            Ok(serde_json::json!({
                "pong": true,
                "protocol_version": PROTOCOL_VERSION,
                "plan_schema_version": COMPAT_PLAN_SCHEMA_VERSION,
                "supported_plan_schema_versions": [1, 2, 3, 4, 5, 6, 7, 8],
                "auto_rotation": {
                    "entry": "plan --rotation auto@H1/H2",
                    "plan_compute_schema_version": 8,
                    "fiammetta_policy": "static_priority",
                    "continuous_targets": true,
                    "exchange_cycle": true,
                },
                "plan_contract_sha256": state.plan_contract_sha256_v1,
                "plan_contract_sha256_by_version": {
                    "1": state.plan_contract_sha256_v1,
                    "2": state.plan_contract_sha256_v2,
                    "3": state.plan_contract_sha256_v3,
                    "4": state.plan_contract_sha256_v4,
                    "5": state.plan_contract_sha256_v5,
                    "6": state.plan_contract_sha256_v6,
                    "7": state.plan_contract_sha256_v7,
                    "8": state.plan_contract_sha256_v8,
                },
                "solver_executable_sha256": state.solver_executable_sha256,
                "solver_git_commit": state.solver.git_commit,
                "solver_built_at": state.solver.built_at,
            })),
            None,
            None,
        ),
        other => (
            Err(Error::msg(format!("unknown serve method {other:?}"))),
            None,
            None,
        ),
    };
    let request_status = match &result {
        Ok(value)
            if request.method == "plan.compute"
                && value.get("error").is_some_and(|error| !error.is_null()) =>
        {
            "error"
        }
        Ok(_) => "ok",
        Err(_) => "error",
    };
    infra_core::profile::emit_solver_stage(
        "serve_request",
        "request_total",
        request_status,
        start.elapsed(),
        request_before,
        infra_core::profile::solver_perf_snapshot(),
    );
    match result {
        Ok(result) => {
            let nested_error_message = (request.method == "plan.compute")
                .then(|| result.get("error"))
                .flatten()
                .filter(|error| !error.is_null())
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            if let Some(message) = nested_error_message {
                ServeResponse {
                    id,
                    ok: false,
                    elapsed_ms: start.elapsed().as_millis(),
                    solver: state.solver.clone(),
                    result: Some(result),
                    error: Some(ServeError {
                        code: Some("PLAN_FAILED"),
                        stage: Some("plan.compute"),
                        message,
                    }),
                }
            } else {
                ServeResponse {
                    id,
                    ok: true,
                    elapsed_ms: start.elapsed().as_millis(),
                    solver: state.solver.clone(),
                    result: Some(result),
                    error: None,
                }
            }
        }
        Err(err) => match (error_code, error_stage) {
            (Some(code), Some(stage)) if plan_compute_request && !plan_compute_asserts => {
                let message = err.to_string();
                coded_error_response_with_result(
                    id,
                    start.elapsed().as_millis(),
                    code,
                    stage,
                    message.clone(),
                    Some(plan_compute_error_result(
                        plan_compute_schema_version,
                        message,
                    )),
                )
            }
            (Some(code), Some(stage)) => coded_error_response(
                id,
                start.elapsed().as_millis(),
                code,
                stage,
                err.to_string(),
            ),
            _ => error_response(id, start.elapsed().as_millis(), err.to_string()),
        },
    }
}
