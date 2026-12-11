use std::time::Instant;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{AssignBaseOptions, BaseBlueprint};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::rotation_types::{
    TeamAssignment, TeamRotationReport, TeamShiftResult, TimedRotationProfile,
};

mod abc;
mod abc_candidates;
mod abc_shifts;
mod abc_teams;
mod abyssal;
mod abyssal_profile;
mod control_teams;
mod fiammetta_24;
mod fiammetta_core;
mod finalize;
mod halves;
mod invariants;
mod invariants_profile;
mod invariants_rules;
mod invariants_trade_pair;
mod originium_pair;
mod profiles;
mod support_fill;
mod support_mood;

pub use abc_candidates::schedule_abc_rotation_candidates;
pub(crate) use fiammetta_core::fiammetta_assignment_target_room;
pub use fiammetta_core::{fiammetta_return_priority, FIAMMETTA_RETURN_PRIORITY};
pub(crate) use invariants::assert_assignment_identity;
pub(crate) use invariants::assert_final_rotation_invariants_for_request_with_model_and_cancel;
pub use invariants::{
    assert_final_rotation_invariants, assert_final_rotation_invariants_for_request,
    assert_final_rotation_invariants_for_request_with_cancel, collect_final_rotation_issues,
    RotationIssue,
};
pub use profiles::operator_team_map;
#[allow(unused_imports)]
pub(crate) use profiles::solve_policy_disjoint_backup;
pub(crate) use profiles::{solve_owned_peak_seed, solve_policy_backup_with_continuous_targets};
pub use support_fill::drone_action;

#[allow(unused_imports)]
use abc::*;
#[allow(unused_imports)]
use abc_candidates::*;
#[allow(unused_imports)]
use abc_shifts::*;
#[allow(unused_imports)]
use abc_teams::*;
#[allow(unused_imports)]
use abyssal::*;
#[allow(unused_imports)]
use abyssal_profile::*;
#[allow(unused_imports)]
use control_teams::*;
#[allow(unused_imports)]
use fiammetta_24::*;
#[allow(unused_imports)]
use fiammetta_core::*;
#[allow(unused_imports)]
use finalize::*;
#[allow(unused_imports)]
use halves::*;
#[allow(unused_imports)]
use originium_pair::*;
#[allow(unused_imports)]
use profiles::*;
#[allow(unused_imports)]
use support_fill::*;
#[allow(unused_imports)]
use support_mood::*;

pub(super) const FIAMMETTA_NAME: &str = "菲亚梅塔";
pub(super) const SPHINX_NAME: &str = "深巡";
pub(super) const ULPIANUS_NAME: &str = "乌尔比安";
pub(super) const CYCLE_REST_WARNING_PREFIX: &str = "rotation_cycle_rest:";
/// 最终排班校验违规：不拒绝输出，只作为诊断警告，便于人工修正与 Agent 定位。
pub(super) const FINAL_INVARIANT_WARNING_PREFIX: &str = "rotation_final_invariant:";
pub(super) const ORIGINIUM_PAIR_SYSTEM_ID: &str = "rotation_originium_pair";
pub(super) const ORIGINIUM_PAIR_WARNING: &str = "originium pair preclaim failed";
pub(super) const ORIGINIUM_PAIR_OPERATORS: [&str; 2] = ["泡泡", "火神"];

#[allow(clippy::too_many_arguments)]
pub(super) fn shift_allows_perception_consumers(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    plan: &crate::layout::AssignmentPlan,
    teams: &[TeamAssignment],
    shifts: &[TeamShiftResult],
    shift: &TeamShiftResult,
    mood: f64,
) -> bool {
    let shared_across_teams = shifts.iter().any(|other| {
        other.plan_index == shift.plan_index && other.active_teams != shift.active_teams
    });
    if !shared_across_teams {
        return crate::layout::deferred_support::plan_allows_perception_consumers(
            plan, blueprint, operbox, instances, table, mood, None,
        );
    }
    let mut excluded: std::collections::HashSet<String> =
        plan.excluded_operators.iter().cloned().collect();
    for team in teams {
        if !shift.active_teams.contains(&team.label) {
            excluded.extend(team.operators.iter().cloned());
        }
    }
    crate::layout::deferred_support::plan_allows_perception_consumers(
        plan,
        blueprint,
        operbox,
        instances,
        table,
        mood,
        Some(&excluded),
    )
}

