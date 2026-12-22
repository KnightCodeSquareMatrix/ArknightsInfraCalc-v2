use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::efficiency::Efficiency;
use crate::error::Result;
use crate::global_resource::GlobalResourceKey;
use crate::layout::{LayoutContext, SharedLayout};
use crate::pool::{
    build_trade_combo_operator_refs_with_masks, compute_trade_pool_static_predicates,
    filter_standalone_exact_with, trade_operator_refs_require_candidate_projection,
    StandaloneFilter, TradePool, TradePoolEntry,
};
use crate::skill_table::SkillTable;
use crate::trade::input::{
    compute_trade_static_predicate_mask, TradeOperator, TradeOperatorRef, TradeOrderKind,
    TradeRoomView, TradeSearchOrderMode, TradeStationScenario, PRED_PEPE_FORBIDDEN_FLAT_EFF,
};
use crate::trade::layout::TradeLayoutProjection;
use crate::trade::shortcut::trade_station_exclusive_violation_refs;
use crate::trade::solver::{
    solve_trade_with_shift_prevalidated_view, solve_trade_with_shift_prevalidated_view_scores,
    TradeResult,
};
use crate::types::{Action, AtomScope, Condition, EffectAtom, Phase, Selector};

use super::enumerate::{evaluate_flat_combinations_result, flat_combinations};
use super::TradeHitFilterId;

