use std::collections::HashMap;

use crate::instances::OperatorInstances;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::context::trade_station_tagged_gte_key;
use crate::layout::LayoutContext;

/// 设施成员统计范围：所有已建模设施槽位（含会客室、中枢全部 5 席）均计入；
/// 游戏中的「活动室」与「基建副手」未在 `FacilityKind` 中建模。
pub(crate) fn operators_for_facility_stat<T>(_kind: FacilityKind, ops: &[T]) -> &[T] {
    ops
}

/// 基内成员条件及莱茵/杜林/标签统计的房间范围：所有已建模设施房间（含会客室与宿舍）均计入；
/// 独立字段 `training_assist`（训练室协助位）亦属于正常在岗进驻干员，由调用方合并计入。
pub(crate) fn operators_for_base_presence<T>(_kind: FacilityKind, ops: &[T]) -> &[T] {
    ops
}

/// 基建内杜林族干员的唯一在岗口径：涵盖全部蓝图房间（含会客室、宿舍等）与独立训练室协助位，按姓名去重。
pub(crate) fn base_durin_names<'a>(
    blueprint: &BaseBlueprint,
    assignment: &'a BaseAssignment,
    instances: &OperatorInstances,
) -> std::collections::HashSet<&'a str> {
    blueprint
        .rooms
        .iter()
        .flat_map(|room| assignment.operators_in(&room.id))
        .chain(assignment.training_assist.iter())
        .filter(|op| operator_has_tag(Some(instances), op, TAG_DURIN))
        .map(|op| op.name.as_str())
        .collect()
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
    /// 有效“在基建内”presence：涵盖全部已建模设施房间（含会客室、宿舍）与训练室协助位，按姓名去重。
    pub effective_base_presence: Vec<String>,
    pub base_tagged_members: HashMap<String, std::collections::HashSet<String>>,
    pub rhine_life_in_base: u8,
    /// 基建内杜林族干员数（际崖居民；含会客室与训练室协助位，不含未建模的基建副手/活动室，至多 4）。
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

        if sui_training_room.is_none()
            && assignment
                .training_assist
                .as_ref()
                .is_some_and(|assist| name_has_tag(instances, &assist.name, TAG_SUI))
        {
            sui_facility_count = sui_facility_count.saturating_add(1);
            sui_non_dorm_operator_count = sui_non_dorm_operator_count.saturating_add(1);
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
        // 同名只算一次：base_workforce 可能来自场景默认值与调用方覆盖，不保证唯一。
        let mut effective_base_presence: Vec<String> = Vec::new();
        for name in &all_base_names {
            if !effective_base_presence.contains(name) {
                effective_base_presence.push(name.clone());
            }
        }
        for room in &blueprint.rooms {
            for op in operators_for_base_presence(room.kind, assignment.operators_in(&room.id)) {
                if !all_base_names.iter().any(|n| n == &op.name) {
                    all_base_names.push(op.name.clone());
                }
                if !effective_base_presence.iter().any(|name| name == &op.name) {
                    effective_base_presence.push(op.name.clone());
                }
            }
        }
        if let Some(assist) = &assignment.training_assist {
            if !all_base_names.iter().any(|n| n == &assist.name) {
                all_base_names.push(assist.name.clone());
            }
            if !effective_base_presence
                .iter()
                .any(|name| name == &assist.name)
            {
                effective_base_presence.push(assist.name.clone());
            }
        }

        // 莱茵技能的“基建内”：宿舍、会客室、加工站、训练室主位与协助位及所有已建模设施在岗干员均计入
        // （游戏中的基建副手与活动室未建模；effective_base_presence 已按姓名去重）。
        // 上限取 6：缪尔赛思读取时先减去自身再截到 5，娜斯提读取时含自身并截到 5。
        let rhine_life_in_base =
            count_tagged_in_base_excluding(instances, &effective_base_presence, &[], TAG_RHINE, 6);

        let durin_in_base = instances.map_or(0, |instances| {
            base_durin_names(blueprint, assignment, instances)
                .len()
                .min(4) as u8
        });

        // 通用标签读取消费全部最终物理进驻（含会客室、宿舍、训练室主位与训练室协助位），按姓名去重。
        let mut base_tagged_members: HashMap<String, std::collections::HashSet<String>> =
            HashMap::new();
        if let Some(instances) = instances {
            for operator in blueprint
                .rooms
                .iter()
                .flat_map(|room| {
                    operators_for_base_presence(room.kind, assignment.operators_in(&room.id))
                })
                .chain(assignment.training_assist.iter())
            {
                for tag in instances.tags_for(&operator.name, operator.tier()) {
                    base_tagged_members
                        .entry(tag)
                        .or_default()
                        .insert(operator.name.clone());
                }
            }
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

    /// 真言「精英小队」：基建内（不含未建模的基建副手、活动室）每有一间进驻精英干员的设施 +2%（至多 10 间）。
    /// 纳入会客室、中枢全 5 席以及训练室主/协助位；同一训练室的主位与协助位合并计为 1 间设施。
    pub fn elite_facility_count(
        &self,
        blueprint: &BaseBlueprint,
        instances: Option<&OperatorInstances>,
    ) -> u8 {
        let assist_is_elite = self
            .training_assist
            .iter()
            .any(|name| name_has_tag(instances, name, TAG_ELITE_OPERATOR));
        let training_room_id = blueprint
            .rooms
            .iter()
            .find(|room| room.kind == FacilityKind::TrainingRoom)
            .map(|room| &room.id);
        let mut count = blueprint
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
                    || (assist_is_elite && training_room_id == Some(&room.id))
            })
            .count();
        if assist_is_elite && training_room_id.is_none() {
            count += 1;
        }
        count.min(255) as u8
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
