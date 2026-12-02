use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::layout::assignment::{AssignedOperator, BaseAssignment, RoomEfficiencySnapshot};
use crate::layout::blueprint::{FacilityKind, RoomId};
use crate::layout::{OccupancyState, SeatOrigin};
use crate::pool::{ManuPool, TradePool};
use crate::search::{ManuSearchHit, TradeSearchHit};

pub(super) fn commit_trade_room_with_occupancy(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    hit: &TradeSearchHit,
    pool: &TradePool,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let anchors: HashSet<String> = assignment
        .operators_in(room_id)
        .iter()
        .map(|op| op.name.clone())
        .collect();
    let efficiency = if trade_hit_names(hit).is_empty() {
        None
    } else {
        Some(trade_efficiency_snapshot(hit))
    };
    commit_operators_to_room_with_occupancy(
        assignment,
        room_id,
        trade_hit_names(hit),
        |name| {
            pool.entry(name)
                .map(|e| AssignedOperator::from_progress(name, e.progress))
                .unwrap_or_else(|| AssignedOperator::new(name, 0))
        },
        occupancy,
        &anchors,
        &HashSet::new(),
        FacilityKind::TradePost,
        "trade",
        efficiency,
    )
}

pub(super) fn commit_manu_room_with_occupancy(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    hit: &ManuSearchHit,
    pool: &ManuPool,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    commit_manu_room_with_occupancy_allowing(assignment, room_id, hit, pool, occupancy, &[])
}

pub(super) fn commit_manu_room_with_occupancy_allowing(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    hit: &ManuSearchHit,
    pool: &ManuPool,
    occupancy: &mut OccupancyState,
    allow_anchor_names: &[String],
) -> Result<()> {
    let anchors: HashSet<String> = assignment
        .operators_in(room_id)
        .iter()
        .map(|op| op.name.clone())
        .collect();
    let allowed: HashSet<String> = allow_anchor_names.iter().cloned().collect();
    let efficiency = if manu_hit_names(hit).is_empty() {
        None
    } else {
        Some(manu_efficiency_snapshot(hit))
    };
    commit_operators_to_room_with_occupancy(
        assignment,
        room_id,
        manu_hit_names(hit),
        |name| {
            pool.entry(name)
                .map(|e| AssignedOperator::from_progress(name, e.progress))
                .unwrap_or_else(|| AssignedOperator::new(name, 0))
        },
        occupancy,
        &anchors,
        &allowed,
        FacilityKind::Factory,
        "manufacture",
        efficiency,
    )
}

pub(super) fn names_disjoint(names: &[String], used: &HashSet<String>) -> bool {
    names.iter().all(|n| !used.contains(n))
}

#[allow(dead_code)]
pub(super) fn names_disjoint_in_occupancy(
    names: &[String],
    occupancy: &OccupancyState,
    facility: FacilityKind,
) -> bool {
    names
        .iter()
        .all(|n| !occupancy.is_blocked(n, Some(facility), false))
}

pub(super) fn first_nonempty_names<'a>(
    a: &'a [String],
    b: &'a [String],
    c: &'a [String],
) -> &'a [String] {
    if !a.is_empty() {
        a
    } else if !b.is_empty() {
        b
    } else {
        c
    }
}

pub(super) fn trade_hit_names(hit: &TradeSearchHit) -> &[String] {
    first_nonempty_names(&hit.names, &hit.gold_names, &hit.originium_names)
}

pub(super) fn manu_hit_names(hit: &ManuSearchHit) -> &[String] {
    first_nonempty_names(&hit.names, &hit.gold_names, &hit.battle_record_names)
}

