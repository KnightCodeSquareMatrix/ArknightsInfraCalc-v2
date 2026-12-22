use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{BaseBlueprint, FacilityKind};
use crate::mood::{try_shift_eta_with_runtime, MoodModel};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::fiammetta_events;
use super::super::rotation_types::{
    ShiftTransition, TeamLabel, TeamRotationReport, TeamShiftResult, TimedRotationProfile,
};
use super::super::shift_bind::shift_binds_from_plan;
use super::invariants::FinalInvariantFacts;
use super::*;

pub(super) fn validate_rotation_shift_structure_from_facts(
    facts: &FinalInvariantFacts<'_>,
    shifts: &[TeamShiftResult],
) -> Result<()> {
    for (shift_facts, shift) in facts.shifts.iter().zip(shifts) {
        if !shift_facts.office_production_conflicts.is_empty() {
            return Err(Error::msg(format!(
                "office_current_assignment_disjoint failed in shift {}: {:?}",
                shift.index + 1,
                shift_facts.office_production_conflicts
            )));
        }
        if let Some(duplicate) = shift_facts.first_duplicate_room_operator {
            return Err(Error::msg(format!(
                "shift {} operator {duplicate} appears in multiple room slots",
                shift.index + 1,
            )));
        }
        let control = shift.assignment.control_operators();
        if control.len() > facts.control_capacity {
            return Err(Error::msg(format!(
                "shift {} control center has {} operators, exceeds capacity {}",
                shift.index + 1,
                control.len(),
                facts.control_capacity
            )));
        }
    }

    Ok(())
}

pub(super) fn collect_auxiliary_shift_budget_issue(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    facts: &FinalInvariantFacts<'_>,
    model: &MoodModel,
) -> Result<Option<super::invariants::RotationIssue>> {
    if !report.profile.is_ordinary_abc() && report.profile != TimedRotationProfile::Fiammetta8_8_4_4
    {
        return Ok(None);
    }
    let bound = auxiliary_bound_names(report);
    let zero_mood_protected =
        super::super::dorm_finalizer::zero_mood_protected_names(&report.shifts);
    let mut mood = initial_rotation_mood(model, operbox, report.auxiliary_initial_mood)?;
    let mut always_working = facts
        .shifts
        .first()
        .map(|shift| shift.work_names.clone())
        .unwrap_or_default();
    for shift in facts.shifts.iter().skip(1) {
        always_working.retain(|name| shift.work_names.contains(name));
    }
    for (index, shift) in report.shifts.iter().enumerate() {
        // Validate the committed timeline independently of candidate admission.
        // In particular, never assign a missing dorm occupant during replay.
        let eta =
            try_shift_eta_with_runtime(model, blueprint, &shift.assignment, instances, table)?;
        for room in blueprint
            .rooms
            .iter()
            .filter(|room| matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom))
        {
            for operator in shift.assignment.operators_in(&room.id) {
                if bound.contains(&operator.name) {
                    continue;
                }
                let Some(operator_eta) = eta.operator_in_room(&operator.name, &room.id.0) else {
                    return Ok(Some(super::invariants::RotationIssue {
                        rule: "auxiliary_shift_budget",
                        message: format!(
                            "assert-invariants auxiliary_shift_budget missing drain in shift {} room {} for {}",
                            index + 1, room.id.0, operator.name,
                        ),
                    }));
                };
                let available = mood.get(&operator.name).copied().unwrap_or(model.mood_cap);
                if !crate::mood::try_fits_work_budget(
                    model,
                    available,
                    operator_eta.drain_per_hour,
                    shift.duration_hours,
                )? || (index + 1 == report.shifts.len()
                    && always_working.contains(operator.name.as_str()))
                {
                    return Ok(Some(super::invariants::RotationIssue {
                        rule: "auxiliary_shift_budget",
                        message: format!(
                            "assert-invariants auxiliary_shift_budget failed in shift {} room {} for {}: mood {:.3}, drain {:.3}/h, hours {:.3}, worked_every_shift {}",
                            index + 1,
                            room.id.0,
                            operator.name,
                            available,
                            operator_eta.drain_per_hour,
                            shift.duration_hours,
                            always_working.contains(operator.name.as_str()),
                        ),
                    }));
                }
            }
        }
        advance_rotation_mood(
            model,
            blueprint,
            instances,
            table,
            &shift.assignment,
            shift.duration_hours,
            &zero_mood_protected,
            &mut mood,
        )?;
    }
    Ok(None)
}

