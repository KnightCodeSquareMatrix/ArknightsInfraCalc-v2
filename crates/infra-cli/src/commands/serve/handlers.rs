use std::fs;
use std::path::Path;

use infra_core::box_profile::baseline_path_or_default;
use infra_core::layout::BaseBlueprint;
use infra_core::operbox::{default_layout_243_path, default_operbox_full_e2_path, OperBox};
use infra_core::schedule::{RoomEfficiencyLine, TeamRotationReport, TimedRotationRequest};
use infra_core::training_advice::{
    build_player_training_advice, PlayerAdviceContext, PlayerTrainingAdviceReport,
    TrainingAdviceKnowledge,
};
use infra_core::Error;
use serde::Serialize;

use super::super::plan_compute::{
    compute_plan, compute_plan_for_plan_compute, inline_operbox, PlanComputeAttempt,
    PlanComputeInput, PlanComputeParams, PlanResources, RequestedOutputs,
};
use super::protocol::{
    PlanComputeResult, PlanComputeResultError, PlanParams, PlanResult, RotationSummary,
};
use super::schema::{validate_plan_compute_params, PLAN_SCHEMA_VERSION};
use super::ServeState;

const MAX_LAYOUT_ROOMS: usize = 64;
const MAX_LABEL_BYTES: usize = 200;
const MAX_TOP_K: usize = 100;

pub(super) fn handle_plan_compute(
    state: &ServeState,
    params: serde_json::Value,
) -> Result<serde_json::Value, Error> {
    let schema_version = params
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| Error::msg("plan.compute params require schema_version"))?
        as u32;
    let schema = match schema_version {
        1 => &state.plan_schema_v1,
        2 => &state.plan_schema_v2,
        3 => &state.plan_schema_v3,
        4 => &state.plan_schema_v4,
        5 => &state.plan_schema_v5,
        6 => &state.plan_schema_v6,
        7 => &state.plan_schema_v7,
        8 => &state.plan_schema_v8,
        other => {
            return Err(Error::msg(format!(
                "unsupported plan schema version {other}; expected 1 through {PLAN_SCHEMA_VERSION}"
            )))
        }
    };
    reject_removed_rotation(
        params
            .get("options")
            .and_then(|options| options.get("rotation")),
    )?;
    validate_plan_compute_params(schema, &params, schema_version)?;
    let params: PlanComputeParams<super::super::auto_protocol::PlanRotationRequest> =
        serde_json::from_value(params)?;
    if params.options.top == 0 || params.options.top > MAX_TOP_K {
        return Err(Error::msg(format!("top must be between 1 and {MAX_TOP_K}")));
    }
    if params.layout.rooms.is_empty() || params.layout.rooms.len() > MAX_LAYOUT_ROOMS {
        return Err(Error::msg(format!(
            "layout rooms must contain between 1 and {MAX_LAYOUT_ROOMS} entries"
        )));
    }
    params.layout.validate()?;

    let layout_label = validated_label(
        params.labels.layout,
        params.layout.template.as_deref().unwrap_or("inline-layout"),
        "layout label",
    )?;
    let operbox_label = validated_label(params.labels.operbox, "inline-operbox", "operbox label")?;
    let operbox = inline_operbox(params.operbox)?;

    let rotation_request = match params.options.rotation.to_core() {
        infra_core::schedule::RotationRequest::Timed(request) => request,
        infra_core::schedule::RotationRequest::Auto(timing) => {
            return super::super::auto_protocol::compute_auto_result(
                PlanResources {
                    instances: &state.instances,
                    table: &state.table,
                },
                &params.layout,
                &operbox,
                (&layout_label, &operbox_label),
                &params.options,
                timing,
                &state.training_advice_knowledge,
            );
        }
    };

    let attempt = compute_plan_for_plan_compute(
        PlanResources {
            instances: &state.instances,
            table: &state.table,
        },
        PlanComputeInput {
            blueprint: &params.layout,
            operbox: &operbox,
            layout_label: &layout_label,
            operbox_label: &operbox_label,
            baseline_operbox: None,
            top_k: params.options.top,
            rotation_request,
            system_preferences: &params.options.system_preferences,
            maa_title: params.options.maa_title.as_deref(),
            fiammetta_candidates_out: None,
            fiammetta_enable: params.options.fiammetta_enable,
            support_combinations_enable: params.options.support_combinations_enable,
            assert_invariants: params.options.assert_invariants,
        },
        RequestedOutputs {
            profile: true,
            maa: true,
        },
    );
    let result = match attempt {
        PlanComputeAttempt::Complete(computed) => {
            let profile = computed
                .profile
                .expect("profile is always requested by plan.compute");
            let maa = computed
                .maa
                .expect("MAA schedule is always requested by plan.compute");
            let training_advice = build_plan_compute_training_advice(
                &operbox,
                &params.layout,
                &state.training_advice_knowledge,
                Some(&computed.current.rotation),
            );
            PlanComputeResult {
                schema_version: params.schema_version,
                profile: Some(profile),
                rotation: Some(RotationSummary::from(&computed.current.rotation)),
                maa: Some(maa),
                training_advice: Some(training_advice),
                error: None,
            }
        }
        PlanComputeAttempt::Failed(failure) if !params.options.assert_invariants => {
            let rotation_report = failure
                .current
                .as_ref()
                .map(|current| &current.rotation)
                .or(failure.rotation.as_ref());
            let rotation = rotation_report.map(RotationSummary::from);
            let training_advice = failure.current.as_ref().map(|current| {
                build_plan_compute_training_advice(
                    &operbox,
                    &params.layout,
                    &state.training_advice_knowledge,
                    Some(&current.rotation),
                )
            });
            let message = failure.error.to_string();
            let result = PlanComputeResult {
                schema_version: params.schema_version,
                profile: failure.profile,
                rotation,
                maa: failure.maa,
                training_advice,
                error: Some(PlanComputeResultError {
                    code: "PLAN_FAILED",
                    stage: "plan.compute",
                    message,
                }),
            };
            return serde_json::to_value(result).map_err(Error::from);
        }
        PlanComputeAttempt::Failed(failure) => return Err(failure.error),
    };
    serde_json::to_value(result).map_err(Error::from)
}

