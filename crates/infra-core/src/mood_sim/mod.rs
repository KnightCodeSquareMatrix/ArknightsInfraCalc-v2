//! Mood trajectory simulator and static mood rate probe entry points.

use std::collections::{BTreeMap, HashSet};

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractGlobalResourceKey, MoodRatesSnapshotRequest, MoodRatesSnapshotResponse,
    MoodSimulateRequest, MoodSimulateResponse,
};
use crate::error::{Error, Result};
use crate::runtime::SolverCoreData;

pub(crate) mod catalog;
mod engine;
pub(crate) mod expansion;

use catalog::{
    compute_ledger_with_mode_exact, compute_variables, contract_room_product_to_recipe,
    EvalBoundaryMode, ResolvedCatalog, SimOp, SimRoom, SimWorld, MONSTER_CUISINE,
};
use expansion::SimBudget;

/// Simulate full multi-cycle mood trajectory with deterministic event ordering and rate ledgers.
pub fn simulate_mood_trajectory(
    core: &SolverCoreData,
    request: &MoodSimulateRequest,
    cancel: &CancelToken,
) -> Result<MoodSimulateResponse> {
    engine::simulate_mood_trajectory_impl(core, request, cancel)
}

/// Evaluate exact per-operator mood rates for a single static room/mood snapshot.
pub fn evaluate_mood_rates_snapshot(
    core: &SolverCoreData,
    request: &MoodRatesSnapshotRequest,
    cancel: &CancelToken,
) -> Result<MoodRatesSnapshotResponse> {
    cancel.check()?;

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
    if let Some(warn) = fallback_warning {
        warnings.push(warn);
    }

    for (r_idx, r) in request.layout.rooms.iter().enumerate() {
        if (r_idx & 63) == 0 {
            cancel.check()?;
        }
        let slots: Vec<Option<String>> = request
            .rooms
            .get(&r.id)
            .map(|list| {
                list.iter()
                    .map(|s| {
                        let trimmed = s.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let occupied_entries: Vec<(usize, String)> = slots
            .into_iter()
            .enumerate()
            .filter_map(|(idx, opt)| opt.map(|name| (idx, name)))
            .collect();
        let occupied_count = occupied_entries.len();
        let capacity = engine::room_capacity_from_blueprint(r.kind, r.level, r.dorm_beds);
        if occupied_count > capacity {
            return Err(Error::msg(format!("Room capacity exceeded: {}", r.id)));
        }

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
                .build_operator(id, &name, elite, level, rarity)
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
        rooms.push(SimRoom {
            id: r.id.clone(),
            room_type: engine::contract_facility_to_sim_type(r.kind).to_string(),
            level: r.level,
            capacity,
            recipe,
            op_ids,
            slot_op_ids,
        });
    }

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
    let vars = compute_variables(&catalog, &world, &ops);
    let mut budget = SimBudget::default();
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
        engine::validate_ledger_finite(&op.name, &exact.ledger)?;
        rates.insert(op.name.clone(), exact.ledger);
    }

    cancel.check()?;
    Ok(MoodRatesSnapshotResponse { rates, warnings })
}
