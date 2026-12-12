//! Manual schedule evaluation (`schedule` and `efficiency` dual modes).

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractDailyProduction, ContractDailyTotals, ContractDroneProduction, ContractFacilityKind,
    ContractRoomEfficiencyDetail, ContractRotationMode, ContractScheduleExportRoomInput,
    ContractScheduleExportShiftInput, ContractScheduleModel, ContractScheduleShift,
    ContractShiftEfficiencies, ContractShiftEvents, ContractShiftRoom, ContractShiftSlotAssignment,
    ManualDroneAccounting, ManualEvaluateMode, ManualEvaluateRequest, ManualEvaluateResponse,
    ManualEvaluationWarning, ManualOutputKind, ManualShiftDroneSummary, HTTP_CONTRACT_VERSION,
};
use crate::error::{Error, Result};
use crate::export::maa::validate_start_time_hhmm;
use crate::instances::OperatorInstances;
use crate::layout::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, RoomBlueprint, RoomId,
    RoomProduct,
};
use crate::resolved_shift::{
    resolve_shift_occupancy, NormalizedDormLocks, ResolveShiftOptions, ResolvedDormRoom,
    ResolvedShift, ResolvedWorkRoom,
};
use crate::roster::OperatorProgress;
use crate::runtime::SolverCoreData;
use crate::schedule::evaluate_base_assignment_efficiencies_for_manual;
use crate::tier::PromotionTier;
use crate::trade::input::TradeOrderKind;
use crate::trade::unit_output::regular_trade_unit_output_per_day;
use crate::trade::GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY;
use crate::types::RecipeKind;

const ORUNDUM_ORDER_BASE_DAILY: f64 = 240.0;
const GOLD_VALUE_BASE_DAILY: f64 = 10_000.0;
const EXPERIENCE_BASE_DAILY: f64 = 8_000.0;
const SHARD_BASE_DAILY: f64 = 24.0;
const ORUNDUM_PER_SHARD: f64 = 10.0;
pub(crate) const MIN_SHIFT_DURATION_HOURS: f64 = 1.0 / 60.0;
pub(crate) const MAX_SHIFT_DURATION_HOURS: f64 = 8_760.0;
const MAX_MANUAL_SKILL_EFFICIENCY_PCT: f64 = 10_000.0;

fn round3(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

pub(crate) fn find_shift_room<'a>(
    shift: &'a ContractScheduleExportShiftInput,
    room_id: &str,
) -> Option<&'a ContractScheduleExportRoomInput> {
    shift.rooms.iter().find(|r| r.room_id == room_id)
}

#[derive(Debug, Clone)]
struct EvalRoomRecord {
    room_id: String,
    facility: ContractFacilityKind,
    members: Vec<String>,
    trade_output_per_day: Option<f64>,
    detail: ContractRoomEfficiencyDetail,
}

#[derive(Debug, Clone)]
struct EvalShiftSummary {
    duration_hours: f64,
    weighted_trade: f64,
    weighted_manufacture: f64,
    weighted_power: f64,
}

