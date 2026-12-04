use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    resolve_layout_snapshot, AssignBaseOptions, AssignedOperator, AssignmentPlan, BaseAssignment,
    BaseBlueprint, FacilityKind, OccupancyState, ReserveReusePolicy, ResolvedRoleReserve, RoomId,
    SeatOrigin,
};
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::super::rotation_types::{FacilityHalf, RuntimeShiftBind};
use super::*;

/// 把全部生产设施（贸易/制造/发电）按同类房间交替切成两半，尽量均衡负载。
pub(super) fn split_production_facilities(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
    binds: &[RuntimeShiftBind],
    reserves: &[ResolvedRoleReserve],
    originium_pair: &OriginiumPairContext,
    issues: &mut Vec<String>,
) -> Result<[FacilityHalf; 2]> {
    let room_kind: HashMap<_, _> = blueprint
        .rooms
        .iter()
        .map(|room| (room.id.clone(), room.kind))
        .collect();
    let present = peak.operator_names();
    let construction_binds: Vec<Vec<String>> = binds
        .iter()
        .map(|bind| {
            for name in &bind.operators {
                if !present.contains(name) {
                    issues.push(format!("shift bind operator {name} missing from peak"));
                }
            }
            bind.operators
                .iter()
                .filter(|name| present.contains(*name))
                .cloned()
                .collect()
        })
        .collect();
    let mut half_components = crate::layout::pack_production_components(
        blueprint,
        peak,
        construction_binds.iter().map(Vec::as_slice),
    )
    .map_err(Error::msg)?;
    if originium_pair.room_id().is_some_and(|room_id| {
        !half_components
            .iter()
            .flatten()
            .any(|component| component.contains(room_id))
    }) {
        issues.push(format!(
            "{ORIGINIUM_PAIR_SYSTEM_ID}: frozen pair room {} is absent from production halves",
            originium_pair.room_id().expect("checked preclaim room").0
        ));
    }

    for reserve in reserves
        .iter()
        .filter(|reserve| reserve.reuse_policy == ReserveReusePolicy::EveryEligibleHalf)
    {
        let has_target = |components: &[Vec<RoomId>]| {
            components.iter().any(|component| {
                component
                    .iter()
                    .any(|room| reserve.eligible_rooms.contains(room))
            })
        };
        let has_h1 = has_target(&half_components[0]);
        let has_h2 = has_target(&half_components[1]);
        if has_h1 && has_h2 {
            continue;
        }
        if !has_h1 && !has_h2 {
            issues.push(format!(
                "rotation reserve {} has no production component in H1/H2",
                reserve.reserve_id
            ));
            continue;
        }
        if reserve.require_pre_split_halves {
            issues.push(format!(
                "rotation reserve {} was not naturally pre-split across H1/H2 before schedule",
                reserve.reserve_id
            ));
            continue;
        }
        let source = usize::from(!has_h1);
        let target = 1 - source;
        let eligible_count = |component: &[RoomId]| {
            component
                .iter()
                .filter(|room| reserve.eligible_rooms.contains(room))
                .count()
        };
        let component_index =
            half_components[source]
                .iter()
                .enumerate()
                .find_map(|(index, component)| {
                    (eligible_count(component) > 0
                        && half_components[source].iter().enumerate().any(
                            |(other_index, other)| {
                                other_index != index && eligible_count(other) > 0
                            },
                        ))
                    .then_some(index)
                });
        let Some(component_index) = component_index else {
            issues.push(format!(
                "rotation reserve {} eligible rooms are inseparable across H1/H2",
                reserve.reserve_id
            ));
            continue;
        };
        let moved_component = &half_components[source][component_index];
        if originium_pair
            .room_id()
            .is_some_and(|room_id| moved_component.contains(room_id))
        {
            issues.push(format!(
                "{ORIGINIUM_PAIR_SYSTEM_ID}: rotation reserve {} would move the frozen pair room component",
                reserve.reserve_id
            ));
            continue;
        }
        let moved = half_components[source].remove(component_index);
        half_components[target].push(moved);
    }

    let mut halves: [FacilityHalf; 2] = Default::default();
    for (half_index, components) in half_components.into_iter().enumerate() {
        for component in components {
            for room in component {
                match room_kind[&room] {
                    FacilityKind::TradePost => halves[half_index].trade.push(room),
                    FacilityKind::Factory => halves[half_index].manu.push(room),
                    FacilityKind::PowerPlant => halves[half_index].power.push(room),
                    _ => unreachable!(),
                }
            }
        }
    }
    eprintln!(
        "[rotation-debug] production halves H1 trade={:?} manu={:?} power={:?}; H2 trade={:?} manu={:?} power={:?}",
        halves[0].trade.iter().map(|room| room.0.as_str()).collect::<Vec<_>>(),
        halves[0].manu.iter().map(|room| room.0.as_str()).collect::<Vec<_>>(),
        halves[0].power.iter().map(|room| room.0.as_str()).collect::<Vec<_>>(),
        halves[1].trade.iter().map(|room| room.0.as_str()).collect::<Vec<_>>(),
        halves[1].manu.iter().map(|room| room.0.as_str()).collect::<Vec<_>>(),
        halves[1].power.iter().map(|room| room.0.as_str()).collect::<Vec<_>>(),
    );
    Ok(halves)
}

