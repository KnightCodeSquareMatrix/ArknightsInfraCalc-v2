use std::collections::{HashMap, HashSet};

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    ActivatedSystem, AssignedOperator, AssignmentPlan, BaseBlueprint, FacilityKind, SlotFill,
};
use crate::mood::MoodModel;
use crate::operbox::OperBox;
use crate::search::control_efficiency_fill_sort_weight;
use crate::skill_table::SkillTable;

use super::super::rotation_types::{FacilityHalf, TeamLabel, TeamRotationReport};
use super::*;

pub(super) fn abc_control_work_hours(team: TeamLabel, shift_hours: [f64; 3]) -> f64 {
    match team {
        TeamLabel::Alpha => shift_hours[0] + shift_hours[2],
        TeamLabel::Beta => shift_hours[0] + shift_hours[1],
        TeamLabel::Gamma => shift_hours[1] + shift_hours[2],
    }
}

/// Freeze optional ABC control candidates with one-person, full-control mood
/// admission before the shift loop. Required policy members remain governed by
/// Plan admission; final cycle diagnostics never rebuild these cohorts.
pub(super) fn freeze_abc_control_roster(
    team_ctrl: &mut HashMap<TeamLabel, Vec<String>>,
    pool: &crate::pool::ControlPool,
    shift_hours: [f64; 3],
    initial_mood: f64,
    model: &MoodModel,
    protected: &HashSet<String>,
) -> crate::error::Result<()> {
    for (team, names) in team_ctrl.iter_mut() {
        let work_hours = abc_control_work_hours(*team, shift_hours);
        let mut kept = Vec::with_capacity(names.len());
        for name in names.drain(..) {
            if protected.contains(&name) {
                kept.push(name);
                continue;
            }
            let Some(entry) = pool.entry(&name) else {
                kept.push(name);
                continue;
            };
            if crate::mood::control_roster_fits(
                model,
                &entry.name,
                entry.progress.elite,
                initial_mood,
                work_hours,
            )? {
                kept.push(name);
            }
        }
        *names = kept;
    }
    Ok(())
}

// ── 中枢队伍归属 ──

/// 从编排计划中提取体系绑定的实际中枢干员名。
pub(super) fn system_control_operators(
    plan: &AssignmentPlan,
    peak_ctrl: &HashSet<String>,
) -> HashSet<String> {
    fixed_plan_control_members(plan)
        .filter(|(_, name)| peak_ctrl.contains(*name))
        .map(|(_, name)| name.to_string())
        .collect()
}

pub(super) fn fixed_plan_control_members(
    plan: &AssignmentPlan,
) -> impl Iterator<Item = (&str, &str)> {
    plan.anchors
        .iter()
        .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
        .map(|anchor| (anchor.system_id.as_str(), anchor.operator.as_str()))
}

/// 判断体系的控制中枢干员应归属哪个队伍（基于生产 slot 所在半区）。
/// H1 → Alpha, H2 → Beta；纯中枢体系（无生产 slot）返回 None。
pub(super) fn system_control_team(sys: &ActivatedSystem, h1: &FacilityHalf) -> Option<TeamLabel> {
    for slot in &sys.slots {
        let (facility, room_id) = match slot {
            SlotFill::Fixed {
                facility, room_id, ..
            }
            | SlotFill::PickOne {
                facility, room_id, ..
            } => (facility, room_id.as_ref()),
            SlotFill::OptionalFixed { .. } => continue,
        };
        let Some(rid) = room_id else {
            continue;
        };
        if !matches!(facility, FacilityKind::TradePost | FacilityKind::Factory) {
            continue;
        }
        if h1.contains(rid) {
            return Some(TeamLabel::Alpha);
        }
        return Some(TeamLabel::Beta);
    }
    None
}

