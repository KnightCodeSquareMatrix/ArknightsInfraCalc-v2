use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    assign_shift_with_plan_skip, pinned_assignment_excluding, resolve_layout_snapshot,
    AssignBaseOptions, AssignShiftMode, AssignedOperator, AssignmentPlan, BaseAssignment,
    BaseBlueprint, BranchDisableScope, FacilityKind, LayoutContext, OccupancyState, RoomId,
};
use crate::mood::{default_mood_model, try_shift_eta_with_runtime, MoodModel, ShiftEta};
use crate::operbox::OperBox;
use crate::pool::{
    build_control_pool_with_fillers, build_manufacture_pool, build_power_pool_with_fillers,
    build_trade_pool, ControlPool,
};
use crate::profile::SolverPerfSnapshot;
use crate::skill_table::SkillTable;

use super::super::control_rotation::ControlRotationClosure;
use super::super::rotation_types::{
    DailyTotals, FacilityHalf, RuntimeShiftBind, TeamAssignment, TeamLabel, TeamRotationReport,
    TeamShiftResult, TimedRotationProfile,
};
use super::super::shift_bind::shift_binds_from_plan;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AbyssalShortShiftPolicy {
    Opportunistic,
    Disabled,
}

impl AbyssalShortShiftPolicy {
    pub(super) fn default_for(profile: TimedRotationProfile) -> Self {
        match profile {
            TimedRotationProfile::Abc12_6_6 => Self::Opportunistic,
            TimedRotationProfile::Abc12_12_12 => Self::Disabled,
            _ => Self::Disabled,
        }
    }
}

pub(super) struct AbcPeakScaffold {
    pub(super) admitted: OperBox,
    pub(super) originium_pair: OriginiumPairContext,
    pub(super) mood_model: Arc<MoodModel>,
    pub(super) peak: BaseAssignment,
    pub(super) peak_plan: AssignmentPlan,
    pub(super) shift_binds: Vec<RuntimeShiftBind>,
    pub(super) rotating_anchor_names: HashSet<String>,
    pub(super) rotating_meeting_names: HashSet<String>,
    pub(super) peak_mood_eta: Option<ShiftEta>,
    pub(super) shared: BaseAssignment,
    pub(super) shared_names: HashSet<String>,
    pub(super) scaffold_used: HashSet<String>,
    pub(super) t1: Instant,
    pub(super) m1: SolverPerfSnapshot,
}

pub(super) struct AbcHalvesState {
    pub(super) layout: LayoutContext,
    pub(super) pools: ProductionPools,
    pub(super) control_pool: ControlPool,
    pub(super) automatically_excluded_control: HashSet<String>,
    pub(super) shift_binds: Vec<RuntimeShiftBind>,
    pub(super) bound_office_names: HashSet<String>,
    pub(super) construction_issues: Vec<String>,
    pub(super) h1: FacilityHalf,
    pub(super) required_manu_by_room: HashMap<RoomId, Vec<String>>,
    pub(super) alpha: BaseAssignment,
    pub(super) beta: BaseAssignment,
    pub(super) used_ab: HashSet<String>,
    pub(super) gamma_h1: BaseAssignment,
    pub(super) gamma_h1_layout: LayoutContext,
    pub(super) gamma_h2: BaseAssignment,
    pub(super) t2: Instant,
    pub(super) m2: SolverPerfSnapshot,
    pub(super) t3: Instant,
    pub(super) m3: SolverPerfSnapshot,
}

