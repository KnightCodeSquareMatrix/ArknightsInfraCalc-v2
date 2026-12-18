use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    AssignBaseOptions, AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, RoomId,
};
use crate::skill_table::SkillTable;

use super::super::base_rotation::evaluate_base_assignment_efficiencies_with_model_and_cancel;
use super::super::rotation_types::{
    ShiftEfficiencies, ShiftTransition, TeamLabel, TeamShiftResult,
};
use super::*;

#[allow(clippy::too_many_arguments)]
fn assign_shift_control_and_aux(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    control_options: &AssignBaseOptions,
    scaffold: &AbcPeakScaffold,
    halves: &AbcHalvesState,
    dirs: &AbcTeamDirectories,
    auxiliary_budget: &AuxiliaryShiftBudget<'_>,
    index: usize,
    active: &[TeamLabel],
    a: &mut BaseAssignment,
    used: &mut HashSet<String>,
    extra_control_pins: &[&str],
) -> Result<()> {
    let operbox = &scaffold.admitted;
    let peak_plan = &scaffold.peak_plan;
    let initial_mood = options.resolved_mood(&scaffold.mood_model)?;
    let mut perception_excluded: HashSet<String> =
        peak_plan.excluded_operators.iter().cloned().collect();
    for team in &dirs.teams {
        if !active.contains(&team.label) {
            perception_excluded.extend(team.operators.iter().cloned());
        }
    }
    let shift_perception_allowed =
        crate::layout::deferred_support::plan_allows_perception_consumers(
            peak_plan,
            blueprint,
            operbox,
            instances,
            table,
            initial_mood,
            Some(&perception_excluded),
        );
    let mut rejected_perception = HashSet::new();
    if !shift_perception_allowed {
        for name in crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS {
            if !peak_plan.has_anchor(name) {
                rejected_perception.insert((*name).to_string());
            }
        }
    }
    let control_admission = dirs
        .control_closure
        .admission(index, active, extra_control_pins)?;
    let final_pool = match control_admission.prepare(a, &rejected_perception) {
        Ok(pool) => Some(pool),
        Err(Error::ScheduleQuality(message)) => {
            a.construction_warnings.push(message);
            a.control_rotation_admission = Some(control_admission.clone());
            None
        }
        Err(error @ Error::ControlRotationRequiredAnchorsExceedCapacity { .. })
            if !peak_plan
                .activated
                .iter()
                .any(|system| system.system_id == "pozyomka_durin")
                && !peak_plan
                    .selected_rules
                    .iter()
                    .any(|rule| rule.rule_id == "pozyomka_durin") =>
        {
            a.construction_warnings.push(error.to_string());
            a.control_rotation_admission = Some(control_admission.clone());
            None
        }
        Err(error) => return Err(error),
    };
    place_bound_office(
        a,
        blueprint,
        &active_bound_office_names(&dirs.bound_office_team, active),
        &dirs.office_ranked_pool,
    );
    *used = a.operator_names();
    let current_layout = crate::layout::resolve_control_input_layout(
        blueprint,
        a,
        instances,
        table,
        control_options.resolved_mood(&scaffold.mood_model)?,
    )?;
    let mut selection_exclusions = crate::layout::assign::office_control::control_exclusions(
        blueprint, a, peak_plan, instances, table,
    );
    selection_exclusions.extend(rejected_perception.iter().cloned());
    if current_layout.office_room_count == 0 {
        if let Some(final_pool) = final_pool {
            crate::layout::assign_control_with_saileach(
                a,
                &final_pool,
                table,
                &current_layout,
                control_options,
                &control_admission.requirements(),
                &selection_exclusions,
                None,
                control_admission.required_names().contains("琴柳"),
                None,
                used,
            )?;
        }
    } else {
        let resting_members: HashSet<&str> = dirs
            .teams
            .iter()
            .filter(|team| !active.contains(&team.label))
            .flat_map(|team| team.operators.iter().map(String::as_str))
            .collect();
        let office_pool: Vec<_> = dirs
            .office_ranked_pool
            .iter()
            .filter(|o| {
                !halves.bound_office_names.contains(&o.name)
                    && !resting_members.contains(o.name.as_str())
                    && !rejected_perception.contains(&o.name)
            })
            .cloned()
            .collect();
        let accepts = |trial: &BaseAssignment,
                       room: &crate::layout::RoomBlueprint,
                       op: &AssignedOperator|
         -> Result<bool> {
            if !crate::layout::plan_admits_workplace_candidate(
                blueprint, peak_plan, trial, room, op, instances, table,
            ) {
                return Ok(false);
            }
            auxiliary_budget.try_fits_office_room_trial(trial, &room.id, op)
        };
        let choice = if let Some(final_pool) = final_pool {
            crate::layout::assign::office_control::choose(
                blueprint,
                a,
                peak_plan,
                operbox,
                &final_pool,
                instances,
                table,
                &current_layout,
                control_options,
                &office_pool,
                used,
                &HashSet::new(),
                &selection_exclusions,
                &control_admission.requirements(),
                true,
                accepts,
            )?
        } else {
            None
        };
        if let Some(choice) = choice {
            *a = choice.assignment;
            choice.nomination.place(blueprint, a);
        } else {
            a.construction_warnings
                .push("control: no legal fill combo".into());
            crate::office::fill_vacancies(a, blueprint, &office_pool, |_, trial, room, op| {
                accepts(trial, room, op)
            })?;
        }
    }
    *used = a.operator_names();
    if let Err(error) = control_admission.validate(a) {
        a.construction_warnings.push(error.to_string());
    }
    let current_layout =
        crate::layout::resolve_control_input_layout(blueprint, a, instances, table, initial_mood)?;
    assign_meetings_for_shift(
        a,
        blueprint,
        &scaffold.admitted,
        &scaffold.peak_plan.excluded_operators,
        active,
        &dirs.rotating_meeting_team,
        &dirs.meeting_pool,
        &dirs.reserved,
        auxiliary_budget,
        &current_layout,
    )?;
    assign_rotating_recycle(
        a,
        blueprint,
        active,
        &dirs.rotating_recycle_team,
        &dirs.recycle_skill_pool,
    );
    Ok(())
}

