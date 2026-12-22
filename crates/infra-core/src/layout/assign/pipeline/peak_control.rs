use std::collections::{BTreeMap, HashSet};

use crate::error::Result;
use crate::layout::blueprint::FacilityKind;
use crate::layout::orchestrate::AssignmentPlan;
use crate::pool::{ControlPool, TradePool};
use crate::search::{
    control_entry_deferred_trade_tags, control_inject_policy_sort_key_upper_bound,
};
use crate::skill_table::SkillTable;

use super::super::control_fill::{
    assign_control_matching_dynamic_set_with_saileach_occupancy,
    assign_control_with_saileach_occupancy,
};
use super::super::run::AssignmentRun;
use super::cache::{
    build_cached_peak_control_groups, build_peak_control_cache_key,
    restore_cached_peak_control_groups, PeakControlPrepareCache, SharedShiftPools,
};

pub(super) struct PreparedPeakControlCandidate<'a> {
    pub(super) run: AssignmentRun<'a>,
    pub(super) policy_upper_bound: f64,
    pub(super) stable_order: usize,
    pub(super) optional_precision: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_peak_control_groups<'a>(
    run: &AssignmentRun<'a>,
    plan: &AssignmentPlan,
    pools: &SharedShiftPools,
    control_exclusions: &HashSet<String>,
    peak_control_cache: &mut PeakControlPrepareCache,
    observe_control: bool,
) -> Result<(
    BTreeMap<usize, Vec<PreparedPeakControlCandidate<'a>>>,
    Vec<crate::layout::AssignedOperator>,
)> {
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
    let blueprint = run.blueprint;
    let operbox = run.operbox;
    let instances = run.instances;
    let table = run.table;
    let options = run.options;
    let control_pool = &pools.control_pool;
    let dynamic_producers = pools
        .dynamic_producers
        .as_deref()
        .expect("peak non-auto pools include dynamic_producers");
    let all_dynamic: HashSet<_> = dynamic_producers.iter().cloned().collect();
    let joint = !blueprint.rooms_of(FacilityKind::Office).is_empty();
    let effective_mood = options.effective_mood()?;
    let producer_layout = if joint {
        crate::layout::resolve::resolve_control_input_layout_with_optimistic_supports(
            blueprint,
            &run.state.assignment,
            operbox,
            instances,
            table,
            effective_mood,
            options.support_combinations_enable,
            options.auto_rotation,
            &run.state.occupancy.project_blocking_names(None),
            false,
        )?
    } else {
        run.resolve_snapshot(false)?
    };
    let initial_control_names: HashSet<_> = run
        .state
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
        &run.state.assignment,
        instances,
        &producer_layout,
        &run.state.occupancy,
        control_exclusions,
        run.state.deferred_monster_provider_active,
        options.support_combinations_enable,
    )?;
    let groups = if let Some((_, cached_groups)) = peak_control_cache
        .entries
        .iter()
        .find(|(key, _)| *key == cache_key)
    {
        restore_cached_peak_control_groups(run, control_exclusions, cached_groups)
    } else {
        // Only the original dynamic-producer masks may reach production.
        let mut built_groups = BTreeMap::<usize, Vec<PreparedPeakControlCandidate<'_>>>::new();
        let prepared_offices = super::super::office_control::PreparedOffices::for_plan(
            blueprint,
            &run.state.assignment,
            plan,
            control_pool,
            &producer_layout,
            options,
            &offices,
            &run.state.occupancy,
        )?;
        let paper_context = if joint {
            super::super::office_control::PaperSharedContext::for_plan(
                blueprint,
                &run.state.assignment,
                plan,
                operbox,
                instances,
                table,
                &producer_layout,
                options,
                &offices,
                &run.state.occupancy,
                false,
                prepared_offices.as_ref(),
            )?
        } else {
            None
        };
        for mask in 0..(1usize << dynamic_producers.len()) {
            options.cancel.check()?;
            let required: HashSet<_> = dynamic_producers
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1usize << index) != 0)
                .map(|(_, producer)| producer.clone())
                .collect();
            let excluded: HashSet<_> = all_dynamic.difference(&required).cloned().collect();
            if observe_control {
                let mut required_log: Vec<_> = required.iter().cloned().collect();
                required_log.sort();
                let mut excluded_log: Vec<_> = excluded.iter().cloned().collect();
                excluded_log.sort();
                observe!(
                    "producer_mask mask={mask} required={required_log:?} excluded={excluded_log:?}"
                );
            }
            // Pins cannot be replaced by fill. Reject impossible masks before
            // cloning the run, filtering the pool, or settling control candidates.
            if !initial_control_names.is_disjoint(&excluded) {
                observe!("prepare_return_none mask={mask} reason=dynamic_fixed_prefix_conflict");
                continue;
            }
            if initial_control_names.union(&required).count() > 5 {
                observe!("prepare_return_none mask={mask} reason=dynamic_required_over_capacity");
                continue;
            }
            let candidate = if joint {
                let all_excluded: HashSet<String> =
                    excluded.union(control_exclusions).cloned().collect();
                super::super::office_control::choose_with_paper_context(
                    blueprint,
                    &run.state.assignment,
                    plan,
                    operbox,
                    control_pool,
                    instances,
                    table,
                    &producer_layout,
                    options,
                    &offices,
                    &run.state.occupancy,
                    &required,
                    &all_excluded,
                    &plan.control_candidate_requirements,
                    false,
                    prepared_offices.as_ref(),
                    paper_context.as_ref(),
                    |a, r, o| {
                        Ok(crate::layout::plan_admits_workplace_candidate(
                            blueprint, plan, a, r, o, instances, table,
                        ))
                    },
                )?
                .map(|choice| {
                    let mut trial = run.clone();
                    trial.state.assignment = choice.assignment;
                    trial.state.occupancy = choice.occupancy;
                    trial.state.occupancy.replace_facility_branch_disabled(
                        FacilityKind::ControlCenter,
                        all_excluded,
                    );
                    trial.state.peak_control_dynamic_set = Some((required, excluded));
                    trial.state.nomination = Some(choice.nomination);
                    trial.mark_production_dirty();
                    prepared_control(trial, &producer_layout, &initial_control_names, mask)
                })
                .transpose()?
            } else {
                prepare_peak_control_candidate(
                    run,
                    plan,
                    control_pool,
                    &producer_layout,
                    control_exclusions,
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
        let cached_groups =
            build_cached_peak_control_groups(blueprint, &run.state.occupancy, &built_groups);
        peak_control_cache.entries.push((cache_key, cached_groups));
        built_groups
    };
    Ok((groups, offices))
}

