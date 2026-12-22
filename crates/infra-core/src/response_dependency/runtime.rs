use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{BaseAssignment, BaseBlueprint, FacilityKind, RoomId};
use crate::skill_table::SkillTable;
use crate::types::{Action, AtomScope, RecipeKind, Selector};

use super::types::{
    ProducerAdmission, ProducerRule, ProducerRuleCatalog, ResolvedProducerDependency,
};

static PRODUCER_RULE_CATALOG: OnceLock<ProducerRuleCatalog> = OnceLock::new();

pub fn default_producer_rules_path() -> Result<std::path::PathBuf> {
    crate::skill_table::data_path("producer_rules.json")
}

pub fn load_producer_rule_catalog(path: &Path, table: &SkillTable) -> Result<ProducerRuleCatalog> {
    let raw = std::fs::read_to_string(path)?;
    let catalog: ProducerRuleCatalog = serde_json::from_str(&raw)
        .map_err(|error| Error::msg(format!("producer rules parse {}: {error}", path.display())))?;
    validate_producer_rule_catalog(&catalog, table).map_err(Error::msg)?;
    Ok(catalog)
}

pub(crate) fn parse_and_validate_producer_rule_catalog_from_bytes(
    bytes: &[u8],
    table: &SkillTable,
    label: &str,
) -> Result<ProducerRuleCatalog> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|error| Error::msg(format!("producer rules utf8 {label}: {error}")))?;
    let catalog: ProducerRuleCatalog = serde_json::from_str(raw)
        .map_err(|error| Error::msg(format!("producer rules parse {label}: {error}")))?;
    validate_producer_rule_catalog(&catalog, table).map_err(Error::msg)?;
    Ok(catalog)
}

#[allow(dead_code)]
pub(crate) fn is_producer_rule_catalog_initialized() -> bool {
    PRODUCER_RULE_CATALOG.get().is_some()
}

pub(crate) fn get_producer_rule_catalog() -> Option<&'static ProducerRuleCatalog> {
    PRODUCER_RULE_CATALOG.get()
}

#[allow(dead_code)]
pub(crate) fn load_and_validate_default_producer_rule_catalog(
    table: &SkillTable,
) -> Result<ProducerRuleCatalog> {
    let path = default_producer_rules_path()?;
    let raw = std::fs::read_to_string(&path)?;
    let catalog: ProducerRuleCatalog = serde_json::from_str(&raw)
        .map_err(|error| Error::msg(format!("producer rules parse {}: {error}", path.display())))?;
    validate_producer_rule_catalog(&catalog, table).map_err(Error::msg)?;
    Ok(catalog)
}

pub(crate) fn validate_producer_catalog_for_table(
    catalog: &ProducerRuleCatalog,
    table: &SkillTable,
) -> Result<()> {
    table
        .default_producer_validation
        .get_or_init(|| validate_producer_rule_catalog(catalog, table))
        .as_ref()
        .map_err(|message| Error::msg(message.clone()))
        .map(|_| ())
}

pub(crate) fn publish_producer_rule_catalog_locked(catalog: ProducerRuleCatalog) -> Result<()> {
    PRODUCER_RULE_CATALOG
        .set(catalog)
        .map_err(|_| Error::msg("producer rule catalog already initialized"))
}

pub fn producer_rule_catalog(table: &SkillTable) -> Result<&'static ProducerRuleCatalog> {
    let catalog = if let Some(catalog) = PRODUCER_RULE_CATALOG.get() {
        catalog
    } else {
        let _guard = crate::runtime::lock_registry_init();
        if let Some(catalog) = PRODUCER_RULE_CATALOG.get() {
            catalog
        } else {
            let path = default_producer_rules_path()?;
            let bytes = std::fs::read(&path)?;
            let label = path.display().to_string();
            let catalog =
                parse_and_validate_producer_rule_catalog_from_bytes(&bytes, table, &label)?;
            let fp = crate::runtime::sha256_bytes_hex(&bytes);
            if PRODUCER_RULE_CATALOG.set(catalog).is_ok() {
                crate::runtime::record_published_producer_fingerprint_locked(fp);
                let _ = table.default_producer_validation.set(Ok(()));
            }
            PRODUCER_RULE_CATALOG
                .get()
                .expect("producer rule catalog initialized under registry lock")
        }
    };
    validate_producer_catalog_for_table(catalog, table)?;
    Ok(catalog)
}

