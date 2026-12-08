use std::collections::{BTreeMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind};
use crate::layout::orchestrate::AssignmentPlan;
use crate::layout::shift::AssignShiftMode;
use crate::layout::{OccupancyState, RoomId, SeatOrigin};
use crate::operbox::OperBox;
use crate::pool::{
    build_control_pool_with_fillers, build_manufacture_pool, build_power_pool_with_fillers,
    build_trade_pool, ControlPool, PowerPool, TradePool,
};
use crate::skill_table::SkillTable;

use super::super::run::AssignmentRun;
use super::super::{inject_search_anchor_pool_entries, tag_pool_from_plan, AssignBaseOptions};
use super::peak_control::{dynamic_producer_candidates, PreparedPeakControlCandidate};
use super::peak_prefix::forbid_same_room_pairs;

pub(in crate::layout::assign) struct SharedShiftPools {
    pub(super) control_pool: ControlPool,
    pub(super) trade_pool: TradePool,
    pub(super) manu_pool: crate::pool::ManuPool,
    pub(super) power_pool: PowerPool,
    pub(super) gold_lines: u32,
    pub(super) forbid_same_room: Vec<(String, String)>,
    pub(super) dynamic_producers: Option<Vec<String>>,
    pub(super) offices: Option<Vec<crate::layout::AssignedOperator>>,
}