fn peak_active_rooms(active: &[TeamLabel], halves: &AbcHalvesState) -> HashSet<RoomId> {
    [
        (TeamLabel::Alpha, &halves.alpha),
        (TeamLabel::Beta, &halves.beta),
    ]
    .into_iter()
    .filter(|(label, _)| active.contains(label))
    .flat_map(|(_, half)| half.iter_rooms().map(|room| room.room_id.clone()))
    .collect()
}

fn shift_four_gold_active(
    blueprint: &BaseBlueprint,
    scaffold: &AbcPeakScaffold,
    assignment: &BaseAssignment,
) -> bool {
    scaffold.peak.four_gold_active
        && assignment.works_in_facility(blueprint, FacilityKind::TradePost, "鸿雪")
}

#[allow(clippy::too_many_arguments)]
fn assemble_abc_s2_abyssal_shift(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    control_options: &AssignBaseOptions,
    cycle_hours: f64,
    scaffold: &AbcPeakScaffold,
    halves: &AbcHalvesState,
    dirs: &mut AbcTeamDirectories,
    auxiliary_budget: &AuxiliaryShiftBudget<'_>,
    warmup_sticky_rooms: &mut HashMap<String, RoomId>,
    index: usize,
    hours: f64,
    active: &[TeamLabel; 2],
    resting: TeamLabel,
    parts: &[&BaseAssignment; 2],
) -> Result<TeamShiftResult> {
    let operbox = &scaffold.admitted;
    // ── S2 深海候选优先 ──
    // 路径 A: 无深海（基线）
    let mut base = scaffold.shared.clone();
    for part in parts {
        merge_rooms(&mut base, part);
    }
    assign_rotating_anchors(
        &mut base,
        &scaffold.peak,
        active,
        &dirs.rotating_anchor_team,
    )?;
    clear_room(&mut base, "control");
    base.four_gold_active = shift_four_gold_active(blueprint, scaffold, &base);
    let mut base_used = base.operator_names();
    assign_shift_control_and_aux(
        blueprint,
        instances,
        table,
        options,
        control_options,
        scaffold,
        halves,
        dirs,
        auxiliary_budget,
        index,
        active,
        &mut base,
        &mut base_used,
        &[],
    )?;
    let mut base_warmup_rooms = warmup_sticky_rooms.clone();
    let active_peak_rooms = peak_active_rooms(active, halves);
    align_warmup_rooms(
        blueprint,
        instances,
        &mut base,
        &mut base_warmup_rooms,
        &scaffold.originium_pair,
        &active_peak_rooms,
    );
    let score_base = evaluate_base_assignment_efficiencies_with_model_and_cancel(
        blueprint,
        &base,
        instances,
        table,
        hours,
        options.mood_model.as_deref(),
        &options.cancel,
    )?;

    // 路径 B: 有深海（S2 短班候选）
    let mut abyssal_perf = crate::profile::start_solver_stage("rotation_abc", "abyssal_backup");
    let alpha_blocked_ops: HashSet<String> = operators_of(&halves.alpha).into_iter().collect();
    let s2_resting_ops: HashSet<String> = dirs
        .teams
        .iter()
        .filter(|team| !active.contains(&team.label))
        .flat_map(|team| team.operators.iter().cloned())
        .collect();
    let s2_mood = options.resolved_mood(&scaffold.mood_model)?;
    let forbid_same_room = super::forbid_same_room_pairs(&scaffold.peak_plan);
    let abyssal_candidates = build_abyssal_s2_candidates(&AbyssalBuildCtx {
        operbox,
        instances,
        table,
        blueprint,
        layout: &halves.gamma_h1_layout,
        options,
        manu_pool: &halves.pools.manu,
        used_ab: &halves.used_ab,
        blocked_ops: &alpha_blocked_ops,
        originium_pair_room: scaffold.originium_pair.room_id(),
        shared: &scaffold.shared,
        beta: &halves.beta,
        gamma_h1: &halves.gamma_h1,
        mutable_manu_rooms: &halves.h1.manu,
        required_manu_by_room: &halves.required_manu_by_room,
        forbid_same_room: &forbid_same_room,
        admitted_control_producer: dirs.branch_producer.as_deref(),
        peak_plan: &scaffold.peak_plan,
        mood: s2_mood,
        resting_ops: &s2_resting_ops,
    })?;
    let mut best_abyssal: Option<(AbyssalCandidate, ShiftEfficiencies, HashMap<String, RoomId>)> =
        None;
    for mut candidate in abyssal_candidates {
        options.cancel.check()?;
        assign_rotating_anchors(
            &mut candidate.assignment,
            &scaffold.peak,
            active,
            &dirs.rotating_anchor_team,
        )?;
        clear_room(&mut candidate.assignment, "control");
        candidate.assignment.four_gold_active =
            shift_four_gold_active(blueprint, scaffold, &candidate.assignment);
        let mut aby_used = candidate.assignment.operator_names();
        let control_producer = candidate.control_producer.clone();
        assign_shift_control_and_aux(
            blueprint,
            instances,
            table,
            options,
            control_options,
            scaffold,
            halves,
            dirs,
            auxiliary_budget,
            index,
            active,
            &mut candidate.assignment,
            &mut aby_used,
            &[control_producer.as_str()],
        )?;
        let mut candidate_warmup_rooms = warmup_sticky_rooms.clone();
        align_warmup_rooms(
            blueprint,
            instances,
            &mut candidate.assignment,
            &mut candidate_warmup_rooms,
            &scaffold.originium_pair,
            &active_peak_rooms,
        );
        if !candidate
            .assignment
            .control_operators()
            .iter()
            .any(|operator| operator.name == candidate.control_producer)
        {
            continue;
        }
        let score_aby = evaluate_base_assignment_efficiencies_with_model_and_cancel(
            blueprint,
            &candidate.assignment,
            instances,
            table,
            hours,
            options.mood_model.as_deref(),
            &options.cancel,
        )?;
        let replace = best_abyssal.as_ref().is_none_or(|(_, best, _)| {
            score_aby.manufacture_efficiency > best.manufacture_efficiency
        });
        if replace {
            best_abyssal = Some((candidate, score_aby, candidate_warmup_rooms));
        }
    }
    abyssal_perf.finish();
    drop(abyssal_perf);
    let (assignment, scores, best_warmup_rooms) =
        if let Some((candidate, score_aby, candidate_warmup_rooms)) = best_abyssal {
            let alpha_beta: HashSet<String> = dirs
                .teams
                .iter()
                .filter(|team| matches!(team.label, TeamLabel::Alpha | TeamLabel::Beta))
                .flat_map(|team| team.operators.iter().cloned())
                .collect();
            if let Some(team) = dirs
                .teams
                .iter_mut()
                .find(|team| team.label == TeamLabel::Gamma)
            {
                let mut ops = team.operators.clone();
                ops.extend(candidate.gamma_ops.clone());
                ops.sort();
                ops.dedup();
                ops.retain(|name| !alpha_beta.contains(name));
                team.operators = ops;
            }
            (candidate.assignment, score_aby, candidate_warmup_rooms)
        } else {
            (base, score_base, base_warmup_rooms)
        };
    print_trade_rotation_debug("S2 final candidate", &assignment);
    *warmup_sticky_rooms = best_warmup_rooms;

    let weighted_trade = scores.try_weighted_trade_for_cycle(hours, cycle_hours)?;
    let weighted_manufacture = scores.try_weighted_manufacture_for_cycle(hours, cycle_hours)?;
    let weighted_power = scores.try_weighted_power_for_cycle(hours, cycle_hours)?;
    Ok(TeamShiftResult {
        index,
        plan_index: 0,
        duration_hours: hours,
        active_teams: active.to_vec(),
        resting_team: Some(resting),
        assignment,
        fiammetta: None,
        dorm_rest: None,
        drone: drone_action(blueprint, ShiftTransition::ReplaceRooms),
        transition: ShiftTransition::ReplaceRooms,
        efficiencies: scores,
        weighted_trade,
        weighted_manufacture,
        weighted_power,
    })
}

