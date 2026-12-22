use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, RoomId};
use crate::mood::{resolve_mood_model, try_shift_eta_with_runtime, MoodModel};
use crate::notes::annotate_assignment;
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::base_rotation::evaluate_base_assignment_efficiencies_with_model_and_cancel;
use super::super::dorm_finalizer;
use super::super::fiammetta_events;
use super::super::rotation_scoring::clear_production_efficiencies;
use super::super::rotation_types::{
    validate_rotation_duration_hours, DailyTotals, RoomEfficiencyLine, ShiftEfficiencies,
    ShiftTransition, TeamAssignment, TeamLabel, TeamRotationReport, TeamShiftResult,
    TimedRotationProfile,
};
use super::super::shift_bind::shift_binds_from_plan;
use super::*;

pub(super) fn automation_lancet_shift_proof(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
    plan: &AssignmentPlan,
) -> bool {
    let selected = plan.selected_rules.iter().any(|rule| {
        rule.rule_id == "automation_group" && rule.operators.iter().any(|name| name == "Lancet-2")
    });
    if !selected {
        return false;
    }
    plan.anchors.iter().any(|anchor| {
        anchor.system_id == "automation_group"
            && anchor.operator == "Lancet-2"
            && anchor.facility == FacilityKind::PowerPlant
            && anchor.rest_facility == Some(FacilityKind::Workshop)
            && shift.assignment.iter_rooms().any(|room| {
                let Some(spec) = blueprint.room(&room.room_id) else {
                    return false;
                };
                let expected_room = match spec.kind {
                    FacilityKind::PowerPlant => {
                        anchor.room_id.as_ref().is_none_or(|id| *id == room.room_id)
                    }
                    FacilityKind::Workshop => true,
                    _ => false,
                };
                expected_room
                    && room
                        .operators
                        .iter()
                        .any(|operator| operator.name == "Lancet-2")
            })
    })
}

pub(super) fn automation_lancet_cycle_exempt(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
) -> bool {
    let work_shifts: Vec<_> = report
        .shifts
        .iter()
        .filter(|shift| {
            shift
                .assignment
                .is_work_position_operator(blueprint, "Lancet-2")
        })
        .collect();
    if work_shifts.is_empty() {
        return false;
    }
    let has_proven_power_shift = work_shifts.iter().any(|shift| {
        report
            .assignment_plans
            .get(shift.plan_index)
            .is_some_and(|plan| automation_lancet_shift_proof(blueprint, shift, plan))
            && shift.assignment.iter_rooms().any(|room| {
                blueprint
                    .room(&room.room_id)
                    .is_some_and(|spec| spec.kind == FacilityKind::PowerPlant)
                    && room
                        .operators
                        .iter()
                        .any(|operator| operator.name == "Lancet-2")
            })
    });
    has_proven_power_shift
        && work_shifts.iter().all(|shift| {
            report
                .assignment_plans
                .get(shift.plan_index)
                .is_some_and(|plan| automation_lancet_shift_proof(blueprint, shift, plan))
                || shift.assignment.iter_rooms().any(|room| {
                    blueprint
                        .room(&room.room_id)
                        .is_some_and(|spec| spec.kind == FacilityKind::Workshop)
                        && room
                            .operators
                            .iter()
                            .any(|operator| operator.name == "Lancet-2")
                })
        })
}

fn place_zero_mood_rest_facilities(
    blueprint: &BaseBlueprint,
    plans: &[AssignmentPlan],
    shifts: &mut [TeamShiftResult],
) {
    let protected = dorm_finalizer::zero_mood_rest_facilities(plans, shifts);
    if protected.is_empty() {
        return;
    }
    for shift in shifts.iter_mut() {
        for (operator, rest_facility) in &protected {
            if shift
                .assignment
                .is_work_position_operator(blueprint, &operator.name)
            {
                continue;
            }
            for dorm in blueprint.rooms_of(FacilityKind::Dormitory) {
                let ops = shift.assignment.operators_in(&dorm.id);
                if ops.iter().any(|op| op.name == operator.name) {
                    let filtered: Vec<_> = ops
                        .iter()
                        .filter(|op| op.name != operator.name)
                        .cloned()
                        .collect();
                    shift.assignment.set_room(dorm.id.clone(), filtered);
                }
            }
            let Some(room) = blueprint
                .rooms_of(*rest_facility)
                .into_iter()
                .find(|room| shift.assignment.operators_in(&room.id).is_empty())
            else {
                continue;
            };
            shift
                .assignment
                .set_room(room.id.clone(), vec![operator.clone()]);
        }
    }
}

