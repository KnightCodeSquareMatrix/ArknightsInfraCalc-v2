mod specs;

pub use specs::{consumes, remaining_demand, room_buffs, supply, ALL_SUPPORT_SPECS};

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::instances::OperatorInstances;
use crate::operbox::OperBox;
use crate::roster::OperatorProgress;
use crate::SkillTable;

use super::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext, RoomId,
    WorkforceIndex, TAG_DURIN, TAG_RHINE,
};

pub const ULPIANUS_NAME: &str = "乌尔比安";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferredSupportId {
    SenshiDormSupport,
    UlpianusDormAnchor,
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

pub fn registry() -> &'static [SupportSpec; 8] {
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
                layout.global.add(key, f64::from(amount));
                active_buffs.insert((name.to_owned(), buff.to_owned()));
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
        layout.sui_non_dorm_operator_count = (usize::from(workforce.sui_non_dorm_operator_count)
            + idle_sui.min(free_workshops))
        .min(5) as u8;
    }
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
    let occupied = assignment.occupied_operator_names();
    let physical: HashSet<_> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind != FacilityKind::MeetingRoom)
        .flat_map(|room| assignment.operators_in(&room.id))
        .filter(|op| {
            instances
                .tags_for(&op.name, op.tier())
                .iter()
                .any(|tag| tag == TAG_DURIN)
        })
        .map(|op| op.name.as_str())
        .collect();
    physical.len()
        + owned_operators(operbox)
            .filter(|(name, progress)| {
                !occupied.contains(*name)
                    && !excluded.contains(*name)
                    && instances
                        .tags_for(name, crate::tier::PromotionTier::from_progress(**progress))
                        .iter()
                        .any(|tag| tag == TAG_DURIN)
            })
            .count()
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
    // Allocate the dorm-only level producers first, then the four-gold requirement.
    // Choose the occupancy producer after work fallbacks have consumed their seats.
    for id in [
        PerceptionHighestDormSupport,
        SenshiDormSupport,
        DurinTradeSupport,
        UlpianusDormAnchor,
        SeesCrossStationSupport,
        RhineCrossStationSupport,
        SuiProactiveFill,
        PerceptionMaxOccupancyDormSupport,
    ] {
        let (Some(consumer_evidence), Some(candidates)) =
            (evidence.get(&id), candidates.remove(&id))
        else {
            continue;
        };
        let container = enabled
            .iter()
            .find(|spec| spec.id == id)
            .map(|spec| spec.container);
        let Some(container) = container else { continue };
        let mut demand = specs::demand_after_natural(
            id,
            |tag| members.get(tag).map_or(0, HashSet::len),
            has_ulpianus,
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
