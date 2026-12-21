use std::collections::{HashMap, HashSet};

use crate::instances::OperatorInstances;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::context::trade_station_tagged_gte_key;
use crate::layout::LayoutContext;

/// 设施成员统计的唯一范围：会客室不计，中枢仅首领位，副手不在房间成员中。
pub(crate) fn operators_for_facility_stat<T>(kind: FacilityKind, ops: &[T]) -> &[T] {
    match kind {
        FacilityKind::MeetingRoom => &[],
        FacilityKind::ControlCenter => ops.get(..1).unwrap_or(&[]),
        _ => ops,
    }
}

/// 基内成员条件及莱茵/杜林统计的房间范围；训练副手由调用方另行排除。
pub(crate) fn operators_for_base_presence<T>(kind: FacilityKind, ops: &[T]) -> &[T] {
    if kind == FacilityKind::MeetingRoom {
        &[]
    } else {
        ops
    }
}

/// 游戏术语「精英干员」：迷迭香、煌、逻各斯、烛煌、电弧、真言（非精英化练度）。
pub const TAG_ELITE_OPERATOR: &str = "cc.g.elite_op";

/// 游戏内作业平台（机器人）干员。
pub const TAG_PLATFORM_OPERATOR: &str = "cc.g.platform";

const TAG_LATERANO: &str = "cc.g.laterano";
const TAG_SUI: &str = "cc.g.sui";
pub const TAG_RHINE: &str = "cc.g.rhine";
pub const TAG_DURIN: &str = "cc.g.durin";
pub const TAG_KARLAN: &str = "cc.g.karlan";
pub const TAG_GLASGOW: &str = "cc.g.glasgow";
pub const TAG_SIRACUSA: &str = "cc.g.siracusa";
pub const TAG_BLACKSTEEL: &str = "cc.g.blacksteel";
pub const TAG_KNIGHT: &str = "cc.g.knight";
pub const TAG_PINUS: &str = "cc.g.pinus";
pub const TAG_ABYSSAL: &str = "cc.g.abyssal";

/// 会客室是实际进驻岗位，仅纳入黑钢国际的基建人数统计。
fn meeting_blacksteel_members(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
) -> HashSet<String> {
    blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::MeetingRoom)
        .flat_map(|room| assignment.operators_in(&room.id))
        .filter(|operator| {
            instances
                .tags_for(&operator.name, operator.tier())
                .iter()
                .any(|tag| tag == TAG_BLACKSTEEL)
        })
        .map(|operator| operator.name.clone())
        .collect()
}

fn extend_blacksteel_members(
    tagged_members: &mut HashMap<String, HashSet<String>>,
    meeting_members: &HashSet<String>,
) {
    if !meeting_members.is_empty() {
        tagged_members
            .entry(TAG_BLACKSTEEL.to_owned())
            .or_default()
            .extend(meeting_members.iter().cloned());
    }
}

/// 给会客室落位前解析的生产布局补齐终态会客室成员。
pub(super) fn include_meeting_blacksteel_in_layouts<'a>(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    layouts: impl IntoIterator<Item = &'a mut LayoutContext>,
) {
    if assignment.auto_rotation {
        return;
    }
    let meeting_members = meeting_blacksteel_members(blueprint, assignment, instances);
    for layout in layouts {
        extend_blacksteel_members(&mut layout.base_tagged_members, &meeting_members);
    }
}

const CROSS_FACILITY_TAGS: &[&str] = &[
    TAG_KARLAN,
    TAG_GLASGOW,
    TAG_SIRACUSA,
    TAG_BLACKSTEEL,
    TAG_KNIGHT,
    TAG_PINUS,
    TAG_ABYSSAL,
];

#[derive(Debug, Clone)]
pub struct PowerStationEntry {
    pub room_id: RoomId,
    pub operator: AssignedOperator,
}

