//! Shared-state construction for 4gold. Other facilities stay fixed;
//! existing room members are Plan/seed requirements, rather than greedy winners.

use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::global_resource::TradeTaggedCountScope;
use crate::layout::deferred_support::ULPIANUS_NAME;
use crate::layout::{
    AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, OccupancyState, RoomId,
    SystemConstraint,
};
use crate::operbox::OperBox;
use crate::pool::{filter_trade_pool, TradePool};
use crate::search::trade_allocation::{
    search_trade_allocation, TradeAllocationRequest, TradeAllocationRoom, TradeAllocationScore,
    TradeAllocationState,
};
use crate::types::{Action, AtomScope, Condition, Selector};
use crate::{OperatorInstances, SkillTable};

use super::commit::commit_trade_room_with_occupancy;
use super::trade_fill::{
    prune_auto_zero_marginal_trade_hit, trade_order_from_room, trade_room_options,
};
use super::AssignBaseOptions;

#[allow(clippy::too_many_arguments)]
fn allocate_trade_rooms(
    blueprint: &BaseBlueprint,
    pool: &TradePool,
    table: &SkillTable,
    instances: &OperatorInstances,
    options: &AssignBaseOptions,
    plan: Option<&crate::layout::orchestrate::AssignmentPlan>,
    room_ids: Option<&[RoomId]>,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
    operbox: Option<&OperBox>,
    four_gold: bool,
) -> Result<Option<TradeAllocationScore>> {
    let mut stage = crate::profile::start_solver_stage("shift_pipeline", "trade_joint_fill");
    let mut rooms = blueprint.rooms_of(FacilityKind::TradePost);
    rooms.retain(|room| room_ids.is_none_or(|ids| ids.contains(&room.id)));
    rooms.sort_by_key(|room| {
        (
            trade_order_from_room(room).is_ok_and(|order| !order.is_gold()),
            room.id.0.clone(),
        )
    });
    let room_members: Vec<_> = rooms
        .iter()
        .map(|room| assignment.operators_in(&room.id).to_vec())
        .collect();
    let fixed_names: HashSet<_> = room_members
        .iter()
        .flatten()
        .map(|op| op.name.clone())
        .collect();
    let mut fixed = assignment.clone();
    for room in &rooms {
        fixed.remove_room(&room.id.0);
    }
    let mut query = occupancy.query_for_room(Some(FacilityKind::TradePost));
    query.allow_names(fixed_names.iter().cloned());
    let unavailable = query.to_excluded_set();
    let pool = filter_trade_pool(pool, &unavailable);
    let effective_mood = options.effective_mood()?;
    let resolve = |trial: &BaseAssignment| {
        if let Some(operbox) = operbox {
            super::run::resolve_work_layout_for_trade(
                blueprint, trial, operbox, instances, table, options, occupancy, four_gold,
            )
        } else {
            crate::layout::resolve_layout_snapshot(
                blueprint,
                trial,
                Some(instances),
                Some(table),
                effective_mood,
            )
        }
    };
    let layout = resolve(&fixed)?;
    if layout.global_inject.trade_tagged().iter().any(|rule| {
        matches!(
            rule.count_scope,
            TradeTaggedCountScope::QualifiedTradeRooms { .. }
        )
    }) {
        // Explicitly deferred domain (凛御银灰), retaining its current production path.
        stage.finish();
        return Ok(None);
    }
    let index_of = |name: &str| pool.entries.iter().position(|entry| entry.name == name);
    let mut required_by_room: Vec<Vec<usize>> = Vec::with_capacity(room_members.len());
    for members in &room_members {
        let mut room_req = Vec::with_capacity(members.len());
        for member in members {
            let Some(idx) = index_of(&member.name) else {
                if options.auto_rotation {
                    stage.finish();
                    return Ok(None);
                }
                return Err(Error::no_candidate(format!(
                    "required trade operator {} missing from admitted pool",
                    member.name
                )));
            };
            room_req.push(idx);
        }
        required_by_room.push(room_req);
    }
    let pinned: Vec<_> = required_by_room.iter().flatten().copied().collect();
    let mut required = pinned.clone();
    let mut free_required = Vec::new();
    let gold_core = if four_gold {
        let [Some(kirara), Some(pozyomka), Some(tuye)] = FOUR_GOLD_CORE.map(index_of) else {
            return Ok(None);
        };
        for index in [kirara, pozyomka, tuye] {
            if !pinned.contains(&index) {
                free_required.push(index);
            }
        }
        Some([kirara, pozyomka, tuye])
    } else {
        None
    };
    free_required.sort_unstable();
    free_required.dedup();
    required.extend(free_required.iter().copied());
    let named_targets: HashSet<_> = pool
        .entries
        .iter()
        .flat_map(|entry| entry.compiled_atoms.iter())
        .filter_map(|compiled| match &compiled.atom.condition {
            Some(Condition::OperatorInBase { name } | Condition::OperatorInTrade { name }) => {
                Some(name.clone())
            }
            _ => None,
        })
        .collect();
    let mut counted_tags: HashSet<_> = pool
        .entries
        .iter()
        .flat_map(|entry| entry.compiled_atoms.iter())
        .filter_map(|compiled| match &compiled.atom.selector {
            Some(Selector::TaggedCountInBase { tag } | Selector::TaggedCountInTradeSum { tag }) => {
                Some(tag.clone())
            }
            _ => None,
        })
        .collect();
    counted_tags.extend(
        layout
            .global_inject
            .trade_tagged()
            .iter()
            .filter(|rule| matches!(rule.count_scope, TradeTaggedCountScope::AllTradeRooms))
            .map(|rule| rule.target_tag.clone()),
    );
    let sources: Vec<_> = if options.auto_rotation {
        // 自动轮换禁用跨设施与跨贸易站联动，单态即可完成多贸易站联合效率竞争。
        Vec::new()
    } else {
        pool.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                (!required.contains(&index)
                    && (named_targets.contains(&entry.name)
                        || (layout.durin_in_base < 4
                            && entry.tags.iter().any(|tag| tag == crate::layout::TAG_DURIN))
                        || entry.tags.iter().any(|tag| counted_tags.contains(tag))
                        || crate::trade::gold_flow::virtual_line_yield(
                            &entry.buff_ids,
                            blueprint.gold_manu_line_count(),
                            4,
                        ) > 0
                        || entry.compiled_atoms.iter().any(|compiled| {
                            compiled.atom.scope == AtomScope::Global
                                && matches!(compiled.atom.action, Action::StateProduce { .. })
                        })))
                .then_some(index)
            })
            .collect()
    };
    let varying_global = sources.iter().any(|&index| {
        pool.entries[index].compiled_atoms.iter().any(|compiled| {
            compiled.atom.scope == AtomScope::Global
                && matches!(compiled.atom.action, Action::StateProduce { .. })
        })
    });
    let varying_injection = layout.global_inject.trade_tagged().iter().any(|rule| {
        matches!(rule.count_scope, TradeTaggedCountScope::AllTradeRooms)
            && sources
                .iter()
                .any(|&index| pool.entries[index].tags.contains(&rule.target_tag))
    });
    let varying = pool.entries.iter().enumerate().map(|(index, entry)| {
        sources.contains(&index) || varying_injection
            || crate::trade::gold_flow::reads_virtual_lines(&entry.buff_ids)
            || entry.compiled_atoms.iter().any(|compiled| {
                matches!(&compiled.atom.condition, Some(Condition::OperatorInBase { name } | Condition::OperatorInTrade { name }) if sources.iter().any(|&index| pool.entries[index].name == *name))
                    || matches!(compiled.atom.selector, Some(Selector::TaggedCountInBase { .. } | Selector::TaggedCountInTradeSum { .. }))
                    || (varying_global && matches!(compiled.atom.action, Action::StateConsume { .. } | Action::StateConsumeToEff { .. } | Action::AddLimitFromState { .. }))
            })
    }).collect();
    let mut selections = Vec::new();
    let mut subset_ticks = 0usize;
    source_subsets(
        &sources,
        0,
        rooms
            .iter()
            .map(|room| room.operator_capacity())
            .sum::<usize>()
            .saturating_sub(required.len()),
        &mut Vec::new(),
        &mut selections,
        &options.cancel,
        &mut subset_ticks,
    )?;
    let mut states = Vec::new();
    for selected in selections {
        options.cancel.check()?;
        let mut context = fixed.clone();
        for (room, members) in rooms.iter().zip(&room_members) {
            context.set_room(room.id.clone(), members.clone());
        }
        let mut remaining = free_required.iter().chain(&selected);
        for room in &rooms {
            let mut members = context.operators_in(&room.id).to_vec();
            while members.len() < room.operator_capacity() {
                let Some(&index) = remaining.next() else {
                    break;
                };
                let entry = &pool.entries[index];
                members.push(AssignedOperator::from_progress(&entry.name, entry.progress));
            }
            context.set_room(room.id.clone(), members);
        }
        context.sort_trade_gold_flow_operators(blueprint);
        let context_layout = resolve(&context)?;
        let mut allowed = vec![true; pool.entries.len()];
        for &index in &sources {
            allowed[index] = selected.contains(&index);
        }
        let mut state_required = required.clone();
        state_required.extend(selected);
        states.push(TradeAllocationState {
            layout: Arc::new(context_layout),
            allowed,
            required: state_required,
        });
    }
    let allocation_rooms = rooms
        .iter()
        .enumerate()
        .map(|(room_index, room)| {
            Ok(TradeAllocationRoom {
                options: trade_room_options(
                    &layout,
                    blueprint.gold_manu_line_count(),
                    options,
                    trade_order_from_room(room)?,
                    room.level,
                )?,
                order: trade_order_from_room(room)?,
                allowed: (0..pool.entries.len())
                    .map(|index| {
                        (!pinned.contains(&index) || required_by_room[room_index].contains(&index))
                            && gold_core
                                .is_none_or(|[kirara, ..]| index != kirara || room.level >= 3)
                    })
                    .collect(),
                required: required_by_room[room_index].clone(),
            })
        })
        .collect::<Result<_>>()?;
    let mut forbidden_pairs: Vec<_> = plan
        .map_or(&[][..], |plan| plan.constraints.as_slice())
        .iter()
        .filter_map(|constraint| match constraint {
            SystemConstraint::ForbidSameRoom { a, b }
            | SystemConstraint::ForbidSameStation { a, b } => Some((index_of(a)?, index_of(b)?)),
            _ => None,
        })
        .collect();
    forbidden_pairs.extend(
        crate::trade::legality::GLOBAL_FORBIDDEN_TRADE_PAIRS
            .iter()
            .filter_map(|&(a, b)| Some((index_of(a)?, index_of(b)?))),
    );
    if let Some([kirara, pozyomka, tuye]) = gold_core {
        forbidden_pairs.extend([(kirara, pozyomka), (kirara, tuye)]);
        if rooms.len() == 3 {
            forbidden_pairs.push((pozyomka, tuye));
        }
    }
    let request = TradeAllocationRequest {
        rooms: allocation_rooms,
        states,
        varying,
        forbidden_pairs,
        cancel: options.cancel.clone(),
    };
    let winner = match search_trade_allocation(&pool, table, &request) {
        Ok(winner) => winner,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(Error::NoCandidate(_)) if options.auto_rotation || four_gold => {
            stage.finish();
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    for (room_index, (room, members)) in rooms.iter().zip(&winner.rooms).enumerate() {
        if members.is_empty() {
            continue;
        }
        let mut room_options = request.rooms[room_index].options.clone();
        room_options.layout = Arc::clone(&request.states[winner.state].layout);
        let (hit, _) = room_options
            .solve_trade_combo(
                &pool,
                table,
                request.rooms[room_index].order,
                members,
                None,
                None,
            )?
            .ok_or_else(|| Error::msg("selected trade allocation could not be materialized"))?;
        let hit = if options.auto_rotation {
            let room_required: HashSet<String> = required_by_room[room_index]
                .iter()
                .map(|&idx| pool.entries[idx].name.clone())
                .collect();
            let Some(pruned) = prune_auto_zero_marginal_trade_hit(
                hit,
                &room_required,
                room.level,
                request.rooms[room_index].order,
                blueprint.gold_manu_line_count(),
                request.states[winner.state].layout.as_ref(),
                &pool,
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
        commit_trade_room_with_occupancy(assignment, &room.id, &hit, &pool, occupancy)?;
    }
    stage.finish();
    Ok(Some(winner.score))
}

const FOUR_GOLD_CORE: [&str; 3] = ["绮良", "鸿雪", "图耶"];
const FOUR_GOLD_SYSTEM: &str = "pozyomka_durin";

pub(super) fn try_promote_four_gold_local(
    run: &mut super::run::AssignmentRun<'_>,
    plan: &mut crate::layout::orchestrate::AssignmentPlan,
    pool: &TradePool,
    optional_precision: bool,
) -> Result<()> {
    if run.options.auto_rotation
        || plan.skipped_or_disabled(FOUR_GOLD_SYSTEM)
        || run.blueprint.gold_manu_line_count() < 4
    {
        return Ok(());
    }

    let gold_rooms: Vec<_> = run
        .blueprint
        .rooms_of(FacilityKind::TradePost)
        .into_iter()
        .filter(|room| trade_order_from_room(room).is_ok_and(|order| order.is_gold()))
        .collect();
    let alternative = match gold_rooms.len() {
        2 => "two_trade_gold_flow",
        3 => "three_trade_gold_flow",
        _ => return Ok(()),
    };
    if !gold_rooms.iter().any(|room| room.level >= 3)
        || run
            .options
            .system_preferences
            .get(FOUR_GOLD_SYSTEM)
            .is_some_and(|id| id != alternative)
    {
        return Ok(());
    }

    let gold_ids: Vec<_> = gold_rooms.iter().map(|room| room.id.clone()).collect();
    let ordinary_cores: HashSet<_> = plan
        .anchors
        .iter()
        .filter(|anchor| {
            anchor.system_id == "trade_core" && anchor.facility == FacilityKind::TradePost
        })
        .map(|anchor| anchor.operator.clone())
        .collect();
    let protected = |name: &str| {
        plan.anchors.iter().any(|anchor| {
            anchor.operator == name && anchor.system_id != "trade_core" && anchor.room_id.is_some()
        })
    };
    if FOUR_GOLD_CORE.iter().any(|name| {
        !pool.entry(name).is_some_and(|entry| entry.elite >= 2)
            || protected(name)
            || run
                .state
                .occupancy
                .seat_of(name)
                .is_some_and(|seat| !gold_ids.contains(&seat.room_id))
            || run.state.occupancy.entry(name).is_some_and(|entry| {
                entry.rotation_reserve || entry.plan_excluded || entry.training_assist
            })
    }) {
        return Ok(());
    }

    let mut trial = run.clone();
    for room in &gold_rooms {
        let members: Vec<_> = run
            .state
            .assignment
            .operators_in(&room.id)
            .iter()
            .filter(|op| {
                run.state.occupancy.seat_of(&op.name).is_some_and(|seat| {
                    seat.origin == crate::layout::SeatOrigin::Seed
                        || (seat.origin != crate::layout::SeatOrigin::PipelineFill
                            && !ordinary_cores.contains(&op.name))
                }) || protected(&op.name)
            })
            .cloned()
            .collect();
        for old in run.state.assignment.operators_in(&room.id) {
            if !members.iter().any(|op| op.name == old.name) {
                trial
                    .state
                    .occupancy
                    .revoke_seat_in_room(&old.name, &room.id);
            }
        }
        trial.state.assignment.set_room(room.id.clone(), members);
    }
    let blocked = trial.state.occupancy.project_blocking_names(None);
    if crate::layout::deferred_support::available_durin_count(
        run.blueprint,
        &trial.state.assignment,
        run.operbox,
        run.instances,
        &blocked,
    ) < 4
    {
        return Ok(());
    }

    let mut precision_pool;
    let pool = if crate::pool::karlan_precision_active(&run.resolve_snapshot(true)?.global_inject) {
        precision_pool = pool.clone();
        crate::pool::add_owned_jie_market_to_trade_pool(
            &mut precision_pool,
            run.operbox,
            run.instances,
            run.table,
        );
        &precision_pool
    } else {
        pool
    };
    let score_ordinary = score_trade_assignment(run, false)?;
    let Some(_) = allocate_trade_rooms(
        run.blueprint,
        pool,
        run.table,
        run.instances,
        run.options,
        Some(plan),
        Some(&gold_ids),
        &mut trial.state.assignment,
        &mut trial.state.occupancy,
        Some(run.operbox),
        true,
    )?
    else {
        return Ok(());
    };
    let preserves_plan_anchors = plan.anchors.iter().all(|anchor| {
        anchor.system_id == "trade_core"
            || anchor.room_id.as_ref().is_none_or(|room_id| {
                trial
                    .state
                    .assignment
                    .operators_in(room_id)
                    .iter()
                    .any(|op| op.name == anchor.operator)
            })
    });
    if !preserves_plan_anchors
        || (optional_precision
            && crate::response_dependency::karlan_precision_consumer_rooms(
                run.blueprint,
                &trial.state.assignment,
                run.instances,
            )
            .is_empty())
        || !super::pipeline::preserves_deferred_monster_consumption(run, &trial.state.assignment)
        || !super::office_control::saileach_office_is_legal(
            run.blueprint,
            &trial.state.assignment,
            plan,
            run.instances,
            run.table,
            None,
        )
    {
        return Ok(());
    }
    let mut trial_blocked = trial.state.occupancy.project_blocking_names(None);
    trial_blocked.extend(plan.excluded_operators.iter().cloned());
    trial_blocked.insert("菲亚梅塔".to_owned());
    let trial_occupied = trial.state.assignment.occupied_operator_names();
    let reserve_fiammetta = run.options.fiammetta_enable
        && run.operbox.owns("菲亚梅塔")
        && !trial_occupied.contains("菲亚梅塔");
    let reserve_ulpianus =
        trial
            .state
            .assignment
            .works_in_facility(run.blueprint, FacilityKind::TradePost, "深巡")
            && !trial
                .state
                .assignment
                .is_in_normal_base(run.blueprint, ULPIANUS_NAME)
            && run.operbox.owns(ULPIANUS_NAME);
    let reserved_dorm_beds = usize::from(reserve_fiammetta) + usize::from(reserve_ulpianus);
    if !crate::layout::deferred_support::can_materialize_four_durins(
        run.blueprint,
        &trial.state.assignment,
        run.operbox,
        run.instances,
        run.table,
        plan.support_combinations_enable,
        &trial_blocked,
        reserved_dorm_beds,
    ) {
        return Ok(());
    }
    let score_four_gold = score_trade_assignment(&trial, true)?;
    if score_four_gold <= score_ordinary {
        return Ok(());
    }
    trial.state.assignment.four_gold_active = true;
    trial.state.production_dirty = true;
    record_four_gold_plan(
        plan,
        &trial.state.assignment,
        &gold_ids,
        alternative,
        &ordinary_cores,
    );
    run.state = trial.state;
    Ok(())
}

fn score_trade_assignment(
    run: &super::run::AssignmentRun<'_>,
    four_gold: bool,
) -> Result<TradeAllocationScore> {
    let layout = super::run::resolve_work_layout_for_trade(
        run.blueprint,
        &run.state.assignment,
        run.operbox,
        run.instances,
        run.table,
        run.options,
        &run.state.occupancy,
        four_gold,
    )?;
    let rooms = crate::layout::resolve::build_trade_rooms(
        run.blueprint,
        &run.state.assignment,
        Some(run.instances),
        Some(run.table),
        &layout,
    );
    let mut assignment = run.state.assignment.clone();
    super::trade_fill::refresh_resolved_trade_efficiencies(
        &mut assignment,
        rooms,
        run.blueprint.gold_manu_line_count(),
        run.table,
        run.options,
    )?;
    let mut score = TradeAllocationScore::default();
    for room in run.blueprint.rooms_of(FacilityKind::TradePost) {
        if let Some(snapshot) = assignment.efficiency_in(&room.id) {
            score = score.add_room(
                trade_order_from_room(room)?,
                snapshot.trade_final_efficiency,
            );
        }
    }
    Ok(score)
}

fn record_four_gold_plan(
    plan: &mut crate::layout::orchestrate::AssignmentPlan,
    assignment: &BaseAssignment,
    gold_ids: &[RoomId],
    alternative: &str,
    ordinary_cores: &HashSet<String>,
) {
    use crate::layout::orchestrate::{
        ActivatedSystem, AnchorFillPolicy, ContinuousRole, SelectedRuleAlternative, ShiftBind,
        SlotFill, SystemAnchor,
    };

    plan.selected_rules
        .retain(|rule| rule.rule_id != "trade_core");
    plan.activated
        .retain(|system| system.system_id != "trade_core");
    plan.anchors
        .retain(|anchor| anchor.system_id != "trade_core");
    plan.shift_binds.retain(|bind| {
        !bind
            .operators
            .iter()
            .all(|name| ordinary_cores.contains(name))
    });
    plan.continuous_roles
        .retain(|role| !ordinary_cores.contains(&role.operator));

    let core_room = |name: &str| {
        gold_ids
            .iter()
            .find(|id| assignment.operators_in(id).iter().any(|op| op.name == name))
    };
    let kirara_room = core_room("绮良");
    let tuye_room = core_room("图耶");
    let pozyomka_room = core_room("鸿雪");
    let mut operators = Vec::new();
    let mut slots = Vec::new();
    for id in gold_ids {
        for op in assignment.operators_in(id) {
            let is_core = FOUR_GOLD_CORE.contains(&op.name.as_str());
            let optional_trade_role = match op.name.as_str() {
                "巫恋" if kirara_room == Some(id) => Some("witch".to_owned()),
                "龙舌兰" if kirara_room == Some(id) => Some("tequila".to_owned()),
                "但书" if tuye_room == Some(id) => Some("docus".to_owned()),
                "可露希尔" if pozyomka_room == Some(id) => Some("closure".to_owned()),
                _ => None,
            };
            if !is_core && optional_trade_role.is_none() {
                continue;
            }
            operators.push(op.name.clone());
            slots.push(SlotFill::Fixed {
                operator: op.name.clone(),
                elite: op.elite,
                facility: FacilityKind::TradePost,
                room_id: Some(id.clone()),
            });
            plan.anchors.push(SystemAnchor {
                system_id: FOUR_GOLD_SYSTEM.to_owned(),
                operator: op.name.clone(),
                proactive_support: false,
                optional_trade_role,
                elite: op.elite,
                facility: FacilityKind::TradePost,
                room_id: Some(id.clone()),
                recipe: None,
                trade_order: Some(crate::trade::input::TradeOrderKind::Gold),
                work_mood: op.work_mood,
                rest_facility: None,
                fill_policy: AnchorFillPolicy::TradeRole { role_id: None },
            });
            if gold_ids.len() == 3 && op.name == "但书" {
                plan.continuous_roles.push(ContinuousRole {
                    operator: op.name.clone(),
                    facility: FacilityKind::TradePost,
                    room_id: id.clone(),
                });
            }
        }
    }
    plan.shift_binds.push(ShiftBind {
        operators: FOUR_GOLD_CORE.map(str::to_owned).to_vec(),
        on_shifts: 2,
        off_shifts: 1,
    });
    plan.selected_rules.push(SelectedRuleAlternative {
        rule_id: FOUR_GOLD_SYSTEM.to_owned(),
        alternative_id: alternative.to_owned(),
        conditional_pack_id: None,
        priority: 1001,
        operators,
    });
    plan.activated.push(ActivatedSystem {
        system_id: FOUR_GOLD_SYSTEM.to_owned(),
        priority: 1001,
        tier: crate::layout::tier::OperatorTier::CrossStation,
        slots,
    });
}

fn source_subsets(
    sources: &[usize],
    index: usize,
    remaining: usize,
    selected: &mut Vec<usize>,
    out: &mut Vec<Vec<usize>>,
    cancel: &crate::cancel::CancelToken,
    ticks: &mut usize,
) -> Result<()> {
    *ticks += 1;
    if (*ticks & 255) == 0 {
        cancel.check()?;
    }
    if index == sources.len() {
        out.push(selected.clone());
        return Ok(());
    }
    source_subsets(sources, index + 1, remaining, selected, out, cancel, ticks)?;
    if remaining > 0 {
        selected.push(sources[index]);
        source_subsets(
            sources,
            index + 1,
            remaining - 1,
            selected,
            out,
            cancel,
            ticks,
        )?;
        selected.pop();
    }
    Ok(())
}
