use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{AssignBaseOptions, BaseAssignment, BaseBlueprint, FacilityKind, RoomId};
use crate::mood::{resolve_mood_model, MoodModel};
use crate::operbox::OperBox;
use crate::pool::build_trade_pool;
use crate::skill_table::SkillTable;

use super::super::fiammetta_events;
use super::super::rotation_types::{
    DailyTotals, FiammettaShiftAction, ShiftEfficiencies, ShiftTransition, TeamAssignment,
    TeamLabel, TeamRotationReport, TeamShiftResult, TimedRotationProfile,
};
use super::super::shift_bind::shift_binds_from_plan;
use super::*;

#[derive(Debug)]
pub(super) struct MainBackup24FiammettaDiagnostic {
    pub(super) selected_targets: Vec<String>,
    pub(super) search_path: Option<&'static str>,
    pub(super) candidate_names: Vec<String>,
    pub(super) rejection_counts: BTreeMap<&'static str, usize>,
    pub(super) reentered_searches: usize,
}

pub(super) struct Fiammetta24BackupOutcome {
    pub(super) main: OwnedRotationAssignment,
    pub(super) backup: OwnedRotationAssignment,
    pub(super) prepared_teams: Option<Vec<TeamAssignment>>,
    pub(super) selected_fiammetta_actions: Option<[Option<FiammettaShiftAction>; 2]>,
    pub(super) rejection_counts: BTreeMap<&'static str, usize>,
    pub(super) reentered_searches: usize,
    pub(super) action_search_path: Option<&'static str>,
}

pub(super) fn trade_post_room_for_operator(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operator: &str,
) -> Option<RoomId> {
    assignment.iter_rooms().find_map(|room| {
        (blueprint
            .room(&room.room_id)
            .is_some_and(|spec| spec.kind == FacilityKind::TradePost)
            && room
                .operators
                .iter()
                .any(|assigned| assigned.name == operator))
        .then(|| room.room_id.clone())
    })
}

pub(super) fn main_backup_24_24_fiammetta_targets(
    blueprint: &BaseBlueprint,
    owner: &OwnedRotationAssignment,
) -> Vec<String> {
    let binds = shift_binds_from_plan(&owner.plan);
    fiammetta_return_priority(blueprint)
        .into_iter()
        .filter(|target| {
            fiammetta_target_is_legal(TimedRotationProfile::MainBackup24_24, target)
                && !has_multi_member_shift_bind(target, &binds)
        })
        .filter(|target| {
            trade_post_room_for_operator(blueprint, &owner.assignment, target).is_some()
        })
        .map(str::to_owned)
        .collect()
}

pub(super) fn main_backup_24_24_fiammetta_actions(
    blueprint: &BaseBlueprint,
    main: &OwnedRotationAssignment,
    backup: &OwnedRotationAssignment,
    first_target: &str,
    second_target: &str,
) -> Option<[Option<FiammettaShiftAction>; 2]> {
    let first_room = trade_post_room_for_operator(blueprint, &main.assignment, first_target)?;
    let second_room = trade_post_room_for_operator(blueprint, &backup.assignment, second_target)?;
    Some([
        Some(FiammettaShiftAction {
            target: first_target.to_owned(),
            displaced: String::new(),
            room_id: first_room,
        }),
        Some(FiammettaShiftAction {
            target: second_target.to_owned(),
            displaced: String::new(),
            room_id: second_room,
        }),
    ])
}

pub(super) fn main_backup_24_24_fiammetta_single_action(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    target: &str,
) -> Option<FiammettaShiftAction> {
    Some(FiammettaShiftAction {
        target: target.to_owned(),
        displaced: String::new(),
        room_id: trade_post_room_for_operator(blueprint, assignment, target)?,
    })
}