#[derive(Debug, Clone)]
pub struct WorkforceIndex {
    pub by_room: HashMap<String, Vec<AssignedOperator>>,
    pub power_stations: Vec<PowerStationEntry>,
    pub power_workforce: Vec<String>,
    pub control_workforce: Vec<String>,
    pub control_operators: Vec<(String, u8)>,
    pub platform_rooms: Vec<RoomId>,
    pub all_base_names: Vec<String>,
    /// 有效“在基建内”presence：排除会客室使用者和训练副手。
    pub effective_base_presence: Vec<String>,
    pub base_tagged_members: HashMap<String, std::collections::HashSet<String>>,
    pub rhine_life_in_base: u8,
    /// 基建内杜林族干员数（际崖居民；不含副手，至多 4）。
    pub durin_in_base: u8,
    pub sui_facility_count: u8,
    pub sui_non_dorm_operator_count: u8,
    pub training_assist: Vec<String>,
    pub trade_workforce: Vec<String>,
    pub manu_workforce: Vec<String>,
}

impl WorkforceIndex {
    pub fn build(
        blueprint: &BaseBlueprint,
        assignment: &BaseAssignment,
        instances: Option<&OperatorInstances>,
    ) -> Self {
        let mut by_room: HashMap<String, Vec<AssignedOperator>> = HashMap::new();
        let mut power_stations = Vec::new();
        let mut power_workforce = Vec::new();
        let mut control_workforce = Vec::new();
        let mut control_operators = Vec::new();
        let mut platform_rooms = Vec::new();
        let mut trade_workforce = Vec::new();
        let mut manu_workforce = Vec::new();
        let mut sui_facility_count = 0u8;
        let mut sui_non_dorm_operator_count = 0u8;
        let sui_training_room = assignment
            .training_assist
            .as_ref()
            .filter(|assist| name_has_tag(instances, &assist.name, TAG_SUI))
            .and_then(|_| {
                blueprint
                    .rooms
                    .iter()
                    .find(|room| room.kind == FacilityKind::TrainingRoom)
            })
            .map(|room| &room.id);

        for room in &blueprint.rooms {
            let ops = assignment.operators_in(&room.id);
            if !ops.is_empty() {
                by_room.insert(room.id.0.clone(), ops.to_vec());
            }
            if room.kind != FacilityKind::Dormitory {
                let sui_in_room = ops
                    .iter()
                    .filter(|op| name_has_tag(instances, &op.name, TAG_SUI))
                    .count()
                    + usize::from(sui_training_room == Some(&room.id));
                sui_facility_count = sui_facility_count.saturating_add(u8::from(sui_in_room > 0));
                sui_non_dorm_operator_count = sui_non_dorm_operator_count
                    .saturating_add(u8::try_from(sui_in_room).unwrap_or(u8::MAX));
            }
            if room.kind == FacilityKind::TradePost {
                for op in ops {
                    trade_workforce.push(op.name.clone());
                }
            }
            if room.kind == FacilityKind::Factory {
                for op in ops {
                    manu_workforce.push(op.name.clone());
                }
            }
            if room.kind == FacilityKind::ControlCenter {
                for op in ops {
                    control_workforce.push(op.name.clone());
                    control_operators.push((op.name.clone(), op.elite));
                }
            }
            if room.kind == FacilityKind::PowerPlant {
                for op in ops {
                    power_workforce.push(op.name.clone());
                    power_stations.push(PowerStationEntry {
                        room_id: room.id.clone(),
                        operator: op.clone(),
                    });
                    // 显式 0 心情的 Lancet-2 仍在发电站、可触发中枢森蚺，
                    // 但不作为“其他发电站作业平台”阻断晨曦。
                    if is_platform_operator(instances, &op.name) && op.work_mood != Some(0) {
                        platform_rooms.push(room.id.clone());
                    }
                }
            }
        }

        let mut all_base_names: Vec<String> = if assignment.base_workforce.is_empty() {
            blueprint.scenario.base_workforce.clone()
        } else {
            assignment.base_workforce.clone()
        };
        let training_assist = assignment
            .training_assist
            .as_ref()
            .map(|a| vec![a.name.clone()])
            .unwrap_or_default();
        let meeting_names: std::collections::HashSet<String> = blueprint
            .rooms
            .iter()
            .filter(|room| room.kind == FacilityKind::MeetingRoom)
            .flat_map(|room| assignment.operators_in(&room.id))
            .map(|operator| operator.name.clone())
            .collect();
        // 同名只算一次：base_workforce 可能来自场景默认值与调用方覆盖，不保证唯一。
        let mut effective_base_presence: Vec<String> = Vec::new();
        for name in &all_base_names {
            if !training_assist.iter().any(|assist| assist == name)
                && !meeting_names.contains(name)
                && !effective_base_presence.contains(name)
            {
                effective_base_presence.push(name.clone());
            }
        }
        for ops in by_room.values() {
            for op in ops {
                if !all_base_names.iter().any(|n| n == &op.name) {
                    all_base_names.push(op.name.clone());
                }
            }
        }
        for room in &blueprint.rooms {
            for op in operators_for_base_presence(room.kind, assignment.operators_in(&room.id)) {
                if !training_assist.iter().any(|assist| assist == &op.name)
                    && !meeting_names.contains(&op.name)
                    && !effective_base_presence.iter().any(|name| name == &op.name)
                {
                    effective_base_presence.push(op.name.clone());
                }
            }
        }

        // 莱茵技能的“基建内”：宿舍、加工站、训练室主位及所有进驻设施的在岗干员计入，
        // 排除会客室（活动室）使用者与训练室副手（effective_base_presence 已完成这两个排除并按姓名去重）。
        // 上限取 6：缪尔赛思读取时先减去自身再截到 5，娜斯提读取时含自身并截到 5。
        let rhine_life_in_base =
            count_tagged_in_base_excluding(instances, &effective_base_presence, &[], TAG_RHINE, 6);

        let assigned_presence: Vec<_> = blueprint
            .rooms
            .iter()
            .flat_map(|room| {
                operators_for_base_presence(room.kind, assignment.operators_in(&room.id))
            })
            .filter(|operator| !training_assist.contains(&operator.name))
            .map(|operator| operator.name.clone())
            .collect();
        let durin_in_base =
            count_tagged_in_base_excluding(instances, &assigned_presence, &[], TAG_DURIN, 4);

        // 阵营标签只统计实际房间成员，活动室使用者和训练副手不属于房间成员。
        let mut base_tagged_members: HashMap<String, std::collections::HashSet<String>> =
            HashMap::new();
        if let Some(instances) = instances {
            for room in &blueprint.rooms {
                for operator in
                    operators_for_base_presence(room.kind, assignment.operators_in(&room.id))
                {
                    for tag in instances.tags_for(&operator.name, operator.tier()) {
                        base_tagged_members
                            .entry(tag)
                            .or_default()
                            .insert(operator.name.clone());
                    }
                }
            }
            let meeting_members = meeting_blacksteel_members(blueprint, assignment, instances);
            extend_blacksteel_members(&mut base_tagged_members, &meeting_members);
        }

        Self {
            by_room,
            power_stations,
            power_workforce,
            control_workforce,
            control_operators,
            platform_rooms,
            all_base_names,
            effective_base_presence,
            base_tagged_members,
            rhine_life_in_base,
            durin_in_base,
            sui_facility_count,
            sui_non_dorm_operator_count,
            training_assist,
            trade_workforce,
            manu_workforce,
        }
    }

