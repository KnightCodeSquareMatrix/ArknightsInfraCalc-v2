use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::error::Result;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{FacilityKind, RoomBlueprint, RoomId, RoomProduct};

use super::super::plan::{AnchorFillPolicy, SystemAnchor, SystemConstraint};
use super::domain_fill::select_in_environment;
use super::schema::{
    CandidateSpec, CompiledSearchSlot, RoleFillMode, RoleSelection, RoleSpec, RoomLevelPreference,
    RuleCompileContext,
};

/// Ordered role membership is recorded when a placement is chosen. Domain fill
/// teammates remain anchors but do not acquire a named role by candidate overlap.
#[derive(Clone, Default)]
pub(super) struct SelectedRoles(pub(super) Vec<(String, String)>);

impl SelectedRoles {
    fn record(&mut self, role: &str, operator: &str) {
        self.0.push((role.to_string(), operator.to_string()));
    }
}

#[derive(Clone)]
pub(super) struct RolePlacementState {
    pub assignment: BaseAssignment,
    pub used: HashSet<String>,
    pub search_reserved_names: HashSet<String>,
    pub anchors: Vec<SystemAnchor>,
    pub selected_roles: SelectedRoles,
    pub room_groups: HashMap<String, RoomId>,
    /// `(role index, room)`；只在所有声明角色落位后执行 domain completion。
    pub pending_domain_roles: Vec<(usize, RoomId)>,
    pub search_slots: Vec<CompiledSearchSlot>,
    pub control_reservations: usize,
}

type RolePlacement<'a> = Vec<(RoomId, &'a CandidateSpec, crate::roster::OperatorProgress)>;

/// Fixed admission owns the local placement state. Optional support receivers
/// delegate to the environment trial only after all declared roles are placed.
#[allow(clippy::too_many_arguments)]
pub(super) fn admit_roles(
    rule_id: &str,
    roles: &[RoleSpec],
    ctx: &RuleCompileContext<'_>,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
    assignment: BaseAssignment,
    used: HashSet<String>,
    control_reservations: usize,
) -> Result<Option<RolePlacementState>> {
    ctx.cancel.check()?;
    place_role_recursive(
        rule_id,
        roles,
        0,
        ctx,
        existing_constraints,
        new_constraints,
        RolePlacementState {
            assignment,
            used,
            search_reserved_names: HashSet::new(),
            anchors: Vec::new(),
            selected_roles: SelectedRoles::default(),
            room_groups: HashMap::new(),
            pending_domain_roles: Vec::new(),
            search_slots: Vec::new(),
            control_reservations,
        },
    )
}

fn admit_search_role(
    role: &RoleSpec,
    ctx: &RuleCompileContext<'_>,
    state: &RolePlacementState,
) -> Option<(Vec<String>, usize, Option<RoomId>)> {
    let mut resolved = Vec::new();
    let mut slot_used = state.used.clone();
    slot_used.extend(state.search_reserved_names.iter().cloned());
    for candidate in &role.candidates {
        if slot_used.contains(&candidate.name) {
            continue;
        }
        let admits = std::iter::once(role.facility)
            .chain(role.facilities.iter().copied())
            .any(|facility| ctx.operbox.admits_facility(&candidate.name, facility));
        if !admits {
            continue;
        }
        let Some(progress) = ctx.operbox.progress_of(&candidate.name) else {
            continue;
        };
        if progress.elite < candidate.elite {
            continue;
        }
        if candidate.min_level.is_some_and(|min| progress.level < min) {
            continue;
        }
        slot_used.insert(candidate.name.clone());
        resolved.push(candidate.name.clone());
    }
    if role.required_count > 0 && resolved.len() < usize::from(role.required_count) {
        return None;
    }
    let rooms = matching_rooms(role, ctx, state);
    if role.facility == FacilityKind::ControlCenter {
        let room = rooms.first()?;
        let current = state.assignment.control_operators().len() + state.control_reservations;
        let required_capacity = usize::from(role.required_count);
        if current >= room.operator_capacity() || current + required_capacity > 5 {
            return None;
        }
        return Some((resolved, required_capacity, Some(room.id.clone())));
    }
    let room_id = rooms.into_iter().find_map(|room| {
        let current = state.assignment.operators_in(&room.id).len();
        let capacity = role_room_capacity(room);
        (current < capacity && current + resolved.len() <= capacity).then(|| room.id.clone())
    })?;
    Some((resolved, 0, Some(room_id)))
}

