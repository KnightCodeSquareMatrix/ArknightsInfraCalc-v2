//! 单班填房流水线主体（ADR 0001 决策 A）。
//!
//! 阶段顺序与 resolve 时机的唯一事实源。facade（`assign.rs`）只负责构建
//! `skip_system_ids` 与 `build_plan`，随后委托给本模块。
//! Peak 普通模式会从同一 execute seed 比较普通中枢与可选动态 producer 的完整生产前缀；
//! 自动模式不搜索 producer 组合，只用一次公共生产填充。每个贸易站在前站提交后重新
//! resolve，制造只消费选中的前缀。

use std::collections::{BTreeMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomProduct};
use crate::layout::orchestrate::{execute_plan, AssignmentPlan};
use crate::layout::shift::AssignShiftMode;
use crate::operbox::OperBox;
use crate::pool::{
    add_owned_jie_market_to_trade_pool, build_control_pool_with_fillers, build_manufacture_pool,
    build_power_pool_with_fillers, build_trade_pool, karlan_precision_active, ControlPool,
    PowerPool, TradePool,
};
use crate::scoring::{evaluate_trade_manufacture_weighted_efficiency, ScoringPolicyId};
use crate::search::{
    control_entry_deferred_trade_tags, control_inject_policy_sort_key_for_assignment,
    control_inject_policy_sort_key_upper_bound, ManuSearchHit, TradeSearchHit,
};
use crate::skill_table::SkillTable;

use super::commit::{commit_manu_room, commit_trade_room, manu_hit_names, trade_hit_names};
use super::control_fill::{
    assign_control_matching_dynamic_set_with_saileach, assign_control_with_saileach,
};
use super::manufacture_fill::{
    assign_manufacture_lines, manu_options, manufacture_candidate_pool_for_demand,
    pick_capacity_manu_hit, pick_manu_hit, refresh_manufacture_efficiency_snapshots,
};
use super::power_fill::assign_power_stations_with_instances as assign_power_stations;
use super::producer_fill::{
    assign_dorm_producers, cleanup_unused_sphinx_urrbian_dorm_anchor, place_system_producers,
};
use super::run::{AssignmentRun, StageTimer};
use super::trade_fill::{
    assign_trade_remainder, assign_trade_remainder_with_plan_anchors, pick_trade_meta_then_plain,
    refresh_trade_efficiency_snapshots, take_next_trade_room, trade_order_from_room,
};
use super::{
    inject_search_anchor_pool_entries, refresh_production_efficiency_snapshots, tag_pool_from_plan,
    AssignBaseOptions,
};

const SPHINX_NAME: &str = "深巡";
const ULPIANUS_NAME: &str = "乌尔比安";
const MONHUN_CONTROL_PAIR: [&str; 2] = ["火龙S黑角", "麒麟R夜刀"];
const MATATABI_CONSUMER_NAME: &str = "泰拉大陆调查团";
const MONHUN_CONTROL_SYSTEM_IDS: [&str; 2] =
    ["snhunt_monhun_control", "snhunt_monhun_control_factory"];
const MONHUN_PAIR_SYSTEM_ID: &str = "snhunt_monhun_control_pair";
/// 唯一需要贸易/制造跨设施归属比较的干员（能力影子候选适用域，用户裁决 2026-09-01）。
const SHADOW_TRADE_MANUFACTURE_OPERATOR: &str = "夜烟";

pub(super) struct SharedShiftPools {
    control_pool: ControlPool,
    trade_pool: TradePool,
    manu_pool: crate::pool::ManuPool,
    power_pool: PowerPool,
    gold_lines: u32,
    forbid_same_room: Vec<(String, String)>,
    dynamic_producers: Option<Vec<String>>,
    offices: Option<Vec<crate::layout::AssignedOperator>>,
}

#[derive(Default)]
pub(super) struct PeakControlPrepareCache {
    entries: Vec<(
        PeakControlCacheKey,
        BTreeMap<usize, Vec<CachedPreparedControl>>,
    )>,
}

#[derive(PartialEq, Eq)]
struct PeakControlCacheKey {
    producer_layout_bytes: Vec<u8>,
    non_trade_rooms: Vec<(String, Vec<(String, u8, Option<u8>)>)>,
    trade_room_tag_multisets: Vec<Vec<(String, u8)>>,
    used: Vec<String>,
    control_exclusions: Vec<String>,
    deferred_monster_provider_active: bool,
}

#[derive(Clone)]
struct CachedPreparedControl {
    nomination: Option<super::office_control::Nomination>,
    control_rooms: Vec<(crate::layout::RoomId, Vec<crate::layout::AssignedOperator>)>,
    added_used: Vec<String>,
    control_skillless_fallback_names: Vec<String>,
    peak_control_dynamic_set: Option<(HashSet<String>, HashSet<String>)>,
    peak_control_saileach_best_office_pct: Option<f64>,
    policy_upper_bound: f64,
    stable_order: usize,
    optional_precision: bool,
}

#[allow(clippy::too_many_arguments)]
fn build_shared_shift_pools(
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
            super::office_control::office_roster(operbox, plan)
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

fn build_peak_control_cache_key(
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
    let mut trade_room_tag_multisets: Vec<Vec<(String, u8)>> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::TradePost)
        .map(|room| {
            let mut counts = BTreeMap::<String, u8>::new();
            for operator in assignment.operators_in(&room.id) {
                let mut seen = HashSet::new();
                for tag in instances.tags_for(&operator.name, operator.tier()) {
                    if seen.insert(tag.clone()) {
                        *counts.entry(tag).or_insert(0) += 1;
                    }
                }
            }
            counts.into_iter().collect()
        })
        .collect();
    trade_room_tag_multisets.sort();
    let mut used_sorted: Vec<_> = used.iter().cloned().collect();
    used_sorted.sort();
    let mut exclusions_sorted: Vec<_> = control_exclusions.iter().cloned().collect();
    exclusions_sorted.sort();
    Ok(PeakControlCacheKey {
        producer_layout_bytes,
        non_trade_rooms,
        trade_room_tag_multisets,
        used: used_sorted,
        control_exclusions: exclusions_sorted,
        deferred_monster_provider_active,
    })
}

