//! Single source of truth for HTTP v1 (contract v2) DTOs, JSON Schema, OpenAPI, and TypeScript generation.
//!
//! All associative maps in this module use [`BTreeMap`] rather than `HashMap` to guarantee
//! deterministic schema and OpenAPI output ordering. Every reachable schema type is strictly
//! typed without `serde_json::Value` fallbacks.

use std::collections::{BTreeMap, HashMap};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::box_profile::BoxProfile;
use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::layout::{
    BaseBlueprint, BlueprintScenario, FacilityKind, RoomBlueprint, RoomId, RoomProduct,
};
use crate::operbox::OperBoxEntry;
use crate::schedule::{
    AutoRotationTiming, GenericRotationTiming, RotationRequest, TimedRotationProfile,
    TimedRotationRequest,
};
use crate::trade::TradeOrderKind;
use crate::training_advice::PlayerTrainingAdviceReport;
use crate::types::RecipeKind;

pub const HTTP_API_VERSION: &str = "v1";
pub const HTTP_CONTRACT_VERSION: u32 = 2;
pub const MOOD_SIMULATE_V2_SCHEMA_VERSION: u32 = 2;
pub const SCHEDULE_MODEL_ID: &str = "isomorphic_shifts_v1";

fn mood_v2_schema_version_schema(
    _gen: &mut schemars::gen::SchemaGenerator,
) -> schemars::schema::Schema {
    schemars::schema::Schema::Object(schemars::schema::SchemaObject {
        instance_type: Some(schemars::schema::InstanceType::Integer.into()),
        const_value: Some(serde_json::json!(MOOD_SIMULATE_V2_SCHEMA_VERSION)),
        ..Default::default()
    })
}

fn required_nullable_usize_schema(
    _gen: &mut schemars::gen::SchemaGenerator,
) -> schemars::schema::Schema {
    schemars::schema::Schema::Object(schemars::schema::SchemaObject {
        instance_type: Some(schemars::schema::SingleOrVec::Vec(vec![
            schemars::schema::InstanceType::Integer,
            schemars::schema::InstanceType::Null,
        ])),
        format: Some("uint".to_string()),
        number: Some(Box::new(schemars::schema::NumberValidation {
            minimum: Some(0.0),
            ..Default::default()
        })),
        ..Default::default()
    })
}

pub const fn default_contract_version() -> u32 {
    HTTP_CONTRACT_VERSION
}

fn default_true() -> bool {
    true
}

fn default_top_k() -> usize {
    20
}

fn default_cycles() -> u8 {
    1
}

fn default_drone_cap() -> u32 {
    135
}

fn default_mower_conf_version() -> String {
    "plan1".to_string()
}

/// Deterministic JSON error envelope for HTTP endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApiErrorResponse {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

/// Health probe response for `GET /healthz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HealthResponse {
    pub ok: bool,
    pub http_api_version: String,
    pub data_fingerprint: String,
}

/// Per-lane concurrency and queue occupancy snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaneStatusDto {
    pub capacity: usize,
    pub active: usize,
    pub waiting: usize,
    pub wait_limit: usize,
}

/// Slow and fast lane status summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LanesStatusDto {
    pub slow: LaneStatusDto,
    pub fast: LaneStatusDto,
}

/// Capability and fingerprint negotiation response for `GET /v1/capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilitiesResponse {
    pub http_api_version: String,
    pub contract_version: u32,
    pub schedule_model: String,
    pub features: Vec<String>,
    pub solver_executable_sha256: String,
    pub solver_git_commit: Option<String>,
    pub solver_built_at: Option<String>,
    pub data_fingerprint: String,
    pub lanes: LanesStatusDto,
}

/// Facility kind wire enum.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ContractFacilityKind {
    ControlCenter,
    TradePost,
    Factory,
    PowerPlant,
    Dormitory,
    Office,
    MeetingRoom,
    TrainingRoom,
    Workshop,
    Recycle,
}

impl From<FacilityKind> for ContractFacilityKind {
    fn from(kind: FacilityKind) -> Self {
        match kind {
            FacilityKind::ControlCenter => Self::ControlCenter,
            FacilityKind::TradePost => Self::TradePost,
            FacilityKind::Factory => Self::Factory,
            FacilityKind::PowerPlant => Self::PowerPlant,
            FacilityKind::Dormitory => Self::Dormitory,
            FacilityKind::Office => Self::Office,
            FacilityKind::MeetingRoom => Self::MeetingRoom,
            FacilityKind::TrainingRoom => Self::TrainingRoom,
            FacilityKind::Workshop => Self::Workshop,
            FacilityKind::Recycle => Self::Recycle,
        }
    }
}

impl From<ContractFacilityKind> for FacilityKind {
    fn from(kind: ContractFacilityKind) -> Self {
        match kind {
            ContractFacilityKind::ControlCenter => Self::ControlCenter,
            ContractFacilityKind::TradePost => Self::TradePost,
            ContractFacilityKind::Factory => Self::Factory,
            ContractFacilityKind::PowerPlant => Self::PowerPlant,
            ContractFacilityKind::Dormitory => Self::Dormitory,
            ContractFacilityKind::Office => Self::Office,
            ContractFacilityKind::MeetingRoom => Self::MeetingRoom,
            ContractFacilityKind::TrainingRoom => Self::TrainingRoom,
            ContractFacilityKind::Workshop => Self::Workshop,
            ContractFacilityKind::Recycle => Self::Recycle,
        }
    }
}

/// Trade order kind wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractTradeOrderKind {
    Gold,
    Originium,
}

impl From<ContractTradeOrderKind> for TradeOrderKind {
    fn from(kind: ContractTradeOrderKind) -> Self {
        match kind {
            ContractTradeOrderKind::Gold => Self::Gold,
            ContractTradeOrderKind::Originium => Self::Originium,
        }
    }
}

impl From<TradeOrderKind> for ContractTradeOrderKind {
    fn from(kind: TradeOrderKind) -> Self {
        match kind {
            TradeOrderKind::Gold => Self::Gold,
            TradeOrderKind::Originium => Self::Originium,
        }
    }
}

/// Factory recipe kind wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractFactoryRecipeKind {
    All,
    BattleRecord,
    Gold,
    Originium,
}

