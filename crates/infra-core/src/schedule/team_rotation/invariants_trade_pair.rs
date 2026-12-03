use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::instances::OperatorInstances;
use crate::layout::{
    resolve_base, AnchorFillPolicy, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind,
    RoomId, RoomProduct,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;
use crate::trade::input::{TradeOrderKind, TradeRoomInput};
use crate::trade::solve_trade_with_shift;

use super::super::rotation_scoring::clear_production_efficiencies;
use super::super::rotation_types::{
    ShiftTransition, TeamLabel, TeamRotationReport, TeamShiftResult,
};
use super::super::shift_bind::team_of_operator;
use super::invariants::FinalInvariantFacts;
use super::*;

pub(super) enum TradeFinalFactOutcome {
    Ready(HashMap<String, (usize, Efficiency, Efficiency)>),
    Issue(String),
}

pub(super) fn prepare_rotation_trade_final_facts(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    full_mood: f64,
) -> Result<Vec<TradeFinalFactOutcome>> {
    let mut outcomes = Vec::with_capacity(report.shifts.len());
    for shift in &report.shifts {
        let outcome = if shift.transition == ShiftTransition::FiammettaOnly {
            let Some(action) = shift.fiammetta.as_ref() else {
                outcomes.push(TradeFinalFactOutcome::Issue(format!(
                    "assert-invariants rotation_trade_final_efficiency: FiammettaOnly shift {} has no action",
                    shift.index + 1
                )));
                continue;
            };
            match (
                direct_trade_final_facts(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    &shift.assignment,
                    8.0,
                    full_mood,
                )?,
                direct_trade_final_facts(
                    blueprint,
                    operbox,
                    instances,
                    table,
                    &shift.assignment,
                    16.0,
                    full_mood,
                )?,
            ) {
                (TradeFinalFactOutcome::Issue(message), _)
                | (_, TradeFinalFactOutcome::Issue(message)) => {
                    TradeFinalFactOutcome::Issue(message)
                }
                (TradeFinalFactOutcome::Ready(first), TradeFinalFactOutcome::Ready(total)) => {
                    let mut combined = HashMap::new();
                    let mut missing_issue = None;
                    for (room_id, (count, total_final, total_paper)) in total {
                        let Some((_, first_final, first_paper)) = first.get(&room_id).copied()
                        else {
                            missing_issue = Some(format!(
                                "assert-invariants rotation_trade_final_efficiency: room {} missing 8h fact in shift {}",
                                room_id,
                                shift.index + 1
                            ));
                            break;
                        };
                        let (final_efficiency, paper_efficiency) = if room_id == action.room_id.0 {
                            (first_final, first_paper)
                        } else {
                            (
                                try_continuation_efficiency(total_final, first_final)?,
                                try_continuation_efficiency(total_paper, first_paper)?,
                            )
                        };
                        combined.insert(room_id, (count, final_efficiency, paper_efficiency));
                    }
                    match missing_issue {
                        Some(message) => TradeFinalFactOutcome::Issue(message),
                        None => TradeFinalFactOutcome::Ready(combined),
                    }
                }
            }
        } else {
            direct_trade_final_facts(
                blueprint,
                operbox,
                instances,
                table,
                &shift.assignment,
                shift.duration_hours,
                full_mood,
            )?
        };
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

/// Recompute the final Trade efficiency from each final assignment without using
/// the report's snapshots or the normal aggregate evaluator. This keeps the
/// final report check independent of the value it is proving.
pub(super) fn assert_rotation_trade_final_efficiency_from_facts(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
    facts: &FinalInvariantFacts<'_>,
    prepared: &[TradeFinalFactOutcome],
) -> Result<()> {
    for (shift, outcome) in report.shifts.iter().zip(prepared) {
        let expected = match outcome {
            TradeFinalFactOutcome::Ready(map) => map,
            TradeFinalFactOutcome::Issue(message) => return Err(Error::msg(message.clone())),
        };

        let mut actual = HashMap::new();
        for line in &shift.efficiencies.room_lines {
            if blueprint
                .room(&RoomId::new(line.room_id.clone()))
                .is_some_and(|room| room.kind == FacilityKind::TradePost)
            {
                if actual.insert(line.room_id.clone(), line).is_some() {
                    return Err(Error::msg(format!(
                        "assert-invariants rotation_trade_final_efficiency: duplicate room {} in shift {}",
                        line.room_id,
                        shift.index + 1
                    )));
                }
            }
        }
        if actual.len() != expected.len() || actual.len() != facts.trade_rooms.len() {
            return Err(Error::msg(format!(
                "assert-invariants rotation_trade_final_efficiency: incomplete roomset in shift {}",
                shift.index + 1
            )));
        }
        let mut expected_sum = Efficiency::ZERO;
        for (room_id, &(count, final_efficiency, paper_efficiency)) in expected {
            let line = actual.get(room_id).ok_or_else(|| {
                Error::msg(format!(
                    "assert-invariants rotation_trade_final_efficiency: missing room {} in shift {}",
                    room_id,
                    shift.index + 1
                ))
            })?;
            if line.operator_count != count
                || line.trade_efficiency != final_efficiency
                || line.final_efficiency != final_efficiency
                || line.total_efficiency != paper_efficiency
            {
                return Err(Error::msg(format!(
                    "assert-invariants rotation_trade_final_efficiency: room {} mismatch in shift {} (count {}, trade {}, final {}, paper {}) {}",
                    room_id,
                    shift.index + 1,
                    line.operator_count,
                    line.trade_efficiency,
                    line.final_efficiency,
                    line.total_efficiency,
                    paper_efficiency,
                )));
            }
            expected_sum = expected_sum.try_add(final_efficiency)?;
        }
        if shift.efficiencies.trade_efficiency != expected_sum {
            return Err(Error::msg(format!(
                "assert-invariants rotation_trade_final_efficiency: domain sum mismatch in shift {} (got {}, expected {})",
                shift.index + 1,
                shift.efficiencies.trade_efficiency,
                expected_sum
            )));
        }
    }
    Ok(())
}

pub(super) fn direct_trade_final_facts(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    assignment: &BaseAssignment,
    shift_hours: f64,
    full_mood: f64,
) -> Result<TradeFinalFactOutcome> {
    let mut clean = assignment.clone();
    clear_production_efficiencies(blueprint, &mut clean);
    let durin_plan = operbox.durin_dorm_planning_count(instances);
    let resolved = resolve_base(
        blueprint,
        &clean,
        Some(instances),
        Some(table),
        full_mood,
        Some(durin_plan),
    )?;
    let mut facts = HashMap::new();
    let gold_production_lines = resolved.gold_manu_line_count();
    for room in &resolved.trade_rooms {
        let (final_efficiency, paper_efficiency) = if room.operators.is_empty() {
            (Efficiency::ZERO, Efficiency::ZERO)
        } else {
            let input = TradeRoomInput {
                level: room.level,
                operators: room.operators.clone(),
                order_count: None,
                mood: full_mood,
                gold_production_lines: Some(gold_production_lines),
                durin_virtual_lines: None,
                human_fireworks: None,
                layout: Arc::new(room.layout.clone()),
                active_order_kind: room.order,
            };
            let result = match solve_trade_with_shift(&input, table, shift_hours) {
                Ok(result) => result,
                Err(Error::NoCandidate(message)) => {
                    return Ok(TradeFinalFactOutcome::Issue(message));
                }
                Err(error) => return Err(error),
            };
            (
                result.efficiency.final_efficiency,
                result.efficiency.paper.paper_efficiency,
            )
        };
        if facts
            .insert(
                room.id.0.clone(),
                (room.operators.len(), final_efficiency, paper_efficiency),
            )
            .is_some()
        {
            return Ok(TradeFinalFactOutcome::Issue(format!(
                "assert-invariants rotation_trade_final_efficiency: duplicate resolved room {}",
                room.id.0
            )));
        }
    }
    Ok(TradeFinalFactOutcome::Ready(facts))
}

pub(super) fn validate_gold_flow_recommendation_anchors(
    plan: &AssignmentPlan,
    kirara_room: &RoomId,
    pozyomka_room: &RoomId,
    tuye_room: &RoomId,
    shift_index: usize,
) -> Result<()> {
    for anchor in plan.anchors.iter().filter(|anchor| {
        anchor.system_id == "pozyomka_durin" && anchor.optional_trade_role.is_some()
    }) {
        let expected_room = match anchor.optional_trade_role.as_deref() {
            Some("witch" | "tequila") => kirara_room,
            Some("docus") => tuye_room,
            Some("closure") => pozyomka_room,
            _ => continue,
        };
        if anchor.room_id.as_ref() != Some(expected_room) {
            return Err(Error::msg(format!(
                "assert-invariants gold_flow_recommendation_geometry failed in shift {}: role {} operator {} is not co-located with its core room",
                shift_index + 1,
                anchor.optional_trade_role.as_deref().unwrap_or("unknown"),
                anchor.operator
            )));
        }
    }
    Ok(())
}

pub(super) fn gold_flow_core_rooms_for_shift(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
    shift: &TeamShiftResult,
    facts: &FinalInvariantFacts<'_>,
) -> Result<Option<[RoomId; 3]>> {
    let core_names = ["绮良", "鸿雪", "图耶"];
    let working = core_names.map(|name| operator_has_non_dorm_assignment(blueprint, shift, name));

    if report.profile.is_ordinary_abc() {
        let has_core_bind = report.runtime_shift_binds.iter().any(|bind| {
            core_names
                .iter()
                .all(|name| bind.operators.iter().any(|operator| operator == name))
                && bind.on_shifts == 2
                && bind.off_shifts == 1
        });
        if !has_core_bind {
            return Err(Error::msg(format!(
                "assert-invariants gold_flow_shift_bind failed in shift {}: selected core has no synchronized two-on/one-off bind",
                shift.index + 1
            )));
        }
        let core_team = team_of_operator(report, core_names[0]).ok_or_else(|| {
            Error::msg(format!(
                "assert-invariants gold_flow_shift_bind failed in shift {}: missing core team",
                shift.index + 1
            ))
        })?;
        if core_names
            .iter()
            .skip(1)
            .any(|name| team_of_operator(report, name) != Some(core_team))
        {
            return Err(Error::msg(format!(
                "assert-invariants gold_flow_shift_bind failed in shift {}: core members are assigned to different teams",
                shift.index + 1
            )));
        }
        if shift.resting_team == core_team {
            if working.into_iter().any(|is_working| is_working) {
                return Err(Error::msg(format!(
                    "assert-invariants gold_flow_shift_bind failed in shift {}: a core member works while the bound team rests",
                    shift.index + 1
                )));
            }
            return Ok(None);
        }
    } else if working.iter().all(|is_working| !is_working) {
        return Ok(None);
    }

    if working.iter().any(|is_working| !is_working) {
        return Err(Error::msg(format!(
            "assert-invariants gold_flow_shift_bind failed in shift {}: core members are split between work and rest",
            shift.index + 1
        )));
    }

    let [Some(kirara), Some(pozyomka), Some(tuye)] = core_names.map(|name| {
        facts
            .trade_rooms
            .iter()
            .copied()
            .filter(|room| {
                matches!(
                    room.product,
                    Some(RoomProduct::Trade {
                        order: TradeOrderKind::Gold
                    })
                )
            })
            .find(|room| {
                shift
                    .assignment
                    .operators_in(&room.id)
                    .iter()
                    .any(|operator| operator.name == name)
            })
            .map(|room| room.id.clone())
    }) else {
        return Err(Error::msg(format!(
            "assert-invariants gold_flow_split_admission failed in shift {}: active core member is not in a gold TradePost",
            shift.index + 1
        )));
    };

    Ok(Some([kirara, pozyomka, tuye]))
}

pub(super) fn assert_final_originium_pair(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    report: &TeamRotationReport,
) -> Result<()> {
    if !(report.profile.is_ordinary_abc() || report.profile.is_ordinary_main_backup()) {
        return Ok(());
    }
    if !(operbox.elite_of("泡泡").is_some_and(|elite| elite >= 1)
        && operbox.elite_of("火神").is_some_and(|elite| elite >= 2))
    {
        return Ok(());
    }
    let originium_pair = OriginiumPairContext::from_peak_plan(&report.peak_plan)?;
    let Some(expected_room) = OriginiumPairContext::legal_room(blueprint) else {
        if originium_pair.room_id().is_some() {
            return Err(Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: peak Plan preclaims a room when no legal originium factory exists"
            )));
        }
        return Ok(());
    };
    let Some(room_id) = originium_pair.room_id() else {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: eligible pair and legal room exist but peak Plan has no preclaim anchors"
        )));
    };
    if room_id != &expected_room {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: preclaim room {} is not the first legal room {}",
            room_id.0, expected_room.0
        )));
    }
    let room_spec = blueprint.room(room_id).ok_or_else(|| {
        Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: frozen room {} disappeared",
            room_id.0
        ))
    })?;
    if room_spec.kind != FacilityKind::Factory
        || room_spec.level != 3
        || room_spec.operator_capacity() < 3
        || !matches!(
            room_spec.product.as_ref(),
            Some(RoomProduct::Factory {
                recipe: crate::types::RecipeKind::Originium
            })
        )
    {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: room {} is not a legal level-3 originium factory",
            room_id.0
        )));
    }
    if report
        .peak_plan
        .anchors
        .iter()
        .filter(|anchor| anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID)
        .count()
        != 2
    {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: peak Plan must contain exactly two pair anchors"
        )));
    }
    for name in ORIGINIUM_PAIR_OPERATORS {
        let team_memberships = report
            .teams
            .iter()
            .filter(|team| team.operators.iter().any(|member| member == name))
            .count();
        let alpha_memberships = report
            .teams
            .iter()
            .filter(|team| {
                team.label == TeamLabel::Alpha && team.operators.iter().any(|member| member == name)
            })
            .count();
        if team_memberships != 1
            || alpha_memberships != 1
            || team_of_operator(report, name) != Some(TeamLabel::Alpha)
        {
            return Err(Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: {name} must belong to alpha exactly once"
            )));
        }
        let peak_anchor =
            report.peak_plan.anchors.iter().find(|anchor| {
                anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID && anchor.operator == name
            });
        if !peak_anchor.is_some_and(|anchor| {
            anchor.room_id.as_ref() == Some(room_id)
                && anchor.facility == FacilityKind::Factory
                && anchor.recipe == Some(crate::types::RecipeKind::Originium)
                && anchor.fill_policy == AnchorFillPolicy::ManufactureRecipe
        }) {
            return Err(Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: peak Plan lacks the expected anchor for {name} in {}",
                room_id.0
            )));
        }
    }

    let expected_shift_count = if report.profile.is_ordinary_abc() {
        3
    } else {
        2
    };
    if report.shifts.len() != expected_shift_count
        || report
            .shifts
            .iter()
            .any(|shift| shift.index >= expected_shift_count)
        || report
            .shifts
            .iter()
            .map(|shift| shift.index)
            .collect::<HashSet<_>>()
            .len()
            != expected_shift_count
    {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: topology requires {expected_shift_count} uniquely indexed shifts"
        )));
    }
    let mut alpha_working_shifts = 0;
    let mut alpha_maximum_shifts = 0usize;
    let max_duration = report
        .shifts
        .iter()
        .map(|shift| shift.duration_hours)
        .max_by(f64::total_cmp)
        .ok_or_else(|| Error::msg("rotation has no shifts"))?;

    for shift in &report.shifts {
        let alpha_active = shift.active_teams.contains(&TeamLabel::Alpha);
        if report.profile.is_ordinary_abc() {
            if shift.active_teams.len() != 2
                || shift.active_teams.contains(&shift.resting_team)
                || !TeamLabel::ALL.contains(&shift.resting_team)
            {
                return Err(Error::msg(format!(
                    "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: ABC shift {} has inconsistent active/resting teams",
                    shift.index + 1
                )));
            }
        } else if shift.active_teams.len() != 1
            || shift.active_teams.contains(&shift.resting_team)
            || !TeamLabel::ALL.contains(&shift.resting_team)
        {
            return Err(Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: main/backup shift {} has inconsistent active/resting teams",
                shift.index + 1
            )));
        }
        let pair_members_in_room = ORIGINIUM_PAIR_OPERATORS
            .iter()
            .filter(|name| {
                shift
                    .assignment
                    .operators_in(room_id)
                    .iter()
                    .any(|operator| operator.name == **name)
            })
            .count();
        let pair_any_working = ORIGINIUM_PAIR_OPERATORS
            .iter()
            .any(|name| operator_has_non_dorm_assignment(blueprint, shift, name));
        let pair_working = ORIGINIUM_PAIR_OPERATORS
            .iter()
            .all(|name| operator_has_non_dorm_assignment(blueprint, shift, name));
        if alpha_active {
            alpha_working_shifts += 1;
            if !pair_working || pair_members_in_room != ORIGINIUM_PAIR_OPERATORS.len() {
                return Err(Error::msg(format!(
                    "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: alpha shift {} must work both anchors together in frozen room {}",
                    shift.index + 1,
                    room_id.0
                )));
            }
            if shift.duration_hours.total_cmp(&max_duration).is_eq() {
                alpha_maximum_shifts += 1;
            }
            let plan = report.assignment_plans.get(shift.plan_index).ok_or_else(|| {
                Error::msg(format!(
                    "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed in shift {}: missing owning Plan",
                    shift.index + 1
                ))
            })?;
            for name in ORIGINIUM_PAIR_OPERATORS {
                let anchor_matches = plan.anchors.iter().any(|anchor| {
                    anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID
                        && anchor.operator == name
                        && anchor.room_id.as_ref() == Some(room_id)
                        && anchor.facility == FacilityKind::Factory
                        && anchor.recipe == Some(crate::types::RecipeKind::Originium)
                        && anchor.fill_policy == AnchorFillPolicy::ManufactureRecipe
                });
                if !anchor_matches {
                    return Err(Error::msg(format!(
                        "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed in shift {}: owning Plan lacks anchor for {name} in room {}",
                        shift.index + 1,
                        room_id.0
                    )));
                }
            }
        } else if pair_any_working || pair_members_in_room > 0 {
            return Err(Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: pair appears in work/rest topology mismatch in shift {}",
                shift.index + 1
            )));
        }
        if let Some(room) = shift.assignment.room_assignment(room_id) {
            for name in ORIGINIUM_PAIR_OPERATORS {
                if room
                    .operators
                    .iter()
                    .filter(|operator| operator.name == name)
                    .count()
                    > 1
                {
                    return Err(Error::msg(format!(
                        "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed in shift {}: duplicate {name} in room {}",
                        shift.index + 1,
                        room_id.0
                    )));
                }
            }
        }
    }
    let expected_alpha_work_shifts = if report.profile.is_ordinary_abc() {
        2
    } else {
        1
    };
    let expected_bind = if report.profile.is_ordinary_abc() {
        (2, 1)
    } else {
        (1, 1)
    };
    let pair_has_topology_bind = report.runtime_shift_binds.iter().any(|bind| {
        bind.operators.len() == ORIGINIUM_PAIR_OPERATORS.len()
            && ORIGINIUM_PAIR_OPERATORS
                .iter()
                .all(|name| bind.operators.iter().any(|operator| operator == name))
            && (bind.on_shifts, bind.off_shifts) == expected_bind
    });
    if !pair_has_topology_bind {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: pair has no topology bind with on/off {:?}",
            expected_bind
        )));
    }
    let maximum_shift_count = report
        .shifts
        .iter()
        .filter(|shift| shift.duration_hours.total_cmp(&max_duration).is_eq())
        .count();
    let expected_alpha_maximum_shifts = if report.profile.is_ordinary_abc() {
        maximum_shift_count.min(expected_alpha_work_shifts)
    } else {
        1
    };
    if alpha_working_shifts != expected_alpha_work_shifts
        || alpha_maximum_shifts != expected_alpha_maximum_shifts
    {
        return Err(Error::msg(format!(
            "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed: alpha must cover its {expected_alpha_work_shifts} topology work shift(s) and as many longest shift(s) as topology permits; got work={alpha_working_shifts}, longest={alpha_maximum_shifts}, expected_longest={expected_alpha_maximum_shifts}"
        )));
    }

    for shift in report
        .shifts
        .iter()
        .filter(|shift| shift.active_teams.contains(&TeamLabel::Alpha))
    {
        let plan = report.assignment_plans.get(shift.plan_index).ok_or_else(|| {
            Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed in shift {}: missing owning Plan",
                shift.index + 1
            ))
        })?;
        if plan
            .anchors
            .iter()
            .filter(|anchor| anchor.system_id == ORIGINIUM_PAIR_SYSTEM_ID)
            .count()
            < 2
        {
            return Err(Error::msg(format!(
                "assert-invariants {ORIGINIUM_PAIR_SYSTEM_ID} failed in shift {}: incomplete owner anchors",
                shift.index + 1
            )));
        }
    }
    Ok(())
}