#[allow(clippy::too_many_arguments)]
fn place_role_recursive(
    rule_id: &str,
    roles: &[RoleSpec],
    role_index: usize,
    ctx: &RuleCompileContext<'_>,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
    state: RolePlacementState,
) -> Result<Option<RolePlacementState>> {
    ctx.cancel.check()?;
    if role_index == roles.len() {
        return select_in_environment(rule_id, roles, ctx, state);
    }
    let role = &roles[role_index];
    if role.fill == RoleFillMode::Search {
        let Some((resolved, added_control_reservations, room_id)) =
            admit_search_role(role, ctx, &state)
        else {
            return Ok(None);
        };
        let mut next = state.clone();
        next.search_reserved_names.extend(resolved.iter().cloned());
        next.control_reservations += added_control_reservations;
        next.search_slots.push(CompiledSearchSlot {
            facility: role.facility,
            room_id,
            candidates: resolved,
            required_count: role.required_count,
        });
        return place_role_recursive(
            rule_id,
            roles,
            role_index + 1,
            ctx,
            existing_constraints,
            new_constraints,
            next,
        );
    }
    for placement in
        enumerate_role_placements(role, ctx, &state, existing_constraints, new_constraints)?
    {
        ctx.cancel.check()?;
        let mut next = state.clone();
        let work_mood = role.work_mood.filter(|_| {
            role.work_mood_if_operator_present
                .as_ref()
                .is_none_or(|required| next.used.contains(required))
        });
        if let Some(group) = &role.room_group {
            if let Some((room_id, _, _)) = placement.first() {
                next.room_groups
                    .entry(group.clone())
                    .or_insert_with(|| room_id.clone());
            }
        }
        for (room_id, candidate, progress) in placement {
            let floating = rule_id == "rosemary_perception"
                && role.id == "blackkey"
                && role.facility == FacilityKind::TradePost
                && role.room_group.is_none()
                && matches!(
                    role.room_level_preference,
                    RoomLevelPreference::BlueprintOrder
                );
            if !floating {
                let mut operators = next.assignment.operators_in(&room_id).to_vec();
                operators.push(
                    AssignedOperator::from_progress(&candidate.name, progress)
                        .with_work_mood(work_mood),
                );
                next.assignment.set_room(room_id.clone(), operators);
            }
            next.used.insert(candidate.name.clone());
            next.selected_roles.record(&role.id, &candidate.name);
            next.anchors.push(SystemAnchor {
                system_id: rule_id.to_string(),
                operator: candidate.name.clone(),
                proactive_support: role.proactive_support,
                optional_trade_role: role.optional_trade_recommendation.then(|| role.id.clone()),
                elite: progress.elite,
                facility: ctx
                    .blueprint
                    .room(&room_id)
                    .map(|room| room.kind)
                    .unwrap_or(role.facility),
                room_id: (!floating).then(|| room_id.clone()),
                recipe: role.recipe,
                trade_order: role.trade_order,
                work_mood,
                rest_facility: role.rest_facility,
                fill_policy: match role.facility {
                    FacilityKind::TradePost => AnchorFillPolicy::TradeRole { role_id: None },
                    FacilityKind::Factory => AnchorFillPolicy::ManufactureRecipe,
                    _ => AnchorFillPolicy::Plain,
                },
            });
            if role.fill_to_capacity || role.support_receiver {
                next.pending_domain_roles.push((role_index, room_id));
            }
        }
        if let Some(resolved) = place_role_recursive(
            rule_id,
            roles,
            role_index + 1,
            ctx,
            existing_constraints,
            new_constraints,
            next,
        )? {
            return Ok(Some(resolved));
        }
    }
    Ok(None)
}

