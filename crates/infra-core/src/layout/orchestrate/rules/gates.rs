use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::global_resource::GlobalResourceKey;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{FacilityKind, RoomBlueprint, RoomProduct};

use super::super::plan::ReserveReusePolicy;
use super::schema::{GateSpec, RuleCompileContext};

pub(super) struct GateReserve {
    pub reserve_id: String,
    pub role_id: String,
    pub operators: Vec<String>,
    pub eligible_rooms: Vec<crate::layout::blueprint::RoomId>,
    pub reuse_policy: ReserveReusePolicy,
    pub require_pre_split_halves: bool,
}

/// A rule prefix obeys the same hard control conflicts as ordinary control search.
/// Settlement owns effect-source legality; rule priority only decides which prefix survives.
pub(super) fn control_prefix_is_legal(
    ctx: &RuleCompileContext<'_>,
    assignment: &BaseAssignment,
) -> Result<bool> {
    let assigned = assignment.control_operators();
    if assigned.len() < 2 {
        return Ok(true);
    }
    let control: Vec<_> = assigned
        .iter()
        .map(|op| (op.name.clone(), op.elite))
        .collect();
    if crate::mood::resolve_mood_model(ctx.mood_model)?
        .control_global_recovery_has_conflict(&control)
    {
        return Ok(false);
    }
    let layout = crate::layout::resolve_control_input_layout(
        ctx.blueprint,
        assignment,
        ctx.instances,
        ctx.table,
        ctx.mood,
    )?;
    let operators: Vec<_> = assigned
        .iter()
        .map(|op| crate::control::ControlOperator {
            name: op.name.clone(),
            elite: op.elite,
            buff_ids: ctx.instances.resolve_control_buff_ids(&op.name, op.tier()),
            tags: ctx.instances.tags_for(&op.name, op.tier()),
        })
        .collect();
    let result =
        crate::control::solve_control_with_layout(&operators, ctx.mood, &layout, ctx.table);
    Ok(!result.effect_ledger.has_conflicting_effect_sources())
}

pub(super) fn static_gates_match(gates: &[GateSpec], ctx: &RuleCompileContext<'_>) -> bool {
    gates.iter().all(|gate| match gate {
        GateSpec::FacilityCount { facility, min, max } => {
            in_range(ctx.blueprint.count_facility(*facility), *min, *max)
        }
        GateSpec::TradeOrderCount { order, min, max } => {
            let count = ctx
                .blueprint
                .rooms
                .iter()
                .filter(|room| {
                    matches!(room.product, Some(RoomProduct::Trade { order: actual }) if actual == *order)
                })
                .count()
                .min(u8::MAX as usize) as u8;
            in_range(count, *min, *max)
        }
        GateSpec::ManufactureRecipeCount { recipe, min, max } => {
            let count = ctx
                .blueprint
                .rooms
                .iter()
                .filter(|room| {
                    matches!(room.product, Some(RoomProduct::Factory { recipe: actual }) if actual == *recipe)
                })
                .count()
                .min(u8::MAX as usize) as u8;
            in_range(count, *min, *max)
        }
        GateSpec::ResourceAtLeast { .. } | GateSpec::TradeRoleFeasible { .. } => true,
        GateSpec::OperatorAvailable { name, elite } => ctx
            .operbox
            .progress_of(name)
            .is_some_and(|progress| progress.elite >= *elite),
        GateSpec::OperatorUnavailable { name, elite } => ctx
            .operbox
            .progress_of(name)
            .is_none_or(|progress| progress.elite < *elite),
    })
}

fn in_range(value: u8, min: u8, max: Option<u8>) -> bool {
    value >= min && max.is_none_or(|max| value <= max)
}

