use smallvec::SmallVec;

use crate::efficiency::Efficiency;
use crate::error::Result;
use crate::global_resource::GlobalInjectManifest;
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;
use crate::trade::input::{
    is_blackkey_perception_uncached, is_tex_moqi_uncached, TradeOperator, TradeOperatorRef,
    PRED_BLACKKEY_PERCEPTION, PRED_LONG_TIER_0, PRED_LONG_TIER_UP, PRED_TEX_MOQI,
};
use crate::trade::order_mechanic::GoldDistribution;

use super::cache::trade_shortcut_cache_result_for_table;
use super::exclusivity::{
    has_closure, has_docus_buff, has_tailor_alpha, has_tailor_beta, has_witch_e2,
    penguin_bond_excluded, room_has_docus_mechanic, room_has_eureka, room_has_pepe_exclusive,
    room_has_witch_side_group_refs, trade_station_exclusive_violation_refs,
};
use super::{ShortcutTailorTier, TradeShortcutCache, TradeShortcutEntry, TradeShortcutMatch};

fn required_shortcut_entry<'a>(
    cache: &'a TradeShortcutCache,
    id: &str,
) -> Result<&'a TradeShortcutEntry> {
    cache
        .get_by_id(id)
        .ok_or_else(|| crate::error::Error::msg(format!("missing required trade shortcut {id:?}")))
}

/// 公孙：但书单走最终效率 = 纸面效率 × 社区单位产出倍率。
pub const DOCUS_MECHANIC_GOLD_PCT: f64 = 55.0;

/// 但书 + 工具人三人站（搜索/轮换均为 C(n,3)）。
pub fn is_docus_solo_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_docus_solo_station_refs(&ops, table)
}

pub(crate) fn is_docus_solo_station_refs(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.len() >= 3
        && room_has_docus_mechanic(ops, table)
        && !room_has_witch_side_group_refs(ops, table)
        && !room_has_eureka(ops, table)
        && !has_closure(ops, table)
        && !room_has_pepe_exclusive(ops, table)
}

/// 叙拉古但书链段 consumer：但书 + 伺夜 + 贝洛内（无巫恋侧）。
pub fn is_docus_syracusa_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_docus_syracusa_station_refs(&ops, table)
}

pub(crate) fn is_docus_syracusa_station_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    is_docus_solo_station_refs(ops, table)
        && ops.iter().any(|o| o.name == "伺夜")
        && ops.iter().any(|o| o.name == "贝洛内")
}

/// 链段 producer 已满足（中枢八幡海铃 E2）。
pub fn docus_syracusa_segment_active(inject: &GlobalInjectManifest) -> bool {
    inject.has_active_source_buff("control_tra_limit&spd2[000]")
}

/// 可露希尔特别订单站（不含但书/巫恋低语）。
pub fn is_closure_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_closure_station_refs(&ops, table)
}

pub(crate) fn is_closure_station_refs(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    has_closure(ops, table)
        && !has_witch_e2(ops, table)
        && !room_has_docus_mechanic(ops, table)
        && !room_has_pepe_exclusive(ops, table)
        && !room_has_eureka(ops, table)
}

/// **L3 组合短路**（机制边界见 `docs/机制防错与知识库引用.md`）：工具人表最优解查表。
pub fn resolve_trade_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
    order_eff_pre: f64,
    trade_level: u8,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    resolve_trade_shortcut_refs(&ops, table, order_eff_pre, trade_level, inject)
}

pub(crate) fn resolve_trade_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    order_eff_pre: f64,
    trade_level: u8,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    resolve_trade_shortcut_inner(ops, table, order_eff_pre, trade_level, inject, true)
}

pub(crate) fn resolve_trade_shortcut_prevalidated_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    order_eff_pre: f64,
    trade_level: u8,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    resolve_trade_shortcut_inner(ops, table, order_eff_pre, trade_level, inject, false)
}

