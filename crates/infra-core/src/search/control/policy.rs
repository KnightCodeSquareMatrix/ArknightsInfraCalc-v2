use std::collections::HashSet;

use crate::control::ControlOperator;
use crate::global_resource::GlobalResourceKey;
use crate::layout::LayoutContext;
use crate::scoring::{evaluate_control_inject_policy, TradeManuEfficiencyComponents};
use crate::skill_table::SkillTable;
use crate::types::{Action, Condition, RecipeKind, Selector};

use super::{ControlPolicyBreakdown, ControlSearchOptions};

/// 体系外中枢补位分层：散件（单走八幡海铃）→ 心情（EW / 玛恩纳）→ 线索。

/// 中枢搜索排序：当前为贸易/制造注入%之和。
///
/// 公孙长乐口径下不需要跨贸易/制造平衡公式；贸易站赤金订单总效率、
/// 制造赤金效率、制造经验效率作为分量分别解释。这里保留裸加只作为
/// 当前中枢候选的局部排序策略，并通过 `scoring` 命名入口显式标记。
///
/// vpower、木天蓼、心情扣分不在此评分——它们分别在制造站 resolve、调查团 consumer、
/// 轮换层心情管理里体现。
///
/// 返回完整的 policy 分解；`.policy_sort_key` 只用于中枢候选排序。
pub(super) fn evaluate_control_policy(
    result: &crate::control::ControlCenterResult,
    _operators: &[ControlOperator],
    _table: &SkillTable,
    _mood_model: &crate::mood::MoodModel,
    options: &ControlSearchOptions,
    _global_recovery: crate::mood::ControlGlobalRecoverySummary,
) -> ControlPolicyBreakdown {
    let mood_penalty: f64 = result
        .operator_mood_drains
        .values()
        .filter(|v| **v > 0.0)
        .sum();

    let trade_inject = result
        .inject
        .trade_eff_pct_with_tag_counts(&options.layout.trade_tagged_count_sum);
    let manu_gold = result.inject.manu_eff_for(RecipeKind::Gold);
    let manu_br = result.inject.manu_eff_for(RecipeKind::BattleRecord);
    let gold_line_count = options.layout.gold_manu_line_count.min(u32::from(u8::MAX)) as u8;
    let battle_record_line_count = options
        .layout
        .manufacture_station_count
        .saturating_sub(gold_line_count);
    let component_score = evaluate_control_inject_policy(TradeManuEfficiencyComponents {
        trade_eff_pct: trade_inject,
        gold_manu_eff_pct: manu_gold,
        battle_record_manu_eff_pct: manu_br,
        trade_station_count: options.layout.trade_station_count,
        gold_line_count,
        battle_record_line_count,
    });
    let inject_subtotal = component_score.sort_key_pct;

    let matatabi = result.global.get(GlobalResourceKey::Matatabi);
    let virtual_power = result.global.get(GlobalResourceKey::VirtualPower);

    ControlPolicyBreakdown {
        policy: component_score.policy,
        trade_inject_pct: trade_inject,
        manu_gold_inject_pct: manu_gold,
        manu_br_inject_pct: manu_br,
        inject_subtotal,
        virtual_power,
        matatabi,
        matatabi_consumer_active: options.matatabi_consumer_active,
        mood_penalty,
        policy_sort_key: inject_subtotal,
        ..ControlPolicyBreakdown::default()
    }
}

pub(crate) fn control_inject_policy_sort_key_for_assignment(
    layout: &LayoutContext,
    blueprint: &crate::layout::BaseBlueprint,
    assignment: &crate::layout::BaseAssignment,
    instances: &crate::instances::OperatorInstances,
) -> f64 {
    evaluate_control_inject_policy(
        project_control_inject(layout, blueprint, assignment, instances).raw,
    )
    .sort_key_pct
}

/// The legacy raw policy counts each global source once. The paper policy
/// compares its footprint on the layout, including each local recipient once.
pub(crate) struct ControlInjectProjection {
    raw: TradeManuEfficiencyComponents,
    pub room_trade: f64,
    pub room_manufacture: f64,
}

