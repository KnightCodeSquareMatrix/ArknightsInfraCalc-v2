use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    ordinary_workplace, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind,
};
use crate::mood::default_mood_model;
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::control_rotation::assert_final_control_rotation;
use super::super::cycle_mood::validate_cycle_mood;
use super::super::fiammetta_events;
use super::super::rotation_types::{
    validate_rotation_duration_hours, DailyTotals, TeamLabel, TeamRotationReport,
    TimedRotationProfile,
};
use super::super::shift_bind::validate_final_bind_cycle;
use super::*;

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
    assert_final_rotation_invariants_with_mood(
        blueprint, operbox, instances, table, report, 24.0, None,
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
    if report.profile == TimedRotationProfile::FiammettaWitch12_12 {
        return Err(Error::msg(
            "assert-invariants unsupported rotation profile fiammetta_witch_12_12: this product mode was removed",
        ));
    }
    assert_final_rotation_invariants_with_mood(
        blueprint,
        operbox,
        instances,
        table,
        report,
        24.0,
        Some(fiammetta_enable),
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
) -> Vec<RotationIssue> {
    let mut issues = Vec::new();
    macro_rules! check {
        ($name:literal, $body:block) => {
            if let Err(error) = (|| -> Result<()> {
                $body;
                Ok(())
            })() {
                issues.push(RotationIssue {
                    rule: $name,
                    message: error.to_string(),
                });
            }
        };
    }
    check!("rotation_duration_input", {
        validate_rotation_duration_hours(report.shifts.iter().map(|shift| shift.duration_hours))?;
    });
    check!("structure", {
        if report.profile.is_ordinary_abc()
            || report.profile == TimedRotationProfile::Fiammetta8_8_4_4
        {
            validate_final_rotation_invariants(blueprint, &report.shifts, &[], &[])?;
        } else {
            validate_profile_structure(blueprint, report)?;
        }
    });
    check!("profile_team_membership", {
        validate_profile_team_membership(blueprint, report)?;
    });
    check!("profile_work_disjoint", {
        validate_profile_work_disjoint(blueprint, report)?;
    });
    check!("abyssal_structure", {
        validate_abyssal_profile_structure(blueprint, instances, report)?;
    });
    for shift in &report.shifts {
        check!("assignment_structure", {
            let violations = shift.assignment.structural_violations(blueprint);
            if !violations.is_empty() {
                return Err(Error::msg(format!(
                    "shift {}: {}",
                    shift.index + 1,
                    violations.join("; ")
                )));
            }
        });
        check!("plan_anchors", {
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::msg(format!(
                        "shift {}: cannot evaluate anchors without Plan",
                        shift.index + 1
                    ))
                })?;
            for anchor in &plan.anchors {
                let Some(original_room) = &anchor.room_id else {
                    return Err(Error::msg("anchor has unresolved room"));
                };
                let room_id = shift
                    .assignment
                    .rotation_room_moves
                    .get(original_room)
                    .unwrap_or(original_room);
                if !rooms_compatible_for_swap(blueprint, original_room, room_id, anchor.facility) {
                    return Err(Error::msg(
                        "anchor room move is incompatible with its original placement",
                    ));
                }
                let active = !report.profile.is_ordinary_abc()
                    && report.profile != TimedRotationProfile::Fiammetta8_8_4_4
                    || report.teams.iter().any(|team| {
                        shift.active_teams.contains(&team.label)
                            && team.operators.contains(&anchor.operator)
                    })
                    || !report
                        .teams
                        .iter()
                        .any(|team| team.operators.contains(&anchor.operator));
                if active
                    && !if anchor.facility == FacilityKind::Dormitory {
                        blueprint
                            .rooms_of(FacilityKind::Dormitory)
                            .iter()
                            .any(|room| {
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
                    return Err(Error::msg(format!(
                        "shift {}: required {} missing from {}",
                        shift.index + 1,
                        anchor.operator,
                        room_id.0
                    )));
                }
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
            let action_target = report.shifts.iter().any(|shift| {
                shift
                    .fiammetta
                    .as_ref()
                    .is_some_and(|action| action.target == name)
            });
            if teams.len() > 1 && !action_target {
                return Err(Error::msg(format!(
                    "operator {name} belongs to multiple teams without an accepted recovery action"
                )));
            }
        }
        if report.profile.is_two_team() {
            let present: HashSet<_> = report
                .shifts
                .iter()
                .flat_map(|shift| shift.assignment.operator_names())
                .collect();
            for team in &report.teams {
                let mut names = HashSet::new();
                for name in &team.operators {
                    if !names.insert(name) || !present.contains(name) {
                        return Err(Error::msg(format!(
                            "team {:?} has duplicate or absent member {name}",
                            team.label
                        )));
                    }
                }
            }
        }
    });
    check!("rotation_cycle_mood", {
        validate_cycle_mood(blueprint, instances, report, initial_mood)?;
    });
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
    check!("action_ready", {
        let mood_model = default_mood_model()?;
        fiammetta_events::validate_actions(&report.shifts, &mood_model, blueprint, instances)
            .map_err(|error| Error::msg(format!("assert-invariants {error}")))?;
    });
    check!("control", {
        assert_final_control_rotation(blueprint, operbox, instances, report)?;
    });
    issues.extend(
        super::super::control_rotation::collect_control_mood_mapping_issues(
            blueprint, instances, table, report,
        ),
    );
    check!("main_24", {
        if report.profile == TimedRotationProfile::MainBackup24_24 {
            assert_main_backup_24_24_final_state(blueprint, instances, report)?;
        }
    });
    check!("trade", {
        assert_rotation_trade_final_efficiency(blueprint, operbox, instances, table, report)?;
    });
    check!("support", {
        crate::layout::assert_support_combination_policy(&report.assignment_plans, &report.shifts)?;
    });
    issues.extend(collect_recycle_rotation_issues(
        blueprint, operbox, instances, table, report,
    ));
    check!("auxiliary_shift_budget", {
        assert_auxiliary_shift_budgets(blueprint, operbox, instances, report)?;
    });
    check!("ordinary_admission", {
        for shift in &report.shifts {
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::msg("assert-invariants ordinary_fallback_admission failed: missing Plan")
                })?;
            let admitted = operbox.with_roster_eta(
                blueprint,
                instances,
                shift.assignment.work_hours.unwrap_or(shift.duration_hours),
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
                    if !names.insert(operator.name.clone()) {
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
    check!("ordinary_complete", {
        for index in 0..report.shifts.len() {
            if let Some(commit) =
                rotation_vacancy_commit(blueprint, operbox, instances, table, report, index)?
            {
                let room = &commit.placements[0].0;
                return Err(Error::msg(format!("assert-invariants ordinary_fallback_complete failed in shift {} room {}: a legal vacancy remained after completion", index + 1, room.0)));
            }
        }
    });
    check!("diagnostics", {
        let expected_rest_warnings = rotation_cycle_rest_warnings(blueprint, report);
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
    check!("dorm_autofill", {
        for (index, shift) in report.shifts.iter().enumerate() {
            let previous = (index + report.shifts.len() - 1) % report.shifts.len();
            let previous_work = report.shifts[previous]
                .assignment
                .work_position_operator_names(blueprint);
            let current_work = shift.assignment.work_position_operator_names(blueprint);
            let dorm_names: HashSet<_> = shift
                .assignment
                .rooms_of_kind(blueprint, FacilityKind::Dormitory)
                .flat_map(|room| room.operators.iter().map(|operator| operator.name.as_str()))
                .collect();
            let expected = previous_work
                .difference(&current_work)
                .any(|name| !dorm_names.contains(name.as_str()));
            if shift.assignment.dorm_autofill != expected {
                return Err(Error::msg(format!(
                    "assert-invariants dorm_autofill failed in shift {}: report={} expected={expected}",
                    index + 1, shift.assignment.dorm_autofill
                )));
            }
        }
    });
    check!("warning_completeness", {
        let expected_rest_warnings = rotation_cycle_rest_warnings(blueprint, report);
        let expected_dorm_warnings = rotation_dorm_warnings(blueprint, operbox, &report.shifts)?;
        let mut expected_warnings = rotation_shortfall_warnings(blueprint, &report.shifts);
        expected_warnings.extend(expected_dorm_warnings);
        expected_warnings.extend(expected_rest_warnings);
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
        let cycle_hours = validate_rotation_duration_hours(
            report.shifts.iter().map(|shift| shift.duration_hours),
        )?;
        let mut expected = DailyTotals::default();
        for shift in &report.shifts {
            let scores = &shift.efficiencies;
            let trade = scores.weighted_trade_for_cycle(shift.duration_hours, cycle_hours);
            let manufacture =
                scores.weighted_manufacture_for_cycle(shift.duration_hours, cycle_hours);
            let power = scores.weighted_power_for_cycle(shift.duration_hours, cycle_hours);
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
            expected.trade += trade;
            expected.manufacture += manufacture;
            expected.power += power;
        }
        if (
            report.daily.trade,
            report.daily.manufacture,
            report.daily.power,
        ) != (expected.trade, expected.manufacture, expected.power)
        {
            return Err(Error::msg(
                "assert-invariants rotation_cycle_weighting failed in daily totals",
            ));
        }
    });
    check!("runtime_refs", {
        let unresolved_trade_refs = table.validate_operator_refs(instances);
        if !unresolved_trade_refs.is_empty() {
            return Err(Error::msg(format!(
                "assert-invariants runtime_trade_skill_refs_resolve failed:\n{}",
                unresolved_trade_refs.join("\n")
            )));
        }
    });
    check!("mechanisms", {
        super::invariants_rules::collect_mechanism_issues(
            blueprint,
            operbox,
            instances,
            table,
            report,
            &mut issues,
        )?;
    });
    issues
}

pub(super) fn assert_final_rotation_invariants_with_mood(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    initial_mood: f64,
    fiammetta_enable: Option<bool>,
) -> Result<()> {
    let issues = collect_final_rotation_issues(
        blueprint,
        operbox,
        instances,
        table,
        report,
        initial_mood,
        fiammetta_enable,
    );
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

/// 干员 → 所属队伍 的查表（输出层给每个设施打队伍标签用）。
pub fn operator_team_map(report: &TeamRotationReport) -> HashMap<String, TeamLabel> {
    let mut map = HashMap::new();
    for team in &report.teams {
        for op in &team.operators {
            map.entry(op.clone()).or_insert(team.label);
        }
    }
    map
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
