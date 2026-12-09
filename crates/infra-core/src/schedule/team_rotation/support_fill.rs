use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::deferred_support::{four_gold_meeting_durin_budget, is_durin};
use crate::layout::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext, RoomId,
    RoomProduct,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::rotation_types::{
    DroneAction, RuntimeShiftBind, ShiftTransition, TeamLabel, TeamShiftResult,
};
use super::*;

/// 返回班次的无人机目标：首个实际产品为赤金的制造房；菲亚-only 班次或
/// 无赤金制造房时返回 `None`（export 必须输出 `enable: false`）。
pub fn drone_action(blueprint: &BaseBlueprint, transition: ShiftTransition) -> Option<DroneAction> {
    if transition == ShiftTransition::FiammettaOnly {
        return None;
    }
    blueprint
        .rooms
        .iter()
        .find(|room| {
            room.kind == FacilityKind::Factory
                && matches!(
                    room.product.as_ref(),
                    Some(RoomProduct::Factory {
                        recipe: crate::types::RecipeKind::Gold
                    })
                )
        })
        .map(|room| DroneAction {
            room_id: room.id.clone(),
            order: "pre",
        })
}

pub(super) fn rotation_shortfall_warnings(
    blueprint: &BaseBlueprint,
    shifts: &[TeamShiftResult],
) -> Vec<String> {
    let mut warnings = Vec::new();
    for shift in shifts {
        for room in &blueprint.rooms {
            if matches!(
                room.kind,
                FacilityKind::Dormitory | FacilityKind::TrainingRoom | FacilityKind::Workshop
            ) {
                continue;
            }
            let actual = shift.assignment.operators_in(&room.id).len();
            let capacity = room.operator_capacity();
            if actual < capacity {
                let label = match room.kind {
                    FacilityKind::Office => "办公室",
                    FacilityKind::MeetingRoom => "会客室",
                    FacilityKind::Factory => "制造站",
                    FacilityKind::TradePost => "贸易站",
                    FacilityKind::PowerPlant => "发电站",
                    FacilityKind::ControlCenter => "控制中枢",
                    FacilityKind::Recycle => "回收站",
                    _ => continue,
                };
                warnings.push(format!(
                    "shift {} {label} {} 缺 {} 名",
                    shift.index + 1,
                    room.id.0,
                    capacity - actual
                ));
            }
        }
    }
    warnings
}

pub(super) fn bound_office_operators(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
    binds: &[RuntimeShiftBind],
) -> HashSet<String> {
    binds
        .iter()
        .flat_map(|bind| &bind.operators)
        .filter(|name| {
            peak.iter_rooms().any(|room| {
                blueprint
                    .room(&room.room_id)
                    .is_some_and(|bp| bp.kind == FacilityKind::Office)
                    && room.operators.iter().any(|op| op.name == **name)
            })
        })
        .cloned()
        .collect()
}

pub(super) fn peak_office_operators(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
) -> HashSet<String> {
    peak.rooms_of_kind(blueprint, FacilityKind::Office)
        .flat_map(|room| room.operators.iter().map(|operator| operator.name.clone()))
        .collect()
}

/// exact bind 中已经实际落在 peak 中枢的成员属于其生产 cohort；γ 生产搜索必须
/// 预留这些名字，避免后续中枢重建再次放入同一干员。
pub(super) fn bound_control_operators(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
    binds: &[RuntimeShiftBind],
) -> HashSet<String> {
    binds
        .iter()
        .flat_map(|bind| &bind.operators)
        .filter(|name| {
            peak.iter_rooms().any(|room| {
                blueprint
                    .room(&room.room_id)
                    .is_some_and(|room| room.kind == FacilityKind::ControlCenter)
                    && room
                        .operators
                        .iter()
                        .any(|operator| operator.name == **name)
            })
        })
        .cloned()
        .collect()
}