/// 按"体系归属 + 散件均分"规则将 peak 中枢干员分入 α/β/γ 三队。
///
/// - 体系绑定干员：跟随其生产体系所在半区（H1→α, H2→β；纯中枢体系默认归 α）
/// - 补位散件：按人数最少优先轮询分入三队
pub(super) fn build_team_control_map(
    peak_ctrl: &[String],
    plan: &AssignmentPlan,
    h1: &FacilityHalf,
) -> HashMap<TeamLabel, Vec<String>> {
    let peak_set: HashSet<String> = peak_ctrl.iter().cloned().collect();
    let system_names = system_control_operators(plan, &peak_set);
    let mut team_map: HashMap<TeamLabel, Vec<String>> = HashMap::new();

    // Step 1: 体系实际落位的中枢干员归属到对应队伍。
    for (system_id, name) in fixed_plan_control_members(plan) {
        let team = plan
            .activated
            .iter()
            .find(|system| system.system_id == system_id)
            .and_then(|system| system_control_team(system, h1))
            .unwrap_or(TeamLabel::Alpha);
        if peak_set.contains(name)
            && !team_map
                .values()
                .any(|members| members.iter().any(|member| member == name))
        {
            team_map.entry(team).or_default().push(name.to_string());
        }
    }

    // Step 2: 散件（非体系绑定）按人数最少优先轮询分入三队
    let filler: Vec<String> = peak_ctrl
        .iter()
        .filter(|n| !system_names.contains(*n))
        .cloned()
        .collect();
    let teams = [TeamLabel::Alpha, TeamLabel::Beta, TeamLabel::Gamma];
    for name in filler {
        let t = teams
            .iter()
            .min_by_key(|t| team_map.get(t).map(|v| v.len()).unwrap_or(0))
            .copied()
            .unwrap();
        team_map.entry(t).or_default().push(name);
    }

    team_map
}

pub(super) fn automatically_excluded_control_names(
    pool: &crate::pool::ControlPool,
    table: &SkillTable,
) -> Result<HashSet<String>> {
    pool.entries
        .iter()
        .map(|entry| {
            crate::response_dependency::control_buff_is_automatically_excluded(
                table,
                entry.buff_ids.iter().map(String::as_str),
            )
            .map(|excluded| excluded.then(|| entry.name.clone()))
        })
        .collect::<Result<Vec<_>>>()
        .map(|names| names.into_iter().flatten().collect())
}

pub(super) fn control_entry_trade_inject(entry: &crate::pool::ControlPoolEntry) -> bool {
    entry
        .buff_ids
        .iter()
        .any(|bid| bid.starts_with("control_tra_spd") || bid == "control_token_tra_spd[000]")
}

pub(super) fn control_entry_manu_inject(entry: &crate::pool::ControlPoolEntry) -> bool {
    entry.buff_ids.iter().any(|bid| {
        bid.starts_with("control_prod_spd")
            || bid.starts_with("control_token_prod_spd")
            || bid == "control_bd_spd[000]"
            || bid == "control_prod_tra_spd[000]"
    })
}

pub(super) fn team_control_class_count(
    team_ctrl: &HashMap<TeamLabel, Vec<String>>,
    entry_by_name: &HashMap<String, crate::pool::ControlPoolEntry>,
    team: TeamLabel,
    class: fn(&crate::pool::ControlPoolEntry) -> bool,
) -> usize {
    team_ctrl
        .get(&team)
        .into_iter()
        .flatten()
        .filter(|name| entry_by_name.get(*name).is_some_and(class))
        .count()
}

pub(super) fn pick_control_plugin_team(
    entry: &crate::pool::ControlPoolEntry,
    team_ctrl: &HashMap<TeamLabel, Vec<String>>,
    entry_by_name: &HashMap<String, crate::pool::ControlPoolEntry>,
) -> TeamLabel {
    let class = if control_entry_manu_inject(entry) {
        Some(control_entry_manu_inject as fn(&crate::pool::ControlPoolEntry) -> bool)
    } else if control_entry_trade_inject(entry) {
        Some(control_entry_trade_inject as fn(&crate::pool::ControlPoolEntry) -> bool)
    } else {
        None
    };
    TeamLabel::ALL
        .iter()
        .min_by_key(|team| {
            let class_count = class
                .map(|c| team_control_class_count(team_ctrl, entry_by_name, **team, c))
                .unwrap_or(0);
            let total_count = team_ctrl.get(team).map(|v| v.len()).unwrap_or(0);
            (class_count, total_count)
        })
        .copied()
        .unwrap()
}