fn validate_producer_rule_catalog(
    catalog: &ProducerRuleCatalog,
    table: &SkillTable,
) -> std::result::Result<(), String> {
    if catalog.version != 1 {
        return Err(format!(
            "unsupported producer rules version {}, expected 1",
            catalog.version
        ));
    }
    let mut ids = BTreeSet::new();
    let mut buff_ids = BTreeSet::new();
    for rule in &catalog.rules {
        if !matches!(
            rule.admission,
            ProducerAdmission::DeferredOptional | ProducerAdmission::ExcludedAutomatic
        ) {
            return Err(format!(
                "producer rule {} uses unsupported admission {:?}",
                rule.id, rule.admission
            ));
        }
        if !ids.insert(rule.id.as_str()) {
            return Err(format!("duplicate producer rule id {}", rule.id));
        }
        if !buff_ids.insert(rule.source_buff_id.as_str()) {
            return Err(format!(
                "duplicate producer source buff {}",
                rule.source_buff_id
            ));
        }
        let skill = table.get(&rule.source_buff_id).ok_or_else(|| {
            format!(
                "producer rule {} references unknown buff {}",
                rule.id, rule.source_buff_id
            )
        })?;
        let matching_atoms: Vec<_> = skill
            .atoms
            .iter()
            .filter(|atom| {
                (dynamic_workforce_selector(atom.selector.as_ref()).is_some()
                    || matches!(
                        atom.action,
                        Action::GlobalInjectKarlanPrecision { .. }
                            | Action::GlobalInjectManuTaggedEff { .. }
                    ))
                    && target_facility(&skill.facility, &atom.action, atom.scope)
                        == rule.target_facility
            })
            .collect();
        if matching_atoms.is_empty() {
            return Err(format!(
                "producer rule {} does not match a dynamic workforce atom targeting {}",
                rule.id, rule.target_facility
            ));
        }
        if matching_atoms.iter().any(|atom| {
            matches!(
                atom.action,
                Action::GlobalInjectTradeEff { value }
                    | Action::GlobalInjectManuEff { value, .. }
                    | Action::GlobalInjectManuTaggedEff { value, .. }
                    if value < 0.0
            )
        }) {
            return Err(format!(
                "producer rule {} has a negative dynamic inject unsupported by safe upper-bound pruning",
                rule.id
            ));
        }
    }

    let expected: BTreeSet<&str> = table
        .skills()
        .iter()
        .filter(|skill| {
            skill.atoms.iter().any(|atom| {
                matches!(
                    atom.action,
                    Action::GlobalInjectTradeEff { .. } | Action::GlobalInjectManuEff { .. }
                ) && dynamic_workforce_selector(atom.selector.as_ref()).is_some()
                    || matches!(atom.action, Action::GlobalInjectKarlanPrecision { .. })
            })
        })
        .map(|skill| skill.id.as_str())
        .collect();
    let optional_allowed: BTreeSet<&str> = table
        .skills()
        .iter()
        .filter(|skill| {
            skill.atoms.iter().any(|atom| {
                matches!(
                    atom.action,
                    Action::GlobalInjectManuTaggedEff { value, .. } if value >= 0.0
                ) && target_facility(&skill.facility, &atom.action, atom.scope) == "manufacture"
            })
        })
        .map(|skill| skill.id.as_str())
        .collect();
    let missing: Vec<_> = expected.difference(&buff_ids).copied().collect();
    let extra: Vec<_> = buff_ids
        .difference(&expected)
        .copied()
        .filter(|id| !optional_allowed.contains(id))
        .collect();
    if !missing.is_empty() || !extra.is_empty() {
        return Err(format!(
            "producer rule coverage mismatch: missing={missing:?} extra={extra:?}"
        ));
    }
    Ok(())
}

fn dynamic_workforce_selector(selector: Option<&Selector>) -> Option<(&str, Option<u8>)> {
    match selector? {
        Selector::TaggedCountInTradeSum { tag }
        | Selector::TaggedCountInCurrentTradeRoom { tag }
        | Selector::TaggedCountInManuSum { tag } => Some((tag, None)),
        Selector::TradeStationsWithTaggedGte { tag, min }
        | Selector::CurrentTradeRoomTaggedGte { tag, min } => Some((tag, Some(*min))),
        _ => None,
    }
}

