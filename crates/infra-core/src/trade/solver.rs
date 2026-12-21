use super::layout::{TradeLayout, TradeLayoutView};
use serde::Serialize;

use crate::error::Result;
use crate::skill_table::SkillTable;
use crate::trade::efficiency::{
    PaperTradeEfficiency, TradeEfficiency, GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY,
};
use crate::trade::input::{TradeOrderKind, TradeRoomInput, TradeRoomView};
use crate::trade::interpreter::{apply_trade_phases, TradeEvaluationContext};
use crate::trade::order_mechanic::{self, OrderMechanicResult, SpecialOrderKind};
use crate::trade::shortcut;
use crate::trade::unit_output::{
    compute_unit_output, daily_yield, regular_trade_unit_output_per_day, TradeDailyYield,
    TradeUnitOutput,
};

#[derive(Debug, Clone, Serialize)]
pub struct OperatorMoodDrain {
    pub name: String,
    pub drain_delta_per_hour: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeResult {
    pub final_order_limit: i32,
    pub order_mechanic: OrderMechanicResult,
    pub efficiency: TradeEfficiency,
    pub rule_id: Option<String>,
    pub mood_drain: Vec<OperatorMoodDrain>,
    pub production: TradeProductionReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeProductionReport {
    pub unit: crate::trade::unit_output::TradeUnitOutput,
    pub daily_at_shift: TradeDailyYield,
}

fn mood_drain_from_ctx(
    ctx: &TradeEvaluationContext<'_, impl TradeLayout>,
) -> Vec<OperatorMoodDrain> {
    ctx.mood_drain_summary()
        .into_iter()
        .map(|(name, drain_delta_per_hour)| OperatorMoodDrain {
            name,
            drain_delta_per_hour,
        })
        .collect()
}

fn build_production(
    unit: TradeUnitOutput,
    efficiency: &TradeEfficiency,
    shift_hours: f64,
) -> TradeProductionReport {
    TradeProductionReport {
        daily_at_shift: daily_yield(&unit, efficiency, shift_hours),
        unit,
    }
}

fn resolve_unit_output(
    ctx: &TradeEvaluationContext<'_, impl TradeLayout>,
    mechanic: &OrderMechanicResult,
    sc: Option<&shortcut::TradeShortcutMatch>,
    level: u8,
) -> Result<TradeUnitOutput> {
    let reference = if mechanic.order_kind.is_gold() {
        GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY
    } else {
        order_mechanic::baseline_unit_trade_lv3_originium()
    };
    let mut unit = sc
        .and_then(|m| m.unit_output_from_anchor(reference))
        .unwrap_or_else(|| {
            let caps = ctx.mechanic_caps();
            compute_unit_output(ctx, &mechanic.gold_distribution, &caps, mechanic)
        });

    let community_trade_unit = sc.and_then(|m| m.community_unit_trade_per_day(level, reference));

    if let Some(unit_trade_per_day) = community_trade_unit {
        unit.replace_trade_unit_output(unit_trade_per_day, reference);
    } else if mechanic.order_kind.is_gold()
        && sc.is_none_or(|m| m.entry.tailor_tier == shortcut::ShortcutTailorTier::Regular)
        && mechanic.dominant_kind == SpecialOrderKind::NormalGold
        && mechanic.mechanic_equivalent_efficiency.is_zero()
    {
        unit.replace_trade_unit_output(regular_trade_unit_output_per_day(level), reference);
    }
    if let Some(gsl_unit_gold) = sc.and_then(|matched| matched.entry.unit_gsl_gold_anchor) {
        unit.replace_gsl_gold_unit_output(gsl_unit_gold);
    }

    Ok(unit)
}

fn build_efficiency(
    paper: PaperTradeEfficiency,
    unit: &TradeUnitOutput,
    mechanic: &OrderMechanicResult,
    rule_id: Option<String>,
) -> Result<TradeEfficiency> {
    let reference = if mechanic.order_kind.is_gold() {
        GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY
    } else {
        order_mechanic::baseline_unit_trade_lv3_originium()
    };
    TradeEfficiency::try_new(
        paper,
        reference,
        unit.unit_trade_per_day,
        unit.gold_consumption_per_day * crate::trade::unit_output::GSL_GOLD_UNIT_SCALE,
        rule_id,
        !mechanic.ignores_order_eff(),
    )
}

pub fn solve_trade(input: &TradeRoomInput, table: &SkillTable) -> Result<TradeResult> {
    solve_trade_with_shift(input, table, 24.0)
}

pub(crate) fn solve_trade_with_shift_prevalidated_view(
    input: &TradeRoomView<'_, '_>,
    table: &SkillTable,
    shift_hours: f64,
) -> Result<TradeResult> {
    solve_trade_with_shift_inner(input, table, shift_hours, false, finalize_trade_result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TradeEfficiencyScores {
    pub final_efficiency: crate::efficiency::Efficiency,
    pub ranking_efficiency: crate::efficiency::Efficiency,
}

pub(crate) fn solve_trade_with_shift_prevalidated_view_scores(
    input: &TradeRoomView<'_, '_>,
    table: &SkillTable,
    shift_hours: f64,
) -> Result<TradeEfficiencyScores> {
    solve_trade_with_shift_inner(
        input,
        table,
        shift_hours,
        false,
        |_, _, _, efficiency, _, _, _| TradeEfficiencyScores {
            final_efficiency: efficiency.final_efficiency,
            ranking_efficiency: efficiency.ranking_efficiency,
        },
    )
}

pub fn solve_trade_with_shift(
    input: &TradeRoomInput,
    table: &SkillTable,
    shift_hours: f64,
) -> Result<TradeResult> {
    solve_trade_with_shift_inner(
        &input.as_view(),
        table,
        shift_hours,
        true,
        finalize_trade_result,
    )
}

pub(crate) fn solve_trade_with_shift_allow_exclusivity_overlap(
    input: &TradeRoomInput,
    table: &SkillTable,
    shift_hours: f64,
) -> Result<TradeResult> {
    solve_trade_with_shift_inner(
        &input.as_view(),
        table,
        shift_hours,
        false,
        finalize_trade_result,
    )
}

fn finalize_trade_result(
    ctx: &TradeEvaluationContext<'_, impl TradeLayout>,
    final_order_limit: i32,
    mechanic: OrderMechanicResult,
    efficiency: TradeEfficiency,
    rule_id: Option<String>,
    unit: TradeUnitOutput,
    shift_hours: f64,
) -> TradeResult {
    let production = build_production(unit, &efficiency, shift_hours);
    TradeResult {
        final_order_limit,
        order_mechanic: mechanic,
        efficiency,
        rule_id,
        mood_drain: mood_drain_from_ctx(ctx),
        production,
    }
}

fn solve_trade_with_shift_inner<'a, 'layout, T>(
    input: &TradeRoomView<'a, 'layout>,
    table: &SkillTable,
    shift_hours: f64,
    check_exclusivity: bool,
    finalize: impl Fn(
        &TradeEvaluationContext<'a, TradeLayoutView<'layout>>,
        i32,
        OrderMechanicResult,
        TradeEfficiency,
        Option<String>,
        TradeUnitOutput,
        f64,
    ) -> T,
) -> Result<T> {
    crate::profile::record_trade_solve();
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
    if input.active_order_kind == TradeOrderKind::Originium && input.level < 3 {
        return Err(crate::error::Error::msg(
            "originium trade orders require a level-3 trade post",
        ));
    }
    if check_exclusivity
        && shortcut::trade_station_exclusive_violation_refs(&input.operators, table)
    {
        return Err(crate::error::Error::msg(
            "trade station violates mechanism exclusivity (docus / closure / witch)",
        ));
    }

    let mut ctx = TradeEvaluationContext::from_view(input);
    apply_trade_phases(&mut ctx, table);

    let order_eff_base = ctx.order_eff_base();
    let inject = input.layout.inject();
    let order_eff_pre = ctx.order_eff_total();
    let (order_eff_skill, order_eff_global) = if inject
        .trade_tagged()
        .iter()
        .any(|rule| rule.count_scope.is_current_trade_room())
    {
        // Keep the nonlocal contribution of each family and attribute the increase
        // from the current room to skill efficiency.
        let global = inject.trade_eff_pct_excluding_current_room(
            |tag| input.layout.tag_count(tag),
            |tag, min, resolved_count| input.layout.qualified_rule_count(tag, min, resolved_count),
        );
        (order_eff_pre - order_eff_base - global, global)
    } else {
        let skill = ctx.order_eff_skill();
        (skill, order_eff_pre - order_eff_base - skill)
    };
    let paper_efficiency = PaperTradeEfficiency::try_from_percent_points(
        order_eff_base,
        order_eff_skill,
        order_eff_global,
    )?;

    if input.active_order_kind.is_gold() {
        let sc = if check_exclusivity {
            shortcut::resolve_trade_shortcut_refs(
                &input.operators,
                table,
                order_eff_pre,
                input.level,
                input.layout.inject(),
            )?
        } else {
            shortcut::resolve_trade_shortcut_prevalidated_refs(
                &input.operators,
                table,
                order_eff_pre,
                input.level,
                input.layout.inject(),
            )?
        };
        if let Some(sc) = sc {
            let mechanic = sc.build_mechanic_result(input.level);
            let unit = resolve_unit_output(&ctx, &mechanic, Some(&sc), input.level)?;
            let efficiency = build_efficiency(
                paper_efficiency,
                &unit,
                &mechanic,
                Some(sc.entry.id.clone()),
            )?;
            return Ok(finalize(
                &ctx,
                ctx.final_order_limit,
                mechanic,
                efficiency,
                Some(sc.entry.id),
                unit,
                shift_hours,
            ));
        }
    }

    let mechanic = order_mechanic::resolve_order_mechanic(&ctx, order_eff_pre);
    let unit = resolve_unit_output(&ctx, &mechanic, None, input.level)?;
    let efficiency = build_efficiency(paper_efficiency, &unit, &mechanic, None)?;
    Ok(finalize(
        &ctx,
        ctx.final_order_limit,
        mechanic,
        efficiency,
        None,
        unit,
        shift_hours,
    ))
}