pub(super) fn balance_control_plugin_class(
    team_ctrl: &mut HashMap<TeamLabel, Vec<String>>,
    entry_by_name: &HashMap<String, crate::pool::ControlPoolEntry>,
    protected: &HashSet<String>,
    class: fn(&crate::pool::ControlPoolEntry) -> bool,
) {
    loop {
        let uncovered: Vec<_> = TeamLabel::ALL
            .into_iter()
            .filter(|team| team_control_class_count(team_ctrl, entry_by_name, *team, class) == 0)
            .collect();
        if uncovered.is_empty() {
            break;
        }
        let Some(from_team) = TeamLabel::ALL
            .into_iter()
            .filter(|team| team_control_class_count(team_ctrl, entry_by_name, *team, class) > 1)
            .filter(|team| {
                team_ctrl.get(team).into_iter().flatten().any(|name| {
                    !protected.contains(name) && entry_by_name.get(name).is_some_and(class)
                })
            })
            .max_by_key(|team| {
                (
                    team_control_class_count(team_ctrl, entry_by_name, *team, class),
                    team_ctrl.get(team).map(|names| names.len()).unwrap_or(0),
                )
            })
        else {
            break;
        };
        let to_team = *uncovered
            .iter()
            .min_by_key(|team| team_ctrl.get(team).map(|names| names.len()).unwrap_or(0))
            .unwrap();
        let Some(move_idx) = team_ctrl.get(&from_team).and_then(|names| {
            names
                .iter()
                .enumerate()
                .filter(|(_, name)| {
                    !protected.contains(*name) && entry_by_name.get(*name).is_some_and(class)
                })
                .max_by(|(_, a), (_, b)| {
                    let aw = entry_by_name
                        .get(*a)
                        .map(control_efficiency_fill_sort_weight)
                        .unwrap_or(0.0);
                    let bw = entry_by_name
                        .get(*b)
                        .map(control_efficiency_fill_sort_weight)
                        .unwrap_or(0.0);
                    aw.partial_cmp(&bw)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.cmp(a))
                })
                .map(|(idx, _)| idx)
        }) else {
            break;
        };
        let moved = team_ctrl.get_mut(&from_team).unwrap().remove(move_idx);
        team_ctrl.entry(to_team).or_default().push(moved);
    }
}

pub(super) fn normalize_control_team_membership(
    team_ctrl: &mut HashMap<TeamLabel, Vec<String>>,
    production_team_by_name: &HashMap<String, TeamLabel>,
) {
    let mut chosen: HashMap<String, TeamLabel> = HashMap::new();
    for team in TeamLabel::ALL {
        for name in team_ctrl.get(&team).into_iter().flatten() {
            let target = production_team_by_name.get(name).copied().unwrap_or(team);
            chosen.entry(name.clone()).or_insert(target);
        }
    }
    for names in team_ctrl.values_mut() {
        names.clear();
    }
    for (name, team) in chosen {
        team_ctrl.entry(team).or_default().push(name);
    }
}