fn resolve_trade_shortcut_inner(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    order_eff_pre: f64,
    trade_level: u8,
    inject: &GlobalInjectManifest,
    check_exclusivity: bool,
) -> Result<Option<TradeShortcutMatch>> {
    let _ = Efficiency::try_from_percent_points(order_eff_pre)?;
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
    if check_exclusivity && trade_station_exclusive_violation_refs(ops, table) {
        return Ok(None);
    }
    // 特殊订单优先级：PepeExclusive > ClosureSpecial > Eureka > Docus > Tequila。
    // 佩佩独占或尤里卡订单（含与可露希尔同场）必须走 order_mechanic 优先级结算，
    // 不得被常规/但书/巫恋/企鹅/黑键可露希尔等快捷路径拦截。
    if room_has_pepe_exclusive(ops, table) || room_has_eureka(ops, table) {
        return Ok(None);
    }
    if let Some(m) = crate::trade::segment::match_registered_trade_segment_refs(ops, table, inject)?
    {
        return Ok(Some(m));
    }
    if let Some(m) = match_docus_solo_shortcut_refs(ops, table)? {
        return Ok(Some(m));
    }
    if let Some(m) = match_witch_group_shortcut_refs(ops, table, trade_level)? {
        return Ok(Some(m));
    }
    if let Some(m) = match_blackkey_closure_shortcut_refs(ops, table)? {
        return Ok(Some(m));
    }
    // 推王龙门的 135% 贸易效率是戴菲恩中枢 producer 激活后的 RIIC-knowledge 满配值，
    // 只能通过 trade_segments 的 producer-gated 路径命中；无戴菲恩 fallback 需另建锚点。
    if let Some(m) = match_penguin_exusiai_lemuen_shortcut_refs(ops, table)? {
        return Ok(Some(m));
    }
    if let Some(m) = match_penguin_texangel_e2_shortcut_refs(ops, table)? {
        return Ok(Some(m));
    }
    if let Some(m) = match_penguin_texlap_e0_shortcut_refs(ops, table)? {
        return Ok(Some(m));
    }
    match_closure_shortcut(ops, table, order_eff_pre, trade_level)
}

/// 公孙感知链贸站：黑键 E2（乐感）+ 可露希尔 closure，第三人任意高效散件；不与但书/巫恋同房。
pub fn is_blackkey_closure_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_blackkey_closure_station_refs(&ops, table)
}

pub(crate) fn is_blackkey_closure_station_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    ops.len() >= 3
        && room_has_blackkey_perception(ops)
        && has_closure(ops, table)
        && !room_has_witch_side_group_refs(ops, table)
        && !room_has_docus_mechanic(ops, table)
        && !room_has_pepe_exclusive(ops, table)
        && !room_has_eureka(ops, table)
}

pub fn match_blackkey_closure_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_blackkey_closure_shortcut_refs(&ops, table)
}

pub(crate) fn match_blackkey_closure_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !is_blackkey_closure_station_refs(ops, table) {
        return Ok(None);
    }
    let entry = required_shortcut_entry(cache, "gsl_blackkey_closure")?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

/// 德狼「恩怨」+ 拉普兰德；第三人任意。
///
/// RIIC-knowledge 明确德克萨斯精 2 不会失去「恩怨」，所以这里不再要求
/// `TEX_ENEMY_BUFF` 只存在于 E0，也不因 E2「默契」排除德狼路线。
pub fn is_penguin_texlap_e0_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_penguin_texlap_e0_station_refs(&ops, table)
}

pub(crate) fn is_penguin_texlap_e0_station_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    ops.len() >= 3
        && ops.iter().any(|o| o.name == "德克萨斯")
        && ops.iter().any(|o| o.name == "拉普兰德")
        && !penguin_bond_excluded(ops, table)
}

pub fn match_penguin_texlap_e0_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_penguin_texlap_e0_shortcut_refs(&ops, table)
}

pub(crate) fn match_penguin_texlap_e0_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !is_penguin_texlap_e0_station_refs(ops, table) {
        return Ok(None);
    }
    let entry = required_shortcut_entry(cache, "gsl_penguin_texlap_e0")?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

/// 德克萨斯 E2「默契」+ 能天使；不含蕾缪安 E2 相伴链。
pub fn is_penguin_texangel_e2_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_penguin_texangel_e2_station_refs(&ops, table)
}

pub(crate) fn is_penguin_texangel_e2_station_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    ops.len() >= 3
        && room_has_tex_moqi(ops)
        && ops.iter().any(|o| o.name == "能天使")
        && !ops
            .iter()
            .any(|o| o.name == "蕾缪安" && o.tier() == PromotionTier::TierUp)
        && !penguin_bond_excluded(ops, table)
}