impl From<ContractFactoryRecipeKind> for RecipeKind {
    fn from(kind: ContractFactoryRecipeKind) -> Self {
        match kind {
            ContractFactoryRecipeKind::All => Self::All,
            ContractFactoryRecipeKind::BattleRecord => Self::BattleRecord,
            ContractFactoryRecipeKind::Gold => Self::Gold,
            ContractFactoryRecipeKind::Originium => Self::Originium,
        }
    }
}

impl From<RecipeKind> for ContractFactoryRecipeKind {
    fn from(kind: RecipeKind) -> Self {
        match kind {
            RecipeKind::All => Self::All,
            RecipeKind::BattleRecord => Self::BattleRecord,
            RecipeKind::Gold => Self::Gold,
            RecipeKind::Originium => Self::Originium,
        }
    }
}

/// Trade room product payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractTradeProductSpec {
    pub order: ContractTradeOrderKind,
}

/// Factory room product payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractFactoryProductSpec {
    pub recipe: ContractFactoryRecipeKind,
}

/// Trade room product wrapper (`{ trade: ... }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractTradeRoomProduct {
    pub trade: ContractTradeProductSpec,
}

/// Factory room product wrapper (`{ factory: ... }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractFactoryRoomProduct {
    pub factory: ContractFactoryProductSpec,
}

/// Production room product configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ContractRoomProduct {
    Trade(ContractTradeRoomProduct),
    Factory(ContractFactoryRoomProduct),
}

impl ContractRoomProduct {
    pub fn trade(order: ContractTradeOrderKind) -> Self {
        Self::Trade(ContractTradeRoomProduct {
            trade: ContractTradeProductSpec { order },
        })
    }

    pub fn factory(recipe: ContractFactoryRecipeKind) -> Self {
        Self::Factory(ContractFactoryRoomProduct {
            factory: ContractFactoryProductSpec { recipe },
        })
    }
}

impl From<ContractRoomProduct> for RoomProduct {
    fn from(value: ContractRoomProduct) -> Self {
        match value {
            ContractRoomProduct::Trade(ContractTradeRoomProduct { trade }) => Self::Trade {
                order: trade.order.into(),
            },
            ContractRoomProduct::Factory(ContractFactoryRoomProduct { factory }) => Self::Factory {
                recipe: factory.recipe.into(),
            },
        }
    }
}

impl From<RoomProduct> for ContractRoomProduct {
    fn from(value: RoomProduct) -> Self {
        match value {
            RoomProduct::Trade { order } => Self::trade(order.into()),
            RoomProduct::Factory { recipe } => Self::factory(recipe.into()),
        }
    }
}

/// Global resource key wire enum.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ContractGlobalResourceKey {
    Matatabi,
    Perception,
    VirtualPower,
    VirtualGoldLines,
    HumanFireworks,
    SilentEcho,
    MonsterCuisine,
    Dream,
    MusicalSection,
    MemoryFragment,
    WitchcraftCrystal,
    ThoughtChainRing,
    IntelligenceReserve,
    UsautDrink,
    Passion,
    EngineeringRobot,
}

impl From<ContractGlobalResourceKey> for GlobalResourceKey {
    fn from(value: ContractGlobalResourceKey) -> Self {
        match value {
            ContractGlobalResourceKey::Matatabi => Self::Matatabi,
            ContractGlobalResourceKey::Perception => Self::Perception,
            ContractGlobalResourceKey::VirtualPower => Self::VirtualPower,
            ContractGlobalResourceKey::VirtualGoldLines => Self::VirtualGoldLines,
            ContractGlobalResourceKey::HumanFireworks => Self::HumanFireworks,
            ContractGlobalResourceKey::SilentEcho => Self::SilentEcho,
            ContractGlobalResourceKey::MonsterCuisine => Self::MonsterCuisine,
            ContractGlobalResourceKey::Dream => Self::Dream,
            ContractGlobalResourceKey::MusicalSection => Self::MusicalSection,
            ContractGlobalResourceKey::MemoryFragment => Self::MemoryFragment,
            ContractGlobalResourceKey::WitchcraftCrystal => Self::WitchcraftCrystal,
            ContractGlobalResourceKey::ThoughtChainRing => Self::ThoughtChainRing,
            ContractGlobalResourceKey::IntelligenceReserve => Self::IntelligenceReserve,
            ContractGlobalResourceKey::UsautDrink => Self::UsautDrink,
            ContractGlobalResourceKey::Passion => Self::Passion,
            ContractGlobalResourceKey::EngineeringRobot => Self::EngineeringRobot,
        }
    }
}

/// Blueprint room definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractRoomBlueprint {
    pub id: String,
    pub kind: ContractFacilityKind,
    pub level: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ContractRoomProduct>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dorm_beds: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dorm_ambience_level: Option<u8>,
}

/// Blueprint scenario overrides.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractBlueprintScenario {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elite_facility_count: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sui_facility_count: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dorm_occupant_count: Option<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_workforce: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub initial_global: BTreeMap<ContractGlobalResourceKey, f64>,
}

/// Base layout blueprint wire DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractBaseBlueprint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default = "default_drone_cap")]
    pub drone_cap: u32,
    #[serde(default)]
    pub scenario: ContractBlueprintScenario,
    pub rooms: Vec<ContractRoomBlueprint>,
}

impl From<&ContractBaseBlueprint> for BaseBlueprint {
    fn from(bp: &ContractBaseBlueprint) -> Self {
        let initial_global: HashMap<GlobalResourceKey, f64> = bp
            .scenario
            .initial_global
            .iter()
            .map(|(k, v)| ((*k).into(), *v))
            .collect();
        Self {
            template: bp.template.clone(),
            drone_cap: bp.drone_cap,
            scenario: BlueprintScenario {
                elite_facility_count: bp.scenario.elite_facility_count,
                sui_facility_count: bp.scenario.sui_facility_count,
                dorm_occupant_count: bp.scenario.dorm_occupant_count,
                base_workforce: bp.scenario.base_workforce.clone(),
                initial_global,
            },
            rooms: bp
                .rooms
                .iter()
                .map(|r| RoomBlueprint {
                    id: RoomId::new(r.id.clone()),
                    kind: r.kind.into(),
                    level: r.level,
                    product: r.product.clone().map(Into::into),
                    dorm_beds: r.dorm_beds,
                    dorm_ambience_level: r.dorm_ambience_level,
                })
                .collect(),
        }
    }
}