pub(super) fn main_backup_24_24_probe_report(
    main: &OwnedRotationAssignment,
    backup: &OwnedRotationAssignment,
    actions: &[Option<FiammettaShiftAction>; 2],
    mood_model: Option<Arc<MoodModel>>,
    initial_mood: f64,
) -> Result<RotationDraft> {
    let make_shift = |index: usize, owner: &OwnedRotationAssignment| TeamShiftResult {
        index,
        plan_index: index,
        duration_hours: 24.0,
        active_teams: vec![if index == 0 {
            TeamLabel::Alpha
        } else {
            TeamLabel::Beta
        }],
        resting_team: Some(if index == 0 {
            TeamLabel::Beta
        } else {
            TeamLabel::Alpha
        }),
        assignment: owner.assignment.clone(),
        fiammetta: actions[index].clone(),
        dorm_rest: None,
        drone: None,
        transition: ShiftTransition::ReplaceRooms,
        efficiencies: ShiftEfficiencies::default(),
        weighted_trade: Efficiency::ZERO,
        weighted_manufacture: Efficiency::ZERO,
        weighted_power: Efficiency::ZERO,
    };
    let assignment_plans = vec![main.plan.clone(), backup.plan.clone()];
    let teams = [main, backup]
        .into_iter()
        .enumerate()
        .map(|(index, owner)| TeamAssignment {
            label: if index == 0 {
                TeamLabel::Alpha
            } else {
                TeamLabel::Beta
            },
            operators: sorted_assignment_names(&owner.assignment)
                .into_iter()
                .filter(|name| {
                    !actions.iter().enumerate().any(|(action_index, action)| {
                        action_index != index
                            && action.as_ref().is_some_and(|action| action.target == *name)
                    })
                })
                .collect(),
        })
        .collect();
    if !initial_mood.is_finite() {
        return Err(Error::msg(format!(
            "AssignBaseOptions.mood must be finite, got {initial_mood}"
        )));
    }
    Ok(RotationDraft {
        prepared: false,
        mood_model,
        report: TeamRotationReport {
            profile: TimedRotationProfile::MainBackup24_24,
            auxiliary_initial_mood: initial_mood,
            peak_plan: main.plan.clone(),
            runtime_shift_binds: assignment_plans
                .iter()
                .flat_map(shift_binds_from_plan)
                .collect(),
            assignment_plans,
            peak_mood_eta: None,
            teams,
            shifts: vec![make_shift(0, main), make_shift(1, backup)],
            daily: DailyTotals::default(),
            warnings: Vec::new(),
            elapsed: std::time::Duration::ZERO,
        },
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_main_backup_24_24_fiammetta_candidate(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    main: &OwnedRotationAssignment,
    backup: &OwnedRotationAssignment,
    actions: &[Option<FiammettaShiftAction>; 2],
    mood_model: Option<&MoodModel>,
    initial_mood: f64,
    cancel: &crate::cancel::CancelToken,
) -> Result<(
    OwnedRotationAssignment,
    OwnedRotationAssignment,
    Vec<TeamAssignment>,
)> {
    cancel.check()?;
    if !actions.iter().any(Option::is_some) {
        return Err(Error::msg(
            "fiammetta_24_24_candidate requires at least one action",
        ));
    }
    let targets: HashSet<_> = actions
        .iter()
        .filter_map(|action| action.as_ref().map(|action| action.target.as_str()))
        .collect();
    if targets.len() != actions.iter().filter(|action| action.is_some()).count() {
        return Err(Error::msg(
            "fiammetta_24_24_candidate requires distinct action targets",
        ));
    }
    let mut report = main_backup_24_24_probe_report(
        main,
        backup,
        actions,
        mood_model.cloned().map(Arc::new),
        initial_mood,
    )?;
    prepare_rotation_state(
        blueprint,
        operbox,
        instances,
        table,
        &mut report,
        true,
        cancel,
    )?;
    let mut repeated_shifts = Vec::with_capacity(report.shifts.len() * 2);
    for cycle in 0..2 {
        for shift in &report.shifts {
            let mut repeated = shift.clone();
            repeated.index += cycle * report.shifts.len();
            repeated_shifts.push(repeated);
        }
    }
    let model = resolve_mood_model(mood_model)?;
    fiammetta_events::validate_actions(
        &repeated_shifts,
        model,
        blueprint,
        instances,
        table,
        report.report.auxiliary_initial_mood,
    )
    .map_err(|error| match error {
        Error::ScheduleQuality(message) => Error::FiammettaCandidateUnavailable(message),
        other => other,
    })?;
    Ok((
        OwnedRotationAssignment {
            assignment: report.shifts[0].assignment.clone(),
            plan: main.plan.clone(),
        },
        OwnedRotationAssignment {
            assignment: report.shifts[1].assignment.clone(),
            plan: backup.plan.clone(),
        },
        report.report.teams,
    ))
}

pub(super) fn append_main_backup_24_fiammetta_warning(
    report: &mut TeamRotationReport,
    diagnostic: MainBackup24FiammettaDiagnostic,
) {
    let final_actions: Vec<_> = report
        .shifts
        .iter()
        .enumerate()
        .filter_map(|(index, shift)| shift.fiammetta.as_ref().map(|action| (index, action)))
        .collect();
    let warning = match final_actions.as_slice() {
        [(shift_index, action)] => {
            let search_path = diagnostic.search_path.unwrap_or("ordinary_disjoint");
            Some(format!(
                "{FINAL_INVARIANT_WARNING_PREFIX} fiammetta_24_24_targets: only one distinct target passed final checks; accepted_target={} accepted_shift={} accepted_room={} search_path={search_path}; candidate_names={:?}; rejected={:?}",
                action.target,
                shift_index + 1,
                action.room_id.0,
                diagnostic.candidate_names,
                diagnostic.rejection_counts
            ))
        }
        [] if !diagnostic.selected_targets.is_empty() => Some(format!(
            "{FINAL_INVARIANT_WARNING_PREFIX} fiammetta_24_24_targets: no selected action survived final checks; selected_targets={:?}; ordinary 24/24 assignments retained",
            diagnostic.selected_targets
        )),
        [] => Some(format!(
            "{FINAL_INVARIANT_WARNING_PREFIX} fiammetta_24_24_targets: NO_CANDIDATE_UNDER_POLICY; normal Trade candidate names={:?}; reentered backup searches={}; rejected={:?}; ordinary disjoint 24/24 assignments retained",
            diagnostic.candidate_names,
            diagnostic.reentered_searches,
            diagnostic.rejection_counts
        )),
        _ => None,
    };
    if let Some(warning) = warning {
        report.warnings.push(warning);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_24_24_fiammetta_backup(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    backup_options: &AssignBaseOptions,
    backup_hours: f64,
    mut main: OwnedRotationAssignment,
    main_forbidden: &HashSet<String>,
) -> Result<Fiammetta24BackupOutcome> {
    let mut prepared_teams = None;
    let mut selected_fiammetta_actions: Option<[Option<FiammettaShiftAction>; 2]> = None;
    let mut fiammetta_rejection_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut fiammetta_reentered_searches = 0;
    let mut fiammetta_action_search_path = None;
    let mut backup_candidate = None;

    let mood_model = resolve_mood_model(options.mood_model.as_deref())?;
    let initial_mood = options.resolved_mood(mood_model)?;
    let selected_main_targets = main_backup_24_24_fiammetta_targets(blueprint, &main);

    'reentered_targets: for first_target in &selected_main_targets {
        options.cancel.check()?;
        let mut backup_unavailable = main_forbidden.clone();
        backup_unavailable.remove(first_target);
        let candidate_operbox = operbox.excluding(&backup_unavailable);
        let candidate_trade_pool =
            build_trade_pool(&candidate_operbox.trade_roster(instances), instances, table)?;
        if !candidate_trade_pool
            .entries
            .iter()
            .any(|entry| entry.name == *first_target)
        {
            *fiammetta_rejection_counts
                .entry("target_absent_from_normal_trade_pool")
                .or_default() += 1;
            continue;
        }
        eprintln!(
            "[fiammetta-24-24] reentered normal Trade candidate target={first_target}; candidate pool retained it"
        );

        fiammetta_reentered_searches += 1;
        let mut candidate_backup = match solve_owned_peak_assignment(
            blueprint,
            &candidate_operbox,
            instances,
            table,
            backup_options,
            backup_hours,
        ) {
            Ok(assignment) => assignment,
            Err(error @ (Error::NoCandidate(_) | Error::FiammettaCandidateUnavailable(_))) => {
                *fiammetta_rejection_counts
                    .entry("normal_backup_search_rejected_reentered_target")
                    .or_default() += 1;
                eprintln!(
                    "[fiammetta-24-24] reentered target {first_target} rejected by normal backup search: {error}"
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        fill_owner_office_seats(
            blueprint,
            &candidate_operbox,
            instances,
            table,
            options,
            backup_hours,
            &mut candidate_backup,
            main_forbidden,
        )?;
        let selected_backup_targets =
            main_backup_24_24_fiammetta_targets(blueprint, &candidate_backup);
        eprintln!(
            "[fiammetta-24-24] normal backup Trade search result for reentered target={first_target}: legal selected targets={selected_backup_targets:?}"
        );
        for second_target in selected_backup_targets {
            options.cancel.check()?;
            if second_target == *first_target {
                *fiammetta_rejection_counts
                    .entry("normal_trade_search_reused_first_target")
                    .or_default() += 1;
                continue;
            }
            let Some(actions) = main_backup_24_24_fiammetta_actions(
                blueprint,
                &main,
                &candidate_backup,
                first_target,
                &second_target,
            ) else {
                *fiammetta_rejection_counts
                    .entry("normal_trade_search_did_not_select_target_in_own_shift")
                    .or_default() += 1;
                continue;
            };
            let (prepared_main, prepared_backup, teams) =
                match validate_main_backup_24_24_fiammetta_candidate(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    &main,
                    &candidate_backup,
                    &actions,
                    options.mood_model.as_deref(),
                    initial_mood,
                    &options.cancel,
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        *fiammetta_rejection_counts
                            .entry("action_rejected_pair")
                            .or_default() += 1;
                        eprintln!(
                            "[fiammetta-24-24] pair {first_target} -> {second_target} rejected by action validation: {error}"
                        );
                        reject_fiammetta_candidate(error)?;
                        continue;
                    }
                };
            prepared_teams = Some(teams);
            main = prepared_main;
            candidate_backup = prepared_backup;

            eprintln!(
                "[fiammetta-24-24] selected normal Trade targets {first_target} -> {second_target}; each is assigned in its action shift and the actions pass ready / placement / bind replay"
            );
            selected_fiammetta_actions = Some(actions);
            fiammetta_action_search_path = Some("backup_pool_reentry");
            backup_candidate = Some(candidate_backup);
            break 'reentered_targets;
        }

        if let Some(action) =
            main_backup_24_24_fiammetta_single_action(blueprint, &main.assignment, first_target)
        {
            let actions = [Some(action), None];
            match validate_main_backup_24_24_fiammetta_candidate(
                blueprint,
                operbox,
                instances,
                table,
                &main,
                &candidate_backup,
                &actions,
                options.mood_model.as_deref(),
                initial_mood,
                &options.cancel,
            ) {
                Ok((prepared_main, prepared_backup, teams)) => {
                    prepared_teams = Some(teams);
                    main = prepared_main;
                    candidate_backup = prepared_backup;
                    eprintln!(
                        "[fiammetta-24-24] selected one normal Trade target {first_target}; backup search result retained without forcing a second action"
                    );
                    selected_fiammetta_actions = Some(actions);
                    fiammetta_action_search_path = Some("backup_pool_reentry");
                    backup_candidate = Some(candidate_backup);
                    break 'reentered_targets;
                }
                Err(error) => {
                    *fiammetta_rejection_counts
                        .entry("single_reentered_action_rejected")
                        .or_default() += 1;
                    eprintln!("[fiammetta-24-24] single reentered target rejected: {error}");
                    reject_fiammetta_candidate(error)?;
                }
            }
        }
    }

    let backup = match backup_candidate {
        Some(backup) => backup,
        None => {
            let mut disjoint_backup = solve_disjoint_backup_and_fill_office(
                blueprint,
                operbox,
                instances,
                table,
                options,
                backup_options,
                &main.assignment,
                backup_hours,
                main_forbidden,
            )?;

            let disjoint_backup_targets =
                main_backup_24_24_fiammetta_targets(blueprint, &disjoint_backup);
            'disjoint_targets: for first_target in &selected_main_targets {
                options.cancel.check()?;
                for second_target in &disjoint_backup_targets {
                    options.cancel.check()?;
                    if first_target == second_target {
                        continue;
                    }
                    let Some(actions) = main_backup_24_24_fiammetta_actions(
                        blueprint,
                        &main,
                        &disjoint_backup,
                        first_target,
                        second_target,
                    ) else {
                        continue;
                    };
                    let (prepared_main, prepared_backup, teams) =
                        match validate_main_backup_24_24_fiammetta_candidate(
                            blueprint,
                            operbox,
                            instances,
                            table,
                            &main,
                            &disjoint_backup,
                            &actions,
                            options.mood_model.as_deref(),
                            initial_mood,
                            &options.cancel,
                        ) {
                            Ok(prepared) => prepared,
                            Err(error) => {
                                *fiammetta_rejection_counts
                                    .entry("action_rejected_disjoint_pair")
                                    .or_default() += 1;
                                eprintln!(
                                    "[fiammetta-24-24] disjoint pair {first_target} -> {second_target} rejected by action validation: {error}"
                                );
                                reject_fiammetta_candidate(error)?;
                                continue;
                            }
                        };
                    prepared_teams = Some(teams);
                    main = prepared_main;
                    disjoint_backup = prepared_backup;
                    eprintln!(
                        "[fiammetta-24-24] selected disjoint normal Trade targets {first_target} -> {second_target}; each is assigned in its action shift and the actions pass ready / placement / bind replay"
                    );
                    selected_fiammetta_actions = Some(actions);
                    fiammetta_action_search_path = Some("ordinary_disjoint");
                    break 'disjoint_targets;
                }
            }

            if selected_fiammetta_actions.is_none() {
                let single_main_assignment = main.assignment.clone();
                let single_backup_assignment = disjoint_backup.assignment.clone();
                'single_targets: for (index, candidates, assignment) in [
                    (0usize, &selected_main_targets, &single_main_assignment),
                    (1usize, &disjoint_backup_targets, &single_backup_assignment),
                ] {
                    options.cancel.check()?;
                    for target in candidates {
                        options.cancel.check()?;
                        let Some(action) = main_backup_24_24_fiammetta_single_action(
                            blueprint, assignment, target,
                        ) else {
                            continue;
                        };
                        let mut actions = [None, None];
                        actions[index] = Some(action);
                        match validate_main_backup_24_24_fiammetta_candidate(
                            blueprint,
                            operbox,
                            instances,
                            table,
                            &main,
                            &disjoint_backup,
                            &actions,
                            options.mood_model.as_deref(),
                            initial_mood,
                            &options.cancel,
                        ) {
                            Ok((prepared_main, prepared_backup, teams)) => {
                                prepared_teams = Some(teams);
                                main = prepared_main;
                                disjoint_backup = prepared_backup;
                                selected_fiammetta_actions = Some(actions);
                                fiammetta_action_search_path = Some("ordinary_disjoint");
                                break 'single_targets;
                            }
                            Err(error) => {
                                *fiammetta_rejection_counts
                                    .entry("single_disjoint_action_rejected")
                                    .or_default() += 1;
                                eprintln!(
                                    "[fiammetta-24-24] single disjoint target rejected: {error}"
                                );
                                reject_fiammetta_candidate(error)?;
                            }
                        }
                    }
                }
            }

            disjoint_backup
        }
    };

    Ok(Fiammetta24BackupOutcome {
        main,
        backup,
        prepared_teams,
        selected_fiammetta_actions,
        rejection_counts: fiammetta_rejection_counts,
        reentered_searches: fiammetta_reentered_searches,
        action_search_path: fiammetta_action_search_path,
    })
}