    pub fn platform_count_in_power(&self) -> u8 {
        self.platform_rooms.len().min(255) as u8
    }

    pub fn other_power_has_platform(&self, excluding_room: &RoomId) -> bool {
        self.platform_rooms.iter().any(|id| id != excluding_room)
    }

    pub fn other_platform_in_power(
        &self,
        instances: Option<&OperatorInstances>,
        viewing_room: &RoomId,
        viewing_name: &str,
    ) -> bool {
        if is_platform_operator(instances, viewing_name) {
            return false;
        }
        self.power_stations.iter().any(|entry| {
            entry.room_id != *viewing_room && is_platform_operator(instances, &entry.operator.name)
        })
    }

    pub fn other_laterano_in_power(
        &self,
        instances: Option<&OperatorInstances>,
        viewing_room: &RoomId,
        viewing_name: &str,
    ) -> bool {
        self.power_stations.iter().any(|entry| {
            entry.room_id != *viewing_room
                && entry.operator.name != viewing_name
                && operator_has_tag(instances, &entry.operator, TAG_LATERANO)
        })
    }

    /// 真言「精英小队」：基建内（不含副手、活动室）每有一间进驻精英干员的设施 +2%（至多 10 间）。
    pub fn elite_facility_count(
        &self,
        blueprint: &BaseBlueprint,
        instances: Option<&OperatorInstances>,
    ) -> u8 {
        blueprint
            .rooms
            .iter()
            .filter(|room| {
                let ops = self
                    .by_room
                    .get(&room.id.0)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                operators_for_facility_stat(room.kind, ops)
                    .iter()
                    .any(|op| is_elite_operator(instances, op))
            })
            .count()
            .min(255) as u8
    }

