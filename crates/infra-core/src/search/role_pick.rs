//! Meta 贸易站落位：读 `trade_segments.json` 的 `roles[].pick_steps` 驱动 fallback 链。

use std::collections::HashSet;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::layout::LayoutContext;
use crate::pool::{filter_trade_pool, TradePool};
use crate::skill_table::SkillTable;
use crate::trade::segment::{
    segment_producer_active, try_trade_registry_cache_for_table, RolePickStep, TradeSegmentCache,
    TradeSegmentDef,
};
use crate::trade::shortcut::TradeShortcutCache;

use super::trade::{
    hit_blackkey_closure_shortcut, hit_closure_shortcut, hit_docus_solo_shortcut,
    hit_witch_shortcut, search_trade_triples, search_trade_triples_filtered, SearchTripleFilter,
    TradeSearchHit, TradeSearchOptions,
};

pub fn hit_docus_syracusa_shortcut(hit: &TradeSearchHit) -> bool {
    hit.rule_id.as_deref() == Some("gsl_docus_syracusa")
}

fn hit_shortcut_id(hit: &TradeSearchHit, shortcut_id: &str) -> bool {
    hit.rule_id.as_deref() == Some(shortcut_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub enum TradeHitFilterId {
    DocusSolo,
    DocusSyracusa,
    Closure,
    BlackkeyClosure,
    Witch,
    WitchBeta,
    WitchAlpha,
    WitchBlank,
    PenguinTexlapE0,
    PenguinTexangelE2,
    PenguinExusiaiLemuen,
    Karlan,
}

impl TradeHitFilterId {
    pub(super) fn matches(self, hit: &TradeSearchHit) -> bool {
        match self {
            Self::DocusSolo => hit_docus_solo_shortcut(hit),
            Self::DocusSyracusa => hit_docus_syracusa_shortcut(hit),
            Self::Closure => hit_closure_shortcut(hit),
            Self::BlackkeyClosure => hit_blackkey_closure_shortcut(hit),
            Self::Witch => hit_witch_shortcut(hit),
            Self::WitchBeta => hit_witch_beta(hit),
            Self::WitchAlpha => hit_witch_alpha(hit),
            Self::WitchBlank => hit_witch_blank(hit),
            Self::PenguinTexlapE0 => hit_shortcut_id(hit, "gsl_penguin_texlap_e0"),
            Self::PenguinTexangelE2 => hit_shortcut_id(hit, "gsl_penguin_texangel_e2"),
            Self::PenguinExusiaiLemuen => hit_shortcut_id(hit, "gsl_penguin_exusiai_lemuen"),
            Self::Karlan => hit_karlan_jie(hit),
        }
    }
}

/// Meta 站落位：按 `roles[].pick_steps` 顺序尝试。
///
/// `trade_segments.json` 的 role 只表达一个核心策略，例如“必须包含但书/可露/巫恋，
/// 优先命中某个 L3 shortcut”。普通散件兜底由调用方显式处理，避免 role 自己退化成
/// 无核心干员的 plain 站。
pub fn pick_trade_role_hit(
    role_id: &str,
    pool: &TradePool,
    table: &SkillTable,
    search_opts: TradeSearchOptions,
    layout: &LayoutContext,
    used: &HashSet<String>,
    top_k: usize,
) -> Result<TradeSearchHit> {
    pick_trade_role_hit_requiring(role_id, pool, table, search_opts, layout, used, top_k, &[])
}

/// 在 role 自身核心约束之外，再要求包含一组已解析成员；用于轮换 reserve
/// 在不同目标房复用同一个实际 cohort。
#[allow(clippy::too_many_arguments)]
pub fn pick_trade_role_hit_requiring(
    role_id: &str,
    pool: &TradePool,
    table: &SkillTable,
    search_opts: TradeSearchOptions,
    layout: &LayoutContext,
    used: &HashSet<String>,
    _top_k: usize,
    additional_required: &[String],
) -> Result<TradeSearchHit> {
    search_opts.cancel.check()?;
    let registry = try_trade_registry_cache_for_table(table)?;
    let cache = &registry.segments;
    let shortcuts = &registry.shortcuts;
    let role = cache
        .role(role_id)
        .ok_or_else(|| crate::error::Error::msg(format!("unknown trade role {role_id}")))?;

    let sub = filter_trade_pool(pool, used);
    let operator_capacity = search_opts.operator_capacity.clamp(1, 3);
    if sub.entries.len() < operator_capacity {
        return Err(crate::error::Error::no_candidate(format!(
            "trade pool has {} ready operators (need {operator_capacity})",
            sub.entries.len(),
        )));
    }
    let mut opts = search_opts;
    opts.top_k = 1;

    for step in &role.pick_steps {
        opts.cancel.check()?;
        match resolve_role_pick_step(role_id, step, cache, shortcuts)? {
            ParsedRolePickStep::Segment {
                segment,
                only_if_producer,
                hit_filter,
            } => {
                if only_if_producer
                    && !segment_producer_active(&segment.producer, &layout.global_inject)
                {
                    continue;
                }
                match pick_with_step_filter(
                    &sub,
                    table,
                    &opts,
                    Some(hit_filter),
                    step_must_include_names(step, additional_required),
                    used,
                ) {
                    Ok(hit) => return Ok(hit),
                    Err(crate::error::Error::NoCandidate(_)) => {}
                    Err(err) => return Err(err),
                }
            }
            ParsedRolePickStep::Shortcut { hit_filter }
            | ParsedRolePickStep::Filtered { hit_filter } => {
                match pick_with_step_filter(
                    &sub,
                    table,
                    &opts,
                    Some(hit_filter),
                    step_must_include_names(step, additional_required),
                    used,
                ) {
                    Ok(hit) => return Ok(hit),
                    Err(crate::error::Error::NoCandidate(_)) => {}
                    Err(err) => return Err(err),
                }
            }
            ParsedRolePickStep::Unfiltered => {
                match pick_with_step_filter(
                    &sub,
                    table,
                    &opts,
                    None,
                    step_must_include_names(step, additional_required),
                    used,
                ) {
                    Ok(hit) => return Ok(hit),
                    Err(crate::error::Error::NoCandidate(_)) => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }

    Err(crate::error::Error::no_candidate(format!(
        "trade role {role_id}: no pick step succeeded"
    )))
}

#[derive(Clone, Copy)]
pub(crate) enum ParsedRolePickStep<'a> {
    Segment {
        segment: &'a TradeSegmentDef,
        only_if_producer: bool,
        hit_filter: TradeHitFilterId,
    },
    Shortcut {
        hit_filter: TradeHitFilterId,
    },
    Filtered {
        hit_filter: TradeHitFilterId,
    },
    Unfiltered,
}

pub(crate) fn resolve_role_pick_step<'a>(
    role_id: &str,
    step: &'a RolePickStep,
    segments: &'a TradeSegmentCache,
    shortcuts: &TradeShortcutCache,
) -> Result<ParsedRolePickStep<'a>> {
    match step.kind.as_str() {
        "segment" => {
            if step.shortcut_id.is_some() || step.hit_filter.is_some() {
                return Err(Error::msg(format!(
                    "trade role {:?} segment step must not specify shortcut_id or hit_filter",
                    role_id
                )));
            }
            let segment_id = step.segment_id.as_deref().ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} segment step is missing required segment_id",
                    role_id
                ))
            })?;
            let segment = segments.segment(segment_id).ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} step references missing trade segment {:?}",
                    role_id, segment_id
                ))
            })?;
            if shortcuts.get_by_id(&segment.shortcut_id).is_none() {
                return Err(Error::msg(format!(
                    "trade role {:?} segment {:?} references missing trade shortcut {:?}",
                    role_id, segment_id, segment.shortcut_id
                )));
            }
            let hit_filter = shortcut_hit_filter(&segment.shortcut_id).ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} segment {:?} shortcut {:?} is not supported by role_pick",
                    role_id, segment_id, segment.shortcut_id
                ))
            })?;
            Ok(ParsedRolePickStep::Segment {
                segment,
                only_if_producer: step.only_if_producer.unwrap_or(false),
                hit_filter,
            })
        }
        "shortcut" => {
            if step.segment_id.is_some()
                || step.hit_filter.is_some()
                || step.only_if_producer.is_some()
            {
                return Err(Error::msg(format!(
                    "trade role {:?} shortcut step must not specify segment_id, hit_filter, or only_if_producer",
                    role_id
                )));
            }
            let shortcut_id = step.shortcut_id.as_deref().ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} shortcut step is missing required shortcut_id",
                    role_id
                ))
            })?;
            if shortcuts.get_by_id(shortcut_id).is_none() {
                return Err(Error::msg(format!(
                    "trade role {:?} step references missing trade shortcut {:?}",
                    role_id, shortcut_id
                )));
            }
            let hit_filter = shortcut_hit_filter(shortcut_id).ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} shortcut {:?} is not supported by role_pick",
                    role_id, shortcut_id
                ))
            })?;
            Ok(ParsedRolePickStep::Shortcut { hit_filter })
        }
        "filtered" => {
            if step.segment_id.is_some()
                || step.shortcut_id.is_some()
                || step.only_if_producer.is_some()
            {
                return Err(Error::msg(format!(
                    "trade role {:?} filtered step must not specify segment_id, shortcut_id, or only_if_producer",
                    role_id
                )));
            }
            let filter_id = step.hit_filter.as_deref().ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} filtered step is missing required hit_filter",
                    role_id
                ))
            })?;
            let hit_filter = named_hit_filter(filter_id).ok_or_else(|| {
                Error::msg(format!(
                    "trade role {:?} step references unsupported hit_filter {:?}",
                    role_id, filter_id
                ))
            })?;
            Ok(ParsedRolePickStep::Filtered { hit_filter })
        }
        "unfiltered" => {
            if step.segment_id.is_some()
                || step.shortcut_id.is_some()
                || step.hit_filter.is_some()
                || step.only_if_producer.is_some()
            {
                return Err(Error::msg(format!(
                    "trade role {:?} unfiltered step must not specify segment_id, shortcut_id, hit_filter, or only_if_producer",
                    role_id
                )));
            }
            Ok(ParsedRolePickStep::Unfiltered)
        }
        other => Err(Error::msg(format!(
            "trade role {:?} has unknown pick_step kind {:?}",
            role_id, other
        ))),
    }
}