impl From<&BaseBlueprint> for ContractBaseBlueprint {
    fn from(bp: &BaseBlueprint) -> Self {
        let mut initial_global = BTreeMap::new();
        for (k, v) in &bp.scenario.initial_global {
            let ck = match k {
                GlobalResourceKey::Matatabi => ContractGlobalResourceKey::Matatabi,
                GlobalResourceKey::Perception => ContractGlobalResourceKey::Perception,
                GlobalResourceKey::VirtualPower => ContractGlobalResourceKey::VirtualPower,
                GlobalResourceKey::VirtualGoldLines => ContractGlobalResourceKey::VirtualGoldLines,
                GlobalResourceKey::HumanFireworks => ContractGlobalResourceKey::HumanFireworks,
                GlobalResourceKey::SilentEcho => ContractGlobalResourceKey::SilentEcho,
                GlobalResourceKey::MonsterCuisine => ContractGlobalResourceKey::MonsterCuisine,
                GlobalResourceKey::Dream => ContractGlobalResourceKey::Dream,
                GlobalResourceKey::MusicalSection => ContractGlobalResourceKey::MusicalSection,
                GlobalResourceKey::MemoryFragment => ContractGlobalResourceKey::MemoryFragment,
                GlobalResourceKey::WitchcraftCrystal => {
                    ContractGlobalResourceKey::WitchcraftCrystal
                }
                GlobalResourceKey::ThoughtChainRing => ContractGlobalResourceKey::ThoughtChainRing,
                GlobalResourceKey::IntelligenceReserve => {
                    ContractGlobalResourceKey::IntelligenceReserve
                }
                GlobalResourceKey::UsautDrink => ContractGlobalResourceKey::UsautDrink,
                GlobalResourceKey::Passion => ContractGlobalResourceKey::Passion,
                GlobalResourceKey::EngineeringRobot => ContractGlobalResourceKey::EngineeringRobot,
            };
            initial_global.insert(ck, *v);
        }
        Self {
            template: bp.template.clone(),
            drone_cap: bp.drone_cap,
            scenario: ContractBlueprintScenario {
                elite_facility_count: bp.scenario.elite_facility_count,
                sui_facility_count: bp.scenario.sui_facility_count,
                dorm_occupant_count: bp.scenario.dorm_occupant_count,
                base_workforce: bp.scenario.base_workforce.clone(),
                initial_global,
            },
            rooms: bp
                .rooms
                .iter()
                .map(|r| ContractRoomBlueprint {
                    id: r.id.0.clone(),
                    kind: r.kind.into(),
                    level: r.level,
                    product: r.product.clone().map(Into::into),
                    dorm_beds: r.dorm_beds,
                    dorm_ambience_level: r.dorm_ambience_level,
                })
                .collect(),
        }
    }
}

/// Operator progression box entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractOperBoxEntry {
    pub id: String,
    pub name: String,
    pub elite: u8,
    #[serde(default)]
    pub level: u32,
    pub own: bool,
    #[serde(default)]
    pub potential: u8,
    #[serde(default)]
    pub rarity: u8,
}

impl From<&ContractOperBoxEntry> for OperBoxEntry {
    fn from(entry: &ContractOperBoxEntry) -> Self {
        Self {
            id: entry.id.clone(),
            name: entry.name.clone(),
            elite: entry.elite,
            level: entry.level,
            own: entry.own,
            potential: entry.potential,
            rarity: entry.rarity,
        }
    }
}

/// Request labels for diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractPlanLabels {
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub operbox: Option<String>,
}

/// Named rotation profiles accepted on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ContractRotationPreset {
    #[serde(rename = "single_24")]
    Single24,
    #[serde(rename = "abc_12_6_6")]
    Abc12_6_6,
    #[serde(rename = "abc_12_12_12")]
    Abc12_12_12,
    #[serde(rename = "main_backup_12_12")]
    MainBackup12_12,
    #[serde(rename = "main_backup_24_24")]
    MainBackup24_24,
    #[serde(rename = "fiammetta_8_8_4_4")]
    Fiammetta8_8_4_4,
    #[serde(rename = "abyssal_7_5_7_5")]
    Abyssal7_5_7_5,
    #[serde(rename = "auto")]
    Auto,
}

/// Explicit rotation topology + duration specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "topology", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContractRotationTopologySpec {
    Single { shift_hours: [f64; 1] },
    MainBackup { shift_hours: [f64; 2] },
    Abc { shift_hours: [f64; 3] },
    Auto { shift_hours: [f64; 2] },
}

/// Rotation selection input: named preset, bare `"auto"`, or explicit `{ topology, shift_hours }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ContractSolveRotationInput {
    Preset(ContractRotationPreset),
    Topology(ContractRotationTopologySpec),
}

impl Default for ContractSolveRotationInput {
    fn default() -> Self {
        Self::Preset(ContractRotationPreset::Abc12_6_6)
    }
}

impl ContractSolveRotationInput {
    pub fn to_core(&self) -> Result<RotationRequest> {
        match self {
            Self::Preset(ContractRotationPreset::Single24) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::Single24),
            )),
            Self::Preset(ContractRotationPreset::Abc12_6_6) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::Abc12_6_6),
            )),
            Self::Preset(ContractRotationPreset::Abc12_12_12) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::Abc12_12_12),
            )),
            Self::Preset(ContractRotationPreset::MainBackup12_12) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::MainBackup12_12),
            )),
            Self::Preset(ContractRotationPreset::MainBackup24_24) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::MainBackup24_24),
            )),
            Self::Preset(ContractRotationPreset::Fiammetta8_8_4_4) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::Fiammetta8_8_4_4),
            )),
            Self::Preset(ContractRotationPreset::Abyssal7_5_7_5) => Ok(RotationRequest::Timed(
                TimedRotationRequest::Named(TimedRotationProfile::Abyssal7_5_7_5),
            )),
            Self::Preset(ContractRotationPreset::Auto) => {
                Ok(RotationRequest::Auto(AutoRotationTiming {
                    shift_hours: [24.0, 24.0],
                }))
            }
            Self::Topology(ContractRotationTopologySpec::Single { shift_hours }) => {
                let req = TimedRotationRequest::Generic(GenericRotationTiming::Single {
                    shift_hours: *shift_hours,
                });
                req.validate_duration_input()?;
                Ok(RotationRequest::Timed(req.preserve_named_timing()))
            }
            Self::Topology(ContractRotationTopologySpec::MainBackup { shift_hours }) => {
                let req = TimedRotationRequest::Generic(GenericRotationTiming::MainBackup {
                    shift_hours: *shift_hours,
                });
                req.validate_duration_input()?;
                Ok(RotationRequest::Timed(req.preserve_named_timing()))
            }
            Self::Topology(ContractRotationTopologySpec::Abc { shift_hours }) => {
                let req = TimedRotationRequest::Generic(GenericRotationTiming::Abc {
                    shift_hours: *shift_hours,
                });
                req.validate_duration_input()?;
                Ok(RotationRequest::Timed(req.preserve_named_timing()))
            }
            Self::Topology(ContractRotationTopologySpec::Auto { shift_hours }) => {
                let timing = AutoRotationTiming {
                    shift_hours: *shift_hours,
                };
                timing.validate()?;
                Ok(RotationRequest::Auto(timing))
            }
        }
    }
}

