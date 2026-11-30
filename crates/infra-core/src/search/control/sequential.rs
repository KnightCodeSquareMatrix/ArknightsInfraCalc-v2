use std::cell::Cell;
use std::collections::HashSet;

use crate::control::{
    solve_control, ControlCenterResult, ControlEffectKey, ControlOperator, ControlRoomInput,
};
use crate::error::Result;
use crate::mood::MoodModel;
use crate::pool::{ControlPool, ControlPoolEntry};
use crate::skill_table::SkillTable;

use super::policy::evaluate_control_policy;
use super::{ControlSearchHit, ControlSearchOptions};

macro_rules! observe_control_log {
    ($enabled:expr, $($arg:tt)*) => {
        if $enabled {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr().lock(),
                "[INFRA-CONTROL-OBSERVE] {}",
                format_args!($($arg)*)
            );
        }
    };
}

struct SequentialSearchCtx<'a> {
    entries: Vec<&'a ControlPoolEntry>,
    table: &'a SkillTable,
    options: &'a ControlSearchOptions,
    model: &'a MoodModel,
    eligibility: Option<&'a (dyn Fn(&[String]) -> bool + Sync)>,
    capacity: usize,
    observe_control: bool,
    settlements: Cell<usize>,
    skipped_regions: Cell<usize>,
}

impl<'a> SequentialSearchCtx<'a> {
    fn evaluate(&self, ops: &[ControlOperator]) -> ControlCenterResult {
        self.settlements.set(self.settlements.get() + 1);
        solve_control(
            &ControlRoomInput {
                operators: ops.to_vec(),
                mood: self.options.mood,
                layout: self.options.layout.clone(),
            },
            self.table,
        )
    }

    fn evaluate_legal(&self, ops: &[ControlOperator]) -> Option<ControlCenterResult> {
        let control: Vec<_> = ops.iter().map(|op| (op.name.clone(), op.elite)).collect();
        if self.model.control_global_recovery_has_conflict(&control) {
            return None;
        }
        let result = self.evaluate(ops);
        if result.effect_ledger.has_conflicting_effect_sources()
            || !(!ops.iter().any(|op| op.name == "琴柳")
                || self.options.saileach_required
                || self.options.saileach_best_office_pct.is_none_or(|best| {
                    let other: Vec<_> =
                        ops.iter().filter(|op| op.name != "琴柳").cloned().collect();
                    5.0 + best + self.evaluate(&other).office_hire_spd_pct < 30.0
                }))
        {
            return None;
        }
        Some(result)
    }

    fn group_count(ops: &[ControlOperator], candidates: &HashSet<String>) -> usize {
        ops.iter()
            .filter(|op| candidates.contains(&op.name))
            .count()
    }

    // Necessary residual group checks, not a combination witness or extra bind.
    fn groups_can_fit(&self, ops: &[ControlOperator]) -> bool {
        self.options
            .candidate_requirements
            .iter()
            .all(|(candidates, min)| {
                let deficit = usize::from(*min).saturating_sub(Self::group_count(ops, candidates));
                deficit <= self.capacity.saturating_sub(ops.len())
                    && deficit
                        <= self
                            .entries
                            .iter()
                            .filter(|entry| {
                                candidates.contains(&entry.name)
                                    && !ops.iter().any(|op| op.name == entry.name)
                            })
                            .count()
            })
    }

    // None means the region has no supported target in this fixed context.
    // Its candidates cannot improve the region, so do not settle them just to
    // obtain another zero. Required-group ranking still treats it as zero.
    fn region_value(&self, result: &ControlCenterResult, region: usize) -> Option<f64> {
        match region {
            0 => Some(
                result
                    .effect_ledger
                    .value(ControlEffectKey::TRADE_GLOBAL_EFFICIENCY),
            ),
            1 => Some(
                result
                    .effect_ledger
                    .value(ControlEffectKey::MANUFACTURE_GLOBAL_PRODUCTIVITY),
            ),
            // Runtime has no mastery-in-progress input: training stays unsupported.
            2 => None,
            3 if self.options.layout.office_room_count > 0 => Some(result.office_hire_spd_pct),
            4 if self.options.layout.meeting_room_count > 0 => Some(result.meeting_speed_pct),
            _ => None,
        }
    }

