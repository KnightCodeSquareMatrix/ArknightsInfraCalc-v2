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
use crate::global_resource::{GlobalInjectManifest, GlobalResourcePool};
use crate::layout::{LayoutContext, SharedLayout, TAG_DURIN};
use crate::mood::{
    ControlFactionRecovery, ControlGlobalRecovery, ControlPairRecovery, ControlSmileyRecovery,
    DormRecoverySkill, MoodClearEntry, MoodModel, OperatorMoodSkill,
};
use crate::pool::{ManuPool, TradePool};
use crate::skill_table::SkillTable;
use crate::trade::input::{TradeOperatorRef, TradeOrderKind, TradeSearchOrderMode};
use crate::trade::TradeOperator;
use crate::types::{CompiledAtom, Condition, RecipeKind, Selector};

use super::exact_key::encode;
use super::trade_allocation::{TradeAllocationRequest, TradeAllocationResult};
use super::{
    ManuSearchOptions, ManuSearchReport, SearchTripleFilter, TradeSearchOptions, TradeSearchReport,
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
    layouts: ExactIntern<LayoutContext>,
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
    fn layout_id(&mut self, layout: &SharedLayout) -> Result<usize> {
        let pointer = Arc::as_ptr(layout) as usize;
        self.layouts.intern(layout, (pointer, 0), |layout| {
            encode_deterministic_layout(layout)
        })
    }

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

struct TradeGlobalInjectKey<'a>(&'a GlobalInjectManifest);

impl Serialize for TradeGlobalInjectKey<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let inject = self.0;
        (
            inject.trade_by_family(),
            inject.trade_tagged(),
            inject.karlan_precision(),
            // Segment producer gates may reference any source buff from the registry.
            inject.active_source_buff_set(),
        )
            .serialize(serializer)
    }
}

#[derive(Default)]
struct TradeLayoutReads {
    base_names: BTreeSet<String>,
    power_names: BTreeSet<String>,
    manu_names: BTreeSet<String>,
    training_names: BTreeSet<String>,
    base_tags: BTreeSet<String>,
    manu_tags: BTreeSet<String>,
    durin_names: BTreeSet<String>,
}

