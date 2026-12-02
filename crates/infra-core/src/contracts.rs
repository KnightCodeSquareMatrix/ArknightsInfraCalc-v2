//! Single source of truth for HTTP v1 protocol DTOs, JSON Schema, OpenAPI, and TypeScript generation.
//!
//! All associative maps in this module use [`BTreeMap`] rather than `HashMap` to guarantee
//! deterministic schema and OpenAPI output ordering.

use std::collections::{BTreeMap, HashMap};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
use crate::types::RecipeKind;

pub const HTTP_API_VERSION: &str = "v1";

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
    pub protocol_version: u32,
    pub supported_plan_schema_versions: Vec<u32>,
    pub http_api_version: String,
    pub features: Vec<String>,
    pub solver_executable_sha256: String,
    pub solver_git_commit: Option<String>,
    pub solver_built_at: Option<String>,
    pub data_fingerprint: String,
    pub lanes: LanesStatusDto,
}

/// Facility kind wire enum.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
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
pub struct ContractTradeProductSpec {
    pub order: ContractTradeOrderKind,
}

/// Factory room product payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractFactoryProductSpec {
    pub recipe: ContractFactoryRecipeKind,
}

/// Production room product configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ContractRoomProduct {
    Trade { trade: ContractTradeProductSpec },
    Factory { factory: ContractFactoryProductSpec },
}

impl From<ContractRoomProduct> for RoomProduct {
    fn from(value: ContractRoomProduct) -> Self {
        match value {
            ContractRoomProduct::Trade { trade } => Self::Trade {
                order: trade.order.into(),
            },
            ContractRoomProduct::Factory { factory } => Self::Factory {
                recipe: factory.recipe.into(),
            },
        }
    }
}

impl From<RoomProduct> for ContractRoomProduct {
    fn from(value: RoomProduct) -> Self {
        match value {
            RoomProduct::Trade { order } => Self::Trade {
                trade: ContractTradeProductSpec {
                    order: order.into(),
                },
            },
            RoomProduct::Factory { recipe } => Self::Factory {
                factory: ContractFactoryProductSpec {
                    recipe: recipe.into(),
                },
            },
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

fn default_drone_cap() -> u32 {
    135
}

/// Base layout blueprint wire DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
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

/// Operator progression box entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
pub struct ContractPlanLabels {
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub operbox: Option<String>,
}

/// Named rotation profiles accepted on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ContractRotationPreset {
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
#[serde(tag = "topology", rename_all = "snake_case")]
pub enum ContractRotationTopologySpec {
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

fn default_top_k() -> usize {
    20
}

fn default_true() -> bool {
    true
}

/// Solver execution options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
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

fn default_solve_schema_version() -> u32 {
    8
}

/// Synchronous solve request for `POST /v1/solve`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SolveRequest {
    #[serde(default = "default_solve_schema_version")]
    pub schema_version: u32,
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

/// Single room efficiency line inside a shift.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractRoomEfficiencyLine {
    pub room_id: String,
    pub operator_count: usize,
    #[serde(default)]
    pub operator_efficiency: f64,
    #[serde(default)]
    pub base_efficiency: f64,
    #[serde(default)]
    pub station_efficiency: f64,
    #[serde(default)]
    pub global_efficiency: f64,
    #[serde(default)]
    pub total_efficiency: f64,
    #[serde(default)]
    pub order_multiplier: f64,
    #[serde(default)]
    pub equivalent_efficiency: f64,
    #[serde(default)]
    pub trade_output_per_day: f64,
    #[serde(default)]
    pub unit_trade_per_day: f64,
    #[serde(default)]
    pub unit_gold_per_day: f64,
    #[serde(default)]
    pub unit_originium_per_day: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_rule_id: Option<String>,
    #[serde(default)]
    pub manufacture_unit_output_per_day: f64,
    #[serde(default)]
    pub manufacture_output_per_day: f64,
    #[serde(default)]
    pub trade_equivalent_efficiency: f64,
    #[serde(default)]
    pub gold_equivalent_efficiency: f64,
    #[serde(default)]
    pub combined_output_value: f64,
    #[serde(default)]
    pub trade_efficiency: f64,
    #[serde(default)]
    pub trade_skill_efficiency: f64,
    #[serde(default)]
    pub manufacture_efficiency: f64,
    #[serde(default)]
    pub manufacture_skill_efficiency: f64,
    #[serde(default)]
    pub power_efficiency: f64,
    #[serde(default)]
    pub power_skill_efficiency: f64,
}

/// Shift-level efficiency summary.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractShiftEfficiencies {
    pub trade_efficiency: f64,
    pub manufacture_efficiency: f64,
    pub power_efficiency: f64,
    pub room_lines: Vec<ContractRoomEfficiencyLine>,
}

/// Auto-rotation timing DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoRotationTiming {
    pub shift_hours: [f64; 2],
}

/// Auto-rotation room summary DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoRoomSummary {
    pub room_id: String,
    pub facility: ContractFacilityKind,
    pub main_missing_seats: usize,
    pub backup_missing_seats: usize,
    pub main_complete: bool,
    pub backup_complete: bool,
    pub main: serde_json::Value,
    pub backup: serde_json::Value,
}

