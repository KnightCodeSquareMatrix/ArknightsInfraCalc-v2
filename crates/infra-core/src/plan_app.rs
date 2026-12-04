//! Shared application-layer entry points for `serve` (NDJSON) and `http-serve` (Tokio HTTP).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::box_profile::{
    build_box_profile_from_current_probe, build_box_profile_from_metrics,
    manu_report_from_shift_efficiencies, reference_shift, trade_report_from_shift_efficiencies,
    BaselineSnapshot, BoxProfile, BoxProfileMetrics, BoxProfileOptions, LayoutProbe,
};
use crate::cancel::CancelToken;
use crate::contracts::{
    validate_contract_operbox, ContractAutoRoomSummary, ContractAutoRotationMetadata,
    ContractAutoRotationTiming, ContractDailyProduction, ContractDailyTotals, ContractMaaDrones,
    ContractMaaFiammetta, ContractMaaOperatorEntry, ContractMaaPlan, ContractMaaRecycleSlot,
    ContractMaaRoomSlot, ContractMaaRooms, ContractMaaSchedule, ContractPlanComputeError,
    ContractRoomEfficiencyLine, ContractRotationMode, ContractRotationShiftSummary,
    ContractShiftEfficiencies, ContractSolveRotation, SolveRequest, SolveResponse,
};
use crate::error::{Error, Result};
use crate::export::maa::{MaaDrones, MaaFiammetta, MaaPlan, MaaRecycleSlot, MaaRoomSlot, MaaRooms};
use crate::export::{
    build_from_auto_rotation, build_from_team_rotation, MaaExportOptions, MaaSchedule,
};
use crate::instances::OperatorInstances;
use crate::layout::{AssignBaseOptions, BaseBlueprint};
use crate::mood::MoodModel;
use crate::operbox::{OperBox, OperBoxEntry};
use crate::pool::{build_manufacture_pool, build_trade_pool};
use crate::runtime::SolverCoreData;
use crate::schedule::{
    assert_auto_rotation_invariants_with_model_and_cancel,
    assert_final_rotation_invariants_for_request_with_model_and_cancel,
    average_assignment_production, evaluate_base_assignment_efficiencies_with_model_and_cancel,
    schedule_auto_rotation, schedule_timed_rotation_request, AutoRotationReport,
    AutoRotationTiming, DailyTotals, RotationRequest, ShiftEfficiencies, TeamLabel,
    TeamRotationReport, TimedRotationProfile, TimedRotationRequest,
};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;
use crate::training_advice::{
    build_player_training_advice_from_room_lines, PlayerTrainingAdviceReport,
    TrainingAdviceKnowledge,
};

pub const MIN_PLAN_SCHEMA_VERSION: u32 = 1;
pub const MAX_PLAN_SCHEMA_VERSION: u32 = 8;
pub const MAX_LAYOUT_ROOMS: usize = 64;
pub const MAX_LABEL_BYTES: usize = 200;
pub const MAX_TOP_K: usize = 100;
pub const MAX_OPERBOX_ENTRIES: usize = 1000;

/// Read-only solver datasets borrowed for one orchestration pass.
#[derive(Clone, Copy)]
pub struct PlanAppResources<'a> {
    instances: &'a OperatorInstances,
    table: &'a SkillTable,
    mood_model: Option<&'a MoodModel>,
    training_advice_knowledge: Option<&'a TrainingAdviceKnowledge>,
    baseline_snapshot: Option<&'a std::sync::Arc<BaselineSnapshot>>,
    source_core: Option<&'a SolverCoreData>,
}

impl<'a> PlanAppResources<'a> {
    /// Construct resources manually from standalone CLI-loaded datasets without a `SolverCoreData` snapshot.
    pub fn manual(instances: &'a OperatorInstances, table: &'a SkillTable) -> Self {
        Self {
            instances,
            table,
            mood_model: None,
            training_advice_knowledge: None,
            baseline_snapshot: None,
            source_core: None,
        }
    }

    /// Construct standalone CLI resources with preloaded training-advice knowledge.
    pub fn manual_with_training_advice(
        instances: &'a OperatorInstances,
        table: &'a SkillTable,
        knowledge: &'a TrainingAdviceKnowledge,
    ) -> Self {
        Self {
            instances,
            table,
            mood_model: None,
            training_advice_knowledge: Some(knowledge),
            baseline_snapshot: None,
            source_core: None,
        }
    }

    pub fn instances(&self) -> &'a OperatorInstances {
        self.instances
    }

    pub fn table(&self) -> &'a SkillTable {
        self.table
    }

    pub fn mood_model(&self) -> Option<&'a MoodModel> {
        self.mood_model
    }

    pub fn training_advice_knowledge(&self) -> Option<&'a TrainingAdviceKnowledge> {
        self.training_advice_knowledge
    }

    pub fn baseline_snapshot(&self) -> Option<&'a std::sync::Arc<BaselineSnapshot>> {
        self.baseline_snapshot
    }
}

impl<'a> From<&'a SolverCoreData> for PlanAppResources<'a> {
    fn from(core: &'a SolverCoreData) -> Self {
        Self {
            instances: &core.instances,
            table: &core.table,
            mood_model: Some(&core.mood_model),
            training_advice_knowledge: Some(&core.training_advice_knowledge),
            baseline_snapshot: core.baseline_snapshot.as_ref(),
            source_core: Some(core),
        }
    }
}

