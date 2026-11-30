use std::path::PathBuf;

use infra_core::box_profile::BoxProfile;
use infra_core::export::MaaSchedule;
use infra_core::schedule::{
    DailyTotals, ShiftEfficiencies, TeamLabel, TeamRotationReport, TimedRotationProfile,
};
use infra_core::training_advice::PlayerTrainingAdviceReport;
use serde::{Deserialize, Serialize};

use super::SolverBuildInfo;

#[derive(Debug, Deserialize)]
pub(super) struct ServeRequest {
    #[serde(default)]
    pub(super) id: serde_json::Value,
    pub(super) method: String,
    #[serde(default)]
    pub(super) params: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub(super) struct ServeResponse<T: Serialize> {
    pub(super) id: serde_json::Value,
    pub(super) ok: bool,
    pub(super) elapsed_ms: u128,
    pub(super) solver: SolverBuildInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<ServeError>,
}

#[derive(Debug, Serialize)]
pub(super) struct ServeError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stage: Option<&'static str>,
    pub(super) message: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct PlanParams {
    #[serde(default)]
    pub(super) operbox: Option<PathBuf>,
    #[serde(default)]
    pub(super) layout: Option<PathBuf>,
    #[serde(default)]
    pub(super) baseline: Option<PathBuf>,
    #[serde(default)]
    pub(super) top: Option<usize>,
    #[serde(default)]
    pub(super) rotation: Option<TimedRotationProfile>,
    #[serde(default)]
    pub(super) profile_out: Option<PathBuf>,
    #[serde(default)]
    pub(super) maa_out: Option<PathBuf>,
    #[serde(default)]
    pub(super) output_dir: Option<PathBuf>,
    #[serde(default)]
    pub(super) maa_title: Option<String>,
    #[serde(default)]
    pub(super) support_combinations_enable: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct PlanResult {
    pub(super) layout: String,
    pub(super) operbox: String,
    pub(super) owned: usize,
    pub(super) top: usize,
    pub(super) rotation: TimedRotationProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) profile_out: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) maa_out: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) output_dir: Option<String>,
    pub(super) daily_trade_efficiency: infra_core::Efficiency,
    pub(super) daily_manufacture_efficiency: infra_core::Efficiency,
    pub(super) daily_power_efficiency: infra_core::Efficiency,
    pub(super) shifts: Vec<infra_core::schedule::TeamShiftResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(in crate::commands) struct PlanComputeResult<R = RotationSummary> {
    pub(in crate::commands) schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::commands) profile: Option<BoxProfile>,
    pub(in crate::commands) rotation: Option<R>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::commands) maa: Option<MaaSchedule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::commands) training_advice: Option<PlayerTrainingAdviceReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::commands) error: Option<PlanComputeResultError>,
}

#[derive(Debug, Serialize)]
pub(in crate::commands) struct PlanComputeResultError {
    pub(super) code: &'static str,
    pub(super) stage: &'static str,
    pub(super) message: String,
}

#[derive(Debug, Serialize)]
pub(in crate::commands) struct RotationSummary {
    pub(super) profile: TimedRotationProfile,
    pub(super) daily: DailyTotals,
    pub(super) shifts: Vec<RotationShiftSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct RotationShiftSummary {
    pub(super) index: usize,
    pub(super) duration_hours: f64,
    pub(super) active_teams: Vec<TeamLabel>,
    pub(super) resting_team: TeamLabel,
    pub(super) assignment: infra_core::layout::BaseAssignment,
    pub(super) efficiencies: ShiftEfficiencies,
    pub(super) weighted_trade: infra_core::Efficiency,
    pub(super) weighted_manufacture: infra_core::Efficiency,
    pub(super) weighted_power: infra_core::Efficiency,
}

impl From<&TeamRotationReport> for RotationSummary {
    fn from(rotation: &TeamRotationReport) -> Self {
        Self {
            profile: rotation.profile,
            daily: rotation.daily.clone(),
            shifts: rotation
                .shifts
                .iter()
                .map(|shift| RotationShiftSummary {
                    index: shift.index,
                    duration_hours: shift.duration_hours,
                    active_teams: shift.active_teams.clone(),
                    resting_team: shift.resting_team,
                    assignment: shift.assignment.clone(),
                    efficiencies: shift.efficiencies.clone(),
                    weighted_trade: shift.weighted_trade,
                    weighted_manufacture: shift.weighted_manufacture,
                    weighted_power: shift.weighted_power,
                })
                .collect(),
            warnings: rotation.warnings.clone(),
        }
    }
}

pub(super) fn error_response(
    id: serde_json::Value,
    elapsed_ms: u128,
    message: String,
) -> ServeResponse<serde_json::Value> {
    ServeResponse {
        id,
        ok: false,
        elapsed_ms,
        solver: SolverBuildInfo::current(),
        result: None,
        error: Some(ServeError {
            code: None,
            stage: None,
            message,
        }),
    }
}

pub(super) fn coded_error_response(
    id: serde_json::Value,
    elapsed_ms: u128,
    code: &'static str,
    stage: &'static str,
    message: String,
) -> ServeResponse<serde_json::Value> {
    coded_error_response_with_result(id, elapsed_ms, code, stage, message, None)
}

pub(super) fn coded_error_response_with_result(
    id: serde_json::Value,
    elapsed_ms: u128,
    code: &'static str,
    stage: &'static str,
    message: String,
    result: Option<serde_json::Value>,
) -> ServeResponse<serde_json::Value> {
    ServeResponse {
        id,
        ok: false,
        elapsed_ms,
        solver: SolverBuildInfo::current(),
        result,
        error: Some(ServeError {
            code: Some(code),
            stage: Some(stage),
            message,
        }),
    }
}

pub(super) fn plan_compute_error_result(
    schema_version: Option<u32>,
    message: String,
) -> serde_json::Value {
    let mut result = serde_json::json!({
        "error": {
            "code": "PLAN_FAILED",
            "stage": "plan.compute",
            "message": message,
        },
        "rotation": null,
    });
    if let Some(schema_version) = schema_version {
        result["schema_version"] = serde_json::json!(schema_version);
    }
    result
}
