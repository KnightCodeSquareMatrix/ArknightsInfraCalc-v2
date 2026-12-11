use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{AssignBaseOptions, BaseBlueprint, FacilityKind, TradeRolePreference};
use crate::mood::{resolve_mood_model, MoodModel};
use crate::operbox::OperBox;
use crate::pool::build_trade_pool;
use crate::skill_table::SkillTable;
use crate::trade::efficiency::{RIIC_GOLD_VALUE_WEIGHT, RIIC_TRADE_LMD_WEIGHT};
use crate::trade::legality::witch_core_station_ok;
use crate::trade::shortcut::match_witch_group_shortcut;

use super::super::fiammetta_events;
use super::super::rotation_types::{
    DailyProduction, ShiftEfficiencies, ShiftTransition, TeamRotationReport, TeamShiftResult,
    TimedRotationProfile,
};
use super::*;

fn daily_trade_saved_gold_for_efficiencies<'a>(
    shifts: impl IntoIterator<Item = (f64, &'a ShiftEfficiencies)>,
) -> f64 {
    let shifts: Vec<_> = shifts.into_iter().collect();
    let total_hours: f64 = shifts.iter().map(|(hours, _)| *hours).sum();
    if total_hours <= 0.0 {
        return 0.0;
    }
    shifts
        .into_iter()
        .map(|(hours, efficiencies)| {
            let weight = hours / total_hours;
            let shift_saved_gold: f64 = efficiencies
                .room_lines
                .iter()
                .map(|line| line.gold_equivalent_efficiency.as_f64().max(0.0) * 10_000.0)
                .sum();
            shift_saved_gold * weight
        })
        .sum()
}

/// 计算贸易站等效省赤金的 24h 日均当量（仅用于菲亚 N/A/B 候选终评比较）。
///
/// 不修改 `report.daily.production.pure_gold` 或任何对外 DTO 字段。
/// `finalize_timed_rotation` 完成后，各班 `room_lines` 中的 `gold_equivalent_efficiency`
/// 已含菲亚续段修正；乘以 `10_000.0` 再按班次时长加权得到日均省赤金。
pub(super) fn daily_trade_saved_gold(report: &TeamRotationReport) -> f64 {
    daily_trade_saved_gold_for_efficiencies(
        report
            .shifts
            .iter()
            .map(|shift| (shift.duration_hours, &shift.efficiencies)),
    )
}

/// 知识库改良无人机 `0.5 : 0.8 : 1` 经验当量综合价值公式（含贸易省赤金 `saved_gold`）。
pub(super) fn daily_production_kb_value(prod: &DailyProduction, saved_gold: f64) -> f64 {
    RIIC_TRADE_LMD_WEIGHT * prod.lmd
        + RIIC_GOLD_VALUE_WEIGHT * (prod.pure_gold + saved_gold)
        + prod.battle_records
        + 33.33 * prod.orundum
        + 333.33 * prod.originium_shards
}

/// N/A/B 三候选各自独立完整求解后的唯一策略价值。
///
/// 按知识库改良无人机 `0.5 : 0.8 : 1` 经验当量口径统一折算（含贸易省赤金 `saved_gold`），
/// 并在比较前先按完整轮换周期归一到 24h。该值只用于菲亚候选比较，不改变报告中的原始产物字段。
pub(super) fn fiammetta_candidate_value(report: &TeamRotationReport) -> f64 {
    daily_production_kb_value(&report.daily.production, daily_trade_saved_gold(report))
}