/// Auto-rotation metadata projection (`auto_rotation` field).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractAutoRotationMetadata {
    pub mode: String,
    pub timing: ContractAutoRotationTiming,
    pub complete: bool,
    pub rooms: Vec<ContractAutoRoomSummary>,
    /// Ordered `[room_id, operators]` pairs matching `auto_protocol.rs` serialization order.
    pub constant_dorm_support: Vec<(String, Vec<String>)>,
    pub assignment_plans: Vec<serde_json::Value>,
    pub fiammetta: serde_json::Value,
    pub maa_execution_complete: bool,
}

/// Shift summary inside solve rotation response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractRotationShiftSummary {
    pub index: usize,
    pub duration_hours: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_teams: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resting_team: Option<String>,
    pub assignment: serde_json::Value,
    pub efficiencies: ContractShiftEfficiencies,
    pub weighted_trade: f64,
    pub weighted_manufacture: f64,
    pub weighted_power: f64,
}

/// Rotation summary in `SolveResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContractSolveRotation {
    pub profile: String,
    pub rotation_mode: ContractRotationMode,
    pub daily: ContractDailyTotals,
    pub daily_is_estimate: bool,
    pub shifts: Vec<ContractRotationShiftSummary>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_rotation: Option<ContractAutoRotationMetadata>,
}

/// MAA Fiammetta configuration DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMaaFiammetta {
    pub enable: bool,
    pub target: String,
    pub order: String,
}

/// MAA drone configuration DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMaaDrones {
    pub enable: bool,
    pub room: String,
    pub index: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    pub order: String,
}

/// Polymorphic MAA operator slot entry (`string` name or `{ name, skill? }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ContractMaaOperatorEntry {
    Name(String),
    Detailed {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill: Option<u8>,
    },
}

/// MAA room slot DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMaaRoomSlot {
    pub skip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub operators: Vec<Option<ContractMaaOperatorEntry>>,
    pub sort: bool,
    pub autofill: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_operator_groups: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill_slots: Option<Vec<usize>>,
}

/// MAA recycle room slot DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractMaaRecycleSlot {
    pub operators: Vec<Option<ContractMaaOperatorEntry>>,
    pub autofill: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_operator_groups: Option<bool>,
}

/// MAA training room slot DTO (`operatorsA` / `operatorsB` / `skip`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
pub struct ContractMaaPlan {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<Vec<[String; 2]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<serde_json::Value>,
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
    pub schema_version: u32,
    pub rotation_mode: ContractRotationMode,
    pub daily_is_estimate: bool,
    pub maa_execution_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<ContractSolveRotation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa: Option<ContractMaaSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training_advice: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ContractPlanComputeError>,
}

/// Asynchronous solve job submission request for `POST /v1/jobs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobSubmitRequest {
    /// Required idempotency key formatted as `"task:<task_id>:attempt:<attempt>"`.
    /// `POST /v1/jobs` maps each `client_job_key` (1-to-1 with `(task_id, attempt)`)
    /// idempotently to its dedicated `job_id`.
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
    /// Unique backend job identifier mapped 1-to-1 from `client_job_key` / `(task_id, attempt)`.
    pub job_id: String,
    pub task_id: String,
    pub client_job_key: String,
    pub attempt: u64,
    pub status: ContractJobState,
}

/// Asynchronous job status/result/cancel response (`GET /v1/jobs/:id`, `DELETE /v1/jobs/:id`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobStatusResponse {
    /// Unique backend job identifier mapped 1-to-1 from `client_job_key` / `(task_id, attempt)`.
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

/// Per-shift room assignment input for manual evaluation and mood simulation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualRoomAssignmentInput {
    #[serde(default)]
    pub operators: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofill_slots: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ContractRoomProduct>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_skill_efficiency_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_groups: Option<bool>,
}

/// Per-shift manual schedule definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualShiftInput {
    pub duration_hours: f64,
    #[serde(default)]
    pub rooms: BTreeMap<String, ManualRoomAssignmentInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiammetta_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drone_target_room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training_assist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_recycle: Option<bool>,
}

/// Preserved MAA import metadata for manual schedule round-trip export.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ManualMaaImportMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Manual schedule evaluation request for `POST /v1/manual/evaluate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualEvaluateRequest {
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
    pub shifts: Vec<ManualShiftInput>,
    #[serde(default)]
    pub external_operator_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_import: Option<ManualMaaImportMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_title: Option<String>,
    /// Selected cycle index (0-based, defaults to `0`) for the primary `maa_plan` export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_cycle: Option<u8>,
}

