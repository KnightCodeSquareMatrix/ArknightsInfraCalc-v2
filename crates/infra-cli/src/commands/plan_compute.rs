use std::collections::HashMap;
use std::path::{Path, PathBuf};

use infra_core::box_profile::{BoxProfile, LayoutProbe};
use infra_core::cancel::CancelToken;
use infra_core::export::MaaSchedule;
use infra_core::instances::OperatorInstances;
use infra_core::layout::BaseBlueprint;
use infra_core::operbox::{OperBox, OperBoxEntry};
use infra_core::plan_app::{
    execute_plan_with_resources, normalize_inline_operbox, AppSolveOutcome, PlanAppInput,
    PlanAppResources,
};
use infra_core::schedule::{RotationRequest, TimedRotationRequest};
use infra_core::skill_table::SkillTable;
use infra_core::Error;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanComputeParams<R: Default = TimedRotationRequest> {
    pub schema_version: u32,
    pub layout: BaseBlueprint,
    pub operbox: Vec<OperBoxEntry>,
    #[serde(default)]
    pub labels: PlanComputeLabels,
    #[serde(default)]
    pub options: PlanComputeOptions<R>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanComputeLabels {
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub operbox: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanComputeOptions<R: Default = TimedRotationRequest> {
    #[serde(default)]
    pub rotation: R,
    #[serde(default = "default_top_k")]
    pub top: usize,
    #[serde(default)]
    pub system_preferences: HashMap<String, String>,
    #[serde(default)]
    pub maa_title: Option<String>,
    #[serde(default = "default_fiammetta_enable")]
    pub fiammetta_enable: bool,
    #[serde(default)]
    pub support_combinations_enable: bool,
    #[serde(default)]
    pub assert_invariants: bool,
}

impl<R: Default> Default for PlanComputeOptions<R> {
    fn default() -> Self {
        Self {
            rotation: R::default(),
            top: default_top_k(),
            system_preferences: HashMap::new(),
            maa_title: None,
            fiammetta_enable: default_fiammetta_enable(),
            support_combinations_enable: false,
            assert_invariants: false,
        }
    }
}

fn default_top_k() -> usize {
    20
}

fn default_fiammetta_enable() -> bool {
    true
}

pub(super) fn inline_operbox(entries: Vec<OperBoxEntry>) -> Result<OperBox, Error> {
    normalize_inline_operbox(entries, false)
}

pub(super) fn inline_operbox_for_debug_rerun(entries: Vec<OperBoxEntry>) -> Result<OperBox, Error> {
    normalize_inline_operbox(entries, true)
}

pub(super) struct PlanResources<'a> {
    pub instances: &'a OperatorInstances,
    pub table: &'a SkillTable,
}

pub(super) struct PlanComputeInput<'a> {
    pub blueprint: &'a BaseBlueprint,
    pub operbox: &'a OperBox,
    pub layout_label: &'a str,
    pub operbox_label: &'a str,
    pub baseline_operbox: Option<&'a Path>,
    pub top_k: usize,
    pub rotation_request: TimedRotationRequest,
    pub system_preferences: &'a HashMap<String, String>,
    pub maa_title: Option<&'a str>,
    pub fiammetta_candidates_out: Option<PathBuf>,
    pub fiammetta_enable: bool,
    pub support_combinations_enable: bool,
    pub assert_invariants: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RequestedOutputs {
    pub profile: bool,
    pub maa: bool,
}

pub(super) struct ComputedPlan {
    pub current: LayoutProbe,
    pub profile: Option<BoxProfile>,
    pub maa: Option<MaaSchedule>,
}

pub(super) struct PlanComputeFailure {
    pub current: Option<LayoutProbe>,
    pub rotation: Option<infra_core::schedule::TeamRotationReport>,
    pub profile: Option<BoxProfile>,
    pub maa: Option<MaaSchedule>,
    pub error: Error,
}

pub(super) enum PlanComputeAttempt {
    Complete(ComputedPlan),
    Failed(PlanComputeFailure),
}

pub(super) fn compute_plan(
    resources: PlanResources<'_>,
    input: PlanComputeInput<'_>,
    requested: RequestedOutputs,
) -> Result<ComputedPlan, Error> {
    match compute_plan_attempt(resources, input, requested) {
        PlanComputeAttempt::Complete(computed) => Ok(computed),
        PlanComputeAttempt::Failed(failure) => Err(failure.error),
    }
}

pub(super) fn compute_plan_for_plan_compute(
    resources: PlanResources<'_>,
    input: PlanComputeInput<'_>,
    requested: RequestedOutputs,
) -> PlanComputeAttempt {
    compute_plan_attempt(resources, input, requested)
}

fn compute_plan_attempt(
    resources: PlanResources<'_>,
    input: PlanComputeInput<'_>,
    requested: RequestedOutputs,
) -> PlanComputeAttempt {
    let outcome = execute_plan_with_resources(
        PlanAppResources {
            instances: resources.instances,
            table: resources.table,
            mood_model: None,
            training_advice_knowledge: None,
            baseline_snapshot: None,
        },
        PlanAppInput {
            schema_version: 8,
            blueprint: input.blueprint,
            operbox: input.operbox,
            layout_label: input.layout_label,
            operbox_label: input.operbox_label,
            baseline_operbox: input.baseline_operbox,
            top_k: input.top_k,
            rotation_request: RotationRequest::Timed(input.rotation_request),
            system_preferences: input.system_preferences,
            maa_title: input.maa_title,
            fiammetta_candidates_out: input.fiammetta_candidates_out,
            fiammetta_enable: input.fiammetta_enable,
            support_combinations_enable: input.support_combinations_enable,
            assert_invariants: input.assert_invariants,
            requested_profile: requested.profile,
            requested_maa: requested.maa,
            requested_training_advice: false,
        },
        &CancelToken::none(),
    );

    match outcome {
        Ok(AppSolveOutcome::TimedComplete(timed)) => PlanComputeAttempt::Complete(ComputedPlan {
            current: timed.current,
            profile: timed.profile,
            maa: timed.maa,
        }),
        Ok(AppSolveOutcome::TimedPartialFailure(failure)) => {
            PlanComputeAttempt::Failed(PlanComputeFailure {
                current: failure.current,
                rotation: failure.rotation,
                profile: failure.profile,
                maa: failure.maa,
                error: failure.error,
            })
        }
        Ok(AppSolveOutcome::AutoComplete(_)) => PlanComputeAttempt::Failed(PlanComputeFailure {
            current: None,
            rotation: None,
            profile: None,
            maa: None,
            error: Error::msg("unexpected auto rotation outcome in timed plan compute"),
        }),
        Err(error) => PlanComputeAttempt::Failed(PlanComputeFailure {
            current: None,
            rotation: error.partial_rotation_report(),
            profile: None,
            maa: None,
            error,
        }),
    }
}
