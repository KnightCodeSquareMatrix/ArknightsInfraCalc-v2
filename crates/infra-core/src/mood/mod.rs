//! 心情消耗 / 宿舍回复 / 班次 ETA 建模。
//!
//! 数据源 `data/mood_model.json`（人工从 `MECHANICS_REGISTRY.csv` 整理，常量来自公孙长乐规范文档）。
//! 心情通常不影响生产速率；明确读取心情落差的技能（如铅踝）由设施求解器消费本模块的净消耗结果。
//!
//! 净消耗 `x = base − 满中枢减免 − 设施进驻减免 − 中枢回复 + 自身技能 + 同设施技能`，可工作时长 `= mood_cap / x`。

mod drain;
mod eta;
mod recovery;

pub use drain::{
    operator_net_drain, try_operator_net_drain, try_workable_hours, workable_hours, DrainInputs,
};
pub(crate) use drain::{
    try_operator_net_drain_refs, try_operator_net_drain_with_context, DrainInputsRef,
};
pub(crate) use eta::{
    control_context_for_eta, try_fits_work_budget, try_resolve_mood_fireworks,
    try_room_operators_drain_per_hour_with_context, try_shift_eta_with_runtime,
    uses_dynamic_mood_fireworks,
};
pub use eta::{
    fits_work_budget, room_operator_drains_with_instances, shift_eta, shift_eta_in_context,
    shift_eta_with_instances, try_room_operator_drains_with_instances, try_shift_eta,
    try_shift_eta_in_context, try_shift_eta_with_instances, OperatorEta, ShiftEta,
};
pub use recovery::{dorm_recovery_rates, try_dorm_recovery_rates, DormOccupant};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{Error, Result};
use crate::layout::FacilityKind;

pub(crate) fn is_control_smiley_spread_eligible(provider_name: &str) -> bool {
    // `夕`「不以物喜」仅作用于控制中枢内部，不随玛恩纳「公事公办」向生产/功能设施扩散。
    provider_name != "夕"
}

/// 把引擎的 `FacilityKind` 映射到 mood_model.json 的设施键；无心情建模的设施返回 `None`。
pub fn facility_key(kind: FacilityKind) -> Option<&'static str> {
    match kind {
        FacilityKind::TradePost => Some("trade"),
        FacilityKind::Factory => Some("factory"),
        FacilityKind::PowerPlant => Some("power"),
        FacilityKind::Office => Some("office"),
        FacilityKind::ControlCenter => Some("control"),
        FacilityKind::MeetingRoom => Some("reception"),
        // 回收站：每名进驻者基础消耗 1 点/小时，满中枢后 0.75；站点对人数没有减免。
        FacilityKind::Recycle => Some("recycle"),
        // 宿舍是回复侧；训练/加工暂不建模工作消耗。
        _ => None,
    }
}

const MODELED_WORK_FACILITIES: [&str; 7] = [
    "trade",
    "factory",
    "power",
    "office",
    "control",
    "reception",
    "recycle",
];

fn is_valid_mood_facility_key(key: &str) -> bool {
    MODELED_WORK_FACILITIES.contains(&key)
}

fn parse_canonical_u8_key(key: &str) -> Option<u8> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    key.parse::<u8>().ok()
}

/// Deterministic, order-independent upper bound for summing non-negative finite floats:
/// ascending magnitude accumulation avoids absorbing smaller terms before a potential overflow.
pub(crate) fn conservative_nonneg_sum(values: impl Iterator<Item = f64>) -> f64 {
    let mut sorted: Vec<f64> = values.collect();
    sorted.sort_by(f64::total_cmp);
    sorted.into_iter().fold(0.0_f64, |acc, v| acc + v)
}

fn descending_nonneg_sum(values: impl Iterator<Item = f64>) -> f64 {
    let mut sorted: Vec<f64> = values.collect();
    sorted.sort_by(|left, right| right.total_cmp(left));
    sorted.into_iter().fold(0.0_f64, |acc, v| acc + v)
}

fn conservative_nonneg_upper_bound(values: &[f64]) -> Option<f64> {
    if values.iter().any(|v| !v.is_finite() || *v < 0.0) {
        return None;
    }
    let asc = conservative_nonneg_sum(values.iter().copied());
    let desc = descending_nonneg_sum(values.iter().copied());
    if asc.is_finite() && desc.is_finite() {
        Some(asc.max(desc))
    } else {
        None
    }
}

fn max_finite_or_nan(values: impl Iterator<Item = f64>) -> f64 {
    let mut best = 0.0_f64;
    for v in values {
        if v.is_nan() {
            return f64::NAN;
        }
        best = best.max(v);
    }
    best
}

/// 干员工作心情技能条目（消耗侧）。`drain_delta` 原样保留游戏符号（负=减免）。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OperatorMoodSkill {
    /// 同 slot 的高档替换低档；不同 slot 的自身消耗同时生效。
    #[serde(default)]
    pub slot: u8,
    /// 实际同房人数（含自身）门槛；0 表示不限制。
    #[serde(default)]
    pub min_room_occupancy: usize,
    pub name: String,
    pub facility: String,
    #[serde(default)]
    pub elite: u8,
    /// `self` = 只作用自身；`room` = 同设施全员；`room_others` = 同设施除自身。
    pub scope: String,
    #[serde(default)]
    pub drain_delta: f64,
    /// 仅在特定配方生效（如阿罗玛贵金属）；`None` = 全配方。
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub skill: String,
}

/// 「消除自身心情消耗影响」类（槐琥/令）。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoodClearEntry {
    pub name: String,
    pub facility: String,
    #[serde(default)]
    pub elite: u8,
    /// `room` = 清同设施全员自身技能；`sui_only` = 仅岁干员（按实例标签）；`self` = 仅自身。
    pub scope: String,
}

/// 中枢全局回复（玛恩纳/维什戴尔/重岳）：取最高不叠加，`covers` 列出受益设施键。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlGlobalRecovery {
    pub name: String,
    #[serde(default)]
    pub elite: u8,
    pub value: f64,
    #[serde(default)]
    pub covers: Vec<String>,
    /// 是否把中枢内笑脸类技能的总回复扩散到生产/功能设施（玛恩纳）。
    #[serde(default)]
    pub spread_smiley: bool,
    /// 指定干员同在中枢时额外增加的全局恢复值（维什戴尔 + 魔王）。
    #[serde(default)]
    pub bonus_when_control_contains: Option<String>,
    #[serde(default)]
    pub bonus_value: f64,
    #[serde(default)]
    pub human_fireworks_step: Option<u32>,
    #[serde(default)]
    pub human_fireworks_bonus_per_step: f64,
}

impl ControlGlobalRecovery {
    fn human_fireworks_bonus(&self, human_fireworks: u32) -> f64 {
        self.human_fireworks_step.map_or(0.0, |step| {
            f64::from(human_fireworks / step) * self.human_fireworks_bonus_per_step
        })
    }

    fn max_value(&self) -> f64 {
        self.value + self.bonus_value + self.human_fireworks_bonus(u32::MAX)
    }
}

/// Recovery limited to a source and partner actually sharing a control room.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlPairRecovery {
    pub source: String,
    pub partner: String,
    pub elite: u8,
    pub value: f64,
    pub source_buff_id: String,
}

/// 中枢候选补位使用的全局回复摘要。它不参与实际心情结算，实际取最高仍由
/// `drain` 读取相同的 `control_global_recovery` 数据完成。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ControlGlobalRecoverySummary {
    pub effective_value: f64,
    pub effective_owner_count: usize,
    pub redundant_owner_count: usize,
    pub faction_recovery_value: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlSmileyProvider {
    pub name: String,
    #[serde(default)]
    pub elite: u8,
}

