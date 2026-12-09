use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId, RoomProduct};
use crate::layout::orchestrate::AssignmentPlan;
use crate::layout::{OccupancyState, SeatOrigin};
use crate::pool::TradePool;
use crate::scoring::evaluate_trade_manufacture_weighted_efficiency_millis;
use crate::search::{ManuSearchHit, TradeSearchHit};

use super::super::commit::{
    commit_manu_room_with_occupancy, commit_trade_room_with_occupancy, manu_hit_names,
    trade_hit_names,
};
use super::super::manufacture_fill::{
    assign_manufacture_lines_skipping_with_occupancy, manu_options,
    manufacture_candidate_pool_for_demand, pick_capacity_manu_hit,
    pick_capacity_manu_hit_with_forbid, pick_manu_hit, prune_auto_zero_marginal_manu_hit,
};
use super::super::run::{AssignmentRun, CandidateState};
use super::super::trade_fill::{
    assign_trade_remainder_with_occupancy_skipping, pick_trade_meta_then_plain_readonly,
    prune_auto_zero_marginal_trade_hit, take_next_trade_room_with_occupancy, trade_order_from_room,
};

/// 唯一需要贸易/制造跨设施归属比较的干员（能力影子候选适用域，用户裁决 2026-09-01）。
const SHADOW_TRADE_MANUFACTURE_OPERATOR: &str = "夜烟";

/// 夜烟 trade/manufacture 归属比较（能力影子候选适用域仅夜烟，用户裁决 2026-09-01）。
///
/// 只比较首个空贸易站与首个空制造站的实际 pick：仅当两侧都选中夜烟时，才构造
/// “夜烟进贸易”与“夜烟进制造”两条分支并结算完整分支；否则走普通贸易+制造填充。
/// Peak 的每个中枢候选在循环内已填满生产房，本函数从 clone 上清空生产房再探测，
/// 因此只对最终 winner 执行一次，候选循环内不产生重复重算。
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_shadow_trade_manufacture_pair(
    run: &AssignmentRun<'_>,
    plan: &AssignmentPlan,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
) -> Result<Option<CandidateState>> {
    let frozen_factory_room = run
        .options
        .preclaimed_factory_room
        .as_ref()
        .map(|room_id| {
            let room = run.blueprint.room(room_id).ok_or_else(|| {
                Error::msg(format!(
                    "preclaimed factory room {} disappeared before the shadow trade/manufacture comparison",
                    room_id.0
                ))
            })?;
            if room.kind != FacilityKind::Factory {
                return Err(Error::msg(format!(
                    "preclaimed room {} is not a factory",
                    room_id.0
                )));
            }
            Ok(room_id)
        })
        .transpose()?;
    let mut base_run = run.clone();
    clear_production_rooms(&mut base_run, plan, frozen_factory_room);

    let Some((trade_room, manu_room, trade_hit, manu_hit)) = probe_shadow_pair(
        run,
        &base_run,
        trade_pool,
        manu_pool,
        gold_lines,
        forbid_same_room,
    )?
    else {
        return Ok(None);
    };

    let trade_first = shadow_trade_first_branch(
        &base_run,
        plan,
        trade_pool,
        manu_pool,
        gold_lines,
        forbid_same_room,
        &trade_room,
        &trade_hit,
    );
    let manu_first = shadow_manufacture_first_branch(
        &base_run,
        plan,
        trade_pool,
        manu_pool,
        gold_lines,
        forbid_same_room,
        &manu_room,
        &manu_hit,
    );

    let winner = match (trade_first, manu_first) {
        (Ok(trade), Ok(manu)) => {
            if trade.score_millis >= manu.score_millis {
                trade
            } else {
                manu
            }
        }
        (Err(Error::Cancelled), _) | (_, Err(Error::Cancelled)) => return Err(Error::Cancelled),
        (Ok(trade), Err(Error::NoCandidate(_))) => trade,
        (Err(Error::NoCandidate(_)), Ok(manu)) => manu,
        (Ok(_), Err(error)) | (Err(error), Ok(_)) => return Err(error),
        (Err(Error::NoCandidate(_)), Err(Error::NoCandidate(_))) => return Ok(None),
        (Err(Error::NoCandidate(_)), Err(error)) => return Err(error),
        (Err(error), Err(_)) => return Err(error),
    };
    Ok(Some(winner.state))
}

