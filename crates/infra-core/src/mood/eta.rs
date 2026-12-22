//! 班次 ETA：给定一套 assignment，算出每个在岗生产/功能干员的净消耗与可工作时长，
//! 班次 ETA = 所有在岗干员里最小的可工作时长（第一个耗尽心情的人决定换班）。
//!
//! 只统计工作设施（贸易/制造/发电/办公/中枢/会客）；宿舍是回复侧，不计入 ETA。
//! 跨设施组合由组内消耗最快者决定——这里自然通过「全局取 min」体现。

use serde::Serialize;

use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::instances::OperatorInstances;
use crate::layout::{BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext, RoomProduct};
use crate::skill_table::SkillTable;
use crate::types::{Action, AtomScope, Condition, Phase, RecipeKind, Selector};

use super::drain::{try_control_tag_drain, try_operator_net_drain_with_context, DrainInputs};
use super::{facility_key, MoodModel};

const ABYSSAL_CONTROL_RECOVERY_BUFF: &str = "control_mp_aegir1[000]";
const TAG_ABYSSAL: &str = "cc.g.abyssal";

/// 单个在岗干员的 ETA 明细。
#[derive(Debug, Clone, Serialize)]
pub struct OperatorEta {
    pub name: String,
    pub room_id: String,
    /// 净每小时心情消耗 `x`。
    pub drain_per_hour: f64,
    /// 满心情可工作时长（小时）；`x ≤ 0` 时为 `None`（在岗即回复，不成为瓶颈）。
    pub workable_hours: Option<f64>,
}

/// 一个班次的 ETA 报告。
#[derive(Debug, Clone, Serialize)]
pub struct ShiftEta {
    pub per_op: Vec<OperatorEta>,
    /// 瓶颈干员名（可工作时长最短者）；全员无限时为 `None`。
    pub bottleneck: Option<String>,
    /// 班次 ETA（小时）= 最短可工作时长；无有限瓶颈时为 `None`。
    pub eta_hours: Option<f64>,
}

fn recipe_key(recipe: RecipeKind) -> Option<&'static str> {
    match recipe {
        RecipeKind::Gold => Some("gold"),
        RecipeKind::BattleRecord => Some("battle_record"),
        RecipeKind::Originium => Some("originium"),
        RecipeKind::All => None,
    }
}

