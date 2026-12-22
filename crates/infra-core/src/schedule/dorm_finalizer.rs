use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{Error, Result};
use crate::layout::{
    AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, RoomBlueprint,
    RoomId,
};
use crate::operbox::OperBox;

use super::fiammetta_events::FIAMMETTA_NAME;
use super::rotation_types::{DormRestPlan, TeamShiftResult};

pub(crate) struct PlannedShiftDorm {
    pub rooms: Vec<(RoomId, Vec<AssignedOperator>)>,
    pub placed_ordinary_names: HashSet<String>,
    pub warning: Option<DormFinalizerWarning>,
}

/// 普通轮换休息不足时保留给报告层的确定性信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DormFinalizerWarning {
    pub shift_index: usize,
    pub available_beds: usize,
    pub candidate_count: usize,
    pub omitted_names: Vec<String>,
}

pub(crate) fn render_warning(warning: DormFinalizerWarning) -> String {
    format!(
        "shift {} 宿舍普通休息候选 {} 人超过可用空床 {}，普通休息启用 MAA autofill: {}",
        warning.shift_index + 1,
        warning.candidate_count,
        warning.available_beds,
        warning.omitted_names.join(", ")
    )
}

/// 扫描整个轮换周期，找出任意班次存在 `work_mood == Some(0)` 的受保护干员名单
/// （如自动化组 + 承曦格雷伊下的 0 心情 `Lancet-2`）；这些干员严禁进入宿舍。
pub(crate) fn zero_mood_protected_names(shifts: &[TeamShiftResult]) -> HashSet<String> {
    shifts
        .iter()
        .flat_map(|shift| {
            shift
                .assignment
                .iter_rooms()
                .flat_map(|room| room.operators.iter())
                .chain(shift.assignment.training_assist.iter())
        })
        .filter(|operator| operator.work_mood == Some(0))
        .map(|operator| operator.name.clone())
        .collect()
}

/// 识别周期级携带 `work_mood == Some(0)` 且在 `AssignmentPlan` 锚点中声明了 `rest_facility`
/// 的干员（当前精准命中自动化组 + 承曦格雷伊下的 `Lancet-2 -> Workshop`）。
pub(crate) fn zero_mood_rest_facilities(
    plans: &[AssignmentPlan],
    shifts: &[TeamShiftResult],
) -> Vec<(AssignedOperator, FacilityKind)> {
    let mut zero_mood_ops: BTreeMap<String, AssignedOperator> = BTreeMap::new();
    for shift in shifts {
        for operator in shift
            .assignment
            .iter_rooms()
            .flat_map(|room| room.operators.iter())
            .chain(shift.assignment.training_assist.iter())
        {
            if operator.work_mood == Some(0) {
                zero_mood_ops
                    .entry(operator.name.clone())
                    .or_insert_with(|| operator.clone());
            }
        }
    }
    if zero_mood_ops.is_empty() {
        return Vec::new();
    }
    let mut resolved = Vec::new();
    for (name, operator) in zero_mood_ops {
        let rest_facility = plans
            .iter()
            .flat_map(|plan| plan.anchors.iter())
            .find_map(|anchor| {
                (anchor.operator == name
                    && (anchor.work_mood == Some(0) || operator.work_mood == Some(0)))
                .then_some(anchor.rest_facility)
                .flatten()
            });
        if let Some(rest_facility) = rest_facility {
            resolved.push((operator, rest_facility));
        }
    }
    resolved
}

/// 判断某干员在该班次是否处于其周期级 0 心情休息设施占位（如 `Lancet-2` 休班占位 `Workshop`）。
pub(crate) fn is_zero_mood_rest_facility_placement(
    blueprint: &BaseBlueprint,
    plans: &[AssignmentPlan],
    shifts: &[TeamShiftResult],
    assignment: &BaseAssignment,
    operator_name: &str,
) -> bool {
    let Some(room) = assignment.room_of_operator(operator_name) else {
        return false;
    };
    let Some(room_kind) = blueprint.room(&room.room_id).map(|spec| spec.kind) else {
        return false;
    };
    zero_mood_rest_facilities(plans, shifts)
        .iter()
        .any(|(operator, rest_kind)| operator.name == operator_name && *rest_kind == room_kind)
}

