//! 请求内叶搜索结果 memo：搜索可观察输入精确相等才复用成功报告。
//!
//! 仅当前线程的最外层 scope 拥有状态；独立于 perf 开关，也不向 Rayon 工作线程传播。
//! 键和 intern ID 只在产生它们的 scope 内有效。编码错误由调用方退回原搜索，
//! 不应把诊断错误变成搜索失败。报告保存内存 Clone，保留响应序列化会省略的字段。

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use serde::Serialize;

use crate::error::Result;
use crate::global_resource::{
    GlobalInjectManifest, GlobalResourceKey, GlobalResourcePool, TradeTaggedCountScope,
};
use crate::layout::{FacilityKind, LayoutContext, TAG_DURIN, TAG_RHINE};
use crate::mood::{
    ControlFactionRecovery, ControlGlobalRecovery, ControlPairRecovery, ControlSmileyRecovery,
    DormRecoverySkill, MoodClearEntry, MoodModel, OperatorMoodSkill,
};
use crate::pool::{ManuPool, TradePool};
use crate::skill_table::SkillTable;
use crate::trade::input::{TradeOperatorRef, TradeOrderKind, TradeSearchOrderMode};
use crate::trade::TradeOperator;
use crate::types::{Action, AtomScope, CompiledAtom, Condition, EffectAtom, RecipeKind, Selector};

use super::exact_key::encode;
use super::trade_allocation::{TradeAllocationRequest, TradeAllocationResult};
use super::{
    ManuSearchOptions, ManuSearchReport, SearchTripleFilter, TradeHitFilterId, TradeSearchOptions,
    TradeSearchReport,
};

thread_local! {
    static SEARCH_MEMO: RefCell<Option<MemoState>> = const { RefCell::new(None) };
}

/// 最外层 guard 释放请求状态；内层 guard 只借用既有 scope。
///
/// guard 绑定创建线程，须保活到请求完成（包括所有内层搜索返回）。
#[must_use = "保活 guard 到请求结束，才能复用请求内搜索 memo"]
pub struct SearchMemoScopeGuard {
    previous: Option<MemoState>,
    owns_scope: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

/// 强制压入请求级全新 scope，并在退出（含 unwind）时恢复外层既有 scope。
pub fn start_search_memo_scope() -> SearchMemoScopeGuard {
    let previous = SEARCH_MEMO.with(|memo| memo.borrow_mut().replace(MemoState::default()));
    SearchMemoScopeGuard {
        previous,
        owns_scope: true,
        _thread_bound: PhantomData,
    }
}

/// 为当前线程确保一个请求 scope；嵌套调用不会替换或清空既有 memo。
pub fn ensure_search_memo_scope() -> SearchMemoScopeGuard {
    let owns_scope = SEARCH_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.is_some() {
            false
        } else {
            *memo = Some(MemoState::default());
            true
        }
    });
    SearchMemoScopeGuard {
        previous: None,
        owns_scope,
        _thread_bound: PhantomData,
    }
}

impl Drop for SearchMemoScopeGuard {
    fn drop(&mut self) {
        if self.owns_scope {
            let previous = self.previous.take();
            SEARCH_MEMO.with(|memo| {
                *memo.borrow_mut() = previous;
            });
        }
    }
}

#[derive(Default)]
struct MemoState {
    trade: HashMap<Vec<u8>, TradeSearchReport>,
    trade_allocation: HashMap<Vec<u8>, TradeAllocationResult>,
    manufacture: HashMap<Vec<u8>, ManuSearchReport>,
    atoms: ExactIntern<[CompiledAtom]>,
    mood_models: ExactIntern<MoodModel>,
}

/// 保活所有首次见到的 Arc，防止指针复用，也让 Arc::make_mut 分配新实例。
/// bytes 的 HashMap 以完整 Vec 相等判定，不用摘要或原类型 PartialEq 代替。
struct ExactIntern<T: ?Sized> {
    instances: HashMap<(usize, usize), Retained<T>>,
    bytes: HashMap<Vec<u8>, usize>,
}

struct Retained<T: ?Sized> {
    _value: Arc<T>,
    id: usize,
}

impl<T: ?Sized> Default for ExactIntern<T> {
    fn default() -> Self {
        Self {
            instances: HashMap::new(),
            bytes: HashMap::new(),
        }
    }
}

impl<T: ?Sized> ExactIntern<T> {
    fn intern(
        &mut self,
        value: &Arc<T>,
        pointer: (usize, usize),
        encode_value: impl FnOnce(&T) -> Result<Vec<u8>>,
    ) -> Result<usize> {
        if let Some(retained) = self.instances.get(&pointer) {
            return Ok(retained.id);
        }
        let bytes = encode_value(value.as_ref())?;
        let next_id = self.bytes.len();
        let id = *self.bytes.entry(bytes).or_insert(next_id);
        self.instances.insert(
            pointer,
            Retained {
                _value: Arc::clone(value),
                id,
            },
        );
        Ok(id)
    }
}

pub(crate) fn encode_deterministic_layout(layout: &LayoutContext) -> Result<Vec<u8>> {
    encode(&DeterministicLayoutKey::from_layout(layout))
}

pub(crate) fn encode_deterministic_mood_model(model: &MoodModel) -> Result<Vec<u8>> {
    encode(&DeterministicMoodModelKey::from_model(model))
}

impl MemoState {
    fn atoms_id(&mut self, atoms: &Arc<[CompiledAtom]>) -> Result<usize> {
        // 空切片的地址可能相同；胖指针长度也是实例身份的一部分。
        let pointer = (
            Arc::as_ptr(atoms) as *const CompiledAtom as usize,
            atoms.len(),
        );
        self.atoms.intern(atoms, pointer, encode)
    }

    fn mood_model_id(&mut self, model: &Arc<MoodModel>) -> Result<usize> {
        let pointer = (Arc::as_ptr(model) as usize, 0);
        self.mood_models
            .intern(model, pointer, encode_deterministic_mood_model)
    }
}

#[derive(Serialize)]
struct DeterministicMoodModelKey<'a> {
    mood_cap: f64,
    base_drain_per_hour: f64,
    full_control_reduction: f64,
    rest_threshold: f64,
    facility_occupancy_reduction: BTreeMap<&'a str, BTreeMap<&'a str, f64>>,
    dorm_recovery_by_level: BTreeMap<&'a str, f64>,
    mood_clear_self: &'a [MoodClearEntry],
    operator_mood_skills: &'a [OperatorMoodSkill],
    // Serialize the full recovery records, including fireworks step and increment.
    control_global_recovery: &'a [ControlGlobalRecovery],
    control_pair_recovery: &'a [ControlPairRecovery],
    control_smiley_recovery: Option<&'a ControlSmileyRecovery>,
    control_faction_recovery: &'a [ControlFactionRecovery],
    dorm_recovery_skills: &'a [DormRecoverySkill],
}