/// Attendance is independent of team labels, mechanism workforce and mood.
pub(super) fn rotation_cycle_rest_warnings(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
) -> Vec<String> {
    let mut attendance: BTreeMap<&str, BTreeMap<usize, Vec<String>>> = BTreeMap::new();
    for (position, shift) in report.shifts.iter().enumerate() {
        for room in shift.assignment.iter_rooms() {
            let Some(spec) = blueprint.room(&room.room_id) else {
                continue;
            };
            let label = match spec.kind {
                FacilityKind::ControlCenter => "中枢",
                FacilityKind::TradePost => "贸易站",
                FacilityKind::Factory => "制造站",
                FacilityKind::PowerPlant => "发电站",
                FacilityKind::Office => "办公室",
                FacilityKind::MeetingRoom => "会客室",
                FacilityKind::TrainingRoom => "训练室",
                FacilityKind::Workshop => "加工站",
                FacilityKind::Recycle => "回收站",
                FacilityKind::Dormitory => continue,
            };
            for operator in &room.operators {
                attendance
                    .entry(&operator.name)
                    .or_default()
                    .entry(position)
                    .or_default()
                    .push(format!("{}({label})", room.room_id.0));
            }
        }
        if let Some(assistant) = &shift.assignment.training_assist {
            let room_id = blueprint
                .rooms
                .iter()
                .find(|room| room.kind == FacilityKind::TrainingRoom)
                .map_or("training_assist", |room| room.id.0.as_str());
            attendance
                .entry(&assistant.name)
                .or_default()
                .entry(position)
                .or_default()
                .push(format!("{room_id}(训练室副手)"));
        }
    }
    let automation_lancet = automation_lancet_cycle_exempt(blueprint, report);
    let fiammetta_targets: HashSet<&str> = report
        .shifts
        .iter()
        .filter_map(|shift| {
            shift
                .fiammetta
                .as_ref()
                .map(|action| action.target.as_str())
        })
        .collect();
    attendance
        .into_iter()
        .filter(|(name, shifts)| {
            shifts.len() == report.shifts.len()
                && !(*name == "Lancet-2" && automation_lancet)
                && !fiammetta_targets.contains(name)
        })
        .map(|(name, shifts)| {
            let positions = shifts
                .into_iter()
                .map(|(position, mut rooms)| {
                    rooms.sort();
                    rooms.dedup();
                    format!("shift {}: {}", report.shifts[position].index + 1, rooms.join(", "))
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "{CYCLE_REST_WARNING_PREFIX} {name} 整周期无休班；工作岗位=[{positions}]；豁免=无（未实际入选自动化 Lancet-2，且不是本周期菲亚动作目标）"
            )
        })
        .collect()
}

/// Private construction state; only settlement publishes a public report.
#[derive(Clone)]
pub(super) struct RotationDraft {
    pub(super) report: TeamRotationReport,
    pub(super) prepared: bool,
    pub(super) mood_model: Option<Arc<MoodModel>>,
}
impl std::ops::Deref for RotationDraft {
    type Target = TeamRotationReport;
    fn deref(&self) -> &Self::Target {
        &self.report
    }
}
impl std::ops::DerefMut for RotationDraft {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.report
    }
}