/// Evaluate a manual schedule draft in `schedule` or `efficiency` mode using the isomorphic `shifts[]` model.
pub fn evaluate_manual_schedule(
    core: &SolverCoreData,
    request: &ManualEvaluateRequest,
    cancel: &CancelToken,
) -> Result<ManualEvaluateResponse> {
    let started = Instant::now();
    cancel.check()?;
    core.warmup_once_locks()?;

    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(Error::msg(format!(
            "unsupported contract_version {}; expected {HTTP_CONTRACT_VERSION}",
            request.contract_version
        )));
    }
    if request.shifts.is_empty() {
        return Err(Error::msg("manual schedule requires at least one shift"));
    }
    if let Some(raw_start) = request.start_time.as_deref() {
        validate_start_time_hhmm(raw_start)?;
    }
    for (idx, shift) in request.shifts.iter().enumerate() {
        if !shift.duration_hours.is_finite()
            || shift.duration_hours <= 0.0
            || shift.duration_hours > MAX_SHIFT_DURATION_HOURS
            || shift.duration_hours < MIN_SHIFT_DURATION_HOURS
        {
            return Err(Error::msg(format!(
                "shift {} duration_hours must be finite, >= 1 minute and <= {MAX_SHIFT_DURATION_HOURS}",
                idx + 1
            )));
        }
        let mut seen_rooms = HashSet::new();
        for room_input in &shift.rooms {
            if !seen_rooms.insert(room_input.room_id.as_str()) {
                return Err(Error::msg(format!(
                    "shift {} has duplicate room entry: {}",
                    idx + 1,
                    room_input.room_id
                )));
            }
            if let Some(pct) = room_input.manual_skill_efficiency_pct {
                if !pct.is_finite() || !(0.0..=MAX_MANUAL_SKILL_EFFICIENCY_PCT).contains(&pct) {
                    return Err(Error::msg(format!(
                        "shift {} room {} manual_skill_efficiency_pct must be finite in 0..={MAX_MANUAL_SKILL_EFFICIENCY_PCT}",
                        idx + 1,
                        room_input.room_id
                    )));
                }
            }
        }
    }

    let cycles = request.cycles.unwrap_or(1);
    if !(1..=7).contains(&cycles) {
        return Err(Error::msg(format!(
            "cycles must be between 1 and 7, got {cycles}"
        )));
    }

    let base_blueprint: BaseBlueprint = (&request.layout).into();
    base_blueprint.validate()?;
    validate_training_assist_presence(
        &request.shifts,
        base_blueprint
            .rooms
            .iter()
            .any(|r| r.kind == FacilityKind::TrainingRoom),
    )?;

    let owned_progress = build_owned_progress_map(request)?;
    let external_set: HashSet<&str> = request
        .external_operator_names
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let mut warnings = Vec::new();
    let normalized_dorm_locks = NormalizedDormLocks::build(
        &request.dorm_locks,
        &request.dorm_slot_locks,
        cycles,
        &request.shifts,
        &base_blueprint,
        request.schedule_mode,
        cancel,
    )?;
    let effective_dorm_locks = normalized_dorm_locks.effective_formatted_locks().to_vec();

    let total_hours: f64 = request.shifts.iter().map(|s| s.duration_hours).sum();
    if !total_hours.is_finite() || total_hours <= 0.0 {
        return Err(Error::msg(
            "total shift duration must be finite and positive",
        ));
    }

    let valid_room_ids: HashSet<&str> = base_blueprint
        .rooms
        .iter()
        .map(|r| r.id.0.as_str())
        .collect();
    let mut rooms_by_shift = Vec::with_capacity(request.shifts.len());
    let mut shifts_summary = Vec::with_capacity(request.shifts.len());
    let mut shift_efficiencies = Vec::with_capacity(request.shifts.len());
    let mut shift_blueprints = Vec::with_capacity(request.shifts.len());
    let mut shift_assignments = Vec::with_capacity(request.shifts.len());
    let mut resolved_shifts = Vec::with_capacity(request.shifts.len());
    let resolve_opts = ResolveShiftOptions::default();

    for (shift_index, shift) in request.shifts.iter().enumerate() {
        cancel.check()?;

        for room_input in &shift.rooms {
            if !valid_room_ids.contains(room_input.room_id.as_str()) {
                return Err(Error::msg(format!(
                    "shift {} references unknown room: {}",
                    shift_index + 1,
                    room_input.room_id
                )));
            }
        }

        let (shift_blueprint, shift_warnings) =
            shift_blueprint_with_overrides(&base_blueprint, shift, shift_index)?;
        warnings.extend(shift_warnings);

        if let Some(target_id) = shift
            .drone_target_room_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let target_room = shift_blueprint
                .room(&RoomId::new(target_id.to_string()))
                .ok_or_else(|| {
                    Error::msg(format!(
                        "shift {} references unknown drone_target_room_id: {target_id}",
                        shift_index + 1
                    ))
                })?;
            match target_room.kind {
                FacilityKind::TradePost => {
                    if matches!(
                        target_room.product,
                        Some(RoomProduct::Trade {
                            order: TradeOrderKind::Originium
                        })
                    ) {
                        warnings.push(ManualEvaluationWarning {
                            code: "drone-target-unaccounted".to_string(),
                            room_id: Some(target_room.id.0.clone()),
                            operator: None,
                            operators: Vec::new(),
                            shift_index: Some(shift_index),
                            message: format!(
                                "shift {} 无人机目标 {} 为源石贸易站，MAA 导出已保留无人机加速，但 drone_accounting 仅统计龙门币/赤金/作战记录日产出",
                                shift_index + 1,
                                target_room.id.0
                            ),
                        });
                    }
                }
                FacilityKind::Factory => {
                    if matches!(
                        target_room.product,
                        Some(RoomProduct::Factory {
                            recipe: RecipeKind::Originium | RecipeKind::All
                        })
                    ) {
                        warnings.push(ManualEvaluationWarning {
                            code: "drone-target-unaccounted".to_string(),
                            room_id: Some(target_room.id.0.clone()),
                            operator: None,
                            operators: Vec::new(),
                            shift_index: Some(shift_index),
                            message: format!(
                                "shift {} 无人机目标 {} 当前配方非赤金/作战记录，MAA 导出已保留无人机加速，但 drone_accounting 该项日产出计为 0",
                                shift_index + 1,
                                target_room.id.0
                            ),
                        });
                    }
                }
                other => {
                    return Err(Error::msg(format!(
                        "shift {} drone_target_room_id '{}' ({:?}) does not support drone acceleration",
                        shift_index + 1,
                        target_id,
                        other
                    )));
                }
            }
        }

        let resolved_shift = resolve_shift_occupancy(
            &shift_blueprint,
            shift,
            &normalized_dorm_locks,
            0,
            shift_index,
            resolve_opts,
            cancel,
        )?;
        warnings.extend(resolved_shift.warnings.clone());

        let shift_assignment = build_shift_assignment_from_resolved(
            &resolved_shift,
            shift_index,
            &owned_progress,
            &core.instances,
            &mut warnings,
            cancel,
        )?;

        let efficiencies = evaluate_base_assignment_efficiencies_for_manual(
            &shift_blueprint,
            &shift_assignment,
            &core.instances,
            &core.table,
            shift.duration_hours,
        )?;

        let eval_rooms = build_shift_room_evaluations(
            &shift_blueprint,
            &shift_assignment,
            shift,
            &efficiencies,
            request.mode,
            core,
        );

        let trade_eff = round3(
            eval_rooms
                .iter()
                .filter(|r| r.facility == ContractFacilityKind::TradePost)
                .map(|r| r.detail.final_efficiency)
                .sum::<f64>(),
        );
        let manu_eff = round3(
            eval_rooms
                .iter()
                .filter(|r| r.facility == ContractFacilityKind::Factory)
                .map(|r| r.detail.final_efficiency)
                .sum::<f64>(),
        );
        let power_increment: f64 = eval_rooms
            .iter()
            .filter(|r| r.facility == ContractFacilityKind::PowerPlant)
            .map(|r| r.detail.final_efficiency)
            .sum();
        let power_eff = round3(1.0 + power_increment);

        let raw_weighted_trade = trade_eff * shift.duration_hours / total_hours;
        let raw_weighted_manufacture = manu_eff * shift.duration_hours / total_hours;
        let raw_weighted_power = power_eff * shift.duration_hours / total_hours;
        shifts_summary.push(EvalShiftSummary {
            duration_hours: shift.duration_hours,
            weighted_trade: raw_weighted_trade,
            weighted_manufacture: raw_weighted_manufacture,
            weighted_power: raw_weighted_power,
        });
        shift_efficiencies.push(ContractShiftEfficiencies {
            trade_efficiency: trade_eff,
            manufacture_efficiency: manu_eff,
            power_efficiency: power_eff,
            weighted_trade: round3(raw_weighted_trade),
            weighted_manufacture: round3(raw_weighted_manufacture),
            weighted_power: round3(raw_weighted_power),
        });
        rooms_by_shift.push(eval_rooms);
        shift_blueprints.push(shift_blueprint);
        shift_assignments.push(shift_assignment);
        resolved_shifts.push(resolved_shift);
    }

    // Resolve subsequent cycles when `cycles > 1` so cross-cycle `from_shift` dorm locks (D9)
    // emit all displacement warnings and fail-closed on any cross-cycle inconsistency.
    for cycle in 1..cycles {
        for (shift_index, shift) in request.shifts.iter().enumerate() {
            cancel.check()?;
            let future_resolved = resolve_shift_occupancy(
                &shift_blueprints[shift_index],
                shift,
                &normalized_dorm_locks,
                cycle,
                shift_index,
                resolve_opts,
                cancel,
            )?;
            warnings.extend(future_resolved.warnings);
        }
    }

    cancel.check()?;

    let drone_accounting = compute_drone_accounting(
        &request.shifts,
        &shift_blueprints,
        &rooms_by_shift,
        total_hours,
    );
    let daily = compute_daily_totals(
        &shifts_summary,
        &shift_blueprints,
        &rooms_by_shift,
        &drone_accounting,
        total_hours,
    );

    let mut schedule_shifts = Vec::with_capacity(request.shifts.len());
    for (shift_index, shift) in request.shifts.iter().enumerate() {
        let bp = &shift_blueprints[shift_index];
        let resolved_shift = &resolved_shifts[shift_index];
        let evals = &rooms_by_shift[shift_index];
        let eval_by_id: HashMap<&str, &ContractRoomEfficiencyDetail> = evals
            .iter()
            .map(|e| (e.room_id.as_str(), &e.detail))
            .collect();
        let drone_summary = drone_accounting.per_shift.get(shift_index).cloned();

        let mut contract_rooms = Vec::with_capacity(bp.rooms.len());
        for bp_room in &bp.rooms {
            let room_input = find_shift_room(shift, &bp_room.id.0);
            let (slots, autofill, autofill_slots) = if bp_room.kind == FacilityKind::Dormitory {
                if let Some(resolved_dorm) = resolved_shift.dorm_room(&bp_room.id.0) {
                    project_resolved_dorm_contract_room(resolved_dorm, room_input, &external_set)
                } else {
                    (
                        Vec::new(),
                        room_input.and_then(|r| r.autofill),
                        room_input
                            .map(|r| r.autofill_slots.clone())
                            .unwrap_or_default(),
                    )
                }
            } else {
                let slots = if let Some(resolved_work) = resolved_shift.work_room(&bp_room.id.0) {
                    project_resolved_work_contract_slots(
                        bp_room.kind,
                        resolved_work,
                        room_input,
                        &external_set,
                    )
                } else {
                    shift_assignments[shift_index]
                        .operators_in(&bp_room.id)
                        .iter()
                        .map(|op| ContractShiftSlotAssignment {
                            operator: Some(op.name.clone()),
                            skill_index: None,
                            is_locked: false,
                            is_autofill: false,
                            is_external: external_set.contains(op.name.as_str()),
                        })
                        .collect()
                };
                (
                    slots,
                    room_input.and_then(|r| r.autofill),
                    room_input
                        .map(|r| r.autofill_slots.clone())
                        .unwrap_or_default(),
                )
            };

            contract_rooms.push(ContractShiftRoom {
                room_id: bp_room.id.0.clone(),
                facility: bp_room.kind.into(),
                level: bp_room.level,
                product: bp_room.product.clone().map(Into::into),
                slots,
                efficiency: eval_by_id.get(bp_room.id.0.as_str()).copied().cloned(),
                autofill,
                autofill_slots,
                skip: room_input.is_some_and(|r| r.skip),
                candidates: room_input.map(|r| r.candidates.clone()).unwrap_or_default(),
                use_groups: room_input.and_then(|r| r.use_groups),
                maa_group_name: room_input.and_then(|r| r.maa_group_name.clone()),
                missing_seats: None,
                seat_complete: None,
            });
        }

        let fiammetta_target = shift
            .fiammetta_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let events = ContractShiftEvents {
            fiammetta_applied: request.fiammetta_enabled && fiammetta_target.is_some(),
            fiammetta_target,
            drone_target_room_id: drone_summary
                .as_ref()
                .and_then(|d| d.target_room_id.clone()),
            drone_target_facility: drone_summary.as_ref().and_then(|d| d.target_facility),
            drone_summary,
            training_assist: resolved_shift.training_assist.clone(),
            empty_recycle: shift.empty_recycle,
        };

        schedule_shifts.push(ContractScheduleShift {
            index: shift_index,
            name: shift.name.clone(),
            duration_hours: shift.duration_hours,
            periods: shift.periods.clone(),
            active_teams: Vec::new(),
            resting_team: None,
            efficiencies: shift_efficiencies[shift_index].clone(),
            rooms: contract_rooms,
            events,
            maa_groups: shift.maa_groups.clone(),
            warnings: Vec::new(),
        });
    }

    let schedule = ContractScheduleModel {
        rotation_mode: ContractRotationMode::Manual,
        profile_key: "manual".to_string(),
        schedule_mode: request.schedule_mode,
        start_time: request.start_time.clone(),
        daily_is_estimate: false,
        execution_complete: true,
        daily,
        drone_accounting,
        dorm_locks: effective_dorm_locks,
        shifts: schedule_shifts,
        auto_metadata: None,
        warnings: Vec::new(),
    };

    cancel.check()?;

    Ok(ManualEvaluateResponse {
        contract_version: HTTP_CONTRACT_VERSION,
        mode: request.mode,
        schedule,
        warnings,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn build_owned_progress_map(
    request: &ManualEvaluateRequest,
) -> Result<HashMap<String, OperatorProgress>> {
    let mut map: HashMap<String, OperatorProgress> = HashMap::new();
    for entry in &request.operbox {
        if !entry.own {
            continue;
        }
        if entry.elite > 2 {
            return Err(Error::msg(format!(
                "operbox entry {} has invalid elite {}",
                entry.name, entry.elite
            )));
        }
        if entry.level > 90 {
            return Err(Error::msg(format!(
                "operbox entry {} has invalid level {}",
                entry.name, entry.level
            )));
        }
        let progress = OperatorProgress::new(entry.elite, entry.level.max(1), entry.rarity);
        map.entry(entry.name.clone())
            .and_modify(|existing| {
                if progress.elite > existing.elite {
                    *existing = progress;
                } else if progress.elite == existing.elite {
                    existing.level = existing.level.max(progress.level);
                    existing.rarity = existing.rarity.max(progress.rarity);
                }
            })
            .or_insert(progress);
    }
    for name in &request.external_operator_names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        map.entry(trimmed.to_string())
            .or_insert_with(|| OperatorProgress::new(2, 1, 6));
    }
    Ok(map)
}

pub(crate) fn validate_training_assist_presence(
    shifts: &[ContractScheduleExportShiftInput],
    has_training_room: bool,
) -> Result<()> {
    if has_training_room {
        return Ok(());
    }
    for (idx, shift) in shifts.iter().enumerate() {
        if let Some(trainer) = shift
            .training_assist
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(Error::msg(format!(
                "shift {} specifies training_assist '{}' without a training_room in layout",
                idx + 1,
                trainer
            )));
        }
    }
    Ok(())
}