    fn accepts_complete(&self, ops: &[ControlOperator]) -> bool {
        if ops.len() != self.capacity {
            return true;
        }
        let names: Vec<_> = ops.iter().map(|op| op.name.clone()).collect();
        self.eligibility.is_none_or(|accept| accept(&names))
    }

    fn prefix_names<'b>(&self, selected: &'b [ControlOperator]) -> Option<Vec<&'b str>> {
        self.observe_control.then(|| {
            selected
                .iter()
                .map(|op| op.name.as_str())
                .collect::<Vec<_>>()
        })
    }
}

fn evaluate_legal_prefix(ctx: &SequentialSearchCtx<'_>) -> Option<Vec<ControlOperator>> {
    let selected: Vec<ControlOperator> = ctx
        .entries
        .iter()
        .filter(|entry| ctx.options.must_include.contains(&entry.name))
        .map(|entry| entry.to_control_operator())
        .collect();
    if selected.len() != ctx.options.must_include.len() || selected.len() > ctx.capacity {
        observe_control_log!(
            ctx.observe_control,
            "search_control initial_prefix={:?} must_include={:?} capacity={} rejected=missing_or_over_capacity_required",
            selected.iter().map(|op| &op.name).collect::<Vec<_>>(),
            ctx.options.must_include.iter().collect::<std::collections::BTreeSet<_>>(),
            ctx.capacity
        );
        return None;
    }
    if ctx.evaluate_legal(&selected).is_none() {
        observe_control_log!(
            ctx.observe_control,
            "search_control initial_prefix={:?} rejected=illegal_required_prefix",
            selected.iter().map(|op| &op.name).collect::<Vec<_>>()
        );
        return None;
    }
    Some(selected)
}

fn select_required_groups(
    ctx: &SequentialSearchCtx<'_>,
    selected: &mut Vec<ControlOperator>,
) -> bool {
    for (candidates, min_count) in &ctx.options.candidate_requirements {
        while SequentialSearchCtx::group_count(selected, candidates) < usize::from(*min_count) {
            let prefix = ctx.prefix_names(selected);
            if ctx.observe_control {
                let mut group_names: Vec<_> = candidates.iter().map(String::as_str).collect();
                group_names.sort_unstable();
                observe_control_log!(
                    ctx.observe_control,
                    "control_step stage=required_group prefix={prefix:?} group_candidates={group_names:?} min_count={min_count}"
                );
            }
            let mut ranked = Vec::new();
            for entry in &ctx.entries {
                if !candidates.contains(&entry.name)
                    || selected.iter().any(|op| op.name == entry.name)
                {
                    continue;
                }
                let mut trial = selected.clone();
                trial.push(entry.to_control_operator());
                let trial_names = ctx.prefix_names(&trial);
                if trial.len() > ctx.capacity {
                    observe_control_log!(
                        ctx.observe_control,
                        "control_try stage=required_group prefix={prefix:?} candidate={} result=rejected_capacity trial={trial_names:?}",
                        entry.name
                    );
                    continue;
                }
                let Some(result) = ctx.evaluate_legal(&trial) else {
                    observe_control_log!(
                        ctx.observe_control,
                        "control_try stage=required_group prefix={prefix:?} candidate={} result=rejected_legal_constraint trial={trial_names:?}",
                        entry.name
                    );
                    continue;
                };
                if !ctx.groups_can_fit(&trial) {
                    observe_control_log!(
                        ctx.observe_control,
                        "control_try stage=required_group prefix={prefix:?} candidate={} result=rejected_min_count_residual trial={trial_names:?}",
                        entry.name
                    );
                    continue;
                }
                if !ctx.accepts_complete(&trial) {
                    observe_control_log!(
                        ctx.observe_control,
                        "control_try stage=required_group prefix={prefix:?} candidate={} result=rejected_complete_eligibility trial={trial_names:?}",
                        entry.name
                    );
                    continue;
                }
                ranked.push((
                    *entry,
                    [
                        ctx.region_value(&result, 0).unwrap_or(0.0),
                        ctx.region_value(&result, 1).unwrap_or(0.0),
                        ctx.region_value(&result, 2).unwrap_or(0.0),
                        ctx.region_value(&result, 3).unwrap_or(0.0),
                        ctx.region_value(&result, 4).unwrap_or(0.0),
                    ],
                ));
            }
            ranked.sort_by(|(a, av), (b, bv)| {
                bv.iter()
                    .zip(av)
                    .map(|(b, a)| b.total_cmp(a))
                    .find(|order| !order.is_eq())
                    .unwrap_or_else(|| a.name.cmp(&b.name))
            });
            let Some((entry, _)) = ranked.first() else {
                observe_control_log!(
                    ctx.observe_control,
                    "control_step stage=required_group prefix={prefix:?} result=no_candidate"
                );
                return false;
            };
            observe_control_log!(
                ctx.observe_control,
                "control_select stage=required_group prefix={prefix:?} candidate={} ranked={:?}",
                entry.name,
                ranked
                    .iter()
                    .map(|(candidate, scores)| (&candidate.name, scores))
                    .collect::<Vec<_>>()
            );
            selected.push(entry.to_control_operator());
        }
    }
    true
}

