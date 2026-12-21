use std::collections::HashSet;

mod commit;
mod control_fill;
mod manufacture_fill;
pub(crate) mod office_control;
mod pipeline;
mod power_fill;
mod producer_fill;
mod run;
mod team_fill;
pub(crate) mod trade_fill;
mod trade_joint;

pub(crate) use control_fill::assign_control_with_saileach;
pub(crate) use manufacture_fill::assign_manu_room_with_anchors;
pub(crate) use manufacture_fill::refill_manu_room_with_core;
pub use power_fill::{assign_power_rooms, assign_power_stations};
pub(crate) use team_fill::assign_team_gamma_half_with_occupancy;
pub use team_fill::{assign_team_gamma_half, assign_team_producer_rooms};
pub(crate) use trade_fill::{
    beta_tailor_names, refill_trade_room_with_core, refill_witch_room_with_tailor,
};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind};
use crate::layout::orchestrate::{
    explain_orchestration_rules, AssignmentPlan, SystemExplainReport,
};
use crate::layout::shift::AssignShiftMode;
use crate::notes::annotate_assignment;
use crate::operbox::OperBox;
use crate::pool::{compile_operator_atoms, ManuPoolEntry, TradePoolEntry};
use crate::scoring::{ScoringPolicyId, TradeManufactureEfficiencyWeights};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;

/// 未被 Plan 认领的金单贸易站的 role 首选顺序偏好。
/// 只改变 `pick_trade_meta_then_plain` 的候选尝试顺序（顺序驱动、不看效率），
/// 首选 role 不可行时回退默认顺序，不构成 required admission。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeRolePreference {
    Witch,
}

#[derive(Debug, Clone)]
pub struct AssignBaseOptions {
    /// 自动排班能力边界，沿用同一 Plan / 搜索 / 完成步骤。
    pub auto_rotation: bool,
    pub top_k: usize,
    /// 显式覆写初始心情；`None` 时自动同步为所用 `MoodModel.mood_cap`。
    pub mood: Option<f64>,
    pub shift_hours: f64,
    /// Initial single-operator control roster ETA window for an explicit profile.
    /// No later search, fill or final-assignment mood admission is performed.
    pub control_work_hours: Option<f64>,
    /// Variant C: peak-step registry selection rejects a system whose own control pins
    /// cannot sustain this many continuous hours. None disables the check.
    pub registry_sustain_hours: Option<f64>,
    /// 中枢分配时跳过 standalone_roster 白名单过滤（轮换编排中体系绑定干员可能不在白名单内）。
    pub skip_standalone_control: bool,
    /// `system_id=alternative_id` 解析后的通用体系路径偏好。
    pub system_preferences: std::collections::HashMap<String, String>,
    /// 金单贸易站自然搜索的 role 首选顺序偏好（B 分支：巫恋组优先）。
    pub trade_role_preference: Option<TradeRolePreference>,
    /// 启用菲亚候选分支时，把 N/A/B 三份最终排班报告写入该目录（调试/对比用）。
    pub fiammetta_candidates_out: Option<std::path::PathBuf>,
    /// 菲亚梅塔主力回岗覆盖开关；`false` 时 ABC 排班不生成回岗动作。
    pub fiammetta_enable: bool,
    pub support_combinations_enable: bool,
    /// Dynamic producer prefix comparator. The public baseline remains V0;
    /// shadow runs opt into V1 explicitly.
    pub dynamic_producer_policy: ScoringPolicyId,
    pub trade_manufacture_weights: TradeManufactureEfficiencyWeights,
    /// Frozen timed-rotation preclaim room.  A shadow production rebuild must
    /// leave this room and its anchored members untouched.
    pub preclaimed_factory_room: Option<crate::layout::RoomId>,
    pub mood_model: Option<std::sync::Arc<crate::mood::MoodModel>>,
    pub cancel: crate::cancel::CancelToken,
}

