use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    assign_shift_with_plan_skip, assign_shift_with_preclaimed_plan, AnchorFillPolicy,
    AssignBaseOptions, AssignShiftMode, AssignmentPlan, BaseAssignment, BaseBlueprint,
    FacilityKind, RoomId, RoomProduct, SystemAnchor,
};
use crate::operbox::OperBox;
use crate::pool::build_trade_pool;
use crate::skill_table::SkillTable;

use super::super::rotation_types::{
    DormRestPlan, FiammettaShiftAction, RuntimeShiftBind, ShiftTransition, TeamAssignment,
    TeamLabel, TeamRotationReport, TeamShiftResult, TimedRotationProfile,
};
use super::*;

#[derive(Debug, Clone)]
pub(crate) struct OwnedRotationAssignment {
    pub(crate) assignment: BaseAssignment,
    pub(crate) plan: AssignmentPlan,
}

pub(super) enum ProfileOwnerCandidate {
    Ready(OwnedRotationAssignment),
    Unavailable(&'static str),
}

#[derive(Debug, Clone)]
pub(super) struct RotationStateSpec {
    pub(super) owner_index: usize,
    pub(super) duration_hours: f64,
    pub(super) active_teams: Vec<TeamLabel>,
    pub(super) resting_team: Option<TeamLabel>,
    pub(super) fiammetta: Option<FiammettaShiftAction>,
    pub(super) dorm_rest: Option<DormRestPlan>,
    pub(super) transition: ShiftTransition,
}

impl RotationStateSpec {
    pub(super) fn replace_rooms(
        owner_index: usize,
        duration_hours: f64,
        active_teams: Vec<TeamLabel>,
        resting_team: Option<TeamLabel>,
    ) -> Self {
        Self {
            owner_index,
            duration_hours,
            active_teams,
            resting_team,
            fiammetta: None,
            dorm_rest: None,
            transition: ShiftTransition::ReplaceRooms,
        }
    }

