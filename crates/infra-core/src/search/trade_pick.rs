//! 无副作用只读贸易候选查询：meta role 尝试链与普通散件回退。

use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::layout::{BlockedNameLookup, FacilityKind, LayoutContext, SharedLayout};
use crate::pool::{
    karlan_precision_active, try_filter_standalone_with, StandaloneFilter, TradePool,
};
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

/// 按锚点约束补齐贸易站；空金单站的核心角色与全池普通组合按最终效率竞争。
///
/// 无副作用只读查询：供编排准入与单班填房共用。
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
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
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
    let mut search_options = trade_room_options(&shared_layout, &options, order, cancel);
    search_options.full_pool =
        options.full_pool || (order == TradeOrderKind::Gold && required_names.is_empty());

    let role_is_blocked = |name: &str| -> bool {
        !required_names.iter().any(|req| req == name) && used.is_blocked_name(name)
    };
    let mut best_role: Option<TradeSearchHit> = None;
    let mut skip_redundant_roles_for_full_plain = false;
    let mut full_plain_docus_ready = false;
    let mut full_plain_closure_ready = false;

    if order == TradeOrderKind::Gold {
        let tequila_unavailable = pool
            .entry(TEQUILA_TRADE_NAME)
            .is_none_or(|_| role_is_blocked(TEQUILA_TRADE_NAME));
        let witch_role = if tequila_unavailable {
            "witch_fallback"
        } else {
            "witch"
        };
        let anchored_role = if required_names.iter().any(|name| name == DOCUS_TRADE_NAME) {
            Some("docus")
        } else if required_names.iter().any(|name| name == CLOSURE_TRADE_NAME) {
            Some("closure")
        } else if required_names
            .iter()
            .any(|name| matches!(name.as_str(), WITCH_TRADE_NAME | TEQUILA_TRADE_NAME))
        {
            Some(witch_role)
        } else {
            None
        };
        // Existing anchors constrain the role. Other anchors use only plain search.
        if required_names.is_empty() || anchored_role.is_some() {
            let role_used: HashSet<String> = pool
                .entries
                .iter()
                .filter(|entry| role_is_blocked(&entry.name))
                .map(|entry| entry.name.clone())
                .collect();
            let pick_role = |role| {
                pick_trade_role_hit_requiring(
                    role,
                    pool,
                    table,
                    trade_room_options(&shared_layout, &options, order, cancel),
                    layout,
                    &role_used,
                    options.top_k,
                    required_names,
                )
            };
            if let Some(role) = anchored_role {
                return pick_role(role);
            }
            let docus_ready =
                !role_is_blocked(DOCUS_TRADE_NAME) && pool.entry(DOCUS_TRADE_NAME).is_some();
            let closure_ready = !role_is_blocked(CLOSURE_TRADE_NAME)
                && pool
                    .entry(CLOSURE_TRADE_NAME)
                    .is_some_and(|entry| entry.elite >= 2);
            let witch_ready =
                !role_is_blocked(WITCH_TRADE_NAME) && pool.entry(WITCH_TRADE_NAME).is_some();
            // `plain` with `full_pool = true` enumerates all legal combos containing
            // docus, closure, or penguin, except pairs forbidden by `PLAIN_FORBIDDEN_TRADE_PAIRS`
            // (`("巫恋", "龙舌兰")`). `docus` always excludes witch-side; `penguin` uses 2 slots
            // so cannot fit both; `closure` can only include E0 巫恋 + 龙舌兰 when 巫恋 < E2.
            let closure_allows_witch_e0_tequila = closure_ready
                && !tequila_unavailable
                && witch_ready
                && pool
                    .entry(WITCH_TRADE_NAME)
                    .is_some_and(|entry| entry.elite < 2);
            skip_redundant_roles_for_full_plain = required_names.is_empty()
                && search_options.full_pool
                && !closure_allows_witch_e0_tequila;
            full_plain_docus_ready = docus_ready;
            full_plain_closure_ready = closure_ready;

            let roles: &[(&str, bool)] = if skip_redundant_roles_for_full_plain {
                &[(witch_role, witch_ready)]
            } else if options.prefer_witch {
                // Preferences determine ties only. Every available role competes on efficiency.
                &[
                    (witch_role, witch_ready),
                    ("docus", docus_ready),
                    ("closure", closure_ready),
                    ("penguin", true),
                ]
            } else {
                &[
                    ("docus", docus_ready),
                    ("closure", closure_ready),
                    (witch_role, witch_ready),
                    ("penguin", true),
                ]
            };
            for &(role, available) in roles {
                if !available {
                    continue;
                }
                match pick_role(role) {
                    Ok(hit) => {
                        if best_role.as_ref().is_none_or(|best| {
                            (hit.ranking_efficiency, hit.final_efficiency)
                                > (best.ranking_efficiency, best.final_efficiency)
                        }) {
                            best_role = Some(hit);
                        }
                    }
                    Err(Error::NoCandidate(_)) => {}
                    Err(error) => return Err(error),
                }
            }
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
    let plain_top_k = 1;
    let plain = pick_trade_plain_hit_with_top(
        pool,
        table,
        order,
        search_options,
        SearchTripleFilter {
            must_include_names: required_names.to_vec(),
            forbidden_pairs: plain_forbidden_pairs,
            ..SearchTripleFilter::default()
        },
        &plain_blocked,
        plain_top_k,
    );
    if skip_redundant_roles_for_full_plain {
        let hit_score = |hit: &TradeSearchHit| (hit.ranking_efficiency, hit.final_efficiency);
        let role_used_cell: std::cell::OnceCell<HashSet<String>> = std::cell::OnceCell::new();
        let pick_role = |role| {
            let role_used = role_used_cell.get_or_init(|| {
                pool.entries
                    .iter()
                    .filter(|entry| role_is_blocked(&entry.name))
                    .map(|entry| entry.name.clone())
                    .collect()
            });
            pick_trade_role_hit_requiring(
                role,
                pool,
                table,
                trade_room_options(&shared_layout, &options, order, cancel),
                layout,
                role_used,
                options.top_k,
                required_names,
            )
        };
        return match (best_role, plain) {
            (Some(witch_hit), Ok((plain_hit, _)))
                if hit_score(&witch_hit) >= hit_score(&plain_hit) =>
            {
                if options.prefer_witch || hit_score(&witch_hit) > hit_score(&plain_hit) {
                    Ok(witch_hit)
                } else {
                    for (role, ready) in [
                        ("docus", full_plain_docus_ready),
                        ("closure", full_plain_closure_ready),
                    ] {
                        if !ready {
                            continue;
                        }
                        match pick_role(role) {
                            Ok(hit) if hit_score(&hit) == hit_score(&witch_hit) => {
                                return Ok(hit);
                            }
                            Ok(_) | Err(Error::NoCandidate(_)) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    Ok(witch_hit)
                }
            }
            (_, Ok((plain_hit, plain_top))) => {
                let plain_score = hit_score(&plain_hit);
                let all_ties_in_top = plain_top_k > 0
                    && !plain_top.is_empty()
                    && (plain_top.len() < plain_top_k
                        || plain_top
                            .last()
                            .is_some_and(|last| hit_score(last) < plain_score));
                if all_ties_in_top {
                    if full_plain_docus_ready {
                        if let Some(hit) = plain_top.iter().find(|hit| {
                            hit_score(hit) == plain_score
                                && hit.names.iter().any(|name| name == DOCUS_TRADE_NAME)
                        }) {
                            return Ok(hit.clone());
                        }
                    }
                    if full_plain_closure_ready {
                        if let Some(hit) = plain_top.iter().find(|hit| {
                            hit_score(hit) == plain_score
                                && hit.names.iter().any(|name| name == CLOSURE_TRADE_NAME)
                        }) {
                            return Ok(hit.clone());
                        }
                    }
                    if plain_top
                        .iter()
                        .any(|hit| hit_score(hit) == plain_score && is_penguin_shortcut_hit(hit))
                    {
                        match pick_role("penguin") {
                            Ok(hit) if hit_score(&hit) == plain_score => return Ok(hit),
                            Ok(_) | Err(Error::NoCandidate(_)) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    Ok(plain_hit)
                } else if plain_top_k == 1
                    && full_plain_docus_ready
                    && plain_hit.names.iter().any(|name| name == DOCUS_TRADE_NAME)
                {
                    Ok(plain_hit)
                } else {
                    for (role, ready) in [
                        ("docus", full_plain_docus_ready),
                        ("closure", full_plain_closure_ready),
                        ("penguin", true),
                    ] {
                        if !ready {
                            continue;
                        }
                        match pick_role(role) {
                            Ok(hit) if hit_score(&hit) == plain_score => return Ok(hit),
                            Ok(_) | Err(Error::NoCandidate(_)) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    Ok(plain_hit)
                }
            }
            (Some(witch_hit), Err(Error::NoCandidate(_))) => {
                if options.prefer_witch {
                    return Ok(witch_hit);
                }
                for (role, ready) in [
                    ("docus", full_plain_docus_ready),
                    ("closure", full_plain_closure_ready),
                ] {
                    if !ready {
                        continue;
                    }
                    match pick_role(role) {
                        Ok(hit) if hit_score(&hit) >= hit_score(&witch_hit) => return Ok(hit),
                        Ok(_) | Err(Error::NoCandidate(_)) => {}
                        Err(err) => return Err(err),
                    }
                }
                Ok(witch_hit)
            }
            (None, Err(Error::NoCandidate(err))) => {
                for (role, ready) in [
                    ("docus", full_plain_docus_ready),
                    ("closure", full_plain_closure_ready),
                    ("penguin", true),
                ] {
                    if !ready {
                        continue;
                    }
                    match pick_role(role) {
                        Ok(hit) => return Ok(hit),
                        Err(Error::NoCandidate(_)) => {}
                        Err(other) => return Err(other),
                    }
                }
                Err(Error::NoCandidate(err))
            }
            (_, Err(err)) => Err(err),
        };
    }
    match (best_role, plain) {
        (Some(role), Ok((plain, _)))
            if (role.ranking_efficiency, role.final_efficiency)
                >= (plain.ranking_efficiency, plain.final_efficiency) =>
        {
            Ok(role)
        }
        (Some(role), Err(Error::NoCandidate(_))) => Ok(role),
        (_, Ok((plain, _))) => Ok(plain),
        (_, Err(err)) => Err(err),
    }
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

fn is_penguin_shortcut_hit(hit: &TradeSearchHit) -> bool {
    matches!(
        hit.rule_id.as_deref(),
        Some("gsl_penguin_exusiai_lemuen" | "gsl_penguin_texangel_e2" | "gsl_penguin_texlap_e0")
    )
}

fn pick_trade_plain_hit_with_top<U: BlockedNameLookup + ?Sized>(
    pool: &TradePool,
    table: &SkillTable,
    order: TradeOrderKind,
    search_opts: TradeSearchOptions,
    filter: SearchTripleFilter,
    blocked: &PlainTradeBlocked<'_, U>,
    top_k: usize,
) -> Result<(TradeSearchHit, Vec<TradeSearchHit>)> {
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
        try_filter_standalone_with(
            &base_sub,
            FacilityKind::TradePost,
            search_opts.operator_capacity,
            StandaloneFilter::for_order(order),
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
            return Ok((
                TradeSearchHit {
                    names: Vec::new(),
                    gold_names: Vec::new(),
                    originium_names: Vec::new(),
                    final_efficiency: crate::Efficiency::ZERO,
                    ranking_efficiency: crate::Efficiency::ZERO,
                    mechanic_equivalent_efficiency: crate::Efficiency::ZERO,
                    rule_id: None,
                    unit_trade_per_day: 0.0,
                    unit_gold_per_day: 0.0,
                    unit_originium_per_day: 0.0,
                    breakdown: None,
                },
                Vec::new(),
            ));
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
        Err(Error::NoCandidate(_)) if !filter.has_must_include() => {
            let mut fallback_filter = filter.clone();
            fallback_filter.hit_filter = None;
            search_trade_triples_filtered(&full_pool, table, &opts, fallback_filter)
        }
        Err(error) => Err(error),
    }
    .and_then(|report| {
        let hit = pick_first_disjoint_trade_hit(&report.best, &report.top, blocked)?;
        Ok((hit, report.top))
    });
    if let Err(err) = &ordinary {
        if !matches!(err, Error::NoCandidate(_)) {
            return ordinary;
        }
    }

    // The standalone pool omits this two-line gold-flow pair. Compare its best
    // legal third teammate against the ordinary winner without claiming the core Plan.
    if opts.order_mode == TradeSearchOrderMode::Single(TradeOrderKind::Gold)
        && !opts.full_pool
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
                if let Ok(pair) = pick_first_disjoint_trade_hit(&report.best, &report.top, blocked)
                {
                    let score = |hit: &TradeSearchHit| {
                        let final_eff = hit
                            .breakdown
                            .as_ref()
                            .map_or(hit.final_efficiency, |value| value.final_efficiency);
                        (hit.ranking_efficiency, final_eff)
                    };
                    if ordinary
                        .as_ref()
                        .map_or(true, |(winner, _)| score(&pair) > score(winner))
                    {
                        return Ok((pair, report.top));
                    }
                }
            }
            Err(Error::NoCandidate(_)) => {}
            Err(err) => return Err(err),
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
    best: &TradeSearchHit,
    top: &[TradeSearchHit],
    blocked: &PlainTradeBlocked<'_, U>,
) -> Result<TradeSearchHit> {
    top.iter()
        .chain(std::iter::once(best))
        .find(|h| !trade_hit_names(h).iter().any(|n| blocked.is_blocked(n)))
        .cloned()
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
        full_pool: options.full_pool,
        perception_rosemary_credit:
            crate::layout::deferred_support::perception_projection_is_eligible()
                && order == TradeOrderKind::Gold,
        cancel: cancel.clone(),
        ..TradeSearchOptions::default()
    }
}