/// 在所有班次的工作 assignment 完成后，统一写入宿舍成员。
///
/// 普通休息成员只来自相邻班次的实际非宿舍工作差集：
/// `previous_work - current_work`（自动豁免周期级 `work_mood == Some(0)` 保护干员）。
/// 已有受保护宿舍成员和显式 `DormRestPlan` 优先保床；若普通休息超出剩余床位，
/// 按确定性优先级与宿舍恢复等级降序先填满全部可用床位，仅将真正溢出的干员写入告警并置 `dorm_autofill = true`。
pub(crate) fn finalize_dorms(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    shifts: &mut [TeamShiftResult],
) -> Result<Vec<DormFinalizerWarning>> {
    let ordinary_rest_by_shift = ordinary_rest_by_shift(blueprint, shifts);
    let shift_count = shifts.len();
    if shift_count == 0 {
        return Ok(Vec::new());
    }
    let work_names_by_shift: Vec<HashSet<String>> = shifts
        .iter()
        .map(|shift| shift.assignment.work_position_operator_names(blueprint))
        .collect();
    let room_kinds_by_shift: Vec<HashMap<String, FacilityKind>> = shifts
        .iter()
        .map(|shift| shift_work_room_kinds(blueprint, shift))
        .collect();
    let mut warnings = Vec::new();

    for (index, (shift, ordinary_rest)) in
        shifts.iter_mut().zip(&ordinary_rest_by_shift).enumerate()
    {
        let previous_index = (index + shift_count - 1) % shift_count;
        let next_index = (index + 1) % shift_count;
        let planned = match plan_shift_dorm(
            blueprint,
            operbox,
            ordinary_rest,
            shift,
            &work_names_by_shift[next_index],
            &room_kinds_by_shift[previous_index],
            &room_kinds_by_shift[next_index],
        ) {
            Ok(plan) => plan,
            Err(Error::ScheduleQuality(message)) => {
                shift.assignment.construction_warnings.push(message);
                continue;
            }
            Err(error) => return Err(error),
        };
        for (room_id, operators) in planned.rooms {
            shift.assignment.set_room(room_id, operators);
        }
        shift.assignment.dorm_ordinary_rest_names = planned.placed_ordinary_names;
        shift.assignment.dorm_autofill = planned.warning.is_some();
        if let Some(warning) = planned.warning {
            warnings.push(warning);
        }
    }

    Ok(warnings)
}

pub(crate) fn warnings(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    shifts: &[TeamShiftResult],
) -> Result<Vec<DormFinalizerWarning>> {
    let ordinary_rest_by_shift = ordinary_rest_by_shift(blueprint, shifts);
    warnings_with_ordinary_rest(blueprint, operbox, shifts, &ordinary_rest_by_shift)
}

pub(crate) fn ordinary_rest_by_shift(
    blueprint: &BaseBlueprint,
    shifts: &[TeamShiftResult],
) -> Vec<Vec<AssignedOperator>> {
    let work_by_shift = working_operators_by_shift(blueprint, shifts);
    let zero_mood_protected = zero_mood_protected_names(shifts);
    (0..shifts.len())
        .map(|index| ordinary_rest_for_shift(&work_by_shift, &zero_mood_protected, index))
        .collect()
}

pub(crate) fn recompute_dorm_plans_with_ordinary_rest(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    shifts: &[TeamShiftResult],
    ordinary_rest_by_shift: &[Vec<AssignedOperator>],
) -> Result<Vec<PlannedShiftDorm>> {
    if ordinary_rest_by_shift.len() != shifts.len() {
        return Err(Error::msg(format!(
            "ordinary_rest_by_shift length {} does not match shifts length {}",
            ordinary_rest_by_shift.len(),
            shifts.len()
        )));
    }
    let shift_count = shifts.len();
    if shift_count == 0 {
        return Ok(Vec::new());
    }
    let work_names_by_shift: Vec<HashSet<String>> = shifts
        .iter()
        .map(|shift| shift.assignment.work_position_operator_names(blueprint))
        .collect();
    let room_kinds_by_shift: Vec<HashMap<String, FacilityKind>> = shifts
        .iter()
        .map(|shift| shift_work_room_kinds(blueprint, shift))
        .collect();

    let mut plans = Vec::with_capacity(shift_count);
    for (index, (shift, ordinary_rest)) in shifts.iter().zip(ordinary_rest_by_shift).enumerate() {
        let previous_index = (index + shift_count - 1) % shift_count;
        let next_index = (index + 1) % shift_count;
        plans.push(plan_shift_dorm(
            blueprint,
            operbox,
            ordinary_rest,
            shift,
            &work_names_by_shift[next_index],
            &room_kinds_by_shift[previous_index],
            &room_kinds_by_shift[next_index],
        )?);
    }
    Ok(plans)
}