fn select_regional_optima(ctx: &SequentialSearchCtx<'_>, selected: &mut Vec<ControlOperator>) {
    // Regional effective maxima. A later region never changes an earlier seat.
    for region in 0..5 {
        if selected.len() >= ctx.capacity {
            break;
        }
        let prefix = ctx.prefix_names(selected);
        let before = ctx.evaluate(selected);
        let Some(before_score) = ctx.region_value(&before, region) else {
            ctx.skipped_regions.set(ctx.skipped_regions.get() + 1);
            observe_control_log!(
                ctx.observe_control,
                "control_step stage=regional region={region} result=unsupported_or_absent"
            );
            continue;
        };
        observe_control_log!(
            ctx.observe_control,
            "control_step stage=regional region={region} prefix={prefix:?} current_score={before_score}"
        );
        let mut best: Option<(&ControlPoolEntry, f64)> = None;
        for entry in &ctx.entries {
            if selected.iter().any(|op| op.name == entry.name) {
                continue;
            }
            let mut trial = selected.clone();
            trial.push(entry.to_control_operator());
            let trial_names = ctx.prefix_names(&trial);
            let Some(result) = ctx.evaluate_legal(&trial) else {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=regional region={region} prefix={prefix:?} candidate={} result=rejected_legal_constraint trial={trial_names:?}",
                    entry.name
                );
                continue;
            };
            if !ctx.groups_can_fit(&trial) {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=regional region={region} prefix={prefix:?} candidate={} result=rejected_min_count_residual trial={trial_names:?}",
                    entry.name
                );
                continue;
            }
            let Some(score) = ctx.region_value(&result, region) else {
                continue;
            };
            if score <= before_score {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=regional region={region} prefix={prefix:?} candidate={} result=no_improvement score={score} current={before_score} trial={trial_names:?}",
                    entry.name
                );
                continue;
            }
            if !ctx.accepts_complete(&trial) {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=regional region={region} prefix={prefix:?} candidate={} result=rejected_complete_eligibility score={score} trial={trial_names:?}",
                    entry.name
                );
                continue;
            }
            observe_control_log!(
                ctx.observe_control,
                "control_try stage=regional region={region} prefix={prefix:?} candidate={} result=eligible score={score} previous_best={:?} trial={trial_names:?}",
                entry.name,
                best.map(|(previous, score)| (&previous.name, score))
            );
            if best.is_none_or(|(previous, previous_value)| {
                score > previous_value || (score == previous_value && entry.name < previous.name)
            }) {
                best = Some((entry, score));
            }
        }
        if let Some((entry, score)) = best {
            observe_control_log!(
                ctx.observe_control,
                "control_select stage=regional region={region} prefix={prefix:?} candidate={} score={score}",
                entry.name
            );
            selected.push(entry.to_control_operator());
        } else {
            observe_control_log!(
                ctx.observe_control,
                "control_select stage=regional region={region} prefix={prefix:?} candidate=none"
            );
        }
    }
}

