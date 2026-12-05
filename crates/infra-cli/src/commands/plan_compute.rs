use std::collections::HashMap;
use std::path::{Path, PathBuf};

use infra_core::box_profile::{BoxProfile, LayoutProbe};
use infra_core::cancel::CancelToken;
use infra_core::export::MaaSchedule;
use infra_core::instances::OperatorInstances;
use infra_core::layout::BaseBlueprint;
use infra_core::operbox::OperBox;
use infra_core::plan_app::{
    execute_plan_with_resources, AppSolveOutcome, PlanAppInput, PlanAppResources,
};
use infra_core::schedule::{RotationRequest, TimedRotationRequest};
use infra_core::skill_table::SkillTable;
use infra_core::Error;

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

pub(super) fn compute_plan(
    resources: PlanResources<'_>,
    input: PlanComputeInput<'_>,
    requested: RequestedOutputs,
) -> Result<ComputedPlan, Error> {
    let outcome = execute_plan_with_resources(
        PlanAppResources::manual(resources.instances, resources.table),
        PlanAppInput {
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

    match outcome? {
        AppSolveOutcome::TimedComplete(timed) => Ok(ComputedPlan {
            current: timed.current,
            profile: timed.profile,
            maa: timed.maa,
        }),
        AppSolveOutcome::TimedPartialFailure(failure) => Err(failure.error),
        AppSolveOutcome::AutoComplete(_) => Err(Error::msg(
            "unexpected auto rotation outcome in timed plan compute",
        )),
    }
}