/// γ 替补半区：贸易沿用 core role 顺序，制造/发电站绑定搜索。
/// 约束（禁同站/禁同房）统一取自 peak Plan，与主路径 pipeline 同源。
#[allow(clippy::too_many_arguments)]
pub(super) fn assign_gamma_half(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    coexist_assignment: &BaseAssignment,
    durin_dorm_planning: Option<u8>,
    pools: &ProductionPools,
    table: &SkillTable,
    options: &AssignBaseOptions,
    half: &FacilityHalf,
    required_manu_by_room: &HashMap<RoomId, Vec<String>>,
    plan: &AssignmentPlan,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let effective_mood = options.effective_mood()?;
    let layout = resolve_layout_snapshot(
        blueprint,
        coexist_assignment,
        Some(instances),
        Some(table),
        effective_mood,
        durin_dorm_planning,
    )?;
    let trade_pool = pools.trade.clone();
    crate::layout::assign::assign_team_gamma_half_with_occupancy(
        blueprint,
        instances,
        coexist_assignment,
        durin_dorm_planning,
        &trade_pool,
        &pools.manu,
        &pools.power,
        table,
        &layout,
        options,
        &half.trade,
        &half.manu,
        &half.power,
        required_manu_by_room,
        plan,
        assignment,
        occupancy,
    )
}

pub(super) fn reserve_target_for_half(
    blueprint: &BaseBlueprint,
    reserve: &ResolvedRoleReserve,
    half: &FacilityHalf,
) -> Result<Option<RoomId>> {
    let half_rooms = match reserve.facility {
        FacilityKind::TradePost => &half.trade,
        FacilityKind::Factory => &half.manu,
        FacilityKind::PowerPlant => &half.power,
        facility => {
            return Err(Error::msg(format!(
                "rotation reserve {} has unsupported facility {:?}",
                reserve.reserve_id, facility
            )))
        }
    };
    let mut targets: Vec<_> = reserve
        .eligible_rooms
        .iter()
        .filter(|room_id| half_rooms.contains(room_id))
        .cloned()
        .collect();
    targets.sort_by(|left, right| left.0.cmp(&right.0));
    if let Some(room_id) = targets.first() {
        if blueprint.room(room_id).is_none() {
            return Err(Error::msg(format!(
                "rotation reserve {} target room {} missing",
                reserve.reserve_id, room_id.0
            )));
        }
    }
    Ok(targets.into_iter().next())
}