    pub fn apply_to_layout(&self, layout: &mut LayoutContext) {
        layout.power_workforce = self.power_workforce.clone();
        layout.control_workforce = self.control_workforce.clone();
        layout.control_operators = self.control_operators.clone();
        layout.base_workforce = self.effective_base_presence.clone();
        layout.base_tagged_members = self.base_tagged_members.clone();
        layout.training_assist = self.training_assist.clone();
        layout.rhine_life_in_base = self.rhine_life_in_base;
        layout.durin_in_base = self.durin_in_base;
        layout.platform_count_in_power = self.platform_count_in_power();
        layout.trade_workforce = self.trade_workforce.clone();
        layout.manu_workforce = self.manu_workforce.clone();
    }

    pub fn apply_cross_facility_stats(
        &self,
        layout: &mut LayoutContext,
        blueprint: &BaseBlueprint,
        instances: Option<&OperatorInstances>,
    ) {
        let mut trade_tagged_count_sum = HashMap::new();
        let mut trade_stations_tagged_gte = HashMap::new();
        let mut manu_tagged_count_sum = HashMap::new();

        for tag in CROSS_FACILITY_TAGS {
            let trade_sum = sum_tagged_in_facility_rooms(
                instances,
                blueprint,
                &self.by_room,
                FacilityKind::TradePost,
                tag,
            );
            if trade_sum > 0 {
                trade_tagged_count_sum.insert((*tag).to_string(), trade_sum);
            }
            let stations_gte3 = count_facility_rooms_tagged_gte(
                instances,
                blueprint,
                &self.by_room,
                FacilityKind::TradePost,
                tag,
                3,
            );
            if stations_gte3 > 0 {
                trade_stations_tagged_gte
                    .insert(trade_station_tagged_gte_key(tag, 3), stations_gte3);
            }
            let manu_sum = sum_tagged_in_facility_rooms(
                instances,
                blueprint,
                &self.by_room,
                FacilityKind::Factory,
                tag,
            );
            if manu_sum > 0 {
                manu_tagged_count_sum.insert((*tag).to_string(), manu_sum);
            }
        }

        layout.trade_tagged_count_sum = trade_tagged_count_sum;
        layout.trade_stations_tagged_gte = trade_stations_tagged_gte;
        layout.manu_tagged_count_sum = manu_tagged_count_sum;
    }

