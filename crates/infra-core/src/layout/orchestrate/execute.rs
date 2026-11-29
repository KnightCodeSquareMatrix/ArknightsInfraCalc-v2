//! 将 `AssignmentPlan` 落位为 `BaseAssignment`（不含 trade/manu search 贪心）。

use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomProduct};
use crate::layout::shift::AssignShiftMode;
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::plan::{AssignmentPlan, SystemAnchor};

/// `execute_plan` 输出：编制结果 + 已占用干员集合。
#[derive(Debug, Clone)]
pub struct ExecuteResult {
    pub assignment: BaseAssignment,
    pub used: HashSet<String>,
}

/// 将一组 `SystemAnchor` 写入编制（用于 `execute_plan` 与延迟中枢锚点提交）。
pub(crate) fn apply_system_anchors(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    anchors: &[SystemAnchor],
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    auto_rotation: bool,
    reject_on_quality: bool,
) -> Result<()> {
    for anchor in anchors {
        if used.contains(&anchor.operator) {
            if auto_rotation
                && anchor.proactive_support
                && anchor.facility == FacilityKind::Dormitory
                && anchor.room_id.as_ref().is_some_and(|room| {
                    assignment.operators_in(room).iter().any(|operator| {
                        operator.name == anchor.operator && operator.elite == anchor.elite
                    })
                })
            {
                continue;
            }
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
        used.insert(anchor.operator.clone());
    }
    Ok(())
}

/// 把计划中的规则锚点写入编制。
pub fn execute_plan(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    table: &SkillTable,
    plan: &AssignmentPlan,
    seed: &BaseAssignment,
) -> Result<ExecuteResult> {
    let _ = table;
    let mut assignment = seed.clone();
    let mut used = assignment.operator_names();

    if plan.mode == AssignShiftMode::Peak {
        apply_system_anchors(
            blueprint,
            operbox,
            &plan.anchors,
            &mut assignment,
            &mut used,
            plan.auto_rotation,
            false,
        )?;
    }
    used.extend(plan.excluded_operators.iter().cloned());
    used.extend(
        plan.rotation_reserves
            .iter()
            .flat_map(|reserve| reserve.operators.iter().cloned()),
    );

    if plan.auto_rotation {
        assignment.auto_dorm_support_rooms = super::auto_support::claim_support_rooms(
            &assignment,
            &plan.anchors,
            &plan.active_dependencies,
            &seed.auto_dorm_support_rooms,
        )
        .ok_or_else(|| {
            crate::error::Error::msg("auto_explicit_support_ownership: conflicting dorm roles")
        })?;
    }
    Ok(ExecuteResult { assignment, used })
}
