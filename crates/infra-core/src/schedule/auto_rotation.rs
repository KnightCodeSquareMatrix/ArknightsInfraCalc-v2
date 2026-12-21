//! 每站主力/替补排班。选人、互斥和普通完成复用公共排班 owner。
use serde::Serialize;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    AssignBaseOptions, AssignShiftResult, AssignedOperator, AssignmentPlan, BaseAssignment,
    BaseBlueprint, FacilityKind, RoomId,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

mod invariants;
pub(crate) use invariants::assert_auto_rotation_invariants_with_model_and_cancel;
pub use invariants::{
    assert_auto_rotation_invariants, assert_auto_rotation_invariants_with_cancel,
};

pub(super) const FALLBACK_WARNING: &str =
    "可用干员太少，部分设施无法使用有技能的干员，已使用 Fallback 随机补位。";

#[derive(Debug, Clone, Serialize)]
pub struct AutoRoomRotation {
    pub room_id: RoomId,
    pub facility: FacilityKind,
    pub main: AutoRoomState,
    pub backup: AutoRoomState,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoRoomState {
    pub operators: Vec<AssignedOperator>,
    pub efficiency: Option<crate::layout::RoomEfficiencySnapshot>,
    pub power_charge_efficiency: Option<crate::Efficiency>,
    pub support_speed_bonus_pct: Option<f64>,
    pub recycle_efficiency: Option<crate::recycle::RecycleEfficiency>,
    pub control_effects: Option<AutoControlEffects>,
    pub evaluation_hours: f64,
    pub first_red_face: Option<String>,
    pub missing_seats: usize,
    pub complete: bool,
}

/// 中枢实际结算的静态加成；沿用效果账本，不在排班层重算机制。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutoControlEffects {
    pub trade_bonus_pct: f64,
    pub manufacture_gold_bonus_pct: f64,
    pub manufacture_battle_record_bonus_pct: f64,
    pub manufacture_originium_bonus_pct: f64,
    pub office_speed_bonus_pct: f64,
    pub meeting_speed_bonus_pct: f64,
}

