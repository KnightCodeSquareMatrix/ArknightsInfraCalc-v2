use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use smallvec::SmallVec;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::layout::{LayoutContext, SharedLayout};
use crate::manufacture::input::{
    ManuOperator, ManuOperatorRef, ManuRoomInput, ManuRoomView, ManuSearchRecipeMode,
};
use crate::manufacture::solver::{
    solve_manufacture_light_fast, solve_manufacture_light_view_with_model_and_cancel,
    solve_manufacture_view_with_model_and_cancel,
    solve_manufacture_with_shift_view_with_model_and_cancel,
    solve_manufacture_without_ramp_with_shift_light_with_model_and_cancel, ManuProdBreakdown,
    ManuStorageBreakdown,
};
use crate::pool::{
    filter_general_manufacture_search_pool, filter_standalone_exact_with, ManuPool,
    StandaloneFilter,
};
use crate::skill_table::SkillTable;
use crate::types::{Action, Condition, EffectAtom, Phase, RecipeKind, Selector, SkillDef};
use crate::FacilityKind;

use super::enumerate::{evaluate_flat_combinations_result, flat_combinations};

/// 制造站直接效率分解，所有数值均为无量纲小数效率。
///
/// 制造评分公式：
/// ```text
/// final_efficiency = base_efficiency + occupancy_efficiency + skill_efficiency + global_efficiency
/// ```
/// `occupancy_efficiency` 为每名进驻干员 0.010，技能与全局注入也按小数效率表示。
#[derive(Debug, Clone, Serialize, Default)]
pub struct ManuEfficiencyBreakdown {
    /// 基础效率：100% + 非 0 心情入驻人数 × 1%。
    pub base_efficiency: Efficiency,
    pub occupancy_efficiency: Efficiency,
    pub skill_efficiency: Efficiency,
    pub global_efficiency: Efficiency,
    #[serde(rename = "total_efficiency")]
    pub final_efficiency: Efficiency,
    pub unit_output_per_day: f64,
    pub output_per_day: f64,
    /// 仓库上限
    pub storage_limit: i32,
    /// 配方类型
    pub recipe: String,
}

impl ManuEfficiencyBreakdown {
    /// Aggregate per-station breakdowns into a multi-line direct-efficiency breakdown.
    pub fn aggregate_lines(lines: &[(&Self, u8)]) -> Self {
        Self::try_aggregate_lines(lines).expect("manufacture breakdown aggregation overflow")
    }