/// 中枢笑脸类回复：每名在岗提供者贡献固定值，可叠加。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlSmileyRecovery {
    pub per_provider: f64,
    #[serde(default)]
    pub providers: Vec<ControlSmileyProvider>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlFactionRecovery {
    pub id: String,
    pub providers: Vec<String>,
    pub members: Vec<String>,
    #[serde(default = "default_faction_recovery_per_member")]
    pub per_member: f64,
}

fn default_faction_recovery_per_member() -> f64 {
    0.05
}

/// 宿舍回复技能。`kind` ∈ {self, single, group, pool}。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DormRecoverySkill {
    pub name: String,
    #[serde(default)]
    pub elite: u8,
    pub kind: String,
    #[serde(default)]
    pub value: f64,
    /// 该技能在提供主效果的同时，额外给「同宿全员」的群回值（风笛/解脱等）。
    #[serde(default)]
    pub also_group: Option<f64>,
    /// 技能对自身的额外心情恢复（活泼/慵懒等）。
    #[serde(default)]
    pub self_delta: Option<f64>,
    /// 菲亚梅塔自律：自身固定回复且不吃任何外部来源。
    #[serde(default)]
    pub no_external: bool,
    #[serde(default)]
    pub skill: String,
    #[serde(default)]
    pub note: Option<String>,
}

impl DormRecoverySkill {
    pub fn is_self(&self) -> bool {
        self.kind == "self"
    }
    pub fn is_single(&self) -> bool {
        self.kind == "single"
    }
    pub fn is_group(&self) -> bool {
        self.kind == "group"
    }
    pub fn is_pool(&self) -> bool {
        self.kind == "pool"
    }
    /// 该干员是否为「宿管」（提供群回/单回，倾向最后回满）。
    pub fn is_manager(&self) -> bool {
        self.is_single()
            || self.is_group()
            || self.is_pool()
            || self.also_group.is_some_and(|v| v > 0.0)
    }
    /// 该宿舍技能是否按机制排除提供者自身（如赫拉格「挣脱」）。
    pub fn excludes_self(&self) -> bool {
        self.note
            .as_deref()
            .is_some_and(|n| n.contains("除自身以外"))
            || self.skill == "挣脱"
    }
    pub(super) fn provided_group_recovery(&self) -> Option<f64> {
        self.is_group().then_some(self.value)
    }
    pub(super) fn provided_also_group_recovery(&self) -> Option<f64> {
        self.also_group
    }
    pub(super) fn provided_single_recovery(&self) -> Option<f64> {
        self.is_single().then_some(self.value)
    }
    pub(super) fn provided_pool_recovery(&self) -> Option<f64> {
        self.is_pool().then_some(self.value)
    }
    pub(super) fn receives_external_recovery(&self) -> bool {
        !self.no_external
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MoodModel {
    pub mood_cap: f64,
    pub base_drain_per_hour: f64,
    pub full_control_reduction: f64,
    #[serde(default)]
    pub rest_threshold: f64,
    /// 设施键 → 当前进驻人数 → 减免值（仅 trade/factory）。
    pub facility_occupancy_reduction: HashMap<String, HashMap<String, f64>>,
    /// 宿舍等级字符串 → 基线回复（白字+满氛围绿字，干员技能之前）。
    pub dorm_recovery_by_level: HashMap<String, f64>,
    #[serde(default)]
    pub mood_clear_self: Vec<MoodClearEntry>,
    #[serde(default)]
    pub operator_mood_skills: Vec<OperatorMoodSkill>,
    #[serde(default)]
    pub control_global_recovery: Vec<ControlGlobalRecovery>,
    #[serde(default)]
    pub control_pair_recovery: Vec<ControlPairRecovery>,
    #[serde(default)]
    pub control_smiley_recovery: Option<ControlSmileyRecovery>,
    #[serde(default)]
    pub control_faction_recovery: Vec<ControlFactionRecovery>,
    #[serde(default)]
    pub dorm_recovery_skills: Vec<DormRecoverySkill>,
    #[serde(default)]
    pub simulation_catalog: Option<MoodSimulationCatalog>,
}

fn default_unlock_level_one() -> u32 {
    1
}

fn deserialize_f64_or_str<'de, D>(deserializer: D) -> std::result::Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Num(f64),
        Str(String),
    }
    let val = match NumOrStr::deserialize(deserializer)? {
        NumOrStr::Num(v) => v,
        NumOrStr::Str(s) => s.trim().parse::<f64>().map_err(serde::de::Error::custom)?,
    };
    if !val.is_finite() {
        return Err(serde::de::Error::custom("mood_model number must be finite"));
    }
    Ok(val)
}