/// 在 `finalize_timed_rotation` 之前基于各班 `assignment` 与菲亚续段标记重算完整 `kb_value`。
/// 严格复用与 `finalize_timed_rotation` 一致的效率与续段评分函数。
pub(super) fn shifts_kb_value(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    table: &SkillTable,
    shifts: &[TeamShiftResult],
    mood_model: Option<&MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<f64> {
    cancel.check()?;
    let mut scored_efficiencies = Vec::with_capacity(shifts.len());
    for shift in shifts {
        cancel.check()?;
        let mut assignment = shift.assignment.clone();
        assignment.sort_trade_gold_flow_operators(blueprint);
        let efficiencies = if shift.transition == ShiftTransition::FiammettaOnly {
            let target_room = shift.fiammetta.as_ref().map(|action| &action.room_id);
            score_fiammetta_continuation(
                blueprint,
                &assignment,
                instances,
                table,
                target_room,
                mood_model,
                cancel,
            )?
        } else {
            super::super::base_rotation::evaluate_base_assignment_efficiencies_with_model_and_cancel(
                blueprint,
                &assignment,
                instances,
                table,
                shift.duration_hours,
                mood_model,
                cancel,
            )?
        };
        scored_efficiencies.push((shift.duration_hours, efficiencies));
    }
    let refs: Vec<(f64, &ShiftEfficiencies)> = scored_efficiencies
        .iter()
        .map(|(hours, efficiencies)| (*hours, efficiencies))
        .collect();
    let production = super::super::average_assignment_production(blueprint, &refs);
    let saved_gold = daily_trade_saved_gold_for_efficiencies(refs);
    Ok(daily_production_kb_value(&production, saved_gold))
}

/// A 分支 trade_core 偏好的 alternative id。按 D4 降级：单金单贸易站 153 布局优先
/// 可露希尔；其余布局优先但书；以候选干员实际拥有情况为准（但书任意练度或
/// 可露希尔精二）。返回 None 表示无合法单核心目标。
pub(super) fn fiammetta_a_core_preference(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
) -> Option<(&'static str, &'static str)> {
    let single_gold_trade = blueprint.count_facility(FacilityKind::TradePost) == 1
        && blueprint.trade_station_scenario().gold_order_stations == 1;
    let closure_ready = operbox.elite_of("可露希尔").is_some_and(|elite| elite >= 2);
    let docus_ready = operbox.owns("但书");
    if single_gold_trade {
        if closure_ready {
            return Some(("trade_core", "single_trade_closure"));
        }
        if docus_ready {
            return Some(("trade_core", "single_trade_docus_fallback"));
        }
        return None;
    }
    if docus_ready {
        return Some(("trade_core", "multi_trade_docus"));
    }
    if closure_ready {
        return Some(("trade_core", "multi_trade_closure_fallback"));
    }
    None
}

/// B 分支资格（D5）：存在三级金单贸易站，且 `match_witch_group_shortcut` 能判定
/// 合法完整龙巫组（巫恋 + 龙舌兰 + 合法裁缝 β/α/白板）。合法组合判定完全复用
/// 既有 shortcut，不手搓第二套条件；条件不足直接放弃 B，不降级单人。
pub(super) fn fiammetta_b_eligible(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<bool> {
    if !operbox.owns("巫恋") || !operbox.owns("龙舌兰") {
        return Ok(false);
    }
    let trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let Some(witch) = trade_pool.entry("巫恋") else {
        return Ok(false);
    };
    let Some(tequila) = trade_pool.entry("龙舌兰") else {
        return Ok(false);
    };
    let witch_op = witch.to_trade_operator();
    let tequila_op = tequila.to_trade_operator();
    let room_exists = blueprint
        .rooms
        .iter()
        .any(|room| room.kind == FacilityKind::TradePost && witch_core_station_ok(room));
    if !room_exists {
        return Ok(false);
    }
    let mut has_tailor = false;
    for entry in &trade_pool.entries {
        if entry.name == "巫恋" || entry.name == "龙舌兰" {
            continue;
        }
        if match_witch_group_shortcut(
            &[
                witch_op.clone(),
                tequila_op.clone(),
                entry.to_trade_operator(),
            ],
            table,
            3,
        )?
        .is_some()
        {
            has_tailor = true;
            break;
        }
    }
    Ok(has_tailor)
}

/// A 分支资格（D5）：存在金单贸易站，且但书任意练度或可露希尔精二至少其一。
pub(super) fn fiammetta_a_eligible(blueprint: &BaseBlueprint, operbox: &OperBox) -> bool {
    if blueprint.trade_station_scenario().gold_order_stations == 0 {
        return false;
    }
    operbox.owns("但书") || operbox.elite_of("可露希尔").is_some_and(|elite| elite >= 2)
}

pub(super) fn validate_relaxed_action_dependencies(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
    relaxed: &[&str],
) -> Result<()> {
    for target in relaxed {
        let owners = report
            .teams
            .iter()
            .filter(|team| team.operators.iter().any(|name| name == target))
            .count();
        let works = report
            .shifts
            .iter()
            .filter(|shift| {
                shift
                    .assignment
                    .work_position_operator_names(blueprint)
                    .contains(*target)
            })
            .count();
        if owners > 1 || works == report.shifts.len() {
            if !report.shifts.iter().any(|shift| {
                shift
                    .fiammetta
                    .as_ref()
                    .is_some_and(|action| action.target == *target)
            }) {
                return Err(Error::FiammettaCandidateUnavailable(format!(
                    "relaxed target {target} has no accepted action"
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn reject_fiammetta_candidate(error: Error) -> Result<()> {
    match error {
        Error::FiammettaCandidateUnavailable(_) => Ok(()),
        error => Err(error),
    }
}

/// ABC 三班菲亚固定策略分支适配层。
///
/// N/A/B 各自完整求解并通过最终化后才比较；合法 N 在平局时优先。
/// 无合法 N 时继续独立 A/B，但未知错误不能被当作候选不可行吞掉。
/// `gamma_relaxed` 放行续命目标，A 的 `system_preferences` 偏好贸易核心。
pub fn schedule_abc_rotation_candidates(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    profile: TimedRotationProfile,
) -> Result<TeamRotationReport> {
    let shift_hours = match profile {
        TimedRotationProfile::Abc12_6_6 => [12.0, 6.0, 6.0],
        TimedRotationProfile::Abc12_12_12 => [12.0, 12.0, 12.0],
        _ => {
            return Err(Error::msg(
                "schedule_abc_rotation_candidates only supports ABC profiles",
            ))
        }
    };
    schedule_abc_rotation_candidates_with_timing(
        blueprint,
        operbox,
        instances,
        table,
        options,
        shift_hours,
        profile,
        None,
    )
}

pub(super) fn schedule_abc_rotation_candidates_with_timing(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    shift_hours: [f64; 3],
    profile: TimedRotationProfile,
    input_order_offset: Option<usize>,
) -> Result<TeamRotationReport> {
    options.cancel.check()?;
    let _memo_scope = crate::search::ensure_search_memo_scope();
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    let mood_model = resolve_mood_model(options.mood_model.as_deref())?;
    let normalized_options = options.with_resolved_mood(mood_model)?;
    let options = &normalized_options;
    let initial_mood = options.resolved_mood(mood_model)?;
    let a_eligible = fiammetta_a_eligible(blueprint, operbox);
    let b_eligible = fiammetta_b_eligible(blueprint, operbox, instances, table)?;
    let finish_candidate = |mut report: RotationDraft, fiammetta_enable: bool| {
        if let Some(offset) = input_order_offset {
            restore_input_shift_order(&mut report, offset)?;
        }
        complete_timed_rotation(
            blueprint,
            operbox,
            instances,
            table,
            initial_mood,
            fiammetta_enable,
            report,
            &options.cancel,
        )
    };
    if !options.fiammetta_enable || !operbox.owns(FIAMMETTA_NAME) || (!a_eligible && !b_eligible) {
        let mut baseline_options = options.clone();
        baseline_options.fiammetta_enable = false;
        let report = schedule_abc_rotation(
            blueprint,
            operbox,
            instances,
            table,
            &baseline_options,
            shift_hours,
            false,
            AbyssalShortShiftPolicy::default_for(profile),
            profile,
            &[],
            &[],
            true,
            input_order_offset,
        )
        .and_then(|report| finish_candidate(report, false))?;
        write_candidate_report(options.fiammetta_candidates_out.as_deref(), "N", &report);
        return Ok(report);
    }

    let mut baseline_options = options.clone();
    baseline_options.fiammetta_enable = false;
    let baseline_result = schedule_abc_rotation(
        blueprint,
        operbox,
        instances,
        table,
        &baseline_options,
        shift_hours,
        false,
        AbyssalShortShiftPolicy::default_for(profile),
        profile,
        &[],
        &[],
        true,
        input_order_offset,
    )
    .and_then(|report| finish_candidate(report, false));
    let (mut winner, baseline_error) = match baseline_result {
        Ok(baseline) => {
            write_candidate_report(options.fiammetta_candidates_out.as_deref(), "N", &baseline);
            let value = fiammetta_candidate_value(&baseline);
            eprintln!(
                "[fiammetta-candidate] N {} trade={} manufacture={} production={:?} value={value:.3} targets=[]",
                profile.cli_name(),
                baseline.daily.trade,
                baseline.daily.manufacture,
                baseline.daily.production,
            );
            (Some(baseline), None)
        }
        Err(error) => return Err(error),
    };
    let baseline_for_tie = winner.clone();
    let mut winner_value = winner
        .as_ref()
        .map_or(f64::NEG_INFINITY, fiammetta_candidate_value);
    let mut winner_value_tied = false;
    let mut winner_targets = Vec::<String>::new();

    if a_eligible {
        options.cancel.check()?;
        let mut a_options = options.clone();
        if let Some((system, alternative)) = fiammetta_a_core_preference(blueprint, operbox) {
            a_options
                .system_preferences
                .insert(system.to_string(), alternative.to_string());
        }
        let relaxed: Vec<&str> = if operbox.owns("但书") {
            vec!["但书", "可露希尔"]
        } else {
            vec!["可露希尔"]
        };
        let a_targets: Vec<&str> = if operbox.owns("但书") {
            vec!["但书", "可露希尔"]
        } else {
            vec!["可露希尔"]
        };
        match schedule_abc_rotation(
            blueprint,
            operbox,
            instances,
            table,
            &a_options,
            shift_hours,
            false,
            AbyssalShortShiftPolicy::default_for(profile),
            profile,
            &relaxed,
            &[],
            true,
            input_order_offset,
        )
        .and_then(|mut candidate| {
            let initial_mood = candidate.auxiliary_initial_mood;
            attach_fiammetta_target_actions(
                blueprint,
                operbox,
                instances,
                table,
                profile,
                &a_targets,
                &mut candidate.shifts,
                options.mood_model.as_deref(),
                initial_mood,
            )
            .and_then(|_| {
                if let Some(offset) = input_order_offset {
                    restore_input_shift_order(&mut candidate, offset)?;
                }
                prepare_rotation_state(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    &mut candidate,
                    true,
                    &options.cancel,
                )?;
                validate_relaxed_action_dependencies(blueprint, &candidate, &a_targets)?;
                finalize_timed_rotation(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    initial_mood,
                    true,
                    candidate,
                    &options.cancel,
                )
            })
        }) {
            Ok(candidate) => {
                write_candidate_report(
                    options.fiammetta_candidates_out.as_deref(),
                    "A",
                    &candidate,
                );
                let value = fiammetta_candidate_value(&candidate);
                let targets = candidate_target_names(&candidate);
                eprintln!(
                    "[fiammetta-candidate] A {} trade={} manufacture={} production={:?} value={value:.3} targets={targets:?}",
                    profile.cli_name(),
                    candidate.daily.trade,
                    candidate.daily.manufacture,
                    candidate.daily.production,
                );
                if value > winner_value + 1e-9 {
                    winner = Some(candidate);
                    winner_value = value;
                    winner_value_tied = false;
                    winner_targets = targets;
                } else if (value - winner_value).abs() <= 1e-9 {
                    winner_value_tied = true;
                }
            }
            Err(error) => {
                eprintln!(
                    "[fiammetta-candidate] A {} rejected reason={error}",
                    profile.cli_name()
                );
                reject_fiammetta_candidate(error)?;
            }
        }
    }

    if b_eligible {
        let mut b_options = options.clone();
        b_options.trade_role_preference = Some(TradeRolePreference::Witch);
        let relaxed: Vec<&str> = vec!["巫恋", "龙舌兰"];
        match schedule_abc_rotation(
            blueprint,
            operbox,
            instances,
            table,
            &b_options,
            shift_hours,
            false,
            AbyssalShortShiftPolicy::default_for(profile),
            profile,
            &relaxed,
            &["trade_core"],
            true,
            input_order_offset,
        )
        .and_then(|mut candidate| {
            let initial_mood = candidate.auxiliary_initial_mood;
            attach_fiammetta_target_actions(
                blueprint,
                operbox,
                instances,
                table,
                profile,
                &relaxed,
                &mut candidate.shifts,
                options.mood_model.as_deref(),
                initial_mood,
            )
            .and_then(|_| {
                if let Some(offset) = input_order_offset {
                    restore_input_shift_order(&mut candidate, offset)?;
                }
                prepare_rotation_state(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    &mut candidate,
                    true,
                    &options.cancel,
                )?;
                validate_relaxed_action_dependencies(blueprint, &candidate, &relaxed)?;
                finalize_timed_rotation(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    initial_mood,
                    true,
                    candidate,
                    &options.cancel,
                )
            })
        }) {
            Ok(candidate) => {
                write_candidate_report(
                    options.fiammetta_candidates_out.as_deref(),
                    "B",
                    &candidate,
                );
                let value = fiammetta_candidate_value(&candidate);
                let targets = candidate_target_names(&candidate);
                eprintln!(
                    "[fiammetta-candidate] B {} trade={} manufacture={} production={:?} value={value:.3} targets={targets:?}",
                    profile.cli_name(),
                    candidate.daily.trade,
                    candidate.daily.manufacture,
                    candidate.daily.production,
                );
                if value > winner_value + 1e-9 {
                    winner = Some(candidate);
                    winner_value = value;
                    winner_value_tied = false;
                    winner_targets = targets;
                } else if (value - winner_value).abs() <= 1e-9 {
                    winner_value_tied = true;
                }
            }
            Err(error) => {
                eprintln!(
                    "[fiammetta-candidate] B {} rejected reason={error}",
                    profile.cli_name()
                );
                reject_fiammetta_candidate(error)?;
            }
        }
    }

    if let Some(baseline) = baseline_for_tie {
        if winner_value_tied && (winner_value - fiammetta_candidate_value(&baseline)).abs() <= 1e-9
        {
            winner = Some(baseline);
            winner_targets.clear();
        }
    }
    let winner = winner.ok_or_else(|| {
        baseline_error.unwrap_or_else(|| Error::msg("no legal baseline or Fiammetta candidate"))
    })?;
    let value = fiammetta_candidate_value(&winner);
    eprintln!(
        "[fiammetta-candidate] winner {} trade={} manufacture={} production={:?} value={value:.3} targets={winner_targets:?}",
        winner.profile.cli_name(),
        winner.daily.trade,
        winner.daily.manufacture,
        winner.daily.production,
    );
    Ok(winner)
}

pub(super) fn candidate_target_names(report: &TeamRotationReport) -> Vec<String> {
    report
        .shifts
        .iter()
        .filter_map(|shift| shift.fiammetta.as_ref())
        .map(|action| action.target.clone())
        .collect()
}

/// 把最终化后的候选排班报告写入指定目录（N.json / A.json / B.json）。
/// 仅用于调试与对比；`value_policy` 记为 `saved_gold` 计入且按知识库 `0.5 : 0.8 : 1` 经验当量口径。
/// 目录不存在时创建，写入失败不阻断主流程。
pub(super) fn write_candidate_report(
    directory: Option<&std::path::Path>,
    name: &str,
    report: &TeamRotationReport,
) {
    let Some(directory) = directory else {
        return;
    };
    let Ok(()) = std::fs::create_dir_all(directory) else {
        return;
    };
    let value = fiammetta_candidate_value(report);
    let saved_gold = daily_trade_saved_gold(report);
    let payload = serde_json::json!({
        "schema_version": 1,
        "candidate": name,
        "value_policy": {
            "policy": "0.5 : 0.8 : 1 empirical equivalent with saved_gold",
            "lmd": RIIC_TRADE_LMD_WEIGHT,
            "pure_gold": RIIC_GOLD_VALUE_WEIGHT,
            "saved_gold": RIIC_GOLD_VALUE_WEIGHT,
            "battle_records": 1.0,
            "orundum": 33.33,
            "originium_shards": 333.33
        },
        "saved_gold": saved_gold,
        "value": value,
        "daily_production": report.daily.production,
        "report": report
    });
    let Ok(json) = serde_json::to_string_pretty(&payload) else {
        return;
    };
    let _ = std::fs::write(directory.join(format!("{name}.json")), json);
}

/// 按顺序尝试，每个目标至多写入一次，不改 assignment、不 refill。
/// 通过 `fiammetta_events::try_accept_action`（按菲亚自律速率复演 `Timeline` 并校验目标当班在岗）
/// 在可用动作槽位上逐个确认动作，最后由 `validate_fiammetta_continuous_targets` 兜底目标全班在岗。
#[allow(clippy::too_many_arguments)]
pub(super) fn attach_fiammetta_target_actions(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    profile: TimedRotationProfile,
    targets: &[&str],
    shifts: &mut [TeamShiftResult],
    mood_model: Option<&MoodModel>,
    initial_mood: f64,
) -> Result<()> {
    if !operbox.owns(FIAMMETTA_NAME) {
        return Err(Error::msg(
            "fiammetta target actions require owned Fiammetta",
        ));
    }
    let slots = fiammetta_action_slots_for_shifts(profile, shifts);
    if slots.is_empty() || targets.is_empty() {
        return Ok(());
    }
    let mood_model = resolve_mood_model(mood_model)?;
    let action_budget = slots.len();
    let requires_continuous_target = matches!(
        profile,
        TimedRotationProfile::Abc12_6_6
            | TimedRotationProfile::Abc12_12_12
            | TimedRotationProfile::GenericAbc
            | TimedRotationProfile::Fiammetta8_8_4_4
    );
    let mut used_slots = 0usize;
    let mut consumed_shifts = HashSet::new();
    for target in targets {
        if used_slots >= action_budget {
            break;
        }
        if requires_continuous_target
            && shifts.iter().any(|shift| {
                fiammetta_assignment_target_room(blueprint, &shift.assignment, target).is_none()
            })
        {
            continue;
        }
        let Some(slot) = slots.iter().copied().find(|slot| {
            !consumed_shifts.contains(slot)
                && shifts[*slot].assignment.iter_rooms().any(|room| {
                    blueprint.room(&room.room_id).is_some_and(|spec| {
                        matches!(spec.kind, FacilityKind::TradePost | FacilityKind::Factory)
                    }) && room
                        .operators
                        .iter()
                        .any(|operator| operator.name == *target)
                })
        }) else {
            continue;
        };
        let Some(room_id) = shifts[slot].assignment.iter_rooms().find_map(|room| {
            blueprint
                .room(&room.room_id)
                .filter(|spec| matches!(spec.kind, FacilityKind::TradePost | FacilityKind::Factory))
                .and_then(|_| {
                    room.operators
                        .iter()
                        .any(|operator| operator.name == *target)
                        .then(|| room.room_id.clone())
                })
        }) else {
            continue;
        };
        if !fiammetta_events::try_accept_action(
            shifts,
            slot,
            target,
            &room_id,
            &mood_model,
            blueprint,
            instances,
            table,
            initial_mood,
        )? {
            continue;
        }
        consumed_shifts.insert(slot);
        used_slots += 1;
    }
    if used_slots == 0 {
        return Err(Error::FiammettaCandidateUnavailable(
            "no ready fiammetta target action".into(),
        ));
    }
    validate_fiammetta_continuous_targets(blueprint, profile, shifts)
        .map_err(|error| Error::FiammettaCandidateUnavailable(error.to_string()))?;
    Ok(())
}