pub(super) fn dynamic_gates_match(
    gates: &[GateSpec],
    ctx: &RuleCompileContext<'_>,
    assignment: &BaseAssignment,
    used: &HashSet<String>,
    anchors: &[super::super::plan::SystemAnchor],
) -> Result<Option<Vec<GateReserve>>> {
    if !gates.iter().any(|gate| {
        matches!(
            gate,
            GateSpec::ResourceAtLeast { .. } | GateSpec::TradeRoleFeasible { .. }
        )
    }) {
        return Ok(Some(Vec::new()));
    }
    ctx.cancel.check()?;
    let mut gate_assignment = assignment.clone();
    for anchor in anchors
        .iter()
        .filter(|anchor| anchor.facility == FacilityKind::TradePost && anchor.room_id.is_none())
    {
        let Some(room) = ctx.blueprint.rooms.iter().find(|room| {
            room.kind == FacilityKind::TradePost
                && gate_assignment.operators_in(&room.id).len() < room.operator_capacity()
                && anchor.trade_order.is_none_or(|order| {
                    matches!(room.product, Some(RoomProduct::Trade { order: actual }) if actual == order)
                })
        }) else {
            return Ok(None);
        };
        let Some(progress) = ctx.operbox.progress_of(&anchor.operator) else {
            return Ok(None);
        };
        let mut operators = gate_assignment.operators_in(&room.id).to_vec();
        operators.push(crate::layout::AssignedOperator::from_progress(
            &anchor.operator,
            progress,
        ));
        // Represent the required attendance for global producer atoms. The trial has no
        // effect on the anchors or on the rooms supplied to the actual trade search.
        gate_assignment.set_room(room.id.clone(), operators);
    }
    let assignment = &gate_assignment;
    let supports_perception = !assignment.auto_rotation
        && gates.iter().any(|gate| {
            matches!(gate, GateSpec::ResourceAtLeast { resource, .. }
            if GlobalResourceKey::parse(resource) == Some(GlobalResourceKey::Perception))
        })
        && crate::layout::deferred_support::has_perception_consumer(
            ctx.blueprint,
            assignment,
            ctx.instances,
            ctx.table,
        );
    let layout = if supports_perception {
        crate::layout::resolve::resolve_perception_gate_snapshot(
            ctx.blueprint,
            assignment,
            ctx.operbox,
            ctx.instances,
            ctx.table,
            ctx.mood,
            used,
        )?
    } else {
        crate::layout::resolve_layout_snapshot(
            ctx.blueprint,
            assignment,
            Some(ctx.instances),
            Some(ctx.table),
            ctx.mood,
        )?
    };
    let mut reserves = Vec::new();
    for gate in gates {
        ctx.cancel.check()?;
        match gate {
            GateSpec::ResourceAtLeast { resource, value } => {
                let key = GlobalResourceKey::parse(resource).ok_or_else(|| {
                    Error::msg(format!(
                        "unknown global resource key in orchestration gate: {resource:?}"
                    ))
                })?;
                if layout.global.get(key) < *value {
                    return Ok(None);
                }
            }
            GateSpec::TradeRoleFeasible {
                role,
                order,
                all_matching_rooms,
                reserve_as,
                reuse_policy,
                require_pre_split_halves,
            } => {
                let pool = crate::pool::build_trade_pool(
                    &ctx.operbox.trade_roster(ctx.instances),
                    ctx.instances,
                    ctx.table,
                )?;
                let mut matching_rooms: Vec<_> = ctx
                    .blueprint
                    .rooms
                    .iter()
                    .filter(|room| {
                        matches!(
                            room.product,
                            Some(RoomProduct::Trade { order: actual }) if actual == *order
                        )
                    })
                    .collect();
                matching_rooms.sort_by(|left, right| left.id.0.cmp(&right.id.0));
                if matching_rooms.is_empty() {
                    return Ok(None);
                }
                let shared_layout = Arc::new(layout.clone());
                let options_for = |room: &RoomBlueprint| crate::search::TradeSearchOptions {
                    trade_level: room.level,
                    operator_capacity: room.operator_capacity(),
                    mood: ctx.mood,
                    top_k: 20,
                    gold_production_lines: layout.gold_manu_line_count,
                    layout: Arc::clone(&shared_layout),
                    shift_hours: ctx.shift_hours,
                    order_mode: crate::trade::input::TradeSearchOrderMode::Single(*order),
                    full_pool: true,
                    cancel: ctx.cancel.clone(),
                    ..crate::search::TradeSearchOptions::default()
                };
                let first_room = matching_rooms[0];
                if first_room.operator_capacity() < 3 {
                    return Ok(None);
                }
                let first_hit = match crate::search::pick_trade_role_hit(
                    role,
                    &pool,
                    ctx.table,
                    options_for(first_room),
                    &layout,
                    used,
                    20,
                ) {
                    Ok(hit) => hit,
                    Err(Error::NoCandidate(_)) => return Ok(None),
                    Err(err) => return Err(err),
                };
                let reserved_operators = first_hit.names;
                let reserved_operator_set: HashSet<_> =
                    reserved_operators.iter().cloned().collect();
                let mut feasible = *all_matching_rooms;
                for room in &matching_rooms {
                    ctx.cancel.check()?;
                    let room_ok = if room.operator_capacity() < 3 {
                        false
                    } else {
                        match crate::search::pick_trade_role_hit_requiring(
                            role,
                            &pool,
                            ctx.table,
                            options_for(room),
                            &layout,
                            used,
                            20,
                            &reserved_operators,
                        ) {
                            Ok(hit) => {
                                hit.names.iter().cloned().collect::<HashSet<_>>()
                                    == reserved_operator_set
                            }
                            Err(Error::NoCandidate(_)) => false,
                            Err(err) => return Err(err),
                        }
                    };
                    if *all_matching_rooms {
                        if !room_ok {
                            feasible = false;
                            break;
                        }
                    } else if room_ok {
                        feasible = true;
                        break;
                    }
                }
                if !feasible {
                    return Ok(None);
                }
                if let Some(reserve_id) = reserve_as {
                    reserves.push(GateReserve {
                        reserve_id: reserve_id.clone(),
                        role_id: role.clone(),
                        operators: reserved_operators,
                        eligible_rooms: matching_rooms.iter().map(|room| room.id.clone()).collect(),
                        reuse_policy: *reuse_policy,
                        require_pre_split_halves: *require_pre_split_halves,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(Some(reserves))
}
