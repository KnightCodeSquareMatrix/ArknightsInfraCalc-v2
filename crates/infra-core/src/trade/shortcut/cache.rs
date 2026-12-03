use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use crate::efficiency::Efficiency;
use crate::error::Result;
use crate::skill_table::data_path;

use super::{
    CommunityUnitOutputRule, CommunityValuePrecision, ShortcutMatchRule, ShortcutTailorTier,
    TradeShortcutEntry,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawTradeShortcutEntry {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub mechanic_equivalent_efficiency: Option<Efficiency>,
    #[serde(default)]
    pub tailor_tier: Option<ShortcutTailorTier>,
    #[serde(default)]
    pub r#match: Option<ShortcutMatchRule>,
    #[serde(default)]
    pub unit_trade_anchor: Option<f64>,
    #[serde(default)]
    pub unit_gsl_gold_anchor: Option<f64>,
    #[serde(default)]
    pub unit_output: Option<CommunityUnitOutputRule>,
    #[serde(default)]
    pub unit_output_source: Option<String>,
    #[serde(default)]
    pub unit_output_precision: Option<CommunityValuePrecision>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTradeShortcutFile {
    pub version: u32,
    pub source: String,
    pub entries: Vec<RawTradeShortcutEntry>,
}

pub fn load_trade_shortcuts(path: &Path) -> Result<Vec<TradeShortcutEntry>> {
    crate::profile::record_shortcut_json_load();
    let raw = std::fs::read_to_string(path)?;
    parse_trade_shortcuts_str(&raw)
}

fn parse_trade_shortcuts_str(raw: &str) -> Result<Vec<TradeShortcutEntry>> {
    let file: RawTradeShortcutFile = serde_json::from_str(raw)?;
    if file.version != 4 {
        return Err(crate::error::Error::msg(format!(
            "unsupported trade_shortcuts version {}, expected 4",
            file.version
        )));
    }
    if file.source.trim().is_empty() {
        return Err(crate::error::Error::msg(
            "trade_shortcuts source must not be empty",
        ));
    }
    validate_and_convert_trade_shortcuts(file.entries).map_err(crate::error::Error::msg)
}

fn entry_requires_community_unit_output(entry: &RawTradeShortcutEntry) -> bool {
    matches!(
        entry.id.as_str(),
        "gsl_witch_long_beta"
            | "gsl_witch_long_alpha"
            | "gsl_witch_long_blank"
            | "gsl_witch_long0_beta"
            | "gsl_witch_long0_alpha"
            | "gsl_witch_long0_blank"
            | "gsl_witch_beta_blank"
            | "gsl_closure_tier90"
            | "gsl_closure_tier80"
            | "gsl_closure_tier60"
            | "gsl_docus_solo"
            | "gsl_docus_solo_e0"
            | "gsl_docus_syracusa"
            | "gsl_blackkey_closure"
    ) || matches!(
        entry.r#match.as_ref().map(|rule| rule.kind.as_str()),
        Some("witch" | "closure" | "blackkey_closure" | "docus" | "docus_syracusa")
    )
}

fn entry_requires_closure_anchor(entry: &RawTradeShortcutEntry) -> bool {
    matches!(
        entry.id.as_str(),
        "gsl_closure_tier90" | "gsl_closure_tier80" | "gsl_closure_tier60"
    ) || entry
        .r#match
        .as_ref()
        .is_some_and(|rule| rule.kind == "closure")
}

fn entry_requires_positive_mechanic_efficiency(id: &str) -> bool {
    matches!(
        id,
        "gsl_witch_long_beta"
            | "gsl_witch_long_alpha"
            | "gsl_witch_long_blank"
            | "gsl_witch_long0_blank"
            | "gsl_closure_tier90"
            | "gsl_closure_tier80"
            | "gsl_closure_tier60"
            | "gsl_docus_syracusa"
            | "gsl_docus_solo"
            | "gsl_docus_solo_e0"
            | "gsl_blackkey_closure"
    )
}

fn expected_fixed_tailor_tier(id: &str) -> Option<ShortcutTailorTier> {
    match id {
        "gsl_witch_long_beta" | "gsl_witch_long0_beta" | "gsl_witch_beta_blank" => {
            Some(ShortcutTailorTier::Beta)
        }
        "gsl_witch_long_alpha" | "gsl_witch_long0_alpha" => Some(ShortcutTailorTier::Alpha),
        "gsl_witch_long_blank"
        | "gsl_witch_long0_blank"
        | "gsl_closure_tier90"
        | "gsl_closure_tier80"
        | "gsl_closure_tier60"
        | "gsl_ling_jie_yaxin"
        | "gsl_blackkey_closure"
        | "gsl_vina_lungmen"
        | "gsl_penguin_texlap_e0"
        | "gsl_penguin_texangel_e2"
        | "gsl_penguin_exusiai_lemuen" => Some(ShortcutTailorTier::Regular),
        "gsl_docus_syracusa" | "gsl_docus_solo" => Some(ShortcutTailorTier::Docus),
        _ => None,
    }
}

fn expected_fixed_match_kind(id: &str) -> Option<Option<&'static str>> {
    match id {
        "gsl_witch_long_beta"
        | "gsl_witch_long_alpha"
        | "gsl_witch_long_blank"
        | "gsl_witch_long0_beta"
        | "gsl_witch_long0_alpha"
        | "gsl_witch_long0_blank"
        | "gsl_witch_beta_blank" => Some(Some("witch")),
        "gsl_closure_tier90" | "gsl_closure_tier80" | "gsl_closure_tier60" => Some(Some("closure")),
        "gsl_docus_syracusa" => Some(Some("docus_syracusa")),
        "gsl_docus_solo" | "gsl_docus_solo_e0" => Some(Some("docus")),
        "gsl_ling_jie_yaxin" => Some(None),
        "gsl_blackkey_closure" => Some(Some("blackkey_closure")),
        "gsl_vina_lungmen" => Some(Some("vina_lungmen")),
        "gsl_penguin_texlap_e0" => Some(Some("penguin_texlap_e0")),
        "gsl_penguin_texangel_e2" => Some(Some("penguin_texangel_e2")),
        "gsl_penguin_exusiai_lemuen" => Some(Some("penguin_exusiai_lemuen")),
        _ => None,
    }
}

fn is_reserved_non_closure_prefix(id: &str) -> bool {
    id.starts_with("gsl_witch_")
        || id.starts_with("gsl_docus_")
        || id.starts_with("gsl_blackkey_")
        || id.starts_with("gsl_vina_")
        || id.starts_with("gsl_penguin_")
        || id == "gsl_ling_jie_yaxin"
}

const REQUIRED_SHORTCUT_IDS: &[&str] = &[
    "gsl_witch_long_beta",
    "gsl_witch_long_alpha",
    "gsl_witch_long_blank",
    "gsl_witch_long0_beta",
    "gsl_witch_long0_alpha",
    "gsl_witch_long0_blank",
    "gsl_witch_beta_blank",
    "gsl_closure_tier90",
    "gsl_closure_tier80",
    "gsl_closure_tier60",
    "gsl_docus_solo",
    "gsl_docus_solo_e0",
    "gsl_docus_syracusa",
    "gsl_blackkey_closure",
    "gsl_vina_lungmen",
    "gsl_penguin_texlap_e0",
    "gsl_penguin_texangel_e2",
    "gsl_penguin_exusiai_lemuen",
];

pub(super) const MAX_ANCHOR_EFFICIENCY_MILLIS: i32 = i32::MAX / 100;

pub(super) fn min_trade_unit_reference_per_day() -> f64 {
    crate::trade::efficiency::GOLD_TRADE_REFERENCE_OUTPUT_PER_DAY
        .min(crate::trade::unit_output::regular_trade_unit_output_per_day(1))
        .min(crate::trade::order_mechanic::baseline_unit_trade_lv3_originium())
}

pub(super) fn validate_multiplier_domain(
    multiplier: f64,
    field: &str,
    entry_id: &str,
) -> std::result::Result<(), String> {
    let eff = Efficiency::try_from_decimal(multiplier).map_err(|_| {
        format!("{entry_id} {field} produces out-of-range efficiency multiplier {multiplier}")
    })?;
    if eff.millis() < 0 || eff.millis() > MAX_ANCHOR_EFFICIENCY_MILLIS {
        return Err(format!(
            "{entry_id} {field} multiplier {multiplier} exceeds representable consumer domain"
        ));
    }
    Ok(())
}

pub(super) fn validate_and_convert_trade_shortcut_entry(
    entry: RawTradeShortcutEntry,
) -> std::result::Result<TradeShortcutEntry, String> {
    if entry.id.trim().is_empty() {
        return Err("trade shortcut id must not be empty".to_string());
    }
    let mechanic_equivalent_efficiency = entry.mechanic_equivalent_efficiency.ok_or_else(|| {
        format!(
            "{} requires explicit mechanic_equivalent_efficiency",
            entry.id
        )
    })?;
    if mechanic_equivalent_efficiency < Efficiency::ZERO {
        return Err(format!(
            "{} has negative mechanic_equivalent_efficiency {}",
            entry.id, mechanic_equivalent_efficiency
        ));
    }
    if entry_requires_positive_mechanic_efficiency(&entry.id)
        && mechanic_equivalent_efficiency <= Efficiency::ZERO
    {
        return Err(format!(
            "{} requires positive mechanic_equivalent_efficiency",
            entry.id
        ));
    }
    let is_witch_entry = entry.id.starts_with("gsl_witch_")
        || entry
            .r#match
            .as_ref()
            .is_some_and(|rule| rule.kind == "witch");
    let tailor_tier = if entry.id == "gsl_docus_solo_e0" {
        match entry.tailor_tier {
            None => ShortcutTailorTier::Regular,
            Some(tier @ (ShortcutTailorTier::Regular | ShortcutTailorTier::Docus)) => tier,
            Some(other) => {
                return Err(format!(
                    "{} has invalid tailor_tier {:?}, expected regular or docus",
                    entry.id, other
                ));
            }
        }
    } else {
        let tier = entry.tailor_tier.ok_or_else(|| {
            if is_witch_entry {
                format!("{} is a witch shortcut and requires tailor_tier", entry.id)
            } else {
                format!("{} requires explicit tailor_tier", entry.id)
            }
        })?;
        if let Some(expected) = expected_fixed_tailor_tier(&entry.id) {
            if tier != expected {
                return Err(format!(
                    "{} requires tailor_tier {:?}, got {:?}",
                    entry.id, expected, tier
                ));
            }
        }
        tier
    };
    let actual_match_kind = entry.r#match.as_ref().map(|rule| rule.kind.as_str());
    if let Some(expected_match_kind) = expected_fixed_match_kind(&entry.id) {
        if actual_match_kind != expected_match_kind {
            return Err(format!(
                "{} requires match.kind {:?}, got {:?}",
                entry.id, expected_match_kind, actual_match_kind
            ));
        }
    }
    if actual_match_kind == Some("closure") && is_reserved_non_closure_prefix(&entry.id) {
        return Err(format!(
            "{} is a fixed non-closure shortcut and cannot use match.kind = \"closure\"",
            entry.id
        ));
    }
    if entry_requires_closure_anchor(&entry) {
        let Some(rule) = &entry.r#match else {
            return Err(format!(
                "{} is a closure shortcut tier and requires match.kind = \"closure\"",
                entry.id
            ));
        };
        if rule.kind != "closure" {
            return Err(format!(
                "{} is a closure shortcut tier but has match.kind {:?}",
                entry.id, rule.kind
            ));
        }
        let Some(anchor) = rule.station_bonus_efficiency_anchor else {
            return Err(format!(
                "{} requires match.station_bonus_efficiency_anchor",
                entry.id
            ));
        };
        if anchor <= Efficiency::ZERO {
            return Err(format!(
                "{} requires positive station_bonus_efficiency_anchor",
                entry.id
            ));
        }
    }
    if entry_requires_community_unit_output(&entry) && entry.unit_output.is_none() {
        return Err(format!(
            "{} changes trade unit output but has no community unit_output",
            entry.id
        ));
    }
    if let Some(rule) = &entry.unit_output {
        rule.validate(&entry.id)?;
        if entry
            .unit_output_source
            .as_deref()
            .is_none_or(|source| source.trim().is_empty())
        {
            return Err(format!("{} has unit_output without source", entry.id));
        }
        if entry.unit_output_precision.is_none() {
            return Err(format!("{} has unit_output without precision", entry.id));
        }
    }
    if let Some(gold_anchor) = entry.unit_gsl_gold_anchor {
        if !gold_anchor.is_finite() || gold_anchor < 0.0 {
            return Err(format!(
                "{} has invalid unit_gsl_gold_anchor {gold_anchor}, expected finite >= 0.0",
                entry.id
            ));
        }
        validate_multiplier_domain(
            gold_anchor / crate::trade::unit_output::GOLD_OUTPUT_REFERENCE_PER_DAY,
            "unit_gsl_gold_anchor",
            &entry.id,
        )?;
    }
    if let Some(trade_anchor) = entry.unit_trade_anchor {
        if !trade_anchor.is_finite() || trade_anchor < 0.0 {
            return Err(format!(
                "{} has invalid unit_trade_anchor {trade_anchor}, expected finite >= 0.0",
                entry.id
            ));
        }
        validate_multiplier_domain(
            trade_anchor / min_trade_unit_reference_per_day(),
            "unit_trade_anchor",
            &entry.id,
        )?;
    }
    Ok(TradeShortcutEntry {
        id: entry.id,
        label: entry.label,
        mechanic_equivalent_efficiency,
        tailor_tier,
        r#match: entry.r#match,
        unit_trade_anchor: entry.unit_trade_anchor,
        unit_gsl_gold_anchor: entry.unit_gsl_gold_anchor,
        unit_output: entry.unit_output,
        unit_output_source: entry.unit_output_source,
        unit_output_precision: entry.unit_output_precision,
    })
}