#[derive(Default)]
pub(in crate::layout::assign) struct PeakControlPrepareCache {
    pub(super) entries: Vec<(
        PeakControlCacheKey,
        BTreeMap<usize, Vec<CachedPreparedControl>>,
    )>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TradeRoomCacheSummary {
    free_slots: u8,
    member_count: u8,
    tags: Vec<(String, u8)>,
}

#[derive(PartialEq, Eq)]
pub(super) struct PeakControlCacheKey {
    support_combinations_enable: bool,
    producer_layout_bytes: Vec<u8>,
    non_trade_rooms: Vec<(String, Vec<(String, u8, Option<u8>)>)>,
    trade_room_summaries: Vec<TradeRoomCacheSummary>,
    blocking_all: Vec<String>,
    control_branch_disabled: Vec<String>,
    control_exclusions: Vec<String>,
    deferred_monster_provider_active: bool,
}

#[derive(Clone)]
pub(super) struct CachedPreparedControl {
    pub(super) nomination: Option<super::super::office_control::Nomination>,
    pub(super) control_rooms: Vec<(RoomId, Vec<crate::layout::AssignedOperator>)>,
    pub(super) added_control_seats: Vec<String>,
    pub(super) control_skillless_fallback_names: Vec<String>,
    pub(super) peak_control_dynamic_set: Option<(HashSet<String>, HashSet<String>)>,
    pub(super) peak_control_saileach_best_office_pct: Option<f64>,
    pub(super) policy_upper_bound: f64,
    pub(super) stable_order: usize,
    pub(super) optional_precision: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_shared_shift_pools(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    plan: &AssignmentPlan,
    control_operators: &[crate::layout::AssignedOperator],
) -> Result<SharedShiftPools> {
    let mut control_pool = build_control_pool_with_fillers(operbox, instances, table)?;
    let effective_mood = options.effective_mood()?;
    crate::pool::admit_control_roster_with_model(
        &mut control_pool,
        options.control_work_hours,
        effective_mood,
        &control_operators.iter().map(|op| op.name.clone()).collect(),
        options.mood_model.as_deref(),
    )?;
    let mut trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let mut manu_pool =
        build_manufacture_pool(&operbox.manufacture_roster(instances), instances, table)?;
    let mut power_pool = build_power_pool_with_fillers(operbox, instances, table)?;
    tag_pool_from_plan(plan, &mut control_pool);
    tag_pool_from_plan(plan, &mut trade_pool);
    tag_pool_from_plan(plan, &mut manu_pool);
    tag_pool_from_plan(plan, &mut power_pool);
    inject_search_anchor_pool_entries(
        plan,
        operbox,
        instances,
        table,
        &mut trade_pool,
        &mut manu_pool,
    );
    let gold_lines = blueprint.gold_manu_line_count();
    let forbid_same_room = forbid_same_room_pairs(plan);
    let (dynamic_producers, offices) = if mode == AssignShiftMode::Peak && !options.auto_rotation {
        let dynamic_producers =
            dynamic_producer_candidates(&control_pool, &trade_pool, &manu_pool, table)?;
        if dynamic_producers.len() >= usize::BITS as usize {
            return Err(Error::msg(
                "too many deferred producer presence combinations",
            ));
        }
        let offices = if !blueprint.rooms_of(FacilityKind::Office).is_empty() {
            super::super::office_control::office_roster(operbox, plan)
        } else {
            Vec::new()
        };
        (Some(dynamic_producers), Some(offices))
    } else {
        (None, None)
    };
    Ok(SharedShiftPools {
        control_pool,
        trade_pool,
        manu_pool,
        power_pool,
        gold_lines,
        forbid_same_room,
        dynamic_producers,
        offices,
    })
}

pub(super) fn build_peak_control_cache_key(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    producer_layout: &crate::layout::LayoutContext,
    occupancy: &OccupancyState,
    control_exclusions: &HashSet<String>,
    deferred_monster_provider_active: bool,
    support_combinations_enable: bool,
) -> Result<PeakControlCacheKey> {
    let producer_layout_bytes = crate::search::memo::encode_deterministic_layout(producer_layout)?;
    let mut non_trade_rooms: Vec<_> = assignment
        .iter_rooms()
        .filter(|room| {
            blueprint
                .room(&room.room_id)
                .is_none_or(|bp| bp.kind != FacilityKind::TradePost)
        })
        .map(|room| {
            let ops = room
                .operators
                .iter()
                .map(|op| (op.name.clone(), op.elite, op.work_mood))
                .collect::<Vec<_>>();
            (room.room_id.0.clone(), ops)
        })
        .collect();
    non_trade_rooms.sort_by(|a, b| a.0.cmp(&b.0));
    let mut trade_room_summaries: Vec<TradeRoomCacheSummary> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::TradePost)
        .map(|room| {
            let operators = assignment.operators_in(&room.id);
            let member_count = operators.len().min(usize::from(u8::MAX)) as u8;
            let free_slots = room
                .operator_capacity()
                .saturating_sub(operators.len())
                .min(usize::from(u8::MAX)) as u8;
            let mut counts = BTreeMap::<String, u8>::new();
            for operator in operators {
                let mut seen = HashSet::new();
                for tag in instances.tags_for(&operator.name, operator.tier()) {
                    if seen.insert(tag.clone()) {
                        *counts.entry(tag).or_insert(0) += 1;
                    }
                }
            }
            TradeRoomCacheSummary {
                free_slots,
                member_count,
                tags: counts.into_iter().collect(),
            }
        })
        .collect();
    trade_room_summaries.sort();
    let mut blocking_all: Vec<_> = occupancy.project_blocking_names(None).into_iter().collect();
    blocking_all.sort();
    let mut control_branch_disabled: Vec<_> = occupancy
        .project_blocking_names(Some(FacilityKind::ControlCenter))
        .into_iter()
        .collect();
    control_branch_disabled.sort();
    let mut exclusions_sorted: Vec<_> = control_exclusions.iter().cloned().collect();
    exclusions_sorted.sort();
    Ok(PeakControlCacheKey {
        support_combinations_enable,
        producer_layout_bytes,
        non_trade_rooms,
        trade_room_summaries,
        blocking_all,
        control_branch_disabled,
        control_exclusions: exclusions_sorted,
        deferred_monster_provider_active,
    })
}

pub(super) fn restore_cached_peak_control_groups<'a>(
    run: &AssignmentRun<'a>,
    control_exclusions: &HashSet<String>,
    cached_groups: &BTreeMap<usize, Vec<CachedPreparedControl>>,
) -> BTreeMap<usize, Vec<PreparedPeakControlCandidate<'a>>> {
    cached_groups
        .iter()
        .map(|(&group_key, items)| {
            let restored = items
                .iter()
                .map(|cached| {
                    let mut trial = run.clone();
                    for (room_id, ops) in &cached.control_rooms {
                        trial
                            .state
                            .assignment
                            .set_room(room_id.clone(), ops.clone());
                    }
                    for name in &cached.added_control_seats {
                        if !trial.state.occupancy.is_real_seat(name) {
                            let room_id = cached
                                .control_rooms
                                .iter()
                                .find(|(_, ops)| ops.iter().any(|op| op.name == *name))
                                .map(|(room_id, _)| room_id.clone())
                                .unwrap_or_else(|| RoomId::from("control"));
                            trial.state.occupancy.mark_seat(
                                name.clone(),
                                room_id,
                                FacilityKind::ControlCenter,
                                SeatOrigin::PipelineFill,
                            );
                        }
                    }
                    if let Some((_, dynamic_excluded)) = &cached.peak_control_dynamic_set {
                        trial.state.occupancy.replace_facility_branch_disabled(
                            FacilityKind::ControlCenter,
                            control_exclusions
                                .iter()
                                .chain(dynamic_excluded.iter())
                                .cloned(),
                        );
                    } else {
                        trial.state.occupancy.replace_facility_branch_disabled(
                            FacilityKind::ControlCenter,
                            control_exclusions.iter().cloned(),
                        );
                    }
                    trial
                        .state
                        .assignment
                        .note_facts
                        .control_skillless_fallback_names =
                        cached.control_skillless_fallback_names.clone();
                    trial.state.peak_control_dynamic_set = cached.peak_control_dynamic_set.clone();
                    trial.state.peak_control_saileach_best_office_pct =
                        cached.peak_control_saileach_best_office_pct;
                    trial.state.nomination = cached.nomination.clone();
                    trial.mark_production_dirty();
                    PreparedPeakControlCandidate {
                        run: trial,
                        policy_upper_bound: cached.policy_upper_bound,
                        stable_order: cached.stable_order,
                        optional_precision: cached.optional_precision,
                    }
                })
                .collect();
            (group_key, restored)
        })
        .collect()
}