/// 贸易站评分的完整分解。
///
/// 当前搜索排序主键是 [`TradeSearchHit::final_efficiency`]，其口径为可直接参与产出预估的
/// `final_efficiency`：三级贸易基准日产出 × final_efficiency × 工作时长占比。
#[derive(Debug, Clone, Serialize, Default)]
pub struct TradeEfficiencyBreakdown {
    pub base_efficiency: Efficiency,
    pub occupancy_efficiency: Efficiency,
    pub skill_efficiency: Efficiency,
    pub control_efficiency: Efficiency,
    pub global_efficiency: Efficiency,
    pub paper_efficiency: Efficiency,
    pub total_efficiency: Efficiency,
    pub mechanic_equivalent_efficiency: Efficiency,
    pub unit_output_multiplier: Efficiency,
    #[serde(skip_serializing)]
    pub final_efficiency: Efficiency,
    pub equivalent_skill_efficiency: Efficiency,
    pub trade_equivalent_efficiency: Efficiency,
    pub gold_equivalent_efficiency: Efficiency,
    pub combined_output_value: Efficiency,
    /// 实际日产量（龙门币/天）
    pub unit_trade_per_day: f64,
    /// 实际日耗赤金
    pub unit_gold_per_day: f64,
    pub trade_output_per_day: f64,
    #[serde(skip_serializing)]
    pub gold_consumption_per_day: f64,
    pub originium_shards_per_day: f64,
    pub rule_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeSearchHit {
    pub names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gold_names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub originium_names: Vec<String>,
    #[serde(rename = "total_efficiency")]
    pub final_efficiency: Efficiency,
    #[serde(skip_serializing)]
    pub ranking_efficiency: Efficiency,
    pub mechanic_equivalent_efficiency: Efficiency,
    pub rule_id: Option<String>,
    pub unit_trade_per_day: f64,
    pub unit_gold_per_day: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unit_originium_per_day: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<TradeEfficiencyBreakdown>,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeSearchReport {
    pub order_mode: TradeSearchOrderMode,
    pub best: TradeSearchHit,
    pub top: Vec<TradeSearchHit>,
    pub combinations: u64,
    pub evaluated: u64,
    pub elapsed: Duration,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gold_order_line: Option<TradeSearchHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub originium_order_line: Option<TradeSearchHit>,
}

#[derive(Debug, Clone)]
pub struct TradeSearchOptions {
    pub trade_level: u8,
    pub operator_capacity: usize,
    pub mood: f64,
    pub top_k: usize,
    /// 制造站赤金真实生产线数（公孙长乐基准常用 4）。
    pub gold_production_lines: u32,
    /// 整基建布局快照，尚未扣回当前候选房的 Global 产出。
    /// 已进驻的候选贡献由搜索按实际贸易名单扣回，未进驻的候选在房内首次执行。
    pub layout: SharedLayout,
    /// 上班时长（小时）；产量公式用 `eff × (shift/24) × 单位产出`。
    pub shift_hours: f64,
    pub order_mode: TradeSearchOrderMode,
    pub full_pool: bool,
    pub perception_rosemary_credit: bool,
    pub cancel: crate::cancel::CancelToken,
}

impl Default for TradeSearchOptions {
    fn default() -> Self {
        Self {
            trade_level: 3,
            operator_capacity: 3,
            mood: 24.0,
            top_k: 5,
            gold_production_lines: 4,
            layout: Arc::new(LayoutContext::search_baseline()),
            shift_hours: 24.0,
            order_mode: TradeSearchOrderMode::default(),
            full_pool: false,
            perception_rosemary_credit: false,
            cancel: crate::cancel::CancelToken::none(),
        }
    }
}

impl TradeSearchOptions {
    pub fn gold_order_only() -> Self {
        Self {
            order_mode: TradeSearchOrderMode::Single(TradeOrderKind::Gold),
            ..Self::default()
        }
    }
}

pub fn search_trade_triples(
    pool: &TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
) -> Result<TradeSearchReport> {
    search_trade_triples_filtered(pool, table, options, SearchTripleFilter::default())
}

/// Optional constraints for triple search (meta 站 / 孑带队等).
#[derive(Debug, Clone, Default)]
pub struct SearchTripleFilter {
    /// Combo must include this operator name (e.g. `"孑"`).
    pub must_include_name: Option<String>,
    /// Combo must include all of these operator names (e.g. anchored same-room pair).
    pub must_include_names: Vec<String>,
    /// When set, that named slot uses this operator instead of pool entry (精0 孑摊贩).
    pub must_operator_override: Option<TradeOperator>,
    /// Keep only hits passing this predicate (e.g. witch / closure shortcut).
    pub hit_filter: Option<TradeHitFilterId>,
    /// 同站禁配，包含 Plan 约束及贸易搜索的全布局产品政策。
    pub forbidden_pairs: Vec<(String, String)>,
}

pub(crate) use crate::trade::legality::is_global_trade_forbidden_pair;

impl SearchTripleFilter {
    pub fn must_include_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(name) = self.must_include_name.as_ref() {
            names.push(name.clone());
        }
        for name in &self.must_include_names {
            if !names.iter().any(|n| n == name) {
                names.push(name.clone());
            }
        }
        names
    }

    pub fn has_must_include(&self) -> bool {
        self.must_include_name.is_some() || !self.must_include_names.is_empty()
    }
}

pub fn search_trade_triples_filtered(
    pool: &TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
    filter: SearchTripleFilter,
) -> Result<TradeSearchReport> {
    options.cancel.check()?;
    let _memo_scope = super::ensure_search_memo_scope();
    match options.order_mode {
        TradeSearchOrderMode::Stations(scenario) => {
            search_trade_split_stations(pool, table, options, scenario, filter)
        }
        TradeSearchOrderMode::Single(kind) => {
            search_trade_single_order(pool, table, options, kind, filter)
        }
    }
}

fn search_trade_split_stations(
    pool: &TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
    scenario: TradeStationScenario,
    filter: SearchTripleFilter,
) -> Result<TradeSearchReport> {
    let start = Instant::now();
    let mut gold_opts = options.clone();
    gold_opts.order_mode = TradeSearchOrderMode::Single(TradeOrderKind::Gold);
    let gold_report = search_trade_single_order(
        pool,
        table,
        &gold_opts,
        TradeOrderKind::Gold,
        filter.clone(),
    )?;

    let mut ori_opts = options.clone();
    ori_opts.order_mode = TradeSearchOrderMode::Single(TradeOrderKind::Originium);
    let ori_report =
        search_trade_single_order(pool, table, &ori_opts, TradeOrderKind::Originium, filter)?;

    let (gold_rank, gold_final) = trade_efficiency_sort_key(&gold_report.best);
    let (ori_rank, ori_final) = trade_efficiency_sort_key(&ori_report.best);
    let gold_millis = i128::from(gold_final.millis()) * i128::from(scenario.gold_order_stations);
    let ori_millis = i128::from(ori_final.millis()) * i128::from(scenario.originium_order_stations);
    let composite_efficiency = Efficiency::try_from_millis(gold_millis + ori_millis)?;
    let ranking_gold_millis =
        i128::from(gold_rank.millis()) * i128::from(scenario.gold_order_stations);
    let ranking_ori_millis =
        i128::from(ori_rank.millis()) * i128::from(scenario.originium_order_stations);
    let composite_ranking_efficiency =
        Efficiency::try_from_millis(ranking_gold_millis + ranking_ori_millis)?;

    let best = TradeSearchHit {
        names: vec![],
        gold_names: gold_report.best.names.clone(),
        originium_names: ori_report.best.names.clone(),
        final_efficiency: composite_efficiency,
        ranking_efficiency: composite_ranking_efficiency,
        mechanic_equivalent_efficiency: gold_report.best.mechanic_equivalent_efficiency,
        rule_id: None,
        unit_trade_per_day: gold_report.best.unit_trade_per_day,
        unit_gold_per_day: gold_report.best.unit_gold_per_day,
        unit_originium_per_day: ori_report.best.unit_originium_per_day,
        breakdown: None,
    };

    Ok(TradeSearchReport {
        order_mode: TradeSearchOrderMode::Stations(scenario),
        best: best.clone(),
        top: vec![best],
        combinations: gold_report
            .combinations
            .saturating_add(ori_report.combinations),
        evaluated: gold_report.evaluated.saturating_add(ori_report.evaluated),
        elapsed: start.elapsed(),
        gold_order_line: Some(gold_report.best),
        originium_order_line: Some(ori_report.best),
    })
}

fn trade_efficiency_sort_key(hit: &TradeSearchHit) -> (Efficiency, Efficiency) {
    let final_efficiency = hit
        .breakdown
        .as_ref()
        .map_or(hit.final_efficiency, |breakdown| breakdown.final_efficiency);
    (hit.ranking_efficiency, final_efficiency)
}

#[derive(Clone, Copy)]
struct TradeLight {
    ranking_efficiency: Efficiency,
    final_efficiency: Efficiency,
    index: usize,
}

fn trade_pairs_allowed<'a>(
    names: impl Iterator<Item = &'a str> + Clone,
    forbidden_pairs: &[(String, String)],
) -> bool {
    forbidden_pairs
        .iter()
        .all(|(a, b)| !(names.clone().any(|name| name == a) && names.clone().any(|name| name == b)))
}

