//! 人力办公室：读取全局资源池的 consumer（不影响贸易/制造算分）。

mod input;
mod interpreter;

pub use input::{OfficeOperator, OfficeRoomInput};
pub(crate) use interpreter::solve_office_with_layout;
pub use interpreter::{solve_office, OfficeResult};

use crate::support_facility::{
    evaluate_support_room, evaluate_support_room_view, SupportFacility, SupportRegistry,
    SupportRoomInput, SupportRoomResult, SupportRoomView,
};

pub fn evaluate_office(
    input: &SupportRoomInput,
    registry: &SupportRegistry,
) -> Result<SupportRoomResult> {
    if input.facility != SupportFacility::Office {
        return Err(crate::error::Error::msg(
            "office evaluator requires office input",
        ));
    }
    evaluate_support_room(input, registry)
}

pub(crate) fn evaluate_office_view(
    input: &SupportRoomView<'_>,
    registry: &SupportRegistry,
) -> Result<SupportRoomResult> {
    if input.facility != SupportFacility::Office {
        return Err(crate::error::Error::msg(
            "office evaluator requires office input",
        ));
    }
    evaluate_support_room_view(input, registry)
}

use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::{AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;

pub(crate) fn eligible_candidates(
    operbox: &crate::operbox::OperBox,
    excluded: &std::collections::HashSet<String>,
) -> Vec<AssignedOperator> {
    let roster = operbox.roster_for_facility(FacilityKind::Office);
    let winter_available = roster.names().any(|name| {
        !excluded.contains(name.as_str())
            && name == "忍冬"
            && roster
                .progress(name)
                .is_some_and(|progress| progress.elite >= 2)
    });
    let mut candidates: Vec<_> = roster
        .names()
        .filter(|name| !excluded.contains(name.as_str()))
        .filter(|name| name.as_str() != "铃兰" || winter_available)
        .filter_map(|name| {
            roster
                .progress(name)
                .map(|progress| AssignedOperator::from_progress(name, progress))
        })
        .collect();
    candidates.sort_by(|a, b| a.name.cmp(&b.name));
    candidates
}

pub(crate) fn rank_candidates(
    blueprint: &BaseBlueprint,
    operbox: &crate::operbox::OperBox,
    layout: &LayoutContext,
    mood: f64,
    shift_hours: f64,
    excluded: &std::collections::HashSet<String>,
) -> Vec<AssignedOperator> {
    rank_candidates_inner(
        blueprint,
        operbox,
        layout,
        mood,
        shift_hours,
        excluded,
        false,
    )
}

pub(crate) fn rank_positive_candidates(
    blueprint: &BaseBlueprint,
    operbox: &crate::operbox::OperBox,
    layout: &LayoutContext,
    mood: f64,
    shift_hours: f64,
    excluded: &std::collections::HashSet<String>,
) -> Vec<AssignedOperator> {
    rank_candidates_inner(
        blueprint,
        operbox,
        layout,
        mood,
        shift_hours,
        excluded,
        true,
    )
}

fn rank_candidates_inner(
    blueprint: &BaseBlueprint,
    operbox: &crate::operbox::OperBox,
    layout: &LayoutContext,
    mood: f64,
    shift_hours: f64,
    excluded: &std::collections::HashSet<String>,
    require_positive_score: bool,
) -> Vec<AssignedOperator> {
    let extra_recruit_slots = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let mut registry = None;
    let mut candidates: Vec<_> = eligible_candidates(operbox, excluded)
        .into_iter()
        .filter_map(|op| {
            let registry = registry.get_or_insert_with(|| {
                SupportRegistry::load_default_shared()
                    .expect("support registry loads in office candidate build")
            });
            let hours = layout.evaluation_hours(shift_hours).ok()?;
            let operators = [crate::support_facility::SupportOperator {
                name: op.name.clone(),
                elite: op.elite,
                rarity: op.rarity,
                level: op.level,
                mood: mood.max(0.0),
            }];
            let score = evaluate_office_view(
                &SupportRoomView {
                    facility: SupportFacility::Office,
                    operators: &operators,
                    capacity: 1,
                    extra_recruit_slots,
                    elapsed_hours: hours,
                    external_speed_bonus_pct: 0.0,
                    layout,
                },
                registry,
            )
            .map(|result| result.skill_speed_bonus_pct)
            .unwrap_or(0.0);
            if require_positive_score && score <= 0.0 {
                return None;
            }
            Some((score, op))
        })
        .collect();
    candidates.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.name.cmp(&right.name))
    });
    candidates
        .into_iter()
        .map(|(_, operator)| operator)
        .collect()
}

pub fn apply_office_to_layout(
    layout: &mut LayoutContext,
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
) {
    let mut best = layout.control_office_hire_spd_pct;
    for room in blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == FacilityKind::Office)
    {
        let operators: Vec<OfficeOperator> = assignment
            .operators_in(&room.id)
            .iter()
            .filter_map(|op| to_office_operator(instances, op).ok())
            .collect();
        if operators.is_empty() {
            continue;
        }
        let result = solve_office_with_layout(&operators, mood, layout, table);
        best = best.max(layout.control_office_hire_spd_pct + result.hire_spd_pct);
    }
    layout.office_hire_spd_pct = best;
}

fn to_office_operator(
    instances: &OperatorInstances,
    op: &AssignedOperator,
) -> Result<OfficeOperator> {
    let tier = PromotionTier::from_elite(op.elite);
    let buff_ids = instances.resolve_office_buff_ids(&op.name, tier);
    if buff_ids.is_empty() {
        return Err(crate::error::Error::msg(format!(
            "no office buff for {}@e{}",
            op.name, op.elite
        )));
    }
    Ok(OfficeOperator {
        name: op.name.clone(),
        elite: op.elite,
        buff_ids,
    })
}

/// 排序由调用方提供；试放始终包含已选成员，模式只负责其准入条件。
pub(crate) fn fill_vacancies(
    assignment: &mut BaseAssignment,
    blueprint: &BaseBlueprint,
    candidates: &[AssignedOperator],
    mut admits: impl FnMut(
        &BaseAssignment,
        &BaseAssignment,
        &crate::layout::RoomBlueprint,
        &AssignedOperator,
    ) -> Result<bool>,
) -> Result<()> {
    let mut used = assignment.occupied_operator_names();
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
    {
        for candidate in candidates {
            if assignment.operators_in(&room.id).len() >= room.operator_capacity() {
                break;
            }
            if used.contains(&candidate.name) {
                continue;
            }
            let mut trial = assignment.clone();
            let mut operators = trial.operators_in(&room.id).to_vec();
            operators.push(candidate.clone());
            trial.set_room(room.id.clone(), operators);
            if admits(assignment, &trial, room, candidate)? {
                *assignment = trial;
                used.insert(candidate.name.clone());
            }
        }
    }
    Ok(())
}