pub fn match_penguin_texangel_e2_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_penguin_texangel_e2_shortcut_refs(&ops, table)
}

pub(crate) fn match_penguin_texangel_e2_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !is_penguin_texangel_e2_station_refs(ops, table) {
        return Ok(None);
    }
    let entry = required_shortcut_entry(cache, "gsl_penguin_texangel_e2")?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

/// 能天使 + 蕾缪安 E2「相伴」；第三人任意。
pub fn is_penguin_exusiai_lemuen_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_penguin_exusiai_lemuen_station_refs(&ops, table)
}

pub(crate) fn is_penguin_exusiai_lemuen_station_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    ops.len() >= 3
        && ops.iter().any(|o| o.name == "能天使")
        && ops
            .iter()
            .any(|o| o.name == "蕾缪安" && o.tier() == PromotionTier::TierUp)
        && !penguin_bond_excluded(ops, table)
}

pub fn match_penguin_exusiai_lemuen_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_penguin_exusiai_lemuen_shortcut_refs(&ops, table)
}

pub(crate) fn match_penguin_exusiai_lemuen_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !is_penguin_exusiai_lemuen_station_refs(ops, table) {
        return Ok(None);
    }
    let entry = required_shortcut_entry(cache, "gsl_penguin_exusiai_lemuen")?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

/// 推王组：推进之王 + 摩根 + 维娜·维多利亚（需中枢戴菲恩 E2 producer）。
pub fn is_vina_lungmen_station(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    is_vina_lungmen_station_refs(&ops, table)
}

pub(crate) fn is_vina_lungmen_station_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    ops.len() >= 3
        && ops.iter().any(|o| o.name == "推进之王")
        && ops.iter().any(|o| o.name == "摩根")
        && ops.iter().any(|o| o.name == "维娜·维多利亚")
        && !room_has_pepe_exclusive(ops, table)
        && !room_has_eureka(ops, table)
        && !has_closure(ops, table)
        && !room_has_docus_mechanic(ops, table)
        && !room_has_witch_side_group_refs(ops, table)
}

pub fn match_vina_lungmen_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_vina_lungmen_shortcut_refs(&ops, table)
}

pub(crate) fn match_vina_lungmen_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !is_vina_lungmen_station_refs(ops, table) {
        return Ok(None);
    }
    let entry = required_shortcut_entry(cache, "gsl_vina_lungmen")?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

pub fn match_docus_solo_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_docus_solo_shortcut_refs(&ops, table)
}

pub(crate) fn match_docus_solo_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !is_docus_solo_station_refs(ops, table) {
        return Ok(None);
    }
    let docus_e2 = docus_operator_is_e2_refs(ops, table);
    let shortcut_id = if docus_e2 {
        "gsl_docus_solo"
    } else {
        "gsl_docus_solo_e0"
    };
    let entry = required_shortcut_entry(cache, shortcut_id)?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

pub(crate) fn docus_operator_is_e2_refs(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter()
        .find(|operator| has_docus_buff(operator, table))
        .is_some_and(|operator| operator.tier() == PromotionTier::TierUp)
}

/// 叙拉古但书链段：委托 `trade/segment` 注册表（保留 API 供测试对照）。
pub fn match_docus_syracusa_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_docus_syracusa_shortcut_refs(&ops, table, inject)
}

pub(crate) fn match_docus_syracusa_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    Ok(
        crate::trade::segment::match_registered_trade_segment_refs(ops, table, inject)?
            .filter(|m| m.entry.id == "gsl_docus_syracusa"),
    )
}

pub fn match_witch_group_shortcut(
    ops: &[TradeOperator],
    table: &SkillTable,
    trade_level: u8,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_witch_group_shortcut_refs(&ops, table, trade_level)
}