fn select_global_recovery(ctx: &SequentialSearchCtx<'_>, selected: &mut Vec<ControlOperator>) {
    // The recovery family has a single owner. Its common five-facility
    // projection includes spread smileys but never individual drain or ETA.
    if selected.len() >= ctx.capacity {
        return;
    }
    let prefix = ctx.prefix_names(selected);
    observe_control_log!(
        ctx.observe_control,
        "control_step stage=global_recovery prefix={prefix:?}"
    );
    let mut best = None;
    for entry in &ctx.entries {
        if selected.iter().any(|op| op.name == entry.name)
            || !ctx
                .model
                .control_global_recovery
                .iter()
                .any(|source| source.name == entry.name && entry.elite >= source.elite)
        {
            continue;
        }
        let mut trial = selected.clone();
        trial.push(entry.to_control_operator());
        let trial_names = ctx.prefix_names(&trial);
        if ctx.evaluate_legal(&trial).is_none() {
            observe_control_log!(
                ctx.observe_control,
                "control_try stage=global_recovery prefix={prefix:?} candidate={} result=rejected_legal_constraint trial={trial_names:?}",
                entry.name
            );
            continue;
        }
        if !ctx.groups_can_fit(&trial) {
            observe_control_log!(
                ctx.observe_control,
                "control_try stage=global_recovery prefix={prefix:?} candidate={} result=rejected_min_count_residual trial={trial_names:?}",
                entry.name
            );
            continue;
        }
        if !ctx.accepts_complete(&trial) {
            observe_control_log!(
                ctx.observe_control,
                "control_try stage=global_recovery prefix={prefix:?} candidate={} result=rejected_complete_eligibility trial={trial_names:?}",
                entry.name
            );
            continue;
        }
        let control: Vec<_> = trial.iter().map(|op| (op.name.clone(), op.elite)).collect();
        let values = [
            crate::layout::FacilityKind::Factory,
            crate::layout::FacilityKind::TradePost,
            crate::layout::FacilityKind::PowerPlant,
            crate::layout::FacilityKind::Office,
            crate::layout::FacilityKind::MeetingRoom,
        ]
        .map(|facility| {
            ctx.model
                .control_uniform_recovery_for_facility(facility, &control)
        });
        // Only a facility-by-facility dominance relation is meaningful:
        // trade/factory recovery cannot be traded against office recovery.
        // Non-dominating effects retain stable identity order.
        let is_better =
            best.as_ref()
                .is_none_or(|(_, previous_values): &(&ControlPoolEntry, [f64; 5])| {
                    values
                        .iter()
                        .zip(previous_values)
                        .all(|(value, previous)| value >= previous)
                        && values
                            .iter()
                            .zip(previous_values)
                            .any(|(value, previous)| value > previous)
                });
        observe_control_log!(
            ctx.observe_control,
            "control_try stage=global_recovery prefix={prefix:?} candidate={} result={} facility_recovery={values:?} trial={trial_names:?}",
            entry.name,
            if is_better { "policy_promoted" } else { "policy_not_promoted" }
        );
        if is_better {
            best = Some((*entry, values));
        }
    }
    if let Some((entry, _)) = best {
        observe_control_log!(
            ctx.observe_control,
            "control_select stage=global_recovery prefix={prefix:?} candidate={}",
            entry.name
        );
        selected.push(entry.to_control_operator());
    } else {
        observe_control_log!(
            ctx.observe_control,
            "control_select stage=global_recovery prefix={prefix:?} candidate=none"
        );
    }
}