fn search_trade_single_order(
    pool: &TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
    order_kind: TradeOrderKind,
    mut filter: SearchTripleFilter,
) -> Result<TradeSearchReport> {
    options.cancel.check()?;
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
    let leaf_started = Instant::now();
    let mut perf = crate::profile::start_search_perf(crate::profile::SearchOperation::Trade);
    let memo_key_started = Instant::now();
    let memo_key = super::memo::trade_key(pool, table, options, order_kind, &filter)
        .ok()
        .flatten();
    let memo_key_elapsed = memo_key_started.elapsed();
    let cached_report = memo_key.as_deref().and_then(super::memo::trade_get);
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
    let setup_started = Instant::now();
    if !filter
        .forbidden_pairs
        .iter()
        .any(|(a, b)| is_global_trade_forbidden_pair(a, b))
    {
        filter.forbidden_pairs.extend(
            crate::trade::legality::GLOBAL_FORBIDDEN_TRADE_PAIRS
                .iter()
                .map(|&(a, b)| (a.to_string(), b.to_string())),
        );
    }
    let mut sub = trade_search_pool_for_order(pool, order_kind, options, &filter);
    let operator_capacity = options.operator_capacity.clamp(1, 3);
    if sub.entries.len() < operator_capacity {
        return Err(crate::error::Error::no_candidate(format!(
            "trade pool has fewer than {operator_capacity} ready operators"
        )));
    }

    let must_names = filter.must_include_names();
    if must_names.len() > operator_capacity {
        return Err(crate::error::Error::no_candidate(format!(
            "trade search requires {} operators but station capacity is {}",
            must_names.len(),
            operator_capacity
        )));
    }
    if options.top_k == 1 && sub.entries.len() > operator_capacity {
        prune_dominated_pure_flat_eff_entries(
            &mut sub,
            table,
            options,
            &filter,
            &must_names,
            operator_capacity,
        );
    }
    let n = sub.entries.len();
    let mut must_indices = Vec::with_capacity(must_names.len());
    for name in &must_names {
        let Some(idx) = sub
            .entries
            .iter()
            .position(|e| e.name == *name)
            .or_else(|| {
                if filter
                    .must_operator_override
                    .as_ref()
                    .is_some_and(|o| o.name == *name)
                {
                    Some(0)
                } else {
                    None
                }
            })
        else {
            return Err(crate::error::Error::no_candidate(format!(
                "trade pool missing must-include operator {name:?}"
            )));
        };
        if !must_indices.contains(&idx) {
            must_indices.push(idx);
        }
    }

    let combo_count = if must_indices.is_empty() {
        crate::pool::n_choose_k_u64(n, operator_capacity)
    } else {
        crate::pool::n_choose_k_u64(
            n.saturating_sub(must_indices.len()),
            operator_capacity.saturating_sub(must_indices.len()),
        )
    };
    let setup_elapsed = setup_started.elapsed();
    perf.set_progress(
        combo_count,
        0,
        0,
        crate::profile::SearchPhaseDurations {
            prepare: setup_elapsed,
            ..Default::default()
        },
    );

    let start = Instant::now();
    let prepare_started = Instant::now();
    let override_op = filter.must_operator_override.clone();
    let must_name = filter.must_include_name.clone();
    let hit_filter = filter.hit_filter;
    let forbidden_pairs = &filter.forbidden_pairs;

    let flat = flat_combinations(n, operator_capacity, &must_indices, &options.cancel)?;
    let prepare_elapsed = setup_elapsed + prepare_started.elapsed();
    perf.set_progress(
        combo_count,
        (flat.len() / operator_capacity) as u64,
        0,
        crate::profile::SearchPhaseDurations {
            prepare: prepare_elapsed,
            ..Default::default()
        },
    );
    let evaluate_started = Instant::now();
    perf.mark_live_started();
    let entry_masks = compute_trade_pool_static_predicates(&sub, table);
    let batch_counters = perf.hot_path_batch_counters();
    let evaluate_full = |combo: &[usize]| {
        eval_combo_hit_with_masks(
            &sub,
            Some(&entry_masks),
            table,
            options,
            order_kind,
            combo,
            must_name.as_deref(),
            override_op.as_ref(),
        )
    };
    let (mut order, mut full_hits) = if let Some(hit_filter) = hit_filter {
        let hits = evaluate_flat_combinations_result(
            &flat,
            operator_capacity,
            &options.cancel,
            &batch_counters,
            |_, combo| evaluate_full(combo),
            |hit| {
                hit_filter.matches(hit)
                    && trade_pairs_allowed(hit.names.iter().map(String::as_str), forbidden_pairs)
            },
        )?;
        let mut order = Vec::with_capacity(hits.len());
        let mut hit_slots = Vec::with_capacity(hits.len());
        for (index, hit) in hits.into_iter().enumerate() {
            if (index & 255) == 0 {
                options.cancel.check()?;
            }
            let (ranking_efficiency, final_efficiency) = trade_efficiency_sort_key(&hit);
            order.push(TradeLight {
                ranking_efficiency,
                final_efficiency,
                index,
            });
            hit_slots.push(Some(hit));
        }
        (order, Some(hit_slots))
    } else {
        let order = evaluate_flat_combinations_result(
            &flat,
            operator_capacity,
            &options.cancel,
            &batch_counters,
            |index, combo| {
                options
                    .finish_trade_combo_with_masks(
                        &sub,
                        Some(&entry_masks),
                        table,
                        order_kind,
                        combo,
                        must_name.as_deref(),
                        override_op.as_ref(),
                        |input, table, shift_hours| {
                            let bonus = options
                                .perception_rosemary_ranking_bonus(order_kind, &input.operators)?;
                            let scores = solve_trade_with_shift_prevalidated_view_scores(
                                input,
                                table,
                                shift_hours,
                            )?;
                            // Match the original post-solve filter, including errors from
                            // forbidden combos and the names after applying the override.
                            let allowed = trade_pairs_allowed(
                                input.operators.iter().map(|op| op.name),
                                forbidden_pairs,
                            );
                            if !allowed {
                                return Ok(None);
                            }
                            Ok(Some(TradeLight {
                                ranking_efficiency: scores.ranking_efficiency.try_add(bonus)?,
                                final_efficiency: scores.final_efficiency,
                                index,
                            }))
                        },
                    )
                    .map(Option::flatten)
            },
            |_| true,
        )?;
        (order, None)
    };
    let evaluate_elapsed = evaluate_started.elapsed();

    let candidate_attempts = (flat.len() / operator_capacity) as u64;
    let evaluated = order.len() as u64;
    perf.set_progress(
        combo_count,
        candidate_attempts,
        evaluated,
        crate::profile::SearchPhaseDurations {
            prepare: prepare_elapsed,
            evaluate: evaluate_elapsed,
            ..Default::default()
        },
    );
    let sort_started = Instant::now();
    // The previous stable order broke ties by position in the indexed enumeration.
    let cmp = |a: &TradeLight, b: &TradeLight| {
        b.ranking_efficiency
            .cmp(&a.ranking_efficiency)
            .then_with(|| b.final_efficiency.cmp(&a.final_efficiency))
            .then_with(|| a.index.cmp(&b.index))
    };
    let keep = options.top_k.max(1).min(order.len());
    if keep < order.len() {
        super::cancellable_select_nth_by(&mut order, keep - 1, &options.cancel, &cmp)?;
        order.truncate(keep);
    }
    super::cancellable_merge_sort_by(&mut order, &options.cancel, &cmp)?;
    options.cancel.check()?;
    let no_match = || {
        crate::error::Error::no_candidate(
            if filter.hit_filter.is_some()
                || filter.has_must_include()
                || !filter.forbidden_pairs.is_empty()
            {
                "no trade combo matched search filter"
            } else {
                "trade pool has fewer ready operators than station capacity"
            }
            .to_string(),
        )
    };
    let mut top = Vec::with_capacity(keep);
    for (pos, candidate) in order.into_iter().enumerate() {
        if (pos & 255) == 0 {
            options.cancel.check()?;
        }
        let hit = if let Some(hits) = &mut full_hits {
            hits[candidate.index].take()
        } else {
            let offset = candidate.index * operator_capacity;
            evaluate_full(&flat[offset..offset + operator_capacity])?
        };
        top.push(hit.ok_or_else(no_match)?);
    }
    let best = if options.top_k == 0 {
        top.pop().ok_or_else(no_match)?
    } else {
        top.first().cloned().ok_or_else(no_match)?
    };
    let sort_topk_elapsed = sort_started.elapsed();

    let report = TradeSearchReport {
        order_mode: TradeSearchOrderMode::Single(order_kind),
        best,
        top,
        combinations: combo_count,
        evaluated,
        elapsed: start.elapsed(),
        gold_order_line: None,
        originium_order_line: None,
    };
    options.cancel.check()?;
    if let Some(key) = memo_key {
        super::memo::trade_insert(key, &report);
        options.cancel.check()?;
    }
    perf.finish(
        combo_count,
        candidate_attempts,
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

fn trade_search_pool_for_order(
    pool: &TradePool,
    order_kind: TradeOrderKind,
    options: &TradeSearchOptions,
    filter: &SearchTripleFilter,
) -> TradePool {
    if options.full_pool {
        return pool.clone();
    }
    if filter.has_must_include()
        || filter.hit_filter.is_some()
        || filter
            .forbidden_pairs
            .iter()
            .any(|(a, b)| !is_global_trade_forbidden_pair(a, b))
    {
        return pool.clone();
    }

    let sub = filter_standalone_exact_with(
        pool,
        crate::FacilityKind::TradePost,
        StandaloneFilter::for_order(order_kind),
    )
    .unwrap_or_else(|| pool.clone());
    if sub.entries.len() >= 3 {
        let gold_lines = if options.layout.gold_manu_line_count > 0 {
            options.layout.gold_manu_line_count
        } else {
            options.gold_production_lines
        };
        if order_kind == TradeOrderKind::Gold && gold_lines == 2 {
            let mut expanded = sub;
            if let (Some(pozyomka), Some(tuye)) = (pool.entry("鸿雪"), pool.entry("图耶")) {
                for entry in [pozyomka, tuye] {
                    if expanded.entry(&entry.name).is_none() {
                        expanded.entries.push(entry.clone());
                    }
                }
            }
            expanded
        } else {
            sub
        }
    } else {
        pool.clone()
    }
}

fn is_shortcut_or_special_trade_name(name: &str) -> bool {
    matches!(
        name,
        "但书"
            | "可露希尔"
            | "巫恋"
            | "龙舌兰"
            | "黑键"
            | "佩佩"
            | "伺夜"
            | "贝洛内"
            | "德克萨斯"
            | "拉普兰德"
            | "能天使"
            | "蕾缪安"
            | "推进之王"
            | "摩根"
            | "维娜·维多利亚"
            | "绮良"
            | "鸿雪"
            | "图耶"
            | "孑"
            | "银灰"
    )
}

fn is_pure_constant_flat_eff_atom(atom: &EffectAtom) -> Option<f64> {
    if atom.scope != AtomScope::Room
        || atom.condition.is_some()
        || atom.selector.is_some()
        || atom.phase != Phase::Constant
    {
        return None;
    }
    let Action::AddFlatEff {
        value,
        recipe: None,
    } = atom.action
    else {
        return None;
    };
    value.is_finite().then_some(value)
}

fn collect_skill_table_referenced_names(table: &SkillTable) -> HashSet<&str> {
    let mut names = HashSet::new();
    for skill in table.skills() {
        for atom in &skill.atoms {
            match &atom.condition {
                Some(
                    Condition::PartnerInRoom { name }
                    | Condition::OperatorInBase { name }
                    | Condition::OperatorInPower { name }
                    | Condition::OperatorInManufacture { name }
                    | Condition::OperatorInTraining { name }
                    | Condition::OperatorInTrade { name },
                ) => {
                    names.insert(name.as_str());
                }
                _ => {}
            }
            if let Action::MoodDrainDeltaForOperator { operator, .. } = &atom.action {
                names.insert(operator.as_str());
            }
        }
    }
    names
}

fn collect_trade_referenced_tags<'a>(
    table: &'a SkillTable,
    layout: &'a LayoutContext,
) -> HashSet<&'a str> {
    let mut tags = HashSet::new();
    for skill in table.skills() {
        for atom in &skill.atoms {
            if let Some(Condition::TagPresentInRoom { tag } | Condition::PeerTagInRoom { tag }) =
                &atom.condition
            {
                tags.insert(tag.as_str());
            }
            if let Some(
                Selector::TaggedCountInRoom { tag }
                | Selector::TaggedCountInCurrentTradeRoom { tag }
                | Selector::CurrentTradeRoomTaggedGte { tag, .. }
                | Selector::TaggedCountInTradeSum { tag }
                | Selector::TradeStationsWithTaggedGte { tag, .. }
                | Selector::TaggedCountInBase { tag },
            ) = &atom.selector
            {
                tags.insert(tag.as_str());
            }
        }
    }
    for rule in layout.global_inject.trade_tagged() {
        tags.insert(rule.target_tag.as_str());
    }
    tags.insert(crate::layout::TAG_DURIN);
    tags.insert("cc.g.karlan");
    tags
}