fn enumerate_role_placements<'a>(
    role: &'a RoleSpec,
    ctx: &RuleCompileContext<'_>,
    state: &RolePlacementState,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
) -> Result<Vec<RolePlacement<'a>>> {
    ctx.cancel.check()?;
    let mut available: Vec<_> = role
        .candidates
        .iter()
        .filter_map(|candidate| {
            let progress = ctx.operbox.progress_of(&candidate.name)?;
            (!state.used.contains(&candidate.name)
                && !state.search_reserved_names.contains(&candidate.name)
                && progress.elite >= candidate.elite
                && candidate.min_level.is_none_or(|min| progress.level >= min)
                && std::iter::once(role.facility)
                    .chain(role.facilities.iter().copied())
                    .any(|facility| ctx.operbox.admits_facility(&candidate.name, facility)))
            .then_some((candidate, progress))
        })
        .collect();
    if matches!(role.selection, RoleSelection::ManufactureObjective) {
        available = manufacture_objective_candidates(
            role,
            ctx,
            state,
            existing_constraints,
            new_constraints,
            available,
        )?;
    }
    if matches!(role.selection, RoleSelection::RecycleObjective) {
        let mut scored = Vec::new();
        for (candidate, progress) in available {
            let operator = AssignedOperator::from_progress(&candidate.name, progress);
            let skill =
                crate::recycle::recycle_skill_efficiency(ctx.instances, ctx.table, &operator)?;
            if !skill.is_zero() {
                scored.push((skill, candidate, progress));
            }
        }
        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.name.cmp(&right.1.name))
        });
        available = scored
            .into_iter()
            .map(|(_, candidate, progress)| (candidate, progress))
            .collect();
    }
    if available
        .iter()
        .any(|(candidate, _)| !candidate.fallback_if_no_other_candidates)
    {
        available.retain(|(candidate, _)| !candidate.fallback_if_no_other_candidates);
    }
    match role.selection {
        RoleSelection::Ordered => available.truncate(role.max_count as usize),
        RoleSelection::ManufactureObjective => available.truncate(role.max_count as usize),
        RoleSelection::RecycleObjective => available.truncate(role.max_count as usize),
        RoleSelection::AllAvailable if available.len() > role.max_count as usize => {
            return Ok(Vec::new());
        }
        RoleSelection::AllAvailable => {}
    }
    if available.len() < role.min_count as usize {
        return Ok(Vec::new());
    }
    let exact_count =
        matches!(role.selection, RoleSelection::AllAvailable).then_some(available.len());
    let rooms = matching_rooms(role, ctx, state);
    if role.same_room || role.room_group.is_some() {
        let mut placements: Vec<_> = rooms
            .into_iter()
            .filter_map(|room| {
                let reserved = if room.kind == FacilityKind::ControlCenter {
                    state.control_reservations
                } else {
                    0
                };
                let available_slots = role_room_capacity(room)
                    .saturating_sub(state.assignment.operators_in(&room.id).len() + reserved);
                let selected_count = available
                    .len()
                    .min(role.max_count as usize)
                    .min(available_slots);
                if selected_count < role.min_count as usize
                    || exact_count.is_some_and(|count| selected_count != count)
                {
                    return None;
                }
                let placement: RolePlacement<'a> = available[..selected_count]
                    .iter()
                    .map(|(candidate, progress)| (room.id.clone(), *candidate, *progress))
                    .collect();
                placement_is_valid(
                    role,
                    &placement,
                    &state.assignment,
                    ctx,
                    &state.used,
                    state.control_reservations,
                    existing_constraints,
                    new_constraints,
                )
                .then_some(placement)
            })
            .collect();
        if placements.is_empty() && role.min_count == 0 {
            return Ok(vec![Vec::new()]);
        }
        append_optional_trade_omission(role, &mut placements);
        return Ok(placements);
    }

    if role.fill_to_capacity || role.support_receiver {
        let max_count = available.len().min(role.max_count as usize);
        let min_count = exact_count.unwrap_or(role.min_count as usize);
        let mut placements = Vec::new();
        for count in (min_count..=max_count).rev() {
            ctx.cancel.check()?;
            let mut current = Vec::new();
            enumerate_distributed_placements(
                role,
                &available[..count],
                0,
                &rooms,
                &state.assignment,
                ctx,
                &state.used,
                state.control_reservations,
                existing_constraints,
                new_constraints,
                &mut current,
                &mut placements,
            )?;
            if !placements.is_empty() {
                break;
            }
        }
        append_optional_trade_omission(role, &mut placements);
        return Ok(placements);
    }

    let mut placement = Vec::new();
    let mut trial = state.assignment.clone();
    for (candidate, progress) in available {
        ctx.cancel.check()?;
        let Some(room) = rooms.iter().copied().find(|room| {
            let reserved = if room.kind == FacilityKind::ControlCenter {
                state.control_reservations
            } else {
                0
            };
            ctx.operbox.admits_facility(&candidate.name, room.kind)
                && trial.operators_in(&room.id).len() + reserved
                    < role_placement_capacity(
                        role,
                        room,
                        ctx,
                        &trial,
                        &state.used,
                        &candidate.name,
                        existing_constraints,
                        new_constraints,
                    )
                && (!role.one_per_room
                    || if role.shared_room_facilities.contains(&room.kind) {
                        !placement.iter().any(|(id, _, _)| id == &room.id)
                    } else {
                        trial.operators_in(&room.id).is_empty() && reserved == 0
                    })
                && room_allows_operator(
                    &candidate.name,
                    room,
                    &trial,
                    existing_constraints,
                    new_constraints,
                )
        }) else {
            break;
        };
        placement.push((room.id.clone(), candidate, progress));
        let mut operators = trial.operators_in(&room.id).to_vec();
        operators.push(AssignedOperator::from_progress(&candidate.name, progress));
        trial.set_room(room.id.clone(), operators);
        if placement.len() >= role.max_count as usize {
            break;
        }
    }
    let mut placements = if placement.len() < role.min_count as usize
        || exact_count.is_some_and(|count| placement.len() != count)
    {
        Vec::new()
    } else {
        vec![placement]
    };
    append_optional_trade_omission(role, &mut placements);
    Ok(placements)
}