fn fill_mood_and_ordinary(
    ctx: &SequentialSearchCtx<'_>,
    selected: &mut Vec<ControlOperator>,
) -> bool {
    while selected.len() < ctx.capacity && selected.len() < ctx.entries.len() {
        let prefix = ctx.prefix_names(selected);
        observe_control_log!(
            ctx.observe_control,
            "control_step stage=mood_and_ordinary_fill prefix={prefix:?}"
        );
        let control: Vec<_> = selected
            .iter()
            .map(|op| (op.name.clone(), op.elite))
            .collect();
        let owner = ctx.model.control_global_recovery.iter().find(|source| {
            control
                .iter()
                .any(|(name, elite)| name == &source.name && *elite >= source.elite)
        });
        let mut ranked = Vec::new();
        for entry in &ctx.entries {
            if selected.iter().any(|op| op.name == entry.name) {
                continue;
            }
            let mut trial = selected.clone();
            trial.push(entry.to_control_operator());
            let trial_names = ctx.prefix_names(&trial);
            if ctx.evaluate_legal(&trial).is_none() {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=mood_and_ordinary_fill prefix={prefix:?} candidate={} result=rejected_legal_constraint trial={trial_names:?}",
                    entry.name
                );
                continue;
            }
            if !ctx.groups_can_fit(&trial) {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=mood_and_ordinary_fill prefix={prefix:?} candidate={} result=rejected_min_count_residual trial={trial_names:?}",
                    entry.name
                );
                continue;
            }
            let after: Vec<_> = trial.iter().map(|op| (op.name.clone(), op.elite)).collect();
            let internal = ctx.model.control_uniform_recovery_for_facility(
                crate::layout::FacilityKind::ControlCenter,
                &after,
            ) - ctx.model.control_uniform_recovery_for_facility(
                crate::layout::FacilityKind::ControlCenter,
                &control,
            );
            // Named canonical preference consumes data, not a hard-coded score
            // or an individual net-drain objective.
            let preferred = owner.is_some_and(|source| {
                source.bonus_when_control_contains.as_deref() == Some(entry.name.as_str())
                    || (source.spread_smiley
                        && ctx
                            .model
                            .control_smiley_recovery
                            .as_ref()
                            .is_some_and(|smiley| {
                                smiley.providers.iter().any(|provider| {
                                    provider.name == entry.name && entry.elite >= provider.elite
                                })
                            }))
            });
            let effect = if owner.is_some_and(|source| {
                source.bonus_when_control_contains.as_deref() == Some(entry.name.as_str())
            }) {
                owner.expect("owner").bonus_value
            } else {
                internal
            };
            if !ctx.accepts_complete(&trial) {
                observe_control_log!(
                    ctx.observe_control,
                    "control_try stage=mood_and_ordinary_fill prefix={prefix:?} candidate={} result=rejected_complete_eligibility preferred={preferred} effect={effect} trial={trial_names:?}",
                    entry.name
                );
                continue;
            }
            observe_control_log!(
                ctx.observe_control,
                "control_try stage=mood_and_ordinary_fill prefix={prefix:?} candidate={} result=eligible preferred={preferred} effect={effect} trial={trial_names:?}",
                entry.name
            );
            ranked.push((*entry, preferred, effect.max(0.0)));
        }
        ranked.sort_by(|(a, ap, av), (b, bp, bv)| {
            bp.cmp(ap)
                .then_with(|| bv.total_cmp(av))
                .then_with(|| a.name.cmp(&b.name))
        });
        let Some((entry, ..)) = ranked.first() else {
            observe_control_log!(
                ctx.observe_control,
                "control_step stage=mood_and_ordinary_fill prefix={prefix:?} result=no_candidate"
            );
            if ctx.options.layout.auto_rotation {
                break;
            }
            return false;
        };
        observe_control_log!(
            ctx.observe_control,
            "control_select stage=mood_and_ordinary_fill prefix={prefix:?} candidate={} ranked={:?}",
            entry.name,
            ranked
                .iter()
                .map(|(candidate, preferred, effect)| (&candidate.name, preferred, effect))
                .collect::<Vec<_>>()
        );
        selected.push(entry.to_control_operator());
    }
    true
}