pub(super) fn bound_rotating_anchor_operators(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
    binds: &[RuntimeShiftBind],
) -> HashSet<String> {
    binds
        .iter()
        .flat_map(|bind| &bind.operators)
        .filter(|name| {
            peak.iter_rooms().any(|room| {
                blueprint.room(&room.room_id).is_some_and(|bp| {
                    !matches!(
                        bp.kind,
                        FacilityKind::TradePost
                            | FacilityKind::Factory
                            | FacilityKind::PowerPlant
                            | FacilityKind::ControlCenter
                            | FacilityKind::Office
                    )
                }) && room
                    .operators
                    .iter()
                    .any(|operator| operator.name == **name)
            })
        })
        .cloned()
        .collect()
}

pub(super) fn rotating_team_for_names(
    binds: &[RuntimeShiftBind],
    names: &HashSet<String>,
    production_team_by_name: &HashMap<String, TeamLabel>,
    shift_hours: &[f64; 3],
) -> HashMap<String, TeamLabel> {
    // A standalone Plan bind still needs one cohort. Prefer the longest active
    // window; ties retain the first label. All callers derive the same fallback.
    let standalone = [
        (TeamLabel::Alpha, shift_hours[0] + shift_hours[2]),
        (TeamLabel::Beta, shift_hours[0] + shift_hours[1]),
        (TeamLabel::Gamma, shift_hours[1] + shift_hours[2]),
    ]
    .into_iter()
    .fold((TeamLabel::Alpha, 0.0), |best, candidate| {
        if candidate.1 > best.1 {
            candidate
        } else {
            best
        }
    })
    .0;
    let mut teams = HashMap::new();
    for bind in binds {
        let team = bind
            .operators
            .iter()
            .find_map(|name| production_team_by_name.get(name).copied())
            .unwrap_or(standalone);
        for name in bind.operators.iter().filter(|name| names.contains(*name)) {
            teams.insert(name.clone(), team);
        }
    }
    teams
}

pub(super) fn assign_rotating_anchors(
    assignment: &mut BaseAssignment,
    peak: &BaseAssignment,
    active_teams: &[TeamLabel],
    rotating_team: &HashMap<String, TeamLabel>,
) -> Result<()> {
    let mut active_names: Vec<_> = rotating_team
        .iter()
        .filter(|(_, team)| active_teams.contains(team))
        .map(|(name, _)| name)
        .collect();
    active_names.sort();
    for name in active_names {
        if assignment.operator_names().contains(name) {
            continue;
        }
        let Some(peak_room) = peak.room_of_operator(name) else {
            return Err(Error::msg(format!(
                "rotating anchor {name} missing from peak"
            )));
        };
        let operator = peak_room
            .operators
            .iter()
            .find(|operator| operator.name == *name)
            .expect("room matched rotating anchor")
            .clone();
        let mut operators = assignment.operators_in(&peak_room.room_id).to_vec();
        operators.push(operator);
        assignment.set_room(peak_room.room_id.clone(), operators);
    }
    Ok(())
}

/// 当前 active dependency 的 required 端采用全周期共享策略。只从 peak 复制 plan
/// 实际声明的 required 成员，不把 Meeting/Workshop/Training 的其他旧成员扩大为 shared。
/// 已在班次绑定内的 required 成员（如开启后的莱茵组）改由绑定组同上同下，不在此钉住。
pub(super) fn pin_active_dependency_required(
    shared: &mut BaseAssignment,
    peak: &BaseAssignment,
    dependencies: &[crate::layout::ActiveDependency],
    binds: &[RuntimeShiftBind],
) -> Result<()> {
    let mut required: Vec<_> = dependencies
        .iter()
        .flat_map(|dependency| &dependency.required)
        .collect();
    required.sort();
    required.dedup();
    for name in required {
        // 已被班次绑定覆盖的 required 成员跟随其绑定组同上同下，不再全周期共享；
        // 否则共享钉住会让绑定组内的其他成员下班后它仍留在岗位上。
        if binds
            .iter()
            .any(|bind| bind.operators.iter().any(|member| member == name))
        {
            continue;
        }
        let Some(peak_room) = peak.room_of_operator(name) else {
            shared.construction_warnings.push(format!(
                "active dependency required operator {name} missing from peak"
            ));
            continue;
        };
        if shared.operator_names().contains(name) {
            continue;
        }
        let operator = peak_room
            .operators
            .iter()
            .find(|operator| operator.name == *name)
            .expect("room matched required operator")
            .clone();
        let mut operators = shared.operators_in(&peak_room.room_id).to_vec();
        operators.push(operator);
        shared.set_room(peak_room.room_id.clone(), operators);
    }
    Ok(())
}

