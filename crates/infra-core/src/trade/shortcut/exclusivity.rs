use smallvec::SmallVec;

use crate::skill_table::SkillTable;
use crate::trade::input::{
    is_closure_uncached, is_docus_buff_uncached, is_eureka_uncached, is_long_invest_uncached,
    is_pepe_exclusive_uncached, is_pepe_forbidden_flat_eff_uncached, is_tailor_alpha_uncached,
    is_tailor_beta_uncached, is_witch_e2_uncached, TradeOperator, TradeOperatorRef, PRED_CLOSURE,
    PRED_DOCUS_BUFF, PRED_EUREKA, PRED_LONG_INVEST, PRED_PEPE_EXCLUSIVE,
    PRED_PEPE_FORBIDDEN_FLAT_EFF, PRED_TAILOR_ALPHA, PRED_TAILOR_BETA, PRED_WITCH_E2,
};

use super::matchers::is_blackkey_closure_station_refs;

/// 巫恋核 / 龙舌兰投资 / 裁缝 α/β（与但书、可露希尔互斥的「巫恋侧」机制）。
pub fn room_has_witch_side_group(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    room_has_witch_side_group_refs(&ops, table)
}

pub(crate) fn room_has_witch_side_group_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    if has_witch_e2(ops, table) {
        return true;
    }
    if ops.iter().any(|o| is_long_invest(o, table)) {
        return true;
    }
    ops.iter()
        .any(|o| has_tailor_beta(o, table) || has_tailor_alpha(o, table))
}

/// 但书（合同法/违约）与巫恋侧机制 **不得同站**。
pub fn docus_tailor_exclusive_violation(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    docus_tailor_exclusive_violation_refs(&ops, table)
}

pub(crate) fn docus_tailor_exclusive_violation_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    room_has_docus_mechanic(ops, table) && room_has_witch_side_group_refs(ops, table)
}

/// 佩佩独占站：同房不得进驻提供订单获取效率% 的干员（工具人位应填上限/心情等）。
pub fn pepe_station_trade_eff_violation(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    pepe_station_trade_eff_violation_refs(&ops, table)
}

pub(crate) fn pepe_station_trade_eff_violation_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    if !room_has_pepe_exclusive(ops, table) {
        return false;
    }
    room_has_pepe_forbidden_flat_eff(ops, table)
}

fn room_has_pepe_forbidden_flat_eff(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| is_pepe_forbidden_flat_eff(o, table))
}

/// 贸易站同房互斥（公孙长乐）：违约 / 特别订单 / 巫恋低语 / 佩佩+效率人 不得混排。
pub fn trade_station_exclusive_violation(ops: &[TradeOperator], table: &SkillTable) -> bool {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    trade_station_exclusive_violation_refs(&ops, table)
}

pub(crate) fn trade_station_exclusive_violation_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
) -> bool {
    crate::profile::record_exclusive_check();
    let docus = room_has_docus_mechanic(ops, table);
    let closure = has_closure(ops, table);
    let witch = has_witch_e2(ops, table);
    let pepe = room_has_pepe_exclusive(ops, table);
    let witch_side = (docus || pepe) && room_has_witch_side_group_refs(ops, table);

    if docus && witch_side {
        return true;
    }
    if pepe && room_has_pepe_forbidden_flat_eff(ops, table) {
        return true;
    }
    if pepe && (docus || closure || witch_side) {
        return true;
    }
    if docus && closure {
        return true;
    }
    if witch && closure {
        return true;
    }
    false
}

pub(super) fn penguin_bond_excluded(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    room_has_docus_mechanic(ops, table)
        || room_has_witch_side_group_refs(ops, table)
        || is_blackkey_closure_station_refs(ops, table)
        || has_closure(ops, table)
        || room_has_eureka(ops, table)
        || room_has_pepe_exclusive(ops, table)
}

pub(super) fn room_has_docus_mechanic(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| has_docus_buff(o, table))
}

pub(super) fn room_has_eureka(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| has_eureka_buff(o, table))
}

pub(super) fn room_has_pepe_exclusive(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| has_pepe_exclusive_buff(o, table))
}

#[inline]
fn has_eureka_buff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_EUREKA) != 0;
    }
    is_eureka_uncached(op.buff_ids, table)
}

#[inline]
fn has_pepe_exclusive_buff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_PEPE_EXCLUSIVE) != 0;
    }
    is_pepe_exclusive_uncached(op.buff_ids, table)
}

#[inline]
fn is_pepe_forbidden_flat_eff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_PEPE_FORBIDDEN_FLAT_EFF) != 0;
    }
    is_pepe_forbidden_flat_eff_uncached(op.name, op.buff_ids, table)
}

#[inline]
fn is_long_invest(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_LONG_INVEST) != 0;
    }
    is_long_invest_uncached(op.name, op.buff_ids, table)
}

#[inline]
fn is_witch_e2(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_WITCH_E2) != 0;
    }
    is_witch_e2_uncached(op.name, op.tier(), op.buff_ids, table)
}

pub(super) fn has_witch_e2(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| is_witch_e2(o, table))
}

#[inline]
pub(super) fn has_docus_buff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_DOCUS_BUFF) != 0;
    }
    is_docus_buff_uncached(op.buff_ids, table)
}

#[inline]
pub(super) fn has_tailor_beta(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_TAILOR_BETA) != 0;
    }
    is_tailor_beta_uncached(op.buff_ids, table)
}

#[inline]
pub(super) fn has_tailor_alpha(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_TAILOR_ALPHA) != 0;
    }
    is_tailor_alpha_uncached(op.buff_ids, table)
}

#[inline]
fn is_closure_op(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    if let Some(mask) = op.static_predicates() {
        return (mask & PRED_CLOSURE) != 0;
    }
    is_closure_uncached(op.tier(), op.buff_ids, table)
}

pub(super) fn has_closure(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|op| is_closure_op(op, table))
}