/// Solver execution options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractSolveOptions {
    #[serde(default)]
    pub rotation: ContractSolveRotationInput,
    #[serde(default = "default_top_k")]
    pub top: usize,
    #[serde(default)]
    pub system_preferences: BTreeMap<String, String>,
    #[serde(default)]
    pub maa_title: Option<String>,
    #[serde(default = "default_true")]
    pub fiammetta_enable: bool,
    #[serde(default)]
    pub support_combinations_enable: bool,
    #[serde(default)]
    pub assert_invariants: bool,
}

impl Default for ContractSolveOptions {
    fn default() -> Self {
        Self {
            rotation: ContractSolveRotationInput::default(),
            top: default_top_k(),
            system_preferences: BTreeMap::new(),
            maa_title: None,
            fiammetta_enable: true,
            support_combinations_enable: false,
            assert_invariants: false,
        }
    }
}

/// Synchronous solve request for `POST /v1/solve`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SolveRequest {
    pub contract_version: u32,
    pub layout: ContractBaseBlueprint,
    pub operbox: Vec<ContractOperBoxEntry>,
    #[serde(default)]
    pub labels: ContractPlanLabels,
    #[serde(default)]
    pub options: ContractSolveOptions,
}

/// Explicit rotation execution mode discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractRotationMode {
    AutoRotation,
    Timed,
    Manual,
}

/// Daily production totals.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractDailyProduction {
    pub lmd: f64,
    pub pure_gold: f64,
    pub battle_records: f64,
    pub orundum: f64,
    pub originium_shards: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivalent_gold: Option<f64>,
}

/// Daily drone production contribution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractDroneProduction {
    pub lmd: f64,
    pub pure_gold: f64,
    pub battle_records: f64,
}

/// Aggregated daily efficiencies and output projections.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractDailyTotals {
    pub trade: f64,
    pub manufacture: f64,
    pub power: f64,
    pub production: ContractDailyProduction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_production: Option<ContractDroneProduction>,
}

/// Drone accounting entry per shift.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualShiftDroneSummary {
    pub shift_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_facility: Option<ContractFacilityKind>,
    pub lmd_per_day: f64,
    pub pure_gold_per_day: f64,
    pub battle_records_per_day: f64,
}

/// Aggregated drone accounting across all shifts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualDroneAccounting {
    pub total_lmd_per_day: f64,
    pub total_pure_gold_per_day: f64,
    pub total_battle_records_per_day: f64,
    pub per_shift: Vec<ManualShiftDroneSummary>,
}

/// Output kind for a room evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManualOutputKind {
    Lmd,
    PureGold,
    BattleRecords,
    OriginiumShards,
    Orundum,
    Power,
}

/// Single slot assignment inside a shift room.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractShiftSlotAssignment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_index: Option<u8>,
    #[serde(default)]
    pub is_locked: bool,
    #[serde(default)]
    pub is_autofill: bool,
    #[serde(default)]
    pub is_external: bool,
}

/// Per-room efficiency breakdown owned directly by `ContractShiftRoom.efficiency`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractRoomEfficiencyDetail {
    pub base_efficiency: f64,
    pub skill_efficiency: f64,
    pub global_efficiency: f64,
    pub total_efficiency: f64,
    pub order_multiplier: f64,
    pub final_efficiency: f64,
    pub gold_equivalent_efficiency: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gold_output_multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_equivalent_efficiency: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_kind: Option<ManualOutputKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_manual_skill_override: Option<f64>,
}

/// Shift-level aggregate efficiency summary without duplicated `room_lines`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractShiftEfficiencies {
    pub trade_efficiency: f64,
    pub manufacture_efficiency: f64,
    pub power_efficiency: f64,
    pub weighted_trade: f64,
    pub weighted_manufacture: f64,
    pub weighted_power: f64,
}

/// MAA operator group definition (`{ name, operators }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaGroup {
    pub name: String,
    pub operators: Vec<Option<String>>,
}

/// Ordered per-room state within a single shift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractShiftRoom {
    pub room_id: String,
    pub facility: ContractFacilityKind,
    pub level: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ContractRoomProduct>,
    pub slots: Vec<ContractShiftSlotAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efficiency: Option<ContractRoomEfficiencyDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill: Option<bool>,
    #[serde(default)]
    pub autofill_slots: Vec<usize>,
    #[serde(default)]
    pub skip: bool,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_groups: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_seats: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_complete: Option<bool>,
}

/// Shift-level events (Fiammetta, drones, training assist, recycle).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractShiftEvents {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiammetta_target: Option<String>,
    #[serde(default)]
    pub fiammetta_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_target_room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_target_facility: Option<ContractFacilityKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_summary: Option<ManualShiftDroneSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training_assist: Option<String>,
    #[serde(default)]
    pub empty_recycle: bool,
}

/// Structured warning attached to a schedule or shift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractScheduleWarning {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operators: Vec<String>,
}

/// Isomorphic single shift within `ContractScheduleModel`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractScheduleShift {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub duration_hours: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub periods: Option<Vec<[String; 2]>>,
    #[serde(default)]
    pub active_teams: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resting_team: Option<String>,
    pub efficiencies: ContractShiftEfficiencies,
    pub rooms: Vec<ContractShiftRoom>,
    pub events: ContractShiftEvents,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_groups: Option<Vec<ContractMaaGroup>>,
    #[serde(default)]
    pub warnings: Vec<ContractScheduleWarning>,
}