impl Default for AssignBaseOptions {
    fn default() -> Self {
        Self {
            auto_rotation: false,
            top_k: 20,
            mood: None,
            shift_hours: 24.0,
            control_work_hours: None,
            registry_sustain_hours: None,
            skip_standalone_control: false,
            system_preferences: std::collections::HashMap::new(),
            trade_role_preference: None,
            fiammetta_candidates_out: None,
            fiammetta_enable: true,
            support_combinations_enable: false,
            dynamic_producer_policy: ScoringPolicyId::ControlInjectRawSumV0,
            trade_manufacture_weights: TradeManufactureEfficiencyWeights::default(),
            preclaimed_factory_room: None,
            mood_model: None,
            cancel: crate::cancel::CancelToken::none(),
        }
    }
}

impl AssignBaseOptions {
    pub(crate) fn resolved_mood(&self, model: &crate::mood::MoodModel) -> Result<f64> {
        match self.mood {
            Some(mood) => {
                if !mood.is_finite() {
                    return Err(Error::msg(format!(
                        "AssignBaseOptions.mood must be finite, got {mood}"
                    )));
                }
                Ok(mood)
            }
            None => Ok(model.mood_cap),
        }
    }

    pub(crate) fn effective_mood(&self) -> Result<f64> {
        let model = crate::mood::resolve_mood_model(self.mood_model.as_deref())?;
        self.resolved_mood(model)
    }

    pub(crate) fn with_resolved_mood(&self, model: &crate::mood::MoodModel) -> Result<Self> {
        let mut normalized = self.clone();
        normalized.mood = Some(self.resolved_mood(model)?);
        Ok(normalized)
    }
}

