use std::collections::HashSet;
use std::sync::Arc;

use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{FacilityKind, RoomBlueprint, RoomProduct};

use super::super::plan::{AnchorFillPolicy, SystemAnchor};
use super::placement::RolePlacementState;
use super::schema::{RoleSpec, RuleCompileContext};

/// Environment selection is local to the admitted role trial. It uses each
/// facility's existing search once per pending room and accepts only its actual
/// winner; rejection drops the entire trial. No unsupported baseline is scored.
pub(super) fn select_in_environment(
    rule_id: &str,
    roles: &[RoleSpec],
    ctx: &RuleCompileContext<'_>,
    mut state: RolePlacementState,
) -> Option<RolePlacementState> {
    state.pending_domain_roles.sort_by(|left, right| {
        left.1
             .0
            .cmp(&right.1 .0)
            .then_with(|| roles[left.0].id.cmp(&roles[right.0].id))
    });
    state
        .pending_domain_roles
        .dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);
    for (role_index, room_id) in state.pending_domain_roles.clone() {
        if !complete_domain_role(
            rule_id,
            &roles[role_index],
            &room_id,
            ctx,
            &mut state.assignment,
            &mut state.used,
            &mut state.anchors,
            roles[role_index].support_receiver,
        ) {
            return None;
        }
    }
    Some(state)
}

#[allow(clippy::too_many_arguments)]
fn complete_domain_role(
    rule_id: &str,
    role: &RoleSpec,
    room_id: &crate::layout::blueprint::RoomId,
    ctx: &RuleCompileContext<'_>,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    anchors: &mut Vec<SystemAnchor>,
    optional_receiver: bool,
) -> bool {
    let Some(room) = ctx.blueprint.room(room_id) else {
        return false;
    };
    let required: Vec<_> = assignment
        .operators_in(room_id)
        .iter()
        .map(|op| op.name.clone())
        .collect();
    let selected = match room.kind {
        FacilityKind::TradePost
            if role.fill_to_capacity || optional_receiver || assignment.auto_rotation =>
        {
            if !complete_trade_role(
                rule_id,
                room,
                ctx,
                assignment,
                used,
                anchors,
                optional_receiver,
            ) {
                return false;
            }
            assignment
                .operators_in(room_id)
                .iter()
                .map(|op| op.name.clone())
                .collect()
        }
        FacilityKind::Factory => {
            if !complete_manufacture_role(
                rule_id,
                role,
                room,
                ctx,
                assignment,
                used,
                anchors,
                optional_receiver,
            ) {
                return false;
            }
            assignment
                .operators_in(room_id)
                .iter()
                .map(|op| op.name.clone())
                .collect()
        }
        FacilityKind::PowerPlant if optional_receiver => {
            let Some(selected) = select_power_role(ctx, room, assignment, used) else {
                return false;
            };
            selected
        }
        _ => return !optional_receiver,
    };
    required.iter().all(|name| selected.contains(name))
}

#[allow(clippy::too_many_arguments)]
fn complete_manufacture_role(
    rule_id: &str,
    role: &RoleSpec,
    room: &RoomBlueprint,
    ctx: &RuleCompileContext<'_>,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    anchors: &mut Vec<SystemAnchor>,
    optional_receiver: bool,
) -> bool {
    let Some(RoomProduct::Factory { recipe }) = room.product.as_ref() else {
        return false;
    };
    let recipe = *recipe;
    let required: Vec<String> = assignment
        .operators_in(&room.id)
        .iter()
        .map(|operator| operator.name.clone())
        .collect();
    if required.len() != 1 {
        return false;
    }
    let Ok(pool) = crate::pool::build_manufacture_pool(
        &ctx.operbox.manufacture_roster(ctx.instances),
        ctx.instances,
        ctx.table,
    ) else {
        return false;
    };

    let mut candidate_excluded = used.clone();
    for name in &required {
        candidate_excluded.remove(name);
    }
    let candidate_pool = crate::pool::filter_manufacture_pool(&pool, &candidate_excluded);
    // 挂件是临时可兑现的环境，受益者必须由普通完整组合搜索选出。
    // 清掉本房预选成员，避免未入选的受益者残留在基内人数等结算事实中。
    let mut search_assignment = assignment.clone();
    if optional_receiver {
        search_assignment.set_room(room.id.clone(), Vec::new());
    }
    let Ok(candidate_layout) = crate::layout::resolve_layout_snapshot(
        ctx.blueprint,
        &search_assignment,
        Some(ctx.instances),
        Some(ctx.table),
        ctx.mood,
        None,
    ) else {
        return false;
    };
    let candidate_options = crate::search::ManuSearchOptions {
        level: room.level,
        operator_capacity: room.operator_capacity(),
        top_k: 20,
        mood: ctx.mood,
        shift_hours: Some(ctx.shift_hours),
        layout: Arc::new(candidate_layout),
        recipe_mode: crate::manufacture::ManuSearchRecipeMode::Single(recipe),
        must_include_name: (!optional_receiver).then(|| required[0].clone()),
        full_pool: true,
        ..crate::search::ManuSearchOptions::default()
    };
    let Ok(candidate_report) =
        crate::search::search_manufacture_triples(&candidate_pool, ctx.table, &candidate_options)
    else {
        return false;
    };
    let candidate = candidate_report.best;
    if candidate.names.len() != room.operator_capacity() {
        return false;
    }

    let mut operators = Vec::new();
    for name in &candidate.names {
        let Some(progress) = ctx.operbox.progress_of(name) else {
            return false;
        };
        operators.push(AssignedOperator::from_progress(name, progress));
    }

    for (name, operator) in candidate.names.iter().zip(&operators) {
        used.insert(name.clone());
        if !anchors
            .iter()
            .any(|anchor| anchor.operator == *name && anchor.room_id.as_ref() == Some(&room.id))
        {
            anchors.push(SystemAnchor {
                system_id: rule_id.to_string(),
                operator: name.clone(),
                proactive_support: role.proactive_support,
                optional_trade_role: None,
                elite: operator.elite,
                facility: FacilityKind::Factory,
                room_id: Some(room.id.clone()),
                recipe: Some(recipe),
                trade_order: None,
                work_mood: role.work_mood,
                rest_facility: role.rest_facility,
                fill_policy: AnchorFillPolicy::ManufactureRecipe,
            });
        }
    }
    assignment.set_room(room.id.clone(), operators);
    true
}

