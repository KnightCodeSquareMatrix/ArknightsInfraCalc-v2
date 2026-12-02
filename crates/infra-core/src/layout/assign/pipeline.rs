//! 单班填房流水线主体（ADR 0001 决策 A）。
//!
//! 阶段顺序与 resolve 时机的唯一事实源。facade（`assign.rs`）只负责构建
//! `skip_system_ids` 与 `build_plan`，随后委托给本模块。
//! Peak 普通模式会从同一 execute seed 比较普通中枢与可选动态 producer 的完整生产前缀；
//! 自动模式不搜索 producer 组合，只用一次公共生产填充。每个贸易站在前站提交后重新
//! resolve，制造只消费选中的前缀。

mod cache;
mod meeting_fill;
mod monster_deferred;
mod peak_control;
mod peak_prefix;
mod shadow_branch;

use std::collections::HashSet;

use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind};
use crate::layout::orchestrate::{
    execute_plan_with_occupancy, AssignmentPlan, DeferredControlClaim,
};
use crate::layout::shift::AssignShiftMode;
use crate::operbox::OperBox;
use crate::pool::{add_owned_jie_market_to_trade_pool, karlan_precision_active};
use crate::skill_table::SkillTable;

use super::manufacture_fill::refresh_manufacture_efficiency_snapshots;
use super::run::{AssignmentRun, StageTimer};
use super::trade_fill::refresh_trade_efficiency_snapshots;
use super::AssignBaseOptions;

use cache::build_shared_shift_pools;
pub(super) use cache::{PeakControlPrepareCache, SharedShiftPools};
use meeting_fill::assign_meeting_rooms;
use monster_deferred::{
    activate_deferred_monster_provider, preserves_deferred_monster_consumption,
    producer_pruning_enabled,
};
use peak_control::{fill_peak_control, prepare_peak_control_groups};
pub(super) use peak_prefix::forbid_same_room_pairs;
use peak_prefix::{
    fill_peak_manufacture, finish_peak_trade_prefix, reconcile_peak_nomination,
    select_peak_prefix_winner,
};
use shadow_branch::apply_shadow_trade_manufacture_pair;

