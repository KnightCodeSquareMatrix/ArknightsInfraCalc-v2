use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind};
use crate::mood::default_mood_model;

use super::super::fiammetta_events;
use super::super::rotation_types::{
    RuntimeShiftBind, ShiftTransition, TeamLabel, TeamRotationReport, TeamShiftResult,
    TimedRotationProfile,
};
use super::super::shift_bind::shift_binds_from_plan;
use super::*;

pub(super) fn validate_office_assignment_disjoint(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
) -> Result<()> {
    let mut production_names = HashSet::new();
    let mut office_names = HashSet::new();
    for room in shift.assignment.iter_rooms() {
        let Some(spec) = blueprint.room(&room.room_id) else {
            continue;
        };
        for operator in &room.operators {
            match spec.kind {
                FacilityKind::TradePost | FacilityKind::Factory | FacilityKind::PowerPlant => {
                    production_names.insert(operator.name.clone());
                }
                FacilityKind::Office => {
                    office_names.insert(operator.name.clone());
                }
                _ => {}
            }
        }
    }
    let mut conflicts: Vec<String> = office_names
        .intersection(&production_names)
        .cloned()
        .collect();
    if let Some(assistant) = &shift.assignment.training_assist {
        if office_names.contains(&assistant.name) {
            conflicts.push(assistant.name.clone());
        }
    }
    conflicts.sort();
    conflicts.dedup();
    if !conflicts.is_empty() {
        return Err(Error::msg(format!(
            "office_current_assignment_disjoint failed in shift {}: {:?}",
            shift.index + 1,
            conflicts
        )));
    }
    Ok(())
}

pub(super) fn validate_final_rotation_invariants(
    blueprint: &BaseBlueprint,
    shifts: &[TeamShiftResult],
    binds: &[RuntimeShiftBind],
    active_dependencies: &[crate::layout::ActiveDependency],
) -> Result<()> {
    for shift in shifts {
        validate_office_assignment_disjoint(blueprint, shift)?;
        let mut seen = HashSet::new();
        for room in shift.assignment.iter_rooms() {
            for operator in &room.operators {
                if !seen.insert(operator.name.clone()) {
                    return Err(Error::msg(format!(
                        "shift {} operator {} appears in multiple room slots",
                        shift.index + 1,
                        operator.name
                    )));
                }
            }
        }
        let control = shift.assignment.control_operators();
        let control_capacity = blueprint
            .rooms_of(FacilityKind::ControlCenter)
            .first()
            .map(|room| room.operator_capacity())
            .unwrap_or(0);
        if control.len() > control_capacity {
            return Err(Error::msg(format!(
                "shift {} control center has {} operators, exceeds capacity {}",
                shift.index + 1,
                control.len(),
                control_capacity
            )));
        }

        let present = shift.assignment.operator_names();
        for bind in binds {
            let flags: Vec<_> = bind
                .operators
                .iter()
                .map(|name| present.contains(name))
                .collect();
            if flags
                .first()
                .is_some_and(|first| flags.iter().any(|flag| flag != first))
            {
                let active: Vec<_> = bind
                    .operators
                    .iter()
                    .zip(&flags)
                    .filter(|(_, present)| **present)
                    .map(|(name, _)| name)
                    .collect();
                return Err(Error::msg(format!(
                    "shift {} bind {:?} does not move together; active={active:?}",
                    shift.index + 1,
                    bind.operators
                )));
            }
        }
        for dependency in active_dependencies {
            let consumer_active = dependency
                .consumers
                .iter()
                .any(|name| present.contains(name));
            if consumer_active {
                let missing: Vec<_> = dependency
                    .required
                    .iter()
                    .filter(|name| !present.contains(*name))
                    .collect();
                if !missing.is_empty() {
                    return Err(Error::msg(format!(
                        "shift {} active dependency {:?} missing required {:?}",
                        shift.index + 1,
                        dependency.consumers,
                        missing
                    )));
                }
            }
        }
    }

    for bind in binds {
        if shifts.len() != 3 {
            continue;
        }
        let active = shifts
            .iter()
            .filter(|shift| {
                let present = shift.assignment.operator_names();
                bind.operators.iter().all(|name| present.contains(name))
            })
            .count();
        let inactive = shifts.len().saturating_sub(active);
        if active != usize::from(bind.on_shifts) || inactive != usize::from(bind.off_shifts) {
            return Err(Error::msg(format!(
                "bind {:?} expected {} active/{} resting shifts, got {active}/{inactive}",
                bind.operators, bind.on_shifts, bind.off_shifts
            )));
        }
    }

    Ok(())
}