#[allow(clippy::too_many_arguments)]
fn assemble_abc_ordinary_shift(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    control_options: &AssignBaseOptions,
    scaffold: &AbcPeakScaffold,
    halves: &AbcHalvesState,
    dirs: &AbcTeamDirectories,
    auxiliary_budget: &AuxiliaryShiftBudget<'_>,
    warmup_sticky_rooms: &mut HashMap<String, RoomId>,
    index: usize,
    hours: f64,
    active: &[TeamLabel; 2],
    resting: TeamLabel,
    parts: &[&BaseAssignment; 2],
) -> Result<TeamShiftResult> {
    let mut assignment = scaffold.shared.clone();
    for part in parts {
        merge_rooms(&mut assignment, part);
    }
    print_trade_rotation_debug("S1/S3 merged before extras", &assignment);
    assign_rotating_anchors(
        &mut assignment,
        &scaffold.peak,
        active,
        &dirs.rotating_anchor_team,
    )?;
    clear_room(&mut assignment, "control");
    assignment.four_gold_active = shift_four_gold_active(blueprint, scaffold, &assignment);
    let mut s13_used = assignment.operator_names();
    assign_shift_control_and_aux(
        blueprint,
        instances,
        table,
        options,
        control_options,
        scaffold,
        halves,
        dirs,
        auxiliary_budget,
        index,
        active,
        &mut assignment,
        &mut s13_used,
        &[],
    )?;
    align_warmup_rooms(
        blueprint,
        instances,
        &mut assignment,
        warmup_sticky_rooms,
        &scaffold.originium_pair,
        &peak_active_rooms(active, halves),
    );
    Ok(TeamShiftResult {
        index,
        plan_index: 0,
        duration_hours: hours,
        active_teams: active.to_vec(),
        resting_team: Some(resting),
        assignment,
        fiammetta: None,
        dorm_rest: None,
        drone: drone_action(blueprint, ShiftTransition::ReplaceRooms),
        transition: ShiftTransition::ReplaceRooms,
        efficiencies: ShiftEfficiencies::default(),
        weighted_trade: Efficiency::ZERO,
        weighted_manufacture: Efficiency::ZERO,
        weighted_power: Efficiency::ZERO,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assemble_abc_shifts(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    abyssal_policy: AbyssalShortShiftPolicy,
    input_order_offset: Option<usize>,
    scaffold: &AbcPeakScaffold,
    halves: &AbcHalvesState,
    dirs: &mut AbcTeamDirectories,
) -> Result<Vec<TeamShiftResult>> {
    let operbox = &scaffold.admitted;
    let peak_plan = &scaffold.peak_plan;
    let cycle_hours: f64 = shift_hours.iter().sum();
    // 5) 组装 ABC 三态（每班满编）并评分。默认时长仍为 12/6/6；
    // 菲亚 profile 会先按 16/4/4 构造，再由 profile finalizer 展开第一态。
    //
    //    S2 深海链优先路径：预占猎手 → γ fill 绕开 → 补第3人；满足准入后优先于普通 S2，深海候选内部再按效率选优。
    let shift_specs: [(f64, [TeamLabel; 2], TeamLabel, [&BaseAssignment; 2]); 3] = [
        (
            shift_hours[0],
            [TeamLabel::Alpha, TeamLabel::Beta],
            TeamLabel::Gamma,
            [&halves.alpha, &halves.beta],
        ),
        (
            shift_hours[1],
            [TeamLabel::Beta, TeamLabel::Gamma],
            TeamLabel::Alpha,
            [&halves.beta, &halves.gamma_h1],
        ),
        (
            shift_hours[2],
            [TeamLabel::Gamma, TeamLabel::Alpha],
            TeamLabel::Beta,
            [&halves.gamma_h2, &halves.alpha],
        ),
    ];

    let mut shifts: Vec<TeamShiftResult> = Vec::with_capacity(3);
    let mut control_options = options.clone();
    control_options.skip_standalone_control = true;
    let mut warmup_sticky_rooms: HashMap<String, RoomId> = HashMap::new();
    let initial_mood = options.resolved_mood(&scaffold.mood_model)?;
    let mut rotation_mood = preview_auxiliary_mood_at_with_model(
        blueprint,
        operbox,
        instances,
        table,
        &[],
        0,
        initial_mood,
        Some(&scaffold.mood_model),
    )?;
    let auxiliary_bound: HashSet<_> = peak_plan
        .anchors
        .iter()
        .map(|anchor| anchor.operator.clone())
        .chain(
            peak_plan
                .active_dependencies
                .iter()
                .flat_map(|dependency| dependency.required.iter().cloned()),
        )
        .chain(
            halves
                .shift_binds
                .iter()
                .flat_map(|bind| bind.operators.iter().cloned()),
        )
        .collect();
    let mut chronological_specs: Vec<_> = shift_specs.into_iter().enumerate().collect();
    chronological_specs.sort_by_key(|(index, _)| (input_order_offset.unwrap_or(0) + index) % 3);
    for (position, (index, (hours, active, resting, parts))) in
        chronological_specs.into_iter().enumerate()
    {
        let shift_started = Instant::now();
        let shift_before = crate::profile::solver_perf_snapshot();
        let auxiliary_budget = AuxiliaryShiftBudget {
            blueprint,
            instances,
            table,
            model: &scaffold.mood_model,
            mood: &rotation_mood,
            hours,
            previous: &shifts,
            last_shift: position == 2,
            bound: &auxiliary_bound,
        };
        // Control candidates were admitted and frozen before entering the shift loop.
        control_options.mood = Some(initial_mood);
        control_options.shift_hours = hours;
        let shift = if index == 1 && abyssal_policy == AbyssalShortShiftPolicy::Opportunistic {
            assemble_abc_s2_abyssal_shift(
                blueprint,
                instances,
                table,
                options,
                &control_options,
                cycle_hours,
                scaffold,
                halves,
                dirs,
                &auxiliary_budget,
                &mut warmup_sticky_rooms,
                index,
                hours,
                &active,
                resting,
                &parts,
            )?
        } else {
            assemble_abc_ordinary_shift(
                blueprint,
                instances,
                table,
                options,
                &control_options,
                scaffold,
                halves,
                dirs,
                &auxiliary_budget,
                &mut warmup_sticky_rooms,
                index,
                hours,
                &active,
                resting,
                &parts,
            )?
        };
        shifts.push(shift);
        rotation_mood = preview_auxiliary_mood_at_with_model(
            blueprint,
            operbox,
            instances,
            table,
            &shifts,
            shifts.len(),
            initial_mood,
            Some(&scaffold.mood_model),
        )?;
        let shift_after = crate::profile::solver_perf_snapshot();
        crate::profile::emit_solver_stage(
            "rotation_abc",
            match index {
                0 => "shift_1",
                1 => "shift_2",
                _ => "shift_3",
            },
            "ok",
            shift_started.elapsed(),
            shift_before,
            shift_after,
        );
    }
    Ok(shifts)
}
