use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    ordinary_workplace, AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint,
    FacilityKind, RoomBlueprint, RoomId, RoomProduct,
};
use crate::mood::{resolve_mood_model, MoodModel};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::control_rotation::assert_final_control_rotation;
use super::super::cycle_mood::collect_cycle_mood_issue_with_model;
use super::super::fiammetta_events;
use super::super::rotation_types::{
    validate_rotation_duration_hours, TeamAssignment, TeamLabel, TeamRotationReport,
    TeamShiftResult, TimedRotationProfile,
};
use super::super::shift_bind::validate_final_bind_cycle;
use super::invariants_profile::*;
use super::invariants_trade_pair::*;
use super::*;

pub(super) struct ShiftInvariantFacts<'a> {
    pub(super) structural_violations: Vec<String>,
    pub(super) first_duplicate_room_operator: Option<&'a str>,
    pub(super) office_production_conflicts: Vec<String>,
    pub(super) operator_names: HashSet<&'a str>,
    pub(super) work_operators: Vec<AssignedOperator>,
    pub(super) work_names: HashSet<&'a str>,
    pub(super) dorm_names: HashSet<&'a str>,
}

impl<'a> ShiftInvariantFacts<'a> {
    fn new(blueprint: &'a BaseBlueprint, shift: &'a TeamShiftResult) -> Self {
        let structural_violations = shift.assignment.structural_violations(blueprint);
        let mut first_duplicate_room_operator = None;
        let mut operator_names = HashSet::new();
        let mut dorm_names = HashSet::new();
        for room in shift.assignment.iter_rooms() {
            let is_dorm = blueprint
                .room(&room.room_id)
                .is_some_and(|spec| spec.kind == FacilityKind::Dormitory);
            for operator in &room.operators {
                if !operator_names.insert(operator.name.as_str())
                    && first_duplicate_room_operator.is_none()
                {
                    first_duplicate_room_operator = Some(operator.name.as_str());
                }
                if is_dorm {
                    dorm_names.insert(operator.name.as_str());
                }
            }
        }
        let office_production_conflicts = office_assignment_conflicts(blueprint, &shift.assignment);
        let mut work_names = HashSet::new();
        let mut work_operators = Vec::new();
        for operator in shift.assignment.work_position_operators(blueprint) {
            if work_names.insert(operator.name.as_str()) {
                work_operators.push(operator.clone());
            }
        }
        Self {
            structural_violations,
            first_duplicate_room_operator,
            office_production_conflicts,
            operator_names,
            work_operators,
            work_names,
            dorm_names,
        }
    }
}

pub(super) struct FinalInvariantFacts<'a> {
    pub(super) cycle_hours: std::result::Result<f64, String>,
    pub(super) fiammetta_targets: HashSet<&'a str>,
    pub(super) main_backup_24_24_fiammetta_targets: HashSet<&'a str>,
    pub(super) dorm_rooms: Vec<&'a RoomBlueprint>,
    pub(super) factory_rooms: Vec<&'a RoomBlueprint>,
    pub(super) trade_rooms: Vec<&'a RoomBlueprint>,
    pub(super) office_rooms: Vec<&'a RoomBlueprint>,
    pub(super) meeting_rooms: Vec<&'a RoomBlueprint>,
    pub(super) control_capacity: usize,
    pub(super) all_operator_names: HashSet<&'a str>,
    pub(super) shifts: Vec<ShiftInvariantFacts<'a>>,
    pub(super) ordinary_rest_by_shift: Vec<Vec<AssignedOperator>>,
    pub(super) cycle_rest_warnings: Vec<String>,
}

