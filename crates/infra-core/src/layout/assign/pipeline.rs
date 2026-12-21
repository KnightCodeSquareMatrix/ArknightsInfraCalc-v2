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
use crate::layout::workforce::include_meeting_blacksteel_in_layouts;
use crate::operbox::OperBox;
use crate::pool::{add_owned_jie_market_to_trade_pool, karlan_precision_active};
use crate::skill_table::SkillTable;

use super::manufacture_fill::refresh_resolved_manufacture_efficiencies;
use super::run::{AssignmentRun, StageTimer};
use super::trade_fill::refresh_resolved_trade_efficiencies;
use super::AssignBaseOptions;

use cache::build_shared_shift_pools;
use cache::{PeakControlPrepareCache, SharedShiftPools};
use meeting_fill::assign_meeting_rooms;
use monster_deferred::{activate_deferred_monster_provider, producer_pruning_enabled};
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
    plan: &mut AssignmentPlan,
) -> Result<(BaseAssignment, Option<DeferredControlClaim>)> {
    let mut peak_control_cache = PeakControlPrepareCache::default();
    let observe_control =
        std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1");
    if observe_control {
        observe_pipeline_input(blueprint, operbox, options, mode, seed, plan);
    }
    let enable_producer_pruning = producer_pruning_enabled(true, options.dynamic_producer_policy);
    let mut timer = StageTimer::new("单班");

    // 编排落位（execute_plan_with_occupancy：fixed/anchor core → assignment + occupancy，跳过无用投影）。
    let (assignment, occupancy) =
        execute_plan_with_occupancy(blueprint, operbox, table, plan, seed)?;
    let _perception_projection = crate::layout::deferred_support::enter_perception_projection(
        plan.perception_deferred_eligible,
    );
    let mut run = AssignmentRun::new(
        blueprint, operbox, instances, table, options, assignment, occupancy,
    );
    activate_deferred_monster_provider(&mut run, plan)?;
    timer.mark("plan_execute");

    // 建池（中枢 / 贸易 / 制造 / 发电）+ tier 标注 + anchor 注入（跨变体复用）。
    let pools = build_shared_shift_pools(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        plan,
        &run.state.assignment.control_operators(),
    )?;
    let control_exclusions = super::office_control::peak_control_exclusions(
        blueprint,
        &run.state.assignment,
        plan,
        operbox,
        &run.state.occupancy,
    );
    run.state.occupancy.replace_facility_branch_disabled(
        FacilityKind::ControlCenter,
        control_exclusions.iter().cloned(),
    );
    timer.mark("pool_build");

    let optional_precision = match mode {
        AssignShiftMode::Peak => run_peak_mode_stage(
            &mut run,
            plan,
            &pools,
            &control_exclusions,
            enable_producer_pruning,
            &mut peak_control_cache,
            &mut timer,
            observe_control,
        )?,
    };

    super::trade_joint::try_promote_four_gold_local(
        &mut run,
        plan,
        &pools.trade_pool,
        &pools.control_pool,
        &control_exclusions,
        optional_precision,
    )?;
    timer.mark("four_gold_local");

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
        finish_peak_trade_prefix(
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
        offices = Some(peak_offices);
        *run = best.run;
    }

    apply_winner_shadow_and_nomination(
        run,
        plan,
        pools,
        control_exclusions,
        optional_precision,
        offices.as_deref(),
    )?;
    timer.mark("peak_prefixes");
    Ok(optional_precision)
}

pub(super) fn preserves_deferred_monster_consumption(
    run: &AssignmentRun<'_>,
    candidate: &BaseAssignment,
) -> bool {
    monster_deferred::preserves_deferred_monster_consumption(run, candidate)
}

#[allow(clippy::too_many_arguments)]
fn apply_winner_shadow_and_nomination(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    pools: &SharedShiftPools,
    control_exclusions: &HashSet<String>,
    optional_precision: bool,
    offices: Option<&[crate::layout::AssignedOperator]>,
) -> Result<()> {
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
            && super::office_control::saileach_office_is_legal(
                run.blueprint,
                &candidate_state.assignment,
                plan,
                run.instances,
                run.table,
                candidate_state
                    .nomination
                    .as_ref()
                    .map(|n| (n, &candidate_state.occupancy)),
            )
        {
            run.state = candidate_state;
        }
    }
    if let Some(offices) = offices {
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
    Ok(())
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
    let effective_mood = options.effective_mood()?;
    let mut manufacture_rooms = crate::layout::resolve_base(
        blueprint,
        &run.state.assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?
    .manu_rooms;
    run.state.assignment.sort_room_operators_stably();
    let mut trade_base = crate::layout::resolve_base(
        blueprint,
        &run.state.assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;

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

    include_meeting_blacksteel_in_layouts(
        blueprint,
        &run.state.assignment,
        instances,
        manufacture_rooms
            .iter_mut()
            .map(|room| &mut room.layout)
            .chain(
                trade_base
                    .trade_rooms
                    .iter_mut()
                    .map(|room| &mut room.layout),
            ),
    );
    let gold_lines = trade_base.gold_manu_line_count();
    refresh_resolved_manufacture_efficiencies(
        &mut run.state.assignment,
        manufacture_rooms,
        table,
        options,
    )?;
    refresh_resolved_trade_efficiencies(
        &mut run.state.assignment,
        trade_base.trade_rooms,
        gold_lines,
        table,
        options,
    )?;
    run.state.production_dirty = false;
    timer.mark("final_snapshot_refresh");

    run.state.assignment.sort_room_operators_stably();
    timer.mark("stable_sort");
    Ok(())
}
