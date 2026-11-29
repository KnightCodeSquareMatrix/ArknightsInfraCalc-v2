use std::collections::{BTreeMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind};
use crate::layout::orchestrate::AssignmentPlan;
use crate::layout::shift::AssignShiftMode;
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
    producer_layout_bytes: Vec<u8>,
    non_trade_rooms: Vec<(String, Vec<(String, u8, Option<u8>)>)>,
    trade_room_summaries: Vec<TradeRoomCacheSummary>,
    used: Vec<String>,
    control_exclusions: Vec<String>,
    deferred_monster_provider_active: bool,
}

#[derive(Clone)]
pub(super) struct CachedPreparedControl {
    pub(super) nomination: Option<super::super::office_control::Nomination>,
    pub(super) control_rooms: Vec<(crate::layout::RoomId, Vec<crate::layout::AssignedOperator>)>,
    pub(super) added_used: Vec<String>,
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
    let control_operbox;
    let control_source = if options.auto_rotation {
        control_operbox = crate::pool::auto_rotation_control_roster(operbox, instances, table)?;
        &control_operbox
    } else {
        operbox
    };
    let mut control_pool = build_control_pool_with_fillers(control_source, instances, table)?;
    crate::pool::admit_control_roster(
        &mut control_pool,
        options.control_work_hours,
        options.mood,
        &control_operators.iter().map(|op| op.name.clone()).collect(),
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
    used: &HashSet<String>,
    control_exclusions: &HashSet<String>,
    deferred_monster_provider_active: bool,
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
    let mut used_sorted: Vec<_> = used.iter().cloned().collect();
    used_sorted.sort();
    let mut exclusions_sorted: Vec<_> = control_exclusions.iter().cloned().collect();
    exclusions_sorted.sort();
    Ok(PeakControlCacheKey {
        producer_layout_bytes,
        non_trade_rooms,
        trade_room_summaries,
        used: used_sorted,
        control_exclusions: exclusions_sorted,
        deferred_monster_provider_active,
    })
}

pub(super) fn restore_cached_peak_control_groups<'a>(
    run: &AssignmentRun<'a>,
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
                        trial.assignment.set_room(room_id.clone(), ops.clone());
                    }
                    trial.used.extend(cached.added_used.iter().cloned());
                    trial.assignment.note_facts.control_skillless_fallback_names =
                        cached.control_skillless_fallback_names.clone();
                    trial.peak_control_dynamic_set = cached.peak_control_dynamic_set.clone();
                    trial.peak_control_saileach_best_office_pct =
                        cached.peak_control_saileach_best_office_pct;
                    PreparedPeakControlCandidate {
                        nomination: cached.nomination.clone(),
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
    base_used: &HashSet<String>,
    built_groups: &BTreeMap<usize, Vec<PreparedPeakControlCandidate<'_>>>,
) -> BTreeMap<usize, Vec<CachedPreparedControl>> {
    built_groups
        .iter()
        .map(|(&group_key, items)| {
            let cached_items = items
                .iter()
                .map(|candidate| {
                    let control_rooms = blueprint
                        .rooms_of(FacilityKind::ControlCenter)
                        .into_iter()
                        .map(|room| {
                            (
                                room.id.clone(),
                                candidate.run.assignment.operators_in(&room.id).to_vec(),
                            )
                        })
                        .collect();
                    let added_used = candidate.run.used.difference(base_used).cloned().collect();
                    CachedPreparedControl {
                        nomination: candidate.nomination.clone(),
                        control_rooms,
                        added_used,
                        control_skillless_fallback_names: candidate
                            .run
                            .assignment
                            .note_facts
                            .control_skillless_fallback_names
                            .clone(),
                        peak_control_dynamic_set: candidate.run.peak_control_dynamic_set.clone(),
                        peak_control_saileach_best_office_pct: candidate
                            .run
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