/// 计算一套 assignment 的班次 ETA。
pub fn shift_eta(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> ShiftEta {
    try_shift_eta(model, blueprint, assignment).expect("shift_eta arithmetic must be finite")
}

pub fn try_shift_eta(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> Result<ShiftEta> {
    try_shift_eta_inner(model, blueprint, assignment, None, None)
}

/// Contextual ETA used by scheduling. Operator capabilities and actual
/// outside-dorm presence are needed for conditional control-center mood rules.
pub fn shift_eta_with_instances(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &crate::instances::OperatorInstances,
) -> ShiftEta {
    try_shift_eta_with_instances(model, blueprint, assignment, instances)
        .expect("shift_eta_with_instances arithmetic must be finite")
}

pub fn try_shift_eta_with_instances(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &crate::instances::OperatorInstances,
) -> Result<ShiftEta> {
    try_shift_eta_in_context(model, blueprint, assignment, Some(instances))
}

pub(crate) fn try_shift_eta_with_runtime(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<ShiftEta> {
    let human_fireworks =
        try_resolve_mood_fireworks(model, blueprint, assignment, instances, table)?;
    try_shift_eta_inner(
        model,
        blueprint,
        assignment,
        Some(instances),
        Some(human_fireworks),
    )
}

/// ETA with optional operator-instance context. `None` skips instance-driven
/// rules (sui / abyssal). These compatibility APIs use only scenario fireworks,
/// since they do not have a skill table to settle the active producers.
pub fn shift_eta_in_context(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&crate::instances::OperatorInstances>,
) -> ShiftEta {
    try_shift_eta_in_context(model, blueprint, assignment, instances)
        .expect("shift_eta_in_context arithmetic must be finite")
}

pub fn try_shift_eta_in_context(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&crate::instances::OperatorInstances>,
) -> Result<ShiftEta> {
    try_shift_eta_inner(model, blueprint, assignment, instances, None)
}

impl ShiftEta {
    /// Per-operator detail for `name` in `room_id`, if that operator works there.
    pub fn operator_in_room(&self, name: &str, room_id: &str) -> Option<&OperatorEta> {
        self.per_op
            .iter()
            .find(|op| op.name == name && op.room_id == room_id)
    }
}

/// Single-shift work budget: mood above the rest threshold (clamped at 0) must
/// cover `drain_per_hour * hours`.
pub fn fits_work_budget(
    model: &MoodModel,
    available_mood: f64,
    drain_per_hour: f64,
    hours: f64,
) -> bool {
    let budget = (available_mood - model.rest_threshold).max(0.0);
    drain_per_hour * hours <= budget + 1e-9
}

pub(crate) fn try_fits_work_budget(
    model: &MoodModel,
    available_mood: f64,
    drain_per_hour: f64,
    hours: f64,
) -> Result<bool> {
    if !available_mood.is_finite()
        || !model.rest_threshold.is_finite()
        || !drain_per_hour.is_finite()
        || !hours.is_finite()
    {
        return Err(Error::msg(format!(
            "non-finite work budget inputs: available={available_mood}, rest_threshold={}, drain={drain_per_hour}, hours={hours}",
            model.rest_threshold
        )));
    }
    let needed = drain_per_hour * hours;
    let budget = (available_mood - model.rest_threshold).max(0.0);
    if !needed.is_finite() || !budget.is_finite() {
        return Err(Error::msg(format!(
            "work budget arithmetic overflow: drain={drain_per_hour}, hours={hours}, available={available_mood}"
        )));
    }
    Ok(needed <= budget + 1e-9)
}

pub(crate) fn control_context_for_eta(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> (bool, Vec<(String, u8)>) {
    // 中枢是否满 5 人 → 全局 −0.25。
    let full_control = assignment
        .iter_rooms()
        .find(|r| {
            blueprint
                .room(&r.room_id)
                .is_some_and(|bp| bp.kind == FacilityKind::ControlCenter)
        })
        .is_some_and(|r| r.operators.len() >= 5);

    let control_ops: Vec<(String, u8)> = assignment
        .control_operators()
        .iter()
        .map(|o| (o.name.clone(), o.elite))
        .collect();

    (full_control, control_ops)
}

pub(crate) fn try_resolve_mood_fireworks(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<u32> {
    if !uses_dynamic_mood_fireworks(model, assignment) {
        return Ok(0);
    }
    if let Some(fireworks) = lightweight_fireworks(model, blueprint, assignment, instances, table)?
    {
        return Ok(fireworks);
    }
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        model.mood_cap,
    )?;
    Ok(layout.global.get_u32(GlobalResourceKey::HumanFireworks))
}

fn is_fireworks(key: &str) -> bool {
    GlobalResourceKey::parse(key) == Some(GlobalResourceKey::HumanFireworks)
}

#[derive(Clone, Copy)]
struct FireworksTable {
    supported: bool,
    max_power_skill: f64,
}

impl FireworksTable {
    fn inspect(table: &SkillTable) -> Self {
        let mut result = Self {
            supported: !crate::global_resource::CONVERSIONS.iter().any(|rule| {
                rule.from == GlobalResourceKey::HumanFireworks
                    || rule.to == GlobalResourceKey::HumanFireworks
            }),
            max_power_skill: 0.,
        };
        for skill in table.skills() {
            let mut power_bound = 0.;
            for atom in &skill.atoms {
                if skill.facility == "power"
                    && matches!(atom.phase, Phase::Constant | Phase::EffVar)
                {
                    let bound = match &atom.action {
                        Action::AddFlatEff { value, .. } => value.abs(),
                        Action::AddFlatEffFromSelector {
                            multiplier, cap, ..
                        } => {
                            let scale = match atom.selector {
                                Some(Selector::DroneCap) => f64::from(u32::MAX),
                                Some(Selector::DormLevelSum) => f64::from(u16::MAX),
                                _ => 255.,
                            };
                            let bound = (scale * multiplier.abs()).next_up();
                            if !bound.is_finite() || cap.is_some_and(|cap| !cap.is_finite()) {
                                f64::INFINITY
                            } else {
                                match cap {
                                    Some(cap) if *multiplier >= 0. && *cap >= 0. => bound.min(*cap),
                                    Some(cap) => bound.max(cap.abs()),
                                    None => bound,
                                }
                            }
                        }
                        _ => 0.,
                    };
                    power_bound = if bound.is_finite() {
                        (power_bound + bound).next_up()
                    } else {
                        f64::INFINITY
                    };
                }
                if atom.phase != Phase::StateWrite {
                    continue;
                }
                match &atom.action {
                    Action::StateConvert { to, .. }
                        if atom.scope == AtomScope::Global && is_fireworks(to) =>
                    {
                        result.supported = false;
                    }
                    Action::StateProduce { key, .. } if is_fireworks(key) => {
                        if skill.facility == "control" {
                            result.supported &= matches!(
                                atom.condition,
                                None | Some(
                                    Condition::MoodAbove { .. }
                                        | Condition::MoodAboveOrEq { .. }
                                        | Condition::MoodBelow { .. }
                                        | Condition::MoodBelowOrEq { .. }
                                )
                            ) && matches!(
                                atom.selector,
                                None | Some(
                                    Selector::DormOccupantCount
                                        | Selector::SuiNonDormOperatorCount
                                        | Selector::CappedSuiNonDormOperatorCount { .. }
                                )
                            );
                        }
                        if atom.scope == AtomScope::Global {
                            result.supported &= matches!(
                                atom.selector,
                                None | Some(
                                    Selector::DormOccupantCount
                                        | Selector::FacilityLevel
                                        | Selector::FacilityLevelMinusOne
                                        | Selector::RoomOperatorCount
                                )
                            );
                        }
                    }
                    _ => {}
                }
            }
            result.max_power_skill = result.max_power_skill.max(power_bound);
        }
        result
    }
}

thread_local! {
    static FIREWORKS_TABLE: std::cell::Cell<Option<(u64, FireworksTable)>> = const {
        std::cell::Cell::new(None)
    };
}

fn lightweight_fireworks(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<Option<u32>> {
    let capabilities = FIREWORKS_TABLE.with(|cache| match cache.get() {
        Some((id, inspected)) if id == table.identity() => inspected,
        _ => {
            let inspected = FireworksTable::inspect(table);
            cache.set(Some((table.identity(), inspected)));
            inspected
        }
    });
    let hours = assignment.work_hours.unwrap_or(24.);
    if !capabilities.supported
        || !hours.is_finite()
        || hours <= 0.
        || hours > 168.
        || !(0. ..=255.).contains(&model.mood_cap)
    {
        return Ok(None);
    }
    blueprint.validate()?;
    let registry = crate::support_facility::SupportRegistry::load_default_shared()?;
    for room in &blueprint.rooms {
        let ops = assignment.operators_in(&room.id);
        match room.kind {
            FacilityKind::PowerPlant => {
                // Power settlement publishes VirtualPower only. A conservative
                // efficiency range check preserves fallible power settlement.
                if ops.iter().any(|op| {
                    let count = instances.resolve_power_buff_ids(&op.name, op.tier()).len();
                    count > 0 && count as f64 * capabilities.max_power_skill > 100_000_000.
                }) {
                    return Ok(None);
                }
            }
            FacilityKind::Office | FacilityKind::MeetingRoom => {
                if ops.len() > room.operator_capacity()
                    || ops
                        .iter()
                        .enumerate()
                        .any(|(i, op)| ops[..i].iter().any(|prev| prev.name == op.name))
                {
                    return Ok(None);
                }
                if room.kind == FacilityKind::Office && registry.entries.iter().any(|entry| {
                    entry.facility == crate::support_facility::SupportFacility::Office
                        && ops.iter().any(|op| op.name == entry.operator)
                        && entry.effects.iter().any(|effect| {
                            matches!(effect, crate::support_facility::SupportEffect::SpeedPerState { state, step, .. }
                                if *step <= 0. || GlobalResourceKey::parse(state).is_none())
                        })
                }) {
                    return Ok(None);
                }
            }
            _ => {}
        }
    }

    let sui = |name: &str| {
        use crate::tier::PromotionTier::{Tier0, TierUp};
        [Tier0, TierUp].into_iter().any(|tier| {
            instances
                .get(name, tier)
                .is_some_and(|instance| instance.tags.iter().any(|tag| tag == "cc.g.sui"))
        })
    };
    let non_dorm_sui = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind != FacilityKind::Dormitory)
        .flat_map(|room| assignment.operators_in(&room.id))
        .filter(|op| sui(&op.name))
        .count()
        + usize::from(
            assignment
                .training_assist
                .as_ref()
                .is_some_and(|op| sui(&op.name))
                && blueprint
                    .rooms
                    .iter()
                    .any(|room| room.kind == FacilityKind::TrainingRoom),
        );
    let mut layout = LayoutContext {
        global: blueprint.initial_global_pool(),
        dorm_occupant_count: blueprint
            .scenario
            .dorm_occupant_count
            .unwrap_or(crate::layout::DEFAULT_DORM_OCCUPANT_COUNT),
        sui_non_dorm_operator_count: u8::try_from(non_dorm_sui).unwrap_or(u8::MAX),
        ..LayoutContext::default()
    };
    let control: Vec<_> = assignment
        .control_operators()
        .into_iter()
        .filter_map(|op| {
            let mut buffs = instances.resolve_control_buff_ids(&op.name, op.tier());
            buffs.retain(|id| {
                table.get(id).is_some_and(|skill| {
                    skill.atoms.iter().any(|atom| {
            atom.phase == Phase::StateWrite
                && matches!(&atom.action, Action::StateProduce { key, .. } if is_fireworks(key))
        })
                })
            });
            (!buffs.is_empty())
                .then(|| crate::control::ControlOperator::new(op.name, op.elite, buffs))
        })
        .collect();
    if !control.is_empty() {
        layout.global =
            crate::control::solve_control_with_layout(&control, model.mood_cap, &layout, table)
                .global;
    }
    let mut atoms = crate::cross_facility::collect_global_atoms(
        blueprint, assignment, instances, table, &layout,
    );
    atoms.retain(|entry| {
        entry.atom.phase == Phase::StateWrite
            && matches!(&entry.atom.action, Action::StateProduce { key, .. } if is_fireworks(key))
    });
    let snapshot =
        crate::cross_facility::orchestrate_global_atoms(&atoms, &layout, layout.global.clone());
    Ok(Some(
        snapshot.global.get_u32(GlobalResourceKey::HumanFireworks),
    ))
}

pub(crate) fn uses_dynamic_mood_fireworks(model: &MoodModel, assignment: &BaseAssignment) -> bool {
    !assignment.auto_rotation
        && model.control_global_recovery.iter().any(|entry| {
            entry.human_fireworks_step.is_some()
                && assignment
                    .control_operators()
                    .iter()
                    .any(|op| op.name == entry.name && op.elite >= entry.elite)
        })
}

fn scenario_fireworks(blueprint: &BaseBlueprint, assignment: &BaseAssignment) -> u32 {
    if assignment.auto_rotation {
        0
    } else {
        blueprint
            .initial_global_pool()
            .get_u32(GlobalResourceKey::HumanFireworks)
    }
}

/// 仅计算单个非中枢工作房（如会客室/办公室）内指定干员列表的每小时净心情消耗。
/// 严格复刻 `shift_eta_with_instances` 的公式与浮点顺序；遇到 `ControlCenter` 或
/// 非工作设施时返回 `None`，由调用方回退整班 ETA。
#[allow(dead_code)]
pub(crate) fn room_operators_drain_per_hour_with_context(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    room_id: &crate::layout::RoomId,
    operators: &[crate::layout::AssignedOperator],
    full_control: bool,
    control_ops: &[(String, u8)],
) -> Option<Vec<f64>> {
    try_room_operators_drain_per_hour_with_context(
        model,
        blueprint,
        instances,
        room_id,
        operators,
        full_control,
        control_ops,
        None,
    )
    .expect("room operator drain arithmetic must be finite")
}

pub(crate) fn try_room_operators_drain_per_hour_with_context(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    instances: &crate::instances::OperatorInstances,
    room_id: &crate::layout::RoomId,
    operators: &[crate::layout::AssignedOperator],
    full_control: bool,
    control_ops: &[(String, u8)],
    human_fireworks: Option<u32>,
) -> Result<Option<Vec<f64>>> {
    let Some(bp) = blueprint.room(room_id) else {
        return Ok(None);
    };
    if facility_key(bp.kind).is_none()
        || bp.kind == FacilityKind::Dormitory
        || bp.kind == FacilityKind::ControlCenter
    {
        return Ok(None);
    }
    let recipe = match bp.product.as_ref() {
        Some(RoomProduct::Factory { recipe }) => recipe_key(*recipe),
        _ => None,
    };
    let room_ops: Vec<(String, u8)> = operators
        .iter()
        .map(|o| (o.name.clone(), o.elite))
        .collect();
    let mut drains = Vec::with_capacity(operators.len());
    for op in operators {
        let inputs = DrainInputs {
            name: &op.name,
            elite: op.elite,
            facility: bp.kind,
            room_ops: &room_ops,
            full_control,
            control_ops,
            recipe,
        };
        let sui_member = instances
            .tags_for(&op.name, op.tier())
            .iter()
            .any(|tag| tag == "cc.g.sui");
        drains.push(try_operator_net_drain_with_context(
            model,
            &inputs,
            sui_member,
            human_fireworks,
        )?);
    }
    Ok(Some(drains))
}

/// 仅计算单个目标房间内干员的每小时净心情消耗（带实例上下文），
/// 与 `shift_eta_with_instances` 中该房间干员的 `drain_per_hour` 严格等价。
pub fn room_operator_drains_with_instances(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &crate::instances::OperatorInstances,
    room_id: &crate::layout::RoomId,
) -> Option<Vec<f64>> {
    try_room_operator_drains_with_instances(model, blueprint, assignment, instances, room_id)
        .expect("room_operator_drains_with_instances arithmetic must be finite")
}

pub fn try_room_operator_drains_with_instances(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &crate::instances::OperatorInstances,
    room_id: &crate::layout::RoomId,
) -> Result<Option<Vec<f64>>> {
    let Some(bp) = blueprint.room(room_id) else {
        return Ok(None);
    };
    if facility_key(bp.kind).is_none() || bp.kind == FacilityKind::Dormitory {
        return Ok(None);
    }
    if bp.kind == FacilityKind::ControlCenter {
        let eta = try_shift_eta_with_instances(model, blueprint, assignment, instances)?;
        let drains = assignment
            .operators_in(room_id)
            .iter()
            .filter_map(|op| {
                eta.operator_in_room(&op.name, &room_id.0)
                    .map(|detail| detail.drain_per_hour)
            })
            .collect();
        return Ok(Some(drains));
    }
    let (full_control, control_ops) = control_context_for_eta(blueprint, assignment);
    try_room_operators_drain_per_hour_with_context(
        model,
        blueprint,
        instances,
        room_id,
        assignment.operators_in(room_id),
        full_control,
        &control_ops,
        Some(scenario_fireworks(blueprint, assignment)),
    )
}

fn try_shift_eta_inner(
    model: &MoodModel,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&crate::instances::OperatorInstances>,
    human_fireworks: Option<u32>,
) -> Result<ShiftEta> {
    let (full_control, control_ops) = control_context_for_eta(blueprint, assignment);
    let human_fireworks =
        human_fireworks.or_else(|| Some(scenario_fireworks(blueprint, assignment)));

    let abyssal_outside_dorm = instances.map_or(0, |instances| {
        let names: std::collections::HashSet<&str> = assignment
            .iter_rooms()
            .filter(|room| {
                blueprint
                    .room(&room.room_id)
                    .is_some_and(|room| room.kind != FacilityKind::Dormitory)
            })
            .flat_map(|room| &room.operators)
            .chain(assignment.training_assist.iter())
            .filter(|operator| {
                instances
                    .tags_for(&operator.name, operator.tier())
                    .iter()
                    .any(|tag| tag == TAG_ABYSSAL)
            })
            .map(|operator| operator.name.as_str())
            .collect();
        names.len()
    });
    let abyssal_control_recovery = instances.is_some_and(|instances| {
        assignment.control_operators().iter().any(|operator| {
            instances
                .resolve_control_buff_ids(&operator.name, operator.tier())
                .iter()
                .any(|buff_id| buff_id == ABYSSAL_CONTROL_RECOVERY_BUFF)
        })
    });

    let mut per_op: Vec<OperatorEta> = Vec::new();

    for room in assignment.iter_rooms() {
        let Some(bp) = blueprint.room(&room.room_id) else {
            continue;
        };
        // 只算工作设施（能映射到 mood 设施键的）；宿舍/训练/加工跳过。
        if facility_key(bp.kind).is_none() || bp.kind == FacilityKind::Dormitory {
            continue;
        }
        let recipe = match bp.product.as_ref() {
            Some(RoomProduct::Factory { recipe }) => recipe_key(*recipe),
            _ => None,
        };
        let room_ops: Vec<(String, u8)> = room
            .operators
            .iter()
            .map(|o| (o.name.clone(), o.elite))
            .collect();

        for op in &room.operators {
            let inputs = DrainInputs {
                name: &op.name,
                elite: op.elite,
                facility: bp.kind,
                room_ops: &room_ops,
                full_control,
                control_ops: &control_ops,
                recipe,
            };
            let sui_member = instances.is_some_and(|instances| {
                instances
                    .tags_for(&op.name, op.tier())
                    .iter()
                    .any(|tag| tag == "cc.g.sui")
            });
            let mut x =
                try_operator_net_drain_with_context(model, &inputs, sui_member, human_fireworks)?;
            if bp.kind == FacilityKind::ControlCenter {
                let buffs = instances
                    .map(|instances| instances.resolve_control_buff_ids(&op.name, op.tier()))
                    .unwrap_or_default();
                x = try_control_tag_drain(
                    x,
                    abyssal_control_recovery,
                    &buffs,
                    abyssal_outside_dorm,
                )?;
            }
            let hours = if x <= 0.0 {
                None
            } else {
                let workable = model.workable_mood();
                let h = workable / x;
                if !workable.is_finite() || workable < 0.0 || !h.is_finite() {
                    return Err(Error::msg(format!(
                        "shift_eta workable hours overflow for {} in {} (workable={workable}, drain={x})",
                        op.name, room.room_id.0
                    )));
                }
                Some(h)
            };
            per_op.push(OperatorEta {
                name: op.name.clone(),
                room_id: room.room_id.0.clone(),
                drain_per_hour: x,
                workable_hours: hours,
            });
        }
    }

    // 瓶颈：可工作时长最短者。
    let bottleneck_op = per_op
        .iter()
        .filter_map(|o| o.workable_hours.map(|h| (o.name.clone(), h)))
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    let (bottleneck, eta_hours) = match bottleneck_op {
        Some((name, h)) => (Some(name), Some(h)),
        None => (None, None),
    };

    Ok(ShiftEta {
        per_op,
        bottleneck,
        eta_hours,
    })
}
