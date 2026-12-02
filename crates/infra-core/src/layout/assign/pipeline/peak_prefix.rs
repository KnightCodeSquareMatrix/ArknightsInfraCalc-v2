use std::collections::{BTreeMap, HashSet};

use crate::error::{Error, Result};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::orchestrate::AssignmentPlan;
use crate::layout::BranchDisableScope;
use crate::pool::{
    add_owned_jie_market_to_trade_pool, karlan_precision_active, ControlPool, PowerPool, TradePool,
};
use crate::scoring::{evaluate_trade_manufacture_weighted_efficiency, ScoringPolicyId};
use crate::search::control_inject_policy_sort_key_for_assignment;

use super::super::manufacture_fill::assign_manufacture_lines_with_occupancy;
use super::super::power_fill::assign_power_stations_with_occupancy;
use super::super::producer_fill::{
    assign_dorm_producers_with_occupancy, cleanup_unused_sphinx_urrbian_dorm_anchor_with_occupancy,
    place_system_producers_with_occupancy,
};
use super::super::run::AssignmentRun;
use super::super::trade_fill::assign_trade_remainder_with_occupancy;
use super::cache::SharedShiftPools;
use super::monster_deferred::finalize_deferred_monster_claim;
use super::peak_control::PreparedPeakControlCandidate;
use super::shadow_branch::trade_manufacture_efficiency_totals;

const SPHINX_NAME: &str = "深巡";
const ULPIANUS_NAME: &str = "乌尔比安";

pub(super) struct PeakPrefixCandidate<'a> {
    pub(super) run: AssignmentRun<'a>,
    pub(super) policy_sort_key: f64,
    pub(super) stable_order: usize,
    pub(super) optional_precision: bool,
    pub(super) used_trade_joint: bool,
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

    let mut groups: Vec<_> = groups.into_values().collect();
    // A retry can change the control ledger. Its previous score is not
    // an upper bound. Never prune one side of a Siracusa comparison.
    let upper = |g: &[PreparedPeakControlCandidate<'_>]| {
        g.iter()
            .map(|p| {
                if p.run.state.nomination.is_some() && p.run.state.deferred_monster_provider_active
                    || p.run.state.nomination.as_ref().is_some_and(|n| {
                        n.operator
                            .as_ref()
                            .is_some_and(|o| !p.run.state.occupancy.is_blocked_for_anchor(&o.name))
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
        "peak_prefix_winner mask={} policy_sort_key={:?} control={:?}",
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
    if run.state.nomination.is_some() {
        let changed = original_control != run.state.assignment.control_operators();
        reconcile_peak_nomination(
            &mut run,
            plan,
            control_pool,
            control_exclusions,
            offices,
            changed,
        )?;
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
            let (trade_total, manufacture_total) =
                trade_manufacture_efficiency_totals(&run.state.assignment);
            evaluate_trade_manufacture_weighted_efficiency(
                trade_total,
                manufacture_total,
                run.options.trade_manufacture_weights,
            )
            .sort_key_millis as f64
        }
    };
    Ok(Some(PeakPrefixCandidate {
        policy_sort_key,
        stable_order,
        optional_precision,
        used_trade_joint,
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
) -> Result<bool> {
    place_system_producers_with_occupancy(
        run.blueprint,
        run.operbox,
        &plan.producers,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )?;
    run.mark_production_dirty();
    if !run.options.auto_rotation {
        assign_dorm_producers_with_occupancy(
            run.blueprint,
            run.operbox,
            run.instances,
            &mut run.state.assignment,
            &mut run.state.occupancy,
        )?;
        run.mark_production_dirty();
    }
    if !run.options.auto_rotation
        && !operator_is_in_normal_base(run.blueprint, &run.state.assignment, ULPIANUS_NAME)
    {
        // Deepcolor's trade bonus requires Ulpianus to remain in the normal base.
        // This pipeline does not place Ulpianus beyond the producer anchor, so
        // exclude Deepcolor from every subsequent peak trade branch without marking a Seat.
        run.state.occupancy.mark_branch_disabled(
            SPHINX_NAME,
            BranchDisableScope::Facility(FacilityKind::TradePost),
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
    let joint = super::super::trade_joint::assign_trade_joint_with_occupancy(
        run.blueprint,
        &trade_pool,
        run.table,
        run.instances,
        run.options,
        Some(run.durin_plan),
        Some(plan),
        None,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    )?;
    if !joint {
        assign_trade_remainder_with_occupancy(
            run.blueprint,
            &trade_pool,
            run.table,
            run.instances,
            gold_lines,
            run.options,
            Some(run.durin_plan),
            &plan.anchors,
            &mut run.state.assignment,
            &mut run.state.occupancy,
        )?;
    }
    run.mark_production_dirty();
    cleanup_unused_sphinx_urrbian_dorm_anchor_with_occupancy(
        run.blueprint,
        &mut run.state.assignment,
        &mut run.state.occupancy,
    );
    run.mark_production_dirty();
    finalize_deferred_monster_claim(run, plan, control_pool, control_exclusions)?;
    Ok(joint)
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
    let Some(nomination) = run.state.nomination.take() else {
        return Ok(());
    };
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
    if !occupied && !control_changed {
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
    let ctx = crate::layout::resolve_control_input_layout(
        run.blueprint,
        &trial_assignment,
        run.instances,
        run.table,
        run.options.mood,
        Some(run.durin_plan),
    )?;
    if let Some(choice) = super::super::office_control::choose_with_occupancy(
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
        |a, r, o| crate::layout::plan_admits_workplace_candidate(run.blueprint, plan, a, r, o),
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
