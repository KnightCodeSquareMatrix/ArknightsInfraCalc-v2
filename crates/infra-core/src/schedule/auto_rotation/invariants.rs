use crate::cancel::CancelToken;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    AssignBaseOptions, BaseAssignment, BaseBlueprint, FacilityKind, RoomId, RoomProduct,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::{
    continuous_target_drains_with_model, AutoControlEffects, AutoRotationReport, FALLBACK_WARNING,
};

pub fn assert_auto_rotation_invariants(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &AutoRotationReport,
    fiammetta_enabled: bool,
) -> Result<()> {
    assert_auto_rotation_invariants_with_cancel(
        blueprint,
        operbox,
        instances,
        table,
        report,
        fiammetta_enabled,
        &CancelToken::none(),
    )
}

pub fn assert_auto_rotation_invariants_with_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &AutoRotationReport,
    fiammetta_enabled: bool,
    cancel: &CancelToken,
) -> Result<()> {
    assert_auto_rotation_invariants_with_model_and_cancel(
        blueprint,
        operbox,
        instances,
        table,
        report,
        fiammetta_enabled,
        None,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assert_auto_rotation_invariants_with_model_and_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &AutoRotationReport,
    fiammetta_enabled: bool,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    if report.mode != "auto_rotation" || report.assignment_plans.len() != 2 {
        return Err(Error::msg("assert-invariants auto_report_shape failed"));
    }
    crate::layout::assert_auto_rotation_plan_policy(&report.assignment_plans)?;
    report.timing.validate()?;
    let targets = report
        .fiammetta
        .targets
        .iter()
        .map(|target| (target.target.clone(), target.room_id.clone()))
        .collect::<Vec<_>>();
    let priority = super::super::fiammetta_return_priority(blueprint);
    let mut last_priority = None;
    for target in &report.fiammetta.targets {
        let position = priority
            .iter()
            .position(|name| *name == target.target)
            .ok_or_else(|| Error::msg("assert-invariants auto_fiammetta_priority failed"))?;
        if last_priority.is_some_and(|last| position <= last)
            || target.state != "continuous"
            || [&report.main_assignment, &report.backup_assignment]
                .iter()
                .any(|assignment| {
                    super::super::team_rotation::fiammetta_assignment_target_room(
                        blueprint,
                        assignment,
                        &target.target,
                    )
                    .as_ref()
                        != Some(&target.room_id)
                })
            || report.assignment_plans.iter().any(|plan| {
                !plan.active_dependencies.iter().any(|dependency| {
                    dependency.consumers.contains(&target.target)
                        && dependency
                            .required
                            .iter()
                            .any(|name| name == super::super::fiammetta_events::FIAMMETTA_NAME)
                })
            })
            || !report.assignment_plans[1].anchors.iter().any(|anchor| {
                anchor.system_id == "fiammetta_continuous"
                    && anchor.operator == target.target
                    && anchor.room_id.as_ref() == Some(&target.room_id)
            })
        {
            return Err(Error::msg(
                "assert-invariants auto_fiammetta_continuous_placement failed",
            ));
        }
        last_priority = Some(position);
    }
    if !(fiammetta_enabled && operbox.owns(super::super::fiammetta_events::FIAMMETTA_NAME))
        && !targets.is_empty()
    {
        return Err(Error::msg(
            "assert-invariants auto_fiammetta_disabled failed",
        ));
    }
    if targets.is_empty() != report.fiammetta.dorm_room_id.is_none() {
        return Err(Error::msg("assert-invariants auto_fiammetta_dorm failed"));
    }
    for assignment in [&report.main_assignment, &report.backup_assignment] {
        let room = assignment.room_of_operator(super::super::fiammetta_events::FIAMMETTA_NAME);
        if let Some(dorm_id) = &report.fiammetta.dorm_room_id {
            let dorm = blueprint
                .room(dorm_id)
                .ok_or_else(|| Error::msg("assert-invariants auto_fiammetta_dorm failed"))?;
            if dorm.kind != FacilityKind::Dormitory
                || room.map(|room| &room.room_id) != Some(dorm_id)
                || assignment.operators_in(dorm_id).len() >= dorm.operator_capacity()
            {
                return Err(Error::msg("assert-invariants auto_fiammetta_dorm failed"));
            }
        } else if room.is_some() {
            return Err(Error::msg("assert-invariants auto_fiammetta_dorm failed"));
        }
    }
    let model = crate::mood::resolve_mood_model(mood_model)?;
    if mood_model.is_some() {
        model.validate()?;
    }
    let period = report.timing.shift_hours[0].min(report.timing.shift_hours[1]);
    if report.fiammetta.enabled != fiammetta_enabled
        || report.fiammetta.available
            != operbox.owns(super::super::fiammetta_events::FIAMMETTA_NAME)
        || report.fiammetta.priority
            != priority
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        || report.fiammetta.service_period_hours != period
        || report.fiammetta.recovery_per_hour
            != super::super::fiammetta_events::recovery_rate(model)
    {
        return Err(Error::msg(
            "assert-invariants auto_fiammetta_exchange_budget failed",
        ));
    }
    let drains = continuous_target_drains_with_model(
        blueprint,
        instances,
        table,
        [&report.main_assignment, &report.backup_assignment],
        &targets,
        Some(model),
    )?;
    super::super::fiammetta_events::validate_continuous_exchanges(
        model,
        &drains,
        period,
        &report.fiammetta.exchanges,
    )?;
    for assignment in [&report.main_assignment, &report.backup_assignment] {
        for room in blueprint
            .rooms
            .iter()
            .filter(|room| room.kind == FacilityKind::Dormitory)
        {
            if assignment
                .operators_in(&room.id)
                .iter()
                .any(|op| op.name != super::super::fiammetta_events::FIAMMETTA_NAME)
            {
                return Err(Error::msg(
                    "assert-invariants auto_no_dorm_support_operators failed",
                ));
            }
        }
    }
    let expected_rooms = blueprint
        .rooms
        .iter()
        .filter(|room| crate::layout::ordinary_workplace(room.kind))
        .map(|room| &room.id.0)
        .collect::<std::collections::BTreeSet<_>>();
    let actual_rooms = report
        .rooms
        .iter()
        .map(|room| &room.room_id.0)
        .collect::<std::collections::BTreeSet<_>>();
    if expected_rooms != actual_rooms || actual_rooms.len() != report.rooms.len() {
        return Err(Error::msg("assert-invariants auto_room_coverage failed"));
    }
    let expected_dorm = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Dormitory)
        .filter_map(|room| {
            (!report.main_assignment.operators_in(&room.id).is_empty()).then(|| {
                (
                    room.id.clone(),
                    report.main_assignment.operators_in(&room.id).to_vec(),
                )
            })
        })
        .collect::<Vec<_>>();
    if report.constant_dorm_support != expected_dorm
        || blueprint
            .rooms
            .iter()
            .filter(|room| room.kind == FacilityKind::Dormitory)
            .any(|room| {
                report.main_assignment.operators_in(&room.id)
                    != report.backup_assignment.operators_in(&room.id)
            })
    {
        return Err(Error::msg("assert-invariants auto_constant_support failed"));
    }
    let work = report
        .main_assignment
        .work_position_operator_names(blueprint);
    let backup_work = report
        .backup_assignment
        .work_position_operator_names(blueprint);
    let actual_shared = work
        .intersection(&backup_work)
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let allowed_shared = targets
        .iter()
        .map(|(target, _)| target.clone())
        .collect::<std::collections::HashSet<_>>();
    if actual_shared != allowed_shared {
        return Err(Error::msg("assert-invariants auto_work_disjoint failed"));
    }
    for (index, assignment) in [&report.main_assignment, &report.backup_assignment]
        .into_iter()
        .enumerate()
    {
        cancel.check()?;
        let admitted = operbox.with_auto_roster_eta_with_model(
            blueprint,
            instances,
            report.timing.shift_hours[index],
            Some(model),
        )?;
        let mut fallback_seen = std::collections::HashSet::new();
        for name in &assignment.fallback_operators {
            if !fallback_seen.insert(name)
                || !blueprint.rooms.iter().any(|room| {
                    crate::layout::ordinary_workplace(room.kind)
                        && assignment
                            .operators_in(&room.id)
                            .iter()
                            .any(|op| &op.name == name)
                })
            {
                return Err(Error::msg(
                    "assert-invariants auto_fallback_identity failed",
                ));
            }
        }
        for room in &blueprint.rooms {
            if assignment.operators_in(&room.id).iter().any(|operator| {
                !assignment.fallback_operators.contains(&operator.name)
                    && !admitted.admits_facility(&operator.name, room.kind)
            }) {
                return Err(Error::msg(format!(
                    "assert-invariants auto_initial_eta_admission failed: {}",
                    room.id.0
                )));
            }
        }
        if !assignment.auto_rotation
            || assignment.work_hours != Some(report.timing.shift_hours[index])
        {
            return Err(Error::msg(
                "assert-invariants auto_work_duration_input failed",
            ));
        }
        super::super::team_rotation::assert_assignment_identity(
            blueprint,
            operbox,
            assignment,
            &report.assignment_plans[index],
        )?;
        let plan = &report.assignment_plans[index];
        if plan.perception_deferred_eligible {
            return Err(Error::msg(
                "assert-invariants auto_inactive_perception_consumer failed: perception cannot be eligible under auto_rotation",
            ));
        }
        for room in &blueprint.rooms {
            if room.kind == FacilityKind::Dormitory {
                continue;
            }
            for operator in assignment.operators_in(&room.id) {
                if crate::layout::deferred_support::is_perception_consumer_operator(&operator.name)
                    && !plan.has_anchor(&operator.name)
                {
                    return Err(Error::msg(format!(
                        "assert-invariants auto_inactive_perception_consumer failed in room {}: {} placed while perception inactive",
                        room.id.0, operator.name
                    )));
                }
            }
        }
        super::super::shift_bind::validate_assignment_dependency_presence(
            blueprint,
            assignment,
            &report.assignment_plans[index],
        )
        .map_err(Error::msg)?;
        for anchor in &report.assignment_plans[index].anchors {
            if anchor.room_id.as_ref().is_none_or(|room| {
                !assignment
                    .operators_in(room)
                    .iter()
                    .any(|operator| operator.name == anchor.operator)
            }) {
                return Err(Error::msg("assert-invariants auto_plan_placement failed"));
            }
        }
        let eta = crate::mood::try_shift_eta_with_runtime(
            model, blueprint, assignment, instances, table,
        )?;
        let options = AssignBaseOptions {
            auto_rotation: true,
            mood: Some(model.mood_cap),
            shift_hours: report.timing.shift_hours[index],
            mood_model: Some(std::sync::Arc::new(model.clone())),
            cancel: cancel.clone(),
            ..Default::default()
        };
        let selection_resolved = crate::layout::resolve_base(
            blueprint,
            assignment,
            Some(instances),
            Some(table),
            model.mood_cap,
        )?;
        assert_auto_cross_station_disabled(&selection_resolved)?;
        let mut recalculated = assignment.clone();
        recalculated.clear_all_room_efficiencies();
        crate::layout::assign::refresh_final_standalone_efficiency(
            blueprint,
            instances,
            table,
            &options,
            &mut recalculated,
        )?;
        cancel.check()?;
        let final_assignment = assignment.for_final_efficiency_eval();
        let resolved = crate::layout::resolve_base(
            blueprint,
            &final_assignment,
            Some(instances),
            Some(table),
            model.mood_cap,
        )?;
        for room_rotation in &report.rooms {
            cancel.check()?;
            let state = if index == 0 {
                &room_rotation.main
            } else {
                &room_rotation.backup
            };
            let room = blueprint
                .room(&room_rotation.room_id)
                .ok_or_else(|| Error::msg("assert-invariants auto_room_owner failed"))?;
            if assignment.operators_in(&room.id) != state.operators
                || state.missing_seats
                    != room
                        .operator_capacity()
                        .saturating_sub(state.operators.len())
                || state.complete != (state.missing_seats == 0)
            {
                return Err(Error::msg("assert-invariants auto_shortfall failed"));
            }
            if room.kind != room_rotation.facility || !crate::layout::ordinary_workplace(room.kind)
            {
                return Err(Error::msg("assert-invariants auto_room_owner failed"));
            }
            if state.operators.is_empty()
                && (state.efficiency.is_some()
                    || assignment.efficiency_in(&room.id).is_some()
                    || (room.kind == FacilityKind::PowerPlant
                        && state.power_charge_efficiency != Some(crate::Efficiency::ZERO)))
            {
                return Err(Error::msg(
                    "assert-invariants auto_empty_room_efficiency failed",
                ));
            }
            if state.efficiency.as_ref() != recalculated.efficiency_in(&room.id)
                || assignment.efficiency_in(&room.id) != recalculated.efficiency_in(&room.id)
            {
                return Err(Error::msg(
                    "assert-invariants auto_efficiency_snapshot failed",
                ));
            }
            let power = (room.kind == FacilityKind::PowerPlant).then(|| {
                recalculated
                    .efficiency_in(&room.id)
                    .map_or(crate::Efficiency::ZERO, |snapshot| {
                        snapshot.power_final_efficiency
                    })
            });
            let support = resolved
                .office_rooms
                .iter()
                .chain(&resolved.meeting_rooms)
                .find(|support| support.id == room.id)
                .and_then(|support| support.result.as_ref())
                .map(|result| result.total_speed_bonus_pct);
            let control = (room.kind == FacilityKind::ControlCenter)
                .then(|| AutoControlEffects::from_layout(&resolved.layout));
            if state.power_charge_efficiency != power
                || state.support_speed_bonus_pct != support
                || state.control_effects != control
                || state.recycle_efficiency
                    != (room.kind == FacilityKind::Recycle)
                        .then(|| {
                            crate::recycle::evaluate_recycle(
                                room.level,
                                &state.operators,
                                instances,
                                table,
                            )
                        })
                        .transpose()?
            {
                return Err(Error::msg("assert-invariants auto_aux_efficiency failed"));
            }
            let first = eta
                .per_op
                .iter()
                .filter(|entry| entry.room_id == room.id.0)
                .filter(|entry| !allowed_shared.contains(&entry.name))
                .filter_map(|entry| entry.workable_hours.map(|hours| (&entry.name, hours)))
                .min_by(|left, right| left.1.total_cmp(&right.1))
                .map(|(name, _)| name.clone());
            if state.first_red_face != first {
                return Err(Error::msg("assert-invariants auto_first_red_face failed"));
            }
            let hours = report.timing.shift_hours[index];
            if !state.evaluation_hours.is_finite() || (hours - state.evaluation_hours).abs() > 1e-8
            {
                return Err(Error::msg("assert-invariants auto_room_window failed"));
            }
            if let Some(RoomProduct::Factory { .. }) = &room.product {
                let operators = state
                    .operators
                    .iter()
                    .map(|op| {
                        crate::manufacture::ManuOperator::new(
                            &op.name,
                            op.elite,
                            instances.resolve_manufacture_buff_ids(&op.name, op.tier()),
                        )
                    })
                    .collect::<Vec<_>>();
                if !crate::search::manufacture_peers_compatible(&operators, table) {
                    return Err(Error::msg(
                        "assert-invariants auto_manufacture_peer_group failed",
                    ));
                }
            }
        }
    }
    let mut expected_warnings = report
        .rooms
        .iter()
        .flat_map(|room| {
            [("主力", &room.main), ("替补", &room.backup)]
                .into_iter()
                .filter(|(_, state)| !state.complete)
                .map(move |(label, state)| {
                    format!(
                        "{} {}缺{}人，排班不完整",
                        room.room_id.0, label, state.missing_seats
                    )
                })
        })
        .collect::<Vec<_>>();
    if !report.main_assignment.fallback_operators.is_empty()
        || !report.backup_assignment.fallback_operators.is_empty()
    {
        expected_warnings.push(FALLBACK_WARNING.to_string());
    }
    expected_warnings.extend(auto_work_duration_issues_with_model(
        blueprint,
        instances,
        table,
        report,
        Some(model),
        cancel,
    )?);
    if report.warnings != expected_warnings {
        return Err(Error::msg(
            "assert-invariants auto_quality_annotations failed",
        ));
    }
    if report.complete
        != report
            .rooms
            .iter()
            .all(|room| room.main.complete && room.backup.complete)
    {
        return Err(Error::msg("assert-invariants auto_complete failed"));
    }
    Ok(())
}