/// 从同一个 execute/producer seed 运行完整生产候选前缀。
/// control 的选择会改变 `occupancy`、producer/dorm、power、贸易与制造上下文，因此这些阶段
/// 必须作为一个候选整体推进；轮换与导出只消费最终胜者。

fn control_layout_for_upper_bound(
    run: &AssignmentRun<'_>,
    producer_layout: &crate::layout::LayoutContext,
) -> Result<crate::layout::LayoutContext> {
    let operators: Vec<_> = run
        .state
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
        run.options.effective_mood()?,
        producer_layout,
        run.table,
    );
    let mut layout = producer_layout.clone();
    layout.global = result.global;
    layout.global_inject = result.inject;
    Ok(layout)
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
    )?))
}

fn has_optional_precision(
    run: &AssignmentRun<'_>,
    initial_control_names: &HashSet<String>,
) -> bool {
    run.state.assignment.control_operators().iter().any(|op| {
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
) -> Result<PreparedPeakControlCandidate<'a>> {
    let optional_precision = has_optional_precision(&run, initial_control_names);
    let control_layout = control_layout_for_upper_bound(&run, producer_layout)?;
    Ok(PreparedPeakControlCandidate {
        policy_upper_bound: control_inject_policy_sort_key_upper_bound(
            &control_layout,
            run.blueprint,
            run.table,
        ),
        stable_order,
        optional_precision,
        run,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fill_peak_control(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    producer_layout: &crate::layout::LayoutContext,
    control_exclusions: &HashSet<String>,
    dynamic_set: Option<(&HashSet<String>, &HashSet<String>)>,
    saileach_best_office_pct: Option<f64>,
    stable_order: usize,
) -> Result<bool> {
    run.state.peak_control_dynamic_set = dynamic_set.map(|(required, excluded)| {
        (
            required.iter().cloned().collect(),
            excluded.iter().cloned().collect(),
        )
    });
    run.state.peak_control_saileach_best_office_pct = saileach_best_office_pct;
    if let Some((_, excluded)) = dynamic_set {
        run.state.occupancy.replace_facility_branch_disabled(
            FacilityKind::ControlCenter,
            control_exclusions.iter().chain(excluded.iter()).cloned(),
        );
    } else {
        run.state.occupancy.replace_facility_branch_disabled(
            FacilityKind::ControlCenter,
            control_exclusions.iter().cloned(),
        );
    }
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
        .state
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
    if run.state.assignment.control_operators().len() < 5 {
        if let Some((required, excluded)) = dynamic_set {
            if !assign_control_matching_dynamic_set_with_saileach_occupancy(
                &mut run.state.assignment,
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
                &mut run.state.occupancy,
            )? {
                observe!(
                    "prepare_return_none mask={stable_order} reason=dynamic_control_no_legal_fill"
                );
                return Ok(false);
            }
        } else {
            assign_control_with_saileach_occupancy(
                &mut run.state.assignment,
                control_pool,
                run.table,
                producer_layout,
                run.options,
                &plan.control_candidate_requirements,
                control_exclusions,
                saileach_best_office_pct,
                saileach_required,
                None,
                &mut run.state.occupancy,
            )?;
        }
        run.mark_production_dirty();
    }
    if let Some((required, excluded)) = dynamic_set {
        let control_names: HashSet<String> = run
            .state
            .assignment
            .control_operators()
            .into_iter()
            .map(|op| op.name)
            .collect();
        if !required.is_subset(&control_names) || !control_names.is_disjoint(excluded) {
            let selected_names: Vec<_> = run
                .state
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

/// 只为拥有实际贸易标签消费者的动态中枢 producer 建候选；按 atom 结构识别，
/// 不枚举任何消费方人员套餐。
pub(super) fn dynamic_producer_candidates(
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
                skill.atoms.iter().any(|atom| {
                    matches!(
                        atom.selector.as_ref(),
                        Some(crate::types::Selector::TaggedCountInManuSum { tag })
                            if manu_tags.contains(tag.as_str())
                    ) || matches!(
                        &atom.action,
                        crate::types::Action::GlobalInjectManuTaggedEff { target_tag, .. }
                            if manu_tags.contains(target_tag.as_str())
                    )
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
