use serde::Serialize;

use crate::efficiency::Efficiency;

use super::PolicyEvaluation;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum ScoringPolicyId {
    /// Current central-control fill policy: sort by the raw sum of trade and
    /// manufacture inject percentages.
    ///
    /// This is a local sorting heuristic for central-control candidates, not a
    /// trade/manufacture balance formula.
    #[default]
    ControlInjectRawSumV0,
    /// Dynamic producer prefix policy: compare fully settled trade and
    /// manufacture efficiencies with explicit weights.
    TradeManufactureWeightedEfficiencyV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Default)]
pub struct TradeManuEfficiencyComponents {
    pub trade_eff_pct: f64,
    pub gold_manu_eff_pct: f64,
    pub battle_record_manu_eff_pct: f64,
    pub trade_station_count: u8,
    pub gold_line_count: u8,
    pub battle_record_line_count: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TradeManufactureEfficiencyWeights {
    pub trade: u16,
    pub manufacture: u16,
}

impl Default for TradeManufactureEfficiencyWeights {
    fn default() -> Self {
        Self {
            trade: 1,
            manufacture: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TradeManufactureWeightedEfficiencyEvaluation {
    pub policy: ScoringPolicyId,
    pub trade_total: Efficiency,
    pub manufacture_total: Efficiency,
    pub weights: TradeManufactureEfficiencyWeights,
    /// Weighted direct-efficiency key in thousandths.
    pub sort_key_millis: i64,
}

pub(crate) fn evaluate_trade_manufacture_weighted_efficiency_millis(
    trade_millis: i128,
    manufacture_millis: i128,
    weights: TradeManufactureEfficiencyWeights,
) -> crate::error::Result<i128> {
    let trade_term = trade_millis
        .checked_mul(i128::from(weights.trade))
        .ok_or_else(|| crate::error::Error::msg("weighted trade efficiency millis overflow"))?;
    let manu_term = manufacture_millis
        .checked_mul(i128::from(weights.manufacture))
        .ok_or_else(|| {
            crate::error::Error::msg("weighted manufacture efficiency millis overflow")
        })?;
    trade_term
        .checked_add(manu_term)
        .ok_or_else(|| crate::error::Error::msg("weighted efficiency millis total overflow"))
}

pub fn evaluate_trade_manufacture_weighted_efficiency(
    trade_total: Efficiency,
    manufacture_total: Efficiency,
    weights: TradeManufactureEfficiencyWeights,
) -> TradeManufactureWeightedEfficiencyEvaluation {
    let sort_key_millis = i64::from(trade_total.millis()) * i64::from(weights.trade)
        + i64::from(manufacture_total.millis()) * i64::from(weights.manufacture);
    TradeManufactureWeightedEfficiencyEvaluation {
        policy: ScoringPolicyId::TradeManufactureWeightedEfficiencyV1,
        trade_total,
        manufacture_total,
        weights,
        sort_key_millis,
    }
}

/// Current central-control inject sorting policy.
///
/// The three efficiency components remain separately meaningful. The returned
/// sort key preserves historical behavior only for ranking control-room fill
/// candidates.
pub fn evaluate_control_inject_policy(input: TradeManuEfficiencyComponents) -> PolicyEvaluation {
    PolicyEvaluation::new(
        ScoringPolicyId::ControlInjectRawSumV0,
        input.trade_eff_pct + input.gold_manu_eff_pct + input.battle_record_manu_eff_pct,
    )
}