/// Transport-neutral orchestration inputs shared across CLI, NDJSON `serve`, and HTTP `http-serve`.
pub struct PlanAppInput<'a> {
    pub schema_version: u32,
    pub blueprint: &'a BaseBlueprint,
    pub operbox: &'a OperBox,
    pub layout_label: &'a str,
    pub operbox_label: &'a str,
    pub baseline_operbox: Option<&'a Path>,
    pub top_k: usize,
    pub rotation_request: RotationRequest,
    pub system_preferences: &'a HashMap<String, String>,
    pub maa_title: Option<&'a str>,
    pub fiammetta_candidates_out: Option<PathBuf>,
    pub fiammetta_enable: bool,
    pub support_combinations_enable: bool,
    pub assert_invariants: bool,
    pub requested_profile: bool,
    pub requested_maa: bool,
    pub requested_training_advice: bool,
}

/// Pre-validated HTTP solve inputs ready for worker execution.
#[derive(Debug, Clone)]
pub struct ValidatedSolveInput {
    pub schema_version: u32,
    pub blueprint: BaseBlueprint,
    pub operbox: OperBox,
    pub layout_label: String,
    pub operbox_label: String,
    pub top_k: usize,
    pub rotation_request: RotationRequest,
    pub system_preferences: HashMap<String, String>,
    pub maa_title: Option<String>,
    pub fiammetta_enable: bool,
    pub support_combinations_enable: bool,
    pub assert_invariants: bool,
}

pub struct TimedExecution {
    pub current: LayoutProbe,
    pub profile: Option<BoxProfile>,
    pub maa: Option<MaaSchedule>,
    pub training_advice: Option<PlayerTrainingAdviceReport>,
}

pub struct TimedFailure {
    pub current: Option<LayoutProbe>,
    pub rotation: Option<TeamRotationReport>,
    pub profile: Option<BoxProfile>,
    pub maa: Option<MaaSchedule>,
    pub training_advice: Option<PlayerTrainingAdviceReport>,
    pub error: Error,
}

pub struct AutoExecution {
    pub report: AutoRotationReport,
    pub display_profile: TimedRotationProfile,
    pub daily: DailyTotals,
    pub scores: Vec<ShiftEfficiencies>,
    pub shift_hours: [f64; 2],
    pub profile: BoxProfile,
    pub maa: MaaSchedule,
    pub training_advice: PlayerTrainingAdviceReport,
}

pub enum AppSolveOutcome {
    TimedComplete(TimedExecution),
    TimedPartialFailure(TimedFailure),
    AutoComplete(AutoExecution),
}

/// Validate and normalize an inline `OperBox` payload consistently across transports.
pub fn normalize_inline_operbox(
    mut entries: Vec<OperBoxEntry>,
    plan_compute_compat: bool,
) -> Result<OperBox> {
    if entries.is_empty() || entries.len() > MAX_OPERBOX_ENTRIES {
        return Err(Error::msg(format!(
            "operbox must contain between 1 and {MAX_OPERBOX_ENTRIES} entries"
        )));
    }

    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.id = entry.id.trim().to_string();
        entry.name = entry.name.trim().to_string();
        if entry.id.is_empty() || entry.name.is_empty() {
            return Err(Error::msg(format!(
                "operbox entry {} must have non-empty id and name",
                index + 1
            )));
        }
        if !ids.insert(entry.id.clone()) {
            return Err(Error::msg(format!("duplicate operbox id {}", entry.id)));
        }
        if !names.insert(entry.name.clone()) {
            return Err(Error::msg(format!("duplicate operbox name {}", entry.name)));
        }
        if !(1..=6).contains(&entry.potential) {
            return Err(Error::msg(format!(
                "{} potential must be between 1 and 6",
                entry.name
            )));
        }
    }

    if plan_compute_compat {
        OperBox::from_entries_for_plan_compute_compat(entries)
    } else {
        OperBox::from_entries(entries)
    }
}

