use std::collections::HashSet;
use std::sync::Arc;

use crate::control::{solve_control, ControlRoomInput};
use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::instances::OperatorInstances;
use crate::layout::{
    resolve_layout_snapshot, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, RoomId,
    RoomProduct, SlotFill, SystemConstraint,
};
use crate::mood::MoodModel;
use crate::notes::annotate_assignment;
use crate::operbox::OperBox;
use crate::pool::build_control_pool_with_fillers;
use crate::skill_table::SkillTable;
use crate::trade::input::{TradeOperator, TradeOrderKind};
use crate::trade::shortcut::match_witch_group_shortcut;
use crate::types::Action;

use super::super::rotation_types::TeamRotationReport;
use super::invariants::{FinalInvariantFacts, RotationIssue};
use super::invariants_trade_pair::*;
use super::*;

fn final_saileach_office_is_valid(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> bool {
    let required = plan.anchors.iter().any(|anchor| {
        anchor.facility == FacilityKind::ControlCenter && anchor.operator == "琴柳"
    }) || plan
        .activated
        .iter()
        .flat_map(|system| &system.slots)
        .any(|slot| {
            matches!(slot, SlotFill::Fixed { facility: FacilityKind::ControlCenter, operator, .. } if operator == "琴柳")
        })
        || plan.control_candidate_requirements.iter().any(|requirement| {
            requirement.min_count > 0 && requirement.candidates.as_slice() == ["琴柳"]
        });
    if required {
        return true;
    }

    let offices = blueprint.rooms_of(FacilityKind::Office);
    let pure_fireworks = plan.activated.iter().any(|system| {
        system.system_id == "human_fireworks_pure"
            && system.slots.iter().any(|slot| {
                matches!(slot, SlotFill::Fixed { facility: FacilityKind::Office, operator, .. } if operator == "桑葚")
            })
    });
    if pure_fireworks
        && offices.iter().any(|room| {
            assignment
                .operators_in(&room.id)
                .iter()
                .any(|op| op.name == "桑葚")
        })
    {
        return true;
    }
    if !offices.iter().any(|room| {
        room.level >= 2
            && assignment
                .operators_in(&room.id)
                .iter()
                .any(|op| op.name == "絮雨" && op.elite >= 2)
    }) {
        return false;
    }

    blueprint.rooms.iter().any(|room| {
        let resolve_buffs = match room.kind {
            FacilityKind::Factory => OperatorInstances::resolve_manufacture_buff_ids,
            FacilityKind::TradePost => OperatorInstances::resolve_trade_buff_ids,
            _ => return false,
        };
        assignment.operators_in(&room.id).iter().any(|op| {
            resolve_buffs(instances, &op.name, op.tier())
                .iter()
                .filter_map(|buff_id| table.get(buff_id))
                .flat_map(|skill| &skill.atoms)
                .any(|atom| match &atom.action {
                    Action::StateConsumeToEff { key, .. }
                    | Action::StateConsume { key, .. }
                    | Action::AddLimitFromState { key, .. } => {
                        matches!(
                            key.as_str(),
                            "Perception" | "ThoughtChainRing" | "SilentEcho"
                        )
                    }
                    Action::StateConvert { from, .. } => from == "Perception",
                    _ => false,
                })
        })
    })
}

pub(super) fn collect_mechanism_issues(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    report: &TeamRotationReport,
    facts: &FinalInvariantFacts<'_>,
    mood: &MoodModel,
    cancel: &crate::cancel::CancelToken,
    issues: &mut Vec<RotationIssue>,
) -> Result<()> {
    cancel.check()?;
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
    crate::support_facility::ensure_default_registry_loaded()?;
    macro_rules! check {
        ($name:literal, $body:block) => {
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
                        rule: $name,
                        message: error.to_string(),
                    });
                }
            }
        };
    }
    let pool = build_control_pool_with_fillers(operbox, instances, table)?;
    let peak_gold_flow_selected = report
        .peak_plan
        .selected_rules
        .iter()
        .find(|rule| rule.rule_id == "pozyomka_durin");
    let peak_has_split = peak_gold_flow_selected.is_some_and(|rule| {
        matches!(
            rule.alternative_id.as_str(),
            "two_trade_gold_flow" | "three_trade_gold_flow"
        )
    });
    let mut split_witness = false;
    for (shift_facts, shift) in facts.shifts.iter().zip(&report.shifts) {
        cancel.check()?;
        let plan = report.assignment_plans.get(shift.plan_index);
        let gold_flow_selected = plan.and_then(|plan| {
            plan.selected_rules
                .iter()
                .find(|rule| rule.rule_id == "pozyomka_durin")
        });
        let gold_flow_split =
            gold_flow_selected.and_then(|rule| match rule.alternative_id.as_str() {
                "two_trade_gold_flow" => Some(2),
                "three_trade_gold_flow" => Some(3),
                _ => None,
            });
        check!("gold_flow_core", {
            if plan.is_none() {
                return Err(Error::msg("cannot evaluate gold flow anchors without Plan"));
            }
            if gold_flow_selected.is_some() && blueprint.gold_manu_line_count() < 4 {
                return Err(Error::msg(format!(
            "assert-invariants gold_flow_core_real_lines failed in shift {}: core selected with {} real gold lines (need 4)",
            shift.index + 1,
            blueprint.gold_manu_line_count(),
        )));
            }
        });
        for room in &facts.factory_rooms {
            check!("manufacture_capacity", {
                let members = shift.assignment.operators_in(&room.id);
                if room.level == 3 && members.len() > room.operator_capacity() {
                    return Err(Error::msg(format!(
                "assert-invariants manufacture_capacity failed in shift {} room {}: {} exceeds {}",
                shift.index + 1,
                room.id.0,
                members.len(),
                room.operator_capacity()
            )));
                }
            });
            check!("manufacture_peers", {
                let members = shift.assignment.operators_in(&room.id);
                let operators: Vec<_> = members
                    .iter()
                    .map(|member| crate::manufacture::ManuOperator {
                        name: member.name.clone(),
                        elite: member.elite,
                        compiled_atoms: Some(table.compile_manufacture_atoms(
                            &instances.resolve_manufacture_buff_ids(&member.name, member.tier()),
                        )),
                        buff_ids: instances
                            .resolve_manufacture_buff_ids(&member.name, member.tier()),
                        tags: instances.tags_for(&member.name, member.tier()),
                    })
                    .collect();
                if !crate::search::manufacture_peers_compatible(&operators, table) {
                    return Err(Error::msg(format!(
                        "assert-invariants manufacture_peer_group failed in shift {} room {}: {:?}",
                        shift.index + 1,
                        room.id.0,
                        members
                            .iter()
                            .map(|member| member.name.as_str())
                            .collect::<Vec<_>>()
                    )));
                }
            });
        }
        check!("office", {
            if !shift_facts.office_production_conflicts.is_empty() {
                return Err(Error::msg(format!(
                    "assert-invariants office_current_assignment_disjoint failed in shift {}: {:?}",
                    shift.index + 1,
                    shift_facts.office_production_conflicts
                )));
            }
        });
        check!("notes", {
            let mut expected_notes = shift.assignment.clone();
            annotate_assignment(blueprint, &mut expected_notes);
            let actual_note_rows: Vec<_> = shift
                .assignment
                .iter_rooms()
                .filter(|room| !room.notes.is_empty())
                .map(|room| (&room.room_id, &room.notes))
                .collect();
            let expected_note_rows: Vec<_> = expected_notes
                .iter_rooms()
                .filter(|room| !room.notes.is_empty())
                .map(|room| (&room.room_id, &room.notes))
                .collect();
            if actual_note_rows != expected_note_rows {
                return Err(Error::msg(format!(
                    "assert-invariants room_notes_owner failed in shift {}",
                    shift.index + 1
                )));
            }
        });
        check!("structure", {
            if !shift_facts.structural_violations.is_empty() {
                return Err(Error::msg(format!(
                    "assert-invariants structural failed in shift {}: {}",
                    shift.index + 1,
                    shift_facts.structural_violations.join("; ")
                )));
            }
        });
        let prepared_gold_flow =
            prepare_gold_flow_final_state(blueprint, shift, instances, table, mood.mood_cap)?;
        check!("gold_flow", {
            assert_gold_flow_final_state(
                blueprint,
                shift,
                instances,
                table,
                facts,
                &prepared_gold_flow,
                mood.mood_cap,
            )?;
        });
        check!("gold_flow_geometry", {
            let durin_count = gold_flow_durin_count(blueprint, &shift.assignment, instances);
            if let Some(room_count) = gold_flow_split {
                if let Some([kirara_room, pozyomka_room, tuye_room]) =
                    gold_flow_core_rooms_for_shift(blueprint, report, shift, facts)?
                {
                    for (name, room) in [
                        ("绮良", &kirara_room),
                        ("鸿雪", &pozyomka_room),
                        ("图耶", &tuye_room),
                    ] {
                        if !shift
                            .assignment
                            .operators_in(room)
                            .iter()
                            .any(|operator| operator.name == name && operator.elite >= 2)
                        {
                            return Err(Error::msg(format!(
                        "assert-invariants gold_flow_split_admission failed in shift {}: core operator {} is not E2 in a gold TradePost",
                        shift.index + 1,
                        name
                    )));
                        }
                    }
                    if durin_count != 4 {
                        return Err(Error::msg(format!(
                    "assert-invariants gold_flow_group_durin_presence failed in shift {}: got {}",
                    shift.index + 1,
                    durin_count
                )));
                    }
                    let valid = if room_count == 2 {
                        kirara_room != pozyomka_room
                            && kirara_room != tuye_room
                            && pozyomka_room == tuye_room
                    } else {
                        kirara_room != pozyomka_room
                            && kirara_room != tuye_room
                            && pozyomka_room != tuye_room
                    };
                    if !valid {
                        return Err(Error::msg(format!(
                            "assert-invariants gold_flow_split_admission failed in shift {}",
                            shift.index + 1
                        )));
                    }
                    split_witness = true;
                    validate_gold_flow_recommendation_anchors(
                        plan.ok_or_else(|| {
                            Error::msg("cannot evaluate gold flow anchors without Plan")
                        })?,
                        &kirara_room,
                        &pozyomka_room,
                        &tuye_room,
                        shift.index,
                    )?;
                }
            }
        });
        check!("sphinx", {
            if shift
                .assignment
                .works_in_facility(blueprint, FacilityKind::TradePost, SPHINX_NAME)
                && !shift.assignment.is_in_normal_base(blueprint, ULPIANUS_NAME)
            {
                return Err(Error::msg(format!(
                    "assert-invariants sphinx_ulpianus_presence failed in shift {}",
                    shift.index + 1
                )));
            }
        });
        check!("power", {
            let expected_station_base = Efficiency::try_from_percent_points(5.0)?;
            for line in shift.efficiencies.room_lines.iter().filter(|line| {
                blueprint
                    .room(&RoomId::new(line.room_id.clone()))
                    .is_some_and(|room| room.kind == FacilityKind::PowerPlant)
            }) {
                let room_id = RoomId::new(line.room_id.clone());
                let ops = shift.assignment.operators_in(&room_id);
                let expected_base =
                    if ops.is_empty() || ops.iter().any(|op| op.work_mood == Some(0)) {
                        Efficiency::ZERO
                    } else {
                        expected_station_base
                    };
                if line.base_efficiency != expected_base {
                    return Err(Error::msg(format!(
                        "assert-invariants power_station_base_efficiency failed in shift {} room {}: expected {}, got {}",
                        shift.index + 1,
                        line.room_id,
                        expected_base,
                        line.base_efficiency,
                    )));
                }
                let expected_power = line.base_efficiency.try_add(line.operator_efficiency)?;
                if line.power_efficiency != expected_power {
                    return Err(Error::msg(format!(
                        "assert-invariants power_station_total_efficiency failed in shift {} room {}: expected {}, got {}",
                        shift.index + 1,
                        line.room_id,
                        expected_power,
                        line.power_efficiency,
                    )));
                }
            }
        });
        let power_increments = shift
            .efficiencies
            .room_lines
            .iter()
            .filter(|line| {
                blueprint
                    .room(&RoomId::new(line.room_id.clone()))
                    .is_some_and(|room| room.kind == FacilityKind::PowerPlant)
            })
            .map(|line| line.power_efficiency);
        let expected_power = crate::power::try_aggregate_power_efficiency(power_increments)?;
        check!("power_aggregate", {
            if shift.efficiencies.power_efficiency != expected_power {
                return Err(Error::msg(format!(
            "assert-invariants power_shared_base_once failed in shift {}: expected {}, got {}",
            shift.index + 1,
            expected_power,
            shift.efficiencies.power_efficiency,
        )));
            }
        });
        check!("action_placement", {
            if shift.fiammetta.is_some() {
                let fiammetta_dorms: Vec<_> = facts
                    .dorm_rooms
                    .iter()
                    .copied()
                    .filter(|room| {
                        shift
                            .assignment
                            .operators_in(&room.id)
                            .first()
                            .is_some_and(|operator| operator.name == FIAMMETTA_NAME)
                    })
                    .collect();
                if fiammetta_dorms.len() != 1 {
                    return Err(Error::msg(format!(
                        "assert-invariants fiammetta_dorm_first failed in shift {}",
                        shift.index + 1
                    )));
                }
            }
        });
        check!("action_target_present", {
            if let Some(action) = &shift.fiammetta {
                let target_in_room = shift
                    .assignment
                    .operators_in(&action.room_id)
                    .iter()
                    .any(|operator| operator.name == action.target);
                if !target_in_room {
                    return Err(Error::msg(format!(
            "assert-invariants fiammetta_target_present failed in shift {}: target {} missing from room {}",
            shift.index + 1,
            action.target,
            action.room_id.0
        )));
                }
            }
        });
        check!("action_room", {
            if let Some(action) = &shift.fiammetta {
                let valid_room = blueprint.room(&action.room_id).is_some_and(|room| {
                    matches!(
                        room.kind,
                        FacilityKind::TradePost | FacilityKind::Factory | FacilityKind::PowerPlant
                    )
                });
                if !valid_room {
                    return Err(Error::msg(format!(
            "assert-invariants fiammetta_action_room failed in shift {}: room {} is not production",
            shift.index + 1,
            action.room_id.0
        )));
                }
            }
        });
    }
    check!("continuous_targets", {
        validate_fiammetta_continuous_targets(blueprint, report.profile, &report.shifts)
            .map_err(|error| Error::msg(format!("assert-invariants {error}")))?;
    });
    for shift in &report.shifts {
        check!("meeting", {
            for room in &facts.meeting_rooms {
                let members = shift.assignment.operators_in(&room.id);
                let suzuran = members.iter().any(|member| member.name == "铃兰");
                let winter = members
                    .iter()
                    .any(|member| member.name == "忍冬" && member.elite >= 2);
                let plan = report
                    .assignment_plans
                    .get(shift.plan_index)
                    .ok_or_else(|| Error::msg("cannot evaluate meeting partner without Plan"))?;
                let required = plan.anchors.iter().any(|anchor| {
                    anchor.operator == "铃兰" && anchor.facility == FacilityKind::MeetingRoom
                });
                if suzuran && !winter && !required {
                    return Err(Error::msg(format!(
                        "assert-invariants meeting_suzuran_partner failed in shift {} room {}",
                        shift.index + 1,
                        room.id.0,
                    )));
                }
            }
        });
        let plan = report.assignment_plans.get(shift.plan_index);
        check!("forbid_same_room", {
            let plan = plan.ok_or_else(|| Error::msg("forbid_same_room: missing Plan"))?;
            for constraint in &plan.constraints {
                let SystemConstraint::ForbidSameRoom { a, b } = constraint else {
                    continue;
                };
                for room in shift.assignment.iter_rooms() {
                    if blueprint
                        .room(&room.room_id)
                        .is_some_and(|spec| spec.kind == FacilityKind::Dormitory)
                    {
                        continue;
                    }
                    if room.operators.iter().any(|op| &op.name == a)
                        && room.operators.iter().any(|op| &op.name == b)
                    {
                        return Err(Error::msg(format!(
                            "assert-invariants forbid_same_room failed in shift {}: {} and {} in room {}",
                            shift.index + 1,
                            a,
                            b,
                            room.room_id.0,
                        )));
                    }
                }
            }
        });
        let control = shift.assignment.control_operators();
        check!("office_control_system", {
            if control.iter().any(|op| op.name == "琴柳") {
                let plan = plan.ok_or_else(|| Error::msg("office_control_system: missing Plan"))?;
                if !final_saileach_office_is_valid(
                    blueprint,
                    &shift.assignment,
                    plan,
                    instances,
                    table,
                ) {
                    return Err(Error::msg(format!(
                        "office_control_system: optional 琴柳 without the active system office in shift {}",
                        shift.index + 1,
                    )));
                }
            }
        });
        let control_capacity = facts.control_capacity;
        check!("control_capacity", {
            if control.len() > control_capacity {
                return Err(Error::msg(format!(
                    "assert-invariants control_capacity failed in shift {}: {} exceeds {}",
                    shift.index + 1,
                    control.len(),
                    control_capacity,
                )));
            }
        });
        let operators = control
            .iter()
            .map(|op| {
                pool.entry(&op.name)
                    .map(|entry| entry.to_control_operator())
                    .ok_or_else(|| {
                        Error::msg(format!(
                            "assert-invariants missing control operator {}",
                            op.name
                        ))
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let layout = crate::layout::resolve_control_input_layout(
            blueprint,
            &shift.assignment,
            instances,
            table,
            mood.mood_cap,
        )?;
        let control_result = solve_control(
            &ControlRoomInput {
                operators,
                mood: mood.mood_cap,
                layout: layout.clone(),
            },
            table,
        );
        check!("control_effect_sources", {
            if control_result
                .effect_ledger
                .has_conflicting_effect_sources()
            {
                return Err(Error::msg(format!(
                    "assert-invariants control_effect_source_unique failed in shift {}",
                    shift.index + 1
                )));
            }
        });
        let final_layout = resolve_layout_snapshot(
            blueprint,
            &shift.assignment,
            Some(instances),
            Some(table),
            mood.mood_cap,
        )?;
        check!("cuisine", {
            let cuisine_sources = crate::cross_facility::collect_global_atoms(
                blueprint,
                &shift.assignment,
                instances,
                table,
                &final_layout,
            )
            .into_iter()
            .filter(|entry| {
                matches!(
                    &entry.atom.action,
                    crate::types::Action::StateProduce { key, .. }
                        if GlobalResourceKey::parse(key) == Some(GlobalResourceKey::MonsterCuisine)
                )
            })
            .collect::<Vec<_>>();
            if cuisine_sources.iter().any(|entry| {
                entry.owner_name != "森西"
                    || entry.owner_elite < 2
                    || entry.room_kind != FacilityKind::Dormitory
                    || entry.buff_id != "dorm_rec_bd_dungeon[000]"
                    || entry.atom.phase != crate::types::Phase::StateWrite
                    || entry.atom.selector != Some(crate::types::Selector::FacilityLevel)
                    || !matches!(
                        &entry.atom.action,
                        crate::types::Action::StateProduce { amount, .. } if *amount == 1.0
                    )
            }) {
                return Err(Error::msg(format!(
            "assert-invariants monster_cuisine_assignment_source failed in shift {}: invalid producer",
            shift.index + 1,
        )));
            }
            let expected_cuisine: f64 = blueprint
                .rooms
                .iter()
                .filter(|room| room.kind == FacilityKind::Dormitory)
                .filter(|room| {
                    shift
                        .assignment
                        .operators_in(&room.id)
                        .iter()
                        .any(|op| op.name == "森西" && op.elite >= 2)
                })
                .map(|room| f64::from(room.level))
                .sum();
            let actual_cuisine = final_layout.global.get(GlobalResourceKey::MonsterCuisine);
            if (actual_cuisine - expected_cuisine).abs() > 1e-9 {
                return Err(Error::msg(format!(
            "assert-invariants monster_cuisine_assignment_source failed in shift {}: expected {}, got {}",
            shift.index + 1,
            expected_cuisine,
            actual_cuisine,
        )));
            }
        });
        check!("producer_consumer", {
            let plan = report
                .assignment_plans
                .get(shift.plan_index)
                .ok_or_else(|| {
                    Error::msg("cannot evaluate producer/consumer dependencies without Plan")
                })?;
            for dependency in plan
                .resolved_producer_dependencies
                .iter()
                .filter(|dependency| dependency.rule_id == "trade_karlan_precision")
            {
                let source_active = shift
                    .assignment
                    .control_operators()
                    .iter()
                    .any(|op| dependency.producers.contains(&op.name));
                if source_active {
                    let same_trade_room = blueprint.rooms.iter().any(|room| {
                        room.kind == FacilityKind::TradePost
                            && dependency.consumers.iter().all(|name| {
                                shift
                                    .assignment
                                    .operators_in(&room.id)
                                    .iter()
                                    .any(|op| &op.name == name)
                            })
                    });
                    if !same_trade_room
                        || crate::response_dependency::karlan_precision_consumer_rooms(
                            blueprint,
                            &shift.assignment,
                            instances,
                        )
                        .is_empty()
                    {
                        return Err(Error::msg(format!(
                    "assert-invariants karlan_precision_selected_team failed in shift {}: producer without its selected trade room",
                    shift.index + 1,
                )));
                    }
                }
            }
        });
        for room in shift.assignment.iter_rooms() {
            if blueprint
                .room(&room.room_id)
                .is_none_or(|spec| spec.kind != FacilityKind::TradePost)
            {
                continue;
            }
            check!("trade_blackkey_witch", {
                if room
                    .operators
                    .iter()
                    .any(|operator| operator.name == "黑键")
                    && room
                        .operators
                        .iter()
                        .any(|operator| operator.name == "巫恋")
                {
                    return Err(Error::msg(format!(
                "assert-invariants trade_blackkey_witch_disjoint failed in shift {} room {}",
                shift.index + 1,
                room.room_id.0,
            )));
                }
            });
            let has_witch = room
                .operators
                .iter()
                .any(|operator| operator.name == "巫恋");
            let has_tequila = room
                .operators
                .iter()
                .any(|operator| operator.name == "龙舌兰");
            if has_witch && has_tequila {
                let level = blueprint
                    .room(&room.room_id)
                    .map(|spec| spec.level)
                    .unwrap_or_default();
                let valid_room = blueprint.room(&room.room_id).is_some_and(|spec| {
                    spec.level == 3
                        && spec.product
                            == Some(RoomProduct::Trade {
                                order: TradeOrderKind::Gold,
                            })
                });
                let operators = room
                    .operators
                    .iter()
                    .map(|operator| TradeOperator {
                        name: operator.name.clone(),
                        elite: operator.elite,
                        buff_ids: instances.resolve_trade_buff_ids(&operator.name, operator.tier()),
                        tags: instances.tags_for(&operator.name, operator.tier()),
                        compiled_atoms: Arc::from([]),
                    })
                    .collect::<Vec<_>>();
                let valid_rule = match_witch_group_shortcut(&operators, table, level)?.is_some();
                check!("trade_witch_admission", {
                    if !valid_room || !valid_rule {
                        return Err(Error::msg(format!(
                            "assert-invariants witch_tequila_admission failed in shift {} room {}",
                            shift.index + 1,
                            room.room_id.0,
                        )));
                    }
                });
            }
        }
        check!("karlan_source", {
            for room in shift.assignment.iter_rooms().filter(|room| {
                blueprint
                    .room(&room.room_id)
                    .is_some_and(|spec| spec.kind == FacilityKind::TradePost)
            }) {
                let has_market_variant = room.operators.iter().any(|operator| {
                    instances
                        .resolve_trade_buff_ids(&operator.name, operator.tier())
                        .iter()
                        .any(|buff_id| buff_id == "trade_ord_limit_count[000]")
                });
                let has_karlan_consumer = room.operators.iter().any(|operator| {
                    instances
                        .tags_for(&operator.name, operator.tier())
                        .iter()
                        .any(|tag| tag == "cc.g.karlan")
                });
                if has_market_variant
                    && has_karlan_consumer
                    && final_layout.global_inject.karlan_precision().is_none()
                {
                    return Err(Error::msg(format!(
                "assert-invariants karlan_trade_requires_control_source failed in shift {} room {}",
                shift.index + 1,
                room.room_id.0,
            )));
                }
            }
        });
        check!("control_projection", {
            let control_values = [
                control_result.inject.trade_eff_pct(),
                control_result.office_hire_spd_pct,
                control_result.meeting_speed_pct,
                final_layout.global_inject.trade_eff_pct(),
                final_layout.control_office_hire_spd_pct,
                final_layout.control_meeting_speed_pct,
            ];
            if control_values
                .iter()
                .any(|value| !value.is_finite() || *value < 0.0)
                || (final_layout.control_office_hire_spd_pct - control_result.office_hire_spd_pct)
                    .abs()
                    > 1e-9
                || (final_layout.control_meeting_speed_pct - control_result.meeting_speed_pct).abs()
                    > 1e-9
            {
                return Err(Error::msg(format!(
            "assert-invariants control_effect_projection_finite failed in shift {}: pre=[trade {}, office {}, meeting {}] final=[trade {}, office {}, meeting {}]",
            shift.index + 1,
            control_result.inject.trade_eff_pct(), control_result.office_hire_spd_pct, control_result.meeting_speed_pct,
            final_layout.global_inject.trade_eff_pct(), final_layout.control_office_hire_spd_pct,
            final_layout.control_meeting_speed_pct,
        )));
            }
        });
        check!("control_recovery", {
            let control_ops = control
                .iter()
                .map(|op| (op.name.clone(), op.elite))
                .collect::<Vec<_>>();
            let active_global_recovery_owners = mood
                .control_global_recovery
                .iter()
                .filter(|entry| {
                    control_ops
                        .iter()
                        .any(|(name, elite)| name == &entry.name && *elite >= entry.elite)
                })
                .count();
            if active_global_recovery_owners > 1 {
                return Err(Error::msg(format!(
                    "assert-invariants control_global_recovery_owner_unique failed in shift {}",
                    shift.index + 1
                )));
            }
        });
        check!("control_recovery_values", {
            let control_ops = control
                .iter()
                .map(|op| (op.name.clone(), op.elite))
                .collect::<Vec<_>>();
            let recovery = mood.control_global_recovery_summary(&control_ops);
            let smiley = mood.control_smiley_recovery_value(&control_ops);
            let control_smiley = mood
                .control_smiley_recovery_for_facility(FacilityKind::ControlCenter, &control_ops);
            let spread_smiley =
                mood.control_smiley_recovery_for_facility(FacilityKind::TradePost, &control_ops);
            if !recovery.effective_value.is_finite()
                || !recovery.faction_recovery_value.is_finite()
                || recovery.faction_recovery_value < 0.0
                || !smiley.is_finite()
                || smiley < 0.0
                || !control_smiley.is_finite()
                || (control_smiley - smiley).abs() > 1e-9
                || !spread_smiley.is_finite()
                || spread_smiley < 0.0
            {
                return Err(Error::msg(format!(
                    "assert-invariants control_mood_recovery_consistent failed in shift {}",
                    shift.index + 1
                )));
            }
        });
    }
    check!("abc_office_rest", {
        if report.profile.is_ordinary_abc() {
            for shift in &report.shifts {
                let resting_label = shift.resting_team.ok_or_else(|| {
                    Error::msg("cannot evaluate ABC office rest without resting Team")
                })?;
                let resting_team = report
                    .teams
                    .iter()
                    .find(|team| team.label == resting_label)
                    .ok_or_else(|| {
                        Error::msg("cannot evaluate ABC office rest without resting Team")
                    })?;
                let resting: HashSet<&str> =
                    resting_team.operators.iter().map(String::as_str).collect();
                for room in &facts.office_rooms {
                    if let Some(operator) = shift
                        .assignment
                        .operators_in(&room.id)
                        .iter()
                        .find(|operator| resting.contains(operator.name.as_str()))
                    {
                        return Err(Error::msg(format!(
                    "assert-invariants abc_resting_team_office_disjoint failed in shift {} for {}",
                    shift.index + 1,
                    operator.name
                )));
                    }
                }
            }
        }
    });
    check!("gold_flow_split_witness", {
        if peak_has_split && !split_witness {
            return Err(Error::msg(
        "assert-invariants gold_flow_split_admission failed: selected group has no working shift",
    ));
        }
    });
    Ok(())
}
