use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::layout::blueprint::{FacilityKind, RoomId};
use crate::layout::orchestrate::AssignmentPlan;
use crate::pool::{
    add_owned_jie_market_to_trade_pool, karlan_precision_active, ControlPool, PowerPool, TradePool,
};
use crate::scoring::ScoringPolicyId;
use crate::search::control_inject_policy_sort_key_for_assignment;
use crate::types::{Action, Phase, RecipeKind, Selector};

use super::super::manufacture_fill::assign_manufacture_lines_with_occupancy;
use super::super::power_fill::assign_power_stations_with_occupancy;
use super::super::producer_fill::place_system_producers_with_occupancy;
use super::super::run::AssignmentRun;
use super::super::trade_fill::assign_trade_remainder_with_occupancy;
use super::cache::SharedShiftPools;
use super::monster_deferred::finalize_deferred_monster_claim;
use super::peak_control::PreparedPeakControlCandidate;
use super::shadow_branch::trade_manufacture_efficiency_millis_totals;

pub(super) struct PeakPrefixCandidate<'a> {
    pub(super) run: AssignmentRun<'a>,
    pub(super) policy_sort_key: f64,
    pub(super) stable_order: usize,
    pub(super) optional_precision: bool,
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

/// Upper envelope for all control rosters reachable after office reconciliation.
/// Ignore conditions, competing seats and all negative modifiers. Aggregate
/// static/whole-base effects by family, and bound local trade *increments*
/// separately (a family max can rise by at most its local positive maximum).
fn reconciled_policy_upper_bound(
    candidate: &PreparedPeakControlCandidate<'_>,
    plan: &AssignmentPlan,
    pool: &ControlPool,
    exclusions: &HashSet<String>,
    tagged_operators: &HashMap<String, HashSet<String>>,
) -> Option<f64> {
    let run = &candidate.run;
    if run.state.deferred_monster_provider_active || run.options.auto_rotation {
        return None;
    }
    let blueprint = run.blueprint;
    let current = run.state.assignment.control_operators();
    let (required, excluded) = run.state.peak_control_dynamic_set.as_ref()?;
    // If all five slots are protected, the retry can only reproduce this roster.
    let protected = |name: &str| run.control_prefix_names.contains(name) || required.contains(name);
    let full_protected = current.len() == 5 && current.iter().all(|op| protected(&op.name));
    let current_seats = current.iter().map(|op| (op.name.as_str(), op.tier()));
    let possible_seats = pool
        .entries
        .iter()
        .filter(|entry| {
            !full_protected && !excluded.contains(&entry.name) && !exclusions.contains(&entry.name)
        })
        .map(|entry| {
            (
                entry.name.as_str(),
                crate::tier::PromotionTier::from_elite(entry.progress.elite),
            )
        });
    let producer_seats = plan
        .producers
        .iter()
        .filter(|producer| current.len() < 5 && producer.facility == FacilityKind::ControlCenter)
        .map(|producer| {
            let elite = run
                .operbox
                .progress_of(&producer.operator)
                .map_or(producer.elite, |progress| progress.elite);
            (
                producer.operator.as_str(),
                crate::tier::PromotionTier::from_elite(elite),
            )
        });
    let mut buffs = HashMap::<String, HashMap<&str, usize>>::new();
    for (name, tier) in current_seats.chain(possible_seats).chain(producer_seats) {
        let mut copies = HashMap::<_, usize>::new();
        for id in run.instances.resolve_control_buff_ids(name, tier) {
            *copies.entry(id).or_default() += 1;
        }
        for (id, count) in copies {
            let operator = buffs.entry(id).or_default().entry(name).or_default();
            *operator = (*operator).max(count);
        }
    }
    let atoms: Vec<_> = buffs
        .iter()
        .filter_map(|(id, owners)| run.table.get(id).map(|skill| (skill, owners)))
        .flat_map(|(skill, owners)| {
            let copies = owners.values().sum::<usize>() as f64;
            skill.atoms.iter().map(move |atom| (atom, copies))
        })
        .collect();
    let rooms_of = |kind| blueprint.rooms.iter().filter(move |room| room.kind == kind);
    let trade_rooms = || rooms_of(FacilityKind::TradePost);
    let factory_rooms = || rooms_of(FacilityKind::Factory);
    let trade_slots = trade_rooms()
        .map(|room| room.operator_capacity())
        .sum::<usize>();
    let factory_slots = factory_rooms()
        .map(|room| room.operator_capacity())
        .sum::<usize>();
    let possible_tag_count = |tag: &str| {
        tagged_operators.get(tag).map_or(0, |names| {
            names.iter().filter(|name| !protected(name)).count()
        })
    };
    let tagged_trade_rooms = |min| {
        trade_rooms()
            .filter(|room| room.operator_capacity() >= min)
            .count()
    };
    let dorm_occupants = blueprint
        .scenario
        .dorm_occupant_count
        .unwrap_or(crate::layout::DEFAULT_DORM_OCCUPANT_COUNT);
    let mut passion_bound = None;
    let mut fixed_scale = |selector: Option<&Selector>| -> Option<f64> {
        Some(match selector {
            None => 1.,
            Some(Selector::ControlOperatorCount | Selector::TaggedCountInControl { .. }) => 5.,
            Some(Selector::DormOccupantCount) => f64::from(dorm_occupants),
            Some(Selector::TaggedCountInTradeSum { tag }) => {
                trade_slots.min(possible_tag_count(tag)) as f64
            }
            Some(Selector::TradeStationsWithTaggedGte { tag, min }) => {
                let min = usize::from(*min);
                tagged_trade_rooms(min).min(
                    possible_tag_count(tag)
                        .checked_div(min)
                        .unwrap_or(usize::MAX),
                ) as f64
            }
            Some(Selector::TaggedCountInManuSum { tag }) => {
                factory_slots.min(possible_tag_count(tag)) as f64
            }
            Some(Selector::StatePoolFloored { key, div })
                if GlobalResourceKey::parse(key) == Some(GlobalResourceKey::Passion)
                    && div.is_finite()
                    && *div > 0. =>
            {
                // Before control, Passion comes from scenario input. Power
                // publishes VirtualPower, and optimistic support never writes Passion.
                let bound = *passion_bound.get_or_insert_with(|| {
                    let mut bound = blueprint
                        .initial_global_pool()
                        .get(GlobalResourceKey::Passion)
                        .abs();
                    if !bound.is_finite() || bound.fract() != 0. {
                        return f64::INFINITY;
                    }
                    for &(atom, copies) in &atoms {
                        if let Action::StateProduce { key, amount } = &atom.action {
                            if atom.phase == Phase::StateWrite
                                && GlobalResourceKey::parse(key) == Some(GlobalResourceKey::Passion)
                            {
                                let scale = match atom.selector {
                                    None => 1.,
                                    Some(Selector::DormOccupantCount) => f64::from(dorm_occupants),
                                    _ => return f64::INFINITY,
                                };
                                if !amount.is_finite() || amount.fract() != 0. {
                                    return f64::INFINITY;
                                }
                                bound += copies * amount.abs() * scale;
                            }
                        }
                    }
                    if bound < (1u64 << 48) as f64 {
                        bound
                    } else {
                        f64::INFINITY
                    }
                });
                (bound / div).ceil()
            }
            _ => return None,
        })
    };
    let mut trade = BTreeMap::<&str, f64>::new();
    let mut local_trade = BTreeMap::<&str, f64>::new();
    let mut manu = HashMap::<(&str, Option<RecipeKind>), f64>::new();
    let mut tagged_manu = 0.;
    let mut absolute_budget = 0.;
    for (atom, copies) in atoms
        .iter()
        .copied()
        .filter(|(atom, _)| atom.phase == Phase::GlobalInject)
    {
        let selector = atom.selector.as_ref();
        let (value, scale, slot, weight) = match &atom.action {
            Action::GlobalInjectTradeEff { value } => {
                let family = atom
                    .tag
                    .as_deref()
                    .unwrap_or(crate::control::INJECT_FAMILY_TRADE_GLOBAL_FLAT);
                if let Some(Selector::TaggedCountInCurrentTradeRoom { tag }) = selector {
                    (
                        *value,
                        trade_slots.min(possible_tag_count(tag)) as f64,
                        Some(local_trade.entry(family).or_default()),
                        1.,
                    )
                } else if let Some(Selector::CurrentTradeRoomTaggedGte { tag, min }) = selector {
                    let min = usize::from(*min);
                    let max_rooms = tagged_trade_rooms(min).min(
                        possible_tag_count(tag)
                            .checked_div(min)
                            .unwrap_or(usize::MAX),
                    );
                    (
                        *value,
                        max_rooms as f64,
                        Some(local_trade.entry(family).or_default()),
                        1.,
                    )
                } else {
                    (
                        *value,
                        fixed_scale(selector)?,
                        Some(trade.entry(family).or_default()),
                        1.,
                    )
                }
            }
            Action::GlobalInjectManuEff { value, recipe } => {
                let family = atom
                    .tag
                    .as_deref()
                    .unwrap_or(crate::control::INJECT_FAMILY_MANU_GLOBAL_ALL);
                let recipe = recipe.filter(|recipe| *recipe != RecipeKind::All);
                let weight = match recipe {
                    None => 2.,
                    Some(RecipeKind::Gold | RecipeKind::BattleRecord) => 1.,
                    _ => 0.,
                };
                (
                    *value,
                    fixed_scale(selector)?,
                    Some(manu.entry((family, recipe)).or_default()),
                    weight,
                )
            }
            Action::GlobalInjectManuTaggedEff {
                value,
                recipe,
                target_tag,
            } => {
                let slots = factory_rooms().filter(|room| {
                    matches!(room.product, Some(crate::layout::RoomProduct::Factory { recipe: actual })
                        if matches!(actual, RecipeKind::Gold | RecipeKind::BattleRecord)
                            && recipe.is_none_or(|target| target == actual))
                }).map(|room| room.operator_capacity()).sum::<usize>();
                (
                    *value,
                    fixed_scale(selector)? * slots.min(possible_tag_count(target_tag)) as f64,
                    None,
                    1.,
                )
            }
            Action::GlobalInjectKarlanPrecision { .. } => return None,
            _ => continue,
        };
        // Integer selector scales and bounded half-point values make all sums
        // and the trade global subtraction exact in f64, in any roster order.
        if !value.is_finite() || (2.0_f64 * value).fract() != 0. || !scale.is_finite() {
            return None;
        }
        absolute_budget += copies * value.abs() * scale * weight;
        let signed_scale = matches!(selector, Some(Selector::StatePoolFloored { .. }));
        let upper = if signed_scale {
            value.abs()
        } else {
            value.max(0.)
        } * scale;
        if let Some(slot) = slot {
            *slot = slot.max(upper);
        } else {
            tagged_manu += copies * upper;
        }
    }
    if absolute_budget >= (1u64 << 48) as f64 {
        return None;
    }
    Some(
        trade.values().chain(local_trade.values()).sum::<f64>()
            + tagged_manu
            + manu
                .into_iter()
                .filter_map(|((_, recipe), value)| match recipe {
                    None => Some(2. * value),
                    Some(RecipeKind::Gold | RecipeKind::BattleRecord) => Some(value),
                    _ => None,
                })
                .sum::<f64>(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn select_peak_prefix_winner<'a>(
    mut run: AssignmentRun<'a>,
    plan: &AssignmentPlan,
    pools: &SharedShiftPools,
    control_exclusions: &HashSet<String>,
    enable_producer_pruning: bool,
    groups: BTreeMap<usize, Vec<PreparedPeakControlCandidate<'a>>>,
    offices: &[crate::layout::AssignedOperator],
    observe_control: bool,
) -> Result<PeakPrefixCandidate<'a>> {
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
    let control_pool = &pools.control_pool;
    let trade_pool = &pools.trade_pool;
    let manu_pool = &pools.manu_pool;
    let power_pool = &pools.power_pool;
    let gold_lines = pools.gold_lines;
    let forbid_same_room = &pools.forbid_same_room;

    let mut tagged_operators = HashMap::<String, HashSet<String>>::new();
    if enable_producer_pruning {
        let seeded: HashSet<_> = run.state.assignment.operator_names();
        let producers: HashSet<_> = plan.producers.iter().map(|p| p.operator.as_str()).collect();
        // All subsequent physical production placements use the owned Box,
        // pre-existing assignments, or named Plan producers.
        for (name, instance) in run.instances.iter() {
            if run.operbox.owns(name) || seeded.contains(name) || producers.contains(name.as_str())
            {
                for tag in &instance.tags {
                    tagged_operators
                        .entry(tag.clone())
                        .or_default()
                        .insert(name.clone());
                }
            }
        }
    }
    let mut groups: Vec<_> = groups
        .into_values()
        .map(|group| {
            // A whole Siracusa comparison is the unit of pruning.
            let upper = group
                .iter()
                .map(|candidate| {
                    if !enable_producer_pruning {
                        if candidate.run.state.nomination.is_some()
                            && candidate.run.state.deferred_monster_provider_active
                            || candidate.run.state.nomination.as_ref().is_some_and(|n| {
                                n.operator.as_ref().is_some_and(|op| {
                                    !candidate
                                        .run
                                        .state
                                        .occupancy
                                        .is_blocked_for_anchor(&op.name)
                                })
                            })
                        {
                            f64::INFINITY
                        } else {
                            candidate.policy_upper_bound
                        }
                    } else {
                        reconciled_policy_upper_bound(
                            candidate,
                            plan,
                            control_pool,
                            control_exclusions,
                            &tagged_operators,
                        )
                        .unwrap_or(f64::INFINITY)
                    }
                })
                .fold(f64::NEG_INFINITY, f64::max);
            (upper, group)
        })
        .collect();
    groups.sort_by(|(a_bound, a), (b_bound, b)| {
        b_bound
            .total_cmp(a_bound)
            .then_with(|| a[0].stable_order.cmp(&b[0].stable_order))
    });
    let cancel = run.options.cancel.clone();
    let mut best: Option<PeakPrefixCandidate<'_>> = None;
    let mut pruned = 0;
    for (upper, group) in groups {
        cancel.check()?;
        if should_prune_peak_candidate(
            enable_producer_pruning,
            best.as_ref().map(|c| c.policy_sort_key),
            upper,
        ) {
            pruned += 1;
            continue;
        }
        let compare_actual = group.len() > 1;
        let mut group_best: Option<([i64; 4], PeakPrefixCandidate<'_>)> = None;
        for prepared in group {
            cancel.check()?;
            let Some(candidate) = finish_peak_prefix_candidate(
                prepared.run,
                plan,
                control_pool,
                control_exclusions,
                trade_pool,
                manu_pool,
                power_pool,
                gold_lines,
                forbid_same_room,
                prepared.stable_order,
                prepared.optional_precision,
                offices,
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
            run.state.assignment.construction_warnings.push(
                "control: no peak prefix satisfied the admitted Plan; ordinary vacancies retained"
                    .into(),
            );
            finish_peak_prefix_candidate(
                run,
                plan,
                control_pool,
                control_exclusions,
                trade_pool,
                manu_pool,
                power_pool,
                gold_lines,
                forbid_same_room,
                0,
                false,
                offices,
            )?
            .ok_or_else(|| Error::msg("ordinary prefix unexpectedly requires optional precision"))?
        }
    };
    observe!(
        "peak_prefix_winner mask={} policy_sort_key={:?} pruned_groups={pruned} control={:?}",
        best.stable_order,
        best.policy_sort_key,
        best.run
            .state
            .assignment
            .control_operators()
            .iter()
            .map(|op| op.name.as_str())
            .collect::<Vec<_>>()
    );
    Ok(best)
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
) -> Result<Option<PeakPrefixCandidate<'a>>> {
    let original_control = run.state.assignment.control_operators();
    finish_peak_trade_prefix(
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
            &run.state.assignment,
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
    let control_changed = original_control != run.state.assignment.control_operators();
    reconcile_peak_nomination(
        &mut run,
        plan,
        control_pool,
        control_exclusions,
        offices,
        control_changed,
    )?;
    if !super::super::office_control::saileach_office_is_legal(
        run.blueprint,
        &run.state.assignment,
        plan,
        run.instances,
        run.table,
        run.state
            .nomination
            .as_ref()
            .map(|n| (n, &run.state.occupancy)),
    ) {
        return Ok(None);
    }
    let policy_sort_key = match run.options.dynamic_producer_policy {
        ScoringPolicyId::ControlInjectRawSumV0 => {
            let final_layout = run.resolve_snapshot(true)?;
            let inject_score = control_inject_policy_sort_key_for_assignment(
                &final_layout,
                run.blueprint,
                &run.state.assignment,
                run.instances,
            );
            inject_score + karlan_precision_trade_gain_pct(&run, &final_layout)?
        }
        ScoringPolicyId::TradeManufactureWeightedEfficiencyV1 => {
            run.ensure_production_snapshots_fresh()?;
            let (trade_millis, manufacture_millis) =
                trade_manufacture_efficiency_millis_totals(&run.state.assignment);
            crate::scoring::evaluate_trade_manufacture_weighted_efficiency_millis(
                trade_millis,
                manufacture_millis,
                run.options.trade_manufacture_weights,
            )? as f64
        }
    };
    Ok(Some(PeakPrefixCandidate {
        policy_sort_key,
        stable_order,
        optional_precision,
        run,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_peak_trade_prefix(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
    base_trade_pool: &TradePool,
    power_pool: &PowerPool,
    gold_lines: u32,
) -> Result<()> {
    place_system_producers_with_occupancy(
        run.blueprint,
        run.operbox,
        &plan.producers,
        &mut run.state.assignment,
        &mut run.state.occupancy,
        run.options.mood_model.as_deref(),
    )?;
    run.mark_production_dirty();
    if !run.options.auto_rotation
        && !run
            .operbox
            .owns(crate::layout::deferred_support::ULPIANUS_NAME)
    {
        run.state.occupancy.mark_branch_disabled(
            "深巡",
            crate::layout::BranchDisableScope::Facility(FacilityKind::TradePost),
        );
    }
    let layout = run.resolve_snapshot(true)?;
    let mut trade_pool = base_trade_pool.clone();
    if karlan_precision_active(&layout.global_inject) {
        add_owned_jie_market_to_trade_pool(&mut trade_pool, run.operbox, run.instances, run.table);
    }
    assign_power_stations_with_occupancy(
        run.blueprint,
        power_pool,
        run.table,
        &layout,
        run.options,
        &mut run.state.assignment,
        &mut run.state.occupancy,
        run.instances,
    )?;
    run.mark_production_dirty();
    // heuristic：与制造站一样，逐房填充并立即提交占用。
    assign_trade_remainder_with_occupancy(
        run.blueprint,
        &trade_pool,
        run.table,
        run.instances,
        gold_lines,
        run.options,
        run.operbox,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )?;
    run.mark_production_dirty();
    finalize_deferred_monster_claim(run, plan, control_pool, control_exclusions)?;
    Ok(())
}

/// Production keeps first claim on the nominee. If it or the proposed control
/// roster was lost, re-open only discretionary control seats on the *fixed*
/// production assignment. No production pool or production search is needed.
pub(super) fn reconcile_peak_nomination(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    pool: &ControlPool,
    exclusions: &HashSet<String>,
    offices: &[crate::layout::AssignedOperator],
    control_changed: bool,
) -> Result<()> {
    let production_has_perception_pair =
        super::super::office_control::has_e2_perception_pair(run.blueprint, &run.state.assignment);
    let previous_nomination = run.state.nomination.take();
    if production_has_perception_pair
        && run
            .blueprint
            .rooms_of(FacilityKind::Office)
            .first()
            .is_some_and(|room| {
                room.level >= 2 && run.state.assignment.operators_in(&room.id).is_empty()
            })
    {
        if let Some(operator) = offices.iter().find(|operator| {
            operator.name == "絮雨"
                && operator.elite >= 2
                && !run.state.occupancy.is_blocked(
                    &operator.name,
                    Some(FacilityKind::Office),
                    false,
                )
        }) {
            run.state.nomination = Some(super::super::office_control::Nomination {
                operator: Some(operator.clone()),
                contact: previous_nomination
                    .as_ref()
                    .map_or(0, |nomination| nomination.contact),
            });
            return Ok(());
        }
    }
    let Some(nomination) = previous_nomination else {
        return Ok(());
    };
    let speculative_whisperain_lost = !production_has_perception_pair
        && nomination
            .operator
            .as_ref()
            .is_some_and(|operator| operator.name == "絮雨");
    let occupied = nomination.operator.as_ref().is_some_and(|op| {
        run.state
            .occupancy
            .is_blocked(&op.name, Some(FacilityKind::Office), false)
            && !run
                .state
                .assignment
                .rooms_of_kind(run.blueprint, FacilityKind::Office)
                .any(|r| r.operators.iter().any(|o| o.name == op.name))
    });
    if !occupied && !control_changed && !speculative_whisperain_lost {
        run.state.nomination = Some(nomination);
        return Ok(());
    }
    let mut stage = crate::profile::start_solver_stage("office_control", "occupancy_retry");
    let (required, excluded) = run
        .state
        .peak_control_dynamic_set
        .clone()
        .unwrap_or_default();
    let mut protected = run.control_prefix_names.clone();
    protected.extend(required.iter().cloned());
    if let Some(claim) = &run.state.resolved_deferred_control_claim {
        for anchor in claim
            .anchors
            .iter()
            .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
        {
            protected.insert(anchor.operator.clone());
        }
    }
    let mut trial_assignment = run.state.assignment.clone();
    let mut trial_occupancy = run.state.occupancy.clone();
    let control_room_id = RoomId::from("control");
    trial_assignment.remove_operators_where(|room, op| {
        if room == &control_room_id && !protected.contains(&op.name) {
            trial_occupancy.revoke_seat_in_room(&op.name, &control_room_id);
            true
        } else {
            false
        }
    });
    let effective_mood = run.options.effective_mood()?;
    let ctx = crate::layout::resolve_control_input_layout(
        run.blueprint,
        &trial_assignment,
        run.instances,
        run.table,
        effective_mood,
    )?;
    let prepared_offices = super::super::office_control::PreparedOffices::for_plan(
        run.blueprint,
        &trial_assignment,
        plan,
        pool,
        &ctx,
        run.options,
        offices,
        &trial_occupancy,
    )?;
    if let Some(choice) = super::super::office_control::choose_with_prepared_offices(
        run.blueprint,
        &trial_assignment,
        plan,
        run.operbox,
        pool,
        run.instances,
        run.table,
        &ctx,
        run.options,
        offices,
        &trial_occupancy,
        &required,
        &excluded.union(exclusions).cloned().collect(),
        &plan.control_candidate_requirements,
        true,
        prepared_offices.as_ref(),
        |a, r, o| {
            Ok(crate::layout::plan_admits_workplace_candidate(
                run.blueprint,
                plan,
                a,
                r,
                o,
                run.instances,
                run.table,
            ))
        },
    )? {
        run.state.assignment = choice.assignment;
        run.state.occupancy = choice.occupancy;
        run.state.nomination = Some(choice.nomination);
        run.mark_production_dirty();
    } else {
        run.state.nomination = Some(Default::default());
    }
    stage.finish();
    Ok(())
}

/// Only compare *existing* Siracusa producer branches, each with its already
/// selected production roster. This calculation cannot select any worker.
fn completed_production_key(candidate: &PeakPrefixCandidate<'_>) -> Result<[i64; 4]> {
    let mut trial = candidate.run.clone();
    if let Some(nomination) = trial.state.nomination.clone() {
        nomination.place_with_occupancy(
            trial.blueprint,
            &mut trial.state.assignment,
            &mut trial.state.occupancy,
        );
        if nomination.operator.is_some() {
            trial.mark_production_dirty();
        }
    }
    trial.ensure_production_snapshots_fresh()?;
    let mut lmd = 0.;
    let mut shards = 0.;
    let mut manu = crate::Efficiency::ZERO;
    for e in trial
        .state
        .assignment
        .iter_rooms()
        .filter_map(|r| r.efficiency.as_ref())
    {
        lmd += e.trade_output_per_day;
        shards += e.trade_originium_shards_per_day;
        manu += e.manufacture_final_efficiency;
    }
    Ok([
        (lmd * 1000.).round() as i64,
        (shards * 1000.).round() as i64,
        (manu.as_f64() * 1000.).round() as i64,
        trial.state.nomination.as_ref().map_or(0, |n| n.contact),
    ])
}

pub(super) fn fill_peak_manufacture(
    run: &mut AssignmentRun<'_>,
    manu_pool: &crate::pool::ManuPool,
    forbid_same_room: &[(String, String)],
) -> Result<()> {
    assign_manufacture_lines_with_occupancy(
        run.blueprint,
        run.operbox,
        run.instances,
        manu_pool,
        run.table,
        run.options,
        forbid_same_room,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )?;
    run.mark_production_dirty();
    Ok(())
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
        &run.state.assignment,
        Some(run.instances),
        Some(run.table),
        layout,
    );
    let effective_mood = run.options.effective_mood()?;
    let mut gain = crate::Efficiency::ZERO;
    for room in trade_rooms {
        if room.operators.is_empty() {
            continue;
        }
        let mut input = crate::trade::TradeRoomInput {
            level: room.level,
            operators: room.operators,
            order_count: None,
            mood: effective_mood,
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

/// 从统一 plan 的 constraints 提取 forbid-same-room 名对，供制造 anchor 房搜索排除。
pub(in crate::layout::assign) fn forbid_same_room_pairs(
    plan: &AssignmentPlan,
) -> Vec<(String, String)> {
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
