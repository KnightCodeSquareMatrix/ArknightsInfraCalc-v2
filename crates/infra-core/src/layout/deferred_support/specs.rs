use std::cmp::Reverse;
use std::collections::HashMap;

use crate::global_resource::GlobalResourceKey;
use crate::instances::{resolve_buff_ids, OperatorInstances};
use crate::layout::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, RoomBlueprint, RoomProduct,
    WorkforceIndex, TAG_DURIN, TAG_RHINE,
};
use crate::tier::PromotionTier;
use crate::types::{Action, Condition, RecipeKind, Selector};
use crate::SkillTable;

use super::{ContainerStrategy, DeferredSupportId, SupportSpec, SwitchPolicy, ULPIANUS_NAME};

use ContainerStrategy::*;
use DeferredSupportId::*;
use FacilityKind::*;
use SwitchPolicy::*;

pub(super) const SEES_TAG: &str = "cc_tag_sees";
pub(super) const SUI_TAG: &str = "cc.g.sui";

pub const ALL_SUPPORT_SPECS: [SupportSpec; 9] = [
    SupportSpec::new(SenshiDormSupport, RequiresProactiveFlag, HighestLevelDorm),
    SupportSpec::new(UlpianusDormAnchor, RequiresProactiveFlag, DormThenWorkshop),
    SupportSpec::new(
        DreamHighestDormSupport,
        AlwaysIfActiveConsumer,
        HighestLevelDorm,
    ),
    SupportSpec::new(
        PerceptionHighestDormSupport,
        AlwaysIfActiveConsumer,
        HighestLevelDorm,
    ),
    SupportSpec::new(
        PerceptionMaxOccupancyDormSupport,
        AlwaysIfActiveConsumer,
        MaxOccupancyDorm,
    ),
    SupportSpec::new(DurinTradeSupport, AlwaysIfActiveConsumer, DormThenWorkshop),
    SupportSpec::new(
        SeesCrossStationSupport,
        RequiresProactiveFlag,
        SeesOperatorSpecific,
    ),
    SupportSpec::new(
        RhineCrossStationSupport,
        RequiresProactiveFlag,
        DormWorkshopRecycle,
    ),
    SupportSpec::new(SuiProactiveFill, AlwaysIfActiveConsumer, WorkshopOnly),
];

pub fn room_buffs(
    room: &RoomBlueprint,
    op: &AssignedOperator,
    instances: &OperatorInstances,
) -> Vec<String> {
    let name = &op.name;
    let tier = op.tier();
    match room.kind {
        ControlCenter => instances.resolve_control_buff_ids(name, tier),
        TradePost => instances.resolve_trade_buff_ids(name, tier),
        Factory => instances.resolve_manufacture_buff_ids(name, tier),
        PowerPlant => instances.resolve_power_buff_ids(name, tier),
        MeetingRoom => {
            let binding = |tier| instances.get(name, tier)?.facilities.get("meeting");
            binding(tier).map_or_else(Vec::new, |current| {
                resolve_buff_ids(tier, current, binding(PromotionTier::Tier0))
            })
        }
        _ => Vec::new(),
    }
}