/// 但书核心站：精0/精二均可作为核心，队友按最终效率统一排序。
///
/// `gsl_docus_*` shortcut 只参与组合结算，不参与候选优先级。
pub fn pick_docus_trade_hit(
    pool: &TradePool,
    table: &SkillTable,
    search_opts: TradeSearchOptions,
    layout: &LayoutContext,
    used: &HashSet<String>,
    top_k: usize,
) -> Result<TradeSearchHit> {
    if pool.entry("但书").is_none() {
        return Err(crate::error::Error::msg("docus role requires owned 但书"));
    }
    pick_trade_role_hit("docus", pool, table, search_opts, layout, used, top_k)
}

fn pick_with_step_filter(
    pool: &TradePool,
    table: &SkillTable,
    search_opts: &TradeSearchOptions,
    hit_filter: Option<TradeHitFilterId>,
    must_include_names: Vec<String>,
    used: &HashSet<String>,
) -> Result<TradeSearchHit> {
    if hit_filter.is_none() && must_include_names.is_empty() {
        let report = search_trade_triples(pool, table, search_opts)?;
        return pick_disjoint_trade_hit(report.best, report.top, used);
    }
    let report = search_trade_triples_filtered(
        pool,
        table,
        search_opts,
        SearchTripleFilter {
            must_include_names,
            hit_filter,
            ..SearchTripleFilter::default()
        },
    )?;
    pick_disjoint_trade_hit(report.best, report.top, used)
}