pub(super) fn assert_main_backup_24_24_final_state(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    facts: &FinalInvariantFacts<'_>,
    model: &MoodModel,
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
        return Err(Error::ScheduleQuality(
            "assert-invariants main_backup_24_24_topology failed: requires two owners, teams and states"
                .into(),
        ));
    }

    let action_count = report
        .shifts
        .iter()
        .filter(|shift| shift.fiammetta.is_some())
        .count();
    let fiammetta_targets = &facts.main_backup_24_24_fiammetta_targets;
    if action_count > 2 || fiammetta_targets.len() != action_count {
        return Err(Error::ScheduleQuality(
            "assert-invariants main_backup_24_24_fiammetta_targets failed: action targets must be distinct and within the two-slot limit"
                .into(),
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
                return Err(Error::ScheduleQuality(format!(
                    "assert-invariants main_backup_24_24_fiammetta_trade_room failed in shift {} for {}",
                    index + 1,
                    action.target
                )));
            }
            if trade_post_room_for_operator(blueprint, &shift.assignment, &action.target).as_ref()
                != Some(&action.room_id)
            {
                return Err(Error::ScheduleQuality(format!(
                    "assert-invariants main_backup_24_24_fiammetta_target_assignment failed in shift {} for {}",
                    index + 1,
                    action.target
                )));
            }
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::ScheduleQuality(format!(
                        "assert-invariants main_backup_24_24_plan_index failed in shift {}",
                        index + 1
                    ))
                })?;
            if has_multi_member_shift_bind(&action.target, &shift_binds_from_plan(plan)) {
                return Err(Error::ScheduleQuality(format!(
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
        fiammetta_events::validate_actions(
            &repeated_shifts,
            model,
            blueprint,
            instances,
            table,
            report.auxiliary_initial_mood,
        )
        .map_err(|error| match error {
            Error::ScheduleQuality(message) => Error::ScheduleQuality(format!(
                "assert-invariants main_backup_24_24_fiammetta_ready failed: {message}"
            )),
            other => other,
        })?;
    }
    let mut cycle_workers = HashSet::new();
    for ((index, shift), shift_facts) in report.shifts.iter().enumerate().zip(&facts.shifts) {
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
            || shift.resting_team != Some(resting)
            || shift.transition != ShiftTransition::ReplaceRooms
        {
            return Err(Error::ScheduleQuality(format!(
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
                return Err(Error::ScheduleQuality(format!(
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
        for &name in &shift_facts.work_names {
            if super::super::dorm_finalizer::is_zero_mood_rest_facility_placement(
                blueprint,
                &report.assignment_plans,
                &report.shifts,
                &shift.assignment,
                name,
            ) {
                continue;
            }
            if (!active_members.contains(name) && !fiammetta_targets.contains(name))
                || (!cycle_workers.insert(name) && !fiammetta_targets.contains(name))
            {
                return Err(Error::ScheduleQuality(format!(
                    "assert-invariants main_backup_24_24_work_disjoint failed in shift {} for {}",
                    index + 1,
                    name,
                )));
            }
        }
        for bind in shift_binds_from_plan(plan) {
            if bind.operators.iter().any(|name| {
                (!active_members.contains(name.as_str())
                    && !fiammetta_targets.contains(name.as_str()))
                    || !shift_facts.operator_names.contains(name.as_str())
            }) {
                return Err(Error::ScheduleQuality(format!(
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
                return Err(Error::ScheduleQuality(format!(
                    "assert-invariants main_backup_24_24_capacity failed in shift {} room {}: exceeds capacity",
                    index + 1,
                    room.id.0,
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_profile_structure(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
    facts: &FinalInvariantFacts<'_>,
) -> Result<()> {
    for (shift_facts, shift) in facts.shifts.iter().zip(&report.shifts) {
        let plan = report
            .assignment_plans
            .get(shift.plan_index)
            .ok_or_else(|| Error::msg("rotation shift lost its plan owner"))?;
        if let Some(duplicate) = shift_facts.first_duplicate_room_operator {
            return Err(Error::msg(format!(
                "shift {} operator {duplicate} appears in multiple rooms",
                shift.index + 1,
            )));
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
        let present = &shift_facts.operator_names;
        for dependency in &plan.active_dependencies {
            if dependency
                .consumers
                .iter()
                .any(|consumer| present.contains(consumer.as_str()))
            {
                let missing: Vec<_> = dependency
                    .required
                    .iter()
                    .filter(|required| !present.contains(required.as_str()))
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

    if report.profile.is_single_shift() {
        if report.shifts.len() != 1
            || report.assignment_plans.len() != 1
            || report.teams.len() != 1
            || report.teams[0].label != TeamLabel::Alpha
        {
            return Err(Error::msg(
                "single-shift rotation requires exactly one owner, team, and shift",
            ));
        }
        let shift = &report.shifts[0];
        if shift.index != 0
            || shift.plan_index != 0
            || shift.active_teams.as_slice() != [TeamLabel::Alpha].as_slice()
            || shift.resting_team.is_some()
        {
            return Err(Error::msg(
                "single-shift rotation has inconsistent active/resting team state",
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_profile_team_membership(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
    facts: &FinalInvariantFacts<'_>,
) -> Result<()> {
    // 每个在岗普通成员必须恰好属于一个 Team；dorm_rest 引入、且不在任何
    // owner assignment 的临时宿管允许零标签（宿舍恢复元数据不新增 Team）。
    // 仅二班/深海启用：ABC/菲亚存在 shared 宿舍成员与菲亚事件覆盖，天然
    // 不属于 αβγ teams，不能套用该规则。
    if report.profile.is_two_team() {
        let fiammetta_targets = &facts.main_backup_24_24_fiammetta_targets;
        let team_by_name: HashMap<&str, Vec<TeamLabel>> = {
            let mut map: HashMap<&str, Vec<TeamLabel>> = HashMap::new();
            for team in &report.teams {
                for op in &team.operators {
                    map.entry(op.as_str()).or_default().push(team.label);
                }
            }
            map
        };
        for (shift_facts, shift) in facts.shifts.iter().zip(&report.shifts) {
            let dorm_names: HashSet<&str> = shift
                .dorm_rest
                .as_ref()
                .map(|rest| {
                    [
                        rest.target.as_str(),
                        rest.single_manager.as_str(),
                        rest.group_manager.as_str(),
                    ]
                    .into_iter()
                    .collect()
                })
                .unwrap_or_default();
            let fiammetta_dorm_action = shift.fiammetta.is_some()
                && facts.dorm_rooms.iter().any(|room| {
                    shift
                        .assignment
                        .operators_in(&room.id)
                        .iter()
                        .any(|operator| operator.name == FIAMMETTA_NAME)
                });
            for operator in &shift_facts.work_operators {
                let operator = operator.name.as_str();
                if super::super::dorm_finalizer::is_zero_mood_rest_facility_placement(
                    blueprint,
                    &report.assignment_plans,
                    &report.shifts,
                    &shift.assignment,
                    operator,
                ) {
                    continue;
                }
                let teams = team_by_name.get(operator).map(Vec::as_slice).unwrap_or(&[]);
                if operator == FIAMMETTA_NAME && fiammetta_dorm_action {
                    continue;
                }
                if fiammetta_targets.contains(operator) {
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
                        if !dorm_names.contains(operator) {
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
    facts: &FinalInvariantFacts<'_>,
) -> Result<()> {
    if report.profile.is_two_team() {
        let fiammetta_targets = &facts.main_backup_24_24_fiammetta_targets;
        for label in [TeamLabel::Alpha, TeamLabel::Beta] {
            if !report.teams.iter().any(|team| team.label == label) {
                return Err(Error::msg(format!(
                    "cannot evaluate work disjointness without {label:?} Team"
                )));
            }
        }
        let alpha_shift = report
            .shifts
            .first()
            .ok_or_else(|| Error::msg("cannot evaluate work disjointness without first shift"))?;
        let beta_shift = report
            .shifts
            .get(1)
            .ok_or_else(|| Error::msg("cannot evaluate work disjointness without second shift"))?;
        let alpha_work: HashSet<&str> = facts
            .shifts
            .first()
            .ok_or_else(|| Error::msg("cannot evaluate work disjointness without first shift"))?
            .work_names
            .iter()
            .copied()
            .filter(|name| {
                !super::super::dorm_finalizer::is_zero_mood_rest_facility_placement(
                    blueprint,
                    &report.assignment_plans,
                    &report.shifts,
                    &alpha_shift.assignment,
                    name,
                )
            })
            .collect();
        let beta_work: HashSet<&str> = facts
            .shifts
            .get(1)
            .ok_or_else(|| Error::msg("cannot evaluate work disjointness without second shift"))?
            .work_names
            .iter()
            .copied()
            .filter(|name| {
                !super::super::dorm_finalizer::is_zero_mood_rest_facility_placement(
                    blueprint,
                    &report.assignment_plans,
                    &report.shifts,
                    &beta_shift.assignment,
                    name,
                )
            })
            .collect();
        let overlap: HashSet<&str> = alpha_work.intersection(&beta_work).copied().collect();
        let allowed_overlap: HashSet<&str> = fiammetta_targets
            .intersection(&alpha_work)
            .filter(|operator| beta_work.contains(*operator))
            .copied()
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