pub fn consumes(
    id: DeferredSupportId,
    room: &RoomBlueprint,
    op: &AssignedOperator,
    buffs: &[String],
    table: &SkillTable,
    four_gold: bool,
) -> bool {
    let has = |id: &str| buffs.iter().any(|b| b == id) && table.get(id).is_some();
    let atoms = || {
        buffs
            .iter()
            .filter_map(|b| table.get(b))
            .flat_map(|s| &s.atoms)
    };
    let reads = |keys: &[&str]| {
        atoms().any(|a| {
        matches!(&a.action, Action::StateConsumeToEff { key, .. } if keys.contains(&key.as_str()))
    })
    };
    match id {
        SenshiDormSupport => match room.kind {
            Factory => reads(&["MonsterCuisine"]),
            TradePost => op.elite >= 2 && has("trade_ord_spd_bd[100]"),
            // Meeting dispatches this skill through SupportRegistry.
            MeetingRoom => op.elite >= 2 && buffs.iter().any(|b| b == "meet_spd_bd[001]"),
            _ => false,
        },
        UlpianusDormAnchor => room.kind == TradePost && atoms().any(|a| {
            matches!(&a.condition, Some(Condition::OperatorInBase { name }) if name == ULPIANUS_NAME)
        }),
        DreamHighestDormSupport => matches!(room.kind, Factory | TradePost) && reads(&["Dream"]),
        PerceptionHighestDormSupport => matches!(room.kind, Factory | TradePost)
            && reads(&["Perception", "ThoughtChainRing", "SilentEcho"]),
        PerceptionMaxOccupancyDormSupport => room.kind == TradePost && reads(&["SilentEcho"]),
        DurinTradeSupport => four_gold && op.name == "鸿雪"
            && matches!(room.product, Some(RoomProduct::Trade { order }) if order.is_gold())
            && has("trade_ord_line_durin[010]"),
        SeesCrossStationSupport => room.kind == Factory && atoms().any(|a| {
            matches!(&a.selector, Some(Selector::TaggedCountInBase { tag }) if tag == SEES_TAG)
        }),
        RhineCrossStationSupport => match room.kind {
            Factory => matches!(room.product, Some(RoomProduct::Factory { recipe: RecipeKind::Gold }))
                && has("manu_formula_spd&cost_bd[100]"),
            PowerPlant => has("power_rec_rhine[000]"),
            _ => false,
        },
        SuiProactiveFill => room.kind == ControlCenter && op.name == "重岳"
            && has("control_mp_cost&bd_up[000]"),
    }
}

