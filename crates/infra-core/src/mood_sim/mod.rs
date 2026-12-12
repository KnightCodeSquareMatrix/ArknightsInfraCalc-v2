//! Mood trajectory simulator and static mood rate probe entry points.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractGlobalResourceKey, MoodRatesSnapshotRequest, MoodRatesSnapshotResponse,
    MoodSimulateRequest, MoodSimulateResponse, MoodSimulateV2Response, HTTP_CONTRACT_VERSION,
};
use crate::error::{Error, Result};
use crate::layout::BaseBlueprint;
use crate::resolved_shift::NormalizedDormLocks;
use crate::runtime::SolverCoreData;

pub(crate) mod catalog;
mod engine;
pub(crate) mod expansion;
mod sink;

use catalog::{
    compute_ledger_with_mode_exact, compute_variables, contract_room_product_to_recipe,
    EvalBoundaryMode, ResolvedCatalog, SimOp, SimRoom, SimWorld, MONSTER_CUISINE,
};
use expansion::SimBudget;

fn prepare_mood_simulation_inputs(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    cancel: &CancelToken,
) -> Result<(BaseBlueprint, NormalizedDormLocks)> {
    cancel.check()?;
    core.warmup_once_locks()?;
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(Error::msg(format!(
            "unsupported contract_version {}; expected {HTTP_CONTRACT_VERSION}",
            request.contract_version
        )));
    }
    if !(1..=7).contains(&request.cycles) {
        return Err(Error::msg("Invalid cycle count"));
    }
    if request.shifts.is_empty() {
        return Err(Error::msg("Invalid shift duration"));
    }
    engine::validate_sim_blueprint(&request.layout)?;
    let blueprint: BaseBlueprint = (&request.layout).into();
    let normalized_dorm_locks = NormalizedDormLocks::build(
        &request.dorm_locks,
        &request.dorm_slot_locks,
        request.cycles,
        &request.shifts,
        &blueprint,
        request.schedule_mode,
        cancel,
    )?;
    Ok((blueprint, normalized_dorm_locks))
}

/// Simulate full multi-cycle mood trajectory with deterministic event ordering and rate ledgers.
pub fn simulate_mood_trajectory(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    cancel: &CancelToken,
) -> Result<MoodSimulateResponse> {
    let (blueprint, normalized_dorm_locks) = prepare_mood_simulation_inputs(core, request, cancel)?;
    engine::simulate_mood_trajectory_impl(core, request, &blueprint, &normalized_dorm_locks, cancel)
}

/// Simulate full multi-cycle mood trajectory returning compact indexed v2 response directly
/// from the pure event-driven kernel (without materializing intermediate v1 points/segments).
pub fn simulate_mood_trajectory_v2(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    cancel: &CancelToken,
) -> Result<MoodSimulateV2Response> {
    let (blueprint, normalized_dorm_locks) = prepare_mood_simulation_inputs(core, request, cancel)?;
    engine::simulate_mood_trajectory_v2_impl(
        core,
        request,
        &blueprint,
        &normalized_dorm_locks,
        cancel,
    )
}

