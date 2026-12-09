use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::skill_table::SkillTable;
use crate::trade::segment::TradeSegmentCache;

use super::schema::{GateSpec, RuleCatalog};

fn parse_rule_catalog_str(raw: &str, label: &str) -> Result<RuleCatalog> {
    let catalog: RuleCatalog = serde_json::from_str(raw)
        .map_err(|error| Error::msg(format!("orchestration rules parse {label}: {error}")))?;
    if catalog.version != 1 {
        return Err(Error::msg(format!(
            "unsupported orchestration rules version {} in {label}",
            catalog.version
        )));
    }
    Ok(catalog)
}

fn default_rule_catalog_path() -> Result<std::path::PathBuf> {
    crate::skill_table::data_path("orchestration_rules.json")
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedRuleCatalogs {
    default_catalog: RuleCatalog,
    auto_catalog: RuleCatalog,
}

static DEFAULT_RULE_CATALOG: OnceLock<RuleCatalog> = OnceLock::new();
static AUTO_ROTATION_RULE_CATALOG: OnceLock<RuleCatalog> = OnceLock::new();

pub(super) fn parse_rule_catalogs_from_bytes(
    bytes: &[u8],
    label: &str,
) -> Result<PreparedRuleCatalogs> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|error| Error::msg(format!("orchestration rules utf8 {label}: {error}")))?;
    let default_catalog = parse_rule_catalog_str(raw, label)?;
    let mut auto_catalog = default_catalog.clone();
    restrict_auto_rotation_catalog(&mut auto_catalog);
    Ok(PreparedRuleCatalogs {
        default_catalog,
        auto_catalog,
    })
}

