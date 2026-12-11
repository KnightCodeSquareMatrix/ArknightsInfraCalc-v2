//! Shared application-layer entry points for HTTP `http-serve` and CLI `plan` / `debug`.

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
    validate_contract_operbox, ContractAutoDormSupport, ContractAutoFiammettaConfig,
    ContractAutoFiammettaExchange, ContractAutoFiammettaTarget, ContractAutoRotationMeta,
    ContractAutoRotationTiming, ContractDailyProduction, ContractDailyTotals, ContractFacilityKind,
    ContractPlanComputeError, ContractRoomEfficiencyDetail, ContractRotationMode,
    ContractScheduleModel, ContractScheduleShift, ContractScheduleWarning,
    ContractShiftEfficiencies, ContractShiftEvents, ContractShiftRoom, ContractShiftSlotAssignment,
    ManualDroneAccounting, ManualOutputKind, ManualShiftDroneSummary, SolveRequest, SolveResponse,
    HTTP_CONTRACT_VERSION,
};
use crate::error::{Error, Result};
use crate::export::{
    build_from_auto_rotation, build_from_team_rotation, MaaExportOptions, MaaSchedule,
};
use crate::instances::OperatorInstances;
use crate::layout::{
    AssignBaseOptions, BaseAssignment, BaseBlueprint, FacilityKind, RoomBlueprint, RoomProduct,
};
use crate::mood::MoodModel;
use crate::operbox::{OperBox, OperBoxEntry};
use crate::pool::{build_manufacture_pool, build_trade_pool};
use crate::runtime::SolverCoreData;
use crate::schedule::{
    assert_auto_rotation_invariants_with_model_and_cancel,
    assert_final_rotation_invariants_for_request_with_model_and_cancel,
    average_assignment_production, evaluate_base_assignment_efficiencies_with_model_and_cancel,
    schedule_auto_rotation, schedule_timed_rotation_request, AutoRotationReport,
    AutoRotationTiming, DailyTotals, DroneAction, RoomEfficiencyLine, RotationRequest,
    ShiftEfficiencies, TeamLabel, TeamRotationReport, TimedRotationProfile, TimedRotationRequest,
};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;
use crate::trade::input::TradeOrderKind;
use crate::trade::unit_output::regular_trade_unit_output_per_day;
use crate::trade::GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY;
use crate::training_advice::{
    build_player_training_advice_from_room_lines, PlayerTrainingAdviceReport,
    TrainingAdviceKnowledge,
};
use crate::types::RecipeKind;

pub const MAX_LAYOUT_ROOMS: usize = 64;
pub const MAX_LABEL_BYTES: usize = 200;
pub const MAX_TOP_K: usize = 100;
pub const MAX_OPERBOX_ENTRIES: usize = 1000;
const ORUNDUM_ORDER_BASE_DAILY: f64 = 240.0;
const GOLD_VALUE_BASE_DAILY: f64 = 10_000.0;
const EXPERIENCE_BASE_DAILY: f64 = 8_000.0;
const SHARD_BASE_DAILY: f64 = 24.0;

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

/// Transport-neutral orchestration inputs shared across CLI `plan` and HTTP `http-serve`.
pub struct PlanAppInput<'a> {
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
    pub blueprint: BaseBlueprint,
    pub current: LayoutProbe,
    pub profile: Option<BoxProfile>,
    pub maa: Option<MaaSchedule>,
    pub training_advice: Option<PlayerTrainingAdviceReport>,
}

pub struct TimedFailure {
    pub blueprint: BaseBlueprint,
    pub current: Option<LayoutProbe>,
    pub rotation: Option<TeamRotationReport>,
    pub profile: Option<BoxProfile>,
    pub maa: Option<MaaSchedule>,
    pub training_advice: Option<PlayerTrainingAdviceReport>,
    pub error: Error,
}