/// Deterministic sequential policy: required groups, then trade, manufacture,
/// office, meeting, mood and ordinary fill. Each decision reads only the
/// selected prefix plus one candidate. Failure means this policy found no
/// completion, not that the full canonical assignment space is infeasible.
pub(super) fn search_control_in_order(
    pool: &ControlPool,
    table: &SkillTable,
    options: &ControlSearchOptions,
    eligibility: Option<&(dyn Fn(&[String]) -> bool + Sync)>,
) -> Result<Vec<ControlSearchHit>> {
    let observe_control =
        std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1");
    let model = crate::mood::default_mood_model()?;
    let mut entries: Vec<_> =
        pool.entries
            .iter()
            .filter_map(|entry| {
                match crate::response_dependency::control_buff_is_automatically_excluded(
                    table,
                    entry.buff_ids.iter().map(String::as_str),
                ) {
                    Ok(excluded) => (!excluded || options.must_include.contains(&entry.name))
                        .then_some(Ok(entry)),
                    Err(error) => Some(Err(error)),
                }
            })
            .collect::<Result<_>>()?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries.dedup_by(|a, b| a.name == b.name);
    let capacity = usize::from(options.max_operators.min(5));
    let ctx = SequentialSearchCtx {
        entries,
        table,
        options,
        model,
        eligibility,
        capacity,
        observe_control,
        settlements: Cell::new(0),
        skipped_regions: Cell::new(0),
    };

    let Some(mut selected) = evaluate_legal_prefix(&ctx) else {
        return Ok(Vec::new());
    };
    if !select_required_groups(&ctx, &mut selected) {
        return Ok(Vec::new());
    }
    select_regional_optima(&ctx, &mut selected);
    select_global_recovery(&ctx, &mut selected);
    if !ctx.options.layout.auto_rotation && !fill_mood_and_ordinary(&ctx, &mut selected) {
        return Ok(Vec::new());
    }
    if !options
        .candidate_requirements
        .iter()
        .all(|(candidates, min)| {
            SequentialSearchCtx::group_count(&selected, candidates) >= usize::from(*min)
        })
    {
        observe_control_log!(
            observe_control,
            "control_result selected={:?} rejected=final_min_count",
            selected.iter().map(|op| &op.name).collect::<Vec<_>>()
        );
        return Ok(Vec::new());
    }
    let mut names: Vec<_> = selected.iter().map(|op| op.name.clone()).collect();
    names.sort();
    if eligibility.is_some_and(|accept| !accept(&names)) {
        observe_control_log!(
            observe_control,
            "control_result selected={names:?} rejected=final_eligibility"
        );
        return Ok(Vec::new());
    }
    observe_control_log!(
        observe_control,
        "control_result selected={names:?} accepted=true"
    );
    let result = ctx.evaluate(&selected);
    let summary = model.control_global_recovery_summary(
        &selected
            .iter()
            .map(|op| (op.name.clone(), op.elite))
            .collect::<Vec<_>>(),
    );
    let breakdown = evaluate_control_policy(&result, &selected, table, model, options, summary);
    observe_control_log!(
        observe_control,
        "control_evaluations settlements={} skipped_regions={}",
        ctx.settlements.get(),
        ctx.skipped_regions.get()
    );
    Ok(vec![ControlSearchHit {
        names,
        trade_inject_pct: breakdown.trade_inject_pct,
        manu_gold_inject_pct: breakdown.manu_gold_inject_pct,
        breakdown,
    }])
}