/// Auto-rotation timing DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoRotationTiming {
    pub shift_hours: [f64; 2],
}

/// Auto-rotation Fiammetta target state entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoFiammettaTarget {
    pub target: String,
    pub room_id: String,
    pub state: String,
}

/// Auto-rotation Fiammetta exchange timeline event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoFiammettaExchange {
    pub target: String,
    pub at_hours: f64,
    pub target_mood_before: f64,
    pub target_mood_after: f64,
    pub fiammetta_mood_before: f64,
    pub fiammetta_mood_after: f64,
    pub ready_after_hours: f64,
}

/// Strongly-typed auto-rotation Fiammetta service configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoFiammettaConfig {
    pub enabled: bool,
    pub available: bool,
    pub priority: Vec<String>,
    pub targets: Vec<ContractAutoFiammettaTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dorm_room_id: Option<String>,
    pub service_period_hours: f64,
    pub recovery_per_hour: f64,
    pub exchanges: Vec<ContractAutoFiammettaExchange>,
}

/// Constant dormitory support operators for auto rotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoDormSupport {
    pub room_id: String,
    pub operators: Vec<String>,
}

/// Lean auto-rotation metadata with no duplicate room/assignment copies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoRotationMeta {
    pub mode: String,
    pub timing: ContractAutoRotationTiming,
    pub complete: bool,
    pub constant_dorm_support: Vec<ContractAutoDormSupport>,
    pub fiammetta: ContractAutoFiammettaConfig,
}

/// Unified isomorphic `shifts[]` schedule model returned by `/v1/solve` and `/v1/manual/evaluate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractScheduleModel {
    pub rotation_mode: ContractRotationMode,
    pub profile_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_mode: Option<ManualScheduleMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    pub daily_is_estimate: bool,
    pub execution_complete: bool,
    pub daily: ContractDailyTotals,
    pub drone_accounting: ManualDroneAccounting,
    #[serde(default)]
    pub dorm_locks: Vec<String>,
    pub shifts: Vec<ContractScheduleShift>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_metadata: Option<ContractAutoRotationMeta>,
    #[serde(default)]
    pub warnings: Vec<ContractScheduleWarning>,
}

/// MAA Fiammetta configuration DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaFiammetta {
    pub enable: bool,
    pub target: String,
    pub order: String,
}

/// MAA drone configuration DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaDrones {
    pub enable: bool,
    pub room: String,
    pub index: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    pub order: String,
}

/// Detailed MAA operator entry (`{ name, skill? }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaDetailedOperator {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<u8>,
}

/// Polymorphic MAA operator slot entry (`string` name or `{ name, skill? }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ContractMaaOperatorEntry {
    Name(String),
    Detailed(ContractMaaDetailedOperator),
}

/// MAA room slot DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaRoomSlot {
    pub skip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub operators: Vec<Option<ContractMaaOperatorEntry>>,
    pub sort: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_operator_groups: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill_slots: Option<Vec<usize>>,
    /// One-based in-game preset for a fixed roster. Export only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip_deserializing, with = "u8", range(min = 1, max = 3))]
    pub preset_queue: Option<u8>,
}

/// MAA recycle room slot DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaRecycleSlot {
    pub operators: Vec<Option<ContractMaaOperatorEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_operator_groups: Option<bool>,
    /// One-based in-game preset for a fixed roster. Export only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip_deserializing, with = "u8", range(min = 1, max = 3))]
    pub preset_queue: Option<u8>,
}

/// MAA training room slot DTO (`operatorsA` / `operatorsB` / `skip`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaTrainingSlot {
    #[serde(
        rename = "operatorsA",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub operators_a: Option<Vec<String>>,
    #[serde(
        rename = "operatorsB",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub operators_b: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<bool>,
}

/// MAA room collections DTO.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaRooms {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trading: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacture: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dormitory: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hire: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing: Option<Vec<ContractMaaRoomSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recycle: Option<Vec<ContractMaaRecycleSlot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training: Option<Vec<ContractMaaTrainingSlot>>,
}

/// MAA single shift plan DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractMaaPlan {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<Vec<[String; 2]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<ContractMaaGroup>>,
    #[serde(rename = "Fiammetta")]
    pub fiammetta: ContractMaaFiammetta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drones: Option<ContractMaaDrones>,
    pub rooms: ContractMaaRooms,
}

/// Complete MAA schedule export DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMaaSchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(
        rename = "buildingType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub building_type: Option<u32>,
    #[serde(rename = "planTimes", default, skip_serializing_if = "Option::is_none")]
    pub plan_times: Option<String>,
    pub plans: Vec<ContractMaaPlan>,
}

/// Plan-level partial failure payload inside `SolveResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractPlanComputeError {
    pub code: String,
    pub stage: String,
    pub message: String,
}

/// Unified HTTP solve response for `POST /v1/solve` and completed `/v1/jobs/:id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SolveResponse {
    pub contract_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ContractScheduleModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<BoxProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training_advice: Option<PlayerTrainingAdviceReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ContractPlanComputeError>,
}

/// Asynchronous solve job submission request for `POST /v1/jobs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobSubmitRequest {
    /// Required idempotency key formatted as `"task:<task_id>:attempt:<attempt>"`.
    pub client_job_key: String,
    pub request: SolveRequest,
}

/// Job execution lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractJobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// Asynchronous job submission response (`202 Accepted`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobSubmitResponse {
    pub job_id: String,
    pub task_id: String,
    pub client_job_key: String,
    pub attempt: u64,
    pub status: ContractJobState,
}

/// Asynchronous job status/result/cancel response (`GET /v1/jobs/:id`, `DELETE /v1/jobs/:id`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobStatusResponse {
    pub job_id: String,
    pub task_id: String,
    pub client_job_key: String,
    pub attempt: u64,
    pub status: ContractJobState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<SolveResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiErrorResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

/// Manual evaluation calculation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManualEvaluateMode {
    Schedule,
    Efficiency,
}

/// Manual schedule timing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManualScheduleMode {
    Sequential,
    Period,
}

/// Isomorphic room input shared by `ContractScheduleDraft`, `ManualEvaluateRequest`, `MoodSimulateRequest`, and `ScheduleExportRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractScheduleExportRoomInput {
    pub room_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facility: Option<ContractFacilityKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    #[serde(default)]
    pub slots: Vec<ContractShiftSlotAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill: Option<bool>,
    #[serde(default)]
    pub autofill_slots: Vec<usize>,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default)]
    pub skip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_groups: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ContractRoomProduct>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_skill_efficiency_pct: Option<f64>,
}