fn validate_and_convert_trade_shortcuts(
    entries: Vec<RawTradeShortcutEntry>,
) -> std::result::Result<Vec<TradeShortcutEntry>, String> {
    let mut ids = std::collections::HashSet::new();
    let mut closure_anchors: HashMap<i32, String> = HashMap::new();
    let mut has_closure_entry = false;
    let mut validated = Vec::with_capacity(entries.len());
    for raw_entry in entries {
        let converted = validate_and_convert_trade_shortcut_entry(raw_entry)?;
        if !ids.insert(converted.id.clone()) {
            return Err(format!("duplicate trade shortcut id {}", converted.id));
        }
        if let Some(rule) = &converted.r#match {
            if rule.kind == "closure" {
                has_closure_entry = true;
                let anchor = rule.station_bonus_efficiency_anchor.ok_or_else(|| {
                    format!(
                        "{} requires match.station_bonus_efficiency_anchor",
                        converted.id
                    )
                })?;
                if let Some(prev_id) = closure_anchors.insert(anchor.millis(), converted.id.clone())
                {
                    return Err(format!(
                        "duplicate closure station_bonus_efficiency_anchor {} on {} and {}",
                        anchor, prev_id, converted.id
                    ));
                }
            }
        }
        validated.push(converted);
    }
    for required_id in REQUIRED_SHORTCUT_IDS {
        if !ids.contains(*required_id) {
            return Err(format!("missing required trade shortcut id {required_id}"));
        }
    }
    if !has_closure_entry {
        return Err("missing closure entry in trade_shortcuts".to_string());
    }
    Ok(validated)
}