pub(super) fn operator_has_non_dorm_assignment(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
    name: &str,
) -> bool {
    shift.assignment.iter_rooms().any(|room| {
        room.operators.iter().any(|operator| operator.name == name)
            && blueprint
                .room(&room.room_id)
                .is_some_and(|spec| spec.kind != FacilityKind::Dormitory)
    }) || shift
        .assignment
        .training_assist
        .as_ref()
        .is_some_and(|operator| operator.name == name)
}

pub(super) fn gold_flow_durin_count(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
) -> u8 {
    let present_durin: HashSet<_> = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind != FacilityKind::MeetingRoom)
        .flat_map(|room| assignment.operators_in(&room.id))
        .filter(|op| {
            assignment
                .training_assist
                .as_ref()
                .is_none_or(|assist| assist.name != op.name)
                && instances
                    .tags_for(&op.name, op.tier())
                    .iter()
                    .any(|tag| tag == crate::layout::TAG_DURIN)
        })
        .map(|op| op.name.as_str())
        .collect();
    present_durin.len().min(4) as u8
}

pub(super) struct PreparedGoldFlowFinalState {
    pub(super) resolved: crate::layout::ResolvedBase,
    pub(super) solved_trade_rooms: HashMap<String, std::result::Result<Efficiency, String>>,
}

