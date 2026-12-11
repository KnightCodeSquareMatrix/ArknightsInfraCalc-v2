use serde::Serialize;

use crate::efficiency::Efficiency;

/// 三级普通赤金贸易站在 100% 效率、24h 下的社区基准龙门币产出。
pub const GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY: f64 = 10_265.0;
/// 知识库 `0.5 : 0.8 : 1` 口径下的贸易龙门币权重。
pub const RIIC_TRADE_LMD_WEIGHT: f64 = 0.5;
/// 知识库 `0.5 : 0.8 : 1` 口径下的赤金权重。
pub const RIIC_GOLD_VALUE_WEIGHT: f64 = 0.8;
/// 单位等效赤金产出折算为贸易龙门币产出的倍率（`0.8 / 0.5 = 1.6`）。
pub const RIIC_GOLD_TO_TRADE_LMD_RATIO: f64 = RIIC_GOLD_VALUE_WEIGHT / RIIC_TRADE_LMD_WEIGHT;

/// 由 `final_efficiency` 与 `gold_equivalent_efficiency` 按 `0.5 : 0.8` 口径推导搜索竞争分。
pub fn ranking_efficiency_from_parts(
    final_efficiency: Efficiency,
    gold_equivalent_efficiency: Efficiency,
) -> crate::error::Result<Efficiency> {
    if gold_equivalent_efficiency == Efficiency::ZERO {
        return Ok(final_efficiency);
    }
    let gold_bonus = Efficiency::try_from_decimal(
        gold_equivalent_efficiency.as_f64()
            * ((RIIC_GOLD_TO_TRADE_LMD_RATIO * 10_000.0) / GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY),
    )?;
    final_efficiency.try_add(gold_bonus)
}

/// 感知链中`黑键 E2`「乐感」在制造站`迷迭香 E2`上带来的纯金制造效率增益，
/// 按 RIIC-knowledge `0.5 : 0.8 : 1` 权重折算为贸易站内部排序竞争分增量。
pub(crate) fn perception_rosemary_trade_ranking_bonus(
    dorm_occupant_count: u8,
    reference_unit_output_per_day: f64,
) -> f64 {
    if dorm_occupant_count == 0
        || !reference_unit_output_per_day.is_finite()
        || reference_unit_output_per_day <= 0.0
    {
        return 0.0;
    }
    let delta_factory_eff = f64::from(dorm_occupant_count) / 100.0;
    delta_factory_eff * (RIIC_GOLD_VALUE_WEIGHT * 10_000.0)
        / (RIIC_TRADE_LMD_WEIGHT * reference_unit_output_per_day)
}

/// 纸面效率。内部统一使用无量纲小数，`1.0` 表示基础 100%。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PaperTradeEfficiency {
    /// 基础效率：100% + 非 0 心情入驻人数 × 1%。
    pub base_efficiency: Efficiency,
    pub control_efficiency: Efficiency,
    pub occupancy_efficiency: Efficiency,
    pub skill_efficiency: Efficiency,
    pub paper_efficiency: Efficiency,
}