pub fn deferred_producer_rules_for_buffs<'a>(
    table: &SkillTable,
    buff_ids: impl IntoIterator<Item = &'a str>,
    target_facility: &str,
) -> Result<Vec<ProducerRule>> {
    let requested: BTreeSet<&str> = buff_ids.into_iter().collect();
    Ok(producer_rule_catalog(table)?
        .rules
        .iter()
        .filter(|rule| {
            matches!(
                rule.admission,
                ProducerAdmission::DeferredOptional | ProducerAdmission::ExcludedAutomatic
            ) && rule.target_facility == target_facility
                && requested.contains(rule.source_buff_id.as_str())
        })
        .cloned()
        .collect())
}

pub fn control_buff_is_automatically_excluded<'a>(
    table: &SkillTable,
    buff_ids: impl IntoIterator<Item = &'a str>,
) -> Result<bool> {
    let requested: BTreeSet<&str> = buff_ids.into_iter().collect();
    if producer_rule_catalog(table)?.rules.iter().any(|rule| {
        rule.admission == ProducerAdmission::ExcludedAutomatic
            && requested.contains(rule.source_buff_id.as_str())
    }) {
        return Ok(true);
    }
    // Precision is considered only by an explicit optional prefix, never by
    // ordinary control fill. The prefix does not reserve trade teammates.
    Ok(control_buffs_have_karlan_precision(
        table,
        requested.iter().copied(),
    ))
}

pub(crate) fn control_buffs_have_karlan_precision<'a>(
    table: &SkillTable,
    buff_ids: impl IntoIterator<Item = &'a str>,
) -> bool {
    buff_ids.into_iter().any(|buff_id| {
        table.get(buff_id).is_some_and(|skill| {
            skill
                .atoms
                .iter()
                .any(|atom| matches!(atom.action, Action::GlobalInjectKarlanPrecision { .. }))
        })
    })
}

/// Selection policy witness: the real market variant and a Karlan peer
/// survived trade selection in the same room. This does not place either one.
pub(crate) fn karlan_precision_consumer_rooms(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
) -> Vec<RoomId> {
    blueprint
        .rooms
        .iter()
        .filter(|room| {
            room.kind == FacilityKind::TradePost && {
                let operators = assignment.operators_in(&room.id);
                operators.iter().any(|op| {
                    instances
                        .resolve_trade_buff_ids(&op.name, op.tier())
                        .iter()
                        .any(|buff| buff == "trade_ord_limit_count[000]")
                }) && operators.iter().any(|op| {
                    instances
                        .tags_for(&op.name, op.tier())
                        .iter()
                        .any(|tag| tag == "cc.g.karlan")
                })
            }
        })
        .map(|room| room.id.clone())
        .collect()
}