pub(super) fn complete_timed_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    initial_mood: f64,
    fiammetta_enable: bool,
    mut report: RotationDraft,
    cancel: &crate::cancel::CancelToken,
) -> Result<TeamRotationReport> {
    cancel.check()?;
    report.auxiliary_initial_mood = initial_mood;
    let preserve_actions = report.shifts.iter().any(|shift| shift.fiammetta.is_some())
        && (report.profile.is_ordinary_abc()
            || report.profile == TimedRotationProfile::MainBackup24_24
            || report.profile == TimedRotationProfile::Fiammetta8_8_4_4);
    prepare_rotation_state(
        blueprint,
        operbox,
        instances,
        table,
        &mut report,
        preserve_actions,
        cancel,
    )?;
    finalize_timed_rotation(
        blueprint,
        operbox,
        instances,
        table,
        initial_mood,
        fiammetta_enable,
        report,
        cancel,
    )
}

/// The only mutable completion owner. Specialized action-dependent candidates
/// must retain their promised actions; ordinary proposals are confirmed first.
pub(super) fn prepare_rotation_state(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &mut RotationDraft,
    preserve_actions: bool,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    if report.prepared {
        return Ok(());
    }
    let state = report;
    let draft_mood_model = state.mood_model.clone();
    let model = resolve_mood_model(draft_mood_model.as_deref())?;
    let report = &mut state.report;
    // The 8/8/4/4 probe reuses prepared assignments but keeps the ABC team roster.
    for shift in &mut report.shifts {
        shift.assignment.clear_deferred_supports();
        shift.assignment.clear_dorm_ordinary_rest(blueprint);
    }
    // 周期级 0 心情休息设施占位（如自动化组 Lancet-2 -> Workshop）必须在首次宿舍结算、
    // deferred support 物化与最终宿舍填充之前完成，避免误入宿舍或被加工站挂件抢占。
    place_zero_mood_rest_facilities(blueprint, &report.assignment_plans, &mut report.shifts);
    // Ordinary proposals have no cross-team dependency; confirm them before
    // any new workplace uses their recovery. Specialized candidates validate
    // their promised actions before reaching this boundary.
    if preserve_actions {
        fiammetta_events::validate_actions(
            &report.shifts,
            model,
            blueprint,
            instances,
            table,
            report.auxiliary_initial_mood,
        )
        .map_err(|error| match error {
            Error::ScheduleQuality(message) => Error::FiammettaCandidateUnavailable(message),
            other => other,
        })?;
    } else {
        report.warnings.extend(
            fiammetta_events::retain_ready_actions(
                &mut report.shifts,
                model,
                blueprint,
                instances,
                table,
                report.auxiliary_initial_mood,
            )?
            .into_iter()
            .map(|message| format!("{FINAL_INVARIANT_WARNING_PREFIX} {message}")),
        );
    }
    for shift in &mut report.shifts {
        let mut trial = shift.clone();
        match finalize_shift_dorms(blueprint, operbox, &mut trial) {
            Ok(()) => *shift = trial,
            Err(error @ Error::FiammettaCandidateUnavailable(_)) if preserve_actions => {
                return Err(error)
            }
            Err(Error::FiammettaCandidateUnavailable(message)) => {
                shift.fiammetta = None;
                shift.drone = drone_action(blueprint, shift.transition);
                report.warnings.push(format!(
                    "{FINAL_INVARIANT_WARNING_PREFIX} {message}; action omitted"
                ));
            }
            Err(Error::ScheduleQuality(message)) => report
                .warnings
                .push(format!("{FINAL_INVARIANT_WARNING_PREFIX} {message}")),
            Err(error) => return Err(error),
        }
    }
    materialize_rotation_deferred_supports(blueprint, operbox, instances, table, report, model)?;
    if let Err(error) = fill_rotation_vacancies_with_model(
        blueprint,
        operbox,
        instances,
        table,
        report,
        Some(model),
        cancel,
    ) {
        return Err(error);
    }
    for shift in &mut report.shifts {
        // Vacancy completion can append a gold-flow member after its reader. Normalize
        // before dorm finalization also consumes this order; preserve dorm order itself.
        shift.assignment.sort_trade_gold_flow_operators(blueprint);
        print_trade_rotation_debug(
            &format!("finalize shift {} input", shift.index + 1),
            &shift.assignment,
        );
    }
    let dorm_warnings = dorm_finalizer::finalize_dorms(blueprint, operbox, &mut report.shifts)?
        .into_iter()
        .map(dorm_finalizer::render_warning)
        .collect::<Vec<_>>();
    report.warnings.extend(dorm_warnings);
    if preserve_actions {
        fiammetta_events::validate_actions(
            &report.shifts,
            model,
            blueprint,
            instances,
            table,
            report.auxiliary_initial_mood,
        )
        .map_err(|error| match error {
            Error::ScheduleQuality(message) => Error::FiammettaCandidateUnavailable(message),
            other => other,
        })?;
    }
    state.prepared = true;
    Ok(())
}

