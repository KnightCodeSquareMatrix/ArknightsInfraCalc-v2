//! Deterministic multi-cycle mood trajectory simulator (`simulate_mood_trajectory`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractBaseBlueprint, ContractFacilityKind, ContractGlobalResourceKey, ManualShiftInput,
    MoodEventKind, MoodFiammettaMode, MoodFiammettaRuleInput, MoodIdleCandidate,
    MoodIdleDormOperator, MoodIdleDormOption, MoodOperatorRateLedger, MoodSimulateRequest,
    MoodSimulateResponse, MoodTimelineEvent, MoodTimelinePoint, MoodTimelineSegment,
};
use crate::error::{Error, Result};
use crate::runtime::SolverCoreData;

use super::catalog::{
    active_skills_of_kind, compute_ledger, compute_ledger_with_mode, compute_variables,
    compute_variables_with_mode, contract_room_product_to_recipe, is_working_room, mood_lt,
    select_dorm_single_beneficiary, EvalBoundaryMode, ResolvedCatalog, SimOp, SimRoom, SimWorld,
    EPS, FIAMMETTA_OPERATOR, FIAMMETTA_SKILL_TEMPLATE, MONSTER_CUISINE,
};
use super::expansion::{
    cmp_ratio, f64_next_down, f64_next_up, floor_div_f64, two_prod, ExpansionAccumulator,
};

const MIN_GAP: f64 = 1e-6;
const ALLOWED_CYCLE_HOURS: [f64; 3] = [24.0, 36.0, 48.0];
const SNAP_GAP: f64 = 1e-12;
const MAX_STEP: f64 = 0.25;
const THRESHOLDS: [f64; 5] = [0.0, 12.0, 18.0, 20.0, 24.0];
const MAX_ITERATIONS_PER_SHIFT: usize = 20_000;

#[derive(Debug, Clone)]
struct ShiftClock {
    shift_start_acc: ExpansionAccumulator,
    shift_start: f64,
    end: f64,
    elapsed: ExpansionAccumulator,
    rem: ExpansionAccumulator,
}

impl ShiftClock {
    #[inline]
    fn new(
        shift_start_acc: &ExpansionAccumulator,
        shift_end_acc: &ExpansionAccumulator,
        duration: f64,
    ) -> Self {
        Self {
            shift_start_acc: shift_start_acc.clone(),
            shift_start: shift_start_acc.to_f64(),
            end: shift_end_acc.to_f64(),
            elapsed: ExpansionAccumulator::ZERO,
            rem: ExpansionAccumulator::from_f64(duration),
        }
    }

    #[inline]
    fn has_remaining(&self) -> bool {
        self.rem.signum() > 0 && self.rem.floor_f64() > 0.0
    }

    /// Exact product-residual comparison for `|gap| <= |rate| * self.rem` without dividing.
    #[inline]
    fn contains_exact(&self, gap: &ExpansionAccumulator, rate: f64) -> bool {
        let rem_change = self.rem.mul_f64(rate.abs());
        gap.abs().cmp(&rem_change) != Ordering::Greater
    }

    #[inline]
    fn rem_cmp_f64(&self, dt: f64) -> Ordering {
        self.rem.cmp_f64(dt)
    }

    #[inline]
    fn rem_floor_f64(&self) -> f64 {
        self.rem.floor_f64()
    }

    #[inline]
    fn cap_step(&self, max_step: f64) -> f64 {
        self.rem.floor_f64().min(max_step)
    }