pub(crate) fn project_control_inject(
    layout: &LayoutContext,
    blueprint: &crate::layout::BaseBlueprint,
    assignment: &crate::layout::BaseAssignment,
    instances: &crate::instances::OperatorInstances,
) -> ControlInjectProjection {
    let empty = std::collections::HashMap::new();
    let global_trade = layout
        .global_inject
        .trade_eff_pct_with_scoped_tag_counts(&layout.trade_tagged_count_sum, &empty);
    let current_room_increment: f64 = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::TradePost)
        .map(|room| {
            let mut counts = std::collections::HashMap::new();
            for operator in assignment.operators_in(&room.id) {
                let mut seen = HashSet::new();
                for tag in instances.tags_for(&operator.name, operator.tier()) {
                    if seen.insert(tag.clone()) {
                        *counts.entry(tag).or_insert(0) += 1;
                    }
                }
            }
            layout
                .global_inject
                .trade_eff_pct_with_scoped_tag_counts(&layout.trade_tagged_count_sum, &counts)
                - global_trade
        })
        .sum();
    let mut gold_manu = layout.global_inject.manu_eff_for(RecipeKind::Gold);
    let mut battle_record_manu = layout.global_inject.manu_eff_for(RecipeKind::BattleRecord);
    let mut room_manufacture = 0.;
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::Factory)
    {
        let Some(crate::layout::RoomProduct::Factory { recipe }) = room.product.as_ref() else {
            continue;
        };
        let tagged: f64 = assignment
            .operators_in(&room.id)
            .iter()
            .flat_map(|operator| {
                let tags = instances.tags_for(&operator.name, operator.tier());
                layout
                    .global_inject
                    .manu_tagged()
                    .iter()
                    .filter(move |rule| {
                        rule.recipe.is_none_or(|target| target == *recipe)
                            && tags.iter().any(|tag| tag == &rule.target_tag)
                    })
                    .map(|rule| rule.value)
            })
            .sum();
        room_manufacture += layout.global_inject.manu_eff_for(*recipe) + tagged;
        match recipe {
            RecipeKind::Gold => gold_manu += tagged,
            RecipeKind::BattleRecord => battle_record_manu += tagged,
            RecipeKind::All | RecipeKind::Originium => {}
        }
    }
    ControlInjectProjection {
        room_trade: global_trade * f64::from(layout.trade_station_count) + current_room_increment,
        room_manufacture,
        raw: TradeManuEfficiencyComponents {
            trade_eff_pct: global_trade + current_room_increment,
            gold_manu_eff_pct: gold_manu,
            battle_record_manu_eff_pct: battle_record_manu,
            trade_station_count: layout.trade_station_count,
            gold_line_count: layout.gold_manu_line_count.min(u32::from(u8::MAX)) as u8,
            battle_record_line_count: layout
                .manufacture_station_count
                .saturating_sub(layout.gold_manu_line_count.min(u32::from(u8::MAX)) as u8),
        },
    }
}