impl<'a> DeterministicMoodModelKey<'a> {
    fn from_model(model: &'a MoodModel) -> Self {
        let MoodModel {
            mood_cap,
            base_drain_per_hour,
            full_control_reduction,
            rest_threshold,
            facility_occupancy_reduction,
            dorm_recovery_by_level,
            mood_clear_self,
            operator_mood_skills,
            control_global_recovery,
            control_pair_recovery,
            control_smiley_recovery,
            control_faction_recovery,
            dorm_recovery_skills,
            simulation_catalog: _,
        } = model;
        Self {
            mood_cap: *mood_cap,
            base_drain_per_hour: *base_drain_per_hour,
            full_control_reduction: *full_control_reduction,
            rest_threshold: *rest_threshold,
            facility_occupancy_reduction: facility_occupancy_reduction
                .iter()
                .map(|(facility, by_occ)| {
                    (
                        facility.as_str(),
                        by_occ.iter().map(|(occ, v)| (occ.as_str(), *v)).collect(),
                    )
                })
                .collect(),
            dorm_recovery_by_level: dorm_recovery_by_level
                .iter()
                .map(|(level, v)| (level.as_str(), *v))
                .collect(),
            mood_clear_self,
            operator_mood_skills,
            control_global_recovery,
            control_pair_recovery,
            control_smiley_recovery: control_smiley_recovery.as_ref(),
            control_faction_recovery,
            dorm_recovery_skills,
        }
    }
}

#[derive(Serialize)]
struct DeterministicLayoutKey<'a> {
    auto_rotation: bool,
    work_hours: Option<f64>,
    meeting_max_level: u8,
    dorm_level_sum: u16,
    manu_recipe_kinds: u8,
    elite_facility_count: u8,
    sui_facility_count: u8,
    sui_non_dorm_operator_count: u8,
    dorm_occupant_count: u8,
    trade_station_count: u8,
    power_station_count: u8,
    manufacture_station_count: u8,
    global: &'a crate::global_resource::GlobalResourcePool,
    global_inject: &'a crate::global_resource::GlobalInjectManifest,
    power_workforce: Vec<&'a str>,
    control_workforce: &'a [String],
    control_operators: &'a [(String, u8)],
    control_buffs: &'a [(String, String)],
    drone_cap: u32,
    platform_count_in_power: u8,
    rhine_life_in_base: u8,
    durin_in_base: u8,
    gold_manu_line_count: u32,
    trade_gold_line_sources: &'a [(String, u32, bool)],
    facility_level_sum_excl_meeting: u16,
    training_assist: &'a [String],
    other_power_has_platform: bool,
    other_platform_in_power: bool,
    other_laterano_in_power: bool,
    base_workforce: Vec<&'a str>,
    base_tagged_members: BTreeMap<&'a str, BTreeSet<&'a str>>,
    trade_workforce: Vec<&'a str>,
    manu_workforce: Vec<&'a str>,
    trade_tagged_count_sum: BTreeMap<&'a str, u8>,
    trade_stations_tagged_gte: BTreeMap<&'a str, u8>,
    manu_tagged_count_sum: BTreeMap<&'a str, u8>,
    training_room_level: u8,
    office_hire_spd_pct: f64,
    control_office_hire_spd_pct: f64,
    control_meeting_speed_pct: f64,
    office_room_count: u8,
    meeting_room_count: u8,
}

impl<'a> DeterministicLayoutKey<'a> {
    fn sorted_strs(values: &'a [String]) -> Vec<&'a str> {
        let mut out: Vec<&'a str> = values.iter().map(String::as_str).collect();
        out.sort_unstable();
        out
    }

    fn from_layout(layout: &'a LayoutContext) -> Self {
        let LayoutContext {
            auto_rotation,
            work_hours,
            meeting_max_level,
            dorm_level_sum,
            manu_recipe_kinds,
            elite_facility_count,
            sui_facility_count,
            sui_non_dorm_operator_count,
            dorm_occupant_count,
            trade_station_count,
            power_station_count,
            manufacture_station_count,
            global,
            global_inject,
            power_workforce,
            control_workforce,
            control_operators,
            control_buffs,
            drone_cap,
            platform_count_in_power,
            rhine_life_in_base,
            durin_in_base,
            gold_manu_line_count,
            trade_gold_line_sources,
            facility_level_sum_excl_meeting,
            training_assist,
            other_power_has_platform,
            other_platform_in_power,
            other_laterano_in_power,
            base_workforce,
            base_tagged_members,
            trade_workforce,
            manu_workforce,
            trade_tagged_count_sum,
            trade_stations_tagged_gte,
            manu_tagged_count_sum,
            training_room_level,
            office_hire_spd_pct,
            control_office_hire_spd_pct,
            control_meeting_speed_pct,
            office_room_count,
            meeting_room_count,
        } = layout;
        Self {
            auto_rotation: *auto_rotation,
            work_hours: *work_hours,
            meeting_max_level: *meeting_max_level,
            dorm_level_sum: *dorm_level_sum,
            manu_recipe_kinds: *manu_recipe_kinds,
            elite_facility_count: *elite_facility_count,
            sui_facility_count: *sui_facility_count,
            sui_non_dorm_operator_count: *sui_non_dorm_operator_count,
            dorm_occupant_count: *dorm_occupant_count,
            trade_station_count: *trade_station_count,
            power_station_count: *power_station_count,
            manufacture_station_count: *manufacture_station_count,
            global,
            global_inject,
            power_workforce: Self::sorted_strs(power_workforce),
            control_workforce,
            control_operators,
            control_buffs,
            drone_cap: *drone_cap,
            platform_count_in_power: *platform_count_in_power,
            rhine_life_in_base: *rhine_life_in_base,
            durin_in_base: *durin_in_base,
            gold_manu_line_count: *gold_manu_line_count,
            trade_gold_line_sources,
            facility_level_sum_excl_meeting: *facility_level_sum_excl_meeting,
            training_assist,
            other_power_has_platform: *other_power_has_platform,
            other_platform_in_power: *other_platform_in_power,
            other_laterano_in_power: *other_laterano_in_power,
            base_workforce: Self::sorted_strs(base_workforce),
            base_tagged_members: base_tagged_members
                .iter()
                .map(|(tag, names)| (tag.as_str(), names.iter().map(String::as_str).collect()))
                .collect(),
            trade_workforce: Self::sorted_strs(trade_workforce),
            manu_workforce: Self::sorted_strs(manu_workforce),
            trade_tagged_count_sum: trade_tagged_count_sum
                .iter()
                .map(|(k, v)| (k.as_str(), *v))
                .collect(),
            trade_stations_tagged_gte: trade_stations_tagged_gte
                .iter()
                .map(|(k, v)| (k.as_str(), *v))
                .collect(),
            manu_tagged_count_sum: manu_tagged_count_sum
                .iter()
                .map(|(k, v)| (k.as_str(), *v))
                .collect(),
            training_room_level: *training_room_level,
            office_hire_spd_pct: *office_hire_spd_pct,
            control_office_hire_spd_pct: *control_office_hire_spd_pct,
            control_meeting_speed_pct: *control_meeting_speed_pct,
            office_room_count: *office_room_count,
            meeting_room_count: *meeting_room_count,
        }
    }
}

struct TradeGlobalInjectKey<'a> {
    inject: &'a GlobalInjectManifest,
    active_producers: Vec<&'a String>,
}

