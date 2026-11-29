use serde::{Deserialize, Serialize};

use crate::layout::RoomId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProducerAdmission {
    DeferredOptional,
    ExcludedAutomatic,
    PlanRequired,
    NormalObservation,
    PolicyManaged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleDependencyRelation {
    ExactPresence,
    RequiresPresence,
    None,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProducerRule {
    pub id: String,
    pub source_buff_id: String,
    pub admission: ProducerAdmission,
    pub target_facility: String,
    pub schedule_relation: ScheduleDependencyRelation,
    #[serde(default = "default_on_shifts")]
    pub on_shifts: u8,
    #[serde(default = "default_off_shifts")]
    pub off_shifts: u8,
}

fn default_on_shifts() -> u8 {
    2
}

fn default_off_shifts() -> u8 {
    1
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProducerRuleCatalog {
    pub version: u32,
    pub rules: Vec<ProducerRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedProducerDependency {
    pub rule_id: String,
    pub source_buff_id: String,
    pub producers: Vec<String>,
    pub consumers: Vec<String>,
    pub target_facility: String,
    pub target_rooms: Vec<RoomId>,
    pub relation: ScheduleDependencyRelation,
    pub on_shifts: u8,
    pub off_shifts: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_contribution: Option<f64>,
}
