use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::{OccupancyState, SeatOrigin};
use crate::mood::{resolve_mood_model, MoodModel};
use crate::operbox::OperBox;

const SENXI_DORM_CUISINE_BUFF: &str = "dorm_rec_bd_dungeon[000]";
const SPHINX_NAME: &str = "深巡";
const URRBIAN_NAME: &str = "乌尔比安";

/// 落位统一 plan 的体系 producer（感知链：夕中枢 / 絮雨办公室 / 爱丽丝·车尔尼宿舍）。
///
/// 兼容旧 registry producer slot（仅在拥有且达练度时
/// 出现），本函数按设施落位：中枢补位（满 5 跳过）、办公室/宿舍取首个空房。用真实 progress
/// 落位以保持效率不变；不在此重复 owns/elite 判定（已由体系层 gate）。
#[allow(dead_code)]
pub(super) fn place_system_producers_with_occupancy(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    producers: &[crate::layout::orchestrate::ProducerSlot],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    mood_model: Option<&MoodModel>,
) -> Result<()> {
    let mood_model = resolve_mood_model(mood_model)?;
    for producer in producers {
        let name = producer.operator.as_str();
        if occupancy.is_blocked(name, Some(producer.facility), false)
            || !operbox.admits_facility(name, producer.facility)
        {
            continue;
        }
        match producer.facility {
            FacilityKind::ControlCenter => {
                let control = assignment.control_operators();
                if control.len() >= 5 {
                    continue;
                }
                let op = operbox
                    .progress_of(name)
                    .map(|p| AssignedOperator::from_progress(name, p))
                    .unwrap_or_else(|| AssignedOperator::new(name, producer.elite));
                let mut ops = control;
                ops.push(op);
                let control_operators = ops
                    .iter()
                    .map(|operator| (operator.name.clone(), operator.elite))
                    .collect::<Vec<_>>();
                if mood_model.control_global_recovery_has_conflict(&control_operators) {
                    if producer.optional {
                        continue;
                    }
                    assignment.construction_warnings.push(format!(
                        "control producer {} conflicts with an existing global recovery owner",
                        producer.operator
                    ));
                    continue;
                }
                let control_room_id = RoomId::from("control");
                occupancy.mark_seat(
                    name,
                    control_room_id.clone(),
                    FacilityKind::ControlCenter,
                    SeatOrigin::PipelineFill,
                );
                assignment.set_room(control_room_id, ops);
            }
            facility => {
                let Some(room) = blueprint
                    .rooms_of(facility)
                    .into_iter()
                    .find(|r| assignment.operators_in(&r.id).is_empty())
                else {
                    continue;
                };
                let op = operbox
                    .progress_of(name)
                    .map(|p| AssignedOperator::from_progress(name, p))
                    .unwrap_or_else(|| AssignedOperator::new(name, producer.elite));
                occupancy.mark_seat(name, room.id.clone(), facility, SeatOrigin::PipelineFill);
                assignment.set_room(room.id.clone(), vec![op]);
            }
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub(super) fn assign_dorm_producers_with_occupancy(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    for room in blueprint.rooms_of(FacilityKind::Dormitory) {
        if !assignment.operators_in(&room.id).is_empty() {
            continue;
        }
        let Some((name, progress)) = best_dorm_producer_in_occupancy(operbox, instances, occupancy)
        else {
            continue;
        };
        occupancy.mark_seat(
            name.clone(),
            room.id.clone(),
            FacilityKind::Dormitory,
            SeatOrigin::PipelineFill,
        );
        assignment.set_room(
            room.id.clone(),
            vec![AssignedOperator::from_progress(name, progress)],
        );
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn cleanup_unused_sphinx_urrbian_dorm_anchor_with_occupancy(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) {
    if assignment.auto_rotation {
        return;
    }

    let sphinx_used = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::TradePost)
        .any(|room| {
            assignment
                .operators_in(&room.id)
                .iter()
                .any(|op| op.name == SPHINX_NAME)
        });
    if sphinx_used {
        return;
    }

    for room in &blueprint.rooms {
        if room.kind != FacilityKind::Dormitory {
            continue;
        }
        let ops = assignment.operators_in(&room.id);
        if ops.len() == 1 && ops[0].name == URRBIAN_NAME {
            assignment.set_room(room.id.clone(), Vec::new());
            occupancy.revoke_seat_in_room(URRBIAN_NAME, &room.id);
        }
    }
}

fn best_dorm_producer_in_occupancy(
    operbox: &OperBox,
    instances: &OperatorInstances,
    occupancy: &OccupancyState,
) -> Option<(String, crate::roster::OperatorProgress)> {
    let mut best: Option<(String, crate::roster::OperatorProgress)> = None;
    for (name, progress) in &operbox.owned {
        if occupancy.is_blocked(name, Some(FacilityKind::Dormitory), false) || progress.elite < 2 {
            continue;
        }
        let tier = crate::tier::PromotionTier::from_progress(*progress);
        let buffs = instances.resolve_dorm_buff_ids(name, tier);
        if !buffs.iter().any(|b| b == SENXI_DORM_CUISINE_BUFF) {
            continue;
        }
        let replace = best.as_ref().is_none_or(|(_, best)| {
            progress.elite > best.elite
                || (progress.elite == best.elite && progress.level > best.level)
        });
        if replace {
            best = Some((name.clone(), *progress));
        }
    }
    best
}
