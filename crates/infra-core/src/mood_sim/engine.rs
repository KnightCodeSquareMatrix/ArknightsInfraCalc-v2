//! Deterministic multi-cycle mood trajectory simulator (`simulate_mood_trajectory`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractBaseBlueprint, ContractFacilityKind, ContractGlobalResourceKey,
    ContractScheduleExportRoomInput, ContractScheduleExportShiftInput, MoodEventKind,
    MoodFiammettaMode, MoodFiammettaRuleInput, MoodIdleCandidate, MoodIdleDormOperator,
    MoodIdleDormOption, MoodOperatorRateLedger, MoodSimulateRequest, MoodSimulateResponse,
    MoodTimelineEvent, MoodTimelinePoint, MoodTimelineSegment, HTTP_CONTRACT_VERSION,
    SCHEDULE_MODEL_ID,
};
use crate::error::{Error, Result};
use crate::resolved_shift::NormalizedDormLocks;
use crate::runtime::SolverCoreData;

use super::catalog::{
    active_skills_of_kind, compute_ledger_exact, compute_ledger_with_mode_exact, compute_variables,
    compute_variables_with_mode, contract_room_product_to_recipe, is_working_room, mood_lt,
    rejects_external_dorm_recovery, select_dorm_single_beneficiary, EvalBoundaryMode,
    ExactRateLedger, ResolvedCatalog, SimOp, SimRoom, SimWorld, FIAMMETTA_OPERATOR,
    FIAMMETTA_SKILL_TEMPLATE, MONSTER_CUISINE,
};
use super::expansion::{ExactRational, SimBudget, MAX_TOTAL_SIMULATION_STEPS};

const ALLOWED_CYCLE_HOURS_U64: [u64; 3] = [24, 36, 48];
const THRESHOLDS_U64: [u64; 5] = [0, 12, 18, 20, 24];
static ZERO_RATIONAL: ExactRational = ExactRational::ZERO;

#[derive(Debug, Clone)]
struct ShiftClock {
    shift_start_acc: ExactRational,
    shift_end_acc: ExactRational,
    elapsed: ExactRational,
    rem: ExactRational,
}

impl ShiftClock {
    #[inline]
    fn new(
        shift_start_acc: &ExactRational,
        shift_end_acc: &ExactRational,
        duration: ExactRational,
    ) -> Self {
        Self {
            shift_start_acc: shift_start_acc.clone(),
            shift_end_acc: shift_end_acc.clone(),
            elapsed: ExactRational::ZERO,
            rem: duration,
        }
    }

    #[inline]
    fn has_remaining(&self) -> bool {
        self.rem.signum() > 0
    }

    #[inline]
    fn cap_step(&self, max_step: &ExactRational) -> ExactRational {
        if self.rem.cmp(max_step) != Ordering::Greater {
            self.rem.clone()
        } else {
            max_step.clone()
        }
    }

    #[inline]
    fn advance_checked(
        &mut self,
        dt: &ExactRational,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<ExactRational> {
        self.elapsed = self.elapsed.add_checked(dt, cancel, budget)?;
        self.rem = self.rem.sub_checked(dt, cancel, budget)?;
        if self.rem.signum() <= 0 {
            self.rem = ExactRational::ZERO;
            return Ok(self.shift_end_acc.clone());
        }
        self.shift_start_acc
            .add_checked(&self.elapsed, cancel, budget)
    }
}

pub(crate) fn contract_facility_to_sim_type(kind: ContractFacilityKind) -> &'static str {
    match kind {
        ContractFacilityKind::ControlCenter => "control_center",
        ContractFacilityKind::TradePost => "trading",
        ContractFacilityKind::Factory => "manufacturing",
        ContractFacilityKind::PowerPlant => "power",
        ContractFacilityKind::Dormitory => "dormitory",
        ContractFacilityKind::Office => "office",
        ContractFacilityKind::MeetingRoom => "reception",
        ContractFacilityKind::TrainingRoom => "training",
        ContractFacilityKind::Workshop => "workshop",
        ContractFacilityKind::Recycle => "recycle",
    }
}