/// Isomorphic shift input shared by `ContractScheduleDraft`, `ManualEvaluateRequest`, `MoodSimulateRequest`, and `ScheduleExportRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractScheduleExportShiftInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub duration_hours: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub periods: Option<Vec<[String; 2]>>,
    #[serde(default)]
    pub rooms: Vec<ContractScheduleExportRoomInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiammetta_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_target_room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training_assist: Option<String>,
    #[serde(default)]
    pub empty_recycle: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_groups: Option<Vec<ContractMaaGroup>>,
}

/// Typed dormitory bed lock input (`{ room_id, slot_index, from_shift, operator }`).
///
/// `operator: None` (serialized explicitly as `null`) represents an empty-bed lock
/// that blocks autofill and idle rest placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DormSlotLockInput {
    pub room_id: String,
    pub slot_index: usize,
    pub from_shift: usize,
    #[serde(default)]
    pub operator: Option<String>,
}

/// Manual schedule evaluation request for `POST /v1/manual/evaluate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManualEvaluateRequest {
    pub contract_version: u32,
    pub mode: ManualEvaluateMode,
    pub layout: ContractBaseBlueprint,
    pub operbox: Vec<ContractOperBoxEntry>,
    #[serde(default = "default_true")]
    pub fiammetta_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_mode: Option<ManualScheduleMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycles: Option<u8>,
    #[serde(default)]
    pub dorm_locks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dorm_slot_locks: Vec<DormSlotLockInput>,
    pub shifts: Vec<ContractScheduleExportShiftInput>,
    #[serde(default)]
    pub external_operator_names: Vec<String>,
}

/// Structured warning emitted by manual evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ManualEvaluationWarning {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operators: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_index: Option<usize>,
    pub message: String,
}

/// Manual schedule evaluation response for `POST /v1/manual/evaluate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualEvaluateResponse {
    pub contract_version: u32,
    pub mode: ManualEvaluateMode,
    pub schedule: ContractScheduleModel,
    pub warnings: Vec<ManualEvaluationWarning>,
    pub elapsed_ms: u64,
}

/// Fiammetta rule mode for mood simulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MoodFiammettaMode {
    Specified,
    Previous,
    Auto,
}

/// Fiammetta auxiliary rule configuration for a shift boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoodFiammettaRuleInput {
    pub enabled: bool,
    pub mode: MoodFiammettaMode,
    #[serde(default)]
    pub wait: bool,
}

/// Idle auxiliary rule configuration for `"cycle:shift:operator"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoodIdleRuleInput {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dorm: Option<String>,
}

/// Mood trajectory simulation request for `POST /v1/mood/simulate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoodSimulateRequest {
    pub contract_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_version: Option<String>,
    pub layout: ContractBaseBlueprint,
    pub operbox: Vec<ContractOperBoxEntry>,
    pub shifts: Vec<ContractScheduleExportShiftInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_mode: Option<ManualScheduleMode>,
    #[serde(default = "default_cycles")]
    pub cycles: u8,
    #[serde(default = "default_true")]
    pub fiammetta_enabled: bool,
    #[serde(default = "default_true")]
    pub idle_enabled: bool,
    #[serde(default)]
    pub dorm_locks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dorm_slot_locks: Vec<DormSlotLockInput>,
    #[serde(default)]
    pub fiammetta_rules: BTreeMap<u32, MoodFiammettaRuleInput>,
    #[serde(default)]
    pub idle_rules: BTreeMap<String, MoodIdleRuleInput>,
}

/// Mood event classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MoodEventKind {
    Entry,
    Idle,
    Skipped,
    ShiftChange,
    MoodZero,
    MoodFull,
}

/// Mood contribution polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MoodRateSide {
    Consume,
    Recover,
}

/// Single rule contribution in a mood rate ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodRateItem {
    pub rule_id: String,
    pub side: MoodRateSide,
    pub label: String,
    pub delta: f64,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    pub applied: bool,
}

/// Per-operator rate ledger within a `[t_start, t_end)` timeline segment.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodOperatorRateLedger {
    pub consume: f64,
    pub recover: f64,
    pub net: f64,
    pub items: Vec<MoodRateItem>,
}

/// Deterministic timeline event with exact left/right mood and room limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodTimelineEvent {
    pub seq: usize,
    pub time: f64,
    pub cycle: u8,
    pub shift: usize,
    pub kind: MoodEventKind,
    pub operator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub moods_before: BTreeMap<String, f64>,
    pub moods_after: BTreeMap<String, f64>,
    pub rooms_before: BTreeMap<String, Vec<String>>,
    pub rooms_after: BTreeMap<String, Vec<String>>,
}

/// Exact mood values and rate ledgers evaluated at a timeline breakpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodTimelinePoint {
    pub time: f64,
    pub moods: BTreeMap<String, f64>,
    pub rates: BTreeMap<String, MoodOperatorRateLedger>,
}

/// Half-open timeline segment `[start, end)` strictly between consecutive breakpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodTimelineSegment {
    pub start: f64,
    pub end: f64,
    pub cycle: u8,
    pub shift: usize,
    pub rooms: BTreeMap<String, Vec<String>>,
    pub rates: BTreeMap<String, MoodOperatorRateLedger>,
}

/// Candidate dorm placement option for an idle operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodIdleDormOperator {
    pub name: String,
    pub mood: f64,
}

/// Dorm room option for an idle operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodIdleDormOption {
    pub room: String,
    pub operators: Vec<MoodIdleDormOperator>,
    pub free: bool,
}

/// Idle operator entry emitted for interactive UI selection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodIdleCandidate {
    pub cycle: u8,
    pub shift: usize,
    pub operator: String,
    pub mood: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    pub options: Vec<MoodIdleDormOption>,
}

