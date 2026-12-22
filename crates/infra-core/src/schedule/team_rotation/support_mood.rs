use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::deferred_support::{four_gold_preserves_four_durins, is_durin};
use crate::layout::{
    fill_workplace_vacancies_with_model, ordinary_room_compatible_with_model, ordinary_workplace,
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, RoomId,
};
use crate::mood::{
    resolve_mood_model, try_dorm_recovery_rates, try_shift_eta_with_runtime, DormOccupant,
    MoodModel,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::dorm_finalizer;
use super::super::rotation_types::{
    DormRestPlan, ShiftTransition, TeamLabel, TeamRotationReport, TeamShiftResult,
    TimedRotationProfile,
};
use super::*;

// Explicit dorm occupants recover at their actual dorm rates.
// With dorm autofill and a dorm present, frequent player swaps let resting operators without an
// explicit bed recover to full.
pub(super) fn advance_rotation_mood(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    assignment: &BaseAssignment,
    hours: f64,
    zero_mood_protected: &HashSet<String>,
    mood: &mut HashMap<String, f64>,
) -> Result<()> {
    if !hours.is_finite() || hours < 0.0 {
        return Err(Error::msg(format!(
            "rotation mood advance requires finite non-negative hours, got {hours}"
        )));
    }
    let eta = try_shift_eta_with_runtime(model, blueprint, assignment, instances, table)?;
    for op in eta.per_op {
        if !op.drain_per_hour.is_finite() {
            return Err(Error::msg(format!(
                "non-finite mood drain rate for {}",
                op.name
            )));
        }
        let value = mood.entry(op.name.clone()).or_insert(model.mood_cap);
        let delta = op.drain_per_hour * hours;
        let next = *value - delta;
        if !delta.is_finite() || !next.is_finite() {
            return Err(Error::msg(format!(
                "mood drain time-integration overflow for {}",
                op.name
            )));
        }
        *value = next.clamp(0.0, model.mood_cap);
    }
    let working_names = assignment.work_position_operator_names(blueprint);
    let dorms = blueprint.rooms_of(FacilityKind::Dormitory);
    let total_dorm_capacity: usize = dorms
        .iter()
        .map(|room| room.dorm_bed_count().max(1) as usize)
        .sum();
    let mut explicit_dorm_names = HashSet::new();
    for room in &dorms {
        let occupants: Vec<_> = assignment
            .operators_in(&room.id)
            .iter()
            .map(|operator| {
                explicit_dorm_names.insert(operator.name.as_str());
                DormOccupant {
                    name: operator.name.clone(),
                    elite: operator.elite,
                    drain_hint: model.mood_cap
                        - mood.get(&operator.name).copied().unwrap_or(model.mood_cap),
                }
            })
            .collect();
        for (name, rate) in try_dorm_recovery_rates(model, room.dorm_skill_level(), &occupants)? {
            if !rate.is_finite() {
                return Err(Error::msg(format!(
                    "non-finite dorm recovery rate for {name}"
                )));
            }
            let value = mood.entry(name.clone()).or_insert(model.mood_cap);
            let delta = rate * hours;
            let next = *value + delta;
            if !delta.is_finite() || !next.is_finite() {
                return Err(Error::msg(format!(
                    "mood recovery time-integration overflow for {name}"
                )));
            }
            *value = next.clamp(0.0, model.mood_cap);
        }
    }
    if assignment.dorm_autofill
        && !dorms.is_empty()
        && explicit_dorm_names.len() < total_dorm_capacity
        && hours > 0.0
    {
        for (name, value) in mood.iter_mut() {
            if !working_names.contains(name.as_str())
                && !explicit_dorm_names.contains(name.as_str())
                && !zero_mood_protected.contains(name.as_str())
            {
                *value = model.mood_cap;
            }
        }
    }
    Ok(())
}

pub(super) fn initial_rotation_mood(
    model: &MoodModel,
    operbox: &OperBox,
    initial_mood: f64,
) -> Result<HashMap<String, f64>> {
    if !initial_mood.is_finite() || !model.mood_cap.is_finite() {
        return Err(Error::msg(format!(
            "non-finite initial mood {initial_mood} or cap {}",
            model.mood_cap
        )));
    }
    Ok(operbox
        .owned
        .keys()
        .map(|name| (name.clone(), initial_mood.clamp(0.0, model.mood_cap)))
        .collect())
}

pub(super) fn preview_auxiliary_mood_at_with_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    shifts: &[TeamShiftResult],
    index: usize,
    initial_mood: f64,
    mood_model: Option<&MoodModel>,
) -> Result<HashMap<String, f64>> {
    let model = resolve_mood_model(mood_model)?;
    let mut mood = initial_rotation_mood(&model, operbox, initial_mood)?;
    let mut preview = shifts.to_vec();
    // Use the ordinary dorm owner to preview explicit beds without committing state.
    dorm_finalizer::finalize_dorms(blueprint, operbox, &mut preview)?;
    let zero_mood_protected = dorm_finalizer::zero_mood_protected_names(&preview);
    for shift in preview.iter().take(index) {
        advance_rotation_mood(
            &model,
            blueprint,
            instances,
            table,
            &shift.assignment,
            shift.duration_hours,
            &zero_mood_protected,
            &mut mood,
        )?;
    }
    Ok(mood)
}