fn append_optional_trade_omission<'a>(role: &RoleSpec, placements: &mut Vec<RolePlacement<'a>>) {
    if role.optional_trade_recommendation
        && role.min_count == 0
        && !placements.iter().any(Vec::is_empty)
    {
        placements.push(Vec::new());
    }
}

fn manufacture_objective_candidates<'a>(
    role: &'a RoleSpec,
    ctx: &RuleCompileContext<'_>,
    state: &RolePlacementState,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
    available: Vec<(&'a CandidateSpec, crate::roster::OperatorProgress)>,
) -> Result<Vec<(&'a CandidateSpec, crate::roster::OperatorProgress)>> {
    ctx.cancel.check()?;
    let Some(room) = matching_rooms(role, ctx, state).into_iter().next() else {
        return Ok(Vec::new());
    };
    let Some(RoomProduct::Factory { recipe }) = room.product.as_ref() else {
        return Ok(Vec::new());
    };
    let required: Vec<_> = state
        .assignment
        .operators_in(&room.id)
        .iter()
        .map(|operator| operator.name.clone())
        .collect();
    if required.len() >= room.operator_capacity() {
        return Ok(Vec::new());
    }
    let layout = crate::layout::resolve_layout_snapshot(
        ctx.blueprint,
        &state.assignment,
        Some(ctx.instances),
        Some(ctx.table),
        ctx.mood,
    )?;
    let layout = Arc::new(layout);
    let eligible: Vec<_> = available
        .into_iter()
        .filter(|(candidate, progress)| {
            let placement = vec![(room.id.clone(), *candidate, *progress)];
            placement_is_valid(
                role,
                &placement,
                &state.assignment,
                ctx,
                &state.used,
                state.control_reservations,
                existing_constraints,
                new_constraints,
            )
        })
        .collect();
    let mut ranked = Vec::new();
    for candidate in eligible {
        ctx.cancel.check()?;
        let Some(operators) = required
            .iter()
            .chain(std::iter::once(&candidate.0.name))
            .map(|name| {
                let progress = ctx.operbox.progress_of(name)?;
                let tier = crate::tier::PromotionTier::from_progress(progress);
                let buff_ids = ctx.instances.resolve_manufacture_buff_ids(name, tier);
                (!buff_ids.is_empty()).then(|| crate::manufacture::ManuOperator {
                    compiled_atoms: Some(ctx.table.compile_manufacture_atoms(&buff_ids)),
                    name: name.clone(),
                    elite: progress.elite,
                    buff_ids,
                    tags: ctx.instances.tags_for(name, tier),
                })
            })
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let input = crate::manufacture::ManuRoomInput {
            level: room.level,
            operators,
            active_recipe: *recipe,
            mood: ctx.mood,
            layout: Arc::clone(&layout),
        };
        if let Some(hit) = crate::search::evaluate_manufacture_room_with_model(
            &input,
            ctx.table,
            *recipe,
            ctx.shift_hours,
            ctx.mood_model,
            ctx.cancel,
        )? {
            ranked.push((candidate, hit));
        }
    }
    ranked.sort_by(|left, right| crate::search::compare_manufacture_hits(&left.1, &right.1));
    Ok(ranked.into_iter().map(|(candidate, _)| candidate).collect())
}