pub fn supply(
    id: DeferredSupportId,
    op: &AssignedOperator,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> bool {
    let tags = instances.tags_for(&op.name, op.tier());
    supply_with_tags(id, op, instances, table, &tags)
}

pub(super) fn supply_with_tags(
    id: DeferredSupportId,
    op: &AssignedOperator,
    instances: &OperatorInstances,
    table: &SkillTable,
    tags: &[String],
) -> bool {
    let dorm = |ids: &[&str]| {
        instances
            .resolve_dorm_buff_ids(&op.name, op.tier())
            .iter()
            .any(|b| ids.contains(&b.as_str()) && table.get(b).is_some())
    };
    let tagged = |tag| tags.iter().any(|value| value == tag);
    match id {
        SenshiDormSupport => op.elite >= 2 && dorm(&["dorm_rec_bd_dungeon[000]"]),
        UlpianusDormAnchor => op.name == ULPIANUS_NAME,
        DreamHighestDormSupport => op.name == "爱丽丝" && dorm(&["dorm_rec_bd_n1_n2[000]"]),
        PerceptionHighestDormSupport => {
            op.elite >= 2
                && match op.name.as_str() {
                    "爱丽丝" => dorm(&["dorm_rec_bd_n1_n2[000]"]),
                    "车尔尼" => dorm(&["dorm_rec_bd_n1_n3[000]"]),
                    _ => false,
                }
        }
        PerceptionMaxOccupancyDormSupport => op.name == "塑心" && dorm(&["dorm_bd_num[000]"]),
        DurinTradeSupport => tagged(TAG_DURIN),
        SeesCrossStationSupport => {
            matches!(op.name.as_str(), "埃癸斯" | "岳羽由加莉" | "虎狼丸") && tagged(SEES_TAG)
        }
        RhineCrossStationSupport => tagged(TAG_RHINE),
        SuiProactiveFill => tagged(SUI_TAG),
    }
}

pub(super) fn optimistic_dorm_output(
    id: DeferredSupportId,
    name: &str,
    max_level: u8,
    max_beds: u8,
) -> Option<(GlobalResourceKey, u8, &'static str)> {
    use GlobalResourceKey::*;

    let (key, amount, buff) = match (id, name) {
        (DreamHighestDormSupport, "爱丽丝") => (Dream, max_level, "dorm_rec_bd_n1_n2[000]"),
        (PerceptionHighestDormSupport, "爱丽丝") => (Dream, max_level, "dorm_rec_bd_n1_n2[000]"),
        (PerceptionHighestDormSupport, "车尔尼") => {
            (MusicalSection, max_level, "dorm_rec_bd_n1_n3[000]")
        }
        (SenshiDormSupport, _) => (MonsterCuisine, max_level, "dorm_rec_bd_dungeon[000]"),
        (PerceptionMaxOccupancyDormSupport, _) => (SilentEcho, max_beds, "dorm_bd_num[000]"),
        _ => return None,
    };
    (amount > 0).then_some((key, amount, buff))
}

pub fn remaining_demand(
    id: DeferredSupportId,
    workforce: &WorkforceIndex,
    power_consumer: bool,
) -> usize {
    let tagged_count = |tag: &str| {
        if tag == TAG_DURIN {
            return usize::from(workforce.durin_in_base);
        }
        workforce
            .base_tagged_members
            .get(tag)
            .map_or(0, |ops| ops.len())
    };
    demand_after_natural(
        id,
        tagged_count,
        workforce
            .effective_base_presence
            .iter()
            .any(|name| name == ULPIANUS_NAME),
        workforce
            .by_room
            .values()
            .flatten()
            .any(|op| op.name == "爱丽丝"),
        usize::from(workforce.sui_non_dorm_operator_count),
        power_consumer,
    )
}

pub(super) fn demand_after_natural(
    id: DeferredSupportId,
    tagged_count: impl Fn(&str) -> usize,
    has_ulpianus: bool,
    has_alice: bool,
    non_dorm_sui: usize,
    power_consumer: bool,
) -> usize {
    match id {
        UlpianusDormAnchor => usize::from(!has_ulpianus),
        DreamHighestDormSupport => usize::from(!has_alice),
        DurinTradeSupport => 4usize.saturating_sub(tagged_count(TAG_DURIN)),
        SeesCrossStationSupport => 4usize.saturating_sub(tagged_count(SEES_TAG)),
        RhineCrossStationSupport => {
            (5 + usize::from(power_consumer)).saturating_sub(tagged_count(TAG_RHINE))
        }
        SuiProactiveFill => 5usize.saturating_sub(non_dorm_sui),
        PerceptionHighestDormSupport => 2,
        SenshiDormSupport | PerceptionMaxOccupancyDormSupport => 1,
    }
}

struct Vacancy<'a> {
    room: &'a RoomBlueprint,
    occupied: usize,
    free: usize,
}

#[derive(Default)]
struct SeatChoices {
    high_dorm: Option<usize>,
    low_dorm: Option<usize>,
    first_dorm: Option<usize>,
    power: Option<usize>,
    office: Option<usize>,
    workshop: Option<usize>,
    recycle: Option<usize>,
}

pub(super) struct SupportVacancies<'a> {
    rooms: Vec<Vacancy<'a>>,
    choices: SeatChoices,
    dorm_autofill: bool,
}

impl<'a> SupportVacancies<'a> {
    pub(super) fn new(
        blueprint: &'a BaseBlueprint,
        assignment: &BaseAssignment,
        recycle_skill_reserve: usize,
    ) -> Self {
        let occupied: HashMap<_, _> = assignment
            .iter_rooms()
            .map(|room| (&room.room_id, room.operators.len()))
            .collect();
        let rooms = blueprint.rooms.iter().filter_map(|room| {
            let occupied = occupied.get(&room.id).copied().unwrap_or(0);
            let capacity = match room.kind {
                Dormitory => usize::from(room.dorm_bed_count()),
                Workshop | Office | PowerPlant => 1,
                Recycle => room
                    .operator_capacity()
                    .saturating_sub(recycle_skill_reserve),
                _ => return None,
            };
            let free = capacity.saturating_sub(occupied);
            (free > 0).then_some(Vacancy {
                room,
                occupied,
                free,
            })
        });
        let mut vacancies = Self {
            rooms: rooms.collect(),
            choices: SeatChoices::default(),
            dorm_autofill: assignment.dorm_autofill,
        };
        vacancies.refresh_choices();
        vacancies
    }