fn materialize_rotation_deferred_supports(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &mut TeamRotationReport,
    model: &MoodModel,
) -> Result<()> {
    let ordinary_rest_by_shift = dorm_finalizer::ordinary_rest_by_shift(blueprint, &report.shifts);
    let pre_work_by_shift: Vec<_> = report
        .shifts
        .iter()
        .map(|shift| shift.assignment.work_position_operator_names(blueprint))
        .collect();
    let pre_work_any_shift: HashSet<&str> = pre_work_by_shift
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    let mut current_work_by_shift = pre_work_by_shift.clone();
    let shift_count = report.shifts.len();
    let two_team = report.profile.is_two_team();
    let track_team_members = two_team || report.profile.is_single_shift();
    let shift_active_teams: Vec<Vec<TeamLabel>> = report
        .shifts
        .iter()
        .map(|shift| shift.active_teams.clone())
        .collect();

    for index in 0..shift_count {
        if report.shifts[index].transition == ShiftTransition::FiammettaOnly {
            continue;
        }
        let mut continuation_end = index + 1;
        while continuation_end < shift_count
            && report.shifts[continuation_end].transition == ShiftTransition::FiammettaOnly
        {
            continuation_end += 1;
        }
        let shift = &mut report.shifts[index];
        let Some(plan) = report.assignment_plans.get(shift.plan_index) else {
            continue;
        };
        if plan.auto_rotation || shift.assignment.auto_rotation {
            continue;
        }
        let work_hours = shift.assignment.work_hours.unwrap_or(shift.duration_hours);
        let admitted =
            operbox.with_roster_eta_with_model(blueprint, instances, work_hours, Some(model))?;
        let mut excluded: HashSet<_> = plan.excluded_operators.iter().cloned().collect();
        excluded.insert(fiammetta_events::FIAMMETTA_NAME.to_string());
        let support_operbox = operbox.excluding(&excluded);
        let inactive_team_names: HashSet<&str> = report
            .teams
            .iter()
            .filter(|team| !shift.active_teams.contains(&team.label))
            .flat_map(|team| team.operators.iter().map(String::as_str))
            .collect();
        let work_filter = |name: &str, kind| {
            if kind != FacilityKind::Workshop
                || excluded.contains(name)
                || !admitted.admits_facility(name, kind)
            {
                return false;
            }
            if shift_count <= 1 {
                return true;
            }
            if pre_work_any_shift.contains(name) || inactive_team_names.contains(name) {
                return false;
            }
            let other_work_count = current_work_by_shift
                .iter()
                .enumerate()
                .filter(|(other, names)| *other != index && names.contains(name))
                .count();
            if two_team {
                let other_team_work =
                    current_work_by_shift
                        .iter()
                        .enumerate()
                        .any(|(other, names)| {
                            other != index
                                && shift_active_teams[other] != shift_active_teams[index]
                                && names.contains(name)
                        });
                !other_team_work && other_work_count + (continuation_end - index) < shift_count
            } else {
                other_work_count + (continuation_end - index) < shift_count
            }
        };
        crate::layout::deferred_support::materialize_linear_supports(
            blueprint,
            &mut shift.assignment,
            &support_operbox,
            instances,
            table,
            plan.support_combinations_enable,
            plan.auto_rotation,
            &ordinary_rest_by_shift[index],
            Some(&work_filter),
        );
        let base_work_placements: Vec<_> = shift
            .assignment
            .deferred_support_placements
            .iter()
            .filter(|placement| {
                blueprint
                    .room(&placement.room_id)
                    .is_some_and(|room| room.kind == FacilityKind::Workshop)
            })
            .filter_map(|placement| {
                shift
                    .assignment
                    .operators_in(&placement.room_id)
                    .iter()
                    .find(|op| op.name == placement.operator_name)
                    .map(|op| (placement.clone(), op.clone()))
            })
            .collect();
        let placed_workers = base_work_placements.iter().map(|(_, op)| op.name.clone());
        current_work_by_shift[index].extend(placed_workers.clone());
        if track_team_members && !base_work_placements.is_empty() {
            if let Some(team) = shift
                .active_teams
                .first()
                .and_then(|label| report.teams.iter_mut().find(|team| team.label == *label))
            {
                team.operators.extend(placed_workers);
                team.operators.sort();
                team.operators.dedup();
            }
        }

        for cont_idx in index + 1..continuation_end {
            let assignment = &mut report.shifts[cont_idx].assignment;
            let mut occupied = assignment.occupied_operator_names();
            let mut inherited_placements = Vec::new();
            for (placement, operator) in &base_work_placements {
                let crew = assignment.operators_in(&placement.room_id);
                if !crew.iter().any(|op| op.name == operator.name) {
                    if !occupied.insert(operator.name.clone()) {
                        continue;
                    }
                    let mut crew = crew.to_vec();
                    crew.push(operator.clone());
                    assignment.set_room(placement.room_id.clone(), crew);
                }
                current_work_by_shift[cont_idx].insert(operator.name.clone());
                inherited_placements.push(placement.clone());
            }
            crate::layout::deferred_support::materialize_linear_supports(
                blueprint,
                assignment,
                &support_operbox,
                instances,
                table,
                plan.support_combinations_enable,
                plan.auto_rotation,
                &ordinary_rest_by_shift[cont_idx],
                Some(&|_, _| false),
            );
            // Restore provenance after dorm support materialization clears old placements.
            assignment
                .deferred_support_placements
                .extend(inherited_placements);
        }
    }
    Ok(())
}