pub(super) fn build_cached_peak_control_groups(
    blueprint: &BaseBlueprint,
    base_occupancy: &OccupancyState,
    built_groups: &BTreeMap<usize, Vec<PreparedPeakControlCandidate<'_>>>,
) -> BTreeMap<usize, Vec<CachedPreparedControl>> {
    built_groups
        .iter()
        .map(|(&group_key, items)| {
            let cached_items = items
                .iter()
                .map(|candidate| {
                    let control_rooms: Vec<(RoomId, Vec<crate::layout::AssignedOperator>)> =
                        blueprint
                            .rooms_of(FacilityKind::ControlCenter)
                            .into_iter()
                            .map(|room| {
                                (
                                    room.id.clone(),
                                    candidate
                                        .run
                                        .state
                                        .assignment
                                        .operators_in(&room.id)
                                        .to_vec(),
                                )
                            })
                            .collect();
                    let mut added_control_seats: Vec<String> = control_rooms
                        .iter()
                        .flat_map(|(_, ops)| ops.iter().map(|op| op.name.clone()))
                        .filter(|name| !base_occupancy.is_real_seat(name))
                        .collect();
                    added_control_seats.sort();
                    added_control_seats.dedup();
                    CachedPreparedControl {
                        nomination: candidate.run.state.nomination.clone(),
                        control_rooms,
                        added_control_seats,
                        control_skillless_fallback_names: candidate
                            .run
                            .state
                            .assignment
                            .note_facts
                            .control_skillless_fallback_names
                            .clone(),
                        peak_control_dynamic_set: candidate
                            .run
                            .state
                            .peak_control_dynamic_set
                            .clone(),
                        peak_control_saileach_best_office_pct: candidate
                            .run
                            .state
                            .peak_control_saileach_best_office_pct,
                        policy_upper_bound: candidate.policy_upper_bound,
                        stable_order: candidate.stable_order,
                        optional_precision: candidate.optional_precision,
                    }
                })
                .collect();
            (group_key, cached_items)
        })
        .collect()
}