pub(crate) fn match_witch_group_shortcut_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    trade_level: u8,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if trade_level != 3 {
        return Ok(None);
    }
    let Some(kind) = classify_witch_room(ops, table) else {
        return Ok(None);
    };
    let id = match kind {
        WitchRoomKind::LongTierUpBeta => "gsl_witch_long_beta",
        WitchRoomKind::LongTierUpAlpha => "gsl_witch_long_alpha",
        WitchRoomKind::LongTierUpBlank => "gsl_witch_long_blank",
        WitchRoomKind::LongTier0Beta => "gsl_witch_long0_beta",
        WitchRoomKind::LongTier0Alpha => "gsl_witch_long0_alpha",
        WitchRoomKind::LongTier0Blank => "gsl_witch_long0_blank",
        WitchRoomKind::BetaBlankNoLongE2 => "gsl_witch_beta_blank",
    };
    let entry = required_shortcut_entry(cache, id)?.clone();
    Ok(Some(TradeShortcutMatch { entry }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WitchRoomKind {
    LongTierUpBeta,
    LongTierUpAlpha,
    LongTierUpBlank,
    LongTier0Beta,
    LongTier0Alpha,
    LongTier0Blank,
    BetaBlankNoLongE2,
}

fn classify_witch_room(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> Option<WitchRoomKind> {
    if ops.len() < 3 {
        return None;
    }
    if !has_witch_e2(ops, table) {
        return None;
    }
    // 但书单走 / 可露希尔 / 尤里卡 / 佩佩：同房有则不进巫恋核 L3。
    if room_has_docus_mechanic(ops, table)
        || has_closure(ops, table)
        || room_has_eureka(ops, table)
        || room_has_pepe_exclusive(ops, table)
    {
        return None;
    }

    let long = find_long_op(ops);
    // 龙舌兰是 5 星：精 0 / 精 1 都解析为运行时 tier_0，精 2 才是 tier_up。
    let long_tier_up = long.is_some_and(is_long_tier_up);
    let long_tier_0 = long.is_some_and(is_long_tier_0);

    let has_beta = ops
        .iter()
        .any(|o| o.name != "巫恋" && has_tailor_beta(o, table));
    let has_alpha = ops
        .iter()
        .any(|o| o.name != "巫恋" && has_tailor_alpha(o, table));

    if long_tier_up && has_beta {
        return Some(WitchRoomKind::LongTierUpBeta);
    }
    if long_tier_up && has_alpha && !has_beta {
        return Some(WitchRoomKind::LongTierUpAlpha);
    }
    if long_tier_up && !has_beta && !has_alpha {
        return Some(WitchRoomKind::LongTierUpBlank);
    }
    if long_tier_0 && has_beta {
        return Some(WitchRoomKind::LongTier0Beta);
    }
    if long_tier_0 && has_alpha && !has_beta {
        return Some(WitchRoomKind::LongTier0Alpha);
    }
    if long_tier_0 && !has_beta && !has_alpha {
        return Some(WitchRoomKind::LongTier0Blank);
    }
    if !long_tier_up && has_beta && has_blank_third(ops, table) {
        return Some(WitchRoomKind::BetaBlankNoLongE2);
    }
    None
}

#[inline]
fn has_tex_moqi(op: &TradeOperatorRef<'_>) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_TEX_MOQI) != 0;
    }
    is_tex_moqi_uncached(op.name, op.buff_ids)
}

fn room_has_tex_moqi(ops: &[TradeOperatorRef<'_>]) -> bool {
    ops.iter().any(has_tex_moqi)
}

#[inline]
fn has_blackkey_perception(op: &TradeOperatorRef<'_>) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_BLACKKEY_PERCEPTION) != 0;
    }
    is_blackkey_perception_uncached(op.tier(), op.buff_ids)
}

fn room_has_blackkey_perception(ops: &[TradeOperatorRef<'_>]) -> bool {
    ops.iter().any(has_blackkey_perception)
}

#[inline]
fn is_long_op(op: &TradeOperatorRef<'_>) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & (PRED_LONG_TIER_UP | PRED_LONG_TIER_0)) != 0;
    }
    op.name == "龙舌兰"
}

#[inline]
fn is_long_tier_up(op: &TradeOperatorRef<'_>) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_LONG_TIER_UP) != 0;
    }
    op.name == "龙舌兰" && op.tier() == PromotionTier::TierUp
}

#[inline]
fn is_long_tier_0(op: &TradeOperatorRef<'_>) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_LONG_TIER_0) != 0;
    }
    op.name == "龙舌兰" && op.tier() == PromotionTier::Tier0
}