pub(super) fn trade_efficiency_snapshot(hit: &TradeSearchHit) -> RoomEfficiencySnapshot {
    let breakdown = hit
        .breakdown
        .as_ref()
        .expect("room assignment requires a single-station trade hit");
    RoomEfficiencySnapshot {
        trade_base_efficiency: breakdown.base_efficiency,
        trade_paper_efficiency: breakdown.paper_efficiency,
        trade_occupancy_efficiency: breakdown.occupancy_efficiency,
        trade_control_efficiency: breakdown.control_efficiency,
        trade_unit_output_multiplier: breakdown.unit_output_multiplier,
        trade_final_efficiency: breakdown.final_efficiency,
        trade_total_efficiency: breakdown.total_efficiency,
        trade_equivalent_skill_efficiency: breakdown.equivalent_skill_efficiency,
        trade_equivalent_trade_efficiency: breakdown.trade_equivalent_efficiency,
        trade_equivalent_gold_efficiency: breakdown.gold_equivalent_efficiency,
        trade_combined_output_value: breakdown.combined_output_value,
        trade_output_per_day: breakdown.trade_output_per_day,
        gold_consumption_per_day: breakdown.gold_consumption_per_day,
        trade_originium_shards_per_day: breakdown.originium_shards_per_day,
        trade_unit_trade_per_day: hit.unit_trade_per_day,
        trade_unit_gold_per_day: hit.unit_gold_per_day,
        trade_unit_originium_per_day: hit.unit_originium_per_day,
        trade_rule_id: breakdown.rule_id.clone(),
        trade_skill_efficiency: breakdown.skill_efficiency,
        trade_mechanic_equivalent_efficiency: breakdown.mechanic_equivalent_efficiency,
        ..RoomEfficiencySnapshot::default()
    }
}

pub(super) fn manu_efficiency_snapshot(hit: &ManuSearchHit) -> RoomEfficiencySnapshot {
    RoomEfficiencySnapshot {
        manufacture_base_efficiency: hit.breakdown.base_efficiency,
        manufacture_final_efficiency: hit.breakdown.final_efficiency,
        manufacture_occupancy_efficiency: hit.breakdown.occupancy_efficiency,
        manufacture_global_efficiency: hit.breakdown.global_efficiency,
        manufacture_skill_efficiency: hit.breakdown.skill_efficiency,
        manufacture_total_efficiency: hit.breakdown.final_efficiency,
        manufacture_unit_output_per_day: hit.breakdown.unit_output_per_day,
        manufacture_output_per_day: hit.breakdown.output_per_day,
        manufacture_storage_limit: hit.breakdown.storage_limit,
        ..RoomEfficiencySnapshot::default()
    }
}

pub(super) fn power_efficiency_snapshot(
    hit: &crate::search::PowerSearchHit,
) -> RoomEfficiencySnapshot {
    RoomEfficiencySnapshot {
        power_final_efficiency: hit.final_efficiency,
        ..RoomEfficiencySnapshot::default()
    }
}

pub(super) fn pick_first_disjoint<T: Clone>(
    hits: impl IntoIterator<Item = T>,
    names_of: &impl Fn(&T) -> &[String],
    used: &HashSet<String>,
) -> Option<T> {
    hits.into_iter().find(|h| names_disjoint(names_of(h), used))
}

pub(super) fn pick_disjoint_from_report<T: Clone>(
    best: T,
    top: Vec<T>,
    names_of: impl Fn(&T) -> &[String],
    used: &HashSet<String>,
    err: &str,
) -> Result<T> {
    pick_first_disjoint(
        top.into_iter().chain(std::iter::once(best)),
        &names_of,
        used,
    )
    .ok_or_else(|| Error::no_candidate(err))
}

#[allow(clippy::too_many_arguments)]
fn commit_operators_to_room_with_occupancy(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    names: &[String],
    operator_of: impl Fn(&str) -> AssignedOperator,
    occupancy: &mut OccupancyState,
    anchors: &HashSet<String>,
    allow_anchor_names: &HashSet<String>,
    facility: FacilityKind,
    facility_label: &str,
    efficiency: Option<RoomEfficiencySnapshot>,
) -> Result<()> {
    let mut unique = HashSet::new();
    for name in names {
        let allowed_non_seat_anchor =
            allow_anchor_names.contains(name) && !occupancy.is_real_seat(name);
        if !unique.insert(name)
            || (!anchors.contains(name)
                && !allowed_non_seat_anchor
                && occupancy.is_blocked(name, Some(facility), false))
        {
            assignment
                .construction_warnings
                .push(format!("{facility_label} duplicate {name}"));
            return Ok(());
        }
    }
    let ops = names.iter().map(|name| operator_of(name)).collect();
    assignment.set_room_with_efficiency(room_id.clone(), ops, efficiency);
    for name in names {
        let already_seated_here = occupancy
            .seat_of(name)
            .is_some_and(|seat| &seat.room_id == room_id);
        if !already_seated_here {
            occupancy.mark_seat(
                name.clone(),
                room_id.clone(),
                facility,
                SeatOrigin::PipelineFill,
            );
        }
    }
    Ok(())
}