/// 执行单班填房流水线，返回最终编制。
///
/// `plan` 已由调用方通过 `build_plan` 构造。
#[allow(clippy::too_many_arguments)]
pub(super) fn run_shift_pipeline_with_shared(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    plan: &AssignmentPlan,
    shared_pools: &mut Option<SharedShiftPools>,
    peak_control_cache: &mut PeakControlPrepareCache,
) -> Result<(BaseAssignment, Option<DeferredControlClaim>, bool)> {
    run_shift_pipeline_with_producer_pruning(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        seed,
        plan,
        true,
        shared_pools,
        peak_control_cache,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_shift_pipeline_with_producer_pruning(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    plan: &AssignmentPlan,
    enable_producer_pruning: bool,
    shared_pools: &mut Option<SharedShiftPools>,
    peak_control_cache: &mut PeakControlPrepareCache,
) -> Result<(BaseAssignment, Option<DeferredControlClaim>, bool)> {
    let observe_control =
        std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1");
    if observe_control {
        observe_pipeline_input(blueprint, operbox, options, mode, seed, plan);
    }
    let enable_producer_pruning =
        producer_pruning_enabled(enable_producer_pruning, options.dynamic_producer_policy);
    let mut timer = StageTimer::new("单班");

    // 编排落位（execute_plan_with_occupancy：fixed/anchor core → assignment + occupancy，跳过无用投影）。
    let (assignment, occupancy) =
        execute_plan_with_occupancy(blueprint, operbox, table, plan, seed)?;
    let mut run = AssignmentRun::new(
        blueprint, operbox, instances, table, options, assignment, occupancy,
    );
    activate_deferred_monster_provider(&mut run, plan)?;
    timer.mark("plan_execute");

    // 建池（中枢 / 贸易 / 制造 / 发电）+ tier 标注 + anchor 注入（跨变体复用）。
    let pools = match shared_pools.as_ref() {
        Some(pools) => pools,
        None => {
            let built = build_shared_shift_pools(
                blueprint,
                operbox,
                instances,
                table,
                options,
                mode,
                plan,
                &run.state.assignment.control_operators(),
            )?;
            shared_pools.insert(built)
        }
    };
    let control_exclusions =
        super::office_control::control_exclusions(blueprint, &run.state.assignment, plan);
    run.state.occupancy.replace_facility_branch_disabled(
        FacilityKind::ControlCenter,
        control_exclusions.iter().cloned(),
    );
    timer.mark("pool_build");

    let symmetric_prunable = match mode {
        AssignShiftMode::Peak => run_peak_mode_stage(
            &mut run,
            plan,
            pools,
            &control_exclusions,
            enable_producer_pruning,
            peak_control_cache,
            &mut timer,
            observe_control,
        )?,
    };

    finalize_pipeline_rooms(
        blueprint, operbox, instances, table, options, &mut run, &mut timer,
    )?;

    timer.report();
    if observe_control {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr().lock(),
            "[INFRA-CONTROL-OBSERVE] pipeline_result control={:?}",
            run.state
                .assignment
                .control_operators()
                .iter()
                .map(|op| op.name.as_str())
                .collect::<Vec<_>>()
        );
    }
    Ok((
        run.state.assignment,
        run.state.resolved_deferred_control_claim,
        symmetric_prunable,
    ))
}

fn observe_pipeline_input(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    plan: &AssignmentPlan,
) {
    use std::io::Write as _;
    macro_rules! observe {
        ($($arg:tt)*) => {
            let _ = writeln!(
                std::io::stderr().lock(),
                "[INFRA-CONTROL-OBSERVE] {}",
                format_args!($($arg)*)
            );
        };
    }
    let mut roster: Vec<_> = operbox.roster().names().cloned().collect();
    roster.sort();
    let mut pins: Vec<_> = seed
        .control_operators()
        .into_iter()
        .map(|op| op.name)
        .collect();
    pins.sort();
    observe!(
        "pipeline mode={mode:?} shift_hours={} control_work_hours={:?} control_room_capacity={:?} operbox_size={} operbox_identity={:?} seed_control_pins={pins:?}",
        options.shift_hours,
        options.control_work_hours,
        blueprint
            .rooms
            .iter()
            .find(|room| room.kind == FacilityKind::ControlCenter)
            .map(|room| room.operator_capacity()),
        roster.len(),
        roster
    );
    for claim in &plan.deferred_control_claims {
        observe!(
            "plan_deferred_claim id={} bind_all={} on_shifts={} off_shifts={} control_anchors={:?}",
            claim.system_id,
            claim.bind_all,
            claim.on_shifts,
            claim.off_shifts,
            claim
                .anchors
                .iter()
                .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
                .map(|anchor| anchor.operator.as_str())
                .collect::<Vec<_>>()
        );
    }
    observe!(
        "plan_control_requirements={:?} control_exclusions={:?} control_pins={:?}",
        plan.control_candidate_requirements,
        plan.control_exclusions,
        seed.control_operators()
            .iter()
            .map(|op| op.name.as_str())
            .collect::<Vec<_>>()
    );
}

#[allow(clippy::too_many_arguments)]
fn run_peak_mode_stage<'a>(
    run: &mut AssignmentRun<'a>,
    plan: &AssignmentPlan,
    pools: &SharedShiftPools,
    control_exclusions: &HashSet<String>,
    enable_producer_pruning: bool,
    peak_control_cache: &mut PeakControlPrepareCache,
    timer: &mut StageTimer,
    observe_control: bool,
) -> Result<bool> {
    let optional_precision;
    let offices;
    let winner_used_trade_joint;
    if run.options.auto_rotation {
        optional_precision = false;
        offices = None;
        // Plan controls are already in the assignment; only fill missing slots before
        // entering the single production fill shared with the ordinary prefix path.
        if run.state.assignment.control_operators().len() < 5 {
            let producer_layout = run.resolve_snapshot(false)?;
            // Ordinary fill already keeps vacancies and diagnostics on no hit.
            // Only dynamic presence masks can reject a trial.
            fill_peak_control(
                run,
                plan,
                &pools.control_pool,
                &producer_layout,
                control_exclusions,
                None,
                None,
                0,
            )?;
        }
        timer.mark("peak_prepare_control");
        winner_used_trade_joint = finish_peak_trade_prefix(
            run,
            plan,
            &pools.control_pool,
            control_exclusions,
            &pools.trade_pool,
            &pools.power_pool,
            pools.gold_lines,
        )?;
        fill_peak_manufacture(run, &pools.manu_pool, &pools.forbid_same_room)?;
    } else {
        let (groups, peak_offices) = prepare_peak_control_groups(
            run,
            plan,
            pools,
            control_exclusions,
            peak_control_cache,
            observe_control,
        )?;
        timer.mark("peak_prepare_control");
        let seed_run = run.clone();
        let best = select_peak_prefix_winner(
            seed_run,
            plan,
            pools,
            control_exclusions,
            enable_producer_pruning,
            groups,
            &peak_offices,
            observe_control,
        )?;
        optional_precision = best.optional_precision;
        winner_used_trade_joint = best.used_trade_joint;
        offices = Some(peak_offices);
        *run = best.run;
    }

    let symmetric_prunable = apply_winner_shadow_and_nomination(
        run,
        plan,
        pools,
        control_exclusions,
        optional_precision,
        winner_used_trade_joint,
        offices.as_deref(),
    )?;
    timer.mark("peak_prefixes");
    Ok(symmetric_prunable)
}