pub(super) struct AbcTeamDirectories {
    pub(super) bound_office_team: HashMap<String, TeamLabel>,
    pub(super) rotating_anchor_team: HashMap<String, TeamLabel>,
    pub(super) rotating_meeting_team: HashMap<String, TeamLabel>,
    pub(super) rotating_recycle_team: HashMap<String, TeamLabel>,
    pub(super) office_ranked_pool: Vec<AssignedOperator>,
    pub(super) meeting_pool: Vec<AssignedOperator>,
    pub(super) recycle_skill_pool: Vec<AssignedOperator>,
    pub(super) reserved: HashSet<String>,
    pub(super) branch_producer: Option<String>,
    pub(super) control_closure: Arc<ControlRotationClosure>,
    pub(super) teams: Vec<TeamAssignment>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn schedule_abc_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    enable_fiammetta_return: bool,
    abyssal_policy: AbyssalShortShiftPolicy,
    profile: TimedRotationProfile,
    gamma_relaxed: &[&str],
    skip_systems: &[&str],
    enable_originium_pair: bool,
    input_order_offset: Option<usize>,
) -> Result<RotationDraft> {
    match schedule_abc_rotation_once(
        blueprint,
        operbox,
        instances,
        table,
        options,
        shift_hours,
        enable_fiammetta_return,
        abyssal_policy,
        profile,
        gamma_relaxed,
        skip_systems,
        enable_originium_pair,
        input_order_offset,
    ) {
        Err(error @ Error::ControlRotationRequiredAnchorsExceedCapacity { .. })
            if !skip_systems.contains(&"pozyomka_durin") =>
        {
            // Preserve the separate optional four-gold Plan fallback. This is
            // capacity admission, not a mood-driven roster rebuild.
            let mut fallback_skip = skip_systems.to_vec();
            fallback_skip.push("pozyomka_durin");
            eprintln!(
                "[rotation-fallback] ordinary trade Plan after the four-gold core made required control anchors infeasible: {error}"
            );
            schedule_abc_rotation_once(
                blueprint,
                operbox,
                instances,
                table,
                options,
                shift_hours,
                enable_fiammetta_return,
                abyssal_policy,
                profile,
                gamma_relaxed,
                &fallback_skip,
                enable_originium_pair,
                input_order_offset,
            )
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)]
fn solve_abc_peak_scaffold(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    skip_systems: &[&str],
    enable_originium_pair: bool,
) -> Result<AbcPeakScaffold> {
    let mut peak_perf = crate::profile::start_solver_stage("rotation_abc", "peak");
    blueprint.validate()?;
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        shift_hours[0] + shift_hours[1].max(shift_hours[2]),
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;

    let mut originium_pair = if enable_originium_pair {
        OriginiumPairContext::for_ordinary_rotation(blueprint, operbox)?
    } else {
        OriginiumPairContext {
            preclaim: OriginiumPairPreclaim::Inactive,
            warning: None,
        }
    };
    let mut peak_options = options.clone();
    peak_options.shift_hours = shift_hours[0] + shift_hours[1].max(shift_hours[2]);
    peak_options.registry_sustain_hours = Some(peak_options.shift_hours);
    peak_options.preclaimed_factory_room = originium_pair.room_id().cloned();

    // 1) 参考高峰班 + 编排计划 → 只取宿舍作为三班共享脚手架；办公室不钉死到 peak。
    // 中枢后续按 αβγ 队伍轮休重分配，不能从 peak 直接钉死。
    // 深海链因歌蕾蒂娅心情消耗 ~3.2/h（最长约 7h），不可进入 12h 主班；
    // 唯一入口是后续 S2 6h 短班的有/无深海双路径评分对比。
    let peak_skip: HashSet<String> = skip_systems.iter().map(|s| s.to_string()).collect();
    let peak_result = if let Some(room_id) = originium_pair.room_id().cloned() {
        match assign_originium_pair_peak(
            blueprint,
            operbox,
            instances,
            table,
            &peak_options,
            &peak_skip,
            &room_id,
            2,
            1,
        ) {
            Ok(result) => result,
            Err(error) if originium_pair_preclaim_failure_allows_fallback(&error) => {
                originium_pair.preclaim = OriginiumPairPreclaim::Inactive;
                peak_options.preclaimed_factory_room = None;
                originium_pair.warning = Some(format!(
                    "{FINAL_INVARIANT_WARNING_PREFIX} {ORIGINIUM_PAIR_WARNING}: {error}; ordinary peak retained"
                ));
                assign_shift_with_plan_skip(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    &peak_options,
                    AssignShiftMode::Peak,
                    &BaseAssignment::default(),
                    &peak_skip,
                )?
            }
            Err(error) => return Err(error),
        }
    } else {
        assign_shift_with_plan_skip(
            blueprint,
            operbox,
            instances,
            table,
            &peak_options,
            AssignShiftMode::Peak,
            &BaseAssignment::default(),
            &peak_skip,
        )?
    };
    let peak = peak_result.assignment;
    let mut peak_plan = peak_result.plan;
    peak_plan.resolve_actual_producer_dependencies(blueprint, &peak, instances, table)?;
    if originium_pair.room_id().is_some() {
        let plan_pair = OriginiumPairContext::from_peak_plan(&peak_plan)?;
        if plan_pair.room_id() != originium_pair.room_id() {
            return Err(Error::msg(format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: peak Plan lost its frozen preclaim room"
            )));
        }
    }
    let shift_binds = shift_binds_from_plan(&peak_plan);
    let peak_office_names = peak_office_operators(blueprint, &peak);
    let rotating_anchor_names = bound_rotating_anchor_operators(blueprint, &peak, &shift_binds);
    let rotating_meeting_names = peak_meeting_operators(blueprint, &peak);
    let excluded_shared_names: HashSet<String> = peak_office_names
        .iter()
        .chain(&rotating_anchor_names)
        .cloned()
        .collect();
    let mood_model = match options.mood_model.as_ref() {
        Some(model) => Arc::clone(model),
        None => Arc::new(default_mood_model()?.clone()),
    };
    let peak_mood_eta = Some(try_shift_eta_with_runtime(
        &mood_model,
        blueprint,
        &peak,
        instances,
        table,
    )?);
    let mut shared = pinned_assignment_excluding(&peak, blueprint, &excluded_shared_names);
    pin_active_dependency_required(
        &mut shared,
        &peak,
        &peak_plan.active_dependencies,
        &shift_binds,
    )?;
    // 被 active dependency 钉进 shared 的会客室成员按全周期共享（required 语义），
    // 不得再进入 rotating meeting cohort，否则 resting 班会因 shared 保留而重复出现。
    let shared_names: HashSet<String> = operators_of(&shared).into_iter().collect();
    let rotating_meeting_names =
        rotating_meeting_names_excluding_shared(rotating_meeting_names, &shared_names);
    let mut scaffold_used: HashSet<String> = operators_of(&shared).into_iter().collect();
    scaffold_used.extend(peak_plan.excluded_operators.iter().cloned());
    peak_perf.finish();
    drop(peak_perf);
    let t1 = Instant::now();
    let m1 = crate::profile::solver_perf_snapshot();
    Ok(AbcPeakScaffold {
        admitted,
        originium_pair,
        mood_model,
        peak,
        peak_plan,
        shift_binds,
        rotating_anchor_names,
        rotating_meeting_names,
        peak_mood_eta,
        shared,
        shared_names,
        scaffold_used,
        t1,
        m1,
    })
}