fn validate_gates_refs(
    rule_id: &str,
    scope_id: &str,
    gates: &[GateSpec],
    trade_segments: &TradeSegmentCache,
) -> Result<()> {
    for gate in gates {
        match gate {
            GateSpec::ResourceAtLeast { resource, value } => {
                if GlobalResourceKey::parse(resource).is_none() {
                    return Err(Error::msg(format!(
                        "orchestration rule {rule_id:?} ({scope_id}) references unknown global resource {resource:?}"
                    )));
                }
                if !value.is_finite() {
                    return Err(Error::msg(format!(
                        "orchestration rule {rule_id:?} ({scope_id}) has non-finite threshold for resource {resource:?}"
                    )));
                }
            }
            GateSpec::TradeRoleFeasible { role, .. } => {
                if trade_segments.role(role).is_none() {
                    return Err(Error::msg(format!(
                        "orchestration rule {rule_id:?} ({scope_id}) references unknown trade role {role:?}"
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn validate_rule_catalog(
    catalog: &RuleCatalog,
    trade_segments: &TradeSegmentCache,
) -> Result<()> {
    let mut rule_ids = HashSet::with_capacity(catalog.rules.len());
    for rule in &catalog.rules {
        if !rule_ids.insert(rule.id.as_str()) {
            return Err(Error::msg(format!(
                "duplicate orchestration rule id {:?}",
                rule.id
            )));
        }
    }
    for rule in &catalog.rules {
        if let Some(fallback_id) = rule.deferred_fallback_rule_id.as_deref() {
            if !rule_ids.contains(fallback_id) {
                return Err(Error::msg(format!(
                    "orchestration rule {:?} references unknown deferred_fallback_rule_id {:?}",
                    rule.id, fallback_id
                )));
            }
        }
        for skip_id in &rule.skip_rule_ids {
            if !rule_ids.contains(skip_id.as_str()) {
                return Err(Error::msg(format!(
                    "orchestration rule {:?} references unknown skip_rule_id {:?}",
                    rule.id, skip_id
                )));
            }
        }
        for alt in &rule.alternatives {
            let scope = format!("alternative {}", alt.id);
            validate_gates_refs(&rule.id, &scope, &alt.gates, trade_segments)?;
            let base_roles: HashSet<&str> = alt.roles.iter().map(|r| r.id.as_str()).collect();
            let mut all_roles = base_roles.clone();
            for pack in &alt.conditional_packs {
                let pack_scope = format!("alternative {} pack {}", alt.id, pack.id);
                validate_gates_refs(&rule.id, &pack_scope, &pack.gates, trade_segments)?;
                for rep in &pack.replace_roles {
                    if !base_roles.contains(rep.as_str()) {
                        return Err(Error::msg(format!(
                            "orchestration rule {:?} ({pack_scope}) replace_roles references unknown role {:?}",
                            rule.id, rep
                        )));
                    }
                }
                for role in &pack.roles {
                    all_roles.insert(role.id.as_str());
                }
            }
            for role_ref in alt
                .bind_roles
                .iter()
                .chain(alt.continuous_role_ids.iter())
                .chain(alt.bind_role_groups.iter().flat_map(|g| g.iter()))
            {
                if !all_roles.contains(role_ref.as_str()) {
                    return Err(Error::msg(format!(
                        "orchestration rule {:?} ({scope}) references unknown role id {:?}",
                        rule.id, role_ref
                    )));
                }
            }
            for dep in &alt.active_dependencies {
                for role_ref in dep.consumer_roles.iter().chain(dep.required_roles.iter()) {
                    if !all_roles.contains(role_ref.as_str()) {
                        return Err(Error::msg(format!(
                            "orchestration rule {:?} ({scope}) active_dependencies references unknown role id {:?}",
                            rule.id, role_ref
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(in crate::layout) fn validate_rule_catalogs(
    prepared: &PreparedRuleCatalogs,
    trade_segments: &TradeSegmentCache,
) -> Result<()> {
    validate_rule_catalog(&prepared.default_catalog, trade_segments)
}

pub(super) fn is_rule_catalogs_initialized() -> bool {
    DEFAULT_RULE_CATALOG.get().is_some() || AUTO_ROTATION_RULE_CATALOG.get().is_some()
}

pub(super) fn get_default_rule_catalog() -> Option<&'static RuleCatalog> {
    DEFAULT_RULE_CATALOG.get()
}

pub(super) fn publish_rule_catalogs_locked(prepared: PreparedRuleCatalogs) -> Result<()> {
    if DEFAULT_RULE_CATALOG.get().is_some() || AUTO_ROTATION_RULE_CATALOG.get().is_some() {
        return Err(Error::msg(
            "orchestration rule catalogs already initialized",
        ));
    }
    DEFAULT_RULE_CATALOG
        .set(prepared.default_catalog)
        .map_err(|_| Error::msg("default rule catalog already initialized"))?;
    AUTO_ROTATION_RULE_CATALOG
        .set(prepared.auto_catalog)
        .map_err(|_| Error::msg("auto rotation rule catalog already initialized"))?;
    Ok(())
}

fn ensure_trade_and_rule_registries_locked(table: Option<&SkillTable>) -> Result<()> {
    let existing_trade = crate::trade::segment::get_trade_registry_cache();
    if let Some(snapshot) = existing_trade {
        if let Some(t) = table {
            crate::trade::segment::validate_trade_segments_for_table_cached(&snapshot.segments, t)?;
        }
    }
    if DEFAULT_RULE_CATALOG.get().is_some() && AUTO_ROTATION_RULE_CATALOG.get().is_some() {
        if existing_trade.is_none() {
            let _ = crate::trade::segment::try_trade_registry_cache_with_table_locked(table)?;
        }
        return Ok(());
    }

    let pending_trade = if existing_trade.is_none() {
        Some(crate::trade::segment::prepare_default_trade_registries_with_table_locked(table)?)
    } else {
        None
    };
    let active_segments = existing_trade
        .map(|snapshot| &snapshot.segments)
        .unwrap_or_else(|| {
            &pending_trade
                .as_ref()
                .expect("pending trade registries prepared")
                .1
        });

    let mut pending_orch_fp: Option<String> = None;
    let mut pending_default: Option<RuleCatalog> = None;
    let mut pending_auto: Option<RuleCatalog> = None;
    let default_ref = if let Some(catalog) = DEFAULT_RULE_CATALOG.get() {
        validate_rule_catalog(catalog, active_segments)?;
        Some(catalog)
    } else {
        let path = default_rule_catalog_path()?;
        let bytes = std::fs::read(&path)?;
        let label = path.display().to_string();
        let prepared = parse_rule_catalogs_from_bytes(&bytes, &label)?;
        validate_rule_catalogs(&prepared, active_segments)?;
        pending_orch_fp = Some(crate::runtime::sha256_bytes_hex(&bytes));
        pending_default = Some(prepared.default_catalog);
        if AUTO_ROTATION_RULE_CATALOG.get().is_none() {
            pending_auto = Some(prepared.auto_catalog);
        }
        None
    };
    if AUTO_ROTATION_RULE_CATALOG.get().is_none() && pending_auto.is_none() {
        let mut auto_catalog = default_ref
            .expect("default catalog present when pending_auto is None")
            .clone();
        restrict_auto_rotation_catalog(&mut auto_catalog);
        pending_auto = Some(auto_catalog);
    }

    if let Some((shortcuts, segments, trade_fp)) = pending_trade {
        crate::trade::segment::publish_trade_registries_locked(shortcuts, segments)?;
        crate::runtime::record_published_trade_fingerprint_locked(trade_fp);
        if let Some(t) = table {
            let _ = t.default_trade_segment_validation.set(Ok(()));
        }
    }
    if let Some(default_catalog) = pending_default {
        DEFAULT_RULE_CATALOG
            .set(default_catalog)
            .map_err(|_| Error::msg("default rule catalog already initialized"))?;
    }
    if let Some(auto_catalog) = pending_auto {
        AUTO_ROTATION_RULE_CATALOG
            .set(auto_catalog)
            .map_err(|_| Error::msg("auto rotation rule catalog already initialized"))?;
    }
    if let Some(orch_fp) = pending_orch_fp {
        crate::runtime::record_published_orchestration_fingerprint_locked(orch_fp);
    }
    Ok(())
}

pub(in crate::layout::orchestrate) fn default_rule_catalog_for_table(
    table: &SkillTable,
) -> Result<&'static RuleCatalog> {
    if let (Some(catalog), Some(snapshot)) = (
        DEFAULT_RULE_CATALOG.get(),
        crate::trade::segment::get_trade_registry_cache(),
    ) {
        crate::trade::segment::validate_trade_segments_for_table_cached(&snapshot.segments, table)?;
        return Ok(catalog);
    }
    let _guard = crate::runtime::lock_registry_init();
    ensure_trade_and_rule_registries_locked(Some(table))?;
    Ok(DEFAULT_RULE_CATALOG
        .get()
        .expect("rule catalog OnceLock initialized"))
}

pub(super) fn auto_rotation_rule_catalog() -> Result<&'static RuleCatalog> {
    if let Some(catalog) = AUTO_ROTATION_RULE_CATALOG.get() {
        return Ok(catalog);
    }
    let _guard = crate::runtime::lock_registry_init();
    ensure_trade_and_rule_registries_locked(None)?;
    Ok(AUTO_ROTATION_RULE_CATALOG
        .get()
        .expect("auto rotation rule catalog OnceLock initialized"))
}

pub(in crate::layout::orchestrate) fn validate_rule_preferences(
    catalog: &RuleCatalog,
    preferences: &HashMap<String, String>,
) -> Result<()> {
    for (rule_id, alternative_id) in preferences {
        if rule_id == "pozyomka_durin" {
            if !matches!(
                alternative_id.as_str(),
                "two_trade_gold_flow" | "three_trade_gold_flow"
            ) {
                return Err(Error::msg(format!(
                    "unknown alternative in --prefer: {rule_id}={alternative_id}"
                )));
            }
            continue;
        }
        if rule_id == "rosemary_perception" {
            if !matches!(
                alternative_id.as_str(),
                "recruit_refresh" | "high_perception" | "recruit_refresh_zilan"
            ) {
                return Err(Error::msg(format!(
                    "unknown alternative in --prefer: {rule_id}={alternative_id}"
                )));
            }
            continue;
        }
        let rule = catalog
            .rules
            .iter()
            .find(|rule| rule.id == *rule_id)
            .ok_or_else(|| {
                Error::msg(format!("unknown orchestration rule in --prefer: {rule_id}"))
            })?;
        if !rule
            .alternatives
            .iter()
            .any(|alternative| alternative.id == *alternative_id)
        {
            return Err(Error::msg(format!(
                "unknown alternative in --prefer: {rule_id}={alternative_id}"
            )));
        }
    }
    Ok(())
}

/// Preserve optional beneficiary provenance before removing proactive placement roles.
/// Hard cores without an explicit support dependency remain mandatory.
pub(in crate::layout::orchestrate) fn configure_support_admission(
    catalog: &mut RuleCatalog,
    enabled: bool,
) {
    for rule in &mut catalog.rules {
        for alternative in &mut rule.alternatives {
            let support_roles: HashSet<_> = alternative
                .roles
                .iter()
                .chain(
                    alternative
                        .conditional_packs
                        .iter()
                        .flat_map(|pack| &pack.roles),
                )
                .filter(|role| role.proactive_support)
                .map(|role| role.id.clone())
                .collect();
            let receivers: HashSet<_> = alternative
                .active_dependencies
                .iter()
                .filter(|dependency| {
                    dependency
                        .required_roles
                        .iter()
                        .any(|id| support_roles.contains(id))
                })
                .flat_map(|dependency| dependency.consumer_roles.iter().cloned())
                .collect();
            for role in alternative.roles.iter_mut().chain(
                alternative
                    .conditional_packs
                    .iter_mut()
                    .flat_map(|pack| &mut pack.roles),
            ) {
                role.support_receiver = !role.proactive_support && receivers.contains(&role.id);
            }
            if !enabled {
                alternative.roles.retain(|role| !role.proactive_support);
                for pack in &mut alternative.conditional_packs {
                    pack.roles.retain(|role| !role.proactive_support);
                }
            }
        }
    }
}

/// 自动轮换禁用所有跨设施体系与预占编排规则，全部设施按真实效率竞争自然上岗。
pub(in crate::layout::orchestrate) fn restrict_auto_rotation_catalog(catalog: &mut RuleCatalog) {
    for rule in &mut catalog.rules {
        rule.alternatives.clear();
    }
}