pub(crate) struct ResolvedTrainingSlots {
    pub trainee: Option<String>,
    pub trainer: Option<String>,
}

pub(crate) fn resolve_training_room_slots(
    assignment: Option<&ContractScheduleExportRoomInput>,
    shift: &ContractScheduleExportShiftInput,
    shift_index: usize,
    room_id: &str,
    cancel: &CancelToken,
) -> Result<ResolvedTrainingSlots> {
    if let Some(a) = assignment {
        for (idx, slot) in a.slots.iter().skip(2).enumerate() {
            if (idx & 255) == 0 {
                cancel.check()?;
            }
            if slot
                .operator
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                return Err(Error::msg(format!(
                    "shift {} room {} capacity 2 exceeded",
                    shift_index + 1,
                    room_id
                )));
            }
        }
    }
    let trainee = assignment
        .and_then(|a| a.slots.first())
        .and_then(|s| s.operator.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let slot1_trainer = assignment
        .and_then(|a| a.slots.get(1))
        .and_then(|s| s.operator.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let assist_trainer = shift
        .training_assist
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(ResolvedTrainingSlots {
        trainee,
        trainer: assist_trainer.or(slot1_trainer),
    })
}

pub(crate) fn shift_blueprint_with_overrides(
    base: &BaseBlueprint,
    shift: &ContractScheduleExportShiftInput,
    shift_index: usize,
) -> Result<(BaseBlueprint, Vec<ManualEvaluationWarning>)> {
    let mut bp = base.clone();
    let mut warnings = Vec::new();
    for room in &mut bp.rooms {
        let Some(override_product) =
            find_shift_room(shift, &room.id.0).and_then(|a| a.product.as_ref())
        else {
            continue;
        };
        let converted: RoomProduct = override_product.clone().into();
        match (room.kind, converted) {
            (FacilityKind::TradePost, RoomProduct::Trade { order }) => {
                let effective = if room.level < 3 && order == TradeOrderKind::Originium {
                    warnings.push(ManualEvaluationWarning {
                        code: "normalized-trade-product".to_string(),
                        room_id: Some(room.id.0.clone()),
                        operator: None,
                        operators: Vec::new(),
                        shift_index: Some(shift_index),
                        message: format!(
                            "shift {} {} 等级 {} 低于 3 级，源石订单已按龙门币结算",
                            shift_index + 1,
                            room.id.0,
                            room.level
                        ),
                    });
                    TradeOrderKind::Gold
                } else {
                    order
                };
                room.product = Some(RoomProduct::Trade { order: effective });
            }
            (FacilityKind::Factory, RoomProduct::Factory { recipe }) => {
                room.product = Some(RoomProduct::Factory { recipe });
            }
            _ => {
                return Err(Error::msg(format!(
                    "shift {} room {} ({:?}) does not accept product override {:?}",
                    shift_index + 1,
                    room.id.0,
                    room.kind,
                    override_product
                )));
            }
        }
    }
    Ok((bp, warnings))
}

fn operator_in_instances(instances: &OperatorInstances, name: &str) -> bool {
    instances.get(name, PromotionTier::Tier0).is_some()
        || instances.get(name, PromotionTier::TierUp).is_some()
}

fn warn_if_missing_instance(
    instances: &OperatorInstances,
    warnings: &mut Vec<ManualEvaluationWarning>,
    shift_index: usize,
    room_id: Option<&str>,
    name: &str,
) {
    if !operator_in_instances(instances, name) {
        warnings.push(ManualEvaluationWarning {
            code: "unknown-operator-instance".to_string(),
            room_id: room_id.map(str::to_string),
            operator: Some(name.to_string()),
            operators: Vec::new(),
            shift_index: Some(shift_index),
            message: format!(
                "shift {} 中的干员 {} 未在运行时实例库找到，其基建技能效率按 0% 结算",
                shift_index + 1,
                name
            ),
        });
    }
}

fn build_shift_assignment_from_resolved(
    resolved_shift: &ResolvedShift,
    shift_index: usize,
    owned: &HashMap<String, OperatorProgress>,
    instances: &OperatorInstances,
    warnings: &mut Vec<ManualEvaluationWarning>,
    cancel: &CancelToken,
) -> Result<BaseAssignment> {
    let mut assignment = BaseAssignment::default();

    for work_room in &resolved_shift.work_rooms {
        cancel.check()?;
        if work_room.facility == FacilityKind::TrainingRoom {
            if let Some(trainee_name) = work_room.slots.first().and_then(|s| s.as_deref()) {
                let progress = owned.get(trainee_name).ok_or_else(|| {
                    Error::msg(format!(
                        "[MISSING_SCHEDULED_OPERATOR] {trainee_name} is not owned in the current operator box"
                    ))
                })?;
                warn_if_missing_instance(
                    instances,
                    warnings,
                    shift_index,
                    Some(&work_room.room_id),
                    trainee_name,
                );
                assignment.set_room(
                    RoomId::new(work_room.room_id.clone()),
                    vec![AssignedOperator::from_progress(trainee_name, *progress)],
                );
            }
            if let Some(trainer_name) = work_room.slots.get(1).and_then(|s| s.as_deref()) {
                let progress = owned.get(trainer_name).ok_or_else(|| {
                    Error::msg(format!(
                        "[MISSING_SCHEDULED_OPERATOR] {trainer_name} is not owned in the current operator box"
                    ))
                })?;
                warn_if_missing_instance(
                    instances,
                    warnings,
                    shift_index,
                    Some(&work_room.room_id),
                    trainer_name,
                );
                assignment.training_assist =
                    Some(AssignedOperator::from_progress(trainer_name, *progress));
            }
            continue;
        }

        let mut ops = Vec::with_capacity(work_room.capacity);
        for name in work_room.occupants() {
            let progress = owned.get(name).ok_or_else(|| {
                Error::msg(format!(
                    "[MISSING_SCHEDULED_OPERATOR] {name} is not owned in the current operator box"
                ))
            })?;
            warn_if_missing_instance(
                instances,
                warnings,
                shift_index,
                Some(&work_room.room_id),
                name,
            );
            ops.push(AssignedOperator::from_progress(name, *progress));
        }
        if !ops.is_empty() {
            assignment.set_room(RoomId::new(work_room.room_id.clone()), ops);
        }
    }

    let mut any_dorm_autofill = false;
    for dorm in &resolved_shift.dorm_rooms {
        cancel.check()?;
        if dorm.effective_autofill {
            any_dorm_autofill = true;
        }
        let mut ops = Vec::with_capacity(dorm.capacity);
        for name in dorm.occupants() {
            let progress = owned.get(name).ok_or_else(|| {
                Error::msg(format!(
                    "[MISSING_SCHEDULED_OPERATOR] {name} is not owned in the current operator box"
                ))
            })?;
            warn_if_missing_instance(instances, warnings, shift_index, Some(&dorm.room_id), name);
            ops.push(AssignedOperator::from_progress(name, *progress));
        }
        if !ops.is_empty() {
            assignment.set_room(RoomId::new(dorm.room_id.clone()), ops);
        }
    }
    assignment.dorm_autofill = any_dorm_autofill;

    Ok(assignment)
}

fn project_resolved_dorm_contract_room(
    resolved_dorm: &ResolvedDormRoom,
    room_input: Option<&ContractScheduleExportRoomInput>,
    external_set: &HashSet<&str>,
) -> (Vec<ContractShiftSlotAssignment>, Option<bool>, Vec<usize>) {
    let raw_len = room_input
        .map(|ri| ri.slots.len().min(resolved_dorm.capacity))
        .unwrap_or(0);
    let last_active_len = resolved_dorm
        .slots
        .iter()
        .rposition(|s| s.is_occupied() || s.is_locked() || s.is_autofill_open())
        .map_or(0, |idx| idx + 1);
    let slot_len = raw_len.max(last_active_len).min(resolved_dorm.capacity);

    let mut slots = Vec::with_capacity(slot_len);
    for idx in 0..slot_len {
        let resolved_slot = &resolved_dorm.slots[idx];
        let op_name = resolved_slot.operator().map(str::to_string);
        let raw_slot = room_input.and_then(|ri| ri.slots.get(idx));
        let raw_op = raw_slot
            .and_then(|s| s.operator.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let same_op = op_name.is_some() && op_name.as_deref() == raw_op;
        let is_ext = op_name.as_deref().is_some_and(|name| {
            external_set.contains(name) || (same_op && raw_slot.is_some_and(|s| s.is_external))
        });
        slots.push(ContractShiftSlotAssignment {
            operator: op_name,
            skill_index: if same_op {
                raw_slot.and_then(|s| s.skill_index)
            } else {
                None
            },
            is_locked: resolved_slot.is_locked()
                || (same_op && raw_slot.is_some_and(|s| s.is_locked)),
            is_autofill: resolved_slot.is_autofill_open(),
            is_external: is_ext,
        });
    }

    let (autofill, autofill_slots) = if resolved_dorm.had_explicit_autofill_slots {
        if resolved_dorm.effective_autofill {
            (Some(true), resolved_dorm.effective_autofill_slots.clone())
        } else {
            (Some(false), Vec::new())
        }
    } else if resolved_dorm.effective_autofill {
        if resolved_dorm.has_locked_empty() {
            (Some(true), resolved_dorm.effective_autofill_slots.clone())
        } else {
            (Some(true), Vec::new())
        }
    } else if resolved_dorm.raw_autofill == Some(true) {
        (Some(false), Vec::new())
    } else {
        (resolved_dorm.raw_autofill, Vec::new())
    };

    (slots, autofill, autofill_slots)
}

fn project_resolved_work_contract_slots(
    facility: FacilityKind,
    resolved_work: &ResolvedWorkRoom,
    room_input: Option<&ContractScheduleExportRoomInput>,
    external_set: &HashSet<&str>,
) -> Vec<ContractShiftSlotAssignment> {
    let Some(ri) = room_input else {
        let mut slots = Vec::new();
        for (idx, opt_op) in resolved_work.slots.iter().enumerate() {
            if facility == FacilityKind::TrainingRoom && idx == 1 {
                continue;
            }
            if let Some(op) = opt_op {
                slots.push(ContractShiftSlotAssignment {
                    operator: Some(op.clone()),
                    skill_index: None,
                    is_locked: false,
                    is_autofill: false,
                    is_external: external_set.contains(op.as_str()),
                });
            }
        }
        return slots;
    };

    let slot_len = ri.slots.len().min(resolved_work.capacity);
    let mut slots = Vec::with_capacity(slot_len);
    for (idx, raw_slot) in ri.slots.iter().take(slot_len).enumerate() {
        let raw_op = raw_slot
            .operator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let op_name = if facility == FacilityKind::TrainingRoom && idx == 1 && raw_op.is_none() {
            None
        } else {
            resolved_work.slots.get(idx).and_then(|o| o.clone())
        };
        let same_op = op_name.is_some() && op_name.as_deref() == raw_op;
        let is_ext = op_name
            .as_deref()
            .is_some_and(|name| external_set.contains(name) || (same_op && raw_slot.is_external));
        slots.push(ContractShiftSlotAssignment {
            operator: op_name.clone(),
            skill_index: if same_op { raw_slot.skill_index } else { None },
            is_locked: same_op && raw_slot.is_locked,
            is_autofill: raw_slot.is_autofill && op_name.is_none(),
            is_external: is_ext,
        });
    }
    slots
}

fn build_shift_room_evaluations(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    shift: &ContractScheduleExportShiftInput,
    efficiencies: &crate::schedule::ShiftEfficiencies,
    mode: ManualEvaluateMode,
    core: &SolverCoreData,
) -> Vec<EvalRoomRecord> {
    let lines_by_id: HashMap<&str, &crate::schedule::RoomEfficiencyLine> = efficiencies
        .room_lines
        .iter()
        .map(|l| (l.room_id.as_str(), l))
        .collect();

    let mut out = Vec::new();
    for room in &blueprint.rooms {
        let members: Vec<String> = assignment
            .operators_in(&room.id)
            .iter()
            .map(|o| o.name.clone())
            .collect();
        let line = lines_by_id.get(room.id.0.as_str()).copied();

        let (mut detail, mut trade_output_per_day) = match room.kind {
            FacilityKind::TradePost => {
                let order = match room.product.as_ref() {
                    Some(RoomProduct::Trade { order }) => *order,
                    _ => TradeOrderKind::Gold,
                };
                let output_kind = Some(match order {
                    TradeOrderKind::Gold => ManualOutputKind::Lmd,
                    TradeOrderKind::Originium => ManualOutputKind::Orundum,
                });
                if let Some(line) = line.filter(|_| !members.is_empty()) {
                    let total_eff = line.total_efficiency.as_f64();
                    let gold_eq = line.gold_equivalent_efficiency.as_f64();
                    let gold_mult = if gold_eq > 0.0 && total_eff > 0.0 {
                        round3(gold_eq / total_eff)
                    } else {
                        0.0
                    };
                    let daily_output = match order {
                        TradeOrderKind::Gold => line.trade_output_per_day,
                        TradeOrderKind::Originium => {
                            ORUNDUM_ORDER_BASE_DAILY * line.final_efficiency.as_f64()
                        }
                    };
                    (
                        ContractRoomEfficiencyDetail {
                            base_efficiency: line.base_efficiency.as_f64(),
                            skill_efficiency: line.trade_skill_efficiency.as_f64(),
                            global_efficiency: line.global_efficiency.as_f64(),
                            total_efficiency: total_eff,
                            order_multiplier: line.order_multiplier.as_f64(),
                            final_efficiency: line.final_efficiency.as_f64(),
                            gold_equivalent_efficiency: gold_eq,
                            gold_output_multiplier: Some(gold_mult),
                            trade_equivalent_efficiency: Some(
                                line.trade_equivalent_efficiency.as_f64(),
                            ),
                            daily_output: Some(daily_output),
                            output_kind,
                            rule_id: line.trade_rule_id.clone(),
                            used_manual_skill_override: None,
                        },
                        Some(daily_output),
                    )
                } else {
                    let order_multiplier = match order {
                        TradeOrderKind::Gold => round3(
                            regular_trade_unit_output_per_day(room.level)
                                / GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY,
                        ),
                        TradeOrderKind::Originium => 1.0,
                    };
                    (
                        ContractRoomEfficiencyDetail {
                            base_efficiency: 0.0,
                            skill_efficiency: 0.0,
                            global_efficiency: 0.0,
                            total_efficiency: 0.0,
                            order_multiplier,
                            final_efficiency: 0.0,
                            gold_equivalent_efficiency: 0.0,
                            gold_output_multiplier: Some(0.0),
                            trade_equivalent_efficiency: Some(0.0),
                            daily_output: Some(0.0),
                            output_kind,
                            rule_id: None,
                            used_manual_skill_override: None,
                        },
                        Some(0.0),
                    )
                }
            }
            FacilityKind::Factory => {
                let recipe = match room.product.as_ref() {
                    Some(RoomProduct::Factory { recipe }) => *recipe,
                    _ => RecipeKind::Gold,
                };
                let output_kind = match recipe {
                    RecipeKind::Gold => Some(ManualOutputKind::PureGold),
                    RecipeKind::BattleRecord => Some(ManualOutputKind::BattleRecords),
                    RecipeKind::Originium => Some(ManualOutputKind::OriginiumShards),
                    RecipeKind::All => None,
                };
                if let Some(line) = line.filter(|_| !members.is_empty()) {
                    (
                        ContractRoomEfficiencyDetail {
                            base_efficiency: line.base_efficiency.as_f64(),
                            skill_efficiency: line.manufacture_skill_efficiency.as_f64(),
                            global_efficiency: line.global_efficiency.as_f64(),
                            total_efficiency: line.total_efficiency.as_f64(),
                            order_multiplier: 1.0,
                            final_efficiency: line.final_efficiency.as_f64(),
                            gold_equivalent_efficiency: 0.0,
                            gold_output_multiplier: None,
                            trade_equivalent_efficiency: None,
                            daily_output: Some(line.manufacture_output_per_day),
                            output_kind,
                            rule_id: None,
                            used_manual_skill_override: None,
                        },
                        None,
                    )
                } else {
                    (
                        ContractRoomEfficiencyDetail {
                            base_efficiency: 0.0,
                            skill_efficiency: 0.0,
                            global_efficiency: 0.0,
                            total_efficiency: 0.0,
                            order_multiplier: 1.0,
                            final_efficiency: 0.0,
                            gold_equivalent_efficiency: 0.0,
                            gold_output_multiplier: None,
                            trade_equivalent_efficiency: None,
                            daily_output: Some(0.0),
                            output_kind,
                            rule_id: None,
                            used_manual_skill_override: None,
                        },
                        None,
                    )
                }
            }
            FacilityKind::PowerPlant => {
                let line = line.filter(|_| !members.is_empty());
                let base_eff = line.map(|l| l.base_efficiency.as_f64()).unwrap_or(0.0);
                let skill_eff = line.map(|l| l.operator_efficiency.as_f64()).unwrap_or(0.0);
                let total_eff = line.map(|l| l.power_efficiency.as_f64()).unwrap_or(0.0);
                (
                    ContractRoomEfficiencyDetail {
                        base_efficiency: base_eff,
                        skill_efficiency: skill_eff,
                        global_efficiency: 0.0,
                        total_efficiency: total_eff,
                        order_multiplier: 1.0,
                        final_efficiency: total_eff,
                        gold_equivalent_efficiency: 0.0,
                        gold_output_multiplier: None,
                        trade_equivalent_efficiency: None,
                        daily_output: None,
                        output_kind: Some(ManualOutputKind::Power),
                        rule_id: None,
                        used_manual_skill_override: None,
                    },
                    None,
                )
            }
            FacilityKind::Recycle => {
                if let Some(line) = line {
                    (
                        ContractRoomEfficiencyDetail {
                            base_efficiency: line.base_efficiency.as_f64(),
                            skill_efficiency: line.operator_efficiency.as_f64(),
                            global_efficiency: 0.0,
                            total_efficiency: line.total_efficiency.as_f64(),
                            order_multiplier: 1.0,
                            final_efficiency: line.total_efficiency.as_f64(),
                            gold_equivalent_efficiency: 0.0,
                            gold_output_multiplier: None,
                            trade_equivalent_efficiency: None,
                            daily_output: None,
                            output_kind: None,
                            rule_id: None,
                            used_manual_skill_override: None,
                        },
                        None,
                    )
                } else {
                    continue;
                }
            }
            _ => continue,
        };

        if mode == ManualEvaluateMode::Efficiency
            && !(room.kind == FacilityKind::PowerPlant && members.is_empty())
        {
            if let Some(pct) = find_shift_room(shift, &room.id.0)
                .and_then(|r| r.manual_skill_efficiency_pct)
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                let ignores_order_eff = room.kind == FacilityKind::TradePost
                    && matches!(
                        room.product,
                        Some(RoomProduct::Trade {
                            order: TradeOrderKind::Gold
                        }) | None
                    )
                    && assignment.operators_in(&room.id).iter().any(|op| {
                        let buff_ids = core.instances.resolve_trade_buff_ids(&op.name, op.tier());
                        crate::trade::input::is_pepe_exclusive_uncached(&buff_ids, &core.table)
                    });
                apply_manual_skill_efficiency(
                    room,
                    &members,
                    &mut detail,
                    &mut trade_output_per_day,
                    pct,
                    ignores_order_eff,
                );
            }
        }

        out.push(EvalRoomRecord {
            room_id: room.id.0.clone(),
            facility: room.kind.into(),
            members,
            trade_output_per_day,
            detail,
        });
    }
    out
}

fn apply_manual_skill_efficiency(
    room: &RoomBlueprint,
    members: &[String],
    eval: &mut ContractRoomEfficiencyDetail,
    trade_output_per_day: &mut Option<f64>,
    manual_skill_efficiency_pct: f64,
    ignores_order_eff: bool,
) {
    let skill_efficiency = round3(manual_skill_efficiency_pct / 100.0);
    if ignores_order_eff {
        eval.skill_efficiency = skill_efficiency;
        eval.total_efficiency =
            round3(eval.base_efficiency + skill_efficiency + eval.global_efficiency);
        eval.used_manual_skill_override = Some(manual_skill_efficiency_pct);
        return;
    }

    let orig_total = eval.total_efficiency;
    let orig_daily = eval.daily_output.unwrap_or(0.0);

    let total_efficiency = round3(eval.base_efficiency + skill_efficiency + eval.global_efficiency);
    let final_efficiency = round3(total_efficiency * eval.order_multiplier);
    let gold_mult = eval.gold_output_multiplier.unwrap_or(0.0);

    eval.skill_efficiency = skill_efficiency;
    eval.total_efficiency = total_efficiency;
    eval.final_efficiency = final_efficiency;
    eval.used_manual_skill_override = Some(manual_skill_efficiency_pct);

    if gold_mult > 0.0 {
        eval.gold_equivalent_efficiency = round3(total_efficiency * gold_mult);
    }
    if room.kind == FacilityKind::TradePost && !members.is_empty() {
        eval.trade_equivalent_efficiency = Some(round3(
            final_efficiency - eval.base_efficiency - eval.global_efficiency,
        ));
    }

    match room.kind {
        FacilityKind::TradePost => {
            let order = match room.product.as_ref() {
                Some(RoomProduct::Trade { order }) => *order,
                _ => TradeOrderKind::Gold,
            };
            let new_daily = match order {
                TradeOrderKind::Gold => {
                    if orig_total > 0.0 {
                        orig_daily * (total_efficiency / orig_total)
                    } else {
                        regular_trade_unit_output_per_day(room.level) * total_efficiency
                    }
                }
                TradeOrderKind::Originium => ORUNDUM_ORDER_BASE_DAILY * final_efficiency,
            };
            eval.daily_output = Some(new_daily);
            *trade_output_per_day = Some(new_daily);
        }
        FacilityKind::Factory => {
            let unit_daily = match room.product.as_ref() {
                Some(RoomProduct::Factory {
                    recipe: RecipeKind::Gold,
                }) => GOLD_VALUE_BASE_DAILY,
                Some(RoomProduct::Factory {
                    recipe: RecipeKind::BattleRecord,
                }) => EXPERIENCE_BASE_DAILY,
                Some(RoomProduct::Factory {
                    recipe: RecipeKind::Originium,
                }) => SHARD_BASE_DAILY,
                _ => 0.0,
            };
            eval.daily_output = Some(unit_daily * final_efficiency);
        }
        _ => {}
    }
}

fn compute_drone_accounting(
    shifts: &[ContractScheduleExportShiftInput],
    shift_blueprints: &[BaseBlueprint],
    rooms_by_shift: &[Vec<EvalRoomRecord>],
    total_hours: f64,
) -> ManualDroneAccounting {
    let scale = if total_hours > 0.0 {
        24.0 / total_hours
    } else {
        1.0
    };
    let mut per_shift = Vec::with_capacity(shifts.len());
    let mut total_lmd = 0.0;
    let mut total_gold = 0.0;
    let mut total_br = 0.0;

    for (shift_index, shift) in shifts.iter().enumerate() {
        let bp = &shift_blueprints[shift_index];
        let evals = &rooms_by_shift[shift_index];

        let power_charge = 1.0
            + evals
                .iter()
                .filter(|r| r.facility == ContractFacilityKind::PowerPlant)
                .map(|r| r.detail.final_efficiency)
                .sum::<f64>();

        let drones = power_charge / 6.0 * shift.duration_hours * 60.0;
        let equiv_eff = drones / 480.0;

        let target_id = shift
            .drone_target_room_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut target_facility: Option<ContractFacilityKind> = None;
        let mut lmd = 0.0;
        let mut pure_gold = 0.0;
        let mut battle_records = 0.0;

        if let Some(tid) = target_id {
            if let Some(room) = bp.room(&RoomId::new(tid.to_string())) {
                match room.kind {
                    FacilityKind::TradePost => {
                        target_facility = Some(ContractFacilityKind::TradePost);
                        let is_gold_order = matches!(
                            room.product,
                            Some(RoomProduct::Trade {
                                order: TradeOrderKind::Gold
                            }) | None
                        );
                        if is_gold_order {
                            let eval_room = evals.iter().find(|r| r.room_id == tid);
                            let order_mult =
                                eval_room.map(|r| r.detail.order_multiplier).unwrap_or(1.0);
                            let gold_mult = eval_room
                                .and_then(|r| r.detail.gold_output_multiplier)
                                .unwrap_or(0.0);
                            lmd = if eval_room.is_none_or(|r| r.members.is_empty()) {
                                equiv_eff * regular_trade_unit_output_per_day(room.level) * scale
                            } else {
                                equiv_eff * GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY * order_mult * scale
                            };
                            pure_gold = equiv_eff * (gold_mult * GOLD_VALUE_BASE_DAILY) * scale;
                        }
                    }
                    FacilityKind::Factory => {
                        target_facility = Some(ContractFacilityKind::Factory);
                        match room.product {
                            Some(RoomProduct::Factory {
                                recipe: RecipeKind::Gold,
                            }) => {
                                pure_gold = equiv_eff * GOLD_VALUE_BASE_DAILY * scale;
                            }
                            Some(RoomProduct::Factory {
                                recipe: RecipeKind::BattleRecord,
                            }) => {
                                battle_records = equiv_eff * EXPERIENCE_BASE_DAILY * scale;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }

        total_lmd += lmd;
        total_gold += pure_gold;
        total_br += battle_records;
        per_shift.push(ManualShiftDroneSummary {
            shift_index,
            target_room_id: target_id.map(str::to_string),
            target_facility,
            lmd_per_day: lmd,
            pure_gold_per_day: pure_gold,
            battle_records_per_day: battle_records,
        });
    }

    ManualDroneAccounting {
        total_lmd_per_day: total_lmd,
        total_pure_gold_per_day: total_gold,
        total_battle_records_per_day: total_br,
        per_shift,
    }
}

fn compute_daily_totals(
    shifts: &[EvalShiftSummary],
    shift_blueprints: &[BaseBlueprint],
    rooms_by_shift: &[Vec<EvalRoomRecord>],
    drone_accounting: &ManualDroneAccounting,
    total_hours: f64,
) -> ContractDailyTotals {
    let mut lmd = 0.0;
    let mut pure_gold = 0.0;
    let mut battle_records = 0.0;
    let mut originium_shards = 0.0;
    let mut orundum_trade = 0.0;
    let mut equivalent_gold = 0.0;

    for (shift_index, summary) in shifts.iter().enumerate() {
        let weight = summary.duration_hours / total_hours;
        let bp = &shift_blueprints[shift_index];
        for room_eval in &rooms_by_shift[shift_index] {
            let Some(room_bp) = bp.room(&RoomId::new(room_eval.room_id.clone())) else {
                continue;
            };
            equivalent_gold += room_eval.detail.gold_equivalent_efficiency.max(0.0)
                * GOLD_VALUE_BASE_DAILY
                * weight;
            let daily_out = room_eval.detail.daily_output.unwrap_or(0.0);
            match (room_bp.kind, room_bp.product.as_ref()) {
                (FacilityKind::TradePost, Some(RoomProduct::Trade { order })) => match order {
                    TradeOrderKind::Gold => {
                        lmd += room_eval.trade_output_per_day.unwrap_or(daily_out) * weight
                    }
                    TradeOrderKind::Originium => orundum_trade += daily_out * weight,
                },
                (FacilityKind::TradePost, None) => {
                    lmd += room_eval.trade_output_per_day.unwrap_or(daily_out) * weight
                }
                (FacilityKind::Factory, Some(RoomProduct::Factory { recipe })) => match recipe {
                    RecipeKind::Gold => pure_gold += daily_out * weight,
                    RecipeKind::BattleRecord => battle_records += daily_out * weight,
                    RecipeKind::Originium => originium_shards += daily_out * weight,
                    RecipeKind::All => {}
                },
                _ => {}
            }
        }
    }

    let orundum = (originium_shards * ORUNDUM_PER_SHARD).min(orundum_trade);
    ContractDailyTotals {
        trade: round3(shifts.iter().map(|s| s.weighted_trade).sum()),
        manufacture: round3(shifts.iter().map(|s| s.weighted_manufacture).sum()),
        power: round3(shifts.iter().map(|s| s.weighted_power).sum()),
        production: ContractDailyProduction {
            lmd,
            pure_gold,
            battle_records,
            orundum,
            originium_shards,
            equivalent_gold: Some(equivalent_gold),
        },
        drone_production: Some(ContractDroneProduction {
            lmd: drone_accounting.total_lmd_per_day,
            pure_gold: drone_accounting.total_pure_gold_per_day,
            battle_records: drone_accounting.total_battle_records_per_day,
        }),
    }
}