/// 显式质量检查以实际两态名单重建完整 ETA，不参与选人。
#[allow(dead_code)]
pub(super) fn auto_work_duration_issues(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &AutoRotationReport,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    auto_work_duration_issues_with_model(blueprint, instances, table, report, None, cancel)
}

pub(super) fn auto_work_duration_issues_with_model(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &AutoRotationReport,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    cancel.check()?;
    let model = crate::mood::resolve_mood_model(mood_model)?;
    if mood_model.is_some() {
        model.validate()?;
    }
    let mut issues = Vec::new();
    let assignments = [&report.main_assignment, &report.backup_assignment];
    // 当前唯一外站心情项是深海人数加耗：逐房取人数最多的真实名单，构造可共存混搭。
    let mut worst_outside = BaseAssignment::default();
    for room in &blueprint.rooms {
        cancel.check()?;
        if matches!(
            room.kind,
            FacilityKind::ControlCenter | FacilityKind::Dormitory
        ) {
            continue;
        }
        let members = assignments
            .iter()
            .map(|assignment| assignment.operators_in(&room.id))
            .max_by_key(|members| {
                members
                    .iter()
                    .filter(|op| {
                        instances
                            .tags_for(&op.name, op.tier())
                            .iter()
                            .any(|tag| tag == "cc.g.abyssal")
                    })
                    .count()
            })
            .unwrap();
        worst_outside.set_room(room.id.clone(), members.to_vec());
    }
    for (index, assignment) in assignments.into_iter().enumerate() {
        cancel.check()?;
        let hours = report.timing.shift_hours[index];
        // 非中枢成员只依赖本房与当时中枢；检查本态名单在两个实际中枢下的 ETA。
        for control in assignments {
            cancel.check()?;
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
            for member in &eta.per_op {
                if report
                    .fiammetta
                    .targets
                    .iter()
                    .any(|target| target.target == member.name)
                {
                    continue;
                }
                if blueprint
                    .room(&RoomId::from(member.room_id.as_str()))
                    .is_some_and(|room| room.kind == FacilityKind::ControlCenter)
                {
                    continue;
                }
                if !crate::mood::try_fits_work_budget(
                    model,
                    model.mood_cap,
                    member.drain_per_hour,
                    hours,
                )? {
                    issues.push(format!(
                        "自动轮换心情不足：{} {} 需工作 {hours} 小时，预计可工作 {:?} 小时",
                        member.room_id, member.name, member.workable_hours,
                    ));
                }
            }
        }
        let mut trial = worst_outside.clone();
        for room in blueprint
            .rooms
            .iter()
            .filter(|room| room.kind == FacilityKind::ControlCenter)
        {
            trial.set_room(room.id.clone(), assignment.operators_in(&room.id).to_vec());
        }
        let eta =
            crate::mood::try_shift_eta_with_runtime(model, blueprint, &trial, instances, table)?;
        for member in &eta.per_op {
            if blueprint
                .room(&RoomId::from(member.room_id.as_str()))
                .is_some_and(|room| room.kind == FacilityKind::ControlCenter)
                && !crate::mood::try_fits_work_budget(
                    model,
                    model.mood_cap,
                    member.drain_per_hour,
                    hours,
                )?
            {
                issues.push(format!(
                    "自动轮换混搭中枢心情不足：{} 需工作 {hours} 小时，预计可工作 {:?} 小时",
                    member.name, member.workable_hours,
                ));
            }
        }
    }
    issues.sort();
    issues.dedup();
    Ok(issues)
}