    pub(crate) fn try_aggregate_lines(lines: &[(&Self, u8)]) -> Result<Self> {
        let mut base_millis: i128 = 0;
        let mut occupancy_millis: i128 = 0;
        let mut skill_millis: i128 = 0;
        let mut global_millis: i128 = 0;
        let mut output_per_day: f64 = 0.0;
        let mut storage_limit: i128 = 0;
        for (breakdown, count) in lines {
            let count_i128 = i128::from(*count);
            base_millis += i128::from(breakdown.base_efficiency.millis()) * count_i128;
            occupancy_millis += i128::from(breakdown.occupancy_efficiency.millis()) * count_i128;
            skill_millis += i128::from(breakdown.skill_efficiency.millis()) * count_i128;
            global_millis += i128::from(breakdown.global_efficiency.millis()) * count_i128;
            output_per_day += breakdown.output_per_day * f64::from(*count);
            storage_limit += i128::from(breakdown.storage_limit) * count_i128;
        }
        let base_efficiency = Efficiency::try_from_millis(base_millis)?;
        let occupancy_efficiency = Efficiency::try_from_millis(occupancy_millis)?;
        let skill_efficiency = Efficiency::try_from_millis(skill_millis)?;
        let global_efficiency = Efficiency::try_from_millis(global_millis)?;
        let final_efficiency =
            Efficiency::try_from_millis(base_millis + skill_millis + global_millis)?;
        if !output_per_day.is_finite() {
            return Err(Error::msg("manufacture breakdown output_per_day overflow"));
        }
        let storage_limit = i32::try_from(storage_limit)
            .map_err(|_| Error::msg("manufacture breakdown storage_limit overflow"))?;
        Ok(Self {
            base_efficiency,
            occupancy_efficiency,
            skill_efficiency,
            global_efficiency,
            final_efficiency,
            unit_output_per_day: 0.0,
            output_per_day,
            storage_limit,
            recipe: "lines".to_string(),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ManuSearchHit {
    /// Single-recipe triple, or combined multi-line result.
    pub names: Vec<String>,
    /// Split-line search: best triple on gold recipe stations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gold_names: Vec<String>,
    /// Split-line search: best triple on battle-record recipe stations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub battle_record_names: Vec<String>,
    /// 排序主键；多产线时为各产线直接效率之和。
    #[serde(rename = "total_efficiency")]
    pub final_efficiency: Efficiency,
    pub per_station: ManuProdBreakdown,
    pub storage: ManuStorageBreakdown,
    /// 评分明细分解
    pub breakdown: ManuEfficiencyBreakdown,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManuSearchReport {
    pub recipe_mode: ManuSearchRecipeMode,
    pub best: ManuSearchHit,
    pub top: Vec<ManuSearchHit>,
    pub combinations: u64,
    pub evaluated: u64,
    pub elapsed: Duration,
    /// Present when `recipe_mode` is multi-line split search.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gold_line: Option<ManuSearchHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battle_record_line: Option<ManuSearchHit>,
}

#[derive(Debug, Clone)]
pub struct ManuSearchOptions {
    pub level: u8,
    pub operator_capacity: usize,
    pub recipe_mode: ManuSearchRecipeMode,
    pub mood: f64,
    pub top_k: usize,
    pub layout: SharedLayout,
    /// 定时班次平均效率窗口；`None` 保持独立探索的静态纸面口径。
    pub shift_hours: Option<f64>,
    pub must_include_name: Option<String>,
    pub forbid_same_room: Vec<(String, String)>,
    pub full_pool: bool,
    pub mood_model: Option<Arc<crate::mood::MoodModel>>,
    pub cancel: crate::cancel::CancelToken,
}

impl Default for ManuSearchOptions {
    fn default() -> Self {
        Self {
            level: 3,
            operator_capacity: 3,
            recipe_mode: ManuSearchRecipeMode::default(),
            mood: 24.0,
            top_k: 5,
            layout: Arc::new(LayoutContext::search_baseline()),
            shift_hours: None,
            must_include_name: None,
            forbid_same_room: Vec::new(),
            full_pool: false,
            mood_model: None,
            cancel: crate::cancel::CancelToken::none(),
        }
    }
}

pub fn search_manufacture_triples(
    pool: &ManuPool,
    table: &SkillTable,
    options: &ManuSearchOptions,
) -> Result<ManuSearchReport> {
    options.cancel.check()?;
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    let _memo_scope = super::ensure_search_memo_scope();
    let mut general_pool = if options.layout.auto_rotation {
        // 自动轮换不硬编码姓名过滤：温蒂/冬时凭物理发电站数同房竞争，迷迭香失去跨站感知后效率为 0 自然落选。
        pool.clone()
    } else {
        filter_general_manufacture_search_pool(pool)
    };
    if let Some(anchor) = options.must_include_name.as_deref() {
        if general_pool.entry(anchor).is_none() {
            if let Some(entry) = pool.entry(anchor) {
                general_pool.entries.push(entry.clone());
            }
        }
    }
    match options.recipe_mode {
        ManuSearchRecipeMode::Lines(scenario) => {
            search_manufacture_split_lines(&general_pool, table, options, scenario)
        }
        ManuSearchRecipeMode::Single(_) => {
            search_manufacture_single_recipe(&general_pool, table, options)
        }
    }
}

/// 同类产线共用同一三人组：赤金线与经验线分别搜索后再按产线数加权。
fn search_manufacture_split_lines(
    pool: &ManuPool,
    table: &SkillTable,
    options: &ManuSearchOptions,
    scenario: crate::manufacture::input::ManuLineScenario,
) -> Result<ManuSearchReport> {
    let start = Instant::now();

    let mut gold_opts = options.clone();
    gold_opts.recipe_mode = ManuSearchRecipeMode::Single(RecipeKind::Gold);
    let gold_report = search_manufacture_single_recipe(pool, table, &gold_opts)?;

    let mut br_opts = options.clone();
    br_opts.recipe_mode = ManuSearchRecipeMode::Single(RecipeKind::BattleRecord);
    let br_report = search_manufacture_single_recipe(pool, table, &br_opts)?;
    options.cancel.check()?;

    let breakdown = ManuEfficiencyBreakdown::try_aggregate_lines(&[
        (&gold_report.best.breakdown, scenario.gold_lines),
        (&br_report.best.breakdown, scenario.battle_record_lines),
    ])?;
    let final_efficiency = breakdown.final_efficiency;

    let best = ManuSearchHit {
        names: vec![],
        gold_names: gold_report.best.names.clone(),
        battle_record_names: br_report.best.names.clone(),
        final_efficiency,
        per_station: ManuProdBreakdown {
            gold: gold_report.best.per_station.gold,
            battle_record: br_report.best.per_station.battle_record,
            originium: Efficiency::ZERO,
        },
        storage: ManuStorageBreakdown {
            gold: gold_report.best.storage.gold,
            battle_record: br_report.best.storage.battle_record,
            originium: 0,
        },
        breakdown,
    };

    Ok(ManuSearchReport {
        recipe_mode: ManuSearchRecipeMode::Lines(scenario),
        best: best.clone(),
        top: vec![best],
        combinations: gold_report
            .combinations
            .saturating_add(br_report.combinations),
        evaluated: gold_report.evaluated.saturating_add(br_report.evaluated),
        elapsed: start.elapsed(),
        gold_line: Some(gold_report.best),
        battle_record_line: Some(br_report.best),
    })
}

fn search_manufacture_single_recipe(
    pool: &ManuPool,
    table: &SkillTable,
    options: &ManuSearchOptions,
) -> Result<ManuSearchReport> {
    options.cancel.check()?;
    let leaf_started = Instant::now();
    let mut perf = crate::profile::start_search_perf(crate::profile::SearchOperation::Manufacture);
    let ManuSearchRecipeMode::Single(recipe) = options.recipe_mode else {
        return Err(crate::error::Error::msg(
            "search_manufacture_single_recipe requires Single recipe mode",
        ));
    };
    let memo_key_started = Instant::now();
    let memo_key = super::memo::manu_key(pool, table, options, recipe)
        .ok()
        .flatten();
    let memo_key_elapsed = memo_key_started.elapsed();
    let cached_report = memo_key.as_deref().and_then(super::memo::manu_get);
    perf.set_memo_lookup(
        memo_key_elapsed,
        memo_key.as_ref().map(|_| cached_report.is_some()),
    );
    if let Some(mut report) = cached_report {
        report.elapsed = leaf_started.elapsed();
        perf.finish(0, 0, 0, report.top.len() as u64, Default::default());
        options.cancel.check()?;
        return Ok(report);
    }
    let prepare_started = Instant::now();
    let sub = if options.full_pool || options.must_include_name.is_some() {
        pool.clone()
    } else {
        let sub = filter_standalone_exact_with(
            pool,
            FacilityKind::Factory,
            StandaloneFilter::for_recipe(recipe),
        )
        .unwrap_or_else(|| pool.clone());
        if sub.entries.len() >= options.operator_capacity.clamp(1, 3) {
            sub
        } else {
            let fallback = filter_recipe_productive_pool(pool, table, recipe);
            if fallback.entries.len() >= options.operator_capacity.clamp(1, 3) {
                fallback
            } else {
                sub
            }
        }
    };
    let n = sub.entries.len();
    let mut forbidden_index_pairs: Vec<_> = options
        .forbid_same_room
        .iter()
        .filter_map(|(a, b)| {
            let a = sub.entries.iter().position(|entry| entry.name == *a)?;
            let b = sub.entries.iter().position(|entry| entry.name == *b)?;
            Some((a.min(b), a.max(b)))
        })
        .collect();
    forbidden_index_pairs.sort_unstable();
    forbidden_index_pairs.dedup();
    let must_idx = options
        .must_include_name
        .as_ref()
        .and_then(|name| sub.entries.iter().position(|e| e.name == *name));
    if options.must_include_name.is_some() && must_idx.is_none() {
        return Err(crate::error::Error::no_candidate(format!(
            "manufacture pool missing must-include operator {:?}",
            options.must_include_name
        )));
    }
    let operator_capacity = options.operator_capacity.clamp(1, 3);
    let flat = flat_combinations(n, operator_capacity, must_idx.as_slice(), &options.cancel)?;
    let combinations = (flat.len() / operator_capacity) as u64;
    let prepare_elapsed = prepare_started.elapsed();
    perf.set_progress(
        combinations,
        0,
        0,
        crate::profile::SearchPhaseDurations {
            prepare: prepare_elapsed,
            ..Default::default()
        },
    );
    let start = Instant::now();

    perf.set_progress(
        combinations,
        combinations,
        0,
        crate::profile::SearchPhaseDurations {
            prepare: prepare_elapsed,
            ..Default::default()
        },
    );
    let evaluate_started = Instant::now();
    perf.mark_live_started();
    let batch_counters = perf.hot_path_batch_counters();
    #[derive(Clone, Copy)]
    struct Light {
        idx: usize,
        eff: Efficiency,
        storage: i32,
    }
    let entry_traits: Vec<_> = sub
        .entries
        .iter()
        .map(|entry| ManuEntryTraits::from_entry(entry, &options.layout, table))
        .collect();
    let shift_hours = if options.layout.auto_rotation {
        Some(
            options
                .layout
                .evaluation_hours(options.shift_hours.unwrap_or(24.0))?,
        )
    } else {
        options.shift_hours
    };
    if shift_hours.is_some_and(|hours| !hours.is_finite()) {
        return Err(crate::error::Error::msg(
            "manufacture search shift_hours must be finite",
        ));
    }
    let k = operator_capacity;
    let mut hits: Vec<Light> = evaluate_flat_combinations_result(
        &flat,
        k,
        &options.cancel,
        &batch_counters,
        |ci, combo| {
            if !manufacture_peer_traits_compatible(
                combo.iter().map(|index| entry_traits[*index].peer),
            ) {
                return Ok(None);
            }
            if forbidden_index_pairs
                .iter()
                .any(|&(a, b)| combo.contains(&a) && combo.contains(&b))
            {
                return Ok(None);
            }
            let mut all_compiled = true;
            let mut has_ramp = false;
            let mut has_mood_gap = false;
            let mut has_limit_from_mood_gap = false;
            let mut has_state_write_from_mood_gap = false;
            let mut has_limit_from_state = false;
            let mut changes_dynamic_count = false;
            for &index in combo {
                let t = entry_traits[index];
                all_compiled &= t.all_compiled;
                has_ramp |= t.has_ramp;
                has_mood_gap |= t.has_mood_gap;
                has_limit_from_mood_gap |= t.has_limit_from_mood_gap;
                has_state_write_from_mood_gap |= t.has_state_write_from_mood_gap;
                has_limit_from_state |= t.has_limit_from_state;
                changes_dynamic_count |= t.changes_manu_dynamic_count;
            }
            let ops: SmallVec<[_; 5]> = combo
                .iter()
                .map(|i| sub.entries[*i].as_manu_operator_ref())
                .collect();
            let layout = if changes_dynamic_count {
                Cow::Owned(project_manufacture_combo_layout(&options.layout, &ops))
            } else {
                Cow::Borrowed(&options.layout)
            };
            let base = ManuRoomView {
                level: options.level,
                operators: ops,
                active_recipe: recipe,
                mood: options.mood,
                layout: &layout,
            };
            let eval_result = if all_compiled && !has_ramp {
                if let Some(hours) = shift_hours.filter(|&h| has_mood_gap && h > 0.0) {
                    let limit_depends_on_mood_gap = has_limit_from_mood_gap
                        || (has_state_write_from_mood_gap && has_limit_from_state);
                    solve_manufacture_without_ramp_with_shift_light_with_model_and_cancel(
                        &base,
                        table,
                        hours,
                        limit_depends_on_mood_gap,
                        options.mood_model.as_deref(),
                        &options.cancel,
                    )
                } else {
                    solve_manufacture_light_fast(&base, table)
                }
            } else {
                solve_manufacture_light_view_with_model_and_cancel(
                    &base,
                    table,
                    shift_hours,
                    options.mood_model.as_deref(),
                    &options.cancel,
                )
            };
            let (final_efficiency, storage_limit) = match eval_result {
                Ok(pair) => pair,
                Err(crate::error::Error::NoCandidate(_)) => return Ok(None),
                Err(err) => return Err(err),
            };
            let storage = match recipe {
                RecipeKind::Gold | RecipeKind::BattleRecord => storage_limit.max(0),
                _ => 0,
            };
            Ok(Some(Light {
                idx: ci,
                eff: final_efficiency,
                storage,
            }))
        },
        |_| true,
    )?;
    let evaluate_elapsed = evaluate_started.elapsed();

    let accepted_hits = hits.len() as u64;
    perf.set_progress(
        combinations,
        combinations,
        accepted_hits,
        crate::profile::SearchPhaseDurations {
            prepare: prepare_elapsed,
            evaluate: evaluate_elapsed,
            ..Default::default()
        },
    );
    let sort_started = Instant::now();
    let evaluated = hits.len() as u64;
    let top_k = options.top_k.min(hits.len());
    let materialize = if hits.is_empty() { 0 } else { top_k.max(1) };
    let compare = |a: &Light, b: &Light| {
        b.eff
            .cmp(&a.eff)
            .then_with(|| b.storage.cmp(&a.storage))
            .then_with(|| {
                let ca = &flat[a.idx * k..a.idx * k + k];
                let cb = &flat[b.idx * k..b.idx * k + k];
                ca.iter()
                    .map(|i| sub.entries[*i].name.as_str())
                    .cmp(cb.iter().map(|i| sub.entries[*i].name.as_str()))
            })
            // 原稳定排序在完整键相同时保留 indexed 枚举顺序。
            .then_with(|| a.idx.cmp(&b.idx))
    };
    if materialize < hits.len() {
        super::cancellable_select_nth_by(&mut hits, materialize, &options.cancel, &compare)?;
        hits.truncate(materialize);
    }
    super::cancellable_merge_sort_by(&mut hits, &options.cancel, &compare)?;
    options.cancel.check()?;
    let mut full: Vec<ManuSearchHit> = Vec::with_capacity(materialize);
    for light in hits.iter().take(materialize) {
        options.cancel.check()?;
        let combo = &flat[light.idx * k..light.idx * k + k];
        let ops: SmallVec<[_; 5]> = combo
            .iter()
            .map(|i| sub.entries[*i].as_manu_operator_ref())
            .collect();
        let layout = manufacture_combo_layout(&options.layout, &ops);
        let base = ManuRoomView {
            level: options.level,
            operators: ops,
            active_recipe: recipe,
            mood: options.mood,
            layout: &layout,
        };
        let hit = evaluate_manufacture_room_view_with_shift(
            &base,
            table,
            recipe,
            shift_hours,
            options.mood_model.as_deref(),
            &options.cancel,
        )?
        .ok_or_else(|| {
            crate::error::Error::msg("lazy manufacture hit could not be re-evaluated")
        })?;
        assert_eq!(
            hit.final_efficiency, light.eff,
            "lazy re-evaluation drifted"
        );
        full.push(hit);
    }
    let best = full.first().cloned().unwrap_or(empty_hit());
    let top: Vec<ManuSearchHit> = full.into_iter().take(top_k).collect();
    let sort_topk_elapsed = sort_started.elapsed();

    let report = ManuSearchReport {
        recipe_mode: options.recipe_mode,
        best,
        top,
        combinations,
        evaluated,
        elapsed: start.elapsed(),
        gold_line: None,
        battle_record_line: None,
    };
    options.cancel.check()?;
    if let Some(key) = memo_key {
        super::memo::manu_insert(key, &report);
        options.cancel.check()?;
    }
    perf.finish(
        combinations,
        combinations,
        evaluated,
        report.top.len() as u64,
        crate::profile::SearchPhaseDurations {
            prepare: prepare_elapsed,
            evaluate: evaluate_elapsed,
            sort_topk: sort_topk_elapsed,
        },
    );
    options.cancel.check()?;
    Ok(report)
}

pub(crate) fn manufacture_peers_compatible(operators: &[ManuOperator], table: &SkillTable) -> bool {
    let operators: SmallVec<[_; 5]> = operators.iter().map(ManuOperator::as_ref).collect();
    manufacture_peer_refs_compatible(&operators, table)
}

fn manufacture_peer_refs_compatible(operators: &[ManuOperatorRef<'_>], table: &SkillTable) -> bool {
    manufacture_peer_traits_compatible(
        operators
            .iter()
            .map(|operator| ManufacturePeerTraits::from_operator(operator, table)),
    )
}

#[derive(Clone, Copy)]
struct ManufacturePeerTraits {
    resets_peers: bool,
    accepts_reset: bool,
}

impl ManufacturePeerTraits {
    fn from_operator(operator: &ManuOperatorRef<'_>, table: &SkillTable) -> Self {
        let resets_peers = manufacture_operator_resets_peers(operator, table);
        Self {
            resets_peers,
            accepts_reset: resets_peers || operator.name == "清流",
        }
    }
}

#[derive(Clone, Copy)]
struct ManuEntryTraits {
    peer: ManufacturePeerTraits,
    all_compiled: bool,
    has_ramp: bool,
    has_mood_gap: bool,
    has_limit_from_mood_gap: bool,
    has_state_write_from_mood_gap: bool,
    has_limit_from_state: bool,
    changes_manu_dynamic_count: bool,
}

impl ManuEntryTraits {
    fn from_entry(
        entry: &crate::pool::ManuPoolEntry,
        layout: &LayoutContext,
        table: &SkillTable,
    ) -> Self {
        let op_ref = entry.as_manu_operator_ref();
        let peer = ManufacturePeerTraits::from_operator(&op_ref, table);
        let mut has_ramp = false;
        let mut has_mood_gap = false;
        let mut has_limit_from_mood_gap = false;
        let mut has_state_write_from_mood_gap = false;
        let mut has_limit_from_state = false;
        if let Some(atoms) = entry.compiled_atoms.as_deref() {
            for compiled in atoms {
                let atom = &compiled.atom;
                let reads_mood_gap = atom.selector == Some(Selector::OwnerMoodGap)
                    || matches!(&atom.condition, Some(Condition::OwnerMoodGapAbove { .. }));
                has_mood_gap |= reads_mood_gap;
                if matches!(atom.action, Action::AddEffRamp { .. }) {
                    has_ramp = true;
                }
                if atom.phase == Phase::Limit {
                    if reads_mood_gap {
                        has_limit_from_mood_gap = true;
                    }
                    if matches!(atom.action, Action::AddLimitFromState { .. }) {
                        has_limit_from_state = true;
                    }
                } else if atom.phase == Phase::StateWrite && reads_mood_gap {
                    has_state_write_from_mood_gap = true;
                }
            }
        }
        let changes_manu_dynamic_count = layout
            .global_inject
            .manu_count_scaled()
            .iter()
            .any(|rule| entry.tags.iter().any(|tag| tag == &rule.target_tag));
        Self {
            peer,
            all_compiled: entry.compiled_atoms.is_some(),
            has_ramp,
            has_mood_gap,
            has_limit_from_mood_gap,
            has_state_write_from_mood_gap,
            has_limit_from_state,
            changes_manu_dynamic_count,
        }
    }
}

fn manufacture_peer_traits_compatible(
    operators: impl Iterator<Item = ManufacturePeerTraits>,
) -> bool {
    let mut has_reset = false;
    let mut all_accept_reset = true;
    for operator in operators {
        has_reset |= operator.resets_peers;
        all_accept_reset &= operator.accepts_reset;
    }
    !has_reset || all_accept_reset
}

fn manufacture_operator_resets_peers(operator: &ManuOperatorRef<'_>, table: &SkillTable) -> bool {
    operator.buff_ids.iter().any(|buff_id| {
        table.get(buff_id).is_some_and(|skill| {
            skill.facility == "manufacture"
                && skill.atoms.iter().any(|atom| {
                    matches!(&atom.action, Action::PeerEffAbsorb { rate_per_peer } if *rate_per_peer == 0.0)
                })
        })
    })
}

fn manufacture_combo_layout<'a>(
    base: &'a SharedLayout,
    operators: &[ManuOperatorRef<'_>],
) -> Cow<'a, SharedLayout> {
    let changes_dynamic_count = base.global_inject.manu_count_scaled().iter().any(|rule| {
        operators
            .iter()
            .any(|operator| operator.tags.iter().any(|tag| tag == &rule.target_tag))
    });
    if !changes_dynamic_count {
        return Cow::Borrowed(base);
    }

    Cow::Owned(project_manufacture_combo_layout(base, operators))
}

fn project_manufacture_combo_layout(
    base: &SharedLayout,
    operators: &[ManuOperatorRef<'_>],
) -> SharedLayout {
    let mut layout = (**base).clone();
    let mut base_names: HashSet<_> = layout.base_workforce.iter().cloned().collect();
    let mut manu_names: HashSet<_> = layout.manu_workforce.iter().cloned().collect();
    for operator in operators {
        if base_names.insert(operator.name.to_owned()) {
            layout.base_workforce.push(operator.name.to_owned());
            // 解释器按 base_workforce 去重补算房内莱茵候选；候选一旦进入 base_workforce，
            // 就必须同步进入 rhine_life_in_base，否则会被去重吞掉，娜斯提少算一名。
            if operator
                .tags
                .iter()
                .any(|tag| tag == crate::layout::TAG_RHINE)
            {
                layout.rhine_life_in_base = layout.rhine_life_in_base.saturating_add(1).min(6);
            }
        }
        if !manu_names.insert(operator.name.to_owned()) {
            continue;
        }
        layout.manu_workforce.push(operator.name.to_owned());
        let mut seen_tags = HashSet::new();
        for tag in operator.tags {
            if seen_tags.insert(tag.as_str()) {
                *layout.manu_tagged_count_sum.entry(tag.clone()).or_insert(0) += 1;
            }
        }
    }
    layout
        .global_inject
        .refresh_manu_count_scaled(&layout.manu_tagged_count_sum);
    Arc::new(layout)
}

fn filter_recipe_productive_pool(
    pool: &ManuPool,
    table: &SkillTable,
    recipe: RecipeKind,
) -> ManuPool {
    ManuPool {
        entries: pool
            .entries
            .iter()
            .filter(|entry| {
                entry.buff_ids.iter().any(|buff_id| {
                    table
                        .get(buff_id)
                        .is_some_and(|skill| skill_has_productive_eff_for_recipe(skill, recipe))
                })
            })
            .cloned()
            .collect(),
        skipped: pool.skipped.clone(),
    }
}

fn skill_has_productive_eff_for_recipe(skill: &SkillDef, recipe: RecipeKind) -> bool {
    if skill.facility != "manufacture" {
        return false;
    }
    skill
        .atoms
        .iter()
        .any(|atom| atom_can_contribute_prod_for_recipe(atom, recipe))
}

fn atom_can_contribute_prod_for_recipe(atom: &EffectAtom, recipe: RecipeKind) -> bool {
    if !atom_condition_can_match_recipe(&atom.condition, recipe) {
        return false;
    }
    match &atom.action {
        Action::AddFlatEff {
            value,
            recipe: action_recipe,
        } => *value > 0.0 && recipe_filter_matches(*action_recipe, recipe),
        Action::AddFlatEffFromSelector {
            multiplier,
            recipe: action_recipe,
            ..
        } => *multiplier > 0.0 && recipe_filter_matches(*action_recipe, recipe),
        Action::AddEffRamp {
            initial,
            per_hour,
            cap,
            ..
        } => *cap > 0.0 && (*initial > 0.0 || *per_hour > 0.0),
        Action::AddBucketEffFromSelector {
            ret_per_step, cap, ..
        } => *ret_per_step > 0.0 && *cap > 0.0,
        Action::AddEffFromLimitContribSum { rate } => *rate > 0.0,
        Action::AddEffFromLimitContribTiered {
            low_rate,
            high_rate,
            ..
        } => *low_rate > 0.0 || *high_rate > 0.0,
        Action::StateConsumeToEff {
            div, multiplier, ..
        } => *div > 0.0 && multiplier.unwrap_or(1.0) > 0.0,
        _ => false,
    }
}

fn atom_condition_can_match_recipe(condition: &Option<Condition>, recipe: RecipeKind) -> bool {
    match condition {
        Some(Condition::ActiveRecipe { kind }) => *kind == recipe,
        _ => true,
    }
}

fn recipe_filter_matches(filter: Option<RecipeKind>, recipe: RecipeKind) -> bool {
    matches!(filter, None | Some(RecipeKind::All)) || filter == Some(recipe)
}

fn manufacture_efficiency_sort_key(hit: &ManuSearchHit) -> Efficiency {
    hit.final_efficiency
}

pub(crate) fn compare_manufacture_hits(a: &ManuSearchHit, b: &ManuSearchHit) -> Ordering {
    manufacture_efficiency_sort_key(b)
        .cmp(&manufacture_efficiency_sort_key(a))
        .then_with(|| {
            b.storage
                .gold
                .max(b.storage.battle_record)
                .cmp(&a.storage.gold.max(a.storage.battle_record))
        })
        .then_with(|| a.names.cmp(&b.names))
}

pub(crate) fn evaluate_manufacture_room_with_model(
    input: &ManuRoomInput,
    table: &SkillTable,
    recipe: RecipeKind,
    shift_hours: f64,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<Option<ManuSearchHit>> {
    evaluate_manufacture_room_view_with_shift(
        &input.as_view(),
        table,
        recipe,
        Some(shift_hours),
        mood_model,
        cancel,
    )
}

fn evaluate_manufacture_room_view_with_shift(
    base: &ManuRoomView<'_>,
    table: &SkillTable,
    recipe: RecipeKind,
    shift_hours: Option<f64>,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<Option<ManuSearchHit>> {
    cancel.check()?;
    if !manufacture_peer_refs_compatible(&base.operators, table) {
        return Ok(None);
    }
    let names = base
        .operators
        .iter()
        .map(|operator| operator.name.to_owned())
        .collect();
    let mut room = base.clone();
    room.active_recipe = recipe;
    let eval_result = match shift_hours {
        Some(hours) => solve_manufacture_with_shift_view_with_model_and_cancel(
            &room, table, hours, mood_model, cancel,
        ),
        None => solve_manufacture_view_with_model_and_cancel(&room, table, mood_model, cancel),
    };
    let result = match eval_result {
        Ok(res) => res,
        Err(crate::error::Error::NoCandidate(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut per_station = ManuProdBreakdown::default();
    let mut storage = ManuStorageBreakdown::default();
    let recipe_str = match recipe {
        RecipeKind::Gold => {
            per_station.gold = result.final_efficiency;
            storage.gold = result.storage_limit;
            "gold"
        }
        RecipeKind::BattleRecord => {
            per_station.battle_record = result.final_efficiency;
            storage.battle_record = result.storage_limit;
            "battle_record"
        }
        RecipeKind::Originium => {
            per_station.originium = result.final_efficiency;
            storage.originium = result.storage_limit;
            "originium"
        }
        RecipeKind::All => "all",
    };

    let breakdown = ManuEfficiencyBreakdown {
        base_efficiency: result.base_efficiency,
        occupancy_efficiency: result.occupancy_efficiency,
        skill_efficiency: result.skill_efficiency,
        global_efficiency: result.global_efficiency,
        final_efficiency: result.final_efficiency,
        unit_output_per_day: result.unit_output_per_day,
        output_per_day: result.output_per_day,
        storage_limit: result.storage_limit,
        recipe: recipe_str.to_string(),
    };

    Ok(Some(ManuSearchHit {
        names,
        gold_names: vec![],
        battle_record_names: vec![],
        final_efficiency: result.final_efficiency,
        per_station,
        storage,
        breakdown,
    }))
}

fn empty_hit() -> ManuSearchHit {
    ManuSearchHit {
        names: vec![],
        gold_names: vec![],
        battle_record_names: vec![],
        final_efficiency: Efficiency::ZERO,
        per_station: ManuProdBreakdown::default(),
        storage: ManuStorageBreakdown::default(),
        breakdown: ManuEfficiencyBreakdown::default(),
    }
}
