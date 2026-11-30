use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    fill_workplace_vacancies, ordinary_workplace, AssignedOperator, BaseAssignment, BaseBlueprint,
    FacilityKind, RoomId,
};
use crate::mood::{
    default_mood_model, dorm_recovery_rates, shift_eta_with_instances, DormOccupant, MoodModel,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::dorm_finalizer;
use super::super::rotation_types::{
    DormRestPlan, ShiftTransition, TeamLabel, TeamRotationReport, TeamShiftResult,
    TimedRotationProfile,
};
use super::*;

// Auxiliary admission consumes actual working drains and explicit dorm presence.
// An unassigned operator receives no assumed recovery, including MAA autofill.
pub(super) fn advance_rotation_mood(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    assignment: &BaseAssignment,
    hours: f64,
    mood: &mut HashMap<String, f64>,
) {
    let eta = shift_eta_with_instances(model, blueprint, assignment, instances);
    for op in eta.per_op {
        let value = mood.entry(op.name).or_insert(model.mood_cap);
        *value = (*value - op.drain_per_hour * hours).clamp(0.0, model.mood_cap);
    }
    for room in blueprint.rooms_of(FacilityKind::Dormitory) {
        let occupants: Vec<_> = assignment
            .operators_in(&room.id)
            .iter()
            .map(|operator| DormOccupant {
                name: operator.name.clone(),
                elite: operator.elite,
                drain_hint: model.mood_cap
                    - mood.get(&operator.name).copied().unwrap_or(model.mood_cap),
            })
            .collect();
        for (name, rate) in dorm_recovery_rates(model, room.dorm_skill_level(), &occupants) {
            let value = mood.entry(name).or_insert(model.mood_cap);
            *value = (*value + rate * hours).min(model.mood_cap);
        }
    }
}

pub(super) fn initial_rotation_mood(
    model: &MoodModel,
    operbox: &OperBox,
    initial_mood: f64,
) -> HashMap<String, f64> {
    operbox
        .owned
        .keys()
        .map(|name| (name.clone(), initial_mood.clamp(0.0, model.mood_cap)))
        .collect()
}

pub(super) fn preview_auxiliary_mood_at(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    shifts: &[TeamShiftResult],
    index: usize,
    initial_mood: f64,
) -> Result<HashMap<String, f64>> {
    let model = default_mood_model()?;
    let mut mood = initial_rotation_mood(&model, operbox, initial_mood);
    let mut preview = shifts.to_vec();
    // Use the ordinary dorm owner to preview explicit beds without committing state.
    dorm_finalizer::finalize_dorms(blueprint, operbox, &mut preview)?;
    for shift in preview.iter().take(index) {
        advance_rotation_mood(
            &model,
            blueprint,
            instances,
            &shift.assignment,
            shift.duration_hours,
            &mut mood,
        );
    }
    Ok(mood)
}

pub(super) struct AuxiliaryShiftBudget<'a> {
    pub(super) blueprint: &'a BaseBlueprint,
    pub(super) instances: &'a OperatorInstances,
    pub(super) model: &'a MoodModel,
    pub(super) mood: &'a HashMap<String, f64>,
    pub(super) hours: f64,
    pub(super) previous: &'a [TeamShiftResult],
    pub(super) last_shift: bool,
    pub(super) bound: &'a HashSet<String>,
}

impl AuxiliaryShiftBudget<'_> {
    pub(super) fn fits_room(&self, trial: &BaseAssignment, room: &RoomId) -> bool {
        let eta = shift_eta_with_instances(self.model, self.blueprint, trial, self.instances);
        trial.operators_in(room).iter().all(|operator| {
            if self.bound.contains(&operator.name) {
                return true;
            }
            let rested = !self.last_shift
                || self.previous.is_empty()
                || self.previous.iter().any(|shift| {
                    !shift.assignment.iter_rooms().any(|assigned| {
                        self.blueprint.room(&assigned.room_id).is_some_and(|spec| {
                            spec.kind != FacilityKind::Dormitory
                                && assigned.operators.iter().any(|op| op.name == operator.name)
                        })
                    })
                });
            rested
                && eta
                    .operator_in_room(&operator.name, &room.0)
                    .is_some_and(|operator_eta| {
                        crate::mood::fits_work_budget(
                            self.model,
                            self.mood
                                .get(&operator.name)
                                .copied()
                                .unwrap_or(self.model.mood_cap),
                            operator_eta.drain_per_hour,
                            self.hours,
                        )
                    })
        })
    }
}