pub fn resolve_assignment_producer_dependencies(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<Vec<ResolvedProducerDependency>> {
    let catalog = producer_rule_catalog(table)?;
    let mut resolved = Vec::new();
    for rule in &catalog.rules {
        if rule.admission == ProducerAdmission::ExcludedAutomatic {
            continue;
        }
        let mut producers: Vec<_> = assignment
            .control_operators()
            .into_iter()
            .filter(|operator| {
                instances
                    .resolve_control_buff_ids(&operator.name, operator.tier())
                    .iter()
                    .any(|buff_id| buff_id == &rule.source_buff_id)
            })
            .map(|operator| operator.name)
            .collect();
        producers.sort();
        producers.dedup();
        producers.truncate(1);
        if producers.is_empty() {
            continue;
        }

        let skill = table.get(&rule.source_buff_id).ok_or_else(|| {
            Error::msg(format!(
                "resolved producer rule {} missing skill {}",
                rule.id, rule.source_buff_id
            ))
        })?;
        if control_buffs_have_karlan_precision(table, [rule.source_buff_id.as_str()]) {
            let target_rooms = karlan_precision_consumer_rooms(blueprint, assignment, instances);
            if target_rooms.is_empty() {
                continue;
            }
            // Bind the market converter and actual Karlan recipients. An
            // independent third operator (e.g. Docus with Fiammetta coverage)
            // may keep working while this synergy rests.
            let mut consumers: Vec<_> = target_rooms
                .iter()
                .flat_map(|room| {
                    assignment
                        .operators_in(room)
                        .iter()
                        .filter(|op| {
                            instances
                                .tags_for(&op.name, op.tier())
                                .iter()
                                .any(|tag| tag == "cc.g.karlan")
                                || instances
                                    .resolve_trade_buff_ids(&op.name, op.tier())
                                    .iter()
                                    .any(|buff| buff == "trade_ord_limit_count[000]")
                        })
                        .map(|op| op.name.clone())
                })
                .collect();
            consumers.sort();
            consumers.dedup();
            resolved.push(ResolvedProducerDependency {
                rule_id: rule.id.clone(),
                source_buff_id: rule.source_buff_id.clone(),
                producers,
                consumers,
                target_facility: rule.target_facility.clone(),
                target_rooms,
                relation: rule.schedule_relation,
                on_shifts: rule.on_shifts,
                off_shifts: rule.off_shifts,
                effective_contribution: None,
            });
            continue;
        }
        let mut consumers = BTreeSet::new();
        let mut target_rooms = Vec::new();
        let mut contribution = 0.0;
        for atom in &skill.atoms {
            if target_facility(&skill.facility, &atom.action, atom.scope) != rule.target_facility {
                continue;
            }
            let (tag, threshold, value, recipe_filter) = match &atom.action {
                Action::GlobalInjectTradeEff { value } => {
                    let Some((tag, threshold)) = dynamic_workforce_selector(atom.selector.as_ref())
                    else {
                        continue;
                    };
                    (tag, threshold, *value, None)
                }
                Action::GlobalInjectManuEff { value, recipe } => {
                    let Some((tag, threshold)) = dynamic_workforce_selector(atom.selector.as_ref())
                    else {
                        continue;
                    };
                    (tag, threshold, *value, *recipe)
                }
                Action::GlobalInjectManuTaggedEff {
                    value,
                    target_tag,
                    recipe,
                } => (target_tag.as_str(), None, *value, *recipe),
                _ => continue,
            };
            let facility = match rule.target_facility.as_str() {
                "trade" => FacilityKind::TradePost,
                "manufacture" => FacilityKind::Factory,
                other => {
                    return Err(Error::msg(format!(
                        "producer rule {} has unsupported target facility {other}",
                        rule.id
                    )))
                }
            };
            for room in blueprint.rooms.iter().filter(|room| room.kind == facility) {
                if let Some(expected_recipe) = recipe_filter.filter(|r| *r != RecipeKind::All) {
                    if !matches!(
                        room.product,
                        Some(crate::layout::RoomProduct::Factory { recipe })
                            if recipe == expected_recipe
                    ) {
                        continue;
                    }
                }
                let tagged: Vec<_> = assignment
                    .operators_in(&room.id)
                    .iter()
                    .filter(|operator| {
                        instances
                            .tags_for(&operator.name, operator.tier())
                            .iter()
                            .any(|candidate| candidate == tag)
                    })
                    .map(|operator| operator.name.clone())
                    .collect();
                if threshold.is_some_and(|min| tagged.len() < usize::from(min)) {
                    continue;
                }
                if tagged.is_empty() {
                    continue;
                }
                contribution += if threshold.is_some() {
                    value
                } else {
                    value * tagged.len() as f64
                };
                if !target_rooms.contains(&room.id) {
                    target_rooms.push(room.id.clone());
                }
                consumers.extend(tagged);
            }
        }
        if consumers.is_empty() || contribution == 0.0 {
            continue;
        }
        target_rooms.sort_by(|left, right| left.0.cmp(&right.0));
        resolved.push(ResolvedProducerDependency {
            rule_id: rule.id.clone(),
            source_buff_id: rule.source_buff_id.clone(),
            producers,
            consumers: consumers.into_iter().collect(),
            target_facility: rule.target_facility.clone(),
            target_rooms,
            relation: rule.schedule_relation,
            on_shifts: rule.on_shifts,
            off_shifts: rule.off_shifts,
            effective_contribution: Some(contribution),
        });
    }
    resolved.sort_by(|left, right| left.rule_id.cmp(&right.rule_id));
    Ok(resolved)
}

fn target_facility<'a>(source: &'a str, action: &Action, atom_scope: AtomScope) -> &'a str {
    match action {
        Action::GlobalInjectTradeEff { .. } | Action::GlobalInjectKarlanPrecision { .. } => "trade",
        Action::GlobalInjectManuEff { .. } | Action::GlobalInjectManuTaggedEff { .. } => {
            "manufacture"
        }
        Action::GlobalInjectOfficeHireSpeed { .. } => "office",
        Action::GlobalInjectMeetingSpeed { .. } => "meeting",
        Action::StateProduce { .. } if atom_scope == AtomScope::Global => "global_resource",
        _ => source,
    }
}