impl Serialize for TradeGlobalInjectKey<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let inject = self.inject;
        (
            inject.trade_by_family(),
            inject.trade_tagged(),
            inject.karlan_precision(),
            &self.active_producers,
        )
            .serialize(serializer)
    }
}

#[derive(Default)]
struct TradeScalarReads {
    meeting_max_level: bool,
    dorm_level_sum: bool,
    manu_recipe_kinds: bool,
    elite_facility_count: bool,
    sui_facility_count: bool,
    sui_non_dorm_operator_count: bool,
    dorm_occupant_count: bool,
    trade_station_count: bool,
    power_station_count: bool,
    platform_count_in_power: bool,
    drone_cap: bool,
    rhine_life_in_base: bool,
    facility_level_sum_excl_meeting: bool,
    training_room_level: bool,
    other_power_has_platform: bool,
    other_platform_in_power: bool,
    other_laterano_in_power: bool,
    momentum: bool,
}

impl TradeScalarReads {
    fn collect(&mut self, atom: &EffectAtom, global_keys: &mut BTreeSet<GlobalResourceKey>) {
        match &atom.condition {
            Some(Condition::NoPlatformInOtherPower {}) => self.other_power_has_platform = true,
            Some(Condition::OtherPlatformInPower {}) => self.other_platform_in_power = true,
            Some(Condition::OtherLateranoInPower {}) => self.other_laterano_in_power = true,
            Some(
                Condition::ExternalMomentumGteField {} | Condition::FieldMomentumGtExternal {},
            ) => {
                self.momentum = true;
            }
            Some(Condition::PlatformCountGte { .. }) => self.platform_count_in_power = true,
            _ => {}
        }
        match &atom.selector {
            Some(Selector::MeetingMaxLevel) => self.meeting_max_level = true,
            Some(Selector::DormLevelSum) => self.dorm_level_sum = true,
            Some(Selector::ManuRecipeKinds) => self.manu_recipe_kinds = true,
            Some(Selector::EliteFacilityCount) => self.elite_facility_count = true,
            Some(Selector::SuiFacilityCount | Selector::CappedSuiFacilityCount { .. }) => {
                self.sui_facility_count = true;
            }
            Some(
                Selector::SuiNonDormOperatorCount | Selector::CappedSuiNonDormOperatorCount { .. },
            ) => {
                self.sui_non_dorm_operator_count = true;
            }
            Some(Selector::DormOccupantCount) => self.dorm_occupant_count = true,
            Some(Selector::TradeStationCount) => self.trade_station_count = true,
            Some(Selector::PowerStationCount) => {
                self.power_station_count = true;
                global_keys.insert(GlobalResourceKey::VirtualPower);
            }
            Some(Selector::PlatformCountInPower) => self.platform_count_in_power = true,
            Some(Selector::DroneCap) => self.drone_cap = true,
            Some(Selector::RhineLifeInBase) => self.rhine_life_in_base = true,
            Some(Selector::FacilityLevelSumExclMeeting) => {
                self.facility_level_sum_excl_meeting = true;
            }
            Some(Selector::TrainingRoomLevel) => self.training_room_level = true,
            _ => {}
        }
    }

    fn project(&self, layout: &LayoutContext) -> BTreeMap<&'static str, u64> {
        let mut scalars = BTreeMap::new();
        if self.meeting_max_level {
            scalars.insert("meeting_max_level", u64::from(layout.meeting_max_level));
        }
        if self.dorm_level_sum {
            scalars.insert("dorm_level_sum", u64::from(layout.dorm_level_sum));
        }
        if self.manu_recipe_kinds {
            scalars.insert("manu_recipe_kinds", u64::from(layout.manu_recipe_kinds));
        }
        if self.elite_facility_count {
            scalars.insert(
                "elite_facility_count",
                u64::from(layout.elite_facility_count),
            );
        }
        if self.sui_facility_count {
            scalars.insert("sui_facility_count", u64::from(layout.sui_facility_count));
        }
        if self.sui_non_dorm_operator_count {
            scalars.insert(
                "sui_non_dorm_operator_count",
                u64::from(layout.sui_non_dorm_operator_count),
            );
        }
        if self.dorm_occupant_count {
            scalars.insert("dorm_occupant_count", u64::from(layout.dorm_occupant_count));
        }
        if self.trade_station_count {
            scalars.insert("trade_station_count", u64::from(layout.trade_station_count));
        }
        if self.power_station_count {
            scalars.insert("power_station_count", u64::from(layout.power_station_count));
        }
        if self.platform_count_in_power {
            scalars.insert(
                "platform_count_in_power",
                u64::from(layout.platform_count_in_power),
            );
        }
        if self.drone_cap {
            scalars.insert("drone_cap", u64::from(layout.drone_cap));
        }
        if self.rhine_life_in_base {
            scalars.insert("rhine_life_in_base", u64::from(layout.rhine_life_in_base));
        }
        if self.facility_level_sum_excl_meeting {
            scalars.insert(
                "facility_level_sum_excl_meeting",
                u64::from(layout.facility_level_sum_excl_meeting.min(64)),
            );
        }
        if self.training_room_level {
            scalars.insert("training_room_level", u64::from(layout.training_room_level));
        }
        if self.other_power_has_platform {
            scalars.insert(
                "other_power_has_platform",
                u64::from(layout.other_power_has_platform),
            );
        }
        if self.other_platform_in_power {
            scalars.insert(
                "other_platform_in_power",
                u64::from(layout.other_platform_in_power),
            );
        }
        if self.other_laterano_in_power {
            scalars.insert(
                "other_laterano_in_power",
                u64::from(layout.other_laterano_in_power),
            );
        }
        if self.momentum {
            scalars.insert(
                "external_momentum_gte_field",
                u64::from(layout.external_momentum() >= layout.field_momentum()),
            );
        }
        scalars
    }
}

#[derive(Default)]
struct TradeLayoutReads {
    candidate_buff_ids: BTreeSet<String>,
    base_names: BTreeSet<String>,
    power_names: BTreeSet<String>,
    manu_names: BTreeSet<String>,
    trade_names: BTreeSet<String>,
    training_names: BTreeSet<String>,
    base_tags: BTreeSet<String>,
    trade_tags: BTreeSet<String>,
    manu_tags: BTreeSet<String>,
    trade_qualified_keys: BTreeSet<String>,
    durin_names: BTreeSet<String>,
    global_producer_names: BTreeSet<String>,
    gold_yield_names: BTreeSet<String>,
    tag_to_candidates: HashMap<String, Vec<String>>,
    global_keys: BTreeSet<GlobalResourceKey>,
    scalars: TradeScalarReads,
    reads_virtual_gold_lines: bool,
    has_gold_line_producer: bool,
    has_durin_line_skill: bool,
    has_gold_flow_pair: bool,
}