pub(super) fn auxiliary_bound_names(report: &TeamRotationReport) -> HashSet<String> {
    report
        .assignment_plans
        .iter()
        .flat_map(|plan| {
            plan.anchors
                .iter()
                .map(|anchor| anchor.operator.clone())
                .chain(
                    plan.active_dependencies
                        .iter()
                        .flat_map(|dependency| dependency.required.iter().cloned()),
                )
        })
        .chain(
            report
                .runtime_shift_binds
                .iter()
                .flat_map(|bind| bind.operators.iter().cloned()),
        )
        .chain(
            report
                .shifts
                .iter()
                .filter_map(|shift| shift.fiammetta.as_ref().map(|action| action.target.clone())),
        )
        .collect()
}

pub(super) fn assert_auxiliary_shift_budgets(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    report: &TeamRotationReport,
) -> Result<()> {
    if !report.profile.is_ordinary_abc() && report.profile != TimedRotationProfile::Fiammetta8_8_4_4
    {
        return Ok(());
    }
    let model = default_mood_model()?;
    let bound = auxiliary_bound_names(report);
    let mut mood = initial_rotation_mood(&model, operbox, report.auxiliary_initial_mood);
    let mut always_working = report
        .shifts
        .first()
        .map(|shift| shift.assignment.work_position_operator_names(blueprint))
        .unwrap_or_default();
    for shift in report.shifts.iter().skip(1) {
        let working = shift.assignment.work_position_operator_names(blueprint);
        always_working.retain(|name| working.contains(name));
    }
    for (index, shift) in report.shifts.iter().enumerate() {
        // Validate the committed timeline independently of candidate admission.
        // In particular, never assign a missing dorm occupant during replay.
        let eta = shift_eta_with_instances(&model, blueprint, &shift.assignment, instances);
        for room in blueprint
            .rooms
            .iter()
            .filter(|room| matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom))
        {
            for operator in shift.assignment.operators_in(&room.id) {
                if bound.contains(&operator.name) {
                    continue;
                }
                let operator_eta = eta
                    .operator_in_room(&operator.name, &room.id.0)
                    .ok_or_else(|| {
                        Error::msg(format!(
                            "assert-invariants auxiliary_shift_budget missing drain in shift {} room {} for {}",
                            index + 1, room.id.0, operator.name,
                        ))
                    })?;
                let available = mood.get(&operator.name).copied().unwrap_or(model.mood_cap);
                if !crate::mood::fits_work_budget(
                    &model,
                    available,
                    operator_eta.drain_per_hour,
                    shift.duration_hours,
                ) || (index + 1 == report.shifts.len()
                    && always_working.contains(&operator.name))
                {
                    return Err(Error::msg(format!(
                        "assert-invariants auxiliary_shift_budget failed in shift {} room {} for {}: mood {:.3}, drain {:.3}/h, hours {:.3}, worked_every_shift {}",
                        index + 1,
                        room.id.0,
                        operator.name,
                        available,
                        operator_eta.drain_per_hour,
                        shift.duration_hours,
                        always_working.contains(&operator.name),
                    )));
                }
            }
        }
        advance_rotation_mood(
            &model,
            blueprint,
            instances,
            &shift.assignment,
            shift.duration_hours,
            &mut mood,
        );
    }
    Ok(())
}

pub(super) fn dorm_rest_members(rest: &DormRestPlan) -> [&str; 3] {
    [
        rest.single_manager.as_str(),
        rest.group_manager.as_str(),
        rest.target.as_str(),
    ]
}