#[allow(clippy::too_many_arguments)]
fn apply_winner_shadow_and_nomination(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    pools: &SharedShiftPools,
    control_exclusions: &HashSet<String>,
    optional_precision: bool,
    winner_used_trade_joint: bool,
    offices: Option<&[crate::layout::AssignedOperator]>,
) -> Result<bool> {
    // 只对最终 winner 做一次夜烟 trade/manufacture 归属比较；候选循环内不再
    // 为每个中枢候选重算整套生产填充。候选循环使用含喀兰杰市场的 trade_pool，
    // 这里的比较必须使用同一池，否则重填结果会与 winner 原结果漂移。
    let mut winner_trade_pool = pools.trade_pool.clone();
    let winner_layout = run.resolve_snapshot(true)?;
    if karlan_precision_active(&winner_layout.global_inject) {
        add_owned_jie_market_to_trade_pool(
            &mut winner_trade_pool,
            run.operbox,
            run.instances,
            run.table,
        );
    }
    let mut shadow_applied = false;
    if let Some(candidate_state) = apply_shadow_trade_manufacture_pair(
        run,
        plan,
        &winner_trade_pool,
        &pools.manu_pool,
        pools.gold_lines,
        &pools.forbid_same_room,
    )? {
        let preserves_plan_anchors = plan.anchors.iter().all(|anchor| {
            anchor.room_id.as_ref().is_none_or(|room_id| {
                candidate_state
                    .assignment
                    .operators_in(room_id)
                    .iter()
                    .any(|operator| operator.name == anchor.operator)
            })
        });
        if preserves_plan_anchors
            && (!optional_precision
                || !crate::response_dependency::karlan_precision_consumer_rooms(
                    run.blueprint,
                    &candidate_state.assignment,
                    run.instances,
                )
                .is_empty())
            && preserves_deferred_monster_consumption(run, &candidate_state.assignment)
        {
            run.state = candidate_state;
            shadow_applied = true;
        }
    }
    let symmetric_prunable =
        !run.options.auto_rotation && winner_used_trade_joint && !shadow_applied;
    if run.state.nomination.is_some() {
        let offices = offices.unwrap_or(&[]);
        reconcile_peak_nomination(
            run,
            plan,
            &pools.control_pool,
            control_exclusions,
            offices,
            false,
        )?;
        if let Some(nomination) = run.state.nomination.take() {
            let placed_operator = nomination.operator.is_some();
            nomination.place_with_occupancy(
                run.blueprint,
                &mut run.state.assignment,
                &mut run.state.occupancy,
            );
            if placed_operator {
                run.mark_production_dirty();
            }
        }
    }
    Ok(symmetric_prunable)
}

fn finalize_pipeline_rooms(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    run: &mut AssignmentRun<'_>,
    timer: &mut StageTimer,
) -> Result<()> {
    refresh_manufacture_efficiency_snapshots(
        blueprint,
        &mut run.state.assignment,
        instances,
        table,
        options,
        Some(run.durin_plan),
    )?;
    run.state.assignment.sort_room_operators_stably();
    refresh_trade_efficiency_snapshots(
        blueprint,
        &mut run.state.assignment,
        instances,
        table,
        options,
        Some(run.durin_plan),
    )?;
    run.state.production_dirty = false;
    timer.mark("final_snapshot_refresh");

    assign_meeting_rooms(
        blueprint,
        operbox,
        instances,
        table,
        options,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )?;
    timer.mark("meeting_fill");

    run.state.assignment.sort_room_operators_stably();
    timer.mark("stable_sort");
    Ok(())
}