/// 执行单班填房流水线，返回最终编制。
///
/// `plan` 已由调用方通过 `build_plan` 构造（含 trade core registry skip 规则）。
#[allow(clippy::too_many_arguments)]
pub(super) fn run_shift_pipeline_with_shared(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    plan: &AssignmentPlan,
    shared_pools: &mut Option<SharedShiftPools>,
    peak_control_cache: &mut PeakControlPrepareCache,
) -> Result<(
    BaseAssignment,
    Option<crate::layout::system::RegistrySystemClaim>,
    bool,
)> {
    run_shift_pipeline_with_producer_pruning(
        blueprint,
        operbox,
        instances,
        table,
        options,
        mode,
        seed,
        plan,
        true,
        shared_pools,
        peak_control_cache,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_shift_pipeline_with_producer_pruning(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    plan: &AssignmentPlan,
    enable_producer_pruning: bool,
    shared_pools: &mut Option<SharedShiftPools>,
    peak_control_cache: &mut PeakControlPrepareCache,
) -> Result<(
    BaseAssignment,
    Option<crate::layout::system::RegistrySystemClaim>,
    bool,
)> {
    let observe_control =
        std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1");
    macro_rules! observe {
        ($($arg:tt)*) => {
            if observe_control {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "[INFRA-CONTROL-OBSERVE] {}",
                    format_args!($($arg)*)
                );
            }
        };
    }
    if observe_control {
        let mut roster: Vec<_> = operbox.roster().names().cloned().collect();
        roster.sort();
        let mut pins: Vec<_> = seed
            .control_operators()
            .into_iter()
            .map(|op| op.name)
            .collect();
        pins.sort();
        observe!("pipeline mode={mode:?} shift_hours={} control_work_hours={:?} control_room_capacity={:?} operbox_size={} operbox_identity={:?} seed_control_pins={pins:?}",
            options.shift_hours,
            options.control_work_hours,
            blueprint.rooms.iter().find(|room| room.kind == FacilityKind::ControlCenter).map(|room| room.operator_capacity()),
            roster.len(),
            roster);
        for claim in &plan.registry_claims {
            observe!(
                "plan_claim id={} bind_all={} on_shifts={} off_shifts={} control_allowed={:?} slots={:?}",
                claim.system_id,
                claim.bind_all,
                claim.on_shifts,
                claim.off_shifts,
                claim.control_allowed_operators,
                claim
                    .slots
                    .iter()
                    .filter(|slot| slot.facility == FacilityKind::ControlCenter)
                    .map(|slot| (
                        &slot.room_id,
                        slot.fill,
                        slot.required_count,
                        slot.operators
                            .iter()
                            .map(|op| op.name.as_str())
                            .collect::<Vec<_>>()
                    ))
                    .collect::<Vec<_>>()
            );
        }
        observe!(
            "plan_control_requirements={:?} control_exclusions={:?} control_pins={:?}",
            plan.control_candidate_requirements,
            plan.control_exclusions,
            seed.control_operators()
                .iter()
                .map(|op| op.name.as_str())
                .collect::<Vec<_>>()
        );
    }
    let enable_producer_pruning =
        producer_pruning_enabled(enable_producer_pruning, options.dynamic_producer_policy);
    let mut timer = StageTimer::new("单班");

    // 编排落位（execute_plan：fixed/anchor core → assignment + used）。
    let executed = execute_plan(blueprint, operbox, table, plan, seed)?;
    let mut run = AssignmentRun::new(
        blueprint,
        operbox,
        instances,
        table,
        options,
        executed.assignment,
        executed.used,
    );
    activate_deferred_monster_provider(&mut run, plan)?;
    timer.mark("plan_execute");

    // 建池（中枢 / 贸易 / 制造 / 发电）+ tier 标注 + anchor 注入（跨变体复用）。
    let pools = match shared_pools.as_ref() {
        Some(pools) => pools,
        None => {
            let built = build_shared_shift_pools(
                blueprint,
                operbox,
                instances,
                table,
                options,
                mode,
                plan,
                &run.assignment.control_operators(),
            )?;
            shared_pools.insert(built)
        }
    };
    let control_pool = &pools.control_pool;
    let trade_pool = &pools.trade_pool;
    let manu_pool = &pools.manu_pool;
    let power_pool = &pools.power_pool;
    let control_exclusions = if options.auto_rotation {
        plan.control_exclusions.iter().cloned().collect()
    } else {
        super::office_control::control_exclusions(blueprint, &run.assignment, plan)
    };
    let gold_lines = pools.gold_lines;
    let forbid_same_room = &pools.forbid_same_room;
    timer.mark("pool_build");

    let symmetric_prunable;
    match mode {
        AssignShiftMode::Peak => {
            let optional_precision;
            let mut peak_office = None;
            let winner_used_trade_joint;
            if options.auto_rotation {
                optional_precision = false;
                // Plan controls are already in the assignment; only fill missing slots before
                // entering the single production fill shared with the ordinary prefix path.
                if run.assignment.control_operators().len() < 5 {
                    let producer_layout = run.resolve_snapshot(false)?;
                    let saileach_best_office_pct =
                        best_available_office_pct(&run, &producer_layout)?;
                    // Ordinary fill already keeps vacancies and diagnostics on no hit.
                    // Only dynamic presence masks can reject a trial.
                    fill_peak_control(
                        &mut run,
                        plan,
                        control_pool,
                        &producer_layout,
                        &control_exclusions,
                        None,
                        saileach_best_office_pct,
                        0,
                    )?;
                }
                timer.mark("peak_prepare_control");
                winner_used_trade_joint = finish_peak_trade_prefix(
                    &mut run,
                    plan,
                    control_pool,
                    &control_exclusions,
                    trade_pool,
                    power_pool,
                    gold_lines,
                )?;
                fill_peak_manufacture(&mut run, manu_pool, forbid_same_room)?;
            } else {
                let dynamic_producers = pools
                    .dynamic_producers
                    .as_deref()
                    .expect("peak non-auto pools include dynamic_producers");
                let all_dynamic: HashSet<_> = dynamic_producers.iter().cloned().collect();
                let joint = !blueprint.rooms_of(FacilityKind::Office).is_empty();
                let producer_layout = if joint {
                    crate::layout::resolve_control_input_layout(
                        blueprint,
                        &run.assignment,
                        instances,
                        table,
                        options.mood,
                        Some(run.durin_plan),
                    )?
                } else {
                    run.resolve_snapshot(false)?
                };
                let initial_control_names: HashSet<_> = run
                    .assignment
                    .control_operators()
                    .into_iter()
                    .map(|operator| operator.name)
                    .collect();
                let offices = pools
                    .offices
                    .as_deref()
                    .expect("peak non-auto pools include offices")
                    .to_vec();
                let han_bit = dynamic_producers
                    .iter()
                    .position(|n| n == "八幡海铃")
                    .map_or(0, |i| 1usize << i);
                let cache_key = build_peak_control_cache_key(
                    blueprint,
                    &run.assignment,
                    instances,
                    &producer_layout,
                    &run.used,
                    &control_exclusions,
                    run.deferred_monster_provider_active,
                )?;
                let groups: BTreeMap<usize, Vec<PreparedPeakControlCandidate<'_>>> = if let Some(
                    (_, cached_groups),
                ) =
                    peak_control_cache
                        .entries
                        .iter()
                        .find(|(key, _)| *key == cache_key)
                {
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
                                    trial.peak_control_dynamic_set =
                                        cached.peak_control_dynamic_set.clone();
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
                } else {
                    // Only the original dynamic-producer masks may reach production.
                    let mut built_groups = std::collections::BTreeMap::<
                        usize,
                        Vec<PreparedPeakControlCandidate<'_>>,
                    >::new();
                    for mask in 0..(1usize << dynamic_producers.len()) {
                        let required: HashSet<_> = dynamic_producers
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| mask & (1usize << index) != 0)
                            .map(|(_, producer)| producer.clone())
                            .collect();
                        let excluded: HashSet<_> =
                            all_dynamic.difference(&required).cloned().collect();
                        if observe_control {
                            let mut required_log: Vec<_> = required.iter().cloned().collect();
                            required_log.sort();
                            let mut excluded_log: Vec<_> = excluded.iter().cloned().collect();
                            excluded_log.sort();
                            observe!("producer_mask mask={mask} required={required_log:?} excluded={excluded_log:?}");
                        }
                        // Pins cannot be replaced by fill. Reject impossible masks before
                        // cloning the run, filtering the pool, or settling control candidates.
                        if !initial_control_names.is_disjoint(&excluded) {
                            observe!(
                                    "prepare_return_none mask={mask} reason=dynamic_fixed_prefix_conflict"
                                );
                            continue;
                        }
                        if initial_control_names.union(&required).count() > 5 {
                            observe!(
                                    "prepare_return_none mask={mask} reason=dynamic_required_over_capacity"
                                );
                            continue;
                        }
                        let candidate = if joint {
                            let all_excluded =
                                excluded.union(&control_exclusions).cloned().collect();
                            super::office_control::choose(
                                blueprint,
                                &run.assignment,
                                plan,
                                operbox,
                                control_pool,
                                instances,
                                table,
                                &producer_layout,
                                options,
                                &offices,
                                &run.used,
                                &required,
                                &all_excluded,
                                &plan.control_candidate_requirements,
                                false,
                                |a, r, o| {
                                    crate::layout::plan_admits_workplace_candidate(
                                        blueprint, plan, a, r, o,
                                    )
                                },
                            )?
                            .map(|choice| {
                                let mut trial = run.clone();
                                trial.assignment = choice.assignment;
                                trial.used = choice.used;
                                trial.peak_control_dynamic_set = Some((required, excluded));
                                let mut candidate = prepared_control(
                                    trial,
                                    &producer_layout,
                                    &initial_control_names,
                                    mask,
                                );
                                candidate.nomination = Some(choice.nomination);
                                candidate
                            })
                        } else {
                            prepare_peak_control_candidate(
                                &run,
                                plan,
                                control_pool,
                                &producer_layout,
                                &control_exclusions,
                                (&required, &excluded),
                                &initial_control_names,
                                None,
                                mask,
                            )?
                        };
                        if let Some(candidate) = candidate {
                            built_groups
                                .entry(if joint { mask & !han_bit } else { mask })
                                .or_default()
                                .push(candidate);
                        }
                    }
                    let cached_groups = built_groups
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
                                                candidate
                                                    .run
                                                    .assignment
                                                    .operators_in(&room.id)
                                                    .to_vec(),
                                            )
                                        })
                                        .collect();
                                    let added_used =
                                        candidate.run.used.difference(&run.used).cloned().collect();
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
                                        peak_control_dynamic_set: candidate
                                            .run
                                            .peak_control_dynamic_set
                                            .clone(),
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
                        .collect();
                    peak_control_cache.entries.push((cache_key, cached_groups));
                    built_groups
                };
                timer.mark("peak_prepare_control");
                let mut groups: Vec<_> = groups.into_values().collect();
                // A retry can change the control ledger. Its previous score is not
                // an upper bound. Never prune one side of a Siracusa comparison.
                let upper = |g: &[PreparedPeakControlCandidate<'_>]| {
                    g.iter()
                        .map(|p| {
                            if p.nomination.is_some() && p.run.deferred_monster_provider_active
                                || p.nomination.as_ref().is_some_and(|n| {
                                    n.operator
                                        .as_ref()
                                        .is_some_and(|o| !p.run.used.contains(&o.name))
                                })
                            {
                                f64::INFINITY
                            } else {
                                p.policy_upper_bound
                            }
                        })
                        .fold(f64::NEG_INFINITY, f64::max)
                };
                groups.sort_by(|a, b| {
                    upper(b)
                        .total_cmp(&upper(a))
                        .then_with(|| a[0].stable_order.cmp(&b[0].stable_order))
                });
                let mut best: Option<PeakPrefixCandidate<'_>> = None;
                for group in groups {
                    if should_prune_peak_candidate(
                        enable_producer_pruning,
                        best.as_ref().map(|c| c.policy_sort_key),
                        upper(&group),
                    ) {
                        continue;
                    }
                    let compare_actual = group.len() > 1;
                    let mut group_best: Option<([i64; 4], PeakPrefixCandidate<'_>)> = None;
                    for prepared in group {
                        let Some(candidate) = finish_peak_prefix_candidate(
                            prepared.run,
                            plan,
                            control_pool,
                            &control_exclusions,
                            trade_pool,
                            manu_pool,
                            power_pool,
                            gold_lines,
                            forbid_same_room,
                            prepared.stable_order,
                            prepared.optional_precision,
                            &offices,
                            prepared.nomination,
                        )?
                        else {
                            continue;
                        };
                        let key = if compare_actual {
                            completed_production_key(&candidate)?
                        } else {
                            [0; 4]
                        };
                        if group_best.as_ref().is_none_or(|(old, _)| key > *old) {
                            group_best = Some((key, candidate));
                        }
                    }
                    if let Some((_, candidate)) = group_best {
                        if best.as_ref().is_none_or(|old| {
                            candidate.policy_sort_key > old.policy_sort_key
                                || (candidate.policy_sort_key == old.policy_sort_key
                                    && candidate.stable_order < old.stable_order)
                        }) {
                            best = Some(candidate);
                        }
                    }
                }
                let best = match best {
                    Some(best) => best,
                    None => {
                        run.assignment.construction_warnings.push("control: no peak prefix satisfied the admitted Plan; ordinary vacancies retained".into());
                        finish_peak_prefix_candidate(
                            run,
                            plan,
                            control_pool,
                            &control_exclusions,
                            trade_pool,
                            manu_pool,
                            power_pool,
                            gold_lines,
                            forbid_same_room,
                            0,
                            false,
                            &offices,
                            None,
                        )?
                        .ok_or_else(|| {
                            Error::msg("ordinary prefix unexpectedly requires optional precision")
                        })?
                    }
                };
                observe!(
                    "peak_prefix_winner mask={} policy_sort_key={:?} control={:?}",
                    best.stable_order,
                    best.policy_sort_key,
                    best.run
                        .assignment
                        .control_operators()
                        .iter()
                        .map(|op| op.name.as_str())
                        .collect::<Vec<_>>()
                );
                optional_precision = best.optional_precision;
                winner_used_trade_joint = best.used_trade_joint;
                peak_office = best.nomination.map(|n| (n, offices));
                run = best.run;
            }
            // 只对最终 winner 做一次夜烟 trade/manufacture 归属比较；候选循环内不再
            // 为每个中枢候选重算整套生产填充。候选循环使用含喀兰杰市场的 trade_pool，
            // 这里的比较必须使用同一池，否则重填结果会与 winner 原结果漂移。
            let mut winner_trade_pool = trade_pool.clone();
            let winner_layout = run.resolve_snapshot(true)?;
            if karlan_precision_active(&winner_layout.global_inject) {
                add_owned_jie_market_to_trade_pool(
                    &mut winner_trade_pool,
                    run.operbox,
                    run.instances,
                    run.table,
                );
            }
            let mut shadow_applied = false;
            if let Some((assignment, used)) = apply_shadow_trade_manufacture_pair(
                &run,
                &winner_trade_pool,
                manu_pool,
                gold_lines,
                forbid_same_room,
            )? {
                if (!optional_precision
                    || !crate::response_dependency::karlan_precision_consumer_rooms(
                        blueprint,
                        &assignment,
                        instances,
                    )
                    .is_empty())
                    && preserves_deferred_monster_consumption(&run, &assignment)
                {
                    run.assignment = assignment;
                    run.used = used;
                    shadow_applied = true;
                }
            }
            symmetric_prunable =
                !options.auto_rotation && winner_used_trade_joint && !shadow_applied;
            if let Some((mut nomination, offices)) = peak_office {
                reconcile_peak_nomination(
                    &mut run,
                    plan,
                    control_pool,
                    &control_exclusions,
                    &offices,
                    &mut nomination,
                    false,
                )?;
                nomination.place(blueprint, &mut run.assignment);
                if let Some(op) = nomination.operator {
                    run.used.insert(op.name);
                }
            }
            timer.mark("peak_prefixes");
        }
    }

    refresh_manufacture_efficiency_snapshots(
        blueprint,
        &mut run.assignment,
        instances,
        table,
        options,
        Some(run.durin_plan),
    )?;
    run.assignment.sort_room_operators_stably();
    refresh_trade_efficiency_snapshots(
        blueprint,
        &mut run.assignment,
        instances,
        table,
        options,
        Some(run.durin_plan),
    )?;
    timer.mark("final_snapshot_refresh");

    assign_meeting_rooms(
        blueprint,
        operbox,
        instances,
        table,
        options,
        &mut run.assignment,
        &mut run.used,
    )?;
    timer.mark("meeting_fill");

    run.assignment.sort_room_operators_stably();
    timer.mark("stable_sort");

    timer.report();
    observe!(
        "pipeline_result control={:?}",
        run.assignment
            .control_operators()
            .iter()
            .map(|op| op.name.as_str())
            .collect::<Vec<_>>()
    );
    Ok((
        run.assignment,
        run.resolved_deferred_registry_claim,
        symmetric_prunable,
    ))
}