/// Validate a label field consistently across `serve` and `http-serve`.
pub fn validated_label(value: Option<&str>, fallback: &str, field: &str) -> Result<String> {
    let value = value.unwrap_or(fallback).trim();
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

/// Validate an HTTP `SolveRequest` before acquiring slow-lane execution capacity.
pub fn validate_solve_request(request: &SolveRequest) -> Result<ValidatedSolveInput> {
    if !(MIN_PLAN_SCHEMA_VERSION..=MAX_PLAN_SCHEMA_VERSION).contains(&request.schema_version) {
        return Err(Error::msg(format!(
            "unsupported plan schema version {}; expected {} through {}",
            request.schema_version, MIN_PLAN_SCHEMA_VERSION, MAX_PLAN_SCHEMA_VERSION
        )));
    }
    if request.options.top == 0 || request.options.top > MAX_TOP_K {
        return Err(Error::msg(format!("top must be between 1 and {MAX_TOP_K}")));
    }
    if request.layout.rooms.is_empty() || request.layout.rooms.len() > MAX_LAYOUT_ROOMS {
        return Err(Error::msg(format!(
            "layout rooms must contain between 1 and {MAX_LAYOUT_ROOMS} entries"
        )));
    }
    let blueprint = BaseBlueprint::from(&request.layout);
    blueprint.validate()?;

    validate_contract_operbox(&request.operbox)?;
    let raw_entries: Vec<OperBoxEntry> = request.operbox.iter().map(OperBoxEntry::from).collect();
    let operbox = normalize_inline_operbox(raw_entries, false)?;

    let layout_label = validated_label(
        request.labels.layout.as_deref(),
        request
            .layout
            .template
            .as_deref()
            .unwrap_or("inline-layout"),
        "layout label",
    )?;
    let operbox_label = validated_label(
        request.labels.operbox.as_deref(),
        "inline-operbox",
        "operbox label",
    )?;
    let rotation_request = request.options.rotation.to_core()?;
    if matches!(rotation_request, RotationRequest::Auto(_)) && request.schema_version != 8 {
        return Err(Error::msg(format!(
            "auto rotation requires schema_version 8 (got {})",
            request.schema_version
        )));
    }
    if matches!(
        rotation_request,
        RotationRequest::Timed(TimedRotationRequest::Named(
            TimedRotationProfile::Fiammetta8_8_4_4
        ))
    ) && !request.options.fiammetta_enable
    {
        return Err(Error::msg(
            "fiammetta-8844 requires fiammetta_enable=true; disable conflicts with the explicit Fiammetta rotation profile",
        ));
    }
    let system_preferences: HashMap<String, String> = request
        .options
        .system_preferences
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    Ok(ValidatedSolveInput {
        schema_version: request.schema_version,
        blueprint,
        operbox,
        layout_label,
        operbox_label,
        top_k: request.options.top,
        rotation_request,
        system_preferences,
        maa_title: request.options.maa_title.clone(),
        fiammetta_enable: request.options.fiammetta_enable,
        support_combinations_enable: request.options.support_combinations_enable,
        assert_invariants: request.options.assert_invariants,
    })
}

/// Execute a unified solve request (timed or auto rotation) against preloaded runtime datasets.
pub fn execute_solve_request(
    core: &SolverCoreData,
    request: &SolveRequest,
    cancel: &CancelToken,
) -> Result<SolveResponse> {
    cancel.check()?;
    core.ensure_valid()?;
    let validated = validate_solve_request(request)?;
    execute_validated_solve(core, &validated, cancel)
}

/// Execute an already-validated HTTP solve input with full cancellation propagation.
pub fn execute_validated_solve(
    core: &SolverCoreData,
    validated: &ValidatedSolveInput,
    cancel: &CancelToken,
) -> Result<SolveResponse> {
    cancel.check()?;
    core.warmup_once_locks()?;
    let resources = PlanAppResources::from(core);
    let outcome = execute_plan_with_resources(
        resources,
        PlanAppInput {
            schema_version: validated.schema_version,
            blueprint: &validated.blueprint,
            operbox: &validated.operbox,
            layout_label: &validated.layout_label,
            operbox_label: &validated.operbox_label,
            baseline_operbox: None,
            top_k: validated.top_k,
            rotation_request: validated.rotation_request,
            system_preferences: &validated.system_preferences,
            maa_title: validated.maa_title.as_deref(),
            fiammetta_candidates_out: None,
            fiammetta_enable: validated.fiammetta_enable,
            support_combinations_enable: validated.support_combinations_enable,
            assert_invariants: validated.assert_invariants,
            requested_profile: true,
            requested_maa: true,
            requested_training_advice: true,
        },
        cancel,
    )?;
    project_solve_response(validated.schema_version, outcome)
}

/// Shared orchestration entrypoint used by both HTTP `http-serve` and NDJSON/CLI `serve`/`plan`.
pub fn execute_plan_with_resources(
    resources: PlanAppResources<'_>,
    input: PlanAppInput<'_>,
    cancel: &CancelToken,
) -> Result<AppSolveOutcome> {
    cancel.check()?;
    if let Some(core) = resources.source_core {
        core.warmup_once_locks()?;
    }
    if let Some(model) = resources.mood_model {
        model.validate()?;
    }
    let _memo_scope = crate::search::ensure_search_memo_scope();
    let _trace = crate::profile::ensure_solver_perf_trace(input.layout_label, input.operbox_label);

    match input.rotation_request {
        RotationRequest::Timed(timed_request) => {
            execute_timed_with_resources(resources, &input, timed_request, cancel)
        }
        RotationRequest::Auto(timing) => {
            execute_auto_with_resources(resources, &input, timing, cancel)
        }
    }
}

fn execute_timed_with_resources(
    resources: PlanAppResources<'_>,
    input: &PlanAppInput<'_>,
    rotation_request: TimedRotationRequest,
    cancel: &CancelToken,
) -> Result<AppSolveOutcome> {
    cancel.check()?;
    let total_started = Instant::now();
    let total_before = crate::profile::solver_perf_snapshot();
    let result = execute_timed_inner(resources, input, rotation_request, cancel);
    let total_after = crate::profile::solver_perf_snapshot();
    let complete = matches!(result, Ok(AppSolveOutcome::TimedComplete(_)));
    crate::profile::emit_solver_stage(
        "plan_compute",
        "total",
        if complete { "ok" } else { "error" },
        total_started.elapsed(),
        total_before,
        total_after,
    );
    result
}

fn execute_timed_inner(
    resources: PlanAppResources<'_>,
    input: &PlanAppInput<'_>,
    rotation_request: TimedRotationRequest,
    cancel: &CancelToken,
) -> Result<AppSolveOutcome> {
    let stage_started = Instant::now();
    let stage_before = crate::profile::solver_perf_snapshot();
    let current_result = run_timed_probe_with_cancel(
        input.blueprint,
        input.operbox,
        resources.instances,
        resources.table,
        resources.mood_model,
        input.top_k,
        rotation_request,
        input.system_preferences,
        input.fiammetta_enable,
        input.support_combinations_enable,
        input.fiammetta_candidates_out.clone(),
        cancel,
    );
    let stage_after = crate::profile::solver_perf_snapshot();
    crate::profile::emit_resolve_stage(
        "plan_compute_resolve",
        "current_probe",
        if current_result.is_ok() {
            "ok"
        } else {
            "error"
        },
        stage_started.elapsed(),
        stage_before,
        stage_after,
    );
    crate::profile::emit_solver_stage(
        "plan_compute",
        "current_probe",
        if current_result.is_ok() {
            "ok"
        } else {
            "error"
        },
        stage_started.elapsed(),
        stage_before,
        stage_after,
    );

    let current = match current_result {
        Ok(current) => current,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(error) => {
            if input.assert_invariants {
                return Err(error);
            }
            return Ok(AppSolveOutcome::TimedPartialFailure(TimedFailure {
                current: None,
                rotation: error.partial_rotation_report(),
                profile: None,
                maa: None,
                training_advice: None,
                error,
            }));
        }
    };

    cancel.check()?;
    if input.assert_invariants {
        let stage_started = Instant::now();
        let stage_before = crate::profile::solver_perf_snapshot();
        let invariant_result = assert_final_rotation_invariants_for_request_with_model_and_cancel(
            input.blueprint,
            input.operbox,
            resources.instances,
            resources.table,
            &current.rotation,
            input.fiammetta_enable,
            resources.mood_model,
            cancel,
        );
        let stage_after = crate::profile::solver_perf_snapshot();
        crate::profile::emit_solver_stage(
            "plan_compute",
            "explicit_invariants",
            if invariant_result.is_ok() {
                "ok"
            } else {
                "error"
            },
            stage_started.elapsed(),
            stage_before,
            stage_after,
        );
        invariant_result?;
    }

    cancel.check()?;
    let stage_started = Instant::now();
    let stage_before = crate::profile::solver_perf_snapshot();
    let profile_result = input
        .requested_profile
        .then(|| {
            build_box_profile_from_current_probe(
                &current,
                input.blueprint,
                input.operbox,
                resources.instances,
                resources.table,
                input.layout_label,
                input.operbox_label,
                &BoxProfileOptions {
                    top_k: input.top_k,
                    baseline_operbox: input.baseline_operbox.map(Path::to_path_buf),
                    baseline_snapshot: resources.baseline_snapshot.cloned(),
                    mood_model: resources.mood_model.cloned().map(std::sync::Arc::new),
                    rotation_profile: rotation_request.profile(),
                    rotation_request: Some(rotation_request),
                    system_preferences: input.system_preferences.clone(),
                    fiammetta_enable: input.fiammetta_enable,
                    support_combinations_enable: input.support_combinations_enable,
                    cancel: cancel.clone(),
                    ..BoxProfileOptions::default()
                },
            )
        })
        .transpose();
    let stage_after = crate::profile::solver_perf_snapshot();
    if input.requested_profile {
        crate::profile::emit_solver_stage(
            "plan_compute",
            "profile_baseline",
            if profile_result.is_ok() {
                "ok"
            } else {
                "error"
            },
            stage_started.elapsed(),
            stage_before,
            stage_after,
        );
    }
    let profile = match profile_result {
        Ok(profile) => profile,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(error) => {
            if input.assert_invariants {
                return Err(error);
            }
            let training_advice = input
                .requested_training_advice
                .then_some(resources.training_advice_knowledge)
                .flatten()
                .map(|knowledge| {
                    build_timed_training_advice(
                        input.operbox,
                        input.blueprint,
                        knowledge,
                        &current.rotation,
                    )
                });
            return Ok(AppSolveOutcome::TimedPartialFailure(TimedFailure {
                current: Some(current),
                rotation: None,
                profile: None,
                maa: None,
                training_advice,
                error,
            }));
        }
    };

    cancel.check()?;
    let stage_started = Instant::now();
    let stage_before = crate::profile::solver_perf_snapshot();
    let maa_result = input
        .requested_maa
        .then(|| {
            let mut options = MaaExportOptions::for_blueprint(input.blueprint);
            if let Some(title) = input.maa_title {
                options.title = title.to_string();
            }
            build_from_team_rotation(input.blueprint, &current.rotation, &options)
        })
        .transpose();
    let stage_after = crate::profile::solver_perf_snapshot();
    if input.requested_maa {
        crate::profile::emit_solver_stage(
            "plan_compute",
            "maa_build",
            if maa_result.is_ok() { "ok" } else { "error" },
            stage_started.elapsed(),
            stage_before,
            stage_after,
        );
    }
    let maa = match maa_result {
        Ok(maa) => maa,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(error) => {
            if input.assert_invariants {
                return Err(error);
            }
            let training_advice = input
                .requested_training_advice
                .then_some(resources.training_advice_knowledge)
                .flatten()
                .map(|knowledge| {
                    build_timed_training_advice(
                        input.operbox,
                        input.blueprint,
                        knowledge,
                        &current.rotation,
                    )
                });
            return Ok(AppSolveOutcome::TimedPartialFailure(TimedFailure {
                current: Some(current),
                rotation: None,
                profile,
                maa: None,
                training_advice,
                error,
            }));
        }
    };

    let training_advice = input
        .requested_training_advice
        .then_some(resources.training_advice_knowledge)
        .flatten()
        .map(|knowledge| {
            build_timed_training_advice(
                input.operbox,
                input.blueprint,
                knowledge,
                &current.rotation,
            )
        });

    Ok(AppSolveOutcome::TimedComplete(TimedExecution {
        current,
        profile,
        maa,
        training_advice,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_timed_probe_with_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood_model: Option<&MoodModel>,
    top_k: usize,
    rotation_request: TimedRotationRequest,
    system_preferences: &HashMap<String, String>,
    fiammetta_enable: bool,
    support_combinations_enable: bool,
    fiammetta_candidates_out: Option<PathBuf>,
    cancel: &CancelToken,
) -> Result<LayoutProbe> {
    cancel.check()?;
    let initial_mood = crate::mood::resolve_mood_model(mood_model)?.mood_cap;
    let rotation = schedule_timed_rotation_request(
        blueprint,
        operbox,
        instances,
        table,
        &AssignBaseOptions {
            top_k,
            mood: Some(initial_mood),
            system_preferences: system_preferences.clone(),
            fiammetta_enable,
            support_combinations_enable,
            fiammetta_candidates_out,
            mood_model: mood_model.cloned().map(std::sync::Arc::new),
            cancel: cancel.clone(),
            ..AssignBaseOptions::default()
        },
        rotation_request,
    )?;
    cancel.check()?;

    let shift = reference_shift(&rotation);
    let trade_report = match trade_report_from_shift_efficiencies(
        blueprint,
        &shift.assignment,
        &shift.efficiencies,
    ) {
        Ok(report) => report,
        Err(error) => return Err(Error::with_rotation(&rotation, error)),
    };
    let manu_report = match manu_report_from_shift_efficiencies(
        blueprint,
        &shift.assignment,
        &shift.efficiencies,
    ) {
        Ok(report) => report,
        Err(error) => return Err(Error::with_rotation(&rotation, error)),
    };

    let tier_up_owned = operbox
        .owned
        .values()
        .filter(|p| PromotionTier::is_tier_up(**p))
        .count();
    let trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let manu_pool =
        build_manufacture_pool(&operbox.manufacture_roster(instances), instances, table)?;

    Ok(LayoutProbe {
        owned: operbox.owned_count(),
        tier_up_owned,
        trade_pool_ready: trade_pool.stats(3).ready,
        manufacture_pool_ready: manu_pool.stats(3).ready,
        trade_report,
        manu_report,
        rotation,
    })
}

fn execute_auto_with_resources(
    resources: PlanAppResources<'_>,
    input: &PlanAppInput<'_>,
    timing: AutoRotationTiming,
    cancel: &CancelToken,
) -> Result<AppSolveOutcome> {
    cancel.check()?;
    let initial_mood = crate::mood::resolve_mood_model(resources.mood_model)?.mood_cap;
    let report = schedule_auto_rotation(
        input.blueprint,
        input.operbox,
        resources.instances,
        resources.table,
        &AssignBaseOptions {
            top_k: input.top_k,
            mood: Some(initial_mood),
            system_preferences: input.system_preferences.clone(),
            fiammetta_enable: input.fiammetta_enable,
            support_combinations_enable: input.support_combinations_enable,
            mood_model: resources.mood_model.cloned().map(std::sync::Arc::new),
            cancel: cancel.clone(),
            ..AssignBaseOptions::default()
        },
        timing,
    )?;
    cancel.check()?;
    if input.assert_invariants {
        assert_auto_rotation_invariants_with_model_and_cancel(
            input.blueprint,
            input.operbox,
            resources.instances,
            resources.table,
            &report,
            input.fiammetta_enable,
            resources.mood_model,
            cancel,
        )?;
    }
    cancel.check()?;
    let durin = input.operbox.durin_dorm_planning_count(resources.instances);
    let assignments = [&report.main_assignment, &report.backup_assignment];
    let scores = assignments
        .iter()
        .zip(timing.shift_hours)
        .map(|(assignment, hours)| {
            evaluate_base_assignment_efficiencies_with_model_and_cancel(
                input.blueprint,
                assignment,
                resources.instances,
                resources.table,
                hours,
                Some(durin),
                resources.mood_model,
                cancel,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let (daily_trade, daily_manufacture, daily_power) = crate::schedule::try_cycle_weighted_totals(
        timing.shift_hours.into_iter().zip(&scores),
        None,
    )?;
    let daily = DailyTotals {
        trade: daily_trade,
        manufacture: daily_manufacture,
        power: daily_power,
        production: average_assignment_production(
            input.blueprint,
            &timing
                .shift_hours
                .into_iter()
                .zip(&scores)
                .collect::<Vec<_>>(),
        ),
    };
    let display_profile = if timing.shift_hours == [24.0, 24.0] {
        TimedRotationProfile::MainBackup24_24
    } else {
        TimedRotationProfile::GenericMainBackup
    };
    let trade_report =
        trade_report_from_shift_efficiencies(input.blueprint, &report.main_assignment, &scores[0])?;
    let manu_report =
        manu_report_from_shift_efficiencies(input.blueprint, &report.main_assignment, &scores[0])?;
    let profile = build_box_profile_from_metrics(
        &BoxProfileMetrics {
            owned: input.operbox.owned_count(),
            tier_up_owned: input
                .operbox
                .owned
                .values()
                .filter(|tier| PromotionTier::is_tier_up(**tier))
                .count(),
            trade_pool_ready: build_trade_pool(
                &input.operbox.trade_roster(resources.instances),
                resources.instances,
                resources.table,
            )?
            .stats(3)
            .ready,
            manufacture_pool_ready: build_manufacture_pool(
                &input.operbox.manufacture_roster(resources.instances),
                resources.instances,
                resources.table,
            )?
            .stats(3)
            .ready,
            trade_report: &trade_report,
            manu_report: &manu_report,
            daily: &daily,
            daily_is_estimate: true,
            rotation_profile: display_profile,
        },
        input.blueprint,
        input.operbox,
        resources.instances,
        resources.table,
        input.layout_label,
        input.operbox_label,
        &BoxProfileOptions {
            baseline_snapshot: resources.baseline_snapshot.cloned(),
            mood_model: resources.mood_model.cloned().map(std::sync::Arc::new),
            cancel: cancel.clone(),
            ..BoxProfileOptions::default()
        },
    )?;
    cancel.check()?;
    let mut maa_options = MaaExportOptions::for_blueprint(input.blueprint);
    if let Some(title) = input.maa_title {
        maa_options.title = title.to_string();
    }
    let maa = build_from_auto_rotation(input.blueprint, &report, &maa_options)?;
    let knowledge = resources.training_advice_knowledge.ok_or_else(|| {
        Error::msg("training_advice_knowledge is required for auto rotation execution")
    })?;
    let training_advice = build_player_training_advice_from_room_lines(
        input.operbox,
        input.blueprint,
        knowledge,
        scores.iter().flat_map(|score| score.room_lines.iter()),
    );
    Ok(AppSolveOutcome::AutoComplete(AutoExecution {
        report,
        display_profile,
        daily,
        scores,
        shift_hours: timing.shift_hours,
        profile,
        maa,
        training_advice,
    }))
}

pub fn build_timed_training_advice(
    operbox: &OperBox,
    blueprint: &BaseBlueprint,
    knowledge: &TrainingAdviceKnowledge,
    rotation: &TeamRotationReport,
) -> PlayerTrainingAdviceReport {
    build_player_training_advice_from_room_lines(
        operbox,
        blueprint,
        knowledge,
        rotation
            .shifts
            .iter()
            .flat_map(|shift| shift.efficiencies.room_lines.iter()),
    )
}

/// Project an `AppSolveOutcome` to the unified HTTP v1 `SolveResponse` DTO.
pub fn project_solve_response(
    schema_version: u32,
    outcome: AppSolveOutcome,
) -> Result<SolveResponse> {
    match outcome {
        AppSolveOutcome::TimedComplete(timed) => Ok(SolveResponse {
            schema_version,
            rotation_mode: ContractRotationMode::Timed,
            daily_is_estimate: false,
            maa_execution_complete: true,
            profile: timed
                .profile
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
            rotation: Some(project_timed_rotation(&timed.current.rotation)?),
            maa: timed.maa.as_ref().map(project_maa_schedule),
            training_advice: timed
                .training_advice
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
            error: None,
        }),
        AppSolveOutcome::TimedPartialFailure(failure) => {
            let rotation_report = failure
                .current
                .as_ref()
                .map(|current| &current.rotation)
                .or(failure.rotation.as_ref());
            Ok(SolveResponse {
                schema_version,
                rotation_mode: ContractRotationMode::Timed,
                daily_is_estimate: false,
                maa_execution_complete: true,
                profile: failure
                    .profile
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?,
                rotation: rotation_report.map(project_timed_rotation).transpose()?,
                maa: failure.maa.as_ref().map(project_maa_schedule),
                training_advice: failure
                    .training_advice
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?,
                error: Some(ContractPlanComputeError {
                    code: "PLAN_FAILED".to_string(),
                    stage: "plan.compute".to_string(),
                    message: failure.error.to_string(),
                }),
            })
        }
        AppSolveOutcome::AutoComplete(auto) => Ok(SolveResponse {
            schema_version,
            rotation_mode: ContractRotationMode::AutoRotation,
            daily_is_estimate: true,
            maa_execution_complete: false,
            profile: Some(serde_json::to_value(&auto.profile)?),
            rotation: Some(project_auto_rotation(&auto)?),
            maa: Some(project_maa_schedule(&auto.maa)),
            training_advice: Some(serde_json::to_value(&auto.training_advice)?),
            error: None,
        }),
    }
}

fn timed_profile_wire_name(profile: TimedRotationProfile) -> &'static str {
    match profile {
        TimedRotationProfile::Abc12_6_6 => "abc_12_6_6",
        TimedRotationProfile::Abc12_12_12 => "abc_12_12_12",
        TimedRotationProfile::MainBackup12_12 => "main_backup_12_12",
        TimedRotationProfile::MainBackup24_24 => "main_backup_24_24",
        TimedRotationProfile::GenericMainBackup => "generic_main_backup",
        TimedRotationProfile::GenericAbc => "generic_abc",
        TimedRotationProfile::FiammettaWitch12_12 => "fiammetta_witch_12_12",
        TimedRotationProfile::Fiammetta8_8_4_4 => "fiammetta_8_8_4_4",
        TimedRotationProfile::Abyssal7_5_7_5 => "abyssal_7_5_7_5",
    }
}

fn team_label_wire_name(label: TeamLabel) -> &'static str {
    match label {
        TeamLabel::Alpha => "alpha",
        TeamLabel::Beta => "beta",
        TeamLabel::Gamma => "gamma",
    }
}

fn project_timed_rotation(rotation: &TeamRotationReport) -> Result<ContractSolveRotation> {
    let shifts = rotation
        .shifts
        .iter()
        .map(|shift| {
            Ok(ContractRotationShiftSummary {
                index: shift.index,
                duration_hours: shift.duration_hours,
                active_teams: shift
                    .active_teams
                    .iter()
                    .map(|team| team_label_wire_name(*team).to_string())
                    .collect(),
                resting_team: Some(team_label_wire_name(shift.resting_team).to_string()),
                assignment: serde_json::to_value(&shift.assignment)?,
                efficiencies: project_shift_efficiencies(&shift.efficiencies),
                weighted_trade: shift.weighted_trade.as_f64(),
                weighted_manufacture: shift.weighted_manufacture.as_f64(),
                weighted_power: shift.weighted_power.as_f64(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(ContractSolveRotation {
        profile: timed_profile_wire_name(rotation.profile).to_string(),
        rotation_mode: ContractRotationMode::Timed,
        daily: project_daily_totals(&rotation.daily),
        daily_is_estimate: false,
        shifts,
        warnings: rotation.warnings.clone(),
        auto_rotation: None,
    })
}

fn project_auto_rotation(auto: &AutoExecution) -> Result<ContractSolveRotation> {
    let assignments = [&auto.report.main_assignment, &auto.report.backup_assignment];
    let shifts = assignments
        .iter()
        .zip(&auto.scores)
        .zip(auto.shift_hours)
        .enumerate()
        .map(|(index, ((assignment, efficiencies), duration_hours))| {
            Ok(ContractRotationShiftSummary {
                index,
                duration_hours,
                active_teams: Vec::new(),
                resting_team: None,
                assignment: serde_json::to_value(assignment)?,
                efficiencies: project_shift_efficiencies(efficiencies),
                weighted_trade: efficiencies
                    .try_weighted_trade_for_shifts(duration_hours, &auto.shift_hours)?
                    .as_f64(),
                weighted_manufacture: efficiencies
                    .try_weighted_manufacture_for_shifts(duration_hours, &auto.shift_hours)?
                    .as_f64(),
                weighted_power: efficiencies
                    .try_weighted_power_for_shifts(duration_hours, &auto.shift_hours)?
                    .as_f64(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let rooms = auto
        .report
        .rooms
        .iter()
        .map(|room| {
            Ok(ContractAutoRoomSummary {
                room_id: room.room_id.0.clone(),
                facility: room.facility.into(),
                main_missing_seats: room.main.missing_seats,
                backup_missing_seats: room.backup.missing_seats,
                main_complete: room.main.complete,
                backup_complete: room.backup.complete,
                main: serde_json::to_value(&room.main)?,
                backup: serde_json::to_value(&room.backup)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let constant_dorm_support = auto
        .report
        .constant_dorm_support
        .iter()
        .map(|(id, operators)| {
            (
                id.0.clone(),
                operators.iter().map(|op| op.name.clone()).collect(),
            )
        })
        .collect();

    let assignment_plans = auto
        .report
        .assignment_plans
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let metadata = ContractAutoRotationMetadata {
        mode: auto.report.mode.to_string(),
        timing: ContractAutoRotationTiming {
            shift_hours: auto.shift_hours,
        },
        complete: auto.report.complete,
        rooms,
        constant_dorm_support,
        assignment_plans,
        fiammetta: serde_json::to_value(&auto.report.fiammetta)?,
        maa_execution_complete: false,
    };

    Ok(ContractSolveRotation {
        profile: timed_profile_wire_name(auto.display_profile).to_string(),
        rotation_mode: ContractRotationMode::AutoRotation,
        daily: project_daily_totals(&auto.daily),
        daily_is_estimate: true,
        shifts,
        warnings: auto.report.warnings.clone(),
        auto_rotation: Some(metadata),
    })
}

fn project_daily_totals(daily: &DailyTotals) -> ContractDailyTotals {
    ContractDailyTotals {
        trade: daily.trade.as_f64(),
        manufacture: daily.manufacture.as_f64(),
        power: daily.power.as_f64(),
        production: ContractDailyProduction {
            lmd: daily.production.lmd,
            pure_gold: daily.production.pure_gold,
            battle_records: daily.production.battle_records,
            orundum: daily.production.orundum,
            originium_shards: daily.production.originium_shards,
            equivalent_gold: None,
        },
        drone_production: None,
    }
}

fn project_shift_efficiencies(efficiencies: &ShiftEfficiencies) -> ContractShiftEfficiencies {
    ContractShiftEfficiencies {
        trade_efficiency: efficiencies.trade_efficiency.as_f64(),
        manufacture_efficiency: efficiencies.manufacture_efficiency.as_f64(),
        power_efficiency: efficiencies.power_efficiency.as_f64(),
        room_lines: efficiencies
            .room_lines
            .iter()
            .map(|line| ContractRoomEfficiencyLine {
                room_id: line.room_id.clone(),
                operator_count: line.operator_count,
                operator_efficiency: line.operator_efficiency.as_f64(),
                base_efficiency: line.base_efficiency.as_f64(),
                station_efficiency: line.station_efficiency.as_f64(),
                global_efficiency: line.global_efficiency.as_f64(),
                total_efficiency: line.total_efficiency.as_f64(),
                order_multiplier: line.order_multiplier.as_f64(),
                equivalent_efficiency: line.equivalent_efficiency.as_f64(),
                trade_output_per_day: line.trade_output_per_day,
                unit_trade_per_day: line.unit_trade_per_day,
                unit_gold_per_day: line.unit_gold_per_day,
                unit_originium_per_day: line.unit_originium_per_day,
                trade_rule_id: line.trade_rule_id.clone(),
                manufacture_unit_output_per_day: line.manufacture_unit_output_per_day,
                manufacture_output_per_day: line.manufacture_output_per_day,
                trade_equivalent_efficiency: line.trade_equivalent_efficiency.as_f64(),
                gold_equivalent_efficiency: line.gold_equivalent_efficiency.as_f64(),
                combined_output_value: line.combined_output_value.as_f64(),
                trade_efficiency: line.trade_efficiency.as_f64(),
                trade_skill_efficiency: line.trade_skill_efficiency.as_f64(),
                manufacture_efficiency: line.manufacture_efficiency.as_f64(),
                manufacture_skill_efficiency: line.manufacture_skill_efficiency.as_f64(),
                power_efficiency: line.power_efficiency.as_f64(),
                power_skill_efficiency: line.power_skill_efficiency.as_f64(),
            })
            .collect(),
    }
}

fn project_maa_schedule(maa: &MaaSchedule) -> ContractMaaSchedule {
    ContractMaaSchedule {
        author: maa.author.clone(),
        title: maa.title.clone(),
        description: maa.description.clone(),
        id: maa.id,
        building_type: maa.building_type,
        plan_times: maa.plan_times.clone(),
        plans: maa.plans.iter().map(project_maa_plan).collect(),
    }
}

fn project_maa_plan(plan: &MaaPlan) -> ContractMaaPlan {
    ContractMaaPlan {
        name: plan.name.clone(),
        description: Some(plan.description.clone()),
        duration: None,
        period: None,
        groups: None,
        fiammetta: project_maa_fiammetta(&plan.fiammetta),
        drones: Some(project_maa_drones(&plan.drones)),
        rooms: project_maa_rooms(&plan.rooms),
    }
}

fn project_maa_fiammetta(fiammetta: &MaaFiammetta) -> ContractMaaFiammetta {
    ContractMaaFiammetta {
        enable: fiammetta.enable,
        target: fiammetta.target.clone(),
        order: fiammetta.order.to_string(),
    }
}

fn project_maa_drones(drones: &MaaDrones) -> ContractMaaDrones {
    ContractMaaDrones {
        enable: drones.enable,
        room: drones.room.to_string(),
        index: drones.index,
        rule: None,
        order: drones.order.to_string(),
    }
}

fn project_maa_rooms(rooms: &MaaRooms) -> ContractMaaRooms {
    let map_slots = |slots: &[MaaRoomSlot]| -> Option<Vec<ContractMaaRoomSlot>> {
        (!slots.is_empty()).then(|| slots.iter().map(project_maa_room_slot).collect())
    };
    let map_recycle = |slots: &[MaaRecycleSlot]| -> Option<Vec<ContractMaaRecycleSlot>> {
        (!slots.is_empty()).then(|| slots.iter().map(project_maa_recycle_slot).collect())
    };
    ContractMaaRooms {
        trading: map_slots(&rooms.trading),
        manufacture: map_slots(&rooms.manufacture),
        power: map_slots(&rooms.power),
        dormitory: map_slots(&rooms.dormitory),
        control: map_slots(&rooms.control),
        meeting: map_slots(&rooms.meeting),
        hire: map_slots(&rooms.hire),
        processing: map_slots(&rooms.processing),
        recycle: map_recycle(&rooms.recycle),
        training: None,
    }
}

fn project_maa_room_slot(slot: &MaaRoomSlot) -> ContractMaaRoomSlot {
    ContractMaaRoomSlot {
        skip: slot.skip,
        product: slot.product.map(str::to_string),
        operators: slot
            .operators
            .iter()
            .map(|name| Some(ContractMaaOperatorEntry::Name(name.clone())))
            .collect(),
        sort: slot.sort,
        autofill: slot.autofill,
        candidates: None,
        use_operator_groups: None,
        autofill_slots: None,
    }
}

fn project_maa_recycle_slot(slot: &MaaRecycleSlot) -> ContractMaaRecycleSlot {
    ContractMaaRecycleSlot {
        operators: slot
            .operators
            .iter()
            .map(|name| Some(ContractMaaOperatorEntry::Name(name.clone())))
            .collect(),
        autofill: false,
        skip: None,
        sort: None,
        candidates: None,
        use_operator_groups: None,
    }
}