/// Evaluate exact per-operator mood rates for a single static room/mood snapshot.
pub fn evaluate_mood_rates_snapshot(
    core: &SolverCoreData,
    request: &MoodRatesSnapshotRequest,
    cancel: &CancelToken,
) -> Result<MoodRatesSnapshotResponse> {
    cancel.check()?;
    core.warmup_once_locks()?;

    engine::validate_sim_blueprint(&request.layout)?;

    let valid_room_ids: HashSet<&str> =
        request.layout.rooms.iter().map(|r| r.id.as_str()).collect();
    for (idx, room_id) in request.rooms.keys().enumerate() {
        if (idx & 63) == 0 {
            cancel.check()?;
        }
        if !valid_room_ids.contains(room_id.as_str()) {
            return Err(Error::msg(format!("Unknown room: {room_id}")));
        }
    }

    let (catalog, fallback_warning) = ResolvedCatalog::from_core(core)?;
    let owned_map = engine::build_owned_roster_map(&request.operbox, cancel)?;

    let mut ops: Vec<SimOp> = Vec::new();
    let mut assigned: HashSet<String> = HashSet::new();
    let mut rooms: Vec<SimRoom> = Vec::with_capacity(request.layout.rooms.len());
    let mut warnings: Vec<String> = Vec::new();
    let mut catalog_warnings: BTreeSet<String> = BTreeSet::new();
    if let Some(warn) = fallback_warning {
        warnings.push(warn);
    }

    for (r_idx, r) in request.layout.rooms.iter().enumerate() {
        if (r_idx & 63) == 0 {
            cancel.check()?;
        }
        let capacity = engine::room_capacity_from_blueprint(r.kind, r.level, r.dorm_beds);
        let mut occupied_entries: Vec<(usize, String)> = Vec::with_capacity(capacity);
        if let Some(list) = request.rooms.get(&r.id) {
            for (idx, s) in list.iter().enumerate() {
                if (idx & 255) == 0 {
                    cancel.check()?;
                }
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if occupied_entries.len() >= capacity {
                        return Err(Error::msg(format!("Room capacity exceeded: {}", r.id)));
                    }
                    occupied_entries.push((idx, trimmed.to_string()));
                }
            }
        }
        let occupied_count = occupied_entries.len();

        let mut occupied_ids: Vec<(usize, usize)> = Vec::with_capacity(occupied_count);
        for (occ_idx, (idx, name)) in occupied_entries.into_iter().enumerate() {
            if (occ_idx & 63) == 0 {
                cancel.check()?;
            }
            if !assigned.insert(name.clone()) {
                return Err(Error::msg(format!("Duplicate assignment: {name}")));
            }
            let (elite, level, rarity) = match owned_map.get(&name) {
                Some(&(e, l, r)) => (e, l, r),
                None => {
                    warnings.push(name.clone());
                    (2, 1, 0)
                }
            };
            let id = ops.len();
            let mut sim_op = catalog
                .build_operator(id, &name, elite, level, rarity, &mut catalog_warnings)
                .ok_or_else(|| Error::msg(format!("Unknown operator: {name}")))?;
            let mood = request.moods.get(&name).copied().unwrap_or(24.0);
            if !mood.is_finite() {
                return Err(Error::msg(format!(
                    "Invalid mood for {name}: must be finite"
                )));
            }
            sim_op.set_mood_f64(mood.clamp(0.0, 24.0))?;
            ops.push(sim_op);
            occupied_ids.push((idx, id));
        }
        let (slot_op_ids, _) = crate::export::maa::normalize_occupied_slots(occupied_ids, capacity);
        let op_ids: Vec<usize> = slot_op_ids.iter().flatten().copied().collect();

        let recipe = contract_room_product_to_recipe(r.kind, r.product.as_ref())?;
        let autofill_projected_count = op_ids.len();
        let entry_order = op_ids.clone();
        rooms.push(SimRoom {
            id: r.id.clone(),
            room_type: engine::contract_facility_to_sim_type(r.kind).to_string(),
            level: r.level,
            capacity,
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
    catalog.collect_producer_warnings_for_ops(&ops, &mut catalog_warnings);
    warnings.extend(catalog_warnings);

    let mut initial = BTreeMap::new();
    let monster_cuisine = request
        .layout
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

    let world = SimWorld { rooms, initial };
    let mut budget = SimBudget::default();
    budget.consume_output_with_bytes(1, std::mem::size_of::<MoodRatesSnapshotResponse>() as u64)?;
    for w in &warnings {
        budget.consume_output_with_bytes(
            1,
            (std::mem::size_of::<String>() as u64).saturating_add(w.len() as u64),
        )?;
    }
    let vars = compute_variables(&catalog, &world, &ops, cancel, &mut budget)?;
    let mut dorm_tracker = engine::DormSingleTracker::default();
    dorm_tracker.sync_world(
        &catalog,
        &world,
        &ops,
        &vars,
        EvalBoundaryMode::ExactPoint,
        cancel,
        &mut budget,
    )?;
    let dorm_locks = dorm_tracker.as_room_locks();

    let mut rates = BTreeMap::new();
    for op in &ops {
        cancel.check()?;
        let exact = compute_ledger_with_mode_exact(
            &catalog,
            &world,
            &ops,
            op.id,
            &vars,
            EvalBoundaryMode::ExactPoint,
            Some(&dorm_locks),
            cancel,
            &mut budget,
        )?;
        engine::validate_ledger_finite(&op.name, &exact)?;
        let (op_items, op_bytes) = engine::exact_ledger_cost(op.name.len(), &exact);
        budget.consume_output_with_bytes(op_items, op_bytes)?;
        rates.insert(op.name.clone(), exact.to_contract_ledger());
    }

    cancel.check()?;
    Ok(MoodRatesSnapshotResponse { rates, warnings })
}