pub(super) fn place_rotation_reserve_at(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    reserve: &ResolvedRoleReserve,
    room_id: &RoomId,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let room = blueprint.room(room_id).ok_or_else(|| {
        Error::msg(format!(
            "rotation reserve {} target room {} missing",
            reserve.reserve_id, room_id.0
        ))
    })?;
    if room.kind != reserve.facility {
        return Err(Error::msg(format!(
            "rotation reserve {} target room {} has facility {:?}, expected {:?}",
            reserve.reserve_id, room_id.0, room.kind, reserve.facility
        )));
    }
    if !assignment.operators_in(room_id).is_empty()
        || reserve.operators.len() > room.operator_capacity()
        || reserve
            .operators
            .iter()
            .any(|name| occupancy.is_blocked(name, Some(room.kind), false))
    {
        return Err(Error::schedule_quality(format!(
            "rotation reserve {} cannot occupy {}",
            reserve.reserve_id, room_id.0
        )));
    }
    let operators = reserve
        .operators
        .iter()
        .map(|name| {
            let progress = operbox.progress_of(name).ok_or_else(|| {
                Error::msg(format!(
                    "rotation reserve {} operator {} missing from operbox",
                    reserve.reserve_id, name
                ))
            })?;
            Ok(AssignedOperator::from_progress(name, progress))
        })
        .collect::<Result<Vec<_>>>()?;
    for name in &reserve.operators {
        occupancy.mark_seat(name.clone(), room_id.clone(), room.kind, SeatOrigin::Seed);
    }
    assignment.set_room(room_id.clone(), operators);
    Ok(())
}