pub(super) fn build_plan_compute_training_advice(
    operbox: &OperBox,
    blueprint: &BaseBlueprint,
    knowledge: &TrainingAdviceKnowledge,
    rotation: Option<&TeamRotationReport>,
) -> PlayerTrainingAdviceReport {
    build_training_advice_from_room_lines(
        operbox,
        blueprint,
        knowledge,
        rotation
            .into_iter()
            .flat_map(|rotation| rotation.shifts.iter())
            .flat_map(|shift| shift.efficiencies.room_lines.iter()),
    )
}

pub(in crate::commands) fn build_training_advice_from_room_lines<'a>(
    operbox: &OperBox,
    blueprint: &BaseBlueprint,
    knowledge: &TrainingAdviceKnowledge,
    lines: impl Iterator<Item = &'a RoomEfficiencyLine>,
) -> PlayerTrainingAdviceReport {
    let lines: Vec<_> = lines.collect();
    let mut context = PlayerAdviceContext::from_blueprint(blueprint);
    context.trade_average_efficiency_percent = average_station_skill_efficiency_percent(
        lines.iter().copied(),
        |line| line.trade_efficiency,
        |line| line.trade_skill_efficiency,
    );
    context.manufacturing_average_efficiency_percent = average_station_skill_efficiency_percent(
        lines.iter().copied(),
        |line| line.manufacture_efficiency,
        |line| line.manufacture_skill_efficiency,
    );
    build_player_training_advice(operbox, knowledge, &context)
}