fn collect_state_reads(keys: &mut BTreeSet<GlobalResourceKey>, atom: &EffectAtom) {
    let key = match &atom.action {
        Action::StateConsumeToEff { key, .. }
        | Action::AddLimitFromState { key, .. }
        | Action::MoodDrainPerStateStep { key, .. } => key,
        Action::StateConvert { from, .. } => from,
        _ => return,
    };
    keys.extend(GlobalResourceKey::parse(key));
}

fn project_global(
    global: &GlobalResourcePool,
    keys: &BTreeSet<GlobalResourceKey>,
) -> Vec<(GlobalResourceKey, f64)> {
    global
        .iter()
        .filter(|(key, _)| keys.contains(key))
        .collect()
}

impl TradeLayoutReads {
    fn new(pool: &TradePool, table: &SkillTable, override_op: Option<&TradeOperator>) -> Self {
        let mut reads = Self {
            has_gold_flow_pair: pool.entry("鸿雪").is_some() && pool.entry("图耶").is_some(),
            ..Self::default()
        };
        let operators = pool
            .entries
            .iter()
            .map(|entry| entry.as_trade_operator_ref_with_mask(None))
            .chain(override_op.map(TradeOperator::as_ref));
        for TradeOperatorRef {
            name,
            buff_ids,
            tags,
            compiled_atoms,
            ..
        } in operators
        {
            reads.candidate_buff_ids.extend(buff_ids.iter().cloned());
            for tag in tags {
                if tag == TAG_DURIN {
                    reads.durin_names.insert(name.to_owned());
                }
                reads
                    .tag_to_candidates
                    .entry(tag.clone())
                    .or_default()
                    .push(name.to_owned());
            }
            if crate::trade::gold_flow::reads_virtual_lines(buff_ids) {
                reads.reads_virtual_gold_lines = true;
            }
            if crate::trade::gold_flow::virtual_line_yield(buff_ids, 4, 4) > 0 {
                reads.has_gold_line_producer = true;
                reads.gold_yield_names.insert(name.to_owned());
            }
            if buff_ids.iter().any(|id| id == "trade_ord_line_durin[010]") {
                reads.has_durin_line_skill = true;
            }
            // Match the interpreter's fallback for operators without prepared atoms.
            let fallback = (compiled_atoms.is_empty() && !buff_ids.is_empty())
                .then(|| table.compile_operator_atoms(buff_ids));
            for compiled in fallback.as_deref().unwrap_or(compiled_atoms) {
                if compiled.atom.scope == AtomScope::Global
                    && matches!(compiled.atom.action, Action::StateProduce { .. })
                {
                    reads.global_producer_names.insert(name.to_owned());
                }
                collect_state_reads(&mut reads.global_keys, &compiled.atom);
                reads
                    .scalars
                    .collect(&compiled.atom, &mut reads.global_keys);
                match &compiled.atom.condition {
                    Some(Condition::OperatorInBase { name }) => {
                        reads.base_names.insert(name.clone());
                    }
                    Some(Condition::OperatorInPower { name }) => {
                        reads.power_names.insert(name.clone());
                    }
                    Some(Condition::OperatorInManufacture { name }) => {
                        reads.manu_names.insert(name.clone());
                    }
                    Some(Condition::OperatorInTrade { name }) => {
                        reads.trade_names.insert(name.clone());
                    }
                    Some(Condition::OperatorInTraining { name }) => {
                        reads.training_names.insert(name.clone());
                    }
                    _ => {}
                }
                match &compiled.atom.selector {
                    Some(Selector::TaggedCountInBase { tag }) => {
                        reads.base_tags.insert(tag.clone());
                    }
                    Some(Selector::TaggedCountInTradeSum { tag }) => {
                        reads.trade_tags.insert(tag.clone());
                    }
                    Some(Selector::TradeStationsWithTaggedGte { tag, min }) => {
                        reads
                            .trade_qualified_keys
                            .insert(crate::layout::trade_station_tagged_gte_key(tag, *min));
                    }
                    Some(Selector::TaggedCountInManuSum { tag }) => {
                        reads.manu_tags.insert(tag.clone());
                    }
                    _ => {}
                }
            }
        }
        reads
    }
}

/// safe_reduction：严格只编码 `reads` 与当前订单实际可观察的布局状态。
///
/// 精确性证明：
/// - `auto_rotation` 控制候选投影开关与工时校验路径；`has_work_hours` 仅在 `auto_rotation`
///   为真时由 `evaluation_hours` 检验是否缺失（成功报告中的所有效率/单位产出均不读取 `shift_hours`）。
/// - `scalars` 仅编码池中原子实际读取的设施级标量与条件布尔；
/// - `global` 仅保留池原子实际读取的状态键，`VirtualGoldLines` 仅在金单且存在 `spd&gold` 时编入；
/// - `gold_manu_line_count` / `durin_in_base` / `trade_gold_line_sources` 仅在金单且存在对应读取时编入，
///   源石订单完全忽略金单产线与杜林计数；
/// - `trade_workforce` / `trade_tagged_count_sum` / `trade_stations_tagged_gte` 仅投影被条件、
///   动态标签注入或候选投影实际读取到的成员与标签键。
#[derive(Serialize)]
struct TradeLayoutKey<'a> {
    auto_rotation: bool,
    has_work_hours: bool,
    scalars: BTreeMap<&'static str, u64>,
    global: Vec<(GlobalResourceKey, f64)>,
    global_inject: TradeGlobalInjectKey<'a>,
    durin_in_base: Option<u8>,
    gold_manu_line_count: Option<u32>,
    trade_gold_line_sources: &'a [(String, u32, bool)],
    trade_workforce: BTreeSet<&'a str>,
    trade_tagged_count_sum: BTreeMap<&'a str, u8>,
    trade_stations_tagged_gte: BTreeMap<&'a str, u8>,
    base_workforce: BTreeSet<&'a str>,
    power_workforce: BTreeSet<&'a str>,
    manu_workforce: BTreeSet<&'a str>,
    training_assist: BTreeSet<&'a str>,
    base_tagged_members: BTreeMap<&'a str, usize>,
    manu_tagged_count_sum: BTreeMap<&'a str, u8>,
}

