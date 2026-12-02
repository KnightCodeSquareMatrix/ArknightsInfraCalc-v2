use std::collections::{HashMap, HashSet};

use smallvec::SmallVec;

use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};

/// 只读屏蔽名字查询抽象，允许 `OccupancyQuery` 与 `&HashSet<String>` 零拷贝共用搜索/填房路径。
pub(crate) trait BlockedNameLookup {
    fn is_blocked_name(&self, name: &str) -> bool;

    fn as_hash_set(&self) -> Option<&HashSet<String>> {
        None
    }
}

impl BlockedNameLookup for OccupancyQuery<'_> {
    fn is_blocked_name(&self, name: &str) -> bool {
        self.is_blocked(name)
    }
}

impl BlockedNameLookup for HashSet<String> {
    fn is_blocked_name(&self, name: &str) -> bool {
        self.contains(name)
    }

    fn as_hash_set(&self) -> Option<&HashSet<String>> {
        Some(self)
    }
}

/// 干员真实入驻席位的来源标记，用于在局部重填/清空时区分“不可清理的计划锚点”与“可重填席位”。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SeatOrigin {
    /// 来自调用方 seed 编制（`execute_plan` 前已入驻）。
    Seed,
    /// 来自 `plan.anchors` 的计划锚点（`shadow_branch` 清空生产房时不可清）。
    PlanAnchor,
    /// 来自 `deferred_control_claims`（如怪猎临时/最终提交）。
    DeferredAnchor,
    /// 流水线普通填房 / producer / nomination / meeting / vacancy 提交。
    PipelineFill,
}

/// 干员当前持有的真实房间席位记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeatRecord {
    pub room_id: RoomId,
    pub facility: FacilityKind,
    pub origin: SeatOrigin,
}

/// 分支内禁用作用域：区分整条分支全局禁用与单设施局部禁用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum BranchDisableScope {
    /// 整条分支内全局禁用（如 legacy `used` 兼容桥接中的无席位干员）。
    BranchAll,
    /// 仅在指定设施内禁用（如 `ControlCenter` 动态 mask、`control_exclusions` 或未落房的「深巡」贸易禁用）。
    Facility(FacilityKind),
}

const BRANCH_ALL_DISABLE_BIT: u16 = 1 << 10;

/// 穷尽映射全部 10 个 `FacilityKind` 到 `u16` 位掩码；新增设施变体时由编译器强制补齐。
const fn facility_disable_bit(kind: FacilityKind) -> u16 {
    match kind {
        FacilityKind::ControlCenter => 1 << 0,
        FacilityKind::TradePost => 1 << 1,
        FacilityKind::Factory => 1 << 2,
        FacilityKind::PowerPlant => 1 << 3,
        FacilityKind::Dormitory => 1 << 4,
        FacilityKind::Office => 1 << 5,
        FacilityKind::MeetingRoom => 1 << 6,
        FacilityKind::TrainingRoom => 1 << 7,
        FacilityKind::Workshop => 1 << 8,
        FacilityKind::Recycle => 1 << 9,
    }
}

const fn branch_disable_bit(scope: BranchDisableScope) -> u16 {
    match scope {
        BranchDisableScope::BranchAll => BRANCH_ALL_DISABLE_BIT,
        BranchDisableScope::Facility(kind) => facility_disable_bit(kind),
    }
}

/// 单个干员的占用原因结构，允许真实席位、训练副手、计划排除、轮换预留与分支禁用正交叠加。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OperatorOccupancy {
    /// (1) 真实房间席位（不含独立的 `training_assist`）。
    pub seat: Option<SeatRecord>,
    /// (1b) 独立的训练室副手标记（严格对齐 `BaseAssignment::occupied_operator_names`）。
    pub training_assist: bool,
    /// (2) Plan 全局排除（`plan.excluded_operators`）。
    pub plan_excluded: bool,
    /// (3) 轮换预留（`plan.rotation_reserves`）。
    pub rotation_reserve: bool,
    /// (4) 分支禁用作用域位掩码（可同时叠加多个 `Facility` 或 `BranchAll`）。
    pub branch_disabled_mask: u16,
}

