mod specs;

pub use specs::{consumes, remaining_demand, room_buffs, supply, ALL_SUPPORT_SPECS};

use serde::{Deserialize, Serialize};

use super::RoomId;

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
    DormOrNormalBaseFallback,
    AllowedFacilities {
        allow_dorm: bool,
        allow_workshop: bool,
        allow_training_main: bool,
        allow_training_assist: bool,
        allow_office: bool,
        allow_power: bool,
        allow_recycle_shared: bool,
    },
    NonDormOnlyForSui,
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
