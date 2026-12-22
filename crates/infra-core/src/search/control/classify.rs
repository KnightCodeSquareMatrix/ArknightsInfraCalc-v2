use std::collections::HashSet;

use crate::error::Result;
use crate::skill_table::SkillTable;
use crate::types::{Action, Phase, Selector};

/// 热情/MyGO 经济链 buff：补位阶段排除，避免占满剩余中枢位。
pub fn control_passion_chain_buff(buff_id: &str) -> bool {
    matches!(
        buff_id,
        "control_dorm_bd[000]"
            | "control_mp_bd&trade[000]"
            | "control_prod_bd_spd[000]"
            | "control_prod_bd_spd[010]"
    )
}

fn control_resource_producer_buff(buff_id: &str) -> bool {
    matches!(
        buff_id,
        "control_mp_bd[000]"
            | "control_mp_bd[010]"
            | "control_mp_bd2[000]"
            | "control_mp_cost&bd2[010]"
    )
}

fn control_standalone_producer_buff(buff_id: &str) -> bool {
    control_passion_chain_buff(buff_id) || control_resource_producer_buff(buff_id)
}

fn control_efficiency_inject_buff(buff_id: &str) -> bool {
    buff_id.starts_with("control_prod_spd")
        || buff_id.starts_with("control_tra_spd")
        || buff_id.starts_with("control_token_prod_spd")
        || buff_id.starts_with("control_tra_limit&spd")
        || buff_id.starts_with("control_bd_spd")
        || matches!(
            buff_id,
            "control_token_tra_spd[000]" | "control_prod_tra_spd[000]"
        )
}

pub fn control_efficiency_fill_sort_weight(entry: &crate::pool::ControlPoolEntry) -> f64 {
    // 旧调用点仍需要稳定排序 API；实际候选优劣统一由组合 solver 决定。
    let _ = entry;
    0.0
}

fn control_mood_cost_buff(buff_id: &str) -> bool {
    buff_id == "control_mp_psk[000]"
        || buff_id == "control_mp_lonely[000]"
        || buff_id == "control_mp_expand_double[000]"
        || (buff_id.starts_with("control_mp_cost[") && !buff_id.contains('&'))
        || buff_id.starts_with("control_mp_cost&faction")
}

fn control_loose_piece_buff(buff_id: &str) -> bool {
    matches!(
        buff_id,
        "control_hire_spd&bd[000]" | "control_tra_limit&spd[000]"
    )
}

fn control_clue_buff(_buff_id: &str) -> bool {
    false
}

fn control_layered_fill_buff(buff_id: &str) -> bool {
    control_loose_piece_buff(buff_id)
        || control_mood_cost_buff(buff_id)
        || control_clue_buff(buff_id)
}

pub fn control_entry_core_inject_fill(entry: &crate::pool::ControlPoolEntry) -> bool {
    if entry.name == "琴柳" {
        return false;
    }
    entry
        .buff_ids
        .iter()
        .any(|b| control_efficiency_inject_buff(b))
}

/// 返回该中枢候选会按贸易站实际标签人数动态结算的标签集合。
/// 识别依据是 atom 结构，不依赖干员名或具体倍率。
pub fn control_entry_dynamic_trade_tags(
    entry: &crate::pool::ControlPoolEntry,
    table: &SkillTable,
) -> HashSet<String> {
    let mut tags = HashSet::new();
    for buff_id in &entry.buff_ids {
        let Some(skill) = table.get(buff_id) else {
            continue;
        };
        for atom in &skill.atoms {
            if atom.phase != Phase::GlobalInject
                || !matches!(&atom.action, Action::GlobalInjectTradeEff { .. })
            {
                continue;
            }
            if let Some(
                Selector::TaggedCountInTradeSum { tag }
                | Selector::TaggedCountInCurrentTradeRoom { tag }
                | Selector::CurrentTradeRoomTaggedGte { tag, .. }
                | Selector::TradeStationsWithTaggedGte { tag, .. },
            ) = atom.selector.as_ref()
            {
                tags.insert(tag.clone());
            }
        }
    }
    tags
}

/// 返回编排规则明确分类为 deferred-optional 的贸易 producer 标签。
pub fn control_entry_deferred_trade_tags(
    entry: &crate::pool::ControlPoolEntry,
    table: &SkillTable,
) -> Result<HashSet<String>> {
    let rules = crate::response_dependency::deferred_producer_rules_for_buffs(
        table,
        entry.buff_ids.iter().map(String::as_str),
        "trade",
    )?;
    let rule_buffs: HashSet<_> = rules
        .iter()
        .map(|rule| rule.source_buff_id.as_str())
        .collect();
    let mut tags = HashSet::new();
    for buff_id in entry
        .buff_ids
        .iter()
        .filter(|buff_id| rule_buffs.contains(buff_id.as_str()))
    {
        let Some(skill) = table.get(buff_id) else {
            continue;
        };
        for atom in &skill.atoms {
            if matches!(atom.action, Action::GlobalInjectKarlanPrecision { .. }) {
                tags.insert("cc.g.karlan".to_string());
            }
            if let Some(
                Selector::TaggedCountInTradeSum { tag }
                | Selector::TaggedCountInCurrentTradeRoom { tag }
                | Selector::CurrentTradeRoomTaggedGte { tag, .. }
                | Selector::TradeStationsWithTaggedGte { tag, .. },
            ) = atom.selector.as_ref()
            {
                tags.insert(tag.clone());
            }
        }
    }
    Ok(tags)
}

pub fn control_entry_mood_cost_fill(entry: &crate::pool::ControlPoolEntry) -> bool {
    if entry.name == "琴柳" {
        return false;
    }
    if entry
        .buff_ids
        .iter()
        .any(|b| control_standalone_producer_buff(b))
    {
        return false;
    }
    entry.buff_ids.iter().any(|b| control_mood_cost_buff(b))
}

pub fn control_entry_plugin_fill(entry: &crate::pool::ControlPoolEntry) -> bool {
    if entry.name == "琴柳" {
        return false;
    }
    if entry
        .buff_ids
        .iter()
        .any(|b| control_standalone_producer_buff(b))
    {
        return false;
    }
    control_entry_core_inject_fill(entry) || control_entry_layered_fill(entry)
}

pub fn control_entry_layered_fill(entry: &crate::pool::ControlPoolEntry) -> bool {
    if entry.name == "琴柳" {
        return false;
    }
    if entry
        .buff_ids
        .iter()
        .any(|b| control_standalone_producer_buff(b) || control_efficiency_inject_buff(b))
    {
        return false;
    }
    entry.buff_ids.iter().any(|b| control_layered_fill_buff(b))
}
