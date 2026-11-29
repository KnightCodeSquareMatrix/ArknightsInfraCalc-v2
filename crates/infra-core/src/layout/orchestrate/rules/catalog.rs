use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use crate::error::{Error, Result};
use crate::layout::blueprint::FacilityKind;

use super::schema::RuleCatalog;

fn load_rule_catalog(path: &Path) -> Result<RuleCatalog> {
    let raw = std::fs::read_to_string(path)?;
    let catalog: RuleCatalog = serde_json::from_str(&raw).map_err(|error| {
        Error::msg(format!(
            "orchestration rules parse {}: {error}",
            path.display()
        ))
    })?;
    if catalog.version != 1 {
        return Err(Error::msg(format!(
            "unsupported orchestration rules version {} in {}",
            catalog.version,
            path.display()
        )));
    }
    Ok(catalog)
}

fn default_rule_catalog_path() -> Result<std::path::PathBuf> {
    crate::skill_table::data_path("orchestration_rules.json")
}

static DEFAULT_RULE_CATALOG: OnceLock<RuleCatalog> = OnceLock::new();
static AUTO_ROTATION_RULE_CATALOG: OnceLock<RuleCatalog> = OnceLock::new();

pub(in crate::layout::orchestrate) fn default_rule_catalog() -> Result<&'static RuleCatalog> {
    if let Some(catalog) = DEFAULT_RULE_CATALOG.get() {
        return Ok(catalog);
    }
    let path = default_rule_catalog_path()?;
    let catalog = load_rule_catalog(&path)?;
    let _ = DEFAULT_RULE_CATALOG.set(catalog);
    Ok(DEFAULT_RULE_CATALOG
        .get()
        .expect("rule catalog OnceLock initialized"))
}

pub(super) fn auto_rotation_rule_catalog() -> Result<&'static RuleCatalog> {
    if let Some(catalog) = AUTO_ROTATION_RULE_CATALOG.get() {
        return Ok(catalog);
    }
    let mut catalog = default_rule_catalog()?.clone();
    restrict_auto_rotation_catalog(&mut catalog);
    let _ = AUTO_ROTATION_RULE_CATALOG.set(catalog);
    Ok(AUTO_ROTATION_RULE_CATALOG
        .get()
        .expect("auto rotation rule catalog OnceLock initialized"))
}

pub(in crate::layout::orchestrate) fn validate_rule_preferences(
    catalog: &RuleCatalog,
    preferences: &HashMap<String, String>,
) -> Result<()> {
    for (rule_id, alternative_id) in preferences {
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

/// Product capability restriction happens before role placement. Tier alone is
/// insufficient: it also labels legal single-station and building-count rules.
pub(in crate::layout::orchestrate) fn restrict_auto_rotation_catalog(catalog: &mut RuleCatalog) {
    for rule in &mut catalog.rules {
        if rule.peak_only {
            rule.alternatives.clear();
            continue;
        }
        rule.alternatives
            .retain(|alternative| match rule.id.as_str() {
                "trade_core" => true,
                _ if rule.auto_only => true,
                "automation_group" => !alternative
                    .roles
                    .iter()
                    .any(|role| role.facility == FacilityKind::ControlCenter),
                "rhine_receivers" => {
                    alternative
                        .roles
                        .iter()
                        .filter(|role| !role.proactive_support)
                        .count()
                        == 1
                }
                _ => alternative
                    .roles
                    .iter()
                    .all(|role| role.facility == FacilityKind::ControlCenter),
            });
        if rule.id == "rhine_receivers" {
            for alternative in &mut rule.alternatives {
                for role in &mut alternative.roles {
                    if role.proactive_support {
                        role.min_count = 1;
                        role.max_count = 1;
                        role.facilities.clear();
                    }
                }
            }
        }
    }
}