impl<'a> TradeLayoutKey<'a> {
    fn new(
        layout: &'a LayoutContext,
        reads: &TradeLayoutReads,
        order_kind: TradeOrderKind,
    ) -> Self {
        let project_workforce = |workforce: &'a [String], names: &BTreeSet<String>| {
            workforce
                .iter()
                .filter(|name| names.contains(*name))
                .map(String::as_str)
                .collect()
        };
        let is_gold = order_kind.is_gold();
        let needs_virtual_gold = is_gold && reads.reads_virtual_gold_lines;
        let has_scaled_durin_source = !layout.auto_rotation
            && needs_virtual_gold
            && !reads.durin_names.is_empty()
            && layout
                .trade_gold_line_sources
                .iter()
                .any(|&(_, _, durin_scaled)| durin_scaled);
        let needs_durin = is_gold && (reads.has_durin_line_skill || has_scaled_durin_source);
        // Candidate projection checks whether a Durin is already seated before
        // adding virtual gold lines, even without an OperatorInBase condition.
        let count_candidate_durin =
            is_gold && !layout.auto_rotation && layout.durin_in_base < 4 && needs_durin;
        // The gold shortcut resolver reads the registered segment predicates.
        // Keep candidate-owned IDs as well, including any must-include override.
        let active_producers = if is_gold {
            let registry = crate::trade::segment::get_trade_registry_cache();
            layout
                .global_inject
                .active_source_buff_set()
                .iter()
                .filter(|id| {
                    registry.is_none_or(|registry| {
                        registry.segments.required_source_buffs().contains(*id)
                            || reads.candidate_buff_ids.contains(*id)
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut observed_trade_tags: BTreeSet<&str> =
            reads.trade_tags.iter().map(String::as_str).collect();
        let mut observed_qualified_keys: BTreeSet<String> = reads.trade_qualified_keys.clone();
        for rule in layout.global_inject.trade_tagged() {
            match rule.count_scope {
                TradeTaggedCountScope::AllTradeRooms => {
                    observed_trade_tags.insert(rule.target_tag.as_str());
                }
                TradeTaggedCountScope::QualifiedTradeRooms { min } if !layout.auto_rotation => {
                    observed_qualified_keys.insert(crate::layout::trade_station_tagged_gte_key(
                        &rule.target_tag,
                        min,
                    ));
                }
                _ => {}
            }
        }

        let mut observed_trade_names: BTreeSet<&str> =
            reads.trade_names.iter().map(String::as_str).collect();
        if !layout.auto_rotation {
            observed_trade_names.extend(reads.global_producer_names.iter().map(String::as_str));
            if needs_virtual_gold {
                observed_trade_names.extend(reads.gold_yield_names.iter().map(String::as_str));
            }
            for tag in &observed_trade_tags {
                if let Some(names) = reads.tag_to_candidates.get(*tag) {
                    observed_trade_names.extend(names.iter().map(String::as_str));
                }
            }
        }

        let global = layout
            .global
            .iter()
            .filter(|(key, _)| {
                reads.global_keys.contains(key)
                    || (needs_virtual_gold && *key == GlobalResourceKey::VirtualGoldLines)
            })
            .collect();

        let reads_gold_lines = is_gold
            && (reads.has_gold_line_producer
                || reads.reads_virtual_gold_lines
                || reads.has_gold_flow_pair);

        Self {
            auto_rotation: layout.auto_rotation,
            has_work_hours: layout.auto_rotation && layout.work_hours.is_some(),
            scalars: reads.scalars.project(layout),
            global,
            global_inject: TradeGlobalInjectKey {
                inject: &layout.global_inject,
                active_producers,
            },
            durin_in_base: needs_durin.then_some(layout.durin_in_base.min(4)),
            gold_manu_line_count: reads_gold_lines.then_some(layout.gold_manu_line_count),
            trade_gold_line_sources: if needs_virtual_gold {
                &layout.trade_gold_line_sources
            } else {
                &[]
            },
            trade_workforce: layout
                .trade_workforce
                .iter()
                .filter(|name| observed_trade_names.contains(name.as_str()))
                .map(String::as_str)
                .collect(),
            trade_tagged_count_sum: layout
                .trade_tagged_count_sum
                .iter()
                .filter(|(tag, count)| observed_trade_tags.contains(tag.as_str()) && **count != 0)
                .map(|(tag, &count)| (tag.as_str(), count))
                .collect(),
            trade_stations_tagged_gte: layout
                .trade_stations_tagged_gte
                .iter()
                .filter(|(key, count)| observed_qualified_keys.contains(*key) && **count != 0)
                .map(|(key, &count)| (key.as_str(), count))
                .collect(),
            base_workforce: layout
                .base_workforce
                .iter()
                .filter(|name| {
                    reads.base_names.contains(*name)
                        || (count_candidate_durin && reads.durin_names.contains(*name))
                })
                .map(String::as_str)
                .collect(),
            power_workforce: project_workforce(&layout.power_workforce, &reads.power_names),
            manu_workforce: project_workforce(&layout.manu_workforce, &reads.manu_names),
            training_assist: project_workforce(&layout.training_assist, &reads.training_names),
            base_tagged_members: layout
                .base_tagged_members
                .iter()
                .filter(|(tag, members)| reads.base_tags.contains(*tag) && !members.is_empty())
                .map(|(tag, members)| (tag.as_str(), members.len()))
                .collect(),
            manu_tagged_count_sum: layout
                .manu_tagged_count_sum
                .iter()
                .filter(|(tag, count)| reads.manu_tags.contains(*tag) && **count != 0)
                .map(|(tag, &count)| (tag.as_str(), count))
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct ProgressKey {
    elite: u8,
    level: u32,
    rarity: u8,
}

impl From<crate::roster::OperatorProgress> for ProgressKey {
    fn from(progress: crate::roster::OperatorProgress) -> Self {
        Self {
            elite: progress.elite,
            level: progress.level,
            rarity: progress.rarity,
        }
    }
}

#[derive(Serialize)]
struct TradeEntryKey<'a> {
    name: &'a str,
    elite: u8,
    progress: ProgressKey,
    buff_ids: &'a [String],
    tags: &'a [String],
    compiled_atoms: usize,
    flat_eff_hint: f64,
    is_mechanic: bool,
    tier: crate::layout::tier::OperatorTier,
}

#[derive(Serialize)]
struct TradeOperatorKey<'a> {
    name: &'a str,
    elite: u8,
    buff_ids: &'a [String],
    tags: &'a [String],
    compiled_atoms: usize,
}

impl<'a> TradeOperatorKey<'a> {
    fn new(operator: &'a TradeOperator, memo: &mut MemoState) -> Result<Self> {
        Ok(Self {
            name: &operator.name,
            elite: operator.elite,
            buff_ids: &operator.buff_ids,
            tags: &operator.tags,
            compiled_atoms: memo.atoms_id(&operator.compiled_atoms)?,
        })
    }
}

#[derive(Serialize)]
struct TradeOptionsKey<'a> {
    trade_level: u8,
    operator_capacity: usize,
    mood: f64,
    top_k: usize,
    gold_production_lines: u32,
    layout: TradeLayoutKey<'a>,
    order_mode: TradeSearchOrderMode,
    full_pool: bool,
    perception_rosemary_credit: bool,
}

#[derive(Serialize)]
struct TradeFilterKey<'a> {
    must_include_name: Option<&'a str>,
    must_include_names: &'a [String],
    must_operator_override: Option<TradeOperatorKey<'a>>,
    hit_filter: Option<TradeHitFilterId>,
    forbidden_pairs: &'a [(String, String)],
}

#[derive(Serialize)]
struct TradeKey<'a> {
    table_identity: u64,
    pool: Vec<TradeEntryKey<'a>>,
    options: TradeOptionsKey<'a>,
    order_kind: TradeOrderKind,
    filter: TradeFilterKey<'a>,
}

/// 完整贸易叶键；无 scope 时不编码。
pub(crate) fn trade_key(
    pool: &TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
    order_kind: TradeOrderKind,
    filter: &SearchTripleFilter,
) -> Result<Option<Vec<u8>>> {
    SEARCH_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        let Some(memo) = memo.as_mut() else {
            return Ok(None);
        };
        let reads = TradeLayoutReads::new(pool, table, filter.must_operator_override.as_ref());
        let pool = pool
            .entries
            .iter()
            .map(|entry| {
                Ok(TradeEntryKey {
                    name: &entry.name,
                    elite: entry.elite,
                    progress: entry.progress.into(),
                    buff_ids: &entry.buff_ids,
                    tags: &entry.tags,
                    compiled_atoms: memo.atoms_id(&entry.compiled_atoms)?,
                    flat_eff_hint: entry.flat_eff_hint,
                    is_mechanic: entry.is_mechanic,
                    tier: entry.tier,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let must_operator_override = filter
            .must_operator_override
            .as_ref()
            .map(|operator| TradeOperatorKey::new(operator, memo))
            .transpose()?;
        // pool.skipped 只用于建池诊断，不参与任何叶搜索或成功 report 字段。
        encode(&TradeKey {
            table_identity: table.identity(),
            pool,
            options: TradeOptionsKey {
                trade_level: options.trade_level,
                operator_capacity: options.operator_capacity,
                mood: options.mood,
                top_k: options.top_k,
                gold_production_lines: options.gold_production_lines,
                layout: TradeLayoutKey::new(&options.layout, &reads, order_kind),
                order_mode: options.order_mode,
                full_pool: options.full_pool,
                perception_rosemary_credit: options.perception_rosemary_credit,
            },
            order_kind,
            filter: TradeFilterKey {
                must_include_name: filter.must_include_name.as_deref(),
                must_include_names: &filter.must_include_names,
                must_operator_override,
                hit_filter: filter.hit_filter,
                forbidden_pairs: &filter.forbidden_pairs,
            },
        })
        .map(Some)
    })
}

const TAG_ABYSSAL: &str = "cc.g.abyssal";
const MANU_SOURCE_BUFFS: [&str; 2] = ["control_mp_aegir2[010]", "control_mp_aegir2[000]"];

#[derive(Default)]
struct ManuLayoutReads<'a> {
    base_names: BTreeSet<&'a str>,
    power_names: BTreeSet<&'a str>,
    trade_names: BTreeSet<&'a str>,
    training_names: BTreeSet<&'a str>,
    base_tags: BTreeSet<String>,
    global_keys: BTreeSet<GlobalResourceKey>,
    rhine_count: bool,
    mood_gap: bool,
}

impl<'a> ManuLayoutReads<'a> {
    fn collect(
        &mut self,
        atom: &'a EffectAtom,
        layout: &LayoutContext,
        scalars: &mut BTreeMap<&'static str, u64>,
    ) {
        collect_state_reads(&mut self.global_keys, atom);
        let condition = match &atom.condition {
            Some(Condition::OperatorInBase { name }) => {
                self.base_names.insert(name);
                None
            }
            Some(Condition::OperatorInPower { name }) => {
                self.power_names.insert(name);
                None
            }
            Some(Condition::OperatorInTrade { name }) => {
                self.trade_names.insert(name);
                None
            }
            Some(Condition::OperatorInTraining { name }) => {
                self.training_names.insert(name);
                None
            }
            Some(Condition::OwnerMoodGapAbove { .. }) => {
                self.mood_gap = true;
                None
            }
            Some(Condition::NoPlatformInOtherPower {}) => Some((
                "other_power_has_platform",
                u64::from(layout.other_power_has_platform),
            )),
            Some(Condition::OtherPlatformInPower {}) => Some((
                "other_platform_in_power",
                u64::from(layout.other_platform_in_power),
            )),
            Some(Condition::OtherLateranoInPower {}) => Some((
                "other_laterano_in_power",
                u64::from(layout.other_laterano_in_power),
            )),
            Some(
                Condition::ExternalMomentumGteField {} | Condition::FieldMomentumGtExternal {},
            ) => Some((
                "external_momentum_gte_field",
                u64::from(layout.external_momentum() >= layout.field_momentum()),
            )),
            _ => None,
        };
        scalars.extend(condition);
        let selector = match &atom.selector {
            Some(Selector::MeetingMaxLevel) => {
                ("meeting_max_level", u64::from(layout.meeting_max_level))
            }
            Some(Selector::DormLevelSum) => ("dorm_level_sum", u64::from(layout.dorm_level_sum)),
            Some(Selector::ManuRecipeKinds) => {
                ("manu_recipe_kinds", u64::from(layout.manu_recipe_kinds))
            }
            Some(Selector::EliteFacilityCount) => (
                "elite_facility_count",
                u64::from(layout.elite_facility_count),
            ),
            Some(Selector::SuiFacilityCount | Selector::CappedSuiFacilityCount { .. }) => {
                ("sui_facility_count", u64::from(layout.sui_facility_count))
            }
            Some(
                Selector::SuiNonDormOperatorCount | Selector::CappedSuiNonDormOperatorCount { .. },
            ) => (
                "sui_non_dorm_operator_count",
                u64::from(layout.sui_non_dorm_operator_count),
            ),
            Some(Selector::DormOccupantCount) => {
                ("dorm_occupant_count", u64::from(layout.dorm_occupant_count))
            }
            Some(Selector::TradeStationCount) => {
                ("trade_station_count", u64::from(layout.trade_station_count))
            }
            Some(Selector::PowerStationCount) => (
                "effective_power_station_count",
                u64::from(layout.effective_power_station_count()),
            ),
            Some(Selector::PlatformCountInPower) => (
                "platform_count_in_power",
                u64::from(layout.platform_count_in_power),
            ),
            Some(Selector::DroneCap) => ("drone_cap", u64::from(layout.drone_cap)),
            Some(Selector::FacilityLevelSumExclMeeting) => (
                "facility_level_sum_excl_meeting",
                u64::from(layout.facility_level_sum_excl_meeting.min(64)),
            ),
            Some(Selector::TrainingRoomLevel) => {
                ("training_room_level", u64::from(layout.training_room_level))
            }
            Some(Selector::OwnerMoodGap) => {
                self.mood_gap = true;
                return;
            }
            Some(Selector::RhineLifeInBase) => {
                self.rhine_count = true;
                return;
            }
            Some(Selector::TaggedCountInBase { tag }) => {
                self.base_tags.insert(tag.clone());
                return;
            }
            _ => return,
        };
        scalars.insert(selector.0, selector.1);
    }
}

#[derive(Serialize)]
struct ManuLayoutKey<'a> {
    auto_rotation: bool,
    work_hours: Option<f64>,
    scalars: BTreeMap<&'static str, u64>,
    global: Vec<(GlobalResourceKey, f64)>,
    control_recovery: Option<(bool, [f64; 3])>,
    inject_efficiency: f64,
    // Keep family inputs when candidate projection can refresh a max-of-family rule.
    inject_static_families: Vec<BTreeMap<String, f64>>,
    inject_tagged: Vec<(&'a str, Option<RecipeKind>, f64)>,
    inject_count_scaled: Vec<(&'a str, &'a str, Option<RecipeKind>, f64, u8)>,
    abyssal_source: [bool; 2],
    rhine_life_in_base: Option<u8>,
    base_workforce: BTreeSet<&'a str>,
    power_workforce: BTreeSet<&'a str>,
    trade_workforce: BTreeSet<&'a str>,
    manu_workforce: BTreeSet<&'a str>,
    training_assist: BTreeSet<&'a str>,
    base_tagged_members: BTreeMap<String, (usize, BTreeSet<&'a str>)>,
    manu_tagged_count_sum: BTreeMap<&'a str, u8>,
}

fn manu_static_families(
    inject: &GlobalInjectManifest,
    recipe: RecipeKind,
) -> Result<Vec<BTreeMap<String, f64>>> {
    let mut fields = serde_json::to_value(inject)?;
    let recipe_field = match recipe {
        RecipeKind::All => None,
        RecipeKind::Gold => Some("manu_gold_by_family"),
        RecipeKind::BattleRecord => Some("manu_battle_record_by_family"),
        RecipeKind::Originium => Some("manu_originium_by_family"),
    };
    // Decode directly from Value without a JSON text round-trip. Non-finite family
    // numbers cannot be represented there and disable memo via the typed decode error.
    ["manu_all_by_family"]
        .into_iter()
        .chain(recipe_field)
        .map(|field| serde_json::from_value(fields[field].take()).map_err(Into::into))
        .collect()
}

fn project_workforce<'a>(workforce: &'a [String], names: &BTreeSet<&str>) -> BTreeSet<&'a str> {
    workforce
        .iter()
        .map(String::as_str)
        .filter(|name| names.contains(name))
        .collect()
}

impl<'a> ManuLayoutKey<'a> {
    fn new(
        pool: &'a ManuPool,
        table: &SkillTable,
        options: &'a ManuSearchOptions,
        recipe: RecipeKind,
    ) -> Result<Self> {
        let layout = &options.layout;
        let inject = &layout.global_inject;
        let mut scalars = BTreeMap::new();
        let atoms: Vec<_> = pool
            .entries
            .iter()
            .map(|entry| {
                entry
                    .compiled_atoms
                    .clone()
                    .unwrap_or_else(|| table.compile_manufacture_atoms(&entry.buff_ids))
            })
            .collect();
        let mut reads = ManuLayoutReads::default();
        for atom in atoms.iter().flat_map(|atoms| atoms.iter()) {
            reads.collect(&atom.atom, layout, &mut scalars);
        }
        let pool_names: BTreeSet<_> = pool
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        let pool_tags: BTreeSet<_> = pool
            .entries
            .iter()
            .flat_map(|entry| entry.tags.iter().map(String::as_str))
            .collect();
        for entry in &pool.entries {
            if reads.rhine_count && entry.tags.iter().any(|tag| tag == TAG_RHINE) {
                reads.base_names.insert(&entry.name);
            }
        }
        let dynamic_rules = inject.manu_count_scaled();
        let projects_candidates = dynamic_rules
            .iter()
            .any(|rule| pool_tags.contains(rule.target_tag.as_str()));
        let abyssal_source = MANU_SOURCE_BUFFS
            .map(|id| pool_tags.contains(TAG_ABYSSAL) && inject.has_active_source_buff(id));
        let mut manu_tags = BTreeSet::new();
        if projects_candidates {
            manu_tags.extend(dynamic_rules.iter().map(|rule| rule.target_tag.as_str()));
        }
        if abyssal_source.into_iter().any(|active| active) {
            manu_tags.insert(TAG_ABYSSAL);
        }
        let hours = if layout.auto_rotation {
            layout.work_hours
        } else {
            options.shift_hours
        };
        let control_recovery = if reads.mood_gap && hours.is_some_and(|hours| hours > 0.0) {
            let model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
            let control_ops: smallvec::SmallVec<[(&str, u8); 5]> = layout
                .control_operators
                .iter()
                .map(|(name, elite)| (name.as_str(), *elite))
                .collect();
            let full_control = control_ops.len().max(layout.control_workforce.len()) >= 5;
            let terms = model.try_control_uniform_recovery_terms_for_facility_refs(
                FacilityKind::Factory,
                &control_ops,
                layout.global.get_u32(GlobalResourceKey::HumanFireworks),
            )?;
            Some((full_control, terms))
        } else {
            None
        };
        let base_tagged_members = reads
            .base_tags
            .into_iter()
            .filter_map(|tag| {
                let members = layout.base_tagged_members.get(&tag)?;
                let present = members
                    .iter()
                    .map(String::as_str)
                    .filter(|name| pool_names.contains(name))
                    .collect();
                Some((tag, (members.len(), present)))
            })
            .collect();
        Ok(Self {
            auto_rotation: layout.auto_rotation,
            work_hours: layout.auto_rotation.then_some(layout.work_hours).flatten(),
            scalars,
            global: project_global(&layout.global, &reads.global_keys),
            control_recovery,
            inject_efficiency: inject.manu_eff_for(recipe),
            inject_static_families: if projects_candidates {
                manu_static_families(inject, recipe)?
            } else {
                Vec::new()
            },
            inject_tagged: inject
                .manu_tagged()
                .iter()
                .filter(|rule| {
                    rule.recipe.is_none_or(|target| target == recipe)
                        && pool_tags.contains(rule.target_tag.as_str())
                })
                .map(|rule| (rule.target_tag.as_str(), rule.recipe, rule.value))
                .collect(),
            inject_count_scaled: dynamic_rules
                .iter()
                .filter(|_| projects_candidates)
                .map(|rule| {
                    (
                        rule.family.as_str(),
                        rule.target_tag.as_str(),
                        rule.recipe,
                        rule.value_per_operator,
                        rule.resolved_count,
                    )
                })
                .collect(),
            abyssal_source,
            rhine_life_in_base: reads.rhine_count.then_some(layout.rhine_life_in_base),
            base_workforce: project_workforce(&layout.base_workforce, &reads.base_names),
            power_workforce: project_workforce(&layout.power_workforce, &reads.power_names),
            trade_workforce: project_workforce(&layout.trade_workforce, &reads.trade_names),
            manu_workforce: if projects_candidates {
                project_workforce(&layout.manu_workforce, &pool_names)
            } else {
                BTreeSet::new()
            },
            training_assist: project_workforce(&layout.training_assist, &reads.training_names),
            base_tagged_members,
            manu_tagged_count_sum: layout
                .manu_tagged_count_sum
                .iter()
                .filter(|(tag, count)| manu_tags.contains(tag.as_str()) && **count != 0)
                .map(|(tag, &count)| (tag.as_str(), count))
                .collect(),
        })
    }
}

#[derive(Serialize)]
struct ManuEntryKey<'a> {
    name: &'a str,
    elite: u8,
    progress: ProgressKey,
    buff_ids: &'a [String],
    tags: &'a [String],
    compiled_atoms: Option<usize>,
    flat_eff_hint: f64,
    has_l2_delegate: bool,
    tier: crate::layout::tier::OperatorTier,
}

#[derive(Serialize)]
struct ManuOptionsKey<'a> {
    level: u8,
    operator_capacity: usize,
    recipe_mode: crate::manufacture::ManuSearchRecipeMode,
    mood: f64,
    top_k: usize,
    layout: ManuLayoutKey<'a>,
    shift_hours: Option<f64>,
    must_include_name: Option<&'a str>,
    forbid_same_room: Vec<(&'a str, &'a str)>,
    full_pool: bool,
    mood_model_id: Option<usize>,
}