pub(super) fn rotation_dorm_warnings(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    shifts: &[TeamShiftResult],
) -> Result<Vec<String>> {
    Ok(dorm_finalizer::warnings(blueprint, operbox, shifts)?
        .into_iter()
        .map(dorm_finalizer::render_warning)
        .collect())
}

pub(super) fn finalize_timed_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    initial_mood: f64,
    fiammetta_enable: bool,
    report: RotationDraft,
    cancel: &crate::cancel::CancelToken,
) -> Result<TeamRotationReport> {
    cancel.check()?;
    let draft_mood_model = report.mood_model;
    let mut report = report.report;
    let total_started = Instant::now();
    let _cycle_hours =
        validate_rotation_duration_hours(report.shifts.iter().map(|shift| shift.duration_hours))?;
    let all_shift_hours: Vec<f64> = report
        .shifts
        .iter()
        .map(|shift| shift.duration_hours)
        .collect();
    let total_before = crate::profile::solver_perf_snapshot();
    let stage_started = Instant::now();
    let stage_before = total_before;
    let mut stage_after;
    for shift in &mut report.shifts {
        cancel.check()?;
        shift.efficiencies = if shift.transition == ShiftTransition::FiammettaOnly {
            let target_room = shift.fiammetta.as_ref().map(|action| &action.room_id);
            match score_fiammetta_continuation(
                blueprint,
                &shift.assignment,
                instances,
                table,
                target_room,
                draft_mood_model.as_deref(),
                cancel,
            ) {
                Ok(scores) => scores,
                Err(error) => return Err(error),
            }
        } else {
            match evaluate_base_assignment_efficiencies_with_model_and_cancel(
                blueprint,
                &shift.assignment,
                instances,
                table,
                shift.duration_hours,
                draft_mood_model.as_deref(),
                cancel,
            ) {
                Ok(scores) => scores,
                Err(error) => return Err(error),
            }
        };
        clear_production_efficiencies(blueprint, &mut shift.assignment);
        shift.weighted_trade = shift
            .efficiencies
            .try_weighted_trade_for_shifts(shift.duration_hours, &all_shift_hours)?;
        shift.weighted_manufacture = shift
            .efficiencies
            .try_weighted_manufacture_for_shifts(shift.duration_hours, &all_shift_hours)?;
        shift.weighted_power = shift
            .efficiencies
            .try_weighted_power_for_shifts(shift.duration_hours, &all_shift_hours)?;
        annotate_assignment(blueprint, &mut shift.assignment);
        print_trade_rotation_debug(
            &format!("finalize shift {} output", shift.index + 1),
            &shift.assignment,
        );
    }
    stage_after = crate::profile::solver_perf_snapshot();
    crate::profile::emit_solver_stage(
        "rotation_finalize",
        "rescore",
        "ok",
        stage_started.elapsed(),
        stage_before,
        stage_after,
    );
    let (daily_trade, daily_manufacture, daily_power) = crate::schedule::try_cycle_weighted_totals(
        report
            .shifts
            .iter()
            .map(|shift| (shift.duration_hours, &shift.efficiencies)),
        None,
    )?;
    report.daily = DailyTotals {
        trade: daily_trade,
        manufacture: daily_manufacture,
        power: daily_power,
        production: super::super::average_assignment_production(
            blueprint,
            &report
                .shifts
                .iter()
                .map(|shift| (shift.duration_hours, &shift.efficiencies))
                .collect::<Vec<_>>(),
        ),
    };
    let mut construction_warnings: Vec<_> = report
        .warnings
        .into_iter()
        .filter(|warning| warning.starts_with(FINAL_INVARIANT_WARNING_PREFIX))
        .collect();
    construction_warnings.extend(
        report
            .shifts
            .iter()
            .flat_map(|shift| &shift.assignment.construction_warnings)
            .map(|message| format!("rotation_construction: {message}")),
    );
    report.warnings = rotation_shortfall_warnings(blueprint, &report.shifts);
    match rotation_dorm_warnings(blueprint, operbox, &report.shifts) {
        Ok(warnings) => report.warnings.extend(warnings),
        Err(Error::ScheduleQuality(message)) => {
            construction_warnings.push(format!("{FINAL_INVARIANT_WARNING_PREFIX} {message}"))
        }
        Err(error) => return Err(error),
    }
    report
        .warnings
        .extend(rotation_cycle_rest_warnings(blueprint, &report));
    let issues = invariants::collect_final_rotation_issues_with_model(
        blueprint,
        operbox,
        instances,
        table,
        &report,
        initial_mood,
        Some(fiammetta_enable),
        draft_mood_model.as_deref(),
        cancel,
    )?;
    report.warnings.extend(construction_warnings);
    report.warnings.extend(issues.into_iter().map(|issue| {
        format!(
            "{FINAL_INVARIANT_WARNING_PREFIX} {}: {}",
            issue.rule, issue.message
        )
    }));
    let mut seen = HashSet::new();
    report
        .warnings
        .retain(|message| seen.insert(message.clone()));
    stage_after = crate::profile::solver_perf_snapshot();
    crate::profile::emit_solver_stage(
        "rotation_finalize",
        "total",
        "ok",
        total_started.elapsed(),
        total_before,
        stage_after,
    );
    Ok(report)
}

