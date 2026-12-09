use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind};
use crate::layout::deferred_support::{four_gold_meeting_durin_budget, is_durin};
use crate::layout::{OccupancyState, SeatOrigin};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;

use super::super::AssignBaseOptions;

/// 用未占用干员填满所有会客室（每间两人）。
///
/// 选人顺序：
/// 1. 优先选择会客室线索搜集速度加成最高、且尚未被本班占用的干员（按
///    `evaluate_meeting` 的 `skill_speed_bonus_pct` 排序，搭档条件在两人一起
///    求值时自然生效）；
/// 2. 没有可用的会客室技能干员时，兜底选取任意空闲干员；
/// 3. 空余位置不足时保持空位（导出层按 `autofill` 提示）。
///
/// 本阶段只消费生产域分配后剩余的空闲干员，不进入任何生产域评分。
pub(super) fn assign_meeting_rooms(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let registry = crate::support_facility::SupportRegistry::load_default_shared()?;
    let extra_recruit_slots = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::Office)
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let elapsed_hours = options.shift_hours;
    let effective_mood = options.effective_mood()?;
    let layout = super::super::run::resolve_work_layout(
        blueprint, assignment, operbox, instances, table, options, occupancy, false,
    )?;

    let roster = operbox.roster_for_facility(crate::layout::FacilityKind::MeetingRoom);
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == crate::layout::FacilityKind::MeetingRoom)
    {
        options.cancel.check()?;
        let mut operators = assignment.operators_in(&room.id).to_vec();
        while operators.len() < room.operator_capacity() {
            let mut durin_excluded = occupancy.project_blocking_names(None);
            durin_excluded.insert("菲亚梅塔".to_owned());
            let durin_budget = four_gold_meeting_durin_budget(
                blueprint,
                assignment,
                operbox,
                instances,
                &durin_excluded,
            );
            let winter_available = operators
                .iter()
                .any(|operator| operator.name == "忍冬" && operator.elite >= 2)
                || roster.names().any(|name| {
                    !occupancy.is_blocked(name.as_str(), Some(FacilityKind::MeetingRoom), false)
                        && name == "忍冬"
                        && roster
                            .progress(name)
                            .is_some_and(|progress| progress.elite >= 2)
                });
            let candidate_names = roster
                .names()
                .filter(|name| {
                    name.as_str() != "铃兰"
                        || operators
                            .iter()
                            .any(|op| op.name == "忍冬" && op.elite >= 2)
                })
                .filter(|name| {
                    !occupancy.is_blocked(name.as_str(), Some(FacilityKind::MeetingRoom), false)
                })
                .filter_map(|name| roster.progress(name).map(|progress| (name, progress)))
                .filter(|(name, progress)| {
                    durin_budget > 0
                        || !is_durin(instances, name, PromotionTier::from_progress(*progress))
                })
                .collect::<Vec<_>>();

            // 空房先比较完整的双人组合，避免第一席用哨兵评分时丢掉
            // 忍冬精二与铃兰同室的 +30% 条件收益。
            if operators.is_empty() && room.operator_capacity() >= 2 {
                let mut pair_candidates = candidate_names
                    .iter()
                    .filter(|(name, progress)| {
                        registry.entries.iter().any(|entry| {
                            entry.facility == crate::support_facility::SupportFacility::Meeting
                                && entry.operator == **name
                                && (progress.elite > entry.min_elite
                                    || (progress.elite == entry.min_elite
                                        && (progress.level == 0
                                            || progress.level >= entry.min_level)))
                        })
                    })
                    .map(|(name, progress)| (name.to_string(), *progress))
                    .collect::<Vec<_>>();
                if !options.auto_rotation {
                    let mut fillers = candidate_names
                        .iter()
                        .filter(|(name, _)| {
                            !pair_candidates
                                .iter()
                                .any(|(skill_name, _)| skill_name == *name)
                        })
                        .collect::<Vec<_>>();
                    fillers.sort_by(|(name_a, progress_a), (name_b, progress_b)| {
                        progress_b
                            .elite
                            .cmp(&progress_a.elite)
                            .then_with(|| progress_b.rarity.cmp(&progress_a.rarity))
                            .then_with(|| name_a.cmp(name_b))
                    });
                    pair_candidates.extend(
                        fillers
                            .into_iter()
                            .take(2)
                            .map(|(name, progress)| (name.to_string(), *progress)),
                    );
                }
                if winter_available
                    && !occupancy.is_blocked("铃兰", Some(FacilityKind::MeetingRoom), false)
                {
                    if let Some(progress) = roster.progress("铃兰") {
                        pair_candidates.push(("铃兰".to_string(), progress));
                    }
                }
                let mut best_pair: Option<(
                    f64,
                    String,
                    String,
                    crate::roster::OperatorProgress,
                    crate::roster::OperatorProgress,
                )> = None;
                for (left_index, (left_name, left_progress)) in pair_candidates.iter().enumerate() {
                    for (right_name, right_progress) in pair_candidates.iter().skip(left_index + 1)
                    {
                        if (left_name.as_str() == "铃兰" && right_name.as_str() != "忍冬")
                            || (right_name.as_str() == "铃兰" && left_name.as_str() != "忍冬")
                        {
                            continue;
                        }
                        if durin_budget < 2 {
                            let pair_durins = usize::from(is_durin(
                                instances,
                                left_name,
                                PromotionTier::from_progress(*left_progress),
                            )) + usize::from(is_durin(
                                instances,
                                right_name,
                                PromotionTier::from_progress(*right_progress),
                            ));
                            if pair_durins > durin_budget {
                                continue;
                            }
                        }
                        let support_ops = vec![
                            crate::support_facility::SupportOperator {
                                name: left_name.to_string(),
                                elite: left_progress.elite,
                                rarity: left_progress.rarity,
                                level: left_progress.level,
                                mood: effective_mood.max(0.0),
                            },
                            crate::support_facility::SupportOperator {
                                name: right_name.to_string(),
                                elite: right_progress.elite,
                                rarity: right_progress.rarity,
                                level: right_progress.level,
                                mood: effective_mood.max(0.0),
                            },
                        ];
                        let candidate_hours = layout.evaluation_hours(elapsed_hours)?;
                        let eval = crate::meeting::evaluate_meeting_view(
                            &crate::support_facility::SupportRoomView {
                                facility: crate::support_facility::SupportFacility::Meeting,
                                operators: &support_ops,
                                capacity: room.operator_capacity(),
                                extra_recruit_slots,
                                elapsed_hours: candidate_hours,
                                external_speed_bonus_pct: 0.0,
                                layout: &layout,
                            },
                            &registry,
                        )?;
                        let score = eval.skill_speed_bonus_pct;
                        if options.auto_rotation {
                            let eval_with_dummy = |replace_idx: usize| -> Result<f64> {
                                let mut dummy_ops = support_ops.clone();
                                dummy_ops[replace_idx].name =
                                    format!("\0meeting-dummy-{replace_idx}");
                                Ok(crate::meeting::evaluate_meeting_view(
                                    &crate::support_facility::SupportRoomView {
                                        facility: crate::support_facility::SupportFacility::Meeting,
                                        operators: &dummy_ops,
                                        capacity: room.operator_capacity(),
                                        extra_recruit_slots,
                                        elapsed_hours: candidate_hours,
                                        external_speed_bonus_pct: 0.0,
                                        layout: &layout,
                                    },
                                    &registry,
                                )?
                                .skill_speed_bonus_pct)
                            };
                            // 组合中两人都必须相对同稀有度同精英化白板带来严格正边际技能收益
                            // （自然保留忍冬+铃兰这类搭档触发组合，同时过滤无会客技能白板）。
                            if score <= eval_with_dummy(0)? + 1e-9
                                || score <= eval_with_dummy(1)? + 1e-9
                            {
                                continue;
                            }
                        }
                        let ordered = if left_name <= right_name {
                            (left_name, right_name, left_progress, right_progress)
                        } else {
                            (right_name, left_name, right_progress, left_progress)
                        };
                        if best_pair.as_ref().is_none_or(|best| {
                            score > best.0
                                || (score == best.0
                                    && (ordered.0.as_str(), ordered.1.as_str())
                                        < (best.1.as_str(), best.2.as_str()))
                        }) {
                            best_pair = Some((
                                score,
                                ordered.0.to_string(),
                                ordered.1.to_string(),
                                *ordered.2,
                                *ordered.3,
                            ));
                        }
                    }
                }
                if let Some((pair_score, left_name, right_name, left_progress, right_progress)) =
                    best_pair
                {
                    if !options.auto_rotation || pair_score > 0.0 {
                        occupancy.mark_seat(
                            left_name.clone(),
                            room.id.clone(),
                            FacilityKind::MeetingRoom,
                            SeatOrigin::PipelineFill,
                        );
                        occupancy.mark_seat(
                            right_name.clone(),
                            room.id.clone(),
                            FacilityKind::MeetingRoom,
                            SeatOrigin::PipelineFill,
                        );
                        operators.push(crate::layout::AssignedOperator::from_progress(
                            &left_name,
                            left_progress,
                        ));
                        operators.push(crate::layout::AssignedOperator::from_progress(
                            &right_name,
                            right_progress,
                        ));
                        continue;
                    }
                }
            }

            let mut best: Option<(f64, String, crate::roster::OperatorProgress)> = None;
            for (name, progress) in candidate_names {
                if occupancy.is_blocked(name.as_str(), Some(FacilityKind::MeetingRoom), false) {
                    continue;
                }
                if operators.iter().any(|op| op.name == *name) {
                    continue;
                }
                // 会客室总是两人同房：候选评分用哨兵补足第二席，使
                // `SpeedIfSolo` 失效（solo 加成在双人房不生效），
                // `SpeedIfPartner` 搭档加成按哨兵不匹配记 0。
                let mut support_ops: Vec<_> = operators
                    .iter()
                    .map(|op| crate::support_facility::SupportOperator {
                        name: op.name.clone(),
                        elite: op.elite,
                        rarity: op.rarity,
                        level: op.level,
                        mood: f64::from(op.work_mood.unwrap_or(effective_mood.max(0.0) as u8)),
                    })
                    .chain(std::iter::once(crate::support_facility::SupportOperator {
                        name: name.clone(),
                        elite: progress.elite,
                        rarity: progress.rarity,
                        level: progress.level,
                        mood: effective_mood.max(0.0),
                    }))
                    .collect();
                if support_ops.len() < room.operator_capacity() {
                    support_ops.push(crate::support_facility::SupportOperator {
                        name: "\0meeting-partner-sentinel".to_string(),
                        elite: 0,
                        rarity: 0,
                        level: 1,
                        mood: effective_mood.max(0.0),
                    });
                }
                let mut members = operators.clone();
                members.push(crate::layout::AssignedOperator::from_progress(
                    name, progress,
                ));
                let candidate_hours = layout.evaluation_hours(elapsed_hours)?;
                let eval = crate::meeting::evaluate_meeting_view(
                    &crate::support_facility::SupportRoomView {
                        facility: crate::support_facility::SupportFacility::Meeting,
                        operators: &support_ops,
                        capacity: room.operator_capacity(),
                        extra_recruit_slots,
                        elapsed_hours: candidate_hours,
                        external_speed_bonus_pct: 0.0,
                        layout: &layout,
                    },
                    &registry,
                )?;
                let score = eval.skill_speed_bonus_pct;
                if options.auto_rotation {
                    let mut dummy_ops = support_ops.clone();
                    dummy_ops[operators.len()].name = "\0meeting-dummy".to_string();
                    let dummy_score = crate::meeting::evaluate_meeting_view(
                        &crate::support_facility::SupportRoomView {
                            facility: crate::support_facility::SupportFacility::Meeting,
                            operators: &dummy_ops,
                            capacity: room.operator_capacity(),
                            extra_recruit_slots,
                            elapsed_hours: candidate_hours,
                            external_speed_bonus_pct: 0.0,
                            layout: &layout,
                        },
                        &registry,
                    )?
                    .skill_speed_bonus_pct;
                    if score <= dummy_score + 1e-9 {
                        continue;
                    }
                }
                if best.as_ref().is_none_or(|(best_score, best_name, _)| {
                    score > *best_score || (score == *best_score && *name < *best_name)
                }) {
                    best = Some((score, name.clone(), progress));
                }
            }
            let Some((best_score, name, progress)) = best else {
                break;
            };
            if options.auto_rotation && best_score <= 0.0 {
                break;
            }
            occupancy.mark_seat(
                name.clone(),
                room.id.clone(),
                FacilityKind::MeetingRoom,
                SeatOrigin::PipelineFill,
            );
            operators.push(crate::layout::AssignedOperator::from_progress(
                &name, progress,
            ));
        }
        if !operators.is_empty() {
            assignment.set_room(room.id.clone(), operators);
        }
    }
    Ok(())
}
