use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::{AssignBaseOptions, BaseBlueprint, FacilityKind};
use crate::search::control_efficiency_fill_sort_weight;
use crate::skill_table::SkillTable;

use super::super::control_rotation::ControlRotationClosure;
use super::super::rotation_types::{TeamAssignment, TeamLabel};
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn partition_abc_control_and_auxiliary_teams(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    abyssal_policy: AbyssalShortShiftPolicy,
    scaffold: &AbcPeakScaffold,
    halves: &AbcHalvesState,
) -> Result<AbcTeamDirectories> {
    let operbox = &scaffold.admitted;
    let peak = &scaffold.peak;
    let peak_plan = &scaffold.peak_plan;
    let shared = &scaffold.shared;
    let shift_binds = &halves.shift_binds;

    // 中枢每班独立分配：体系绑定干员跟随生产队同上同下，散件均分三队，
    // 每班仅允许活跃两队的中枢干员入池（保证每人休息一班）。
    let peak_ctrl: Vec<String> = peak
        .control_operators()
        .iter()
        .map(|o| o.name.clone())
        .collect();
    let peak_ctrl_set: HashSet<String> = peak_ctrl.iter().cloned().collect();
    let mut system_ctrl_names = system_control_operators(peak_plan, &peak_ctrl_set);
    system_ctrl_names.extend(
        shift_binds
            .iter()
            .flat_map(|bind| &bind.operators)
            .filter(|name| peak_ctrl.contains(name))
            .cloned(),
    );
    let mut team_ctrl = build_team_control_map(&peak_ctrl, peak_plan, &halves.h1);
    let mut production_team_by_name: HashMap<String, TeamLabel> = HashMap::new();
    for name in operators_of(&halves.alpha) {
        production_team_by_name
            .entry(name)
            .or_insert(TeamLabel::Alpha);
    }
    for name in operators_of(&halves.beta) {
        production_team_by_name
            .entry(name)
            .or_insert(TeamLabel::Beta);
    }
    for name in operators_of(&halves.gamma_h1)
        .into_iter()
        .chain(operators_of(&halves.gamma_h2))
    {
        production_team_by_name
            .entry(name)
            .or_insert(TeamLabel::Gamma);
    }
    let entry_by_name: HashMap<String, crate::pool::ControlPoolEntry> = halves
        .control_pool
        .entries
        .iter()
        .map(|entry| (entry.name.clone(), entry.clone()))
        .collect();
    // 深海猎手是 S2 短班的制造候选，不能作为中枢目录的 filler 被分进某个常驻队：
    // 否则 S2 恰是该队的休息班，猎手上岗会与休息队约束冲突。
    let abyssal_hunters: HashSet<String> =
        if abyssal_policy == AbyssalShortShiftPolicy::Opportunistic {
            owned_abyssal_hunters(operbox, instances, &halves.used_ab)
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
    let mut plugin_entries: Vec<_> = halves
        .control_pool
        .entries
        .iter()
        .filter(|entry| !team_ctrl.values().any(|names| names.contains(&entry.name)))
        .filter(|entry| !abyssal_hunters.contains(&entry.name))
        .filter(|entry| !production_team_by_name.contains_key(&entry.name))
        .filter(|entry| !halves.automatically_excluded_control.contains(&entry.name))
        .filter(|entry| !scaffold.scaffold_used.contains(&entry.name))
        .filter(|entry| !halves.bound_office_names.contains(&entry.name))
        .filter(|entry| !scaffold.rotating_anchor_names.contains(&entry.name))
        .filter(|entry| !scaffold.rotating_meeting_names.contains(&entry.name))
        .filter(|entry| !peak_plan.control_exclusions.contains(&entry.name))
        .filter(|entry| {
            peak_plan.perception_deferred_eligible
                || !crate::layout::deferred_support::is_perception_consumer_operator(&entry.name)
                || peak_plan.has_anchor(&entry.name)
        })
        .collect();
    plugin_entries.sort_by(|a, b| {
        control_efficiency_fill_sort_weight(b)
            .partial_cmp(&control_efficiency_fill_sort_weight(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    for entry in plugin_entries {
        if team_ctrl.values().any(|names| names.contains(&entry.name)) {
            continue;
        }
        let team = production_team_by_name
            .get(&entry.name)
            .copied()
            .unwrap_or_else(|| pick_control_plugin_team(entry, &team_ctrl, &entry_by_name));
        team_ctrl.entry(team).or_default().push(entry.name.clone());
    }
    balance_control_plugin_class(
        &mut team_ctrl,
        &entry_by_name,
        &system_ctrl_names,
        control_entry_trade_inject,
    );
    balance_control_plugin_class(
        &mut team_ctrl,
        &entry_by_name,
        &system_ctrl_names,
        control_entry_manu_inject,
    );
    normalize_control_team_membership(&mut team_ctrl, &production_team_by_name);
    // 跨设施 shift bind 是最终归属约束，不能被中枢均衡策略再次拆开。
    for bind in shift_binds {
        let Some(team) = bind
            .operators
            .iter()
            .find_map(|name| production_team_by_name.get(name).copied())
            .or_else(|| {
                bind.operators.iter().find_map(|name| {
                    team_ctrl.iter().find_map(|(team, names)| {
                        names.iter().any(|member| member == name).then_some(*team)
                    })
                })
            })
        else {
            continue;
        };
        for name in &bind.operators {
            if peak_ctrl.contains(name) {
                move_control_operator_to_team(&mut team_ctrl, name, team);
            }
        }
    }
    for names in team_ctrl.values_mut() {
        names.sort();
        names.dedup();
    }
    let mut rotation_team_by_name = production_team_by_name.clone();
    for team in TeamLabel::ALL {
        for name in team_ctrl.get(&team).into_iter().flatten() {
            rotation_team_by_name.entry(name.clone()).or_insert(team);
        }
    }
    let bound_office_team = rotating_team_for_names(
        shift_binds,
        &halves.bound_office_names,
        &rotation_team_by_name,
        &shift_hours,
    );
    let rotating_anchor_team = rotating_team_for_names(
        shift_binds,
        &scaffold.rotating_anchor_names,
        &rotation_team_by_name,
        &shift_hours,
    );
    let rotating_meeting_team = rotating_team_for_names(
        shift_binds,
        &scaffold.rotating_meeting_names,
        &rotation_team_by_name,
        &shift_hours,
    );
    let mut office_plan_excluded: HashSet<String> =
        peak_plan.excluded_operators.iter().cloned().collect();
    if !peak_plan.perception_deferred_eligible {
        for name in crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS {
            if !peak_plan.has_anchor(name) {
                office_plan_excluded.insert((*name).to_string());
            }
        }
    }
    let initial_mood = options.resolved_mood(&scaffold.mood_model)?;
    let auxiliary_operbox = operbox.with_auxiliary_shift_admission();
    let mut office_ranked_pool = office_candidates(
        blueprint,
        &auxiliary_operbox,
        instances,
        table,
        &halves.layout,
        initial_mood,
        shift_hours[0],
        &office_plan_excluded,
    );
    let mut reserved: HashSet<String> = operators_of(&halves.alpha)
        .into_iter()
        .chain(operators_of(&halves.beta))
        .chain(operators_of(&halves.gamma_h1))
        .chain(operators_of(&halves.gamma_h2))
        .chain(system_ctrl_names.iter().cloned())
        .chain(operators_of(shared))
        .chain(halves.bound_office_names.iter().cloned())
        .chain(scaffold.rotating_anchor_names.iter().cloned())
        .collect();
    let meeting_pool = meeting_candidates(
        &auxiliary_operbox,
        &halves.layout,
        &peak_plan.excluded_operators.iter().cloned().collect(),
        scaffold.mood_model.mood_cap,
    );
    reserved.extend(rotating_meeting_team.keys().cloned());
    // 回收站队伍归属与会客室同一时点冻结：在中枢目录建立之前，
    // 且排除已预留给生产、中枢、办公室、会客室的成员。
    let mut recycle_excluded: HashSet<String> =
        peak_plan.excluded_operators.iter().cloned().collect();
    recycle_excluded.extend(bound_control_operators(blueprint, peak, shift_binds));
    recycle_excluded.extend(system_ctrl_names.iter().cloned());
    recycle_excluded.extend(reserved.iter().cloned());
    let (recycle_skill_pool, _) = if blueprint.count_facility(FacilityKind::Recycle) > 0 {
        recycle_candidates(operbox, instances, table, &recycle_excluded)?
    } else {
        (Vec::new(), Vec::new())
    };
    let mut rotating_recycle_team: HashMap<String, TeamLabel> = HashMap::new();
    complete_rotating_recycle_teams(blueprint, &mut rotating_recycle_team, &recycle_skill_pool);
    reserved.extend(rotating_recycle_team.keys().cloned());
    // Candidate directories do not reserve physical jobs. Actual bound and
    // rotating meeting roles are frozen before the control directory is built.
    for names in team_ctrl.values_mut() {
        names.retain(|name| {
            !rotating_meeting_team.contains_key(name) && !rotating_recycle_team.contains_key(name)
        });
    }
    let mut work_teams = production_team_by_name;
    work_teams.extend(
        bound_office_team
            .iter()
            .map(|(name, team)| (name.clone(), *team)),
    );
    work_teams.extend(
        rotating_anchor_team
            .iter()
            .map(|(name, team)| (name.clone(), *team)),
    );
    work_teams.extend(
        rotating_meeting_team
            .iter()
            .map(|(name, team)| (name.clone(), *team)),
    );
    work_teams.extend(
        rotating_recycle_team
            .iter()
            .map(|(name, team)| (name.clone(), *team)),
    );
    let branch_producer = (abyssal_policy == AbyssalShortShiftPolicy::Opportunistic)
        .then(|| abyssal_control_producer(operbox, instances, &halves.used_ab))
        .flatten()
        .filter(|name| !work_teams.contains_key(name) && !scaffold.shared_names.contains(name));
    if let Some(producer) = &branch_producer {
        for names in team_ctrl.values_mut() {
            names.retain(|name| name != producer);
        }
    }
    let mut protected_control_names = system_ctrl_names.clone();
    protected_control_names.extend(shared.control_operators().into_iter().map(|op| op.name));
    protected_control_names.extend(
        peak_plan
            .control_candidate_requirements
            .iter()
            .flat_map(|requirement| requirement.candidates.iter().cloned()),
    );
    protected_control_names.extend(
        peak_plan
            .anchors
            .iter()
            .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
            .map(|anchor| anchor.operator.clone()),
    );
    freeze_abc_control_roster(
        &mut team_ctrl,
        &halves.control_pool,
        shift_hours,
        initial_mood,
        &scaffold.mood_model,
        &protected_control_names,
    )?;
    let control_closure = Arc::new(ControlRotationClosure::new(
        blueprint,
        &halves.control_pool,
        peak_plan,
        peak,
        shared,
        &team_ctrl,
        &work_teams,
        &system_ctrl_names,
        branch_producer.as_deref(),
        shift_binds,
        table,
    )?);
    for names in team_ctrl.values_mut() {
        names.clear();
    }
    for entry in &halves.control_pool.entries {
        if let Some(team) = control_closure.team_of(&entry.name) {
            team_ctrl.entry(team).or_default().push(entry.name.clone());
        }
    }
    office_ranked_pool.retain(|candidate| {
        (!reserved.contains(&candidate.name)
            && !rotating_meeting_team.contains_key(&candidate.name)
            && !rotating_recycle_team.contains_key(&candidate.name))
            || halves.bound_office_names.contains(&candidate.name)
    });

    // 队伍花名册（cohort）。生产干员 + 中枢归队干员共同构成轮休队伍。
    let mut alpha_ops = operators_of(&halves.alpha);
    alpha_ops.extend(
        team_ctrl
            .get(&TeamLabel::Alpha)
            .cloned()
            .unwrap_or_default(),
    );
    alpha_ops.sort();
    alpha_ops.dedup();

    let mut beta_ops = operators_of(&halves.beta);
    beta_ops.extend(team_ctrl.get(&TeamLabel::Beta).cloned().unwrap_or_default());
    beta_ops.sort();
    beta_ops.dedup();

    let mut gamma_ops: Vec<String> = operators_of(&halves.gamma_h1);
    gamma_ops.extend(operators_of(&halves.gamma_h2));
    gamma_ops.extend(
        team_ctrl
            .get(&TeamLabel::Gamma)
            .cloned()
            .unwrap_or_default(),
    );
    gamma_ops.sort();
    gamma_ops.dedup();
    for (name, team) in bound_office_team
        .iter()
        .chain(&rotating_anchor_team)
        .chain(&rotating_meeting_team)
        .chain(&rotating_recycle_team)
    {
        match team {
            TeamLabel::Alpha => alpha_ops.push(name.clone()),
            TeamLabel::Beta => beta_ops.push(name.clone()),
            TeamLabel::Gamma => gamma_ops.push(name.clone()),
        }
    }
    alpha_ops.sort();
    alpha_ops.dedup();
    beta_ops.sort();
    beta_ops.dedup();
    gamma_ops.sort();
    gamma_ops.dedup();

    let teams = vec![
        TeamAssignment {
            label: TeamLabel::Alpha,
            operators: alpha_ops,
        },
        TeamAssignment {
            label: TeamLabel::Beta,
            operators: beta_ops,
        },
        TeamAssignment {
            label: TeamLabel::Gamma,
            operators: gamma_ops,
        },
    ];

    Ok(AbcTeamDirectories {
        bound_office_team,
        rotating_anchor_team,
        rotating_meeting_team,
        rotating_recycle_team,
        office_ranked_pool,
        meeting_pool,
        recycle_skill_pool,
        reserved,
        branch_producer,
        control_closure,
        teams,
    })
}