pub(super) fn try_continuation_efficiency(
    total: Efficiency,
    first: Efficiency,
) -> Result<Efficiency> {
    let millis = 2_i128 * i128::from(total.millis()) - i128::from(first.millis());
    Efficiency::try_from_millis(millis)
}

fn try_continuation_f64(total: f64, first: f64) -> Result<f64> {
    let value = 2.0 * total - first;
    if !total.is_finite() || !first.is_finite() || !value.is_finite() {
        return Err(Error::msg(format!(
            "continuation output arithmetic overflow (total={total}, first={first})"
        )));
    }
    Ok(value)
}

pub(super) fn try_continuation_room_line(
    total: &RoomEfficiencyLine,
    first: &RoomEfficiencyLine,
) -> Result<RoomEfficiencyLine> {
    Ok(RoomEfficiencyLine {
        room_id: total.room_id.clone(),
        operator_count: total.operator_count,
        operator_efficiency: try_continuation_efficiency(
            total.operator_efficiency,
            first.operator_efficiency,
        )?,
        base_efficiency: try_continuation_efficiency(total.base_efficiency, first.base_efficiency)?,
        station_efficiency: try_continuation_efficiency(
            total.station_efficiency,
            first.station_efficiency,
        )?,
        global_efficiency: try_continuation_efficiency(
            total.global_efficiency,
            first.global_efficiency,
        )?,
        total_efficiency: try_continuation_efficiency(
            total.total_efficiency,
            first.total_efficiency,
        )?,
        final_efficiency: try_continuation_efficiency(
            total.final_efficiency,
            first.final_efficiency,
        )?,
        order_multiplier: total.order_multiplier,
        equivalent_efficiency: try_continuation_efficiency(
            total.equivalent_efficiency,
            first.equivalent_efficiency,
        )?,
        trade_output_per_day: try_continuation_f64(
            total.trade_output_per_day,
            first.trade_output_per_day,
        )?,
        gold_consumption_per_day: try_continuation_f64(
            total.gold_consumption_per_day,
            first.gold_consumption_per_day,
        )?,
        originium_shards_per_day: try_continuation_f64(
            total.originium_shards_per_day,
            first.originium_shards_per_day,
        )?,
        unit_trade_per_day: total.unit_trade_per_day,
        unit_gold_per_day: total.unit_gold_per_day,
        unit_originium_per_day: total.unit_originium_per_day,
        trade_rule_id: total.trade_rule_id.clone(),
        trade_equivalent_skill_efficiency: total.trade_equivalent_skill_efficiency,
        manufacture_storage_limit: total.manufacture_storage_limit,
        manufacture_unit_output_per_day: total.manufacture_unit_output_per_day,
        manufacture_output_per_day: try_continuation_f64(
            total.manufacture_output_per_day,
            first.manufacture_output_per_day,
        )?,
        trade_equivalent_efficiency: try_continuation_efficiency(
            total.trade_equivalent_efficiency,
            first.trade_equivalent_efficiency,
        )?,
        gold_equivalent_efficiency: try_continuation_efficiency(
            total.gold_equivalent_efficiency,
            first.gold_equivalent_efficiency,
        )?,
        combined_output_value: try_continuation_efficiency(
            total.combined_output_value,
            first.combined_output_value,
        )?,
        trade_efficiency: try_continuation_efficiency(
            total.trade_efficiency,
            first.trade_efficiency,
        )?,
        trade_skill_efficiency: try_continuation_efficiency(
            total.trade_skill_efficiency,
            first.trade_skill_efficiency,
        )?,
        mechanic_equivalent_efficiency: total.mechanic_equivalent_efficiency,
        manufacture_efficiency: try_continuation_efficiency(
            total.manufacture_efficiency,
            first.manufacture_efficiency,
        )?,
        manufacture_skill_efficiency: try_continuation_efficiency(
            total.manufacture_skill_efficiency,
            first.manufacture_skill_efficiency,
        )?,
        power_efficiency: try_continuation_efficiency(
            total.power_efficiency,
            first.power_efficiency,
        )?,
        power_skill_efficiency: try_continuation_efficiency(
            total.power_skill_efficiency,
            first.power_skill_efficiency,
        )?,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn score_fiammetta_continuation(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    target_room: Option<&RoomId>,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<ShiftEfficiencies> {
    cancel.check()?;
    let first = evaluate_base_assignment_efficiencies_with_model_and_cancel(
        blueprint, assignment, instances, table, 8.0, mood_model, cancel,
    )?;
    let total = evaluate_base_assignment_efficiencies_with_model_and_cancel(
        blueprint, assignment, instances, table, 16.0, mood_model, cancel,
    )?;
    let first_by_room: HashMap<_, _> = first
        .room_lines
        .iter()
        .map(|line| (line.room_id.as_str(), line))
        .collect();
    let room_lines: Vec<_> = total
        .room_lines
        .iter()
        .map(|line| {
            let first_line = first_by_room.get(line.room_id.as_str()).ok_or_else(|| {
                Error::msg(format!(
                    "8h and 16h room sets mismatch for room {}",
                    line.room_id
                ))
            })?;
            if target_room.is_some_and(|room| line.room_id == room.0) {
                Ok((*first_line).clone())
            } else {
                try_continuation_room_line(line, first_line)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ShiftEfficiencies {
        trade_efficiency: Efficiency::try_sum(room_lines.iter().map(|line| line.trade_efficiency))?,
        manufacture_efficiency: Efficiency::try_sum(
            room_lines.iter().map(|line| line.manufacture_efficiency),
        )?,
        power_efficiency: crate::power::try_aggregate_power_efficiency(
            room_lines.iter().map(|line| line.power_efficiency),
        )?,
        room_lines,
    })
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub(super) fn build_rotation_report_shell(
    profile: TimedRotationProfile,
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    owners: Vec<OwnedRotationAssignment>,
    teams: Vec<TeamAssignment>,
    states: Vec<RotationStateSpec>,
    started: Instant,
) -> Result<RotationDraft> {
    build_rotation_report_shell_with_model(
        profile, blueprint, instances, table, owners, teams, states, None, started,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_rotation_report_shell_with_model(
    profile: TimedRotationProfile,
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    owners: Vec<OwnedRotationAssignment>,
    teams: Vec<TeamAssignment>,
    states: Vec<RotationStateSpec>,
    mood_model: Option<Arc<MoodModel>>,
    started: Instant,
) -> Result<RotationDraft> {
    if owners.is_empty() || states.is_empty() {
        return Err(Error::msg("timed rotation requires assignments and states"));
    }
    let mut shifts = Vec::with_capacity(states.len());
    for (index, state) in states.iter().enumerate() {
        let owner = owners.get(state.owner_index).ok_or_else(|| {
            Error::msg(format!(
                "rotation state {} references missing plan owner {}",
                index + 1,
                state.owner_index
            ))
        })?;
        shifts.push(TeamShiftResult {
            index,
            plan_index: state.owner_index,
            duration_hours: state.duration_hours,
            active_teams: state.active_teams.clone(),
            resting_team: state.resting_team,
            assignment: owner.assignment.clone(),
            fiammetta: state.fiammetta.clone(),
            dorm_rest: state.dorm_rest.clone(),
            drone: drone_action(blueprint, state.transition),
            transition: state.transition,
            efficiencies: ShiftEfficiencies::default(),
            weighted_trade: Efficiency::ZERO,
            weighted_manufacture: Efficiency::ZERO,
            weighted_power: Efficiency::ZERO,
        });
    }
    let assignment_plans: Vec<_> = owners.iter().map(|owner| owner.plan.clone()).collect();
    let runtime_shift_binds = assignment_plans
        .iter()
        .flat_map(shift_binds_from_plan)
        .collect();
    let peak_plan = assignment_plans[0].clone();
    let resolved_model = resolve_mood_model(mood_model.as_deref())?;
    let initial_mood = resolved_model.mood_cap;
    let peak_mood_eta = Some(try_shift_eta_with_runtime(
        resolved_model,
        blueprint,
        &owners[0].assignment,
        instances,
        table,
    )?);
    let report = RotationDraft {
        prepared: false,
        mood_model,
        report: TeamRotationReport {
            profile,
            auxiliary_initial_mood: initial_mood,
            peak_plan,
            assignment_plans,
            runtime_shift_binds,
            peak_mood_eta,
            teams,
            shifts,
            daily: DailyTotals::default(),
            warnings: Vec::new(),
            elapsed: started.elapsed(),
        },
    };
    Ok(report)
}