#[derive(Serialize)]
struct ManuKey<'a> {
    table_identity: u64,
    pool: Vec<ManuEntryKey<'a>>,
    options: ManuOptionsKey<'a>,
    recipe: RecipeKind,
}

/// 完整制造叶键；recipe 是已拆开的单配方，不缓存 Lines 包装器结果。
pub(crate) fn manu_key(
    pool: &ManuPool,
    table: &SkillTable,
    options: &ManuSearchOptions,
    recipe: RecipeKind,
) -> Result<Option<Vec<u8>>> {
    SEARCH_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        let Some(memo) = memo.as_mut() else {
            return Ok(None);
        };
        let layout = ManuLayoutKey::new(pool, table, options, recipe)?;
        let pool = pool
            .entries
            .iter()
            .map(|entry| {
                Ok(ManuEntryKey {
                    name: &entry.name,
                    elite: entry.elite,
                    progress: entry.progress.into(),
                    buff_ids: &entry.buff_ids,
                    tags: &entry.tags,
                    compiled_atoms: entry
                        .compiled_atoms
                        .as_ref()
                        .map(|atoms| memo.atoms_id(atoms))
                        .transpose()?,
                    flat_eff_hint: entry.flat_eff_hint,
                    has_l2_delegate: entry.has_l2_delegate,
                    tier: entry.tier,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mood_model_id = options
            .mood_model
            .as_ref()
            .map(|model| memo.mood_model_id(model))
            .transpose()?;
        let mut forbid_same_room: Vec<_> = options
            .forbid_same_room
            .iter()
            .map(|(a, b)| (a.min(b).as_str(), a.max(b).as_str()))
            .collect();
        forbid_same_room.sort_unstable();
        forbid_same_room.dedup();
        // 与贸易相同：skipped 不参与叶搜索或成功报告。
        encode(&ManuKey {
            table_identity: table.identity(),
            pool,
            options: ManuOptionsKey {
                level: options.level,
                operator_capacity: options.operator_capacity,
                recipe_mode: options.recipe_mode,
                mood: options.mood,
                top_k: options.top_k,
                layout,
                shift_hours: options.shift_hours,
                must_include_name: options.must_include_name.as_deref(),
                forbid_same_room,
                full_pool: options.full_pool,
                mood_model_id,
            },
            recipe,
        })
        .map(Some)
    })
}

pub(crate) fn trade_get(key: &[u8]) -> Option<TradeSearchReport> {
    SEARCH_MEMO.with(|memo| memo.borrow().as_ref()?.trade.get(key).cloned())
}

/// 只接收成功报告；elapsed 命中口径由调用方更新。
pub(crate) fn trade_insert(key: Vec<u8>, report: &TradeSearchReport) {
    SEARCH_MEMO.with(|memo| {
        if let Some(memo) = memo.borrow_mut().as_mut() {
            memo.trade.insert(key, report.clone());
        }
    });
}

pub(crate) fn manu_get(key: &[u8]) -> Option<ManuSearchReport> {
    SEARCH_MEMO.with(|memo| memo.borrow().as_ref()?.manufacture.get(key).cloned())
}

/// 只接收成功报告；elapsed 命中口径由调用方更新。
pub(crate) fn manu_insert(key: Vec<u8>, report: &ManuSearchReport) {
    SEARCH_MEMO.with(|memo| {
        if let Some(memo) = memo.borrow_mut().as_mut() {
            memo.manufacture.insert(key, report.clone());
        }
    });
}

#[derive(Serialize)]
struct TradeAllocationRoomKey<'a> {
    options: TradeOptionsKey<'a>,
    order: TradeOrderKind,
    allowed: &'a [bool],
    required: &'a [usize],
}

#[derive(Serialize)]
struct TradeAllocationStateKey<'a> {
    layout: TradeLayoutKey<'a>,
    allowed: &'a [bool],
    required: &'a [usize],
}