fn find_long_op<'a, 'b>(ops: &'a [TradeOperatorRef<'b>]) -> Option<&'a TradeOperatorRef<'b>> {
    ops.iter().find(|o| is_long_op(o))
}

fn is_mechanic_filler(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if op.name == "巫恋" || op.name == "龙舌兰" {
        return false;
    }
    !has_tailor_beta(op, table) && !has_tailor_alpha(op, table) && !has_docus_buff(op, table)
}

fn has_blank_third(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| is_mechanic_filler(o, table))
}

fn match_closure_shortcut(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    order_eff_pre: f64,
    _trade_level: u8,
) -> Result<Option<TradeShortcutMatch>> {
    let cache = trade_shortcut_cache_result_for_table(table)?;
    if !has_closure(ops, table) {
        return Ok(None);
    }
    // 低语清零 / 违约互斥 / 佩佩独占 / 尤里卡同场时不得按可露希尔分档短路。
    if has_witch_e2(ops, table)
        || room_has_docus_mechanic(ops, table)
        || room_has_pepe_exclusive(ops, table)
        || room_has_eureka(ops, table)
    {
        return Ok(None);
    }
    let tiers: Vec<_> = cache.closure_entries().collect();
    let station_bonus = Efficiency::try_from_percent_points(order_eff_pre)?;
    let distance = |entry: &TradeShortcutEntry| -> i64 {
        (i64::from(station_bonus.millis()) - i64::from(closure_tier(entry).millis())).abs()
    };
    let best = tiers
        .iter()
        .min_by_key(|entry| distance(entry))
        .ok_or_else(|| crate::error::Error::msg("missing closure entries in trade_shortcuts"))?;
    if distance(best) > 250 {
        return Ok(None);
    }
    Ok(Some(TradeShortcutMatch {
        entry: (*best).clone(),
    }))
}

fn closure_tier(entry: &TradeShortcutEntry) -> Efficiency {
    station_bonus_efficiency_anchor(entry)
}

fn station_bonus_efficiency_anchor(entry: &TradeShortcutEntry) -> Efficiency {
    entry
        .r#match
        .as_ref()
        .and_then(|m| m.station_bonus_efficiency_anchor)
        .unwrap_or(Efficiency::ZERO)
}

pub(super) fn distribution_for_tier(tier: ShortcutTailorTier, level: u8) -> GoldDistribution {
    if level < 3 {
        return GoldDistribution::for_trade_level(level);
    }
    match tier {
        ShortcutTailorTier::Beta => GoldDistribution::beta_peak_lv3(),
        ShortcutTailorTier::Alpha => GoldDistribution::alpha_peak_lv3(),
        ShortcutTailorTier::Regular | ShortcutTailorTier::Docus => GoldDistribution::regular_lv3(),
    }
}

fn tier_params(gold: u8) -> (f64, f64) {
    match gold {
        2 => (144.0, 1000.0),
        3 => (210.0, 1500.0),
        4 => (276.0, 2000.0),
        _ => (144.0, 1000.0),
    }
}

pub(super) fn long_invest_bonus_avg(tier: ShortcutTailorTier, dist: &GoldDistribution) -> f64 {
    match tier {
        ShortcutTailorTier::Beta => dist.p4 * 500.0,
        ShortcutTailorTier::Regular if dist.p4 > 0.0 => dist.p4 * 250.0,
        _ => 0.0,
    }
}

pub(super) fn expected_from_dist(
    dist: &GoldDistribution,
    long_bonus: f64,
    breach_add: i32,
) -> (f64, f64) {
    let mut gold = 0.0;
    let mut exp_dur = 0.0;
    for (g, p) in [(2u8, dist.p2), (3, dist.p3), (4, dist.p4)] {
        let (dur, lmd) = tier_params(g);
        let lmd_adj = lmd + if g == 4 { long_bonus } else { 0.0 };
        let delivered_gold = if breach_add > 0 && g < 4 {
            (g as i32 + breach_add) as f64
        } else {
            g as f64
        };
        gold += p * delivered_gold;
        exp_dur += p * dur;
        let _ = lmd_adj;
    }
    (gold, if gold > 0.0 { exp_dur / gold } else { 0.0 })
}