fn pure_constant_flat_eff_bits(
    entry: &TradePoolEntry,
    table: &SkillTable,
    referenced_names: &HashSet<&str>,
    referenced_tags: &HashSet<&str>,
    filter: &SearchTripleFilter,
    must_names: &[String],
    gold_line_sources: &[(String, u32, bool)],
) -> Option<u64> {
    if entry.is_mechanic
        || entry
            .tags
            .iter()
            .any(|tag| referenced_tags.contains(tag.as_str()))
    {
        return None;
    }
    if must_names.iter().any(|name| name == &entry.name) {
        return None;
    }
    if filter
        .must_operator_override
        .as_ref()
        .is_some_and(|op| op.name == entry.name)
    {
        return None;
    }
    if filter
        .forbidden_pairs
        .iter()
        .any(|(a, b)| a == &entry.name || b == &entry.name)
    {
        return None;
    }
    if is_shortcut_or_special_trade_name(&entry.name)
        || referenced_names.contains(entry.name.as_str())
        || gold_line_sources
            .iter()
            .any(|(name, _, _)| name == &entry.name)
    {
        return None;
    }
    let mask =
        compute_trade_static_predicate_mask(&entry.name, entry.elite, &entry.buff_ids, table);
    if (mask & !PRED_PEPE_FORBIDDEN_FLAT_EFF) != 0 {
        return None;
    }

    let mut buff_sum = 0.0f64;
    for bid in &entry.buff_ids {
        if bid.contains("line_gold")
            || bid.contains("spd&gold")
            || bid.contains("line_durin")
            || bid == "trade_ord_law[000]"
            || bid == "trade_ord_limit_count[000]"
            || bid == crate::trade::input::TEX_MOQI_BUFF
            || bid == crate::trade::input::BLACKKEY_PERCEPTION_BUFF
            || bid.starts_with("trade_ord_spd_variable2")
            || bid.starts_with("trade_ord_long")
            || bid.starts_with("trade_ord_wt&cost")
            || bid.starts_with("trade_ord_pepe")
        {
            return None;
        }
        let skill = table.get(bid)?;
        if skill.facility != "trade" || skill.atoms.is_empty() {
            return None;
        }
        for atom in &skill.atoms {
            buff_sum += is_pure_constant_flat_eff_atom(atom)?;
        }
    }

    let effective_sum = if !entry.compiled_atoms.is_empty() {
        let mut compiled_sum = 0.0f64;
        for compiled in entry.compiled_atoms.iter() {
            compiled_sum += is_pure_constant_flat_eff_atom(&compiled.atom)?;
        }
        compiled_sum
    } else {
        buff_sum
    };
    let canonical = if effective_sum == 0.0 {
        0.0
    } else {
        effective_sum
    };
    Some(canonical.to_bits())
}