impl<'a> FinalInvariantFacts<'a> {
    fn new(blueprint: &'a BaseBlueprint, report: &'a TeamRotationReport) -> Self {
        let cycle_hours = validate_rotation_duration_hours(
            report.shifts.iter().map(|shift| shift.duration_hours),
        )
        .map_err(|error| error.to_string());
        let mut dorm_rooms = Vec::new();
        let mut factory_rooms = Vec::new();
        let mut trade_rooms = Vec::new();
        let mut office_rooms = Vec::new();
        let mut meeting_rooms = Vec::new();
        let mut control_capacity = None;
        for room in &blueprint.rooms {
            match room.kind {
                FacilityKind::Dormitory => dorm_rooms.push(room),
                FacilityKind::Factory => factory_rooms.push(room),
                FacilityKind::TradePost => trade_rooms.push(room),
                FacilityKind::Office => office_rooms.push(room),
                FacilityKind::MeetingRoom => meeting_rooms.push(room),
                FacilityKind::ControlCenter => {
                    if control_capacity.is_none() {
                        control_capacity = Some(room.operator_capacity());
                    }
                }
                _ => {}
            }
        }
        let control_capacity = control_capacity.unwrap_or(0);
        let fiammetta_targets: HashSet<&'a str> = report
            .shifts
            .iter()
            .filter_map(|shift| {
                shift
                    .fiammetta
                    .as_ref()
                    .map(|action| action.target.as_str())
            })
            .collect();
        let main_backup_24_24_fiammetta_targets =
            if report.profile == TimedRotationProfile::MainBackup24_24 {
                fiammetta_targets.clone()
            } else {
                HashSet::new()
            };
        let shifts: Vec<_> = report
            .shifts
            .iter()
            .map(|shift| ShiftInvariantFacts::new(blueprint, shift))
            .collect();
        let all_operator_names: HashSet<&'a str> = shifts
            .iter()
            .flat_map(|shift| shift.operator_names.iter().copied())
            .collect();
        let zero_mood_protected =
            super::super::dorm_finalizer::zero_mood_protected_names(&report.shifts);
        let ordinary_rest_by_shift = if shifts.is_empty() {
            Vec::new()
        } else {
            (0..shifts.len())
                .map(|index| {
                    let previous = (index + shifts.len() - 1) % shifts.len();
                    shifts[previous]
                        .work_operators
                        .iter()
                        .filter(|operator| {
                            !shifts[index].work_names.contains(operator.name.as_str())
                                && !zero_mood_protected.contains(operator.name.as_str())
                        })
                        .cloned()
                        .collect()
                })
                .collect()
        };
        let cycle_rest_warnings = rotation_cycle_rest_warnings(blueprint, report);
        Self {
            cycle_hours,
            fiammetta_targets,
            main_backup_24_24_fiammetta_targets,
            dorm_rooms,
            factory_rooms,
            trade_rooms,
            office_rooms,
            meeting_rooms,
            control_capacity,
            all_operator_names,
            shifts,
            ordinary_rest_by_shift,
            cycle_rest_warnings,
        }
    }
}

pub fn assert_final_rotation_invariants(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
) -> Result<()> {
    if report.profile == TimedRotationProfile::FiammettaWitch12_12 {
        return Err(Error::msg(
            "assert-invariants unsupported rotation profile fiammetta_witch_12_12: this product mode was removed",
        ));
    }
    let initial_mood = report.auxiliary_initial_mood;
    assert_final_rotation_invariants_with_mood(
        blueprint,
        operbox,
        instances,
        table,
        report,
        initial_mood,
        None,
        &crate::cancel::CancelToken::none(),
    )
}

pub fn assert_final_rotation_invariants_for_request(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    fiammetta_enable: bool,
) -> Result<()> {
    assert_final_rotation_invariants_for_request_with_cancel(
        blueprint,
        operbox,
        instances,
        table,
        report,
        fiammetta_enable,
        &crate::cancel::CancelToken::none(),
    )
}