impl TradeLayoutReads {
    fn new(pool: &TradePool, table: &SkillTable, override_op: Option<&TradeOperator>) -> Self {
        let mut reads = Self::default();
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
            if tags.iter().any(|tag| tag == TAG_DURIN) {
                reads.durin_names.insert(name.to_owned());
            }
            // Match the interpreter's fallback for operators without prepared atoms.
            let fallback = (compiled_atoms.is_empty() && !buff_ids.is_empty())
                .then(|| table.compile_operator_atoms(buff_ids));
            for compiled in fallback.as_deref().unwrap_or(compiled_atoms) {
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
                    Some(Condition::OperatorInTraining { name }) => {
                        reads.training_names.insert(name.clone());
                    }
                    _ => {}
                }
                match &compiled.atom.selector {
                    Some(Selector::TaggedCountInBase { tag }) => {
                        reads.base_tags.insert(tag.clone());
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

/// safe_reduction：保留贸易评分可观察的布局状态。
#[derive(Serialize)]
struct TradeLayoutKey<'a> {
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
    global: &'a GlobalResourcePool,
    global_inject: TradeGlobalInjectKey<'a>,
    drone_cap: u32,
    platform_count_in_power: u8,
    rhine_life_in_base: u8,
    durin_in_base: u8,
    gold_manu_line_count: u32,
    trade_gold_line_sources: &'a [(String, u32, bool)],
    facility_level_sum_excl_meeting: u16,
    other_power_has_platform: bool,
    other_platform_in_power: bool,
    other_laterano_in_power: bool,
    trade_workforce: Vec<&'a str>,
    trade_tagged_count_sum: BTreeMap<&'a str, u8>,
    trade_stations_tagged_gte: BTreeMap<&'a str, u8>,
    training_room_level: u8,
    base_workforce: BTreeSet<&'a str>,
    power_workforce: BTreeSet<&'a str>,
    manu_workforce: BTreeSet<&'a str>,
    training_assist: BTreeSet<&'a str>,
    base_tagged_members: BTreeMap<&'a str, usize>,
    manu_tagged_count_sum: BTreeMap<&'a str, u8>,
}

impl<'a> TradeLayoutKey<'a> {
    fn new(layout: &'a LayoutContext, reads: &TradeLayoutReads) -> Self {
        let project_workforce = |workforce: &'a [String], names: &BTreeSet<String>| {
            workforce
                .iter()
                .filter(|name| names.contains(*name))
                .map(String::as_str)
                .collect()
        };
        let sorted_counts = |counts: &'a HashMap<String, u8>| {
            counts.iter().map(|(tag, &n)| (tag.as_str(), n)).collect()
        };
        // Candidate projection checks whether a Durin is already seated before
        // adding virtual gold lines, even without an OperatorInBase condition.
        let count_candidate_durin = !layout.auto_rotation && layout.durin_in_base < 4;
        Self {
            auto_rotation: layout.auto_rotation,
            work_hours: layout.work_hours,
            meeting_max_level: layout.meeting_max_level,
            dorm_level_sum: layout.dorm_level_sum,
            manu_recipe_kinds: layout.manu_recipe_kinds,
            elite_facility_count: layout.elite_facility_count,
            sui_facility_count: layout.sui_facility_count,
            sui_non_dorm_operator_count: layout.sui_non_dorm_operator_count,
            dorm_occupant_count: layout.dorm_occupant_count,
            trade_station_count: layout.trade_station_count,
            power_station_count: layout.power_station_count,
            manufacture_station_count: layout.manufacture_station_count,
            global: &layout.global,
            global_inject: TradeGlobalInjectKey(&layout.global_inject),
            drone_cap: layout.drone_cap,
            platform_count_in_power: layout.platform_count_in_power,
            rhine_life_in_base: layout.rhine_life_in_base,
            durin_in_base: layout.durin_in_base,
            gold_manu_line_count: layout.gold_manu_line_count,
            trade_gold_line_sources: &layout.trade_gold_line_sources,
            facility_level_sum_excl_meeting: layout.facility_level_sum_excl_meeting,
            other_power_has_platform: layout.other_power_has_platform,
            other_platform_in_power: layout.other_platform_in_power,
            other_laterano_in_power: layout.other_laterano_in_power,
            trade_workforce: DeterministicLayoutKey::sorted_strs(&layout.trade_workforce),
            trade_tagged_count_sum: sorted_counts(&layout.trade_tagged_count_sum),
            trade_stations_tagged_gte: sorted_counts(&layout.trade_stations_tagged_gte),
            training_room_level: layout.training_room_level,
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
    shift_hours: f64,
    order_mode: TradeSearchOrderMode,
    full_pool: bool,
}

#[derive(Serialize)]
struct TradeFilterKey<'a> {
    must_include_name: Option<&'a str>,
    must_include_names: &'a [String],
    must_operator_override: Option<TradeOperatorKey<'a>>,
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

/// 完整贸易叶键。任意 predicate 查询不缓存；无 scope 时不编码。
pub(crate) fn trade_key(
    pool: &TradePool,
    table: &SkillTable,
    options: &TradeSearchOptions,
    order_kind: TradeOrderKind,
    filter: &SearchTripleFilter,
) -> Result<Option<Vec<u8>>> {
    if filter.hit_filter.is_some() {
        return Ok(None);
    }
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
                layout: TradeLayoutKey::new(&options.layout, &reads),
                shift_hours: options.shift_hours,
                order_mode: options.order_mode,
                full_pool: options.full_pool,
            },
            order_kind,
            filter: TradeFilterKey {
                must_include_name: filter.must_include_name.as_deref(),
                must_include_names: &filter.must_include_names,
                must_operator_override,
                forbidden_pairs: &filter.forbidden_pairs,
            },
        })
        .map(Some)
    })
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
    layout: usize,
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
        let layout = memo.layout_id(&options.layout)?;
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
                    layout: TradeLayoutKey::new(&room.options.layout, &reads),
                    shift_hours: room.options.shift_hours,
                    order_mode: room.options.order_mode,
                    full_pool: room.options.full_pool,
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
                layout: TradeLayoutKey::new(&state.layout, &reads),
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