impl OperatorOccupancy {
    fn is_empty(&self) -> bool {
        self.seat.is_none()
            && !self.training_assist
            && !self.plan_excluded
            && !self.rotation_reserve
            && self.branch_disabled_mask == 0
    }
}

/// 分层多原因可叠加的基建占岗状态表。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OccupancyState {
    entries: HashMap<String, OperatorOccupancy>,
}

#[allow(dead_code)]
impl OccupancyState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 从初始 `seed` 构造占用状态：
    /// - 房间成员记为 `SeatOrigin::Seed`；
    /// - `seed.training_assist` 单独记入 `training_assist = true` 而不写入 `seat`，
    ///   从而在 `include_training_assist = false` 时严格对齐 `operator_names()`，
    ///   在 `include_training_assist = true` 时严格对齐 `occupied_operator_names()`。
    pub(crate) fn from_seed(blueprint: &BaseBlueprint, seed: &BaseAssignment) -> Self {
        let mut state = Self::default();
        for room in seed.iter_rooms() {
            let facility = blueprint
                .room(&room.room_id)
                .map(|spec| spec.kind)
                .unwrap_or(FacilityKind::Dormitory);
            for op in &room.operators {
                state.mark_seat(
                    op.name.clone(),
                    room.room_id.clone(),
                    facility,
                    SeatOrigin::Seed,
                );
            }
        }
        if let Some(assistant) = &seed.training_assist {
            state.mark_training_assist(assistant.name.clone());
        }
        state
    }

    /// 桥接外部或历史 `&HashSet<String>` 口径：
    /// 先由 `seed` 提取已知房间席位与训练副手，再把 `legacy_used` 中尚未持真实席位的名字
    /// 叠加标记为 `BranchDisableScope::BranchAll`，保证对全部设施投影一致。
    pub(crate) fn from_legacy_used(
        blueprint: &BaseBlueprint,
        seed: &BaseAssignment,
        legacy_used: &HashSet<String>,
    ) -> Self {
        let mut state = Self::from_seed(blueprint, seed);
        for name in legacy_used {
            if !state.is_real_seat(name) {
                state.mark_branch_disabled(name.clone(), BranchDisableScope::BranchAll);
            }
        }
        state
    }

    pub(crate) fn entry(&self, name: &str) -> Option<&OperatorOccupancy> {
        self.entries.get(name)
    }

    /// (1) 是否持有真实房间席位（含计划锚点），对应 `operator_names()`。
    pub(crate) fn is_real_seat(&self, name: &str) -> bool {
        self.entries.get(name).is_some_and(|e| e.seat.is_some())
    }

    pub(crate) fn seat_of(&self, name: &str) -> Option<&SeatRecord> {
        self.entries.get(name).and_then(|e| e.seat.as_ref())
    }

    pub(crate) fn is_plan_anchor(&self, name: &str) -> bool {
        self.seat_of(name)
            .is_some_and(|seat| seat.origin == SeatOrigin::PlanAnchor)
    }

    /// (1)+(1b) 是否占用房间席位或担任训练副手，对应 `occupied_operator_names()`。
    pub(crate) fn is_occupied_with_training_assist(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|e| e.seat.is_some() || e.training_assist)
    }

    /// 通用阻塞投影：对目标设施 `facility` 是否不可用。
    /// - `seat.is_some()` / `plan_excluded` / `rotation_reserve` / `BranchAll` 阻塞所有设施；
    /// - `training_assist` 仅在 `include_training_assist == true` 时阻塞；
    /// - `BranchDisableScope::Facility(f)` 仅在 `facility == Some(f)` 时阻塞。
    pub(crate) fn is_blocked(
        &self,
        name: &str,
        facility: Option<FacilityKind>,
        include_training_assist: bool,
    ) -> bool {
        let Some(entry) = self.entries.get(name) else {
            return false;
        };
        let facility_bit = facility.map_or(0, facility_disable_bit);
        entry.seat.is_some()
            || entry.plan_excluded
            || entry.rotation_reserve
            || (include_training_assist && entry.training_assist)
            || (entry.branch_disabled_mask & (BRANCH_ALL_DISABLE_BIT | facility_bit)) != 0
    }

    /// 锚点落位前冲突判定：在 `execute_plan` 阶段此时仅含 (1) Seat，
    /// 在 `monster_deferred` 阶段含 (1)+(2)+(3)+`BranchAll`（不含单设施局部禁用与训练副手）。
    pub(crate) fn is_blocked_for_anchor(&self, name: &str) -> bool {
        self.is_blocked(name, None, false)
    }

    pub(crate) fn mark_seat(
        &mut self,
        name: impl Into<String>,
        room_id: RoomId,
        facility: FacilityKind,
        origin: SeatOrigin,
    ) {
        let entry = self.entries.entry(name.into()).or_default();
        entry.seat = Some(SeatRecord {
            room_id,
            facility,
            origin,
        });
    }

    pub(crate) fn mark_training_assist(&mut self, name: impl Into<String>) {
        self.entries.entry(name.into()).or_default().training_assist = true;
    }

    pub(crate) fn mark_plan_excluded(&mut self, name: impl Into<String>) {
        self.entries.entry(name.into()).or_default().plan_excluded = true;
    }

    pub(crate) fn mark_rotation_reserve(&mut self, name: impl Into<String>) {
        self.entries
            .entry(name.into())
            .or_default()
            .rotation_reserve = true;
    }

    pub(crate) fn mark_branch_disabled(
        &mut self,
        name: impl Into<String>,
        scope: BranchDisableScope,
    ) {
        self.entries
            .entry(name.into())
            .or_default()
            .branch_disabled_mask |= branch_disable_bit(scope);
    }

    /// 定点撤销某干员当前的真实席位（若存在），完整保留 `plan_excluded`、`rotation_reserve`、
    /// `branch_disabled` 与 `training_assist`。
    pub(crate) fn revoke_seat(&mut self, name: &str) {
        let mut remove_entry = false;
        if let Some(entry) = self.entries.get_mut(name) {
            entry.seat = None;
            remove_entry = entry.is_empty();
        }
        if remove_entry {
            self.entries.remove(name);
        }
    }

    /// 定点撤销位于指定 `room_id` 的真实席位，绝不误删 `plan_excluded`/`rotation_reserve`/`branch_disabled`。
    pub(crate) fn revoke_seat_in_room(&mut self, name: &str, room_id: &RoomId) {
        let mut remove_entry = false;
        if let Some(entry) = self.entries.get_mut(name) {
            if entry
                .seat
                .as_ref()
                .is_some_and(|seat| &seat.room_id == room_id)
            {
                entry.seat = None;
                remove_entry = entry.is_empty();
            }
        }
        if remove_entry {
            self.entries.remove(name);
        }
    }

    /// 批量撤销满足谓词的真实席位，绝不误删 `plan_excluded`/`rotation_reserve`/`branch_disabled`。
    pub(crate) fn revoke_seats_where(&mut self, mut pred: impl FnMut(&str, &SeatRecord) -> bool) {
        self.entries.retain(|name, entry| {
            if let Some(seat) = entry.seat.as_ref() {
                if pred(name, seat) {
                    entry.seat = None;
                }
            }
            !entry.is_empty()
        });
    }

    /// 整体替换指定设施上的 `BranchDisableScope::Facility(facility)` 集合（如中枢动态 mask 切换）。
    pub(crate) fn replace_facility_branch_disabled(
        &mut self,
        facility: FacilityKind,
        names: impl IntoIterator<Item = String>,
    ) {
        let scope = BranchDisableScope::Facility(facility);
        let bit = facility_disable_bit(facility);
        self.entries.retain(|_, entry| {
            entry.branch_disabled_mask &= !bit;
            !entry.is_empty()
        });
        for name in names {
            self.mark_branch_disabled(name, scope);
        }
    }

    /// 构建第 (5) 类单房只读查询覆盖视图，永不修改底层的 `self`。
    pub(crate) fn query_for_room<'a>(
        &'a self,
        facility: Option<FacilityKind>,
    ) -> OccupancyQuery<'a> {
        OccupancyQuery {
            base: self,
            facility,
            include_training_assist: false,
            allow_names: SmallVec::new(),
            forbid_names: SmallVec::new(),
        }
    }

    /// 投影为指定设施（及是否计入训练副手）的阻塞干员集合。
    pub(crate) fn project_for_facility(
        &self,
        facility: Option<FacilityKind>,
        include_training_assist: bool,
    ) -> HashSet<String> {
        self.entries
            .keys()
            .filter(|name| self.is_blocked(name, facility, include_training_assist))
            .cloned()
            .collect()
    }

    /// 投影为指定设施（不含独立训练副手）的阻塞干员集合。
    pub(crate) fn project_blocking_names(&self, facility: Option<FacilityKind>) -> HashSet<String> {
        self.project_for_facility(facility, false)
    }

    /// 投影当前全部持有真实房间席位的干员集合（不含排除/预留/分支禁用/训练副手）。
    pub(crate) fn project_real_seats(&self) -> HashSet<String> {
        self.entries
            .iter()
            .filter_map(|(name, entry)| entry.seat.as_ref().map(|_| name.clone()))
            .collect()
    }

    /// 将当前状态的阻塞集合同步回旧版 `&mut HashSet<String>` 边界。
    pub(crate) fn sync_legacy_used(
        &self,
        facility: Option<FacilityKind>,
        legacy_used: &mut HashSet<String>,
    ) {
        *legacy_used = self.project_blocking_names(facility);
    }
}