fn activate_deferred_monster_provider(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
) -> Result<()> {
    let Some(claim) = plan
        .deferred_registry_claims
        .iter()
        .find(|claim| MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()))
    else {
        return Ok(());
    };
    let required_control_slots = claim
        .slots
        .iter()
        .filter(|slot| slot.facility == FacilityKind::ControlCenter)
        .map(|slot| slot.operators.len())
        .sum::<usize>();
    if required_control_slots != MONHUN_CONTROL_PAIR.len()
        || run.assignment.control_operators().len() + required_control_slots > 5
    {
        return Ok(());
    }

    let mut trial = run.assignment.clone();
    let mut trial_used = run.used.clone();
    match crate::layout::system::apply_registry_system_claim(
        run.blueprint,
        claim,
        &mut trial,
        &mut trial_used,
    ) {
        Ok(()) => {
            run.assignment = trial;
            run.used = trial_used;
            run.deferred_monster_provider_active = true;
        }
        Err(Error::ScheduleQuality(_)) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn monster_pair_claim(
    claim: &crate::layout::system::RegistrySystemClaim,
) -> crate::layout::system::RegistrySystemClaim {
    let mut pair = claim.clone();
    pair.system_id = MONHUN_PAIR_SYSTEM_ID.to_string();
    pair.priority = pair.priority.saturating_sub(1);
    pair.slots
        .retain(|slot| slot.facility == FacilityKind::ControlCenter);
    pair
}

fn assignment_has_matatabi_consumption(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> bool {
    assignment
        .rooms_of_kind(blueprint, FacilityKind::TradePost)
        .any(|room| {
            room.operators
                .iter()
                .any(|operator| operator.name == MATATABI_CONSUMER_NAME)
        })
        || assignment
            .rooms_of_kind(blueprint, FacilityKind::Factory)
            .any(|room| {
                room.operators
                    .iter()
                    .any(|operator| operator.name == MATATABI_CONSUMER_NAME && operator.level >= 30)
            })
}

fn preserves_deferred_monster_consumption(
    run: &AssignmentRun<'_>,
    candidate: &BaseAssignment,
) -> bool {
    let resolved_three = run
        .resolved_deferred_registry_claim
        .as_ref()
        .is_some_and(|claim| MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()));
    !resolved_three || assignment_has_matatabi_consumption(run.blueprint, candidate)
}

fn try_commit_deferred_control_claim(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
    claim: Option<&crate::layout::system::RegistrySystemClaim>,
) -> Result<bool> {
    let mut trial = run.clone();
    let (mut required, excluded) = run.peak_control_dynamic_set.clone().unwrap_or_default();
    let mut protected = run.control_prefix_names.clone();
    protected.extend(required.iter().cloned());
    if let Some(claim) = claim {
        let claimed: Vec<_> = claim
            .slots
            .iter()
            .filter(|slot| {
                slot.facility == FacilityKind::ControlCenter
                    && slot.fill != crate::layout::system::SlotFillMode::Search
            })
            .flat_map(|slot| slot.operators.iter().cloned())
            .collect();
        let claimed_names: HashSet<_> = claimed
            .iter()
            .map(|operator| operator.name.clone())
            .collect();
        required.extend(claimed_names.iter().cloned());
        let mut control = trial.assignment.control_operators();
        for operator in claimed {
            if !control
                .iter()
                .any(|existing| existing.name == operator.name)
            {
                control.push(operator);
            }
        }
        let result = crate::control::solve_control(
            &crate::control::ControlRoomInput {
                operators: control
                    .iter()
                    .map(|operator| crate::control::ControlOperator {
                        name: operator.name.clone(),
                        elite: operator.elite,
                        buff_ids: run
                            .instances
                            .resolve_control_buff_ids(&operator.name, operator.tier()),
                        tags: run.instances.tags_for(&operator.name, operator.tier()),
                    })
                    .collect(),
                mood: run.options.mood,
                layout: trial.resolve_snapshot(true)?,
            },
            run.table,
        );
        let claimed_keys: HashSet<_> = result
            .effect_ledger
            .records()
            .iter()
            .filter(|record| claimed_names.contains(&record.source_operator))
            .map(|record| record.key)
            .collect();
        let released: HashSet<_> = result
            .effect_ledger
            .records()
            .iter()
            .filter(|record| {
                claimed_keys.contains(&record.key)
                    && !claimed_names.contains(&record.source_operator)
                    && !protected.contains(&record.source_operator)
            })
            .map(|record| record.source_operator.clone())
            .collect();
        trial
            .assignment
            .remove_operators_where(|room_id, operator| {
                room_id.0 == "control" && released.contains(&operator.name)
            });
        trial.used.retain(|name| !released.contains(name));
        // Control members enter through the common search as required sources;
        // appending them after ordinary fill would bypass EffectKey admission.
        let mut placements = claim.clone();
        placements
            .slots
            .retain(|slot| slot.facility != FacilityKind::ControlCenter);
        match crate::layout::system::apply_registry_system_claim(
            run.blueprint,
            &placements,
            &mut trial.assignment,
            &mut trial.used,
        ) {
            Ok(()) => {}
            Err(Error::ScheduleQuality(_)) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    let producer_layout = crate::layout::resolve_control_input_layout(
        run.blueprint,
        &trial.assignment,
        run.instances,
        run.table,
        run.options.mood,
        Some(run.durin_plan),
    )?;
    let saileach_required = required.contains("琴柳")
        || trial
            .assignment
            .control_operators()
            .iter()
            .any(|operator| operator.name == "琴柳")
        || plan
            .control_candidate_requirements
            .iter()
            .any(|requirement| {
                requirement.min_count > 0
                    && requirement.candidates.len() == 1
                    && requirement.candidates.iter().any(|name| name == "琴柳")
            });
    if !assign_control_matching_dynamic_set_with_saileach(
        &mut trial.assignment,
        control_pool,
        run.table,
        &producer_layout,
        run.options,
        &plan.control_candidate_requirements,
        &required,
        &excluded,
        control_exclusions,
        run.peak_control_saileach_best_office_pct,
        saileach_required,
        None,
        &mut trial.used,
    )? {
        return Ok(false);
    }
    let control = trial.assignment.control_operators();
    let capacity = run
        .blueprint
        .rooms
        .iter()
        .find(|room| room.kind == FacilityKind::ControlCenter)
        .map(|room| room.operator_capacity())
        .unwrap_or(0);
    if control.len() != capacity {
        return Ok(false);
    }
    trial.resolved_deferred_registry_claim = claim.cloned();
    *run = trial;
    Ok(true)
}

fn finalize_deferred_monster_claim(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
) -> Result<()> {
    if !run.deferred_monster_provider_active {
        return Ok(());
    }
    let Some(monster) = plan
        .deferred_registry_claims
        .iter()
        .find(|claim| MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()))
    else {
        return Ok(());
    };
    if assignment_has_matatabi_consumption(run.blueprint, &run.assignment) {
        run.resolved_deferred_registry_claim = Some(monster.clone());
        return Ok(());
    }

    run.assignment.remove_operators_where(|room_id, operator| {
        room_id.0 == "control" && MONHUN_CONTROL_PAIR.contains(&operator.name.as_str())
    });
    for name in MONHUN_CONTROL_PAIR {
        run.used.remove(name);
    }

    let fallback = plan
        .deferred_registry_claims
        .iter()
        .find(|claim| claim.system_id != monster.system_id);
    if let Some(fallback) = fallback {
        if try_commit_deferred_control_claim(
            run,
            plan,
            control_pool,
            control_exclusions,
            Some(fallback),
        )? {
            return Ok(());
        }
    }

    if try_commit_deferred_control_claim(run, plan, control_pool, control_exclusions, None)? {
        let control = run.assignment.control_operators();
        let pair_is_selected = MONHUN_CONTROL_PAIR
            .iter()
            .all(|name| control.iter().any(|operator| operator.name == *name));
        if pair_is_selected {
            run.resolved_deferred_registry_claim = Some(monster_pair_claim(monster));
        }
        return Ok(());
    }

    if !try_commit_deferred_control_claim(
        run,
        plan,
        control_pool,
        control_exclusions,
        Some(&monster_pair_claim(monster)),
    )? {
        run.assignment
            .construction_warnings
            .push("control: no legal fill after deferred monster withdrawal".into());
    }
    Ok(())
}

fn producer_pruning_enabled(requested: bool, policy: ScoringPolicyId) -> bool {
    requested && policy == ScoringPolicyId::ControlInjectRawSumV0
}

/// 夜烟 trade/manufacture 归属比较（能力影子候选适用域仅夜烟，用户裁决 2026-09-01）。
///
/// 只比较首个空贸易站与首个空制造站的实际 pick：仅当两侧都选中夜烟时，才构造
/// “夜烟进贸易”与“夜烟进制造”两条分支并结算完整分支；否则走普通贸易+制造填充。
/// Peak 的每个中枢候选在循环内已填满生产房，本函数从 clone 上清空生产房再探测，
/// 因此只对最终 winner 执行一次，候选循环内不产生重复重算。
#[allow(clippy::too_many_arguments)]
fn apply_shadow_trade_manufacture_pair(
    run: &AssignmentRun<'_>,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
) -> Result<Option<(BaseAssignment, HashSet<String>)>> {
    let frozen_factory_room = run
        .options
        .preclaimed_factory_room
        .as_ref()
        .map(|room_id| {
            let room = run.blueprint.room(room_id).ok_or_else(|| {
                Error::msg(format!(
                    "preclaimed factory room {} disappeared before the shadow trade/manufacture comparison",
                    room_id.0
                ))
            })?;
            if room.kind != FacilityKind::Factory {
                return Err(Error::msg(format!(
                    "preclaimed room {} is not a factory",
                    room_id.0
                )));
            }
            Ok(room_id)
        })
        .transpose()?;
    let mut assignment = run.assignment.clone();
    let mut used = run.used.clone();
    clear_production_rooms(
        run.blueprint,
        &mut assignment,
        &mut used,
        frozen_factory_room,
    );

    let Some((trade_room, manu_room, trade_hit, manu_hit)) =
        probe_shadow_pair(run, trade_pool, manu_pool, gold_lines, &assignment, &used)?
    else {
        return Ok(None);
    };

    let trade_first = shadow_trade_first_branch(
        run,
        trade_pool,
        manu_pool,
        gold_lines,
        forbid_same_room,
        &assignment,
        &used,
        &trade_room,
        &trade_hit,
    );
    let manu_first = shadow_manufacture_first_branch(
        run,
        trade_pool,
        manu_pool,
        gold_lines,
        forbid_same_room,
        &assignment,
        &used,
        &manu_room,
        &manu_hit,
    );

    let winner = match (trade_first, manu_first) {
        (Ok(trade), Ok(manu)) => {
            if trade.score_millis >= manu.score_millis {
                trade
            } else {
                manu
            }
        }
        (Ok(trade), Err(Error::NoCandidate(_))) => trade,
        (Err(Error::NoCandidate(_)), Ok(manu)) => manu,
        (Ok(_), Err(error)) | (Err(error), Ok(_)) => return Err(error),
        (Err(Error::NoCandidate(_)), Err(Error::NoCandidate(_))) => return Ok(None),
        (Err(error), Err(_)) => return Err(error),
    };
    Ok(Some((winner.assignment, winner.used)))
}

/// 首个空贸易站与首个空制造站的实际 pick 是否都选中夜烟（探测不提交占用）。
#[allow(clippy::too_many_arguments)]
fn probe_shadow_pair(
    run: &AssignmentRun<'_>,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    assignment: &BaseAssignment,
    used: &HashSet<String>,
) -> Result<
    Option<(
        crate::layout::blueprint::RoomBlueprint,
        crate::layout::blueprint::RoomBlueprint,
        TradeSearchHit,
        ManuSearchHit,
    )>,
> {
    if used.contains(SHADOW_TRADE_MANUFACTURE_OPERATOR)
        || trade_pool
            .entry(SHADOW_TRADE_MANUFACTURE_OPERATOR)
            .is_none()
        || manu_pool.entry(SHADOW_TRADE_MANUFACTURE_OPERATOR).is_none()
    {
        return Ok(None);
    }
    let Some((trade_room, manu_room)) =
        first_shadow_rooms(run.blueprint, assignment, trade_pool, used)
    else {
        return Ok(None);
    };
    let layout = if run.options.auto_rotation {
        crate::layout::resolve::resolve_layout_snapshot(
            run.blueprint,
            assignment,
            Some(run.instances),
            Some(run.table),
            run.options.mood,
            Some(run.durin_plan),
        )?
    } else {
        run.resolve_snapshot(true)?
    };
    let mut probe_used = used.clone();
    let trade_hit = pick_trade_meta_then_plain(
        trade_pool,
        run.table,
        &layout,
        gold_lines,
        run.options,
        trade_order_from_room(trade_room)?,
        trade_room.level,
        &mut probe_used,
        &[],
        false,
    )?;
    let trade_takes_night_smoke = trade_hit_names(&trade_hit)
        .iter()
        .any(|name| name == SHADOW_TRADE_MANUFACTURE_OPERATOR);
    if !trade_takes_night_smoke {
        return Ok(None);
    }
    let manu_hit = match pick_shadow_manufacture(
        run,
        manu_pool,
        &layout,
        room_recipe(manu_room)?,
        manu_room.level,
        used,
    ) {
        Ok(hit) => hit,
        Err(Error::NoCandidate(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let manu_takes_night_smoke = manu_hit_names(&manu_hit)
        .iter()
        .any(|name| name == SHADOW_TRADE_MANUFACTURE_OPERATOR);
    if !manu_takes_night_smoke {
        return Ok(None);
    }
    Ok(Some((
        trade_room.clone(),
        manu_room.clone(),
        trade_hit,
        manu_hit,
    )))
}

/// 从工作副本上清空全部贸易/制造房占用，并释放对应 `used` 条目。
/// Peak winner 已由候选循环填满生产房，先清空才能回到“首个空房对”边界。
fn clear_production_rooms(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    frozen_factory_room: Option<&crate::layout::RoomId>,
) {
    let filled: HashSet<String> = assignment
        .iter_rooms()
        .filter(|room| {
            frozen_factory_room.is_none_or(|frozen| room.room_id != *frozen)
                && blueprint.room(&room.room_id).is_some_and(|spec| {
                    matches!(spec.kind, FacilityKind::TradePost | FacilityKind::Factory)
                })
        })
        .flat_map(|room| room.operators.iter().map(|operator| operator.name.clone()))
        .collect();
    if filled.is_empty() {
        return;
    }
    assignment.remove_operators_where(|room_id, _| {
        frozen_factory_room.is_none_or(|frozen| room_id != frozen)
            && blueprint.room(room_id).is_some_and(|spec| {
                matches!(spec.kind, FacilityKind::TradePost | FacilityKind::Factory)
            })
    });
    used.retain(|name| !filled.contains(name));
}

/// 分支 A：夜烟进贸易（commit 首个空贸易站 pick），制造侧排除夜烟后正常填充。
#[allow(clippy::too_many_arguments)]
fn shadow_trade_first_branch(
    run: &AssignmentRun<'_>,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
    base_assignment: &BaseAssignment,
    base_used: &HashSet<String>,
    trade_room: &crate::layout::blueprint::RoomBlueprint,
    trade_hit: &TradeSearchHit,
) -> Result<ShadowBranch> {
    let mut assignment = base_assignment.clone();
    let mut used = base_used.clone();
    commit_trade_room(
        &mut assignment,
        &trade_room.id,
        trade_hit,
        trade_pool,
        &mut used,
    )?;
    fill_trade_remainder(run, trade_pool, gold_lines, &mut assignment, &mut used)?;
    cleanup_unused_sphinx_urrbian_dorm_anchor(run.blueprint, &mut assignment, &mut used);
    fill_manufacture_remainder(run, manu_pool, forbid_same_room, &mut assignment, &mut used)?;
    settle_shadow_branch(run, assignment, used)
}

/// 分支 B：夜烟进制造（commit 首个空制造站 pick），贸易侧排除夜烟后正常填充。
#[allow(clippy::too_many_arguments)]
fn shadow_manufacture_first_branch(
    run: &AssignmentRun<'_>,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
    base_assignment: &BaseAssignment,
    base_used: &HashSet<String>,
    manu_room: &crate::layout::blueprint::RoomBlueprint,
    manu_hit: &ManuSearchHit,
) -> Result<ShadowBranch> {
    let mut assignment = base_assignment.clone();
    let mut used = base_used.clone();
    commit_manu_room(
        &mut assignment,
        &manu_room.id,
        manu_hit,
        manu_pool,
        &mut used,
    )?;
    fill_trade_remainder(run, trade_pool, gold_lines, &mut assignment, &mut used)?;
    cleanup_unused_sphinx_urrbian_dorm_anchor(run.blueprint, &mut assignment, &mut used);
    fill_manufacture_remainder(run, manu_pool, forbid_same_room, &mut assignment, &mut used)?;
    settle_shadow_branch(run, assignment, used)
}

fn fill_trade_remainder(
    run: &AssignmentRun<'_>,
    trade_pool: &TradePool,
    gold_lines: u32,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    assign_trade_remainder(
        run.blueprint,
        trade_pool,
        run.table,
        run.instances,
        gold_lines,
        run.options,
        Some(run.durin_plan),
        assignment,
        used,
    )
}

fn fill_manufacture_remainder(
    run: &AssignmentRun<'_>,
    manu_pool: &crate::pool::ManuPool,
    forbid_same_room: &[(String, String)],
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    assign_manufacture_lines(
        run.blueprint,
        run.operbox,
        run.instances,
        manu_pool,
        run.table,
        run.options,
        forbid_same_room,
        assignment,
        used,
    )
}

struct ShadowBranch {
    assignment: BaseAssignment,
    used: HashSet<String>,
    score_millis: i64,
}

fn first_shadow_rooms<'a>(
    blueprint: &'a BaseBlueprint,
    assignment: &BaseAssignment,
    trade_pool: &TradePool,
    used: &HashSet<String>,
) -> Option<(
    &'a crate::layout::blueprint::RoomBlueprint,
    &'a crate::layout::blueprint::RoomBlueprint,
)> {
    let mut trade_rooms: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|room| {
            room.kind == FacilityKind::TradePost
                && room.operator_capacity() > 0
                && assignment.operators_in(&room.id).is_empty()
        })
        .collect();
    let trade = take_next_trade_room(&mut trade_rooms, trade_pool, assignment, used)?;
    let manufacture = blueprint
        .rooms
        .iter()
        .filter(|room| {
            room.kind == FacilityKind::Factory
                && room.operator_capacity() > 0
                && assignment.operators_in(&room.id).is_empty()
                && matches!(
                    room.product,
                    Some(RoomProduct::Factory { recipe })
                        if recipe != crate::types::RecipeKind::All
                )
        })
        .min_by_key(|room| match room.product {
            Some(RoomProduct::Factory { recipe }) => match recipe {
                crate::types::RecipeKind::Gold => (0, room.id.0.as_str()),
                crate::types::RecipeKind::BattleRecord => (1, room.id.0.as_str()),
                crate::types::RecipeKind::Originium => (2, room.id.0.as_str()),
                crate::types::RecipeKind::All => (3, room.id.0.as_str()),
            },
            _ => (3, room.id.0.as_str()),
        })?;
    Some((trade, manufacture))
}

fn room_recipe(room: &crate::layout::blueprint::RoomBlueprint) -> Result<crate::types::RecipeKind> {
    match room.product.as_ref() {
        Some(RoomProduct::Factory { recipe }) if *recipe != crate::types::RecipeKind::All => {
            Ok(*recipe)
        }
        _ => Err(Error::msg(format!(
            "shadow target factory {} requires a concrete recipe",
            room.id.0
        ))),
    }
}

fn pick_shadow_manufacture(
    run: &AssignmentRun<'_>,
    pool: &crate::pool::ManuPool,
    layout: &crate::layout::LayoutContext,
    recipe: crate::types::RecipeKind,
    room_level: u8,
    used: &HashSet<String>,
) -> Result<ManuSearchHit> {
    let options = manu_options(layout, run.options, recipe, room_level);
    let top_k = options.top_k;
    let candidate_pool = manufacture_candidate_pool_for_demand(pool, used);
    pick_manu_hit(&candidate_pool, run.table, options.clone(), used, top_k)
        .or_else(|_| pick_manu_hit(pool, run.table, options, used, top_k))
        .or_else(|_| {
            pick_capacity_manu_hit(
                pool,
                run.table,
                layout,
                run.options,
                recipe,
                used,
                room_level,
            )
        })
}

fn settle_shadow_branch(
    run: &AssignmentRun<'_>,
    mut assignment: BaseAssignment,
    used: HashSet<String>,
) -> Result<ShadowBranch> {
    refresh_production_efficiency_snapshots(
        run.blueprint,
        &mut assignment,
        run.instances,
        run.table,
        run.options,
        Some(run.durin_plan),
    )?;
    let (trade_total, manufacture_total) = trade_manufacture_efficiency_totals(&assignment);
    let score = evaluate_trade_manufacture_weighted_efficiency(
        trade_total,
        manufacture_total,
        run.options.trade_manufacture_weights,
    );
    Ok(ShadowBranch {
        assignment,
        used,
        score_millis: score.sort_key_millis,
    })
}

/// 用未占用干员填满所有会客室（每间两人）。
///
/// 选人顺序：
/// 1. 优先选择会客室线索搜集速度加成最高、且尚未被本班占用的干员（按
///    `evaluate_meeting` 的 `skill_speed_bonus_pct` 排序，搭档条件在两人一起
///    求值时自然生效）；
/// 2. 没有可用的会客室技能干员时，兜底选取任意空闲干员；
/// 3. 空余位置不足时保持空位（导出层按 `autofill` 提示）。
///
/// 本阶段只消费生产域分配后剩余的空闲干员，不进入任何生产域评分。
fn assign_meeting_rooms(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
) -> Result<()> {
    let registry = crate::support_facility::SupportRegistry::load_default_shared()?;
    let extra_recruit_slots = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::Office)
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let elapsed_hours = options.shift_hours;
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        options.mood,
        Some(operbox.durin_dorm_planning_count(instances)),
    )?;

    let roster = operbox.roster_for_facility(crate::layout::FacilityKind::MeetingRoom);
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::MeetingRoom)
    {
        let mut operators = assignment.operators_in(&room.id).to_vec();
        while operators.len() < room.operator_capacity() {
            let winter_available = operators
                .iter()
                .any(|operator| operator.name == "忍冬" && operator.elite >= 2)
                || roster.names().any(|name| {
                    !used.contains(name.as_str())
                        && name == "忍冬"
                        && roster
                            .progress(name)
                            .is_some_and(|progress| progress.elite >= 2)
                });
            let candidate_names = roster
                .names()
                .filter(|name| {
                    name.as_str() != "铃兰"
                        || operators
                            .iter()
                            .any(|op| op.name == "忍冬" && op.elite >= 2)
                })
                .filter(|name| !used.contains(name.as_str()))
                .filter_map(|name| roster.progress(name).map(|progress| (name, progress)))
                .collect::<Vec<_>>();

            // 空房先比较完整的双人组合，避免第一席用哨兵评分时丢掉
            // 忍冬精二与铃兰同室的 +30% 条件收益。
            if operators.is_empty() && room.operator_capacity() >= 2 {
                let mut pair_candidates = candidate_names
                    .iter()
                    .filter(|(name, progress)| {
                        registry.entries.iter().any(|entry| {
                            entry.facility == crate::support_facility::SupportFacility::Meeting
                                && entry.operator == **name
                                && (progress.elite > entry.min_elite
                                    || (progress.elite == entry.min_elite
                                        && (progress.level == 0
                                            || progress.level >= entry.min_level)))
                        })
                    })
                    .map(|(name, progress)| (name.to_string(), *progress))
                    .collect::<Vec<_>>();
                let mut fillers = candidate_names
                    .iter()
                    .filter(|(name, _)| {
                        !pair_candidates
                            .iter()
                            .any(|(skill_name, _)| skill_name == *name)
                    })
                    .collect::<Vec<_>>();
                fillers.sort_by(|(name_a, progress_a), (name_b, progress_b)| {
                    progress_b
                        .elite
                        .cmp(&progress_a.elite)
                        .then_with(|| progress_b.rarity.cmp(&progress_a.rarity))
                        .then_with(|| name_a.cmp(name_b))
                });
                pair_candidates.extend(
                    fillers
                        .into_iter()
                        .take(2)
                        .map(|(name, progress)| (name.to_string(), *progress)),
                );
                if winter_available && !used.contains("铃兰") {
                    if let Some(progress) = roster.progress("铃兰") {
                        pair_candidates.push(("铃兰".to_string(), progress));
                    }
                }
                let mut best_pair: Option<(
                    f64,
                    String,
                    String,
                    crate::roster::OperatorProgress,
                    crate::roster::OperatorProgress,
                )> = None;
                for (left_index, (left_name, left_progress)) in pair_candidates.iter().enumerate() {
                    for (right_name, right_progress) in pair_candidates.iter().skip(left_index + 1)
                    {
                        if (left_name.as_str() == "铃兰" && right_name.as_str() != "忍冬")
                            || (right_name.as_str() == "铃兰" && left_name.as_str() != "忍冬")
                        {
                            continue;
                        }
                        let support_ops = vec![
                            crate::support_facility::SupportOperator {
                                name: left_name.to_string(),
                                elite: left_progress.elite,
                                rarity: left_progress.rarity,
                                level: left_progress.level,
                                mood: options.mood.max(0.0),
                            },
                            crate::support_facility::SupportOperator {
                                name: right_name.to_string(),
                                elite: right_progress.elite,
                                rarity: right_progress.rarity,
                                level: right_progress.level,
                                mood: options.mood.max(0.0),
                            },
                        ];
                        let candidate_hours = layout.evaluation_hours(elapsed_hours)?;
                        let score = crate::meeting::evaluate_meeting_view(
                            &crate::support_facility::SupportRoomView {
                                facility: crate::support_facility::SupportFacility::Meeting,
                                operators: &support_ops,
                                capacity: room.operator_capacity(),
                                extra_recruit_slots,
                                elapsed_hours: candidate_hours,
                                external_speed_bonus_pct: 0.0,
                                layout: &layout,
                            },
                            &registry,
                        )?
                        .skill_speed_bonus_pct;
                        let ordered = if left_name <= right_name {
                            (left_name, right_name, left_progress, right_progress)
                        } else {
                            (right_name, left_name, right_progress, left_progress)
                        };
                        if best_pair.as_ref().is_none_or(|best| {
                            score > best.0
                                || (score == best.0
                                    && (ordered.0.as_str(), ordered.1.as_str())
                                        < (best.1.as_str(), best.2.as_str()))
                        }) {
                            best_pair = Some((
                                score,
                                ordered.0.to_string(),
                                ordered.1.to_string(),
                                *ordered.2,
                                *ordered.3,
                            ));
                        }
                    }
                }
                if let Some((_, left_name, right_name, left_progress, right_progress)) = best_pair {
                    used.insert(left_name.clone());
                    used.insert(right_name.clone());
                    operators.push(crate::layout::AssignedOperator::from_progress(
                        &left_name,
                        left_progress,
                    ));
                    operators.push(crate::layout::AssignedOperator::from_progress(
                        &right_name,
                        right_progress,
                    ));
                    continue;
                }
            }

            let mut best: Option<(f64, String, crate::roster::OperatorProgress)> = None;
            for (name, progress) in candidate_names {
                if used.contains(name.as_str()) {
                    continue;
                }
                if operators.iter().any(|op| op.name == *name) {
                    continue;
                }
                // 会客室总是两人同房：候选评分用哨兵补足第二席，使
                // `SpeedIfSolo` 失效（solo 加成在双人房不生效），
                // `SpeedIfPartner` 搭档加成按哨兵不匹配记 0。
                let mut support_ops: Vec<_> = operators
                    .iter()
                    .map(|op| crate::support_facility::SupportOperator {
                        name: op.name.clone(),
                        elite: op.elite,
                        rarity: op.rarity,
                        level: op.level,
                        mood: f64::from(op.work_mood.unwrap_or(options.mood.max(0.0) as u8)),
                    })
                    .chain(std::iter::once(crate::support_facility::SupportOperator {
                        name: name.clone(),
                        elite: progress.elite,
                        rarity: progress.rarity,
                        level: progress.level,
                        mood: options.mood.max(0.0),
                    }))
                    .collect();
                if support_ops.len() < room.operator_capacity() {
                    support_ops.push(crate::support_facility::SupportOperator {
                        name: "\0meeting-partner-sentinel".to_string(),
                        elite: 0,
                        rarity: 0,
                        level: 1,
                        mood: options.mood.max(0.0),
                    });
                }
                let mut members = operators.clone();
                members.push(crate::layout::AssignedOperator::from_progress(
                    name, progress,
                ));
                let candidate_hours = layout.evaluation_hours(elapsed_hours)?;
                let score = crate::meeting::evaluate_meeting_view(
                    &crate::support_facility::SupportRoomView {
                        facility: crate::support_facility::SupportFacility::Meeting,
                        operators: &support_ops,
                        capacity: room.operator_capacity(),
                        extra_recruit_slots,
                        elapsed_hours: candidate_hours,
                        external_speed_bonus_pct: 0.0,
                        layout: &layout,
                    },
                    &registry,
                )?
                .skill_speed_bonus_pct;
                if best.as_ref().is_none_or(|(best_score, best_name, _)| {
                    score > *best_score || (score == *best_score && *name < *best_name)
                }) {
                    best = Some((score, name.clone(), progress));
                }
            }
            let Some((_, name, progress)) = best else {
                break;
            };
            used.insert(name.clone());
            operators.push(crate::layout::AssignedOperator::from_progress(
                &name, progress,
            ));
        }
        if !operators.is_empty() {
            assignment.set_room(room.id.clone(), operators);
        }
    }
    Ok(())
}