/// 核对自动轮换的选人期结算环境：全部跨站资源、动态标签注入与跨站人员统计均清零，
/// 仅允许中枢无条件 flat 效率注入生效；终态效率评估与输出展示会另按真实跨站口径重算。
fn assert_auto_cross_station_disabled(resolved: &crate::layout::ResolvedBase) -> Result<()> {
    let layout = &resolved.layout;
    if !layout.auto_rotation
        || layout.global != crate::global_resource::GlobalResourcePool::default()
        || !layout.global_inject.trade_tagged().is_empty()
        || !layout.global_inject.manu_tagged().is_empty()
        || !layout.global_inject.manu_count_scaled().is_empty()
        || layout.global_inject.karlan_precision().is_some()
        || layout.global_inject.active_source_buffs().next().is_some()
        || layout.elite_facility_count != 0
        || layout.sui_facility_count != 0
        || layout.sui_non_dorm_operator_count != 0
        || layout.dorm_occupant_count != 0
        || layout.rhine_life_in_base != 0
        || layout.durin_in_base != 0
        || layout.platform_count_in_power != 0
        || !layout.trade_gold_line_sources.is_empty()
        || !layout.control_workforce.is_empty()
        || !layout.control_buffs.is_empty()
        || !layout.base_workforce.is_empty()
        || !layout.base_tagged_members.is_empty()
        || !layout.power_workforce.is_empty()
        || !layout.trade_workforce.is_empty()
        || !layout.manu_workforce.is_empty()
        || !layout.training_assist.is_empty()
        || !layout.trade_tagged_count_sum.is_empty()
        || !layout.trade_stations_tagged_gte.is_empty()
        || !layout.manu_tagged_count_sum.is_empty()
        || resolved.power_rooms.iter().any(|room| {
            room.layout.other_power_has_platform
                || room.layout.other_platform_in_power
                || room.layout.other_laterano_in_power
        })
    {
        return Err(Error::msg(
            "assert-invariants auto_cross_station_disabled failed",
        ));
    }
    Ok(())
}