#[allow(clippy::too_many_arguments)]
fn split_and_build_gamma_halves(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    gamma_relaxed: &[&str],
    scaffold: &AbcPeakScaffold,
) -> Result<AbcHalvesState> {
    let operbox = &scaffold.admitted;
    let peak = &scaffold.peak;
    let peak_plan = &scaffold.peak_plan;
    let shared = &scaffold.shared;
    let mut shift_binds = scaffold.shift_binds.clone();
    let mut gamma_h1_options = options.clone();
    gamma_h1_options.shift_hours = shift_hours[1];
    let mut gamma_h2_options = options.clone();
    gamma_h2_options.shift_hours = shift_hours[2];

    // 2) 以脚手架解算共享 layout；γ 生产搜索稍后按实际 bind 半区构造各自中枢上下文。
    let initial_mood = options.resolved_mood(&scaffold.mood_model)?;
    let layout = resolve_layout_snapshot(
        blueprint,
        shared,
        Some(instances),
        Some(table),
        initial_mood,
    )?;

    let pools = ProductionPools {
        trade: build_trade_pool(&operbox.trade_roster(instances), instances, table)?,
        manu: build_manufacture_pool(&operbox.manufacture_roster(instances), instances, table)?,
        power: build_power_pool_with_fillers(operbox, instances, table)?,
    };
    let control_pool = build_control_pool_with_fillers(operbox, instances, table)?;
    let automatically_excluded_control =
        automatically_excluded_control_names(&control_pool, table)?;

    // 班次绑定（上2休1）来自统一 plan，不再硬编码具体体系。
    // 薇薇安娜的骑士制造增益对普通候选同样有效；若 peak 同时选中薇薇安娜
    // 与砾，则把实际骑士消费者加入同班约束，避免切半时把增益来源与消费者拆开。
    if peak
        .control_operators()
        .iter()
        .any(|operator| operator.name == "薇薇安娜")
        && peak.iter_rooms().any(|room| {
            blueprint
                .room(&room.room_id)
                .is_some_and(|spec| spec.kind == FacilityKind::Factory)
                && room.operators.iter().any(|operator| operator.name == "砾")
        })
    {
        if let Some(bind) = shift_binds
            .iter_mut()
            .find(|bind| bind.operators.iter().any(|name| name == "薇薇安娜"))
        {
            if !bind.operators.iter().any(|name| name == "砾") {
                bind.operators.push("砾".to_string());
            }
        } else {
            shift_binds.push(RuntimeShiftBind {
                operators: vec!["薇薇安娜".to_string(), "砾".to_string()],
                on_shifts: 2,
                off_shifts: 1,
            });
        }
    }
    let bound_office_names = bound_office_operators(blueprint, peak, &shift_binds);
    let mut construction_issues = Vec::new();
    let mut halves = split_production_facilities(
        blueprint,
        peak,
        &shift_binds,
        &peak_plan.rotation_reserves,
        &scaffold.originium_pair,
        &mut construction_issues,
    )?;
    // The preclaimed pair belongs to Alpha; preserve that initial placement.
    if let Some(room_id) = scaffold.originium_pair.room_id() {
        if let Some(alpha_half) = halves.iter().position(|half| half.manu.contains(room_id)) {
            if alpha_half != 0 {
                halves.swap(0, alpha_half);
            }
        }
    }
    let [h1, h2] = halves;
    let required_manu_by_room = active_dependency_required_manu_by_room(
        blueprint,
        peak,
        &peak_plan.active_dependencies,
        &shift_binds,
    );

    // 3) α/β 从 peak 编制按 H1/H2 切半（保留编排已认领的 meta 锚点）；γ 走贸易 role 替补。
    let alpha = production_half_from_peak(peak, &h1);
    let beta = production_half_from_peak(peak, &h2);
    if let Err(message) = peak_plan.verify_trade_anchors_in_alpha_beta(&alpha, &beta) {
        construction_issues.push(message);
    }
    let mut used = scaffold.scaffold_used.clone();
    for name in operators_of(&alpha).into_iter().chain(operators_of(&beta)) {
        used.insert(name);
    }
    let t2 = Instant::now();
    let m2 = crate::profile::solver_perf_snapshot();

    // 4) γ 为替补：S2 接 H1、S3 接 H2，干员与 α/β 互斥（两次各自从剩余池取，可复用同人）。
    let mut used_ab = used;
    used_ab.extend(bound_control_operators(blueprint, peak, &shift_binds));
    // A bound office member must remain available for the office assignment;
    // do not let gamma production consume the other side of the bind first.
    used_ab.extend(bound_office_names.iter().cloned());
    // A bound rotating anchor (dorm / workshop / training-room support such as the
    // Rhine group) is placed per shift by `assign_rotating_anchors` and owned by one
    // team. Gamma production must not also take it, otherwise the member belongs to
    // two teams, works every shift and never rests.
    used_ab.extend(scaffold.rotating_anchor_names.iter().cloned());
    // Peak meeting members keep their cohort; gamma must not claim a second
    // working role before the meeting cohorts are frozen.
    used_ab.extend(scaffold.rotating_meeting_names.iter().cloned());

    let build_gamma_occupancy = |coexist: &BaseAssignment| {
        let mut occupancy = OccupancyState::new();
        for name in &used_ab {
            // 候选分支的菲亚续命目标跨班复用：目标在 peak（S1）已上岗时，其原房会
            // 通过 coexist 延续到 S2/S3；γ 只在目标尚未在 coexist 在岗的班次放行它，
            // 避免跨班时在另一间贸易房重复落位（multiple room slots）。目标是各组合
            // 的唯一 core，不参与 shift_bind / rotation_reserves / active dependency
            // 的绑定闭包，也不出现在办公室/宿舍，移除无副作用。
            if gamma_relaxed.contains(&name.as_str()) && !coexist.has_operator(name) {
                continue;
            }
            occupancy.mark_branch_disabled(name.clone(), BranchDisableScope::BranchAll);
        }
        occupancy
    };

    let mut gamma_h1 = BaseAssignment::default();
    let gamma_h1_context =
        gamma_production_coexist_seed(blueprint, shared, peak, &shift_binds, &h1, &beta);
    let mut occupancy_g1 = build_gamma_occupancy(&gamma_h1_context.assignment);
    let mut gamma_h2 = BaseAssignment::default();
    let gamma_h2_context =
        gamma_production_coexist_seed(blueprint, shared, peak, &shift_binds, &h2, &alpha);
    let mut occupancy_g2 = build_gamma_occupancy(&gamma_h2_context.assignment);
    construction_issues.extend(place_rotation_reserves_for_halves(
        blueprint,
        operbox,
        &peak_plan.rotation_reserves,
        &h1,
        &mut gamma_h1,
        &mut occupancy_g1,
        &h2,
        &mut gamma_h2,
        &mut occupancy_g2,
    )?);
    let disable_gamma_perception = |coexist: &BaseAssignment, occupancy: &mut OccupancyState| {
        let coexist_ops = coexist.operator_names();
        let excluded: HashSet<String> = used_ab
            .iter()
            .filter(|name| !coexist_ops.contains(*name))
            .cloned()
            .collect();
        if !crate::layout::deferred_support::plan_allows_perception_consumers(
            peak_plan,
            blueprint,
            operbox,
            instances,
            table,
            initial_mood,
            Some(&excluded),
        ) {
            for name in crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS {
                if !peak_plan.has_anchor(name) {
                    occupancy.mark_branch_disabled(name, BranchDisableScope::BranchAll);
                }
            }
        }
    };

    let mut gamma_h1_coexist = gamma_h1_context.assignment.clone();
    merge_rooms(&mut gamma_h1_coexist, &gamma_h1);
    if !gamma_h1_coexist.is_in_normal_base(blueprint, ULPIANUS_NAME) {
        // Deepcolor's trade bonus has a final-state ULPianus presence requirement.
        // This gamma branch does not own a ULPianus placement, so it may only use
        // Deepcolor when the shared/coexisting assignment already proves presence.
        occupancy_g1.mark_branch_disabled(SPHINX_NAME, BranchDisableScope::BranchAll);
    }
    disable_gamma_perception(&gamma_h1_coexist, &mut occupancy_g1);
    let mut gamma_h1_perf = crate::profile::start_solver_stage("rotation_abc", "gamma_h1");
    assign_gamma_half(
        blueprint,
        instances,
        &gamma_h1_context.assignment,
        &pools,
        table,
        &gamma_h1_options,
        &h1,
        &required_manu_by_room,
        peak_plan,
        &mut gamma_h1,
        &mut occupancy_g1,
    )?;
    print_trade_rotation_debug("gamma_h1 after fill", &gamma_h1);
    let mut gamma_h1_full_context = gamma_h1_context.assignment.clone();
    merge_rooms(&mut gamma_h1_full_context, &gamma_h1);
    let gamma_h1_layout = resolve_layout_snapshot(
        blueprint,
        &gamma_h1_full_context,
        Some(instances),
        Some(table),
        initial_mood,
    )?;

    gamma_h1_perf.finish();
    drop(gamma_h1_perf);

    let mut gamma_h2_coexist = gamma_h2_context.assignment.clone();
    merge_rooms(&mut gamma_h2_coexist, &gamma_h2);
    if !gamma_h2_coexist.is_in_normal_base(blueprint, ULPIANUS_NAME) {
        occupancy_g2.mark_branch_disabled(SPHINX_NAME, BranchDisableScope::BranchAll);
    }
    disable_gamma_perception(&gamma_h2_coexist, &mut occupancy_g2);

    let mut gamma_h2_perf = crate::profile::start_solver_stage("rotation_abc", "gamma_h2");
    assign_gamma_half(
        blueprint,
        instances,
        &gamma_h2_context.assignment,
        &pools,
        table,
        &gamma_h2_options,
        &h2,
        &required_manu_by_room,
        peak_plan,
        &mut gamma_h2,
        &mut occupancy_g2,
    )?;
    gamma_h2_perf.finish();
    drop(gamma_h2_perf);
    print_trade_rotation_debug("gamma_h2 after fill", &gamma_h2);
    if let Err(error) = validate_rotation_reserves_before_postprocess(
        blueprint,
        &peak_plan.rotation_reserves,
        &h1,
        &gamma_h1,
        &h2,
        &gamma_h2,
    ) {
        match error {
            Error::ScheduleQuality(message) => construction_issues.push(message),
            error => return Err(error),
        }
    }
    let t3 = Instant::now();
    let m3 = crate::profile::solver_perf_snapshot();

    Ok(AbcHalvesState {
        layout,
        pools,
        control_pool,
        automatically_excluded_control,
        shift_binds,
        bound_office_names,
        construction_issues,
        h1,
        required_manu_by_room,
        alpha,
        beta,
        used_ab,
        gamma_h1,
        gamma_h1_layout,
        gamma_h2,
        t2,
        m2,
        t3,
        m3,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_abc_fiammetta_and_finalize_draft(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    enable_fiammetta_return: bool,
    profile: TimedRotationProfile,
    t0: Instant,
    scaffold: AbcPeakScaffold,
    halves: AbcHalvesState,
    dirs: AbcTeamDirectories,
    mut shifts: Vec<TeamShiftResult>,
) -> Result<RotationDraft> {
    let operbox = &scaffold.admitted;
    // Candidate actions still address alpha phases. The adapter restores full
    // shifts to input order after attaching them; mood selection above already
    // followed that same input chronology.
    shifts.sort_by_key(|shift| shift.index);
    let initial_mood = options.resolved_mood(&scaffold.mood_model)?;
    let mut report = RotationDraft {
        prepared: false,
        mood_model: Some(Arc::clone(&scaffold.mood_model)),
        report: TeamRotationReport {
            profile,
            auxiliary_initial_mood: initial_mood,
            assignment_plans: vec![scaffold.peak_plan.clone()],
            peak_plan: scaffold.peak_plan.clone(),
            runtime_shift_binds: halves.shift_binds,
            peak_mood_eta: scaffold.peak_mood_eta,
            teams: dirs.teams,
            daily: DailyTotals::default(),
            warnings: rotation_shortfall_warnings(blueprint, &shifts),
            shifts,
            elapsed: t0.elapsed(),
        },
    };
    report.warnings.extend(
        halves
            .construction_issues
            .into_iter()
            .map(|message| format!("{FINAL_INVARIANT_WARNING_PREFIX} {message}")),
    );
    if let Some(warning) = scaffold.originium_pair.warning() {
        report.warnings.push(warning);
    }

    // Auxiliary work does not activate an unused control-directory cohort.
    // Explicit auxiliary binds retain their declared team independently.
    let actual_cohort_work: HashSet<_> = report
        .shifts
        .iter()
        .flat_map(|shift| shift.assignment.iter_rooms())
        .filter(|room| {
            blueprint.room(&room.room_id).is_some_and(|spec| {
                !matches!(
                    spec.kind,
                    FacilityKind::Dormitory | FacilityKind::Office | FacilityKind::MeetingRoom
                )
            })
        })
        .flat_map(|room| &room.operators)
        .map(|op| op.name.clone())
        .collect();
    for team in &mut report.report.teams {
        team.operators.retain(|name| {
            actual_cohort_work.contains(name)
                || dirs.rotating_anchor_team.contains_key(name)
                || dirs.bound_office_team.contains_key(name)
                || dirs.rotating_meeting_team.contains_key(name)
        });
    }

    if enable_fiammetta_return {
        for shift in &report.report.shifts {
            print_trade_rotation_debug(
                &format!("before fiammetta shift {}", shift.index + 1),
                &shift.assignment,
            );
        }
        let applied_single_core = apply_profile_fiammetta_rotation(
            blueprint,
            operbox,
            instances,
            table,
            options,
            profile,
            &report.report.teams,
            &report.report.peak_plan.continuous_roles,
            &report.report.runtime_shift_binds,
            &scaffold.originium_pair,
            &report.report.assignment_plans,
            &mut report.report.shifts,
        )?;
        for shift in &report.report.shifts {
            print_trade_rotation_debug(
                &format!("after single-core fiammetta shift {}", shift.index + 1),
                &shift.assignment,
            );
        }
        let _applied_witch = if applied_single_core {
            false
        } else {
            apply_witch_group_fiammetta_rotation(
                blueprint,
                operbox,
                instances,
                table,
                options,
                profile,
                &report.report.runtime_shift_binds,
                &mut report.report.shifts,
            )?
        };
        for shift in &report.report.shifts {
            print_trade_rotation_debug(
                &format!("after all fiammetta shift {}", shift.index + 1),
                &shift.assignment,
            );
        }
    }
    let quality_warnings: Vec<_> = std::mem::take(&mut report.report.warnings)
        .into_iter()
        .filter(|warning| warning.starts_with(FINAL_INVARIANT_WARNING_PREFIX))
        .collect();
    report.warnings = rotation_shortfall_warnings(blueprint, &report.report.shifts);
    report.warnings.extend(quality_warnings);
    let t4 = Instant::now();
    let m4 = crate::profile::solver_perf_snapshot();

    fn ms(a: Instant, b: Instant) -> f64 {
        a.duration_since(b).as_secs_f64() * 1000.0
    }

    eprintln!(
        "[计时] 轮换·peak班={:.2}ms  resolve+建池+切半={:.2}ms  γ替补={:.2}ms  三班评分={:.2}ms  轮换总计={:.2}ms",
        ms(scaffold.t1, t0),
        ms(halves.t2, scaffold.t1),
        ms(halves.t3, halves.t2),
        ms(t4, halves.t3),
        ms(t4, t0),
    );
    for (stage, elapsed, before, after) in [
        (
            "shared_pool_split",
            halves.t2.duration_since(scaffold.t1),
            scaffold.m1,
            halves.m2,
        ),
        (
            "gamma",
            halves.t3.duration_since(halves.t2),
            halves.m2,
            halves.m3,
        ),
        (
            "shifts_and_postprocess",
            t4.duration_since(halves.t3),
            halves.m3,
            m4,
        ),
    ] {
        crate::profile::emit_solver_stage("rotation_abc", stage, "ok", elapsed, before, after);
    }

    report.elapsed = t4.duration_since(t0);
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn schedule_abc_rotation_once(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    enable_fiammetta_return: bool,
    abyssal_policy: AbyssalShortShiftPolicy,
    profile: TimedRotationProfile,
    gamma_relaxed: &[&str],
    skip_systems: &[&str],
    enable_originium_pair: bool,
    input_order_offset: Option<usize>,
) -> Result<RotationDraft> {
    let t0 = Instant::now();
    let mut stage_perf = crate::profile::start_solver_stage("rotation_abc", "total");
    let scaffold = solve_abc_peak_scaffold(
        blueprint,
        operbox,
        instances,
        table,
        options,
        shift_hours,
        skip_systems,
        enable_originium_pair,
    )?;
    let halves = split_and_build_gamma_halves(
        blueprint,
        instances,
        table,
        options,
        shift_hours,
        gamma_relaxed,
        &scaffold,
    )?;
    let mut dirs = partition_abc_control_and_auxiliary_teams(
        blueprint,
        instances,
        table,
        options,
        shift_hours,
        abyssal_policy,
        &scaffold,
        &halves,
    )?;
    let shifts = assemble_abc_shifts(
        blueprint,
        instances,
        table,
        options,
        shift_hours,
        abyssal_policy,
        input_order_offset,
        &scaffold,
        &halves,
        &mut dirs,
    )?;
    let report = apply_abc_fiammetta_and_finalize_draft(
        blueprint,
        instances,
        table,
        options,
        enable_fiammetta_return,
        profile,
        t0,
        scaffold,
        halves,
        dirs,
        shifts,
    )?;
    stage_perf.finish();
    Ok(report)
}