pub fn default_shortcuts_path() -> Result<std::path::PathBuf> {
    data_path("trade_shortcuts.json")
}

#[derive(Clone)]
pub(crate) struct TradeShortcutCache {
    entries: Vec<TradeShortcutEntry>,
    by_id: HashMap<String, usize>,
    closure_indices: Vec<usize>,
}

impl TradeShortcutCache {
    fn build(entries: Vec<TradeShortcutEntry>) -> Self {
        let mut by_id = HashMap::new();
        let mut closure_indices = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            by_id.insert(entry.id.clone(), i);
            if entry.r#match.as_ref().is_some_and(|m| m.kind == "closure")
                && !is_reserved_non_closure_prefix(&entry.id)
            {
                closure_indices.push(i);
            }
        }
        Self {
            entries,
            by_id,
            closure_indices,
        }
    }

    pub(crate) fn get_by_id(&self, id: &str) -> Option<&TradeShortcutEntry> {
        self.by_id.get(id).map(|&i| &self.entries[i])
    }

    pub(super) fn closure_entries(&self) -> impl Iterator<Item = &TradeShortcutEntry> {
        self.closure_indices.iter().map(|&i| &self.entries[i])
    }
}

pub(crate) fn required_community_unit_trade_per_day_by_id(
    id: &str,
    level: u8,
    reference: f64,
) -> Result<f64> {
    let cache = trade_shortcut_cache_result()?;
    let entry = cache
        .get_by_id(id)
        .ok_or_else(|| crate::error::Error::msg(format!("missing trade shortcut {id}")))?;
    entry
        .unit_output
        .as_ref()
        .map(|rule| rule.unit_trade_per_day(level, reference))
        .ok_or_else(|| crate::error::Error::msg(format!("{id} has no community unit_output")))
}

pub(crate) fn parse_trade_shortcuts_cache_from_bytes(bytes: &[u8]) -> Result<TradeShortcutCache> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|err| crate::error::Error::msg(format!("trade_shortcuts utf8: {err}")))?;
    let entries = parse_trade_shortcuts_str(raw)?;
    Ok(TradeShortcutCache::build(entries))
}

#[allow(dead_code)]
pub(crate) fn load_trade_shortcuts_cache() -> Result<TradeShortcutCache> {
    let path = default_shortcuts_path()?;
    let entries = load_trade_shortcuts(&path)?;
    Ok(TradeShortcutCache::build(entries))
}

pub(crate) fn trade_shortcut_cache_result() -> Result<&'static TradeShortcutCache> {
    crate::trade::segment::try_trade_shortcut_cache()
}

pub(crate) fn trade_shortcut_cache_result_for_table(
    table: &crate::skill_table::SkillTable,
) -> Result<&'static TradeShortcutCache> {
    crate::trade::segment::try_trade_shortcut_cache_for_table(table)
}