/// 办公室候选：全 roster 按 `support_skill_registry` 办公室速度评分排序
/// （无技能干员 0 分，按名序兜底）。
///
/// 评分固定使用单人办公室语义（办公室一人房）与当前调用方提供的 layout；
/// `hire_spd_cost[210]` 等动态条件按注册表求值。该排序只负责当前班的候选优先级，
/// 当前班已占用成员由调用方在填充前裁剪，不保存跨班办公室状态。
pub(super) fn office_candidates(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    _instances: &OperatorInstances,
    _table: &SkillTable,
    layout: &LayoutContext,
    _mood: f64,
    shift_hours: f64,
    excluded: &HashSet<String>,
) -> Vec<AssignedOperator> {
    crate::office::rank_candidates(blueprint, operbox, layout, _mood, shift_hours, excluded)
}

pub(super) fn office_remainder_pool(
    ranked_pool: &[AssignedOperator],
    assignment: &BaseAssignment,
) -> Vec<AssignedOperator> {
    let assigned = assignment.occupied_operator_names();
    ranked_pool
        .iter()
        .filter(|operator| !assigned.contains(&operator.name))
        .cloned()
        .collect()
}

pub(super) fn assign_office_for_shift(
    assignment: &mut BaseAssignment,
    blueprint: &BaseBlueprint,
    active_bound_names: &HashSet<String>,
    bound_names: &HashSet<String>,
    candidates: &[AssignedOperator],
    budget: Option<&AuxiliaryShiftBudget<'_>>,
) -> Result<()> {
    place_bound_office(assignment, blueprint, active_bound_names, candidates);
    crate::office::fill_vacancies(
        assignment,
        blueprint,
        candidates,
        |_, trial, room, candidate| {
            if bound_names.contains(&candidate.name) {
                return Ok(false);
            }
            match budget {
                Some(budget) => budget.try_fits_room(trial, &room.id),
                None => Ok(true),
            }
        },
    )?;
    Ok(())
}

pub(super) fn place_bound_office(
    assignment: &mut BaseAssignment,
    blueprint: &BaseBlueprint,
    active_bound_names: &HashSet<String>,
    candidates: &[AssignedOperator],
) {
    let available_candidates = office_remainder_pool(candidates, assignment);
    let mut used = assignment.occupied_operator_names();
    let mut active_bound: Vec<&String> = active_bound_names.iter().collect();
    active_bound.sort_by_key(|name| {
        available_candidates
            .iter()
            .position(|candidate| candidate.name == name.as_str())
            .unwrap_or(usize::MAX)
    });

    let office_rooms: Vec<(RoomId, usize)> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
        .map(|room| (room.id.clone(), room.operator_capacity()))
        .collect();

    // A bound office member cannot be replaced independently: place every active
    // member first, then use ordinary candidates for the remaining seats.
    for name in active_bound {
        if office_rooms.iter().any(|(id, _)| {
            assignment
                .operators_in(id)
                .iter()
                .any(|op| op.name == *name)
        }) {
            continue;
        }
        if used.contains(name.as_str()) {
            assignment.construction_warnings.push(format!(
                "active bound office operator {name} is already occupied in the current shift"
            ));
            continue;
        }
        let Some(candidate) = available_candidates
            .iter()
            .find(|candidate| candidate.name == name.as_str())
        else {
            assignment.construction_warnings.push(format!(
                "active bound office operator {name} is unavailable in the current shift"
            ));
            continue;
        };
        let Some((room_id, _)) = office_rooms
            .iter()
            .find(|(room_id, capacity)| assignment.operators_in(room_id).len() < *capacity)
        else {
            assignment.construction_warnings.push(format!(
                "active bound office operator {name} has no available office seat"
            ));
            continue;
        };
        let mut operators = assignment.operators_in(room_id).to_vec();
        operators.push(candidate.clone());
        assignment.set_room(room_id.clone(), operators);
        used.insert(candidate.name.clone());
    }
}