pub(super) fn operator_is_in_normal_base(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    name: &str,
) -> bool {
    assignment.iter_rooms().any(|room| {
        blueprint.room(&room.room_id).is_some_and(|spec| {
            spec.kind != FacilityKind::MeetingRoom
                && room.operators.iter().any(|operator| operator.name == name)
        })
    }) && assignment
        .training_assist
        .as_ref()
        .is_none_or(|assist| assist.name != name)
}

pub(super) fn shift_works_in_trade(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    name: &str,
) -> bool {
    assignment.iter_rooms().any(|room| {
        blueprint.room(&room.room_id).is_some_and(|spec| {
            spec.kind == FacilityKind::TradePost
                && room.operators.iter().any(|operator| operator.name == name)
        })
    })
}

pub(super) fn assert_main_backup_24_24_final_state(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    report: &TeamRotationReport,
) -> Result<()> {
    if report.shifts.len() != 2
        || report.assignment_plans.len() != 2
        || report.teams.len() != 2
        || report
            .teams
            .iter()
            .filter(|team| team.label == TeamLabel::Alpha)
            .count()
            != 1
        || report
            .teams
            .iter()
            .filter(|team| team.label == TeamLabel::Beta)
            .count()
            != 1
    {
        return Err(Error::msg(
            "assert-invariants main_backup_24_24_topology failed: requires two owners, teams and states",
        ));
    }
    let model = default_mood_model()?;

    let action_count = report
        .shifts
        .iter()
        .filter(|shift| shift.fiammetta.is_some())
        .count();
    let fiammetta_targets = main_backup_24_24_fiammetta_targets_from_report(report);
    if action_count > 2 || fiammetta_targets.len() != action_count {
        return Err(Error::msg(
            "assert-invariants main_backup_24_24_fiammetta_targets failed: action targets must be distinct and within the two-slot limit",
        ));
    }
    if action_count > 0 {
        for (index, shift) in report.shifts.iter().enumerate() {
            let Some(action) = shift.fiammetta.as_ref() else {
                continue;
            };
            if !blueprint
                .room(&action.room_id)
                .is_some_and(|room| room.kind == FacilityKind::TradePost)
            {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_fiammetta_trade_room failed in shift {} for {}",
                    index + 1,
                    action.target
                )));
            }
            if trade_post_room_for_operator(blueprint, &shift.assignment, &action.target).as_ref()
                != Some(&action.room_id)
            {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_fiammetta_target_assignment failed in shift {} for {}",
                    index + 1,
                    action.target
                )));
            }
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::msg(format!(
                        "assert-invariants main_backup_24_24_plan_index failed in shift {}",
                        index + 1
                    ))
                })?;
            if has_multi_member_shift_bind(&action.target, &shift_binds_from_plan(plan)) {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_fiammetta_bind failed for {}: target is part of a multi-member bind",
                    action.target
                )));
            }
        }
        let mut repeated_shifts = Vec::with_capacity(report.shifts.len() * 2);
        for cycle in 0..2 {
            for shift in &report.shifts {
                let mut repeated = shift.clone();
                repeated.index += cycle * report.shifts.len();
                repeated_shifts.push(repeated);
            }
        }
        fiammetta_events::validate_actions(&repeated_shifts, &model, blueprint, instances)
            .map_err(|error| {
                Error::msg(format!(
                    "assert-invariants main_backup_24_24_fiammetta_ready failed: {error}"
                ))
            })?;
    }
    let mut cycle_workers = HashSet::new();
    for (index, shift) in report.shifts.iter().enumerate() {
        let (active, resting) = if index == 0 {
            (TeamLabel::Alpha, TeamLabel::Beta)
        } else {
            (TeamLabel::Beta, TeamLabel::Alpha)
        };
        if shift.index != index
            || shift.plan_index != index
            || !shift.duration_hours.is_finite()
            || (shift.duration_hours - 24.0).abs() > 1e-9
            || shift.active_teams.as_slice() != [active].as_slice()
            || shift.resting_team != resting
            || shift.transition != ShiftTransition::ReplaceRooms
        {
            return Err(Error::msg(format!(
                "assert-invariants main_backup_24_24_topology failed in shift {}",
                index + 1,
            )));
        }
        let plan = &report.assignment_plans[shift.plan_index];
        for anchor in plan
            .anchors
            .iter()
            .filter(|anchor| !anchor.proactive_support)
        {
            let present = blueprint.rooms.iter().any(|room| {
                room.kind == anchor.facility
                    && anchor.room_id.as_ref().is_none_or(|id| id == &room.id)
                    && shift
                        .assignment
                        .operators_in(&room.id)
                        .iter()
                        .any(|operator| {
                            operator.name == anchor.operator && operator.elite >= anchor.elite
                        })
            });
            if !present {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_plan_anchor failed in shift {} for {}",
                    index + 1,
                    anchor.operator,
                )));
            }
        }
        let active_members: HashSet<_> = report
            .teams
            .iter()
            .filter(|team| team.label == active)
            .flat_map(|team| team.operators.iter().map(String::as_str))
            .collect();
        let working_names = shift.assignment.work_position_operator_names(blueprint);
        for name in working_names {
            if (!active_members.contains(name.as_str()) && !fiammetta_targets.contains(&name))
                || (!cycle_workers.insert(name.clone()) && !fiammetta_targets.contains(&name))
            {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_work_disjoint failed in shift {} for {}",
                    index + 1,
                    name,
                )));
            }
        }
        for bind in shift_binds_from_plan(plan) {
            if bind.operators.iter().any(|name| {
                (!active_members.contains(name.as_str()) && !fiammetta_targets.contains(name))
                    || !shift.assignment.operator_names().contains(name)
            }) {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_bind failed in shift {} for {:?}",
                    index + 1,
                    bind.operators,
                )));
            }
        }
        for room in &blueprint.rooms {
            if matches!(
                room.kind,
                FacilityKind::TradePost
                    | FacilityKind::Factory
                    | FacilityKind::PowerPlant
                    | FacilityKind::ControlCenter
            ) && shift.assignment.operators_in(&room.id).len() > room.operator_capacity()
            {
                return Err(Error::msg(format!(
                    "assert-invariants main_backup_24_24_capacity failed in shift {} room {}: exceeds capacity",
                    index + 1,
                    room.id.0,
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn main_backup_24_24_fiammetta_targets_from_report(
    report: &TeamRotationReport,
) -> HashSet<String> {
    if report.profile != TimedRotationProfile::MainBackup24_24 {
        return HashSet::new();
    }
    report
        .shifts
        .iter()
        .filter_map(|shift| shift.fiammetta.as_ref())
        .map(|action| action.target.clone())
        .collect()
}

pub(super) fn profile_anchors_present(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
) -> bool {
    plan.anchors
        .iter()
        .filter(|anchor| anchor.system_id.starts_with("timed_rotation_"))
        .all(|anchor| {
            let Some(room_id) = &anchor.room_id else {
                return false;
            };
            blueprint
                .room(room_id)
                .is_some_and(|room| room.kind == anchor.facility)
                && assignment
                    .operators_in(room_id)
                    .iter()
                    .any(|operator| operator.name == anchor.operator)
        })
}

pub(super) fn validate_profile_structure(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
) -> Result<()> {
    for shift in &report.shifts {
        let plan = report
            .assignment_plans
            .get(shift.plan_index)
            .ok_or_else(|| Error::msg("rotation shift lost its plan owner"))?;
        let mut seen = HashSet::new();
        for room in shift.assignment.iter_rooms() {
            for operator in &room.operators {
                if !seen.insert(operator.name.clone()) {
                    return Err(Error::msg(format!(
                        "shift {} operator {} appears in multiple rooms",
                        shift.index + 1,
                        operator.name
                    )));
                }
            }
        }
        for room in &blueprint.rooms {
            if matches!(
                room.kind,
                FacilityKind::TradePost
                    | FacilityKind::Factory
                    | FacilityKind::PowerPlant
                    | FacilityKind::ControlCenter
            ) {
                let actual = shift.assignment.operators_in(&room.id).len();
                if actual > room.operator_capacity() {
                    return Err(Error::msg(format!(
                        "shift {} room {} has {actual} operators, exceeds capacity {}",
                        shift.index + 1,
                        room.id.0,
                        room.operator_capacity()
                    )));
                }
            } else if matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom) {
                // 办公室/会客室允许缺员（warnings 提示），但不得超过容量。
                let actual = shift.assignment.operators_in(&room.id).len();
                if actual > room.operator_capacity() {
                    return Err(Error::msg(format!(
                        "shift {} room {} exceeds capacity with {actual} operators",
                        shift.index + 1,
                        room.id.0
                    )));
                }
            }
        }
        if !profile_anchors_present(blueprint, &shift.assignment, plan) {
            return Err(Error::msg(format!(
                "shift {} does not satisfy its owning plan anchors",
                shift.index + 1
            )));
        }
        let present = shift.assignment.operator_names();
        for dependency in &plan.active_dependencies {
            if dependency
                .consumers
                .iter()
                .any(|consumer| present.contains(consumer))
            {
                let missing: Vec<_> = dependency
                    .required
                    .iter()
                    .filter(|required| !present.contains(*required))
                    .collect();
                if !missing.is_empty() {
                    return Err(Error::msg(format!(
                        "shift {} owner dependency {:?} missing {:?}",
                        shift.index + 1,
                        dependency.consumers,
                        missing
                    )));
                }
            }
        }
    }

    Ok(())
}

pub(super) fn validate_profile_team_membership(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
) -> Result<()> {
    // 每个在岗普通成员必须恰好属于一个 Team；dorm_rest 引入、且不在任何
    // owner assignment 的临时宿管允许零标签（宿舍恢复元数据不新增 Team）。
    // 仅二班/深海启用：ABC/菲亚存在 shared 宿舍成员与菲亚事件覆盖，天然
    // 不属于 αβγ teams，不能套用该规则。
    if report.profile.is_two_team() {
        let fiammetta_targets = main_backup_24_24_fiammetta_targets_from_report(report);
        let team_by_name: HashMap<&str, Vec<TeamLabel>> = {
            let mut map: HashMap<&str, Vec<TeamLabel>> = HashMap::new();
            for team in &report.teams {
                for op in &team.operators {
                    map.entry(op.as_str()).or_default().push(team.label);
                }
            }
            map
        };
        for shift in &report.shifts {
            let dorm_names: HashSet<String> = shift
                .dorm_rest
                .as_ref()
                .map(|rest| {
                    [
                        rest.target.clone(),
                        rest.single_manager.clone(),
                        rest.group_manager.clone(),
                    ]
                    .into_iter()
                    .collect()
                })
                .unwrap_or_default();
            let fiammetta_dorm_action = shift.fiammetta.is_some()
                && blueprint
                    .rooms_of(FacilityKind::Dormitory)
                    .into_iter()
                    .any(|room| {
                        shift
                            .assignment
                            .operators_in(&room.id)
                            .iter()
                            .any(|operator| operator.name == FIAMMETTA_NAME)
                    });
            for operator in shift.assignment.work_position_operator_names(blueprint) {
                let teams = team_by_name
                    .get(operator.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if operator == FIAMMETTA_NAME && fiammetta_dorm_action {
                    continue;
                }
                if fiammetta_targets.contains(&operator) {
                    let action_owner = report.shifts.iter().find_map(|action_shift| {
                        action_shift
                            .fiammetta
                            .as_ref()
                            .filter(|action| action.target == operator)
                            .and_then(|_| action_shift.active_teams.first().copied())
                    });
                    if teams.len() != 1 || action_owner != teams.first().copied() {
                        return Err(Error::msg(format!(
                            "shift {} Fiammetta action target {operator} must belong only to its action owner",
                            shift.index + 1
                        )));
                    }
                    continue;
                }
                match teams {
                    [] => {
                        if !dorm_names.contains(&operator) {
                            return Err(Error::msg(format!(
                                "shift {} operator {operator} belongs to no team",
                                shift.index + 1
                            )));
                        }
                    }
                    [single] if shift.active_teams.contains(single) => {}
                    [_] => {
                        return Err(Error::msg(format!(
                            "shift {} operator {operator} belongs to an inactive team",
                            shift.index + 1
                        )))
                    }
                    _ => {
                        return Err(Error::msg(format!(
                            "shift {} operator {operator} belongs to multiple teams",
                            shift.index + 1
                        )));
                    }
                }
            }
        }
    }

    Ok(())
}

pub(super) fn validate_profile_work_disjoint(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
) -> Result<()> {
    if report.profile.is_two_team() {
        let fiammetta_targets = main_backup_24_24_fiammetta_targets_from_report(report);
        for label in [TeamLabel::Alpha, TeamLabel::Beta] {
            if !report.teams.iter().any(|team| team.label == label) {
                return Err(Error::msg(format!(
                    "cannot evaluate work disjointness without {label:?} Team"
                )));
            }
        }
        let alpha_work = report
            .shifts
            .first()
            .map(|shift| shift.assignment.work_position_operator_names(blueprint))
            .ok_or_else(|| Error::msg("cannot evaluate work disjointness without first shift"))?;
        let beta_work = report
            .shifts
            .get(1)
            .map(|shift| shift.assignment.work_position_operator_names(blueprint))
            .ok_or_else(|| Error::msg("cannot evaluate work disjointness without second shift"))?;
        let overlap: HashSet<_> = alpha_work.intersection(&beta_work).cloned().collect();
        let allowed_overlap: HashSet<_> = fiammetta_targets
            .intersection(&alpha_work)
            .filter(|operator| beta_work.contains(*operator))
            .cloned()
            .collect();
        if overlap != allowed_overlap {
            return Err(Error::msg(
                "two-team rotation violates work-position-disjoint policy",
            ));
        }
    }

    Ok(())
}

pub(super) fn validate_abyssal_profile_structure(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    report: &TeamRotationReport,
) -> Result<()> {
    if report.profile == TimedRotationProfile::Abyssal7_5_7_5
        && report
            .peak_plan
            .selected_rules
            .iter()
            .any(|rule| rule.rule_id == "timed_rotation_abyssal_7_5_7_5")
    {
        let producer_shift = report.shifts.first().ok_or_else(|| {
            Error::msg("cannot evaluate abyssal profile structure without first shift")
        })?;
        let producer = producer_shift
            .assignment
            .control_operators()
            .into_iter()
            .find(|operator| {
                instances
                    .resolve_control_buff_ids(&operator.name, operator.tier())
                    .iter()
                    .any(|buff_id| buff_id == ABYSSAL_CONTROL_BETA_BUFF)
            })
            .ok_or_else(|| Error::msg("abyssal profile lost its control producer"))?;
        let tagged_factory_count = producer_shift
            .assignment
            .rooms_of_kind(blueprint, FacilityKind::Factory)
            .flat_map(|room| &room.operators)
            .filter(|operator| {
                instances
                    .tags_for(&operator.name, operator.tier())
                    .iter()
                    .any(|tag| tag == TAG_ABYSSAL)
                    && operator.name != producer.name
            })
            .count();
        if tagged_factory_count != 4 {
            return Err(Error::msg(format!(
                "abyssal profile expected exactly four factory consumers, got {tagged_factory_count}"
            )));
        }
        for shift in report
            .shifts
            .iter()
            .filter(|shift| shift.duration_hours == 5.0)
        {
            let rest = shift.dorm_rest.as_ref().ok_or_else(|| {
                Error::msg("abyssal 5h recovery state lost its explicit dorm rest group")
            })?;
            if rest.target != producer.name
                || rest.single_manager == rest.group_manager
                || rest.single_manager == rest.target
                || rest.group_manager == rest.target
            {
                return Err(Error::msg("abyssal dorm rest group is not distinct"));
            }
            let room = blueprint
                .room(&rest.room_id)
                .ok_or_else(|| Error::msg("abyssal dorm rest room disappeared"))?;
            if room.kind != FacilityKind::Dormitory {
                return Err(Error::msg(
                    "abyssal dorm rest destination is not a dormitory",
                ));
            }
            let active_non_dorm: HashSet<_> = shift
                .assignment
                .iter_rooms()
                .filter(|assignment| {
                    blueprint
                        .room(&assignment.room_id)
                        .is_some_and(|room| room.kind != FacilityKind::Dormitory)
                })
                .flat_map(|assignment| {
                    assignment
                        .operators
                        .iter()
                        .map(|operator| operator.name.as_str())
                })
                .collect();
            if active_non_dorm.contains(rest.target.as_str())
                || active_non_dorm.contains(rest.single_manager.as_str())
                || active_non_dorm.contains(rest.group_manager.as_str())
            {
                return Err(Error::msg(
                    "abyssal dorm rest member is also active outside the dorm",
                ));
            }
        }
    }
    Ok(())
}
