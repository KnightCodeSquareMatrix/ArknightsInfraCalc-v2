//! 无副作用只读贸易候选查询：meta role 尝试链与普通散件回退。

use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::layout::{BlockedNameLookup, FacilityKind, LayoutContext, SharedLayout};
use crate::pool::{karlan_precision_active, try_filter_standalone, TradePool};
use crate::skill_table::SkillTable;
use crate::trade::input::{TradeOrderKind, TradeSearchOrderMode};
use crate::trade::legality::{
    PLAIN_FORBIDDEN_TRADE_PAIRS, TEQUILA_NAME as TEQUILA_TRADE_NAME, WITCH_NAME as WITCH_TRADE_NAME,
};

use super::role_pick::pick_trade_role_hit_requiring;
use super::trade::{
    search_trade_triples_filtered, SearchTripleFilter, TradeSearchHit, TradeSearchOptions,
};

const DOCUS_TRADE_NAME: &str = "但书";
const CLOSURE_TRADE_NAME: &str = "可露希尔";
const GOLD_ORDER_CORE_NAMES: [&str; 4] = [
    DOCUS_TRADE_NAME,
    CLOSURE_TRADE_NAME,
    WITCH_TRADE_NAME,
    TEQUILA_TRADE_NAME,
];

#[derive(Debug, Clone, Copy)]
pub(crate) struct TradeMetaPickOptions {
    pub trade_level: u8,
    pub operator_capacity: usize,
    pub mood: f64,
    pub shift_hours: f64,
    pub top_k: usize,
    pub gold_production_lines: u32,
    pub prefer_witch: bool,
    pub full_pool: bool,
}