pub(super) fn prepare_gold_flow_final_state(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
    instances: &OperatorInstances,
    table: &SkillTable,
    full_mood: f64,
) -> Result<PreparedGoldFlowFinalState> {
    let resolved = resolve_base(
        blueprint,
        &shift.assignment,
        Some(instances),
        Some(table),
        full_mood,
        None,
    )?;
    let mut solved_trade_rooms = HashMap::new();
    for room in resolved
        .trade_rooms
        .iter()
        .filter(|room| room.order.is_gold())
    {
        if !room.operators.iter().any(|op| {
            op.buff_ids.iter().any(|id| {
                matches!(
                    id.as_str(),
                    "trade_ord_spd&gold[100]"
                        | "trade_ord_spd&gold[010]"
                        | "trade_ord_spd&gold[000]"
                )
            })
        }) {
            continue;
        }
        if shift
            .efficiencies
            .room_lines
            .iter()
            .any(|line| line.room_id == room.id.0 && line.operator_count > 0)
        {
            let input = TradeRoomInput {
                level: room.level,
                operators: room.operators.clone(),
                order_count: None,
                mood: full_mood,
                gold_production_lines: Some(blueprint.gold_manu_line_count()),
                durin_virtual_lines: None,
                human_fireworks: None,
                layout: Arc::new(room.layout.clone()),
                active_order_kind: room.order,
            };
            let outcome =
                match crate::trade::solve_trade_with_shift(&input, table, shift.duration_hours) {
                    Ok(actual) => Ok(actual.efficiency.paper.skill_efficiency),
                    Err(Error::NoCandidate(message)) => Err(message),
                    Err(error) => return Err(error),
                };
            solved_trade_rooms.insert(room.id.0.clone(), outcome);
        }
    }
    Ok(PreparedGoldFlowFinalState {
        resolved,
        solved_trade_rooms,
    })
}

