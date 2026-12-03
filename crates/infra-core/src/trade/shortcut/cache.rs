use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::skill_table::data_path;

use super::TradeShortcutEntry;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TradeShortcutFile {
    pub version: u32,
    pub source: String,
    pub entries: Vec<TradeShortcutEntry>,
}

pub fn load_trade_shortcuts(path: &Path) -> Result<Vec<TradeShortcutEntry>> {
    crate::profile::record_shortcut_json_load();
    let raw = std::fs::read_to_string(path)?;
    parse_trade_shortcuts_str(&raw)
}

fn parse_trade_shortcuts_str(raw: &str) -> Result<Vec<TradeShortcutEntry>> {
    let file: TradeShortcutFile = serde_json::from_str(raw)?;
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
    validate_trade_shortcuts(&file.entries).map_err(crate::error::Error::msg)?;
    Ok(file.entries)
}

fn entry_requires_community_unit_output(entry: &TradeShortcutEntry) -> bool {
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

fn entry_requires_closure_anchor(entry: &TradeShortcutEntry) -> bool {
    matches!(
        entry.id.as_str(),
        "gsl_closure_tier90" | "gsl_closure_tier80" | "gsl_closure_tier60"
    ) || entry
        .r#match
        .as_ref()
        .is_some_and(|rule| rule.kind == "closure")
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

fn validate_trade_shortcuts(entries: &[TradeShortcutEntry]) -> std::result::Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    let mut has_closure_entry = false;
    for entry in entries {
        if entry.id.trim().is_empty() {
            return Err("trade shortcut id must not be empty".to_string());
        }
        if !ids.insert(entry.id.as_str()) {
            return Err(format!("duplicate trade shortcut id {}", entry.id));
        }
        if entry
            .r#match
            .as_ref()
            .is_some_and(|rule| rule.kind == "closure")
        {
            has_closure_entry = true;
        }
        if entry_requires_closure_anchor(entry) {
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
            if anchor <= crate::efficiency::Efficiency::ZERO {
                return Err(format!(
                    "{} requires positive station_bonus_efficiency_anchor",
                    entry.id
                ));
            }
        }
        if entry_requires_community_unit_output(entry) && entry.unit_output.is_none() {
            return Err(format!(
                "{} changes trade unit output but has no community unit_output",
                entry.id
            ));
        }
        if let Some(rule) = &entry.unit_output {
            rule.validate()
                .map_err(|reason| format!("{}: {reason}", entry.id))?;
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
    }
    for required_id in REQUIRED_SHORTCUT_IDS {
        if !ids.contains(required_id) {
            return Err(format!("missing required trade shortcut id {required_id}"));
        }
    }
    if !has_closure_entry {
        return Err("missing closure entry in trade_shortcuts".to_string());
    }
    Ok(())
}

pub fn default_shortcuts_path() -> Result<std::path::PathBuf> {
    data_path("trade_shortcuts.json")
}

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
            if entry.r#match.as_ref().is_some_and(|m| m.kind == "closure") {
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

static TRADE_SHORTCUT_CACHE: OnceLock<TradeShortcutCache> = OnceLock::new();

pub(crate) fn parse_trade_shortcuts_cache_from_bytes(bytes: &[u8]) -> Result<TradeShortcutCache> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|err| crate::error::Error::msg(format!("trade_shortcuts utf8: {err}")))?;
    let entries = parse_trade_shortcuts_str(raw)?;
    Ok(TradeShortcutCache::build(entries))
}

pub(crate) fn existing_trade_shortcut_cache() -> Option<&'static TradeShortcutCache> {
    TRADE_SHORTCUT_CACHE.get()
}

pub(crate) fn load_trade_shortcuts_cache() -> Result<TradeShortcutCache> {
    let path = default_shortcuts_path()?;
    let entries = load_trade_shortcuts(&path)?;
    Ok(TradeShortcutCache::build(entries))
}

pub(crate) fn is_trade_shortcut_cache_initialized() -> bool {
    TRADE_SHORTCUT_CACHE.get().is_some()
}

pub(crate) fn publish_trade_shortcuts_cache_locked(cache: TradeShortcutCache) -> Result<()> {
    TRADE_SHORTCUT_CACHE
        .set(cache)
        .map_err(|_| crate::error::Error::msg("trade shortcut cache already initialized"))
}

pub(crate) fn trade_shortcut_cache_result() -> Result<&'static TradeShortcutCache> {
    if let Some(cache) = TRADE_SHORTCUT_CACHE.get() {
        return Ok(cache);
    }
    crate::trade::segment::ensure_trade_segments_loaded()?;
    TRADE_SHORTCUT_CACHE
        .get()
        .ok_or_else(|| crate::error::Error::msg("trade shortcut cache was not published"))
}

pub(crate) fn ensure_trade_shortcuts_loaded() -> Result<()> {
    trade_shortcut_cache_result().map(|_| ())
}