    pub(super) fn fiammetta_only(
        owner_index: usize,
        duration_hours: f64,
        active_teams: Vec<TeamLabel>,
        resting_team: Option<TeamLabel>,
    ) -> Self {
        Self {
            owner_index,
            duration_hours,
            active_teams,
            resting_team,
            fiammetta: None,
            dorm_rest: None,
            transition: ShiftTransition::FiammettaOnly,
        }
    }
}

pub(super) fn sorted_assignment_names(assignment: &BaseAssignment) -> Vec<String> {
    let mut names: Vec<_> = assignment.operator_names().into_iter().collect();
    names.sort();
    names
}

pub(super) fn active_team_names(teams: &[TeamAssignment], active: &[TeamLabel]) -> HashSet<String> {
    teams
        .iter()
        .filter(|team| active.contains(&team.label))
        .flat_map(|team| team.operators.iter().cloned())
        .collect()
}

pub(super) fn build_two_team_roster(
    main: &OwnedRotationAssignment,
    backup: &OwnedRotationAssignment,
) -> Vec<TeamAssignment> {
    vec![
        TeamAssignment {
            label: TeamLabel::Alpha,
            operators: sorted_assignment_names(&main.assignment),
        },
        TeamAssignment {
            label: TeamLabel::Beta,
            operators: sorted_assignment_names(&backup.assignment),
        },
    ]
}

pub(super) fn build_alternating_states(
    state_hours: &[f64],
    first_fiammetta: &Option<FiammettaShiftAction>,
    second_fiammetta: &Option<FiammettaShiftAction>,
    backup_dorm_rest: &Option<DormRestPlan>,
) -> Vec<RotationStateSpec> {
    state_hours
        .iter()
        .enumerate()
        .map(|(index, duration_hours)| {
            let main_active = index % 2 == 0;
            RotationStateSpec {
                owner_index: index % 2,
                duration_hours: *duration_hours,
                active_teams: vec![if main_active {
                    TeamLabel::Alpha
                } else {
                    TeamLabel::Beta
                }],
                resting_team: Some(if main_active {
                    TeamLabel::Beta
                } else {
                    TeamLabel::Alpha
                }),
                fiammetta: if main_active {
                    first_fiammetta.clone()
                } else {
                    second_fiammetta.clone()
                },
                dorm_rest: if main_active {
                    None
                } else {
                    backup_dorm_rest.clone()
                },
                transition: ShiftTransition::ReplaceRooms,
            }
        })
        .collect()
}

pub(super) fn solve_owned_peak_assignment(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: f64,
) -> Result<OwnedRotationAssignment> {
    solve_owned_peak_seed(
        blueprint,
        operbox,
        instances,
        table,
        options,
        shift_hours,
        &BaseAssignment::default(),
    )
}

pub(crate) fn solve_owned_peak_seed(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: f64,
    seed: &BaseAssignment,
) -> Result<OwnedRotationAssignment> {
    let mut shift_options = options.clone();
    shift_options.shift_hours = shift_hours;
    let mut result = assign_shift_with_plan_skip(
        blueprint,
        operbox,
        instances,
        table,
        &shift_options,
        AssignShiftMode::Peak,
        seed,
        &HashSet::new(),
    )?;
    result.plan.resolve_actual_producer_dependencies(
        blueprint,
        &result.assignment,
        instances,
        table,
    )?;
    Ok(OwnedRotationAssignment {
        assignment: result.assignment,
        plan: result.plan,
    })
}

pub(super) fn solve_owned_peak_with_originium_pair(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: f64,
    pair: &OriginiumPairContext,
) -> Result<OwnedRotationAssignment> {
    let Some(room_id) = pair.room_id() else {
        let mut ordinary_options = options.clone();
        ordinary_options.shift_hours = shift_hours;
        ordinary_options.preclaimed_factory_room = None;
        return solve_owned_peak_assignment(
            blueprint,
            operbox,
            instances,
            table,
            &ordinary_options,
            shift_hours,
        );
    };
    let mut peak_options = options.clone();
    peak_options.shift_hours = shift_hours;
    peak_options.preclaimed_factory_room = Some(room_id.clone());
    let result = assign_originium_pair_peak(
        blueprint,
        operbox,
        instances,
        table,
        &peak_options,
        &HashSet::new(),
        room_id,
        1,
        1,
    )?;
    let mut plan = result.plan;
    plan.resolve_actual_producer_dependencies(blueprint, &result.assignment, instances, table)?;
    if OriginiumPairContext::from_peak_plan(&plan)?.room_id() != Some(room_id) {
        return Err(Error::msg(format!(
            "{ORIGINIUM_PAIR_SYSTEM_ID}: main/backup peak Plan lost its frozen preclaim room"
        )));
    }
    Ok(OwnedRotationAssignment {
        assignment: result.assignment,
        plan,
    })
}

pub(crate) fn solve_policy_disjoint_backup(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    main: &BaseAssignment,
    shift_hours: f64,
) -> Result<OwnedRotationAssignment> {
    solve_policy_backup_with_continuous_targets(
        blueprint,
        operbox,
        instances,
        table,
        options,
        main,
        shift_hours,
        &[],
    )
}

/// Only the explicitly supported targets can cross the main/backup exclusion.
/// Their room claims enter Plan before execution and ordinary teammate search.
#[allow(clippy::too_many_arguments)]
pub(crate) fn solve_policy_backup_with_continuous_targets(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    main: &BaseAssignment,
    shift_hours: f64,
    targets: &[(String, RoomId)],
) -> Result<OwnedRotationAssignment> {
    // Two-team policy: the backup state is generated from the operators not
    // present anywhere in the complete main assignment.
    let mut unavailable = if options.auto_rotation {
        main.work_position_operator_names(blueprint)
    } else {
        main.operator_names()
    };
    for (target, _) in targets {
        unavailable.remove(target);
    }
    let available = operbox.excluding(&unavailable);
    if options.auto_rotation {
        let mut seed = BaseAssignment::default();
        seed.auto_rotation = true;
        seed.work_hours = Some(shift_hours);
        for room in blueprint
            .rooms
            .iter()
            .filter(|room| room.kind == FacilityKind::Dormitory)
        {
            seed.set_room(room.id.clone(), main.operators_in(&room.id).to_vec());
        }
        if targets.is_empty() {
            return solve_owned_peak_seed(
                blueprint,
                &available,
                instances,
                table,
                options,
                shift_hours,
                &seed,
            );
        }
        let mut planning_seed = seed.clone();
        for (target, room) in targets {
            let operator = main
                .operators_in(room)
                .iter()
                .find(|op| op.name == *target)
                .ok_or_else(|| Error::msg("continuous target absent from main room"))?;
            let mut members = planning_seed.operators_in(room).to_vec();
            members.push(operator.clone());
            planning_seed.set_room(room.clone(), members);
        }
        let mut result = assign_shift_with_preclaimed_plan(
            blueprint,
            &available,
            instances,
            table,
            options,
            AssignShiftMode::Peak,
            &planning_seed,
            &seed,
            &HashSet::new(),
            |plan| {
                for (target, room_id) in targets {
                    let room = blueprint
                        .room(room_id)
                        .ok_or_else(|| Error::msg("continuous target room absent"))?;
                    let progress = available
                        .progress_of(target)
                        .ok_or_else(|| Error::msg("continuous target unavailable"))?;
                    plan.anchors.push(SystemAnchor {
                        system_id: "fiammetta_continuous".to_string(),
                        operator: target.clone(),
                        proactive_support: false,
                        optional_trade_role: None,
                        elite: progress.elite,
                        facility: room.kind,
                        room_id: Some(room_id.clone()),
                        recipe: match &room.product {
                            Some(RoomProduct::Factory { recipe }) => Some(*recipe),
                            _ => None,
                        },
                        trade_order: match &room.product {
                            Some(RoomProduct::Trade { order }) => Some(*order),
                            _ => None,
                        },
                        work_mood: None,
                        rest_facility: None,
                        fill_policy: AnchorFillPolicy::Plain,
                    });
                }
                Ok(())
            },
        )?;
        result.plan.resolve_actual_producer_dependencies(
            blueprint,
            &result.assignment,
            instances,
            table,
        )?;
        return Ok(OwnedRotationAssignment {
            assignment: result.assignment,
            plan: result.plan,
        });
    }
    solve_owned_peak_assignment(
        blueprint,
        &available,
        instances,
        table,
        options,
        shift_hours,
    )
    .map_err(|error| match error {
        Error::Cancelled => Error::Cancelled,
        other => Error::msg(format!(
            "no solution under current-main complete-state-disjoint backup policy: {other}"
        )),
    })
}

/// 为单个 owner assignment 保留式补齐办公室空位。
///
/// - 不清除已有办公室成员（execute_plan / 体系可能已预占，如人间烟火桑葚）。
/// - 空槽位候选 = `office_candidates` 静态评分降序，排除 owner 已用、其他 owner
///   全 assignment、`plan.excluded_operators` 与 `plan.rotation_reserves`。
/// - 按当前 owner 的班次时长检查候选 ETA；不读取其他班次的办公室状态。
/// - 候选不足或全部不可持续时留空，缺额由 `rotation_shortfall_warnings` 报告。
#[allow(clippy::too_many_arguments)]
pub(super) fn fill_owner_office_seats(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: f64,
    owner: &mut OwnedRotationAssignment,
    other_forbidden: &HashSet<String>,
) -> Result<()> {
    let has_office = blueprint
        .rooms
        .iter()
        .any(|room| room.kind == FacilityKind::Office);
    if !has_office {
        return Ok(());
    }
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        shift_hours,
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;
    let effective_mood = options.effective_mood()?;
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        &owner.assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    let owner_used: HashSet<String> = owner.assignment.operator_names();
    let plan = &owner.plan;
    let mut excluded: HashSet<String> = owner_used
        .iter()
        .cloned()
        .chain(other_forbidden.iter().cloned())
        .chain(plan.excluded_operators.iter().cloned())
        .collect();
    for reserve in &plan.rotation_reserves {
        for operator in &reserve.operators {
            excluded.insert(operator.clone());
        }
    }
    if !plan.perception_deferred_eligible {
        for name in crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS {
            if !plan.has_anchor(name) {
                excluded.insert((*name).to_string());
            }
        }
    }
    let candidates = office_candidates(
        blueprint,
        operbox,
        instances,
        table,
        &layout,
        effective_mood,
        shift_hours,
        &excluded,
    );
    assign_office_for_shift(
        &mut owner.assignment,
        blueprint,
        &HashSet::new(),
        &HashSet::new(),
        &candidates,
        None,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn solve_main_and_fill_office(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    main_options: &AssignBaseOptions,
    main_hours: f64,
    originium_pair: &mut OriginiumPairContext,
) -> Result<OwnedRotationAssignment> {
    let mut main = match solve_owned_peak_with_originium_pair(
        blueprint,
        operbox,
        instances,
        table,
        main_options,
        main_hours,
        originium_pair,
    ) {
        Ok(main) => main,
        Err(error)
            if originium_pair.room_id().is_some()
                && originium_pair_preclaim_failure_allows_fallback(&error) =>
        {
            let room_id = originium_pair
                .room_id()
                .cloned()
                .expect("preclaim failure has a target room");
            originium_pair.preclaim = OriginiumPairPreclaim::Inactive;
            originium_pair.warning = Some(format!(
                "{FINAL_INVARIANT_WARNING_PREFIX} {ORIGINIUM_PAIR_WARNING}: {} could not complete room {}; ordinary main retained",
                error, room_id.0
            ));
            let mut ordinary_options = main_options.clone();
            ordinary_options.preclaimed_factory_room = None;
            solve_owned_peak_assignment(
                blueprint,
                operbox,
                instances,
                table,
                &ordinary_options,
                main_hours,
            )?
        }
        Err(error) => return Err(error),
    };
    fill_owner_office_seats(
        blueprint,
        operbox,
        instances,
        table,
        options,
        main_hours,
        &mut main,
        &HashSet::new(),
    )?;
    Ok(main)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn solve_disjoint_backup_and_fill_office(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    backup_options: &AssignBaseOptions,
    main: &BaseAssignment,
    backup_hours: f64,
    main_forbidden: &HashSet<String>,
) -> Result<OwnedRotationAssignment> {
    let mut backup = solve_policy_disjoint_backup(
        blueprint,
        operbox,
        instances,
        table,
        backup_options,
        main,
        backup_hours,
    )?;
    fill_owner_office_seats(
        blueprint,
        operbox,
        instances,
        table,
        options,
        backup_hours,
        &mut backup,
        main_forbidden,
    )?;
    Ok(backup)
}

pub(super) fn schedule_main_backup_12_12(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<RotationDraft> {
    let mut profile_options = options.clone();
    profile_options.control_work_hours = Some(12.0);
    schedule_main_backup_profile(
        TimedRotationProfile::MainBackup12_12,
        &[12.0, 12.0],
        blueprint,
        operbox,
        instances,
        table,
        &profile_options,
    )
    .map(|(report, _)| report)
}

pub(super) fn schedule_main_backup_24_24(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<(RotationDraft, Option<MainBackup24FiammettaDiagnostic>)> {
    let mut profile_options = options.clone();
    profile_options.control_work_hours = Some(24.0);
    schedule_main_backup_profile(
        TimedRotationProfile::MainBackup24_24,
        &[24.0, 24.0],
        blueprint,
        operbox,
        instances,
        table,
        &profile_options,
    )
}

pub(super) fn schedule_main_backup_profile(
    profile: TimedRotationProfile,
    state_hours: &[f64],
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<(RotationDraft, Option<MainBackup24FiammettaDiagnostic>)> {
    let started = Instant::now();
    let main_hours = state_hours[0];
    let backup_hours = state_hours[1];
    let owner_options = |hours: f64| {
        let mut owner_options = options.clone();
        if profile == TimedRotationProfile::GenericMainBackup {
            owner_options.control_work_hours = Some(hours);
        }
        owner_options
    };
    let main_options = owner_options(main_hours);
    let backup_options = owner_options(backup_hours);
    let mut originium_pair = if profile.is_ordinary_main_backup() {
        OriginiumPairContext::for_ordinary_rotation(blueprint, operbox)?
    } else {
        OriginiumPairContext {
            preclaim: OriginiumPairPreclaim::Inactive,
            warning: None,
        }
    };
    let fiammetta_slots: Vec<usize> = if matches!(
        profile,
        TimedRotationProfile::GenericMainBackup | TimedRotationProfile::GenericAbc
    ) {
        state_hours
            .iter()
            .enumerate()
            .filter_map(|(index, hours)| (*hours > 12.0).then_some(index))
            .collect()
    } else {
        fiammetta_action_slots(profile, state_hours.len())
    };
    let fiammetta_enabled =
        options.fiammetta_enable && operbox.owns("菲亚梅塔") && !fiammetta_slots.is_empty();
    let fiammetta_target_candidates =
        if profile == TimedRotationProfile::MainBackup24_24 && fiammetta_enabled {
            let normal_trade_pool =
                build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
            fiammetta_return_priority(blueprint)
                .into_iter()
                .filter(|target| {
                    fiammetta_target_is_legal(TimedRotationProfile::MainBackup24_24, target)
                })
                .filter(|target| {
                    normal_trade_pool
                        .entries
                        .iter()
                        .any(|entry| entry.name == *target)
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
    let mut main = solve_main_and_fill_office(
        blueprint,
        operbox,
        instances,
        table,
        options,
        &main_options,
        main_hours,
        &mut originium_pair,
    )?;
    let main_forbidden = main.assignment.operator_names();
    let (
        backup,
        prepared_teams,
        selected_fiammetta_actions,
        fiammetta_rejection_counts,
        fiammetta_reentered_searches,
        fiammetta_action_search_path,
    ) = if profile == TimedRotationProfile::MainBackup24_24 && fiammetta_enabled {
        let outcome = resolve_24_24_fiammetta_backup(
            blueprint,
            operbox,
            instances,
            table,
            options,
            &backup_options,
            backup_hours,
            main,
            &main_forbidden,
        )?;
        main = outcome.main;
        (
            outcome.backup,
            outcome.prepared_teams,
            outcome.selected_fiammetta_actions,
            outcome.rejection_counts,
            outcome.reentered_searches,
            outcome.action_search_path,
        )
    } else {
        let backup = solve_disjoint_backup_and_fill_office(
            blueprint,
            operbox,
            instances,
            table,
            options,
            &backup_options,
            &main.assignment,
            backup_hours,
            &main_forbidden,
        )?;
        (
            backup,
            None,
            None,
            std::collections::BTreeMap::new(),
            0,
            None,
        )
    };
    let teams = prepared_teams.unwrap_or_else(|| build_two_team_roster(&main, &backup));
    let (first_fiammetta, second_fiammetta) = if profile == TimedRotationProfile::MainBackup24_24 {
        selected_fiammetta_actions
            .as_ref()
            .map(|actions| (actions[0].clone(), actions[1].clone()))
            .unwrap_or((None, None))
    } else {
        let first = if fiammetta_enabled && fiammetta_slots.contains(&0) {
            first_fiammetta_assignment_target(profile, blueprint, &main.assignment, &HashSet::new())
                .map(|(target, room_id)| FiammettaShiftAction {
                    target,
                    displaced: String::new(),
                    room_id,
                })
        } else {
            None
        };
        let second = if fiammetta_enabled && fiammetta_slots.contains(&1) {
            let used = first
                .as_ref()
                .map(|action| std::iter::once(action.target.clone()).collect())
                .unwrap_or_default();
            first_fiammetta_assignment_target(profile, blueprint, &backup.assignment, &used).map(
                |(target, room_id)| FiammettaShiftAction {
                    target,
                    displaced: String::new(),
                    room_id,
                },
            )
        } else {
            None
        };
        (first, second)
    };
    let states = build_alternating_states(state_hours, &first_fiammetta, &second_fiammetta, &None);
    let owners = vec![main, backup];
    let mut report = build_rotation_report_shell_with_model(
        profile,
        blueprint,
        instances,
        table,
        owners,
        teams,
        states,
        options.mood_model.clone(),
        started,
    )?;
    report.report.auxiliary_initial_mood = options.effective_mood()?;
    report.prepared = selected_fiammetta_actions.is_some();
    if let Some(warning) = originium_pair.warning() {
        report.warnings.push(warning);
    }
    let fiammetta_24_diagnostic = (profile == TimedRotationProfile::MainBackup24_24
        && fiammetta_enabled)
        .then(|| MainBackup24FiammettaDiagnostic {
            selected_targets: selected_fiammetta_actions
                .as_ref()
                .into_iter()
                .flatten()
                .flatten()
                .map(|action| action.target.clone())
                .collect(),
            search_path: fiammetta_action_search_path,
            candidate_names: fiammetta_target_candidates,
            rejection_counts: fiammetta_rejection_counts,
            reentered_searches: fiammetta_reentered_searches,
        });
    Ok((report, fiammetta_24_diagnostic))
}

pub(super) fn schedule_ordinary_profile_fallback(
    profile: TimedRotationProfile,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    reason: &str,
) -> Result<RotationDraft> {
    let state_hours: &[f64] = match profile {
        TimedRotationProfile::Abyssal7_5_7_5 => &[7.0, 5.0, 7.0, 5.0],
        _ => {
            return Err(Error::msg(
                "ordinary profile fallback requires a named special profile",
            ))
        }
    };
    let (mut report, _) = schedule_main_backup_profile(
        profile,
        state_hours,
        blueprint,
        operbox,
        instances,
        table,
        options,
    )?;
    report.warnings.push(format!(
        "{FINAL_INVARIANT_WARNING_PREFIX} {reason}; special claims unavailable, ordinary assignments retain requested {} timing",
        profile.display_name(),
    ));
    Ok(report)
}

pub(super) fn schedule_fiammetta_8_8_4_4(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<RotationDraft> {
    let started = Instant::now();
    let mut long_options = options.clone();
    long_options.shift_hours = 16.0;
    let raw = schedule_abc_rotation(
        blueprint,
        operbox,
        instances,
        table,
        &long_options,
        [16.0, 4.0, 4.0],
        false,
        AbyssalShortShiftPolicy::Disabled,
        TimedRotationProfile::Abc12_6_6,
        &[],
        &[],
        false,
        None,
    )?;
    let binds = raw.runtime_shift_binds.clone();
    let fiammetta_owner = raw.shifts[0].assignment.clone();
    let owner_assignments = vec![
        fiammetta_owner,
        raw.shifts[1].assignment.clone(),
        raw.shifts[2].assignment.clone(),
    ];
    let owners: Vec<_> = owner_assignments
        .into_iter()
        .map(|assignment| OwnedRotationAssignment {
            assignment,
            plan: raw.peak_plan.clone(),
        })
        .collect();
    let states = vec![
        RotationStateSpec::replace_rooms(
            0,
            8.0,
            raw.shifts[0].active_teams.clone(),
            raw.shifts[0].resting_team,
        ),
        RotationStateSpec::fiammetta_only(
            0,
            8.0,
            raw.shifts[0].active_teams.clone(),
            raw.shifts[0].resting_team,
        ),
        RotationStateSpec::replace_rooms(
            1,
            4.0,
            raw.shifts[1].active_teams.clone(),
            raw.shifts[1].resting_team,
        ),
        RotationStateSpec::replace_rooms(
            2,
            4.0,
            raw.shifts[2].active_teams.clone(),
            raw.shifts[2].resting_team,
        ),
    ];
    let mut report = build_rotation_report_shell_with_model(
        TimedRotationProfile::Fiammetta8_8_4_4,
        blueprint,
        instances,
        table,
        owners,
        raw.teams.clone(),
        states,
        options.mood_model.clone(),
        started,
    )?;
    report.report.auxiliary_initial_mood = options.effective_mood()?;
    report.runtime_shift_binds = binds;
    let mut fiammetta_candidate = report.clone();
    prepare_rotation_state(
        blueprint,
        operbox,
        instances,
        table,
        &mut report,
        false,
        &options.cancel,
    )?;
    if !options.fiammetta_enable {
        return Ok(report);
    }

    let inactive_originium_pair = OriginiumPairContext {
        preclaim: OriginiumPairPreclaim::Inactive,
        warning: None,
    };
    let applied = apply_profile_fiammetta_rotation(
        blueprint,
        operbox,
        instances,
        table,
        options,
        TimedRotationProfile::Fiammetta8_8_4_4,
        &fiammetta_candidate.report.teams,
        &raw.peak_plan.continuous_roles,
        &fiammetta_candidate.report.runtime_shift_binds,
        &inactive_originium_pair,
        &fiammetta_candidate.report.assignment_plans,
        &mut fiammetta_candidate.report.shifts,
    )?;
    if !applied {
        report.warnings.push(format!(
            "{FINAL_INVARIANT_WARNING_PREFIX} fiammetta-8844 has no accepted Fiammetta action; ordinary 8/8/4/4 assignments retained"
        ));
        return Ok(report);
    }

    match prepare_rotation_state(
        blueprint,
        operbox,
        instances,
        table,
        &mut fiammetta_candidate,
        true,
        &options.cancel,
    ) {
        Ok(()) => Ok(fiammetta_candidate),
        Err(Error::FiammettaCandidateUnavailable(message)) => {
            report.warnings.push(format!(
                "{FINAL_INVARIANT_WARNING_PREFIX} fiammetta-8844 candidate unavailable: {message}; ordinary state retained"
            ));
            Ok(report)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn office_assignment_conflicts(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> Vec<String> {
    let mut production_names = HashSet::new();
    let mut office_names = HashSet::new();
    for room in assignment.iter_rooms() {
        let Some(spec) = blueprint.room(&room.room_id) else {
            continue;
        };
        for operator in &room.operators {
            match spec.kind {
                FacilityKind::TradePost | FacilityKind::Factory | FacilityKind::PowerPlant => {
                    production_names.insert(operator.name.as_str());
                }
                FacilityKind::Office => {
                    office_names.insert(operator.name.as_str());
                }
                _ => {}
            }
        }
    }
    let mut conflicts: Vec<String> = office_names
        .intersection(&production_names)
        .map(|name| (*name).to_string())
        .collect();
    if let Some(assistant) = &assignment.training_assist {
        if office_names.contains(assistant.name.as_str()) {
            conflicts.push(assistant.name.clone());
        }
    }
    conflicts.sort();
    conflicts.dedup();
    conflicts
}

pub(super) fn validate_office_assignment_disjoint(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
) -> Result<()> {
    let conflicts = office_assignment_conflicts(blueprint, &shift.assignment);
    if !conflicts.is_empty() {
        return Err(Error::msg(format!(
            "office_current_assignment_disjoint failed in shift {}: {:?}",
            shift.index + 1,
            conflicts
        )));
    }
    Ok(())
}

pub(super) fn validate_rotation_shift_structure(
    blueprint: &BaseBlueprint,
    shifts: &[TeamShiftResult],
    binds: &[RuntimeShiftBind],
    active_dependencies: &[crate::layout::ActiveDependency],
) -> Result<()> {
    for shift in shifts {
        validate_office_assignment_disjoint(blueprint, shift)?;
        let mut seen = HashSet::new();
        for room in shift.assignment.iter_rooms() {
            for operator in &room.operators {
                if !seen.insert(operator.name.as_str()) {
                    return Err(Error::msg(format!(
                        "shift {} operator {} appears in multiple room slots",
                        shift.index + 1,
                        operator.name
                    )));
                }
            }
        }
        let control = shift.assignment.control_operators();
        let control_capacity = blueprint
            .rooms_of(FacilityKind::ControlCenter)
            .first()
            .map(|room| room.operator_capacity())
            .unwrap_or(0);
        if control.len() > control_capacity {
            return Err(Error::msg(format!(
                "shift {} control center has {} operators, exceeds capacity {}",
                shift.index + 1,
                control.len(),
                control_capacity
            )));
        }

        let present = shift.assignment.operator_names();
        for bind in binds {
            let flags: Vec<_> = bind
                .operators
                .iter()
                .map(|name| present.contains(name))
                .collect();
            if flags
                .first()
                .is_some_and(|first| flags.iter().any(|flag| flag != first))
            {
                let active: Vec<_> = bind
                    .operators
                    .iter()
                    .zip(&flags)
                    .filter(|(_, present)| **present)
                    .map(|(name, _)| name)
                    .collect();
                return Err(Error::msg(format!(
                    "shift {} bind {:?} does not move together; active={active:?}",
                    shift.index + 1,
                    bind.operators
                )));
            }
        }
        for dependency in active_dependencies {
            let consumer_active = dependency
                .consumers
                .iter()
                .any(|name| present.contains(name));
            if consumer_active {
                let missing: Vec<_> = dependency
                    .required
                    .iter()
                    .filter(|name| !present.contains(*name))
                    .collect();
                if !missing.is_empty() {
                    return Err(Error::msg(format!(
                        "shift {} active dependency {:?} missing required {:?}",
                        shift.index + 1,
                        dependency.consumers,
                        missing
                    )));
                }
            }
        }
    }

    for bind in binds {
        if shifts.len() != 3 {
            continue;
        }
        let active = shifts
            .iter()
            .filter(|shift| {
                let present = shift.assignment.operator_names();
                bind.operators.iter().all(|name| present.contains(name))
            })
            .count();
        let inactive = shifts.len().saturating_sub(active);
        if (bind.on_shifts > 0 && active != usize::from(bind.on_shifts))
            || (bind.off_shifts > 0 && inactive != usize::from(bind.off_shifts))
        {
            return Err(Error::msg(format!(
                "bind {:?} expected {} active/{} resting shifts, got {active}/{inactive}",
                bind.operators, bind.on_shifts, bind.off_shifts
            )));
        }
    }

    Ok(())
}

pub(super) fn profile_anchors_present(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
) -> bool {
    plan.anchors
        .iter()
        .filter(|anchor| anchor.system_id.starts_with("timed_rotation_"))
        .all(|anchor| {
            let Some(room_id) = &anchor.room_id else {
                return false;
            };
            blueprint
                .room(room_id)
                .is_some_and(|room| room.kind == anchor.facility)
                && assignment
                    .operators_in(room_id)
                    .iter()
                    .any(|operator| operator.name == anchor.operator)
        })
}

/// 干员 → 所属队伍 的查表（输出层给每个设施打队伍标签用）。
pub fn operator_team_map(report: &TeamRotationReport) -> HashMap<String, TeamLabel> {
    let mut map = HashMap::new();
    for team in &report.teams {
        for op in &team.operators {
            map.entry(op.clone()).or_insert(team.label);
        }
    }
    map
}