#[derive(Serialize)]
struct TradeAllocationKey<'a> {
    table_identity: u64,
    pool: Vec<TradeEntryKey<'a>>,
    rooms: Vec<TradeAllocationRoomKey<'a>>,
    states: Vec<TradeAllocationStateKey<'a>>,
    varying: &'a [bool],
    forbidden_pairs: &'a [(usize, usize)],
}

pub(crate) fn trade_allocation_key(
    pool: &TradePool,
    table: &SkillTable,
    request: &TradeAllocationRequest,
) -> Result<Option<Vec<u8>>> {
    SEARCH_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        let Some(memo) = memo.as_mut() else {
            return Ok(None);
        };
        let reads = TradeLayoutReads::new(pool, table, None);
        let pool = pool
            .entries
            .iter()
            .map(|entry| {
                Ok(TradeEntryKey {
                    name: &entry.name,
                    elite: entry.elite,
                    progress: entry.progress.into(),
                    buff_ids: &entry.buff_ids,
                    tags: &entry.tags,
                    compiled_atoms: memo.atoms_id(&entry.compiled_atoms)?,
                    flat_eff_hint: entry.flat_eff_hint,
                    is_mechanic: entry.is_mechanic,
                    tier: entry.tier,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rooms = request
            .rooms
            .iter()
            .map(|room| TradeAllocationRoomKey {
                options: TradeOptionsKey {
                    trade_level: room.options.trade_level,
                    operator_capacity: room.options.operator_capacity,
                    mood: room.options.mood,
                    top_k: room.options.top_k,
                    gold_production_lines: room.options.gold_production_lines,
                    layout: TradeLayoutKey::new(&room.options.layout, &reads, room.order),
                    order_mode: room.options.order_mode,
                    full_pool: room.options.full_pool,
                    perception_rosemary_credit: room.options.perception_rosemary_credit,
                },
                order: room.order,
                allowed: &room.allowed,
                required: &room.required,
            })
            .collect();
        let states = request
            .states
            .iter()
            .map(|state| TradeAllocationStateKey {
                layout: TradeLayoutKey::new(&state.layout, &reads, TradeOrderKind::Gold),
                allowed: &state.allowed,
                required: &state.required,
            })
            .collect();
        encode(&TradeAllocationKey {
            table_identity: table.identity(),
            pool,
            rooms,
            states,
            varying: &request.varying,
            forbidden_pairs: &request.forbidden_pairs,
        })
        .map(Some)
    })
}

pub(crate) fn trade_allocation_get(key: &[u8]) -> Option<TradeAllocationResult> {
    SEARCH_MEMO.with(|memo| memo.borrow().as_ref()?.trade_allocation.get(key).cloned())
}

pub(crate) fn trade_allocation_insert(key: Vec<u8>, result: &TradeAllocationResult) {
    SEARCH_MEMO.with(|memo| {
        if let Some(memo) = memo.borrow_mut().as_mut() {
            memo.trade_allocation.insert(key, result.clone());
        }
    });
}