/// 未被 plan 认领的金单贸易站：但书 -> 可露希尔 -> 完整龙巫 -> 巫恋兜底 -> 企鹅 -> 普通散件。
///
/// 无副作用只读查询：供编排准入与单班填房共用。
pub(crate) fn query_trade_meta_then_plain<U: BlockedNameLookup + ?Sized>(
    pool: &TradePool,
    table: &SkillTable,
    layout: &LayoutContext,
    order: TradeOrderKind,
    options: TradeMetaPickOptions,
    used: &U,
    required_names: &[String],
) -> Result<TradeSearchHit> {
    query_trade_meta_then_plain_with_cancel(
        pool,
        table,
        layout,
        order,
        options,
        used,
        required_names,
        &crate::cancel::CancelToken::none(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn query_trade_meta_then_plain_with_cancel<U: BlockedNameLookup + ?Sized>(
    pool: &TradePool,
    table: &SkillTable,
    layout: &LayoutContext,
    order: TradeOrderKind,
    options: TradeMetaPickOptions,
    used: &U,
    required_names: &[String],
    cancel: &crate::cancel::CancelToken,
) -> Result<TradeSearchHit> {
    cancel.check()?;
    if order == TradeOrderKind::Originium
        && required_names
            .iter()
            .any(|name| GOLD_ORDER_CORE_NAMES.contains(&name.as_str()))
    {
        return Err(Error::no_candidate(
            "originium trade room cannot contain a gold-order core operator",
        ));
    }

    let shared_layout = Arc::new(layout.clone());
    let role_is_blocked = |name: &str| -> bool {
        !required_names.iter().any(|req| req == name) && used.is_blocked_name(name)
    };
    let mut role_used_cache: Option<HashSet<String>> = None;
    let build_role_used = || -> HashSet<String> {
        pool.entries
            .iter()
            .filter(|entry| role_is_blocked(&entry.name))
            .map(|entry| entry.name.clone())
            .collect()
    };

    let witch_preferred = order == TradeOrderKind::Gold && options.prefer_witch;
    if witch_preferred && !role_is_blocked(WITCH_TRADE_NAME) {
        let role_used = role_used_cache.get_or_insert_with(build_role_used);
        match pick_trade_role_hit_requiring(
            "witch",
            pool,
            table,
            trade_room_options(&shared_layout, &options, TradeOrderKind::Gold, cancel),
            layout,
            role_used,
            options.top_k,
            required_names,
        ) {
            Ok(hit) => {
                if hit.names.iter().any(|name| name == WITCH_TRADE_NAME) {
                    return Ok(hit);
                }
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {}
        }
    }
    if order == TradeOrderKind::Gold
        && !role_is_blocked(DOCUS_TRADE_NAME)
        && pool.entry(DOCUS_TRADE_NAME).is_some()
    {
        let role_used = role_used_cache.get_or_insert_with(build_role_used);
        match pick_trade_role_hit_requiring(
            "docus",
            pool,
            table,
            trade_room_options(&shared_layout, &options, TradeOrderKind::Gold, cancel),
            layout,
            role_used,
            options.top_k,
            required_names,
        ) {
            Ok(hit) => return Ok(hit),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(Error::NoCandidate(error))
                if required_names.iter().any(|name| name == DOCUS_TRADE_NAME) =>
            {
                return Err(Error::no_candidate(format!(
                    "required docus core has no legal teammate combination: {error}"
                )));
            }
            Err(_) => {}
        }
    }
    if order == TradeOrderKind::Gold
        && !role_is_blocked(CLOSURE_TRADE_NAME)
        && pool
            .entry(CLOSURE_TRADE_NAME)
            .is_some_and(|entry| entry.elite >= 2)
    {
        let role_used = role_used_cache.get_or_insert_with(build_role_used);
        match pick_trade_role_hit_requiring(
            "closure",
            pool,
            table,
            trade_room_options(&shared_layout, &options, TradeOrderKind::Gold, cancel),
            layout,
            role_used,
            options.top_k,
            required_names,
        ) {
            Ok(hit) => return Ok(hit),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {}
        }
    }
    if order == TradeOrderKind::Gold && !role_is_blocked(WITCH_TRADE_NAME) {
        let role_used = role_used_cache.get_or_insert_with(build_role_used);
        match pick_trade_role_hit_requiring(
            "witch",
            pool,
            table,
            trade_room_options(&shared_layout, &options, TradeOrderKind::Gold, cancel),
            layout,
            role_used,
            options.top_k,
            required_names,
        ) {
            Ok(hit) => {
                if hit.names.iter().any(|n| n == WITCH_TRADE_NAME) {
                    return Ok(hit);
                }
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {}
        }
    }
    if order == TradeOrderKind::Gold
        && !role_is_blocked(WITCH_TRADE_NAME)
        && pool
            .entry(TEQUILA_TRADE_NAME)
            .is_none_or(|_| role_is_blocked(TEQUILA_TRADE_NAME))
    {
        let role_used = role_used_cache.get_or_insert_with(build_role_used);
        match pick_trade_role_hit_requiring(
            "witch_fallback",
            pool,
            table,
            trade_room_options(&shared_layout, &options, TradeOrderKind::Gold, cancel),
            layout,
            role_used,
            options.top_k,
            required_names,
        ) {
            Ok(hit) => {
                if hit.names.iter().any(|n| n == WITCH_TRADE_NAME) {
                    return Ok(hit);
                }
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {}
        }
    }
    if order == TradeOrderKind::Gold {
        let role_used = role_used_cache.get_or_insert_with(build_role_used);
        match pick_trade_role_hit_requiring(
            "penguin",
            pool,
            table,
            trade_room_options(&shared_layout, &options, TradeOrderKind::Gold, cancel),
            layout,
            role_used,
            options.top_k,
            required_names,
        ) {
            Ok(hit) => return Ok(hit),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {}
        }
    }
    let plain_forbidden_pairs: Vec<(String, String)> = PLAIN_FORBIDDEN_TRADE_PAIRS
        .iter()
        .map(|&(a, b)| (a.to_string(), b.to_string()))
        .collect();
    let plain_blocked = PlainTradeBlocked {
        base: used,
        forbid_gold_core: order == TradeOrderKind::Originium,
        allow_names: required_names,
    };
    let mut search_options = trade_room_options(&shared_layout, &options, order, cancel);
    search_options.full_pool = options.full_pool;
    pick_trade_plain_hit(
        pool,
        table,
        search_options,
        SearchTripleFilter {
            must_include_names: required_names.to_vec(),
            forbidden_pairs: plain_forbidden_pairs,
            ..SearchTripleFilter::default()
        },
        &plain_blocked,
        options.top_k,
    )
}

struct PlainTradeBlocked<'a, U: BlockedNameLookup + ?Sized> {
    base: &'a U,
    forbid_gold_core: bool,
    allow_names: &'a [String],
}

impl<U: BlockedNameLookup + ?Sized> PlainTradeBlocked<'_, U> {
    fn is_blocked(&self, name: &str) -> bool {
        if self.allow_names.iter().any(|allowed| allowed == name) {
            return false;
        }
        (self.forbid_gold_core && GOLD_ORDER_CORE_NAMES.contains(&name))
            || self.base.is_blocked_name(name)
    }
}

fn pick_trade_plain_hit<U: BlockedNameLookup + ?Sized>(
    pool: &TradePool,
    table: &SkillTable,
    search_opts: TradeSearchOptions,
    filter: SearchTripleFilter,
    blocked: &PlainTradeBlocked<'_, U>,
    top_k: usize,
) -> Result<TradeSearchHit> {
    let base_sub = TradePool {
        entries: pool
            .entries
            .iter()
            .filter(|entry| !blocked.is_blocked(&entry.name))
            .cloned()
            .collect(),
        skipped: pool.skipped.clone(),
    };
    // Search the reduced standalone pool first; expand only when it cannot
    // provide a complete legal room.
    let reduced_sub = if search_opts.full_pool || filter.has_must_include() {
        base_sub.clone()
    } else if karlan_precision_active(&search_opts.layout.global_inject) {
        base_sub.clone()
    } else {
        try_filter_standalone(
            &base_sub,
            FacilityKind::TradePost,
            search_opts.operator_capacity,
        )
    };
    let full_pool = base_sub;
    let sub = if reduced_sub.entries.len() < search_opts.operator_capacity {
        full_pool.clone()
    } else {
        reduced_sub
    };
    if sub.entries.is_empty() {
        if !filter.has_must_include() {
            return Ok(TradeSearchHit {
                names: Vec::new(),
                gold_names: Vec::new(),
                originium_names: Vec::new(),
                final_efficiency: crate::Efficiency::ZERO,
                mechanic_equivalent_efficiency: crate::Efficiency::ZERO,
                rule_id: None,
                unit_trade_per_day: 0.0,
                unit_gold_per_day: 0.0,
                unit_originium_per_day: 0.0,
                breakdown: None,
            });
        }
        return Err(Error::no_candidate(format!(
            "trade pool has {} ready operators (need {})",
            sub.entries.len(),
            search_opts.operator_capacity
        )));
    }
    let mut opts = search_opts;
    opts.operator_capacity = opts.operator_capacity.min(sub.entries.len());
    opts.top_k = top_k;
    let ordinary = match search_trade_triples_filtered(&sub, table, &opts, filter.clone()) {
        Ok(report) => Ok(report),
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(_) if !filter.has_must_include() => {
            let mut fallback_filter = filter.clone();
            fallback_filter.hit_filter = None;
            search_trade_triples_filtered(&full_pool, table, &opts, fallback_filter)
        }
        Err(error) => Err(error),
    }
    .and_then(|report| pick_first_disjoint_trade_hit(report.best, report.top, blocked));
    if let Err(Error::Cancelled) = ordinary {
        return Err(Error::Cancelled);
    }

    // The standalone pool omits this two-line gold-flow pair. Compare its best
    // legal third teammate against the ordinary winner without claiming the core Plan.
    if opts.order_mode == TradeSearchOrderMode::Single(TradeOrderKind::Gold)
        && opts.gold_production_lines == 2
        && !filter.has_must_include()
        && filter.hit_filter.is_none()
        && full_pool.entry("鸿雪").is_some()
        && full_pool.entry("图耶").is_some()
        && opts.operator_capacity >= 2
    {
        let mut pair_filter = filter;
        pair_filter.must_include_names = vec!["鸿雪".to_string(), "图耶".to_string()];
        let mut pair_opts = opts;
        pair_opts.full_pool = true;
        match search_trade_triples_filtered(&full_pool, table, &pair_opts, pair_filter) {
            Ok(report) => {
                if let Ok(pair) = pick_first_disjoint_trade_hit(report.best, report.top, blocked) {
                    let score = |hit: &TradeSearchHit| {
                        hit.breakdown
                            .as_ref()
                            .map_or(hit.final_efficiency, |value| value.final_efficiency)
                    };
                    if ordinary
                        .as_ref()
                        .map_or(true, |winner| score(&pair) > score(winner))
                    {
                        return Ok(pair);
                    }
                }
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {}
        }
    }
    ordinary
}

fn trade_hit_names(hit: &TradeSearchHit) -> &[String] {
    if !hit.names.is_empty() {
        &hit.names
    } else if !hit.gold_names.is_empty() {
        &hit.gold_names
    } else {
        &hit.originium_names
    }
}

fn pick_first_disjoint_trade_hit<U: BlockedNameLookup + ?Sized>(
    best: TradeSearchHit,
    top: Vec<TradeSearchHit>,
    blocked: &PlainTradeBlocked<'_, U>,
) -> Result<TradeSearchHit> {
    top.into_iter()
        .chain(std::iter::once(best))
        .find(|h| !trade_hit_names(h).iter().any(|n| blocked.is_blocked(n)))
        .ok_or_else(|| Error::no_candidate("no disjoint trade triple"))
}

fn trade_room_options(
    layout: &SharedLayout,
    options: &TradeMetaPickOptions,
    order: TradeOrderKind,
    cancel: &crate::cancel::CancelToken,
) -> TradeSearchOptions {
    TradeSearchOptions {
        trade_level: options.trade_level,
        operator_capacity: options.operator_capacity,
        top_k: options.top_k,
        mood: options.mood,
        shift_hours: options.shift_hours,
        layout: Arc::clone(layout),
        gold_production_lines: options.gold_production_lines,
        order_mode: TradeSearchOrderMode::Single(order),
        cancel: cancel.clone(),
        ..TradeSearchOptions::default()
    }
}