pub(crate) fn warnings_with_ordinary_rest(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    shifts: &[TeamShiftResult],
    ordinary_rest_by_shift: &[Vec<AssignedOperator>],
) -> Result<Vec<DormFinalizerWarning>> {
    Ok(
        recompute_dorm_plans_with_ordinary_rest(
            blueprint,
            operbox,
            shifts,
            ordinary_rest_by_shift,
        )?
        .into_iter()
        .filter_map(|plan| plan.warning)
        .collect(),
    )
}

fn working_operators_by_shift(
    blueprint: &BaseBlueprint,
    shifts: &[TeamShiftResult],
) -> Vec<Vec<AssignedOperator>> {
    shifts
        .iter()
        .map(|shift| working_operators(blueprint, &shift.assignment))
        .collect()
}

fn shift_work_room_kinds(
    blueprint: &BaseBlueprint,
    shift: &TeamShiftResult,
) -> HashMap<String, FacilityKind> {
    let mut kinds = HashMap::new();
    for room in shift.assignment.iter_rooms() {
        let Some(spec) = blueprint.room(&room.room_id) else {
            continue;
        };
        if spec.kind == FacilityKind::Dormitory {
            continue;
        }
        for operator in &room.operators {
            kinds.entry(operator.name.clone()).or_insert(spec.kind);
        }
    }
    if let Some(assist) = &shift.assignment.training_assist {
        kinds
            .entry(assist.name.clone())
            .or_insert(FacilityKind::TrainingRoom);
    }
    kinds
}

fn facility_rest_priority(kind: Option<FacilityKind>) -> u8 {
    match kind {
        // 单席高耗（1.25–2.0/h）且受 `auxiliary_shift_budget` 强制校验。
        Some(FacilityKind::Office) => 0,
        // 至多 2 席且受 `auxiliary_shift_budget` 强制校验。
        Some(FacilityKind::MeetingRoom) => 1,
        // 核心生产岗位。
        Some(FacilityKind::Factory | FacilityKind::TradePost | FacilityKind::PowerPlant) => 2,
        // 控制中枢 5 席减免后低耗（≤ 0.75/h）。
        Some(FacilityKind::ControlCenter) => 3,
        Some(
            FacilityKind::Recycle
            | FacilityKind::Workshop
            | FacilityKind::TrainingRoom
            | FacilityKind::Dormitory,
        )
        | None => 4,
    }
}

fn ordinary_rest_for_shift(
    work_by_shift: &[Vec<AssignedOperator>],
    zero_mood_protected: &HashSet<String>,
    index: usize,
) -> Vec<AssignedOperator> {
    let len = work_by_shift.len();
    let previous_index = (index + len - 1) % len;
    let current_names: HashSet<&str> = work_by_shift[index]
        .iter()
        .map(|operator| operator.name.as_str())
        .collect();
    work_by_shift[previous_index]
        .iter()
        .filter(|operator| {
            !current_names.contains(operator.name.as_str())
                && !zero_mood_protected.contains(operator.name.as_str())
        })
        .cloned()
        .collect()
}

