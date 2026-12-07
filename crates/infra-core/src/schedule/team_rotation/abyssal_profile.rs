use std::collections::HashSet;
use std::time::Instant;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    assign_shift_with_preclaimed_plan, AnchorFillPolicy, AssignBaseOptions, AssignShiftMode,
    AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, RoomId,
    RoomProduct, SelectedRuleAlternative, ShiftBind, SystemAnchor,
};
use crate::mood::{
    resolve_mood_model, try_dorm_recovery_rates, try_shift_eta_with_runtime, DormOccupant,
    MoodModel,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::base_rotation::evaluate_base_assignment_efficiencies_with_model_and_cancel;
use super::super::rotation_types::{DormRestPlan, TimedRotationProfile};
use super::*;

pub(super) fn choose_four(
    items: &[String],
    cancel: &crate::cancel::CancelToken,
) -> Result<Vec<Vec<String>>> {
    fn visit(
        items: &[String],
        start: usize,
        current: &mut Vec<String>,
        out: &mut Vec<Vec<String>>,
        cancel: &crate::cancel::CancelToken,
    ) -> Result<()> {
        cancel.check()?;
        if current.len() == 4 {
            out.push(current.clone());
            return Ok(());
        }
        let needed = 4 - current.len();
        for index in start..=items.len().saturating_sub(needed) {
            current.push(items[index].clone());
            visit(items, index + 1, current, out, cancel)?;
            current.pop();
        }
        Ok(())
    }

    cancel.check()?;
    let mut out = Vec::new();
    if items.len() >= 4 {
        visit(items, 0, &mut Vec::new(), &mut out, cancel)?;
    }
    Ok(out)
}

pub(super) fn enumerate_capacity_counts(
    remaining: usize,
    capacities: &[usize],
    current: &mut Vec<usize>,
    out: &mut Vec<Vec<usize>>,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    cancel.check()?;
    if current.len() == capacities.len() {
        if remaining == 0 {
            out.push(current.clone());
        }
        return Ok(());
    }
    let capacity = capacities[current.len()];
    for count in 0..=remaining.min(capacity) {
        current.push(count);
        enumerate_capacity_counts(remaining - count, capacities, current, out, cancel)?;
        current.pop();
    }
    Ok(())
}

pub(super) fn augment_abyssal_profile_plan(
    plan: &mut AssignmentPlan,
    producer: &str,
    control_room_id: &RoomId,
    placements: &[(String, RoomId, Option<crate::types::RecipeKind>)],
    operbox: &OperBox,
) -> Result<()> {
    const SYSTEM_ID: &str = "timed_rotation_abyssal_7_5_7_5";
    let mut operators = vec![producer.to_string()];
    operators.extend(placements.iter().map(|(name, _, _)| name.clone()));
    plan.selected_rules.insert(
        0,
        SelectedRuleAlternative {
            rule_id: SYSTEM_ID.to_string(),
            alternative_id: "required_four_consumers".to_string(),
            conditional_pack_id: None,
            priority: i32::MAX,
            operators: operators.clone(),
        },
    );
    let producer_progress = operbox
        .progress_of(producer)
        .ok_or_else(|| Error::msg("abyssal profile producer disappeared from operbox"))?;
    let mut required = vec![SystemAnchor {
        system_id: SYSTEM_ID.to_string(),
        operator: producer.to_string(),
        proactive_support: false,
        optional_trade_role: None,
        elite: producer_progress.elite,
        facility: FacilityKind::ControlCenter,
        room_id: Some(control_room_id.clone()),
        recipe: None,
        trade_order: None,
        work_mood: None,
        rest_facility: None,
        fill_policy: AnchorFillPolicy::Plain,
    }];
    for (operator, room_id, recipe) in placements {
        let progress = operbox.progress_of(operator).ok_or_else(|| {
            Error::msg(format!(
                "abyssal profile consumer {operator} disappeared from operbox"
            ))
        })?;
        required.push(SystemAnchor {
            system_id: SYSTEM_ID.to_string(),
            operator: operator.clone(),
            proactive_support: false,
            optional_trade_role: None,
            elite: progress.elite,
            facility: FacilityKind::Factory,
            room_id: Some(room_id.clone()),
            recipe: *recipe,
            trade_order: None,
            work_mood: None,
            rest_facility: None,
            fill_policy: AnchorFillPolicy::ManufactureRecipe,
        });
    }
    // The planning preclaim has already forced ordinary selection around these
    // placements. Prepend the same claims so execute_plan owns and proves them.
    required.extend(plan.anchors.clone());
    plan.anchors = required;
    plan.shift_binds.push(ShiftBind {
        operators,
        on_shifts: 2,
        off_shifts: 2,
    });
    Ok(())
}

pub(super) fn solve_abyssal_profile_main(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<ProfileOwnerCandidate> {
    let admitted = operbox.with_roster_eta_with_model(
        blueprint,
        instances,
        7.0,
        options.mood_model.as_deref(),
    )?;
    let operbox = &admitted;
    let empty = HashSet::new();
    let Some(producer) = abyssal_control_producer(operbox, instances, &empty) else {
        return Ok(ProfileOwnerCandidate::Unavailable(
            "abyssal-7575 requires a control producer with the Abyssal capability",
        ));
    };
    let hunters = owned_abyssal_hunters(operbox, instances, &empty);
    if hunters.len() < 4 {
        return Ok(ProfileOwnerCandidate::Unavailable(
            "abyssal-7575 requires at least four tag-matched Abyssal factory consumers",
        ));
    }
    let Some(control_room) = blueprint
        .rooms
        .iter()
        .find(|room| room.kind == FacilityKind::ControlCenter)
    else {
        return Ok(ProfileOwnerCandidate::Unavailable(
            "abyssal-7575 requires a control center",
        ));
    };
    let factories: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Factory)
        .collect();
    let capacities: Vec<_> = factories
        .iter()
        .map(|room| room.operator_capacity())
        .collect();
    if capacities.iter().sum::<usize>() < 4 {
        return Ok(ProfileOwnerCandidate::Unavailable(
            "abyssal-7575 requires factory capacity for four consumers",
        ));
    }
    let mut distributions = Vec::new();
    enumerate_capacity_counts(
        4,
        &capacities,
        &mut Vec::new(),
        &mut distributions,
        &options.cancel,
    )?;
    options.cancel.check()?;
    let mut profile_options = options.clone();
    profile_options.shift_hours = 7.0;
    profile_options.skip_standalone_control = true;
    let mut best: Option<(OwnedRotationAssignment, Efficiency, Vec<String>)> = None;

    for group in choose_four(&hunters, &options.cancel)? {
        options.cancel.check()?;
        for counts in &distributions {
            options.cancel.check()?;
            let mut planning_seed = BaseAssignment::default();
            planning_seed.set_room(
                control_room.id.clone(),
                vec![AssignedOperator::from_progress(
                    &producer,
                    operbox.progress_of(&producer).expect("producer checked"),
                )],
            );
            let mut placements = Vec::new();
            let mut next = 0;
            for (room, count) in factories.iter().zip(counts) {
                if *count == 0 {
                    continue;
                }
                let names = &group[next..next + count];
                next += count;
                let operators: Vec<_> = names
                    .iter()
                    .map(|name| {
                        AssignedOperator::from_progress(
                            name,
                            operbox.progress_of(name).expect("consumer checked"),
                        )
                    })
                    .collect();
                planning_seed.set_room(room.id.clone(), operators);
                let recipe = match room.product.as_ref() {
                    Some(RoomProduct::Factory { recipe }) => Some(*recipe),
                    _ => None,
                };
                placements.extend(
                    names
                        .iter()
                        .map(|name| (name.clone(), room.id.clone(), recipe)),
                );
            }
            let producer_for_plan = producer.clone();
            let control_room_for_plan = control_room.id.clone();
            let placements_for_plan = placements.clone();
            let result = assign_shift_with_preclaimed_plan(
                blueprint,
                operbox,
                instances,
                table,
                &profile_options,
                AssignShiftMode::Peak,
                &planning_seed,
                &BaseAssignment::default(),
                &HashSet::new(),
                |plan| {
                    augment_abyssal_profile_plan(
                        plan,
                        &producer_for_plan,
                        &control_room_for_plan,
                        &placements_for_plan,
                        operbox,
                    )
                },
            );
            let mut result = match result {
                Ok(result) => result,
                Err(
                    Error::NoCandidate(_)
                    | Error::ControlRotationRequiredAnchorsExceedCapacity { .. }
                    | Error::OptionalRotationPlacementInfeasible { .. }
                    | Error::ManufactureAnchoredCompletionInfeasible { .. },
                ) => continue,
                Err(error) => return Err(error),
            };
            result.plan.resolve_actual_producer_dependencies(
                blueprint,
                &result.assignment,
                instances,
                table,
            )?;
            if !super::profiles::profile_anchors_present(
                blueprint,
                &result.assignment,
                &result.plan,
            ) {
                continue;
            }
            let scores = evaluate_base_assignment_efficiencies_with_model_and_cancel(
                blueprint,
                &result.assignment,
                instances,
                table,
                7.0,
                operbox.durin_dorm_planning_count(instances).into(),
                options.mood_model.as_deref(),
                &options.cancel,
            )?;
            let stable = sorted_assignment_names(&result.assignment);
            let replace = best.as_ref().is_none_or(|(_, best_score, best_stable)| {
                scores.manufacture_efficiency > *best_score
                    || (scores.manufacture_efficiency == *best_score && stable < *best_stable)
            });
            if replace {
                best = Some((
                    OwnedRotationAssignment {
                        assignment: result.assignment,
                        plan: result.plan,
                    },
                    scores.manufacture_efficiency,
                    stable,
                ));
            }
        }
    }
    Ok(best.map_or(
        ProfileOwnerCandidate::Unavailable(
            "abyssal-7575 hard claims could not be combined with a complete legal assignment",
        ),
        |(owner, _, _)| ProfileOwnerCandidate::Ready(owner),
    ))
}

pub(super) fn plan_abyssal_dorm_rest(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    main: &BaseAssignment,
    backup: &BaseAssignment,
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<Option<DormRestPlan>> {
    cancel.check()?;
    let model = resolve_mood_model(mood_model)?;
    let producer = main
        .control_operators()
        .into_iter()
        .find(|operator| {
            instances
                .resolve_control_buff_ids(&operator.name, operator.tier())
                .iter()
                .any(|buff_id| buff_id == ABYSSAL_CONTROL_BETA_BUFF)
        })
        .ok_or_else(|| Error::msg("abyssal dorm plan lost its control producer"))?;
    let producer_eta = try_shift_eta_with_runtime(&model, blueprint, main, instances, table)?
        .per_op
        .into_iter()
        .find(|operator| operator.name == producer.name)
        .ok_or_else(|| Error::msg("abyssal dorm plan cannot resolve producer mood drain"))?;
    let active_backup: HashSet<_> = backup
        .iter_rooms()
        .filter(|room| {
            blueprint
                .room(&room.room_id)
                .is_some_and(|room| room.kind != FacilityKind::Dormitory)
        })
        .flat_map(|room| room.operators.iter().map(|operator| operator.name.clone()))
        .collect();

    let mut single_managers = Vec::new();
    let mut group_managers = Vec::new();
    for (name, progress) in operbox
        .owned
        .iter()
        .filter(|(name, _)| name.as_str() != producer.name.as_str())
        .filter(|(name, _)| !active_backup.contains(*name))
    {
        let skills = model.dorm_skills(name, progress.elite);
        if let Some(value) = skills
            .iter()
            .filter(|skill| skill.is_single())
            .map(|skill| skill.value)
            .max_by(|left, right| left.total_cmp(right))
        {
            single_managers.push((name.clone(), progress.elite, value));
        }
        if let Some(value) = skills
            .iter()
            .filter_map(|skill| {
                let mut value = skill.is_group().then_some(skill.value);
                if skill.is_manager() {
                    if let Some(group) = skill.also_group {
                        value = Some(value.map_or(group, |current| current.max(group)));
                    }
                }
                value
            })
            .max_by(|left, right| left.total_cmp(right))
        {
            group_managers.push((name.clone(), progress.elite, value));
        }
    }
    single_managers.sort_by(|left, right| {
        right
            .2
            .total_cmp(&left.2)
            .then_with(|| left.0.cmp(&right.0))
    });
    group_managers.sort_by(|left, right| {
        right
            .2
            .total_cmp(&left.2)
            .then_with(|| left.0.cmp(&right.0))
    });

    let mut best: Option<(DormRestPlan, f64, String)> = None;
    for single in &single_managers {
        cancel.check()?;
        for group in &group_managers {
            if single.0 == group.0 {
                continue;
            }
            for dorm in blueprint.rooms_of(FacilityKind::Dormitory) {
                let mut existing: Vec<_> = backup
                    .operators_in(&dorm.id)
                    .iter()
                    .filter(|operator| {
                        operator.name != single.0
                            && operator.name != group.0
                            && operator.name != producer.name
                    })
                    .cloned()
                    .collect();
                if existing.len() + 3 > dorm.dorm_bed_count().max(1) as usize {
                    continue;
                }
                let mut occupants = vec![
                    DormOccupant {
                        name: single.0.clone(),
                        elite: single.1,
                        drain_hint: 0.0,
                    },
                    DormOccupant {
                        name: group.0.clone(),
                        elite: group.1,
                        drain_hint: 0.0,
                    },
                    DormOccupant {
                        name: producer.name.clone(),
                        elite: producer.elite,
                        drain_hint: producer_eta.drain_per_hour,
                    },
                ];
                occupants.extend(existing.drain(..).map(|operator| DormOccupant {
                    name: operator.name,
                    elite: operator.elite,
                    drain_hint: 0.0,
                }));
                let rates = try_dorm_recovery_rates(&model, dorm.dorm_skill_level(), &occupants)?;
                let rate = rates.get(&producer.name).copied().unwrap_or(0.0);
                let recovery = rate * 5.0;
                if !rate.is_finite() || !recovery.is_finite() {
                    return Err(Error::msg(format!(
                        "non-finite dorm recovery for {}",
                        producer.name
                    )));
                }
                let stable = format!("{}:{}:{}", dorm.id.0, single.0, group.0);
                let replace = best.as_ref().is_none_or(|(_, best_recovery, best_stable)| {
                    recovery > *best_recovery
                        || (recovery == *best_recovery && stable < *best_stable)
                });
                if replace {
                    best = Some((
                        DormRestPlan {
                            room_id: dorm.id.clone(),
                            target: producer.name.clone(),
                            single_manager: single.0.clone(),
                            group_manager: group.0.clone(),
                        },
                        recovery,
                        stable,
                    ));
                }
            }
        }
    }
    Ok(best.map(|(plan, _, _)| plan))
}

pub(super) fn schedule_abyssal_7_5_7_5(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<RotationDraft> {
    let started = Instant::now();
    let mut main_options = options.clone();
    main_options.control_work_hours = Some(7.0);
    let mut main =
        match solve_abyssal_profile_main(blueprint, operbox, instances, table, &main_options)? {
            ProfileOwnerCandidate::Ready(owner) => owner,
            ProfileOwnerCandidate::Unavailable(reason) => {
                return schedule_ordinary_profile_fallback(
                    TimedRotationProfile::Abyssal7_5_7_5,
                    blueprint,
                    operbox,
                    instances,
                    table,
                    options,
                    reason,
                );
            }
        };
    fill_owner_office_seats(
        blueprint,
        operbox,
        instances,
        table,
        options,
        7.0,
        &mut main,
        &HashSet::new(),
    )?;
    let main_forbidden: HashSet<String> = main.assignment.operator_names();
    let mut backup_options = options.clone();
    backup_options.control_work_hours = Some(5.0);
    let backup = solve_disjoint_backup_and_fill_office(
        blueprint,
        operbox,
        instances,
        table,
        options,
        &backup_options,
        &main.assignment,
        5.0,
        &main_forbidden,
    )?;
    let dorm_rest = plan_abyssal_dorm_rest(
        blueprint,
        operbox,
        instances,
        table,
        &main.assignment,
        &backup.assignment,
        options.mood_model.as_deref(),
        &options.cancel,
    )?;
    let teams = build_two_team_roster(&main, &backup);
    let states = build_alternating_states(&[7.0, 5.0, 7.0, 5.0], &None, &None, &dorm_rest);
    let mut report = build_rotation_report_shell_with_model(
        TimedRotationProfile::Abyssal7_5_7_5,
        blueprint,
        instances,
        table,
        vec![main, backup],
        teams,
        states,
        options.mood_model.clone(),
        started,
    )?;
    if dorm_rest.is_none() {
        report.warnings.push(format!(
            "{FINAL_INVARIANT_WARNING_PREFIX} abyssal-7575 has no available single-target/group dorm manager placement; no dorm rest group emitted"
        ));
    }
    Ok(report)
}