pub(super) fn finalize_shift_dorms(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    shift: &mut TeamShiftResult,
) -> Result<()> {
    let has_action = shift.fiammetta.is_some();
    let mut preserved_by_room: HashMap<RoomId, Vec<AssignedOperator>> = blueprint
        .rooms_of(FacilityKind::Dormitory)
        .into_iter()
        .map(|room| {
            (
                room.id.clone(),
                shift.assignment.operators_in(&room.id).to_vec(),
            )
        })
        .collect();

    let recovery_members = shift
        .dorm_rest
        .as_ref()
        .map(dorm_rest_members)
        .unwrap_or(["", "", ""]);
    for occupants in preserved_by_room.values_mut() {
        occupants.retain(|operator| {
            operator.name != FIAMMETTA_NAME
                && !recovery_members.iter().any(|name| *name == operator.name)
        });
    }

    let all_non_dorm = shift.assignment.work_position_operator_names(blueprint);
    if has_action && all_non_dorm.contains(FIAMMETTA_NAME) {
        return Err(Error::FiammettaCandidateUnavailable(format!(
            "shift {} fiammetta_dorm_admission failed: Fiammetta is already assigned outside a dorm",
            shift.index + 1
        )));
    }

    let dorms = blueprint.rooms_of(FacilityKind::Dormitory);
    let fiammetta_room = if has_action {
        let progress = operbox.progress_of(FIAMMETTA_NAME).ok_or_else(|| {
            Error::FiammettaCandidateUnavailable(
                "fiammetta action requires an owned Fiammetta operator".into(),
            )
        })?;
        let room = dorms
            .iter()
            .find(|room| {
                preserved_by_room.get(&room.id).map_or(0, Vec::len)
                    < room.dorm_bed_count().max(1) as usize
            })
            .ok_or_else(|| {
                Error::FiammettaCandidateUnavailable(format!(
                    "shift {} fiammetta_dorm_capacity failed: no bed for Fiammetta",
                    shift.index + 1
                ))
            })?;
        let occupants = preserved_by_room
            .get_mut(&room.id)
            .expect("dorm was collected");
        occupants.insert(0, AssignedOperator::from_progress(FIAMMETTA_NAME, progress));
        Some(room.id.clone())
    } else {
        None
    };

    if let Some(rest) = &shift.dorm_rest {
        let room = blueprint
            .room(&rest.room_id)
            .ok_or_else(|| Error::msg("dorm recovery room disappeared from blueprint"))?;
        let occupants = preserved_by_room
            .get_mut(&rest.room_id)
            .ok_or_else(|| Error::schedule_quality("dorm recovery target is not a dormitory"))?;
        let capacity = room.dorm_bed_count().max(1) as usize;
        if occupants.len() + 3 > capacity {
            return Err(Error::schedule_quality(format!(
                "shift {} dorm_recovery_group_capacity failed",
                shift.index + 1
            )));
        }
        for name in dorm_rest_members(rest) {
            let progress = operbox.progress_of(name).ok_or_else(|| {
                Error::msg(format!(
                    "dorm recovery member {name} disappeared from operbox"
                ))
            })?;
            occupants.push(AssignedOperator::from_progress(name, progress));
        }
    }

    if shift_works_in_trade(blueprint, &shift.assignment, SPHINX_NAME)
        && !operator_is_in_normal_base(blueprint, &shift.assignment, ULPIANUS_NAME)
        && !preserved_by_room
            .values()
            .flatten()
            .any(|operator| operator.name == ULPIANUS_NAME)
    {
        let progress = operbox
            .progress_of(ULPIANUS_NAME)
            .ok_or_else(|| Error::msg("Sphinx trade assignment requires an owned Ulpianus"))?;
        let room = dorms
            .iter()
            .find(|room| {
                preserved_by_room.get(&room.id).map_or(0, Vec::len)
                    < room.dorm_bed_count().max(1) as usize
            })
            .ok_or_else(|| {
                Error::schedule_quality(format!(
                    "shift {} sphinx_ulpianus_presence failed: no dorm bed for Ulpianus",
                    shift.index + 1
                ))
            })?;
        preserved_by_room
            .get_mut(&room.id)
            .expect("dorm was collected")
            .push(AssignedOperator::from_progress(ULPIANUS_NAME, progress));
    }

    if shift_works_in_trade(blueprint, &shift.assignment, SPHINX_NAME)
        && !operator_is_in_normal_base(blueprint, &shift.assignment, ULPIANUS_NAME)
        && !preserved_by_room
            .values()
            .flatten()
            .any(|operator| operator.name == ULPIANUS_NAME)
    {
        return Err(Error::schedule_quality(format!(
            "shift {} sphinx_ulpianus_presence failed: Ulpianus is absent while Sphinx works in trade",
            shift.index + 1
        )));
    }

    for room in &dorms {
        let occupants = preserved_by_room
            .get_mut(&room.id)
            .expect("dorm was collected");
        shift
            .assignment
            .set_room(room.id.clone(), occupants.clone());
    }

    if let Some(room_id) = fiammetta_room {
        let first = shift
            .assignment
            .operators_in(&room_id)
            .first()
            .map(|operator| operator.name.as_str());
        if first != Some(FIAMMETTA_NAME) {
            return Err(Error::FiammettaCandidateUnavailable(format!(
                "shift {} fiammetta_dorm_first failed",
                shift.index + 1
            )));
        }
    }
    Ok(())
}