pub(super) fn place_rotation_reserves_for_halves(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    reserves: &[ResolvedRoleReserve],
    h1: &FacilityHalf,
    assignment_h1: &mut BaseAssignment,
    occupancy_h1: &mut OccupancyState,
    h2: &FacilityHalf,
    assignment_h2: &mut BaseAssignment,
    occupancy_h2: &mut OccupancyState,
) -> Result<Vec<String>> {
    let mut issues = Vec::new();
    for reserve in reserves {
        let mut trial_h1 = assignment_h1.clone();
        let mut trial_h2 = assignment_h2.clone();
        let mut trial_occupancy_h1 = occupancy_h1.clone();
        let mut trial_occupancy_h2 = occupancy_h2.clone();
        let outcome = (|| -> Result<()> {
            let target_h1 = reserve_target_for_half(blueprint, reserve, h1)?;
            let target_h2 = reserve_target_for_half(blueprint, reserve, h2)?;
            match reserve.reuse_policy {
                ReserveReusePolicy::Once => {
                    if let Some(target) = target_h1 {
                        place_rotation_reserve_at(
                            blueprint,
                            operbox,
                            reserve,
                            &target,
                            &mut trial_h1,
                            &mut trial_occupancy_h1,
                        )?;
                    } else if let Some(target) = target_h2 {
                        place_rotation_reserve_at(
                            blueprint,
                            operbox,
                            reserve,
                            &target,
                            &mut trial_h2,
                            &mut trial_occupancy_h2,
                        )?;
                    } else {
                        return Err(Error::schedule_quality(format!(
                            "rotation reserve {} has no eligible H1/H2 target",
                            reserve.reserve_id
                        )));
                    }
                }
                ReserveReusePolicy::EveryEligibleHalf => {
                    let target_h1 = target_h1.ok_or_else(|| {
                        Error::schedule_quality(format!(
                            "rotation reserve {} missing eligible H1 target",
                            reserve.reserve_id
                        ))
                    })?;
                    let target_h2 = target_h2.ok_or_else(|| {
                    Error::schedule_quality(format!(
                        "rotation reserve {} missing eligible H2 target; eligible={:?}; H1 trade={:?}; H2 trade={:?}",
                        reserve.reserve_id, reserve.eligible_rooms, h1.trade, h2.trade
                    ))
                })?;
                    place_rotation_reserve_at(
                        blueprint,
                        operbox,
                        reserve,
                        &target_h1,
                        &mut trial_h1,
                        &mut trial_occupancy_h1,
                    )?;
                    place_rotation_reserve_at(
                        blueprint,
                        operbox,
                        reserve,
                        &target_h2,
                        &mut trial_h2,
                        &mut trial_occupancy_h2,
                    )?;
                }
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                *assignment_h1 = trial_h1;
                *assignment_h2 = trial_h2;
                *occupancy_h1 = trial_occupancy_h1;
                *occupancy_h2 = trial_occupancy_h2;
            }
            Err(Error::ScheduleQuality(message)) => issues.push(message),
            Err(error) => return Err(error),
        }
    }
    Ok(issues)
}

/// `rotation_reserves` 只保证菲亚后处理之前的基础 γ 编制。这里在两半都完成普通
/// fill 后校验一次，防止后续改动在基础 rotation 阶段悄悄覆盖已解析 cohort。
pub(super) fn validate_rotation_reserves_before_postprocess(
    blueprint: &BaseBlueprint,
    reserves: &[ResolvedRoleReserve],
    h1: &FacilityHalf,
    assignment_h1: &BaseAssignment,
    h2: &FacilityHalf,
    assignment_h2: &BaseAssignment,
) -> Result<()> {
    let matches_reserve =
        |assignment: &BaseAssignment, room_id: &RoomId, reserve: &ResolvedRoleReserve| {
            let actual = assignment.operators_in(room_id);
            actual.len() == reserve.operators.len()
                && actual
                    .iter()
                    .all(|operator| reserve.operators.contains(&operator.name))
        };

    for reserve in reserves {
        let target_h1 = reserve_target_for_half(blueprint, reserve, h1)?;
        let target_h2 = reserve_target_for_half(blueprint, reserve, h2)?;
        let require_match =
            |half: &str, target: Option<RoomId>, assignment: &BaseAssignment| -> Result<()> {
                let target = target.ok_or_else(|| {
                    Error::schedule_quality(format!(
                        "rotation reserve {} missing {half} target before postprocess",
                        reserve.reserve_id
                    ))
                })?;
                if !matches_reserve(assignment, &target, reserve) {
                    return Err(Error::schedule_quality(format!(
                        "rotation reserve {} was overwritten in {half} room {} before postprocess",
                        reserve.reserve_id, target.0
                    )));
                }
                Ok(())
            };

        match reserve.reuse_policy {
            ReserveReusePolicy::Once => {
                if let Some(target) = target_h1 {
                    require_match("H1", Some(target), assignment_h1)?;
                } else {
                    require_match("H2", target_h2, assignment_h2)?;
                }
            }
            ReserveReusePolicy::EveryEligibleHalf => {
                require_match("H1", target_h1, assignment_h1)?;
                require_match("H2", target_h2, assignment_h2)?;
            }
        }
    }
    Ok(())
}

pub(super) fn production_half_from_peak(
    peak: &BaseAssignment,
    half: &FacilityHalf,
) -> BaseAssignment {
    let mut half_assignment = BaseAssignment::default();
    for room_id in half
        .trade
        .iter()
        .chain(half.manu.iter())
        .chain(half.power.iter())
    {
        if let Some(room) = peak.room_assignment(room_id) {
            if !room.operators.is_empty() {
                half_assignment.set_room_assignment(room.clone());
            }
        }
    }
    half_assignment
}

pub(super) fn print_trade_rotation_debug(label: &str, assignment: &BaseAssignment) {
    let mut rooms: Vec<_> = assignment
        .iter_rooms()
        .filter(|room| room.room_id.0.starts_with("trade_"))
        .map(|room| {
            (
                room.room_id.0.as_str(),
                room.operators
                    .iter()
                    .map(|operator| operator.name.as_str())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    rooms.sort_by(|left, right| left.0.cmp(right.0));
    eprintln!("[rotation-debug] {label} trade={rooms:?}");
}

pub(super) fn active_dependency_required_manu_by_room(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
    dependencies: &[crate::layout::ActiveDependency],
    binds: &[RuntimeShiftBind],
) -> HashMap<RoomId, Vec<String>> {
    // 已在班次绑定里的 required 成员跟随其绑定组同上同下，不能再被当作 γ 替补必须带上的人，
    // 否则（例如多萝西既是莱茵挂件又在制造站）会在绑定组休息的班次单独上岗。
    let required: HashSet<&str> = dependencies
        .iter()
        .flat_map(|dependency| dependency.required.iter().map(String::as_str))
        .filter(|name| {
            !binds
                .iter()
                .any(|bind| bind.operators.iter().any(|member| member == name))
        })
        .collect();
    let mut by_room = HashMap::new();
    for room in peak.iter_rooms() {
        if !blueprint
            .room(&room.room_id)
            .is_some_and(|blueprint_room| blueprint_room.kind == FacilityKind::Factory)
        {
            continue;
        }
        let names: Vec<String> = room
            .operators
            .iter()
            .filter(|operator| required.contains(operator.name.as_str()))
            .map(|operator| operator.name.clone())
            .collect();
        if !names.is_empty() {
            by_room.insert(room.room_id.clone(), names);
        }
    }
    by_room
}

pub(super) fn bound_control_operators_for_half(
    blueprint: &BaseBlueprint,
    peak: &BaseAssignment,
    binds: &[RuntimeShiftBind],
    half: &FacilityHalf,
) -> HashSet<String> {
    let room_for = |name: &str| peak.room_of_operator(name);
    binds
        .iter()
        .filter(|bind| {
            bind.operators.iter().any(|name| {
                room_for(name).is_some_and(|room| {
                    half.trade.contains(&room.room_id)
                        || half.manu.contains(&room.room_id)
                        || half.power.contains(&room.room_id)
                })
            })
        })
        .flat_map(|bind| &bind.operators)
        .filter(|name| {
            room_for(name).is_some_and(|room| {
                blueprint
                    .room(&room.room_id)
                    .is_some_and(|room| room.kind == FacilityKind::ControlCenter)
            })
        })
        .cloned()
        .collect()
}

pub(super) struct GammaProductionContext {
    pub(super) assignment: BaseAssignment,
}

/// γ 接替某半区时，该半区所属 bind 队正在休息；其绑定中枢 producer 不能继续
/// 出现在搜索上下文。未绑定 producer 允许进入 γ 候选，收益按实际在场结算
/// （ADR 0004 D6：轮换搜索 heuristic，不后置新建 cohort）。
pub(super) fn gamma_production_coexist_seed(
    blueprint: &BaseBlueprint,
    shared: &BaseAssignment,
    peak: &BaseAssignment,
    binds: &[RuntimeShiftBind],
    replaced_half: &FacilityHalf,
    active_half_assignment: &BaseAssignment,
) -> GammaProductionContext {
    let resting_control = bound_control_operators_for_half(blueprint, peak, binds, replaced_half);
    let mut seed = shared.clone();
    let active_control: Vec<_> = peak
        .control_operators()
        .into_iter()
        .filter(|operator| !resting_control.contains(&operator.name))
        .collect();
    if !active_control.is_empty() {
        seed.set_room("control", active_control);
    }
    merge_rooms(&mut seed, active_half_assignment);
    GammaProductionContext { assignment: seed }
}

pub(super) struct ProductionPools {
    pub(super) trade: crate::pool::TradePool,
    pub(super) manu: crate::pool::ManuPool,
    pub(super) power: crate::pool::PowerPool,
}

pub(super) fn operators_of(assignment: &BaseAssignment) -> Vec<String> {
    let mut names: Vec<String> = assignment
        .iter_rooms()
        .flat_map(|r| r.operators.iter().map(|o| o.name.clone()))
        .collect();
    names.sort();
    names.dedup();
    names
}

pub(super) fn merge_rooms(target: &mut BaseAssignment, source: &BaseAssignment) {
    for room in source.iter_rooms() {
        if room.operators.is_empty() {
            continue;
        }
        target.set_room_assignment(room.clone());
    }
}

pub(super) fn clear_room(assignment: &mut BaseAssignment, room_id: &str) {
    assignment.remove_room(room_id);
}

pub(super) fn clear_room_efficiency(assignment: &mut BaseAssignment, room_id: &RoomId) {
    assignment.clear_room_efficiency(room_id);
}