fn matching_rooms<'a>(
    role: &RoleSpec,
    ctx: &'a RuleCompileContext<'_>,
    state: &RolePlacementState,
) -> Vec<&'a RoomBlueprint> {
    let grouped_room = role
        .room_group
        .as_ref()
        .and_then(|group| state.room_groups.get(group));
    let mut rooms: Vec<_> = ctx
        .blueprint
        .rooms
        .iter()
        .filter(|room| {
            grouped_room.is_none_or(|required| &room.id == required)
                && role_matches_room(role, room)
        })
        .collect();
    rooms.sort_by(|left, right| {
        (left.kind != role.facility)
            .cmp(&(right.kind != role.facility))
            .then_with(|| match role.room_level_preference {
                RoomLevelPreference::BlueprintOrder => left.id.0.cmp(&right.id.0),
                RoomLevelPreference::Level2First => (right.level == 2)
                    .cmp(&(left.level == 2))
                    .then_with(|| left.id.0.cmp(&right.id.0)),
                RoomLevelPreference::LowestLevel => left
                    .level
                    .cmp(&right.level)
                    .then_with(|| left.id.0.cmp(&right.id.0)),
                RoomLevelPreference::HighestLevel => right
                    .level
                    .cmp(&left.level)
                    .then_with(|| left.id.0.cmp(&right.id.0)),
            })
    });
    rooms
}