pub(super) struct RotationVacancyCommit {
    pub(super) assignment: BaseAssignment,
    pub(super) placements: Vec<(RoomId, AssignedOperator)>,
    pub(super) continuation_indices: Vec<usize>,
    pub(super) memberships: Vec<(String, TeamLabel)>,
}

/// Read-only trial of the existing ordinary fill policy for one shift.
pub(super) fn rotation_vacancy_commit(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    index: usize,
) -> Result<Option<RotationVacancyCommit>> {
    let originally_occupied: HashSet<String> = report
        .shifts
        .iter()
        .flat_map(|shift| shift.assignment.occupied_operator_names())
        .collect();
    let mut excluded = HashSet::new();
    for plan in &report.assignment_plans {
        excluded.extend(plan.excluded_operators.iter().cloned());
        excluded.extend(plan.anchors.iter().map(|anchor| anchor.operator.clone()));
        excluded.extend(
            plan.rotation_reserves
                .iter()
                .flat_map(|reserve| reserve.operators.iter().cloned()),
        );
    }
    excluded.extend(
        report
            .runtime_shift_binds
            .iter()
            .flat_map(|bind| bind.operators.iter().cloned()),
    );
    for shift in &report.shifts {
        if let Some(rest) = &shift.dorm_rest {
            excluded.extend(dorm_rest_members(rest).map(str::to_string));
        }
        if shift_works_in_trade(blueprint, &shift.assignment, SPHINX_NAME) {
            excluded.insert(ULPIANUS_NAME.to_string());
        }
    }
    excluded.insert(FIAMMETTA_NAME.to_string());
    let roster = operbox.roster_excluding(&excluded);
    let mut candidates: Vec<_> = roster
        .names()
        .filter_map(|name| {
            roster
                .progress(name)
                .map(|progress| AssignedOperator::from_progress(name, progress))
        })
        .collect();
    candidates.sort_by(|left, right| left.name.cmp(&right.name));
    if report.shifts[index].transition == ShiftTransition::FiammettaOnly
        || blueprint
            .rooms
            .iter()
            .filter(|room| ordinary_workplace(room.kind))
            .all(|room| {
                report.shifts[index].assignment.operators_in(&room.id).len()
                    >= room.operator_capacity()
            })
    {
        return Ok(None);
    }
    let team_for = |name: &str| {
        let memberships: Vec<_> = report
            .teams
            .iter()
            .filter(|team| team.operators.iter().any(|operator| operator == name))
            .map(|team| team.label)
            .collect();
        let active = &report.shifts[index].active_teams;
        match memberships.as_slice() {
            [team] if active.contains(team) => Some(*team),
            [] if !originally_occupied.contains(name) => report
                .teams
                .iter()
                .filter(|team| {
                    active.contains(&team.label)
                        && report
                            .shifts
                            .iter()
                            .any(|shift| !shift.active_teams.contains(&team.label))
                })
                .min_by_key(|team| team.operators.len())
                .map(|team| team.label),
            _ => None,
        }
    };
    let Some(plan) = report.assignment_plans.get(report.shifts[index].plan_index) else {
        return Err(Error::msg(
            "ordinary_fallback_admission: missing owning Plan",
        ));
    };
    let continuation_indices: Vec<_> = (index + 1..report.shifts.len())
        .take_while(|next| report.shifts[*next].transition == ShiftTransition::FiammettaOnly)
        .collect();
    let independent_auxiliary = report.profile.is_ordinary_abc()
        || report.profile == TimedRotationProfile::Fiammetta8_8_4_4;
    let model = default_mood_model()?;
    let mood = if independent_auxiliary {
        Some(preview_auxiliary_mood_at(
            blueprint,
            operbox,
            instances,
            &report.shifts,
            index,
            report.auxiliary_initial_mood,
        )?)
    } else {
        None
    };
    let bound = auxiliary_bound_names(report);
    let budget = mood.as_ref().map(|mood| AuxiliaryShiftBudget {
        blueprint,
        instances,
        model: &model,
        mood,
        hours: report.shifts[index].duration_hours,
        previous: &report.shifts[..index],
        last_shift: index + 1 == report.shifts.len(),
        bound: &bound,
    });
    let mut assignment = report.shifts[index].assignment.clone();
    let placements = fill_workplace_vacancies(
        blueprint,
        &mut assignment,
        &candidates,
        instances,
        table,
        Some(plan),
        |trial, room, candidate| {
            if !crate::layout::plan_admits_workplace_candidate(
                blueprint, plan, trial, room, candidate,
            ) {
                return false;
            }
            if let Some(budget) = budget
                .as_ref()
                .filter(|_| matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom))
            {
                if !budget.fits_room(trial, &room.id)
                    || report.teams.iter().any(|team| {
                        team.operators.contains(&candidate.name)
                            && !report.shifts[index].active_teams.contains(&team.label)
                    })
                {
                    return false;
                }
            } else if team_for(&candidate.name).is_none() {
                return false;
            }
            let mut trial_report = report.clone();
            trial_report.shifts[index].assignment = trial.clone();
            let before_names = report.shifts[index].assignment.operator_names();
            for next in &continuation_indices {
                for added_room in trial.iter_rooms() {
                    for added in added_room
                        .operators
                        .iter()
                        .filter(|operator| !before_names.contains(&operator.name))
                    {
                        let next_assignment = &mut trial_report.shifts[*next].assignment;
                        let Some(spec) = blueprint.room(&added_room.room_id) else {
                            return false;
                        };
                        if next_assignment
                            .occupied_operator_names()
                            .contains(&added.name)
                            || next_assignment.operators_in(&spec.id).len()
                                >= spec.operator_capacity()
                        {
                            return false;
                        }
                        let mut operators = next_assignment.operators_in(&spec.id).to_vec();
                        operators.push(added.clone());
                        next_assignment.set_room(spec.id.clone(), operators);
                        if !crate::layout::ordinary_room_compatible(
                            blueprint,
                            next_assignment,
                            spec,
                            instances,
                            table,
                        ) {
                            return false;
                        }
                    }
                }
            }
            true
        },
    )?;
    let memberships: Vec<_> = placements
        .iter()
        .filter_map(|(room, operator)| {
            if independent_auxiliary
                && blueprint.room(room).is_some_and(|room| {
                    matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom)
                })
            {
                None
            } else {
                team_for(&operator.name).map(|team| (operator.name.clone(), team))
            }
        })
        .collect();
    if placements.is_empty() {
        return Ok(None);
    }
    Ok(Some(RotationVacancyCommit {
        assignment,
        placements,
        continuation_indices,
        memberships,
    }))
}

pub(super) fn fill_rotation_vacancies(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &mut TeamRotationReport,
) -> Result<()> {
    for index in 0..report.shifts.len() {
        let Some(RotationVacancyCommit {
            assignment,
            placements,
            continuation_indices,
            memberships,
        }) = rotation_vacancy_commit(blueprint, operbox, instances, table, report, index)?
        else {
            continue;
        };
        report.shifts[index].assignment = assignment;
        for next in &continuation_indices {
            for (room_id, operator) in &placements {
                let mut operators = report.shifts[*next]
                    .assignment
                    .operators_in(room_id)
                    .to_vec();
                operators.push(operator.clone());
                report.shifts[*next]
                    .assignment
                    .set_room(room_id.clone(), operators);
            }
        }
        for (name, team) in memberships {
            if let Some(cohort) = report.teams.iter_mut().find(|cohort| cohort.label == team) {
                if !cohort.operators.contains(&name) {
                    cohort.operators.push(name);
                    cohort.operators.sort();
                }
            }
        }
    }
    Ok(())
}