/// (5) 单房查询临时覆盖（零副作用、只读生命周期绑定）。
#[derive(Debug, Clone)]
pub(crate) struct OccupancyQuery<'a> {
    base: &'a OccupancyState,
    facility: Option<FacilityKind>,
    include_training_assist: bool,
    /// 仅在本次单房查询中放开的成员（如本房已有 anchors、team_fill required、control pinned）。
    allow_names: SmallVec<[String; 4]>,
    /// 仅在本次单房查询中临时禁用的成员（如 forbid_same_room、Originium 禁金单核心、trade_joint 禁黑键）。
    forbid_names: SmallVec<[String; 4]>,
}

#[allow(dead_code)]
impl<'a> OccupancyQuery<'a> {
    pub(crate) fn include_training_assist(&mut self, include: bool) -> &mut Self {
        self.include_training_assist = include;
        self
    }

    pub(crate) fn allow_name(&mut self, name: impl Into<String>) -> &mut Self {
        let name = name.into();
        if !self.allow_names.iter().any(|existing| existing == &name) {
            self.allow_names.push(name);
        }
        self
    }

    pub(crate) fn allow_names<S: Into<String>>(
        &mut self,
        names: impl IntoIterator<Item = S>,
    ) -> &mut Self {
        for name in names {
            self.allow_name(name);
        }
        self
    }