fn select_power_role(
    ctx: &RuleCompileContext<'_>,
    room: &RoomBlueprint,
    assignment: &BaseAssignment,
    used: &HashSet<String>,
) -> Option<Vec<String>> {
    let required = assignment.operators_in(&room.id);
    if required.len() != 1 {
        return None;
    }
    let Ok(pool) =
        crate::pool::build_power_pool_with_fillers(ctx.operbox, ctx.instances, ctx.table)
    else {
        return None;
    };
    let mut excluded = used.clone();
    excluded.remove(&required[0].name);
    let pool = crate::pool::filter_power_pool(&pool, &excluded);
    let mut search_assignment = assignment.clone();
    search_assignment.set_room(room.id.clone(), Vec::new());
    let Ok(layout) = crate::layout::resolve_layout_snapshot(
        ctx.blueprint,
        &search_assignment,
        Some(ctx.instances),
        Some(ctx.table),
        ctx.mood,
        None,
    ) else {
        return None;
    };
    let report = crate::search::search_power_assignment(
        &pool,
        ctx.table,
        &crate::search::PowerSearchOptions {
            station_count: 1,
            mood: ctx.mood,
            shift_hours: ctx.shift_hours,
            layout,
            ..crate::search::PowerSearchOptions::default()
        },
    )
    .ok()?;
    Some(vec![report.assignments.first()?.hit.name.clone()])
}

#[allow(clippy::too_many_arguments)]
fn complete_trade_role(
    rule_id: &str,
    room: &RoomBlueprint,
    ctx: &RuleCompileContext<'_>,
    assignment: &mut BaseAssignment,
    used: &mut HashSet<String>,
    anchors: &mut Vec<SystemAnchor>,
    optional_receiver: bool,
) -> bool {
    let Some(RoomProduct::Trade { order }) = room.product else {
        return false;
    };
    let required: Vec<_> = assignment
        .operators_in(&room.id)
        .iter()
        .map(|op| op.name.clone())
        .collect();
    let Ok(pool) = crate::pool::build_trade_pool(
        &ctx.operbox.trade_roster(ctx.instances),
        ctx.instances,
        ctx.table,
    ) else {
        return false;
    };
    let mut search_assignment = assignment.clone();
    let mut search_used = used.clone();
    if optional_receiver {
        search_assignment.set_room(room.id.clone(), Vec::new());
        for name in &required {
            search_used.remove(name);
        }
    }
    let Ok(layout) = crate::layout::resolve_layout_snapshot(
        ctx.blueprint,
        &search_assignment,
        Some(ctx.instances),
        Some(ctx.table),
        ctx.mood,
        None,
    ) else {
        return false;
    };
    let options = crate::search::TradeMetaPickOptions {
        trade_level: room.level,
        operator_capacity: room.operator_capacity(),
        mood: ctx.mood,
        shift_hours: ctx.shift_hours,
        top_k: 20,
        gold_production_lines: ctx.blueprint.gold_manu_line_count(),
        prefer_witch: false,
        full_pool: optional_receiver,
    };
    let Ok(hit) = crate::search::query_trade_meta_then_plain(
        &pool,
        ctx.table,
        &layout,
        order,
        options,
        &search_used,
        if optional_receiver { &[] } else { &required },
    ) else {
        return false;
    };
    let mut operators = Vec::new();
    for name in &hit.names {
        let Some(progress) = ctx.operbox.progress_of(name) else {
            return false;
        };
        operators.push(AssignedOperator::from_progress(name, progress));
        used.insert(name.clone());
        if required.contains(name) {
            continue;
        }
        anchors.push(SystemAnchor {
            system_id: rule_id.into(),
            operator: name.clone(),
            elite: progress.elite,
            proactive_support: false,
            optional_trade_role: None,
            facility: FacilityKind::TradePost,
            room_id: Some(room.id.clone()),
            recipe: None,
            trade_order: Some(order),
            work_mood: None,
            rest_facility: None,
            fill_policy: AnchorFillPolicy::Plain,
        });
    }
    assignment.set_room(room.id.clone(), operators);
    true
}