impl PaperTradeEfficiency {
    pub(crate) fn try_from_percent_points(
        occupancy_bonus_pct: f64,
        operator_skill_bonus_pct: f64,
        control_bonus_pct: f64,
    ) -> crate::error::Result<Self> {
        let occupancy_efficiency = Efficiency::try_from_percent_points(occupancy_bonus_pct)?;
        let base_efficiency = Efficiency::ONE.try_add(occupancy_efficiency)?;
        let skill_efficiency = Efficiency::try_from_percent_points(operator_skill_bonus_pct)?;
        let control_efficiency = Efficiency::try_from_percent_points(control_bonus_pct)?;
        let paper_efficiency = base_efficiency
            .try_add(control_efficiency)?
            .try_add(skill_efficiency)?;
        Ok(Self {
            base_efficiency,
            control_efficiency,
            occupancy_efficiency,
            skill_efficiency,
            paper_efficiency,
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TradeProductionBasis {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub reference_unit_output_per_day: f64,
    pub enhanced_unit_output_per_day: f64,
    pub unit_output_multiplier: Efficiency,
    /// 贸易产出相对对应普通贸易日产出的倍率。
    pub trade_output_multiplier: Efficiency,
    /// 赤金产出相对 10000/天基础赤金产出的倍率。
    pub gold_output_multiplier: Efficiency,
    pub trade_unit_output_per_day: f64,
    pub gold_unit_output_per_day: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TradeEfficiency {
    pub paper: PaperTradeEfficiency,
    pub production_basis: TradeProductionBasis,
    /// 可直接用于产出预估的最终效率。
    #[serde(skip_serializing)]
    pub final_efficiency: Efficiency,
    /// 仅用于内部搜索排序、剪枝与多房选组的竞争分（按 `0.5 : 0.8` 折算省赤金收益）。
    #[serde(skip_serializing)]
    pub ranking_efficiency: Efficiency,
    /// 新统一口径的总效率；不包含特殊组合的单位产出倍率。
    pub total_efficiency: Efficiency,
    /// 报表展示用：扣除基础、中枢与人头后的等效技能加成（无量纲）。
    pub equivalent_skill_efficiency: Efficiency,
    pub trade_equivalent_efficiency: Efficiency,
    pub gold_equivalent_efficiency: Efficiency,
    /// 1:1 policy diagnostic: normalized trade output plus normalized gold output.
    pub combined_output_value: Efficiency,
    pub applies_paper_efficiency: bool,
}

impl TradeEfficiency {
    pub fn new(
        paper: PaperTradeEfficiency,
        reference_unit_output_per_day: f64,
        enhanced_unit_output_per_day: f64,
        gold_unit_output_per_day: f64,
        rule_id: Option<String>,
        apply_paper_efficiency: bool,
    ) -> Self {
        Self::try_new(
            paper,
            reference_unit_output_per_day,
            enhanced_unit_output_per_day,
            gold_unit_output_per_day,
            rule_id,
            apply_paper_efficiency,
        )
        .expect("trade efficiency overflow")
    }

    pub(crate) fn try_new(
        paper: PaperTradeEfficiency,
        reference_unit_output_per_day: f64,
        enhanced_unit_output_per_day: f64,
        gold_unit_output_per_day: f64,
        rule_id: Option<String>,
        apply_paper_efficiency: bool,
    ) -> crate::error::Result<Self> {
        let unit_output_multiplier = if reference_unit_output_per_day > 0.0 {
            Efficiency::try_from_decimal(
                enhanced_unit_output_per_day / reference_unit_output_per_day,
            )?
        } else {
            Efficiency::ONE
        };
        let gold_output_multiplier =
            Efficiency::try_from_decimal(gold_unit_output_per_day / 10_000.0)?;
        let paper_factor = if apply_paper_efficiency {
            paper.paper_efficiency
        } else {
            Efficiency::ONE
        };
        let total_efficiency = paper_factor;
        let final_efficiency = total_efficiency.try_multiply(unit_output_multiplier)?;
        let ranking_efficiency =
            if reference_unit_output_per_day > 0.0 && gold_unit_output_per_day > 0.0 {
                let ranking_unit_output_per_day = enhanced_unit_output_per_day
                    + RIIC_GOLD_TO_TRADE_LMD_RATIO * gold_unit_output_per_day;
                let ranking_output_multiplier = Efficiency::try_from_decimal(
                    ranking_unit_output_per_day / reference_unit_output_per_day,
                )?;
                total_efficiency.try_multiply(ranking_output_multiplier)?
            } else {
                final_efficiency
            };
        let non_skill_efficiency = paper.base_efficiency.try_add(paper.control_efficiency)?;
        let equivalent_skill_efficiency = final_efficiency.try_sub(non_skill_efficiency)?;
        let gold_term = total_efficiency.try_multiply(gold_output_multiplier)?;
        let gold_equivalent_efficiency = if gold_unit_output_per_day > 0.0 {
            gold_term
        } else {
            Efficiency::ZERO
        };
        let combined_output_value = final_efficiency.try_add(gold_term)?;
        Ok(Self {
            paper,
            production_basis: TradeProductionBasis {
                rule_id,
                reference_unit_output_per_day,
                enhanced_unit_output_per_day,
                unit_output_multiplier,
                trade_output_multiplier: unit_output_multiplier,
                gold_output_multiplier,
                trade_unit_output_per_day: enhanced_unit_output_per_day,
                gold_unit_output_per_day,
            },
            final_efficiency,
            ranking_efficiency,
            total_efficiency,
            equivalent_skill_efficiency,
            trade_equivalent_efficiency: equivalent_skill_efficiency,
            gold_equivalent_efficiency,
            combined_output_value,
            applies_paper_efficiency: apply_paper_efficiency,
        })
    }
}