    /// 允许当前已落在该 `room_id` 内的全部席位（无需从底层 `OccupancyState` 临时删除）。
    pub(crate) fn allow_room_seats(
        &mut self,
        assignment: &BaseAssignment,
        room_id: &RoomId,
    ) -> &mut Self {
        for op in assignment.operators_in(room_id) {
            self.allow_name(op.name.as_str());
        }
        self
    }

    pub(crate) fn forbid_name(&mut self, name: impl Into<String>) -> &mut Self {
        let name = name.into();
        if !self.forbid_names.iter().any(|existing| existing == &name) {
            self.forbid_names.push(name);
        }
        self
    }

    pub(crate) fn forbid_names<S: Into<String>>(
        &mut self,
        names: impl IntoIterator<Item = S>,
    ) -> &mut Self {
        for name in names {
            self.forbid_name(name);
        }
        self
    }

    pub(crate) fn is_blocked(&self, name: &str) -> bool {
        if self.allow_names.iter().any(|allowed| allowed == name) {
            return false;
        }
        self.forbid_names.iter().any(|forbidden| forbidden == name)
            || self
                .base
                .is_blocked(name, self.facility, self.include_training_assist)
    }

    pub(crate) fn to_excluded_set(&self) -> HashSet<String> {
        let mut excluded = HashSet::new();
        for name in self.base.entries.keys() {
            if self.is_blocked(name) {
                excluded.insert(name.clone());
            }
        }
        for name in &self.forbid_names {
            if !self.allow_names.iter().any(|allowed| allowed == name) {
                excluded.insert(name.clone());
            }
        }
        excluded
    }
}