/// Mood trajectory simulation response for `POST /v1/mood/simulate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodSimulateResponse {
    pub input_version: String,
    pub names: Vec<String>,
    pub total_hours: f64,
    pub breakpoints: Vec<f64>,
    pub points: Vec<MoodTimelinePoint>,
    pub events: Vec<MoodTimelineEvent>,
    pub segments: Vec<MoodTimelineSegment>,
    pub idle_candidates: Vec<MoodIdleCandidate>,
    pub cycle_ends: Vec<BTreeMap<String, f64>>,
    pub effective_dorm_locks: Vec<String>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// Indexed single rule contribution in a v2 mood rate ledger (`POST /v1/mood/simulate-v2`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodRateItemV2 {
    pub rule_id: String,
    pub side: MoodRateSide,
    pub label: String,
    pub delta: f64,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "usize")]
    pub owner: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub skill: Option<String>,
    pub applied: bool,
}

/// Compact interned rate ledger (`c` consume, `r` recover, `n` net, `items` breakdown).
///
/// `rate_ledgers[0]` is always the canonical zero/empty ledger `{ c: 0, r: 0, n: 0, items: [] }`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodRateLedgerV2 {
    pub c: f64,
    pub r: f64,
    pub n: f64,
    pub items: Vec<MoodRateItemV2>,
}

/// Compact mood track piece tuple `[t0, t1, m0, m1, ledgerId]`.
pub type MoodTrackPieceV2 = (f64, f64, f64, f64, usize);

/// Compact single-timestamp rate ledger override `[time, ledgerId]`.
pub type MoodPointRateOverrideV2 = (f64, usize);

/// Compact room occupancy entry `[roomId, operatorIds]`.
pub type MoodRoomAssignmentV2 = (usize, Vec<usize>);

/// Compact operator-mood pair `[operatorId, mood]`.
pub type MoodOperatorMoodPairV2 = (usize, f64);

/// Per-operator compact mood trajectory track for `MoodSimulateV2Response`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodOperatorTrackV2 {
    pub op: usize,
    pub pieces: Vec<MoodTrackPieceV2>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "f64")]
    pub end_mood: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<MoodPointRateOverrideV2>")]
    pub point_rate_overrides: Option<Vec<MoodPointRateOverrideV2>>,
}

/// Compact room occupancy segment covering `[start, end)` for `(cycle, shift)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodRoomSegmentV2 {
    pub start: f64,
    pub end: f64,
    pub cycle: u8,
    pub shift: usize,
    pub rooms: Vec<MoodRoomAssignmentV2>,
}

/// Indexed timeline event for `MoodSimulateV2Response`.
///
/// `op` is intentionally serialized explicitly (`null` when absent, never omitted) to satisfy
/// strict consumer validation (`event.op === null`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodTimelineEventV2 {
    pub seq: usize,
    pub time: f64,
    pub cycle: u8,
    pub shift: usize,
    pub kind: MoodEventKind,
    #[schemars(required, schema_with = "required_nullable_usize_schema")]
    pub op: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Compact dormitory placement option for an idle candidate in `MoodSimulateV2Response`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodIdleDormOptionV2 {
    pub room: usize,
    pub free: bool,
    pub ops: Vec<MoodOperatorMoodPairV2>,
}

/// Indexed idle candidate entry in `MoodSimulateV2Response`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodIdleCandidateV2 {
    pub cycle: u8,
    pub shift: usize,
    pub op: usize,
    pub mood: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<usize>,
    pub options: Vec<MoodIdleDormOptionV2>,
}

/// Compact indexed mood trajectory simulation response for `POST /v1/mood/simulate-v2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodSimulateV2Response {
    #[schemars(schema_with = "mood_v2_schema_version_schema")]
    pub schema_version: u32,
    pub input_version: String,
    pub total_hours: f64,
    pub operators: Vec<String>,
    pub rooms: Vec<String>,
    pub rate_ledgers: Vec<MoodRateLedgerV2>,
    pub tracks: Vec<MoodOperatorTrackV2>,
    pub room_segments: Vec<MoodRoomSegmentV2>,
    pub events: Vec<MoodTimelineEventV2>,
    pub cycle_ends: Vec<Vec<MoodOperatorMoodPairV2>>,
    pub idle_candidates: Vec<MoodIdleCandidateV2>,
    pub effective_dorm_locks: Vec<String>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// Static room mood rate snapshot request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoodRatesSnapshotRequest {
    pub layout: ContractBaseBlueprint,
    pub operbox: Vec<ContractOperBoxEntry>,
    pub rooms: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub moods: BTreeMap<String, f64>,
}

/// Static room mood rate snapshot response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodRatesSnapshotResponse {
    pub rates: BTreeMap<String, MoodOperatorRateLedger>,
    pub warnings: Vec<String>,
}

/// Format hint for `/v1/schedule/import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleImportFormatHint {
    Auto,
    Maa,
    Mower,
}

/// Concrete external schedule format discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleExternalFormat {
    Maa,
    Mower,
}

/// Source kind discriminator for `/v1/schedule/export`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleExportSourceKind {
    Calculator,
    #[default]
    Manual,
}

/// Preserved original room baseline metadata captured at import time for lossless round-trip export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractScheduleImportRoomBaseline {
    pub room_id: String,
    #[serde(default)]
    pub operators: Vec<Option<String>>,
    #[serde(default)]
    pub skill_indexes: Vec<Option<u8>>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill: Option<bool>,
    #[serde(default)]
    pub autofill_slots: Vec<usize>,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default)]
    pub skip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_groups: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ContractRoomProduct>,
}

/// Preserved shift-level baseline metadata captured at import time for exact unchanged-shift detection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractScheduleImportShiftBaseline {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub duration_hours: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub periods: Option<Vec<[String; 2]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiammetta_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_target_room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training_assist: Option<String>,
    #[serde(default)]
    pub empty_recycle: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_groups: Option<Vec<ContractMaaGroup>>,
}

/// Structured baseline context captured from an imported external schedule so untouched plans/slots stay lossless on export.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractScheduleImportContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub building_type: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_times: Option<String>,
    /// Complete imported MAA plans skeleton (including inactive/unexpanded plans & original `period` ordering).
    #[serde(default)]
    pub plans: Vec<ContractMaaPlan>,
    /// Mapping from expanded `draft.shifts[i]` to its source plan index in `plans`.
    #[serde(default)]
    pub source_indexes: Vec<Option<usize>>,
    /// Per-shift metadata baseline captured at import time for exact unchanged-shift detection.
    #[serde(default)]
    pub shift_baselines: Vec<ContractScheduleImportShiftBaseline>,
    /// Per-shift room baseline captured at import time for surgical Bug #2 unchanged-room detection.
    #[serde(default)]
    pub shift_room_baselines: Vec<Vec<ContractScheduleImportRoomBaseline>>,
}

