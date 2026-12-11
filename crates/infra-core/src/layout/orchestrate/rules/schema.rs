use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::shift::AssignShiftMode;
use crate::layout::tier::OperatorTier;
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;
use crate::trade::input::TradeOrderKind;
use crate::types::RecipeKind;

use super::super::plan::{
    ActivatedSystem, ActiveDependency, ContinuousRole, ControlCandidateRequirement,
    DeferredControlClaim, ReserveReusePolicy, ResolvedRoleReserve, SearchRoleAnchor,
    SelectedRuleAlternative, ShiftBind, SystemAnchor, SystemConstraint,
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemExplainStatus {
    Selected,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SystemExplainReason {
    pub code: String,
    pub message: String,
}

impl SystemExplainReason {
    pub(super) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SystemSlotExplain {
    pub facility: String,
    pub room_id: Option<String>,
    pub optional: bool,
    pub status: SystemExplainStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<SystemExplainReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_room_id: Option<RoomId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operators: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SystemExplainEntry {
    pub system_id: String,
    pub label: String,
    pub priority: i32,
    pub tier: OperatorTier,
    pub status: SystemExplainStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<SystemExplainReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<SystemSlotExplain>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SystemExplainReport {
    pub mode: AssignShiftMode,
    pub systems: Vec<SystemExplainEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct RuleCatalog {
    pub version: u32,
    pub rules: Vec<RuleSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct RuleSpec {
    pub id: String,
    pub priority: i32,
    #[serde(default)]
    pub peak_only: bool,
    #[serde(default)]
    pub deferred: bool,
    #[serde(default)]
    pub deferred_fallback_rule_id: Option<String>,
    #[serde(default = "cross_station")]
    pub tier: OperatorTier,
    /// Only one selected rule in the same group may enter the plan.
    #[serde(default)]
    pub exclusive_group: Option<String>,
    #[serde(default)]
    pub skip_rule_ids: Vec<String>,
    pub alternatives: Vec<AlternativeSpec>,
}

fn cross_station() -> OperatorTier {
    OperatorTier::CrossStation
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct AlternativeSpec {
    pub id: String,
    /// 仅在通用 `--prefer rule=alternative` 明确选择时参与候选。
    #[serde(default)]
    pub explicit_only: bool,
    #[serde(default)]
    pub gates: Vec<GateSpec>,
    #[serde(default)]
    pub roles: Vec<RoleSpec>,
    /// All factory rooms claimed by this alternative must have their full complement.
    #[serde(default)]
    pub require_factory_capacity: bool,
    /// 满足自身 gate 时优先事务性替换部分基础 roles；整包不可行则回退原 alternative。
    #[serde(default)]
    pub conditional_packs: Vec<ConditionalPackSpec>,
    #[serde(default)]
    pub relations: Vec<RelationSpec>,
    #[serde(default)]
    pub active_dependencies: Vec<ActiveDependencySpec>,
    /// alternative 激活后从本班所有普通候选中排除；用于表达路径级实际互斥。
    #[serde(default)]
    pub exclude_operators: Vec<String>,
    /// These control candidates are unavailable unless this alternative is selected.
    #[serde(default)]
    pub exclude_control_when_inactive: Vec<String>,
    #[serde(default)]
    pub bind_all: bool,
    /// 只绑定这些 role 的实际入选成员；用于区分体系 producer 与非 producer 路径收益位。
    #[serde(default)]
    pub bind_roles: Vec<String>,
    /// Independent room cohorts; binding the entire cross-station alternative would prevent splitting.
    #[serde(default)]
    pub bind_role_groups: Vec<Vec<String>>,
    #[serde(default = "two")]
    pub on_shifts: u8,
    #[serde(default = "one")]
    pub off_shifts: u8,
    #[serde(default)]
    pub continuous: bool,
    #[serde(default)]
    pub continuous_role_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct ConditionalPackSpec {
    pub id: String,
    #[serde(default)]
    pub gates: Vec<GateSpec>,
    #[serde(default)]
    pub replace_roles: Vec<String>,
    #[serde(default)]
    pub roles: Vec<RoleSpec>,
    #[serde(default)]
    pub relations: Vec<RelationSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct ActiveDependencySpec {
    /// 这些 role 中任一实际入选成员在岗时触发依赖。
    pub consumer_roles: Vec<String>,
    /// 只要求这些 role 中本次实际入选的成员在基建内。
    pub required_roles: Vec<String>,
}

fn two() -> u8 {
    2
}

fn one() -> u8 {
    1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::layout::orchestrate) enum GateSpec {
    FacilityCount {
        facility: FacilityKind,
        #[serde(default)]
        min: u8,
        max: Option<u8>,
    },
    TradeOrderCount {
        order: TradeOrderKind,
        #[serde(default)]
        min: u8,
        max: Option<u8>,
    },
    ManufactureRecipeCount {
        recipe: RecipeKind,
        #[serde(default)]
        min: u8,
        max: Option<u8>,
    },
    ResourceAtLeast {
        resource: String,
        value: f64,
    },
    OperatorAvailable {
        name: String,
        #[serde(default)]
        elite: u8,
        #[serde(default)]
        facility: Option<FacilityKind>,
    },
    OperatorUnavailable {
        name: String,
        #[serde(default)]
        elite: u8,
    },
    /// 复用正式贸易 role + solver 验证候选 assignment 剩余人员能否组成合法 cohort。
    TradeRoleFeasible {
        role: String,
        order: TradeOrderKind,
        #[serde(default)]
        all_matching_rooms: bool,
        /// 成功时把正式搜索选中的同一组成员写入 Plan，供 peak 预留与 rotation 消费。
        #[serde(default)]
        reserve_as: Option<String>,
        /// reserve 在 gamma half 中的复用方式；只有生成 reserve 时才有实际作用。
        #[serde(default)]
        reuse_policy: ReserveReusePolicy,
        /// reserve 必须在 exact bind 的自然 H1/H2 打包结果中两边均有目标。
        /// 不满足时整个 conditional pack 事务性降级，而不是留给 schedule 搬房或报错。
        #[serde(default)]
        require_pre_split_halves: bool,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct CandidateSpec {
    pub name: String,
    #[serde(default)]
    pub elite: u8,
    #[serde(default)]
    pub min_level: Option<u32>,
    #[serde(default)]
    pub fallback_if_no_other_candidates: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::layout::orchestrate) enum RoleFillMode {
    #[default]
    Fixed,
    Search,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::layout::orchestrate) enum RoleSelection {
    #[default]
    Ordered,
    AllAvailable,
    ManufactureObjective,
    RecycleObjective,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::layout::orchestrate) enum RoomLevelPreference {
    #[default]
    BlueprintOrder,
    LowestLevel,
    #[serde(rename = "level_2_first")]
    Level2First,
    HighestLevel,
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::layout::orchestrate) struct RoleSpec {
    pub id: String,
    #[serde(default)]
    pub proactive_support: bool,
    #[serde(default)]
    pub optional_trade_recommendation: bool,
    pub facility: FacilityKind,
    #[serde(default)]
    pub facilities: Vec<FacilityKind>,
    /// 这些设施允许与原有住员共享；one_per_room 仍限制本 role 每房一名。
    #[serde(default)]
    pub shared_room_facilities: Vec<FacilityKind>,
    #[serde(default)]
    pub recipe: Option<RecipeKind>,
    #[serde(default)]
    pub trade_order: Option<TradeOrderKind>,
    #[serde(default)]
    pub min_room_level: u8,
    #[serde(default)]
    pub room_level_preference: RoomLevelPreference,
    pub candidates: Vec<CandidateSpec>,
    #[serde(default = "one")]
    pub min_count: u8,
    #[serde(default = "one")]
    pub max_count: u8,
    #[serde(default)]
    pub selection: RoleSelection,
    #[serde(default)]
    pub same_room: bool,
    /// 具有相同 group 的多个 role 必须落在同一个房间。
    #[serde(default)]
    pub room_group: Option<String>,
    /// 每间房最多放置本 role 一名候选，适用于“真实空余支持位”。
    #[serde(default)]
    pub one_per_room: bool,
    /// 由对应生产域的统一 solver 补满已解析房间。
    #[serde(default)]
    pub fill_to_capacity: bool,
    #[serde(default)]
    pub fill: RoleFillMode,
    #[serde(default)]
    pub required_count: u8,
    /// 从主动支持依赖派生，开关过滤前保留；不是运行时支持承诺。
    #[serde(skip)]
    pub support_receiver: bool,
    #[serde(default)]
    pub work_mood: Option<u8>,
    /// Apply the explicit work mood only when this operator is already in the
    /// same resolved alternative.
    #[serde(default)]
    pub work_mood_if_operator_present: Option<String>,
    #[serde(default)]
    pub rest_facility: Option<FacilityKind>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::layout::orchestrate) enum RelationSpec {
    ForbidSameRoom { a: String, b: String },
    ForbidSameStation { a: String, b: String },
}

pub(in crate::layout::orchestrate) struct RuleCompileContext<'a> {
    pub blueprint: &'a BaseBlueprint,
    pub operbox: &'a OperBox,
    pub instances: &'a OperatorInstances,
    pub table: &'a SkillTable,
    pub mode: AssignShiftMode,
    pub mood: f64,
    pub shift_hours: f64,
    pub sustain_hours: Option<f64>,
    pub preferences: &'a HashMap<String, String>,
    pub mood_model: Option<&'a crate::mood::MoodModel>,
    pub cancel: &'a crate::cancel::CancelToken,
}

#[derive(Debug, Clone)]
pub(super) struct CompiledSearchSlot {
    pub facility: FacilityKind,
    pub room_id: Option<crate::layout::blueprint::RoomId>,
    pub candidates: Vec<String>,
    pub required_count: u8,
}

#[derive(Debug)]
pub(in crate::layout::orchestrate) struct CompiledRules {
    pub activated: Vec<ActivatedSystem>,
    pub selected: Vec<SelectedRuleAlternative>,
    pub anchors: Vec<SystemAnchor>,
    pub constraints: Vec<SystemConstraint>,
    pub excluded_operators: Vec<String>,
    pub inactive_control_exclusions: Vec<String>,
    pub shift_binds: Vec<ShiftBind>,
    pub active_dependencies: Vec<ActiveDependency>,
    pub continuous_roles: Vec<ContinuousRole>,
    pub rotation_reserves: Vec<ResolvedRoleReserve>,
    pub control_candidate_requirements: Vec<ControlCandidateRequirement>,
    pub search_anchors: Vec<SearchRoleAnchor>,
    pub deferred_control_claims: Vec<DeferredControlClaim>,
    pub skip_rule_ids: HashSet<String>,
    pub claimed_exclusive_groups: HashSet<String>,
    pub control_reservations: usize,
    pub scratch: BaseAssignment,
}