pub fn assert_final_rotation_invariants_for_request_with_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    fiammetta_enable: bool,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    assert_final_rotation_invariants_for_request_with_model_and_cancel(
        blueprint,
        operbox,
        instances,
        table,
        report,
        fiammetta_enable,
        None,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assert_final_rotation_invariants_for_request_with_model_and_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    fiammetta_enable: bool,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    cancel.check()?;
    if report.profile == TimedRotationProfile::FiammettaWitch12_12 {
        return Err(Error::msg(
            "assert-invariants unsupported rotation profile fiammetta_witch_12_12: this product mode was removed",
        ));
    }
    if let Some(model) = mood_model {
        model.validate()?;
    }
    let initial_mood = report.auxiliary_initial_mood;
    assert_final_rotation_invariants_with_mood_and_model(
        blueprint,
        operbox,
        instances,
        table,
        report,
        initial_mood,
        Some(fiammetta_enable),
        mood_model,
        cancel,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationIssue {
    pub rule: &'static str,
    pub message: String,
}

/// Terminal checks read the completed state. Product warnings and explicit
/// acceptance consume the same facts; each independent rule is evaluated.
pub fn collect_final_rotation_issues(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    initial_mood: f64,
    fiammetta_enable: Option<bool>,
    cancel: &crate::cancel::CancelToken,
) -> Result<Vec<RotationIssue>> {
    collect_final_rotation_issues_with_model(
        blueprint,
        operbox,
        instances,
        table,
        report,
        initial_mood,
        fiammetta_enable,
        None,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_final_rotation_issues_with_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    initial_mood: f64,
    fiammetta_enable: Option<bool>,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<Vec<RotationIssue>> {
    cancel.check()?;
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
    crate::support_facility::ensure_default_registry_loaded()?;
    if let Some(model) = mood_model {
        model.validate()?;
    }
    let mood_model = resolve_mood_model(mood_model)?;
    if !initial_mood.is_finite() {
        return Err(Error::msg(format!(
            "non-finite rotation auxiliary_initial_mood: {initial_mood}"
        )));
    }
    let mut issues = Vec::new();
    let facts = FinalInvariantFacts::new(blueprint, report);
    macro_rules! check {
        ($name:literal, $body:block) => {
            match (|| -> Result<()> {
                $body;
                Ok(())
            })() {
                Ok(()) => {}
                Err(
                    error @ (Error::Cancelled
                    | Error::Io(_)
                    | Error::Json(_)
                    | Error::Csv(_)
                    | Error::Unsupported(_)),
                ) => return Err(error),
                Err(error) => {
                    issues.push(RotationIssue {
                        rule: $name,
                        message: error.to_string(),
                    });
                }
            }
        };
    }
    check!("rotation_duration_input", {
        facts
            .cycle_hours
            .as_ref()
            .map_err(|msg| Error::msg(msg.clone()))?;
    });
    check!("structure", {
        if report.profile.is_ordinary_abc()
            || report.profile == TimedRotationProfile::Fiammetta8_8_4_4
        {
            validate_rotation_shift_structure_from_facts(&facts, &report.shifts)?;
        } else {
            validate_profile_structure(blueprint, report, &facts)?;
        }
    });
    check!("profile_team_membership", {
        validate_profile_team_membership(blueprint, report, &facts)?;
    });
    check!("profile_work_disjoint", {
        validate_profile_work_disjoint(blueprint, report, &facts)?;
    });
    check!("abyssal_structure", {
        validate_abyssal_profile_structure(blueprint, instances, report)?;
    });
    for (pos, shift) in report.shifts.iter().enumerate() {
        cancel.check()?;
        let shift_facts = &facts.shifts[pos];
        check!("assignment_structure", {
            if !shift_facts.structural_violations.is_empty() {
                return Err(Error::msg(format!(
                    "shift {}: {}",
                    shift.index + 1,
                    shift_facts.structural_violations.join("; ")
                )));
            }
        });
        check!("plan_anchors", {
            if let Some(issue) = collect_shift_plan_anchor_issues(
                blueprint,
                report.profile,
                &report.teams,
                &report.assignment_plans,
                &facts.fiammetta_targets,
                &facts.trade_rooms,
                &facts.dorm_rooms,
                shift,
            )
            .into_iter()
            .next()
            {
                return Err(Error::msg(issue.into_message()));
            }
        });
    }
    check!("team_roster", {
        let mut owners: HashMap<&str, Vec<TeamLabel>> = HashMap::new();
        for team in &report.teams {
            let mut names = HashSet::new();
            for name in &team.operators {
                if !names.insert(name) {
                    return Err(Error::msg(format!(
                        "team {:?} has duplicate member {name}",
                        team.label
                    )));
                }
                owners.entry(name).or_default().push(team.label);
            }
        }
        for (name, teams) in owners {
            let action_target = facts.fiammetta_targets.contains(name);
            if teams.len() > 1 && !action_target {
                return Err(Error::msg(format!(
                    "operator {name} belongs to multiple teams without an accepted recovery action"
                )));
            }
        }
        if report.profile.is_two_team() {
            let present = &facts.all_operator_names;
            for team in &report.teams {
                let mut names = HashSet::new();
                for name in &team.operators {
                    if !names.insert(name) || !present.contains(name.as_str()) {
                        return Err(Error::msg(format!(
                            "team {:?} has duplicate or absent member {name}",
                            team.label
                        )));
                    }
                }
            }
        }
    });
    if let Some(message) = collect_cycle_mood_issue_with_model(
        blueprint,
        instances,
        table,
        report,
        initial_mood,
        Some(mood_model),
    )? {
        issues.push(RotationIssue {
            rule: "rotation_cycle_mood",
            message,
        });
    }
    check!("originium", {
        assert_final_originium_pair(blueprint, operbox, report)?;
    });
    check!("bind", {
        validate_final_bind_cycle(blueprint, report)
            .map_err(|error| Error::msg(format!("assert-invariants {error}")))?;
    });
    check!("fiammetta_enabled", {
        if fiammetta_enable == Some(false) {
            if let Some((shift_index, action)) =
                report.shifts.iter().enumerate().find_map(|(index, shift)| {
                    shift.fiammetta.as_ref().map(|action| (index, action))
                })
            {
                return Err(Error::msg(format!(
                "assert-invariants fiammetta_disabled failed in shift {}: action for {} is present while disabled",
                shift_index + 1,
                action.target
            )));
            }
        }
    });
    check!("action_policy", {
        validate_fiammetta_action_policy(report.profile, &report.shifts)
            .map_err(|error| Error::msg(format!("assert-invariants {error}")))?;
    });
    match fiammetta_events::validate_actions(
        &report.shifts,
        mood_model,
        blueprint,
        instances,
        table,
        initial_mood,
    ) {
        Ok(()) => {}
        Err(Error::ScheduleQuality(message)) => issues.push(RotationIssue {
            rule: "action_ready",
            message: format!("assert-invariants {message}"),
        }),
        Err(error) => return Err(error),
    }
    check!("control", {
        assert_final_control_rotation(blueprint, operbox, instances, report)?;
    });
    issues.extend(
        super::super::control_rotation::collect_control_mood_mapping_issues(
            blueprint,
            instances,
            table,
            report,
            Some(mood_model),
        )?,
    );
    if report.profile == TimedRotationProfile::MainBackup24_24 {
        match assert_main_backup_24_24_final_state(
            blueprint, instances, table, report, &facts, mood_model,
        ) {
            Ok(()) => {}
            Err(Error::ScheduleQuality(message)) => issues.push(RotationIssue {
                rule: "main_24",
                message,
            }),
            Err(error) => return Err(error),
        }
    }
    let trade_final_facts = prepare_rotation_trade_final_facts(
        blueprint,
        instances,
        table,
        report,
        mood_model.mood_cap,
    )?;
    check!("trade", {
        assert_rotation_trade_final_efficiency_from_facts(
            blueprint,
            report,
            &facts,
            &trade_final_facts,
        )?;
    });
    check!("support", {
        crate::layout::assert_support_combination_policy(&report.assignment_plans, &report.shifts)?;
    });
    issues.extend(collect_recycle_rotation_issues(
        blueprint, operbox, instances, table, report,
    )?);
    if let Some(issue) = collect_auxiliary_shift_budget_issue(
        blueprint, operbox, instances, table, report, &facts, mood_model,
    )? {
        issues.push(issue);
    }
    check!("ordinary_admission", {
        for shift in &report.shifts {
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::msg("assert-invariants ordinary_fallback_admission failed: missing Plan")
                })?;
            let admitted = operbox.with_roster_eta_with_model(
                blueprint,
                instances,
                shift.assignment.work_hours.unwrap_or(shift.duration_hours),
                Some(mood_model),
            )?;
            for anchor in &plan.anchors {
                if shift
                    .assignment
                    .room_of_operator(&anchor.operator)
                    .is_some_and(|room| {
                        blueprint.room(&room.room_id).is_some_and(|spec| {
                            !admitted.admits_facility(&anchor.operator, spec.kind)
                        })
                    })
                {
                    return Err(Error::msg(format!(
                        "assert-invariants initial_eta_plan_admission failed in shift {} for {}",
                        shift.index + 1,
                        anchor.operator
                    )));
                }
            }
            let mut names = HashSet::new();
            for room in shift.assignment.iter_rooms() {
                for operator in &room.operators {
                    if !names.insert(operator.name.as_str()) {
                        return Err(Error::msg(format!(
                        "assert-invariants ordinary_fallback_admission failed: duplicate {} in shift {}",
                        operator.name, shift.index + 1,
                    )));
                    }
                }
                if !blueprint
                    .room(&room.room_id)
                    .is_some_and(|room| ordinary_workplace(room.kind))
                {
                    continue;
                }
                for operator in &room.operators {
                    let progress = operbox.progress_of(&operator.name);
                    if progress.is_none_or(|progress| {
                        progress.elite != operator.elite
                            || (operator.level != 0 && progress.level != operator.level)
                            || (operator.rarity != 0 && progress.rarity != operator.rarity)
                    }) || plan.excluded_operators.contains(&operator.name)
                    {
                        return Err(Error::msg(format!(
                        "assert-invariants ordinary_fallback_admission failed: invalid workplace member {} in shift {}",
                        operator.name, shift.index + 1,
                    )));
                    }
                }
            }
        }
    });
    check!("inactive_perception_consumer", {
        for shift in &report.shifts {
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::msg(
                        "assert-invariants inactive_perception_consumer failed: missing Plan",
                    )
                })?;
            if shift_allows_perception_consumers(
                blueprint,
                operbox,
                instances,
                table,
                plan,
                &report.teams,
                &report.shifts,
                shift,
                initial_mood,
            ) {
                continue;
            }
            for room in shift.assignment.iter_rooms() {
                if blueprint
                    .room(&room.room_id)
                    .is_none_or(|spec| spec.kind == FacilityKind::Dormitory)
                {
                    continue;
                }
                for operator in &room.operators {
                    if crate::layout::deferred_support::is_perception_consumer_operator(
                        &operator.name,
                    ) && !plan.has_anchor(&operator.name)
                    {
                        return Err(Error::msg(format!(
                            "assert-invariants inactive_perception_consumer failed in shift {} room {}: {} placed while perception inactive",
                            shift.index + 1,
                            room.room_id.0,
                            operator.name
                        )));
                    }
                }
            }
        }
    });
    let mut ordinary_complete_issue: Option<String> = None;
    for index in 0..report.shifts.len() {
        cancel.check()?;
        if report
            .assignment_plans
            .get(report.shifts[index].plan_index)
            .is_none()
        {
            if ordinary_complete_issue.is_none() {
                ordinary_complete_issue =
                    Some("ordinary_fallback_admission: missing owning Plan".to_string());
            }
            continue;
        }
        match rotation_vacancy_commit_with_model(
            blueprint,
            operbox,
            instances,
            table,
            report,
            index,
            Some(mood_model),
            cancel,
        ) {
            Ok(Some(commit)) => {
                if ordinary_complete_issue.is_none() {
                    let room = &commit.placements[0].0;
                    ordinary_complete_issue = Some(format!(
                        "assert-invariants ordinary_fallback_complete failed in shift {} room {}: a legal vacancy remained after completion",
                        index + 1,
                        room.0
                    ));
                }
            }
            Ok(None) => {}
            Err(Error::NoCandidate(message)) => {
                if ordinary_complete_issue.is_none() {
                    ordinary_complete_issue = Some(message);
                }
            }
            Err(error) => return Err(error),
        }
    }
    check!("ordinary_complete", {
        if let Some(message) = ordinary_complete_issue {
            return Err(Error::msg(message));
        }
    });
    check!("diagnostics", {
        let expected_rest_warnings = &facts.cycle_rest_warnings;
        let actual_rest_warnings: Vec<_> = report
            .warnings
            .iter()
            .filter(|warning| warning.starts_with(CYCLE_REST_WARNING_PREFIX))
            .collect();
        if actual_rest_warnings != expected_rest_warnings.iter().collect::<Vec<_>>() {
            return Err(Error::msg(format!(
            "assert-invariants rotation_cycle_rest_diagnostics failed: report={actual_rest_warnings:?} expected={expected_rest_warnings:?}"
        )));
        }
    });
    check!("zero_mood_not_in_dorm", {
        let zero_mood_protected =
            super::super::dorm_finalizer::zero_mood_protected_names(&report.shifts);
        for (index, shift_facts) in facts.shifts.iter().enumerate() {
            for name in &zero_mood_protected {
                if shift_facts.dorm_names.contains(name.as_str()) {
                    return Err(Error::msg(format!(
                        "assert-invariants zero_mood_not_in_dorm failed in shift {}: {name} has work_mood=0 and must never enter a dormitory",
                        index + 1
                    )));
                }
            }
        }
    });
    check!("dorm_autofill", {
        let total_dorm_capacity: usize = facts
            .dorm_rooms
            .iter()
            .map(|room| room.dorm_bed_count().max(1) as usize)
            .sum();
        for (index, shift) in report.shifts.iter().enumerate() {
            let shift_facts = &facts.shifts[index];
            let ordinary_names: HashSet<&str> = facts.ordinary_rest_by_shift[index]
                .iter()
                .map(|operator| operator.name.as_str())
                .collect();
            for name in &shift.assignment.dorm_ordinary_rest_names {
                if !ordinary_names.contains(name.as_str())
                    || !shift_facts.dorm_names.contains(name.as_str())
                {
                    return Err(Error::msg(format!(
                        "assert-invariants dorm_ordinary_rest_provenance failed in shift {}: {name}",
                        index + 1
                    )));
                }
            }
            let expected = facts.ordinary_rest_by_shift[index]
                .iter()
                .any(|operator| !shift_facts.dorm_names.contains(operator.name.as_str()));
            if shift.assignment.dorm_autofill != expected {
                return Err(Error::msg(format!(
                    "assert-invariants dorm_autofill failed in shift {}: report={} expected={expected}",
                    index + 1, shift.assignment.dorm_autofill
                )));
            }
            if total_dorm_capacity > 0 && expected {
                let dorm_occupied: usize = facts
                    .dorm_rooms
                    .iter()
                    .map(|room| shift.assignment.operators_in(&room.id).len())
                    .sum();
                if dorm_occupied != total_dorm_capacity {
                    return Err(Error::msg(format!(
                        "assert-invariants dorm_overflow_fill failed in shift {}: occupied={} capacity={total_dorm_capacity}",
                        index + 1, dorm_occupied
                    )));
                }
            }
        }
    });
    check!("warning_completeness", {
        let recomputed_dorms =
            super::super::dorm_finalizer::recompute_dorm_plans_with_ordinary_rest(
                blueprint,
                operbox,
                &report.shifts,
                &facts.ordinary_rest_by_shift,
            )?;
        for (index, (shift, recomputed)) in report.shifts.iter().zip(&recomputed_dorms).enumerate()
        {
            if recomputed.placed_ordinary_names != shift.assignment.dorm_ordinary_rest_names
                || recomputed.warning.is_some() != shift.assignment.dorm_autofill
            {
                return Err(Error::msg(format!(
                    "assert-invariants dorm_plan_idempotency failed in shift {}",
                    index + 1
                )));
            }
        }
        let expected_dorm_warnings: Vec<String> = recomputed_dorms
            .into_iter()
            .filter_map(|plan| plan.warning)
            .map(super::super::dorm_finalizer::render_warning)
            .collect();
        let mut expected_warnings = rotation_shortfall_warnings(blueprint, &report.shifts);
        expected_warnings.extend(expected_dorm_warnings);
        expected_warnings.extend(facts.cycle_rest_warnings.iter().cloned());
        let actual_warnings: Vec<_> = report
            .warnings
            .iter()
            .filter(|warning| {
                !warning.starts_with(FINAL_INVARIANT_WARNING_PREFIX)
                    && !warning.starts_with("rotation_construction:")
            })
            .collect();
        if actual_warnings != expected_warnings.iter().collect::<Vec<_>>() {
            return Err(Error::msg(format!(
            "assert-invariants rotation_warnings_complete failed: report={actual_warnings:?} expected={expected_warnings:?}"
        )));
        }
    });
    check!("weighting", {
        let _cycle_hours = *facts
            .cycle_hours
            .as_ref()
            .map_err(|msg| Error::msg(msg.clone()))?;
        let all_shift_hours: Vec<f64> = report
            .shifts
            .iter()
            .map(|shift| shift.duration_hours)
            .collect();
        for shift in &report.shifts {
            let scores = &shift.efficiencies;
            let trade =
                scores.try_weighted_trade_for_shifts(shift.duration_hours, &all_shift_hours)?;
            let manufacture = scores
                .try_weighted_manufacture_for_shifts(shift.duration_hours, &all_shift_hours)?;
            let power =
                scores.try_weighted_power_for_shifts(shift.duration_hours, &all_shift_hours)?;
            check!("shift_weighting", {
                if (
                    shift.weighted_trade,
                    shift.weighted_manufacture,
                    shift.weighted_power,
                ) != (trade, manufacture, power)
                {
                    return Err(Error::msg(format!(
                        "assert-invariants rotation_cycle_weighting failed in shift {}",
                        shift.index + 1
                    )));
                }
            });
        }
        let (expected_trade, expected_manufacture, expected_power) =
            crate::schedule::try_cycle_weighted_totals(
                report
                    .shifts
                    .iter()
                    .map(|shift| (shift.duration_hours, &shift.efficiencies)),
                None,
            )?;
        if (
            report.daily.trade,
            report.daily.manufacture,
            report.daily.power,
        ) != (expected_trade, expected_manufacture, expected_power)
        {
            return Err(Error::msg(
                "assert-invariants rotation_cycle_weighting failed in daily totals",
            ));
        }
    });
    let unresolved_trade_refs = table.validate_operator_refs(instances);
    if !unresolved_trade_refs.is_empty() {
        return Err(Error::msg(format!(
            "assert-invariants runtime_trade_skill_refs_resolve failed:\n{}",
            unresolved_trade_refs.join("\n")
        )));
    }
    super::invariants_rules::collect_mechanism_issues(
        blueprint,
        operbox,
        instances,
        table,
        report,
        &facts,
        mood_model,
        cancel,
        &mut issues,
    )?;
    Ok(issues)
}