fn step_must_include_names(
    step: &crate::trade::segment::RolePickStep,
    additional_required: &[String],
) -> Vec<String> {
    let mut names = additional_required.to_vec();
    if let Some(name) = step.must_include_name.as_ref() {
        names.push(name.clone());
    }
    for name in &step.must_include_names {
        if !names.iter().any(|n| n == name) {
            names.push(name.clone());
        }
    }
    names
}

fn shortcut_hit_filter(shortcut_id: &str) -> Option<TradeHitFilterId> {
    use TradeHitFilterId::*;
    match shortcut_id {
        "gsl_docus_solo" => Some(DocusSolo),
        "gsl_docus_syracusa" => Some(DocusSyracusa),
        id if id.starts_with("gsl_closure") => Some(Closure),
        id if id.starts_with("gsl_witch") => Some(Witch),
        "gsl_penguin_texlap_e0" => Some(PenguinTexlapE0),
        "gsl_penguin_texangel_e2" => Some(PenguinTexangelE2),
        "gsl_penguin_exusiai_lemuen" => Some(PenguinExusiaiLemuen),
        "gsl_blackkey_closure" => Some(BlackkeyClosure),
        _ => None,
    }
}

fn named_hit_filter(filter_id: &str) -> Option<TradeHitFilterId> {
    use TradeHitFilterId::*;
    match filter_id {
        "docus_solo" => Some(DocusSolo),
        "docus_syracusa" => Some(DocusSyracusa),
        "closure" => Some(Closure),
        "blackkey_closure" => Some(BlackkeyClosure),
        "witch_beta" => Some(WitchBeta),
        "witch_alpha" => Some(WitchAlpha),
        "witch_blank" => Some(WitchBlank),
        "witch_fallback" => Some(Witch),
        "karlan" => Some(Karlan),
        _ => None,
    }
}