struct PeakPrefixCandidate<'a> {
    nomination: Option<super::office_control::Nomination>,
    run: AssignmentRun<'a>,
    policy_sort_key: f64,
    stable_order: usize,
    optional_precision: bool,
    used_trade_joint: bool,
}

struct PreparedPeakControlCandidate<'a> {
    nomination: Option<super::office_control::Nomination>,
    run: AssignmentRun<'a>,
    policy_upper_bound: f64,
    stable_order: usize,
    optional_precision: bool,
}

fn should_prune_peak_candidate(
    enabled: bool,
    best_policy_sort_key: Option<f64>,
    candidate_upper_bound: f64,
) -> bool {
    enabled
        && best_policy_sort_key
            .is_some_and(|best_policy_sort_key| best_policy_sort_key > candidate_upper_bound)
}

/// 从同一个 execute/producer seed 运行完整生产候选前缀。
/// control 的选择会改变 `used`、producer/dorm、power、贸易与制造上下文，因此这些阶段
/// 必须作为一个候选整体推进；轮换与导出只消费最终胜者。

fn control_layout_for_upper_bound(
    run: &AssignmentRun<'_>,
    producer_layout: &crate::layout::LayoutContext,
) -> crate::layout::LayoutContext {
    let operators: Vec<_> = run
        .assignment
        .control_operators()
        .into_iter()
        .map(|operator| crate::control::ControlOperator {
            name: operator.name.clone(),
            elite: operator.elite,
            buff_ids: run
                .instances
                .resolve_control_buff_ids(&operator.name, operator.tier()),
            tags: run.instances.tags_for(&operator.name, operator.tier()),
        })
        .collect();
    let result = crate::control::solve_control_with_layout(
        &operators,
        run.options.mood,
        producer_layout,
        run.table,
    );
    let mut layout = producer_layout.clone();
    layout.global = result.global;
    layout.global_inject = result.inject;
    layout
}

