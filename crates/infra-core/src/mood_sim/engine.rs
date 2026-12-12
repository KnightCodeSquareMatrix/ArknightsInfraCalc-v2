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
use crate::layout::BaseBlueprint;
use crate::resolved_shift::{
    resolve_shift_occupancy, NormalizedDormLocks, OperatorIdentitySets, ResolveShiftOptions,
    ResolvedShift,
};
use crate::runtime::SolverCoreData;

use super::catalog::{
    active_skills_of_kind, compute_ledger_with_mode_exact, compute_variables,
    compute_variables_with_mode, contract_room_product_to_recipe, mood_lt,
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

struct PreparedOperators {
    ops: Vec<SimOp>,
    name_to_id: HashMap<String, usize>,
    participating_ids: Vec<usize>,
    fiammetta_candidate_ids: Vec<usize>,
    warnings: Vec<String>,
}

fn prepare_operators(
    catalog: &ResolvedCatalog,
    resolved_shifts: &[ResolvedShift],
    identity_sets: &OperatorIdentitySets,
    owned_map: &HashMap<String, (u8, u32, u8)>,
    operbox: &[crate::contracts::ContractOperBoxEntry],
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<PreparedOperators> {
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    let mut ordered_names = Vec::new();

    // Preserve first-assignment order across resolved shifts and rooms.
    let mut scan_steps = 0usize;
    for rs in resolved_shifts {
        cancel.check()?;
        for room in &rs.work_rooms {
            if (scan_steps & 63) == 0 {
                cancel.check()?;
            }
            scan_steps += 1;
            for name in room.occupants() {
                if seen.insert(name.to_string()) {
                    ordered_names.push(name.to_string());
                }
            }
        }
        for dorm in &rs.dorm_rooms {
            if (scan_steps & 63) == 0 {
                cancel.check()?;
            }
            scan_steps += 1;
            for name in dorm.occupants() {
                if seen.insert(name.to_string()) {
                    ordered_names.push(name.to_string());
                }
            }
        }
    }
    // Include remaining participating operators (displaced, standby fiammetta_target,
    // training_assist, explicit external) in deterministic BTreeSet order (D4).
    for name in &identity_sets.participating {
        if seen.insert(name.clone()) {
            ordered_names.push(name.clone());
        }
    }
    let participating_count = ordered_names.len();

    // Append remaining owned operators for v1 `names`/`cycle_ends` compatibility only;
    // they are strictly excluded from `participating_ids` and `fiammetta_candidate_ids` (D4).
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

    let unowned_participants = identity_sets.unowned_participants();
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
                if idx < participating_count && unowned_participants.contains(&name) {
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

    let participating_ids: Vec<usize> = (0..participating_count).collect();
    let fiammetta_set = identity_sets.fiammetta_candidates();
    let fiammetta_candidate_ids: Vec<usize> = participating_ids
        .iter()
        .copied()
        .filter(|&id| fiammetta_set.contains(&ops[id].name))
        .collect();

    Ok(PreparedOperators {
        ops,
        name_to_id,
        participating_ids,
        fiammetta_candidate_ids,
        warnings,
    })
}

fn world_for_shift(
    layout: &ContractBaseBlueprint,
    shift: &ContractScheduleExportShiftInput,
    resolved_shift: &ResolvedShift,
    dorm_tracker: &DormSingleTracker,
    name_to_id: &HashMap<String, usize>,
    cancel: &CancelToken,
) -> Result<SimWorld> {
    let mut rooms = Vec::with_capacity(layout.rooms.len());
    for (r_idx, r) in layout.rooms.iter().enumerate() {
        if (r_idx & 63) == 0 {
            cancel.check()?;
        }
        let shift_room_input = find_shift_room(shift, &r.id);
        let shift_product = shift_room_input.and_then(|a| a.product.as_ref());
        let recipe = contract_room_product_to_recipe(r.kind, shift_product.or(r.product.as_ref()))?;

        if r.kind == ContractFacilityKind::Dormitory {
            let dorm = resolved_shift.dorm_room(&r.id).ok_or_else(|| {
                Error::msg(format!("resolved shift missing dormitory room '{}'", r.id))
            })?;
            let mut slot_op_ids: Vec<Option<usize>> = Vec::with_capacity(dorm.capacity);
            for slot in &dorm.slots {
                match slot.operator() {
                    Some(op_name) => {
                        let &oid = name_to_id
                            .get(op_name)
                            .ok_or_else(|| Error::msg(format!("Unknown operator: {op_name}")))?;
                        slot_op_ids.push(Some(oid));
                    }
                    None => slot_op_ids.push(None),
                }
            }
            let op_ids: Vec<usize> = slot_op_ids.iter().flatten().copied().collect();
            let locked_empty_slots = dorm.locked_empty_slots();
            let mut locked_op_ids = Vec::new();
            for (_, locked_op_name) in dorm.locked_operator_slots() {
                if let Some(&oid) = name_to_id.get(locked_op_name) {
                    locked_op_ids.push(oid);
                }
            }
            let entry_order = dorm_tracker.build_shift_entry_order(&r.id, &slot_op_ids);
            let autofill_open_slots = dorm.effective_autofill_slots.clone();
            let autofill_projected_count = dorm.projected_occupant_count();
            rooms.push(SimRoom {
                id: r.id.clone(),
                room_type: contract_facility_to_sim_type(r.kind).to_string(),
                level: dorm.level,
                capacity: dorm.capacity,
                recipe,
                op_ids,
                slot_op_ids,
                locked_empty_slots,
                locked_op_ids,
                entry_order,
                autofill_open_slots,
                autofill_projected_count,
            });
        } else {
            let work = resolved_shift.work_room(&r.id).ok_or_else(|| {
                Error::msg(format!("resolved shift missing work room '{}'", r.id))
            })?;
            let mut slot_op_ids: Vec<Option<usize>> = Vec::with_capacity(work.capacity);
            for slot in &work.slots {
                match slot.as_deref() {
                    Some(op_name) => {
                        let &oid = name_to_id
                            .get(op_name)
                            .ok_or_else(|| Error::msg(format!("Unknown operator: {op_name}")))?;
                        slot_op_ids.push(Some(oid));
                    }
                    None => slot_op_ids.push(None),
                }
            }
            let op_ids: Vec<usize> = slot_op_ids.iter().flatten().copied().collect();
            let entry_order = op_ids.clone();
            let autofill_projected_count = op_ids.len();
            rooms.push(SimRoom {
                id: r.id.clone(),
                room_type: contract_facility_to_sim_type(r.kind).to_string(),
                level: work.level,
                capacity: work.capacity,
                recipe,
                op_ids,
                slot_op_ids,
                locked_empty_slots: Vec::new(),
                locked_op_ids: Vec::new(),
                entry_order,
                autofill_open_slots: Vec::new(),
                autofill_projected_count,
            });
        }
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
    prev_entry_order: Vec<usize>,
    locked_target: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DormSingleTracker {
    rooms: HashMap<String, DormRoomLockState>,
}

impl DormSingleTracker {
    /// Build unified dormitory entry order at a shift boundary (Counterexample #5):
    /// operators retained in the exact same bed keep their prior relative entry order first,
    /// followed by newly entered / re-seated operators in ascending bed slot order.
    pub(crate) fn build_shift_entry_order(
        &self,
        room_id: &str,
        slot_op_ids: &[Option<usize>],
    ) -> Vec<usize> {
        let Some(state) = self.rooms.get(room_id) else {
            return slot_op_ids.iter().flatten().copied().collect();
        };
        let mut kept_ids = HashSet::new();
        for (idx, &opt_oid) in slot_op_ids.iter().enumerate() {
            if let Some(oid) = opt_oid {
                if state.prev_slots.get(idx).copied().flatten() == Some(oid) {
                    kept_ids.insert(oid);
                }
            }
        }
        let mut order = Vec::with_capacity(slot_op_ids.len());
        let mut pushed = HashSet::with_capacity(slot_op_ids.len());
        for &oid in &state.prev_entry_order {
            if kept_ids.contains(&oid) && pushed.insert(oid) {
                order.push(oid);
            }
        }
        for &oid in slot_op_ids.iter().flatten() {
            if kept_ids.contains(&oid) && pushed.insert(oid) {
                order.push(oid);
            }
        }
        for &oid in slot_op_ids.iter().flatten() {
            if pushed.insert(oid) {
                order.push(oid);
            }
        }
        order
    }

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
                state.prev_entry_order = r.entry_order.clone();
                state.locked_target = Some(target);
                continue;
            }

            // Unified entry-order selection (Counterexample #5):
            // 1) Retained occupants who stayed in the same bed are evaluated first if they
            //    already include an active single-target provider;
            // 2) Otherwise select once across the full unified `r.entry_order` (after all
            //    shift-start placements & idle rest insertions have settled), so insertion
            //    order between simultaneous newcomers never perturbs lowest-mood selection
            //    and exact ties break deterministically by `r.entry_order`.
            let mut kept_set = HashSet::new();
            for (idx, &opt_oid) in r.slot_op_ids.iter().enumerate() {
                if let Some(oid) = opt_oid {
                    if state.prev_slots.get(idx).copied().flatten() == Some(oid) {
                        kept_set.insert(oid);
                    }
                }
            }
            let kept_prefix: Vec<usize> = r
                .entry_order
                .iter()
                .copied()
                .filter(|oid| kept_set.contains(oid))
                .collect();

            let mut new_lock = if kept_prefix.iter().any(|&oid| is_active_provider(oid)) {
                select_dorm_single_beneficiary(
                    catalog,
                    world,
                    ops,
                    r,
                    vars,
                    mode,
                    Some(&kept_prefix),
                    cancel,
                    budget,
                )?
            } else {
                None
            };

            if new_lock.is_none() && r.entry_order.iter().any(|&oid| is_active_provider(oid)) {
                new_lock = select_dorm_single_beneficiary(
                    catalog,
                    world,
                    ops,
                    r,
                    vars,
                    mode,
                    Some(&r.entry_order),
                    cancel,
                    budget,
                )?;
            }

            state.prev_slots = r.slot_op_ids.clone();
            state.prev_entry_order = r.entry_order.clone();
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

/// Canonical dormitory priority order for idle rest & D3 temporary bed lookup:
/// higher atmosphere proxy (`level` descending), then ascending floor/room index.
fn ordered_dorm_indices(world: &SimWorld) -> Vec<usize> {
    let mut dorms: Vec<usize> = world
        .rooms
        .iter()
        .enumerate()
        .filter(|(_, r)| r.room_type == "dormitory")
        .map(|(idx, _)| idx)
        .collect();
    dorms.sort_by(|&a, &b| {
        world.rooms[b]
            .level
            .cmp(&world.rooms[a].level)
            .then_with(|| a.cmp(&b))
    });
    dorms
}

/// Unified mood mutation helper (Counterexample #4): clamps into `[0, 24]`, updates `mood`/`mood_acc`,
/// and detects `MoodZero` / `MoodFull` boundary crossings consistently for continuous integration
/// and instant swaps without duplicate firing.
fn set_operator_mood_with_boundary_check(
    op: &mut SimOp,
    mut next_acc: ExactRational,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<Option<MoodEventKind>> {
    let prev_cmp_0 = op.mood_acc.signum().cmp(&0);
    let prev_cmp_24 = op.mood_acc.cmp_u64(24);
    if next_acc.signum() < 0 {
        next_acc = ExactRational::ZERO;
    } else if next_acc.cmp_u64(24) == Ordering::Greater {
        next_acc = ExactRational::from_u64(24);
    }
    let next_f64 = next_acc.to_f64_checked(cancel, budget)?;
    op.mood = next_f64;
    op.mood_acc = next_acc;
    if op.mood_acc.is_zero() && prev_cmp_0 == Ordering::Greater {
        Ok(Some(MoodEventKind::MoodZero))
    } else if op.mood_acc.cmp_u64(24) == Ordering::Equal && prev_cmp_24 == Ordering::Less {
        Ok(Some(MoodEventKind::MoodFull))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_boundary_hit_events(
    world: &SimWorld,
    ops: &[SimOp],
    boundary_hits: &[(usize, MoodEventKind)],
    time: f64,
    cycle: u8,
    shift: usize,
    moods_at_t: &BTreeMap<String, f64>,
    rooms_snapshot: &BTreeMap<String, Vec<String>>,
    events: &mut Vec<MoodTimelineEvent>,
    budget: &mut SimBudget,
) -> Result<()> {
    for &(oid, kind) in boundary_hits {
        let room_id = locate_room_index(world, oid).map(|idx| world.rooms[idx].id.clone());
        let (ev_items, ev_bytes) =
            event_header_cost(&ops[oid].name, None, room_id.as_deref(), None);
        budget.consume_output_with_bytes(ev_items, ev_bytes)?;
        let moods_before = clone_moods_checked(moods_at_t, budget)?;
        let moods_after = clone_moods_checked(moods_at_t, budget)?;
        let rooms_before = clone_rooms_checked(rooms_snapshot, budget)?;
        let rooms_after = clone_rooms_checked(rooms_snapshot, budget)?;
        let seq = events.len();
        events.push(MoodTimelineEvent {
            seq,
            time,
            cycle,
            shift,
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
    Ok(())
}

/// Single-commit timeline point writer (Contract III / Counterexample #4 & #12):
/// guarantees at most one point per distinct `f64` timestamp, overwriting same-timestamp
/// entries with the final post-event state while preserving exact event transitions in `events`.
fn commit_timeline_point(
    points: &mut Vec<MoodTimelinePoint>,
    time: f64,
    moods: BTreeMap<String, f64>,
    rates: BTreeMap<String, MoodOperatorRateLedger>,
    budget: &mut SimBudget,
) -> Result<()> {
    if let Some(last) = points.last_mut() {
        if last.time == time {
            last.moods = moods;
            last.rates = rates;
            return Ok(());
        }
    }
    budget.consume_output_with_bytes(1, std::mem::size_of::<MoodTimelinePoint>() as u64)?;
    points.push(MoodTimelinePoint { time, moods, rates });
    Ok(())
}

/// Participating operators holding the Fiammetta mood-swap template (`M15a`), regardless of
/// whether they are currently in a dormitory, working facility, or standby pool (`#18.2` / D3).
fn fiammetta_holders(ops: &[SimOp], participating_ids: &[usize]) -> Vec<usize> {
    participating_ids
        .iter()
        .copied()
        .filter(|&oid| {
            ops[oid]
                .skills
                .iter()
                .any(|s| s.template_id == FIAMMETTA_SKILL_TEMPLATE)
        })
        .collect()
}

fn find_temp_swap_dorm_id(
    world: &SimWorld,
    target_id: usize,
    ordered_dorms: &[usize],
) -> Option<String> {
    if let Some(target_room_idx) = locate_room_index(world, target_id) {
        let target_room = &world.rooms[target_room_idx];
        if target_room.room_type == "dormitory" && target_room.has_available_bed() {
            return Some(target_room.id.clone());
        }
    }
    ordered_dorms
        .iter()
        .copied()
        .find(|&r_idx| world.rooms[r_idx].has_available_bed())
        .map(|r_idx| world.rooms[r_idx].id.clone())
}

#[allow(clippy::too_many_arguments)]
fn run_swap(
    world: &SimWorld,
    ops: &mut [SimOp],
    participating_ids: &[usize],
    fiammetta_candidate_ids: &[usize],
    rule: &MoodFiammettaRuleInput,
    target_name: Option<&str>,
    swapped: &mut HashSet<usize>,
    time: f64,
    cycle: u8,
    shift: usize,
    rooms_snapshot: &BTreeMap<String, Vec<String>>,
    events: &mut Vec<MoodTimelineEvent>,
    warnings: &mut Vec<String>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<bool> {
    let mut success = false;
    let trimmed_target = target_name.map(str::trim).filter(|s| !s.is_empty());
    let ordered_dorms = ordered_dorm_indices(world);

    for o_id in fiammetta_holders(ops, participating_ids) {
        if swapped.contains(&o_id) || ops[o_id].mood_acc.cmp_u64(24) == Ordering::Less {
            continue;
        }
        let holder_room_idx = locate_room_index(world, o_id);
        let holder_in_dorm =
            holder_room_idx.filter(|&r_idx| world.rooms[r_idx].room_type == "dormitory");

        let target_id: Option<usize> = match rule.mode {
            MoodFiammettaMode::Auto => fiammetta_candidate_ids
                .iter()
                .copied()
                .filter(|&other| other != o_id)
                .min_by(|&a, &b| ops[a].mood_acc.cmp(&ops[b].mood_acc)),
            MoodFiammettaMode::Previous => {
                if let Some(r_idx) = holder_in_dorm {
                    let r = &world.rooms[r_idx];
                    // Unified entry_order (Counterexample #5): pick immediate predecessor in
                    // true dormitory occupancy order; fallback to lowest-mood roommate.
                    let previous = r
                        .entry_order
                        .iter()
                        .position(|&oid| oid == o_id)
                        .and_then(|pos| pos.checked_sub(1))
                        .map(|prev_pos| r.entry_order[prev_pos]);
                    previous.or_else(|| {
                        r.entry_order
                            .iter()
                            .copied()
                            .filter(|&other| other != o_id)
                            .min_by(|&a, &b| ops[a].mood_acc.cmp(&ops[b].mood_acc))
                    })
                } else {
                    fiammetta_candidate_ids
                        .iter()
                        .copied()
                        .filter(|&other| other != o_id)
                        .min_by(|&a, &b| ops[a].mood_acc.cmp(&ops[b].mood_acc))
                }
            }
            MoodFiammettaMode::Specified => trimmed_target.and_then(|tn| {
                fiammetta_candidate_ids
                    .iter()
                    .copied()
                    .find(|&other| other != o_id && ops[other].name == tn)
            }),
        };

        let Some(tid) = target_id else {
            let room_id = holder_room_idx.map(|r_idx| world.rooms[r_idx].id.clone());
            let (ev_items, ev_bytes) = event_header_cost(
                &ops[o_id].name,
                trimmed_target,
                room_id.as_deref(),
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
                room: room_id,
                reason: Some("entry_target_missing".to_string()),
                moods_before,
                moods_after: moods_snap,
                rooms_before,
                rooms_after,
            });
            continue;
        };

        // D3: When Fiammetta is outside a dormitory (standby pool or non-dorm facility),
        // require at least one unlocked empty dormitory bed for temporary entry->swap->return.
        let swap_room_id = if let Some(r_idx) = holder_in_dorm {
            world.rooms[r_idx].id.clone()
        } else if let Some(temp_dorm_id) = find_temp_swap_dorm_id(world, tid, &ordered_dorms) {
            temp_dorm_id
        } else {
            let warn_msg = format!(
                "fiammetta_no_temp_bed: 周期 {} 班次 {} 中 {} 与 {} 的交换跳过：无可用非锁宿舍空床供临时进宿",
                cycle + 1,
                shift + 1,
                ops[o_id].name,
                ops[tid].name
            );
            budget.consume_output_with_bytes(
                1,
                (std::mem::size_of::<String>() as u64).saturating_add(warn_msg.len() as u64),
            )?;
            warnings.push(warn_msg);

            let room_id = holder_room_idx.map(|r_idx| world.rooms[r_idx].id.clone());
            let (ev_items, ev_bytes) = event_header_cost(
                &ops[o_id].name,
                Some(ops[tid].name.as_str()),
                room_id.as_deref(),
                Some("fiammetta_no_temp_bed"),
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
                target: Some(ops[tid].name.clone()),
                room: room_id,
                reason: Some("fiammetta_no_temp_bed".to_string()),
                moods_before,
                moods_after: moods_snap,
                rooms_before,
                rooms_after,
            });
            continue;
        };

        let (ev_items, ev_bytes) = event_header_cost(
            &ops[o_id].name,
            Some(ops[tid].name.as_str()),
            Some(swap_room_id.as_str()),
            None,
        );
        budget.consume_output_with_bytes(ev_items, ev_bytes)?;
        let moods_before = snapshot_moods_checked(ops, budget)?;
        let before_acc = ops[o_id].mood_acc.clone();
        let target_acc = ops[tid].mood_acc.clone();
        let mut boundary_hits: Vec<(usize, MoodEventKind)> = Vec::new();
        if let Some(kind) =
            set_operator_mood_with_boundary_check(&mut ops[o_id], target_acc, cancel, budget)?
        {
            boundary_hits.push((o_id, kind));
        }
        if let Some(kind) =
            set_operator_mood_with_boundary_check(&mut ops[tid], before_acc, cancel, budget)?
        {
            boundary_hits.push((tid, kind));
        }
        let moods_after = snapshot_moods_checked(ops, budget)?;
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
            room: Some(swap_room_id),
            reason: None,
            moods_before,
            moods_after: clone_moods_checked(&moods_after, budget)?,
            rooms_before,
            rooms_after,
        });
        if !boundary_hits.is_empty() {
            emit_boundary_hit_events(
                world,
                ops,
                &boundary_hits,
                time,
                cycle,
                shift,
                &moods_after,
                rooms_snapshot,
                events,
                budget,
            )?;
        }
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
    world: &mut SimWorld,
    ops: &[SimOp],
    participating_ids: &[usize],
    request: &MoodSimulateRequest,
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
    let ordered_dorms = ordered_dorm_indices(world);

    // `#18.3` / D7: Only unplaced participating operators with mood < 24 are eligible;
    // workshop and training room operators are strictly protected and never evicted.
    let mut candidates: Vec<usize> = participating_ids
        .iter()
        .copied()
        .filter(|&oid| {
            ops[oid].mood_acc.cmp_u64(24) == Ordering::Less
                && locate_room_index(world, oid).is_none()
        })
        .collect();

    // Counterexample #6 / Contract III: explicit-dorm placements run strictly before
    // automatic placements so auto-fillers never steal the last unlocked bed of an
    // explicitly requested dormitory.
    let has_explicit_dorm = |oid: usize| -> bool {
        let rule_key = format!("{cycle}:{shift}:{}", ops[oid].name);
        request.idle_rules.get(&rule_key).is_some_and(|r| {
            r.enabled
                && r.dorm
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
        })
    };

    candidates.sort_by(|&a, &b| {
        let ea = u8::from(!has_explicit_dorm(a));
        let eb = u8::from(!has_explicit_dorm(b));
        let fa = u8::from(ops[a].name != FIAMMETTA_OPERATOR);
        let fb = u8::from(ops[b].name != FIAMMETTA_OPERATOR);
        ea.cmp(&eb)
            .then_with(|| fa.cmp(&fb))
            .then_with(|| ops[a].mood_acc.cmp(&ops[b].mood_acc))
            .then_with(|| ops[a].name.cmp(&ops[b].name))
    });

    for o_id in candidates {
        cancel.check()?;
        let idle_opt_items: u64 = 1 + dorm_indices
            .iter()
            .map(|&idx| 1 + world.rooms[idx].op_ids.len() as u64)
            .sum::<u64>();
        let idle_opt_bytes: u64 = (std::mem::size_of::<MoodIdleCandidate>() as u64)
            .saturating_add(ops[o_id].name.len() as u64)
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
                    free: r.has_available_bed(),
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
            room: None,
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

        let placement: Option<(usize, usize)> = if let Some(target_dorm_id) = explicit_dorm {
            dorm_indices.iter().copied().find_map(|r_idx| {
                let r = &world.rooms[r_idx];
                (r.id == target_dorm_id)
                    .then(|| r.first_available_bed().map(|slot_idx| (r_idx, slot_idx)))
                    .flatten()
            })
        } else {
            ordered_dorms.iter().copied().find_map(|r_idx| {
                world.rooms[r_idx]
                    .first_available_bed()
                    .map(|slot_idx| (r_idx, slot_idx))
            })
        };

        let Some((target_dorm_idx, target_slot_idx)) = placement else {
            let (target_label, reason) = match explicit_dorm {
                Some(dorm_id) => (Some(dorm_id.to_string()), "dorm_unavailable"),
                None => (None, "no_free_bed"),
            };
            push_idle_skipped_event(
                events,
                time,
                cycle,
                shift,
                &ops[o_id].name,
                target_label,
                reason,
                &moods_now,
                &rooms_now,
                budget,
            )?;
            continue;
        };

        // Fixed-capacity placement into a verified unlocked empty bed (never pushes past capacity,
        // never evicts occupants, never violates `LockedEmpty` — D7).
        world.rooms[target_dorm_idx].slot_op_ids[target_slot_idx] = Some(o_id);
        world.rooms[target_dorm_idx].entry_order.push(o_id);
        sync_room_op_ids(&mut world.rooms[target_dorm_idx]);

        let target_room_id = &world.rooms[target_dorm_idx].id;
        let (ev_items, ev_bytes) =
            event_header_cost(&ops[o_id].name, None, Some(target_room_id.as_str()), None);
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
            target: None,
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
        let next_acc_opt = if let Some(&h) = snaps.get(&op.id) {
            Some(ExactRational::from_u64(h))
        } else {
            let mut next_opt = precomputed_ends
                .and_then(|ends| ends.get(op.id))
                .and_then(|opt| opt.clone());
            if next_opt.is_none() {
                let rate_exact = interval_ledgers
                    .get(&op.name)
                    .map(|l| &l.effective_slope_acc)
                    .unwrap_or(&ZERO_RATIONAL);
                let rate_sig = rate_exact.signum();
                let saturated = (rate_sig > 0 && op.mood_acc.is_zero())
                    || (rate_sig < 0 && op.mood_acc.cmp_u64(24) != Ordering::Less);
                if rate_sig != 0 && !saturated {
                    let delta = rate_exact.mul_checked(dt, cancel, budget)?;
                    next_opt = Some(op.mood_acc.sub_checked(&delta, cancel, budget)?);
                }
            }
            next_opt
        };
        if let Some(next_acc) = next_acc_opt {
            if let Some(kind) = set_operator_mood_with_boundary_check(op, next_acc, cancel, budget)?
            {
                boundary_hits.push((op.id, kind));
            }
        }
    }
    Ok(boundary_hits)
}

#[allow(clippy::too_many_arguments)]
fn confirm_dorm_and_evaluate_point(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    dorm_tracker: &mut DormSingleTracker,
    t: f64,
    points: &mut Vec<MoodTimelinePoint>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, ExactRateLedger>> {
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
    let point_ledgers =
        evaluate_all_ledgers(catalog, world, ops, Some(dorm_tracker), cancel, budget)?;
    let point_moods = snapshot_moods_checked(ops, budget)?;
    let point_contract = ledgers_to_contract_checked(&point_ledgers, budget)?;
    commit_timeline_point(points, t, point_moods, point_contract, budget)?;
    Ok(point_ledgers)
}

struct EventStepPrediction {
    dt_advance: ExactRational,
    snaps: HashMap<usize, u64>,
    same_room_crossing: bool,
    reuse_max_ends: Option<Vec<Option<ExactRational>>>,
}

/// Pure event-driven exact step prediction (S6):
/// `dt = min(clock.rem, min_threshold_dt, min_room_cross_dt, holder_ready_dt)`.
/// - Boundary Guard ①: when `min_threshold_dt == clock.rem`, all coinciding hits enter `snaps`
///   and fire `MoodZero` / `MoodFull` deterministically.
/// - Boundary Guard ②: saturated operators (`0` draining or `24` recovering) have effective
///   slope `0`, and same-room crossing runs over `cross_horizon = min(max_dt, min_threshold_dt,
///   holder_ready_dt)` where all trajectories remain strictly within `[0, 24]`.
#[allow(clippy::too_many_arguments)]
fn predict_next_event_step(
    world: &SimWorld,
    ops: &[SimOp],
    interval_ledgers: &BTreeMap<String, ExactRateLedger>,
    max_dt: &ExactRational,
    threshold_rationals: &[ExactRational; 5],
    waiting_holders: &[usize],
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<EventStepPrediction> {
    let mut active_slopes: Vec<&ExactRational> = vec![&ZERO_RATIONAL; ops.len()];
    let mut op_max_ends: Vec<Option<ExactRational>> = vec![None; ops.len()];
    let mut threshold_candidates: Vec<(usize, u64, ExactRational)> = Vec::new();
    let mut min_threshold_dt: Option<ExactRational> = None;
    let mut holder_ready_dt: Option<ExactRational> = None;

    for op in ops {
        let rate_exact = interval_ledgers
            .get(&op.name)
            .map(|l| &l.effective_slope_acc)
            .unwrap_or(&ZERO_RATIONAL);
        let rate_sig = rate_exact.signum();
        if rate_sig == 0 {
            continue;
        }
        // Boundary Guard ②: saturated at 0 (draining) or 24 (recovering) -> effective slope 0.
        if (rate_sig > 0 && op.mood_acc.is_zero())
            || (rate_sig < 0 && op.mood_acc.cmp_u64(24) != Ordering::Less)
        {
            continue;
        }
        active_slopes[op.id] = rate_exact;
        let max_delta = rate_exact.mul_checked(max_dt, cancel, budget)?;
        let raw_end = op.mood_acc.sub_checked(&max_delta, cancel, budget)?;

        if rate_sig > 0 {
            for (&h_u64, h_rat) in THRESHOLDS_U64.iter().zip(threshold_rationals.iter()).rev() {
                if op.mood_acc.cmp_checked(h_rat, cancel, budget)? != Ordering::Greater {
                    continue;
                }
                if raw_end.cmp_checked(h_rat, cancel, budget)? == Ordering::Greater {
                    break;
                }
                let gap = op.mood_acc.sub_checked(h_rat, cancel, budget)?;
                let dt = gap.div_checked(rate_exact, cancel, budget)?;
                let is_better = match min_threshold_dt.as_ref() {
                    None => true,
                    Some(best) => dt.cmp_checked(best, cancel, budget)? == Ordering::Less,
                };
                if is_better {
                    min_threshold_dt = Some(dt.clone());
                }
                threshold_candidates.push((op.id, h_u64, dt));
                break;
            }
        } else {
            for (&h_u64, h_rat) in THRESHOLDS_U64.iter().zip(threshold_rationals.iter()) {
                if op.mood_acc.cmp_checked(h_rat, cancel, budget)? != Ordering::Less {
                    continue;
                }
                if raw_end.cmp_checked(h_rat, cancel, budget)? == Ordering::Less {
                    break;
                }
                let gap = op.mood_acc.sub_checked(h_rat, cancel, budget)?;
                let dt = gap.div_checked(rate_exact, cancel, budget)?;
                let is_better = match min_threshold_dt.as_ref() {
                    None => true,
                    Some(best) => dt.cmp_checked(best, cancel, budget)? == Ordering::Less,
                };
                if is_better {
                    min_threshold_dt = Some(dt.clone());
                }
                threshold_candidates.push((op.id, h_u64, dt));
                break;
            }
            if waiting_holders.contains(&op.id)
                && raw_end.cmp_checked(&threshold_rationals[4], cancel, budget)? != Ordering::Less
            {
                let gap_24 = op
                    .mood_acc
                    .sub_checked(&threshold_rationals[4], cancel, budget)?;
                let dt_24 = gap_24.div_checked(rate_exact, cancel, budget)?;
                let is_better = match holder_ready_dt.as_ref() {
                    None => true,
                    Some(best) => dt_24.cmp_checked(best, cancel, budget)? == Ordering::Less,
                };
                if is_better {
                    holder_ready_dt = Some(dt_24);
                }
            }
        }
        op_max_ends[op.id] = Some(raw_end);
    }

    // Narrow crossing horizon to `min(max_dt, min_threshold_dt, holder_ready_dt)` so no
    // operator can overshoot `[0, 24]` inside `[0, cross_horizon]`.
    let mut cross_horizon = max_dt.clone();
    let mut cross_horizon_is_max = true;
    if let Some(tdt) = min_threshold_dt.as_ref() {
        if tdt.cmp_checked(&cross_horizon, cancel, budget)? == Ordering::Less {
            cross_horizon = tdt.clone();
            cross_horizon_is_max = false;
        }
    }
    if let Some(hdt) = holder_ready_dt.as_ref() {
        if hdt.cmp_checked(&cross_horizon, cancel, budget)? == Ordering::Less {
            cross_horizon = hdt.clone();
            cross_horizon_is_max = false;
        }
    }

    let mut lazy_cross_ends: Vec<Option<ExactRational>> = if cross_horizon_is_max {
        Vec::new()
    } else {
        vec![None; ops.len()]
    };

    let mut min_room_cross_dt: Option<ExactRational> = None;
    for r in &world.rooms {
        for i in 0..r.op_ids.len() {
            for j in (i + 1)..r.op_ids.len() {
                let a = &ops[r.op_ids[i]];
                let b = &ops[r.op_ids[j]];
                let ra = active_slopes[a.id];
                let rb = active_slopes[b.id];
                if ra.is_zero() && rb.is_zero() {
                    continue;
                }
                let cmp0 = a.mood_acc.cmp_checked(&b.mood_acc, cancel, budget)?;
                if cmp0 == Ordering::Equal {
                    continue;
                }
                let (a_end, b_end) = if cross_horizon_is_max {
                    (
                        op_max_ends[a.id].as_ref().unwrap_or(&a.mood_acc),
                        op_max_ends[b.id].as_ref().unwrap_or(&b.mood_acc),
                    )
                } else {
                    if !ra.is_zero() && lazy_cross_ends[a.id].is_none() {
                        let d = ra.mul_checked(&cross_horizon, cancel, budget)?;
                        lazy_cross_ends[a.id] = Some(a.mood_acc.sub_checked(&d, cancel, budget)?);
                    }
                    if !rb.is_zero() && lazy_cross_ends[b.id].is_none() {
                        let d = rb.mul_checked(&cross_horizon, cancel, budget)?;
                        lazy_cross_ends[b.id] = Some(b.mood_acc.sub_checked(&d, cancel, budget)?);
                    }
                    (
                        lazy_cross_ends[a.id].as_ref().unwrap_or(&a.mood_acc),
                        lazy_cross_ends[b.id].as_ref().unwrap_or(&b.mood_acc),
                    )
                };
                let cmp1 = a_end.cmp_checked(b_end, cancel, budget)?;
                if cmp1 == cmp0 {
                    continue;
                }
                let dv = ra.sub_checked(rb, cancel, budget)?;
                if dv.is_zero() {
                    continue;
                }
                let diff_mood = a.mood_acc.sub_checked(&b.mood_acc, cancel, budget)?;
                let dt = diff_mood.div_checked(&dv, cancel, budget)?;
                let is_better = match min_room_cross_dt.as_ref() {
                    None => true,
                    Some(best) => dt.cmp_checked(best, cancel, budget)? == Ordering::Less,
                };
                if is_better {
                    min_room_cross_dt = Some(dt);
                }
            }
        }
    }

    let dt_advance = match min_room_cross_dt.as_ref() {
        Some(rdt) if rdt.cmp_checked(&cross_horizon, cancel, budget)? == Ordering::Less => {
            rdt.clone()
        }
        _ => cross_horizon,
    };

    // Boundary Guard ①: collect all thresholds landing exactly on `dt_advance`,
    // including when `dt_advance == max_dt` (shift end).
    let mut snaps: HashMap<usize, u64> = HashMap::new();
    if let Some(tdt) = min_threshold_dt.as_ref() {
        if tdt.cmp_checked(&dt_advance, cancel, budget)? == Ordering::Equal {
            for (oid, h_u64, cand_dt) in &threshold_candidates {
                if cand_dt.cmp_checked(&dt_advance, cancel, budget)? == Ordering::Equal {
                    snaps.insert(*oid, *h_u64);
                }
            }
        }
    }
    let same_room_crossing = match min_room_cross_dt.as_ref() {
        Some(rdt) => rdt.cmp_checked(&dt_advance, cancel, budget)? == Ordering::Equal,
        None => false,
    };
    let reuse_max_ends =
        (dt_advance.cmp_checked(max_dt, cancel, budget)? == Ordering::Equal).then_some(op_max_ends);

    Ok(EventStepPrediction {
        dt_advance,
        snaps,
        same_room_crossing,
        reuse_max_ends,
    })
}

pub(crate) fn simulate_mood_trajectory_impl(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    blueprint: &BaseBlueprint,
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

    // Resolve all `(cycle, shift)` occupancies through the shared S1 `ResolvedShift` pipeline
    // (single physical world: fixed capacities, dorm locks, D8 Sequential mode, D9 displacements).
    let mut resolved_shifts: Vec<ResolvedShift> = Vec::with_capacity(total_shifts);
    for cycle in 0..request.cycles {
        for (shift_idx, shift_input) in request.shifts.iter().enumerate() {
            let rs = resolve_shift_occupancy(
                blueprint,
                shift_input,
                normalized_dorm_locks,
                cycle,
                shift_idx,
                ResolveShiftOptions {
                    default_dorm_autofill: false,
                },
                cancel,
            )?;
            resolved_shifts.push(rs);
        }
    }

    let identity_sets = OperatorIdentitySets::build(
        &request.operbox,
        &[],
        &request.shifts,
        &resolved_shifts,
        None,
    );

    let (catalog, fallback_warning) = ResolvedCatalog::from_core(core)?;
    let owned_map = build_owned_roster_map(&request.operbox, cancel)?;
    let PreparedOperators {
        mut ops,
        name_to_id,
        participating_ids,
        fiammetta_candidate_ids,
        mut warnings,
    } = prepare_operators(
        &catalog,
        &resolved_shifts,
        &identity_sets,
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
    // Merge D9 displacement and shift-resolution warnings from `ResolvedShift`.
    for rs in &resolved_shifts {
        for w in &rs.warnings {
            let msg = format!("{}: {}", w.code, w.message);
            budget.consume_output_with_bytes(
                1,
                (std::mem::size_of::<String>() as u64).saturating_add(msg.len() as u64),
            )?;
            warnings.push(msg);
        }
    }
    // D7: Emit clear migration hints for any enabled idle rule still carrying legacy `target`.
    for (rule_key, rule) in &request.idle_rules {
        if !rule.enabled {
            continue;
        }
        if let Some(legacy_target) = rule
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let msg = format!(
                "idle_rule_target_deprecated: idle rule '{rule_key}' specifies legacy target '{legacy_target}', which is ignored because automatic dorm eviction has been removed (D7)"
            );
            budget.consume_output_with_bytes(
                1,
                (std::mem::size_of::<String>() as u64).saturating_add(msg.len() as u64),
            )?;
            warnings.push(msg);
        }
    }

    let names_bytes: u64 = ops
        .iter()
        .map(|o| (std::mem::size_of::<String>() as u64).saturating_add(o.name.len() as u64))
        .sum();
    budget.consume_output_with_bytes(ops.len() as u64, names_bytes)?;
    let names: Vec<String> = ops.iter().map(|o| o.name.clone()).collect();

    // Counterexample #12 guard: fail-closed if any shift duration collapses in `f64` projection
    // (`(t + dt).to_f64() <= t.to_f64()`, e.g. `1e-16` after `12.0`).
    let mut timeline_boundaries_acc = Vec::with_capacity(total_shifts + 1);
    let mut cursor_acc = ExactRational::ZERO;
    let mut cursor_f64 = 0.0_f64;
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
                || next_t <= cursor_f64
            {
                return Err(Error::msg(
                    "Invalid shift duration: shift boundary collapses in f64 timeline projection",
                ));
            }
            cursor_acc = next_acc;
            cursor_f64 = next_t;
            timeline_boundaries_acc.push(cursor_acc.clone());
        }
    }
    let total_hours = cursor_f64;

    cancel.check()?;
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

    let threshold_rationals = THRESHOLDS_U64.map(ExactRational::from_u64);

    let mut total_iterations = 0usize;
    let mut global_shift_idx = 0usize;
    for cycle in 0..request.cycles {
        for (shift_idx, shift_input) in request.shifts.iter().enumerate() {
            cancel.check()?;
            total_iterations += 1;
            if total_iterations > MAX_TOTAL_SIMULATION_STEPS {
                return Err(Error::msg("Simulation event limit exceeded"));
            }
            let resolved_shift = &resolved_shifts[global_shift_idx];
            let mut world = world_for_shift(
                &request.layout,
                shift_input,
                resolved_shift,
                &dorm_tracker,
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

            // Contract III: ShiftChange & lock placement -> shift-start Fiammetta swap ->
            // explicit idle placement -> automatic idle placement -> single-target dorm lock
            // confirmation -> ExactPoint (single point commit) -> RightLimit.
            let initial_rooms = snapshot_rooms_checked(&world, &ops, &mut budget)?;
            let moods_snap = snapshot_moods_checked(&ops, &mut budget)?;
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
                let success = run_swap(
                    &world,
                    &mut ops,
                    &participating_ids,
                    &fiammetta_candidate_ids,
                    &rule,
                    shift_input.fiammetta_target.as_deref(),
                    &mut swapped,
                    t,
                    cycle,
                    shift_idx,
                    &initial_rooms,
                    &mut events,
                    &mut warnings,
                    cancel,
                    &mut budget,
                )?;
                // `#18.2`: `rule.wait` is retained for deserialization compatibility and ignored;
                // an enabled rule always waits in-shift if an unswapped holder has mood < 24.
                let holders_waiting =
                    fiammetta_holders(&ops, &participating_ids)
                        .into_iter()
                        .any(|oid| {
                            !swapped.contains(&oid)
                                && ops[oid].mood_acc.cmp_u64(24) == Ordering::Less
                        });
                pending = !success && holders_waiting;
            }

            if request.idle_enabled {
                apply_idle(
                    &mut world,
                    &ops,
                    &participating_ids,
                    request,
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

            // Confirm dorm single-target locks once after all shift-start & idle placements settle,
            // commit the single ExactPoint state at `t`, then evaluate RightLimit for `(t, ...)`.
            let point_ledgers = confirm_dorm_and_evaluate_point(
                &catalog,
                &world,
                &ops,
                &mut dorm_tracker,
                t,
                &mut points,
                cancel,
                &mut budget,
            )?;
            let (mut interval_ledgers, interval_tracker) = evaluate_open_interval_ledgers(
                &catalog,
                &world,
                &ops,
                &point_ledgers,
                &dorm_tracker,
                cancel,
                &mut budget,
            )?;
            dorm_tracker = interval_tracker;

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

                let waiting_holders: Vec<usize> = if pending {
                    fiammetta_holders(&ops, &participating_ids)
                        .into_iter()
                        .filter(|&oid| {
                            !swapped.contains(&oid)
                                && ops[oid].mood_acc.cmp_u64(24) == Ordering::Less
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let step = predict_next_event_step(
                    &world,
                    &ops,
                    &interval_ledgers,
                    &clock.rem,
                    &threshold_rationals,
                    &waiting_holders,
                    cancel,
                    &mut budget,
                )?;

                let t_prev = t;
                let raw_next_t = clock
                    .advance_checked(&step.dt_advance, cancel, &mut budget)?
                    .to_f64_checked(cancel, &mut budget)?;
                // Counterexample #12: never fabricate epsilon time or emit backwards segments
                // when ultra-close exact breakpoints collapse to the same `f64` timestamp.
                let next_t = raw_next_t.max(t_prev);
                let boundary_hits = advance_ops_with_snaps(
                    &mut ops,
                    &interval_ledgers,
                    &step.dt_advance,
                    &step.snaps,
                    step.reuse_max_ends.as_deref(),
                    cancel,
                    &mut budget,
                )?;
                t = next_t;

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
                }

                // Contract III: threshold snaps (MoodZero/MoodFull) -> pending swap (D5).
                let had_boundary_hits = !boundary_hits.is_empty();
                if had_boundary_hits {
                    let moods_at_t = snapshot_moods_checked(&ops, &mut budget)?;
                    emit_boundary_hit_events(
                        &world,
                        &ops,
                        &boundary_hits,
                        t,
                        cycle,
                        shift_idx,
                        &moods_at_t,
                        &rooms_map,
                        &mut events,
                        &mut budget,
                    )?;
                }

                let holder_ready = pending
                    && fiammetta_holders(&ops, &participating_ids)
                        .into_iter()
                        .any(|oid| {
                            !swapped.contains(&oid)
                                && ops[oid].mood_acc.cmp_u64(24) != Ordering::Less
                        });
                if holder_ready {
                    pending = false;
                    run_swap(
                        &world,
                        &mut ops,
                        &participating_ids,
                        &fiammetta_candidate_ids,
                        &rule,
                        shift_input.fiammetta_target.as_deref(),
                        &mut swapped,
                        t,
                        cycle,
                        shift_idx,
                        &rooms_map,
                        &mut events,
                        &mut warnings,
                        cancel,
                        &mut budget,
                    )?;
                }

                if !clock.has_remaining() {
                    // Shift ended: D5 pending swap above already committed to the old shift;
                    // cycle-end snapshot and/or next shift-start will follow at `t` so we do
                    // not emit a duplicate intermediate point at the shift boundary.
                    break;
                }

                // In-shift breakpoint: confirm dorm locks -> ExactPoint single commit -> RightLimit.
                let next_point_ledgers = confirm_dorm_and_evaluate_point(
                    &catalog,
                    &world,
                    &ops,
                    &mut dorm_tracker,
                    t,
                    &mut points,
                    cancel,
                    &mut budget,
                )?;
                let (next_interval_ledgers, next_interval_tracker) =
                    evaluate_open_interval_ledgers(
                        &catalog,
                        &world,
                        &ops,
                        &next_point_ledgers,
                        &dorm_tracker,
                        cancel,
                        &mut budget,
                    )?;
                interval_ledgers = next_interval_ledgers;
                dorm_tracker = next_interval_tracker;
                can_merge_next_segment = t > t_prev
                    && !had_boundary_hits
                    && !holder_ready
                    && step.snaps.is_empty()
                    && step.same_room_crossing;
            }

            last_world = Some(world);
        }
        budget.consume_output_with_bytes(1, std::mem::size_of::<BTreeMap<String, f64>>() as u64)?;
        cycle_ends.push(snapshot_all_moods_checked(&ops, &mut budget)?);
    }

    cancel.check()?;

    if let Some(world) = last_world.as_ref() {
        let _ = confirm_dorm_and_evaluate_point(
            &catalog,
            world,
            &ops,
            &mut dorm_tracker,
            total_hours,
            &mut points,
            cancel,
            &mut budget,
        )?;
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
