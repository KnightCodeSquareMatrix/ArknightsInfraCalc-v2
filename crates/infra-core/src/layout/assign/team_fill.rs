use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId, RoomProduct};
use crate::layout::context::LayoutContext;
use crate::layout::orchestrate::AssignmentPlan;
use crate::layout::{OccupancyState, SeatOrigin};
use crate::pool::{ManuPool, PowerPool, TradePool};
use crate::skill_table::SkillTable;

use super::commit::{commit_manu_room_with_occupancy, commit_trade_room_with_occupancy};
use super::manufacture_fill::{
    assign_manu_room_with_anchors_with_occupancy, forbidden_teammates, manu_options,
    manufacture_candidate_pool_for_demand, pick_capacity_manu_hit, pick_manu_hit,
};
use super::pipeline::forbid_same_room_pairs;
use super::power_fill::assign_power_rooms_with_instances as assign_power_rooms;
use super::trade_fill::{
    pick_trade_meta_then_plain_readonly, take_next_trade_room_with_occupancy, trade_order_from_room,
};
use super::AssignBaseOptions;

/// 为一支队伍填满指定的贸易/制造房间（站绑定），共享 `used` 实现跨队互斥。
/// 贸易站取当前可用最优三人组（shortcut 自然高分），制造站同理；发电/中枢/宿舍不在此处理。
#[allow(clippy::too_many_arguments)]
pub fn assign_team_producer_rooms(
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    trade_pool: &TradePool,
    manu_pool: &ManuPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    trade_rooms: &[RoomId],
    manu_rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    if trade_rooms.is_empty() && manu_rooms.is_empty() {
        return Ok(());
    }
    let mut occupancy = OccupancyState::from_legacy_used(blueprint, assignment, used);
    let result = assign_team_producer_rooms_with_occupancy(
        blueprint,
        instances,
        coexist_assignment,
        durin_dorm_planning,
        trade_pool,
        manu_pool,
        table,
        layout,
        options,
        trade_rooms,
        manu_rooms,
        assignment,
        &mut occupancy,
    );
    occupancy.sync_legacy_used(None, used);
    result
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_team_producer_rooms_with_occupancy(
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    trade_pool: &TradePool,
    manu_pool: &ManuPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    trade_rooms: &[RoomId],
    manu_rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    if trade_rooms.is_empty() && manu_rooms.is_empty() {
        return Ok(());
    }
    let result = (|| -> Result<()> {
        assign_team_trade_meta_rooms(
            blueprint,
            instances,
            coexist_assignment,
            durin_dorm_planning,
            trade_pool,
            table,
            options,
            trade_rooms,
            assignment,
            occupancy,
            None,
        )?;
        assign_team_manu_rooms(
            blueprint,
            instances,
            coexist_assignment,
            durin_dorm_planning,
            manu_pool,
            table,
            layout,
            options,
            manu_rooms,
            &HashMap::new(),
            &[],
            assignment,
            occupancy,
        )?;
        Ok(())
    })();
    assignment.clear_production_room_efficiencies(blueprint);
    result
}

/// γ 替补半区：贸易沿用 meta 核心优先级，制造/发电仍站绑定搜索。
///
/// `plan` 是当前排班尝试已编译的统一 Plan（peak 班同一份）。γ 不重新选型，
/// 也不重新执行 anchor；只消费其中的 `ForbidSameStation` / `ForbidSameRoom`
/// 约束，与主流水线共用同一提取函数。
#[allow(clippy::too_many_arguments)]
pub fn assign_team_gamma_half(
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    trade_pool: &TradePool,
    manu_pool: &ManuPool,
    power_pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    trade_rooms: &[RoomId],
    manu_rooms: &[RoomId],
    power_rooms: &[RoomId],
    required_manu_by_room: &HashMap<RoomId, Vec<String>>,
    plan: &AssignmentPlan,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    if trade_rooms.is_empty() && manu_rooms.is_empty() && power_rooms.is_empty() {
        return Ok(());
    }
    let mut occupancy = OccupancyState::from_legacy_used(blueprint, assignment, used);
    let result = assign_team_gamma_half_with_occupancy(
        blueprint,
        instances,
        coexist_assignment,
        durin_dorm_planning,
        trade_pool,
        manu_pool,
        power_pool,
        table,
        layout,
        options,
        trade_rooms,
        manu_rooms,
        power_rooms,
        required_manu_by_room,
        plan,
        assignment,
        &mut occupancy,
    );
    occupancy.sync_legacy_used(None, used);
    result
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_team_gamma_half_with_occupancy(
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    trade_pool: &TradePool,
    manu_pool: &ManuPool,
    power_pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    trade_rooms: &[RoomId],
    manu_rooms: &[RoomId],
    power_rooms: &[RoomId],
    required_manu_by_room: &HashMap<RoomId, Vec<String>>,
    plan: &AssignmentPlan,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    if trade_rooms.is_empty() && manu_rooms.is_empty() && power_rooms.is_empty() {
        return Ok(());
    }
    let result = (|| -> Result<()> {
        let forbid_same_room = forbid_same_room_pairs(plan);
        assign_team_trade_meta_rooms(
            blueprint,
            instances,
            coexist_assignment,
            durin_dorm_planning,
            trade_pool,
            table,
            options,
            trade_rooms,
            assignment,
            occupancy,
            Some(plan),
        )?;
        assign_team_manu_rooms(
            blueprint,
            instances,
            coexist_assignment,
            durin_dorm_planning,
            manu_pool,
            table,
            layout,
            options,
            manu_rooms,
            required_manu_by_room,
            &forbid_same_room,
            assignment,
            occupancy,
        )?;
        let mut power_used = occupancy.project_blocking_names(Some(FacilityKind::PowerPlant));
        assign_power_rooms(
            blueprint,
            power_pool,
            table,
            layout,
            options,
            power_rooms,
            assignment,
            &mut power_used,
            Some(instances),
        )?;
        for room_id in power_rooms {
            for op in assignment.operators_in(room_id) {
                if !occupancy.is_real_seat(&op.name) {
                    occupancy.mark_seat(
                        op.name.clone(),
                        room_id.clone(),
                        FacilityKind::PowerPlant,
                        SeatOrigin::PipelineFill,
                    );
                }
            }
        }
        Ok(())
    })();
    assignment.clear_production_room_efficiencies(blueprint);
    result
}

#[allow(clippy::too_many_arguments)]
fn assign_team_trade_meta_rooms(
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    trade_pool: &TradePool,
    table: &SkillTable,
    options: &AssignBaseOptions,
    trade_rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    plan: Option<&AssignmentPlan>,
) -> Result<()> {
    if !options.auto_rotation {
        let mut current = coexist_assignment.clone();
        for room in assignment.iter_rooms() {
            current.set_room_assignment(room.clone());
        }
        let mut joint_occupancy = occupancy.clone();
        if super::trade_joint::assign_trade_joint_with_occupancy(
            blueprint,
            trade_pool,
            table,
            instances,
            options,
            durin_dorm_planning,
            plan,
            Some(trade_rooms),
            &mut current,
            &mut joint_occupancy,
        )? {
            for room in trade_rooms {
                if let Some(result) = current.room_assignment(room) {
                    assignment.set_room_assignment(result.clone());
                }
            }
            *occupancy = joint_occupancy;
            return Ok(());
        }
    }
    let gold_lines = blueprint.gold_manu_line_count();
    let mut rooms = trade_rooms
        .iter()
        .map(|room_id| {
            blueprint.room(room_id).ok_or_else(|| {
                Error::msg(format!("team trade room {} not in blueprint", room_id.0))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let initial_used = occupancy.project_blocking_names(Some(FacilityKind::TradePost));
    eprintln!(
        "[rotation-debug] gamma trade input rooms={:?} used={:?} coexist={:?}",
        rooms
            .iter()
            .map(|room| room.id.0.as_str())
            .collect::<Vec<_>>(),
        sorted_names(&initial_used),
        sorted_names(&coexist_assignment.operator_names()),
    );
    while let Some(room) =
        take_next_trade_room_with_occupancy(&mut rooms, trade_pool, assignment, occupancy)
    {
        if !assignment.operators_in(&room.id).is_empty() {
            eprintln!(
                "[rotation-debug] gamma trade skip room={} already_assigned={:?}",
                room.id.0,
                assignment
                    .operators_in(&room.id)
                    .iter()
                    .map(|operator| operator.name.as_str())
                    .collect::<Vec<_>>(),
            );
            continue;
        }
        let room_used = occupancy
            .query_for_room(Some(FacilityKind::TradePost))
            .to_excluded_set();
        eprintln!(
            "[rotation-debug] gamma trade select room={} remaining_rooms={:?} used_before={:?} partial={:?}",
            room.id.0,
            rooms.iter().map(|candidate| candidate.id.0.as_str()).collect::<Vec<_>>(),
            sorted_names(&room_used),
            sorted_names(&assignment.operator_names()),
        );
        let mut current_assignment = coexist_assignment.clone();
        for assigned_room in assignment.iter_rooms() {
            current_assignment.set_room_assignment(assigned_room.clone());
        }
        let current_layout = crate::layout::resolve_layout_snapshot(
            blueprint,
            &current_assignment,
            Some(instances),
            Some(table),
            options.mood,
            durin_dorm_planning,
        )?;
        let order = trade_order_from_room(room)?;
        let hit = pick_trade_meta_then_plain_readonly(
            trade_pool,
            table,
            &current_layout,
            gold_lines,
            options,
            order,
            room.level,
            &room_used,
            &[],
            false,
        );
        let hit = match hit {
            Ok(hit) => hit,
            Err(Error::NoCandidate(message)) => {
                assignment
                    .construction_warnings
                    .push(format!("team trade {}: {message}", room.id.0));
                continue;
            }
            Err(error) => return Err(error),
        };
        eprintln!(
            "[rotation-debug] gamma trade hit room={} names={:?} rule={:?} efficiency={} used_after_search={:?}",
            room.id.0,
            &hit.names,
            &hit.rule_id,
            hit.final_efficiency,
            sorted_names(&room_used),
        );
        commit_trade_room_with_occupancy(assignment, &room.id, &hit, trade_pool, occupancy)?;
    }
    Ok(())
}

fn sorted_names(names: &HashSet<String>) -> Vec<&str> {
    let mut names: Vec<_> = names.iter().map(String::as_str).collect();
    names.sort_unstable();
    names
}

#[allow(clippy::too_many_arguments)]
fn assign_team_manu_rooms(
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    manu_pool: &ManuPool,
    table: &SkillTable,
    _layout: &LayoutContext,
    options: &AssignBaseOptions,
    manu_rooms: &[RoomId],
    required_manu_by_room: &HashMap<RoomId, Vec<String>>,
    forbid_same_room: &[(String, String)],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let initial_used = occupancy.project_blocking_names(Some(FacilityKind::Factory));
    let candidate_pool = manufacture_candidate_pool_for_demand(manu_pool, &initial_used);

    for room_id in manu_rooms {
        if !assignment.operators_in(room_id).is_empty() {
            continue;
        }
        let room = blueprint
            .room(room_id)
            .ok_or_else(|| Error::msg(format!("team manu room {} not in blueprint", room_id.0)))?;
        let recipe = match room.product.as_ref() {
            Some(RoomProduct::Factory { recipe }) => *recipe,
            _ => {
                return Err(Error::msg(format!(
                    "team manu room {} missing factory product",
                    room_id.0
                )))
            }
        };
        let mut current_assignment = coexist_assignment.clone();
        for assigned_room in assignment.iter_rooms() {
            current_assignment.set_room_assignment(assigned_room.clone());
        }
        let current_layout = crate::layout::resolve_layout_snapshot(
            blueprint,
            &current_assignment,
            Some(instances),
            Some(table),
            options.mood,
            durin_dorm_planning,
        )?;
        let opts = manu_options(&current_layout, options, recipe, room.level);
        if let Some(required) = required_manu_by_room.get(room_id) {
            let anchors: Vec<_> = required
                .iter()
                .filter_map(|name| manu_pool.entry(name).cloned())
                .collect();
            if anchors.len() != required.len() {
                assignment.construction_warnings.push(format!(
                    "team manu {} required member missing from candidate pool",
                    room_id.0
                ));
                continue;
            }
            let mut forbidden = Vec::new();
            for name in required {
                for teammate in forbidden_teammates(name, forbid_same_room) {
                    if !required.contains(&teammate) && !forbidden.contains(&teammate) {
                        forbidden.push(teammate);
                    }
                }
            }
            assign_manu_room_with_anchors_with_occupancy(
                assignment,
                room_id,
                anchors,
                manu_pool,
                table,
                &current_layout,
                options,
                recipe,
                room.level,
                occupancy,
                &[],
                required,
                &forbidden,
            )?;
        } else {
            let room_used = occupancy
                .query_for_room(Some(FacilityKind::Factory))
                .to_excluded_set();
            let hit = pick_manu_hit(
                &candidate_pool,
                table,
                opts.clone(),
                &room_used,
                options.top_k,
            )
            .or_else(|_| pick_manu_hit(manu_pool, table, opts, &room_used, options.top_k))
            .or_else(|_| {
                pick_capacity_manu_hit(
                    manu_pool,
                    table,
                    &current_layout,
                    options,
                    recipe,
                    &room_used,
                    room.level,
                )
            });
            let hit = match hit {
                Ok(hit) => hit,
                Err(Error::NoCandidate(message)) => {
                    assignment
                        .construction_warnings
                        .push(format!("team manu {}: {message}", room_id.0));
                    continue;
                }
                Err(error) => return Err(error),
            };
            commit_manu_room_with_occupancy(assignment, room_id, &hit, manu_pool, occupancy)?;
        }
    }
    Ok(())
}