fn best_available_office_pct(
    run: &AssignmentRun<'_>,
    producer_layout: &crate::layout::LayoutContext,
) -> Result<Option<f64>> {
    if producer_layout.office_room_count == 0 {
        return Ok(None);
    }

    let office_occupants: HashSet<_> = run
        .assignment
        .iter_rooms()
        .filter(|room| {
            run.blueprint
                .rooms
                .iter()
                .any(|bp| bp.id == room.room_id && bp.kind == FacilityKind::Office)
        })
        .flat_map(|room| room.operators.iter().map(|operator| operator.name.clone()))
        .collect();
    let registry = crate::support_facility::SupportRegistry::load_default_shared()?;
    let extra_recruit_slots = run
        .blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let mut best_office_pct: Option<f64> = None;
    let office_roster = run.operbox.roster_for_facility(FacilityKind::Office);
    for name in office_roster.names() {
        if run.used.contains(name) && !office_occupants.contains(name) {
            continue;
        }
        let Some(progress) = run.operbox.progress_of(name) else {
            continue;
        };
        let operators = [crate::support_facility::SupportOperator {
            name: name.clone(),
            elite: progress.elite,
            rarity: progress.rarity,
            level: progress.level,
            mood: run.options.mood.max(0.0),
        }];
        let office_pct = crate::office::evaluate_office_view(
            &crate::support_facility::SupportRoomView {
                facility: crate::support_facility::SupportFacility::Office,
                operators: &operators,
                capacity: 1,
                extra_recruit_slots,
                elapsed_hours: run.options.shift_hours,
                external_speed_bonus_pct: 0.0,
                layout: producer_layout,
            },
            &registry,
        )?
        .skill_speed_bonus_pct;
        best_office_pct = Some(best_office_pct.map_or(office_pct, |best| best.max(office_pct)));
    }
    Ok(best_office_pct)
}

