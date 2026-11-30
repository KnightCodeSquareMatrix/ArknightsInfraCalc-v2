mod bundle;
mod fingerprint;
mod projection;
mod types;

use std::fs;
use std::path::{Path, PathBuf};

use infra_core::instances::{default_instances_path, OperatorInstances};
use infra_core::layout::BaseBlueprint;
use infra_core::operbox::{OperBox, OperBoxEntry};
use infra_core::schedule::TimedRotationProfile;
use infra_core::skill_table::{default_skill_table_path, SkillTable};
use infra_core::Error;

use super::plan_compute::{
    compute_plan, inline_operbox_for_debug_rerun, PlanComputeInput, PlanComputeParams,
    PlanResources, RequestedOutputs,
};
use crate::output::emit_debug_json;

use bundle::{
    normalize_legacy_operbox_progress, normalize_plan_compute_operbox_compat, optional_value,
    required_path, rerun_rotation, rerun_top_k, select_compute_snapshot, select_snapshot,
    validate_supported_bundle, write_rerun_artifacts,
};
use fingerprint::{canonical_sha256, current_runtime_fingerprint, sha256_bytes};
use projection::{
    compare_projection, focused_projection, projection_from_recorded_result, projection_from_report,
};
use types::{
    DebugBundleEnvelope, DebugRerunReport, DebugRerunSummary, PublicComparison,
    PublicSourceSummary, RerunInputSummary, SourceSummary,
};

pub(super) const RERUN_SCHEMA_VERSION: u32 = 1;

pub fn debug_cmd(args: &[String]) -> Result<(), Error> {
    match args.first().map(String::as_str) {
        Some("rerun") => rerun_cmd(&args[1..]),
        _ => Err(Error::msg(
            "usage: infra-cli debug rerun --bundle <debug-bundle.json> [--top <n>] [--rotation <named|main-backup@H1/H2|abc@H1/H2/H3>] [--room <room_id> | --operator <name>] [--shift <1-based>] [--output-dir <new-dir>] [--pretty]",
        )),
    }
}