    pub(super) fn reserve_first_dorm_beds(&mut self, mut count: usize) {
        for room in &mut self.rooms {
            if room.room.kind != Dormitory || count == 0 {
                continue;
            }
            let take = room.free.min(count);
            room.free -= take;
            room.occupied += take;
            count -= take;
        }
        self.refresh_choices();
    }

    fn refresh_choices(&mut self) {
        let free_rooms = || {
            self.rooms
                .iter()
                .enumerate()
                .filter(|(_, room)| room.free > 0)
        };
        let first = |kind| {
            free_rooms()
                .find(|(_, room)| room.room.kind == kind)
                .map(|(index, _)| index)
        };
        let dorms = || free_rooms().filter(|(_, room)| room.room.kind == Dormitory);
        self.choices = SeatChoices {
            high_dorm: dorms()
                .min_by_key(|(_, room)| (Reverse(room.room.level), &room.room.id.0))
                .map(|(index, _)| index),
            low_dorm: dorms()
                .min_by_key(|(_, room)| (room.occupied, room.room.level, &room.room.id.0))
                .map(|(index, _)| index),
            first_dorm: first(Dormitory),
            power: first(PowerPlant),
            office: first(Office),
            workshop: first(Workshop),
            recycle: first(Recycle),
        };
    }

    fn occupancy_dorm(&self, ordinary_rest_count: usize) -> Option<usize> {
        let dorms = || {
            self.rooms
                .iter()
                .enumerate()
                .filter(|(_, room)| room.room.kind == Dormitory && room.free > 0)
        };
        let free_beds: usize = dorms().map(|(_, room)| room.free).sum();
        if self.dorm_autofill || ordinary_rest_count >= free_beds {
            return self.choices.first_dorm;
        }
        let mut remaining_rest = ordinary_rest_count;
        dorms()
            .map(|(index, room)| {
                let with_support = room.occupied + 1 + remaining_rest.min(room.free - 1);
                remaining_rest = remaining_rest.saturating_sub(room.free);
                (
                    index,
                    Reverse(with_support),
                    Reverse(room.room.level),
                    &room.room.id.0,
                )
            })
            .min_by_key(|(_, occupants, level, id)| (*occupants, *level, *id))
            .map(|(index, ..)| index)
    }

    pub(super) fn pick(
        &mut self,
        strategy: ContainerStrategy,
        name: &str,
        admits_work: &impl Fn(&str, FacilityKind) -> bool,
        ordinary_rest_count: impl FnOnce() -> usize,
    ) -> Option<&'a RoomBlueprint> {
        let seats = &self.choices;
        let work = |index: Option<usize>, kind| index.filter(|_| admits_work(name, kind));
        let workshop = || work(seats.workshop, Workshop);
        let index = match strategy {
            HighestLevelDorm => seats.high_dorm,
            MaxOccupancyDorm => self.occupancy_dorm(ordinary_rest_count()),
            DormThenWorkshop => seats.low_dorm.or_else(workshop),
            SeesOperatorSpecific => {
                let preferred = match name {
                    "埃癸斯" => work(seats.power, PowerPlant),
                    "岳羽由加莉" => work(seats.office, Office),
                    _ => None,
                };
                preferred.or(seats.first_dorm).or_else(workshop)
            }
            DormWorkshopRecycle => seats
                .first_dorm
                .or_else(workshop)
                .or_else(|| work(seats.recycle, Recycle)),
            WorkshopOnly => workshop(),
        }?;
        let seat = &mut self.rooms[index];
        let room = seat.room;
        seat.free -= 1;
        seat.occupied += 1;
        self.refresh_choices();
        Some(room)
    }
}
