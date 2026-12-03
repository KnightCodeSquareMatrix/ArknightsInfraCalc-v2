use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{
    station_operator_capacity, BaseBlueprint, FacilityKind, RoomBlueprint, RoomId, RoomProduct,
};
use crate::layout::context::LayoutContext;
use crate::layout::{BlockedNameLookup, OccupancyState};
use crate::pool::TradePool;
use crate::search::{
    pick_trade_role_hit_requiring, query_trade_meta_then_plain_with_cancel, TradeMetaPickOptions,
    TradeSearchHit, TradeSearchOptions,
};
use crate::skill_table::SkillTable;
use crate::trade::input::{TradeOrderKind, TradeSearchOrderMode};
use crate::types::Action;

use super::commit::{commit_trade_room_with_occupancy, trade_hit_names};
use super::{AssignBaseOptions, TradeRolePreference};

use crate::trade::legality::{
    witch_core_station_ok, TEQUILA_NAME as TEQUILA_TRADE_NAME, WITCH_NAME as WITCH_TRADE_NAME,
};

const DOCUS_TRADE_NAME: &str = "但书";
const CLOSURE_TRADE_NAME: &str = "可露希尔";

pub(super) fn trade_room_has_operator(
    assignment: &BaseAssignment,
    room_id: &RoomId,
    name: &str,
) -> bool {
    assignment
        .operators_in(room_id)
        .iter()
        .any(|o| o.name == name)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_trade_remainder_with_occupancy(
    blueprint: &BaseBlueprint,
    pool: &TradePool,
    table: &SkillTable,
    instances: &OperatorInstances,
    gold_lines: u32,
    options: &AssignBaseOptions,
    durin_dorm_planning: Option<u8>,
    plan_anchors: &[crate::layout::orchestrate::SystemAnchor],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    assign_trade_remainder_with_occupancy_skipping(
        blueprint,
        pool,
        table,
        instances,
        gold_lines,
        options,
        durin_dorm_planning,
        plan_anchors,
        None,
        assignment,
        occupancy,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_trade_remainder_with_occupancy_skipping(
    blueprint: &BaseBlueprint,
    pool: &TradePool,
    table: &SkillTable,
    instances: &OperatorInstances,
    gold_lines: u32,
    options: &AssignBaseOptions,
    durin_dorm_planning: Option<u8>,
    plan_anchors: &[crate::layout::orchestrate::SystemAnchor],
    skip_room: Option<&RoomId>,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let mut rooms: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|room| {
            room.kind == FacilityKind::TradePost
                && skip_room.is_none_or(|skip| &room.id != skip)
                && assignment.operators_in(&room.id).len() < room.operator_capacity()
        })
        .collect();

    while let Some(room) =
        take_next_trade_room_with_occupancy(&mut rooms, pool, assignment, occupancy)
    {
        let effective_mood = options.effective_mood()?;
        let current_layout = crate::layout::resolve_layout_snapshot(
            blueprint,
            assignment,
            Some(instances),
            Some(table),
            effective_mood,
            durin_dorm_planning,
        )?;
        let order = trade_order_from_room(room)?;
        let existing = assignment.operators_in(&room.id);
        let anchors: Vec<_> = existing.iter().map(|op| op.name.clone()).collect();
        if anchors.is_empty()
            && pool.entries.iter().all(|entry| {
                occupancy.is_blocked(&entry.name, Some(FacilityKind::TradePost), false)
            })
        {
            continue;
        }
        let mut query = occupancy.query_for_room(Some(FacilityKind::TradePost));
        query.allow_room_seats(assignment, &room.id);
        let hit = pick_trade_meta_then_plain_readonly(
            pool,
            table,
            &current_layout,
            gold_lines,
            options,
            order,
            room.level,
            &query,
            &anchors,
            false,
        );
        let hit = match hit {
            Ok(hit) => hit,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(Error::NoCandidate(message)) => {
                if let Some(anchor) = plan_anchors.iter().find(|anchor| {
                    anchor.optional_trade_role.is_some()
                        && anchor.room_id.as_ref() == Some(&room.id)
                        && anchors.iter().any(|name| name == &anchor.operator)
                }) {
                    return Err(Error::OptionalTradeRoleInfeasible {
                        system_id: anchor.system_id.clone(),
                        role_id: anchor.optional_trade_role.clone().unwrap_or_default(),
                        operator: anchor.operator.clone(),
                        message: format!("trade {}: {message}", room.id.0),
                    });
                }
                if plan_anchors.iter().any(|anchor| {
                    anchor.system_id == "pozyomka_durin"
                        && anchor.facility == FacilityKind::TradePost
                        && anchor.trade_order == Some(TradeOrderKind::Gold)
                        && anchor.optional_trade_role.is_none()
                        && anchor.room_id.as_ref() == Some(&room.id)
                        && anchors.iter().any(|name| name == &anchor.operator)
                }) {
                    return Err(Error::GoldFlowCoreInfeasible {
                        message: format!(
                            "four-gold core cannot complete required trade room {}: {message}",
                            room.id.0
                        ),
                    });
                }
                assignment
                    .construction_warnings
                    .push(format!("trade {}: {message}", room.id.0));
                continue;
            }
            Err(error) => return Err(error),
        };
        let hit = if options.auto_rotation {
            let required_names: HashSet<String> = anchors.iter().cloned().collect();
            let Some(pruned) = prune_auto_zero_marginal_trade_hit(
                hit,
                &required_names,
                room.level,
                order,
                gold_lines,
                &current_layout,
                pool,
                table,
                options,
            )?
            else {
                continue;
            };
            pruned
        } else {
            hit
        };
        commit_trade_room_with_occupancy(assignment, &room.id, &hit, pool, occupancy)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prune_auto_zero_marginal_trade_hit(
    hit: TradeSearchHit,
    required_names: &HashSet<String>,
    room_level: u8,
    order: TradeOrderKind,
    gold_lines: u32,
    layout: &LayoutContext,
    pool: &TradePool,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<Option<TradeSearchHit>> {
    let mut names = trade_hit_names(&hit).to_vec();
    if names.is_empty() {
        return Ok(None);
    }
    let hours = layout.evaluation_hours(options.shift_hours)?;
    let shared_layout = Arc::new(layout.clone());
    let to_trade_op = |name: &str| {
        pool.entry(name)
            .map(|entry| entry.to_trade_operator())
            .unwrap_or_else(|| crate::trade::input::TradeOperator {
                name: name.to_string(),
                elite: 0,
                buff_ids: Vec::new(),
                tags: Vec::new(),
                compiled_atoms: Arc::from([]),
            })
    };
    let effective_mood = options.effective_mood()?;
    let eval_ops = |ops: Vec<crate::trade::input::TradeOperator>| -> Result<(f64, f64, i32)> {
        let solved = crate::trade::solve_trade_with_shift(
            &crate::trade::TradeRoomInput {
                level: room_level,
                operators: ops,
                order_count: None,
                mood: effective_mood,
                gold_production_lines: Some(gold_lines),
                durin_virtual_lines: None,
                human_fireworks: None,
                layout: Arc::clone(&shared_layout),
                active_order_kind: order,
            },
            table,
            hours,
        )?;
        Ok((
            solved.efficiency.final_efficiency.as_f64(),
            solved.efficiency.total_efficiency.as_f64(),
            solved.final_order_limit,
        ))
    };
    let mut pruned_any = false;
    loop {
        if names.is_empty() {
            return Ok(None);
        }
        let current_ops: Vec<_> = names.iter().map(|name| to_trade_op(name)).collect();
        let (cur_final, cur_total, cur_limit) = eval_ops(current_ops.clone())?;
        let mut remove_idx = None;
        for (idx, name) in names.iter().enumerate() {
            if required_names.contains(name) {
                continue;
            }
            let mut dummy_ops = current_ops.clone();
            dummy_ops[idx] = crate::trade::input::TradeOperator {
                name: "\0trade-marginal-dummy".to_string(),
                elite: 0,
                buff_ids: Vec::new(),
                tags: Vec::new(),
                compiled_atoms: Arc::from([]),
            };
            let (dummy_final, dummy_total, dummy_limit) = eval_ops(dummy_ops)?;
            if cur_final <= dummy_final + 1e-9
                && cur_total <= dummy_total + 1e-9
                && cur_limit <= dummy_limit
            {
                remove_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = remove_idx {
            names.remove(idx);
            pruned_any = true;
        } else {
            break;
        }
    }
    if !pruned_any {
        return Ok(Some(hit));
    }
    let combo: Option<Vec<usize>> = names
        .iter()
        .map(|name| pool.entries.iter().position(|entry| entry.name == *name))
        .collect();
    let Some(combo) = combo else {
        return Ok(None);
    };
    let room_options = trade_room_options(layout, gold_lines, options, order, room_level)?;
    let Some((rebuilt, _)) =
        room_options.solve_trade_combo(pool, table, order, &combo, None, None)?
    else {
        return Ok(None);
    };
    Ok(Some(rebuilt))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn refill_trade_room_with_core(
    blueprint: &BaseBlueprint,
    room_id: &RoomId,
    core: &str,
    pool: &TradePool,
    table: &SkillTable,
    instances: &OperatorInstances,
    options: &AssignBaseOptions,
    durin_dorm_planning: Option<u8>,
    forbidden_names: &[String],
    assignment: &mut BaseAssignment,
) -> Result<()> {
    let room = blueprint
        .room(room_id)
        .ok_or_else(|| Error::msg(format!("Fiammetta trade room {} disappeared", room_id.0)))?;
    if room.kind != FacilityKind::TradePost || trade_order_from_room(room)? != TradeOrderKind::Gold
    {
        return Err(Error::msg(format!(
            "Fiammetta core {core} requires a gold trade room"
        )));
    }

    assignment.remove_operators_where(|_, operator| operator.name == core);
    assignment.set_room(room_id.clone(), Vec::new());
    let mut used = assignment.operator_names();
    used.extend(forbidden_names.iter().cloned());
    let effective_mood = options.effective_mood()?;
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        effective_mood,
        durin_dorm_planning,
    )?;
    let role_id = match core {
        DOCUS_TRADE_NAME => "docus",
        CLOSURE_TRADE_NAME => "closure",
        other => {
            return Err(Error::msg(format!(
                "unsupported single-core Fiammetta trade target {other}"
            )))
        }
    };
    let hit = pick_trade_role_hit_requiring(
        role_id,
        pool,
        table,
        trade_room_options(
            &layout,
            blueprint.gold_manu_line_count(),
            options,
            TradeOrderKind::Gold,
            room.level,
        )?,
        &layout,
        &used,
        options.top_k,
        &[core.to_string()],
    )?;
    let operators = hit
        .names
        .iter()
        .map(|name| {
            pool.entry(name)
                .map(|entry| crate::layout::AssignedOperator::from_progress(name, entry.progress))
                .ok_or_else(|| Error::msg(format!("Fiammetta trade candidate {name} missing")))
        })
        .collect::<Result<Vec<_>>>()?;
    assignment.set_room(room_id.clone(), operators);
    assignment.clear_production_room_efficiencies(blueprint);
    Ok(())
}

pub(crate) fn beta_tailor_names(pool: &TradePool, table: &SkillTable) -> Vec<String> {
    let mut names: Vec<_> = pool
        .entries
        .iter()
        .filter(|entry| {
            entry.buff_ids.iter().any(|buff_id| {
                matches!(
                    buff_id.as_str(),
                    "trade_ord_wt&cost[010]" | "trade_ord_wt&cost[011]" | "trade_ord_wt&cost[012]"
                ) || table.get(buff_id).is_some_and(|skill| {
                    skill.atoms.iter().any(|atom| {
                        matches!(&atom.action, Action::TagOrder { tag } if tag == "tailor_beta")
                    })
                })
            })
        })
        .map(|entry| entry.name.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn refill_witch_room_with_tailor(
    blueprint: &BaseBlueprint,
    room_id: &RoomId,
    tailor: &str,
    pool: &TradePool,
    table: &SkillTable,
    instances: &OperatorInstances,
    options: &AssignBaseOptions,
    durin_dorm_planning: Option<u8>,
    assignment: &mut BaseAssignment,
) -> Result<crate::Efficiency> {
    let room = blueprint
        .room(room_id)
        .ok_or_else(|| Error::msg(format!("Witch trade room {} disappeared", room_id.0)))?;
    if room.kind != FacilityKind::TradePost || !witch_core_station_ok(room) {
        return Err(Error::msg(
            "Fiammetta Witch group requires a level-3 gold trade room",
        ));
    }
    assignment.remove_operators_where(|_, operator| {
        matches!(
            operator.name.as_str(),
            WITCH_TRADE_NAME | TEQUILA_TRADE_NAME
        ) || operator.name == tailor
    });
    assignment.set_room(room_id.clone(), Vec::new());
    let used = assignment.operator_names();
    let effective_mood = options.effective_mood()?;
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        effective_mood,
        durin_dorm_planning,
    )?;
    let required = vec![
        WITCH_TRADE_NAME.to_string(),
        TEQUILA_TRADE_NAME.to_string(),
        tailor.to_string(),
    ];
    let hit = pick_trade_role_hit_requiring(
        "witch",
        pool,
        table,
        trade_room_options(
            &layout,
            blueprint.gold_manu_line_count(),
            options,
            TradeOrderKind::Gold,
            room.level,
        )?,
        &layout,
        &used,
        options.top_k,
        &required,
    )?;
    let operators = hit
        .names
        .iter()
        .map(|name| {
            pool.entry(name)
                .map(|entry| crate::layout::AssignedOperator::from_progress(name, entry.progress))
                .ok_or_else(|| Error::msg(format!("Witch candidate {name} missing")))
        })
        .collect::<Result<Vec<_>>>()?;
    assignment.set_room(room_id.clone(), operators);
    assignment.clear_production_room_efficiencies(blueprint);
    Ok(hit.final_efficiency)
}

pub(super) fn take_next_trade_room_with_occupancy<'a>(
    rooms: &mut Vec<&'a RoomBlueprint>,
    pool: &TradePool,
    assignment: &BaseAssignment,
    occupancy: &OccupancyState,
) -> Option<&'a RoomBlueprint> {
    let docus_pending =
        !occupancy.is_blocked(DOCUS_TRADE_NAME, Some(FacilityKind::TradePost), false)
            && pool.entry(DOCUS_TRADE_NAME).is_some();
    take_next_trade_room_inner(rooms, assignment, docus_pending)
}

fn take_next_trade_room_inner<'a>(
    rooms: &mut Vec<&'a RoomBlueprint>,
    assignment: &BaseAssignment,
    docus_pending: bool,
) -> Option<&'a RoomBlueprint> {
    rooms.sort_by(|left, right| {
        let left_gold = trade_order_from_room(left).ok() == Some(TradeOrderKind::Gold);
        let right_gold = trade_order_from_room(right).ok() == Some(TradeOrderKind::Gold);
        right_gold
            .cmp(&left_gold)
            .then_with(|| {
                trade_room_core_rank(assignment, left).cmp(&trade_room_core_rank(assignment, right))
            })
            .then_with(|| {
                if left_gold && right_gold {
                    if docus_pending {
                        left.level.cmp(&right.level)
                    } else {
                        right.level.cmp(&left.level)
                    }
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| left.id.0.cmp(&right.id.0))
    });
    (!rooms.is_empty()).then(|| rooms.remove(0))
}

fn trade_room_core_rank(assignment: &BaseAssignment, room: &RoomBlueprint) -> u8 {
    if trade_room_has_operator(assignment, &room.id, DOCUS_TRADE_NAME) {
        0
    } else if trade_room_has_operator(assignment, &room.id, CLOSURE_TRADE_NAME) {
        1
    } else if trade_room_has_operator(assignment, &room.id, WITCH_TRADE_NAME)
        || trade_room_has_operator(assignment, &room.id, TEQUILA_TRADE_NAME)
    {
        2
    } else {
        3
    }
}

pub(super) fn refresh_trade_efficiency_snapshots(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    durin_dorm_planning: Option<u8>,
) -> Result<()> {
    let effective_mood = options.effective_mood()?;
    let resolved = crate::layout::resolve_base(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        effective_mood,
        durin_dorm_planning,
    )?;
    let gold_lines = resolved.gold_manu_line_count();
    refresh_resolved_trade_efficiencies(
        assignment,
        resolved.trade_rooms,
        gold_lines,
        table,
        options,
        durin_dorm_planning,
    )
}

pub(super) fn refresh_resolved_trade_efficiencies(
    assignment: &mut BaseAssignment,
    rooms: Vec<crate::layout::resolve::ResolvedTradeRoom>,
    gold_lines: u32,
    table: &SkillTable,
    options: &AssignBaseOptions,
    durin_plan: Option<u8>,
) -> Result<()> {
    let effective_mood = options.effective_mood()?;
    for room in rooms {
        options.cancel.check()?;
        if room.operators.is_empty() || assignment.operators_in(&room.id).is_empty() {
            assignment.clear_room_efficiency(&room.id);
            continue;
        }
        let resolved_operators: Vec<crate::layout::assignment::ResolvedOperatorKey> = room
            .operators
            .iter()
            .map(crate::layout::assignment::ResolvedOperatorKey::from_trade)
            .collect();
        let input = crate::trade::TradeRoomInput {
            level: room.level,
            operators: room.operators,
            order_count: None,
            mood: effective_mood,
            gold_production_lines: Some(gold_lines),
            durin_virtual_lines: None,
            human_fireworks: None,
            layout: Arc::new(room.layout),
            active_order_kind: room.order,
        };
        let hours = input.layout.evaluation_hours(options.shift_hours)?;
        let solved = crate::trade::solve_trade_with_shift(&input, table, hours)?;
        let operators = assignment.operators_in(&room.id).to_vec();
        let eval_context = crate::layout::assignment::SnapshotEvalContext {
            table_identity: table.identity(),
            room_id: room.id.clone(),
            assigned_operators: operators.clone(),
            domain: crate::layout::assignment::SnapshotEvalDomain::Trade {
                level: room.level,
                order: room.order,
                gold_production_lines: gold_lines,
                operators: resolved_operators,
            },
            layout: input.layout,
            effective_hours: hours,
            mood: effective_mood,
            auto_rotation: options.auto_rotation,
            durin_plan,
        };
        assignment.set_room_with_efficiency(
            room.id,
            operators,
            Some(crate::layout::RoomEfficiencySnapshot {
                trade_base_efficiency: solved.efficiency.paper.base_efficiency,
                trade_paper_efficiency: solved.efficiency.paper.paper_efficiency,
                trade_occupancy_efficiency: solved.efficiency.paper.occupancy_efficiency,
                trade_control_efficiency: solved.efficiency.paper.control_efficiency,
                trade_unit_output_multiplier: solved
                    .efficiency
                    .production_basis
                    .unit_output_multiplier,
                trade_final_efficiency: solved.efficiency.final_efficiency,
                trade_total_efficiency: solved.efficiency.total_efficiency,
                trade_equivalent_skill_efficiency: solved.efficiency.equivalent_skill_efficiency,
                trade_equivalent_trade_efficiency: solved.efficiency.trade_equivalent_efficiency,
                trade_equivalent_gold_efficiency: solved.efficiency.gold_equivalent_efficiency,
                trade_combined_output_value: solved.efficiency.combined_output_value,
                trade_unit_trade_per_day: solved.production.unit.unit_trade_per_day,
                trade_unit_gold_per_day: solved.production.unit.unit_gold_per_day,
                trade_unit_originium_per_day: solved.production.unit.unit_originium_per_day,
                trade_output_per_day: solved.production.unit.unit_trade_per_day
                    * solved.efficiency.total_efficiency.as_f64(),
                gold_consumption_per_day: solved.production.unit.gold_consumption_per_day
                    * crate::trade::unit_output::GSL_GOLD_UNIT_SCALE
                    * solved.efficiency.total_efficiency.as_f64(),
                trade_originium_shards_per_day: solved.production.unit.unit_originium_per_day
                    * solved.efficiency.total_efficiency.as_f64(),
                trade_rule_id: solved.rule_id,
                trade_skill_efficiency: solved.efficiency.paper.skill_efficiency,
                trade_mechanic_equivalent_efficiency: solved
                    .order_mechanic
                    .mechanic_equivalent_efficiency,
                eval_context: Some(eval_context),
                ..Default::default()
            }),
        );
    }
    Ok(())
}

pub(super) fn trade_order_from_room(room: &RoomBlueprint) -> Result<TradeOrderKind> {
    match room.product.as_ref() {
        Some(RoomProduct::Trade { order }) => Ok(*order),
        Some(RoomProduct::Factory { .. }) => Err(Error::msg(format!(
            "trade room {} has factory product",
            room.id.0
        ))),
        None => Err(Error::msg(format!(
            "trade room {} missing product",
            room.id.0
        ))),
    }
}

/// 未被 plan 认领的金单贸易站：但书 -> 可露希尔 -> 完整龙巫 -> 巫恋兜底 -> 企鹅 -> 普通散件。
///
/// Peak 的首个但书 / 一贸可露希尔通常已由 Plan 落位；同一入口也供 gamma fill 使用。
#[allow(clippy::too_many_arguments)]
pub(super) fn pick_trade_meta_then_plain_readonly<U: BlockedNameLookup + ?Sized>(
    pool: &TradePool,
    table: &SkillTable,
    layout: &LayoutContext,
    gold_lines: u32,
    options: &AssignBaseOptions,
    order: TradeOrderKind,
    room_level: u8,
    used: &U,
    required_names: &[String],
    full_pool: bool,
) -> Result<TradeSearchHit> {
    query_trade_meta_then_plain_with_cancel(
        pool,
        table,
        layout,
        order,
        TradeMetaPickOptions {
            trade_level: room_level,
            operator_capacity: station_operator_capacity(room_level),
            mood: options.effective_mood()?,
            shift_hours: options.shift_hours,
            top_k: options.top_k,
            gold_production_lines: gold_lines,
            prefer_witch: options.trade_role_preference == Some(TradeRolePreference::Witch),
            full_pool,
        },
        used,
        required_names,
        &options.cancel,
    )
}

pub(super) fn trade_room_options(
    layout: &LayoutContext,
    gold_lines: u32,
    options: &AssignBaseOptions,
    order: TradeOrderKind,
    room_level: u8,
) -> Result<TradeSearchOptions> {
    Ok(TradeSearchOptions {
        trade_level: room_level,
        operator_capacity: station_operator_capacity(room_level),
        top_k: options.top_k,
        mood: options.effective_mood()?,
        shift_hours: options.shift_hours,
        layout: Arc::new(layout.clone()),
        gold_production_lines: gold_lines,
        order_mode: TradeSearchOrderMode::Single(order),
        cancel: options.cancel.clone(),
        ..TradeSearchOptions::default()
    })
}
