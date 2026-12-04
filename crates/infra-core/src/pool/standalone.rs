//! 工具人表（散件干员速查）：Phase 3 白名单过滤，缩小 C(n,k) 搜索空间。
//!
//! # 数据来源
//!
//! `data/standalone_roster.json`（维护者 @knightcode，源文档 `散件干员速查.md`）。
//!
//! # 过滤策略
//!
//! - 优先使用白名单内干员搜索
//! - 过滤后可用条目不足 `min_entries`（贸易/制造 = 3，发电/中枢 = 1）时回退全池
//! - `OnceLock` 惰性缓存，首次调用后常驻

use std::collections::BTreeSet;
use std::sync::OnceLock;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::skill_table::data_path;
use crate::tier::PromotionTier;
use crate::trade::input::TradeOrderKind;
use crate::types::RecipeKind;
use crate::FacilityKind;

use super::base::{HasName, HasProgress, PoolCore};

/// JSON 文件顶层结构。
#[derive(Debug, Clone, Deserialize)]
struct StandaloneRosterFile {
    #[serde(default)]
    #[allow(dead_code)]
    version: u32,
    #[serde(default)]
    #[allow(dead_code)]
    tier: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    source: String,
    operators: StandaloneOperatorsFile,
}

#[derive(Debug, Clone, Deserialize)]
struct StandaloneOperatorsFile {
    #[serde(default)]
    trade_post: Vec<StandaloneEntryFile>,
    #[serde(default)]
    factory: Vec<StandaloneEntryFile>,
    #[serde(default)]
    power_plant: Vec<StandaloneEntryFile>,
    #[serde(default)]
    control_center: Vec<StandaloneEntryFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum StandaloneEntryFile {
    Name(String),
    Spec(StandaloneEntrySpec),
}

#[derive(Debug, Clone, Deserialize)]
struct StandaloneEntrySpec {
    name: String,
    #[serde(default)]
    min_tier: Option<PromotionTier>,
    #[serde(default)]
    max_tier: Option<PromotionTier>,
    #[serde(default)]
    recipes: Vec<RecipeKind>,
    #[serde(default)]
    order_types: Vec<TradeOrderKind>,
}

#[derive(Debug, Clone)]
struct StandaloneEntry {
    min_tier: PromotionTier,
    max_tier: PromotionTier,
    recipes: Vec<RecipeKind>,
    order_types: Vec<TradeOrderKind>,
}

/// 工具人表运行时缓存：按设施类型索引的干员名集合。
#[derive(Debug, Clone)]
pub(crate) struct StandaloneRoster {
    version: u32,
    trade_post: std::collections::HashMap<String, StandaloneEntry>,
    factory: std::collections::HashMap<String, StandaloneEntry>,
    power_plant: std::collections::HashMap<String, StandaloneEntry>,
    control_center: std::collections::HashMap<String, StandaloneEntry>,
}

impl StandaloneRoster {
    fn get(
        &self,
        facility: FacilityKind,
    ) -> Option<&std::collections::HashMap<String, StandaloneEntry>> {
        match facility {
            FacilityKind::TradePost => Some(&self.trade_post),
            FacilityKind::Factory => Some(&self.factory),
            FacilityKind::PowerPlant => Some(&self.power_plant),
            FacilityKind::ControlCenter => Some(&self.control_center),
            _ => None,
        }
    }
}

impl From<StandaloneEntryFile> for StandaloneEntrySpec {
    fn from(value: StandaloneEntryFile) -> Self {
        match value {
            StandaloneEntryFile::Name(name) => Self {
                name,
                min_tier: None,
                max_tier: None,
                recipes: Vec::new(),
                order_types: Vec::new(),
            },
            StandaloneEntryFile::Spec(spec) => spec,
        }
    }
}

impl From<StandaloneEntrySpec> for (String, StandaloneEntry) {
    fn from(value: StandaloneEntrySpec) -> Self {
        (
            value.name,
            StandaloneEntry {
                min_tier: value.min_tier.unwrap_or(PromotionTier::Tier0),
                max_tier: value.max_tier.unwrap_or(PromotionTier::TierUp),
                recipes: value.recipes,
                order_types: value.order_types,
            },
        )
    }
}

fn entry_map(
    entries: Vec<StandaloneEntryFile>,
) -> std::collections::HashMap<String, StandaloneEntry> {
    entries
        .into_iter()
        .map(StandaloneEntrySpec::from)
        .map(<(String, StandaloneEntry)>::from)
        .collect()
}

fn facility_label(facility: FacilityKind) -> &'static str {
    match facility {
        FacilityKind::TradePost => "贸易站",
        FacilityKind::Factory => "制造站",
        FacilityKind::PowerPlant => "发电站",
        FacilityKind::ControlCenter => "中枢",
        FacilityKind::Dormitory => "宿舍",
        FacilityKind::Office => "办公室",
        _ => "其他",
    }
}

static ROSTER_CACHE: OnceLock<StandaloneRoster> = OnceLock::new();