fn working_operators(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> Vec<AssignedOperator> {
    unique_operators(assignment.work_position_operators(blueprint).cloned())
}

fn plan_shift_dorm(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    ordinary_rest: &[AssignedOperator],
    shift: &TeamShiftResult,
    next_work_names: &HashSet<String>,
    prev_room_kinds: &HashMap<String, FacilityKind>,
    next_room_kinds: &HashMap<String, FacilityKind>,
) -> Result<PlannedShiftDorm> {
    let dorms = blueprint.rooms_of(FacilityKind::Dormitory);
    if dorms.is_empty() {
        let mut ordinary_names = HashSet::new();
        let mut omitted: Vec<_> = ordinary_rest
            .iter()
            .filter(|operator| ordinary_names.insert(operator.name.as_str()))
            .cloned()
            .collect();
        sort_ordinary_rest_candidates(
            &mut omitted,
            next_work_names,
            prev_room_kinds,
            next_room_kinds,
        );
        let warning = (!omitted.is_empty()).then_some(DormFinalizerWarning {
            shift_index: shift.index,
            available_beds: 0,
            candidate_count: omitted.len(),
            omitted_names: omitted.into_iter().map(|operator| operator.name).collect(),
        });
        return Ok(PlannedShiftDorm {
            rooms: Vec::new(),
            placed_ordinary_names: HashSet::new(),
            warning,
        });
    }

    // 剥离此前由 `dorm_finalizer` 填入的普通轮休人员，始终基于原始受保护占位重算，确保幂等。
    let existing = dorm_occupants_protected(blueprint, &shift.assignment);
    let existing_operators = existing
        .iter()
        .flat_map(|(_, operators)| operators.iter().cloned());
    let resting: Vec<_> = existing_operators
        .chain(ordinary_rest.iter().cloned())
        .collect();

    let special = shift
        .dorm_rest
        .as_ref()
        .map(|plan| special_rest_operators(plan, &resting, shift, operbox))
        .transpose()?;
    let special_names: HashSet<String> = special
        .as_ref()
        .map(|operators| {
            operators
                .iter()
                .map(|operator| operator.name.clone())
                .collect()
        })
        .unwrap_or_default();
    let fiammetta_room_index =
        if shift.fiammetta.is_some() && !special_names.contains(FIAMMETTA_NAME) {
            existing.iter().position(|(_, operators)| {
                operators
                    .iter()
                    .any(|operator| operator.name == FIAMMETTA_NAME)
            })
        } else {
            None
        };
    let fiammetta_operator = fiammetta_room_index.and_then(|index| {
        existing[index]
            .1
            .iter()
            .find(|operator| operator.name == FIAMMETTA_NAME)
            .cloned()
    });

    let capacities: Vec<usize> = dorms
        .iter()
        .map(|room| room.dorm_bed_count().max(1) as usize)
        .collect();
    let fill_order = dorm_fill_order(&dorms);
    let total_capacity: usize = capacities.iter().sum();
    let special_room_index = shift
        .dorm_rest
        .as_ref()
        .map(|plan| {
            dorms
                .iter()
                .position(|room| room.id == plan.room_id)
                .ok_or_else(|| {
                    Error::schedule_quality(format!(
                        "shift {} dorm recovery room {} is not a dormitory",
                        shift.index + 1,
                        plan.room_id.0
                    ))
                })
        })
        .transpose()?;
    if let (Some(index), Some(special)) = (special_room_index, special.as_ref()) {
        let fiammetta_reserved =
            usize::from(fiammetta_room_index == Some(index) && fiammetta_operator.is_some());
        if fiammetta_reserved + special.len() > capacities[index] {
            return Err(Error::schedule_quality(format!(
                "shift {} dorm recovery group exceeds room {} capacity",
                shift.index + 1,
                dorms[index].id.0
            )));
        }
    }

    let preserved_names: HashSet<String> = existing
        .iter()
        .flat_map(|(_, operators)| operators)
        .map(|operator| operator.name.clone())
        .collect();
    let protected_count = preserved_names.len()
        + special
            .as_ref()
            .map(|operators| {
                operators
                    .iter()
                    .filter(|operator| !preserved_names.contains(&operator.name))
                    .count()
            })
            .unwrap_or(0);
    if protected_count > total_capacity {
        return Err(Error::schedule_quality(format!(
            "shift {} existing dorm occupants and recovery group exceed total dorm capacity",
            shift.index + 1
        )));
    }

    let mut placements: Vec<_> = dorms
        .iter()
        .map(|room| (room.id.clone(), Vec::new()))
        .collect();
    let mut seen_locked = special_names;
    if let (Some(index), Some(operator)) = (fiammetta_room_index, fiammetta_operator) {
        seen_locked.insert(operator.name.clone());
        placements[index].1.push(operator);
    }
    if let (Some(index), Some(special)) = (special_room_index, special) {
        placements[index].1.extend(special);
    }

    let mut spilled_preserved = Vec::new();
    for (index, (_, existing)) in existing.into_iter().enumerate() {
        let occupants = &mut placements[index].1;
        for operator in existing {
            if !seen_locked.insert(operator.name.clone()) {
                continue;
            }
            if occupants.len() < capacities[index] {
                occupants.push(operator);
            } else {
                spilled_preserved.push(operator);
            }
        }
    }
    fill_remaining_beds(&mut placements, &capacities, &fill_order, spilled_preserved);

    let mut ordinary_names = HashSet::new();
    let mut ordinary_new: Vec<_> = ordinary_rest
        .iter()
        .filter(|&operator| {
            ordinary_names.insert(operator.name.as_str()) && !seen_locked.contains(&operator.name)
        })
        .cloned()
        .collect();
    sort_ordinary_rest_candidates(
        &mut ordinary_new,
        next_work_names,
        prev_room_kinds,
        next_room_kinds,
    );

    let available_beds = total_capacity.saturating_sub(protected_count);
    let to_place_count = ordinary_new.len().min(available_beds);
    let omitted = ordinary_new.split_off(to_place_count);
    let placed_ordinary_names: HashSet<String> = ordinary_new
        .iter()
        .map(|operator| operator.name.clone())
        .collect();
    fill_remaining_beds(&mut placements, &capacities, &fill_order, ordinary_new);

    let warning = (!omitted.is_empty()).then_some(DormFinalizerWarning {
        shift_index: shift.index,
        available_beds,
        candidate_count: ordinary_names.len(),
        omitted_names: omitted.into_iter().map(|operator| operator.name).collect(),
    });

    Ok(PlannedShiftDorm {
        rooms: placements,
        placed_ordinary_names,
        warning,
    })
}

fn sort_ordinary_rest_candidates(
    candidates: &mut [AssignedOperator],
    next_work_names: &HashSet<String>,
    prev_room_kinds: &HashMap<String, FacilityKind>,
    next_room_kinds: &HashMap<String, FacilityKind>,
) {
    // 确定性稳定排序：
    // 1. 下一班立即返岗者优先；
    // 2. 结合上一班与下一班岗位取更高休息优先级：
    //    办公室(0) > 会客室(1) > 核心生产(2) > 控制中枢(3) > 回收/加工/训练/其他(4)；
    // 3. 保持原始确定性顺序。
    candidates.sort_by_key(|operator| {
        let name = operator.name.as_str();
        (
            !next_work_names.contains(name),
            facility_rest_priority(prev_room_kinds.get(name).copied())
                .min(facility_rest_priority(next_room_kinds.get(name).copied())),
        )
    });
}

fn dorm_fill_order(dorms: &[&RoomBlueprint]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..dorms.len()).collect();
    order.sort_by(|&a, &b| {
        dorms[b]
            .dorm_skill_level()
            .cmp(&dorms[a].dorm_skill_level())
    });
    order
}