/// Output kind for a manual room evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManualOutputKind {
    Lmd,
    PureGold,
    BattleRecords,
    OriginiumShards,
    Power,
}

/// Per-room evaluation metrics in a manual shift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualRoomEvaluation {
    pub room_id: String,
    pub facility: ContractFacilityKind,
    pub members: Vec<String>,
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

/// Per-shift summary for manual evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ManualShiftSummary {
    pub index: usize,
    pub duration_hours: f64,
    pub trade_efficiency: f64,
    pub manufacture_efficiency: f64,
    pub power_efficiency: f64,
    pub weighted_trade: f64,
    pub weighted_manufacture: f64,
    pub weighted_power: f64,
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
    pub mode: ManualEvaluateMode,
    pub rooms_by_shift: Vec<Vec<ManualRoomEvaluation>>,
    pub shifts: Vec<ManualShiftSummary>,
    pub daily: ContractDailyTotals,
    pub drone_accounting: ManualDroneAccounting,
    pub effective_dorm_locks: Vec<String>,
    pub maa_plan: ContractMaaSchedule,
    /// Lossless per-cycle MAA schedule projections when multiple cycles have distinct dorm locks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maa_plans_by_cycle: Option<Vec<ContractMaaSchedule>>,
    pub maa_lossy_notes: Vec<String>,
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
pub struct MoodFiammettaRuleInput {
    pub enabled: bool,
    pub mode: MoodFiammettaMode,
    pub wait: bool,
}

/// Idle auxiliary rule configuration for `"cycle:shift:operator"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MoodIdleRuleInput {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dorm: Option<String>,
}

fn default_cycles() -> u8 {
    1
}

/// Mood trajectory simulation request for `POST /v1/mood/simulate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodSimulateRequest {
    pub input_version: String,
    pub layout: ContractBaseBlueprint,
    pub operbox: Vec<ContractOperBoxEntry>,
    pub shifts: Vec<ManualShiftInput>,
    #[serde(default = "default_cycles")]
    pub cycles: u8,
    #[serde(default = "default_true")]
    pub fiammetta_enabled: bool,
    #[serde(default = "default_true")]
    pub idle_enabled: bool,
    #[serde(default)]
    pub dorm_locks: Vec<String>,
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

/// Exact mood values and rate ledgers evaluated at a timeline breakpoint (`t = 0`,
/// mood threshold crossings, event boundaries, or `t = total_hours`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodTimelinePoint {
    /// Breakpoint timestamp in hours from simulation start (`[0, total_hours]`).
    pub time: f64,
    /// Exact operator mood snapshot (`operator -> mood` in `[0.0, 24.0]`) evaluated at `time`.
    pub moods: BTreeMap<String, f64>,
    /// Exact per-operator mood rate ledgers evaluated at `time`.
    pub rates: BTreeMap<String, MoodOperatorRateLedger>,
}

/// Half-open timeline segment `[start, end)` strictly between consecutive breakpoints
/// (no mood threshold crossing occurs inside `(start, end)`).
///
/// For any cursor `t` strictly inside `(start, end)`, operator moods interpolate linearly
/// from the adjacent `points` / post-event boundary state using `rates`, and `rates`
/// applies identically at `t - epsilon` and `t + epsilon` inside the segment; exact
/// queries at `t = 0`, threshold crossings, events, or `t = total_hours` read `points`
/// (and `events` left/right limits on instantaneous jumps) with zero backend requests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoodTimelineSegment {
    /// Segment start time in hours (inclusive).
    pub start: f64,
    /// Segment end time in hours (exclusive, or `total_hours` at simulation end).
    pub end: f64,
    /// Zero-based cycle index covering `[start, end)`.
    pub cycle: u8,
    /// Zero-based shift index within `cycle`.
    pub shift: usize,
    /// Active room occupancy (`room_id -> operator names`) throughout `[start, end)`.
    pub rooms: BTreeMap<String, Vec<String>>,
    /// Exact per-operator mood consumption/recovery rate ledgers active across `(start, end)`.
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
    /// Sorted breakpoint timestamps (`t = 0`, threshold crossings, event boundaries, `t = total_hours`).
    pub breakpoints: Vec<f64>,
    /// Exact mood and rate ledger snapshots at each breakpoint for lossless client-side cursor lookup.
    pub points: Vec<MoodTimelinePoint>,
    pub events: Vec<MoodTimelineEvent>,
    pub segments: Vec<MoodTimelineSegment>,
    pub idle_candidates: Vec<MoodIdleCandidate>,
    pub cycle_ends: Vec<BTreeMap<String, f64>>,
    pub effective_dorm_locks: Vec<String>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// Static room mood rate snapshot request (for 3,131-case rate verification probe).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    pub mood_rates_snapshot_request: MoodRatesSnapshotRequest,
    pub mood_rates_snapshot_response: MoodRatesSnapshotResponse,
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