/// 全基建 αβγ 三队均衡轮休排班（公孙长乐替补池模型）。
///
/// - **设施每班全部满编，绝不空转**：每班由当班两队合力铺满所有贸易/制造/发电站。
/// - 生产设施切成两半 H1/H2：α 跑 H1、β 跑 H2；γ 作为轮换替补，第 2 班接 H1、第 3 班接 H2。
/// - 班次结构 12h + 6h + 6h；每队休息一个班次（α 休 S2、β 休 S3、γ 休 S1）。
/// - 宿舍共享；普通办公室成员按每班效率独立选择，真实绑定成员随消费方体系同上同下。
/// - 中枢按 αβγ 队伍轮休重分配：每班只用活跃两队候选，体系中枢先 pin，再补满 5 人。
pub fn schedule_team_rotation(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<TeamRotationReport> {
    schedule_timed_rotation_request(
        blueprint,
        operbox,
        instances,
        table,
        options,
        TimedRotationProfile::default().into(),
    )
}

pub fn schedule_timed_rotation_request(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    request: super::rotation_types::TimedRotationRequest,
) -> Result<TeamRotationReport> {
    match super::schedule_rotation(
        blueprint,
        operbox,
        instances,
        table,
        options,
        super::RotationRequest::Timed(request),
    )? {
        super::RotationReport::Timed(report) => Ok(report),
        super::RotationReport::Auto(_) => unreachable!("typed timed request produces timed report"),
    }
}

pub(crate) fn execute_timed_rotation_request(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    request: super::rotation_types::TimedRotationRequest,
) -> Result<TeamRotationReport> {
    let _memo_scope = crate::search::ensure_search_memo_scope();
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    let mood_model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
    let normalized_options = options.with_resolved_mood(mood_model)?;
    let options = &normalized_options;
    request.validate_duration_input()?;
    let request = request.preserve_named_timing();
    let started = Instant::now();
    let before = crate::profile::solver_perf_snapshot();
    let result = match request {
        super::rotation_types::TimedRotationRequest::Named(profile) => {
            schedule_timed_rotation_named(blueprint, operbox, instances, table, options, profile)
        }
        super::rotation_types::TimedRotationRequest::Generic(
            super::rotation_types::GenericRotationTiming::Single { shift_hours },
        ) => schedule_single_shift(
            blueprint,
            operbox,
            instances,
            table,
            options,
            shift_hours[0],
            TimedRotationProfile::GenericSingle,
        ),
        super::rotation_types::TimedRotationRequest::Generic(
            super::rotation_types::GenericRotationTiming::MainBackup { shift_hours },
        ) => {
            schedule_generic_main_backup(blueprint, operbox, instances, table, options, shift_hours)
        }
        super::rotation_types::TimedRotationRequest::Generic(
            super::rotation_types::GenericRotationTiming::Abc { shift_hours },
        ) => schedule_generic_abc(blueprint, operbox, instances, table, options, shift_hours),
    };
    let after = crate::profile::solver_perf_snapshot();
    crate::profile::emit_resolve_stage(
        "rotation_resolve",
        "total",
        if result.is_ok() { "ok" } else { "error" },
        started.elapsed(),
        before,
        after,
    );
    crate::profile::emit_solver_stage(
        "rotation",
        "total",
        if result.is_ok() { "ok" } else { "error" },
        started.elapsed(),
        before,
        after,
    );
    result
}

fn schedule_timed_rotation_named(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    profile: TimedRotationProfile,
) -> Result<TeamRotationReport> {
    if profile == TimedRotationProfile::FiammettaWitch12_12 {
        return Err(Error::msg(
            "unsupported rotation profile fiammetta_witch_12_12: this product mode was removed; no fallback is performed",
        ));
    }
    schedule_timed_rotation_inner(blueprint, operbox, instances, table, options, profile)
}

fn schedule_timed_rotation_inner(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    profile: TimedRotationProfile,
) -> Result<TeamRotationReport> {
    let (report, fiammetta_24_diagnostic) = match profile {
        TimedRotationProfile::Single24 => {
            return schedule_single_shift(
                blueprint,
                operbox,
                instances,
                table,
                options,
                24.0,
                TimedRotationProfile::Single24,
            );
        }
        TimedRotationProfile::Abc12_6_6 | TimedRotationProfile::Abc12_12_12 => {
            return schedule_abc_rotation_candidates(
                blueprint, operbox, instances, table, options, profile,
            );
        }
        TimedRotationProfile::MainBackup12_12 => (
            schedule_main_backup_12_12(blueprint, operbox, instances, table, options)?,
            None,
        ),
        TimedRotationProfile::MainBackup24_24 => {
            schedule_main_backup_24_24(blueprint, operbox, instances, table, options)?
        }
        TimedRotationProfile::GenericSingle
        | TimedRotationProfile::GenericMainBackup
        | TimedRotationProfile::GenericAbc => {
            return Err(Error::msg(
                "generic rotation profiles require an explicit ordered timing request",
            ));
        }
        TimedRotationProfile::FiammettaWitch12_12 => {
            return Err(Error::msg(
                "unsupported rotation profile fiammetta_witch_12_12: this product mode was removed; no fallback is performed",
            ));
        }
        TimedRotationProfile::Fiammetta8_8_4_4 => {
            if !options.fiammetta_enable {
                return Err(Error::msg(
                    "fiammetta-8844 requires fiammetta_enable=true; disable conflicts with the explicit Fiammetta rotation profile",
                ));
            }
            (
                schedule_fiammetta_8_8_4_4(blueprint, operbox, instances, table, options)?,
                None,
            )
        }
        TimedRotationProfile::Abyssal7_5_7_5 => (
            schedule_abyssal_7_5_7_5(blueprint, operbox, instances, table, options)?,
            None,
        ),
    };
    let initial_mood = options.effective_mood()?;
    let mut report = complete_timed_rotation(
        blueprint,
        operbox,
        instances,
        table,
        initial_mood,
        options.fiammetta_enable,
        report,
        &options.cancel,
    )?;
    if let Some(diagnostic) = fiammetta_24_diagnostic {
        append_main_backup_24_fiammetta_warning(&mut report, diagnostic);
    }
    Ok(report)
}

fn first_longest_shift_index(shift_hours: &[f64]) -> usize {
    let mut longest = 0;
    for index in 1..shift_hours.len() {
        if shift_hours[index].total_cmp(&shift_hours[longest]).is_gt() {
            longest = index;
        }
    }
    longest
}

fn rotate_shift_hours_to_alpha<const N: usize>(shift_hours: [f64; N]) -> ([f64; N], usize) {
    let offset = first_longest_shift_index(&shift_hours);
    (
        std::array::from_fn(|index| shift_hours[(offset + index) % N]),
        offset,
    )
}

/// For ABC, alpha works states 0 and 2 and rests state 1.  When two shifts
/// share the maximum duration, put the rest state on the shorter shift so the
/// alpha-owned pair covers both tied maxima.  Equal-all-shift input keeps the
/// original phase for deterministic compatibility.
fn rotate_abc_shift_hours_to_alpha(shift_hours: [f64; 3]) -> ([f64; 3], usize) {
    let maximum = shift_hours
        .iter()
        .copied()
        .max_by(f64::total_cmp)
        .expect("ABC has three shift durations");
    let mut best_offset = 0usize;
    let mut best_score = (0usize, false, 0usize);
    for offset in 0..shift_hours.len() {
        let ordered: [f64; 3] = std::array::from_fn(|index| shift_hours[(offset + index) % 3]);
        let alpha_maxima = [ordered[0], ordered[2]]
            .into_iter()
            .filter(|hours| hours.total_cmp(&maximum).is_eq())
            .count();
        let score = (
            alpha_maxima,
            ordered[0].total_cmp(&maximum).is_eq(),
            usize::MAX - offset,
        );
        if score > best_score {
            best_score = score;
            best_offset = offset;
        }
    }
    (
        std::array::from_fn(|index| shift_hours[(best_offset + index) % 3]),
        best_offset,
    )
}

pub(super) fn restore_input_shift_order(
    report: &mut TeamRotationReport,
    rotation_offset: usize,
) -> Result<()> {
    let count = report.shifts.len();
    if count == 0 || rotation_offset >= count {
        return Err(Error::msg(
            "generic rotation produced an invalid cyclic shift order",
        ));
    }
    let mut ordered: Vec<Option<TeamShiftResult>> = (0..count).map(|_| None).collect();
    for mut shift in report.shifts.drain(..) {
        if shift.index >= count {
            return Err(Error::msg(
                "generic rotation produced an out-of-range shift index",
            ));
        }
        let input_index = (rotation_offset + shift.index) % count;
        shift.index = input_index;
        ordered[input_index] = Some(shift);
    }
    report.shifts = ordered
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| Error::msg("generic rotation omitted an input shift"))?;
    Ok(())
}