pub(super) struct AuxiliaryShiftBudget<'a> {
    pub(super) blueprint: &'a BaseBlueprint,
    pub(super) instances: &'a OperatorInstances,
    pub(super) table: &'a SkillTable,
    pub(super) model: &'a MoodModel,
    pub(super) mood: &'a HashMap<String, f64>,
    pub(super) hours: f64,
    pub(super) previous: &'a [TeamShiftResult],
    pub(super) last_shift: bool,
    pub(super) bound: &'a HashSet<String>,
}

impl AuxiliaryShiftBudget<'_> {
    pub(super) fn is_rested(&self, name: &str) -> bool {
        !self.last_shift
            || self.previous.is_empty()
            || self.previous.iter().any(|shift| {
                !shift.assignment.iter_rooms().any(|assigned| {
                    self.blueprint.room(&assigned.room_id).is_some_and(|spec| {
                        spec.kind != FacilityKind::Dormitory
                            && assigned.operators.iter().any(|op| op.name == name)
                    })
                })
            })
    }

    pub(super) fn try_fits_room_members_with_control_and_rested(
        &self,
        room: &RoomId,
        operators: &[AssignedOperator],
        full_control: bool,
        control_ops: &[(String, u8)],
        human_fireworks: u32,
        mut rested_for: impl FnMut(&str) -> bool,
    ) -> Result<bool> {
        let Some(drains) = crate::mood::try_room_operators_drain_per_hour_with_context(
            self.model,
            self.blueprint,
            self.instances,
            room,
            operators,
            full_control,
            control_ops,
            Some(human_fireworks),
        )?
        else {
            return Ok(operators.iter().all(|op| self.bound.contains(&op.name)));
        };
        for (operator, drain_per_hour) in operators.iter().zip(drains) {
            if self.bound.contains(&operator.name) {
                continue;
            }
            if !rested_for(&operator.name)
                || !crate::mood::try_fits_work_budget(
                    self.model,
                    self.mood
                        .get(&operator.name)
                        .copied()
                        .unwrap_or(self.model.mood_cap),
                    drain_per_hour,
                    self.hours,
                )?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn try_fits_room(&self, trial: &BaseAssignment, room: &RoomId) -> Result<bool> {
        if room.0 == "control"
            || self
                .blueprint
                .room(room)
                .is_some_and(|bp| bp.kind == FacilityKind::ControlCenter)
        {
            let eta = try_shift_eta_with_runtime(
                self.model,
                self.blueprint,
                trial,
                self.instances,
                self.table,
            )?;
            for operator in trial.operators_in(room) {
                if self.bound.contains(&operator.name) {
                    continue;
                }
                if !self.is_rested(&operator.name) {
                    return Ok(false);
                }
                let Some(operator_eta) = eta.operator_in_room(&operator.name, &room.0) else {
                    return Ok(false);
                };
                if !crate::mood::try_fits_work_budget(
                    self.model,
                    self.mood
                        .get(&operator.name)
                        .copied()
                        .unwrap_or(self.model.mood_cap),
                    operator_eta.drain_per_hour,
                    self.hours,
                )? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let (full_control, control_ops) =
            crate::mood::control_context_for_eta(self.blueprint, trial);
        let human_fireworks = crate::mood::try_resolve_mood_fireworks(
            self.model,
            self.blueprint,
            trial,
            self.instances,
            self.table,
        )?;
        self.try_fits_room_members_with_control_and_rested(
            room,
            trial.operators_in(room),
            full_control,
            &control_ops,
            human_fireworks,
            |name| self.is_rested(name),
        )
    }

    /// 供 Wave 2 `abc_shifts.rs` 对实时写入候选后的 `trial` 做局部办公室心情预算校验。
    pub(super) fn try_fits_office_room_trial(
        &self,
        trial: &BaseAssignment,
        room_id: &RoomId,
        candidate: &AssignedOperator,
    ) -> Result<bool> {
        debug_assert!(trial
            .operators_in(room_id)
            .iter()
            .any(|op| op.name == candidate.name));
        self.try_fits_room(trial, room_id)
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

    if shift
        .assignment
        .works_in_facility(blueprint, FacilityKind::TradePost, SPHINX_NAME)
        && !shift.assignment.is_in_normal_base(blueprint, ULPIANUS_NAME)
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
#[allow(dead_code)]
pub(super) fn rotation_vacancy_commit(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    index: usize,
    cancel: &crate::cancel::CancelToken,
) -> Result<Option<RotationVacancyCommit>> {
    rotation_vacancy_commit_with_model(
        blueprint, operbox, instances, table, report, index, None, cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rotation_vacancy_commit_with_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    index: usize,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<Option<RotationVacancyCommit>> {
    cancel.check()?;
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
        if shift
            .assignment
            .works_in_facility(blueprint, FacilityKind::TradePost, SPHINX_NAME)
        {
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
                        && (report.profile.is_single_shift()
                            || report
                                .shifts
                                .iter()
                                .any(|shift| !shift.active_teams.contains(&team.label)))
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
    let model = resolve_mood_model(mood_model)?;
    let mood = if independent_auxiliary {
        Some(preview_auxiliary_mood_at_with_model(
            blueprint,
            operbox,
            instances,
            table,
            &report.shifts,
            index,
            report.auxiliary_initial_mood,
            Some(model),
        )?)
    } else {
        None
    };
    let bound = auxiliary_bound_names(report);
    let budget = mood.as_ref().map(|mood| AuxiliaryShiftBudget {
        blueprint,
        instances,
        table,
        model,
        mood,
        hours: report.shifts[index].duration_hours,
        previous: &report.shifts[..index],
        last_shift: index + 1 == report.shifts.len(),
        bound: &bound,
    });
    let mut assignment = report.shifts[index].assignment.clone();
    let mut durin_excluded: HashSet<String> = plan.excluded_operators.iter().cloned().collect();
    durin_excluded.insert(FIAMMETTA_NAME.to_string());
    let shift_perception_active = std::iter::once(index)
        .chain(continuation_indices.iter().copied())
        .all(|shift_idx| {
            let shift = &report.shifts[shift_idx];
            report
                .assignment_plans
                .get(shift.plan_index)
                .is_some_and(|shift_plan| {
                    shift_allows_perception_consumers(
                        blueprint,
                        operbox,
                        instances,
                        table,
                        shift_plan,
                        &report.teams,
                        &report.shifts,
                        shift,
                        report.auxiliary_initial_mood,
                    )
                })
        });
    if !shift_perception_active {
        candidates.retain(|candidate| {
            !crate::layout::deferred_support::is_perception_consumer_operator(&candidate.name)
                || plan.has_anchor(&candidate.name)
        });
    }
    let placements = fill_workplace_vacancies_with_model(
        blueprint,
        &mut assignment,
        &candidates,
        instances,
        table,
        Some(plan),
        Some(model),
        cancel,
        |trial, room, candidate| {
            if room.kind == FacilityKind::MeetingRoom
                && is_durin(instances, &candidate.name, candidate.tier())
                && !four_gold_preserves_four_durins(
                    blueprint,
                    trial,
                    operbox,
                    instances,
                    &durin_excluded,
                )
            {
                return Ok(false);
            }
            if !crate::layout::plan_admits_workplace_candidate(
                blueprint, plan, trial, room, candidate, instances, table,
            ) {
                return Ok(false);
            }
            if let Some(budget) = budget
                .as_ref()
                .filter(|_| matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom))
            {
                if !budget.try_fits_room(trial, &room.id)?
                    || report.teams.iter().any(|team| {
                        team.operators.contains(&candidate.name)
                            && !report.shifts[index].active_teams.contains(&team.label)
                    })
                {
                    return Ok(false);
                }
            } else if team_for(&candidate.name).is_none() {
                return Ok(false);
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
                            return Ok(false);
                        };
                        if next_assignment
                            .occupied_operator_names()
                            .contains(&added.name)
                            || next_assignment.operators_in(&spec.id).len()
                                >= spec.operator_capacity()
                        {
                            return Ok(false);
                        }
                        let mut operators = next_assignment.operators_in(&spec.id).to_vec();
                        operators.push(added.clone());
                        next_assignment.set_room(spec.id.clone(), operators);
                        if !ordinary_room_compatible_with_model(
                            blueprint,
                            next_assignment,
                            spec,
                            instances,
                            table,
                            Some(model),
                        ) {
                            return Ok(false);
                        }
                    }
                }
            }
            if !continuation_indices.is_empty()
                && matches!(room.kind, FacilityKind::Office | FacilityKind::MeetingRoom)
            {
                if let Some(mut cont_mood) = mood.clone() {
                    let zero_mood_protected =
                        dorm_finalizer::zero_mood_protected_names(&trial_report.shifts);
                    advance_rotation_mood(
                        model,
                        blueprint,
                        instances,
                        table,
                        &trial_report.shifts[index].assignment,
                        trial_report.shifts[index].duration_hours,
                        &zero_mood_protected,
                        &mut cont_mood,
                    )?;
                    for &next in &continuation_indices {
                        let cont_budget = AuxiliaryShiftBudget {
                            blueprint,
                            instances,
                            table,
                            model,
                            mood: &cont_mood,
                            hours: trial_report.shifts[next].duration_hours,
                            previous: &trial_report.shifts[..next],
                            last_shift: next + 1 == trial_report.shifts.len(),
                            bound: &bound,
                        };
                        if !cont_budget
                            .try_fits_room(&trial_report.shifts[next].assignment, &room.id)?
                        {
                            return Ok(false);
                        }
                        advance_rotation_mood(
                            model,
                            blueprint,
                            instances,
                            table,
                            &trial_report.shifts[next].assignment,
                            trial_report.shifts[next].duration_hours,
                            &zero_mood_protected,
                            &mut cont_mood,
                        )?;
                    }
                }
            }
            Ok(true)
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

pub(super) fn fill_rotation_vacancies_with_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &mut TeamRotationReport,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    for index in 0..report.shifts.len() {
        cancel.check()?;
        let Some(RotationVacancyCommit {
            assignment,
            placements,
            continuation_indices,
            memberships,
        }) = rotation_vacancy_commit_with_model(
            blueprint, operbox, instances, table, report, index, mood_model, cancel,
        )?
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
