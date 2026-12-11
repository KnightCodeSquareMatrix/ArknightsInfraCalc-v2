use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::pool::{
    build_control_pool, build_manufacture_pool, build_power_pool, build_trade_pool,
    filter_general_manufacture_search_pool,
};
use crate::roster::{OperatorProgress, Roster};
use crate::skill_table::SkillTable;
use crate::support_facility::{SupportFacility, SupportRegistry};

use super::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, OccupancyState, RoomBlueprint,
    RoomId, SeatOrigin,
};

pub(crate) fn ordinary_workplace(kind: FacilityKind) -> bool {
    matches!(
        kind,
        FacilityKind::ControlCenter
            | FacilityKind::TradePost
            | FacilityKind::Factory
            | FacilityKind::PowerPlant
            | FacilityKind::MeetingRoom
            | FacilityKind::Office
            | FacilityKind::Recycle
    )
}

fn candidate_is_skillless(
    kind: FacilityKind,
    candidate: &AssignedOperator,
    instances: &OperatorInstances,
    registry: &SupportRegistry,
) -> bool {
    let tier = candidate.tier();
    match kind {
        FacilityKind::ControlCenter => instances
            .resolve_control_buff_ids(&candidate.name, tier)
            .is_empty(),
        FacilityKind::TradePost => instances
            .resolve_trade_buff_ids(&candidate.name, tier)
            .is_empty(),
        FacilityKind::Factory => instances
            .resolve_manufacture_buff_ids(&candidate.name, tier)
            .is_empty(),
        FacilityKind::PowerPlant => instances
            .resolve_power_buff_ids(&candidate.name, tier)
            .is_empty(),
        FacilityKind::Recycle => instances
            .resolve_recycle_buff_ids(
                &candidate.name,
                crate::roster::OperatorProgress::new(
                    candidate.elite,
                    candidate.level,
                    candidate.rarity,
                ),
            )
            .is_empty(),
        FacilityKind::Office | FacilityKind::MeetingRoom => !registry.entries.iter().any(|entry| {
            entry.facility
                == if kind == FacilityKind::Office {
                    SupportFacility::Office
                } else {
                    SupportFacility::Meeting
                }
                && entry.operator == candidate.name
                && (candidate.elite > entry.min_elite
                    || (candidate.elite == entry.min_elite
                        && (candidate.level == 0 || candidate.level >= entry.min_level)))
        }),
        _ => false,
    }
}

fn modeled_candidates(
    kind: FacilityKind,
    roster: &Roster,
    instances: &OperatorInstances,
    table: &SkillTable,
    registry: &SupportRegistry,
    auto_rotation: bool,
) -> Result<HashSet<String>> {
    Ok(match kind {
        FacilityKind::ControlCenter => build_control_pool(roster, instances, table)?
            .entries
            .into_iter()
            .map(|entry| entry.name)
            .collect(),
        FacilityKind::TradePost => build_trade_pool(roster, instances, table)?
            .entries
            .into_iter()
            .map(|entry| entry.name)
            .collect(),
        FacilityKind::Factory => {
            let pool = build_manufacture_pool(roster, instances, table)?;
            let pool = if auto_rotation {
                pool
            } else {
                filter_general_manufacture_search_pool(&pool)
            };
            pool.entries.into_iter().map(|entry| entry.name).collect()
        }
        FacilityKind::PowerPlant => build_power_pool(roster, instances, table)?
            .entries
            .into_iter()
            .map(|entry| entry.name)
            .collect(),
        FacilityKind::Office | FacilityKind::MeetingRoom => roster
            .names()
            .filter(|name| {
                roster.progress(name).is_some_and(|progress| {
                    !candidate_is_skillless(
                        kind,
                        &AssignedOperator::from_progress(name.as_str(), progress),
                        instances,
                        registry,
                    )
                })
            })
            .cloned()
            .collect(),
        FacilityKind::Recycle => {
            let mut modeled = HashSet::new();
            for name in roster.names() {
                let Some(progress) = roster.progress(name) else {
                    continue;
                };
                let operator = AssignedOperator::from_progress(name.as_str(), progress);
                if !crate::recycle::recycle_skill_efficiency(instances, table, &operator)?.is_zero()
                {
                    modeled.insert(name.clone());
                }
            }
            modeled
        }
        _ => HashSet::new(),
    })
}