fn schedule_single_shift(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: f64,
    profile: TimedRotationProfile,
) -> Result<TeamRotationReport> {
    let started = Instant::now();
    let mut profile_options = options.clone();
    profile_options.control_work_hours = Some(shift_hours);
    let mut main = solve_owned_peak_assignment(
        blueprint,
        operbox,
        instances,
        table,
        &profile_options,
        shift_hours,
    )?;
    fill_owner_office_seats(
        blueprint,
        operbox,
        instances,
        table,
        &profile_options,
        shift_hours,
        &mut main,
        &std::collections::HashSet::new(),
    )?;
    let teams = vec![super::rotation_types::TeamAssignment {
        label: super::rotation_types::TeamLabel::Alpha,
        operators: sorted_assignment_names(&main.assignment),
    }];
    let states = vec![RotationStateSpec::replace_rooms(
        0,
        shift_hours,
        vec![super::rotation_types::TeamLabel::Alpha],
        None,
    )];
    let report = build_rotation_report_shell_with_model(
        profile,
        blueprint,
        instances,
        table,
        vec![main],
        teams,
        states,
        options.mood_model.clone(),
        started,
    )?;
    let initial_mood = options.effective_mood()?;
    complete_timed_rotation(
        blueprint,
        operbox,
        instances,
        table,
        initial_mood,
        options.fiammetta_enable,
        report,
        &options.cancel,
    )
}

fn schedule_generic_main_backup(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    input_hours: [f64; 2],
) -> Result<TeamRotationReport> {
    let (ordered_hours, alpha_offset) = rotate_shift_hours_to_alpha(input_hours);
    let (mut report, _) = schedule_main_backup_profile(
        TimedRotationProfile::GenericMainBackup,
        &ordered_hours,
        blueprint,
        operbox,
        instances,
        table,
        options,
    )?;
    restore_input_shift_order(&mut report, alpha_offset)?;
    let initial_mood = options.effective_mood()?;
    complete_timed_rotation(
        blueprint,
        operbox,
        instances,
        table,
        initial_mood,
        options.fiammetta_enable,
        report,
        &options.cancel,
    )
}

fn schedule_generic_abc(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    input_hours: [f64; 3],
) -> Result<TeamRotationReport> {
    let (ordered_hours, alpha_offset) = rotate_abc_shift_hours_to_alpha(input_hours);
    schedule_abc_rotation_candidates_with_timing(
        blueprint,
        operbox,
        instances,
        table,
        options,
        ordered_hours,
        TimedRotationProfile::GenericAbc,
        Some(alpha_offset),
    )
}
