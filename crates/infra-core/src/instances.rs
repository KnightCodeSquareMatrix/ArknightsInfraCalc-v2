use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::tier::PromotionTier;
use crate::types::OperatorId;

/// Whether an elite-2 / tier_up binding **upgrades** the tier_0 buffs (stem-matched merge),
/// or **replaces** them entirely.
///
/// - `true`  → tier_up replaces same-stem tier_0 buffs while preserving others (α→β upgrade).
/// - `false` → tier_up completely replaces the tier_0 binding; only tier_up buffs are used
///             (entirely new skill at E2, e.g. 鸿雪 销路宣发→际崖居民).
///
/// The common case for `true` is "single-buff α→β" where the result is identical to `false`,
/// but `true` is semantically correct for future multi-buff scenarios (e.g. 贝洛内 E2 keeps
/// `trade_ord_limit&cost_P[020]` from E0 while upgrading `trade_ord_spd_ext[020]→[021]`).
#[derive(Debug, Clone, Deserialize)]
pub struct FacilityBinding {
    pub buff_ids: Vec<String>,
    #[serde(default)]
    pub stepwise: bool,
    /// 回收站升级技能的真实精英解锁门槛；未达到时保留 tier_0 绑定。
    #[serde(default)]
    pub min_elite: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OperatorInstance {
    pub name: String,
    pub tier: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub facilities: HashMap<String, FacilityBinding>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OperatorInstancesFile {
    pub version: u32,
    pub instances: HashMap<String, OperatorInstance>,
}

#[derive(Debug, Clone)]
pub struct OperatorInstances {
    keys: Vec<String>,
    instances: Vec<OperatorInstance>,
    by_name: HashMap<String, OperatorId>,
    names: Vec<String>,
    by_operator: Vec<[Option<usize>; 2]>,
}

/// Stem of a buff id before the `[` index suffix, e.g. `trade_ord_spd[010]` → `trade_ord_spd`.
pub fn buff_stem(id: &str) -> &str {
    id.rsplit_once('[').map(|(stem, _)| stem).unwrap_or(id)
}

/// Expand tier bindings into the buff ids used at runtime.
///
/// - `tier_0`: binding ids as-is
/// - `tier_up` + `stepwise == false`: binding ids as-is (override / replacement skills)
/// - `tier_up` + `stepwise == true`: merge tier_0 ids with tier_up ids; same-stem tier_0 ids
///   are replaced by the tier_up id (e.g. 温蒂 自动化·β → 仿生海龙)
pub fn resolve_buff_ids(
    tier: PromotionTier,
    binding: &FacilityBinding,
    tier0_binding: Option<&FacilityBinding>,
) -> Vec<String> {
    if tier == PromotionTier::Tier0 {
        return binding.buff_ids.clone();
    }
    if !binding.stepwise {
        return binding.buff_ids.clone();
    }
    let Some(t0) = tier0_binding else {
        return binding.buff_ids.clone();
    };
    merge_stepwise(&t0.buff_ids, &binding.buff_ids)
}

fn merge_stepwise(t0: &[String], up: &[String]) -> Vec<String> {
    let mut out = t0.to_vec();
    for id in up {
        if out.iter().any(|x| x == id) {
            continue;
        }
        let stem = buff_stem(id);
        out.retain(|x| buff_stem(x) != stem);
        out.push(id.clone());
    }
    out
}

pub(crate) fn is_valid_instance_facility_key(facility: &str) -> bool {
    matches!(
        facility,
        "control"
            | "dorm"
            | "manufacture"
            | "meeting"
            | "office"
            | "power"
            | "recycle"
            | "trade"
            | "training"
            | "workshop"
    )
}

impl OperatorInstances {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        Self::from_json_str(&raw)
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let raw = std::str::from_utf8(bytes)
            .map_err(|err| Error::msg(format!("operator_instances utf8: {err}")))?;
        Self::from_json_str(raw)
    }

    pub fn from_json_str(raw: &str) -> Result<Self> {
        let file: OperatorInstancesFile = serde_json::from_str(raw)?;
        // Index exact legacy keys rather than trusting the payload's name/tier fields.
        // This keeps get(name, tier) equivalent to its former name@tier lookup.
        let mut entries: Vec<_> = file.instances.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut keys = Vec::with_capacity(entries.len());
        let mut instances = Vec::with_capacity(entries.len());
        let mut by_name = HashMap::new();
        let mut names = Vec::new();
        let mut by_operator: Vec<[Option<usize>; 2]> = Vec::new();
        for (key, instance) in entries {
            let mut facility_keys: Vec<_> =
                instance.facilities.keys().map(String::as_str).collect();
            facility_keys.sort_unstable();
            for facility in facility_keys {
                if !is_valid_instance_facility_key(facility) {
                    return Err(Error::msg(format!(
                        "operator_instances {key} has unknown facility key {facility}"
                    )));
                }
            }
            if let Some((name, tier)) = key.rsplit_once('@') {
                let tier_index = match tier {
                    "tier_0" => Some(0),
                    "tier_up" => Some(1),
                    _ => None,
                };
                if let Some(tier_index) = tier_index {
                    let id = if let Some(id) = by_name.get(name) {
                        *id
                    } else {
                        let id = OperatorId::try_from(names.len()).map_err(|_| {
                            Error::msg("operator_instances exceeds u16 operator id capacity")
                        })?;
                        by_name.insert(name.to_string(), id);
                        names.push(name.to_string());
                        by_operator.push([None, None]);
                        id
                    };
                    by_operator[usize::from(id)][tier_index] = Some(instances.len());
                }
            }
            keys.push(key);
            instances.push(instance);
        }
        Ok(Self {
            keys,
            instances,
            by_name,
            names,
            by_operator,
        })
    }

    pub fn get(&self, name: &str, tier: PromotionTier) -> Option<&OperatorInstance> {
        self.get_by_id(self.id_of(name)?, tier)
    }

    pub fn id_of(&self, name: &str) -> Option<OperatorId> {
        self.by_name.get(name).copied()
    }

    pub fn name_of(&self, id: OperatorId) -> Option<&str> {
        self.names.get(usize::from(id)).map(String::as_str)
    }

    pub fn get_by_id(&self, id: OperatorId, tier: PromotionTier) -> Option<&OperatorInstance> {
        let tier_index = match tier {
            PromotionTier::Tier0 => 0,
            PromotionTier::TierUp => 1,
        };
        let index = self.by_operator.get(usize::from(id))?[tier_index]?;
        self.instances.get(index)
    }

    pub fn tags_for(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        self.get(name, tier)
            .or_else(|| self.get(name, PromotionTier::TierUp))
            .or_else(|| self.get(name, PromotionTier::Tier0))
            .map(|i| i.tags.clone())
            .unwrap_or_default()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &OperatorInstance)> {
        self.keys.iter().zip(&self.instances)
    }

    pub fn resolve_trade_buff_ids(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        let tier_binding = self.get(name, tier).and_then(|i| i.facilities.get("trade"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("trade"));
        resolve_buff_ids(tier, binding, tier0)
    }

    pub fn trade_buff_ids_for(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        self.resolve_trade_buff_ids(name, tier)
    }

    pub fn resolve_control_buff_ids(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        let tier_binding = self
            .get(name, tier)
            .and_then(|i| i.facilities.get("control"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("control"));
        resolve_buff_ids(tier, binding, tier0)
    }

    pub fn resolve_manufacture_buff_ids(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        let tier_binding = self
            .get(name, tier)
            .and_then(|i| i.facilities.get("manufacture"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("manufacture"));
        resolve_buff_ids(tier, binding, tier0)
    }

    pub fn resolve_power_buff_ids(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        let tier_binding = self.get(name, tier).and_then(|i| i.facilities.get("power"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("power"));
        resolve_buff_ids(tier, binding, tier0)
    }

    pub fn resolve_dorm_buff_ids(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        let tier_binding = self.get(name, tier).and_then(|i| i.facilities.get("dorm"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("dorm"));
        resolve_buff_ids(tier, binding, tier0)
    }

    pub fn resolve_office_buff_ids(&self, name: &str, tier: PromotionTier) -> Vec<String> {
        let tier_binding = self
            .get(name, tier)
            .and_then(|i| i.facilities.get("office"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("office"));
        resolve_buff_ids(tier, binding, tier0)
    }

    pub fn resolve_recycle_buff_ids(
        &self,
        name: &str,
        progress: crate::roster::OperatorProgress,
    ) -> Vec<String> {
        let tier = PromotionTier::from_progress(progress);
        let tier_binding = self
            .get(name, tier)
            .and_then(|i| i.facilities.get("recycle"));
        let Some(binding) = tier_binding else {
            return Vec::new();
        };
        let tier0 = self
            .get(name, PromotionTier::Tier0)
            .and_then(|i| i.facilities.get("recycle"));
        if progress.elite < binding.min_elite {
            return tier0
                .map(|binding| binding.buff_ids.clone())
                .unwrap_or_default();
        }
        resolve_buff_ids(tier, binding, tier0)
    }
}

impl OperatorInstance {
    pub fn trade_buff_ids(&self) -> Vec<&str> {
        self.facilities
            .get("trade")
            .map(|f| f.buff_ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn manufacture_buff_ids(&self) -> Vec<&str> {
        self.facilities
            .get("manufacture")
            .map(|f| f.buff_ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn power_buff_ids(&self) -> Vec<&str> {
        self.facilities
            .get("power")
            .map(|f| f.buff_ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn control_buff_ids(&self) -> Vec<&str> {
        self.facilities
            .get("control")
            .map(|f| f.buff_ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn recycle_buff_ids(&self) -> Vec<&str> {
        self.facilities
            .get("recycle")
            .map(|f| f.buff_ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }
}

pub fn default_instances_path() -> Result<std::path::PathBuf> {
    crate::skill_table::data_path("operator_instances.json")
}