pub(super) fn assert_gold_flow_final_state(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
    instances: &OperatorInstances,
    table: &SkillTable,
    facts: &FinalInvariantFacts<'_>,
    prepared: &PreparedGoldFlowFinalState,
    full_mood: f64,
) -> Result<u8> {
    let assignment = &shift.assignment;
    let shift_index = shift.index;
    let resolved = &prepared.resolved;
    let layout = &resolved.layout;
    let expected_durin = gold_flow_durin_count(blueprint, assignment, instances);
    if layout.durin_in_base != expected_durin {
        return Err(Error::msg(format!(
            "assert-invariants gold_flow_durin_presence failed in shift {}: expected {}, got {}",
            shift_index + 1,
            expected_durin,
            layout.durin_in_base
        )));
    }

    let mut expected_sources = Vec::new();
    for room in &facts.trade_rooms {
        let operators = assignment.operators_in(&room.id);
        if matches!(
            room.product,
            Some(RoomProduct::Trade {
                order: TradeOrderKind::Gold
            })
        ) && operators
            .iter()
            .map(|op| crate::trade::gold_flow::ordered_trio_priority(&op.name))
            .filter(|priority| *priority < 3)
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
        {
            return Err(Error::msg(format!(
                "assert-invariants gold_flow_room_order failed in shift {} room {}",
                shift_index + 1,
                room.id.0
            )));
        }
        for operator in operators {
            let buffs = instances.resolve_trade_buff_ids(&operator.name, operator.tier());
            if operator.name == "鸿雪"
                && operator.elite >= 2
                && !(buffs.iter().any(|id| id == "trade_ord_line_durin[010]")
                    && buffs.iter().any(|id| id == "trade_ord_spd&gold[100]"))
            {
                return Err(Error::msg(format!(
                    "assert-invariants gold_flow_pozi_skill_mapping failed in shift {}",
                    shift_index + 1
                )));
            }
            if operator.name == "绮良"
                && operator.elite >= 2
                && !buffs.iter().any(|id| id == "trade_ord_line_gold[010]")
            {
                return Err(Error::msg(format!(
                    "assert-invariants gold_flow_kirara_skill_mapping failed in shift {}",
                    shift_index + 1
                )));
            }
            let real = blueprint.gold_manu_line_count();
            let amount: u32 = buffs
                .iter()
                .map(|id| match id.as_str() {
                    "trade_ord_line_durin[010]" => u32::from(expected_durin),
                    "trade_ord_line_gold[010]" => 2 * (real / 2),
                    "trade_ord_line_gold[000]" => 2 * (real / 4),
                    _ => 0,
                })
                .sum();
            if amount > 0 {
                expected_sources.push((
                    operator.name.clone(),
                    amount,
                    buffs.iter().any(|id| id == "trade_ord_line_durin[010]"),
                ));
            }
        }
    }
    let initial = blueprint
        .initial_global_pool()
        .get_u32(GlobalResourceKey::VirtualGoldLines);
    let expected_total = initial
        + expected_sources
            .iter()
            .map(|(_, amount, _)| amount)
            .sum::<u32>();
    let mut actual_sources = layout.trade_gold_line_sources.clone();
    actual_sources.sort();
    expected_sources.sort();
    if actual_sources != expected_sources
        || layout.global.get_u32(GlobalResourceKey::VirtualGoldLines) != expected_total
    {
        return Err(Error::msg(format!(
            "assert-invariants gold_flow_global_sources failed in shift {}: expected {:?} total {}, got {:?} total {}",
            shift_index + 1, expected_sources, expected_total,
            actual_sources, layout.global.get_u32(GlobalResourceKey::VirtualGoldLines)
        )));
    }
    for room in resolved
        .trade_rooms
        .iter()
        .filter(|room| room.order.is_gold())
    {
        if !room.operators.iter().any(|op| {
            op.buff_ids.iter().any(|id| {
                matches!(
                    id.as_str(),
                    "trade_ord_spd&gold[100]"
                        | "trade_ord_spd&gold[010]"
                        | "trade_ord_spd&gold[000]"
                )
            })
        }) {
            continue;
        }
        let input = TradeRoomInput {
            level: room.level,
            operators: room.operators.clone(),
            order_count: None,
            mood: full_mood,
            gold_production_lines: Some(blueprint.gold_manu_line_count()),
            durin_virtual_lines: None,
            human_fireworks: None,
            layout: Arc::new(room.layout.clone()),
            active_order_kind: room.order,
        };
        let mut chain = crate::trade::interpreter::TradeContext::from_room(&input);
        let initial_efficiencies: Vec<_> =
            chain.operators.iter().map(|op| op.settled_eff).collect();
        crate::trade::gold_flow::apply_gold_flow_chain(&mut chain, table);
        if let Some(line) = shift
            .efficiencies
            .room_lines
            .iter()
            .find(|line| line.room_id == room.id.0 && line.operator_count > 0)
        {
            let expected_skill_efficiency = match prepared.solved_trade_rooms.get(&room.id.0) {
                Some(Ok(efficiency)) => *efficiency,
                Some(Err(message)) => return Err(Error::msg(message.clone())),
                None => {
                    return Err(Error::msg(format!(
                        "assert-invariants gold_flow_report_efficiency missing prepared room {} in shift {}",
                        room.id.0,
                        shift_index + 1
                    )));
                }
            };
            if line.trade_skill_efficiency != expected_skill_efficiency {
                return Err(Error::msg(format!(
                    "assert-invariants gold_flow_report_efficiency failed in shift {} room {}: expected {}, got {}",
                    shift_index + 1,
                    room.id.0,
                    expected_skill_efficiency,
                    line.trade_skill_efficiency
                )));
            }
        }
        let mut virtual_lines = expected_total;
        for operator in &room.operators {
            if let Some((_, amount, _)) = expected_sources
                .iter()
                .find(|(name, _, _)| name == &operator.name)
            {
                virtual_lines = virtual_lines.saturating_sub(*amount);
            }
        }
        for ((operator, settled), initial_efficiency) in room
            .operators
            .iter()
            .zip(&chain.operators)
            .zip(initial_efficiencies)
        {
            let real = blueprint.gold_manu_line_count();
            let mut expected_eff = 0.0;
            for id in &operator.buff_ids {
                let total = real + virtual_lines;
                match id.as_str() {
                    "trade_ord_line_gold[010]" => {
                        expected_eff += 5.0;
                        virtual_lines += 2 * (real / 2);
                    }
                    "trade_ord_line_gold[000]" => {
                        expected_eff += 5.0;
                        virtual_lines += 2 * (real / 4);
                    }
                    "trade_ord_line_durin[010]" => virtual_lines += u32::from(expected_durin),
                    "trade_ord_spd&gold[100]" => expected_eff += total as f64 * 5.0,
                    "trade_ord_spd&gold[010]" => expected_eff += 5.0 + (total / 2) as f64 * 15.0,
                    "trade_ord_spd&gold[000]" => expected_eff += 5.0 + (total / 4) as f64 * 15.0,
                    _ => {}
                }
            }
            let chain_efficiency = settled.settled_eff - initial_efficiency;
            if (chain_efficiency - expected_eff).abs() > 1e-6 {
                return Err(Error::msg(format!(
                    "assert-invariants gold_flow_reader_efficiency failed in shift {} room {} for {}: expected {}, got {}",
                    shift_index + 1, room.id.0, operator.name, expected_eff, chain_efficiency
                )));
            }
        }
    }
    Ok(expected_durin)
}
