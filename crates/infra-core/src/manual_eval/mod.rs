//! Manual schedule evaluation (`schedule` and `efficiency` dual modes).

use std::collections::{BTreeSet, HashMap, HashSet};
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

fn room_capacity(room: &RoomBlueprint) -> usize {
    match room.kind {
        FacilityKind::Dormitory => room.dorm_bed_count().clamp(1, 5) as usize,
        FacilityKind::ControlCenter => room.level.clamp(1, 5) as usize,
        FacilityKind::TradePost | FacilityKind::Factory => room.level.clamp(1, 3) as usize,
        FacilityKind::MeetingRoom | FacilityKind::TrainingRoom => 2,
        FacilityKind::Recycle => crate::layout::recycle_operator_capacity(room.level),
        _ => 1,
    }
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
    let (_effective_locks, effective_dorm_locks) = normalize_dorm_locks(
        &request.dorm_locks,
        cycles,
        &request.shifts,
        &base_blueprint,
        cancel,
    )?;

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

        let shift_assignment = build_shift_assignment(
            &shift_blueprint,
            shift,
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
        let evals = &rooms_by_shift[shift_index];
        let eval_by_id: HashMap<&str, &ContractRoomEfficiencyDetail> = evals
            .iter()
            .map(|e| (e.room_id.as_str(), &e.detail))
            .collect();
        let drone_summary = drone_accounting.per_shift.get(shift_index).cloned();

        let mut contract_rooms = Vec::with_capacity(bp.rooms.len());
        for bp_room in &bp.rooms {
            let room_input = find_shift_room(shift, &bp_room.id.0);
            let slots: Vec<ContractShiftSlotAssignment> = if let Some(ri) = room_input {
                ri.slots
                    .iter()
                    .map(|slot| {
                        let op_name = slot
                            .operator
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let is_ext = slot.is_external
                            || op_name
                                .as_deref()
                                .is_some_and(|name| external_set.contains(name));
                        ContractShiftSlotAssignment {
                            operator: op_name,
                            skill_index: slot.skill_index,
                            is_locked: slot.is_locked,
                            is_autofill: slot.is_autofill,
                            is_external: is_ext,
                        }
                    })
                    .collect()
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

            contract_rooms.push(ContractShiftRoom {
                room_id: bp_room.id.0.clone(),
                facility: bp_room.kind.into(),
                level: bp_room.level,
                product: bp_room.product.clone().map(Into::into),
                slots,
                efficiency: eval_by_id.get(bp_room.id.0.as_str()).copied().cloned(),
                autofill: room_input.and_then(|r| r.autofill),
                autofill_slots: room_input
                    .map(|r| r.autofill_slots.clone())
                    .unwrap_or_default(),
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
            training_assist: shift
                .training_assist
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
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

pub(crate) fn normalize_dorm_locks_for_rooms(
    raw_locks: &[String],
    cycles: u8,
    shifts: &[ContractScheduleExportShiftInput],
    dorm_ids: &BTreeSet<&str>,
    cancel: &CancelToken,
) -> Result<(BTreeSet<(u8, usize, String)>, Vec<String>)> {
    cancel.check()?;
    let mut effective = BTreeSet::new();
    let mut dorm_occupants_by_shift: Vec<Option<HashSet<&str>>> = vec![None; shifts.len()];

    for (lock_idx, raw) in raw_locks.iter().enumerate() {
        if (lock_idx & 63) == 0 {
            cancel.check()?;
        }
        let mut parts = raw.split(':');
        let p0 = parts.next();
        let p1 = parts.next();
        let p2 = parts.next();
        let p3 = parts.next();
        let (cycle_opt, shift_str, op) = match (p0, p1, p2, p3) {
            (Some(shift_str), Some(op), None, None) => (None, shift_str, op),
            (Some(cycle_str), Some(shift_str), Some(op), None) => (Some(cycle_str), shift_str, op),
            _ => {
                return Err(Error::msg(format!(
                    "invalid dorm_lock '{raw}': expected 'shift:operator' or 'cycle:shift:operator'"
                )));
            }
        };

        let cycle = if let Some(cycle_str) = cycle_opt {
            let c = cycle_str.trim().parse::<u8>().map_err(|_| {
                Error::msg(format!("invalid dorm_lock '{raw}': invalid cycle index"))
            })?;
            if c >= cycles {
                return Err(Error::msg(format!(
                    "invalid dorm_lock '{raw}': cycle index {c} out of range (cycles={cycles})"
                )));
            }
            Some(c)
        } else {
            None
        };

        let shift_idx = shift_str
            .trim()
            .parse::<usize>()
            .map_err(|_| Error::msg(format!("invalid dorm_lock '{raw}': invalid shift index")))?;
        if shift_idx >= shifts.len() {
            return Err(Error::msg(format!(
                "invalid dorm_lock '{raw}': shift index {shift_idx} out of range (shifts={})",
                shifts.len()
            )));
        }
        let op_name = op.trim();
        if op_name.is_empty() {
            return Err(Error::msg(format!(
                "invalid dorm_lock '{raw}': operator name must not be empty"
            )));
        }

        if dorm_occupants_by_shift[shift_idx].is_none() {
            let mut ops_set = HashSet::new();
            let mut slot_scan = 0usize;
            for (room_idx, room_input) in shifts[shift_idx].rooms.iter().enumerate() {
                if (room_idx & 63) == 0 {
                    cancel.check()?;
                }
                if !dorm_ids.contains(room_input.room_id.as_str()) {
                    continue;
                }
                for slot in &room_input.slots {
                    if (slot_scan & 255) == 0 {
                        cancel.check()?;
                    }
                    slot_scan += 1;
                    if let Some(trimmed) = slot
                        .operator
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        ops_set.insert(trimmed);
                    }
                }
            }
            dorm_occupants_by_shift[shift_idx] = Some(ops_set);
        }

        if !dorm_occupants_by_shift[shift_idx]
            .as_ref()
            .is_some_and(|set| set.contains(op_name))
        {
            return Err(Error::msg(format!(
                "invalid dorm_lock '{raw}': operator '{op_name}' is not assigned to any dormitory in shift {}",
                shift_idx + 1
            )));
        }

        if let Some(c) = cycle {
            effective.insert((c, shift_idx, op_name.to_string()));
        } else {
            for c in 0..cycles {
                effective.insert((c, shift_idx, op_name.to_string()));
            }
        }
    }
    let mut formatted = Vec::with_capacity(effective.len());
    for (idx, (cycle, shift_idx, op)) in effective.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        formatted.push(format!("{cycle}:{shift_idx}:{op}"));
    }
    Ok((effective, formatted))
}

pub(crate) fn normalize_dorm_locks(
    raw_locks: &[String],
    cycles: u8,
    shifts: &[ContractScheduleExportShiftInput],
    blueprint: &BaseBlueprint,
    cancel: &CancelToken,
) -> Result<(BTreeSet<(u8, usize, String)>, Vec<String>)> {
    let dorm_ids: BTreeSet<&str> = blueprint
        .rooms_of(FacilityKind::Dormitory)
        .into_iter()
        .map(|r| r.id.0.as_str())
        .collect();
    normalize_dorm_locks_for_rooms(raw_locks, cycles, shifts, &dorm_ids, cancel)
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

fn build_shift_assignment(
    blueprint: &BaseBlueprint,
    shift: &ContractScheduleExportShiftInput,
    shift_index: usize,
    owned: &HashMap<String, OperatorProgress>,
    instances: &OperatorInstances,
    warnings: &mut Vec<ManualEvaluationWarning>,
    cancel: &CancelToken,
) -> Result<BaseAssignment> {
    let mut assignment = BaseAssignment::default();
    let mut assigned_in_shift = BTreeSet::new();

    for room in &blueprint.rooms {
        cancel.check()?;
        let room_input = find_shift_room(shift, &room.id.0);
        if room.kind == FacilityKind::TrainingRoom {
            if room_input.is_none()
                && shift
                    .training_assist
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
            {
                continue;
            }
            let resolved =
                resolve_training_room_slots(room_input, shift, shift_index, &room.id.0, cancel)?;
            if let Some(trainee_name) = resolved.trainee {
                if !assigned_in_shift.insert(trainee_name.clone()) {
                    return Err(Error::msg(format!(
                        "shift {} duplicate assignment: {}",
                        shift_index + 1,
                        trainee_name
                    )));
                }
                let progress = owned.get(&trainee_name).ok_or_else(|| {
                    Error::msg(format!(
                        "[MISSING_SCHEDULED_OPERATOR] {trainee_name} is not owned in the current operator box"
                    ))
                })?;
                warn_if_missing_instance(
                    instances,
                    warnings,
                    shift_index,
                    Some(&room.id.0),
                    &trainee_name,
                );
                assignment.set_room(
                    room.id.clone(),
                    vec![AssignedOperator::from_progress(&trainee_name, *progress)],
                );
            }
            if let Some(trainer) = resolved.trainer {
                if !assigned_in_shift.insert(trainer.clone()) {
                    return Err(Error::msg(format!(
                        "shift {} duplicate assignment: {}",
                        shift_index + 1,
                        trainer
                    )));
                }
                let progress = owned.get(&trainer).ok_or_else(|| {
                    Error::msg(format!(
                        "[MISSING_SCHEDULED_OPERATOR] {trainer} is not owned in the current operator box"
                    ))
                })?;
                warn_if_missing_instance(
                    instances,
                    warnings,
                    shift_index,
                    Some(&room.id.0),
                    &trainer,
                );
                assignment.training_assist =
                    Some(AssignedOperator::from_progress(&trainer, *progress));
            }
            continue;
        }

        let Some(room_input) = room_input else {
            continue;
        };
        let cap = room_capacity(room);
        let mut names: Vec<String> = Vec::with_capacity(cap);
        for (idx, slot) in room_input.slots.iter().enumerate() {
            if (idx & 255) == 0 {
                cancel.check()?;
            }
            if let Some(trimmed) = slot
                .operator
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if names.len() >= cap {
                    return Err(Error::msg(format!(
                        "shift {} room {} capacity {} exceeded: got >= {}",
                        shift_index + 1,
                        room.id.0,
                        cap,
                        cap + 1
                    )));
                }
                names.push(trimmed.to_string());
            }
        }

        let mut ops = Vec::with_capacity(names.len());
        for name in names {
            if !assigned_in_shift.insert(name.clone()) {
                return Err(Error::msg(format!(
                    "shift {} duplicate assignment: {}",
                    shift_index + 1,
                    name
                )));
            }
            let progress = owned.get(&name).ok_or_else(|| {
                Error::msg(format!(
                    "[MISSING_SCHEDULED_OPERATOR] {name} is not owned in the current operator box"
                ))
            })?;
            warn_if_missing_instance(instances, warnings, shift_index, Some(&room.id.0), &name);
            ops.push(AssignedOperator::from_progress(&name, *progress));
        }
        if !ops.is_empty() {
            assignment.set_room(room.id.clone(), ops);
        }
    }

    // Handle standalone training_assist when no training room assignment was explicitly present.
    if assignment.training_assist.is_none() {
        if let Some(trainer) = shift
            .training_assist
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !assigned_in_shift.insert(trainer.to_string()) {
                return Err(Error::msg(format!(
                    "shift {} duplicate assignment: {}",
                    shift_index + 1,
                    trainer
                )));
            }
            let progress = owned.get(trainer).ok_or_else(|| {
                Error::msg(format!(
                    "[MISSING_SCHEDULED_OPERATOR] {trainer} is not owned in the current operator box"
                ))
            })?;
            warn_if_missing_instance(instances, warnings, shift_index, None, trainer);
            assignment.training_assist = Some(AssignedOperator::from_progress(trainer, *progress));
        }
    }

    Ok(assignment)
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