pub(super) fn assert_final_rotation_invariants_with_mood(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    initial_mood: f64,
    fiammetta_enable: Option<bool>,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    assert_final_rotation_invariants_with_mood_and_model(
        blueprint,
        operbox,
        instances,
        table,
        report,
        initial_mood,
        fiammetta_enable,
        None,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assert_final_rotation_invariants_with_mood_and_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    initial_mood: f64,
    fiammetta_enable: Option<bool>,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    let issues = collect_final_rotation_issues_with_model(
        blueprint,
        operbox,
        instances,
        table,
        report,
        initial_mood,
        fiammetta_enable,
        mood_model,
        cancel,
    )?;
    let expected_mood_warnings: Vec<_> = issues
        .iter()
        .filter(|issue| issue.rule == "rotation_cycle_mood")
        .map(|issue| {
            format!(
                "{FINAL_INVARIANT_WARNING_PREFIX} {}: {}",
                issue.rule, issue.message
            )
        })
        .collect();
    let actual_mood_warnings: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| {
            warning.starts_with(&format!(
                "{FINAL_INVARIANT_WARNING_PREFIX} rotation_cycle_mood:"
            ))
        })
        .cloned()
        .collect();
    if actual_mood_warnings != expected_mood_warnings {
        return Err(Error::msg(
            "assert-invariants rotation_mood_diagnostics failed",
        ));
    }
    let assignment_issues: Vec<_> = issues
        .iter()
        .filter(|issue| issue.rule != "rotation_cycle_mood")
        .collect();
    if assignment_issues.is_empty() {
        Ok(())
    } else {
        Err(Error::msg(
            assignment_issues
                .iter()
                .map(|issue| format!("assert-invariants {}: {}", issue.rule, issue.message))
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }
}

pub(crate) fn assert_assignment_identity(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
) -> Result<()> {
    let violations = assignment.structural_violations(blueprint);
    if !violations.is_empty() {
        return Err(Error::msg(format!(
            "assert-invariants assignment_structure failed: {}",
            violations.join("; ")
        )));
    }
    for room in assignment.iter_rooms() {
        for operator in &room.operators {
            let progress = operbox.progress_of(&operator.name);
            if progress.is_none_or(|progress| {
                progress.elite != operator.elite
                    || (operator.level != 0 && progress.level != operator.level)
                    || (operator.rarity != 0 && progress.rarity != operator.rarity)
            }) || plan.excluded_operators.contains(&operator.name)
            {
                return Err(Error::msg(format!(
                    "assert-invariants ordinary_fallback_admission failed: invalid member {}",
                    operator.name
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct MissingPlanAnchor {
    pub(super) shift_index: usize,
    pub(super) room_id: RoomId,
    pub(super) operator: String,
}

enum ShiftPlanAnchorIssue {
    Structural(String),
    Missing {
        anchor: MissingPlanAnchor,
        message: String,
    },
}

impl ShiftPlanAnchorIssue {
    fn into_message(self) -> String {
        match self {
            Self::Structural(message) | Self::Missing { message, .. } => message,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_shift_plan_anchor_issues(
    blueprint: &BaseBlueprint,
    profile: TimedRotationProfile,
    teams: &[TeamAssignment],
    assignment_plans: &[AssignmentPlan],
    fiammetta_targets: &HashSet<&str>,
    trade_rooms: &[&RoomBlueprint],
    dorm_rooms: &[&RoomBlueprint],
    shift: &TeamShiftResult,
) -> Vec<ShiftPlanAnchorIssue> {
    let mut issues = Vec::new();
    let abc_profile =
        profile.is_ordinary_abc() || profile == TimedRotationProfile::Fiammetta8_8_4_4;
    let Some(plan) = assignment_plans.get(shift.plan_index) else {
        issues.push(ShiftPlanAnchorIssue::Structural(format!(
            "shift {}: cannot evaluate anchors without Plan",
            shift.index + 1
        )));
        return issues;
    };
    for anchor in &plan.anchors {
        let Some(original_room) = &anchor.room_id else {
            issues.push(ShiftPlanAnchorIssue::Structural(
                "anchor has unresolved room".to_string(),
            ));
            continue;
        };
        let room_id = shift
            .assignment
            .rotation_room_moves
            .get(original_room)
            .unwrap_or(original_room);
        if !rooms_compatible_for_swap(blueprint, original_room, room_id, anchor.facility) {
            issues.push(ShiftPlanAnchorIssue::Structural(
                "anchor room move is incompatible with its original placement".to_string(),
            ));
            continue;
        }
        let gamma_trade_anchor = abc_profile
            && anchor.facility == FacilityKind::TradePost
            && fiammetta_targets.contains(anchor.operator.as_str())
            && shift.active_teams.contains(&TeamLabel::Gamma)
            && teams.iter().any(|team| {
                team.label == TeamLabel::Gamma && team.operators.contains(&anchor.operator)
            })
            && {
                let mut peak_teams = teams
                    .iter()
                    .filter(|team| {
                        matches!(team.label, TeamLabel::Alpha | TeamLabel::Beta)
                            && team.operators.contains(&anchor.operator)
                    })
                    .peekable();
                peak_teams.peek().is_some()
                    && peak_teams.all(|team| !shift.active_teams.contains(&team.label))
            };
        if gamma_trade_anchor {
            if !trade_rooms.iter().any(|room| {
                anchor.trade_order.is_none_or(|required| {
                    matches!(room.product, Some(RoomProduct::Trade { order }) if order == required)
                }) && shift
                    .assignment
                    .operators_in(&room.id)
                    .iter()
                    .any(|op| op.name == anchor.operator)
            }) {
                issues.push(ShiftPlanAnchorIssue::Missing {
                    anchor: MissingPlanAnchor {
                        shift_index: shift.index,
                        room_id: room_id.clone(),
                        operator: anchor.operator.clone(),
                    },
                    message: format!(
                        "shift {}: required {} missing from TradePost with order requirement {:?}",
                        shift.index + 1,
                        anchor.operator,
                        anchor.trade_order
                    ),
                });
            }
            continue;
        }
        let active = !abc_profile
            || teams.iter().any(|team| {
                shift.active_teams.contains(&team.label)
                    && team.operators.contains(&anchor.operator)
            })
            || !teams
                .iter()
                .any(|team| team.operators.contains(&anchor.operator));
        if active
            && !if anchor.facility == FacilityKind::Dormitory {
                dorm_rooms.iter().any(|room| {
                    shift
                        .assignment
                        .operators_in(&room.id)
                        .iter()
                        .any(|op| op.name == anchor.operator)
                })
            } else {
                shift
                    .assignment
                    .operators_in(room_id)
                    .iter()
                    .any(|op| op.name == anchor.operator)
            }
        {
            issues.push(ShiftPlanAnchorIssue::Missing {
                anchor: MissingPlanAnchor {
                    shift_index: shift.index,
                    room_id: room_id.clone(),
                    operator: anchor.operator.clone(),
                },
                message: format!(
                    "shift {}: required {} missing from {}",
                    shift.index + 1,
                    anchor.operator,
                    room_id.0
                ),
            });
        }
    }
    issues
}

pub(super) fn collect_missing_plan_anchors(
    blueprint: &BaseBlueprint,
    profile: TimedRotationProfile,
    teams: &[TeamAssignment],
    assignment_plans: &[AssignmentPlan],
    shifts: &[TeamShiftResult],
) -> Result<HashSet<MissingPlanAnchor>> {
    let fiammetta_targets: HashSet<&str> = shifts
        .iter()
        .filter_map(|shift| {
            shift
                .fiammetta
                .as_ref()
                .map(|action| action.target.as_str())
        })
        .collect();
    let mut dorm_rooms = Vec::new();
    let mut trade_rooms = Vec::new();
    for room in &blueprint.rooms {
        match room.kind {
            FacilityKind::Dormitory => dorm_rooms.push(room),
            FacilityKind::TradePost => trade_rooms.push(room),
            _ => {}
        }
    }
    let mut missing = HashSet::new();
    for shift in shifts {
        for issue in collect_shift_plan_anchor_issues(
            blueprint,
            profile,
            teams,
            assignment_plans,
            &fiammetta_targets,
            &trade_rooms,
            &dorm_rooms,
            shift,
        ) {
            match issue {
                ShiftPlanAnchorIssue::Structural(message) => return Err(Error::msg(message)),
                ShiftPlanAnchorIssue::Missing { anchor, .. } => {
                    missing.insert(anchor);
                }
            }
        }
    }
    Ok(missing)
}