pub(crate) fn ordinary_room_compatible_with_model(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    room: &RoomBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood_model: Option<&crate::mood::MoodModel>,
) -> bool {
    let members = assignment.operators_in(&room.id);
    if room.kind == FacilityKind::TradePost {
        let operators: Vec<_> = members
            .iter()
            .map(|operator| {
                let buff_ids = instances.resolve_trade_buff_ids(&operator.name, operator.tier());
                crate::trade::input::TradeOperator {
                    name: operator.name.clone(),
                    elite: operator.elite,
                    compiled_atoms: crate::pool::compile_operator_atoms(&buff_ids, table),
                    buff_ids,
                    tags: instances.tags_for(&operator.name, operator.tier()),
                }
            })
            .collect();
        return !crate::layout::blackkey_witch_same_trade_room(assignment, blueprint)
            && !crate::trade::shortcut::trade_station_exclusive_violation(&operators, table)
            && !crate::trade::legality::PLAIN_FORBIDDEN_TRADE_PAIRS
                .iter()
                .any(|(left, right)| {
                    members.iter().any(|operator| operator.name == *left)
                        && members.iter().any(|operator| operator.name == *right)
                });
    }
    if room.kind == FacilityKind::Factory {
        let operators: Vec<_> = members
            .iter()
            .map(|operator| {
                let buff_ids =
                    instances.resolve_manufacture_buff_ids(&operator.name, operator.tier());
                crate::manufacture::ManuOperator {
                    name: operator.name.clone(),
                    elite: operator.elite,
                    compiled_atoms: Some(table.compile_manufacture_atoms(&buff_ids)),
                    buff_ids,
                    tags: instances.tags_for(&operator.name, operator.tier()),
                }
            })
            .collect();
        return crate::search::manufacture_peers_compatible(&operators, table);
    }
    if room.kind == FacilityKind::ControlCenter {
        let operators: Vec<_> = members
            .iter()
            .map(|operator| crate::control::ControlOperator {
                name: operator.name.clone(),
                elite: operator.elite,
                buff_ids: instances.resolve_control_buff_ids(&operator.name, operator.tier()),
                tags: instances.tags_for(&operator.name, operator.tier()),
            })
            .collect();
        let control = members
            .iter()
            .map(|operator| (operator.name.clone(), operator.elite))
            .collect::<Vec<_>>();
        let Ok(model) = crate::mood::resolve_mood_model(mood_model) else {
            return false;
        };
        let mut control_layout = crate::layout::LayoutContext::default();
        control_layout.auto_rotation = assignment.auto_rotation;
        control_layout.trade_station_count = blueprint.count_facility(FacilityKind::TradePost);
        control_layout.power_station_count = blueprint.count_facility(FacilityKind::PowerPlant);
        control_layout.manufacture_station_count = blueprint.count_facility(FacilityKind::Factory);
        control_layout.office_room_count = blueprint.count_facility(FacilityKind::Office);
        control_layout.meeting_room_count = blueprint.count_facility(FacilityKind::MeetingRoom);
        return !model.control_global_recovery_has_conflict(&control)
            && !crate::control::solve_control(
                &crate::control::ControlRoomInput {
                    operators,
                    mood: model.mood_cap,
                    layout: control_layout,
                },
                table,
            )
            .effect_ledger
            .has_conflicting_effect_sources()
            && assignment
                .control_rotation_admission
                .as_ref()
                .is_none_or(|admission| {
                    let names = members
                        .iter()
                        .map(|operator| &operator.name)
                        .collect::<HashSet<_>>();
                    admission
                        .required_names()
                        .iter()
                        .all(|name| names.contains(name))
                        && admission.requirements().iter().all(|group| {
                            let present = names
                                .iter()
                                .filter(|name| group.candidates.contains(name))
                                .count();
                            usize::from(group.min_count).saturating_sub(present)
                                <= room.operator_capacity().saturating_sub(members.len())
                        })
                        && (members.len() < room.operator_capacity()
                            || admission.validate(assignment).is_ok())
                });
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn auto_room_baseline_and_gain(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    room: &RoomBlueprint,
    candidate: &AssignedOperator,
    layout: &crate::layout::LayoutContext,
    instances: &OperatorInstances,
    table: &SkillTable,
    registry: &SupportRegistry,
    mood_model: &crate::mood::MoodModel,
    mood: f64,
    shift_hours: f64,
    cancel: &crate::cancel::CancelToken,
) -> Result<Option<(f64, f64)>> {
    use crate::layout::blueprint::RoomProduct;
    use std::sync::Arc;

    let members = assignment.operators_in(&room.id);
    match room.kind {
        FacilityKind::TradePost => {
            let Some(RoomProduct::Trade { order }) = room.product else {
                return Ok(None);
            };
            let gold_lines = blueprint.gold_manu_line_count();
            let to_trade_op = |op: &AssignedOperator| {
                let buff_ids = instances.resolve_trade_buff_ids(&op.name, op.tier());
                let compiled_atoms = crate::pool::compile_operator_atoms(&buff_ids, table);
                crate::trade::input::TradeOperator {
                    name: op.name.clone(),
                    elite: op.elite,
                    buff_ids,
                    tags: instances.tags_for(&op.name, op.tier()),
                    compiled_atoms,
                }
            };
            let base_ops: Vec<_> = members.iter().map(to_trade_op).collect();
            let mut dummy_ops = base_ops.clone();
            dummy_ops.push(crate::trade::input::TradeOperator {
                name: "\0vacancy-dummy".to_string(),
                elite: 0,
                buff_ids: Vec::new(),
                tags: Vec::new(),
                compiled_atoms: Arc::from([]),
            });
            let mut cand_ops = base_ops;
            cand_ops.push(to_trade_op(candidate));
            let eval_trade = |ops| {
                crate::trade::solve_trade_with_shift(
                    &crate::trade::TradeRoomInput {
                        level: room.level,
                        operators: ops,
                        order_count: None,
                        mood,
                        gold_production_lines: Some(gold_lines),
                        durin_virtual_lines: None,
                        human_fireworks: None,
                        layout: Arc::new(layout.clone()),
                        active_order_kind: order,
                    },
                    table,
                    shift_hours,
                )
                .map(|res| {
                    (
                        res.efficiency.ranking_efficiency.as_f64(),
                        res.efficiency.final_efficiency.as_f64(),
                        res.efficiency.total_efficiency.as_f64(),
                    )
                })
            };
            let (dummy_ranking, dummy_final, dummy_total) = eval_trade(dummy_ops)?;
            let (cand_ranking, cand_final, cand_total) = eval_trade(cand_ops)?;
            let delta_ranking = cand_ranking - dummy_ranking;
            let delta_final = cand_final - dummy_final;
            let delta_total = cand_total - dummy_total;
            if delta_ranking > 1e-9
                || (delta_ranking >= -1e-9 && delta_final > 1e-9)
                || (delta_ranking >= -1e-9 && delta_final >= -1e-9 && delta_total > 1e-9)
            {
                let secondary = if delta_final.abs() > 1e-9 {
                    delta_final
                } else {
                    delta_total * 1e-6
                };
                Ok(Some((delta_ranking, secondary)))
            } else {
                Ok(None)
            }
        }
        FacilityKind::Factory => {
            let Some(RoomProduct::Factory { recipe }) = room.product else {
                return Ok(None);
            };
            let to_manu_op = |op: &AssignedOperator| {
                let buff_ids = instances.resolve_manufacture_buff_ids(&op.name, op.tier());
                crate::manufacture::ManuOperator {
                    name: op.name.clone(),
                    elite: op.elite,
                    compiled_atoms: Some(table.compile_manufacture_atoms(&buff_ids)),
                    buff_ids,
                    tags: instances.tags_for(&op.name, op.tier()),
                }
            };
            let base_ops: Vec<_> = members.iter().map(to_manu_op).collect();
            let mut dummy_ops = base_ops.clone();
            dummy_ops.push(crate::manufacture::ManuOperator {
                name: "\0vacancy-dummy".to_string(),
                elite: 0,
                buff_ids: Vec::new(),
                tags: Vec::new(),
                compiled_atoms: Some(Arc::from([])),
            });
            let mut cand_ops = base_ops;
            cand_ops.push(to_manu_op(candidate));
            let eval_manu = |ops| {
                crate::manufacture::solve_manufacture_with_shift_with_model_and_cancel(
                    &crate::manufacture::ManuRoomInput {
                        level: room.level,
                        operators: ops,
                        active_recipe: recipe,
                        mood,
                        layout: Arc::new(layout.clone()),
                    },
                    table,
                    shift_hours,
                    Some(mood_model),
                    cancel,
                )
                .map(|res| (res.final_efficiency.as_f64(), res.storage_limit as f64))
            };
            let (dummy_eff, dummy_limit) = eval_manu(dummy_ops)?;
            let (cand_eff, cand_limit) = eval_manu(cand_ops)?;
            let delta_eff = cand_eff - dummy_eff;
            let delta_limit = cand_limit - dummy_limit;
            if delta_eff > 1e-9 || (delta_eff >= -1e-9 && delta_limit > 0.0) {
                Ok(Some((delta_eff, delta_limit)))
            } else {
                Ok(None)
            }
        }
        FacilityKind::PowerPlant => {
            let buff_ids = instances.resolve_power_buff_ids(&candidate.name, candidate.tier());
            let mut op =
                crate::power::PowerOperator::new(candidate.name.clone(), candidate.elite, buff_ids);
            op.tags = instances.tags_for(&candidate.name, candidate.tier());
            let solved = crate::power::solve_power(
                &crate::power::PowerRoomInput {
                    operator: op,
                    mood,
                    shift_hours,
                    layout: layout.clone(),
                },
                table,
            )?;
            let eff = solved
                .skill_efficiency
                .try_add(solved.ramp_efficiency)?
                .as_f64();
            if eff > 1e-9 {
                Ok(Some((eff, 0.0)))
            } else {
                Ok(None)
            }
        }
        FacilityKind::Office => {
            let extra_recruit_slots = blueprint
                .rooms
                .iter()
                .filter(|r| r.kind == FacilityKind::Office)
                .map(|r| r.level.saturating_sub(1))
                .max()
                .unwrap_or(0);
            let operators = [crate::support_facility::SupportOperator {
                name: candidate.name.clone(),
                elite: candidate.elite,
                rarity: candidate.rarity,
                level: candidate.level,
                mood: mood.max(0.0),
            }];
            let score = crate::office::evaluate_office_view(
                &crate::support_facility::SupportRoomView {
                    facility: SupportFacility::Office,
                    operators: &operators,
                    capacity: room.operator_capacity(),
                    extra_recruit_slots,
                    elapsed_hours: shift_hours,
                    external_speed_bonus_pct: 0.0,
                    layout,
                },
                registry,
            )?
            .skill_speed_bonus_pct;
            if !score.is_finite() {
                return Err(Error::msg("non-finite office score in vacancy fill"));
            }
            if score > 1e-9 {
                Ok(Some((score, 0.0)))
            } else {
                Ok(None)
            }
        }
        FacilityKind::MeetingRoom => {
            let extra_recruit_slots = blueprint
                .rooms
                .iter()
                .filter(|r| r.kind == FacilityKind::Office)
                .map(|r| r.level.saturating_sub(1))
                .max()
                .unwrap_or(0);
            let to_support = |op: &AssignedOperator| crate::support_facility::SupportOperator {
                name: op.name.clone(),
                elite: op.elite,
                rarity: op.rarity,
                level: op.level,
                mood: f64::from(op.work_mood.unwrap_or(mood.max(0.0) as u8)),
            };
            let base_ops: Vec<_> = members.iter().map(to_support).collect();
            let pad_sentinel = |ops: &mut Vec<crate::support_facility::SupportOperator>| {
                // 与 meeting_fill 统一按双人同房语义评估：补足哨兵席位，避免
                // `SpeedIfSolo` 独居技能在空房首席误判为正增量并在次席被破坏。
                while ops.len() < room.operator_capacity() {
                    ops.push(crate::support_facility::SupportOperator {
                        name: "\0meeting-partner-sentinel".to_string(),
                        elite: 0,
                        rarity: 0,
                        level: 1,
                        mood: mood.max(0.0),
                    });
                }
            };
            let mut dummy_ops = base_ops.clone();
            dummy_ops.push(crate::support_facility::SupportOperator {
                name: "\0vacancy-dummy".to_string(),
                elite: candidate.elite,
                rarity: candidate.rarity,
                level: candidate.level,
                mood: mood.max(0.0),
            });
            pad_sentinel(&mut dummy_ops);
            let mut cand_ops = base_ops;
            cand_ops.push(to_support(candidate));
            pad_sentinel(&mut cand_ops);
            let eval_meeting = |ops: &[crate::support_facility::SupportOperator]| {
                crate::meeting::evaluate_meeting_view(
                    &crate::support_facility::SupportRoomView {
                        facility: SupportFacility::Meeting,
                        operators: ops,
                        capacity: room.operator_capacity(),
                        extra_recruit_slots,
                        elapsed_hours: shift_hours,
                        external_speed_bonus_pct: 0.0,
                        layout,
                    },
                    registry,
                )
                .map(|r| r.skill_speed_bonus_pct)
            };
            let after_score = eval_meeting(&cand_ops)?;
            let before_score = eval_meeting(&dummy_ops)?;
            let delta = after_score - before_score;
            if !after_score.is_finite() || !before_score.is_finite() || !delta.is_finite() {
                return Err(Error::msg(
                    "non-finite meeting room efficiency delta in vacancy fill",
                ));
            }
            if delta > 1e-9 {
                Ok(Some((delta, 0.0)))
            } else {
                Ok(None)
            }
        }
        FacilityKind::Recycle => {
            let score = crate::recycle::recycle_skill_efficiency(instances, table, candidate)?;
            if score > crate::Efficiency::ZERO {
                Ok(Some((score.as_f64(), 0.0)))
            } else {
                Ok(None)
            }
        }
        FacilityKind::ControlCenter => {
            let model = mood_model;
            let to_ctrl = |op: &AssignedOperator| crate::control::ControlOperator {
                name: op.name.clone(),
                elite: op.elite,
                buff_ids: instances.resolve_control_buff_ids(&op.name, op.tier()),
                tags: instances.tags_for(&op.name, op.tier()),
            };
            let before_ops: Vec<_> = members.iter().map(to_ctrl).collect();
            let mut after_ops = before_ops.clone();
            after_ops.push(to_ctrl(candidate));
            let before =
                crate::control::solve_control_with_layout(&before_ops, mood, layout, table);
            let after = crate::control::solve_control_with_layout(&after_ops, mood, layout, table);
            let flat_score = |res: &crate::control::ControlCenterResult| -> Result<f64> {
                let mut total = res.inject.trade_eff_pct()
                    + res.inject.manu_eff_for(crate::types::RecipeKind::Gold)
                    + res
                        .inject
                        .manu_eff_for(crate::types::RecipeKind::BattleRecord)
                    + res.inject.manu_eff_for(crate::types::RecipeKind::Originium);
                if layout.office_room_count > 0 {
                    total += res.office_hire_spd_pct;
                }
                if layout.meeting_room_count > 0 {
                    total += res.meeting_speed_pct;
                }
                if !total.is_finite() {
                    return Err(Error::msg(
                        "non-finite control center flat score in vacancy fill",
                    ));
                }
                Ok(total)
            };
            let after_flat = flat_score(&after)?;
            let before_flat = flat_score(&before)?;
            let eff_delta = after_flat - before_flat;
            if !eff_delta.is_finite() {
                return Err(Error::msg(
                    "non-finite control center efficiency delta in vacancy fill",
                ));
            }
            let before_pairs: Vec<_> = members
                .iter()
                .map(|op| (op.name.as_str(), op.elite))
                .collect();
            let mut after_pairs = before_pairs.clone();
            after_pairs.push((candidate.name.as_str(), candidate.elite));
            let mood_total = |pairs: &[(&str, u8)],
                              result: &crate::control::ControlCenterResult|
             -> Result<f64> {
                let human_fireworks = result
                    .global
                    .get_u32(crate::global_resource::GlobalResourceKey::HumanFireworks);
                let mut terms = smallvec::SmallVec::<[f64; 18]>::new();
                for fac in [
                    FacilityKind::ControlCenter,
                    FacilityKind::Factory,
                    FacilityKind::TradePost,
                    FacilityKind::PowerPlant,
                    FacilityKind::Office,
                    FacilityKind::MeetingRoom,
                ] {
                    let fac_terms = model.try_control_uniform_recovery_terms_for_facility_refs(
                        fac,
                        pairs,
                        human_fireworks,
                    )?;
                    let fac_sum = crate::mood::conservative_nonneg_sum(fac_terms.into_iter());
                    if !fac_sum.is_finite() {
                        return Err(Error::msg(
                            "non-finite control facility recovery in vacancy fill",
                        ));
                    }
                    terms.extend(fac_terms);
                }
                let total = crate::mood::conservative_nonneg_sum(terms.into_iter());
                if !total.is_finite() {
                    return Err(Error::msg(
                        "non-finite total control recovery in vacancy fill",
                    ));
                }
                Ok(total)
            };
            let after_mood = mood_total(&after_pairs, &after)?;
            let before_mood = mood_total(&before_pairs, &before)?;
            let mood_delta = after_mood - before_mood;
            if !mood_delta.is_finite() {
                return Err(Error::msg("non-finite control mood delta in vacancy fill"));
            }
            if eff_delta > 1e-9 || mood_delta > 1e-9 {
                Ok(Some((eff_delta.max(0.0), mood_delta.max(0.0))))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_workplace_vacancies(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    candidates: &[AssignedOperator],
    instances: &OperatorInstances,
    table: &SkillTable,
    plan: Option<&super::AssignmentPlan>,
    cancel: &crate::cancel::CancelToken,
    admits: impl FnMut(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> Result<bool>,
) -> Result<Vec<(RoomId, AssignedOperator)>> {
    fill_workplace_vacancies_with_model(
        blueprint, assignment, candidates, instances, table, plan, None, cancel, admits,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_workplace_vacancies_with_model(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    candidates: &[AssignedOperator],
    instances: &OperatorInstances,
    table: &SkillTable,
    plan: Option<&super::AssignmentPlan>,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &crate::cancel::CancelToken,
    mut admits: impl FnMut(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> Result<bool>,
) -> Result<Vec<(RoomId, AssignedOperator)>> {
    cancel.check()?;
    let registry = SupportRegistry::load_default_shared()?;
    let model = crate::mood::resolve_mood_model(mood_model)?;
    let roster = Roster::from_progress_map(
        candidates
            .iter()
            .map(|operator| {
                (
                    operator.name.clone(),
                    OperatorProgress::new(operator.elite, operator.level, operator.rarity),
                )
            })
            .collect(),
    );
    let mut occupancy = OccupancyState::from_seed(blueprint, assignment);
    let mut placed = Vec::new();
    if assignment.auto_rotation {
        let mood = model.mood_cap;
        let shift_hours = assignment.work_hours.unwrap_or(24.0);
        // 自动轮换：先填普通生产/功能设施，再补中枢余席，每席均按真实效率增量降序竞争上岗。
        let mut rooms: Vec<_> = blueprint
            .rooms
            .iter()
            .filter(|room| ordinary_workplace(room.kind))
            .collect();
        rooms.sort_by_key(|room| room.kind == FacilityKind::ControlCenter);
        for room in rooms {
            cancel.check()?;
            if assignment.operators_in(&room.id).len() >= room.operator_capacity() {
                continue;
            }
            let modeled =
                modeled_candidates(room.kind, &roster, instances, table, &registry, true)?;
            while assignment.operators_in(&room.id).len() < room.operator_capacity() {
                cancel.check()?;
                let layout = crate::layout::resolve_layout_snapshot(
                    blueprint,
                    assignment,
                    Some(instances),
                    Some(table),
                    mood,
                )?;
                let mut best: Option<(f64, f64, &AssignedOperator, BaseAssignment)> = None;
                for candidate in candidates {
                    cancel.check()?;
                    if occupancy.is_blocked(&candidate.name, Some(room.kind), true)
                        || instances.get(&candidate.name, candidate.tier()).is_none()
                        || candidate_is_skillless(room.kind, candidate, instances, &registry)
                        || !modeled.contains(&candidate.name)
                        || (room.kind == FacilityKind::ControlCenter
                            && (crate::response_dependency::control_buff_is_automatically_excluded(
                                table,
                                instances
                                    .resolve_control_buff_ids(&candidate.name, candidate.tier())
                                    .iter()
                                    .map(String::as_str),
                            )?
                                || assignment
                                    .control_rotation_admission
                                    .as_ref()
                                    .is_some_and(|admission| !admission.allows(&candidate.name))))
                    {
                        continue;
                    }
                    let mut trial = assignment.clone();
                    let mut operators = trial.operators_in(&room.id).to_vec();
                    operators.push(candidate.clone());
                    trial.set_room(room.id.clone(), operators);
                    if !ordinary_room_compatible_with_model(
                        blueprint,
                        &trial,
                        room,
                        instances,
                        table,
                        Some(model),
                    ) || !plan.is_none_or(|plan| {
                        plan_admits_workplace_candidate(
                            blueprint, plan, &trial, room, candidate, instances, table,
                        )
                    }) || !admits(&trial, room, candidate)?
                    {
                        continue;
                    }
                    let Some((primary, secondary)) = auto_room_baseline_and_gain(
                        blueprint,
                        assignment,
                        room,
                        candidate,
                        &layout,
                        instances,
                        table,
                        &registry,
                        model,
                        mood,
                        shift_hours,
                        cancel,
                    )?
                    else {
                        continue;
                    };
                    let replace = best.as_ref().is_none_or(|(bp, bs, bc, _)| {
                        primary.total_cmp(bp).is_gt()
                            || (primary.total_cmp(bp).is_eq() && secondary.total_cmp(bs).is_gt())
                            || (primary.total_cmp(bp).is_eq()
                                && secondary.total_cmp(bs).is_eq()
                                && candidate.name < bc.name)
                    });
                    if replace {
                        best = Some((primary, secondary, candidate, trial));
                    }
                }
                let Some((_, _, winner, trial)) = best else {
                    break;
                };
                *assignment = trial;
                occupancy.mark_seat(
                    winner.name.clone(),
                    room.id.clone(),
                    room.kind,
                    SeatOrigin::PipelineFill,
                );
                placed.push((room.id.clone(), winner.clone()));
            }
        }
        // 所有有效技能干员竞争完毕仍有空位时，按确定性顺序 Fallback 兜底并记录 FALLBACK_WARNING。
        let mut remaining: Vec<_> = candidates
            .iter()
            .filter(|operator| !occupancy.is_blocked(&operator.name, None, true))
            .collect();
        remaining.sort_by(|left, right| {
            left.elite
                .cmp(&right.elite)
                .then_with(|| left.level.cmp(&right.level))
                .then_with(|| left.rarity.cmp(&right.rarity))
                .then_with(|| right.name.cmp(&left.name))
        });
        for room in &blueprint.rooms {
            cancel.check()?;
            if !ordinary_workplace(room.kind) {
                continue;
            }
            while assignment.operators_in(&room.id).len() < room.operator_capacity() {
                cancel.check()?;
                let Some(chosen_idx) = remaining.iter().rposition(|candidate| {
                    let mut trial = assignment.clone();
                    let mut ops = trial.operators_in(&room.id).to_vec();
                    ops.push((*candidate).clone());
                    trial.set_room(room.id.clone(), ops);
                    ordinary_room_compatible_with_model(
                        blueprint,
                        &trial,
                        room,
                        instances,
                        table,
                        Some(model),
                    ) && plan.is_none_or(|plan| {
                        plan_admits_workplace_candidate(
                            blueprint, plan, &trial, room, candidate, instances, table,
                        )
                    })
                }) else {
                    break;
                };
                let candidate = remaining.remove(chosen_idx);
                let mut operators = assignment.operators_in(&room.id).to_vec();
                occupancy.mark_seat(
                    candidate.name.clone(),
                    room.id.clone(),
                    room.kind,
                    SeatOrigin::PipelineFill,
                );
                operators.push(candidate.clone());
                assignment.set_room(room.id.clone(), operators);
                assignment.fallback_operators.push(candidate.name.clone());
                placed.push((room.id.clone(), candidate.clone()));
            }
        }
        return Ok(placed);
    }

    for room in &blueprint.rooms {
        cancel.check()?;
        if !ordinary_workplace(room.kind)
            || assignment.operators_in(&room.id).len() >= room.operator_capacity()
        {
            continue;
        }
        let modeled = modeled_candidates(room.kind, &roster, instances, table, &registry, false)?;
        // 回收技能优先于普通补位；其他设施保留原“无技能先补空位”的 policy。
        let mut ranked = candidates.iter().collect::<Vec<_>>();
        let skillless_order: &[bool] = if room.kind == FacilityKind::Recycle {
            let mut scored = ranked
                .into_iter()
                .map(|candidate| {
                    crate::recycle::recycle_skill_efficiency(instances, table, candidate)
                        .map(|score| (candidate, score))
                })
                .collect::<Result<Vec<_>>>()?;
            scored
                .sort_by(|(left, a), (right, b)| b.cmp(a).then_with(|| left.name.cmp(&right.name)));
            ranked = scored.into_iter().map(|(candidate, _)| candidate).collect();
            &[false, true]
        } else {
            &[true, false]
        };
        for &skillless in skillless_order {
            for candidate in &ranked {
                cancel.check()?;
                if assignment.operators_in(&room.id).len() >= room.operator_capacity() {
                    break;
                }
                if occupancy.is_blocked(&candidate.name, Some(room.kind), true)
                    || instances.get(&candidate.name, candidate.tier()).is_none()
                    || candidate_is_skillless(room.kind, candidate, instances, &registry)
                        != skillless
                    || (!skillless && !modeled.contains(&candidate.name))
                    || (room.kind == FacilityKind::ControlCenter
                        && (crate::response_dependency::control_buff_is_automatically_excluded(
                            table,
                            instances
                                .resolve_control_buff_ids(&candidate.name, candidate.tier())
                                .iter()
                                .map(String::as_str),
                        )? || assignment
                            .control_rotation_admission
                            .as_ref()
                            .is_some_and(|admission| !admission.allows(&candidate.name))))
                {
                    continue;
                }
                let mut trial = assignment.clone();
                let mut operators = trial.operators_in(&room.id).to_vec();
                operators.push((*candidate).clone());
                trial.set_room(room.id.clone(), operators);
                if !ordinary_room_compatible_with_model(
                    blueprint,
                    &trial,
                    room,
                    instances,
                    table,
                    Some(model),
                ) || !plan.is_none_or(|plan| {
                    plan_admits_workplace_candidate(
                        blueprint, plan, &trial, room, candidate, instances, table,
                    )
                }) || !admits(&trial, room, candidate)?
                {
                    continue;
                }
                *assignment = trial;
                occupancy.mark_seat(
                    candidate.name.clone(),
                    room.id.clone(),
                    room.kind,
                    SeatOrigin::PipelineFill,
                );
                placed.push((room.id.clone(), (*candidate).clone()));
            }
        }
    }
    Ok(placed)
}

pub(crate) fn plan_admits_workplace_candidate(
    blueprint: &BaseBlueprint,
    plan: &super::AssignmentPlan,
    assignment: &BaseAssignment,
    room: &RoomBlueprint,
    candidate: &AssignedOperator,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> bool {
    if room.kind != FacilityKind::Dormitory
        && super::deferred_support::is_perception_consumer_operator(&candidate.name)
        && !plan.perception_deferred_eligible
        && !plan.has_anchor(&candidate.name)
    {
        return false;
    }
    !(room.kind == FacilityKind::ControlCenter
        && (plan.control_exclusions.contains(&candidate.name)
            || (candidate.name == "琴柳"
                && !super::assign::office_control::required_saileach(plan)
                && !super::assign::office_control::allows_saileach(
                    blueprint, assignment, plan, instances, table,
                ))))
        && !plan.constraints.iter().any(|constraint| match constraint {
            super::SystemConstraint::ForbidSameRoom { a: left, b: right }
            | super::SystemConstraint::ForbidSameStation { a: left, b: right } => {
                assignment
                    .operators_in(&room.id)
                    .iter()
                    .any(|operator| operator.name == *left)
                    && assignment
                        .operators_in(&room.id)
                        .iter()
                        .any(|operator| operator.name == *right)
            }
            _ => false,
        })
}
