use crate::error::Result;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::{OccupancyState, SeatOrigin};
use crate::mood::{resolve_mood_model, MoodModel};
use crate::operbox::OperBox;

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