fn rerun_cmd(args: &[String]) -> Result<(), Error> {
    let bundle_path = required_path(args, "--bundle")?;
    let output_dir = optional_value(args, "--output-dir").map(PathBuf::from);
    if (optional_value(args, "--room").is_some() || optional_value(args, "--operator").is_some())
        && output_dir.is_none()
    {
        return Err(Error::msg(
            "--room/--operator contain private assignment data and require --output-dir",
        ));
    }
    let raw_bundle = fs::read(&bundle_path).map_err(|error| {
        Error::msg(format!(
            "debug bundle read {}: {error}",
            bundle_path.display()
        ))
    })?;
    let bundle: DebugBundleEnvelope = serde_json::from_slice(&raw_bundle).map_err(|error| {
        Error::msg(format!(
            "debug bundle parse {}: {error}",
            bundle_path.display()
        ))
    })?;
    validate_supported_bundle(&bundle)?;

    let bundle_dir = bundle_path.parent().unwrap_or_else(|| Path::new("."));
    let request = bundle
        .serve_request
        .as_ref()
        .ok_or_else(|| Error::msg("debug bundle missing serveRequest"))?;
    let layout_value = if request.method == "plan.compute" {
        select_compute_snapshot(
            bundle.layout.as_ref(),
            request.params.get("layout"),
            &bundle_dir.join("layout.json"),
            "layout",
        )?
    } else {
        select_snapshot(
            bundle.layout.as_ref(),
            &bundle_dir.join("layout.json"),
            "layout",
        )?
    };
    let operbox_value = if request.method == "plan.compute" {
        select_compute_snapshot(
            bundle.operbox.as_ref(),
            request.params.get("operbox"),
            &bundle_dir.join("operbox.json"),
            "operbox",
        )?
    } else {
        select_snapshot(
            bundle.operbox.as_ref(),
            &bundle_dir.join("operbox.json"),
            "operbox",
        )?
    };
    let (
        blueprint,
        operbox,
        legacy_progress_normalized_entries,
        system_preferences,
        fiammetta_enable,
        support_combinations_enable,
        labels,
    ) = if request.method == "plan.compute" {
        super::serve::validate_recorded_plan_compute_params(&request.params)
            .map_err(|error| Error::msg(format!("recorded plan.compute contract: {error}")))?;
        let rotation = &request.params["options"]["rotation"];
        if rotation.as_str() == Some("auto") || rotation["topology"].as_str() == Some("auto") {
            return Err(Error::msg("debug rerun currently supports timed rotations only; reproduce auto with plan --rotation auto@H1/H2 using the recorded layout and operbox"));
        }
        let params: PlanComputeParams = serde_json::from_value(request.params.clone())
            .map_err(|error| Error::msg(format!("plan.compute params parse: {error}")))?;
        let labels = (
            params
                .labels
                .layout
                .unwrap_or_else(|| "inline-layout".to_string()),
            params
                .labels
                .operbox
                .unwrap_or_else(|| "inline-operbox".to_string()),
        );
        let options = params.options;
        let mut entries = params.operbox;
        let legacy_progress_normalized_entries =
            normalize_plan_compute_operbox_compat(&mut entries);
        (
            params.layout,
            inline_operbox_for_debug_rerun(entries)?,
            legacy_progress_normalized_entries,
            options.system_preferences,
            options.fiammetta_enable,
            options.support_combinations_enable,
            labels,
        )
    } else {
        let blueprint: BaseBlueprint = serde_json::from_value(layout_value.clone())
            .map_err(|error| Error::msg(format!("debug bundle layout parse: {error}")))?;
        let mut entries: Vec<OperBoxEntry> = serde_json::from_value(operbox_value.clone())
            .map_err(|error| Error::msg(format!("debug bundle operbox parse: {error}")))?;
        let legacy_progress_normalized_entries = normalize_legacy_operbox_progress(&mut entries);
        (
            blueprint,
            OperBox::from_entries(entries)?,
            legacy_progress_normalized_entries,
            std::collections::HashMap::new(),
            true,
            request
                .params
                .get("support_combinations_enable")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            ("legacy-layout".to_string(), "legacy-operbox".to_string()),
        )
    };

    let top_k = rerun_top_k(args, &bundle)?;
    let rotation = rerun_rotation(args, &bundle)?;
    if rotation.value.profile() == TimedRotationProfile::FiammettaWitch12_12 {
        return Err(Error::msg(
            "unsupported rotation profile fiammetta_witch_12_12: this product mode was removed; no fallback is performed",
        ));
    }
    let current_runtime = current_runtime_fingerprint();
    let instances = OperatorInstances::load(&default_instances_path()?)?;
    let table = SkillTable::load(&default_skill_table_path()?)?;
    let computed = compute_plan(
        PlanResources {
            instances: &instances,
            table: &table,
        },
        PlanComputeInput {
            blueprint: &blueprint,
            operbox: &operbox,
            layout_label: &labels.0,
            operbox_label: &labels.1,
            baseline_operbox: None,
            top_k: top_k.value,
            rotation_request: rotation.value,
            system_preferences: &system_preferences,
            maa_title: None,
            fiammetta_candidates_out: None,
            fiammetta_enable,
            support_combinations_enable,
            assert_invariants: false,
        },
        RequestedOutputs {
            profile: false,
            maa: false,
        },
    )?;
    let report = computed.current.rotation;

    let projection = projection_from_report(&report)?;
    let expected_projection = bundle
        .serve_response
        .as_ref()
        .and_then(|response| response.result.as_ref())
        .map(projection_from_recorded_result);
    let comparison = compare_projection(
        &projection,
        expected_projection,
        top_k.origin == "explicit_override" || rotation.origin == "explicit_override",
    );
    let focus = focused_projection(args, &report)?;
    let artifact_directory = output_dir
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    let inputs = RerunInputSummary {
        layout_rooms: blueprint.rooms.len(),
        operbox_entries: operbox.entries.len(),
        owned_operators: operbox.owned_count(),
        legacy_progress_normalized_entries,
        layout_sha256: canonical_sha256(&layout_value)?,
        operbox_sha256: canonical_sha256(&operbox_value)?,
        top_k,
        rotation,
    };
    let rerun = DebugRerunReport {
        schema_version: RERUN_SCHEMA_VERSION,
        mode: "current_runtime_rerun",
        bundle_sha256: sha256_bytes(&raw_bundle),
        source: SourceSummary {
            bundle_version: bundle.version,
            started_at: bundle.started_at,
            source_name: bundle.input_summary.and_then(|summary| summary.source_name),
            request_method: bundle
                .serve_request
                .as_ref()
                .map(|request| request.method.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            original_runtime_fingerprint: "unknown",
        },
        current_runtime,
        inputs,
        projection,
        comparison,
        focus,
        artifact_directory,
        rotation: report,
    };

    if let Some(output_dir) = output_dir {
        write_rerun_artifacts(&output_dir, &layout_value, &operbox_value, &rerun)?;
    }
    let summary = DebugRerunSummary {
        schema_version: rerun.schema_version,
        mode: rerun.mode,
        bundle_sha256: &rerun.bundle_sha256,
        source: PublicSourceSummary {
            bundle_version: rerun.source.bundle_version.as_deref(),
            request_method: &rerun.source.request_method,
            original_runtime_fingerprint: rerun.source.original_runtime_fingerprint,
        },
        current_runtime: &rerun.current_runtime,
        inputs: &rerun.inputs,
        comparison: PublicComparison {
            status: rerun.comparison.status,
            reason: rerun.comparison.reason.as_deref(),
            local_sha256: &rerun.comparison.local_sha256,
            expected_sha256: rerun.comparison.expected_sha256.as_deref(),
        },
        private_report_written: rerun.artifact_directory.is_some(),
        artifact_directory: rerun.artifact_directory.as_deref(),
    };
    emit_debug_json(&summary, args.iter().any(|arg| arg == "--pretty"))
}