fn average_station_skill_efficiency_percent<'a>(
    lines: impl Iterator<Item = &'a RoomEfficiencyLine>,
    station_efficiency: impl Fn(&RoomEfficiencyLine) -> infra_core::Efficiency,
    skill_efficiency: impl Fn(&RoomEfficiencyLine) -> infra_core::Efficiency,
) -> Option<f64> {
    let values = lines
        .filter(|line| line.operator_count > 0 && !station_efficiency(line).is_zero())
        .map(|line| skill_efficiency(line).as_f64() * 100.0 / line.operator_count as f64)
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

fn validated_label(value: Option<String>, fallback: &str, field: &str) -> Result<String, Error> {
    let value = value.unwrap_or_else(|| fallback.to_string());
    let value = value.trim();
    if value.is_empty() {
        return Err(Error::msg(format!("{field} must not be empty")));
    }
    if value.len() > MAX_LABEL_BYTES {
        return Err(Error::msg(format!(
            "{field} must not exceed {MAX_LABEL_BYTES} bytes"
        )));
    }
    Ok(value.to_string())
}

pub(super) fn handle_plan(
    state: &ServeState,
    params: serde_json::Value,
) -> Result<serde_json::Value, Error> {
    reject_removed_rotation(params.get("rotation"))?;
    let params: PlanParams = serde_json::from_value(params)?;
    let top = params.top.unwrap_or(20);
    let rotation_profile = params.rotation.unwrap_or_default();
    let layout_path = match params.layout {
        Some(path) => path,
        None => default_layout_243_path()?,
    };
    let blueprint = BaseBlueprint::load(&layout_path)?;
    let operbox_path = params.operbox.unwrap_or(default_operbox_full_e2_path()?);
    let operbox = OperBox::load(&operbox_path)?;
    let baseline_path = baseline_path_or_default(params.baseline.as_deref())?;

    let layout_label = layout_path.to_string_lossy().into_owned();
    let operbox_label = operbox_path.to_string_lossy().into_owned();
    let system_preferences = std::collections::HashMap::new();
    let computed = compute_plan(
        PlanResources {
            instances: &state.instances,
            table: &state.table,
        },
        PlanComputeInput {
            blueprint: &blueprint,
            operbox: &operbox,
            layout_label: &layout_label,
            operbox_label: &operbox_label,
            baseline_operbox: Some(&baseline_path),
            top_k: top,
            rotation_request: TimedRotationRequest::Named(rotation_profile),
            system_preferences: &system_preferences,
            maa_title: params.maa_title.as_deref(),
            fiammetta_candidates_out: None,
            fiammetta_enable: true,
            support_combinations_enable: params.support_combinations_enable,
            assert_invariants: false,
        },
        RequestedOutputs {
            profile: params.profile_out.is_some(),
            maa: params.maa_out.is_some(),
        },
    )?;
    let rotation = &computed.current.rotation;

    if let Some(dir) = params.output_dir.as_ref() {
        fs::create_dir_all(dir)?;
        for shift in &rotation.shifts {
            let path = dir.join(format!("team_shift_{}.json", shift.index + 1));
            shift.assignment.save(&path)?;
        }
    }

    if let Some(path) = params.maa_out.as_ref() {
        let schedule = computed
            .maa
            .as_ref()
            .expect("MAA schedule was requested when maa_out is present");
        schedule.save(path)?;
    }

    if let Some(path) = params.profile_out.as_ref() {
        let profile = computed
            .profile
            .as_ref()
            .expect("profile was requested when profile_out is present");
        write_pretty_json(path, &profile)?;
    }

    let result = PlanResult {
        layout: layout_label,
        operbox: operbox_label,
        owned: operbox.owned_count(),
        top,
        rotation: rotation_profile,
        profile_out: params
            .profile_out
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        maa_out: params
            .maa_out
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        output_dir: params
            .output_dir
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        daily_trade_efficiency: rotation.daily.trade,
        daily_manufacture_efficiency: rotation.daily.manufacture,
        daily_power_efficiency: rotation.daily.power,
        shifts: rotation.shifts.clone(),
        warnings: rotation.warnings.clone(),
    };
    serde_json::to_value(result).map_err(Error::from)
}

fn reject_removed_rotation(rotation: Option<&serde_json::Value>) -> Result<(), Error> {
    if rotation.and_then(serde_json::Value::as_str) == Some("fiammetta_witch_12_12") {
        return Err(Error::msg(
            "unsupported rotation profile fiammetta_witch_12_12: this product mode was removed; no fallback is performed",
        ));
    }
    Ok(())
}

fn write_pretty_json(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(value)?;
    fs::write(path, format!("{json}\n"))?;
    Ok(())
}