/// 仅在 `top_k == 1` 时裁剪严格不可区分的纯 `AddFlatEff` 冗余干员：
/// 同分桶内按原池下标保留前 `operator_capacity` 名，不跨桶裁剪低值，
/// 保证即使与 `孑`/阶梯技能或 `index ASC` 平局打破组合也与原全集 100% 等价。
fn prune_dominated_pure_flat_eff_entries(
    sub: &mut TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
    filter: &SearchTripleFilter,
    must_names: &[String],
    operator_capacity: usize,
) {
    let referenced_names = collect_skill_table_referenced_names(table);
    let referenced_tags = collect_trade_referenced_tags(table, &options.layout);
    let mut bucket_counts: HashMap<u64, usize> = HashMap::new();
    let mut keep = Vec::with_capacity(sub.entries.len());
    let mut pruned_any = false;

    for entry in &sub.entries {
        if let Some(bits) = pure_constant_flat_eff_bits(
            entry,
            table,
            &referenced_names,
            &referenced_tags,
            filter,
            must_names,
            &options.layout.trade_gold_line_sources,
        ) {
            let count = bucket_counts.entry(bits).or_insert(0);
            if *count >= operator_capacity {
                keep.push(false);
                pruned_any = true;
                continue;
            }
            *count += 1;
        }
        keep.push(true);
    }

    if pruned_any {
        let mut iter = keep.into_iter();
        sub.entries.retain(|_| iter.next().unwrap_or(true));
    }
}

