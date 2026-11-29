use smallvec::SmallVec;

use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;
use crate::trade::input::{TradeOperator, TradeOperatorRef};
use crate::types::Action;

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
    if ops
        .iter()
        .any(|o| o.name == "龙舌兰" && has_long_invest_buff(o, table))
    {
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
    ops.iter()
        .any(|o| o.name != "佩佩" && operator_constant_trade_flat_eff(o, table) > 0.0)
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
}

pub(super) fn room_has_docus_mechanic(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| has_docus_buff(o, table))
}

fn room_has_pepe_exclusive(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| has_pepe_exclusive_buff(o, table))
}

fn has_pepe_exclusive_buff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    op.buff_ids.iter().any(|bid| {
        bid.starts_with("trade_ord_pepe")
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "pepe_exclusive"
                    )
                })
            })
    })
}

/// `constant` 阶段 `AddFlatEff` 之和（佩佩站互斥判定用）。
fn operator_constant_trade_flat_eff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> f64 {
    let mut flat = 0.0;
    for bid in op.buff_ids {
        let Some(skill) = table.get(bid) else {
            continue;
        };
        for atom in &skill.atoms {
            if atom.phase == crate::types::Phase::Constant {
                if let Action::AddFlatEff { value, .. } = atom.action {
                    flat += value;
                }
            }
        }
    }
    flat
}

fn has_long_invest_buff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    op.buff_ids.iter().any(|bid| {
        bid.starts_with("trade_ord_long")
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(a.action, Action::AddOrderLmdBonus { .. })
                        || matches!(
                            a.action,
                            Action::TagOrder { ref tag } if tag == "long_invest"
                        )
                })
            })
    })
}

pub(super) fn has_witch_e2(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|o| {
        o.name == "巫恋"
            && o.tier() == PromotionTier::TierUp
            && o.buff_ids
                .iter()
                .any(|bid| has_witch_peer_absorb(bid, table))
    })
}

/// 巫恋·低语：`PeerEffAbsorb` 且 `rate_per_peer > 0`（与佩佩 rate=0 区分）。
fn has_witch_peer_absorb(bid: &str, table: &SkillTable) -> bool {
    peer_absorb_rate(bid, table).is_some_and(|r| r > 0.0)
}

fn peer_absorb_rate(bid: &str, table: &SkillTable) -> Option<f64> {
    table.get(bid).and_then(|s| {
        s.atoms.iter().find_map(|a| match a.action {
            Action::PeerEffAbsorb { rate_per_peer } => Some(rate_per_peer),
            _ => None,
        })
    })
}

pub(super) fn has_docus_buff(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    op.buff_ids.iter().any(|bid| {
        bid == "trade_ord_law[000]"
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "breach"
                    )
                })
            })
    })
}

fn is_tailor_beta_id(bid: &str) -> bool {
    matches!(
        bid,
        "trade_ord_wt&cost[010]" | "trade_ord_wt&cost[011]" | "trade_ord_wt&cost[012]"
    )
}

fn is_tailor_alpha_id(bid: &str) -> bool {
    matches!(
        bid,
        "trade_ord_wt&cost[000]"
            | "trade_ord_wt&cost[001]"
            | "trade_ord_wt&cost[002]"
            | "trade_ord_wt&cost[003]"
    )
}

pub(super) fn has_tailor_beta(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    op.buff_ids.iter().any(|bid| {
        is_tailor_beta_id(bid)
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "tailor_beta"
                    )
                })
            })
    })
}

pub(super) fn has_tailor_alpha(op: &TradeOperatorRef<'_>, table: &SkillTable) -> bool {
    op.buff_ids.iter().any(|bid| {
        is_tailor_alpha_id(bid)
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "tailor_alpha"
                    )
                })
            })
    })
}

pub(super) fn has_closure(ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
    ops.iter().any(|op| {
        if op.tier() == PromotionTier::Tier0 {
            return false;
        }
        op.buff_ids.iter().any(|bid| {
            table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "closure_special"
                    )
                })
            })
        })
    })
}