pub(crate) fn parse_standalone_roster_from_bytes(
    bytes: &[u8],
    label: &str,
) -> Result<StandaloneRoster> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|err| Error::msg(format!("standalone_roster utf8 {label}: {err}")))?;
    let file: StandaloneRosterFile = serde_json::from_str(raw)
        .map_err(|err| Error::msg(format!("standalone_roster parse {label}: {err}")))?;
    let ops = file.operators;
    let roster = StandaloneRoster {
        version: file.version,
        trade_post: entry_map(ops.trade_post),
        factory: entry_map(ops.factory),
        power_plant: entry_map(ops.power_plant),
        control_center: entry_map(ops.control_center),
    };
    let total = roster.trade_post.len()
        + roster.factory.len()
        + roster.power_plant.len()
        + roster.control_center.len();
    if total == 0 {
        return Err(Error::msg(format!(
            "[工具人表] 已加载 {label} 但所有设施列表为空"
        )));
    }
    Ok(roster)
}

fn log_roster_loaded(roster: &StandaloneRoster, label: &str) {
    use std::io::Write as _;
    let _ = writeln!(
        std::io::stderr(),
        "[工具人表] 已加载 (v{}) {}: 贸易{}人, 制造{}人, 发电{}人, 中枢{}人",
        roster.version,
        label,
        roster.trade_post.len(),
        roster.factory.len(),
        roster.power_plant.len(),
        roster.control_center.len(),
    );
}

pub(crate) fn is_standalone_roster_initialized() -> bool {
    ROSTER_CACHE.get().is_some()
}

#[allow(dead_code)]
pub(crate) fn load_default_standalone_roster() -> Result<(StandaloneRoster, String)> {
    let path = data_path("standalone_roster.json")?;
    let label = path.display().to_string();
    let bytes = std::fs::read(&path)?;
    let roster = parse_standalone_roster_from_bytes(&bytes, &label)?;
    Ok((roster, label))
}

pub(crate) fn publish_standalone_roster_locked(roster: StandaloneRoster) -> Result<()> {
    if ROSTER_CACHE.get().is_some() {
        return Err(Error::msg("standalone roster already initialized"));
    }
    ROSTER_CACHE
        .set(roster)
        .map_err(|_| Error::msg("standalone roster already initialized"))
}

pub(crate) fn log_standalone_roster_loaded(label: &str) {
    if let Some(roster) = ROSTER_CACHE.get() {
        log_roster_loaded(roster, label);
    }
}

fn try_load_standalone_roster() -> Result<&'static StandaloneRoster> {
    if let Some(roster) = ROSTER_CACHE.get() {
        return Ok(roster);
    }
    let (roster_ref, newly_set, label) = {
        let _guard = crate::runtime::lock_registry_init();
        if let Some(roster) = ROSTER_CACHE.get() {
            return Ok(roster);
        }
        let path = data_path("standalone_roster.json")?;
        let label = path.display().to_string();
        let bytes = std::fs::read(&path)?;
        let roster = parse_standalone_roster_from_bytes(&bytes, &label)?;
        let fp = crate::runtime::sha256_bytes_hex(&bytes);
        let newly_set = ROSTER_CACHE.set(roster).is_ok();
        if newly_set {
            crate::runtime::record_published_roster_fingerprint_locked(fp);
        }
        let roster_ref = ROSTER_CACHE
            .get()
            .expect("standalone roster initialized under registry lock");
        (roster_ref, newly_set, label)
    };
    if newly_set {
        log_roster_loaded(roster_ref, &label);
    }
    Ok(roster_ref)
}

/// 加载并缓存工具人表（惰性，首次调用后常驻）。
fn load_standalone_roster() -> Option<&'static StandaloneRoster> {
    try_load_standalone_roster().ok()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StandaloneFilter {
    pub recipe: Option<RecipeKind>,
    pub order_type: Option<TradeOrderKind>,
}

impl StandaloneFilter {
    pub fn for_recipe(recipe: RecipeKind) -> Self {
        Self {
            recipe: Some(recipe),
            order_type: None,
        }
    }

    pub fn for_order(order_type: TradeOrderKind) -> Self {
        Self {
            recipe: None,
            order_type: Some(order_type),
        }
    }
}

fn standalone_entry_matches<T: HasName + HasProgress>(
    e: &T,
    spec: &StandaloneEntry,
    filter: StandaloneFilter,
) -> bool {
    let tier = PromotionTier::from_progress(e.progress());
    if tier_rank(tier) < tier_rank(spec.min_tier) || tier_rank(tier) > tier_rank(spec.max_tier) {
        return false;
    }
    if let Some(recipe) = filter.recipe {
        if !spec.recipes.is_empty()
            && !spec.recipes.contains(&RecipeKind::All)
            && !spec.recipes.contains(&recipe)
        {
            return false;
        }
    }
    if let Some(order_type) = filter.order_type {
        if !spec.order_types.is_empty() && !spec.order_types.contains(&order_type) {
            return false;
        }
    }
    true
}

fn tier_rank(tier: PromotionTier) -> u8 {
    match tier {
        PromotionTier::Tier0 => 0,
        PromotionTier::TierUp => 1,
    }
}