#[allow(clippy::too_many_arguments)]
fn prepare_peak_control_candidate<'a>(
    run: &AssignmentRun<'a>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    producer_layout: &crate::layout::LayoutContext,
    control_exclusions: &HashSet<String>,
    dynamic_set: (&HashSet<String>, &HashSet<String>),
    initial_control_names: &HashSet<String>,
    saileach_best_office_pct: Option<f64>,
    stable_order: usize,
) -> Result<Option<PreparedPeakControlCandidate<'a>>> {
    let Some(run) = run.try_candidate(|trial| {
        fill_peak_control(
            trial,
            plan,
            control_pool,
            producer_layout,
            control_exclusions,
            Some(dynamic_set),
            saileach_best_office_pct,
            stable_order,
        )
    })?
    else {
        return Ok(None);
    };

    Ok(Some(prepared_control(
        run,
        producer_layout,
        initial_control_names,
        stable_order,
    )))
}

fn has_optional_precision(
    run: &AssignmentRun<'_>,
    initial_control_names: &HashSet<String>,
) -> bool {
    run.assignment.control_operators().iter().any(|op| {
        !initial_control_names.contains(&op.name)
            && crate::response_dependency::control_buffs_have_karlan_precision(
                run.table,
                run.instances
                    .resolve_control_buff_ids(&op.name, op.tier())
                    .iter()
                    .map(String::as_str),
            )
    })
}
fn prepared_control<'a>(
    run: AssignmentRun<'a>,
    producer_layout: &crate::layout::LayoutContext,
    initial_control_names: &HashSet<String>,
    stable_order: usize,
) -> PreparedPeakControlCandidate<'a> {
    let optional_precision = has_optional_precision(&run, initial_control_names);
    let control_layout = control_layout_for_upper_bound(&run, producer_layout);
    PreparedPeakControlCandidate {
        nomination: None,
        policy_upper_bound: control_inject_policy_sort_key_upper_bound(
            &control_layout,
            run.blueprint,
            run.table,
        ),
        stable_order,
        optional_precision,
        run,
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_peak_control(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    producer_layout: &crate::layout::LayoutContext,
    control_exclusions: &HashSet<String>,
    dynamic_set: Option<(&HashSet<String>, &HashSet<String>)>,
    saileach_best_office_pct: Option<f64>,
    stable_order: usize,
) -> Result<bool> {
    run.peak_control_dynamic_set = dynamic_set.map(|(required, excluded)| {
        (
            required.iter().cloned().collect(),
            excluded.iter().cloned().collect(),
        )
    });
    run.peak_control_saileach_best_office_pct = saileach_best_office_pct;
    let observe_control =
        std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1");
    macro_rules! observe {
        ($($arg:tt)*) => {
            if observe_control {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "[INFRA-CONTROL-OBSERVE] {}",
                    format_args!($($arg)*)
                );
            }
        };
    }
    let control_names: HashSet<String> = run
        .assignment
        .control_operators()
        .into_iter()
        .map(|operator| operator.name)
        .collect();
    let saileach_required = control_names.contains("琴柳")
        || dynamic_set.is_some_and(|(required, _)| required.contains("琴柳"))
        || plan
            .control_candidate_requirements
            .iter()
            .any(|requirement| {
                requirement.min_count > 0
                    && requirement.candidates.len() == 1
                    && requirement.candidates.iter().any(|name| name == "琴柳")
            });
    if run.assignment.control_operators().len() < 5 {
        if let Some((required, excluded)) = dynamic_set {
            if !assign_control_matching_dynamic_set_with_saileach(
                &mut run.assignment,
                control_pool,
                run.table,
                producer_layout,
                run.options,
                &plan.control_candidate_requirements,
                required,
                excluded,
                control_exclusions,
                saileach_best_office_pct,
                saileach_required,
                None,
                &mut run.used,
            )? {
                observe!(
                    "prepare_return_none mask={stable_order} reason=dynamic_control_no_legal_fill"
                );
                return Ok(false);
            }
        } else {
            assign_control_with_saileach(
                &mut run.assignment,
                control_pool,
                run.table,
                producer_layout,
                run.options,
                &plan.control_candidate_requirements,
                control_exclusions,
                saileach_best_office_pct,
                saileach_required,
                None,
                &mut run.used,
            )?;
        }
    }
    if let Some((required, excluded)) = dynamic_set {
        let control_names: HashSet<String> = run
            .assignment
            .control_operators()
            .into_iter()
            .map(|op| op.name)
            .collect();
        if !required.is_subset(&control_names) || !control_names.is_disjoint(excluded) {
            let selected_names: Vec<_> = run
                .assignment
                .control_operators()
                .into_iter()
                .map(|operator| operator.name)
                .collect();
            observe!("prepare_return_none mask={stable_order} reason=dynamic_presence_mismatch selected={selected_names:?} missing_required={:?} present_excluded={:?}",
                required.difference(&control_names).collect::<std::collections::BTreeSet<_>>(),
                control_names.intersection(excluded).collect::<std::collections::BTreeSet<_>>());
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn finish_peak_prefix_candidate<'a>(
    mut run: AssignmentRun<'a>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
    base_trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    power_pool: &PowerPool,
    gold_lines: u32,
    forbid_same_room: &[(String, String)],
    stable_order: usize,
    optional_precision: bool,
    offices: &[crate::layout::AssignedOperator],
    mut nomination: Option<super::office_control::Nomination>,
) -> Result<Option<PeakPrefixCandidate<'a>>> {
    let original_control = run.assignment.control_operators();
    let used_trade_joint = finish_peak_trade_prefix(
        &mut run,
        plan,
        control_pool,
        control_exclusions,
        base_trade_pool,
        power_pool,
        gold_lines,
    )?;
    if optional_precision
        && crate::response_dependency::karlan_precision_consumer_rooms(
            run.blueprint,
            &run.assignment,
            run.instances,
        )
        .is_empty()
    {
        if std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1") {
            eprintln!("[INFRA-CONTROL-OBSERVE] peak_prefix mask={stable_order} result=discarded_precision_teammates_lost");
        }
        return Ok(None);
    }
    // Manufacturing cannot change the completed trade consumer witness above.
    fill_peak_manufacture(&mut run, manu_pool, forbid_same_room)?;
    if let Some(n) = &mut nomination {
        let changed = original_control != run.assignment.control_operators();
        reconcile_peak_nomination(
            &mut run,
            plan,
            control_pool,
            control_exclusions,
            offices,
            n,
            changed,
        )?;
    }
    let policy_sort_key = match run.options.dynamic_producer_policy {
        ScoringPolicyId::ControlInjectRawSumV0 => {
            let final_layout = run.resolve_snapshot(true)?;
            let inject_score = control_inject_policy_sort_key_for_assignment(
                &final_layout,
                run.blueprint,
                &run.assignment,
                run.instances,
            );
            inject_score + karlan_precision_trade_gain_pct(&run, &final_layout)?
        }
        ScoringPolicyId::TradeManufactureWeightedEfficiencyV1 => {
            refresh_production_efficiency_snapshots(
                run.blueprint,
                &mut run.assignment,
                run.instances,
                run.table,
                run.options,
                Some(run.durin_plan),
            )?;
            let (trade_total, manufacture_total) =
                trade_manufacture_efficiency_totals(&run.assignment);
            evaluate_trade_manufacture_weighted_efficiency(
                trade_total,
                manufacture_total,
                run.options.trade_manufacture_weights,
            )
            .sort_key_millis as f64
        }
    };
    Ok(Some(PeakPrefixCandidate {
        nomination,
        policy_sort_key,
        stable_order,
        optional_precision,
        used_trade_joint,
        run,
    }))
}

