use std::collections::HashSet;

use crate::error::Result;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::context::LayoutContext;
use crate::layout::{OccupancyState, SeatOrigin};
use crate::pool::{try_filter_standalone, PowerPool};
use crate::search::{search_power_assignment, PowerSearchOptions};
use crate::skill_table::SkillTable;

use super::commit::power_efficiency_snapshot;
use super::AssignBaseOptions;

/// 填满蓝图全部空发电站（每站 1 人、贪心取可用最优）；跨班复用，受 `used` 约束。
pub fn assign_power_stations(
    blueprint: &BaseBlueprint,
    pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    let room_ids: Vec<RoomId> = blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == FacilityKind::PowerPlant)
        .map(|r| r.id.clone())
        .collect();
    assign_power_rooms(
        blueprint, pool, table, layout, options, &room_ids, assignment, used,
    )
}

/// 填满指定发电站（每站 1 人、贪心取可用最优）；供三队轮换按半区分配。
#[allow(clippy::too_many_arguments)]
pub fn assign_power_rooms(
    blueprint: &BaseBlueprint,
    pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    assign_power_rooms_with_instances(
        blueprint, pool, table, layout, options, rooms, assignment, used, None,
    )
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub(super) fn assign_power_stations_with_occupancy(
    blueprint: &BaseBlueprint,
    pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    instances: &crate::instances::OperatorInstances,
) -> Result<()> {
    let rooms: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::PowerPlant)
        .map(|room| room.id.clone())
        .collect();
    fill_power_rooms(
        blueprint,
        pool,
        table,
        layout,
        options,
        &rooms,
        assignment,
        occupancy,
        Some(instances),
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_power_rooms_with_instances(
    blueprint: &BaseBlueprint,
    pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    instances: Option<&crate::instances::OperatorInstances>,
) -> Result<()> {
    let has_empty_power_room = blueprint
        .rooms
        .iter()
        .any(|r| r.kind == FacilityKind::PowerPlant)
        && rooms.iter().any(|room_id| {
            blueprint
                .room(room_id)
                .is_some_and(|r| r.kind == FacilityKind::PowerPlant)
                && assignment.operators_in(room_id).is_empty()
        });
    if !has_empty_power_room {
        return Ok(());
    }
    let mut occupancy = OccupancyState::from_legacy_used(blueprint, assignment, used);
    assign_power_rooms_with_occupancy(
        blueprint,
        pool,
        table,
        layout,
        options,
        rooms,
        assignment,
        &mut occupancy,
        instances,
    )?;
    occupancy.sync_legacy_used(Some(FacilityKind::PowerPlant), used);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_power_rooms_with_occupancy(
    blueprint: &BaseBlueprint,
    pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    instances: Option<&crate::instances::OperatorInstances>,
) -> Result<()> {
    fill_power_rooms(
        blueprint, pool, table, layout, options, rooms, assignment, occupancy, instances, true,
    )
}

#[allow(clippy::too_many_arguments)]
fn fill_power_rooms(
    blueprint: &BaseBlueprint,
    pool: &PowerPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    rooms: &[RoomId],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    instances: Option<&crate::instances::OperatorInstances>,
    fill_unskilled: bool,
) -> Result<()> {
    let total_stations = blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == FacilityKind::PowerPlant)
        .count();
    if total_stations == 0 || rooms.is_empty() {
        return Ok(());
    }

    let effective_mood = options.effective_mood()?;
    let power_opts = PowerSearchOptions {
        station_count: total_stations.min(255) as u8,
        mood: effective_mood,
        shift_hours: options.shift_hours,
        layout: layout.clone(),
        cancel: options.cancel.clone(),
    };

    let empty_rooms: Vec<RoomId> = rooms
        .iter()
        .filter(|room_id| {
            blueprint
                .room(room_id)
                .is_some_and(|r| r.kind == FacilityKind::PowerPlant)
                && assignment.operators_in(room_id).is_empty()
        })
        .cloned()
        .collect();
    if empty_rooms.is_empty() {
        return Ok(());
    }

    let query = occupancy.query_for_room(Some(FacilityKind::PowerPlant));
    let full_pool = PowerPool {
        entries: pool
            .entries
            .iter()
            .filter(|entry| !entry.buff_ids.is_empty() && !query.is_blocked(&entry.name))
            .cloned()
            .collect(),
        skipped: pool.skipped.clone(),
    };
    let sub = try_filter_standalone(&full_pool, FacilityKind::PowerPlant, empty_rooms.len());
    let sub = if sub.entries.len() < empty_rooms.len() {
        full_pool
    } else {
        sub
    };
    let mut opts = power_opts;
    opts.station_count = empty_rooms.len().min(255) as u8;
    let report = search_power_assignment(&sub, table, &opts)?;
    let mut placed_count = 0usize;
    for (room_id, station) in empty_rooms.iter().zip(report.assignments.iter()) {
        if options.auto_rotation
            && station
                .hit
                .breakdown
                .skill_efficiency
                .try_add(station.hit.breakdown.ramp_efficiency)?
                <= crate::Efficiency::ZERO
        {
            continue;
        }
        let op = pool
            .entry(&station.hit.name)
            .map(|e| AssignedOperator::from_progress(&station.hit.name, e.progress))
            .unwrap_or_else(|| AssignedOperator::new(&station.hit.name, 0));
        if occupancy.is_blocked(&station.hit.name, Some(FacilityKind::PowerPlant), false) {
            assignment.construction_warnings.push(format!(
                "power {}: duplicate {}",
                room_id.0, station.hit.name
            ));
            continue;
        }
        assignment.set_room_with_efficiency(
            room_id.clone(),
            vec![op],
            Some(power_efficiency_snapshot(&station.hit)),
        );
        occupancy.mark_seat(
            station.hit.name.clone(),
            room_id.clone(),
            FacilityKind::PowerPlant,
            SeatOrigin::PipelineFill,
        );
        placed_count += 1;
    }
    if fill_unskilled && !options.auto_rotation && placed_count < empty_rooms.len() {
        let mut fillers: Vec<_> = pool
            .entries
            .iter()
            .filter(|entry| entry.buff_ids.is_empty())
            .collect();
        // Preserve scarce trade/manufacture skills while filling an unskilled power seat.
        fillers.sort_by_key(|entry| {
            let productive = instances.is_some_and(|instances| {
                let tier = crate::tier::PromotionTier::from_progress(entry.progress);
                !instances
                    .resolve_trade_buff_ids(&entry.name, tier)
                    .is_empty()
                    || !instances
                        .resolve_manufacture_buff_ids(&entry.name, tier)
                        .is_empty()
            });
            (productive, entry.name.as_str())
        });
        for room_id in empty_rooms.iter().skip(report.assignments.len()) {
            for entry in &fillers {
                if occupancy.is_blocked(&entry.name, Some(FacilityKind::PowerPlant), false) {
                    continue;
                }
                let op = AssignedOperator::from_progress(&entry.name, entry.progress);
                // Settlement reads the final assignment, including empty power buff IDs.
                assignment.set_room(room_id.clone(), vec![op]);
                occupancy.mark_seat(
                    entry.name.clone(),
                    room_id.clone(),
                    FacilityKind::PowerPlant,
                    SeatOrigin::PipelineFill,
                );
                break;
            }
        }
    }
    Ok(())
}