pub(crate) fn control_inject_policy_sort_key_upper_bound(
    layout: &LayoutContext,
    blueprint: &crate::layout::BaseBlueprint,
    table: &SkillTable,
) -> f64 {
    // Precision gain is settled by the trade interpreter on the selected
    // workforce. The old positive-inject bound cannot bound that interaction.
    if layout.global_inject.karlan_precision().is_some() {
        return f64::INFINITY;
    }
    let support_dependent = layout.global_inject.active_source_buffs().any(|buff_id| {
        table.get(buff_id).is_some_and(|skill| {
            skill.atoms.iter().any(|atom| {
                let policy_action = matches!(
                    &atom.action,
                    Action::GlobalInjectTradeEff { .. }
                        | Action::GlobalInjectManuEff { .. }
                        | Action::GlobalInjectManuTaggedEff { .. }
                );
                let condition_is_safe = matches!(
                    atom.condition.as_ref(),
                    None | Some(
                        Condition::MoodAbove { .. }
                            | Condition::MoodAboveOrEq { .. }
                            | Condition::MoodBelow { .. }
                            | Condition::MoodBelowOrEq { .. }
                            | Condition::OwnerEliteGte { .. }
                            | Condition::OwnerEliteBelow { .. }
                            | Condition::PartnerInRoom { .. }
                            | Condition::TagPresentInRoom { .. }
                            | Condition::PeerTagInRoom { .. }
                            | Condition::OwnerLacksBuff { .. }
                            | Condition::ExternalMomentumGteField {}
                            | Condition::FieldMomentumGtExternal {}
                    )
                );
                let selector_is_safe = matches!(
                    atom.selector.as_ref(),
                    None | Some(
                        Selector::TaggedCountInControl { .. }
                            | Selector::ControlOperatorCount
                            | Selector::TradeStationCount
                            | Selector::PowerStationCount
                            | Selector::TaggedCountInTradeSum { .. }
                            | Selector::TaggedCountInCurrentTradeRoom { .. }
                            | Selector::CurrentTradeRoomTaggedGte { .. }
                            | Selector::TradeStationsWithTaggedGte { .. }
                            | Selector::TaggedCountInManuSum { .. }
                    )
                );
                policy_action && (!condition_is_safe || !selector_is_safe)
            })
        })
    });
    if support_dependent {
        return f64::INFINITY;
    }
    let mut upper = layout.clone();
    let trade_rules: Vec<_> = upper.global_inject.trade_tagged().to_vec();
    let max_trade_slots: u8 = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::TradePost)
        .map(|room| room.operator_capacity().min(usize::from(u8::MAX)) as u8)
        .fold(0u8, u8::saturating_add);
    for rule in &trade_rules {
        match rule.count_scope {
            crate::global_resource::TradeTaggedCountScope::AllTradeRooms => {
                upper
                    .trade_tagged_count_sum
                    .entry(rule.target_tag.clone())
                    .and_modify(|count| *count = (*count).max(max_trade_slots))
                    .or_insert(max_trade_slots);
            }
            crate::global_resource::TradeTaggedCountScope::QualifiedTradeRooms { min } => {
                let rooms = blueprint
                    .rooms
                    .iter()
                    .filter(|room| {
                        room.kind == crate::layout::FacilityKind::TradePost
                            && room.operator_capacity() >= usize::from(min)
                    })
                    .count()
                    .min(usize::from(u8::MAX)) as u8;
                upper.trade_stations_tagged_gte.insert(
                    crate::layout::trade_station_tagged_gte_key(&rule.target_tag, min),
                    rooms,
                );
            }
            crate::global_resource::TradeTaggedCountScope::CurrentTradeRoom
            | crate::global_resource::TradeTaggedCountScope::CurrentTradeRoomMin { .. } => {}
        }
    }
    upper
        .global_inject
        .refresh_qualified_trade_counts(&upper.trade_stations_tagged_gte);

    let max_manu_slots: u8 = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::Factory)
        .map(|room| room.operator_capacity().min(usize::from(u8::MAX)) as u8)
        .fold(0u8, u8::saturating_add);
    for rule in upper.global_inject.manu_count_scaled().to_vec() {
        upper
            .manu_tagged_count_sum
            .entry(rule.target_tag)
            .and_modify(|count| *count = (*count).max(max_manu_slots))
            .or_insert(max_manu_slots);
    }
    upper
        .global_inject
        .refresh_manu_count_scaled(&upper.manu_tagged_count_sum);

    let empty = std::collections::HashMap::new();
    let global_trade = upper
        .global_inject
        .trade_eff_pct_with_scoped_tag_counts(&upper.trade_tagged_count_sum, &empty);
    let current_room_increment: f64 = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::TradePost)
        .map(|room| {
            let count = room.operator_capacity().min(usize::from(u8::MAX)) as u8;
            let current: std::collections::HashMap<_, _> = trade_rules
                .iter()
                .filter(|rule| rule.count_scope.is_current_trade_room_scoped())
                .map(|rule| (rule.target_tag.clone(), count))
                .collect();
            upper
                .global_inject
                .trade_eff_pct_with_scoped_tag_counts(&upper.trade_tagged_count_sum, &current)
                - global_trade
        })
        .sum();
    let mut gold_manu = upper.global_inject.manu_eff_for(RecipeKind::Gold);
    let mut battle_record_manu = upper.global_inject.manu_eff_for(RecipeKind::BattleRecord);
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::Factory)
    {
        let Some(crate::layout::RoomProduct::Factory { recipe }) = room.product.as_ref() else {
            continue;
        };
        let per_operator: f64 = upper
            .global_inject
            .manu_tagged()
            .iter()
            .filter(|rule| rule.recipe.is_none_or(|target| target == *recipe))
            .map(|rule| rule.value.max(0.0))
            .sum();
        let tagged = per_operator * room.operator_capacity() as f64;
        match recipe {
            RecipeKind::Gold => gold_manu += tagged,
            RecipeKind::BattleRecord => battle_record_manu += tagged,
            RecipeKind::All | RecipeKind::Originium => {}
        }
    }
    evaluate_control_inject_policy(TradeManuEfficiencyComponents {
        trade_eff_pct: global_trade + current_room_increment,
        gold_manu_eff_pct: gold_manu,
        battle_record_manu_eff_pct: battle_record_manu,
        trade_station_count: upper.trade_station_count,
        gold_line_count: upper.gold_manu_line_count.min(u32::from(u8::MAX)) as u8,
        battle_record_line_count: upper
            .manufacture_station_count
            .saturating_sub(upper.gold_manu_line_count.min(u32::from(u8::MAX)) as u8),
    })
    .sort_key_pct
}
