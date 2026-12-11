//! 贸易链段（EffSegment）：producer manifest + consumer 组合 → L3 shortcut 锚点。
//!
//! 数据：`data/trade_segments.json`；求解命中见 `match_registered_trade_segment`；
//! meta 落位见 `search/role_pick.rs`。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;
use smallvec::SmallVec;

use crate::error::{Error, Result};
use crate::global_resource::GlobalInjectManifest;
use crate::skill_table::{data_path, SkillTable};
use crate::trade::input::{TradeOperator, TradeOperatorRef};
use crate::trade::shortcut::{
    is_blackkey_closure_station_refs, is_docus_syracusa_station_refs,
    is_penguin_exusiai_lemuen_station_refs, is_penguin_texangel_e2_station_refs,
    is_penguin_texlap_e0_station_refs, is_vina_lungmen_station_refs, TradeShortcutCache,
    TradeShortcutMatch,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TradeSegmentFile {
    #[serde(default)]
    #[allow(dead_code)]
    version: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    source: Option<String>,
    segments: Vec<TradeSegmentDef>,
    roles: Vec<TradeRoleDef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradeSegmentDef {
    pub id: String,
    pub shortcut_id: String,
    #[serde(default)]
    pub priority: i32,
    pub producer: SegmentProducerDef,
    pub consumer: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentProducerDef {
    #[serde(default)]
    pub required_control_buff_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradeRoleDef {
    pub id: String,
    pub pick_steps: Vec<RolePickStep>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolePickStep {
    pub kind: String,
    #[serde(default)]
    pub segment_id: Option<String>,
    #[serde(default)]
    pub shortcut_id: Option<String>,
    #[serde(default)]
    pub hit_filter: Option<String>,
    #[serde(default)]
    pub must_include_name: Option<String>,
    #[serde(default)]
    pub must_include_names: Vec<String>,
    #[serde(default)]
    pub only_if_producer: Option<bool>,
}

#[derive(Clone)]
pub(crate) struct TradeSegmentCache {
    segments: Vec<TradeSegmentDef>,
    priority_order: Vec<usize>,
    by_id: HashMap<String, usize>,
    roles: HashMap<String, TradeRoleDef>,
    required_source_buffs: HashSet<String>,
}

impl TradeSegmentCache {
    fn build(file: TradeSegmentFile) -> Result<Self> {
        let mut by_id = HashMap::new();
        for (i, seg) in file.segments.iter().enumerate() {
            if by_id.insert(seg.id.clone(), i).is_some() {
                return Err(Error::msg(format!(
                    "duplicate trade segment id {:?}",
                    seg.id
                )));
            }
        }
        let mut priority_order: Vec<_> = (0..file.segments.len()).collect();
        // Stable sorting retains file order when priorities tie.
        priority_order.sort_by_key(|&index| std::cmp::Reverse(file.segments[index].priority));
        let mut roles = HashMap::new();
        for role in file.roles {
            if roles.contains_key(&role.id) {
                return Err(Error::msg(format!("duplicate trade role id {:?}", role.id)));
            }
            roles.insert(role.id.clone(), role);
        }
        let required_source_buffs = file
            .segments
            .iter()
            .filter_map(|segment| segment.producer.required_control_buff_id.clone())
            .collect();
        Ok(Self {
            segments: file.segments,
            priority_order,
            by_id,
            roles,
            required_source_buffs,
        })
    }

    pub(crate) fn required_source_buffs(&self) -> &HashSet<String> {
        &self.required_source_buffs
    }

    pub(crate) fn segment(&self, id: &str) -> Option<&TradeSegmentDef> {
        self.by_id.get(id).map(|&i| &self.segments[i])
    }

    pub(crate) fn role(&self, id: &str) -> Option<&TradeRoleDef> {
        self.roles.get(id)
    }

    fn segments_by_priority(&self) -> impl Iterator<Item = &TradeSegmentDef> {
        self.priority_order
            .iter()
            .map(|&index| &self.segments[index])
    }
}

#[derive(Clone)]
pub(crate) struct TradeRegistrySnapshot {
    pub(crate) shortcuts: TradeShortcutCache,
    pub(crate) segments: TradeSegmentCache,
}

static TRADE_REGISTRY_CACHE: OnceLock<TradeRegistrySnapshot> = OnceLock::new();

pub fn load_trade_segments(path: &Path) -> Result<TradeSegmentFile> {
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

pub fn default_segments_path() -> Result<std::path::PathBuf> {
    data_path("trade_segments.json")
}

pub(crate) fn parse_trade_segments_cache_from_bytes(bytes: &[u8]) -> Result<TradeSegmentCache> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|err| Error::msg(format!("trade_segments utf8: {err}")))?;
    let file: TradeSegmentFile = serde_json::from_str(raw)?;
    TradeSegmentCache::build(file)
}

pub(crate) fn validate_trade_segments_against_shortcuts(
    segments: &TradeSegmentCache,
    shortcuts: &TradeShortcutCache,
) -> Result<()> {
    for seg in &segments.segments {
        if SegmentConsumerKind::parse(&seg.consumer).is_none() {
            return Err(Error::msg(format!(
                "trade segment {:?} references unsupported consumer {:?}",
                seg.id, seg.consumer
            )));
        }
        if shortcuts.get_by_id(&seg.shortcut_id).is_none() {
            return Err(Error::msg(format!(
                "trade segment {:?} references missing trade shortcut {:?}",
                seg.id, seg.shortcut_id
            )));
        }
        if seg.shortcut_id == "gsl_docus_syracusa"
            && shortcuts.get_by_id("gsl_docus_solo_e0").is_none()
        {
            return Err(Error::msg(format!(
                "trade segment {:?} requires fallback trade shortcut \"gsl_docus_solo_e0\"",
                seg.id
            )));
        }
    }
    for role in segments.roles.values() {
        for step in &role.pick_steps {
            let _ = crate::search::resolve_role_pick_step(&role.id, step, segments, shortcuts)?;
        }
    }
    Ok(())
}

pub(crate) fn validate_trade_segments_against_table(
    segments: &TradeSegmentCache,
    table: &SkillTable,
) -> Result<()> {
    for seg in &segments.segments {
        if let Some(buff_id) = seg.producer.required_control_buff_id.as_deref() {
            let Some(skill) = table.get(buff_id) else {
                return Err(Error::msg(format!(
                    "trade segment {:?} references unknown required_control_buff_id {:?}",
                    seg.id, buff_id
                )));
            };
            if skill.facility != "control" {
                return Err(Error::msg(format!(
                    "trade segment {:?} required_control_buff_id {:?} belongs to facility {:?}, expected \"control\"",
                    seg.id, buff_id, skill.facility
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_trade_segments_for_table_cached(
    segments: &TradeSegmentCache,
    table: &SkillTable,
) -> Result<()> {
    table
        .default_trade_segment_validation
        .get_or_init(|| {
            validate_trade_segments_against_table(segments, table).map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|msg| Error::msg(msg.clone()))
        .map(|_| ())
}

#[allow(dead_code)]
pub(crate) fn is_trade_registry_initialized() -> bool {
    TRADE_REGISTRY_CACHE.get().is_some()
}

pub(crate) fn get_trade_registry_cache() -> Option<&'static TradeRegistrySnapshot> {
    TRADE_REGISTRY_CACHE.get()
}

pub(crate) fn prepare_default_trade_registries_with_table_locked(
    table: Option<&SkillTable>,
) -> Result<(TradeShortcutCache, TradeSegmentCache, String)> {
    let seg_path = default_segments_path()?;
    let seg_bytes = std::fs::read(&seg_path)?;
    let segments_cache = parse_trade_segments_cache_from_bytes(&seg_bytes)?;
    let shortcut_path = crate::trade::shortcut::default_shortcuts_path()?;
    let shortcut_bytes = std::fs::read(&shortcut_path)?;
    let shortcuts =
        crate::trade::shortcut::parse_trade_shortcuts_cache_from_bytes(&shortcut_bytes)?;
    validate_trade_segments_against_shortcuts(&segments_cache, &shortcuts)?;
    match table {
        Some(t) => validate_trade_segments_against_table(&segments_cache, t)?,
        None => {
            let tmp_table = SkillTable::load(&crate::skill_table::default_skill_table_path()?)?;
            validate_trade_segments_against_table(&segments_cache, &tmp_table)?;
        }
    }
    let fp = crate::runtime::trade_registries_fingerprint(&seg_bytes, &shortcut_bytes);
    Ok((shortcuts, segments_cache, fp))
}

pub(crate) fn publish_trade_registries_locked(
    shortcuts: TradeShortcutCache,
    segments: TradeSegmentCache,
) -> Result<()> {
    TRADE_REGISTRY_CACHE
        .set(TradeRegistrySnapshot {
            shortcuts,
            segments,
        })
        .map_err(|_| Error::msg("trade registry cache already initialized"))
}

pub(crate) fn try_trade_registry_cache_with_table_locked(
    table: Option<&SkillTable>,
) -> Result<&'static TradeRegistrySnapshot> {
    if let Some(snapshot) = TRADE_REGISTRY_CACHE.get() {
        if let Some(t) = table {
            validate_trade_segments_for_table_cached(&snapshot.segments, t)?;
        }
        return Ok(snapshot);
    }
    let (shortcuts, segments_cache, fp) =
        prepare_default_trade_registries_with_table_locked(table)?;
    publish_trade_registries_locked(shortcuts, segments_cache)?;
    crate::runtime::record_published_trade_fingerprint_locked(fp);
    if let Some(t) = table {
        let _ = t.default_trade_segment_validation.set(Ok(()));
    }
    Ok(TRADE_REGISTRY_CACHE
        .get()
        .expect("trade registry cache initialized under registry lock"))
}

pub(crate) fn try_trade_registry_cache() -> Result<&'static TradeRegistrySnapshot> {
    try_trade_registry_cache_with_table(None)
}

pub(crate) fn try_trade_registry_cache_for_table(
    table: &SkillTable,
) -> Result<&'static TradeRegistrySnapshot> {
    try_trade_registry_cache_with_table(Some(table))
}

fn try_trade_registry_cache_with_table(
    table: Option<&SkillTable>,
) -> Result<&'static TradeRegistrySnapshot> {
    if let Some(snapshot) = TRADE_REGISTRY_CACHE.get() {
        if let Some(t) = table {
            validate_trade_segments_for_table_cached(&snapshot.segments, t)?;
        }
        return Ok(snapshot);
    }
    let _guard = crate::runtime::lock_registry_init();
    try_trade_registry_cache_with_table_locked(table)
}

pub(crate) fn try_trade_shortcut_cache() -> Result<&'static TradeShortcutCache> {
    Ok(&try_trade_registry_cache()?.shortcuts)
}

pub(crate) fn try_trade_shortcut_cache_for_table(
    table: &SkillTable,
) -> Result<&'static TradeShortcutCache> {
    Ok(&try_trade_registry_cache_for_table(table)?.shortcuts)
}

pub(crate) fn ensure_trade_segments_loaded_for_table(table: &SkillTable) -> Result<()> {
    try_trade_registry_cache_for_table(table).map(|_| ())
}

pub fn segment_producer_active(
    producer: &SegmentProducerDef,
    inject: &GlobalInjectManifest,
) -> bool {
    producer
        .required_control_buff_id
        .as_deref()
        .is_none_or(|buff_id| inject.has_active_source_buff(buff_id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentConsumerKind {
    DocusSyracusa,
    BlackkeyClosure,
    VinaLungmen,
    PenguinTexlapE0,
    PenguinTexangelE2,
    PenguinExusiaiLemuen,
}

impl SegmentConsumerKind {
    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "docus_syracusa" => Some(Self::DocusSyracusa),
            "blackkey_closure" => Some(Self::BlackkeyClosure),
            "vina_lungmen" => Some(Self::VinaLungmen),
            "penguin_texlap_e0" => Some(Self::PenguinTexlapE0),
            "penguin_texangel_e2" => Some(Self::PenguinTexangelE2),
            "penguin_exusiai_lemuen" => Some(Self::PenguinExusiaiLemuen),
            _ => None,
        }
    }

    fn matches(self, ops: &[TradeOperatorRef<'_>], table: &SkillTable) -> bool {
        match self {
            Self::DocusSyracusa => is_docus_syracusa_station_refs(ops, table),
            Self::BlackkeyClosure => is_blackkey_closure_station_refs(ops, table),
            Self::VinaLungmen => is_vina_lungmen_station_refs(ops, table),
            Self::PenguinTexlapE0 => is_penguin_texlap_e0_station_refs(ops, table),
            Self::PenguinTexangelE2 => is_penguin_texangel_e2_station_refs(ops, table),
            Self::PenguinExusiaiLemuen => is_penguin_exusiai_lemuen_station_refs(ops, table),
        }
    }
}

/// 按 `priority` 命中第一个链段；用于 `resolve_trade_shortcut`。
pub fn match_registered_trade_segment(
    ops: &[TradeOperator],
    table: &SkillTable,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    let ops: SmallVec<[_; 5]> = ops.iter().map(TradeOperator::as_ref).collect();
    match_registered_trade_segment_refs(&ops, table, inject)
}

pub(crate) fn match_registered_trade_segment_refs(
    ops: &[TradeOperatorRef<'_>],
    table: &SkillTable,
    inject: &GlobalInjectManifest,
) -> Result<Option<TradeShortcutMatch>> {
    let registry = try_trade_registry_cache_for_table(table)?;
    for seg in registry.segments.segments_by_priority() {
        let consumer = SegmentConsumerKind::parse(&seg.consumer).ok_or_else(|| {
            Error::msg(format!(
                "trade segment {:?} references unsupported consumer {:?}",
                seg.id, seg.consumer
            ))
        })?;
        if !segment_producer_active(&seg.producer, inject) {
            continue;
        }
        if !consumer.matches(ops, table) {
            continue;
        }
        let shortcut_id = if seg.shortcut_id == "gsl_docus_syracusa"
            && !crate::trade::shortcut::docus_operator_is_e2_refs(ops, table)
        {
            "gsl_docus_solo_e0"
        } else {
            seg.shortcut_id.as_str()
        };
        let entry = registry
            .shortcuts
            .get_by_id(shortcut_id)
            .ok_or_else(|| {
                Error::msg(format!(
                    "trade segment {:?} references missing trade shortcut {:?}",
                    seg.id, shortcut_id
                ))
            })?
            .clone();
        return Ok(Some(TradeShortcutMatch { entry }));
    }
    Ok(None)
}