/// 首个空贸易站与首个空制造站的实际 pick 是否都选中夜烟（探测不提交占用）。
#[allow(clippy::too_many_arguments)]
fn probe_shadow_pair(
    pre_clear_run: &AssignmentRun<'_>,
    run: &AssignmentRun<'_>,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
) -> Result<
    Option<(
        crate::layout::blueprint::RoomBlueprint,
        crate::layout::blueprint::RoomBlueprint,
        TradeSearchHit,
        ManuSearchHit,
    )>,
> {
    if run.state.occupancy.is_blocked(
        SHADOW_TRADE_MANUFACTURE_OPERATOR,
        Some(FacilityKind::TradePost),
        false,
    ) || run.state.occupancy.is_blocked(
        SHADOW_TRADE_MANUFACTURE_OPERATOR,
        Some(FacilityKind::Factory),
        false,
    ) || trade_pool
        .entry(SHADOW_TRADE_MANUFACTURE_OPERATOR)
        .is_none()
        || manu_pool.entry(SHADOW_TRADE_MANUFACTURE_OPERATOR).is_none()
    {
        return Ok(None);
    }
    let Some((trade_room, manu_room)) = first_shadow_rooms(
        run.blueprint,
        &run.state.assignment,
        trade_pool,
        &run.state.occupancy,
    ) else {
        return Ok(None);
    };
    let layout = if run.options.auto_rotation {
        run.resolve_snapshot(true)?
    } else {
        pre_clear_run.resolve_snapshot(true)?
    };
    let trade_excluded = run
        .state
        .occupancy
        .query_for_room(Some(FacilityKind::TradePost))
        .to_excluded_set();
    let trade_order = trade_order_from_room(trade_room)?;
    let trade_hit = match pick_trade_meta_then_plain_readonly(
        trade_pool,
        run.table,
        &layout,
        gold_lines,
        run.options,
        trade_order,
        trade_room.level,
        &trade_excluded,
        &[],
        false,
    ) {
        Ok(hit) => hit,
        Err(Error::NoCandidate(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let trade_hit = if run.options.auto_rotation {
        let empty_required = HashSet::new();
        let Some(pruned) = prune_auto_zero_marginal_trade_hit(
            trade_hit,
            &empty_required,
            trade_room.level,
            trade_order,
            gold_lines,
            &layout,
            trade_pool,
            run.table,
            run.options,
        )?
        else {
            return Ok(None);
        };
        pruned
    } else {
        trade_hit
    };
    let trade_takes_night_smoke = trade_hit_names(&trade_hit)
        .iter()
        .any(|name| name == SHADOW_TRADE_MANUFACTURE_OPERATOR);
    if !trade_takes_night_smoke {
        return Ok(None);
    }
    let manu_recipe = room_recipe(manu_room)?;
    let manu_excluded = run
        .state
        .occupancy
        .query_for_room(Some(FacilityKind::Factory))
        .to_excluded_set();
    let manu_hit = match pick_shadow_manufacture(
        run,
        manu_pool,
        &layout,
        manu_recipe,
        manu_room.level,
        &manu_excluded,
        forbid_same_room,
    ) {
        Ok(hit) => hit,
        Err(Error::NoCandidate(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let manu_hit = if run.options.auto_rotation {
        let empty_required = HashSet::new();
        let Some(pruned) = prune_auto_zero_marginal_manu_hit(
            manu_hit,
            &empty_required,
            manu_room.level,
            manu_recipe,
            &layout,
            manu_pool,
            run.table,
            run.options,
        )?
        else {
            return Ok(None);
        };
        pruned
    } else {
        manu_hit
    };
    let manu_takes_night_smoke = manu_hit_names(&manu_hit)
        .iter()
        .any(|name| name == SHADOW_TRADE_MANUFACTURE_OPERATOR);
    if !manu_takes_night_smoke {
        return Ok(None);
    }
    Ok(Some((
        trade_room.clone(),
        manu_room.clone(),
        trade_hit,
        manu_hit,
    )))
}

/// 从工作副本上清空全部非锚点贸易/制造房占用，并定点撤销对应真实席位。
/// Peak winner 已由候选循环填满生产房，先清空非锚点成员才能回到“首个空房对”边界，
/// 同时保留 `preclaimed_factory_room`、`plan.anchors`（含菲亚续班等固定落位）与调用方的 seed。
fn clear_production_rooms(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    frozen_factory_room: Option<&RoomId>,
) {
    let blueprint = run.blueprint;
    let is_plan_anchor = |room_id: &RoomId, kind: FacilityKind, name: &str| {
        plan.anchors.iter().any(|anchor| {
            anchor.operator == name
                && anchor.facility == kind
                && anchor.room_id.as_ref().is_none_or(|id| id == room_id)
        })
    };
    let is_removable = |room_id: &RoomId, operator: &crate::layout::AssignedOperator| {
        if frozen_factory_room.is_some_and(|frozen| room_id == frozen) {
            return false;
        }
        let Some(spec) = blueprint.room(room_id) else {
            return false;
        };
        if !matches!(spec.kind, FacilityKind::TradePost | FacilityKind::Factory) {
            return false;
        }
        !is_plan_anchor(room_id, spec.kind, &operator.name)
            && !run
                .state
                .occupancy
                .seat_of(&operator.name)
                .is_some_and(|seat| seat.origin == SeatOrigin::Seed)
    };
    let removed = run.state.assignment.remove_operators_where(is_removable);
    run.state.occupancy.revoke_seats_where(|name, seat| {
        matches!(
            seat.facility,
            FacilityKind::TradePost | FacilityKind::Factory
        ) && !matches!(seat.origin, SeatOrigin::PlanAnchor | SeatOrigin::Seed)
            && frozen_factory_room.is_none_or(|frozen| &seat.room_id != frozen)
            && !is_plan_anchor(&seat.room_id, seat.facility, name)
    });
    if removed > 0 {
        run.mark_production_dirty();
    }
}

/// 分支 A：夜烟进贸易（commit 首个空贸易站 pick），制造侧排除夜烟后正常填充。
#[allow(clippy::too_many_arguments)]
fn shadow_trade_first_branch(
    base_run: &AssignmentRun<'_>,
    plan: &AssignmentPlan,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
    trade_room: &crate::layout::blueprint::RoomBlueprint,
    trade_hit: &TradeSearchHit,
) -> Result<ShadowBranch> {
    let mut branch_run = base_run.clone();
    commit_trade_room_with_occupancy(
        &mut branch_run.state.assignment,
        &trade_room.id,
        trade_hit,
        trade_pool,
        &mut branch_run.state.occupancy,
    )?;
    branch_run.mark_production_dirty();
    let skip_trade_room = base_run.options.auto_rotation.then_some(&trade_room.id);
    fill_trade_remainder(
        &mut branch_run,
        plan,
        trade_pool,
        gold_lines,
        skip_trade_room,
    )?;
    fill_manufacture_remainder(&mut branch_run, manu_pool, forbid_same_room, None)?;
    branch_run.mark_production_dirty();
    settle_shadow_branch(branch_run)
}

/// 分支 B：夜烟进制造（commit 首个空制造站 pick），贸易侧排除夜烟后正常填充。
#[allow(clippy::too_many_arguments)]
fn shadow_manufacture_first_branch(
    base_run: &AssignmentRun<'_>,
    plan: &AssignmentPlan,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
    manu_room: &crate::layout::blueprint::RoomBlueprint,
    manu_hit: &ManuSearchHit,
) -> Result<ShadowBranch> {
    let mut branch_run = base_run.clone();
    commit_manu_room_with_occupancy(
        &mut branch_run.state.assignment,
        &manu_room.id,
        manu_hit,
        manu_pool,
        &mut branch_run.state.occupancy,
    )?;
    branch_run.mark_production_dirty();
    fill_trade_remainder(&mut branch_run, plan, trade_pool, gold_lines, None)?;
    let skip_manu_room = base_run.options.auto_rotation.then_some(&manu_room.id);
    fill_manufacture_remainder(&mut branch_run, manu_pool, forbid_same_room, skip_manu_room)?;
    branch_run.mark_production_dirty();
    settle_shadow_branch(branch_run)
}

fn fill_trade_remainder(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    trade_pool: &TradePool,
    gold_lines: u32,
    skip_room: Option<&RoomId>,
) -> Result<()> {
    assign_trade_remainder_with_occupancy_skipping(
        run.blueprint,
        trade_pool,
        run.table,
        run.instances,
        gold_lines,
        run.options,
        &plan.anchors,
        run.operbox,
        skip_room,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )
}

fn fill_manufacture_remainder(
    run: &mut AssignmentRun<'_>,
    manu_pool: &crate::pool::ManuPool,
    forbid_same_room: &[(String, String)],
    skip_room: Option<&RoomId>,
) -> Result<()> {
    assign_manufacture_lines_skipping_with_occupancy(
        run.blueprint,
        run.operbox,
        run.instances,
        manu_pool,
        run.table,
        run.options,
        forbid_same_room,
        skip_room,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )
}

struct ShadowBranch {
    state: CandidateState,
    score_millis: i128,
}

fn first_shadow_rooms<'a>(
    blueprint: &'a BaseBlueprint,
    assignment: &BaseAssignment,
    trade_pool: &TradePool,
    occupancy: &OccupancyState,
) -> Option<(
    &'a crate::layout::blueprint::RoomBlueprint,
    &'a crate::layout::blueprint::RoomBlueprint,
)> {
    let mut trade_rooms: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|room| {
            room.kind == FacilityKind::TradePost
                && room.operator_capacity() > 0
                && assignment.operators_in(&room.id).is_empty()
        })
        .collect();
    let trade =
        take_next_trade_room_with_occupancy(&mut trade_rooms, trade_pool, assignment, occupancy)?;
    let manufacture = blueprint
        .rooms
        .iter()
        .filter(|room| {
            room.kind == FacilityKind::Factory
                && room.operator_capacity() > 0
                && assignment.operators_in(&room.id).is_empty()
                && matches!(
                    room.product,
                    Some(RoomProduct::Factory { recipe })
                        if recipe != crate::types::RecipeKind::All
                )
        })
        .min_by_key(|room| match room.product {
            Some(RoomProduct::Factory { recipe }) => match recipe {
                crate::types::RecipeKind::Gold => (0, room.id.0.as_str()),
                crate::types::RecipeKind::BattleRecord => (1, room.id.0.as_str()),
                crate::types::RecipeKind::Originium => (2, room.id.0.as_str()),
                crate::types::RecipeKind::All => (3, room.id.0.as_str()),
            },
            _ => (3, room.id.0.as_str()),
        })?;
    Some((trade, manufacture))
}

fn room_recipe(room: &crate::layout::blueprint::RoomBlueprint) -> Result<crate::types::RecipeKind> {
    match room.product.as_ref() {
        Some(RoomProduct::Factory { recipe }) if *recipe != crate::types::RecipeKind::All => {
            Ok(*recipe)
        }
        _ => Err(Error::msg(format!(
            "shadow target factory {} requires a concrete recipe",
            room.id.0
        ))),
    }
}

fn pick_shadow_manufacture(
    run: &AssignmentRun<'_>,
    pool: &crate::pool::ManuPool,
    layout: &crate::layout::LayoutContext,
    recipe: crate::types::RecipeKind,
    room_level: u8,
    used: &HashSet<String>,
    forbid_same_room: &[(String, String)],
) -> Result<ManuSearchHit> {
    let mut options = manu_options(layout, run.options, recipe, room_level)?;
    options.forbid_same_room = forbid_same_room.to_vec();
    let top_k = options.top_k;
    let candidate_pool = if run.options.auto_rotation {
        crate::pool::filter_manufacture_pool(pool, used)
    } else {
        manufacture_candidate_pool_for_demand(pool, used)
    };
    match pick_manu_hit(&candidate_pool, run.table, options.clone(), used, top_k) {
        Ok(hit) => Ok(hit),
        Err(Error::NoCandidate(_)) => match pick_manu_hit(pool, run.table, options, used, top_k) {
            Ok(hit) => Ok(hit),
            Err(Error::NoCandidate(_)) if forbid_same_room.is_empty() => pick_capacity_manu_hit(
                pool,
                run.table,
                layout,
                run.options,
                recipe,
                used,
                room_level,
            ),
            Err(Error::NoCandidate(_)) => pick_capacity_manu_hit_with_forbid(
                pool,
                run.table,
                layout,
                run.options,
                recipe,
                used,
                room_level,
                forbid_same_room,
            ),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    }
}

fn settle_shadow_branch(mut branch_run: AssignmentRun<'_>) -> Result<ShadowBranch> {
    branch_run.mark_production_dirty();
    branch_run.ensure_production_snapshots_fresh()?;
    let (trade_millis, manufacture_millis) =
        trade_manufacture_efficiency_millis_totals(&branch_run.state.assignment);
    let score_millis = evaluate_trade_manufacture_weighted_efficiency_millis(
        trade_millis,
        manufacture_millis,
        branch_run.options.trade_manufacture_weights,
    )?;
    Ok(ShadowBranch {
        state: branch_run.state,
        score_millis,
    })
}

pub(super) fn trade_manufacture_efficiency_millis_totals(
    assignment: &BaseAssignment,
) -> (i128, i128) {
    assignment
        .iter_rooms()
        .fold((0i128, 0i128), |(trade_total, manufacture_total), room| {
            let Some(snapshot) = &room.efficiency else {
                return (trade_total, manufacture_total);
            };
            (
                trade_total + i128::from(snapshot.trade_total_efficiency.millis()),
                manufacture_total + i128::from(snapshot.manufacture_final_efficiency.millis()),
            )
        })
}