/// 全基建单班进驻编制：producer 落位 → resolve → consumer 搜 + `used` 顺序认领。
pub fn assign_base_greedy(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<BaseAssignment> {
    assign_shift(
        blueprint,
        operbox,
        instances,
        table,
        options,
        AssignShiftMode::Peak,
        &BaseAssignment::default(),
    )
}

/// `assign_shift` 完整输出：编制 + 编排计划（轮换层只读 plan，不重跑 `build_plan`）。
#[derive(Debug, Clone)]
pub struct AssignShiftResult {
    pub assignment: BaseAssignment,
    pub plan: AssignmentPlan,
}

/// 单班进驻；`seed` 非空时保留已钉死房间（中枢/宿舍），仅补贸易/制造/发电。
pub fn assign_shift(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
) -> Result<BaseAssignment> {
    Ok(
        assign_shift_with_plan(blueprint, operbox, instances, table, options, mode, seed)?
            .assignment,
    )
}

/// 解释主路径 `assign_shift` 会如何编译编排规则。
///
/// 不执行设施搜索或效率结算。
pub fn explain_assignment_systems(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
) -> Result<SystemExplainReport> {
    let used_skip = HashSet::new();
    let instances = OperatorInstances::load(&crate::instances::default_instances_path()?)?;
    let table = SkillTable::load(&crate::skill_table::default_skill_table_path()?)?;
    explain_orchestration_rules(
        blueprint, operbox, &instances, &table, mode, seed, &used_skip,
    )
}

/// 从编排计划提取 claimed 干员名并按 tier 标注池条目。
pub(super) fn tag_pool_from_plan<T: crate::pool::HasName + crate::pool::TierTagged>(
    plan: &AssignmentPlan,
    pool: &mut crate::pool::PoolCore<T>,
) {
    for system in &plan.activated {
        let mut names = HashSet::new();
        for slot in &system.slots {
            match slot {
                crate::layout::orchestrate::SlotFill::Fixed { operator, .. }
                | crate::layout::orchestrate::SlotFill::OptionalFixed { operator, .. } => {
                    names.insert(operator.clone());
                }
                crate::layout::orchestrate::SlotFill::PickOne { candidates, .. } => {
                    names.extend(candidates.iter().cloned());
                }
            }
        }
        pool.tag_tier(&names, system.tier);
    }
    for req in &plan.control_candidate_requirements {
        let names: HashSet<String> = req.candidates.iter().cloned().collect();
        pool.tag_tier(&names, crate::layout::tier::OperatorTier::CrossStation);
    }
    for anchor in plan.search_anchors.iter().chain(
        plan.deferred_control_claims
            .iter()
            .flat_map(|c| &c.search_anchors),
    ) {
        let names: HashSet<String> = anchor.candidates.iter().cloned().collect();
        pool.tag_tier(&names, anchor.tier);
    }
    for claim in &plan.deferred_control_claims {
        let names: HashSet<String> = claim.anchors.iter().map(|a| a.operator.clone()).collect();
        pool.tag_tier(&names, claim.tier);
    }
}

pub(super) fn inject_search_anchor_pool_entries(
    plan: &AssignmentPlan,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    trade_pool: &mut crate::pool::TradePool,
    manu_pool: &mut crate::pool::ManuPool,
) {
    for anchor in plan.search_anchors.iter().chain(
        plan.deferred_control_claims
            .iter()
            .flat_map(|claim| &claim.search_anchors),
    ) {
        for name in &anchor.candidates {
            match anchor.facility {
                FacilityKind::TradePost => {
                    inject_trade_anchor(name.as_str(), operbox, instances, table, trade_pool)
                }
                FacilityKind::Factory => {
                    inject_manu_anchor(name.as_str(), operbox, instances, table, manu_pool)
                }
                _ => {}
            }
        }
    }
}

fn inject_trade_anchor(
    name: &str,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    pool: &mut crate::pool::TradePool,
) {
    if !operbox.admits_facility(name, FacilityKind::TradePost) {
        return;
    }
    if pool.entry(name).is_some() {
        return;
    }
    let Some(progress) = operbox.progress_of(name) else {
        return;
    };
    let tier = PromotionTier::from_progress(progress);
    let buff_ids = instances.resolve_trade_buff_ids(name, tier);
    if buff_ids.is_empty() {
        return;
    }
    pool.entries.push(TradePoolEntry {
        name: name.to_string(),
        elite: progress.elite,
        progress,
        buff_ids: buff_ids.clone(),
        tags: instances.tags_for(name, tier),
        compiled_atoms: compile_operator_atoms(&buff_ids, table),
        flat_eff_hint: 0.0,
        is_mechanic: true,
        tier: crate::layout::tier::OperatorTier::CrossStation,
    });
}

fn inject_manu_anchor(
    name: &str,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    pool: &mut crate::pool::ManuPool,
) {
    if !operbox.admits_facility(name, FacilityKind::Factory) {
        return;
    }
    if pool.entry(name).is_some() {
        return;
    }
    let Some(progress) = operbox.progress_of(name) else {
        return;
    };
    let tier = PromotionTier::from_progress(progress);
    let buff_ids = instances.resolve_manufacture_buff_ids(name, tier);
    if buff_ids.is_empty() {
        return;
    }
    pool.entries.push(ManuPoolEntry {
        compiled_atoms: Some(table.compile_manufacture_atoms(&buff_ids)),
        name: name.to_string(),
        elite: progress.elite,
        progress,
        buff_ids,
        tags: instances.tags_for(name, tier),
        flat_eff_hint: 0.0,
        has_l2_delegate: false,
        tier: crate::layout::tier::OperatorTier::CrossStation,
    });
}

/// 同 [`assign_shift`]，额外返回编排 `AssignmentPlan`（peak 班供 αβγ 轮换只读）。
pub fn assign_shift_with_plan(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
) -> Result<AssignShiftResult> {
    let _memo_scope = crate::search::ensure_search_memo_scope();
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    let mood_model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
    let normalized_options = options.with_resolved_mood(mood_model)?;
    let options = &normalized_options;
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        options.shift_hours,
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;
    let mut result = assign_shift_with_preclaimed_plan(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        seed,
        seed,
        &HashSet::new(),
        |_| Ok(()),
    )?;
    complete_standalone_assignment(blueprint, operbox, instances, table, options, &mut result)?;
    Ok(result)
}

pub(crate) fn complete_standalone_assignment(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    result: &mut AssignShiftResult,
) -> Result<()> {
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        options.shift_hours,
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;
    let mut excluded: HashSet<_> = result.plan.excluded_operators.iter().cloned().collect();
    excluded.extend(
        result
            .plan
            .anchors
            .iter()
            .map(|anchor| anchor.operator.clone()),
    );
    excluded.extend(
        result
            .plan
            .rotation_reserves
            .iter()
            .flat_map(|reserve| reserve.operators.iter().cloned()),
    );
    let effective_mood = options.effective_mood()?;
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        &result.assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    excluded.extend(result.assignment.occupied_operator_names());
    let office_operbox = operbox.keeping_only(
        &operbox
            .roster_for_facility(FacilityKind::Office)
            .names()
            .cloned()
            .collect(),
    );
    let office_candidates = if options.auto_rotation {
        crate::office::rank_positive_candidates(
            blueprint,
            &office_operbox,
            &layout,
            effective_mood,
            options.shift_hours,
            &excluded,
        )
    } else {
        crate::office::rank_candidates(
            blueprint,
            &office_operbox,
            &layout,
            effective_mood,
            options.shift_hours,
            &excluded,
        )
    };
    crate::office::fill_vacancies(
        &mut result.assignment,
        blueprint,
        &office_candidates,
        |_, trial, room, candidate| {
            Ok(crate::layout::plan_admits_workplace_candidate(
                blueprint,
                &result.plan,
                trial,
                room,
                candidate,
                instances,
                table,
            ))
        },
    )?;
    let support_operbox = operbox.excluding(&excluded);
    crate::layout::deferred_support::materialize_linear_supports(
        blueprint,
        &mut result.assignment,
        &support_operbox,
        instances,
        table,
        options.support_combinations_enable,
        options.auto_rotation,
        &[],
        Some(&|name, kind| !excluded.contains(name) && operbox.admits_facility(name, kind)),
    );
    excluded.extend(result.assignment.occupied_operator_names());
    let roster = operbox.roster_excluding(&excluded);
    let mut candidates: Vec<_> = roster
        .names()
        .filter_map(|name| {
            roster
                .progress(name)
                .map(|progress| crate::layout::AssignedOperator::from_progress(name, progress))
        })
        .collect();
    candidates.sort_by(|left, right| left.name.cmp(&right.name));
    crate::layout::fill_workplace_vacancies_with_model(
        blueprint,
        &mut result.assignment,
        &candidates,
        instances,
        table,
        Some(&result.plan),
        options.mood_model.as_deref(),
        &options.cancel,
        |trial, room, candidate| {
            if !operbox.admits_facility(&candidate.name, room.kind) {
                return Ok(false);
            }
            Ok(crate::layout::plan_admits_workplace_candidate(
                blueprint,
                &result.plan,
                trial,
                room,
                candidate,
                instances,
                table,
            ))
        },
    )?;
    refresh_standalone_efficiency(blueprint, instances, table, options, &mut result.assignment)?;
    result.plan.resolve_actual_producer_dependencies(
        blueprint,
        &result.assignment,
        instances,
        table,
    )?;
    annotate_assignment(blueprint, &mut result.assignment);
    Ok(())
}

pub(crate) fn refresh_standalone_efficiency(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
) -> Result<()> {
    refresh_standalone_efficiency_inner(blueprint, instances, table, options, assignment, false)
}

pub(crate) fn refresh_final_standalone_efficiency(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
) -> Result<()> {
    refresh_standalone_efficiency_inner(blueprint, instances, table, options, assignment, true)
}

fn refresh_standalone_efficiency_inner(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
    final_cross_station: bool,
) -> Result<()> {
    options.cancel.check()?;
    let effective_mood = options.effective_mood()?;
    let eval_assignment;
    let resolve_assignment = if final_cross_station {
        eval_assignment = assignment.for_final_efficiency_eval();
        &eval_assignment
    } else {
        &*assignment
    };
    let resolved = crate::layout::resolve_base(
        blueprint,
        resolve_assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    let gold_lines = resolved.gold_manu_line_count();
    manufacture_fill::refresh_resolved_manufacture_efficiencies(
        assignment,
        resolved.manu_rooms,
        table,
        options,
    )?;
    trade_fill::refresh_resolved_trade_efficiencies(
        assignment,
        resolved.trade_rooms,
        gold_lines,
        table,
        options,
    )?;
    for room in blueprint.rooms_of(FacilityKind::PowerPlant) {
        assignment.clear_room_efficiency(&room.id);
    }
    for room in resolved.power_rooms {
        options.cancel.check()?;
        if assignment.operators_in(&room.id).is_empty() {
            assignment.clear_room_efficiency(&room.id);
            continue;
        }
        let hours = room.layout.evaluation_hours(options.shift_hours)?;
        let resolved_operator =
            crate::layout::assignment::ResolvedOperatorKey::from_power(&room.operator);
        let eval_layout = std::sync::Arc::new(room.layout.clone());
        let solved = crate::power::solve_power(
            &crate::power::PowerRoomInput {
                operator: room.operator,
                mood: effective_mood,
                shift_hours: hours,
                layout: room.layout,
            },
            table,
        )?;
        let operators = assignment.operators_in(&room.id).to_vec();
        let eval_context = crate::layout::assignment::SnapshotEvalContext {
            table_identity: table.identity(),
            room_id: room.id.clone(),
            assigned_operators: operators.clone(),
            domain: crate::layout::assignment::SnapshotEvalDomain::Power {
                operator: resolved_operator,
            },
            layout: eval_layout,
            effective_hours: hours,
            mood: effective_mood,
            auto_rotation: options.auto_rotation,
        };
        assignment.set_room_with_efficiency(
            room.id,
            operators,
            Some(crate::layout::RoomEfficiencySnapshot {
                power_final_efficiency: solved.final_efficiency,
                eval_context: Some(eval_context),
                ..Default::default()
            }),
        );
    }
    Ok(())
}

/// Share one resolved environment only while membership and operator order stay fixed.
fn refresh_production_efficiency_snapshots(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<()> {
    options.cancel.check()?;
    for room in &blueprint.rooms {
        if matches!(room.kind, FacilityKind::TradePost | FacilityKind::Factory)
            && assignment.operators_in(&room.id).is_empty()
        {
            assignment.clear_room_efficiency(&room.id);
        }
    }
    let effective_mood = options.effective_mood()?;
    let resolved = crate::layout::resolve_base(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    let gold_lines = resolved.gold_manu_line_count();
    manufacture_fill::refresh_resolved_manufacture_efficiencies(
        assignment,
        resolved.manu_rooms,
        table,
        options,
    )?;
    trade_fill::refresh_resolved_trade_efficiencies(
        assignment,
        resolved.trade_rooms,
        gold_lines,
        table,
        options,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assign_shift_with_preclaimed_four_gold_comparison<F>(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    planning_seed: &BaseAssignment,
    execution_seed: &BaseAssignment,
    skip_system_ids: &HashSet<String>,
    augment_plan: F,
) -> Result<AssignShiftResult>
where
    F: Fn(&mut AssignmentPlan) -> Result<()>,
{
    assign_shift_with_preclaimed_plan(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        planning_seed,
        execution_seed,
        skip_system_ids,
        augment_plan,
    )
}

/// 同 [`assign_shift_with_plan`]，额外允许跳过指定体系。
pub fn assign_shift_with_plan_skip(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &HashSet<String>,
) -> Result<AssignShiftResult> {
    assign_shift_with_preclaimed_four_gold_comparison(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        seed,
        seed,
        skip_system_ids,
        |_| Ok(()),
    )
}

/// Build a plan around `planning_seed`, then execute the augmented plan from
/// `execution_seed`. Timed profiles use this to make hard preclaims visible to
/// ordinary system selection without double-placing their final anchors.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assign_shift_with_preclaimed_plan<F>(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    planning_seed: &BaseAssignment,
    execution_seed: &BaseAssignment,
    skip_system_ids: &HashSet<String>,
    mut augment_plan: F,
) -> Result<AssignShiftResult>
where
    F: FnMut(&mut AssignmentPlan) -> Result<()>,
{
    let _memo_scope = crate::search::ensure_search_memo_scope();
    blueprint.validate()?;
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    let mood_model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
    let normalized_options = options.with_resolved_mood(mood_model)?;
    let options = &normalized_options;
    let effective_mood = options.resolved_mood(mood_model)?;
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        options.shift_hours,
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;

    let mut planning_seed = planning_seed.clone();
    let mut execution_seed = execution_seed.clone();
    planning_seed.work_hours = Some(options.shift_hours);
    execution_seed.work_hours = Some(options.shift_hours);
    if options.auto_rotation {
        planning_seed.auto_rotation = true;
        execution_seed.auto_rotation = true;
    }

    let mut plan =
        crate::layout::orchestrate::build_plan_with_runtime_and_disabled_packs_and_model(
            blueprint,
            operbox,
            instances,
            table,
            effective_mood,
            &options.system_preferences,
            &HashSet::new(),
            options.support_combinations_enable,
            options.registry_sustain_hours,
            options.control_work_hours,
            mode,
            &planning_seed,
            skip_system_ids,
            &mut HashSet::new(),
            options.mood_model.as_deref(),
            &options.cancel,
        )?;
    augment_plan(&mut plan)?;
    let (mut assignment, deferred_control_claim) = pipeline::run_shift_pipeline_with_shared(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        &execution_seed,
        &mut plan,
    )?;
    plan.commit_deferred_control_claim(deferred_control_claim);
    annotate_assignment(blueprint, &mut assignment);
    Ok(AssignShiftResult { assignment, plan })
}

/// 编制内所有上岗干员。
pub fn assignment_operator_names(assignment: &BaseAssignment) -> HashSet<String> {
    assignment.operator_names()
}

/// 贸易 / 制造 / 发电岗位干员（跨班互斥池）。
pub fn rotating_workers(assignment: &BaseAssignment, blueprint: &BaseBlueprint) -> HashSet<String> {
    let rotating_kinds = [
        FacilityKind::TradePost,
        FacilityKind::Factory,
        FacilityKind::PowerPlant,
    ];
    let mut names = HashSet::new();
    for room in assignment.iter_rooms() {
        let Some(bp) = blueprint.rooms.iter().find(|r| r.id == room.room_id) else {
            continue;
        };
        if !rotating_kinds.contains(&bp.kind) {
            continue;
        }
        for op in &room.operators {
            names.insert(op.name.clone());
        }
    }
    names
}

/// 宿舍 + 办公室感知 producer（三班钉死，从高峰班拷贝）。
///
/// 中枢在 `schedule_team_rotation` 中按 αβγ 队伍轮休重分配，不在这里钉死。
pub fn pinned_assignment(assignment: &BaseAssignment, blueprint: &BaseBlueprint) -> BaseAssignment {
    pinned_assignment_excluding(assignment, blueprint, &HashSet::new())
}

/// 生成宿舍共享脚手架，并允许调用方从中排除 peak 办公室成员。
///
/// 定时轮换的普通办公室不在 shared 中钉死，而是在每个班次的当前剩余池中重新选择；
/// 真实绑定成员仍由 schedule 根据实际 `shift_bind` 处理。
pub fn pinned_assignment_excluding(
    assignment: &BaseAssignment,
    blueprint: &BaseBlueprint,
    excluded: &HashSet<String>,
) -> BaseAssignment {
    let mut pinned = BaseAssignment::default();
    for room in assignment.iter_rooms() {
        let Some(bp) = blueprint.rooms.iter().find(|r| r.id == room.room_id) else {
            continue;
        };
        if !matches!(bp.kind, FacilityKind::Dormitory | FacilityKind::Office) {
            continue;
        }
        let mut room = room.clone();
        room.operators.retain(|op| !excluded.contains(&op.name));
        if room.operators.is_empty() {
            continue;
        }
        pinned.set_room_assignment(room);
    }
    pinned
}