#[allow(clippy::too_many_arguments)]
fn finish_peak_trade_prefix(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
    base_trade_pool: &TradePool,
    power_pool: &PowerPool,
    gold_lines: u32,
) -> Result<bool> {
    place_system_producers(
        run.blueprint,
        run.operbox,
        &plan.producers,
        &mut run.assignment,
        &mut run.used,
    )?;
    if !run.options.auto_rotation {
        assign_dorm_producers(
            run.blueprint,
            run.operbox,
            run.instances,
            &mut run.assignment,
            &mut run.used,
        )?;
    }
    if !operator_is_in_normal_base(run.blueprint, &run.assignment, ULPIANUS_NAME) {
        // Deepcolor's trade bonus requires Ulpianus to remain in the normal base.
        // This pipeline does not place Ulpianus beyond the producer anchor, so
        // exclude Deepcolor from every subsequent peak trade branch.
        run.used.insert(SPHINX_NAME.to_string());
    }
    let layout = run.resolve_snapshot(true)?;
    let mut trade_pool = base_trade_pool.clone();
    if karlan_precision_active(&layout.global_inject) {
        add_owned_jie_market_to_trade_pool(&mut trade_pool, run.operbox, run.instances, run.table);
    }
    assign_power_stations(
        run.blueprint,
        power_pool,
        run.table,
        &layout,
        run.options,
        &mut run.assignment,
        &mut run.used,
        run.instances,
    )?;
    let joint = !run.options.auto_rotation
        && super::trade_joint::assign_trade_joint(
            run.blueprint,
            &trade_pool,
            run.table,
            run.instances,
            run.options,
            Some(run.durin_plan),
            Some(plan),
            None,
            &mut run.assignment,
            &mut run.used,
        )?;
    if !joint {
        assign_trade_remainder_with_plan_anchors(
            run.blueprint,
            &trade_pool,
            run.table,
            run.instances,
            gold_lines,
            run.options,
            Some(run.durin_plan),
            &plan.anchors,
            &mut run.assignment,
            &mut run.used,
        )?;
    }
    cleanup_unused_sphinx_urrbian_dorm_anchor(run.blueprint, &mut run.assignment, &mut run.used);
    finalize_deferred_monster_claim(run, plan, control_pool, control_exclusions)?;
    Ok(joint)
}

