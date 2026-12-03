//! 自动轮换的 Worker 协议投影；不改变 core 的独立两态报告。

use infra_core::cancel::CancelToken;
use infra_core::layout::{AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, RoomId};
use infra_core::operbox::OperBox;
use infra_core::plan_app::{
    execute_plan_with_resources, AppSolveOutcome, PlanAppInput, PlanAppResources,
};
use infra_core::schedule::{
    AutoFiammettaConfig, AutoRoomState, AutoRotationTiming, DailyTotals, RotationRequest,
    ShiftEfficiencies, TimedRotationProfile, TimedRotationRequest,
};
use infra_core::training_advice::TrainingAdviceKnowledge;
use infra_core::{Efficiency, Error};
use serde::{Deserialize, Serialize};

use super::plan_compute::{PlanComputeOptions, PlanResources};
use super::serve::PlanComputeResult;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum PlanRotationRequest {
    Auto(AutoRequest),
    AutoDefault(AutoDefaultRequest),
    Timed(TimedRotationRequest),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AutoDefaultRequest {
    Auto,
}

impl Default for PlanRotationRequest {
    fn default() -> Self {
        Self::Timed(TimedRotationRequest::default())
    }
}

impl PlanRotationRequest {
    pub(super) fn to_core(&self) -> RotationRequest {
        match self {
            Self::Timed(request) => RotationRequest::Timed(*request),
            Self::Auto(request) => RotationRequest::Auto(AutoRotationTiming {
                shift_hours: request.shift_hours,
            }),
            Self::AutoDefault(_) => RotationRequest::Auto(AutoRotationTiming {
                shift_hours: [24.0, 24.0],
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AutoRequest {
    #[serde(rename = "topology")]
    _topology: AutoTopology,
    pub shift_hours: [f64; 2],
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AutoTopology {
    Auto,
}

#[derive(Serialize)]
struct AutoShiftSummary<'a> {
    index: usize,
    duration_hours: f64,
    // 沿用公共两班展示结构，不生成活动队、休息队或定时转换。
    assignment: &'a BaseAssignment,
    efficiencies: &'a ShiftEfficiencies,
    weighted_trade: Efficiency,
    weighted_manufacture: Efficiency,
    weighted_power: Efficiency,
}

#[derive(Serialize)]
struct AutoRoomSummary<'a> {
    room_id: &'a RoomId,
    facility: FacilityKind,
    main_missing_seats: usize,
    backup_missing_seats: usize,
    main_complete: bool,
    backup_complete: bool,
    main: &'a AutoRoomState,
    backup: &'a AutoRoomState,
}

#[derive(Serialize)]
struct AutoMetadata<'a> {
    mode: &'static str,
    timing: AutoRotationTiming,
    complete: bool,
    rooms: Vec<AutoRoomSummary<'a>>,
    constant_dorm_support: Vec<(&'a RoomId, Vec<&'a str>)>,
    assignment_plans: &'a [AssignmentPlan],
    fiammetta: &'a AutoFiammettaConfig,
    maa_execution_complete: bool,
}

#[derive(Serialize)]
struct AutoRotationSummary<'a> {
    // 仅为网站现有两班展示键，实际求解模式始终由 auto_rotation 标识。
    profile: TimedRotationProfile,
    daily: &'a DailyTotals,
    daily_is_estimate: bool,
    shifts: Vec<AutoShiftSummary<'a>>,
    warnings: &'a [String],
    auto_rotation: AutoMetadata<'a>,
}

pub(super) fn compute_auto_result(
    resources: PlanResources<'_>,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    labels: (&str, &str),
    options: &PlanComputeOptions<PlanRotationRequest>,
    timing: AutoRotationTiming,
    knowledge: &TrainingAdviceKnowledge,
) -> Result<serde_json::Value, Error> {
    let outcome = execute_plan_with_resources(
        PlanAppResources {
            instances: resources.instances,
            table: resources.table,
            mood_model: None,
            training_advice_knowledge: Some(knowledge),
            baseline_snapshot: None,
        },
        PlanAppInput {
            schema_version: 8,
            blueprint,
            operbox,
            layout_label: labels.0,
            operbox_label: labels.1,
            baseline_operbox: None,
            top_k: options.top,
            rotation_request: RotationRequest::Auto(timing),
            system_preferences: &options.system_preferences,
            maa_title: options.maa_title.as_deref(),
            fiammetta_candidates_out: None,
            fiammetta_enable: options.fiammetta_enable,
            support_combinations_enable: options.support_combinations_enable,
            assert_invariants: options.assert_invariants,
            requested_profile: true,
            requested_maa: true,
            requested_training_advice: true,
        },
        &CancelToken::none(),
    )?;

    let AppSolveOutcome::AutoComplete(auto) = outcome else {
        return Err(Error::msg("unexpected outcome for auto rotation"));
    };

    let total_hours: f64 = auto.shift_hours.iter().sum();
    let assignments = [&auto.report.main_assignment, &auto.report.backup_assignment];
    let shifts: Vec<_> = assignments
        .iter()
        .zip(&auto.scores)
        .zip(auto.shift_hours)
        .enumerate()
        .map(
            |(index, ((assignment, efficiencies), hours))| -> Result<AutoShiftSummary<'_>, Error> {
                Ok(AutoShiftSummary {
                    index,
                    duration_hours: hours,
                    assignment,
                    efficiencies,
                    weighted_trade: efficiencies
                        .try_weighted_trade_for_cycle(hours, total_hours)?,
                    weighted_manufacture: efficiencies
                        .try_weighted_manufacture_for_cycle(hours, total_hours)?,
                    weighted_power: efficiencies
                        .try_weighted_power_for_cycle(hours, total_hours)?,
                })
            },
        )
        .collect::<Result<Vec<_>, Error>>()?;

    let metadata = AutoMetadata {
        mode: auto.report.mode,
        timing,
        complete: auto.report.complete,
        rooms: auto
            .report
            .rooms
            .iter()
            .map(|room| AutoRoomSummary {
                room_id: &room.room_id,
                facility: room.facility,
                main_missing_seats: room.main.missing_seats,
                backup_missing_seats: room.backup.missing_seats,
                main_complete: room.main.complete,
                backup_complete: room.backup.complete,
                main: &room.main,
                backup: &room.backup,
            })
            .collect(),
        constant_dorm_support: auto
            .report
            .constant_dorm_support
            .iter()
            .map(|(id, operators)| {
                (
                    id,
                    operators
                        .iter()
                        .map(|operator| operator.name.as_str())
                        .collect(),
                )
            })
            .collect(),
        assignment_plans: &auto.report.assignment_plans,
        fiammetta: &auto.report.fiammetta,
        maa_execution_complete: false,
    };

    serde_json::to_value(PlanComputeResult {
        schema_version: 8,
        profile: Some(auto.profile),
        maa: Some(auto.maa),
        training_advice: Some(auto.training_advice),
        error: None,
        rotation: Some(AutoRotationSummary {
            profile: auto.display_profile,
            daily: &auto.daily,
            daily_is_estimate: true,
            shifts,
            warnings: &auto.report.warnings,
            auto_rotation: metadata,
        }),
    })
    .map_err(Error::from)
}
