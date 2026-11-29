use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    beta_tailor_names, refill_manu_room_with_core, refill_trade_room_with_core,
    refill_witch_room_with_tailor, AssignBaseOptions, BaseAssignment, BaseBlueprint, FacilityKind,
    RoomId,
};
use crate::mood::{default_mood_model, MoodModel};
use crate::operbox::OperBox;
use crate::pool::{build_manufacture_pool, build_trade_pool};
use crate::skill_table::SkillTable;
use crate::trade::legality::witch_core_station_ok;

use super::super::fiammetta_events;
use super::super::rotation_types::{
    RuntimeShiftBind, TeamAssignment, TeamShiftResult, TimedRotationProfile,
};
use super::*;

/// 兼容入口：事件、物理菲亚预算与 ready 判定统一由 `fiammetta_events` 重放。
pub(super) fn fiammetta_ready_events(
    shifts: &[TeamShiftResult],
    target: &str,
    candidate_indices: &[usize],
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
) -> Vec<usize> {
    fiammetta_events::ready_events(
        shifts,
        target,
        candidate_indices,
        model,
        blueprint,
        instances,
    )
}

pub(super) fn validate_fiammetta_continuous_targets(
    blueprint: &BaseBlueprint,
    profile: TimedRotationProfile,
    shifts: &[TeamShiftResult],
) -> Result<()> {
    // These profiles keep a served target in every final production shift;
    // two-shift owner profiles have a different, local target lifetime.
    if !matches!(
        profile,
        TimedRotationProfile::Abc12_6_6
            | TimedRotationProfile::Abc12_12_12
            | TimedRotationProfile::GenericAbc
            | TimedRotationProfile::Fiammetta8_8_4_4
    ) {
        return Ok(());
    }
    let targets: HashSet<_> = shifts
        .iter()
        .filter_map(|shift| shift.fiammetta.as_ref())
        .map(|action| action.target.as_str())
        .collect();
    for shift in shifts {
        let production_names: HashSet<_> = shift
            .assignment
            .iter_rooms()
            .filter(|room| {
                blueprint.room(&room.room_id).is_some_and(|room| {
                    matches!(
                        room.kind,
                        FacilityKind::TradePost | FacilityKind::Factory | FacilityKind::PowerPlant
                    )
                })
            })
            .flat_map(|room| room.operators.iter().map(|operator| operator.name.as_str()))
            .collect();
        for target in &targets {
            if !production_names.contains(*target) {
                return Err(Error::msg(format!(
                    "fiammetta_continuous_target_present failed in shift {}: target {} missing",
                    shift.index + 1,
                    target
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn fiammetta_action_slots(
    profile: TimedRotationProfile,
    shift_count: usize,
) -> Vec<usize> {
    let count = match profile {
        TimedRotationProfile::MainBackup12_12 | TimedRotationProfile::MainBackup24_24 => 2,
        TimedRotationProfile::Abc12_12_12 => 3,
        TimedRotationProfile::Abc12_6_6 => 2,
        TimedRotationProfile::Fiammetta8_8_4_4 => 3,
        _ => 0,
    };
    (0..count.min(shift_count)).collect()
}

/// Generic two/three-shift requests use one action slot for each state longer
/// than 12 hours.  Named profiles retain their established slot policy above.
pub(super) fn fiammetta_action_slots_for_shifts(
    profile: TimedRotationProfile,
    shifts: &[TeamShiftResult],
) -> Vec<usize> {
    if matches!(
        profile,
        TimedRotationProfile::GenericMainBackup | TimedRotationProfile::GenericAbc
    ) {
        return shifts
            .iter()
            .enumerate()
            .filter_map(|(index, shift)| (shift.duration_hours > 12.0).then_some(index))
            .collect();
    }
    fiammetta_action_slots(profile, shifts.len())
}

pub(super) fn validate_fiammetta_action_policy(
    profile: TimedRotationProfile,
    shifts: &[TeamShiftResult],
) -> Result<()> {
    let slots = fiammetta_action_slots_for_shifts(profile, shifts);
    let mut targets = HashSet::new();
    for shift in shifts {
        if let Some(action) = &shift.fiammetta {
            if !slots.contains(&shift.index) {
                return Err(Error::msg(format!(
                    "fiammetta_action_slot failed in shift {}",
                    shift.index + 1
                )));
            }
            if !targets.insert(action.target.clone()) {
                return Err(Error::msg(format!(
                    "fiammetta_target_unique failed: target {} is repeated",
                    action.target
                )));
            }
            if !fiammetta_target_is_legal(profile, &action.target) {
                return Err(Error::msg(format!(
                    "fiammetta_target_invalid failed in shift {}: target {} is not a legal target",
                    shift.index + 1,
                    action.target
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn fiammetta_target_is_legal(profile: TimedRotationProfile, target: &str) -> bool {
    let _ = profile;
    matches!(target, "但书" | "可露希尔" | "清流" | "巫恋" | "龙舌兰")
}

pub(super) fn first_fiammetta_assignment_target(
    profile: TimedRotationProfile,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    used: &HashSet<String>,
) -> Option<(String, RoomId)> {
    fiammetta_return_priority(blueprint)
        .into_iter()
        .filter(|target| fiammetta_target_is_legal(profile, target))
        .filter(|target| !used.contains(*target))
        .find_map(|target| {
            fiammetta_assignment_target_room(blueprint, assignment, target)
                .map(|room| (target.to_string(), room))
        })
}

pub(crate) fn fiammetta_assignment_target_room(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    target: &str,
) -> Option<RoomId> {
    assignment.iter_rooms().find_map(|room| {
        let production = blueprint.room(&room.room_id).is_some_and(|spec| {
            matches!(
                spec.kind,
                FacilityKind::TradePost | FacilityKind::Factory | FacilityKind::PowerPlant
            )
        });
        (production
            && room
                .operators
                .iter()
                .any(|operator| operator.name == target))
        .then(|| room.room_id.clone())
    })
}

/// Compatibility order for callers that do not have a blueprint. Two-trade
/// layouts use this order; layout-aware callers must use
/// `fiammetta_return_priority`.
pub const FIAMMETTA_RETURN_PRIORITY: [&str; 5] = ["但书", "可露希尔", "巫恋", "龙舌兰", "清流"];

pub fn fiammetta_return_priority(blueprint: &BaseBlueprint) -> Vec<&'static str> {
    let trade_station_count = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::TradePost)
        .count();
    if trade_station_count == 1 {
        vec!["可露希尔", "巫恋", "龙舌兰", "但书", "清流"]
    } else if trade_station_count >= 3 {
        vec!["但书", "可露希尔", "清流", "巫恋", "龙舌兰"]
    } else {
        vec!["但书", "可露希尔", "巫恋", "龙舌兰", "清流"]
    }
}

pub(super) fn has_multi_member_shift_bind(name: &str, shift_binds: &[RuntimeShiftBind]) -> bool {
    shift_binds.iter().any(|bind| {
        bind.operators.len() > 1 && bind.operators.iter().any(|operator| operator == name)
    })
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub(super) fn apply_single_core_fiammetta_rotation_legacy(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    profile: TimedRotationProfile,
    teams: &[TeamAssignment],
    continuous_roles: &[crate::layout::ContinuousRole],
    shift_binds: &[RuntimeShiftBind],
    shifts: &mut [TeamShiftResult],
) -> Result<bool> {
    if !operbox.owns("菲亚梅塔") || shifts.is_empty() {
        return Ok(false);
    }
    if !matches!(
        profile,
        TimedRotationProfile::Abc12_6_6 | TimedRotationProfile::Abc12_12_12
    ) {
        return Ok(false);
    }
    let model = default_mood_model()?;
    let trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let manu_pool =
        build_manufacture_pool(&operbox.manufacture_roster(instances), instances, table)?;
    let durin_plan = operbox.durin_dorm_planning_count(instances);

    for target in fiammetta_return_priority(blueprint) {
        if target == "巫恋" {
            let witch_room_exists = shifts.iter().any(|shift| {
                shift.assignment.iter_rooms().any(|room| {
                    blueprint.room(&room.room_id).is_some_and(|blueprint_room| {
                        blueprint_room.kind == FacilityKind::TradePost
                            && witch_core_station_ok(blueprint_room)
                            && room
                                .operators
                                .iter()
                                .any(|operator| operator.name == "巫恋")
                            && room
                                .operators
                                .iter()
                                .any(|operator| operator.name == "龙舌兰")
                    })
                })
            });
            if witch_room_exists && beta_tailor_names(&trade_pool, table).len() >= 2 {
                return Ok(false);
            }
            continue;
        }
        if !matches!(target, "但书" | "可露希尔" | "清流") {
            continue;
        }
        if target == "清流" && operbox.elite_of(target).is_some_and(|elite| elite == 0) {
            continue;
        }
        let room_id = continuous_roles
            .iter()
            .find(|role| role.operator == target)
            .map(|role| role.room_id.clone())
            .or_else(|| {
                shifts.iter().find_map(|shift| {
                    shift
                        .assignment
                        .room_of_operator(target)
                        .map(|room| room.room_id.clone())
                })
            });
        let Some(room_id) = room_id else {
            continue;
        };
        let Some(room_kind) = blueprint.room(&room_id).map(|room| room.kind) else {
            continue;
        };
        let mut candidate_shifts = shifts.to_vec();
        let mut refill_failed = false;
        for shift in &mut candidate_shifts {
            if shift.assignment.operator_names().contains(target) {
                continue;
            }
            if shift
                .assignment
                .operators_in(&room_id)
                .iter()
                .any(|operator| {
                    operator.name != target
                        && has_multi_member_shift_bind(&operator.name, shift_binds)
                })
            {
                refill_failed = true;
                break;
            }
            let mut shift_options = options.clone();
            shift_options.shift_hours = shift.duration_hours;
            let mut active_names = active_team_names(teams, &shift.active_teams);
            active_names.insert(target.to_string());
            let forbidden_names: Vec<String> = match room_kind {
                FacilityKind::TradePost => trade_pool
                    .entries
                    .iter()
                    .filter(|entry| !active_names.contains(&entry.name))
                    .map(|entry| entry.name.clone())
                    .collect(),
                FacilityKind::Factory => manu_pool
                    .entries
                    .iter()
                    .filter(|entry| !active_names.contains(&entry.name))
                    .map(|entry| entry.name.clone())
                    .collect(),
                _ => Vec::new(),
            };
            let refill = match room_kind {
                FacilityKind::TradePost => refill_trade_room_with_core(
                    blueprint,
                    &room_id,
                    target,
                    &trade_pool,
                    table,
                    instances,
                    &shift_options,
                    Some(durin_plan),
                    &forbidden_names,
                    &mut shift.assignment,
                ),
                FacilityKind::Factory if target == "清流" => refill_manu_room_with_core(
                    blueprint,
                    &room_id,
                    target,
                    &manu_pool,
                    table,
                    instances,
                    &shift_options,
                    Some(durin_plan),
                    &forbidden_names,
                    &mut shift.assignment,
                ),
                _ => Err(Error::msg("unsupported Fiammetta continuous core facility")),
            };
            if refill.is_err() {
                refill_failed = true;
                break;
            }
        }
        if refill_failed {
            continue;
        }

        let target_team = teams
            .iter()
            .find(|team| team.operators.iter().any(|operator| operator == target))
            .map(|team| team.label);
        let action_candidates: Vec<_> = if target_team.is_some() {
            candidate_shifts
                .iter()
                .enumerate()
                .filter_map(|(index, shift)| {
                    (Some(shift.resting_team) == target_team).then_some(index)
                })
                .chain(0..candidate_shifts.len())
                .collect()
        } else {
            (0..candidate_shifts.len()).collect()
        };
        let action_indices = fiammetta_ready_events(
            &candidate_shifts,
            target,
            &action_candidates,
            &model,
            blueprint,
            instances,
        );
        if action_indices.is_empty() {
            continue;
        }
        for index in action_indices {
            let action_room_id = candidate_shifts[index]
                .assignment
                .room_of_operator(target)
                .map(|room| room.room_id.clone())
                .ok_or_else(|| {
                    Error::msg(format!(
                        "Fiammetta target {target} missing after continuous refill"
                    ))
                })?;
            if !fiammetta_events::try_accept_action(
                &mut candidate_shifts,
                index,
                target,
                &action_room_id,
                &model,
                blueprint,
                instances,
            ) {
                continue;
            }
        }

        if validate_final_rotation_invariants(blueprint, &candidate_shifts, shift_binds, &[])
            .is_err()
        {
            continue;
        }
        shifts.clone_from_slice(&candidate_shifts);
        return Ok(true);
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_profile_fiammetta_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    profile: TimedRotationProfile,
    teams: &[TeamAssignment],
    continuous_roles: &[crate::layout::ContinuousRole],
    shift_binds: &[RuntimeShiftBind],
    originium_pair: &OriginiumPairContext,
    shifts: &mut [TeamShiftResult],
) -> Result<bool> {
    if !operbox.owns("菲亚梅塔") || shifts.is_empty() {
        return Ok(false);
    }
    let slots = fiammetta_action_slots_for_shifts(profile, shifts);
    if slots.is_empty() {
        return Ok(false);
    }
    let trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let manu_pool =
        build_manufacture_pool(&operbox.manufacture_roster(instances), instances, table)?;
    let durin_plan = operbox.durin_dorm_planning_count(instances);
    let mut candidate_shifts = shifts.to_vec();
    let mut used_targets = HashSet::new();
    let mut applied = false;

    for slot in slots {
        let mut selected = false;
        for target in fiammetta_return_priority(blueprint) {
            if used_targets.contains(target)
                || !matches!(target, "但书" | "可露希尔" | "清流")
                || has_multi_member_shift_bind(target, shift_binds)
                || (target == "清流" && operbox.elite_of(target).is_some_and(|elite| elite == 0))
            {
                continue;
            }
            let Some(room_id) = continuous_roles
                .iter()
                .find(|role| role.operator == target)
                .map(|role| role.room_id.clone())
                .or_else(|| {
                    candidate_shifts.iter().find_map(|shift| {
                        shift
                            .assignment
                            .room_of_operator(target)
                            .map(|room| room.room_id.clone())
                    })
                })
            else {
                continue;
            };
            let Some(room_kind) = blueprint.room(&room_id).map(|room| room.kind) else {
                continue;
            };
            if room_kind == FacilityKind::Factory
                && (originium_pair.matches_room(&room_id)
                    || candidate_shifts.iter().any(|shift| {
                        originium_pair_room_has_pair(blueprint, &shift.assignment, &room_id)
                    }))
            {
                continue;
            }
            let mut trial = candidate_shifts.clone();
            let mut failed = false;
            for shift in &mut trial {
                if shift.assignment.operator_names().contains(target) {
                    continue;
                }
                if shift
                    .assignment
                    .operators_in(&room_id)
                    .iter()
                    .any(|operator| {
                        operator.name != target
                            && has_multi_member_shift_bind(&operator.name, shift_binds)
                    })
                {
                    failed = true;
                    break;
                }
                let mut shift_options = options.clone();
                shift_options.shift_hours = shift.duration_hours;
                let mut active_names = active_team_names(teams, &shift.active_teams);
                active_names.insert(target.to_string());
                let forbidden_names: Vec<String> = match room_kind {
                    FacilityKind::TradePost => trade_pool
                        .entries
                        .iter()
                        .filter(|entry| !active_names.contains(&entry.name))
                        .map(|entry| entry.name.clone())
                        .collect(),
                    FacilityKind::Factory => manu_pool
                        .entries
                        .iter()
                        .filter(|entry| !active_names.contains(&entry.name))
                        .map(|entry| entry.name.clone())
                        .collect(),
                    _ => Vec::new(),
                };
                let refill = match room_kind {
                    FacilityKind::TradePost => refill_trade_room_with_core(
                        blueprint,
                        &room_id,
                        target,
                        &trade_pool,
                        table,
                        instances,
                        &shift_options,
                        Some(durin_plan),
                        &forbidden_names,
                        &mut shift.assignment,
                    ),
                    FacilityKind::Factory if target == "清流" => refill_manu_room_with_core(
                        blueprint,
                        &room_id,
                        target,
                        &manu_pool,
                        table,
                        instances,
                        &shift_options,
                        Some(durin_plan),
                        &forbidden_names,
                        &mut shift.assignment,
                    ),
                    _ => Err(Error::msg("unsupported Fiammetta continuous core facility")),
                };
                if refill.is_err() {
                    failed = true;
                    break;
                }
            }
            if failed
                || trial
                    .iter()
                    .any(|shift| !shift.assignment.operator_names().contains(target))
            {
                continue;
            }
            let action_room_id = trial[slot]
                .assignment
                .room_of_operator(target)
                .map(|room| room.room_id.clone());
            let Some(action_room_id) = action_room_id else {
                continue;
            };
            let mood_model = default_mood_model()?;
            if !fiammetta_events::try_accept_action(
                &mut trial,
                slot,
                target,
                &action_room_id,
                &mood_model,
                blueprint,
                instances,
            ) {
                continue;
            }
            if validate_fiammetta_continuous_targets(blueprint, profile, &trial).is_err() {
                continue;
            }
            candidate_shifts = trial;
            used_targets.insert(target.to_string());
            applied = true;
            selected = true;
            break;
        }
        if !selected {
            break;
        }
    }
    if !applied {
        return Ok(false);
    }
    shifts.clone_from_slice(&candidate_shifts);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_witch_group_fiammetta_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    profile: TimedRotationProfile,
    shift_binds: &[RuntimeShiftBind],
    shifts: &mut [TeamShiftResult],
) -> Result<bool> {
    if !operbox.owns("菲亚梅塔") || shifts.is_empty() {
        return Ok(false);
    }
    if !matches!(
        profile,
        TimedRotationProfile::Abc12_6_6 | TimedRotationProfile::Abc12_12_12
    ) {
        return Ok(false);
    }
    let Some(room_id) = shifts.iter().find_map(|shift| {
        shift.assignment.iter_rooms().find_map(|room| {
            blueprint
                .room(&room.room_id)
                .is_some_and(|blueprint_room| {
                    blueprint_room.kind == FacilityKind::TradePost
                        && blueprint_room.level == 3
                        && room
                            .operators
                            .iter()
                            .any(|operator| operator.name == "巫恋")
                        && room
                            .operators
                            .iter()
                            .any(|operator| operator.name == "龙舌兰")
                })
                .then(|| room.room_id.clone())
        })
    }) else {
        return Ok(false);
    };
    let trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let tailors = beta_tailor_names(&trade_pool, table);
    if tailors.len() < 2 {
        return Ok(false);
    }
    let durin_plan = operbox.durin_dorm_planning_count(instances);
    let mood_model = default_mood_model()?;
    let mut ranked_tailors = Vec::new();
    for tailor in tailors {
        let mut assignment = shifts[0].assignment.clone();
        let mut shift_options = options.clone();
        shift_options.shift_hours = shifts[0].duration_hours;
        if let Ok(score) = refill_witch_room_with_tailor(
            blueprint,
            &room_id,
            &tailor,
            &trade_pool,
            table,
            instances,
            &shift_options,
            Some(durin_plan),
            &mut assignment,
        ) {
            ranked_tailors.push((tailor, score));
        }
    }
    ranked_tailors.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    if ranked_tailors.len() < 2 {
        return Ok(false);
    }
    let tailor_a = ranked_tailors[0].0.clone();
    let tailor_b = ranked_tailors[1].0.clone();
    let mut candidate_shifts = shifts.to_vec();
    let shift_count = candidate_shifts.len();
    for (index, shift) in candidate_shifts.iter_mut().enumerate() {
        let tailor = if shift_count == 2 || index + 1 == shift_count {
            &tailor_b
        } else {
            &tailor_a
        };
        let mut shift_options = options.clone();
        shift_options.shift_hours = shift.duration_hours;
        refill_witch_room_with_tailor(
            blueprint,
            &room_id,
            tailor,
            &trade_pool,
            table,
            instances,
            &shift_options,
            Some(durin_plan),
            &mut shift.assignment,
        )?;
    }
    let required_actions = ["巫恋", "龙舌兰"];
    if required_actions.len() > candidate_shifts.len() {
        return Ok(false);
    }
    for (index, target) in required_actions.into_iter().enumerate() {
        if !fiammetta_events::try_accept_action(
            &mut candidate_shifts,
            index,
            target,
            &room_id,
            &mood_model,
            blueprint,
            instances,
        ) {
            return Ok(false);
        }
    }
    if validate_final_rotation_invariants(blueprint, &candidate_shifts, shift_binds, &[]).is_err() {
        return Ok(false);
    }
    shifts.clone_from_slice(&candidate_shifts);
    Ok(true)
}