    pub fn layout_for_power_room(
        &self,
        base: &LayoutContext,
        room_id: &RoomId,
        operator_name: &str,
        instances: Option<&OperatorInstances>,
    ) -> LayoutContext {
        crate::profile::record_resolve_construction(0, 1, 0, 0, 1);
        let mut layout = base.clone();
        if base.auto_rotation {
            return layout;
        }
        let (other_power_has_platform, other_platform_in_power, other_laterano_in_power) =
            self.power_room_flags(room_id, operator_name, instances);
        layout.other_power_has_platform = other_power_has_platform;
        layout.other_platform_in_power = other_platform_in_power;
        layout.other_laterano_in_power = other_laterano_in_power;
        layout
    }

    pub(crate) fn power_room_flags(
        &self,
        room_id: &RoomId,
        operator_name: &str,
        instances: Option<&OperatorInstances>,
    ) -> (bool, bool, bool) {
        (
            self.other_power_has_platform(room_id),
            self.other_platform_in_power(instances, room_id, operator_name),
            self.other_laterano_in_power(instances, room_id, operator_name),
        )
    }
}

pub fn is_platform_operator(instances: Option<&OperatorInstances>, name: &str) -> bool {
    name_has_tag(instances, name, TAG_PLATFORM_OPERATOR)
}

pub fn is_elite_operator(instances: Option<&OperatorInstances>, op: &AssignedOperator) -> bool {
    name_has_tag(instances, &op.name, TAG_ELITE_OPERATOR)
}

/// 任一档位的实例带该 tag 即成立（身份类 tag 与练度无关）。
fn name_has_tag(instances: Option<&OperatorInstances>, name: &str, tag: &str) -> bool {
    let Some(instances) = instances else {
        return false;
    };
    [
        crate::tier::PromotionTier::Tier0,
        crate::tier::PromotionTier::TierUp,
    ]
    .into_iter()
    .filter_map(|tier| instances.get(name, tier))
    .any(|inst| inst.tags.iter().any(|t| t == tag))
}

fn operator_has_tag(
    instances: Option<&OperatorInstances>,
    op: &AssignedOperator,
    tag: &str,
) -> bool {
    let Some(instances) = instances else {
        return false;
    };
    instances
        .tags_for(&op.name, op.tier())
        .iter()
        .any(|t| t == tag)
}

fn count_tagged_in_base_excluding(
    instances: Option<&OperatorInstances>,
    names: &[String],
    exclude: &[String],
    tag: &str,
    cap: u8,
) -> u8 {
    let Some(instances) = instances else {
        return 0;
    };
    names
        .iter()
        .filter(|name| !exclude.iter().any(|e| e == *name))
        .filter(|name| {
            for tier in [
                crate::tier::PromotionTier::Tier0,
                crate::tier::PromotionTier::TierUp,
            ] {
                if let Some(inst) = instances.get(name, tier) {
                    if inst.tags.iter().any(|t| t == tag) {
                        return true;
                    }
                }
            }
            false
        })
        .count()
        .min(cap as usize) as u8
}

fn sum_tagged_in_facility_rooms(
    instances: Option<&OperatorInstances>,
    blueprint: &BaseBlueprint,
    by_room: &HashMap<String, Vec<AssignedOperator>>,
    kind: FacilityKind,
    tag: &str,
) -> u8 {
    blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == kind)
        .map(|room| {
            let ops = by_room.get(&room.id.0).map(|v| v.as_slice()).unwrap_or(&[]);
            ops.iter()
                .filter(|op| operator_has_tag(instances, op, tag))
                .count() as u8
        })
        .sum()
}

fn count_facility_rooms_tagged_gte(
    instances: Option<&OperatorInstances>,
    blueprint: &BaseBlueprint,
    by_room: &HashMap<String, Vec<AssignedOperator>>,
    kind: FacilityKind,
    tag: &str,
    min: u8,
) -> u8 {
    blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == kind)
        .filter(|room| {
            let ops = by_room.get(&room.id.0).map(|v| v.as_slice()).unwrap_or(&[]);
            let n = ops
                .iter()
                .filter(|op| operator_has_tag(instances, op, tag))
                .count() as u8;
            n >= min
        })
        .count()
        .min(255) as u8
}