/// Production keeps first claim on the nominee. If it or the proposed control
/// roster was lost, re-open only discretionary control seats on the *fixed*
/// production assignment. No production pool or production search is needed.
fn reconcile_peak_nomination(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    pool: &ControlPool,
    exclusions: &HashSet<String>,
    offices: &[crate::layout::AssignedOperator],
    nomination: &mut super::office_control::Nomination,
    control_changed: bool,
) -> Result<()> {
    let occupied = nomination.operator.as_ref().is_some_and(|op| {
        run.used.contains(&op.name)
            && !run
                .assignment
                .rooms_of_kind(run.blueprint, FacilityKind::Office)
                .any(|r| r.operators.iter().any(|o| o.name == op.name))
    });
    if !occupied && !control_changed {
        return Ok(());
    }
    let mut stage = crate::profile::start_solver_stage("office_control", "occupancy_retry");
    let (required, excluded) = run.peak_control_dynamic_set.clone().unwrap_or_default();
    let mut protected = run.control_prefix_names.clone();
    protected.extend(required.iter().cloned());
    if let Some(claim) = &run.resolved_deferred_registry_claim {
        for slot in claim.slots.iter().filter(|s| {
            s.facility == FacilityKind::ControlCenter
                && s.fill != crate::layout::system::SlotFillMode::Search
        }) {
            protected.extend(slot.operators.iter().map(|o| o.name.clone()));
        }
    }
    let mut seed = run.assignment.clone();
    let mut used = run.used.clone();
    seed.remove_operators_where(|room, op| {
        if room.0 == "control" && !protected.contains(&op.name) {
            used.remove(&op.name);
            true
        } else {
            false
        }
    });
    let ctx = crate::layout::resolve_control_input_layout(
        run.blueprint,
        &seed,
        run.instances,
        run.table,
        run.options.mood,
        Some(run.durin_plan),
    )?;
    if let Some(choice) = super::office_control::choose(
        run.blueprint,
        &seed,
        plan,
        run.operbox,
        pool,
        run.instances,
        run.table,
        &ctx,
        run.options,
        offices,
        &used,
        &required,
        &excluded.union(exclusions).cloned().collect(),
        &plan.control_candidate_requirements,
        true,
        |a, r, o| crate::layout::plan_admits_workplace_candidate(run.blueprint, plan, a, r, o),
    )? {
        run.assignment = choice.assignment;
        run.used = choice.used;
        *nomination = choice.nomination;
    } else {
        *nomination = Default::default();
    }
    stage.finish();
    Ok(())
}

/// Only compare *existing* Siracusa producer branches, each with its already
/// selected production roster. This calculation cannot select any worker.
fn completed_production_key(candidate: &PeakPrefixCandidate<'_>) -> Result<[i64; 4]> {
    let r = &candidate.run;
    let mut a = r.assignment.clone();
    if let Some(n) = &candidate.nomination {
        n.place(r.blueprint, &mut a);
    }
    refresh_production_efficiency_snapshots(
        r.blueprint,
        &mut a,
        r.instances,
        r.table,
        r.options,
        Some(r.durin_plan),
    )?;
    let mut lmd = 0.;
    let mut shards = 0.;
    let mut manu = crate::Efficiency::ZERO;
    for e in a.iter_rooms().filter_map(|r| r.efficiency.as_ref()) {
        lmd += e.trade_output_per_day;
        shards += e.trade_originium_shards_per_day;
        manu += e.manufacture_total_efficiency;
    }
    Ok([
        (lmd * 1000.).round() as i64,
        (shards * 1000.).round() as i64,
        (manu.as_f64() * 1000.).round() as i64,
        candidate.nomination.as_ref().map_or(0, |n| n.contact),
    ])
}

fn fill_peak_manufacture(
    run: &mut AssignmentRun<'_>,
    manu_pool: &crate::pool::ManuPool,
    forbid_same_room: &[(String, String)],
) -> Result<()> {
    assign_manufacture_lines(
        run.blueprint,
        run.operbox,
        run.instances,
        manu_pool,
        run.table,
        run.options,
        forbid_same_room,
        &mut run.assignment,
        &mut run.used,
    )
}

/// ControlInjectRawSumV0 extension for precision: settle the same actual
/// workforce with and without its coefficients, and add the final trade gain
/// in percentage points. No teammate search or opportunity-cost claim here.
fn karlan_precision_trade_gain_pct(
    run: &AssignmentRun<'_>,
    layout: &crate::layout::LayoutContext,
) -> Result<f64> {
    if layout.global_inject.karlan_precision().is_none() {
        return Ok(0.0);
    }
    let gold_lines = run.blueprint.gold_manu_line_count();
    let trade_rooms = crate::layout::resolve::build_trade_rooms(
        run.blueprint,
        &run.assignment,
        Some(run.instances),
        Some(run.table),
        layout,
    );
    let mut gain = crate::Efficiency::ZERO;
    for room in trade_rooms {
        if room.operators.is_empty() {
            continue;
        }
        let mut input = crate::trade::TradeRoomInput {
            level: room.level,
            operators: room.operators,
            order_count: None,
            mood: run.options.mood,
            gold_production_lines: Some(gold_lines),
            durin_virtual_lines: None,
            human_fireworks: None,
            layout: std::sync::Arc::new(room.layout),
            active_order_kind: room.order,
        };
        let actual =
            crate::trade::solve_trade_with_shift(&input, run.table, run.options.shift_hours)?;
        std::sync::Arc::make_mut(&mut input.layout)
            .global_inject
            .clear_karlan_precision();
        let without =
            crate::trade::solve_trade_with_shift(&input, run.table, run.options.shift_hours)?;
        gain += actual.efficiency.final_efficiency - without.efficiency.final_efficiency;
    }
    Ok(gain.as_f64() * 100.0)
}

fn operator_is_in_normal_base(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    name: &str,
) -> bool {
    assignment.iter_rooms().any(|room| {
        blueprint.room(&room.room_id).is_some_and(|spec| {
            spec.kind != FacilityKind::MeetingRoom
                && room.operators.iter().any(|operator| operator.name == name)
        })
    }) && assignment
        .training_assist
        .as_ref()
        .is_none_or(|assist| assist.name != name)
}

fn trade_manufacture_efficiency_totals(
    assignment: &BaseAssignment,
) -> (crate::Efficiency, crate::Efficiency) {
    assignment.iter_rooms().fold(
        (crate::Efficiency::ZERO, crate::Efficiency::ZERO),
        |(trade_total, manufacture_total), room| {
            let Some(snapshot) = &room.efficiency else {
                return (trade_total, manufacture_total);
            };
            (
                trade_total + snapshot.trade_total_efficiency,
                manufacture_total + snapshot.manufacture_total_efficiency,
            )
        },
    )
}

/// 只为拥有实际贸易标签消费者的动态中枢 producer 建候选；按 atom 结构识别，
/// 不枚举任何消费方人员套餐。
fn dynamic_producer_candidates(
    control_pool: &ControlPool,
    trade_pool: &TradePool,
    manu_pool: &crate::pool::ManuPool,
    table: &SkillTable,
) -> Result<Vec<String>> {
    let trade_tags: HashSet<&str> = trade_pool
        .entries
        .iter()
        .flat_map(|entry| entry.tags.iter().map(String::as_str))
        .collect();
    let manu_tags: HashSet<&str> = manu_pool
        .entries
        .iter()
        .flat_map(|entry| entry.tags.iter().map(String::as_str))
        .collect();
    let mut producers = Vec::new();
    for entry in &control_pool.entries {
        let precision = crate::response_dependency::control_buffs_have_karlan_precision(
            table,
            entry.buff_ids.iter().map(String::as_str),
        );
        if crate::response_dependency::control_buff_is_automatically_excluded(
            table,
            entry.buff_ids.iter().map(String::as_str),
        )? && !precision
        {
            continue;
        }
        let trade_match = control_entry_deferred_trade_tags(entry, table)?
            .iter()
            .any(|tag| trade_tags.contains(tag.as_str()));
        let manu_rules = crate::response_dependency::deferred_producer_rules_for_buffs(
            table,
            entry.buff_ids.iter().map(String::as_str),
            "manufacture",
        )?;
        let manu_match = manu_rules.iter().any(|rule| {
            table.get(&rule.source_buff_id).is_some_and(|skill| {
                skill.atoms.iter().any(|atom| match atom.selector.as_ref() {
                    Some(crate::types::Selector::TaggedCountInManuSum { tag }) => {
                        manu_tags.contains(tag.as_str())
                    }
                    _ => false,
                })
            })
        });
        if trade_match || manu_match {
            producers.push(entry.name.clone());
        }
    }
    producers.sort();
    producers.dedup();
    Ok(producers)
}

/// 从统一 plan 的 constraints 提取 forbid-same-room 名对，供制造 anchor 房搜索排除。
pub(super) fn forbid_same_room_pairs(plan: &AssignmentPlan) -> Vec<(String, String)> {
    plan.constraints
        .iter()
        .filter_map(|c| match c {
            crate::layout::orchestrate::SystemConstraint::ForbidSameRoom { a, b } => {
                Some((a.clone(), b.clone()))
            }
            _ => None,
        })
        .collect()
}