#[allow(clippy::too_many_arguments)]
fn enumerate_distributed_placements<'a>(
    role: &RoleSpec,
    candidates: &[(&'a CandidateSpec, crate::roster::OperatorProgress)],
    candidate_index: usize,
    rooms: &[&RoomBlueprint],
    assignment: &BaseAssignment,
    ctx: &RuleCompileContext<'_>,
    used: &HashSet<String>,
    control_reservations: usize,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
    current: &mut RolePlacement<'a>,
    out: &mut Vec<RolePlacement<'a>>,
) -> Result<()> {
    ctx.cancel.check()?;
    if candidate_index == candidates.len() {
        out.push(current.clone());
        return Ok(());
    }
    let (candidate, progress) = candidates[candidate_index];
    for room in rooms {
        ctx.cancel.check()?;
        let pending = current
            .iter()
            .filter(|(room_id, _, _)| room_id == &room.id)
            .count();
        let reserved = if room.kind == FacilityKind::ControlCenter {
            control_reservations
        } else {
            0
        };
        if assignment.operators_in(&room.id).len() + reserved + pending
            >= role_placement_capacity(
                role,
                room,
                ctx,
                assignment,
                used,
                &candidate.name,
                existing_constraints,
                new_constraints,
            )
            || (role.one_per_room
                && (pending > 0
                    || (!role.shared_room_facilities.contains(&room.kind)
                        && (!assignment.operators_in(&room.id).is_empty() || reserved > 0))))
        {
            continue;
        }
        current.push((room.id.clone(), candidate, progress));
        if placement_is_valid(
            role,
            current,
            assignment,
            ctx,
            used,
            control_reservations,
            existing_constraints,
            new_constraints,
        ) {
            enumerate_distributed_placements(
                role,
                candidates,
                candidate_index + 1,
                rooms,
                assignment,
                ctx,
                used,
                control_reservations,
                existing_constraints,
                new_constraints,
                current,
                out,
            )?;
        }
        current.pop();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn placement_is_valid(
    role: &RoleSpec,
    placement: &RolePlacement<'_>,
    assignment: &BaseAssignment,
    ctx: &RuleCompileContext<'_>,
    used: &HashSet<String>,
    control_reservations: usize,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
) -> bool {
    let mut trial = assignment.clone();
    let mut role_rooms = HashSet::new();
    for (room_id, candidate, progress) in placement {
        let Some(room) = ctx.blueprint.room(room_id) else {
            return false;
        };
        let reserved = if room.kind == FacilityKind::ControlCenter {
            control_reservations
        } else {
            0
        };
        if !ctx.operbox.admits_facility(&candidate.name, room.kind)
            || trial.operators_in(room_id).len() + reserved
                >= role_placement_capacity(
                    role,
                    room,
                    ctx,
                    &trial,
                    used,
                    &candidate.name,
                    existing_constraints,
                    new_constraints,
                )
            || (role.one_per_room
                && (!role_rooms.insert(room_id)
                    || (!role.shared_room_facilities.contains(&room.kind)
                        && (!assignment.operators_in(room_id).is_empty() || reserved > 0))))
            || !room_allows_operator(
                &candidate.name,
                room,
                &trial,
                existing_constraints,
                new_constraints,
            )
        {
            return false;
        }
        let mut operators = trial.operators_in(room_id).to_vec();
        operators.push(AssignedOperator::from_progress(&candidate.name, *progress));
        trial.set_room(room_id.clone(), operators);
    }
    true
}

pub(in crate::layout::orchestrate) fn role_matches_room(
    role: &RoleSpec,
    room: &RoomBlueprint,
) -> bool {
    if room.level < role.min_room_level
        || (room.kind != role.facility && !role.facilities.contains(&room.kind))
    {
        return false;
    }
    if role.recipe.is_some_and(|required| {
        !matches!(room.product, Some(RoomProduct::Factory { recipe }) if recipe == required)
    }) {
        return false;
    }
    if role.trade_order.is_some_and(
        |required| !matches!(room.product, Some(RoomProduct::Trade { order }) if order == required),
    ) {
        return false;
    }
    true
}

/// 主动支持只使用回收技能岗位之外的真实空位；技能干员仍由设施填房 owner 选入。
fn role_placement_capacity(
    role: &RoleSpec,
    room: &RoomBlueprint,
    ctx: &RuleCompileContext<'_>,
    assignment: &BaseAssignment,
    used: &HashSet<String>,
    proposed: &str,
    existing_constraints: &[SystemConstraint],
    new_constraints: &[SystemConstraint],
) -> usize {
    let capacity = role_room_capacity(room);
    if !role.proactive_support || room.kind != FacilityKind::Recycle {
        return capacity;
    }
    let occupied = assignment.occupied_operator_names();
    let reserved = ctx
        .operbox
        .owned
        .iter()
        .filter(|(name, progress)| {
            name.as_str() != proposed
                && !used.contains(*name)
                && !occupied.contains(*name)
                && room_allows_operator(
                    name,
                    room,
                    assignment,
                    existing_constraints,
                    new_constraints,
                )
                && !ctx
                    .instances
                    .resolve_recycle_buff_ids(name, **progress)
                    .is_empty()
        })
        .count();
    capacity.saturating_sub(reserved)
}

fn role_room_capacity(room: &RoomBlueprint) -> usize {
    if room.kind == FacilityKind::Dormitory {
        room.dorm_bed_count() as usize
    } else {
        room.operator_capacity()
    }
}

fn room_allows_operator(
    operator: &str,
    room: &RoomBlueprint,
    assignment: &BaseAssignment,
    existing: &[SystemConstraint],
    new: &[SystemConstraint],
) -> bool {
    existing
        .iter()
        .chain(new)
        .filter_map(|constraint| match constraint {
            SystemConstraint::ForbidSameRoom { a, b }
            | SystemConstraint::ForbidSameStation { a, b } => Some((a.as_str(), b.as_str())),
            SystemConstraint::RequireFacility { .. } => None,
        })
        .all(|(a, b)| {
            let peer = if operator == a {
                Some(b)
            } else if operator == b {
                Some(a)
            } else {
                None
            };
            peer.is_none_or(|peer| {
                !assignment
                    .operators_in(&room.id)
                    .iter()
                    .any(|assigned| assigned.name == peer)
            })
        })
}
