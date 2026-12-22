mod specs;

pub use specs::{consumes, remaining_demand, room_buffs, supply, ALL_SUPPORT_SPECS};

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::control::apply_control_to_layout;
use crate::global_resource::GlobalResourceKey;
use crate::instances::OperatorInstances;
use crate::operbox::OperBox;
use crate::roster::OperatorProgress;
use crate::tier::PromotionTier;
use crate::types::{Action, Condition, Phase};
use crate::SkillTable;

use super::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext, RoomId,
    WorkforceIndex, TAG_DURIN, TAG_RHINE,
};

pub const ULPIANUS_NAME: &str = "乌尔比安";
pub(crate) const PERCEPTION_CONSUMER_OPERATORS: [&str; 2] = ["迷迭香", "黑键"];
const OFFICE_MEMORY_FRAGMENT_BUFF: &str = "office_memory_fragment[000]";

pub(crate) fn is_perception_consumer_operator(name: &str) -> bool {
    PERCEPTION_CONSUMER_OPERATORS.contains(&name)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_allows_perception_consumers(
    plan: &super::AssignmentPlan,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    shift_excluded: Option<&HashSet<String>>,
) -> bool {
    if !plan.perception_deferred_eligible || plan.auto_rotation {
        return false;
    }
    let Some(excluded) = shift_excluded else {
        return true;
    };
    let empty = BaseAssignment::default();
    perception_chain_eligible(
        blueprint,
        &empty,
        operbox,
        instances,
        table,
        mood,
        excluded,
        &plan.skipped_system_ids,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferredSupportId {
    SenshiDormSupport,
    UlpianusDormAnchor,
    DreamHighestDormSupport,
    PerceptionHighestDormSupport,
    PerceptionMaxOccupancyDormSupport,
    DurinTradeSupport,
    SeesCrossStationSupport,
    RhineCrossStationSupport,
    SuiProactiveFill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchPolicy {
    AlwaysIfActiveConsumer,
    RequiresProactiveFlag,
}

impl SwitchPolicy {
    pub const fn is_enabled(self, support_combinations_enable: bool, auto_rotation: bool) -> bool {
        !auto_rotation
            && (matches!(self, Self::AlwaysIfActiveConsumer) || support_combinations_enable)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerStrategy {
    HighestLevelDorm,
    MaxOccupancyDorm,
    DormThenWorkshop,
    SeesOperatorSpecific,
    DormWorkshopRecycle,
    WorkshopOnly,
}

#[derive(Debug, Clone, Copy)]
pub struct SupportSpec {
    pub id: DeferredSupportId,
    pub switch_policy: SwitchPolicy,
    pub container: ContainerStrategy,
}

impl SupportSpec {
    const fn new(
        id: DeferredSupportId,
        switch_policy: SwitchPolicy,
        container: ContainerStrategy,
    ) -> Self {
        Self {
            id,
            switch_policy,
            container,
        }
    }
}

pub fn registry() -> &'static [SupportSpec; 9] {
    &ALL_SUPPORT_SPECS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeferredSupportPlacement {
    pub support_id: DeferredSupportId,
    pub operator_name: String,
    pub room_id: RoomId,
    pub is_training_assist: bool,
    pub consumer_evidence: Vec<String>,
}

pub(super) struct OptimisticSupports<'a> {
    pub operbox: &'a OperBox,
    pub support_combinations_enable: bool,
    pub excluded_supply: &'a HashSet<String>,
    pub assume_four_durin: bool,
    pub perception_only: bool,
    pub project_rosemary_for_trade: bool,
}

thread_local! {
    static PERCEPTION_PROJECTION_ELIGIBLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The shift pipeline resolves its optimistic snapshots synchronously on the owning thread.
#[must_use]
pub(crate) struct PerceptionProjectionScope {
    previous: bool,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub(crate) fn enter_perception_projection(eligible: bool) -> PerceptionProjectionScope {
    PerceptionProjectionScope {
        previous: PERCEPTION_PROJECTION_ELIGIBLE.replace(eligible),
        _thread_bound: std::marker::PhantomData,
    }
}

impl Drop for PerceptionProjectionScope {
    fn drop(&mut self) {
        PERCEPTION_PROJECTION_ELIGIBLE.set(self.previous);
    }
}

pub(crate) fn perception_projection_is_eligible() -> bool {
    PERCEPTION_PROJECTION_ELIGIBLE.get()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn project_optimistic_support_layout(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    input: &OptimisticSupports<'_>,
    workforce: &mut WorkforceIndex,
    layout: &mut LayoutContext,
    active_buffs: &mut HashSet<(String, String)>,
) {
    use DeferredSupportId::*;

    let occupied = assignment.occupied_operator_names();
    let mut present: HashSet<_> = workforce.effective_base_presence.iter().cloned().collect();
    let (mut max_dorm_level, mut max_dorm_beds, mut free_workshops) = (0, 0, 0);
    for room in &blueprint.rooms {
        if room.kind == FacilityKind::Dormitory {
            max_dorm_level = max_dorm_level.max(room.dorm_skill_level());
            max_dorm_beds = max_dorm_beds.max(room.dorm_bed_count());
        } else if room.kind == FacilityKind::Workshop && !workforce.by_room.contains_key(&room.id.0)
        {
            free_workshops += 1;
        }
    }
    let enabled: Vec<_> = registry()
        .iter()
        .filter(|spec| {
            spec.switch_policy
                .is_enabled(input.support_combinations_enable, false)
                && (spec.id != DurinTradeSupport || input.assume_four_durin)
                && (!input.perception_only
                    || matches!(
                        spec.id,
                        PerceptionHighestDormSupport | PerceptionMaxOccupancyDormSupport
                    ))
        })
        .collect();
    let mut idle_sui = 0usize;
    let makoto = "结城理";
    if input.support_combinations_enable
        && input.operbox.admits_facility(makoto, FacilityKind::Factory)
        && input
            .operbox
            .progress_of(makoto)
            .is_some_and(|progress| progress.elite >= 2)
        && !occupied.contains(makoto)
        && !input.excluded_supply.contains(makoto)
    {
        workforce.manu_workforce.push(makoto.to_owned());
    }

    let mut projected_outputs = HashSet::new();
    for (name, progress) in owned_operators(input.operbox) {
        if occupied.contains(name) || input.excluded_supply.contains(name) {
            continue;
        }
        let op = AssignedOperator::from_progress(name, *progress);
        let tags = instances.tags_for(name, op.tier());
        let mut qualifies = false;
        for spec in &enabled {
            if !specs::supply_with_tags(spec.id, &op, instances, table, &tags) {
                continue;
            }
            qualifies = true;
            if let Some((key, amount, buff)) =
                specs::optimistic_dorm_output(spec.id, name, max_dorm_level, max_dorm_beds)
            {
                if projected_outputs.insert((name, key)) {
                    layout.global.add(key, f64::from(amount));
                }
                active_buffs.insert((name.to_owned(), buff.to_owned()));
                if op.elite >= 2 && name == "爱丽丝" {
                    for bid in instances.resolve_dorm_buff_ids(name, op.tier()) {
                        if crate::global_resource::CONVERSIONS
                            .iter()
                            .any(|conv| conv.converter_buff_id == bid)
                        {
                            active_buffs.insert((name.to_owned(), bid));
                        }
                    }
                }
            }
            idle_sui += usize::from(spec.id == SuiProactiveFill);
        }
        if qualifies {
            if present.insert(name.to_owned()) {
                workforce.effective_base_presence.push(name.to_owned());
                if tags.iter().any(|tag| tag == TAG_RHINE) {
                    workforce.rhine_life_in_base = (workforce.rhine_life_in_base + 1).min(6);
                }
            }
            if input.assume_four_durin && tags.iter().any(|tag| tag == TAG_DURIN) {
                workforce.durin_in_base = (workforce.durin_in_base + 1).min(4);
            }
            for tag in tags {
                workforce
                    .base_tagged_members
                    .entry(tag)
                    .or_default()
                    .insert(name.to_owned());
            }
        }
    }

    if !input.perception_only {
        let can_project = |name, facility| {
            !occupied.contains(name)
                && !input.excluded_supply.contains(name)
                && input.operbox.admits_facility(name, facility)
                && input
                    .operbox
                    .progress_of(name)
                    .is_some_and(|op| op.elite >= 2)
        };
        if perception_projection_is_eligible() {
            if can_project("絮雨", FacilityKind::Office) {
                let office_level = blueprint
                    .rooms_of(FacilityKind::Office)
                    .into_iter()
                    .filter(|room| {
                        room.level >= 2
                            && workforce
                                .by_room
                                .get(&room.id.0)
                                .is_none_or(|ops| ops.iter().all(|op| op.name == "絮雨"))
                    })
                    .map(|room| room.level)
                    .max();
                if let Some(level) = office_level {
                    layout.global.add(
                        GlobalResourceKey::MemoryFragment,
                        f64::from(level - 1) * 10.0,
                    );
                    active_buffs.insert(("絮雨".into(), OFFICE_MEMORY_FRAGMENT_BUFF.into()));
                }
            }
            if !occupied.contains("夕")
                && !input.excluded_supply.contains("夕")
                && input.operbox.owns("夕")
                && input
                    .operbox
                    .admits_facility("夕", FacilityKind::ControlCenter)
                && !assignment
                    .control_operators()
                    .iter()
                    .any(|op| op.name == "夕")
                && blueprint
                    .rooms_of(FacilityKind::ControlCenter)
                    .into_iter()
                    .any(|room| assignment.operators_in(&room.id).len() < room.operator_capacity())
            {
                layout.global.add(GlobalResourceKey::Perception, 10.0);
            }
            if input.project_rosemary_for_trade {
                if can_project("迷迭香", FacilityKind::Factory)
                    && blueprint
                        .rooms_of(FacilityKind::Factory)
                        .into_iter()
                        .any(|room| {
                            assignment.operators_in(&room.id).len() < room.operator_capacity()
                        })
                {
                    layout.global.add(
                        GlobalResourceKey::Perception,
                        f64::from(layout.dorm_occupant_count),
                    );
                }
            } else if can_project("黑键", FacilityKind::TradePost)
                && blueprint
                    .rooms_of(FacilityKind::TradePost)
                    .into_iter()
                    .any(|room| assignment.operators_in(&room.id).len() < room.operator_capacity())
            {
                layout.global.add(
                    GlobalResourceKey::Perception,
                    f64::from(layout.dorm_occupant_count),
                );
            }
        }

        layout.sui_non_dorm_operator_count = (usize::from(workforce.sui_non_dorm_operator_count)
            + idle_sui.min(free_workshops))
        .min(5) as u8;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn perception_chain_eligible(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    excluded: &HashSet<String>,
    skip_system_ids: &HashSet<String>,
) -> bool {
    projected_deferred_perception(
        blueprint,
        assignment,
        operbox,
        instances,
        table,
        mood,
        excluded,
        skip_system_ids,
    )
    .is_some_and(|perception| perception >= 60.0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn projected_deferred_perception(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    excluded: &HashSet<String>,
    skip_system_ids: &HashSet<String>,
) -> Option<f64> {
    if assignment.auto_rotation
        || skip_system_ids.contains("rosemary_perception")
        || !(2..=3).contains(&blueprint.count_facility(FacilityKind::PowerPlant))
    {
        return None;
    }

    let occupied = assignment.occupied_operator_names();
    let owns_e2 = |name: &str| operbox.progress_of(name).is_some_and(|op| op.elite >= 2);
    let is_idle = |name: &str| !occupied.contains(name) && !excluded.contains(name);
    let rosemary_progress = operbox.progress_of("迷迭香").filter(|op| op.elite >= 2)?;
    if !operbox.admits_facility("迷迭香", FacilityKind::Factory)
        || !owns_e2("黑键")
        || !operbox.admits_facility("黑键", FacilityKind::TradePost)
    {
        return None;
    }
    let black_key_has_room = blueprint
        .rooms_of(FacilityKind::TradePost)
        .into_iter()
        .any(|room| {
            let ops = assignment.operators_in(&room.id);
            ops.iter().any(|op| op.name == "黑键")
                || (is_idle("黑键") && ops.len() < room.operator_capacity())
        });
    if !black_key_has_room {
        return None;
    }
    let rosemary = AssignedOperator::from_progress("迷迭香", rosemary_progress);
    let rosemary_idle = is_idle("迷迭香");
    let compatible_factory = blueprint
        .rooms_of(FacilityKind::Factory)
        .into_iter()
        .any(|room| {
            let ops = assignment.operators_in(&room.id);
            let has_rosemary = ops.iter().any(|op| op.name == "迷迭香");
            if !(has_rosemary || (rosemary_idle && ops.len() < room.operator_capacity()))
                || ops
                    .iter()
                    .any(|op| matches!(op.name.as_str(), "清流" | "温蒂"))
            {
                return false;
            }
            let manu_ops: Vec<_> = ops
                .iter()
                .chain((!has_rosemary).then_some(&rosemary))
                .map(|op| crate::manufacture::ManuOperator {
                    name: op.name.clone(),
                    elite: op.elite,
                    buff_ids: instances.resolve_manufacture_buff_ids(&op.name, op.tier()),
                    tags: instances.tags_for(&op.name, op.tier()),
                    compiled_atoms: None,
                })
                .collect();
            crate::search::manufacture_peers_compatible(&manu_ops, table)
        });
    if !compatible_factory {
        return None;
    }

    let office_level = if owns_e2("絮雨") && operbox.admits_facility("絮雨", FacilityKind::Office)
    {
        blueprint
            .rooms_of(FacilityKind::Office)
            .into_iter()
            .filter(|room| {
                let ops = assignment.operators_in(&room.id);
                room.level >= 2
                    && ((ops.iter().any(|op| op.name == "絮雨" && op.elite >= 2)
                        && ops.iter().all(|op| op.name == "絮雨"))
                        || (is_idle("絮雨") && ops.is_empty()))
            })
            .map(|room| room.level)
            .max()
    } else {
        None
    };
    let mut base_layout = super::resolve::layout_from_blueprint(blueprint);
    base_layout.work_hours = assignment.work_hours;
    let control_ops: Vec<_> = assignment
        .control_operators()
        .iter()
        .map(|op| super::resolve::to_control_operator(instances, op))
        .collect();
    if !control_ops.is_empty() {
        apply_control_to_layout(&mut base_layout, &control_ops, table, mood);
    }

    let mut active_buffs = HashSet::new();
    if let Some(level) = office_level {
        base_layout.global.add(
            GlobalResourceKey::MemoryFragment,
            f64::from(level - 1) * 10.0,
        );
        active_buffs.insert(("絮雨".into(), OFFICE_MEMORY_FRAGMENT_BUFF.into()));
    }
    let dorms = blueprint.rooms_of(FacilityKind::Dormitory);
    let max_dorm_level = dorms.iter().map(|room| room.dorm_skill_level()).max();
    for name in ["爱丽丝", "车尔尼"] {
        if !owns_e2(name) {
            continue;
        }
        let level = dorms
            .iter()
            .find_map(|room| {
                assignment
                    .operators_in(&room.id)
                    .iter()
                    .any(|op| op.name == name && op.elite >= 2)
                    .then(|| room.dorm_skill_level())
            })
            .or(max_dorm_level.filter(|_| is_idle(name)));
        if let Some((key, amount, buff)) = level.and_then(|level| {
            specs::optimistic_dorm_output(
                DeferredSupportId::PerceptionHighestDormSupport,
                name,
                level,
                0,
            )
        }) {
            base_layout.global.add(key, f64::from(amount));
            active_buffs.insert((name.into(), buff.into()));
            for bid in instances.resolve_dorm_buff_ids(name, PromotionTier::TierUp) {
                if crate::global_resource::CONVERSIONS
                    .iter()
                    .any(|conv| conv.converter_buff_id == bid)
                {
                    active_buffs.insert((name.into(), bid));
                }
            }
        }
    }
    base_layout.global.run_conversions(&active_buffs);
    // 黑键与迷迭香各自产出等于宿舍人数的感知。
    let mut perception = base_layout.global.get(GlobalResourceKey::Perception)
        + 2.0 * f64::from(base_layout.dorm_occupant_count);

    let control_capacity: usize = blueprint
        .rooms_of(FacilityKind::ControlCenter)
        .into_iter()
        .map(|room| room.operator_capacity())
        .sum();
    let free_control_slots = control_capacity.saturating_sub(control_ops.len());
    if free_control_slots > 0 {
        let mut candidates = Vec::new();
        for (name, progress) in owned_operators(operbox) {
            if !is_idle(name) || !operbox.admits_facility(name, FacilityKind::ControlCenter) {
                continue;
            }
            let gain = static_control_perception_produce(name, progress, instances, table, mood);
            if gain > 0.0 {
                candidates.push((gain, name));
            }
        }
        candidates.sort_by(|(gain_a, name_a), (gain_b, name_b)| {
            gain_b.total_cmp(gain_a).then_with(|| name_a.cmp(name_b))
        });
        perception += candidates
            .into_iter()
            .take(free_control_slots)
            .map(|(gain, _)| gain)
            .sum::<f64>();
    }
    Some(perception)
}

fn static_control_perception_produce(
    name: &str,
    progress: &OperatorProgress,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
) -> f64 {
    let tier = AssignedOperator::from_progress(name, *progress).tier();
    instances
        .resolve_control_buff_ids(name, tier)
        .into_iter()
        .filter_map(|bid| table.get(&bid))
        .filter(|skill| skill.facility == "control")
        .flat_map(|skill| &skill.atoms)
        .filter_map(|atom| {
            if atom.phase != Phase::StateWrite || atom.selector.is_some() {
                return None;
            }
            let Action::StateProduce { key, amount } = &atom.action else {
                return None;
            };
            if GlobalResourceKey::parse(key) != Some(GlobalResourceKey::Perception) {
                return None;
            }
            let active = match &atom.condition {
                None => true,
                Some(Condition::MoodAbove { n }) => mood > f64::from(*n),
                Some(Condition::MoodAboveOrEq { n }) => mood >= f64::from(*n),
                Some(Condition::MoodBelow { n }) => mood < f64::from(*n),
                Some(Condition::MoodBelowOrEq { n }) => mood <= f64::from(*n),
                _ => false,
            };
            active.then_some(*amount)
        })
        .sum()
}

pub(crate) fn has_perception_consumer(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> bool {
    blueprint.rooms.iter().any(|room| {
        matches!(room.kind, FacilityKind::Factory | FacilityKind::TradePost)
            && assignment.operators_in(&room.id).iter().any(|op| {
                let buffs = room_buffs(room, op, instances);
                [
                    DeferredSupportId::PerceptionHighestDormSupport,
                    DeferredSupportId::PerceptionMaxOccupancyDormSupport,
                ]
                .into_iter()
                .any(|id| consumes(id, room, op, &buffs, table, false))
            })
    })
}

pub(crate) fn available_durin_count(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    excluded: &HashSet<String>,
) -> usize {
    physical_durin_names(blueprint, assignment, instances).len()
        + idle_durin_count(assignment, operbox, instances, excluded)
}

pub(crate) fn is_durin(instances: &OperatorInstances, name: &str, tier: PromotionTier) -> bool {
    instances
        .tags_for(name, tier)
        .iter()
        .any(|tag| tag == TAG_DURIN)
}

fn idle_durin_count(
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    excluded: &HashSet<String>,
) -> usize {
    let occupied = assignment.occupied_operator_names();
    owned_operators(operbox)
        .filter(|(name, progress)| {
            !occupied.contains(*name)
                && !excluded.contains(*name)
                && is_durin(instances, name, PromotionTier::from_progress(**progress))
        })
        .count()
}

fn physical_durin_names<'a>(
    blueprint: &BaseBlueprint,
    assignment: &'a BaseAssignment,
    instances: &OperatorInstances,
) -> HashSet<&'a str> {
    blueprint
        .rooms
        .iter()
        .filter(|room| room.kind != FacilityKind::MeetingRoom)
        .flat_map(|room| assignment.operators_in(&room.id))
        .filter(|op| is_durin(instances, &op.name, op.tier()))
        .map(|op| op.name.as_str())
        .collect()
}

pub(crate) fn four_gold_meeting_durin_budget(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    excluded: &HashSet<String>,
) -> usize {
    if !assignment.four_gold_active {
        return usize::MAX;
    }
    let physical = physical_durin_names(blueprint, assignment, instances).len();
    if physical >= 4 {
        return usize::MAX;
    }
    (physical + idle_durin_count(assignment, operbox, instances, excluded)).saturating_sub(4)
}

pub(crate) fn four_gold_preserves_four_durins(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    excluded: &HashSet<String>,
) -> bool {
    if !assignment.four_gold_active {
        return true;
    }
    let physical = physical_durin_names(blueprint, assignment, instances).len();
    physical >= 4 || physical + idle_durin_count(assignment, operbox, instances, excluded) >= 4
}

const FOUR_DURIN_SUPPORT_ORDER: [DeferredSupportId; 3] = [
    DeferredSupportId::DreamHighestDormSupport,
    DeferredSupportId::PerceptionHighestDormSupport,
    DeferredSupportId::DurinTradeSupport,
];

#[allow(clippy::too_many_arguments)]
pub(crate) fn can_materialize_four_durins(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    support_combinations_enable: bool,
    excluded: &HashSet<String>,
    reserved_dorm_beds: usize,
) -> bool {
    let mut durin_count = physical_durin_names(blueprint, assignment, instances)
        .len()
        .min(4);
    if durin_count == 4 {
        return true;
    }
    let mut occupied = assignment.occupied_operator_names();
    let mut has_alice = occupied.contains("爱丽丝");
    let candidates: Vec<_> = owned_operators(operbox)
        .filter(|(name, _)| !occupied.contains(*name) && !excluded.contains(*name))
        .map(|(name, progress)| {
            let op = AssignedOperator::from_progress(name, *progress);
            let tags = instances.tags_for(name, op.tier());
            (op, tags)
        })
        .collect();
    let mut vacancies = specs::SupportVacancies::new(blueprint, assignment, 0);
    vacancies.reserve_first_dorm_beds(reserved_dorm_beds);
    let admits_work = |_: &str, _: FacilityKind| false;
    for id in FOUR_DURIN_SUPPORT_ORDER {
        let Some(spec) = registry().iter().find(|spec| {
            spec.id == id
                && spec
                    .switch_policy
                    .is_enabled(support_combinations_enable, assignment.auto_rotation)
        }) else {
            continue;
        };
        if !blueprint.rooms.iter().any(|room| {
            room.kind != FacilityKind::Dormitory
                && assignment.operators_in(&room.id).iter().any(|op| {
                    let buffs = room_buffs(room, op, instances);
                    consumes(id, room, op, &buffs, table, true)
                })
        }) {
            continue;
        }
        let mut demand = specs::demand_after_natural(
            id,
            |tag| if tag == TAG_DURIN { durin_count } else { 0 },
            false,
            has_alice,
            0,
            false,
        );
        for (op, tags) in &candidates {
            if demand == 0 {
                break;
            }
            if !occupied.contains(&op.name)
                && specs::supply_with_tags(id, op, instances, table, tags)
                && vacancies
                    .pick(spec.container, &op.name, &admits_work, || 0)
                    .is_some()
            {
                occupied.insert(op.name.clone());
                has_alice |= op.name == "爱丽丝";
                durin_count += usize::from(tags.iter().any(|tag| tag == TAG_DURIN));
                demand -= 1;
            }
        }
    }
    durin_count >= 4
}

fn owned_operators(operbox: &OperBox) -> impl Iterator<Item = (&str, &OperatorProgress)> {
    let mut seen = HashSet::new();
    operbox.entries.iter().filter_map(move |entry| {
        let name = entry.name.as_str();
        operbox
            .owned
            .get(name)
            .filter(|_| seen.insert(name))
            .map(|progress| (name, progress))
    })
}

type WorkSeatFilter<'a> = dyn Fn(&str, FacilityKind) -> bool + 'a;

/// Place supports after work seats are decided. Ordinary rest is filled by the caller.
#[allow(clippy::too_many_arguments)]
pub fn materialize_linear_supports(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    support_combinations_enable: bool,
    auto_rotation: bool,
    ordinary_rest: &[AssignedOperator],
    work_seat_filter: Option<&WorkSeatFilter<'_>>,
) {
    use DeferredSupportId::*;

    assignment.clear_deferred_supports();
    if auto_rotation || assignment.auto_rotation {
        return;
    }
    let enabled: Vec<_> = registry()
        .iter()
        .filter(|spec| {
            spec.switch_policy
                .is_enabled(support_combinations_enable, false)
        })
        .collect();
    let mut evidence: HashMap<_, Vec<_>> = HashMap::new();
    let mut power_consumer = false;
    let mut members = HashMap::<_, HashSet<_>>::new();
    let mut has_ulpianus = false;
    let mut has_alice = false;
    let mut non_dorm_sui = HashSet::new();
    let rooms: HashMap<_, _> = blueprint
        .rooms
        .iter()
        .map(|room| (&room.id, room))
        .collect();
    for staffed in assignment.iter_rooms() {
        let Some(room) = rooms.get(&staffed.room_id).copied() else {
            continue;
        };
        for op in &staffed.operators {
            if room.kind != FacilityKind::Dormitory {
                let buffs = room_buffs(room, op, instances);
                for spec in &enabled {
                    if consumes(
                        spec.id,
                        room,
                        op,
                        &buffs,
                        table,
                        assignment.four_gold_active,
                    ) {
                        evidence.entry(spec.id).or_default().push(op.name.clone());
                        power_consumer |= spec.id == RhineCrossStationSupport
                            && room.kind == FacilityKind::PowerPlant;
                    }
                }
            }
            let tags = instances.tags_for(&op.name, op.tier());
            if room.kind != FacilityKind::Dormitory && tags.iter().any(|tag| tag == specs::SUI_TAG)
            {
                non_dorm_sui.insert(op.name.clone());
            }
            if room.kind != FacilityKind::MeetingRoom {
                has_ulpianus |= op.name == ULPIANUS_NAME;
                has_alice |= op.name == "爱丽丝";
                for tag in tags {
                    members.entry(tag).or_default().insert(op.name.clone());
                }
            }
        }
    }
    if evidence.is_empty() {
        return;
    }
    if let Some(assist) = &assignment.training_assist {
        if specs::supply(SuiProactiveFill, assist, instances, table) {
            non_dorm_sui.insert(assist.name.clone());
        }
    }

    let mut occupied = assignment.occupied_operator_names();
    let admits_work = |name: &str, kind| {
        operbox.admits_facility(name, kind)
            && work_seat_filter.is_none_or(|filter| filter(name, kind))
    };
    let mut candidates: HashMap<_, Vec<AssignedOperator>> = HashMap::new();
    let mut recycle_skill_reserve = 0;
    for (name, progress) in owned_operators(operbox) {
        if occupied.contains(name) {
            continue;
        }
        let op = AssignedOperator::from_progress(name, *progress);
        if evidence.contains_key(&RhineCrossStationSupport)
            && admits_work(name, FacilityKind::Recycle)
            && !instances
                .resolve_recycle_buff_ids(name, *progress)
                .is_empty()
        {
            recycle_skill_reserve += 1;
        }
        let tags = instances.tags_for(name, op.tier());
        for id in evidence.keys() {
            if specs::supply_with_tags(*id, &op, instances, table, &tags) {
                candidates.entry(*id).or_default().push(op.clone());
            }
        }
    }

    let mut vacancies = specs::SupportVacancies::new(blueprint, assignment, recycle_skill_reserve);
    // Allocate the perception level producers and required Durins before optional supports.
    // Choose the occupancy producer after work fallbacks have consumed their seats.
    for id in FOUR_DURIN_SUPPORT_ORDER.into_iter().chain([
        SenshiDormSupport,
        UlpianusDormAnchor,
        SeesCrossStationSupport,
        RhineCrossStationSupport,
        SuiProactiveFill,
        PerceptionMaxOccupancyDormSupport,
    ]) {
        let (Some(consumer_evidence), Some(mut candidates)) =
            (evidence.get(&id), candidates.remove(&id))
        else {
            continue;
        };
        let container = enabled
            .iter()
            .find(|spec| spec.id == id)
            .map(|spec| spec.container);
        let Some(container) = container else { continue };
        if container == ContainerStrategy::DormThenWorkshop {
            candidates.sort_by_key(|op| admits_work(&op.name, FacilityKind::Workshop));
        }
        let mut demand = specs::demand_after_natural(
            id,
            |tag| members.get(tag).map_or(0, HashSet::len),
            has_ulpianus,
            has_alice,
            non_dorm_sui.len(),
            power_consumer,
        );
        for op in candidates {
            if demand == 0 {
                break;
            }
            if occupied.contains(&op.name) {
                continue;
            }
            let Some(room) = vacancies.pick(container, &op.name, &admits_work, || {
                ordinary_rest
                    .iter()
                    .map(|op| op.name.as_str())
                    .filter(|name| *name != op.name && !occupied.contains(*name))
                    .collect::<HashSet<_>>()
                    .len()
            }) else {
                continue;
            };
            let mut crew = assignment.operators_in(&room.id).to_vec();
            let operator_name = op.name.clone();
            occupied.insert(operator_name.clone());
            has_ulpianus |= operator_name == ULPIANUS_NAME;
            has_alice |= operator_name == "爱丽丝";
            for tag in instances.tags_for(&operator_name, op.tier()) {
                if room.kind != FacilityKind::Dormitory && tag == specs::SUI_TAG {
                    non_dorm_sui.insert(operator_name.clone());
                }
                members
                    .entry(tag)
                    .or_default()
                    .insert(operator_name.clone());
            }
            crew.push(op);
            assignment.set_room(room.id.clone(), crew);
            assignment
                .deferred_support_placements
                .push(DeferredSupportPlacement {
                    support_id: id,
                    operator_name,
                    room_id: room.id.clone(),
                    is_training_assist: false,
                    consumer_evidence: consumer_evidence.clone(),
                });
            demand -= 1;
        }
    }
}