pub struct AutoExecution {
    pub blueprint: BaseBlueprint,
    pub report: AutoRotationReport,
    pub display_profile: TimedRotationProfile,
    pub daily: DailyTotals,
    pub scores: Vec<ShiftEfficiencies>,
    pub shift_hours: [f64; 2],
    pub profile: BoxProfile,
    pub maa: Option<MaaSchedule>,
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
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(Error::msg(format!(
            "unsupported contract_version {}; expected {HTTP_CONTRACT_VERSION}",
            request.contract_version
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
            requested_maa: false,
            requested_training_advice: true,
        },
        cancel,
    )?;
    project_solve_response(outcome)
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
                blueprint: input.blueprint.clone(),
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
                blueprint: input.blueprint.clone(),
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
                blueprint: input.blueprint.clone(),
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
        blueprint: input.blueprint.clone(),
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
    let maa = input
        .requested_maa
        .then(|| {
            let mut maa_options = MaaExportOptions::for_blueprint(input.blueprint);
            if let Some(title) = input.maa_title {
                maa_options.title = title.to_string();
            }
            build_from_auto_rotation(input.blueprint, &report, &maa_options)
        })
        .transpose()?;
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
        blueprint: input.blueprint.clone(),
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

/// Project an `AppSolveOutcome` to the unified HTTP v1 (contract v2) `SolveResponse` DTO.
pub fn project_solve_response(outcome: AppSolveOutcome) -> Result<SolveResponse> {
    match outcome {
        AppSolveOutcome::TimedComplete(timed) => Ok(SolveResponse {
            contract_version: HTTP_CONTRACT_VERSION,
            schedule: Some(project_timed_schedule(
                &timed.blueprint,
                &timed.current.rotation,
            )?),
            profile: timed.profile,
            training_advice: timed.training_advice,
            error: None,
        }),
        AppSolveOutcome::TimedPartialFailure(failure) => {
            let rotation_report = failure
                .current
                .as_ref()
                .map(|current| &current.rotation)
                .or(failure.rotation.as_ref());
            Ok(SolveResponse {
                contract_version: HTTP_CONTRACT_VERSION,
                schedule: rotation_report
                    .map(|report| project_timed_schedule(&failure.blueprint, report))
                    .transpose()?,
                profile: failure.profile,
                training_advice: failure.training_advice,
                error: Some(ContractPlanComputeError {
                    code: "PLAN_FAILED".to_string(),
                    stage: "solve".to_string(),
                    message: failure.error.to_string(),
                }),
            })
        }
        AppSolveOutcome::AutoComplete(auto) => Ok(SolveResponse {
            contract_version: HTTP_CONTRACT_VERSION,
            schedule: Some(project_auto_schedule(&auto)?),
            profile: Some(auto.profile),
            training_advice: Some(auto.training_advice),
            error: None,
        }),
    }
}

fn timed_profile_wire_name(profile: TimedRotationProfile) -> &'static str {
    match profile {
        TimedRotationProfile::Single24 => "single_24",
        TimedRotationProfile::GenericSingle => "generic_single",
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

fn room_efficiency_detail(
    bp_room: &RoomBlueprint,
    line: Option<&RoomEfficiencyLine>,
    member_count: usize,
) -> Option<ContractRoomEfficiencyDetail> {
    match bp_room.kind {
        FacilityKind::TradePost => {
            let order = match bp_room.product.as_ref() {
                Some(RoomProduct::Trade { order }) => *order,
                _ => TradeOrderKind::Gold,
            };
            let output_kind = Some(match order {
                TradeOrderKind::Gold => ManualOutputKind::Lmd,
                TradeOrderKind::Originium => ManualOutputKind::Orundum,
            });
            if let Some(line) = line.filter(|_| member_count > 0) {
                let total_eff = line.total_efficiency.as_f64();
                let gold_eq = line.gold_equivalent_efficiency.as_f64();
                let gold_mult = if gold_eq > 0.0 && total_eff > 0.0 {
                    (gold_eq / total_eff * 1000.0).round() / 1000.0
                } else {
                    0.0
                };
                let daily_output = match order {
                    TradeOrderKind::Gold => line.trade_output_per_day,
                    TradeOrderKind::Originium => {
                        ORUNDUM_ORDER_BASE_DAILY * line.final_efficiency.as_f64()
                    }
                };
                Some(ContractRoomEfficiencyDetail {
                    base_efficiency: line.base_efficiency.as_f64(),
                    skill_efficiency: line.trade_skill_efficiency.as_f64(),
                    global_efficiency: line.global_efficiency.as_f64(),
                    total_efficiency: total_eff,
                    order_multiplier: line.order_multiplier.as_f64(),
                    final_efficiency: line.final_efficiency.as_f64(),
                    gold_equivalent_efficiency: gold_eq,
                    gold_output_multiplier: Some(gold_mult),
                    trade_equivalent_efficiency: Some(line.trade_equivalent_efficiency.as_f64()),
                    daily_output: Some(daily_output),
                    output_kind,
                    rule_id: line.trade_rule_id.clone(),
                    used_manual_skill_override: None,
                })
            } else {
                let order_multiplier = match order {
                    TradeOrderKind::Gold => {
                        ((regular_trade_unit_output_per_day(bp_room.level)
                            / GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY)
                            * 1000.0)
                            .round()
                            / 1000.0
                    }
                    TradeOrderKind::Originium => 1.0,
                };
                Some(ContractRoomEfficiencyDetail {
                    order_multiplier,
                    gold_output_multiplier: Some(0.0),
                    trade_equivalent_efficiency: Some(0.0),
                    daily_output: Some(0.0),
                    output_kind,
                    ..Default::default()
                })
            }
        }
        FacilityKind::Factory => {
            let recipe = match bp_room.product.as_ref() {
                Some(RoomProduct::Factory { recipe }) => *recipe,
                _ => RecipeKind::Gold,
            };
            let output_kind = match recipe {
                RecipeKind::Gold => Some(ManualOutputKind::PureGold),
                RecipeKind::BattleRecord => Some(ManualOutputKind::BattleRecords),
                RecipeKind::Originium => Some(ManualOutputKind::OriginiumShards),
                RecipeKind::All => None,
            };
            if let Some(line) = line.filter(|_| member_count > 0) {
                Some(ContractRoomEfficiencyDetail {
                    base_efficiency: line.base_efficiency.as_f64(),
                    skill_efficiency: line.manufacture_skill_efficiency.as_f64(),
                    global_efficiency: line.global_efficiency.as_f64(),
                    total_efficiency: line.total_efficiency.as_f64(),
                    order_multiplier: 1.0,
                    final_efficiency: line.final_efficiency.as_f64(),
                    gold_equivalent_efficiency: 0.0,
                    gold_output_multiplier: None,
                    trade_equivalent_efficiency: None,
                    daily_output: Some(line.manufacture_output_per_day),
                    output_kind,
                    rule_id: None,
                    used_manual_skill_override: None,
                })
            } else {
                Some(ContractRoomEfficiencyDetail {
                    order_multiplier: 1.0,
                    daily_output: Some(0.0),
                    output_kind,
                    ..Default::default()
                })
            }
        }
        FacilityKind::PowerPlant => {
            let line = line.filter(|_| member_count > 0);
            let base_eff = line.map(|l| l.base_efficiency.as_f64()).unwrap_or(0.0);
            let skill_eff = line.map(|l| l.operator_efficiency.as_f64()).unwrap_or(0.0);
            let total_eff = line.map(|l| l.power_efficiency.as_f64()).unwrap_or(0.0);
            Some(ContractRoomEfficiencyDetail {
                base_efficiency: base_eff,
                skill_efficiency: skill_eff,
                global_efficiency: 0.0,
                total_efficiency: total_eff,
                order_multiplier: 1.0,
                final_efficiency: total_eff,
                gold_equivalent_efficiency: 0.0,
                gold_output_multiplier: None,
                trade_equivalent_efficiency: None,
                daily_output: None,
                output_kind: Some(ManualOutputKind::Power),
                rule_id: None,
                used_manual_skill_override: None,
            })
        }
        FacilityKind::Recycle => line.map(|line| ContractRoomEfficiencyDetail {
            base_efficiency: line.base_efficiency.as_f64(),
            skill_efficiency: line.operator_efficiency.as_f64(),
            global_efficiency: 0.0,
            total_efficiency: line.total_efficiency.as_f64(),
            order_multiplier: 1.0,
            final_efficiency: line.total_efficiency.as_f64(),
            gold_equivalent_efficiency: 0.0,
            gold_output_multiplier: None,
            trade_equivalent_efficiency: None,
            daily_output: None,
            output_kind: None,
            rule_id: None,
            used_manual_skill_override: None,
        }),
        _ => None,
    }
}

fn shift_drone_summary(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    efficiencies: &ShiftEfficiencies,
    drone: Option<&DroneAction>,
    shift_index: usize,
    duration_hours: f64,
    total_hours: f64,
) -> ManualShiftDroneSummary {
    let scale = if total_hours > 0.0 {
        24.0 / total_hours
    } else {
        1.0
    };
    let lines_by_id: HashMap<&str, &RoomEfficiencyLine> = efficiencies
        .room_lines
        .iter()
        .map(|l| (l.room_id.as_str(), l))
        .collect();
    let power_charge = efficiencies.power_efficiency.as_f64();
    let drones = power_charge / 6.0 * duration_hours * 60.0;
    let equiv_eff = drones / 480.0;

    let mut target_facility: Option<ContractFacilityKind> = None;
    let mut lmd = 0.0;
    let mut pure_gold = 0.0;
    let mut battle_records = 0.0;

    if let Some(drone) = drone {
        if let Some(room) = blueprint.room(&drone.room_id) {
            match room.kind {
                FacilityKind::TradePost => {
                    target_facility = Some(ContractFacilityKind::TradePost);
                    let is_gold_order = matches!(
                        room.product,
                        Some(RoomProduct::Trade {
                            order: TradeOrderKind::Gold
                        }) | None
                    );
                    if is_gold_order {
                        let line = lines_by_id.get(room.id.0.as_str()).copied();
                        let members_empty = assignment.operators_in(&room.id).is_empty();
                        let detail = room_efficiency_detail(
                            room,
                            line,
                            assignment.operators_in(&room.id).len(),
                        );
                        let order_mult = detail.as_ref().map(|d| d.order_multiplier).unwrap_or(1.0);
                        let gold_mult = detail
                            .as_ref()
                            .and_then(|d| d.gold_output_multiplier)
                            .unwrap_or(0.0);
                        lmd = if members_empty {
                            equiv_eff * regular_trade_unit_output_per_day(room.level) * scale
                        } else {
                            equiv_eff * GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY * order_mult * scale
                        };
                        pure_gold = equiv_eff * (gold_mult * GOLD_VALUE_BASE_DAILY) * scale;
                    }
                }
                FacilityKind::Factory => {
                    target_facility = Some(ContractFacilityKind::Factory);
                    match room.product {
                        Some(RoomProduct::Factory {
                            recipe: RecipeKind::Gold,
                        }) => {
                            pure_gold = equiv_eff * GOLD_VALUE_BASE_DAILY * scale;
                        }
                        Some(RoomProduct::Factory {
                            recipe: RecipeKind::BattleRecord,
                        }) => {
                            battle_records = equiv_eff * EXPERIENCE_BASE_DAILY * scale;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    ManualShiftDroneSummary {
        shift_index,
        target_room_id: drone.map(|d| d.room_id.0.clone()),
        target_facility,
        lmd_per_day: lmd,
        pure_gold_per_day: pure_gold,
        battle_records_per_day: battle_records,
    }
}

fn project_timed_schedule(
    blueprint: &BaseBlueprint,
    rotation: &TeamRotationReport,
) -> Result<ContractScheduleModel> {
    let total_hours: f64 = rotation.shifts.iter().map(|s| s.duration_hours).sum();
    let mut drone_per_shift = Vec::with_capacity(rotation.shifts.len());
    let mut shifts = Vec::with_capacity(rotation.shifts.len());
    let mut total_lmd = 0.0;
    let mut total_gold = 0.0;
    let mut total_br = 0.0;

    for shift in &rotation.shifts {
        let lines_by_id: HashMap<&str, &RoomEfficiencyLine> = shift
            .efficiencies
            .room_lines
            .iter()
            .map(|l| (l.room_id.as_str(), l))
            .collect();
        let drone_summary = shift_drone_summary(
            blueprint,
            &shift.assignment,
            &shift.efficiencies,
            shift.drone.as_ref(),
            shift.index,
            shift.duration_hours,
            total_hours,
        );
        total_lmd += drone_summary.lmd_per_day;
        total_gold += drone_summary.pure_gold_per_day;
        total_br += drone_summary.battle_records_per_day;
        drone_per_shift.push(drone_summary.clone());

        let mut rooms = Vec::with_capacity(blueprint.rooms.len());
        for bp_room in &blueprint.rooms {
            let ops = shift.assignment.operators_in(&bp_room.id);
            let line = lines_by_id.get(bp_room.id.0.as_str()).copied();
            let slots = ops
                .iter()
                .map(|op| ContractShiftSlotAssignment {
                    operator: Some(op.name.clone()),
                    skill_index: None,
                    is_locked: false,
                    is_autofill: false,
                    is_external: false,
                })
                .collect();
            let dorm_autofill = rotation.profile.maa_uses_rest_team_dorm_autofill()
                || shift.assignment.dorm_autofill;
            let (autofill, skip) = if bp_room.kind == FacilityKind::Dormitory {
                if dorm_autofill {
                    (Some(true), false)
                } else {
                    (Some(false), ops.is_empty())
                }
            } else {
                (None, false)
            };
            rooms.push(ContractShiftRoom {
                room_id: bp_room.id.0.clone(),
                facility: bp_room.kind.into(),
                level: bp_room.level,
                product: bp_room.product.clone().map(Into::into),
                slots,
                efficiency: room_efficiency_detail(bp_room, line, ops.len()),
                autofill,
                autofill_slots: Vec::new(),
                skip,
                candidates: Vec::new(),
                use_groups: None,
                maa_group_name: None,
                missing_seats: None,
                seat_complete: None,
            });
        }

        let events = ContractShiftEvents {
            fiammetta_target: shift.fiammetta.as_ref().map(|a| a.target.clone()),
            fiammetta_applied: shift.fiammetta.is_some(),
            drone_target_room_id: drone_summary.target_room_id.clone(),
            drone_target_facility: drone_summary.target_facility,
            drone_summary: Some(drone_summary),
            training_assist: shift
                .assignment
                .training_assist
                .as_ref()
                .map(|op| op.name.clone()),
            empty_recycle: false,
        };

        shifts.push(ContractScheduleShift {
            index: shift.index,
            name: Some(format!("Shift {}", shift.index + 1)),
            duration_hours: shift.duration_hours,
            periods: None,
            active_teams: shift
                .active_teams
                .iter()
                .map(|team| team_label_wire_name(*team).to_string())
                .collect(),
            resting_team: shift
                .resting_team
                .map(|team| team_label_wire_name(team).to_string()),
            efficiencies: project_shift_efficiencies(
                &shift.efficiencies,
                shift.weighted_trade.as_f64(),
                shift.weighted_manufacture.as_f64(),
                shift.weighted_power.as_f64(),
            ),
            rooms,
            events,
            maa_groups: None,
            warnings: Vec::new(),
        });
    }

    let drone_accounting = ManualDroneAccounting {
        total_lmd_per_day: total_lmd,
        total_pure_gold_per_day: total_gold,
        total_battle_records_per_day: total_br,
        per_shift: drone_per_shift,
    };

    Ok(ContractScheduleModel {
        rotation_mode: ContractRotationMode::Timed,
        profile_key: timed_profile_wire_name(rotation.profile).to_string(),
        schedule_mode: None,
        start_time: None,
        daily_is_estimate: false,
        execution_complete: true,
        daily: project_daily_totals(&rotation.daily),
        drone_accounting,
        dorm_locks: Vec::new(),
        shifts,
        auto_metadata: None,
        warnings: rotation
            .warnings
            .iter()
            .map(|msg| ContractScheduleWarning {
                code: "rotation_warning".to_string(),
                message: msg.clone(),
                shift_index: None,
                room_id: None,
                operator: None,
                operators: Vec::new(),
            })
            .collect(),
    })
}

fn project_auto_schedule(auto: &AutoExecution) -> Result<ContractScheduleModel> {
    let total_hours: f64 = auto.shift_hours.iter().sum();
    let assignments = [&auto.report.main_assignment, &auto.report.backup_assignment];
    let room_summaries: HashMap<&str, &crate::schedule::AutoRoomRotation> = auto
        .report
        .rooms
        .iter()
        .map(|r| (r.room_id.0.as_str(), r))
        .collect();
    let mut shifts = Vec::with_capacity(2);
    let mut drone_per_shift = Vec::with_capacity(2);

    for (index, ((assignment, efficiencies), duration_hours)) in assignments
        .iter()
        .zip(&auto.scores)
        .zip(auto.shift_hours)
        .enumerate()
    {
        let lines_by_id: HashMap<&str, &RoomEfficiencyLine> = efficiencies
            .room_lines
            .iter()
            .map(|l| (l.room_id.as_str(), l))
            .collect();
        let drone_summary = shift_drone_summary(
            &auto.blueprint,
            assignment,
            efficiencies,
            None,
            index,
            duration_hours,
            total_hours,
        );
        drone_per_shift.push(drone_summary.clone());

        let mut rooms = Vec::with_capacity(auto.blueprint.rooms.len());
        for bp_room in &auto.blueprint.rooms {
            let ops = assignment.operators_in(&bp_room.id);
            let line = lines_by_id.get(bp_room.id.0.as_str()).copied();
            let state = room_summaries.get(bp_room.id.0.as_str()).map(|r| {
                if index == 0 {
                    &r.main
                } else {
                    &r.backup
                }
            });
            let slots = ops
                .iter()
                .map(|op| ContractShiftSlotAssignment {
                    operator: Some(op.name.clone()),
                    skill_index: None,
                    is_locked: false,
                    is_autofill: false,
                    is_external: false,
                })
                .collect();
            rooms.push(ContractShiftRoom {
                room_id: bp_room.id.0.clone(),
                facility: bp_room.kind.into(),
                level: bp_room.level,
                product: bp_room.product.clone().map(Into::into),
                slots,
                efficiency: room_efficiency_detail(bp_room, line, ops.len()),
                autofill: None,
                autofill_slots: Vec::new(),
                skip: false,
                candidates: Vec::new(),
                use_groups: None,
                maa_group_name: None,
                missing_seats: state.map(|s| s.missing_seats),
                seat_complete: state.map(|s| s.complete),
            });
        }

        let weighted_trade = efficiencies
            .try_weighted_trade_for_shifts(duration_hours, &auto.shift_hours)?
            .as_f64();
        let weighted_manufacture = efficiencies
            .try_weighted_manufacture_for_shifts(duration_hours, &auto.shift_hours)?
            .as_f64();
        let weighted_power = efficiencies
            .try_weighted_power_for_shifts(duration_hours, &auto.shift_hours)?
            .as_f64();
        let events = ContractShiftEvents {
            fiammetta_target: None,
            fiammetta_applied: false,
            drone_target_room_id: None,
            drone_target_facility: None,
            drone_summary: Some(drone_summary),
            training_assist: assignment
                .training_assist
                .as_ref()
                .map(|op| op.name.clone()),
            empty_recycle: false,
        };

        shifts.push(ContractScheduleShift {
            index,
            name: Some(if index == 0 {
                "主力".to_string()
            } else {
                "替补".to_string()
            }),
            duration_hours,
            periods: None,
            active_teams: vec![if index == 0 {
                "alpha".to_string()
            } else {
                "beta".to_string()
            }],
            resting_team: None,
            efficiencies: project_shift_efficiencies(
                efficiencies,
                weighted_trade,
                weighted_manufacture,
                weighted_power,
            ),
            rooms,
            events,
            maa_groups: None,
            warnings: Vec::new(),
        });
    }

    let constant_dorm_support = auto
        .report
        .constant_dorm_support
        .iter()
        .map(|(id, operators)| ContractAutoDormSupport {
            room_id: id.0.clone(),
            operators: operators.iter().map(|op| op.name.clone()).collect(),
        })
        .collect();

    let fiammetta = ContractAutoFiammettaConfig {
        enabled: auto.report.fiammetta.enabled,
        available: auto.report.fiammetta.available,
        priority: auto.report.fiammetta.priority.clone(),
        targets: auto
            .report
            .fiammetta
            .targets
            .iter()
            .map(|t| ContractAutoFiammettaTarget {
                target: t.target.clone(),
                room_id: t.room_id.0.clone(),
                state: t.state.to_string(),
            })
            .collect(),
        dorm_room_id: auto
            .report
            .fiammetta
            .dorm_room_id
            .as_ref()
            .map(|id| id.0.clone()),
        service_period_hours: auto.report.fiammetta.service_period_hours,
        recovery_per_hour: auto.report.fiammetta.recovery_per_hour,
        exchanges: auto
            .report
            .fiammetta
            .exchanges
            .iter()
            .map(|ex| ContractAutoFiammettaExchange {
                target: ex.target.clone(),
                at_hours: ex.at_hours,
                target_mood_before: ex.target_mood_before,
                target_mood_after: ex.target_mood_after,
                fiammetta_mood_before: ex.fiammetta_mood_before,
                fiammetta_mood_after: ex.fiammetta_mood_after,
                ready_after_hours: ex.ready_after_hours,
            })
            .collect(),
    };

    let auto_metadata = ContractAutoRotationMeta {
        mode: auto.report.mode.to_string(),
        timing: ContractAutoRotationTiming {
            shift_hours: auto.report.timing.shift_hours,
        },
        complete: auto.report.complete,
        constant_dorm_support,
        fiammetta,
    };

    Ok(ContractScheduleModel {
        rotation_mode: ContractRotationMode::AutoRotation,
        profile_key: timed_profile_wire_name(auto.display_profile).to_string(),
        schedule_mode: None,
        start_time: None,
        daily_is_estimate: true,
        execution_complete: false,
        daily: project_daily_totals(&auto.daily),
        drone_accounting: ManualDroneAccounting {
            total_lmd_per_day: 0.0,
            total_pure_gold_per_day: 0.0,
            total_battle_records_per_day: 0.0,
            per_shift: drone_per_shift,
        },
        dorm_locks: Vec::new(),
        shifts,
        auto_metadata: Some(auto_metadata),
        warnings: auto
            .report
            .warnings
            .iter()
            .map(|msg| ContractScheduleWarning {
                code: "auto_rotation_warning".to_string(),
                message: msg.clone(),
                shift_index: None,
                room_id: None,
                operator: None,
                operators: Vec::new(),
            })
            .collect(),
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

fn project_shift_efficiencies(
    efficiencies: &ShiftEfficiencies,
    weighted_trade: f64,
    weighted_manufacture: f64,
    weighted_power: f64,
) -> ContractShiftEfficiencies {
    ContractShiftEfficiencies {
        trade_efficiency: efficiencies.trade_efficiency.as_f64(),
        manufacture_efficiency: efficiencies.manufacture_efficiency.as_f64(),
        power_efficiency: efficiencies.power_efficiency.as_f64(),
        weighted_trade,
        weighted_manufacture,
        weighted_power,
    }
}