/// 尝试用工具人表白名单过滤池。
///
/// 返回过滤后的池。如果工具人表未加载、该设施无白名单、或过滤后可用条目
/// 不足 `min_entries`，则返回原池（兜底回退）。
///
/// `min_entries`：贸易/制造 = 3（三人组最低要求），发电 = 1，中枢 = 1。
pub fn try_filter_standalone<T: HasName + HasProgress + Clone>(
    pool: &PoolCore<T>,
    facility: FacilityKind,
    min_entries: usize,
) -> PoolCore<T> {
    try_filter_standalone_with(pool, facility, min_entries, StandaloneFilter::default())
}

pub fn try_filter_standalone_with<T: HasName + HasProgress + Clone>(
    pool: &PoolCore<T>,
    facility: FacilityKind,
    min_entries: usize,
    filter: StandaloneFilter,
) -> PoolCore<T> {
    let Some(roster) = load_standalone_roster() else {
        eprintln!(
            "[工具人表] {}: 未加载，使用全池 (n={})",
            facility_label(facility),
            pool.entries.len(),
        );
        return pool.clone();
    };
    let Some(entries) = roster.get(facility) else {
        eprintln!(
            "[工具人表] {}: 无此设施白名单，使用全池 (n={})",
            facility_label(facility),
            pool.entries.len(),
        );
        return pool.clone();
    };
    let before = pool.entries.len();
    let filtered: Vec<T> = pool
        .entries
        .iter()
        .filter(|e| {
            entries
                .get(e.pool_name())
                .is_some_and(|spec| standalone_entry_matches(*e, spec, filter))
        })
        .cloned()
        .collect();
    let after = filtered.len();
    if after < min_entries {
        let fallback_entries: Vec<T> = pool
            .entries
            .iter()
            .filter(|entry| {
                entries.get(entry.pool_name()).is_none_or(|spec| {
                    tier_rank(PromotionTier::from_progress(entry.progress()))
                        <= tier_rank(spec.max_tier)
                })
            })
            .cloned()
            .collect();
        eprintln!(
            "[工具人表] {}: 过滤后仅 {}/{} 人 (最低需要{}人)，回退兼容全池 (n={})",
            facility_label(facility),
            after,
            before,
            min_entries,
            fallback_entries.len(),
        );
        return PoolCore {
            entries: fallback_entries,
            skipped: pool.skipped.clone(),
        };
    }
    eprintln!(
        "[工具人表] {}: 过滤 {before}→{after} 人 (最低需要{min_entries}人)",
        facility_label(facility),
    );
    PoolCore {
        entries: filtered,
        skipped: pool.skipped.clone(),
    }
}

/// Return exactly the standalone whitelist subset for a facility.
///
/// Unlike [`try_filter_standalone`], this does not fall back to the full pool
/// when the whitelist is too small. It is used by multi-level candidate policies
/// that decide their own fallback/expansion after seeing the remaining demand.
pub fn filter_standalone_exact<T: HasName + HasProgress + Clone>(
    pool: &PoolCore<T>,
    facility: FacilityKind,
) -> Option<PoolCore<T>> {
    filter_standalone_exact_with(pool, facility, StandaloneFilter::default())
}

pub fn filter_standalone_exact_with<T: HasName + HasProgress + Clone>(
    pool: &PoolCore<T>,
    facility: FacilityKind,
    filter: StandaloneFilter,
) -> Option<PoolCore<T>> {
    let roster = load_standalone_roster()?;
    let entries = roster.get(facility)?;
    let filtered: Vec<T> = pool
        .entries
        .iter()
        .filter(|e| {
            entries
                .get(e.pool_name())
                .is_some_and(|spec| standalone_entry_matches(*e, spec, filter))
        })
        .cloned()
        .collect();
    Some(PoolCore {
        entries: filtered,
        skipped: pool.skipped.clone(),
    })
}

/// Return standalone whitelist names for a facility/signature filter.
///
/// Single-room search and runtime greedy fill share this source to avoid
/// accidentally treating meta/system operators as standalone tools.
pub fn standalone_names_for(
    facility: FacilityKind,
    filter: StandaloneFilter,
) -> Option<BTreeSet<String>> {
    let roster = load_standalone_roster()?;
    let entries = roster.get(facility)?;
    Some(
        entries
            .iter()
            .filter(|(_, spec)| standalone_spec_matches_filter(spec, filter))
            .map(|(name, _)| name.clone())
            .collect(),
    )
}

fn standalone_spec_matches_filter(spec: &StandaloneEntry, filter: StandaloneFilter) -> bool {
    if let Some(recipe) = filter.recipe {
        if !spec.recipes.is_empty()
            && !spec.recipes.contains(&RecipeKind::All)
            && !spec.recipes.contains(&recipe)
        {
            return false;
        }
    }
    if let Some(order_type) = filter.order_type {
        if !spec.order_types.is_empty() && !spec.order_types.contains(&order_type) {
            return false;
        }
    }
    true
}