pub(super) fn collect_recycle_rotation_issues(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
) -> Result<Vec<RotationIssue>> {
    let mut issues = Vec::new();
    macro_rules! check {
        ($rule:literal, $body:block) => {
            match (|| -> Result<()> {
                $body;
                Ok(())
            })() {
                Ok(()) => {}
                Err(
                    error @ (Error::Cancelled
                    | Error::Io(_)
                    | Error::Json(_)
                    | Error::Csv(_)
                    | Error::Unsupported(_)),
                ) => return Err(error),
                Err(error) => {
                    issues.push(RotationIssue {
                        rule: $rule,
                        message: error.to_string(),
                    });
                }
            }
        };
    }
    let rooms: Vec<_> = blueprint.rooms_of(FacilityKind::Recycle);
    if rooms.is_empty() {
        return Ok(issues);
    }
    for shift in &report.shifts {
        for room in &rooms {
            let operators = shift.assignment.operators_in(&room.id);
            let over_capacity = operators.len() > room.operator_capacity();
            check!("recycle_capacity", {
                if over_capacity {
                    return Err(Error::msg(format!(
                        "assert-invariants recycle_capacity failed in shift {} room {}",
                        shift.index + 1,
                        room.id.0
                    )));
                }
            });
            check!("recycle_admission", {
                let plan = report
                    .assignment_plans
                    .get(shift.plan_index)
                    .ok_or_else(|| {
                        Error::msg("assert-invariants recycle_admission failed: missing Plan")
                    })?;
                for operator in operators {
                    if operbox.progress_of(&operator.name).is_none_or(|progress| {
                        AssignedOperator::from_progress(&operator.name, progress).tier()
                            != operator.tier()
                            || progress.elite != operator.elite
                            || progress.level != operator.level
                            || progress.rarity != operator.rarity
                    }) || plan.excluded_operators.contains(&operator.name)
                    {
                        return Err(Error::msg(format!(
                            "assert-invariants recycle_admission failed in shift {} for {}",
                            shift.index + 1,
                            operator.name
                        )));
                    }
                }
            });
            check!("recycle_team", {
                for operator in operators {
                    let teams: Vec<_> = report
                        .teams
                        .iter()
                        .filter(|team| team.operators.contains(&operator.name))
                        .map(|team| team.label)
                        .collect();
                    if teams.len() != 1
                        || !shift.active_teams.contains(&teams[0])
                        || !report
                            .shifts
                            .iter()
                            .any(|other| !other.active_teams.contains(&teams[0]))
                    {
                        return Err(Error::msg(format!(
                            "assert-invariants recycle_team_membership failed in shift {} for {}",
                            shift.index + 1,
                            operator.name
                        )));
                    }
                }
            });
            let mut skilled_candidates = Vec::new();
            if let Some(plan) = report.assignment_plans.get(shift.plan_index) {
                let support_names: HashSet<_> = plan
                    .anchors
                    .iter()
                    .filter(|anchor| {
                        anchor.proactive_support && anchor.facility == FacilityKind::Recycle
                    })
                    .filter(|anchor| anchor.room_id.as_ref() == Some(&room.id))
                    .filter(|anchor| operators.iter().any(|op| op.name == anchor.operator))
                    .map(|anchor| anchor.operator.as_str())
                    .collect();
                if !support_names.is_empty() {
                    let mut protected = HashSet::new();
                    for owner in &report.assignment_plans {
                        protected.extend(owner.excluded_operators.iter().map(String::as_str));
                        protected
                            .extend(owner.anchors.iter().map(|anchor| anchor.operator.as_str()));
                        protected.extend(
                            owner
                                .rotation_reserves
                                .iter()
                                .flat_map(|reserve| reserve.operators.iter().map(String::as_str)),
                        );
                    }
                    protected.extend(
                        report
                            .runtime_shift_binds
                            .iter()
                            .flat_map(|bind| bind.operators.iter().map(String::as_str)),
                    );
                    for state in &report.shifts {
                        if let Some(rest) = &state.dorm_rest {
                            protected.extend(dorm_rest_members(rest));
                        }
                    }
                    let occupied = shift.assignment.occupied_operator_names();
                    for (name, progress) in &operbox.owned {
                        if occupied.contains(name) || protected.contains(name.as_str()) {
                            continue;
                        }
                        let teams: Vec<_> = report
                            .teams
                            .iter()
                            .filter(|team| team.operators.contains(name))
                            .collect();
                        if teams
                            .iter()
                            .any(|team| !shift.active_teams.contains(&team.label))
                        {
                            continue;
                        }
                        let candidate = AssignedOperator::from_progress(name, *progress);
                        if !crate::recycle::recycle_skill_efficiency(instances, table, &candidate)?
                            .is_zero()
                        {
                            skilled_candidates.push(candidate);
                        }
                    }
                }
            }
            check!("recycle_support_priority", {
                let plan = report
                    .assignment_plans
                    .get(shift.plan_index)
                    .ok_or_else(|| Error::msg("recycle_support_priority: missing Plan"))?;
                let support_names: HashSet<_> = plan
                    .anchors
                    .iter()
                    .filter(|anchor| {
                        anchor.proactive_support && anchor.facility == FacilityKind::Recycle
                    })
                    .filter(|anchor| anchor.room_id.as_ref() == Some(&room.id))
                    .filter(|anchor| operators.iter().any(|op| op.name == anchor.operator))
                    .map(|anchor| anchor.operator.as_str())
                    .collect();
                if support_names.is_empty() {
                    return Ok(());
                }
                // 核对真实可用技能人能否替换一名已选无回收技能支持者；不重新选人或修 assignment。
                for candidate in &skilled_candidates {
                    for support in &support_names {
                        let mut trial = shift.assignment.clone();
                        let mut members = operators
                            .iter()
                            .filter(|op| op.name != *support)
                            .cloned()
                            .collect::<Vec<_>>();
                        members.push(candidate.clone());
                        trial.set_room(room.id.clone(), members);
                        if crate::layout::plan_admits_workplace_candidate(
                            blueprint, plan, &trial, room, candidate, instances, table,
                        ) {
                            return Err(Error::msg(format!(
                                "recycle_support_priority: shift {} support {} occupies an available skilled seat for {}",
                                shift.index + 1, support, candidate.name
                            )));
                        }
                    }
                }
            });
            let mut verified_unlock_mismatch = false;
            for operator in operators {
                let progress = crate::roster::OperatorProgress::new(
                    operator.elite,
                    operator.level,
                    operator.rarity,
                );
                let has_verified_upgrade = [
                    crate::tier::PromotionTier::Tier0,
                    crate::tier::PromotionTier::TierUp,
                ]
                .into_iter()
                .filter_map(|tier| instances.get(&operator.name, tier))
                .filter_map(|instance| instance.facilities.get("recycle"))
                .flat_map(|binding| binding.buff_ids.iter())
                .any(|buff| {
                    matches!(
                        buff.as_str(),
                        "recycle_spd&cost[001]" | "recycle_spd&cost[011]"
                    )
                });
                if has_verified_upgrade {
                    // 上游固定 buff 的真实 E2 门槛，独立于实例 min_elite 配置。
                    let expected_buff = if operator.elite >= 2 {
                        "recycle_spd&cost[011]"
                    } else {
                        "recycle_spd&cost[001]"
                    };
                    let actual = instances.resolve_recycle_buff_ids(&operator.name, progress);
                    let expected_efficiency = if operator.elite >= 2 { 0.30 } else { 0.20 };
                    let actual_efficiency =
                        crate::recycle::recycle_skill_efficiency(instances, table, operator)?;
                    if actual != [expected_buff]
                        || actual_efficiency != Efficiency::from_decimal(expected_efficiency)
                    {
                        verified_unlock_mismatch = true;
                    }
                }
            }
            if over_capacity {
                for operator in operators {
                    crate::recycle::recycle_skill_efficiency(instances, table, operator)?;
                }
                check!("recycle_efficiency", {
                    if verified_unlock_mismatch {
                        return Err(Error::msg(
                            "recycle_skill_unlock: verified E2 upgrade mismatch",
                        ));
                    }
                });
            } else {
                let expected =
                    crate::recycle::evaluate_recycle(room.level, operators, instances, table)?;
                check!("recycle_efficiency", {
                    if verified_unlock_mismatch {
                        return Err(Error::msg(
                            "recycle_skill_unlock: verified E2 upgrade mismatch",
                        ));
                    }
                    let lines: Vec<_> = shift
                        .efficiencies
                        .room_lines
                        .iter()
                        .filter(|line| line.room_id == room.id.0)
                        .collect();
                    if lines.len() != 1
                        || lines[0].operator_count != operators.len()
                        || lines[0].base_efficiency != expected.base_efficiency
                        || lines[0].operator_efficiency != expected.operator_efficiency
                        || lines[0].total_efficiency != expected.total_efficiency
                    {
                        return Err(Error::msg(format!(
                            "assert-invariants recycle_efficiency failed in shift {} room {}",
                            shift.index + 1,
                            room.id.0
                        )));
                    }
                });
            }
        }
    }
    Ok(issues)
}

pub(super) fn move_control_operator_to_team(
    team_ctrl: &mut HashMap<TeamLabel, Vec<String>>,
    operator: &str,
    team: TeamLabel,
) {
    for names in team_ctrl.values_mut() {
        names.retain(|name| name != operator);
    }
    team_ctrl
        .entry(team)
        .or_default()
        .push(operator.to_string());
}

// ── 中枢队伍归属结束 ──