impl TradeSearchOptions {
    /// 单个组合的 live 命中构造（含候选投影与同房禁配预筛）。
    ///
    /// 实时搜索与布局评估共用同一入口，保证产出的 `TradeSearchHit` 逐字段一致。
    pub(crate) fn solve_trade_combo(
        &self,
        pool: &TradePool,
        table: &SkillTable,
        order_kind: TradeOrderKind,
        combo: &[usize],
        must_name: Option<&str>,
        override_op: Option<&TradeOperator>,
    ) -> Result<Option<(TradeSearchHit, TradeResult)>> {
        self.solve_trade_combo_with_masks(
            pool,
            None,
            table,
            order_kind,
            combo,
            must_name,
            override_op,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn solve_trade_combo_with_masks(
        &self,
        pool: &TradePool,
        static_predicate_masks: Option<&[u16]>,
        table: &SkillTable,
        order_kind: TradeOrderKind,
        combo: &[usize],
        must_name: Option<&str>,
        override_op: Option<&TradeOperator>,
    ) -> Result<Option<(TradeSearchHit, TradeResult)>> {
        self.finish_trade_combo_with_masks(
            pool,
            static_predicate_masks,
            table,
            order_kind,
            combo,
            must_name,
            override_op,
            |input, table, shift_hours| {
                let bonus = self.perception_rosemary_ranking_bonus(order_kind, &input.operators)?;
                let result = solve_trade_with_shift_prevalidated_view(input, table, shift_hours)?;
                let mut hit = trade_search_hit_from_result(&input.operators, &result);
                hit.ranking_efficiency = hit.ranking_efficiency.try_add(bonus)?;
                Ok((hit, result))
            },
        )
    }

    pub(super) fn solve_trade_combo_efficiency_with_masks(
        &self,
        pool: &TradePool,
        static_predicate_masks: Option<&[u16]>,
        table: &SkillTable,
        order_kind: TradeOrderKind,
        combo: &[usize],
    ) -> Result<Option<Efficiency>> {
        self.finish_trade_combo_with_masks(
            pool,
            static_predicate_masks,
            table,
            order_kind,
            combo,
            None,
            None,
            |input, table, shift_hours| {
                let bonus = self.perception_rosemary_ranking_bonus(order_kind, &input.operators)?;
                let scores =
                    solve_trade_with_shift_prevalidated_view_scores(input, table, shift_hours)?;
                scores.ranking_efficiency.try_add(bonus)
            },
        )
    }

    fn perception_rosemary_ranking_bonus(
        &self,
        order_kind: TradeOrderKind,
        operators: &[TradeOperatorRef<'_>],
    ) -> Result<Efficiency> {
        if !self.perception_rosemary_credit
            || order_kind != TradeOrderKind::Gold
            || !operators
                .iter()
                .any(|op| op.name == "黑键" && op.elite >= 2)
        {
            return Ok(Efficiency::ZERO);
        }
        let bonus = crate::trade::efficiency::perception_rosemary_trade_ranking_bonus(
            self.layout.dorm_occupant_count,
            crate::trade::efficiency::GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY,
        );
        Efficiency::try_from_decimal(bonus)
    }

    pub(super) fn allocation_score_context(
        &self,
        order_kind: TradeOrderKind,
    ) -> TradeAllocationScoreContext {
        let Self {
            trade_level,
            operator_capacity: _,
            mood,
            top_k: _,
            gold_production_lines,
            layout: _,
            shift_hours,
            order_mode: _,
            full_pool: _,
            perception_rosemary_credit,
            cancel: _,
        } = self;
        TradeAllocationScoreContext {
            order_is_gold: order_kind.is_gold(),
            trade_level: *trade_level,
            mood_bits: mood.to_bits(),
            shift_hours_bits: shift_hours.to_bits(),
            gold_production_lines: *gold_production_lines,
            perception_rosemary_credit: *perception_rosemary_credit,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_trade_combo_with_masks<T>(
        &self,
        pool: &TradePool,
        static_predicate_masks: Option<&[u16]>,
        table: &SkillTable,
        order_kind: TradeOrderKind,
        combo: &[usize],
        must_name: Option<&str>,
        override_op: Option<&TradeOperator>,
        finish: impl FnOnce(&TradeRoomView<'_, '_>, &SkillTable, f64) -> Result<T>,
    ) -> Result<Option<T>> {
        let ops = build_trade_combo_operator_refs_with_masks(
            pool,
            static_predicate_masks,
            combo,
            must_name,
            override_op,
        );
        if trade_station_exclusive_violation_refs(&ops, table) {
            return Ok(None);
        }
        let shift_hours = self.layout.evaluation_hours(self.shift_hours)?;
        let gold_lines = if self.layout.gold_manu_line_count > 0 {
            self.layout.gold_manu_line_count
        } else {
            self.gold_production_lines
        };
        let projected_layout = trade_combo_layout(&self.layout, &ops);
        let input = TradeRoomView {
            level: self.trade_level,
            operators: ops,
            order_count: None,
            mood: self.mood,
            gold_production_lines: Some(gold_lines),
            durin_virtual_lines: None,
            human_fireworks: None,
            layout: projected_layout.as_view(),
            active_order_kind: order_kind,
        };
        finish(&input, table, shift_hours).map(Some)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct TradeAllocationScoreContext {
    order_is_gold: bool,
    trade_level: u8,
    mood_bits: u64,
    shift_hours_bits: u64,
    gold_production_lines: u32,
    perception_rosemary_credit: bool,
}

fn trade_search_hit_from_result(
    operators: &[TradeOperatorRef<'_>],
    result: &TradeResult,
) -> TradeSearchHit {
    let names: Vec<String> = operators.iter().map(|o| o.name.to_owned()).collect();
    let efficiency = &result.efficiency;
    let breakdown = TradeEfficiencyBreakdown {
        base_efficiency: efficiency.paper.base_efficiency,
        occupancy_efficiency: efficiency.paper.occupancy_efficiency,
        skill_efficiency: efficiency.paper.skill_efficiency,
        control_efficiency: efficiency.paper.control_efficiency,
        global_efficiency: efficiency.paper.control_efficiency,
        paper_efficiency: efficiency.paper.paper_efficiency,
        mechanic_equivalent_efficiency: result.order_mechanic.mechanic_equivalent_efficiency,
        unit_output_multiplier: efficiency.production_basis.unit_output_multiplier,
        final_efficiency: efficiency.final_efficiency,
        total_efficiency: efficiency.total_efficiency,
        equivalent_skill_efficiency: efficiency.equivalent_skill_efficiency,
        trade_equivalent_efficiency: efficiency.trade_equivalent_efficiency,
        gold_equivalent_efficiency: efficiency.gold_equivalent_efficiency,
        combined_output_value: efficiency.combined_output_value,
        unit_trade_per_day: result.production.unit.unit_trade_per_day,
        unit_gold_per_day: result.production.unit.unit_gold_per_day,
        trade_output_per_day: result.production.unit.unit_trade_per_day
            * efficiency.total_efficiency.as_f64(),
        gold_consumption_per_day: result.production.unit.gold_consumption_per_day
            * crate::trade::unit_output::GSL_GOLD_UNIT_SCALE
            * efficiency.total_efficiency.as_f64(),
        originium_shards_per_day: result.production.unit.unit_originium_per_day
            * efficiency.total_efficiency.as_f64(),
        rule_id: result.rule_id.clone(),
    };

    TradeSearchHit {
        names,
        gold_names: vec![],
        originium_names: vec![],
        final_efficiency: efficiency.final_efficiency,
        ranking_efficiency: efficiency.ranking_efficiency,
        mechanic_equivalent_efficiency: result.order_mechanic.mechanic_equivalent_efficiency,
        rule_id: result.rule_id.clone(),
        unit_trade_per_day: result.production.unit.unit_trade_per_day,
        unit_gold_per_day: result.production.unit.unit_gold_per_day,
        unit_originium_per_day: result.production.unit.unit_originium_per_day,
        breakdown: Some(breakdown),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_combo_hit_with_masks(
    pool: &TradePool,
    static_predicate_masks: Option<&[u16]>,
    table: &SkillTable,
    options: &TradeSearchOptions,
    order_kind: TradeOrderKind,
    combo: &[usize],
    must_name: Option<&str>,
    override_op: Option<&TradeOperator>,
) -> Result<Option<TradeSearchHit>> {
    Ok(options
        .solve_trade_combo_with_masks(
            pool,
            static_predicate_masks,
            table,
            order_kind,
            combo,
            must_name,
            override_op,
        )?
        .map(|(hit, _result)| hit))
}

fn trade_combo_layout<'a>(
    base: &'a SharedLayout,
    operators: &[TradeOperatorRef<'a>],
) -> TradeLayoutProjection<'a> {
    if base.auto_rotation {
        return TradeLayoutProjection::new(base);
    }
    let changes_dynamic_tag_count = base.global_inject.trade_tagged().iter().any(|rule| {
        operators
            .iter()
            .any(|operator| operator.tags.contains(&rule.target_tag))
    });
    let mut projected = if changes_dynamic_tag_count
        || trade_operator_refs_require_candidate_projection(operators)
    {
        project_trade_combo_layout(base, operators)
    } else {
        TradeLayoutProjection::new(base)
    };
    let mut accounted_atoms = operators
        .iter()
        .filter(|operator| {
            base.trade_workforce
                .iter()
                .any(|name| name == operator.name)
                && operator.compiled_atoms.iter().any(|compiled| {
                    compiled.atom.scope == AtomScope::Global
                        && matches!(compiled.atom.action, Action::StateProduce { .. })
                })
        })
        .map(|operator| operator.compiled_atoms)
        .peekable();
    if accounted_atoms.peek().is_none() {
        return projected;
    }
    for atoms in accounted_atoms {
        for ca in atoms {
            if ca.atom.scope != AtomScope::Global {
                continue;
            }
            if let Action::StateProduce { key, .. } = &ca.atom.action {
                let contribution = trade_scope_global_contribution(&ca.atom, base);
                if let Some(gk) = GlobalResourceKey::parse(key.as_str()) {
                    projected.add_global(gk, -contribution);
                }
            }
        }
    }
    projected
}

fn trade_scope_global_contribution(atom: &EffectAtom, layout: &LayoutContext) -> f64 {
    let Some(sel) = &atom.selector else {
        return 1.0
            * match &atom.action {
                Action::StateProduce { amount, .. } => *amount,
                _ => 0.0,
            };
    };
    let scale = match sel {
        Selector::DormOccupantCount => f64::from(layout.dorm_occupant_count),
        Selector::FacilityLevel | Selector::FacilityLevelMinusOne => 0.0,
        _ => 0.0,
    };
    match &atom.action {
        Action::StateProduce { amount, .. } => scale * amount,
        _ => 0.0,
    }
}

/// 把尚未提交的当前贸易房候选投影进跨设施上下文。
///
/// 搜索候选在 `resolve_base` 的 assignment 中尚不存在；依赖“在基建内”、
/// 贸易 workforce 或 `TaggedCountInTradeSum` 的机制必须看到候选本身。
/// 已经存在于贸易 workforce 的 anchor 不重复计数；本 helper 不负责
/// 选人或跨房可行性裁决。
fn project_trade_combo_layout<'a>(
    base: &'a LayoutContext,
    operators: &[TradeOperatorRef<'a>],
) -> TradeLayoutProjection<'a> {
    let mut layout = TradeLayoutProjection::new(base);
    let mut durin_in_base = base.durin_in_base;
    for operator in operators {
        if !layout.as_view().base_contains(operator.name) {
            layout.base_names.push(operator.name);
            if operator
                .tags
                .iter()
                .any(|tag| tag == crate::layout::TAG_DURIN)
            {
                durin_in_base = durin_in_base.saturating_add(1).min(4);
            }
        }
    }
    layout.durin_lines = u32::from(durin_in_base).min(4);
    let durin_delta = layout
        .durin_lines
        .saturating_sub(base.durin_virtual_lines());
    if durin_delta > 0 {
        let mut has_scaled = false;
        for &(_, _, durin_scaled) in &base.trade_gold_line_sources {
            if durin_scaled {
                has_scaled = true;
                layout.add_global(GlobalResourceKey::VirtualGoldLines, f64::from(durin_delta));
            }
        }
        if has_scaled {
            layout.set_durin_delta(durin_delta);
        }
    }
    for operator in operators {
        if layout.as_view().trade_contains(operator.name) {
            continue;
        }
        let amount = crate::trade::gold_flow::virtual_line_yield(
            operator.buff_ids,
            base.gold_manu_line_count,
            layout.durin_lines,
        );
        if amount > 0 {
            layout.push_gold_source(operator.name, amount);
            layout.add_global(GlobalResourceKey::VirtualGoldLines, f64::from(amount));
        }
        layout.trade_names.push(operator.name);
        for (tag_idx, tag) in operator.tags.iter().enumerate() {
            if operator.tags[..tag_idx].iter().any(|prev| prev == tag) {
                continue;
            }
            layout.increment_tag_count(tag.as_str());
        }
    }

    for rule in base.global_inject.trade_tagged() {
        let crate::global_resource::TradeTaggedCountScope::QualifiedTradeRooms { min } =
            rule.count_scope
        else {
            continue;
        };
        layout.mark_refresh_qualified();
        let count = operators
            .iter()
            .filter(|operator| {
                operator
                    .tags
                    .iter()
                    .any(|candidate| candidate == &rule.target_tag)
            })
            .count();
        if count >= usize::from(min) {
            layout.increment_qualified_count(&rule.target_tag, min);
        }
    }

    layout
}

pub fn hit_witch_shortcut(hit: &TradeSearchHit) -> bool {
    hit.rule_id
        .as_deref()
        .is_some_and(|id| id.starts_with("gsl_witch"))
}

pub fn hit_closure_shortcut(hit: &TradeSearchHit) -> bool {
    hit.rule_id
        .as_deref()
        .is_some_and(|id| id.starts_with("gsl_closure") || id == "gsl_blackkey_closure")
}

pub fn hit_blackkey_closure_shortcut(hit: &TradeSearchHit) -> bool {
    hit.rule_id.as_deref() == Some("gsl_blackkey_closure")
}

pub fn hit_docus_solo_shortcut(hit: &TradeSearchHit) -> bool {
    matches!(
        hit.rule_id.as_deref(),
        Some("gsl_docus_solo" | "gsl_docus_solo_e0")
    )
}