fn fill_remaining_beds(
    placements: &mut [(RoomId, Vec<AssignedOperator>)],
    capacities: &[usize],
    fill_order: &[usize],
    operators: Vec<AssignedOperator>,
) {
    let mut remaining = operators.into_iter();
    for &index in fill_order {
        let occupants = &mut placements[index].1;
        let free_beds = capacities[index].saturating_sub(occupants.len());
        occupants.extend(remaining.by_ref().take(free_beds));
    }
}

fn dorm_occupants_protected(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> Vec<(RoomId, Vec<AssignedOperator>)> {
    blueprint
        .rooms_of(FacilityKind::Dormitory)
        .into_iter()
        .map(|room| {
            let protected = assignment
                .operators_in(&room.id)
                .iter()
                .filter(|operator| {
                    !assignment
                        .dorm_ordinary_rest_names
                        .contains(operator.name.as_str())
                })
                .cloned()
                .collect();
            (room.id.clone(), protected)
        })
        .collect()
}

fn special_rest_operators(
    plan: &DormRestPlan,
    existing: &[AssignedOperator],
    shift: &TeamShiftResult,
    operbox: &OperBox,
) -> Result<Vec<AssignedOperator>> {
    let names = [&plan.single_manager, &plan.group_manager, &plan.target];
    let unique_names: HashSet<&str> = names.iter().map(|name| name.as_str()).collect();
    if unique_names.len() != names.len() {
        return Err(Error::schedule_quality(format!(
            "shift {} dorm recovery group contains duplicate members",
            shift.index + 1
        )));
    }

    names
        .into_iter()
        .map(|name| {
            existing
                .iter()
                .find(|operator| operator.name == *name)
                .cloned()
                .or_else(|| {
                    operbox
                        .progress_of(name)
                        .map(|progress| AssignedOperator::from_progress(name, progress))
                })
                .ok_or_else(|| {
                    Error::schedule_quality(format!(
                        "shift {} dorm recovery member {} is absent",
                        shift.index + 1,
                        name
                    ))
                })
        })
        .collect()
}

fn unique_operators(
    operators: impl IntoIterator<Item = AssignedOperator>,
) -> Vec<AssignedOperator> {
    let mut names = HashSet::new();
    operators
        .into_iter()
        .filter(|operator| names.insert(operator.name.clone()))
        .collect()
}