impl AutoControlEffects {
    pub(super) fn from_layout(layout: &crate::layout::LayoutContext) -> Self {
        use crate::types::RecipeKind;
        let normalize = |v: f64| if v == 0.0 { 0.0 } else { v };
        Self {
            trade_bonus_pct: normalize(layout.global_inject.trade_eff_pct()),
            manufacture_gold_bonus_pct: normalize(
                layout.global_inject.manu_eff_for(RecipeKind::Gold),
            ),
            manufacture_battle_record_bonus_pct: normalize(
                layout.global_inject.manu_eff_for(RecipeKind::BattleRecord),
            ),
            manufacture_originium_bonus_pct: normalize(
                layout.global_inject.manu_eff_for(RecipeKind::Originium),
            ),
            office_speed_bonus_pct: normalize(layout.control_office_hire_spd_pct),
            meeting_speed_bonus_pct: normalize(layout.control_meeting_speed_pct),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoRotationReport {
    pub mode: &'static str,
    pub timing: super::AutoRotationTiming,
    pub complete: bool,
    pub rooms: Vec<AutoRoomRotation>,
    pub constant_dorm_support: Vec<(RoomId, Vec<AssignedOperator>)>,
    pub main_assignment: BaseAssignment,
    pub backup_assignment: BaseAssignment,
    pub assignment_plans: Vec<AssignmentPlan>,
    pub fiammetta: AutoFiammettaConfig,
    pub warnings: Vec<String>,
}

/// Confirmed continuous targets and a repeated Fiammetta service cycle.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutoFiammettaConfig {
    pub enabled: bool,
    pub available: bool,
    pub priority: Vec<String>,
    pub targets: Vec<AutoFiammettaTarget>,
    pub dorm_room_id: Option<RoomId>,
    pub service_period_hours: f64,
    pub recovery_per_hour: f64,
    pub exchanges: Vec<super::fiammetta_events::FiammettaExchange>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutoFiammettaTarget {
    pub target: String,
    pub room_id: RoomId,
    pub state: &'static str,
}

#[allow(clippy::too_many_arguments)]
fn configure_auto_fiammetta(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    enabled: bool,
    targets: &[(String, RoomId)],
    dorm_room_id: Option<RoomId>,
    period: f64,
    assignments: [&BaseAssignment; 2],
    instances: &OperatorInstances,
    table: &SkillTable,
    model: &crate::mood::MoodModel,
) -> Result<AutoFiammettaConfig> {
    let priority = super::fiammetta_return_priority(blueprint);
    let available = operbox.owns("菲亚梅塔");
    if let Some(dorm_id) = &dorm_room_id {
        let dorm = blueprint
            .room(dorm_id)
            .ok_or_else(|| Error::FiammettaCandidateUnavailable("Fiammetta dorm absent".into()))?;
        if dorm.kind != FacilityKind::Dormitory
            || assignments.iter().any(|assignment| {
                assignment
                    .room_of_operator(super::fiammetta_events::FIAMMETTA_NAME)
                    .map(|room| &room.room_id)
                    != Some(dorm_id)
                    || assignment.operators_in(dorm_id).len() >= dorm.operator_capacity()
            })
        {
            return Err(Error::FiammettaCandidateUnavailable(
                "Fiammetta dorm has no exchange seat".into(),
            ));
        }
    }
    let drains = continuous_target_drains_with_model(
        blueprint,
        instances,
        table,
        assignments,
        targets,
        Some(model),
    )?;
    let exchanges = super::fiammetta_events::continuous_exchanges(model, &drains, period)?;
    Ok(AutoFiammettaConfig {
        enabled,
        available,
        priority: priority.into_iter().map(str::to_string).collect(),
        targets: targets
            .iter()
            .map(|(target, room_id)| AutoFiammettaTarget {
                target: target.clone(),
                room_id: room_id.clone(),
                state: "continuous",
            })
            .collect(),
        dorm_room_id,
        service_period_hours: period,
        recovery_per_hour: super::fiammetta_events::recovery_rate(model),
        exchanges,
    })
}

/// Each room can switch independently. Use the worst actual local/control drain
/// for each supported target, without imposing new admission on other workers.
#[allow(dead_code)]
pub(super) fn continuous_target_drains(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    assignments: [&BaseAssignment; 2],
    targets: &[(String, RoomId)],
) -> Result<Vec<(String, f64)>> {
    continuous_target_drains_with_model(blueprint, instances, table, assignments, targets, None)
}

pub(super) fn continuous_target_drains_with_model(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    assignments: [&BaseAssignment; 2],
    targets: &[(String, RoomId)],
    mood_model: Option<&crate::mood::MoodModel>,
) -> Result<Vec<(String, f64)>> {
    let model = crate::mood::resolve_mood_model(mood_model)?;
    let mut drains = vec![0.0_f64; targets.len()];
    for assignment in assignments {
        for control in assignments {
            let mut trial = assignment.clone();
            for room in blueprint
                .rooms
                .iter()
                .filter(|room| room.kind == FacilityKind::ControlCenter)
            {
                trial.set_room(room.id.clone(), control.operators_in(&room.id).to_vec());
            }
            let eta = crate::mood::try_shift_eta_with_runtime(
                model, blueprint, &trial, instances, table,
            )?;
            for (index, (target, room)) in targets.iter().enumerate() {
                let entry = eta
                    .per_op
                    .iter()
                    .find(|entry| entry.name == *target && entry.room_id == room.0)
                    .ok_or_else(|| {
                        Error::FiammettaCandidateUnavailable(
                            "continuous target missing from its production room".into(),
                        )
                    })?;
                drains[index] = drains[index].max(entry.drain_per_hour.max(0.0));
            }
        }
    }
    Ok(targets
        .iter()
        .zip(drains)
        .map(|((target, _), drain)| (target.clone(), drain))
        .collect())
}

fn fallback_empty_shift(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    seed: &BaseAssignment,
) -> Result<AssignShiftResult> {
    let mut assignment = seed.clone();
    assignment.auto_rotation = true;
    assignment.work_hours = Some(options.shift_hours);
    let mut plan = AssignmentPlan::empty();
    plan.auto_rotation = true;
    let mut result = AssignShiftResult { assignment, plan };
    crate::layout::complete_standalone_assignment(
        blueprint,
        operbox,
        instances,
        table,
        options,
        &mut result,
    )?;
    Ok(result)
}

pub fn schedule_auto_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    timing: super::AutoRotationTiming,
) -> Result<AutoRotationReport> {
    timing.validate()?;
    let fiammetta_enabled = options.fiammetta_enable;
    let source_operbox = operbox;
    let mut options = options.clone();
    options.auto_rotation = true;
    // 静态配置单独消费请求开关；公共选人仍不生成定时动作。
    options.fiammetta_enable = false;
    options.control_work_hours = Some(timing.shift_hours[0]);
    options.registry_sustain_hours = None;
    options.skip_standalone_control = true;
    options.shift_hours = timing.shift_hours[0];
    let model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
    if options.mood_model.is_some() {
        model.validate()?;
    }
    options.mood = Some(model.mood_cap);
    let source = operbox.excluding(&["菲亚梅塔".to_string()].into_iter().collect());
    let operbox = source.with_auto_roster_eta_with_model(
        blueprint,
        instances,
        timing.shift_hours[0],
        Some(model),
    )?;
    let mut seed = BaseAssignment::default();
    seed.auto_rotation = true;
    seed.work_hours = Some(options.shift_hours);
    let mut main = match super::team_rotation::solve_owned_peak_seed(
        blueprint,
        &operbox,
        instances,
        table,
        &options,
        timing.shift_hours[0],
        &seed,
    ) {
        Ok(main) => {
            let mut main = AssignShiftResult {
                assignment: main.assignment,
                plan: main.plan,
            };
            crate::layout::complete_standalone_assignment(
                blueprint, &operbox, instances, table, &options, &mut main,
            )?;
            main
        }
        Err(Error::NoCandidate(_)) => {
            fallback_empty_shift(blueprint, &operbox, instances, table, &options, &seed)?
        }
        Err(error) => return Err(error),
    };
    // 第一次完整主力的工作名单在此冻结；菲亚仅允许已确认目标同房续班。
    let mut backup_options = options.clone();
    backup_options.shift_hours = timing.shift_hours[1];
    backup_options.control_work_hours = Some(timing.shift_hours[1]);
    let backup_operbox = source.with_auto_roster_eta_with_model(
        blueprint,
        instances,
        timing.shift_hours[1],
        Some(model),
    )?;
    let period = timing.shift_hours[0].min(timing.shift_hours[1]);
    let solve_backup =
        |main: &AssignShiftResult, targets: &[(String, RoomId)]| -> Result<AssignShiftResult> {
            let backup = super::team_rotation::solve_policy_backup_with_continuous_targets(
                blueprint,
                &backup_operbox,
                instances,
                table,
                &backup_options,
                &main.assignment,
                timing.shift_hours[1],
                targets,
            )?;
            let mut excluded = main.assignment.work_position_operator_names(blueprint);
            for (target, _) in targets {
                excluded.remove(target);
            }
            let available = backup_operbox.excluding(&excluded);
            let mut backup = AssignShiftResult {
                assignment: backup.assignment,
                plan: backup.plan,
            };
            crate::layout::complete_standalone_assignment(
                blueprint,
                &available,
                instances,
                table,
                &backup_options,
                &mut backup,
            )?;
            Ok(backup)
        };
    let mut selected_targets = Vec::new();
    let mut selected_backup = None;
    let mut selected_dorm = None;
    if fiammetta_enabled && source_operbox.owns(super::fiammetta_events::FIAMMETTA_NAME) {
        // Reserve Fiammetta plus one temporary target seat without evicting supports.
        if let Some(dorm) = blueprint
            .rooms
            .iter()
            .filter(|room| {
                room.kind == FacilityKind::Dormitory
                    && room.operator_capacity() >= main.assignment.operators_in(&room.id).len() + 2
            })
            .min_by_key(|room| main.assignment.operators_in(&room.id).len())
        {
            let mut candidate_main = main.clone();
            let mut dorm_members = candidate_main.assignment.operators_in(&dorm.id).to_vec();
            dorm_members.push(AssignedOperator::from_progress(
                super::fiammetta_events::FIAMMETTA_NAME,
                source_operbox
                    .progress_of(super::fiammetta_events::FIAMMETTA_NAME)
                    .unwrap(),
            ));
            candidate_main
                .assignment
                .set_room(dorm.id.clone(), dorm_members);
            for target in super::fiammetta_return_priority(blueprint) {
                options.cancel.check()?;
                let Some(room) = super::team_rotation::fiammetta_assignment_target_room(
                    blueprint,
                    &main.assignment,
                    target,
                ) else {
                    continue;
                };
                if !backup_operbox.admits_facility(target, blueprint.room(&room).unwrap().kind) {
                    continue;
                }
                let mut targets = selected_targets.clone();
                targets.push((target.to_string(), room));
                // Reject unsupported proposals before rebuilding the backup roster.
                match configure_auto_fiammetta(
                    blueprint,
                    source_operbox,
                    true,
                    &targets,
                    Some(dorm.id.clone()),
                    period,
                    [&candidate_main.assignment, &candidate_main.assignment],
                    instances,
                    table,
                    model,
                ) {
                    Ok(_) => {}
                    Err(Error::FiammettaCandidateUnavailable(_)) => continue,
                    Err(error) => return Err(error),
                }
                let mut backup = match solve_backup(&candidate_main, &targets) {
                    Ok(backup) => backup,
                    Err(
                        Error::NoCandidate(_)
                        | Error::FiammettaCandidateUnavailable(_)
                        | Error::OptionalTradeRoleInfeasible { .. }
                        | Error::GoldFlowCoreInfeasible { .. }
                        | Error::ManufactureAnchoredCompletionInfeasible { .. },
                    ) => continue,
                    Err(error) => return Err(error),
                };
                match configure_auto_fiammetta(
                    blueprint,
                    source_operbox,
                    true,
                    &targets,
                    Some(dorm.id.clone()),
                    period,
                    [&candidate_main.assignment, &backup.assignment],
                    instances,
                    table,
                    model,
                ) {
                    Ok(_) => {}
                    Err(Error::FiammettaCandidateUnavailable(_)) => continue,
                    Err(error) => return Err(error),
                }
                // Both Plan states declare the same supported production targets.
                backup
                    .plan
                    .active_dependencies
                    .push(crate::layout::ActiveDependency {
                        consumers: targets.iter().map(|(target, _)| target.clone()).collect(),
                        required: vec![super::fiammetta_events::FIAMMETTA_NAME.to_string()],
                    });
                selected_targets = targets;
                selected_backup = Some(backup);
                selected_dorm = Some(dorm.id.clone());
            }
            if selected_backup.is_some() {
                main = candidate_main;
                main.plan
                    .active_dependencies
                    .push(crate::layout::ActiveDependency {
                        consumers: selected_targets
                            .iter()
                            .map(|(target, _)| target.clone())
                            .collect(),
                        required: vec![super::fiammetta_events::FIAMMETTA_NAME.to_string()],
                    });
            }
        }
    }
    let mut backup = match selected_backup {
        Some(backup) => backup,
        None => match solve_backup(&main, &[]) {
            Ok(backup) => backup,
            Err(Error::NoCandidate(_)) => {
                let excluded = main.assignment.work_position_operator_names(blueprint);
                let available = backup_operbox.excluding(&excluded);
                let mut backup_seed = BaseAssignment::default();
                backup_seed.auto_rotation = true;
                backup_seed.work_hours = Some(timing.shift_hours[1]);
                for room in blueprint
                    .rooms
                    .iter()
                    .filter(|room| room.kind == FacilityKind::Dormitory)
                {
                    backup_seed.set_room(
                        room.id.clone(),
                        main.assignment.operators_in(&room.id).to_vec(),
                    );
                }
                fallback_empty_shift(
                    blueprint,
                    &available,
                    instances,
                    table,
                    &backup_options,
                    &backup_seed,
                )?
            }
            Err(error) => return Err(error),
        },
    };
    // 两态宿舍保持一致（仅可能包含菲亚梅塔，不再存在主动宿舍挂件）。
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Dormitory)
    {
        main.assignment.set_room(
            room.id.clone(),
            backup.assignment.operators_in(&room.id).to_vec(),
        );
    }
    crate::layout::assign::refresh_final_standalone_efficiency(
        blueprint,
        instances,
        table,
        &options,
        &mut main.assignment,
    )?;
    crate::layout::assign::refresh_final_standalone_efficiency(
        blueprint,
        instances,
        table,
        &backup_options,
        &mut backup.assignment,
    )?;
    main.plan.resolve_actual_producer_dependencies(
        blueprint,
        &main.assignment,
        instances,
        table,
    )?;
    backup.plan.resolve_actual_producer_dependencies(
        blueprint,
        &backup.assignment,
        instances,
        table,
    )?;
    let main_eta = crate::mood::try_shift_eta_with_runtime(
        model,
        blueprint,
        &main.assignment,
        instances,
        table,
    )?;
    let backup_eta = crate::mood::try_shift_eta_with_runtime(
        model,
        blueprint,
        &backup.assignment,
        instances,
        table,
    )?;
    let effective_mood = options.effective_mood()?;
    let main_resolved = crate::layout::resolve_base(
        blueprint,
        &main.assignment.for_final_efficiency_eval(),
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    let backup_resolved = crate::layout::resolve_base(
        blueprint,
        &backup.assignment.for_final_efficiency_eval(),
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    let mut warnings = Vec::new();
    let rooms: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|room| crate::layout::ordinary_workplace(room.kind))
        .map(|room| {
            let state = |assignment: &BaseAssignment,
                         eta: &crate::mood::ShiftEta,
                         resolved: &crate::layout::ResolvedBase|
             -> Result<AutoRoomState> {
                let members = assignment.operators_in(&room.id);
                let bottleneck = eta
                    .per_op
                    .iter()
                    .filter(|entry| entry.room_id == room.id.0)
                    .filter(|entry| {
                        !selected_targets
                            .iter()
                            .any(|(target, _)| *target == entry.name)
                    })
                    .filter_map(|entry| {
                        entry
                            .workable_hours
                            .map(|hours| (entry.name.clone(), hours))
                    })
                    .min_by(|left, right| left.1.total_cmp(&right.1));
                Ok(AutoRoomState {
                    operators: members.to_vec(),
                    efficiency: assignment.efficiency_in(&room.id).cloned(),
                    power_charge_efficiency: (room.kind == FacilityKind::PowerPlant).then(|| {
                        assignment
                            .efficiency_in(&room.id)
                            .map_or(crate::Efficiency::ZERO, |snapshot| {
                                snapshot.power_final_efficiency
                            })
                    }),
                    support_speed_bonus_pct: resolved
                        .office_rooms
                        .iter()
                        .chain(&resolved.meeting_rooms)
                        .find(|support| support.id == room.id)
                        .and_then(|support| support.result.as_ref())
                        .map(|result| result.total_speed_bonus_pct),
                    recycle_efficiency: (room.kind == FacilityKind::Recycle)
                        .then(|| {
                            crate::recycle::evaluate_recycle(room.level, members, instances, table)
                        })
                        .transpose()?,
                    control_effects: (room.kind == FacilityKind::ControlCenter)
                        .then(|| AutoControlEffects::from_layout(&resolved.layout)),
                    evaluation_hours: assignment.work_hours.expect("auto request work duration"),
                    first_red_face: bottleneck.map(|(name, _)| name),
                    missing_seats: room.operator_capacity().saturating_sub(members.len()),
                    complete: members.len() == room.operator_capacity(),
                })
            };
            Ok(AutoRoomRotation {
                room_id: room.id.clone(),
                facility: room.kind,
                main: state(&main.assignment, &main_eta, &main_resolved)?,
                backup: state(&backup.assignment, &backup_eta, &backup_resolved)?,
            })
        })
        .collect::<Result<_>>()?;
    for room in &rooms {
        for (label, state) in [("主力", &room.main), ("替补", &room.backup)] {
            if !state.complete {
                warnings.push(format!(
                    "{} {}缺{}人，排班不完整",
                    room.room_id.0, label, state.missing_seats
                ));
            }
        }
    }
    if !main.assignment.fallback_operators.is_empty()
        || !backup.assignment.fallback_operators.is_empty()
    {
        warnings.push(FALLBACK_WARNING.to_string());
    }
    let constant_dorm_support = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Dormitory)
        .filter_map(|room| {
            let members = main.assignment.operators_in(&room.id);
            (!members.is_empty()).then(|| (room.id.clone(), members.to_vec()))
        })
        .collect();
    let mut report = AutoRotationReport {
        mode: "auto_rotation",
        timing,
        complete: rooms
            .iter()
            .all(|room| room.main.complete && room.backup.complete),
        rooms,
        constant_dorm_support,
        fiammetta: configure_auto_fiammetta(
            blueprint,
            source_operbox,
            fiammetta_enabled,
            &selected_targets,
            selected_dorm,
            period,
            [&main.assignment, &backup.assignment],
            instances,
            table,
            model,
        )?,
        main_assignment: main.assignment,
        backup_assignment: backup.assignment,
        assignment_plans: vec![main.plan, backup.plan],
        warnings,
    };
    report
        .warnings
        .extend(invariants::auto_work_duration_issues_with_model(
            blueprint,
            instances,
            table,
            &report,
            Some(model),
            &options.cancel,
        )?);
    Ok(report)
}