fn hit_witch_beta(hit: &TradeSearchHit) -> bool {
    matches!(
        hit.rule_id.as_deref(),
        Some("gsl_witch_long_beta" | "gsl_witch_long0_beta")
    )
}

fn hit_witch_alpha(hit: &TradeSearchHit) -> bool {
    matches!(
        hit.rule_id.as_deref(),
        Some("gsl_witch_long_alpha" | "gsl_witch_long0_alpha")
    )
}

fn hit_witch_blank(hit: &TradeSearchHit) -> bool {
    matches!(
        hit.rule_id.as_deref(),
        Some("gsl_witch_long_blank" | "gsl_witch_long0_blank")
    )
}

/// 喀兰核心：银灰和孑必须同站。孑加崖心、讯使、角峰这类低档协同不算核心。
fn hit_karlan_jie(hit: &TradeSearchHit) -> bool {
    hit.names.iter().any(|n| n == "孑") && hit.names.iter().any(|n| n == "银灰")
}

fn pick_disjoint_trade_hit(
    best: TradeSearchHit,
    top: Vec<TradeSearchHit>,
    used: &HashSet<String>,
) -> Result<TradeSearchHit> {
    top.into_iter()
        .chain(std::iter::once(best))
        .filter(|hit| trade_hit_names(hit).iter().all(|n| !used.contains(n)))
        .max_by_key(role_pick_sort_key)
        .ok_or_else(|| crate::error::Error::no_candidate("no disjoint trade triple"))
}

fn role_pick_sort_key(hit: &TradeSearchHit) -> (Efficiency, Efficiency) {
    let final_efficiency = hit
        .breakdown
        .as_ref()
        .map_or(hit.final_efficiency, |breakdown| breakdown.final_efficiency);
    (hit.ranking_efficiency, final_efficiency)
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
