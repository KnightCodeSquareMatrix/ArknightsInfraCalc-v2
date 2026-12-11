//! 将 `AssignmentPlan` 落位为 `BaseAssignment`（不含 trade/manu search 贪心）。

use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, RoomProduct};
use crate::layout::occupancy::{OccupancyState, SeatOrigin};
use crate::layout::shift::AssignShiftMode;
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::plan::{AssignmentPlan, SystemAnchor};
use crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS;

/// `execute_plan` 输出：编制结果 + 兼容旧接口的已占用干员集合。
#[derive(Debug, Clone)]
pub struct ExecuteResult {
    pub assignment: BaseAssignment,
    pub used: HashSet<String>,
}

/// 将一组 `SystemAnchor` 写入编制，并按指定 `SeatOrigin` 登记到 `OccupancyState`
/// （用于 `execute_plan` 传 `SeatOrigin::PlanAnchor` 与延迟中枢锚点提交传 `SeatOrigin::DeferredAnchor`）。
pub(crate) fn apply_system_anchors_with_origin(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    anchors: &[SystemAnchor],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    origin: SeatOrigin,
    reject_on_quality: bool,
) -> Result<()> {
    for anchor in anchors {
        if occupancy.is_blocked_for_anchor(&anchor.operator) {
            let message = format!(
                "planned operator {} for {} was occupied before execute",
                anchor.operator, anchor.system_id
            );
            if reject_on_quality {
                return Err(Error::schedule_quality(message));
            }
            assignment.construction_warnings.push(message);
            continue;
        }
        let room_id = anchor.room_id.as_ref().ok_or_else(|| {
            Error::msg(format!(
                "unresolved room for planned operator {} in {}",
                anchor.operator, anchor.system_id
            ))
        })?;
        let room = blueprint
            .room(room_id)
            .ok_or_else(|| Error::msg(format!("planned room {} no longer exists", room_id.0)))?;
        let product_matches = anchor.recipe.is_none_or(|required| {
            matches!(room.product, Some(RoomProduct::Factory { recipe }) if recipe == required)
        }) && anchor.trade_order.is_none_or(|required| {
            matches!(room.product, Some(RoomProduct::Trade { order }) if order == required)
        });
        if room.kind != anchor.facility
            || !product_matches
            || assignment.operators_in(room_id).len() >= room.operator_capacity()
        {
            let message = format!(
                "planned placement {} -> {} is no longer feasible",
                anchor.operator, room_id.0
            );
            if reject_on_quality {
                return Err(Error::schedule_quality(message));
            }
            assignment.construction_warnings.push(message);
            continue;
        }
        let progress = operbox.progress_of(&anchor.operator).ok_or_else(|| {
            Error::msg(format!(
                "planned operator {} disappeared from operbox",
                anchor.operator
            ))
        })?;
        let mut operators = assignment.operators_in(room_id).to_vec();
        operators.push(
            crate::layout::AssignedOperator::from_progress(&anchor.operator, progress)
                .with_work_mood(anchor.work_mood),
        );
        assignment.set_room(room_id.clone(), operators);
        occupancy.mark_seat(anchor.operator.clone(), room_id.clone(), room.kind, origin);
    }
    Ok(())
}

/// 兼容旧 `&mut HashSet<String>` 签名的薄包装（供 Wave 3 切换前的延迟中枢提交调用）。
#[allow(dead_code)]
pub(crate) fn apply_system_anchors(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    anchors: &[SystemAnchor],
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    reject_on_quality: bool,
) -> Result<()> {
    let mut occupancy = OccupancyState::from_legacy_used(blueprint, assignment, used);
    let result = apply_system_anchors_with_origin(
        blueprint,
        operbox,
        anchors,
        assignment,
        &mut occupancy,
        SeatOrigin::DeferredAnchor,
        reject_on_quality,
    );
    occupancy.sync_legacy_used(None, used);
    result
}

/// 内部零投影执行入口：把计划中的规则锚点与排除/预留写入 `assignment` 和 `occupancy`，
/// 跳过面向旧外部调用方的 `project_blocking_names(None)` 集合分配。
pub(crate) fn execute_plan_with_occupancy(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    table: &SkillTable,
    plan: &AssignmentPlan,
    seed: &BaseAssignment,
) -> Result<(BaseAssignment, OccupancyState)> {
    let _ = table;
    let mut assignment = seed.clone();
    let mut occupancy = OccupancyState::from_seed(blueprint, &assignment);

    if plan.mode == AssignShiftMode::Peak {
        apply_system_anchors_with_origin(
            blueprint,
            operbox,
            &plan.anchors,
            &mut assignment,
            &mut occupancy,
            SeatOrigin::PlanAnchor,
            false,
        )?;
    }
    for name in &plan.excluded_operators {
        occupancy.mark_plan_excluded(name.clone());
    }
    if !plan.perception_deferred_eligible {
        for name in PERCEPTION_CONSUMER_OPERATORS {
            if !plan.has_anchor(name) {
                occupancy.mark_plan_excluded(name);
            }
        }
    }
    for name in plan
        .rotation_reserves
        .iter()
        .flat_map(|reserve| reserve.operators.iter())
    {
        occupancy.mark_rotation_reserve(name.clone());
    }

    Ok((assignment, occupancy))
}

/// 把计划中的规则锚点写入编制。
pub fn execute_plan(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    table: &SkillTable,
    plan: &AssignmentPlan,
    seed: &BaseAssignment,
) -> Result<ExecuteResult> {
    let (assignment, occupancy) =
        execute_plan_with_occupancy(blueprint, operbox, table, plan, seed)?;
    let used = occupancy.project_blocking_names(None);
    Ok(ExecuteResult { assignment, used })
}