/// Isomorphic imported schedule draft returned by `POST /v1/schedule/import`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractScheduleDraft {
    pub schedule_mode: ManualScheduleMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default)]
    pub external_operator_names: Vec<String>,
    pub shifts: Vec<ContractScheduleExportShiftInput>,
}

/// Edge schedule import request for `POST /v1/schedule/import`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScheduleImportRequest {
    pub contract_version: u32,
    pub raw_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_hint: Option<ScheduleImportFormatHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_layout: Option<ContractBaseBlueprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operbox: Option<Vec<ContractOperBoxEntry>>,
}

/// Edge schedule import response for `POST /v1/schedule/import`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleImportResponse {
    pub detected_format: ScheduleExternalFormat,
    pub layout: ContractBaseBlueprint,
    pub schedule: ContractScheduleDraft,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_context: Option<ContractScheduleImportContext>,
    #[serde(default)]
    pub lossy_notes: Vec<String>,
}

/// Export formatting options for `POST /v1/schedule/export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractScheduleExportOptions {
    /// Opt in to MAA presets for ordinary timed main/backup or ABC calculator schedules.
    #[serde(default)]
    pub include_preset_queue: bool,
    #[serde(default)]
    pub strict_operator_order: bool,
    #[serde(default = "default_true")]
    pub allow_replacement_sort: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Default for ContractScheduleExportOptions {
    fn default() -> Self {
        Self {
            include_preset_queue: false,
            strict_operator_order: false,
            allow_replacement_sort: true,
            title: None,
            author: None,
            description: None,
        }
    }
}

/// Edge schedule export request for `POST /v1/schedule/export`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScheduleExportRequest {
    pub contract_version: u32,
    pub target_format: ScheduleExternalFormat,
    #[serde(default)]
    pub source_kind: ScheduleExportSourceKind,
    #[serde(default = "default_rotation_mode")]
    pub rotation_mode: ContractRotationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_key: Option<String>,
    pub layout: ContractBaseBlueprint,
    pub shifts: Vec<ContractScheduleExportShiftInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_mode: Option<ManualScheduleMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default = "default_true")]
    pub fiammetta_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycles: Option<u8>,
    #[serde(default)]
    pub dorm_locks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dorm_slot_locks: Vec<DormSlotLockInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_shift: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_cycle: Option<u8>,
    #[serde(default)]
    pub preserve_fresh_candidates: bool,
    #[serde(default)]
    pub options: ContractScheduleExportOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_context: Option<ContractScheduleImportContext>,
}

impl ScheduleExportRequest {
    pub(crate) fn effective_execution_complete(&self) -> bool {
        self.execution_complete
            .unwrap_or(self.rotation_mode != ContractRotationMode::AutoRotation)
    }
}

fn default_rotation_mode() -> ContractRotationMode {
    ContractRotationMode::Manual
}

/// Single operator entry in a Mower facility plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMowerPlanEntry {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<Vec<String>>,
}

/// Single facility entry inside Mower `plan1`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMowerFacility {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plans: Option<Vec<ContractMowerPlanEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
}

/// Mower configuration block (`conf`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMowerConf {
    pub ling_xi: u32,
    pub exhaust_require: String,
    pub rest_in_full: String,
    pub resting_priority: String,
    pub workaholic: String,
    pub refresh_trading: String,
    pub refresh_drained: String,
    pub ope_resting_priority: String,
}

/// Scalar configuration value used in Mower backup plans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ContractMowerConfigScalar {
    Bool(bool),
    Number(f64),
    Text(String),
}

/// Mower backup plan entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMowerBackupPlan {
    pub name: String,
    #[serde(default)]
    pub plan: BTreeMap<String, Option<ContractMowerFacility>>,
    #[serde(default)]
    pub conf: BTreeMap<String, ContractMowerConfigScalar>,
    #[serde(default)]
    pub task: BTreeMap<String, Option<Vec<String>>>,
    #[serde(default)]
    pub trigger: BTreeMap<String, ContractMowerConfigScalar>,
    pub trigger_timing: String,
}

/// Complete Mower `plan.json` document DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMowerPlanDocument {
    #[serde(rename = "default", default = "default_mower_conf_version")]
    pub default_plan: String,
    pub plan1: BTreeMap<String, Option<ContractMowerFacility>>,
    pub conf: ContractMowerConf,
    #[serde(default)]
    pub backup_plans: Vec<ContractMowerBackupPlan>,
}

/// Edge schedule export response for `POST /v1/schedule/export`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleExportResponse {
    pub target_format: ScheduleExternalFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_document: Option<ContractMaaSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_documents_by_cycle: Option<Vec<ContractMaaSchedule>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mower_document: Option<ContractMowerPlanDocument>,
    #[serde(default)]
    pub lossy_notes: Vec<String>,
}

/// Aggregate schema root used by `infra-cli export-contracts` to emit a single unified JSON Schema bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HttpV1ContractBundle {
    pub health: HealthResponse,
    pub capabilities: CapabilitiesResponse,
    pub error: ApiErrorResponse,
    pub solve_request: SolveRequest,
    pub solve_response: SolveResponse,
    pub job_submit_request: JobSubmitRequest,
    pub job_submit_response: JobSubmitResponse,
    pub job_status_response: JobStatusResponse,
    pub manual_evaluate_request: ManualEvaluateRequest,
    pub manual_evaluate_response: ManualEvaluateResponse,
    pub mood_simulate_request: MoodSimulateRequest,
    pub mood_simulate_response: MoodSimulateResponse,
    pub mood_simulate_v2_response: MoodSimulateV2Response,
    pub mood_rates_snapshot_request: MoodRatesSnapshotRequest,
    pub mood_rates_snapshot_response: MoodRatesSnapshotResponse,
    pub schedule_import_request: ScheduleImportRequest,
    pub schedule_import_response: ScheduleImportResponse,
    pub schedule_export_request: ScheduleExportRequest,
    pub schedule_export_response: ScheduleExportResponse,
}

/// Validate a non-empty `OperBoxEntry` slice converted from contracts DTOs.
pub fn validate_contract_operbox(entries: &[ContractOperBoxEntry]) -> Result<()> {
    if entries.is_empty() || entries.len() > 1000 {
        return Err(Error::msg(
            "operbox must contain between 1 and 1000 entries",
        ));
    }
    Ok(())
}
