mod cache;
mod exclusivity;
mod matchers;

use serde::{Deserialize, Serialize};

use crate::efficiency::Efficiency;
use crate::trade::input::TradeOrderKind;
use crate::trade::order_mechanic::{OrderMechanicResult, SpecialOrderKind};

pub use cache::{default_shortcuts_path, load_trade_shortcuts};
pub(crate) use cache::{parse_trade_shortcuts_cache_from_bytes, TradeShortcutCache};

pub(crate) use exclusivity::trade_station_exclusive_violation_refs;
pub use exclusivity::{
    docus_tailor_exclusive_violation, pepe_station_trade_eff_violation, room_has_witch_side_group,
    trade_station_exclusive_violation,
};

pub(crate) use matchers::{
    docus_operator_is_e2_refs, is_blackkey_closure_station_refs, is_docus_syracusa_station_refs,
    is_penguin_exusiai_lemuen_station_refs, is_penguin_texangel_e2_station_refs,
    is_penguin_texlap_e0_station_refs, is_vina_lungmen_station_refs,
    resolve_trade_shortcut_prevalidated_refs, resolve_trade_shortcut_refs,
};
pub use matchers::{
    docus_syracusa_segment_active, is_blackkey_closure_station, is_closure_station,
    is_docus_solo_station, is_docus_syracusa_station, is_penguin_exusiai_lemuen_station,
    is_penguin_texangel_e2_station, is_penguin_texlap_e0_station, is_vina_lungmen_station,
    match_blackkey_closure_shortcut, match_docus_solo_shortcut, match_docus_syracusa_shortcut,
    match_penguin_exusiai_lemuen_shortcut, match_penguin_texangel_e2_shortcut,
    match_penguin_texlap_e0_shortcut, match_vina_lungmen_shortcut, match_witch_group_shortcut,
    resolve_trade_shortcut, DOCUS_MECHANIC_GOLD_PCT,
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ShortcutTailorTier {
    Regular,
    Alpha,
    Beta,
    Docus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShortcutMatchRule {
    pub kind: String,
    #[serde(default)]
    pub station_bonus_efficiency_anchor: Option<Efficiency>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeShortcutEntry {
    pub id: String,
    pub label: String,
    pub mechanic_equivalent_efficiency: Efficiency,
    pub tailor_tier: ShortcutTailorTier,
    #[serde(default)]
    pub r#match: Option<ShortcutMatchRule>,
    /// 公孙工具人表单位贸易产出（L3 产量锚，L2 未展开巫恋核等时使用）。
    #[serde(default)]
    pub unit_trade_anchor: Option<f64>,
    #[serde(default)]
    pub unit_gsl_gold_anchor: Option<f64>,
    #[serde(default)]
    pub unit_output: Option<CommunityUnitOutputRule>,
    /// 社区数值在视觉表或需求文档中的可复核位置。
    #[serde(default)]
    pub unit_output_source: Option<String>,
    /// 区分原始精确单位产出与从取整等效效率反算的派生值。
    #[serde(default)]
    pub unit_output_precision: Option<CommunityValuePrecision>,
}

impl<'de> Deserialize<'de> for TradeShortcutEntry {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = cache::RawTradeShortcutEntry::deserialize(deserializer)?;
        cache::validate_and_convert_trade_shortcut_entry(raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommunityValuePrecision {
    Exact,
    DerivedFromRoundedEquivalent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommunityUnitOutputRule {
    UnitOutputMultiplier { value: f64 },
    EnhancedUnitOutputPerDay { value: f64 },
    EnhancedUnitOutputByLevel { lv1: f64, lv2: f64, lv3: f64 },
}

impl CommunityUnitOutputRule {
    pub fn unit_trade_per_day(&self, level: u8, reference: f64) -> f64 {
        match self {
            Self::UnitOutputMultiplier { value } => reference * value,
            Self::EnhancedUnitOutputPerDay { value } => *value,
            Self::EnhancedUnitOutputByLevel { lv1, lv2, lv3 } => match level {
                1 => *lv1,
                2 => *lv2,
                _ => *lv3,
            },
        }
    }

    pub(super) fn validate(&self, entry_id: &str) -> std::result::Result<(), String> {
        let min_ref = cache::min_trade_unit_reference_per_day();
        match self {
            Self::UnitOutputMultiplier { value } => {
                if !value.is_finite() || *value <= 0.0 {
                    return Err(format!(
                        "{entry_id}: unit_output values must be finite and positive"
                    ));
                }
                cache::validate_multiplier_domain(*value, "unit_output", entry_id)?;
            }
            Self::EnhancedUnitOutputPerDay { value } => {
                if !value.is_finite() || *value <= 0.0 {
                    return Err(format!(
                        "{entry_id}: unit_output values must be finite and positive"
                    ));
                }
                cache::validate_multiplier_domain(*value / min_ref, "unit_output", entry_id)?;
            }
            Self::EnhancedUnitOutputByLevel { lv1, lv2, lv3 } => {
                for value in [*lv1, *lv2, *lv3] {
                    if !value.is_finite() || value <= 0.0 {
                        return Err(format!(
                            "{entry_id}: unit_output values must be finite and positive"
                        ));
                    }
                    cache::validate_multiplier_domain(value / min_ref, "unit_output", entry_id)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct TradeShortcutMatch {
    pub entry: TradeShortcutEntry,
}

impl TradeShortcutMatch {
    pub fn community_unit_trade_per_day(&self, level: u8, reference: f64) -> Option<f64> {
        self.entry
            .unit_output
            .as_ref()
            .map(|rule| rule.unit_trade_per_day(level, reference))
    }

    pub fn unit_output_from_anchor(
        &self,
        baseline_unit_trade: f64,
    ) -> Option<crate::trade::unit_output::TradeUnitOutput> {
        let ut = self.entry.unit_trade_anchor?;
        let ug = self.entry.unit_gsl_gold_anchor.unwrap_or(0.0);
        let unit_gold = ug / crate::trade::unit_output::GSL_GOLD_UNIT_SCALE;
        let mult = if baseline_unit_trade > 0.0 {
            ut / baseline_unit_trade
        } else {
            1.0
        };
        Some(crate::trade::unit_output::TradeUnitOutput {
            unit_trade_per_day: ut,
            unit_gold_per_day: unit_gold,
            gold_consumption_per_day: unit_gold,
            unit_originium_per_day: 0.0,
            multiplier_vs_lv3_regular: mult,
            drone_unit_trade_per_day: ut * crate::trade::unit_output::DRONE_TRADE_FACTOR,
            drone_unit_gold_per_day: unit_gold * crate::trade::unit_output::DRONE_TRADE_FACTOR,
            drone_unit_originium_per_day: 0.0,
        })
    }

    pub fn build_mechanic_result(&self, trade_level: u8) -> OrderMechanicResult {
        let dist = matchers::distribution_for_tier(self.entry.tailor_tier, trade_level);
        let is_closure_shortcut = self
            .entry
            .r#match
            .as_ref()
            .is_some_and(|m| matches!(m.kind.as_str(), "closure" | "blackkey_closure"));
        let (dominant_kind, gold_avg, mpg) = if is_closure_shortcut {
            (SpecialOrderKind::ClosureSpecial, 2.0, 144.0 / 2.0)
        } else {
            let long_avg = matchers::long_invest_bonus_avg(self.entry.tailor_tier, &dist);
            let breach_add = if self.entry.id == "gsl_docus_solo_e0" {
                1
            } else if self.entry.tailor_tier == ShortcutTailorTier::Docus {
                2
            } else {
                0
            };
            let (gold_avg, mpg) = matchers::expected_from_dist(&dist, long_avg, breach_add);
            (SpecialOrderKind::NormalGold, gold_avg, mpg)
        };

        OrderMechanicResult {
            order_kind: TradeOrderKind::Gold,
            dominant_kind,
            gold_distribution: dist,
            originium_distribution: None,
            mechanic_equivalent_efficiency: self.entry.mechanic_equivalent_efficiency,
            gold_per_order_avg: gold_avg,
            originium_per_order_avg: 0.0,
            minutes_per_gold: mpg,
            minutes_per_originium_shard: 0.0,
            shortcut_id: Some(self.entry.id.clone()),
        }
    }
}