pub(crate) fn validate_sim_blueprint(layout: &ContractBaseBlueprint) -> Result<()> {
    if layout.rooms.is_empty() {
        return Err(Error::msg("blueprint must contain at least one room"));
    }
    let mut seen = HashSet::with_capacity(layout.rooms.len());
    for room in &layout.rooms {
        let id = room.id.trim();
        if id.is_empty() {
            return Err(Error::msg("blueprint room id must not be empty"));
        }
        if !seen.insert(id) {
            return Err(Error::msg(format!("duplicate blueprint room id: {id}")));
        }
        if room.level == 0 {
            return Err(Error::msg(format!(
                "blueprint room {id} level must be at least 1"
            )));
        }
        if let Some(beds) = room.dorm_beds {
            if room.kind == ContractFacilityKind::Dormitory && !(1..=5).contains(&beds) {
                return Err(Error::msg(format!(
                    "dormitory {id} dorm_beds must be 1..=5, got {beds}"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn room_capacity_from_blueprint(
    kind: ContractFacilityKind,
    level: u8,
    dorm_beds: Option<u8>,
) -> usize {
    match kind {
        ContractFacilityKind::Dormitory => dorm_beds.unwrap_or(5).clamp(1, 5) as usize,
        ContractFacilityKind::ControlCenter => level.clamp(1, 5) as usize,
        ContractFacilityKind::TradePost | ContractFacilityKind::Factory => {
            level.clamp(1, 3) as usize
        }
        ContractFacilityKind::MeetingRoom | ContractFacilityKind::TrainingRoom => 2,
        ContractFacilityKind::Recycle => crate::layout::recycle_operator_capacity(level),
        ContractFacilityKind::PowerPlant
        | ContractFacilityKind::Office
        | ContractFacilityKind::Workshop => 1,
    }
}

pub(crate) fn build_owned_roster_map(
    operbox: &[crate::contracts::ContractOperBoxEntry],
    cancel: &CancelToken,
) -> Result<HashMap<String, (u8, u32, u8)>> {
    let mut map: HashMap<String, (u8, u32, u8)> = HashMap::new();
    for (idx, entry) in operbox.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        if !entry.own {
            continue;
        }
        if entry.elite > 2 {
            return Err(Error::msg(format!(
                "operbox entry {} has invalid elite {}",
                entry.name, entry.elite
            )));
        }
        let level = entry.level.max(1);
        map.entry(entry.name.clone())
            .and_modify(|(e, l, r)| {
                if entry.elite > *e {
                    *e = entry.elite;
                    *l = level;
                    *r = entry.rarity;
                } else if entry.elite == *e {
                    *l = (*l).max(level);
                    *r = (*r).max(entry.rarity);
                }
            })
            .or_insert((entry.elite, level, entry.rarity));
    }
    Ok(map)
}

fn find_shift_room<'a>(
    shift: &'a ContractScheduleExportShiftInput,
    room_id: &str,
) -> Option<&'a ContractScheduleExportRoomInput> {
    shift.rooms.iter().find(|r| r.room_id == room_id)
}

fn extract_occupied_room_slots(
    room_id: &str,
    room_kind: ContractFacilityKind,
    capacity: usize,
    shift: &ContractScheduleExportShiftInput,
    shift_index: usize,
    cancel: &CancelToken,
) -> Result<Vec<(usize, String)>> {
    let room_input = find_shift_room(shift, room_id);
    if room_kind == ContractFacilityKind::TrainingRoom {
        let resolved = crate::manual_eval::resolve_training_room_slots(
            room_input,
            shift,
            shift_index,
            room_id,
            cancel,
        )?;
        let mut occupied = Vec::with_capacity(2);
        if let Some(trainee) = resolved.trainee {
            occupied.push((occupied.len(), trainee));
        }
        if let Some(trainer) = resolved.trainer {
            occupied.push((occupied.len(), trainer));
        }
        return Ok(occupied);
    }

    let mut occupied = Vec::with_capacity(capacity);
    if let Some(a) = room_input {
        for (idx, slot) in a.slots.iter().enumerate() {
            if (idx & 255) == 0 {
                cancel.check()?;
            }
            if let Some(trimmed) = slot
                .operator
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if occupied.len() >= capacity {
                    return Err(Error::msg(format!("Room capacity exceeded: {room_id}")));
                }
                occupied.push((idx, trimmed.to_string()));
            }
        }
    }
    Ok(occupied)
}

fn prepare_operators(
    catalog: &ResolvedCatalog,
    layout: &ContractBaseBlueprint,
    shifts: &[ContractScheduleExportShiftInput],
    owned_map: &HashMap<String, (u8, u32, u8)>,
    operbox: &[crate::contracts::ContractOperBoxEntry],
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<(Vec<SimOp>, HashMap<String, usize>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    let mut ordered_names = Vec::new();

    // Preserve first-assignment order across shifts and rooms (matches reference `prepare()`).
    let mut scan_steps = 0usize;
    for (shift_index, shift) in shifts.iter().enumerate() {
        cancel.check()?;
        for room in &layout.rooms {
            if (scan_steps & 63) == 0 {
                cancel.check()?;
            }
            scan_steps += 1;
            let capacity = room_capacity_from_blueprint(room.kind, room.level, room.dorm_beds);
            for (_, name) in extract_occupied_room_slots(
                &room.id,
                room.kind,
                capacity,
                shift,
                shift_index,
                cancel,
            )? {
                if seen.insert(name.clone()) {
                    ordered_names.push(name);
                }
            }
        }
        // Any operators assigned in `shift.rooms` keys not matching blueprint are still validated in `world_for_shift`.
    }
    let scheduled_count = ordered_names.len();

    // Then append unassigned owned operators that exist in `catalog` (preserving operbox order).
    let mut warned_unknown_owned = HashSet::new();
    for (idx, entry) in operbox.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        if !entry.own {
            continue;
        }
        if !catalog.known_operators.contains(&entry.name) {
            if warned_unknown_owned.insert(entry.name.clone()) {
                let msg = format!("Unknown owned operator ignored: {}", entry.name);
                budget.consume_output_with_bytes(
                    1,
                    (std::mem::size_of::<String>() as u64).saturating_add(msg.len() as u64),
                )?;
                warnings.push(msg);
            }
            continue;
        }
        if seen.insert(entry.name.clone()) {
            ordered_names.push(entry.name.clone());
        }
    }

    let mut ops = Vec::with_capacity(ordered_names.len());
    let mut name_to_id = HashMap::with_capacity(ordered_names.len());
    let mut catalog_warnings = BTreeSet::new();
    for (idx, name) in ordered_names.into_iter().enumerate() {
        if (idx & 63) == 0 {
            cancel.check()?;
        }
        let (elite, level, rarity) = match owned_map.get(&name) {
            Some(&(e, l, r)) => (e, l, r),
            None => {
                if idx < scheduled_count {
                    budget.consume_output_with_bytes(
                        1,
                        (std::mem::size_of::<String>() as u64).saturating_add(name.len() as u64),
                    )?;
                    warnings.push(name.clone());
                }
                (2, 1, 0)
            }
        };
        let Some(sim_op) =
            catalog.build_operator(idx, &name, elite, level, rarity, &mut catalog_warnings)
        else {
            return Err(Error::msg(format!("Unknown operator: {name}")));
        };
        name_to_id.insert(name, idx);
        ops.push(sim_op);
    }
    catalog.collect_producer_warnings_for_ops(&ops, &mut catalog_warnings);
    for warn in catalog_warnings {
        budget.consume_output_with_bytes(
            1,
            (std::mem::size_of::<String>() as u64).saturating_add(warn.len() as u64),
        )?;
        warnings.push(warn);
    }

    Ok((ops, name_to_id, warnings))
}

fn world_for_shift(
    layout: &ContractBaseBlueprint,
    shift: &ContractScheduleExportShiftInput,
    normalized_dorm_locks: &NormalizedDormLocks,
    cycle: u8,
    shift_index: usize,
    name_to_id: &HashMap<String, usize>,
    cancel: &CancelToken,
) -> Result<SimWorld> {
    let valid_room_ids: HashSet<&str> = layout.rooms.iter().map(|r| r.id.as_str()).collect();
    let mut seen_rooms = HashSet::new();
    for (idx, room_input) in shift.rooms.iter().enumerate() {
        if (idx & 63) == 0 {
            cancel.check()?;
        }
        if !valid_room_ids.contains(room_input.room_id.as_str()) {
            return Err(Error::msg(format!(
                "shift {} references unknown room: {}",
                shift_index + 1,
                room_input.room_id
            )));
        }
        if !seen_rooms.insert(room_input.room_id.as_str()) {
            return Err(Error::msg(format!(
                "shift {} has duplicate room entry: {}",
                shift_index + 1,
                room_input.room_id
            )));
        }
    }

    let mut assigned = HashSet::new();
    let mut rooms = Vec::with_capacity(layout.rooms.len());
    for (r_idx, r) in layout.rooms.iter().enumerate() {
        if (r_idx & 63) == 0 {
            cancel.check()?;
        }
        let capacity = room_capacity_from_blueprint(r.kind, r.level, r.dorm_beds);
        let occupied_entries =
            extract_occupied_room_slots(&r.id, r.kind, capacity, shift, shift_index, cancel)?;
        let occupied_count = occupied_entries.len();
        let mut occupied_ids: Vec<(usize, usize)> = Vec::with_capacity(occupied_count);
        for (idx, n) in occupied_entries {
            if !assigned.insert(n.clone()) {
                return Err(Error::msg(format!("Duplicate assignment: {n}")));
            }
            let &oid = name_to_id
                .get(&n)
                .ok_or_else(|| Error::msg(format!("Unknown operator: {n}")))?;
            occupied_ids.push((idx, oid));
        }
        let (slot_op_ids, _) = crate::export::maa::normalize_occupied_slots(occupied_ids, capacity);
        let op_ids: Vec<usize> = slot_op_ids.iter().flatten().copied().collect();
        let shift_room_input = find_shift_room(shift, &r.id);
        let shift_product = shift_room_input.and_then(|a| a.product.as_ref());
        let recipe = contract_room_product_to_recipe(r.kind, shift_product.or(r.product.as_ref()))?;
        let autofill_open_slots: Vec<usize> = if r.kind == ContractFacilityKind::Dormitory {
            let mut locked_empty = vec![false; capacity];
            if let Some(active_locks) = normalized_dorm_locks.active_locks_at(cycle, shift_index) {
                for ((lock_room_id, lock_slot_idx), bed_lock) in active_locks {
                    if lock_room_id == &r.id
                        && *lock_slot_idx < capacity
                        && bed_lock.target.is_empty()
                    {
                        locked_empty[*lock_slot_idx] = true;
                    }
                }
            }
            let raw_autofill = shift_room_input.and_then(|ri| ri.autofill);
            let mut explicit_slot_set = BTreeSet::new();
            let mut had_explicit_autofill_slots = false;
            if let Some(ri) = shift_room_input {
                if !ri.autofill_slots.is_empty() {
                    had_explicit_autofill_slots = true;
                    for &idx in &ri.autofill_slots {
                        if idx < capacity {
                            explicit_slot_set.insert(idx);
                        }
                    }
                }
                for (idx, s) in ri.slots.iter().take(capacity).enumerate() {
                    if s.is_autofill {
                        had_explicit_autofill_slots = true;
                        explicit_slot_set.insert(idx);
                    }
                }
            }
            if raw_autofill == Some(false) {
                Vec::new()
            } else if had_explicit_autofill_slots {
                explicit_slot_set
                    .into_iter()
                    .filter(|&idx| slot_op_ids[idx].is_none() && !locked_empty[idx])
                    .collect()
            } else if raw_autofill == Some(true) {
                (0..capacity)
                    .filter(|&idx| slot_op_ids[idx].is_none() && !locked_empty[idx])
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let autofill_projected_count = op_ids.len() + autofill_open_slots.len();
        rooms.push(SimRoom {
            id: r.id.clone(),
            room_type: contract_facility_to_sim_type(r.kind).to_string(),
            level: r.level,
            capacity,
            recipe,
            op_ids,
            slot_op_ids,
            autofill_open_slots,
            autofill_projected_count,
        });
    }

    let mut initial = BTreeMap::new();
    let monster_cuisine = layout
        .scenario
        .initial_global
        .get(&ContractGlobalResourceKey::MonsterCuisine)
        .copied()
        .unwrap_or(0.0);
    if !monster_cuisine.is_finite() {
        return Err(Error::msg(
            "Invalid initial_global value for monster_cuisine: must be finite",
        ));
    }
    initial.insert(MONSTER_CUISINE.to_string(), monster_cuisine);

    Ok(SimWorld { rooms, initial })
}

#[inline]
fn moods_ops_cost(ops: &[SimOp]) -> (u64, u64) {
    let entry_overhead = (std::mem::size_of::<String>() + std::mem::size_of::<f64>() + 24) as u64;
    let mut items = 0u64;
    let mut bytes = 0u64;
    for o in ops {
        if o.mood_acc.cmp_u64(24) != Ordering::Equal {
            items += 1;
            bytes = bytes.saturating_add(entry_overhead.saturating_add(o.name.len() as u64));
        }
    }
    (items, bytes)
}

#[inline]
fn all_moods_ops_cost(ops: &[SimOp]) -> (u64, u64) {
    let entry_overhead = (std::mem::size_of::<String>() + std::mem::size_of::<f64>() + 24) as u64;
    let items = ops.len() as u64;
    let bytes = ops
        .iter()
        .map(|o| entry_overhead.saturating_add(o.name.len() as u64))
        .sum();
    (items, bytes)
}

#[inline]
fn moods_map_cost(moods: &BTreeMap<String, f64>) -> (u64, u64) {
    let entry_overhead = (std::mem::size_of::<String>() + std::mem::size_of::<f64>() + 24) as u64;
    let items = moods.len() as u64;
    let bytes = moods
        .keys()
        .map(|k| entry_overhead.saturating_add(k.len() as u64))
        .sum();
    (items, bytes)
}

fn snapshot_moods_checked(ops: &[SimOp], budget: &mut SimBudget) -> Result<BTreeMap<String, f64>> {
    let (items, bytes) = moods_ops_cost(ops);
    budget.consume_output_with_bytes(items, bytes)?;
    Ok(ops
        .iter()
        .filter(|o| o.mood_acc.cmp_u64(24) != Ordering::Equal)
        .map(|o| (o.name.clone(), o.mood))
        .collect())
}

fn snapshot_all_moods_checked(
    ops: &[SimOp],
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, f64>> {
    let (items, bytes) = all_moods_ops_cost(ops);
    budget.consume_output_with_bytes(items, bytes)?;
    Ok(ops.iter().map(|o| (o.name.clone(), o.mood)).collect())
}

fn clone_moods_checked(
    moods: &BTreeMap<String, f64>,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, f64>> {
    let (items, bytes) = moods_map_cost(moods);
    budget.consume_output_with_bytes(items, bytes)?;
    Ok(moods.clone())
}

#[inline]
fn rooms_world_cost(world: &SimWorld, ops: &[SimOp]) -> (u64, u64) {
    let room_overhead =
        (std::mem::size_of::<String>() + std::mem::size_of::<Vec<String>>() + 24) as u64;
    let name_overhead = std::mem::size_of::<String>() as u64;
    let items = world.rooms.iter().map(|r| 1 + r.op_ids.len() as u64).sum();
    let bytes = world
        .rooms
        .iter()
        .map(|r| {
            room_overhead
                .saturating_add(r.id.len() as u64)
                .saturating_add(
                    r.op_ids
                        .iter()
                        .map(|&id| name_overhead.saturating_add(ops[id].name.len() as u64))
                        .sum::<u64>(),
                )
        })
        .sum();
    (items, bytes)
}

#[inline]
fn rooms_map_cost(rooms: &BTreeMap<String, Vec<String>>) -> (u64, u64) {
    let room_overhead =
        (std::mem::size_of::<String>() + std::mem::size_of::<Vec<String>>() + 24) as u64;
    let name_overhead = std::mem::size_of::<String>() as u64;
    let items = rooms.iter().map(|(_, v)| 1 + v.len() as u64).sum();
    let bytes = rooms
        .iter()
        .map(|(id, v)| {
            room_overhead
                .saturating_add(id.len() as u64)
                .saturating_add(
                    v.iter()
                        .map(|n| name_overhead.saturating_add(n.len() as u64))
                        .sum::<u64>(),
                )
        })
        .sum();
    (items, bytes)
}

fn snapshot_rooms_checked(
    world: &SimWorld,
    ops: &[SimOp],
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, Vec<String>>> {
    let (items, bytes) = rooms_world_cost(world, ops);
    budget.consume_output_with_bytes(items, bytes)?;
    Ok(world
        .rooms
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                r.op_ids.iter().map(|&id| ops[id].name.clone()).collect(),
            )
        })
        .collect())
}

fn clone_rooms_checked(
    rooms: &BTreeMap<String, Vec<String>>,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, Vec<String>>> {
    let (items, bytes) = rooms_map_cost(rooms);
    budget.consume_output_with_bytes(items, bytes)?;
    Ok(rooms.clone())
}

#[inline]
fn event_header_cost(
    operator: &str,
    target: Option<&str>,
    room: Option<&str>,
    reason: Option<&str>,
) -> (u64, u64) {
    let bytes = (std::mem::size_of::<MoodTimelineEvent>() as u64)
        .saturating_add(operator.len() as u64)
        .saturating_add(target.map_or(0, |s| s.len() as u64))
        .saturating_add(room.map_or(0, |s| s.len() as u64))
        .saturating_add(reason.map_or(0, |s| s.len() as u64));
    (1, bytes)
}

#[derive(Debug, Clone, Default)]
struct DormRoomLockState {
    prev_slots: Vec<Option<usize>>,
    locked_target: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DormSingleTracker {
    rooms: HashMap<String, DormRoomLockState>,
}

impl DormSingleTracker {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_world(
        &mut self,
        catalog: &ResolvedCatalog,
        world: &SimWorld,
        ops: &[SimOp],
        vars: &BTreeMap<String, ExactRational>,
        mode: EvalBoundaryMode<'_>,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<()> {
        let mut active_dorm_ids: HashSet<&str> = HashSet::new();
        for r in &world.rooms {
            if r.room_type != "dormitory" {
                continue;
            }
            active_dorm_ids.insert(r.id.as_str());
            let state = self.rooms.entry(r.id.clone()).or_default();

            let is_active_provider =
                |oid: usize| !active_skills_of_kind(&ops[oid], "dorm_single", mode).is_empty();

            let mut valid_target: Option<usize> = None;
            if let Some(target) = state.locked_target {
                let target_kept_seat = r.slot_op_ids.iter().enumerate().any(|(idx, &opt_oid)| {
                    opt_oid == Some(target)
                        && state.prev_slots.get(idx).copied().flatten() == Some(target)
                });
                let provider_kept_seat = r.slot_op_ids.iter().enumerate().any(|(idx, &opt_oid)| {
                    opt_oid.is_some_and(|oid| {
                        is_active_provider(oid)
                            && state.prev_slots.get(idx).copied().flatten() == Some(oid)
                    })
                });
                if target_kept_seat
                    && provider_kept_seat
                    && !is_active_provider(target)
                    && !rejects_external_dorm_recovery(&ops[target])
                    && mood_lt(&ops[target], 24.0, mode)
                {
                    valid_target = Some(target);
                }
            }

            if let Some(target) = valid_target {
                state.prev_slots = r.slot_op_ids.clone();
                state.locked_target = Some(target);
                continue;
            }

            let mut present: Vec<usize> = Vec::with_capacity(r.op_ids.len());
            let mut newly_added: Vec<usize> = Vec::with_capacity(r.op_ids.len());
            for (idx, &opt_oid) in r.slot_op_ids.iter().enumerate() {
                let Some(oid) = opt_oid else {
                    continue;
                };
                if state.prev_slots.get(idx).copied().flatten() == Some(oid) {
                    present.push(oid);
                } else {
                    newly_added.push(oid);
                }
            }

            let mut new_lock = if present.iter().any(|&oid| is_active_provider(oid)) {
                select_dorm_single_beneficiary(
                    catalog,
                    world,
                    ops,
                    r,
                    vars,
                    mode,
                    Some(&present),
                    cancel,
                    budget,
                )?
            } else {
                None
            };

            if new_lock.is_none() {
                for oid in newly_added {
                    present.push(oid);
                    if present.iter().any(|&p| is_active_provider(p)) {
                        new_lock = select_dorm_single_beneficiary(
                            catalog,
                            world,
                            ops,
                            r,
                            vars,
                            mode,
                            Some(&present),
                            cancel,
                            budget,
                        )?;
                        if new_lock.is_some() {
                            break;
                        }
                    }
                }
            }

            state.prev_slots = r.slot_op_ids.clone();
            state.locked_target = new_lock;
        }
        self.rooms
            .retain(|room_id, _| active_dorm_ids.contains(room_id.as_str()));
        Ok(())
    }

    pub(crate) fn as_room_locks(&self) -> HashMap<String, usize> {
        self.rooms
            .iter()
            .filter_map(|(room_id, state)| state.locked_target.map(|t| (room_id.clone(), t)))
            .collect()
    }
}

pub(crate) fn validate_ledger_finite(op_name: &str, ledger: &ExactRateLedger) -> Result<()> {
    if !ledger.consume.is_finite()
        || !ledger.recover.is_finite()
        || !ledger.net.is_finite()
        || ledger.items.iter().any(|item| !item.delta.is_finite())
    {
        return Err(Error::msg(format!(
            "Non-finite mood rate ledger computed for {op_name}"
        )));
    }
    Ok(())
}

#[inline]
pub(crate) fn exact_ledger_cost(op_name_len: usize, ledger: &ExactRateLedger) -> (u64, u64) {
    let entry_overhead =
        (std::mem::size_of::<String>() + std::mem::size_of::<MoodOperatorRateLedger>() + 24) as u64;
    let items = 1_u64.saturating_add(ledger.items.len() as u64);
    let mut bytes = entry_overhead.saturating_add(op_name_len as u64);
    for item in &ledger.items {
        bytes = bytes.saturating_add(item.materialized_bytes());
    }
    (items, bytes)
}

fn evaluate_all_ledgers_with_mode(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    mode: EvalBoundaryMode<'_>,
    dorm_tracker: Option<&DormSingleTracker>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, ExactRateLedger>> {
    let vars = compute_variables_with_mode(catalog, world, ops, mode, cancel, budget)?;
    let locks = dorm_tracker.map(DormSingleTracker::as_room_locks);
    let mut present = HashSet::new();
    for r in &world.rooms {
        for &oid in &r.op_ids {
            present.insert(oid);
        }
    }
    let mut out = BTreeMap::new();
    let mut total_items: u64 = 0;
    let mut total_bytes: u64 = 0;
    for (idx, op) in ops.iter().enumerate() {
        if (idx & 63) == 0 {
            cancel.check()?;
        }
        if !present.contains(&op.id) {
            continue;
        }
        let exact = compute_ledger_with_mode_exact(
            catalog,
            world,
            ops,
            op.id,
            &vars,
            mode,
            locks.as_ref(),
            cancel,
            budget,
        )?;
        validate_ledger_finite(&op.name, &exact)?;
        let (op_items, op_bytes) = exact_ledger_cost(op.name.len(), &exact);
        total_items = total_items.saturating_add(op_items);
        total_bytes = total_bytes.saturating_add(op_bytes);
        budget.ensure_output_fits(total_items, total_bytes)?;
        out.insert(op.name.clone(), exact);
    }
    Ok(out)
}

fn evaluate_all_ledgers(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    dorm_tracker: Option<&DormSingleTracker>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, ExactRateLedger>> {
    evaluate_all_ledgers_with_mode(
        catalog,
        world,
        ops,
        EvalBoundaryMode::ExactPoint,
        dorm_tracker,
        cancel,
        budget,
    )
}

#[inline]
fn ledgers_cost(map: &BTreeMap<String, ExactRateLedger>) -> (u64, u64) {
    let mut items: u64 = 0;
    let mut bytes: u64 = 0;
    for (k, v) in map {
        let (op_items, op_bytes) = exact_ledger_cost(k.len(), v);
        items = items.saturating_add(op_items);
        bytes = bytes.saturating_add(op_bytes);
    }
    (items, bytes)
}

fn ledgers_to_contract_checked(
    map: &BTreeMap<String, ExactRateLedger>,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, MoodOperatorRateLedger>> {
    let (items, bytes) = ledgers_cost(map);
    budget.consume_output_with_bytes(items, bytes)?;
    Ok(map
        .iter()
        .map(|(k, v)| (k.clone(), v.to_contract_ledger()))
        .collect())
}

fn dir_from_rate(mood_acc: &ExactRational, rate_acc: &ExactRational) -> i8 {
    let sig = rate_acc.signum();
    if sig > 0 && mood_acc.signum() > 0 {
        -1
    } else if sig < 0 && mood_acc.cmp_u64(24) == Ordering::Less {
        1
    } else {
        0
    }
}

fn compute_right_limit_dirs(
    ops: &[SimOp],
    ledgers: &BTreeMap<String, ExactRateLedger>,
    boundary_hold: &[bool],
) -> Vec<i8> {
    ops.iter()
        .map(|op| {
            if boundary_hold[op.id] {
                0
            } else {
                let rate = ledgers
                    .get(&op.name)
                    .map(|l| &l.net_acc)
                    .unwrap_or(&ZERO_RATIONAL);
                dir_from_rate(&op.mood_acc, rate)
            }
        })
        .collect()
}

fn apply_boundary_holds(
    ops: &[SimOp],
    ledgers: &mut BTreeMap<String, ExactRateLedger>,
    boundary_hold: &[bool],
) {
    for op in ops {
        if !boundary_hold[op.id] {
            continue;
        }
        if let Some(ledger) = ledgers.get_mut(&op.name) {
            ledger.effective_slope_acc = ExactRational::ZERO;
            ledger.net = 0.0;
            ledger.boundary_hold = true;
        }
    }
}

fn evaluate_right_limit_step(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    dirs: &[i8],
    dorm_tracker: &DormSingleTracker,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<(BTreeMap<String, ExactRateLedger>, DormSingleTracker)> {
    let mode = EvalBoundaryMode::RightLimit { dirs };
    let mut trial_tracker = dorm_tracker.clone();
    let trial_vars = compute_variables_with_mode(catalog, world, ops, mode, cancel, budget)?;
    trial_tracker.sync_world(catalog, world, ops, &trial_vars, mode, cancel, budget)?;
    let ledgers = evaluate_all_ledgers_with_mode(
        catalog,
        world,
        ops,
        mode,
        Some(&trial_tracker),
        cancel,
        budget,
    )?;
    Ok((ledgers, trial_tracker))
}

fn evaluate_open_interval_ledgers(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    point_ledgers: &BTreeMap<String, ExactRateLedger>,
    dorm_tracker: &DormSingleTracker,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<(BTreeMap<String, ExactRateLedger>, DormSingleTracker)> {
    // D1 + D12 deterministic zero-boundary hold state machine:
    // Operators at mood == 0 whose activation reverses their net rate (F0 > 0, F1 <= 0)
    // or participate in an unresolvable zero-boundary cycle are monotonically promoted into
    // `boundary_hold` (held inactive with `dir = 0` and `effective_slope_acc = 0`).
    // Because each lock promotes at least one new zero-boundary operator, convergence is
    // guaranteed in at most `ops.len()` promotions without exponential 2^k enumeration.
    let mut boundary_hold: Vec<bool> = vec![false; ops.len()];
    let max_lock_rounds = ops.len().saturating_add(1);
    let max_iters_per_round = ops.len().saturating_mul(2).max(16);

    for _lock_round in 0..max_lock_rounds {
        let mut dirs = compute_right_limit_dirs(ops, point_ledgers, &boundary_hold);
        let mut seen_dirs: Vec<Vec<i8>> = Vec::new();
        let mut locked_new_zero_op = false;

        for _iter in 0..max_iters_per_round {
            cancel.check()?;
            let (mut ledgers, trial_tracker) = evaluate_right_limit_step(
                catalog,
                world,
                ops,
                &dirs,
                dorm_tracker,
                cancel,
                budget,
            )?;
            let next_dirs = compute_right_limit_dirs(ops, &ledgers, &boundary_hold);
            if next_dirs == dirs {
                apply_boundary_holds(ops, &mut ledgers, &boundary_hold);
                return Ok((ledgers, trial_tracker));
            }
            if let Some(cycle_start) = seen_dirs.iter().position(|prev| prev == &next_dirs) {
                let mut oscillating_indices: Vec<usize> = Vec::new();
                for i in 0..ops.len() {
                    let ref_d = next_dirs[i];
                    let varied =
                        dirs[i] != ref_d || seen_dirs[cycle_start..].iter().any(|s| s[i] != ref_d);
                    if varied {
                        oscillating_indices.push(i);
                    }
                }
                let osc_zero_ops: Vec<usize> = oscillating_indices
                    .iter()
                    .copied()
                    .filter(|&i| !boundary_hold[i] && ops[i].mood_acc.is_zero())
                    .collect();

                if !osc_zero_ops.is_empty() {
                    if osc_zero_ops.len() == 1 {
                        boundary_hold[osc_zero_ops[0]] = true;
                    } else {
                        // Linear D1 source identification (O(m), never 2^k):
                        // from the inactive base state of oscillating ops, probe each zero-boundary
                        // candidate alone; if any self-reverses (F0 > 0, F1 <= 0), lock only those
                        // true sources so innocently coupled ops can still recover cleanly.
                        let mut base_dirs = next_dirs.clone();
                        for &i in &oscillating_indices {
                            base_dirs[i] = 0;
                        }
                        for (i, held) in boundary_hold.iter().enumerate() {
                            if *held {
                                base_dirs[i] = 0;
                            }
                        }
                        let mut self_reversing: Vec<usize> = Vec::new();
                        for &cand in &osc_zero_ops {
                            cancel.check()?;
                            let mut probe_dirs = base_dirs.clone();
                            probe_dirs[cand] = 1;
                            let (probe_ledgers, _) = evaluate_right_limit_step(
                                catalog,
                                world,
                                ops,
                                &probe_dirs,
                                dorm_tracker,
                                cancel,
                                budget,
                            )?;
                            let cand_rate = probe_ledgers
                                .get(&ops[cand].name)
                                .map(|l| &l.net_acc)
                                .unwrap_or(&ZERO_RATIONAL);
                            if dir_from_rate(&ops[cand].mood_acc, cand_rate) <= 0 {
                                self_reversing.push(cand);
                            }
                        }
                        if !self_reversing.is_empty() {
                            for idx in self_reversing {
                                boundary_hold[idx] = true;
                            }
                        } else {
                            for idx in osc_zero_ops {
                                boundary_hold[idx] = true;
                            }
                        }
                    }
                    locked_new_zero_op = true;
                    break;
                }

                // Non-zero-boundary oscillation: fail-closed unless zeroing oscillating entries yields
                // an exact self-consistent fixed point.
                for &i in &oscillating_indices {
                    dirs[i] = 0;
                }
                let (mut final_ledgers, final_tracker) = evaluate_right_limit_step(
                    catalog,
                    world,
                    ops,
                    &dirs,
                    dorm_tracker,
                    cancel,
                    budget,
                )?;
                let final_dirs = compute_right_limit_dirs(ops, &final_ledgers, &boundary_hold);
                if final_dirs == dirs {
                    apply_boundary_holds(ops, &mut final_ledgers, &boundary_hold);
                    return Ok((final_ledgers, final_tracker));
                }
                return Err(Error::msg(
                    "Mood right-limit evaluation oscillated without a consistent fixed point",
                ));
            }
            seen_dirs.push(dirs);
            dirs = next_dirs;
        }

        if locked_new_zero_op {
            continue;
        }

        let (mut final_ledgers, final_tracker) =
            evaluate_right_limit_step(catalog, world, ops, &dirs, dorm_tracker, cancel, budget)?;
        let final_dirs = compute_right_limit_dirs(ops, &final_ledgers, &boundary_hold);
        if final_dirs == dirs {
            apply_boundary_holds(ops, &mut final_ledgers, &boundary_hold);
            return Ok((final_ledgers, final_tracker));
        }
        return Err(Error::msg(
            "Mood right-limit evaluation failed to converge to a consistent fixed point",
        ));
    }

    Err(Error::msg(
        "Mood right-limit evaluation exceeded zero-boundary hold convergence limit",
    ))
}

fn sync_room_op_ids(room: &mut SimRoom) {
    room.sync_op_ids_and_projection();
}

fn locate_room_index(world: &SimWorld, op_id: usize) -> Option<usize> {
    world.rooms.iter().position(|r| r.op_ids.contains(&op_id))
}

fn entry_holders(world: &SimWorld, ops: &[SimOp]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (r_idx, r) in world.rooms.iter().enumerate() {
        if r.room_type != "dormitory" {
            continue;
        }
        for &oid in &r.op_ids {
            if ops[oid]
                .skills
                .iter()
                .any(|s| s.template_id == FIAMMETTA_SKILL_TEMPLATE)
            {
                out.push((oid, r_idx));
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn run_swap(
    world: &SimWorld,
    ops: &mut [SimOp],
    rule: &MoodFiammettaRuleInput,
    target_name: Option<&str>,
    swapped: &mut HashSet<usize>,
    time: f64,
    cycle: u8,
    shift: usize,
    rooms_snapshot: &BTreeMap<String, Vec<String>>,
    events: &mut Vec<MoodTimelineEvent>,
    budget: &mut SimBudget,
) -> Result<bool> {
    let mut success = false;
    let trimmed_target = target_name.map(str::trim).filter(|s| !s.is_empty());
    let all_occupants: Vec<usize> = world
        .rooms
        .iter()
        .flat_map(|r| r.op_ids.iter().copied())
        .collect();

    for (o_id, r_idx) in entry_holders(world, ops) {
        if swapped.contains(&o_id) || ops[o_id].mood_acc.cmp_u64(24) == Ordering::Less {
            continue;
        }
        let target_id: Option<usize> = match rule.mode {
            MoodFiammettaMode::Auto => all_occupants
                .iter()
                .copied()
                .filter(|&other| other != o_id)
                .min_by(|&a, &b| ops[a].mood_acc.cmp(&ops[b].mood_acc)),
            MoodFiammettaMode::Previous => {
                let r = &world.rooms[r_idx];
                let previous = r
                    .slot_op_ids
                    .iter()
                    .position(|&slot| slot == Some(o_id))
                    .and_then(|slot_idx| slot_idx.checked_sub(1))
                    .and_then(|prev_idx| r.slot_op_ids[prev_idx]);
                previous.or_else(|| {
                    r.op_ids
                        .iter()
                        .copied()
                        .filter(|&other| other != o_id)
                        .min_by(|&a, &b| ops[a].mood_acc.cmp(&ops[b].mood_acc))
                })
            }
            MoodFiammettaMode::Specified => trimmed_target.and_then(|tn| {
                all_occupants
                    .iter()
                    .copied()
                    .find(|&other| other != o_id && ops[other].name == tn)
            }),
        };

        let Some(tid) = target_id else {
            let room_id = &world.rooms[r_idx].id;
            let (ev_items, ev_bytes) = event_header_cost(
                &ops[o_id].name,
                trimmed_target,
                Some(room_id.as_str()),
                Some("entry_target_missing"),
            );
            budget.consume_output_with_bytes(ev_items, ev_bytes)?;
            let moods_snap = snapshot_moods_checked(ops, budget)?;
            let moods_before = clone_moods_checked(&moods_snap, budget)?;
            let rooms_before = clone_rooms_checked(rooms_snapshot, budget)?;
            let rooms_after = clone_rooms_checked(rooms_snapshot, budget)?;
            let seq = events.len();
            events.push(MoodTimelineEvent {
                seq,
                time,
                cycle,
                shift,
                kind: MoodEventKind::Skipped,
                operator: ops[o_id].name.clone(),
                target: trimmed_target.map(str::to_string),
                room: Some(room_id.clone()),
                reason: Some("entry_target_missing".to_string()),
                moods_before,
                moods_after: moods_snap,
                rooms_before,
                rooms_after,
            });
            continue;
        };

        let room_id = &world.rooms[r_idx].id;
        let (ev_items, ev_bytes) = event_header_cost(
            &ops[o_id].name,
            Some(ops[tid].name.as_str()),
            Some(room_id.as_str()),
            None,
        );
        budget.consume_output_with_bytes(ev_items, ev_bytes)?;
        let moods_before = snapshot_moods_checked(ops, budget)?;
        let before_acc = ops[o_id].mood_acc.clone();
        let target_acc = ops[tid].mood_acc.clone();
        let moods_after = {
            ops[o_id].set_mood_exact(target_acc);
            ops[tid].set_mood_exact(before_acc);
            snapshot_moods_checked(ops, budget)?
        };
        let rooms_before = clone_rooms_checked(rooms_snapshot, budget)?;
        let rooms_after = clone_rooms_checked(rooms_snapshot, budget)?;
        swapped.insert(o_id);
        success = true;
        let seq = events.len();
        events.push(MoodTimelineEvent {
            seq,
            time,
            cycle,
            shift,
            kind: MoodEventKind::Entry,
            operator: ops[o_id].name.clone(),
            target: Some(ops[tid].name.clone()),
            room: Some(room_id.clone()),
            reason: None,
            moods_before,
            moods_after,
            rooms_before,
            rooms_after,
        });
    }

    Ok(success)
}

#[allow(clippy::too_many_arguments)]
fn push_idle_skipped_event(
    events: &mut Vec<MoodTimelineEvent>,
    time: f64,
    cycle: u8,
    shift: usize,
    operator: &str,
    target: Option<String>,
    reason: &str,
    moods_now: &BTreeMap<String, f64>,
    rooms_now: &BTreeMap<String, Vec<String>>,
    budget: &mut SimBudget,
) -> Result<()> {
    let (ev_items, ev_bytes) = event_header_cost(operator, target.as_deref(), None, Some(reason));
    budget.consume_output_with_bytes(ev_items, ev_bytes)?;
    let moods_before = clone_moods_checked(moods_now, budget)?;
    let moods_after = clone_moods_checked(moods_now, budget)?;
    let rooms_before = clone_rooms_checked(rooms_now, budget)?;
    let rooms_after = clone_rooms_checked(rooms_now, budget)?;
    let seq = events.len();
    events.push(MoodTimelineEvent {
        seq,
        time,
        cycle,
        shift,
        kind: MoodEventKind::Skipped,
        operator: operator.to_string(),
        target,
        room: None,
        reason: Some(reason.to_string()),
        moods_before,
        moods_after,
        rooms_before,
        rooms_after,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_idle(
    catalog: &ResolvedCatalog,
    world: &mut SimWorld,
    ops: &[SimOp],
    request: &MoodSimulateRequest,
    effective_locks: &BTreeSet<(u8, usize, String)>,
    dorm_tracker: &mut DormSingleTracker,
    cycle: u8,
    shift: usize,
    time: f64,
    events: &mut Vec<MoodTimelineEvent>,
    idle_candidates: &mut Vec<MoodIdleCandidate>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<()> {
    cancel.check()?;
    let dorm_indices: Vec<usize> = world
        .rooms
        .iter()
        .enumerate()
        .filter(|(_, r)| r.room_type == "dormitory")
        .map(|(idx, _)| idx)
        .collect();
    let reverse_dorm_indices: Vec<usize> = dorm_indices.iter().copied().rev().collect();

    let is_locked = |op_id: usize| -> bool {
        effective_locks.contains(&(cycle, shift, ops[op_id].name.clone()))
    };

    let mut candidates: Vec<usize> = ops
        .iter()
        .filter(|o| {
            if o.mood_acc.cmp_u64(24) != Ordering::Less {
                return false;
            }
            match locate_room_index(world, o.id) {
                None => true,
                Some(r_idx) => matches!(
                    world.rooms[r_idx].room_type.as_str(),
                    "workshop" | "training"
                ),
            }
        })
        .map(|o| o.id)
        .collect();

    candidates.sort_by(|&a, &b| {
        let fa = u8::from(ops[a].name != FIAMMETTA_OPERATOR);
        let fb = u8::from(ops[b].name != FIAMMETTA_OPERATOR);
        let la = u8::from(locate_room_index(world, a).is_some());
        let lb = u8::from(locate_room_index(world, b).is_some());
        fa.cmp(&fb)
            .then_with(|| la.cmp(&lb))
            .then_with(|| ops[a].mood_acc.cmp(&ops[b].mood_acc))
            .then_with(|| ops[a].name.cmp(&ops[b].name))
    });

    let mut removed: HashSet<usize> = HashSet::new();

    for o_id in candidates {
        cancel.check()?;
        let current_room = locate_room_index(world, o_id).map(|idx| world.rooms[idx].id.clone());
        let idle_opt_items: u64 = 1 + dorm_indices
            .iter()
            .map(|&idx| 1 + world.rooms[idx].op_ids.len() as u64)
            .sum::<u64>();
        let idle_opt_bytes: u64 = (std::mem::size_of::<MoodIdleCandidate>() as u64)
            .saturating_add(ops[o_id].name.len() as u64)
            .saturating_add(current_room.as_ref().map_or(0, |s| s.len() as u64))
            .saturating_add(
                dorm_indices
                    .iter()
                    .map(|&idx| {
                        let r = &world.rooms[idx];
                        (std::mem::size_of::<MoodIdleDormOption>() as u64)
                            .saturating_add(r.id.len() as u64)
                            .saturating_add(
                                r.op_ids
                                    .iter()
                                    .map(|&pid| {
                                        (std::mem::size_of::<MoodIdleDormOperator>() as u64)
                                            .saturating_add(ops[pid].name.len() as u64)
                                    })
                                    .sum::<u64>(),
                            )
                    })
                    .sum::<u64>(),
            );
        budget.consume_output_with_bytes(idle_opt_items, idle_opt_bytes)?;
        let options: Vec<MoodIdleDormOption> = dorm_indices
            .iter()
            .map(|&r_idx| {
                let r = &world.rooms[r_idx];
                MoodIdleDormOption {
                    room: r.id.clone(),
                    free: r.op_ids.len() < r.capacity,
                    operators: r
                        .op_ids
                        .iter()
                        .map(|&pid| MoodIdleDormOperator {
                            name: ops[pid].name.clone(),
                            mood: ops[pid].mood,
                        })
                        .collect(),
                }
            })
            .collect();

        idle_candidates.push(MoodIdleCandidate {
            cycle,
            shift,
            operator: ops[o_id].name.clone(),
            mood: ops[o_id].mood,
            room: current_room,
            options,
        });

        let rule_key = format!("{cycle}:{shift}:{}", ops[o_id].name);
        let rule = request.idle_rules.get(&rule_key);
        if rule.is_some_and(|r| !r.enabled) {
            continue;
        }

        let rooms_now = snapshot_rooms_checked(world, ops, budget)?;
        let moods_now = snapshot_moods_checked(ops, budget)?;

        let explicit_dorm = rule
            .and_then(|r| r.dorm.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut dorm_idx: Option<usize> = if let Some(target_dorm_id) = explicit_dorm {
            dorm_indices.iter().copied().find(|&r_idx| {
                let r = &world.rooms[r_idx];
                r.id == target_dorm_id && r.op_ids.len() < r.capacity
            })
        } else {
            reverse_dorm_indices
                .iter()
                .copied()
                .find(|&r_idx| world.rooms[r_idx].op_ids.len() < world.rooms[r_idx].capacity)
        };

        if let Some(target_dorm_id) = explicit_dorm {
            if dorm_idx.is_none() {
                push_idle_skipped_event(
                    events,
                    time,
                    cycle,
                    shift,
                    &ops[o_id].name,
                    Some(target_dorm_id.to_string()),
                    "dorm_unavailable",
                    &moods_now,
                    &rooms_now,
                    budget,
                )?;
                continue;
            }
        }

        let mut mate_id: Option<usize> = None;
        if dorm_idx.is_none() {
            let vars = compute_variables(catalog, world, ops, cancel, budget)?;
            let mut before_net: HashMap<usize, ExactRational> = HashMap::new();
            for r in &world.rooms {
                cancel.check()?;
                for &pid in &r.op_ids {
                    before_net.insert(
                        pid,
                        compute_ledger_exact(catalog, world, ops, pid, &vars, cancel, budget)?
                            .net_acc,
                    );
                }
            }
            let mut pendant_memo: HashMap<usize, bool> = HashMap::new();
            let mut is_pendant = |p_id: usize| -> Result<bool> {
                cancel.check()?;
                if let Some(&cached) = pendant_memo.get(&p_id) {
                    return Ok(cached);
                }
                let probe = SimWorld {
                    rooms: world
                        .rooms
                        .iter()
                        .map(|r| {
                            let mut cloned = SimRoom {
                                id: r.id.clone(),
                                room_type: r.room_type.clone(),
                                level: r.level,
                                capacity: r.capacity,
                                recipe: r.recipe.clone(),
                                op_ids: Vec::new(),
                                slot_op_ids: r
                                    .slot_op_ids
                                    .iter()
                                    .map(|opt| opt.filter(|&q| q != p_id))
                                    .collect(),
                                autofill_open_slots: r.autofill_open_slots.clone(),
                                autofill_projected_count: 0,
                            };
                            cloned.sync_op_ids_and_projection();
                            cloned
                        })
                        .collect(),
                    initial: world.initial.clone(),
                };
                let probe_vars = compute_variables(catalog, &probe, ops, cancel, budget)?;
                let mut bad = false;
                for r in &probe.rooms {
                    for &qid in &r.op_ids {
                        cancel.check()?;
                        let after = compute_ledger_exact(
                            catalog,
                            &probe,
                            ops,
                            qid,
                            &probe_vars,
                            cancel,
                            budget,
                        )?
                        .net_acc;
                        let prev = before_net.get(&qid).unwrap_or(&ZERO_RATIONAL);
                        if after.cmp_checked(prev, cancel, budget)? == Ordering::Greater {
                            bad = true;
                            break;
                        }
                    }
                    if bad {
                        break;
                    }
                }
                pendant_memo.insert(p_id, bad);
                Ok(bad)
            };

            let mut work_factions: HashSet<String> = HashSet::new();
            for r in &world.rooms {
                if is_working_room(&r.room_type) {
                    for &pid in &r.op_ids {
                        for f in catalog.factions_of(&ops[pid].name) {
                            work_factions.insert(f.clone());
                        }
                    }
                }
            }
            let protected_faction = |p_id: usize| -> bool {
                catalog
                    .factions_of(&ops[p_id].name)
                    .iter()
                    .any(|f| work_factions.contains(f))
            };
            let mut pickable = |p_id: usize| -> Result<bool> {
                cancel.check()?;
                Ok(!removed.contains(&p_id)
                    && !is_locked(p_id)
                    && ops[p_id].mood_acc.cmp_u64(24) != Ordering::Less
                    && !is_pendant(p_id)?)
            };

            for &r_idx in dorm_indices.iter().skip(1).take(3).rev() {
                cancel.check()?;
                for &pid in world.rooms[r_idx].op_ids.iter().skip(1).take(4) {
                    if pickable(pid)? {
                        mate_id = Some(pid);
                        dorm_idx = Some(r_idx);
                        break;
                    }
                }
                if mate_id.is_some() {
                    break;
                }
            }

            if mate_id.is_none() {
                for &r_idx in &reverse_dorm_indices {
                    cancel.check()?;
                    let r = &world.rooms[r_idx];
                    let scan_order: Vec<usize> = r
                        .op_ids
                        .iter()
                        .skip(1)
                        .take(4)
                        .chain(r.op_ids.iter().take(1))
                        .copied()
                        .collect();
                    for pid in scan_order {
                        if (ops[pid].name == FIAMMETTA_OPERATOR || !protected_faction(pid))
                            && pickable(pid)?
                        {
                            mate_id = Some(pid);
                            dorm_idx = Some(r_idx);
                            break;
                        }
                    }
                    if mate_id.is_some() {
                        break;
                    }
                }
            }

            let rule_target = rule
                .and_then(|r| r.target.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if mate_id.is_none() {
                if let Some(target_name) = rule_target {
                    for &r_idx in &reverse_dorm_indices {
                        cancel.check()?;
                        if let Some(&cand) = world.rooms[r_idx].op_ids.iter().find(|&&pid| {
                            ops[pid].name == target_name
                                && !removed.contains(&pid)
                                && !is_locked(pid)
                        }) {
                            mate_id = Some(cand);
                            dorm_idx = Some(r_idx);
                            break;
                        }
                    }
                }
            }

            let (Some(mid), Some(_)) = (mate_id, dorm_idx) else {
                push_idle_skipped_event(
                    events,
                    time,
                    cycle,
                    shift,
                    &ops[o_id].name,
                    rule_target.map(str::to_string),
                    "no_candidate",
                    &moods_now,
                    &rooms_now,
                    budget,
                )?;
                continue;
            };
            if ops[mid].mood_acc.cmp(&ops[o_id].mood_acc) != Ordering::Greater {
                push_idle_skipped_event(
                    events,
                    time,
                    cycle,
                    shift,
                    &ops[o_id].name,
                    Some(ops[mid].name.clone()),
                    "target_not_higher",
                    &moods_now,
                    &rooms_now,
                    budget,
                )?;
                continue;
            }
        }

        let target_dorm_idx = dorm_idx.expect("dorm_idx verified above");
        if let Some(prev_idx) = locate_room_index(world, o_id) {
            for slot in &mut world.rooms[prev_idx].slot_op_ids {
                if *slot == Some(o_id) {
                    *slot = None;
                }
            }
            sync_room_op_ids(&mut world.rooms[prev_idx]);
        }
        let evicted_name = if let Some(mid) = mate_id {
            if let Some(slot_opt) = world.rooms[target_dorm_idx]
                .slot_op_ids
                .iter_mut()
                .find(|s| **s == Some(mid))
            {
                *slot_opt = Some(o_id);
            }
            sync_room_op_ids(&mut world.rooms[target_dorm_idx]);
            removed.insert(mid);
            Some(ops[mid].name.clone())
        } else {
            if let Some(empty_slot) = world.rooms[target_dorm_idx]
                .slot_op_ids
                .iter_mut()
                .find(|s| s.is_none())
            {
                *empty_slot = Some(o_id);
            } else {
                world.rooms[target_dorm_idx].slot_op_ids.push(Some(o_id));
            }
            sync_room_op_ids(&mut world.rooms[target_dorm_idx]);
            None
        };

        let sync_vars = compute_variables(catalog, world, ops, cancel, budget)?;
        dorm_tracker.sync_world(
            catalog,
            world,
            ops,
            &sync_vars,
            EvalBoundaryMode::ExactPoint,
            cancel,
            budget,
        )?;

        let target_room_id = &world.rooms[target_dorm_idx].id;
        let (ev_items, ev_bytes) = event_header_cost(
            &ops[o_id].name,
            evicted_name.as_deref(),
            Some(target_room_id.as_str()),
            None,
        );
        budget.consume_output_with_bytes(ev_items, ev_bytes)?;
        let moods_before = clone_moods_checked(&moods_now, budget)?;
        let rooms_after = snapshot_rooms_checked(world, ops, budget)?;
        let seq = events.len();
        events.push(MoodTimelineEvent {
            seq,
            time,
            cycle,
            shift,
            kind: MoodEventKind::Idle,
            operator: ops[o_id].name.clone(),
            target: evicted_name,
            room: Some(target_room_id.clone()),
            reason: None,
            moods_before,
            moods_after: moods_now,
            rooms_before: rooms_now,
            rooms_after,
        });
    }
    Ok(())
}

fn exact_ledgers_equal(
    a: &BTreeMap<String, ExactRateLedger>,
    b: &BTreeMap<String, ExactRateLedger>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, la)| {
        b.get(k).is_some_and(|lb| {
            la.net_acc == lb.net_acc
                && la.effective_slope_acc == lb.effective_slope_acc
                && la.boundary_hold == lb.boundary_hold
                && la.consume_acc == lb.consume_acc
                && la.recover_acc == lb.recover_acc
                && la.consume == lb.consume
                && la.recover == lb.recover
                && la.net == lb.net
                && la.items == lb.items
        })
    })
}

fn advance_ops_with_snaps(
    ops: &mut [SimOp],
    interval_ledgers: &BTreeMap<String, ExactRateLedger>,
    dt: &ExactRational,
    snaps: &HashMap<usize, u64>,
    precomputed_ends: Option<&[Option<ExactRational>]>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<Vec<(usize, MoodEventKind)>> {
    let mut boundary_hits: Vec<(usize, MoodEventKind)> = Vec::new();
    for op in ops {
        let prev_cmp_0 = op.mood_acc.signum().cmp(&0);
        let prev_cmp_24 = op.mood_acc.cmp_u64(24);
        if let Some(&h) = snaps.get(&op.id) {
            op.set_mood_exact(ExactRational::from_u64(h));
            if h == 0 && prev_cmp_0 == Ordering::Greater {
                boundary_hits.push((op.id, MoodEventKind::MoodZero));
            } else if h == 24 && prev_cmp_24 == Ordering::Less {
                boundary_hits.push((op.id, MoodEventKind::MoodFull));
            }
        } else {
            let mut next_opt = precomputed_ends
                .and_then(|ends| ends.get(op.id))
                .and_then(|opt| opt.clone());
            if next_opt.is_none() {
                let rate_exact = interval_ledgers
                    .get(&op.name)
                    .map(|l| &l.effective_slope_acc)
                    .unwrap_or(&ZERO_RATIONAL);
                if !rate_exact.is_zero() {
                    let delta = rate_exact.mul_checked(dt, cancel, budget)?;
                    next_opt = Some(op.mood_acc.sub_checked(&delta, cancel, budget)?);
                }
            }
            if let Some(mut next_acc) = next_opt {
                if next_acc.signum() < 0 {
                    next_acc = ExactRational::ZERO;
                } else if next_acc.cmp_u64(24) == Ordering::Greater {
                    next_acc = ExactRational::from_u64(24);
                }
                let next_f64 = next_acc.to_f64_checked(cancel, budget)?;
                op.mood = next_f64;
                op.mood_acc = next_acc;
            }
        }
    }
    Ok(boundary_hits)
}

pub(crate) fn simulate_mood_trajectory_impl(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    normalized_dorm_locks: &NormalizedDormLocks,
    cancel: &CancelToken,
) -> Result<MoodSimulateResponse> {
    let started = Instant::now();
    cancel.check()?;
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(Error::msg(format!(
            "unsupported contract_version {}; expected {HTTP_CONTRACT_VERSION}",
            request.contract_version
        )));
    }
    let resolved_input_version = request
        .input_version
        .as_deref()
        .unwrap_or(SCHEDULE_MODEL_ID);
    let mut budget = SimBudget::default();
    budget.consume_output_with_bytes(
        1,
        (std::mem::size_of::<MoodSimulateResponse>() as u64)
            .saturating_add(resolved_input_version.len() as u64),
    )?;

    if !(1..=7).contains(&request.cycles) {
        return Err(Error::msg("Invalid cycle count"));
    }
    if request.shifts.is_empty() {
        return Err(Error::msg("Invalid shift duration"));
    }
    let total_shifts = usize::from(request.cycles) * request.shifts.len();
    if total_shifts > MAX_TOTAL_SIMULATION_STEPS {
        return Err(Error::msg("Simulation event limit exceeded"));
    }
    let mut cycle_hours_acc = ExactRational::ZERO;
    let mut shift_durations_exact = Vec::with_capacity(request.shifts.len());
    for (idx, shift) in request.shifts.iter().enumerate() {
        if (idx & 63) == 0 {
            cancel.check()?;
        }
        if !shift.duration_hours.is_finite()
            || shift.duration_hours <= 0.0
            || shift.duration_hours > crate::manual_eval::MAX_SHIFT_DURATION_HOURS
        {
            return Err(Error::msg("Invalid shift duration"));
        }
        let dur_exact = ExactRational::from_decimal_f64(shift.duration_hours)?;
        cycle_hours_acc = cycle_hours_acc.add_checked(&dur_exact, cancel, &mut budget)?;
        shift_durations_exact.push(dur_exact);
    }
    let min_gap_rational = ExactRational::new_u64(1, 1_000_000);
    let mut cycle_valid = false;
    for &allowed in &ALLOWED_CYCLE_HOURS_U64 {
        let target = ExactRational::from_u64(allowed);
        let diff = if cycle_hours_acc.cmp_checked(&target, cancel, &mut budget)? != Ordering::Less {
            cycle_hours_acc.sub_checked(&target, cancel, &mut budget)?
        } else {
            target.sub_checked(&cycle_hours_acc, cancel, &mut budget)?
        };
        if diff.cmp_checked(&min_gap_rational, cancel, &mut budget)? != Ordering::Greater {
            cycle_valid = true;
            break;
        }
    }
    if !cycle_hours_acc
        .to_f64_checked(cancel, &mut budget)?
        .is_finite()
        || !cycle_valid
    {
        return Err(Error::msg("Shift durations must total 24, 36, or 48 hours"));
    }

    validate_sim_blueprint(&request.layout)?;
    crate::manual_eval::validate_training_assist_presence(
        &request.shifts,
        request
            .layout
            .rooms
            .iter()
            .any(|r| r.kind == ContractFacilityKind::TrainingRoom),
    )?;

    let (catalog, fallback_warning) = ResolvedCatalog::from_core(core)?;
    let owned_map = build_owned_roster_map(&request.operbox, cancel)?;
    let (mut ops, name_to_id, mut warnings) = prepare_operators(
        &catalog,
        &request.layout,
        &request.shifts,
        &owned_map,
        &request.operbox,
        cancel,
        &mut budget,
    )?;
    if let Some(warn) = fallback_warning {
        budget.consume_output_with_bytes(
            1,
            (std::mem::size_of::<String>() as u64).saturating_add(warn.len() as u64),
        )?;
        warnings.push(warn);
    }
    let names_bytes: u64 = ops
        .iter()
        .map(|o| (std::mem::size_of::<String>() as u64).saturating_add(o.name.len() as u64))
        .sum();
    budget.consume_output_with_bytes(ops.len() as u64, names_bytes)?;
    let names: Vec<String> = ops.iter().map(|o| o.name.clone()).collect();
    let mut timeline_boundaries_acc = Vec::with_capacity(total_shifts + 1);
    let mut cursor_acc = ExactRational::ZERO;
    timeline_boundaries_acc.push(cursor_acc.clone());
    let mut boundary_idx = 0usize;
    for _cycle in 0..request.cycles {
        for dur_exact in &shift_durations_exact {
            if (boundary_idx & 63) == 0 {
                cancel.check()?;
            }
            boundary_idx += 1;
            let next_acc = cursor_acc.add_checked(dur_exact, cancel, &mut budget)?;
            let next_t = next_acc.to_f64_checked(cancel, &mut budget)?;
            if !next_t.is_finite()
                || next_acc.cmp_checked(&cursor_acc, cancel, &mut budget)? != Ordering::Greater
            {
                return Err(Error::msg("Invalid shift duration"));
            }
            cursor_acc = next_acc;
            timeline_boundaries_acc.push(cursor_acc.clone());
        }
    }
    let total_hours = cursor_acc.to_f64_checked(cancel, &mut budget)?;

    cancel.check()?;
    let effective_lock_set = normalized_dorm_locks.effective_lock_set();
    let effective_dorm_locks = normalized_dorm_locks.effective_formatted_locks().to_vec();
    let locks_bytes: u64 = effective_dorm_locks
        .iter()
        .map(|s| (std::mem::size_of::<String>() as u64).saturating_add(s.len() as u64))
        .sum();
    budget.consume_output_with_bytes(effective_dorm_locks.len() as u64, locks_bytes)?;

    let mut points: Vec<MoodTimelinePoint> = Vec::new();
    let mut events: Vec<MoodTimelineEvent> = Vec::new();
    let mut segments: Vec<MoodTimelineSegment> = Vec::new();
    let mut idle_candidates: Vec<MoodIdleCandidate> = Vec::new();
    let mut cycle_ends: Vec<BTreeMap<String, f64>> = Vec::with_capacity(request.cycles as usize);

    let mut prev_rooms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut last_world: Option<SimWorld> = None;
    let mut dorm_tracker = DormSingleTracker::default();

    let max_step_rational = ExactRational::new_u64(1, 4);
    let threshold_rationals = THRESHOLDS_U64.map(ExactRational::from_u64);

    budget.consume_output_with_bytes(1, std::mem::size_of::<MoodTimelinePoint>() as u64)?;
    let t0_moods = snapshot_moods_checked(&ops, &mut budget)?;
    points.push(MoodTimelinePoint {
        time: 0.0,
        moods: t0_moods,
        rates: BTreeMap::new(),
    });

    let mut total_iterations = 0usize;
    let mut global_shift_idx = 0usize;
    for cycle in 0..request.cycles {
        for (shift_idx, shift_input) in request.shifts.iter().enumerate() {
            cancel.check()?;
            total_iterations += 1;
            if total_iterations > MAX_TOTAL_SIMULATION_STEPS {
                return Err(Error::msg("Simulation event limit exceeded"));
            }
            let mut world = world_for_shift(
                &request.layout,
                shift_input,
                normalized_dorm_locks,
                cycle,
                shift_idx,
                &name_to_id,
                cancel,
            )?;
            let shift_start_acc = &timeline_boundaries_acc[global_shift_idx];
            let shift_end_acc = &timeline_boundaries_acc[global_shift_idx + 1];
            let mut t = shift_start_acc.to_f64_checked(cancel, &mut budget)?;
            let mut clock = ShiftClock::new(
                shift_start_acc,
                shift_end_acc,
                shift_durations_exact[shift_idx].clone(),
            );
            global_shift_idx += 1;
            let shift_vars = compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
            dorm_tracker.sync_world(
                &catalog,
                &world,
                &ops,
                &shift_vars,
                EvalBoundaryMode::ExactPoint,
                cancel,
                &mut budget,
            )?;

            let initial_rooms = snapshot_rooms_checked(&world, &ops, &mut budget)?;
            let moods_snap = snapshot_moods_checked(&ops, &mut budget)?;
            if cycle > 0 || shift_idx > 0 {
                budget.consume_output_with_bytes(
                    1,
                    std::mem::size_of::<MoodTimelinePoint>() as u64,
                )?;
                let point_moods = clone_moods_checked(&moods_snap, &mut budget)?;
                points.push(MoodTimelinePoint {
                    time: t,
                    moods: point_moods,
                    rates: BTreeMap::new(),
                });
            }
            budget.consume_output_with_bytes(1, std::mem::size_of::<MoodTimelineEvent>() as u64)?;
            let moods_before = clone_moods_checked(&moods_snap, &mut budget)?;
            let rooms_before = std::mem::take(&mut prev_rooms);
            let rooms_after = clone_rooms_checked(&initial_rooms, &mut budget)?;
            let seq = events.len();
            events.push(MoodTimelineEvent {
                seq,
                time: t,
                cycle,
                shift: shift_idx,
                kind: MoodEventKind::ShiftChange,
                operator: String::new(),
                target: None,
                room: None,
                reason: None,
                moods_before,
                moods_after: moods_snap,
                rooms_before,
                rooms_after,
            });

            let has_fiammetta_target = shift_input
                .fiammetta_target
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let rule = request
                .fiammetta_rules
                .get(&(shift_idx as u32))
                .cloned()
                .unwrap_or(MoodFiammettaRuleInput {
                    enabled: has_fiammetta_target,
                    mode: MoodFiammettaMode::Specified,
                    wait: false,
                });

            let mut swapped = HashSet::new();
            let mut pending = false;

            if request.fiammetta_enabled && rule.enabled {
                let pre_swap_rates = evaluate_all_ledgers(
                    &catalog,
                    &world,
                    &ops,
                    Some(&dorm_tracker),
                    cancel,
                    &mut budget,
                )?;
                let has_empty_last = points
                    .last()
                    .is_some_and(|p| p.time == t && p.rates.is_empty());
                let pre_swap_moods = if has_empty_last {
                    BTreeMap::new()
                } else {
                    snapshot_moods_checked(&ops, &mut budget)?
                };
                let success = run_swap(
                    &world,
                    &mut ops,
                    &rule,
                    shift_input.fiammetta_target.as_deref(),
                    &mut swapped,
                    t,
                    cycle,
                    shift_idx,
                    &initial_rooms,
                    &mut events,
                    &mut budget,
                )?;
                if success {
                    let pre_swap_contract =
                        ledgers_to_contract_checked(&pre_swap_rates, &mut budget)?;
                    if has_empty_last {
                        if let Some(last) = points.last_mut() {
                            last.rates = pre_swap_contract;
                        }
                    } else {
                        budget.consume_output_with_bytes(
                            1,
                            std::mem::size_of::<MoodTimelinePoint>() as u64,
                        )?;
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: pre_swap_moods,
                            rates: pre_swap_contract,
                        });
                    }
                    let post_swap_vars =
                        compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
                    dorm_tracker.sync_world(
                        &catalog,
                        &world,
                        &ops,
                        &post_swap_vars,
                        EvalBoundaryMode::ExactPoint,
                        cancel,
                        &mut budget,
                    )?;
                    budget.consume_output_with_bytes(
                        1,
                        std::mem::size_of::<MoodTimelinePoint>() as u64,
                    )?;
                    let post_swap_moods = snapshot_moods_checked(&ops, &mut budget)?;
                    points.push(MoodTimelinePoint {
                        time: t,
                        moods: post_swap_moods,
                        rates: BTreeMap::new(),
                    });
                }
                let holders_waiting = entry_holders(&world, &ops)
                    .into_iter()
                    .any(|(oid, _)| ops[oid].mood_acc.cmp_u64(24) == Ordering::Less);
                pending = !success && rule.wait && holders_waiting;
            }

            if request.idle_enabled {
                apply_idle(
                    &catalog,
                    &mut world,
                    &ops,
                    request,
                    effective_lock_set,
                    &mut dorm_tracker,
                    cycle,
                    shift_idx,
                    t,
                    &mut events,
                    &mut idle_candidates,
                    cancel,
                    &mut budget,
                )?;
            }

            let rooms_map = snapshot_rooms_checked(&world, &ops, &mut budget)?;
            prev_rooms = clone_rooms_checked(&rooms_map, &mut budget)?;

            let mut cached_interval_ledgers: Option<BTreeMap<String, ExactRateLedger>> = None;
            let mut last_seg_exact_rates: Option<BTreeMap<String, ExactRateLedger>> = None;
            let mut can_merge_next_segment = false;

            while clock.has_remaining() {
                total_iterations += 1;
                if total_iterations > MAX_TOTAL_SIMULATION_STEPS {
                    return Err(Error::msg("Simulation event limit exceeded"));
                }
                if (total_iterations & 63) == 0 {
                    cancel.check()?;
                }

                let (point_ledgers, (interval_ledgers, interval_tracker)) =
                    match cached_interval_ledgers.take() {
                        Some(l) => (l.clone(), (l, dorm_tracker.clone())),
                        None => {
                            let sync_vars =
                                compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
                            dorm_tracker.sync_world(
                                &catalog,
                                &world,
                                &ops,
                                &sync_vars,
                                EvalBoundaryMode::ExactPoint,
                                cancel,
                                &mut budget,
                            )?;
                            let pt = evaluate_all_ledgers(
                                &catalog,
                                &world,
                                &ops,
                                Some(&dorm_tracker),
                                cancel,
                                &mut budget,
                            )?;
                            let iv = evaluate_open_interval_ledgers(
                                &catalog,
                                &world,
                                &ops,
                                &pt,
                                &dorm_tracker,
                                cancel,
                                &mut budget,
                            )?;
                            (pt, iv)
                        }
                    };

                // Attach exact point-evaluated rates at `t` to current boundary point.
                if let Some(last) = points.last_mut() {
                    if last.time == t && last.rates.is_empty() {
                        last.rates = ledgers_to_contract_checked(&point_ledgers, &mut budget)?;
                    }
                }

                // Execute pending Fiammetta swap immediately if a holder is already at 24.0 at `t`
                // before integrating the next open interval.
                let holder_ready_now = pending
                    && entry_holders(&world, &ops)
                        .into_iter()
                        .any(|(oid, _)| ops[oid].mood_acc.cmp_u64(24) != Ordering::Less);
                if holder_ready_now {
                    pending = false;
                    can_merge_next_segment = false;
                    if run_swap(
                        &world,
                        &mut ops,
                        &rule,
                        shift_input.fiammetta_target.as_deref(),
                        &mut swapped,
                        t,
                        cycle,
                        shift_idx,
                        &rooms_map,
                        &mut events,
                        &mut budget,
                    )? {
                        let post_swap_vars =
                            compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &post_swap_vars,
                            EvalBoundaryMode::ExactPoint,
                            cancel,
                            &mut budget,
                        )?;
                        budget.consume_output_with_bytes(
                            1,
                            std::mem::size_of::<MoodTimelinePoint>() as u64,
                        )?;
                        let post_swap_moods = snapshot_moods_checked(&ops, &mut budget)?;
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: post_swap_moods,
                            rates: BTreeMap::new(),
                        });
                        cached_interval_ledgers = None;
                        continue;
                    }
                }

                dorm_tracker = interval_tracker;

                let max_dt = clock.cap_step(&max_step_rational);

                // Exact rational event selection with pre-filtered reachability:
                // compute `mood_end = mood_acc - rate * max_dt` once per active operator,
                // skip unreachable thresholds/crossings before constructing quotients.
                let mut op_ends: Vec<Option<ExactRational>> = vec![None; ops.len()];
                let mut threshold_candidates: Vec<(usize, u64, ExactRational)> = Vec::new();
                let mut min_threshold_dt: Option<ExactRational> = None;
                for op in &ops {
                    let rate_exact = interval_ledgers
                        .get(&op.name)
                        .map(|l| &l.effective_slope_acc)
                        .unwrap_or(&ZERO_RATIONAL);
                    let rate_sig = rate_exact.signum();
                    if rate_sig == 0 {
                        continue;
                    }
                    let max_delta = rate_exact.mul_checked(&max_dt, cancel, &mut budget)?;
                    let mood_end = op.mood_acc.sub_checked(&max_delta, cancel, &mut budget)?;
                    if rate_sig > 0 {
                        for (&h_u64, h_rat) in
                            THRESHOLDS_U64.iter().zip(threshold_rationals.iter()).rev()
                        {
                            if op.mood_acc.cmp_checked(h_rat, cancel, &mut budget)?
                                != Ordering::Greater
                            {
                                continue;
                            }
                            if mood_end.cmp_checked(h_rat, cancel, &mut budget)?
                                == Ordering::Greater
                            {
                                break;
                            }
                            let gap = op.mood_acc.sub_checked(h_rat, cancel, &mut budget)?;
                            let dt = gap.div_checked(rate_exact, cancel, &mut budget)?;
                            let is_better = match min_threshold_dt.as_ref() {
                                None => true,
                                Some(best) => {
                                    dt.cmp_checked(best, cancel, &mut budget)? == Ordering::Less
                                }
                            };
                            if is_better {
                                min_threshold_dt = Some(dt.clone());
                            }
                            threshold_candidates.push((op.id, h_u64, dt));
                            break;
                        }
                    } else {
                        for (&h_u64, h_rat) in THRESHOLDS_U64.iter().zip(threshold_rationals.iter())
                        {
                            if op.mood_acc.cmp_checked(h_rat, cancel, &mut budget)?
                                != Ordering::Less
                            {
                                continue;
                            }
                            if mood_end.cmp_checked(h_rat, cancel, &mut budget)? == Ordering::Less {
                                break;
                            }
                            let gap = op.mood_acc.sub_checked(h_rat, cancel, &mut budget)?;
                            let dt = gap.div_checked(rate_exact, cancel, &mut budget)?;
                            let is_better = match min_threshold_dt.as_ref() {
                                None => true,
                                Some(best) => {
                                    dt.cmp_checked(best, cancel, &mut budget)? == Ordering::Less
                                }
                            };
                            if is_better {
                                min_threshold_dt = Some(dt.clone());
                            }
                            threshold_candidates.push((op.id, h_u64, dt));
                            break;
                        }
                    }
                    op_ends[op.id] = Some(mood_end);
                }

                // Same-room crossing check: only divide pairs whose `mood_acc` order flips or equalizes by `max_dt`.
                let mut min_room_cross_dt: Option<ExactRational> = None;
                for r in &world.rooms {
                    for i in 0..r.op_ids.len() {
                        for j in (i + 1)..r.op_ids.len() {
                            let a = &ops[r.op_ids[i]];
                            let b = &ops[r.op_ids[j]];
                            if op_ends[a.id].is_none() && op_ends[b.id].is_none() {
                                continue;
                            }
                            let cmp0 = a.mood_acc.cmp_checked(&b.mood_acc, cancel, &mut budget)?;
                            if cmp0 == Ordering::Equal {
                                continue;
                            }
                            let a_end = op_ends[a.id].as_ref().unwrap_or(&a.mood_acc);
                            let b_end = op_ends[b.id].as_ref().unwrap_or(&b.mood_acc);
                            let cmp1 = a_end.cmp_checked(b_end, cancel, &mut budget)?;
                            if cmp1 == cmp0 {
                                continue;
                            }
                            let ra = interval_ledgers
                                .get(&a.name)
                                .map(|l| &l.effective_slope_acc)
                                .unwrap_or(&ZERO_RATIONAL);
                            let rb = interval_ledgers
                                .get(&b.name)
                                .map(|l| &l.effective_slope_acc)
                                .unwrap_or(&ZERO_RATIONAL);
                            let dv = ra.sub_checked(rb, cancel, &mut budget)?;
                            if dv.is_zero() {
                                continue;
                            }
                            let diff_mood =
                                a.mood_acc.sub_checked(&b.mood_acc, cancel, &mut budget)?;
                            let dt = diff_mood.div_checked(&dv, cancel, &mut budget)?;
                            let is_better = match min_room_cross_dt.as_ref() {
                                None => true,
                                Some(best) => {
                                    dt.cmp_checked(best, cancel, &mut budget)? == Ordering::Less
                                }
                            };
                            if is_better {
                                min_room_cross_dt = Some(dt);
                            }
                        }
                    }
                }

                let best_dt: Option<ExactRational> = match (&min_threshold_dt, &min_room_cross_dt) {
                    (Some(tdt), Some(rdt)) => {
                        if tdt.cmp_checked(rdt, cancel, &mut budget)? != Ordering::Greater {
                            Some(tdt.clone())
                        } else {
                            Some(rdt.clone())
                        }
                    }
                    (Some(tdt), None) => Some(tdt.clone()),
                    (None, Some(rdt)) => Some(rdt.clone()),
                    (None, None) => None,
                };

                let mut snaps: HashMap<usize, u64> = HashMap::new();
                let (dt_advance, same_room_crossing, event_fired) = match best_dt {
                    Some(dt) => {
                        if let Some(tdt) = min_threshold_dt.as_ref() {
                            if tdt.cmp_checked(&dt, cancel, &mut budget)? == Ordering::Equal {
                                for (oid, h_u64, cand_dt) in &threshold_candidates {
                                    if cand_dt.cmp_checked(&dt, cancel, &mut budget)?
                                        == Ordering::Equal
                                    {
                                        snaps.insert(*oid, *h_u64);
                                    }
                                }
                            }
                        }
                        let same_room_crossing = match min_room_cross_dt.as_ref() {
                            Some(rdt) => {
                                rdt.cmp_checked(&dt, cancel, &mut budget)? == Ordering::Equal
                            }
                            None => false,
                        };
                        (dt, same_room_crossing, true)
                    }
                    None => (max_dt, false, false),
                };

                let t_prev = t;
                let next_t = clock
                    .advance_checked(&dt_advance, cancel, &mut budget)?
                    .to_f64_checked(cancel, &mut budget)?;
                let boundary_hits = advance_ops_with_snaps(
                    &mut ops,
                    &interval_ledgers,
                    &dt_advance,
                    &snaps,
                    (!event_fired).then_some(op_ends.as_slice()),
                    cancel,
                    &mut budget,
                )?;

                t = next_t;

                let had_boundary_hits = !boundary_hits.is_empty();
                let moods_at_t = snapshot_moods_checked(&ops, &mut budget)?;
                for (oid, kind) in boundary_hits {
                    let room_id =
                        locate_room_index(&world, oid).map(|idx| world.rooms[idx].id.clone());
                    let (ev_items, ev_bytes) =
                        event_header_cost(&ops[oid].name, None, room_id.as_deref(), None);
                    budget.consume_output_with_bytes(ev_items, ev_bytes)?;
                    let moods_before = clone_moods_checked(&moods_at_t, &mut budget)?;
                    let moods_after = clone_moods_checked(&moods_at_t, &mut budget)?;
                    let rooms_before = clone_rooms_checked(&rooms_map, &mut budget)?;
                    let rooms_after = clone_rooms_checked(&rooms_map, &mut budget)?;
                    let seq = events.len();
                    events.push(MoodTimelineEvent {
                        seq,
                        time: t,
                        cycle,
                        shift: shift_idx,
                        kind,
                        operator: ops[oid].name.clone(),
                        target: None,
                        room: room_id,
                        reason: None,
                        moods_before,
                        moods_after,
                        rooms_before,
                        rooms_after,
                    });
                }

                let holder_ready = pending
                    && entry_holders(&world, &ops)
                        .into_iter()
                        .any(|(oid, _)| ops[oid].mood_acc.cmp_u64(24) != Ordering::Less);
                if t > t_prev {
                    let merged = if can_merge_next_segment
                        && last_seg_exact_rates
                            .as_ref()
                            .is_some_and(|prev| exact_ledgers_equal(prev, &interval_ledgers))
                    {
                        if let Some(last_seg) = segments.last_mut() {
                            if last_seg.cycle == cycle
                                && last_seg.shift == shift_idx
                                && last_seg.end == t_prev
                                && last_seg.rooms == rooms_map
                            {
                                last_seg.end = t;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged {
                        budget.consume_output_with_bytes(
                            1,
                            std::mem::size_of::<MoodTimelineSegment>() as u64,
                        )?;
                        let seg_rooms = clone_rooms_checked(&rooms_map, &mut budget)?;
                        let seg_rates =
                            ledgers_to_contract_checked(&interval_ledgers, &mut budget)?;
                        segments.push(MoodTimelineSegment {
                            start: t_prev,
                            end: t,
                            cycle,
                            shift: shift_idx,
                            rooms: seg_rooms,
                            rates: seg_rates,
                        });
                        last_seg_exact_rates = Some(interval_ledgers.clone());
                    }
                    can_merge_next_segment = snaps.is_empty()
                        && !same_room_crossing
                        && !had_boundary_hits
                        && !holder_ready;
                } else {
                    can_merge_next_segment = false;
                }

                let point_rates =
                    if !snaps.is_empty() || same_room_crossing || had_boundary_hits || holder_ready
                    {
                        let boundary_vars =
                            compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &boundary_vars,
                            EvalBoundaryMode::ExactPoint,
                            cancel,
                            &mut budget,
                        )?;
                        evaluate_all_ledgers(
                            &catalog,
                            &world,
                            &ops,
                            Some(&dorm_tracker),
                            cancel,
                            &mut budget,
                        )?
                    } else {
                        interval_ledgers.clone()
                    };
                budget.consume_output_with_bytes(
                    1,
                    std::mem::size_of::<MoodTimelinePoint>() as u64,
                )?;
                let point_contract = ledgers_to_contract_checked(&point_rates, &mut budget)?;
                points.push(MoodTimelinePoint {
                    time: t,
                    moods: moods_at_t,
                    rates: point_contract,
                });

                if holder_ready {
                    pending = false;
                    if run_swap(
                        &world,
                        &mut ops,
                        &rule,
                        shift_input.fiammetta_target.as_deref(),
                        &mut swapped,
                        t,
                        cycle,
                        shift_idx,
                        &rooms_map,
                        &mut events,
                        &mut budget,
                    )? {
                        let post_swap_vars =
                            compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &post_swap_vars,
                            EvalBoundaryMode::ExactPoint,
                            cancel,
                            &mut budget,
                        )?;
                        budget.consume_output_with_bytes(
                            1,
                            std::mem::size_of::<MoodTimelinePoint>() as u64,
                        )?;
                        let post_swap_moods = snapshot_moods_checked(&ops, &mut budget)?;
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: post_swap_moods,
                            rates: BTreeMap::new(),
                        });
                    }
                    cached_interval_ledgers = None;
                } else if event_fired || had_boundary_hits {
                    cached_interval_ledgers = None;
                } else {
                    cached_interval_ledgers = Some(interval_ledgers);
                }
            }

            if points.last().is_some_and(|p| p.rates.is_empty()) {
                let end_vars = compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
                dorm_tracker.sync_world(
                    &catalog,
                    &world,
                    &ops,
                    &end_vars,
                    EvalBoundaryMode::ExactPoint,
                    cancel,
                    &mut budget,
                )?;
                let end_ledgers = evaluate_all_ledgers(
                    &catalog,
                    &world,
                    &ops,
                    Some(&dorm_tracker),
                    cancel,
                    &mut budget,
                )?;
                if let Some(last) = points.last_mut() {
                    last.rates = ledgers_to_contract_checked(&end_ledgers, &mut budget)?;
                }
            }
            last_world = Some(world);
        }
        budget.consume_output_with_bytes(1, std::mem::size_of::<BTreeMap<String, f64>>() as u64)?;
        cycle_ends.push(snapshot_all_moods_checked(&ops, &mut budget)?);
    }

    cancel.check()?;

    if let Some(world) = last_world.as_ref() {
        let final_vars = compute_variables(&catalog, world, &ops, cancel, &mut budget)?;
        dorm_tracker.sync_world(
            &catalog,
            world,
            &ops,
            &final_vars,
            EvalBoundaryMode::ExactPoint,
            cancel,
            &mut budget,
        )?;
        let final_ledgers = evaluate_all_ledgers(
            &catalog,
            world,
            &ops,
            Some(&dorm_tracker),
            cancel,
            &mut budget,
        )?;
        if let Some(last) = points.last_mut() {
            last.rates = ledgers_to_contract_checked(&final_ledgers, &mut budget)?;
        }
    }

    let bp_cap = segments
        .len()
        .saturating_mul(2)
        .saturating_add(events.len())
        .saturating_add(2);
    budget.ensure_output_fits(
        bp_cap as u64,
        (bp_cap as u64).saturating_mul(std::mem::size_of::<f64>() as u64),
    )?;
    let mut bp_times: Vec<f64> = Vec::with_capacity(bp_cap);
    bp_times.push(0.0);
    bp_times.push(total_hours);
    for seg in &segments {
        bp_times.push(seg.start);
        bp_times.push(seg.end);
    }
    for ev in &events {
        bp_times.push(ev.time);
    }
    bp_times.sort_by(f64::total_cmp);
    let mut breakpoints: Vec<f64> = Vec::with_capacity(bp_times.len());
    for t in bp_times {
        if breakpoints.last().is_none_or(|&prev| t > prev) {
            breakpoints.push(t);
        }
    }
    budget.consume_output_with_bytes(
        breakpoints.len() as u64,
        (breakpoints.len() as u64).saturating_mul(std::mem::size_of::<f64>() as u64),
    )?;

    cancel.check()?;

    Ok(MoodSimulateResponse {
        input_version: resolved_input_version.to_string(),
        names,
        total_hours,
        breakpoints,
        points,
        events,
        segments,
        idle_candidates,
        cycle_ends,
        effective_dorm_locks,
        warnings,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