    #[inline]
    fn advance(&mut self, dt: f64, t_prev: f64) -> f64 {
        self.elapsed.add_assign_f64(dt);
        self.rem.add_assign_f64(-dt);
        if !self.has_remaining() {
            self.rem = ExpansionAccumulator::ZERO;
            return self.end;
        }
        let t_exact = self.shift_start_acc.add(&self.elapsed);
        t_exact
            .to_f64()
            .clamp(self.shift_start, self.end)
            .max(t_prev)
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
) -> Result<HashMap<String, (u8, u32, u8)>> {
    let mut map: HashMap<String, (u8, u32, u8)> = HashMap::new();
    for entry in operbox {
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

fn shift_room_operator_slots(
    room_id: &str,
    room_kind: ContractFacilityKind,
    shift: &ManualShiftInput,
    shift_index: usize,
) -> Result<Vec<Option<String>>> {
    if room_kind == ContractFacilityKind::TrainingRoom {
        let resolved = crate::manual_eval::resolve_training_room_slots(
            shift.rooms.get(room_id),
            shift,
            shift_index,
            room_id,
        )?;
        let mut names = Vec::new();
        if let Some(trainee) = resolved.trainee {
            names.push(Some(trainee));
        }
        if let Some(trainer) = resolved.trainer {
            names.push(Some(trainer));
        }
        return Ok(names);
    }

    Ok(shift
        .rooms
        .get(room_id)
        .map(|a| {
            a.operators
                .iter()
                .map(|opt| {
                    opt.as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default())
}

fn prepare_operators(
    catalog: &ResolvedCatalog,
    layout: &ContractBaseBlueprint,
    shifts: &[ManualShiftInput],
    owned_map: &HashMap<String, (u8, u32, u8)>,
    operbox: &[crate::contracts::ContractOperBoxEntry],
) -> Result<(Vec<SimOp>, HashMap<String, usize>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    let mut ordered_names = Vec::new();

    // Preserve first-assignment order across shifts and rooms (matches reference `prepare()`).
    for (shift_index, shift) in shifts.iter().enumerate() {
        for room in &layout.rooms {
            for name in shift_room_operator_slots(&room.id, room.kind, shift, shift_index)?
                .into_iter()
                .flatten()
            {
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
    for entry in operbox {
        if !entry.own {
            continue;
        }
        if !catalog.known_operators.contains(&entry.name) {
            if warned_unknown_owned.insert(entry.name.clone()) {
                warnings.push(format!("Unknown owned operator ignored: {}", entry.name));
            }
            continue;
        }
        if seen.insert(entry.name.clone()) {
            ordered_names.push(entry.name.clone());
        }
    }

    let mut ops = Vec::with_capacity(ordered_names.len());
    let mut name_to_id = HashMap::with_capacity(ordered_names.len());
    for (idx, name) in ordered_names.into_iter().enumerate() {
        let (elite, level, rarity) = match owned_map.get(&name) {
            Some(&(e, l, r)) => (e, l, r),
            None => {
                if idx < scheduled_count {
                    warnings.push(name.clone());
                }
                (2, 1, 0)
            }
        };
        let Some(sim_op) = catalog.build_operator(idx, &name, elite, level, rarity) else {
            return Err(Error::msg(format!("Unknown operator: {name}")));
        };
        name_to_id.insert(name, idx);
        ops.push(sim_op);
    }

    Ok((ops, name_to_id, warnings))
}

fn world_for_shift(
    layout: &ContractBaseBlueprint,
    shift: &ManualShiftInput,
    shift_index: usize,
    name_to_id: &HashMap<String, usize>,
) -> Result<SimWorld> {
    let valid_room_ids: HashSet<&str> = layout.rooms.iter().map(|r| r.id.as_str()).collect();
    for room_id in shift.rooms.keys() {
        if !valid_room_ids.contains(room_id.as_str()) {
            return Err(Error::msg(format!(
                "shift {} references unknown room: {room_id}",
                shift_index + 1
            )));
        }
    }

    let mut assigned = HashSet::new();
    let mut rooms = Vec::with_capacity(layout.rooms.len());
    for r in &layout.rooms {
        let slots = shift_room_operator_slots(&r.id, r.kind, shift, shift_index)?;
        let occupied_entries: Vec<(usize, String)> = slots
            .into_iter()
            .enumerate()
            .filter_map(|(idx, opt)| opt.map(|name| (idx, name)))
            .collect();
        let occupied_count = occupied_entries.len();
        let capacity = room_capacity_from_blueprint(r.kind, r.level, r.dorm_beds);
        if occupied_count > capacity {
            return Err(Error::msg(format!("Room capacity exceeded: {}", r.id)));
        }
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
        let shift_product = shift.rooms.get(&r.id).and_then(|a| a.product.as_ref());
        let recipe = contract_room_product_to_recipe(r.kind, shift_product.or(r.product.as_ref()))?;
        rooms.push(SimRoom {
            id: r.id.clone(),
            room_type: contract_facility_to_sim_type(r.kind).to_string(),
            level: r.level,
            capacity,
            recipe,
            op_ids,
            slot_op_ids,
        });
    }

    let mut initial = BTreeMap::new();
    let monster_cuisine = layout
        .scenario
        .initial_global
        .get(&ContractGlobalResourceKey::MonsterCuisine)
        .copied()
        .unwrap_or(0.0);
    initial.insert(MONSTER_CUISINE.to_string(), monster_cuisine);

    Ok(SimWorld { rooms, initial })
}

fn normalize_sim_dorm_locks(
    raw_locks: &[String],
    cycles: u8,
    shifts: &[ManualShiftInput],
    layout: &ContractBaseBlueprint,
) -> Result<(BTreeSet<(u8, usize, String)>, Vec<String>)> {
    let dorm_ids: BTreeSet<&str> = layout
        .rooms
        .iter()
        .filter(|r| r.kind == ContractFacilityKind::Dormitory)
        .map(|r| r.id.as_str())
        .collect();
    crate::manual_eval::normalize_dorm_locks_for_rooms(raw_locks, cycles, shifts, &dorm_ids)
}

fn snapshot_moods(ops: &[SimOp]) -> BTreeMap<String, f64> {
    ops.iter().map(|o| (o.name.clone(), o.mood)).collect()
}

fn snapshot_rooms(world: &SimWorld, ops: &[SimOp]) -> BTreeMap<String, Vec<String>> {
    world
        .rooms
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                r.op_ids.iter().map(|&id| ops[id].name.clone()).collect(),
            )
        })
        .collect()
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
    pub(crate) fn sync_world(
        &mut self,
        catalog: &ResolvedCatalog,
        world: &SimWorld,
        ops: &[SimOp],
        vars: &BTreeMap<String, f64>,
        mode: EvalBoundaryMode<'_>,
    ) {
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
                select_dorm_single_beneficiary(catalog, world, ops, r, vars, mode, Some(&present))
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
                        );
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
    }

    pub(crate) fn as_room_locks(&self) -> HashMap<String, usize> {
        self.rooms
            .iter()
            .filter_map(|(room_id, state)| state.locked_target.map(|t| (room_id.clone(), t)))
            .collect()
    }
}

fn evaluate_all_ledgers_with_mode(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    mode: EvalBoundaryMode<'_>,
    dorm_tracker: Option<&DormSingleTracker>,
) -> BTreeMap<String, MoodOperatorRateLedger> {
    let vars = compute_variables_with_mode(catalog, world, ops, mode);
    let locks = dorm_tracker.map(DormSingleTracker::as_room_locks);
    let mut present = HashSet::new();
    for r in &world.rooms {
        for &oid in &r.op_ids {
            present.insert(oid);
        }
    }
    ops.iter()
        .map(|op| {
            let ledger = if present.contains(&op.id) {
                compute_ledger_with_mode(catalog, world, ops, op.id, &vars, mode, locks.as_ref())
            } else {
                MoodOperatorRateLedger::default()
            };
            (op.name.clone(), ledger)
        })
        .collect()
}

fn evaluate_all_ledgers(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    dorm_tracker: Option<&DormSingleTracker>,
) -> BTreeMap<String, MoodOperatorRateLedger> {
    evaluate_all_ledgers_with_mode(
        catalog,
        world,
        ops,
        EvalBoundaryMode::ExactPoint,
        dorm_tracker,
    )
}

fn dir_from_rate(mood_acc: &ExpansionAccumulator, rate: f64) -> i8 {
    if rate > 0.0 && mood_acc.cmp_f64(0.0) == Ordering::Greater {
        -1
    } else if rate < 0.0 && mood_acc.cmp_f64(24.0) == Ordering::Less {
        1
    } else {
        0
    }
}

fn evaluate_open_interval_ledgers(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    point_ledgers: &BTreeMap<String, MoodOperatorRateLedger>,
    dorm_tracker: &DormSingleTracker,
) -> Result<(BTreeMap<String, MoodOperatorRateLedger>, DormSingleTracker)> {
    let mut dirs: Vec<i8> = ops
        .iter()
        .map(|op| {
            let rate = point_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
            dir_from_rate(&op.mood_acc, rate)
        })
        .collect();
    let mut seen_dirs: Vec<Vec<i8>> = Vec::new();

    for _iter in 0..8 {
        let mode = EvalBoundaryMode::RightLimit { dirs: &dirs };
        let mut trial_tracker = dorm_tracker.clone();
        let trial_vars = compute_variables_with_mode(catalog, world, ops, mode);
        trial_tracker.sync_world(catalog, world, ops, &trial_vars, mode);
        let ledgers =
            evaluate_all_ledgers_with_mode(catalog, world, ops, mode, Some(&trial_tracker));
        let next_dirs: Vec<i8> = ops
            .iter()
            .map(|op| {
                let rate = ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
                dir_from_rate(&op.mood_acc, rate)
            })
            .collect();
        if next_dirs == dirs {
            return Ok((ledgers, trial_tracker));
        }
        if seen_dirs.contains(&next_dirs) {
            for (i, d) in dirs.iter_mut().enumerate() {
                if *d != next_dirs[i] {
                    *d = 0;
                }
            }
            let clamped_mode = EvalBoundaryMode::RightLimit { dirs: &dirs };
            let mut final_tracker = dorm_tracker.clone();
            let final_vars = compute_variables_with_mode(catalog, world, ops, clamped_mode);
            final_tracker.sync_world(catalog, world, ops, &final_vars, clamped_mode);
            let final_ledgers = evaluate_all_ledgers_with_mode(
                catalog,
                world,
                ops,
                clamped_mode,
                Some(&final_tracker),
            );
            let final_dirs: Vec<i8> = ops
                .iter()
                .map(|op| {
                    let rate = final_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
                    dir_from_rate(&op.mood_acc, rate)
                })
                .collect();
            if final_dirs == dirs {
                return Ok((final_ledgers, final_tracker));
            }
            return Err(Error::msg(
                "Mood right-limit evaluation oscillated without a consistent fixed point",
            ));
        }
        seen_dirs.push(dirs);
        dirs = next_dirs;
    }

    let mode = EvalBoundaryMode::RightLimit { dirs: &dirs };
    let mut final_tracker = dorm_tracker.clone();
    let final_vars = compute_variables_with_mode(catalog, world, ops, mode);
    final_tracker.sync_world(catalog, world, ops, &final_vars, mode);
    let final_ledgers =
        evaluate_all_ledgers_with_mode(catalog, world, ops, mode, Some(&final_tracker));
    let final_dirs: Vec<i8> = ops
        .iter()
        .map(|op| {
            let rate = final_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
            dir_from_rate(&op.mood_acc, rate)
        })
        .collect();
    if final_dirs == dirs {
        Ok((final_ledgers, final_tracker))
    } else {
        Err(Error::msg(
            "Mood right-limit evaluation failed to converge to a consistent fixed point",
        ))
    }
}

fn sync_room_op_ids(room: &mut SimRoom) {
    room.op_ids = room.slot_op_ids.iter().flatten().copied().collect();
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
) -> bool {
    let mut success = false;
    let trimmed_target = target_name.map(str::trim).filter(|s| !s.is_empty());
    let all_occupants: Vec<usize> = world
        .rooms
        .iter()
        .flat_map(|r| r.op_ids.iter().copied())
        .collect();

    for (o_id, r_idx) in entry_holders(world, ops) {
        if swapped.contains(&o_id) || ops[o_id].mood_acc.cmp_f64(24.0) == Ordering::Less {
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
            let moods_snap = snapshot_moods(ops);
            let seq = events.len();
            events.push(MoodTimelineEvent {
                seq,
                time,
                cycle,
                shift,
                kind: MoodEventKind::Skipped,
                operator: ops[o_id].name.clone(),
                target: trimmed_target.map(str::to_string),
                room: Some(world.rooms[r_idx].id.clone()),
                reason: Some("entry_target_missing".to_string()),
                moods_before: moods_snap.clone(),
                moods_after: moods_snap,
                rooms_before: rooms_snapshot.clone(),
                rooms_after: rooms_snapshot.clone(),
            });
            continue;
        };

        let moods_before = snapshot_moods(ops);
        let before_acc = ops[o_id].mood_acc.clone();
        let target_acc = ops[tid].mood_acc.clone();
        ops[o_id].set_mood_exact(target_acc);
        ops[tid].set_mood_exact(before_acc);
        let moods_after = snapshot_moods(ops);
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
            room: Some(world.rooms[r_idx].id.clone()),
            reason: None,
            moods_before,
            moods_after,
            rooms_before: rooms_snapshot.clone(),
            rooms_after: rooms_snapshot.clone(),
        });
    }

    success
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
            if o.mood_acc.cmp_f64(24.0) != Ordering::Less {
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
            .then_with(|| {
                let diff = ops[a].mood_acc.sub(&ops[b].mood_acc);
                if diff.abs().cmp_f64(EPS) != Ordering::Greater {
                    Ordering::Equal
                } else {
                    diff.signum().cmp(&0)
                }
            })
            .then_with(|| ops[a].name.cmp(&ops[b].name))
    });

    let mut removed: HashSet<usize> = HashSet::new();

    for o_id in candidates {
        cancel.check()?;
        let current_room = locate_room_index(world, o_id).map(|idx| world.rooms[idx].id.clone());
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

        let rooms_now = snapshot_rooms(world, ops);
        let moods_now = snapshot_moods(ops);
        let emit_skipped =
            |events: &mut Vec<MoodTimelineEvent>, reason: &str, target: Option<String>| {
                let seq = events.len();
                events.push(MoodTimelineEvent {
                    seq,
                    time,
                    cycle,
                    shift,
                    kind: MoodEventKind::Skipped,
                    operator: ops[o_id].name.clone(),
                    target,
                    room: None,
                    reason: Some(reason.to_string()),
                    moods_before: moods_now.clone(),
                    moods_after: moods_now.clone(),
                    rooms_before: rooms_now.clone(),
                    rooms_after: rooms_now.clone(),
                });
            };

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
                emit_skipped(events, "dorm_unavailable", Some(target_dorm_id.to_string()));
                continue;
            }
        }

        let mut mate_id: Option<usize> = None;
        if dorm_idx.is_none() {
            let vars = compute_variables(catalog, world, ops);
            let mut before_net: HashMap<usize, f64> = HashMap::new();
            for r in &world.rooms {
                cancel.check()?;
                for &pid in &r.op_ids {
                    before_net.insert(pid, compute_ledger(catalog, world, ops, pid, &vars).net);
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
                        .map(|r| SimRoom {
                            id: r.id.clone(),
                            room_type: r.room_type.clone(),
                            level: r.level,
                            capacity: r.capacity,
                            recipe: r.recipe.clone(),
                            op_ids: r.op_ids.iter().copied().filter(|&q| q != p_id).collect(),
                            slot_op_ids: r
                                .slot_op_ids
                                .iter()
                                .map(|opt| opt.filter(|&q| q != p_id))
                                .collect(),
                        })
                        .collect(),
                    initial: world.initial.clone(),
                };
                let probe_vars = compute_variables(catalog, &probe, ops);
                let bad = probe
                    .rooms
                    .iter()
                    .flat_map(|r| r.op_ids.iter())
                    .any(|&qid| {
                        let after = compute_ledger(catalog, &probe, ops, qid, &probe_vars).net;
                        let prev = before_net.get(&qid).copied().unwrap_or(0.0);
                        after > prev + EPS
                    });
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
                    && ops[p_id].mood_acc.cmp_f64(24.0) != Ordering::Less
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
                emit_skipped(events, "no_candidate", rule_target.map(str::to_string));
                continue;
            };
            if ops[mid].mood_acc.cmp(&ops[o_id].mood_acc) != Ordering::Greater {
                emit_skipped(events, "target_not_higher", Some(ops[mid].name.clone()));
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

        let sync_vars = compute_variables(catalog, world, ops);
        dorm_tracker.sync_world(
            catalog,
            world,
            ops,
            &sync_vars,
            EvalBoundaryMode::ExactPoint,
        );

        let rooms_after = snapshot_rooms(world, ops);
        let seq = events.len();
        events.push(MoodTimelineEvent {
            seq,
            time,
            cycle,
            shift,
            kind: MoodEventKind::Idle,
            operator: ops[o_id].name.clone(),
            target: evicted_name,
            room: Some(world.rooms[target_dorm_idx].id.clone()),
            reason: None,
            moods_before: moods_now.clone(),
            moods_after: moods_now,
            rooms_before: rooms_now,
            rooms_after,
        });
    }
    Ok(())
}

fn ledgers_equal(
    a: &BTreeMap<String, MoodOperatorRateLedger>,
    b: &BTreeMap<String, MoodOperatorRateLedger>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, la)| {
        b.get(k).is_some_and(|lb| {
            (la.net - lb.net).abs() <= EPS && la.items.len() == lb.items.len() && la == lb
        })
    })
}

#[inline]
fn product_reaches_gap(gap_abs: &ExpansionAccumulator, rate_abs: f64, dt: f64) -> bool {
    let (p, e) = two_prod(rate_abs, dt);
    let mut adv = ExpansionAccumulator::from_f64(p);
    adv.add_assign_f64(e);
    gap_abs.cmp(&adv) != Ordering::Greater
}

fn advance_ops_with_snaps(
    ops: &mut [SimOp],
    interval_ledgers: &BTreeMap<String, MoodOperatorRateLedger>,
    dt: f64,
    snaps: &HashMap<usize, f64>,
) -> Vec<(usize, MoodEventKind)> {
    let mut boundary_hits: Vec<(usize, MoodEventKind)> = Vec::new();
    for op in ops {
        let prev_cmp_0 = op.mood_acc.cmp_f64(0.0);
        let prev_cmp_24 = op.mood_acc.cmp_f64(24.0);
        if let Some(&h) = snaps.get(&op.id) {
            op.set_mood_f64(h);
            if h == 0.0 && prev_cmp_0 == Ordering::Greater {
                boundary_hits.push((op.id, MoodEventKind::MoodZero));
            } else if h == 24.0 && prev_cmp_24 == Ordering::Less {
                boundary_hits.push((op.id, MoodEventKind::MoodFull));
            }
        } else {
            let rate = interval_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
            if rate != 0.0 {
                let (p, e) = two_prod(rate, dt);
                let mut next_acc = op.mood_acc.clone();
                next_acc.add_assign_f64(-p);
                next_acc.add_assign_f64(-e);
                if next_acc.cmp_f64(0.0) == Ordering::Less {
                    next_acc = ExpansionAccumulator::ZERO;
                } else if next_acc.cmp_f64(24.0) == Ordering::Greater {
                    next_acc = ExpansionAccumulator::from_f64(24.0);
                }
                if rate > 0.0 {
                    for &h in THRESHOLDS.iter().rev() {
                        if op.mood_acc.cmp_f64(h) == Ordering::Greater
                            && next_acc.cmp_f64(h) != Ordering::Greater
                        {
                            next_acc = ExpansionAccumulator::from_f64(f64_next_up(h));
                            break;
                        }
                    }
                } else {
                    for &h in &THRESHOLDS {
                        if op.mood_acc.cmp_f64(h) == Ordering::Less
                            && next_acc.cmp_f64(h) != Ordering::Less
                        {
                            next_acc = ExpansionAccumulator::from_f64(f64_next_down(h));
                            break;
                        }
                    }
                }
                op.set_mood_exact(next_acc);
            }
        }
    }
    boundary_hits
}

#[allow(clippy::too_many_arguments)]
fn push_or_merge_segment(
    segments: &mut Vec<MoodTimelineSegment>,
    can_merge_prev: bool,
    start: f64,
    end: f64,
    cycle: u8,
    shift: usize,
    rooms: &BTreeMap<String, Vec<String>>,
    rates: &BTreeMap<String, MoodOperatorRateLedger>,
) {
    if can_merge_prev {
        if let Some(last_seg) = segments.last_mut() {
            if last_seg.cycle == cycle
                && last_seg.shift == shift
                && last_seg.end == start
                && &last_seg.rooms == rooms
                && ledgers_equal(&last_seg.rates, rates)
            {
                last_seg.end = end;
                return;
            }
        }
    }
    segments.push(MoodTimelineSegment {
        start,
        end,
        cycle,
        shift,
        rooms: rooms.clone(),
        rates: rates.clone(),
    });
}

pub(crate) fn simulate_mood_trajectory_impl(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    cancel: &CancelToken,
) -> Result<MoodSimulateResponse> {
    let started = Instant::now();
    cancel.check()?;

    if !(1..=7).contains(&request.cycles) {
        return Err(Error::msg("Invalid cycle count"));
    }
    if request.shifts.is_empty() {
        return Err(Error::msg("Invalid shift duration"));
    }
    let mut cycle_hours_acc = ExpansionAccumulator::ZERO;
    for shift in &request.shifts {
        if !shift.duration_hours.is_finite()
            || shift.duration_hours <= 0.0
            || shift.duration_hours > crate::manual_eval::MAX_SHIFT_DURATION_HOURS
        {
            return Err(Error::msg("Invalid shift duration"));
        }
        cycle_hours_acc.add_assign_f64(shift.duration_hours);
    }
    let cycle_hours = cycle_hours_acc.to_f64();
    if !cycle_hours.is_finite()
        || !ALLOWED_CYCLE_HOURS
            .iter()
            .any(|&allowed| (cycle_hours - allowed).abs() <= MIN_GAP)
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
    let owned_map = build_owned_roster_map(&request.operbox)?;
    let (mut ops, name_to_id, mut warnings) = prepare_operators(
        &catalog,
        &request.layout,
        &request.shifts,
        &owned_map,
        &request.operbox,
    )?;
    if let Some(warn) = fallback_warning {
        warnings.push(warn);
    }
    let names: Vec<String> = ops.iter().map(|o| o.name.clone()).collect();
    let total_shifts = usize::from(request.cycles) * request.shifts.len();
    let mut timeline_boundaries_acc = Vec::with_capacity(total_shifts + 1);
    let mut cursor_acc = ExpansionAccumulator::ZERO;
    timeline_boundaries_acc.push(cursor_acc.clone());
    for _cycle in 0..request.cycles {
        for shift in &request.shifts {
            let next_acc = cursor_acc.add_f64(shift.duration_hours);
            let next_t = next_acc.to_f64();
            if !next_t.is_finite() || next_acc.cmp(&cursor_acc) != Ordering::Greater {
                return Err(Error::msg("Invalid shift duration"));
            }
            cursor_acc = next_acc;
            timeline_boundaries_acc.push(cursor_acc.clone());
        }
    }
    let total_hours = cursor_acc.to_f64();

    let (effective_lock_set, effective_dorm_locks) = normalize_sim_dorm_locks(
        &request.dorm_locks,
        request.cycles,
        &request.shifts,
        &request.layout,
    )?;

    let mut points: Vec<MoodTimelinePoint> = Vec::new();
    let mut events: Vec<MoodTimelineEvent> = Vec::new();
    let mut segments: Vec<MoodTimelineSegment> = Vec::new();
    let mut idle_candidates: Vec<MoodIdleCandidate> = Vec::new();
    let mut cycle_ends: Vec<BTreeMap<String, f64>> = Vec::with_capacity(request.cycles as usize);

    let mut prev_rooms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut last_world: Option<SimWorld> = None;
    let mut dorm_tracker = DormSingleTracker::default();

    points.push(MoodTimelinePoint {
        time: 0.0,
        moods: snapshot_moods(&ops),
        rates: BTreeMap::new(),
    });

    let mut global_shift_idx = 0usize;
    for cycle in 0..request.cycles {
        for (shift_idx, shift_input) in request.shifts.iter().enumerate() {
            cancel.check()?;
            let mut world = world_for_shift(&request.layout, shift_input, shift_idx, &name_to_id)?;
            let shift_start_acc = &timeline_boundaries_acc[global_shift_idx];
            let shift_end_acc = &timeline_boundaries_acc[global_shift_idx + 1];
            let shift_start = shift_start_acc.to_f64();
            let mut t = shift_start;
            let mut clock =
                ShiftClock::new(shift_start_acc, shift_end_acc, shift_input.duration_hours);
            global_shift_idx += 1;
            let shift_vars = compute_variables(&catalog, &world, &ops);
            dorm_tracker.sync_world(
                &catalog,
                &world,
                &ops,
                &shift_vars,
                EvalBoundaryMode::ExactPoint,
            );

            let initial_rooms = snapshot_rooms(&world, &ops);
            let moods_snap = snapshot_moods(&ops);
            if cycle > 0 || shift_idx > 0 {
                points.push(MoodTimelinePoint {
                    time: t,
                    moods: moods_snap.clone(),
                    rates: BTreeMap::new(),
                });
            }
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
                moods_before: moods_snap.clone(),
                moods_after: moods_snap,
                rooms_before: prev_rooms.clone(),
                rooms_after: initial_rooms.clone(),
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
                let pre_swap_moods = snapshot_moods(&ops);
                let pre_swap_rates =
                    evaluate_all_ledgers(&catalog, &world, &ops, Some(&dorm_tracker));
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
                );
                if success {
                    if points
                        .last()
                        .is_some_and(|p| p.time == t && p.rates.is_empty())
                    {
                        if let Some(last) = points.last_mut() {
                            last.rates = pre_swap_rates;
                        }
                    } else {
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: pre_swap_moods,
                            rates: pre_swap_rates,
                        });
                    }
                    let post_swap_vars = compute_variables(&catalog, &world, &ops);
                    dorm_tracker.sync_world(
                        &catalog,
                        &world,
                        &ops,
                        &post_swap_vars,
                        EvalBoundaryMode::ExactPoint,
                    );
                    points.push(MoodTimelinePoint {
                        time: t,
                        moods: snapshot_moods(&ops),
                        rates: BTreeMap::new(),
                    });
                }
                let holders_waiting = entry_holders(&world, &ops)
                    .into_iter()
                    .any(|(oid, _)| ops[oid].mood_acc.cmp_f64(24.0) == Ordering::Less);
                pending = !success && rule.wait && holders_waiting;
            }

            if request.idle_enabled {
                apply_idle(
                    &catalog,
                    &mut world,
                    &ops,
                    request,
                    &effective_lock_set,
                    &mut dorm_tracker,
                    cycle,
                    shift_idx,
                    t,
                    &mut events,
                    &mut idle_candidates,
                    cancel,
                )?;
            }

            let rooms_map = snapshot_rooms(&world, &ops);
            prev_rooms = rooms_map.clone();

            let mut cached_interval_ledgers: Option<BTreeMap<String, MoodOperatorRateLedger>> =
                None;
            let mut can_merge_next_segment = false;
            let mut iterations = 0usize;

            while clock.has_remaining() {
                iterations += 1;
                if iterations > MAX_ITERATIONS_PER_SHIFT {
                    return Err(Error::msg("Simulation event limit exceeded"));
                }
                if (iterations & 63) == 0 {
                    cancel.check()?;
                }

                let (point_ledgers, (interval_ledgers, interval_tracker)) =
                    match cached_interval_ledgers.take() {
                        Some(l) => (l.clone(), (l, dorm_tracker.clone())),
                        None => {
                            let sync_vars = compute_variables(&catalog, &world, &ops);
                            dorm_tracker.sync_world(
                                &catalog,
                                &world,
                                &ops,
                                &sync_vars,
                                EvalBoundaryMode::ExactPoint,
                            );
                            let pt =
                                evaluate_all_ledgers(&catalog, &world, &ops, Some(&dorm_tracker));
                            let iv = evaluate_open_interval_ledgers(
                                &catalog,
                                &world,
                                &ops,
                                &pt,
                                &dorm_tracker,
                            )?;
                            (pt, iv)
                        }
                    };

                // Use the consistent right-limit open-interval rates (`interval_ledgers`) to detect
                // all sub-`SNAP_GAP` threshold/0/24 crossings, and commit ONLY the earliest
                // crossing(s) (`min_dt`) before re-evaluating right-limit rates so downstream
                // events cancelled by an earlier state change are never emitted spuriously.
                let mut sub_snap_candidates: Vec<(usize, f64, ExpansionAccumulator, f64)> =
                    Vec::new();
                for op in &ops {
                    let rate = interval_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
                    if rate == 0.0 {
                        continue;
                    }
                    let snap_change = ExpansionAccumulator::from_f64(rate.abs()).mul_f64(SNAP_GAP);
                    let mut best: Option<(f64, ExpansionAccumulator)> = None;
                    for &h in &THRESHOLDS {
                        let cmp_h = op.mood_acc.cmp_f64(h);
                        let crosses = (rate > 0.0 && cmp_h == Ordering::Greater)
                            || (rate < 0.0 && cmp_h == Ordering::Less);
                        if !crosses {
                            continue;
                        }
                        let gap = op.mood_acc.sub_f64(h);
                        if gap.abs().cmp(&snap_change) == Ordering::Less
                            && clock.contains_exact(&gap, rate)
                        {
                            if best.as_ref().is_none_or(|(_, bgap)| {
                                cmp_ratio(&gap, rate, bgap, rate) == Ordering::Less
                            }) {
                                best = Some((h, gap));
                            }
                        }
                    }
                    if let Some((h, gap)) = best {
                        sub_snap_candidates.push((op.id, h, gap, rate));
                    }
                }

                if !sub_snap_candidates.is_empty() {
                    let mut min_idx = 0usize;
                    for i in 1..sub_snap_candidates.len() {
                        if cmp_ratio(
                            &sub_snap_candidates[i].2,
                            sub_snap_candidates[i].3,
                            &sub_snap_candidates[min_idx].2,
                            sub_snap_candidates[min_idx].3,
                        ) == Ordering::Less
                        {
                            min_idx = i;
                        }
                    }
                    let min_gap = sub_snap_candidates[min_idx].2.abs();
                    let min_rate = sub_snap_candidates[min_idx].3.abs();
                    let earliest_targets: HashMap<usize, f64> = sub_snap_candidates
                        .iter()
                        .filter(|(_, _, gap, rate)| {
                            cmp_ratio(gap, *rate, &min_gap, min_rate) == Ordering::Equal
                        })
                        .map(|(oid, h, _, _)| (*oid, *h))
                        .collect();
                    let dt_round = (min_gap.to_f64() / min_rate).abs();
                    let overshoots_rem = clock.rem_cmp_f64(dt_round) == Ordering::Less;
                    let overshoots_other = !overshoots_rem
                        && ops.iter().any(|op| {
                            let rate = interval_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
                            if rate == 0.0 {
                                return false;
                            }
                            let snapped_h = earliest_targets.get(&op.id).copied();
                            THRESHOLDS.iter().any(|&h| {
                                if snapped_h == Some(h) {
                                    return false;
                                }
                                let cmp_h = op.mood_acc.cmp_f64(h);
                                let crosses = (rate > 0.0 && cmp_h == Ordering::Greater)
                                    || (rate < 0.0 && cmp_h == Ordering::Less);
                                crosses
                                    && product_reaches_gap(
                                        &op.mood_acc.sub_f64(h).abs(),
                                        rate.abs(),
                                        dt_round,
                                    )
                            })
                        });
                    let min_dt = if overshoots_rem || overshoots_other {
                        floor_div_f64(&min_gap, min_rate).min(clock.rem_floor_f64())
                    } else {
                        dt_round
                    };
                    let t_prev = t;
                    let t_next = clock.advance(min_dt, t_prev);
                    let dt_actual = t_next - t_prev;

                    if dt_actual > 0.0 {
                        if let Some(last) = points.last_mut() {
                            if last.time == t && last.rates.is_empty() {
                                last.rates = point_ledgers.clone();
                            }
                        }

                        dorm_tracker = interval_tracker;
                        let boundary_hits = advance_ops_with_snaps(
                            &mut ops,
                            &interval_ledgers,
                            min_dt,
                            &earliest_targets,
                        );

                        t = t_next;
                        let moods_at_t = snapshot_moods(&ops);
                        for (oid, kind) in boundary_hits {
                            let room_id = locate_room_index(&world, oid)
                                .map(|idx| world.rooms[idx].id.clone());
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
                                moods_before: moods_at_t.clone(),
                                moods_after: moods_at_t.clone(),
                                rooms_before: rooms_map.clone(),
                                rooms_after: rooms_map.clone(),
                            });
                        }

                        push_or_merge_segment(
                            &mut segments,
                            can_merge_next_segment,
                            t_prev,
                            t,
                            cycle,
                            shift_idx,
                            &rooms_map,
                            &interval_ledgers,
                        );
                        can_merge_next_segment = false;

                        let boundary_vars = compute_variables(&catalog, &world, &ops);
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &boundary_vars,
                            EvalBoundaryMode::ExactPoint,
                        );
                        let point_rates =
                            evaluate_all_ledgers(&catalog, &world, &ops, Some(&dorm_tracker));
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: moods_at_t,
                            rates: point_rates,
                        });
                    } else {
                        if let Some(last) = points.last_mut() {
                            if last.time == t && last.rates.is_empty() {
                                last.rates = point_ledgers.clone();
                            }
                        }

                        dorm_tracker = interval_tracker;
                        let moods_before_snap = snapshot_moods(&ops);
                        let boundary_hits = advance_ops_with_snaps(
                            &mut ops,
                            &interval_ledgers,
                            min_dt,
                            &earliest_targets,
                        );
                        let moods_after_snap = snapshot_moods(&ops);

                        for (oid, kind) in boundary_hits {
                            let room_id = locate_room_index(&world, oid)
                                .map(|idx| world.rooms[idx].id.clone());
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
                                moods_before: moods_before_snap.clone(),
                                moods_after: moods_after_snap.clone(),
                                rooms_before: rooms_map.clone(),
                                rooms_after: rooms_map.clone(),
                            });
                        }

                        let snap_vars = compute_variables(&catalog, &world, &ops);
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &snap_vars,
                            EvalBoundaryMode::ExactPoint,
                        );
                        let post_point_ledgers =
                            evaluate_all_ledgers(&catalog, &world, &ops, Some(&dorm_tracker));
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: moods_after_snap,
                            rates: post_point_ledgers,
                        });
                        can_merge_next_segment = false;
                    }

                    let holder_ready_now = pending
                        && entry_holders(&world, &ops)
                            .into_iter()
                            .any(|(oid, _)| ops[oid].mood_acc.cmp_f64(24.0) != Ordering::Less);
                    if holder_ready_now {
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
                        ) {
                            let post_swap_vars = compute_variables(&catalog, &world, &ops);
                            dorm_tracker.sync_world(
                                &catalog,
                                &world,
                                &ops,
                                &post_swap_vars,
                                EvalBoundaryMode::ExactPoint,
                            );
                            points.push(MoodTimelinePoint {
                                time: t,
                                moods: snapshot_moods(&ops),
                                rates: BTreeMap::new(),
                            });
                            can_merge_next_segment = false;
                        }
                    }

                    cached_interval_ledgers = None;
                    continue;
                }

                // Attach exact point-evaluated rates at `t` to current boundary point.
                if let Some(last) = points.last_mut() {
                    if last.time == t && last.rates.is_empty() {
                        last.rates = point_ledgers.clone();
                    }
                }

                // Execute pending Fiammetta swap immediately if a holder is already at 24.0 at `t`
                // before integrating the next open interval.
                let holder_ready_now = pending
                    && entry_holders(&world, &ops)
                        .into_iter()
                        .any(|(oid, _)| ops[oid].mood_acc.cmp_f64(24.0) != Ordering::Less);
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
                    ) {
                        let post_swap_vars = compute_variables(&catalog, &world, &ops);
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &post_swap_vars,
                            EvalBoundaryMode::ExactPoint,
                        );
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: snapshot_moods(&ops),
                            rates: BTreeMap::new(),
                        });
                        cached_interval_ledgers = None;
                        continue;
                    }
                }

                dorm_tracker = interval_tracker;

                let max_dt = clock.cap_step(MAX_STEP);

                let mut threshold_candidates: Vec<(usize, f64, ExpansionAccumulator, f64)> =
                    Vec::new();
                let mut min_threshold_idx: Option<usize> = None;
                for op in &ops {
                    let rate = interval_ledgers.get(&op.name).map(|l| l.net).unwrap_or(0.0);
                    if rate == 0.0 {
                        continue;
                    }
                    let snap_change = ExpansionAccumulator::from_f64(rate.abs()).mul_f64(SNAP_GAP);
                    for &h in &THRESHOLDS {
                        let cmp_h = op.mood_acc.cmp_f64(h);
                        let crosses = (rate > 0.0 && cmp_h == Ordering::Greater)
                            || (rate < 0.0 && cmp_h == Ordering::Less);
                        if !crosses {
                            continue;
                        }
                        let gap = op.mood_acc.sub_f64(h);
                        if gap.abs().cmp(&snap_change) != Ordering::Less
                            && clock.contains_exact(&gap, rate)
                        {
                            let idx = threshold_candidates.len();
                            if min_threshold_idx.is_none_or(|bidx| {
                                cmp_ratio(
                                    &gap,
                                    rate,
                                    &threshold_candidates[bidx].2,
                                    threshold_candidates[bidx].3,
                                ) == Ordering::Less
                            }) {
                                min_threshold_idx = Some(idx);
                            }
                            threshold_candidates.push((op.id, h, gap, rate));
                        }
                    }
                }

                // Same-room crossing check: solve `a - ra*dt == b - rb*dt` -> `dt = (a - b) / (ra - rb)`.
                let mut room_cross_candidates: Vec<(ExpansionAccumulator, f64)> = Vec::new();
                let mut min_room_cross_idx: Option<usize> = None;
                for r in &world.rooms {
                    for i in 0..r.op_ids.len() {
                        for j in (i + 1)..r.op_ids.len() {
                            let a = &ops[r.op_ids[i]];
                            let b = &ops[r.op_ids[j]];
                            let ra = interval_ledgers.get(&a.name).map(|l| l.net).unwrap_or(0.0);
                            let rb = interval_ledgers.get(&b.name).map(|l| l.net).unwrap_or(0.0);
                            let dv = ra - rb;
                            if dv.abs() <= EPS {
                                continue;
                            }
                            let diff_mood = a.mood_acc.sub(&b.mood_acc);
                            let diff_sig = diff_mood.signum();
                            if (dv > 0.0 && diff_sig <= 0) || (dv < 0.0 && diff_sig >= 0) {
                                continue;
                            }
                            let snap_dv =
                                ExpansionAccumulator::from_f64(dv.abs()).mul_f64(SNAP_GAP);
                            if diff_mood.abs().cmp(&snap_dv) != Ordering::Less
                                && clock.contains_exact(&diff_mood, dv)
                            {
                                let idx = room_cross_candidates.len();
                                if min_room_cross_idx.is_none_or(|bidx| {
                                    cmp_ratio(
                                        &diff_mood,
                                        dv,
                                        &room_cross_candidates[bidx].0,
                                        room_cross_candidates[bidx].1,
                                    ) == Ordering::Less
                                }) {
                                    min_room_cross_idx = Some(idx);
                                }
                                room_cross_candidates.push((diff_mood, dv));
                            }
                        }
                    }
                }

                let best_event: Option<(ExpansionAccumulator, f64)> =
                    match (min_threshold_idx, min_room_cross_idx) {
                        (Some(t_idx), Some(r_idx)) => {
                            let (ref tg, tr) = (
                                &threshold_candidates[t_idx].2,
                                threshold_candidates[t_idx].3,
                            );
                            let (ref rg, rd) = room_cross_candidates[r_idx];
                            if cmp_ratio(tg, tr, rg, rd) != Ordering::Greater {
                                Some((tg.abs(), tr.abs()))
                            } else {
                                Some((rg.abs(), rd.abs()))
                            }
                        }
                        (Some(t_idx), None) => Some((
                            threshold_candidates[t_idx].2.abs(),
                            threshold_candidates[t_idx].3.abs(),
                        )),
                        (None, Some(r_idx)) => Some((
                            room_cross_candidates[r_idx].0.abs(),
                            room_cross_candidates[r_idx].1.abs(),
                        )),
                        (None, None) => None,
                    };

                let mut snaps: HashMap<usize, f64> = HashMap::new();
                let (dt_advance, same_room_crossing, event_fired) = match best_event {
                    Some((best_num, best_den))
                        if best_num
                            .cmp(&ExpansionAccumulator::from_f64(best_den).mul_f64(max_dt))
                            != Ordering::Greater =>
                    {
                        if let Some(t_idx) = min_threshold_idx {
                            let (ref tg, tr) = (
                                &threshold_candidates[t_idx].2,
                                threshold_candidates[t_idx].3,
                            );
                            if cmp_ratio(tg, tr, &best_num, best_den) == Ordering::Equal {
                                for (oid, h, gap, rate) in &threshold_candidates {
                                    if cmp_ratio(gap, *rate, &best_num, best_den) == Ordering::Equal
                                    {
                                        snaps.insert(*oid, *h);
                                    }
                                }
                            }
                        }
                        let same_room_crossing = min_room_cross_idx.is_some_and(|r_idx| {
                            let (ref rg, rd) = room_cross_candidates[r_idx];
                            cmp_ratio(rg, rd, &best_num, best_den) == Ordering::Equal
                        });
                        let dt_round = (best_num.to_f64() / best_den).abs();
                        let overshoots_max = dt_round > max_dt;
                        let overshoots_thresh = !overshoots_max
                            && threshold_candidates.iter().any(|(oid, h, gap, rate)| {
                                snaps.get(oid).copied() != Some(*h)
                                    && product_reaches_gap(&gap.abs(), rate.abs(), dt_round)
                            });
                        let overshoots_room = !overshoots_max
                            && !overshoots_thresh
                            && room_cross_candidates.iter().any(|(rg, rd)| {
                                cmp_ratio(rg, *rd, &best_num, best_den) == Ordering::Greater
                                    && product_reaches_gap(&rg.abs(), rd.abs(), dt_round)
                            });
                        let dt_advance = if overshoots_max || overshoots_thresh || overshoots_room {
                            floor_div_f64(&best_num, best_den).min(max_dt)
                        } else {
                            dt_round
                        };
                        (dt_advance, same_room_crossing, true)
                    }
                    _ => (max_dt, false, false),
                };

                let t_prev = t;
                let next = clock.advance(dt_advance, t_prev);
                let boundary_hits =
                    advance_ops_with_snaps(&mut ops, &interval_ledgers, dt_advance, &snaps);

                t = next;

                let moods_at_t = snapshot_moods(&ops);
                let had_boundary_hits = !boundary_hits.is_empty();
                for (oid, kind) in boundary_hits {
                    let room_id =
                        locate_room_index(&world, oid).map(|idx| world.rooms[idx].id.clone());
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
                        moods_before: moods_at_t.clone(),
                        moods_after: moods_at_t.clone(),
                        rooms_before: rooms_map.clone(),
                        rooms_after: rooms_map.clone(),
                    });
                }

                let holder_ready = pending
                    && entry_holders(&world, &ops)
                        .into_iter()
                        .any(|(oid, _)| ops[oid].mood_acc.cmp_f64(24.0) != Ordering::Less);
                if t > t_prev {
                    push_or_merge_segment(
                        &mut segments,
                        can_merge_next_segment,
                        t_prev,
                        t,
                        cycle,
                        shift_idx,
                        &rooms_map,
                        &interval_ledgers,
                    );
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
                        let boundary_vars = compute_variables(&catalog, &world, &ops);
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &boundary_vars,
                            EvalBoundaryMode::ExactPoint,
                        );
                        evaluate_all_ledgers(&catalog, &world, &ops, Some(&dorm_tracker))
                    } else {
                        interval_ledgers.clone()
                    };
                points.push(MoodTimelinePoint {
                    time: t,
                    moods: moods_at_t,
                    rates: point_rates,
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
                    ) {
                        let post_swap_vars = compute_variables(&catalog, &world, &ops);
                        dorm_tracker.sync_world(
                            &catalog,
                            &world,
                            &ops,
                            &post_swap_vars,
                            EvalBoundaryMode::ExactPoint,
                        );
                        points.push(MoodTimelinePoint {
                            time: t,
                            moods: snapshot_moods(&ops),
                            rates: BTreeMap::new(),
                        });
                    }
                    cached_interval_ledgers = None;
                } else if event_fired {
                    cached_interval_ledgers = None;
                } else {
                    cached_interval_ledgers = Some(interval_ledgers);
                }
            }

            if points.last().is_some_and(|p| p.rates.is_empty()) {
                let end_vars = compute_variables(&catalog, &world, &ops);
                dorm_tracker.sync_world(
                    &catalog,
                    &world,
                    &ops,
                    &end_vars,
                    EvalBoundaryMode::ExactPoint,
                );
                let end_ledgers = evaluate_all_ledgers(&catalog, &world, &ops, Some(&dorm_tracker));
                if let Some(last) = points.last_mut() {
                    last.rates = end_ledgers;
                }
            }
            last_world = Some(world);
        }
        cycle_ends.push(snapshot_moods(&ops));
    }

    cancel.check()?;

    if let Some(world) = last_world.as_ref() {
        let final_vars = compute_variables(&catalog, world, &ops);
        dorm_tracker.sync_world(
            &catalog,
            world,
            &ops,
            &final_vars,
            EvalBoundaryMode::ExactPoint,
        );
        let final_ledgers = evaluate_all_ledgers(&catalog, world, &ops, Some(&dorm_tracker));
        if let Some(last) = points.last_mut() {
            last.rates = final_ledgers;
        }
    }

    let mut bp_times: Vec<f64> = Vec::with_capacity(segments.len() * 2 + events.len() + 2);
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

    Ok(MoodSimulateResponse {
        input_version: request.input_version.clone(),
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
