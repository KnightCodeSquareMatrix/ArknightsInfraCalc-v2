use crate::instances::{resolve_buff_ids, OperatorInstances};
use crate::layout::{
    AssignedOperator, FacilityKind, RoomBlueprint, RoomProduct, WorkforceIndex, TAG_DURIN,
    TAG_RHINE,
};
use crate::tier::PromotionTier;
use crate::types::{Action, Condition, RecipeKind, Selector};
use crate::SkillTable;

use super::{ContainerStrategy, DeferredSupportId, SupportSpec, SwitchPolicy, ULPIANUS_NAME};

use ContainerStrategy::*;
use DeferredSupportId::*;
use FacilityKind::*;
use SwitchPolicy::*;

const SEES_TAG: &str = "cc_tag_sees";
const SUI_TAG: &str = "cc.g.sui";

pub const ALL_SUPPORT_SPECS: [SupportSpec; 8] = [
    SupportSpec::new(SenshiDormSupport, RequiresProactiveFlag, HighestLevelDorm),
    SupportSpec::new(
        UlpianusDormAnchor,
        RequiresProactiveFlag,
        DormOrNormalBaseFallback,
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
    SupportSpec::new(
        DurinTradeSupport,
        AlwaysIfActiveConsumer,
        AllowedFacilities {
            allow_dorm: true,
            allow_workshop: true,
            allow_training_main: true,
            allow_training_assist: false,
            allow_office: true,
            allow_power: true,
            allow_recycle_shared: true,
        },
    ),
    SupportSpec::new(
        SeesCrossStationSupport,
        RequiresProactiveFlag,
        AllowedFacilities {
            allow_dorm: true,
            allow_workshop: true,
            allow_training_main: false,
            allow_training_assist: false,
            allow_office: true,
            allow_power: true,
            allow_recycle_shared: false,
        },
    ),
    SupportSpec::new(
        RhineCrossStationSupport,
        RequiresProactiveFlag,
        AllowedFacilities {
            allow_dorm: true,
            allow_workshop: true,
            allow_training_main: true,
            allow_training_assist: false,
            allow_office: false,
            allow_power: false,
            allow_recycle_shared: true,
        },
    ),
    SupportSpec::new(SuiProactiveFill, AlwaysIfActiveConsumer, NonDormOnlyForSui),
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
    let dorm = |ids: &[&str]| {
        instances
            .resolve_dorm_buff_ids(&op.name, op.tier())
            .iter()
            .any(|b| ids.contains(&b.as_str()) && table.get(b).is_some())
    };
    let tagged = |tag| {
        [PromotionTier::Tier0, PromotionTier::TierUp]
            .into_iter()
            .filter_map(|tier| instances.get(&op.name, tier))
            .any(|instance| instance.tags.iter().any(|value| value == tag))
    };
    match id {
        SenshiDormSupport => op.elite >= 2 && dorm(&["dorm_rec_bd_dungeon[000]"]),
        UlpianusDormAnchor => op.name == ULPIANUS_NAME,
        PerceptionHighestDormSupport => {
            op.elite >= 2
                && match op.name.as_str() {
                    "爱丽丝" => dorm(&["dorm_rec_bd_n1_n2[000]"]),
                    "车尔尼" => dorm(&["dorm_rec_bd_n1_n3[000]"]),
                    _ => false,
                }
        }
        PerceptionMaxOccupancyDormSupport => dorm(&["dorm_bd_num[000]"]),
        DurinTradeSupport => tagged(TAG_DURIN),
        SeesCrossStationSupport => {
            matches!(op.name.as_str(), "埃癸斯" | "岳羽由加莉" | "虎狼丸") && tagged(SEES_TAG)
        }
        RhineCrossStationSupport => tagged(TAG_RHINE),
        SuiProactiveFill => tagged(SUI_TAG),
    }
}

pub fn remaining_demand(
    id: DeferredSupportId,
    workforce: &WorkforceIndex,
    power_consumer: bool,
) -> usize {
    let tagged_count = |tag| {
        workforce
            .base_tagged_members
            .get(tag)
            .map_or(0, |ops| ops.len())
    };
    match id {
        UlpianusDormAnchor => usize::from(
            !workforce
                .effective_base_presence
                .iter()
                .any(|name| name == ULPIANUS_NAME),
        ),
        DurinTradeSupport => 4usize.saturating_sub(usize::from(workforce.durin_in_base)),
        SeesCrossStationSupport => 4usize.saturating_sub(tagged_count(SEES_TAG)),
        RhineCrossStationSupport => {
            (5 + usize::from(power_consumer)).saturating_sub(tagged_count(TAG_RHINE))
        }
        SuiProactiveFill => {
            5usize.saturating_sub(usize::from(workforce.sui_non_dorm_operator_count))
        }
        PerceptionHighestDormSupport => 2,
        SenshiDormSupport | PerceptionMaxOccupancyDormSupport => 1,
    }
}