fn deserialize_opt_f64_or_str<'de, D>(deserializer: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptNumOrStr {
        Num(f64),
        Str(String),
    }
    let opt = match Option::<OptNumOrStr>::deserialize(deserializer)? {
        None => None,
        Some(OptNumOrStr::Num(v)) => Some(v),
        Some(OptNumOrStr::Str(s)) => {
            Some(s.trim().parse::<f64>().map_err(serde::de::Error::custom)?)
        }
    };
    if let Some(v) = opt {
        if !v.is_finite() {
            return Err(serde::de::Error::custom("mood_model number must be finite"));
        }
    }
    Ok(opt)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum MoodSimCondArg {
    Text(String),
    List(Vec<String>),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoodSimCondition {
    pub name: String,
    #[serde(default)]
    pub args: Vec<MoodSimCondArg>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoodSimSkill {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(deserialize_with = "deserialize_f64_or_str")]
    pub value: f64,
    #[serde(default)]
    pub facility_types: Vec<String>,
    #[serde(default)]
    pub target_faction: Option<String>,
    #[serde(default)]
    pub condition: Option<MoodSimCondition>,
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default)]
    pub pool: bool,
    #[serde(default)]
    pub untranslated: bool,
    #[serde(default)]
    pub count_faction: Option<String>,
    #[serde(default)]
    pub template_id: String,
    #[serde(default)]
    pub max_group: Option<String>,
    #[serde(default)]
    pub spread_whitelist: bool,
    #[serde(default)]
    pub var_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_f64_or_str")]
    pub var_per: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64_or_str")]
    pub var_min: Option<f64>,
    #[serde(default)]
    pub basis: Option<String>,
    #[serde(default)]
    pub self_only: bool,
    #[serde(default)]
    pub boost_provider: Option<String>,
    #[serde(default)]
    pub boost_group: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoodSimEquip {
    #[serde(default)]
    pub unlock_elite: u8,
    #[serde(default = "default_unlock_level_one")]
    pub unlock_level: u32,
    #[serde(default)]
    pub replaces: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoodSimProducerHolder {
    pub name: String,
    #[serde(default)]
    pub elite: u8,
    #[serde(default = "default_unlock_level_one")]
    pub level: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoodSimProducer {
    pub id: String,
    pub var_name: String,
    #[serde(deserialize_with = "deserialize_f64_or_str")]
    pub value: f64,
    #[serde(default)]
    pub count: String,
    #[serde(default)]
    pub condition: String,
    #[serde(default)]
    pub skill: String,
    #[serde(default)]
    pub facility_types: Vec<String>,
    #[serde(default)]
    pub holders: Vec<MoodSimProducerHolder>,
}

/// Complete structured mood-simulation catalog loaded additively from `mood_model.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MoodSimulationCatalog {
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub known_operators: Vec<String>,
    #[serde(default)]
    pub factions: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub spread: Vec<String>,
    #[serde(default)]
    pub producers: Vec<MoodSimProducer>,
    #[serde(default)]
    pub skills: BTreeMap<String, MoodSimSkill>,
    #[serde(default)]
    pub operators: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub equips: BTreeMap<String, BTreeMap<String, MoodSimEquip>>,
}

impl MoodModel {
    pub(crate) fn control_pair_recovery_for_operator(
        &self,
        facility: FacilityKind,
        beneficiary: &str,
        room_ops: &[(String, u8)],
    ) -> f64 {
        if facility != FacilityKind::ControlCenter {
            return 0.0;
        }
        let refs: smallvec::SmallVec<[(&str, u8); 5]> = room_ops
            .iter()
            .map(|(name, elite)| (name.as_str(), *elite))
            .collect();
        self.control_pair_recovery_for_operator_refs(facility, beneficiary, &refs)
    }

    pub(crate) fn control_pair_recovery_terms_for_operator_refs<'a>(
        &'a self,
        facility: FacilityKind,
        beneficiary: &str,
        room_ops: &[(&str, u8)],
    ) -> smallvec::SmallVec<[f64; 4]> {
        if facility != FacilityKind::ControlCenter {
            return smallvec::SmallVec::new();
        }
        let mut active: HashMap<(&str, &str), &ControlPairRecovery> = HashMap::new();
        for entry in &self.control_pair_recovery {
            if (beneficiary != entry.source && beneficiary != entry.partner)
                || !room_ops
                    .iter()
                    .any(|(name, elite)| *name == entry.source && *elite >= entry.elite)
                || !room_ops.iter().any(|(name, _)| *name == entry.partner)
            {
                continue;
            }
            let key = (entry.source.as_str(), entry.partner.as_str());
            if active
                .get(&key)
                .is_none_or(|current| entry.elite > current.elite)
            {
                active.insert(key, entry);
            }
        }
        active.values().map(|entry| entry.value).collect()
    }

    pub(crate) fn control_pair_recovery_for_operator_refs(
        &self,
        facility: FacilityKind,
        beneficiary: &str,
        room_ops: &[(&str, u8)],
    ) -> f64 {
        let terms =
            self.control_pair_recovery_terms_for_operator_refs(facility, beneficiary, room_ops);
        conservative_nonneg_sum(terms.into_iter())
    }

    /// Actual uniform recovery in one facility, without occupancy or individual
    /// drain. Search consumes the same projection as settlement.
    pub(crate) fn control_uniform_recovery_for_facility(
        &self,
        facility: FacilityKind,
        control_operators: &[(String, u8)],
        human_fireworks: u32,
    ) -> f64 {
        let refs: smallvec::SmallVec<[(&str, u8); 5]> = control_operators
            .iter()
            .map(|(name, elite)| (name.as_str(), *elite))
            .collect();
        self.control_uniform_recovery_for_facility_refs(facility, &refs, human_fireworks)
    }

    pub(crate) fn try_control_uniform_recovery_terms_for_facility_refs(
        &self,
        facility: FacilityKind,
        control_operators: &[(&str, u8)],
        human_fireworks: u32,
    ) -> Result<[f64; 3]> {
        let global = match facility_key(facility) {
            None => 0.0,
            Some(key) => {
                let mut best = 0.0_f64;
                for entry in self
                    .control_global_recovery
                    .iter()
                    .filter(|entry| entry.covers.iter().any(|cover| cover == key))
                    .filter(|entry| {
                        control_operators
                            .iter()
                            .any(|&(name, elite)| name == entry.name && elite >= entry.elite)
                    })
                {
                    let value = control_global_recovery_value_refs(
                        entry,
                        control_operators,
                        human_fireworks,
                    );
                    if !value.is_finite() || value < 0.0 {
                        return Err(Error::msg(format!(
                            "non-finite control global recovery for {}",
                            entry.name
                        )));
                    }
                    best = best.max(value);
                }
                best
            }
        };
        let smiley = self.control_smiley_recovery_for_facility_refs(facility, control_operators);
        let faction = if facility == FacilityKind::ControlCenter {
            self.control_faction_recovery_value_refs(control_operators)
        } else {
            0.0
        };
        if !smiley.is_finite() || !faction.is_finite() {
            return Err(Error::msg("non-finite control uniform recovery component"));
        }
        Ok([global, smiley, faction])
    }

    pub(crate) fn control_uniform_recovery_for_facility_refs(
        &self,
        facility: FacilityKind,
        control_operators: &[(&str, u8)],
        human_fireworks: u32,
    ) -> f64 {
        match self.try_control_uniform_recovery_terms_for_facility_refs(
            facility,
            control_operators,
            human_fireworks,
        ) {
            Ok(terms) => conservative_nonneg_sum(terms.into_iter()),
            Err(_) => f64::NAN,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| Error::msg(format!("mood_model read {}: {e}", path.display())))?;
        Self::from_json(&raw)
    }

    pub fn from_json(raw: &str) -> Result<Self> {
        let model: MoodModel =
            serde_json::from_str(raw).map_err(|e| Error::msg(format!("mood_model parse: {e}")))?;
        model.validate()?;
        Ok(model)
    }

    pub(crate) fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let raw =
            std::str::from_utf8(bytes).map_err(|e| Error::msg(format!("mood_model utf8: {e}")))?;
        Self::from_json(raw)
    }

    pub fn load_default() -> Result<Self> {
        Self::load(&crate::skill_table::data_path("mood_model.json")?)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.mood_cap.is_finite() || self.mood_cap <= 0.0 {
            return Err(Error::msg("mood_model.mood_cap must be finite and > 0"));
        }
        if !self.base_drain_per_hour.is_finite() || self.base_drain_per_hour <= 0.0 {
            return Err(Error::msg(
                "mood_model.base_drain_per_hour must be finite and > 0",
            ));
        }
        if !self.full_control_reduction.is_finite() || self.full_control_reduction < 0.0 {
            return Err(Error::msg(
                "mood_model.full_control_reduction must be finite and >= 0",
            ));
        }
        if !self.rest_threshold.is_finite() || !(0.0..self.mood_cap).contains(&self.rest_threshold)
        {
            return Err(Error::msg(
                "mood_model.rest_threshold must be finite, >= 0 and < mood_cap",
            ));
        }
        for (facility, by_occupancy) in &self.facility_occupancy_reduction {
            if !is_valid_mood_facility_key(facility) {
                return Err(Error::msg(format!(
                    "mood_model.facility_occupancy_reduction: unknown facility {facility}"
                )));
            }
            for (occupancy, &value) in by_occupancy {
                if !parse_canonical_u8_key(occupancy).is_some_and(|n| (1..=3).contains(&n))
                    || !value.is_finite()
                    || value < 0.0
                {
                    return Err(Error::msg(format!(
                        "mood_model.facility_occupancy_reduction: invalid reduction for {facility}.{occupancy}"
                    )));
                }
            }
        }
        for (level, &value) in &self.dorm_recovery_by_level {
            if parse_canonical_u8_key(level).is_none() || !value.is_finite() || value < 0.0 {
                return Err(Error::msg(format!(
                    "mood_model.dorm_recovery_by_level: invalid recovery for level {level}"
                )));
            }
        }
        for entry in &self.mood_clear_self {
            if entry.name.trim().is_empty()
                || entry.elite > 2
                || !is_valid_mood_facility_key(&entry.facility)
                || !matches!(entry.scope.as_str(), "self" | "room" | "sui_only")
            {
                return Err(Error::msg(format!(
                    "mood_model.mood_clear_self: invalid entry for {}",
                    entry.name
                )));
            }
        }
        for entry in &self.operator_mood_skills {
            if entry.name.trim().is_empty()
                || entry.elite > 2
                || !is_valid_mood_facility_key(&entry.facility)
                || !matches!(entry.scope.as_str(), "self" | "room" | "room_others")
                || entry
                    .recipe
                    .as_deref()
                    .is_some_and(|recipe| !matches!(recipe, "gold" | "battle_record" | "originium"))
                || (entry.recipe.is_some() && entry.facility != "factory")
                || (entry.scope != "self"
                    && (entry.recipe.is_some() || entry.min_room_occupancy > 0 || entry.slot != 0))
                || !entry.drain_delta.is_finite()
            {
                return Err(Error::msg(format!(
                    "mood_model.operator_mood_skills: invalid entry for {}",
                    entry.name
                )));
            }
        }
        for entry in &self.dorm_recovery_skills {
            if entry.name.trim().is_empty()
                || entry.elite > 2
                || !matches!(entry.kind.as_str(), "self" | "single" | "group" | "pool")
                || !entry.value.is_finite()
                || entry.value < 0.0
                || entry.also_group.is_some_and(|v| !v.is_finite() || v < 0.0)
                || entry.self_delta.is_some_and(|v| !v.is_finite())
            {
                return Err(Error::msg(format!(
                    "mood_model.dorm_recovery_skills: invalid recovery entry for {}",
                    entry.name
                )));
            }
        }
        let mut pair_tiers = HashSet::new();
        let mut pair_terms = Vec::with_capacity(self.control_pair_recovery.len());
        for entry in &self.control_pair_recovery {
            if entry.source.trim().is_empty()
                || entry.partner.trim().is_empty()
                || entry.source == entry.partner
                || entry.source_buff_id.trim().is_empty()
                || entry.elite > 2
                || !entry.value.is_finite()
                || entry.value < 0.0
            {
                return Err(Error::msg(
                    "mood_model.control_pair_recovery: invalid entry",
                ));
            }
            if !pair_tiers.insert((&entry.source, &entry.partner, entry.elite)) {
                return Err(Error::msg(
                    "mood_model.control_pair_recovery: duplicate source/partner/elite",
                ));
            }
            pair_terms.push(entry.value);
        }
        let Some(pair_sum) = conservative_nonneg_upper_bound(&pair_terms) else {
            return Err(Error::msg(
                "mood_model.control_pair_recovery: non-finite total recovery",
            ));
        };
        if self.control_pair_recovery.len() != 2 {
            return Err(Error::msg(
                "mood_model.control_pair_recovery: expected exactly two mappings",
            ));
        }
        for (elite, value, source_buff_id) in [
            (0u8, 0.05_f64, "control_mp_cost_double[000]"),
            (2u8, 0.1_f64, "control_mp_cost_double[001]"),
        ] {
            let count = self
                .control_pair_recovery
                .iter()
                .filter(|entry| {
                    entry.source == "魔王"
                        && entry.partner == "阿米娅"
                        && entry.elite == elite
                        && entry.source_buff_id == source_buff_id
                        && (entry.value - value).abs() <= 1e-9
                })
                .count();
            if count != 1 {
                return Err(Error::msg(format!(
                    "mood_model.control_pair_recovery: missing or mismatched mapping for {source_buff_id}"
                )));
            }
        }
        let mut max_global = 0.0_f64;
        let mut global_recovery_names = HashSet::<&str>::new();
        for entry in &self.control_global_recovery {
            if !global_recovery_names.insert(entry.name.as_str()) {
                return Err(Error::msg(format!(
                    "mood_model.control_global_recovery: duplicate entry for {}",
                    entry.name
                )));
            }
            if entry.name.trim().is_empty()
                || entry.elite > 2
                || entry
                    .covers
                    .iter()
                    .any(|cover| !is_valid_mood_facility_key(cover))
                || entry
                    .bonus_when_control_contains
                    .as_deref()
                    .is_some_and(|name| name.trim().is_empty())
                || !entry.value.is_finite()
                || entry.value < 0.0
                || !entry.bonus_value.is_finite()
                || entry.bonus_value < 0.0
                || entry.human_fireworks_step == Some(0)
                || !entry.human_fireworks_bonus_per_step.is_finite()
                || entry.human_fireworks_bonus_per_step < 0.0
                || (entry.human_fireworks_step.is_none()
                    && entry.human_fireworks_bonus_per_step != 0.0)
            {
                return Err(Error::msg(format!(
                    "mood_model.control_global_recovery: invalid entry for {}",
                    entry.name
                )));
            }
            let combined = entry.max_value();
            if !combined.is_finite() {
                return Err(Error::msg(format!(
                    "mood_model.control_global_recovery: combined recovery overflow for {}",
                    entry.name
                )));
            }
            max_global = max_global.max(combined);
        }
        let mut faction_ids = HashSet::new();
        let mut faction_terms = Vec::with_capacity(self.control_faction_recovery.len());
        for entry in &self.control_faction_recovery {
            if entry.id.trim().is_empty() || !faction_ids.insert(entry.id.as_str()) {
                return Err(Error::msg(format!(
                    "mood_model.control_faction_recovery: invalid or duplicate group id {}",
                    entry.id
                )));
            }
            if !entry.per_member.is_finite() || entry.per_member < 0.0 {
                return Err(Error::msg(format!(
                    "mood_model.control_faction_recovery: invalid per_member for {}",
                    entry.id
                )));
            }
            let mut seen_providers = HashSet::new();
            for provider in &entry.providers {
                if provider.trim().is_empty() || !seen_providers.insert(provider.as_str()) {
                    return Err(Error::msg(format!(
                        "mood_model.control_faction_recovery: invalid or duplicate provider {provider} in {}",
                        entry.id
                    )));
                }
            }
            let mut seen_members = HashSet::new();
            for member in &entry.members {
                if member.trim().is_empty() || !seen_members.insert(member.as_str()) {
                    return Err(Error::msg(format!(
                        "mood_model.control_faction_recovery: invalid or duplicate member {member} in {}",
                        entry.id
                    )));
                }
            }
            let entry_max =
                (entry.providers.len() as f64) * (entry.members.len() as f64) * entry.per_member;
            if !entry_max.is_finite() {
                return Err(Error::msg(format!(
                    "mood_model.control_faction_recovery: recovery overflow for {}",
                    entry.id
                )));
            }
            faction_terms.push(entry_max);
        }
        let Some(max_faction) = conservative_nonneg_upper_bound(&faction_terms) else {
            return Err(Error::msg(
                "mood_model.control_faction_recovery: recovery overflow",
            ));
        };
        let rainbow = self
            .control_faction_recovery
            .iter()
            .find(|entry| entry.id == "rainbow_six")
            .ok_or_else(|| {
                Error::msg("mood_model.control_faction_recovery: missing rainbow_six")
            })?;
        let providers: HashSet<_> = rainbow.providers.iter().map(String::as_str).collect();
        let members: HashSet<_> = rainbow.members.iter().map(String::as_str).collect();
        if providers != HashSet::from(["灰烬", "战车", "闪击", "霜华"])
            || members
                != HashSet::from([
                    "灰烬",
                    "战车",
                    "闪击",
                    "霜华",
                    "艾拉",
                    "医生",
                    "双月",
                    "导火索",
                ])
            || providers.len() != rainbow.providers.len()
            || members.len() != rainbow.members.len()
            || (rainbow.per_member - 0.05).abs() > 1e-9
        {
            return Err(Error::msg(
                "mood_model.control_faction_recovery: rainbow_six contract mismatch",
            ));
        }
        let smiley = self
            .control_smiley_recovery
            .as_ref()
            .ok_or_else(|| Error::msg("mood_model.control_smiley_recovery: missing mapping"))?;
        if !smiley.per_provider.is_finite() || smiley.per_provider < 0.0 {
            return Err(Error::msg(
                "mood_model.control_smiley_recovery: invalid per_provider",
            ));
        }
        let mut smiley_providers = HashSet::new();
        for provider in &smiley.providers {
            if provider.name.trim().is_empty() || provider.elite > 2 {
                return Err(Error::msg(
                    "mood_model.control_smiley_recovery: invalid provider",
                ));
            }
            if provider.name == "三角初华" {
                return Err(Error::msg(
                    "mood_model.control_smiley_recovery: dorm recovery treated as control smiley",
                ));
            }
            if !smiley_providers.insert(provider.name.as_str()) {
                return Err(Error::msg(format!(
                    "mood_model.control_smiley_recovery: duplicate provider {}",
                    provider.name
                )));
            }
        }
        let max_smiley = smiley.per_provider * (smiley.providers.len() as f64);
        let max_control_uniform =
            conservative_nonneg_upper_bound(&[max_global, max_smiley, max_faction]).ok_or_else(
                || Error::msg("mood_model: combined control recovery exceeds finite range"),
            )?;
        if !max_smiley.is_finite() {
            return Err(Error::msg(
                "mood_model: combined control recovery exceeds finite range",
            ));
        }
        // 校验宿舍恢复组合上界有限性（基线 + 群回 + 单回 + pool + 同干员各 kind 自身/自回修正，以及与全局中枢之和）。
        // 提供侧（group / also_group / single / pool）与运行期共用同一规则，不排除 no_external 干员对外提供的加成。
        let max_dorm_base = max_finite_or_nan(self.dorm_recovery_by_level.values().copied());
        let max_dorm_group = max_finite_or_nan(self.dorm_recovery_skills.iter().flat_map(|s| {
            [
                s.provided_group_recovery().unwrap_or(0.0),
                s.provided_also_group_recovery().unwrap_or(0.0),
            ]
        }));
        let max_dorm_single = max_finite_or_nan(
            self.dorm_recovery_skills
                .iter()
                .filter_map(DormRecoverySkill::provided_single_recovery),
        );
        let max_dorm_pool = max_finite_or_nan(
            self.dorm_recovery_skills
                .iter()
                .filter_map(DormRecoverySkill::provided_pool_recovery),
        );
        let mut dorm_self_by_op: BTreeMap<&str, BTreeMap<&str, (f64, f64, f64)>> = BTreeMap::new();
        for s in self
            .dorm_recovery_skills
            .iter()
            .filter(|s| s.receives_external_recovery())
        {
            let self_val = if s.is_self() { s.value } else { 0.0 };
            let self_delta = s.self_delta.unwrap_or(0.0);
            let self_delta_pos = self_delta.max(0.0);
            let neg = (-self_delta).max(0.0);
            let by_kind = dorm_self_by_op.entry(s.name.as_str()).or_default();
            let entry = by_kind.entry(s.kind.as_str()).or_insert((0.0, 0.0, 0.0));
            entry.0 = entry.0.max(self_val);
            entry.1 = entry.1.max(self_delta_pos);
            entry.2 = entry.2.max(neg);
        }
        let mut max_dorm_self_neg = 0.0_f64;
        let mut max_dorm_recovery = conservative_nonneg_upper_bound(&[
            max_dorm_base,
            max_dorm_group,
            max_dorm_single,
            max_dorm_pool,
        ])
        .ok_or_else(|| Error::msg("mood_model: combined dorm recovery exceeds finite range"))?;
        for by_kind in dorm_self_by_op.values() {
            let mut op_pos_terms = Vec::with_capacity(by_kind.len() * 2);
            let mut op_neg_terms = Vec::with_capacity(by_kind.len());
            for &(self_val, self_delta_pos, neg) in by_kind.values() {
                if self_val > 0.0 {
                    op_pos_terms.push(self_val);
                }
                if self_delta_pos > 0.0 {
                    op_pos_terms.push(self_delta_pos);
                }
                if neg > 0.0 {
                    op_neg_terms.push(neg);
                }
            }
            let _op_pos = conservative_nonneg_upper_bound(&op_pos_terms).ok_or_else(|| {
                Error::msg("mood_model: per-operator dorm recovery exceeds finite range")
            })?;
            let op_neg = conservative_nonneg_upper_bound(&op_neg_terms).ok_or_else(|| {
                Error::msg("mood_model: per-operator dorm recovery exceeds finite range")
            })?;
            let mut combined_op_terms = Vec::with_capacity(4 + op_pos_terms.len());
            combined_op_terms.push(max_dorm_base);
            combined_op_terms.push(max_dorm_group);
            combined_op_terms.push(max_dorm_single);
            combined_op_terms.push(max_dorm_pool);
            combined_op_terms.extend_from_slice(&op_pos_terms);
            let combined_op =
                conservative_nonneg_upper_bound(&combined_op_terms).ok_or_else(|| {
                    Error::msg("mood_model: combined dorm recovery exceeds finite range")
                })?;
            if !(combined_op - op_neg).is_finite() {
                return Err(Error::msg(
                    "mood_model: combined dorm recovery exceeds finite range",
                ));
            }
            let mut combined_with_control_terms = combined_op_terms;
            combined_with_control_terms.push(max_control_uniform);
            if conservative_nonneg_upper_bound(&combined_with_control_terms).is_none() {
                return Err(Error::msg(
                    "mood_model: combined dorm recovery exceeds finite range",
                ));
            }
            max_dorm_recovery = max_dorm_recovery.max(combined_op);
            max_dorm_self_neg = max_dorm_self_neg.max(op_neg);
        }
        if !(max_dorm_base - max_dorm_self_neg).is_finite()
            || !(max_dorm_recovery - max_dorm_self_neg).is_finite()
            || conservative_nonneg_upper_bound(&[max_dorm_recovery, max_control_uniform]).is_none()
        {
            return Err(Error::msg(
                "mood_model: combined dorm recovery exceeds finite range",
            ));
        }
        // 按实际可消费设施校验工作消耗组合上界有限性。
        for facility in MODELED_WORK_FACILITIES {
            let max_occ_reduction = self
                .facility_occupancy_reduction
                .get(facility)
                .map_or(0.0_f64, |by_occ| {
                    max_finite_or_nan(by_occ.values().copied())
                });
            let max_global_fac = max_finite_or_nan(
                self.control_global_recovery
                    .iter()
                    .filter(|entry| entry.covers.iter().any(|cover| cover == facility))
                    .map(ControlGlobalRecovery::max_value),
            );
            let max_smiley_fac = if facility == "control"
                || (facility != "recycle"
                    && self
                        .control_global_recovery
                        .iter()
                        .any(|entry| entry.spread_smiley))
            {
                max_smiley
            } else {
                0.0
            };
            let max_faction_fac = if facility == "control" {
                max_faction
            } else {
                0.0
            };
            let uniform_fac =
                conservative_nonneg_upper_bound(&[max_global_fac, max_smiley_fac, max_faction_fac])
                    .ok_or_else(|| {
                        Error::msg(format!(
                            "mood_model: combined work drain exceeds finite range for {facility}"
                        ))
                    })?;
            let pair_fac = if facility == "control" { pair_sum } else { 0.0 };

            let mut self_by_op: BTreeMap<&str, BTreeMap<u8, (f64, f64)>> = BTreeMap::new();
            let mut room_by_peer: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
            for skill in self
                .operator_mood_skills
                .iter()
                .filter(|s| s.facility == facility)
            {
                let pos = skill.drain_delta.max(0.0);
                let neg = (-skill.drain_delta).max(0.0);
                if skill.scope == "self" {
                    let by_slot = self_by_op.entry(skill.name.as_str()).or_default();
                    let entry = by_slot.entry(skill.slot).or_insert((0.0, 0.0));
                    entry.0 = entry.0.max(pos);
                    entry.1 = entry.1.max(neg);
                } else {
                    let entry = room_by_peer
                        .entry(skill.name.as_str())
                        .or_insert((0.0, 0.0));
                    entry.0 = entry.0.max(pos);
                    entry.1 = entry.1.max(neg);
                }
            }
            let room_pos_terms: Vec<f64> = room_by_peer.values().map(|(pos, _)| *pos).collect();
            let room_neg_terms: Vec<f64> = room_by_peer.values().map(|(_, neg)| *neg).collect();
            let max_room_pos =
                conservative_nonneg_upper_bound(&room_pos_terms).ok_or_else(|| {
                    Error::msg(format!(
                        "mood_model: combined work drain exceeds finite range for {facility}"
                    ))
                })?;
            let max_room_neg =
                conservative_nonneg_upper_bound(&room_neg_terms).ok_or_else(|| {
                    Error::msg(format!(
                        "mood_model: combined work drain exceeds finite range for {facility}"
                    ))
                })?;
            let mut max_self_pos = 0.0_f64;
            let mut max_self_neg = 0.0_f64;
            for by_slot in self_by_op.values() {
                let op_pos_terms: Vec<f64> = by_slot.values().map(|(pos, _)| *pos).collect();
                let op_neg_terms: Vec<f64> = by_slot.values().map(|(_, neg)| *neg).collect();
                let op_pos = conservative_nonneg_upper_bound(&op_pos_terms).ok_or_else(|| {
                    Error::msg(format!(
                        "mood_model: self drain skills exceed finite range for {facility}"
                    ))
                })?;
                let op_neg = conservative_nonneg_upper_bound(&op_neg_terms).ok_or_else(|| {
                    Error::msg(format!(
                        "mood_model: self drain skills exceed finite range for {facility}"
                    ))
                })?;
                let mut flat_pos_terms =
                    Vec::with_capacity(1 + op_pos_terms.len() + room_pos_terms.len());
                flat_pos_terms.push(self.base_drain_per_hour);
                flat_pos_terms.extend_from_slice(&op_pos_terms);
                flat_pos_terms.extend_from_slice(&room_pos_terms);
                let flat_pos =
                    conservative_nonneg_upper_bound(&flat_pos_terms).ok_or_else(|| {
                        Error::msg(format!(
                            "mood_model: combined work drain exceeds finite range for {facility}"
                        ))
                    })?;
                let mut flat_neg_terms = Vec::with_capacity(
                    5 + pair_terms.len() + op_neg_terms.len() + room_neg_terms.len(),
                );
                flat_neg_terms.push(self.full_control_reduction);
                flat_neg_terms.push(max_occ_reduction);
                flat_neg_terms.push(max_global_fac);
                flat_neg_terms.push(max_smiley_fac);
                flat_neg_terms.push(max_faction_fac);
                if facility == "control" {
                    flat_neg_terms.extend_from_slice(&pair_terms);
                }
                flat_neg_terms.extend_from_slice(&op_neg_terms);
                flat_neg_terms.extend_from_slice(&room_neg_terms);
                let flat_neg =
                    conservative_nonneg_upper_bound(&flat_neg_terms).ok_or_else(|| {
                        Error::msg(format!(
                            "mood_model: combined work drain exceeds finite range for {facility}"
                        ))
                    })?;
                if !(flat_pos - flat_neg).is_finite() {
                    return Err(Error::msg(format!(
                        "mood_model: combined work drain exceeds finite range for {facility}"
                    )));
                }
                max_self_pos = max_self_pos.max(op_pos);
                max_self_neg = max_self_neg.max(op_neg);
            }
            let max_pos = conservative_nonneg_upper_bound(&[
                self.base_drain_per_hour,
                max_self_pos,
                max_room_pos,
            ])
            .ok_or_else(|| {
                Error::msg(format!(
                    "mood_model: combined work drain exceeds finite range for {facility}"
                ))
            })?;
            let max_neg = conservative_nonneg_upper_bound(&[
                self.full_control_reduction,
                max_occ_reduction,
                uniform_fac,
                pair_fac,
                max_self_neg,
                max_room_neg,
            ])
            .ok_or_else(|| {
                Error::msg(format!(
                    "mood_model: combined work drain exceeds finite range for {facility}"
                ))
            })?;
            if !(max_pos - max_neg).is_finite() {
                return Err(Error::msg(format!(
                    "mood_model: combined work drain exceeds finite range for {facility}"
                )));
            }
        }
        let witness = ["灰烬", "战车", "闪击", "医生", "双月"].map(|name| (name.to_string(), 0));
        if (self.control_faction_recovery_value(&witness) - 0.75).abs() > 1e-9
            || self
                .control_smiley_recovery_value(&[("三角初华".to_string(), 2)])
                .abs()
                > 1e-9
            || self
                .control_smiley_recovery_for_facility(
                    FacilityKind::Dormitory,
                    &[("玛恩纳".to_string(), 2), ("临光".to_string(), 0)],
                )
                .abs()
                > 1e-9
        {
            return Err(Error::msg(
                "mood_model: provider/member or target scope witness failed",
            ));
        }
        if let Some(sim) = &self.simulation_catalog {
            if sim.known_operators.is_empty() || sim.skills.is_empty() {
                return Err(Error::msg(
                    "mood_model.simulation_catalog must not be empty when provided",
                ));
            }
            for (sid, skill) in &sim.skills {
                if !skill.value.is_finite()
                    || skill.var_per.is_some_and(|v| !v.is_finite())
                    || skill.var_min.is_some_and(|v| !v.is_finite())
                {
                    return Err(Error::msg(format!(
                        "mood_model.simulation_catalog.skills.{sid} contains non-finite numeric value"
                    )));
                }
            }
            for producer in &sim.producers {
                if !producer.value.is_finite() {
                    return Err(Error::msg(format!(
                        "mood_model.simulation_catalog.producers.{} contains non-finite value",
                        producer.id
                    )));
                }
            }
            for (op_name, skill_ids) in &sim.operators {
                for sid in skill_ids {
                    if !sim.skills.contains_key(sid) {
                        return Err(Error::msg(format!(
                            "mood_model.simulation_catalog.operators.{op_name} references missing skill '{sid}'"
                        )));
                    }
                }
            }
            for (op_name, eq_map) in &sim.equips {
                let op_sids: HashSet<&str> = sim
                    .operators
                    .get(op_name)
                    .map(|list| list.iter().map(String::as_str).collect())
                    .unwrap_or_default();
                let op_bases: HashSet<&str> = op_sids
                    .iter()
                    .map(|id| id.split('#').next().unwrap_or(*id))
                    .collect();
                let mut replace_edges: HashMap<&str, Vec<&str>> = HashMap::new();
                for (sid, eq) in eq_map {
                    if !sim.skills.contains_key(sid) {
                        return Err(Error::msg(format!(
                            "mood_model.simulation_catalog.equips.{op_name} references missing skill '{sid}'"
                        )));
                    }
                    if !op_sids.contains(sid.as_str()) {
                        return Err(Error::msg(format!(
                            "mood_model.simulation_catalog.equips.{op_name} references unassigned skill '{sid}'"
                        )));
                    }
                    if let Some(rep) = &eq.replaces {
                        let sid_base = sid.split('#').next().unwrap_or(sid.as_str());
                        let rep_base = rep.split('#').next().unwrap_or(rep.as_str());
                        if !op_sids.contains(rep.as_str()) && !op_bases.contains(rep_base) {
                            return Err(Error::msg(format!(
                                "mood_model.simulation_catalog.equips.{op_name}.{sid} replaces missing operator skill '{rep}'"
                            )));
                        }
                        if rep == sid || rep_base == sid_base {
                            return Err(Error::msg(format!(
                                "mood_model.simulation_catalog.equips.{op_name}.{sid} has self-referential replaces '{rep}'"
                            )));
                        }
                        replace_edges.entry(sid_base).or_default().push(rep_base);
                    }
                }
                let mut visit_state: HashMap<&str, u8> = HashMap::new();
                for &start in replace_edges.keys() {
                    if visit_state.contains_key(start) {
                        continue;
                    }
                    let mut stack: Vec<(&str, usize)> = vec![(start, 0)];
                    visit_state.insert(start, 1);
                    while let Some((node, idx)) = stack.last_mut() {
                        let next_opt = replace_edges
                            .get(*node)
                            .and_then(|neighbors| neighbors.get(*idx).copied());
                        if let Some(next_node) = next_opt {
                            *idx += 1;
                            match visit_state.get(next_node).copied() {
                                Some(1) => {
                                    return Err(Error::msg(format!(
                                        "mood_model.simulation_catalog.equips.{op_name} contains cyclic replaces chain involving '{next_node}'"
                                    )));
                                }
                                Some(_) => {}
                                None => {
                                    visit_state.insert(next_node, 1);
                                    stack.push((next_node, 0));
                                }
                            }
                        } else {
                            visit_state.insert(*node, 2);
                            stack.pop();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// 从满心情工作到休息阈值之间可消耗的心情值。
    pub fn workable_mood(&self) -> f64 {
        self.mood_cap - self.rest_threshold
    }

    pub fn control_global_recovery_summary(
        &self,
        control_operators: &[(String, u8)],
    ) -> ControlGlobalRecoverySummary {
        self.control_global_recovery_summary_with_fireworks(control_operators, 0)
    }

    pub(crate) fn control_global_recovery_summary_with_fireworks(
        &self,
        control_operators: &[(String, u8)],
        human_fireworks: u32,
    ) -> ControlGlobalRecoverySummary {
        let active: Vec<_> = self
            .control_global_recovery
            .iter()
            .filter(|entry| {
                control_operators
                    .iter()
                    .any(|(name, elite)| name == &entry.name && *elite >= entry.elite)
            })
            .collect();
        let effective_value =
            max_finite_or_nan(active.iter().map(|entry| {
                control_global_recovery_value(entry, control_operators, human_fireworks)
            }));
        let effective_owner_count = active
            .iter()
            .filter(|entry| {
                (control_global_recovery_value(entry, control_operators, human_fireworks)
                    - effective_value)
                    .abs()
                    < f64::EPSILON
            })
            .count();
        ControlGlobalRecoverySummary {
            effective_value,
            effective_owner_count,
            // Equal maximum sources settle as tied winners, but represent
            // duplicate control filler ownership for the same recovery fact.
            redundant_owner_count: active.len().saturating_sub(1),
            faction_recovery_value: self.control_faction_recovery_value(control_operators),
        }
    }

    /// The facility-wide recovery family admits at most one active owner per
    /// control-center state. Other mood sources remain independently additive.
    pub fn control_global_recovery_has_conflict(&self, control_operators: &[(String, u8)]) -> bool {
        let refs: smallvec::SmallVec<[(&str, u8); 5]> = control_operators
            .iter()
            .map(|(name, elite)| (name.as_str(), *elite))
            .collect();
        self.control_global_recovery_has_conflict_refs(&refs)
    }

    pub(crate) fn control_global_recovery_has_conflict_refs(
        &self,
        control_operators: &[(&str, u8)],
    ) -> bool {
        let mut active_count = 0usize;
        for entry in &self.control_global_recovery {
            if control_operators
                .iter()
                .any(|&(name, elite)| name == entry.name && elite >= entry.elite)
            {
                active_count += 1;
                if active_count > 1 {
                    return true;
                }
            }
        }
        false
    }

    pub fn control_faction_recovery_value(&self, control_operators: &[(String, u8)]) -> f64 {
        let refs: smallvec::SmallVec<[(&str, u8); 5]> = control_operators
            .iter()
            .map(|(name, elite)| (name.as_str(), *elite))
            .collect();
        self.control_faction_recovery_value_refs(&refs)
    }

    pub(crate) fn control_faction_recovery_value_refs(
        &self,
        control_operators: &[(&str, u8)],
    ) -> f64 {
        self.control_faction_recovery
            .iter()
            .map(|entry| {
                let providers = entry
                    .providers
                    .iter()
                    .filter(|name| control_operators.iter().any(|&(active, _)| active == *name))
                    .count();
                let members = entry
                    .members
                    .iter()
                    .filter(|name| control_operators.iter().any(|&(active, _)| active == *name))
                    .count();
                providers as f64 * members as f64 * entry.per_member
            })
            .sum()
    }

    pub fn control_smiley_recovery_value(&self, control_operators: &[(String, u8)]) -> f64 {
        self.control_smiley_recovery_for_facility(FacilityKind::ControlCenter, control_operators)
    }

    pub fn control_smiley_recovery_for_facility(
        &self,
        facility: FacilityKind,
        control_operators: &[(String, u8)],
    ) -> f64 {
        let refs: smallvec::SmallVec<[(&str, u8); 5]> = control_operators
            .iter()
            .map(|(name, elite)| (name.as_str(), *elite))
            .collect();
        self.control_smiley_recovery_for_facility_refs(facility, &refs)
    }

    pub(crate) fn control_smiley_recovery_for_facility_refs(
        &self,
        facility: FacilityKind,
        control_operators: &[(&str, u8)],
    ) -> f64 {
        let Some(smiley) = &self.control_smiley_recovery else {
            return 0.0;
        };
        let active_providers = smiley.providers.iter().filter(|provider| {
            control_operators
                .iter()
                .any(|&(name, elite)| name == provider.name && elite >= provider.elite)
        });
        if facility == FacilityKind::ControlCenter {
            let provider_count = active_providers.count();
            return if provider_count == 0 {
                0.0
            } else {
                smiley.per_provider * provider_count as f64
            };
        }
        if !matches!(
            facility,
            FacilityKind::PowerPlant
                | FacilityKind::Factory
                | FacilityKind::TradePost
                | FacilityKind::Office
                | FacilityKind::MeetingRoom
        ) {
            return 0.0;
        }
        let spread = self.control_global_recovery.iter().any(|entry| {
            entry.spread_smiley
                && control_operators
                    .iter()
                    .any(|&(name, elite)| name == entry.name && elite >= entry.elite)
        });
        if !spread {
            return 0.0;
        }
        let spread_count = active_providers
            .filter(|provider| is_control_smiley_spread_eligible(&provider.name))
            .count();
        smiley.per_provider * spread_count as f64
    }

    /// 当前进驻人数减免（仅 trade/factory；1/2/3 人对应 0/0.05/0.1）。
    pub fn occupancy_reduction(&self, facility: FacilityKind, occupancy: usize) -> f64 {
        let Some(key) = facility_key(facility) else {
            return 0.0;
        };
        self.facility_occupancy_reduction
            .get(key)
            .and_then(|by_occupancy| by_occupancy.get(&occupancy.min(3).to_string()))
            .copied()
            .unwrap_or(0.0)
    }

    /// 宿舍基线回复（按等级查表；越界取最近端点）。
    pub fn dorm_base_recovery(&self, level: u8) -> f64 {
        if let Some(v) = self.dorm_recovery_by_level.get(&level.to_string()) {
            return *v;
        }
        // 越界：取表中最大等级或最小等级的值。
        let mut entries: Vec<(u8, f64)> = self
            .dorm_recovery_by_level
            .iter()
            .filter_map(|(k, v)| parse_canonical_u8_key(k).map(|lv| (lv, *v)))
            .collect();
        entries.sort_by_key(|(lv, _)| *lv);
        match entries.first() {
            None => 0.0,
            Some(&(min_lv, min_v)) => {
                if level <= min_lv {
                    min_v
                } else {
                    entries.last().map(|(_, v)| *v).unwrap_or(min_v)
                }
            }
        }
    }

    /// 自身消耗技能按 slot 取最高已解锁档，不同 slot 同时保留。
    pub fn operator_self_skills(
        &self,
        name: &str,
        facility: FacilityKind,
        op_elite: u8,
    ) -> Vec<&OperatorMoodSkill> {
        let Some(key) = facility_key(facility) else {
            return Vec::new();
        };
        let mut slots: HashMap<u8, &OperatorMoodSkill> = HashMap::new();
        for skill in self.operator_mood_skills.iter().filter(|s| {
            s.name == name && s.facility == key && s.elite <= op_elite && s.scope == "self"
        }) {
            if slots
                .get(&skill.slot)
                .is_none_or(|current| skill.elite >= current.elite)
            {
                slots.insert(skill.slot, skill);
            }
        }
        let mut skills: Vec<_> = slots.into_values().collect();
        skills.sort_by_key(|skill| skill.slot);
        skills
    }

    /// 干员在某设施提供给「同设施全员」的消耗修正（黍/火哨/巫恋）。
    pub fn operator_room_skill(
        &self,
        name: &str,
        facility: FacilityKind,
        op_elite: u8,
    ) -> Option<&OperatorMoodSkill> {
        let key = facility_key(facility)?;
        self.operator_mood_skills
            .iter()
            .filter(|s| s.name == name && s.facility == key && s.elite <= op_elite)
            .filter(|s| s.scope == "room" || s.scope == "room_others")
            .max_by_key(|s| s.elite)
    }

    /// 干员在宿舍同时生效的回复技能。
    ///
    /// 按「单回 (`single`)」与「非单回 (`non_single`，含自回/群回/pool)」两条替换链分别选取
    /// `elite ≤ op_elite` 的最高阶段；同阶段重复项取数值较高者。
    /// 这样能同时保留波登可/小满的群回与单回，同时让杜林的「嗜睡」覆盖「慵懒」、
    /// 赫拉格的「挣脱」覆盖「超脱」并被「解脱」覆盖。
    pub fn dorm_skills(&self, name: &str, op_elite: u8) -> Vec<&DormRecoverySkill> {
        let mut best: HashMap<&str, &DormRecoverySkill> = HashMap::new();
        for skill in self
            .dorm_recovery_skills
            .iter()
            .filter(|s| s.name == name && s.elite <= op_elite)
        {
            let chain_key = if skill.is_single() {
                "single"
            } else {
                "non_single"
            };
            let replace = best
                .get(chain_key)
                .is_none_or(|current| (skill.elite, skill.value) > (current.elite, current.value));
            if replace {
                best.insert(chain_key, skill);
            }
        }
        let mut skills: Vec<_> = best.into_values().collect();
        skills.sort_by(|a, b| a.kind.cmp(&b.kind));
        skills
    }
}

fn control_global_recovery_value(
    entry: &ControlGlobalRecovery,
    control_operators: &[(String, u8)],
    human_fireworks: u32,
) -> f64 {
    let bonus_active = entry
        .bonus_when_control_contains
        .as_ref()
        .is_some_and(|name| {
            control_operators
                .iter()
                .any(|(operator, _)| operator == name)
        });
    entry.value
        + if bonus_active { entry.bonus_value } else { 0.0 }
        + entry.human_fireworks_bonus(human_fireworks)
}

fn control_global_recovery_value_refs(
    entry: &ControlGlobalRecovery,
    control_operators: &[(&str, u8)],
    human_fireworks: u32,
) -> f64 {
    let bonus_active = entry
        .bonus_when_control_contains
        .as_deref()
        .is_some_and(|name| {
            control_operators
                .iter()
                .any(|&(operator, _)| operator == name)
        });
    entry.value
        + if bonus_active { entry.bonus_value } else { 0.0 }
        + entry.human_fireworks_bonus(human_fireworks)
}

static DEFAULT_MOOD_MODEL: OnceLock<MoodModel> = OnceLock::new();

pub(crate) fn is_default_mood_model_initialized() -> bool {
    DEFAULT_MOOD_MODEL.get().is_some()
}

pub(crate) fn publish_default_mood_model_locked(model: MoodModel) -> Result<()> {
    DEFAULT_MOOD_MODEL
        .set(model)
        .map_err(|_| Error::msg("default mood model already initialized"))
}

pub fn default_mood_model() -> Result<&'static MoodModel> {
    if let Some(model) = DEFAULT_MOOD_MODEL.get() {
        return Ok(model);
    }
    let _guard = crate::runtime::lock_registry_init();
    if let Some(model) = DEFAULT_MOOD_MODEL.get() {
        return Ok(model);
    }
    let model = MoodModel::load_default()?;
    let fp = crate::runtime::canonical_mood_fingerprint(&model);
    if DEFAULT_MOOD_MODEL.set(model).is_ok() {
        crate::runtime::record_published_mood_fingerprint_locked(fp);
    }
    Ok(DEFAULT_MOOD_MODEL
        .get()
        .expect("default mood model initialized under registry lock"))
}

pub(crate) fn resolve_mood_model<'a>(explicit: Option<&'a MoodModel>) -> Result<&'a MoodModel> {
    match explicit {
        Some(model) => Ok(model),
        None => default_mood_model(),
    }
}

/// Fixed roster admission: full control occupancy and the operator's own
/// modeled skills only. Actual combinations are diagnosed without re-admission.
pub(crate) fn control_roster_fits(
    model: &MoodModel,
    name: &str,
    elite: u8,
    initial_mood: f64,
    hours: f64,
) -> Result<bool> {
    let room_ops = vec![(name.to_string(), elite)];
    let drain = drain::try_operator_net_drain(
        model,
        &DrainInputs {
            name,
            elite,
            facility: FacilityKind::ControlCenter,
            room_ops: &room_ops,
            full_control: true,
            control_ops: &[],
            recipe: None,
        },
    )?;
    eta::try_fits_work_budget(model, initial_mood.min(model.mood_cap), drain, hours)
}

/// 自动排班的初始工作候选试算。空姓名只表达计划满房人数，不提供同房技能。
pub(crate) fn auto_roster_room_fits(
    model: &MoodModel,
    blueprint: &crate::layout::BaseBlueprint,
    room: &crate::layout::RoomBlueprint,
    instances: &crate::instances::OperatorInstances,
    name: &str,
    progress: crate::roster::OperatorProgress,
    hours: f64,
) -> Result<bool> {
    let mut room_ops = vec![(name.to_string(), progress.elite)];
    room_ops.resize(room.operator_capacity(), (String::new(), 0));
    let recipe = match &room.product {
        Some(crate::layout::RoomProduct::Factory { recipe }) => Some(match recipe {
            crate::types::RecipeKind::Gold => "gold",
            crate::types::RecipeKind::BattleRecord => "battle_record",
            crate::types::RecipeKind::Originium => "originium",
            crate::types::RecipeKind::All => "all",
        }),
        _ => None,
    };
    let sui = instances
        .tags_for(name, crate::tier::PromotionTier::from_progress(progress))
        .iter()
        .any(|tag| tag == "cc.g.sui");
    let drain = drain::try_operator_net_drain_with_sui(
        model,
        &DrainInputs {
            name,
            elite: progress.elite,
            facility: room.kind,
            room_ops: &room_ops,
            full_control: blueprint.rooms.iter().any(|room| {
                room.kind == FacilityKind::ControlCenter && room.operator_capacity() >= 5
            }),
            control_ops: &[],
            recipe,
        },
        sui,
    )?;
    eta::try_fits_work_budget(model, model.mood_cap, drain, hours)
}