pub(super) fn active_bound_office_names(
    bound_office_team: &HashMap<String, TeamLabel>,
    active_teams: &[TeamLabel],
) -> HashSet<String> {
    bound_office_team
        .iter()
        .filter(|(_, team)| active_teams.contains(team))
        .map(|(name, _)| name.clone())
        .collect()
}

/// 会客室候选：全 roster 按线索搜集速度加成排序（无技能干员 0 分，按名序兜底）。
/// 会客室轮换候选：全 roster 按线索搜集速度静态求值排序（无技能干员 0 分，按名序兜底）。
///
/// 评分固定使用双人房间语义（哨兵搭档补足第二席，使 `SpeedIfSolo` 失效），
/// 因为会客室总是两人同房；`SpeedIfPartner` 搭档加成按哨兵不匹配记 0，
/// 只在最终同房两人中真实存在搭档时由班次求值生效。
/// 这是静态 heuristic：在班次组装前构建，固定使用 24 小时、0 额外招募位和 shared
/// 脚手架 layout，不反映当班办公室注入、全局资源（情报储备/魔物料理/人间烟火）或
/// 短班时长；本排序不保证最终组合收益。与 `office_candidates` 同口径。
pub(super) fn meeting_candidates(
    operbox: &OperBox,
    layout: &LayoutContext,
    excluded: &HashSet<String>,
    full_mood: f64,
) -> Vec<AssignedOperator> {
    let registry = crate::support_facility::SupportRegistry::load_default_shared()
        .expect("support registry loads in meeting candidate build");
    let roster = operbox.roster_for_facility(FacilityKind::MeetingRoom);
    let winter_available = roster.names().any(|name| {
        !excluded.contains(name.as_str())
            && name == "忍冬"
            && roster
                .progress(name)
                .is_some_and(|progress| progress.elite >= 2)
    });
    let extra_recruit_slots = 0;
    let partner_sentinel = crate::support_facility::SupportOperator {
        name: "\0meeting-partner-sentinel".to_string(),
        elite: 0,
        rarity: 0,
        level: 1,
        mood: full_mood,
    };
    let mut candidates: Vec<(f64, AssignedOperator)> = roster
        .names()
        .filter(|name| !excluded.contains(name.as_str()))
        .filter(|name| name.as_str() != "铃兰" || winter_available)
        .filter_map(|name| {
            let progress = roster.progress(name)?;
            let operators = [
                crate::support_facility::SupportOperator {
                    name: name.clone(),
                    elite: progress.elite,
                    rarity: progress.rarity,
                    level: progress.level,
                    mood: full_mood,
                },
                partner_sentinel.clone(),
            ];
            let score = crate::meeting::evaluate_meeting_view(
                &crate::support_facility::SupportRoomView {
                    facility: crate::support_facility::SupportFacility::Meeting,
                    operators: &operators,
                    capacity: 2,
                    extra_recruit_slots,
                    elapsed_hours: 24.0,
                    external_speed_bonus_pct: 0.0,
                    layout,
                },
                &registry,
            )
            // 求值失败与"无会客室技能"都按 0 分兜底；单班流水线内的
            // `assign_meeting_rooms` 使用完整班次上下文重新求值并传播错误。
            .map(|result| result.skill_speed_bonus_pct)
            .unwrap_or(0.0);
            Some((score, AssignedOperator::from_progress(name, progress)))
        })
        .collect();
    candidates.sort_by(|(a_score, a), (b_score, b)| {
        b_score
            .partial_cmp(a_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    candidates.into_iter().map(|(_, op)| op).collect()
}

pub(super) fn meeting_pair_score_with_registry(
    members: &[AssignedOperator],
    layout: &LayoutContext,
    hours: f64,
    mood_state: Option<&HashMap<String, f64>>,
    full_mood: f64,
    extra_recruit_slots: u8,
    registry: &crate::support_facility::SupportRegistry,
) -> Result<f64> {
    if members.is_empty() {
        return Ok(0.0);
    }
    let operators: smallvec::SmallVec<[crate::support_facility::SupportOperator; 2]> = members
        .iter()
        .map(|member| crate::support_facility::SupportOperator {
            name: member.name.clone(),
            elite: member.elite,
            rarity: member.rarity,
            level: member.level,
            mood: mood_state
                .and_then(|mood| mood.get(&member.name).copied())
                .unwrap_or(full_mood),
        })
        .collect();
    Ok(crate::meeting::evaluate_meeting_view(
        &crate::support_facility::SupportRoomView {
            facility: crate::support_facility::SupportFacility::Meeting,
            operators: &operators,
            capacity: 2,
            extra_recruit_slots,
            elapsed_hours: hours,
            external_speed_bonus_pct: 0.0,
            layout,
        },
        registry,
    )?
    .skill_speed_bonus_pct)
}

/// 普通会客岗位逐班按实际心情与完整同房技能择优；只有显式绑定成员跟随 Team。
#[allow(clippy::too_many_arguments)]
pub(super) fn assign_meetings_for_shift(
    assignment: &mut BaseAssignment,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    plan_excluded: &[String],
    active_teams: &[TeamLabel],
    rotating_team: &HashMap<String, TeamLabel>,
    candidates: &[AssignedOperator],
    reserved: &HashSet<String>,
    budget: &AuxiliaryShiftBudget<'_>,
    layout: &LayoutContext,
) -> Result<()> {
    let registry = crate::support_facility::SupportRegistry::load_default_shared()?;
    let partners: HashSet<_> = registry
        .entries
        .iter()
        .filter(|entry| entry.facility == crate::support_facility::SupportFacility::Meeting)
        .flat_map(|entry| entry.effects.iter())
        .filter_map(|effect| match effect {
            crate::support_facility::SupportEffect::SpeedIfPartner { operator, .. } => {
                Some(operator.as_str())
            }
            _ => None,
        })
        .collect();
    let extra_recruit_slots = blueprint
        .rooms_of(FacilityKind::Office)
        .into_iter()
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let (full_control, control_ops) = crate::mood::control_context_for_eta(blueprint, assignment);
    let mut used = assignment.occupied_operator_names();
    let mut durin_excluded: HashSet<_> = plan_excluded.iter().cloned().collect();
    durin_excluded.insert(FIAMMETTA_NAME.to_owned());
    for room in blueprint.rooms_of(FacilityKind::MeetingRoom) {
        let existing = assignment.operators_in(&room.id);
        let existing_names: HashSet<&str> = existing.iter().map(|op| op.name.as_str()).collect();
        let durin_budget = four_gold_meeting_durin_budget(
            blueprint,
            assignment,
            operbox,
            budget.instances,
            &durin_excluded,
        );
        let extra_durins = |ops: &[AssignedOperator]| {
            ops.iter()
                .filter(|op| {
                    !existing_names.contains(op.name.as_str())
                        && is_durin(budget.instances, &op.name, op.tier())
                })
                .count()
        };
        let mut fixed = existing.to_vec();
        for candidate in candidates.iter().filter(|candidate| {
            rotating_team
                .get(&candidate.name)
                .is_some_and(|team| active_teams.contains(team))
        }) {
            if fixed.len() >= room.operator_capacity() {
                break;
            }
            if (durin_budget == usize::MAX
                || extra_durins(&fixed) + extra_durins(std::slice::from_ref(candidate))
                    <= durin_budget)
                && used.insert(candidate.name.clone())
            {
                fixed.push(candidate.clone());
            }
        }
        let available: Vec<_> = candidates
            .iter()
            .filter(|candidate| {
                !used.contains(&candidate.name)
                    // 技能先选、普通补位后选是具名 policy，非全账号两人组合穷举。
                    && (partners.contains(candidate.name.as_str())
                        || registry.entries.iter().any(|entry| {
                            entry.facility == crate::support_facility::SupportFacility::Meeting
                                && entry.operator == candidate.name
                                && candidate.elite >= entry.min_elite
                                && candidate.level >= entry.min_level
                        }))
                    && rotating_team.get(&candidate.name).map_or_else(
                        || !reserved.contains(&candidate.name),
                        |team| active_teams.contains(team),
                    )
            })
            .collect();
        let mut rested_by_name: HashMap<&str, bool> =
            HashMap::with_capacity(fixed.len() + available.len());
        for op in fixed.iter().chain(available.iter().copied()) {
            rested_by_name
                .entry(op.name.as_str())
                .or_insert_with(|| budget.is_rested(&op.name));
        }
        let use_frozen_control = room.id.0 != "control"
            && room.kind != FacilityKind::ControlCenter
            && !crate::mood::uses_dynamic_mood_fireworks(budget.model, assignment);
        let mut best = fixed.clone();
        let mut best_score = meeting_pair_score_with_registry(
            &fixed,
            layout,
            budget.hours,
            Some(budget.mood),
            budget.model.mood_cap,
            extra_recruit_slots,
            &registry,
        )?;
        let mut consider = |members: Vec<AssignedOperator>| -> Result<()> {
            if members.len() > room.operator_capacity()
                || (durin_budget != usize::MAX && extra_durins(&members) > durin_budget)
                || (members.iter().any(|op| op.name == "铃兰")
                    && !members.iter().any(|op| op.name == "忍冬" && op.elite >= 2))
            {
                return Ok(());
            }
            if use_frozen_control {
                if !budget.try_fits_room_members_with_control_and_rested(
                    &room.id,
                    &members,
                    full_control,
                    &control_ops,
                    layout
                        .global
                        .get_u32(crate::global_resource::GlobalResourceKey::HumanFireworks),
                    |name| {
                        rested_by_name
                            .get(name)
                            .copied()
                            .unwrap_or_else(|| budget.is_rested(name))
                    },
                )? {
                    return Ok(());
                }
            } else {
                let mut trial = assignment.clone();
                trial.set_room(room.id.clone(), members.clone());
                if !budget.try_fits_room(&trial, &room.id)? {
                    return Ok(());
                }
            }
            let score = meeting_pair_score_with_registry(
                &members,
                layout,
                budget.hours,
                Some(budget.mood),
                budget.model.mood_cap,
                extra_recruit_slots,
                &registry,
            )?;
            if members.len() > best.len() || (members.len() == best.len() && score > best_score) {
                best = members;
                best_score = score;
            }
            Ok(())
        };
        if fixed.len() < room.operator_capacity() {
            for (index, candidate) in available.iter().enumerate() {
                let mut members = fixed.clone();
                members.push((*candidate).clone());
                consider(members.clone())?;
                if members.len() < room.operator_capacity() {
                    for partner in &available[index + 1..] {
                        let mut pair = members.clone();
                        pair.push((*partner).clone());
                        consider(pair)?;
                    }
                }
            }
        }
        for member in &best {
            used.insert(member.name.clone());
        }
        if !best.is_empty() {
            assignment.set_room(room.id.clone(), best);
        }
    }
    Ok(())
}

/// 回收站候选：回收站技能持有者按当前档位的技能加成降序，其余按姓名稳定排序。
///
/// 排序只是让结果可复现的占位规则：普通干员只带来 +0.01 效率，却要消耗心情，
/// 不表示这个人更适合进回收站。`excluded` 为 Plan 排除者。
pub(super) fn recycle_candidates(
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    excluded: &HashSet<String>,
) -> Result<(Vec<AssignedOperator>, Vec<AssignedOperator>)> {
    let roster = operbox.roster_for_facility(FacilityKind::Recycle);
    let mut skilled = Vec::new();
    let mut fallback = Vec::new();
    for name in roster
        .names()
        .filter(|name| !excluded.contains(name.as_str()))
    {
        let Some(progress) = roster.progress(name) else {
            continue;
        };
        let operator = AssignedOperator::from_progress(name, progress);
        let skill = crate::recycle::recycle_skill_efficiency(instances, table, &operator)?;
        if !skill.is_zero() {
            skilled.push((skill, operator));
        } else {
            fallback.push(operator);
        }
    }
    skilled.sort_by(|(a_skill, a), (b_skill, b)| {
        b_skill.cmp(a_skill).then_with(|| a.name.cmp(&b.name))
    });
    fallback.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((skilled.into_iter().map(|(_, op)| op).collect(), fallback))
}

/// 回收站队伍归属在逐班填充之前冻结；普通会客岗位不使用此生产队规则。
///
/// 候选按评分序逐个分给当前人数最少的队，直到每队补到回收站工位数。
/// 不引入第二套规则：每个人属于且仅属于一个队，每班只让活跃队的成员上岗，
/// 因此每人一个周期上两班、休一班；能不能上岗由逐班 ETA 准入决定。
/// 候选不足时有几个放几个，空位留空，不报错。
pub(super) fn complete_rotating_recycle_teams(
    blueprint: &BaseBlueprint,
    rotating_team: &mut HashMap<String, TeamLabel>,
    recycle_pool: &[AssignedOperator],
) {
    let capacity = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Recycle)
        .map(|room| room.operator_capacity())
        .sum::<usize>();
    if capacity == 0 {
        return;
    }
    let team_count = |rotating_team: &HashMap<String, TeamLabel>, team: &TeamLabel| {
        rotating_team
            .values()
            .filter(|assigned| *assigned == team)
            .count()
    };
    let mut remaining: Vec<&AssignedOperator> = recycle_pool.iter().collect();
    loop {
        let Some(team) = TeamLabel::ALL
            .iter()
            .min_by_key(|team| team_count(rotating_team, team))
            .copied()
        else {
            break;
        };
        if team_count(rotating_team, &team) >= capacity || remaining.is_empty() {
            break;
        }
        // remove(0) 保持评分降序，技能者优先。
        let operator = remaining.remove(0);
        rotating_team.insert(operator.name.clone(), team);
    }
}

/// 每班只放活跃队的回收站技能干员；普通补位在全部工作房确定后统一处理。
#[allow(clippy::too_many_arguments)]
pub(super) fn assign_rotating_recycle(
    assignment: &mut BaseAssignment,
    blueprint: &BaseBlueprint,
    active_teams: &[TeamLabel],
    rotating_team: &HashMap<String, TeamLabel>,
    skilled_candidates: &[AssignedOperator],
) {
    let mut used = assignment.operator_names();
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Recycle)
    {
        let mut operators = assignment.operators_in(&room.id).to_vec();
        // 第一阶段只消费已经按 ABC 队伍冻结的回收站技能干员。
        for operator in skilled_candidates {
            if operators.len() >= room.operator_capacity() {
                break;
            }
            let on_active_team = rotating_team
                .get(&operator.name)
                .is_some_and(|team| active_teams.contains(team));
            if !on_active_team || used.contains(&operator.name) {
                continue;
            }
            used.insert(operator.name.clone());
            operators.push(operator.clone());
        }
        if !operators.is_empty() {
            assignment.set_room(room.id.clone(), operators);
        }
    }
}

pub(super) fn peak_meeting_operators(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
) -> HashSet<String> {
    peak.rooms_of_kind(blueprint, FacilityKind::MeetingRoom)
        .flat_map(|room| room.operators.iter().map(|operator| operator.name.clone()))
        .collect()
}

/// 被 active dependency 钉进 shared 的会客室成员按全周期共享（required 语义），
/// 不得进入 rotating meeting cohort，否则 resting 班会因 shared 保留而重复出现。
pub(super) fn rotating_meeting_names_excluding_shared(
    peak_meeting_names: HashSet<String>,
    shared_names: &HashSet<String>,
) -> HashSet<String> {
    peak_meeting_names
        .into_iter()
        .filter(|name| !shared_names.contains(name))
        .collect()
}
