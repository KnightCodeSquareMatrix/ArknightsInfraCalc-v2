use std::collections::HashSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{
    station_operator_capacity, BaseBlueprint, FacilityKind, RoomId, RoomProduct,
};
use crate::layout::context::LayoutContext;
use crate::layout::{BlockedNameLookup, OccupancyState};
use crate::manufacture::input::ManuRoomInput;
use crate::manufacture::input::ManuSearchRecipeMode;
use crate::pool::{filter_general_manufacture_search_pool, ManuPool, ManuPoolEntry};
use crate::search::{search_manufacture_triples, ManuSearchHit, ManuSearchOptions};
use crate::skill_table::SkillTable;
use crate::types::RecipeKind;

use super::commit::{
    commit_manu_room_with_occupancy, commit_manu_room_with_occupancy_allowing, manu_hit_names,
    pick_disjoint_from_report,
};
use super::AssignBaseOptions;

fn manu_recipe_fill_priority(recipe: RecipeKind) -> u8 {
    match recipe {
        RecipeKind::Gold => 0,
        RecipeKind::BattleRecord => 1,
        RecipeKind::Originium => 2,
        RecipeKind::All => 3,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_manufacture_lines_with_occupancy(
    blueprint: &BaseBlueprint,
    operbox: &crate::operbox::OperBox,
    instances: &crate::instances::OperatorInstances,
    pool: &ManuPool,
    table: &SkillTable,
    options: &AssignBaseOptions,
    forbid_same_room: &[(String, String)],
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    assign_manufacture_lines_skipping_with_occupancy(
        blueprint,
        operbox,
        instances,
        pool,
        table,
        options,
        forbid_same_room,
        None,
        assignment,
        occupancy,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_manufacture_lines_skipping_with_occupancy(
    blueprint: &BaseBlueprint,
    operbox: &crate::operbox::OperBox,
    instances: &crate::instances::OperatorInstances,
    pool: &ManuPool,
    table: &SkillTable,
    options: &AssignBaseOptions,
    forbid_same_room: &[(String, String)],
    skip_room: Option<&RoomId>,
    assignment: &mut BaseAssignment,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let mut rooms: Vec<_> = blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == FacilityKind::Factory && skip_room.is_none_or(|skip| &r.id != skip))
        .collect();
    rooms.sort_by_key(|r| match r.product.as_ref() {
        Some(RoomProduct::Factory { recipe }) => manu_recipe_fill_priority(*recipe),
        _ => 99,
    });

    let candidate_pool = {
        let initial_query = occupancy.query_for_room(Some(FacilityKind::Factory));
        if options.auto_rotation {
            filter_manufacture_pool_by_lookup(pool, &initial_query)
        } else {
            manufacture_candidate_pool_for_demand(pool, &initial_query)
        }
    };

    for room in rooms {
        if assignment.operators_in(&room.id).len() >= room.operator_capacity() {
            continue;
        }
        let recipe = match room.product.as_ref() {
            Some(RoomProduct::Factory { recipe }) => *recipe,
            _ => continue,
        };
        let mut current_layout = super::run::resolve_work_layout(
            blueprint, assignment, operbox, instances, table, options, occupancy, false,
        )?;
        let existing = assignment.operators_in(&room.id);
        if !existing.is_empty() {
            let room_atoms = existing.iter().map(|op| {
                let ids = instances.resolve_manufacture_buff_ids(&op.name, op.tier());
                table.compile_manufacture_atoms(&ids)
            });
            let mut room_global = current_layout.global.clone();
            crate::layout::resolve::deduct_room_global_atoms(
                &mut room_global,
                room_atoms,
                &current_layout,
            );
            current_layout.global = room_global;
        }
        let mut opts = manu_options(&current_layout, options, recipe, room.level)?;
        opts.forbid_same_room = forbid_same_room.to_vec();
        if existing.len() > 1 {
            let anchors: Vec<_> = existing
                .iter()
                .filter_map(|operator| pool.entry(&operator.name).cloned())
                .collect();
            if anchors.len() != existing.len() {
                assignment.construction_warnings.push(format!(
                    "manufacture {}: committed anchor missing from candidate pool",
                    room.id.0
                ));
                continue;
            }
            let mut forbidden: Vec<_> = existing
                .iter()
                .flat_map(|op| forbidden_teammates(&op.name, forbid_same_room))
                .collect();
            forbidden.sort_unstable();
            forbidden.dedup();
            assign_manu_room_with_anchors_with_occupancy(
                assignment,
                &room.id,
                anchors,
                pool,
                table,
                &current_layout,
                options,
                recipe,
                room.level,
                occupancy,
                &[],
                &[],
                &forbidden,
                forbid_same_room,
            )?;
            continue;
        }
        let hit = if existing.is_empty() {
            let room_query = occupancy.query_for_room(Some(FacilityKind::Factory));
            match pick_manu_hit(
                &candidate_pool,
                table,
                opts.clone(),
                &room_query,
                options.top_k,
            ) {
                Ok(hit) => Ok(hit),
                Err(Error::NoCandidate(_)) => {
                    match pick_manu_hit(pool, table, opts, &room_query, options.top_k) {
                        Ok(hit) => Ok(hit),
                        Err(Error::NoCandidate(_)) => pick_capacity_manu_hit_with_forbid(
                            pool,
                            table,
                            &current_layout,
                            options,
                            recipe,
                            &room_query,
                            room.level,
                            forbid_same_room,
                        ),
                        Err(err) => Err(err),
                    }
                }
                Err(err) => Err(err),
            }
        } else {
            let anchor = existing[0].name.clone();
            // forbid-same-room：anchor 房禁止纳入指定干员（迷迭香 ≠ 清流/温蒂同房）。
            let forbidden = forbidden_teammates(&anchor, forbid_same_room);
            let mut query = occupancy.query_for_room(Some(FacilityKind::Factory));
            query.allow_room_seats(assignment, &room.id);
            query.forbid_names(forbidden.iter().cloned());
            pick_manu_hit_with_anchor(
                pool,
                table,
                opts,
                &query,
                options.top_k,
                &anchor,
                &forbidden,
            )
        };
        let hit = match hit {
            Ok(hit) => hit,
            Err(Error::NoCandidate(message)) => {
                assignment
                    .construction_warnings
                    .push(format!("manufacture {}: {message}", room.id.0));
                continue;
            }
            Err(error) => return Err(error),
        };
        let hit = if options.auto_rotation {
            let required_names: HashSet<String> =
                existing.iter().map(|op| op.name.clone()).collect();
            let Some(pruned) = prune_auto_zero_marginal_manu_hit(
                hit,
                &required_names,
                room.level,
                recipe,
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
        commit_manu_room_with_occupancy(assignment, &room.id, &hit, pool, occupancy)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prune_auto_zero_marginal_manu_hit(
    hit: ManuSearchHit,
    required_names: &HashSet<String>,
    room_level: u8,
    recipe: RecipeKind,
    layout: &LayoutContext,
    pool: &ManuPool,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<Option<ManuSearchHit>> {
    let mut names = manu_hit_names(&hit).to_vec();
    if names.is_empty() {
        return Ok(None);
    }
    let hours = layout.evaluation_hours(options.shift_hours)?;
    let shared_layout = Arc::new(layout.clone());
    let to_manu_op = |name: &str| {
        pool.entry(name)
            .map(|entry| entry.to_manu_operator())
            .unwrap_or_else(|| crate::manufacture::ManuOperator {
                name: name.to_string(),
                elite: 0,
                buff_ids: Vec::new(),
                tags: Vec::new(),
                compiled_atoms: Some(Arc::from([])),
            })
    };
    let effective_mood = options.effective_mood()?;
    let eval_ops = |ops: Vec<crate::manufacture::ManuOperator>| -> Result<(f64, i32)> {
        let solved = crate::manufacture::solve_manufacture_with_shift_with_model_and_cancel(
            &ManuRoomInput {
                level: room_level,
                operators: ops,
                active_recipe: recipe,
                mood: effective_mood,
                layout: Arc::clone(&shared_layout),
            },
            table,
            hours,
            options.mood_model.as_deref(),
            &options.cancel,
        )?;
        Ok((solved.final_efficiency.as_f64(), solved.storage_limit))
    };
    let mut pruned_any = false;
    loop {
        if names.is_empty() {
            return Ok(None);
        }
        let current_ops: Vec<_> = names.iter().map(|name| to_manu_op(name)).collect();
        let (cur_eff, cur_limit) = eval_ops(current_ops.clone())?;
        let mut remove_idx = None;
        for (idx, name) in names.iter().enumerate() {
            if required_names.contains(name) {
                continue;
            }
            let mut dummy_ops = current_ops.clone();
            dummy_ops[idx] = crate::manufacture::ManuOperator {
                name: "\0manu-marginal-dummy".to_string(),
                elite: 0,
                buff_ids: Vec::new(),
                tags: Vec::new(),
                compiled_atoms: Some(Arc::from([])),
            };
            let (dummy_eff, dummy_limit) = eval_ops(dummy_ops)?;
            if cur_eff <= dummy_eff + 1e-9 && cur_limit <= dummy_limit {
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
    let entries: Option<Vec<&ManuPoolEntry>> = names.iter().map(|name| pool.entry(name)).collect();
    let Some(entries) = entries else {
        return Ok(None);
    };
    score_manu_entries(&entries, table, &shared_layout, options, recipe, room_level)
}

pub(super) fn refresh_manufacture_efficiency_snapshots(
    blueprint: &BaseBlueprint,
    assignment: &mut BaseAssignment,
    instances: &crate::instances::OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<()> {
    let effective_mood = options.effective_mood()?;
    let final_resolved = crate::layout::resolve_base(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    refresh_resolved_manufacture_efficiencies(assignment, final_resolved.manu_rooms, table, options)
}

/// Refresh only efficiency snapshots; room membership and mechanism inputs stay unchanged.
pub(super) fn refresh_resolved_manufacture_efficiencies(
    assignment: &mut BaseAssignment,
    rooms: Vec<crate::layout::resolve::ResolvedManuRoom>,
    table: &SkillTable,
    options: &AssignBaseOptions,
) -> Result<()> {
    let model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
    let mood_model_key: Arc<[u8]> =
        Arc::from(crate::search::memo::encode_deterministic_mood_model(model)?);
    let effective_mood = options.resolved_mood(model)?;
    for room in rooms {
        options.cancel.check()?;
        if room.operators.is_empty() || assignment.operators_in(&room.id).is_empty() {
            assignment.clear_room_efficiency(&room.id);
            continue;
        }
        let resolved_operators: Vec<crate::layout::assignment::ResolvedOperatorKey> = room
            .operators
            .iter()
            .map(crate::layout::assignment::ResolvedOperatorKey::from_manufacture)
            .collect();
        let input = ManuRoomInput {
            level: room.level,
            operators: room.operators,
            active_recipe: room.recipe,
            mood: effective_mood,
            layout: Arc::new(room.layout),
        };
        if !crate::search::manufacture_peers_compatible(&input.operators, table) {
            return Err(Error::msg(format!(
                "manufacture {} has incompatible peer-efficiency operators",
                room.id.0
            )));
        }
        let hours = input.layout.evaluation_hours(options.shift_hours)?;
        let solved = crate::manufacture::solve_manufacture_with_shift_with_model_and_cancel(
            &input,
            table,
            hours,
            Some(model),
            &options.cancel,
        )?;
        let operators = assignment.operators_in(&room.id).to_vec();
        let eval_context = crate::layout::assignment::SnapshotEvalContext {
            table_identity: table.identity(),
            room_id: room.id.clone(),
            assigned_operators: operators.clone(),
            domain: crate::layout::assignment::SnapshotEvalDomain::Manufacture {
                level: room.level,
                recipe: room.recipe,
                operators: resolved_operators,
                mood_model_key: Arc::clone(&mood_model_key),
            },
            layout: input.layout,
            effective_hours: hours,
            mood: effective_mood,
            auto_rotation: options.auto_rotation,
        };
        assignment.set_room_with_efficiency(
            room.id,
            operators,
            Some(crate::layout::RoomEfficiencySnapshot {
                manufacture_base_efficiency: solved.base_efficiency,
                manufacture_total_efficiency: solved.final_efficiency,
                manufacture_unit_output_per_day: solved.unit_output_per_day,
                manufacture_output_per_day: solved.output_per_day,
                manufacture_final_efficiency: solved.final_efficiency,
                manufacture_occupancy_efficiency: solved.occupancy_efficiency,
                manufacture_global_efficiency: solved.global_efficiency,
                manufacture_skill_efficiency: solved.skill_efficiency,
                manufacture_storage_limit: solved.storage_limit,
                eval_context: Some(eval_context),
                ..Default::default()
            }),
        );
    }
    Ok(())
}

/// anchor 房按 forbid-same-room 约束收集禁止同房的队友名（双向匹配）。
pub(super) fn forbidden_teammates(
    anchor: &str,
    forbid_same_room: &[(String, String)],
) -> HashSet<String> {
    let mut out = HashSet::new();
    for (a, b) in forbid_same_room {
        if a == anchor {
            out.insert(b.clone());
        } else if b == anchor {
            out.insert(a.clone());
        }
    }
    out
}

fn filter_manufacture_pool_by_lookup<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    exclude: &U,
) -> ManuPool {
    ManuPool {
        entries: pool
            .entries
            .iter()
            .filter(|entry| !exclude.is_blocked_name(&entry.name))
            .cloned()
            .collect(),
        skipped: pool.skipped.clone(),
    }
}

pub(super) fn manufacture_candidate_pool_for_demand<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    used: &U,
) -> ManuPool {
    filter_general_manufacture_search_pool(&filter_manufacture_pool_by_lookup(pool, used))
}

pub(super) fn pick_manu_hit<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    table: &SkillTable,
    search_opts: ManuSearchOptions,
    used: &U,
    top_k: usize,
) -> Result<ManuSearchHit> {
    let sub = filter_manufacture_pool_by_lookup(pool, used);
    search_manu_hit_in_pool(&sub, table, search_opts, used, top_k, "manufacture pool")
}

pub(super) fn pick_manu_hit_with_anchor<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    table: &SkillTable,
    search_opts: ManuSearchOptions,
    used: &U,
    top_k: usize,
    anchor: &str,
    forbidden: &HashSet<String>,
) -> Result<ManuSearchHit> {
    struct AnchorManuBlocked<'a, U: BlockedNameLookup + ?Sized> {
        base: &'a U,
        anchor: &'a str,
        forbidden: &'a HashSet<String>,
    }

    impl<U: BlockedNameLookup + ?Sized> BlockedNameLookup for AnchorManuBlocked<'_, U> {
        fn is_blocked_name(&self, name: &str) -> bool {
            self.forbidden.contains(name)
                || (name != self.anchor && self.base.is_blocked_name(name))
        }
    }

    let anchor_used = AnchorManuBlocked {
        base: used,
        anchor,
        forbidden,
    };
    let sub = filter_manufacture_pool_by_lookup(pool, &anchor_used);
    let mut search_opts = search_opts;
    search_opts.must_include_name = Some(anchor.to_string());
    search_manu_hit_in_pool(&sub, table, search_opts, &anchor_used, top_k, "anchor pool")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn refill_manu_room_with_core(
    blueprint: &crate::layout::BaseBlueprint,
    room_id: &RoomId,
    core: &str,
    pool: &ManuPool,
    table: &SkillTable,
    instances: &crate::instances::OperatorInstances,
    options: &AssignBaseOptions,
    forbidden_names: &[String],
    forbid_same_room: &[(String, String)],
    assignment: &mut BaseAssignment,
) -> Result<()> {
    let room = blueprint
        .room(room_id)
        .ok_or_else(|| Error::msg(format!("Fiammetta factory {} disappeared", room_id.0)))?;
    let crate::layout::RoomProduct::Factory { recipe } = room
        .product
        .as_ref()
        .ok_or_else(|| Error::msg("Fiammetta manufacture target lacks a recipe"))?
    else {
        return Err(Error::msg("Fiammetta manufacture target is not a factory"));
    };
    assignment.remove_operators_where(|_, operator| operator.name == core);
    assignment.set_room(room_id.clone(), Vec::new());
    let occupancy = OccupancyState::from_seed(blueprint, assignment);
    let mut forbidden: HashSet<String> = forbidden_names.iter().cloned().collect();
    forbidden.extend(forbidden_teammates(core, forbid_same_room));
    let mut query = occupancy.query_for_room(Some(FacilityKind::Factory));
    query.forbid_names(forbidden.iter().cloned());
    let effective_mood = options.effective_mood()?;
    let layout = crate::layout::resolve_layout_snapshot(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        effective_mood,
    )?;
    let hit = pick_manu_hit_with_anchor(
        pool,
        table,
        ManuSearchOptions {
            level: room.level,
            operator_capacity: room.operator_capacity(),
            top_k: options.top_k,
            mood: effective_mood,
            shift_hours: Some(options.shift_hours),
            layout: std::sync::Arc::new(layout),
            recipe_mode: crate::manufacture::ManuSearchRecipeMode::Single(*recipe),
            must_include_name: Some(core.to_string()),
            forbid_same_room: forbid_same_room.to_vec(),
            full_pool: true,
            mood_model: options.mood_model.clone(),
            cancel: options.cancel.clone(),
            ..ManuSearchOptions::default()
        },
        &query,
        options.top_k,
        core,
        &forbidden,
    )?;
    let operators = hit
        .names
        .iter()
        .map(|name| {
            pool.entry(name)
                .map(|entry| AssignedOperator::from_progress(name, entry.progress))
                .ok_or_else(|| Error::msg(format!("Fiammetta factory candidate {name} missing")))
        })
        .collect::<Result<Vec<_>>>()?;
    assignment.set_room(room_id.clone(), operators);
    assignment.clear_production_room_efficiencies(blueprint);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assign_manu_room_with_anchors(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    anchors: Vec<ManuPoolEntry>,
    pool: &ManuPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    recipe: RecipeKind,
    room_level: u8,
    used: &mut HashSet<String>,
    forbidden_filler_buff_ids: &[&str],
    forbid_same_room: &[(String, String)],
) -> Result<()> {
    let empty_blueprint = BaseBlueprint {
        template: None,
        drone_cap: 0,
        scenario: Default::default(),
        rooms: Vec::new(),
    };
    let mut occupancy = OccupancyState::from_legacy_used(&empty_blueprint, assignment, used);
    assign_manu_room_with_anchors_with_occupancy(
        assignment,
        room_id,
        anchors,
        pool,
        table,
        layout,
        options,
        recipe,
        room_level,
        &mut occupancy,
        forbidden_filler_buff_ids,
        &[],
        &[],
        forbid_same_room,
    )?;
    occupancy.sync_legacy_used(None, used);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assign_manu_room_with_anchors_with_occupancy(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    anchors: Vec<ManuPoolEntry>,
    pool: &ManuPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    recipe: RecipeKind,
    room_level: u8,
    occupancy: &mut OccupancyState,
    forbidden_filler_buff_ids: &[&str],
    allow_anchor_names: &[String],
    forbidden_filler_names: &[String],
    forbid_same_room: &[(String, String)],
) -> Result<()> {
    let capacity = station_operator_capacity(room_level);
    if anchors.is_empty() || anchors.len() > capacity {
        assignment.construction_warnings.push(format!(
            "manufacture {} invalid anchor count {}",
            room_id.0,
            anchors.len()
        ));
        return Ok(());
    }
    let mut query = occupancy.query_for_room(Some(FacilityKind::Factory));
    query.allow_room_seats(assignment, room_id);
    query.allow_names(
        allow_anchor_names
            .iter()
            .filter(|name| !occupancy.is_real_seat(name))
            .cloned(),
    );
    query.forbid_names(forbidden_filler_names.iter().cloned());
    let mut seen = HashSet::new();
    for anchor in &anchors {
        if !seen.insert(anchor.name.clone()) {
            assignment.construction_warnings.push(format!(
                "manufacture {} duplicate anchor {}",
                room_id.0, anchor.name
            ));
            return Ok(());
        }
        if query.is_blocked(&anchor.name) {
            assignment.construction_warnings.push(format!(
                "manufacture {} anchor {} already used",
                room_id.0, anchor.name
            ));
            return Ok(());
        }
    }

    let requested_filler_count = capacity - anchors.len();
    let general_pool = filter_general_manufacture_search_pool(pool);
    let fillers: Vec<ManuPoolEntry> = general_pool
        .entries
        .iter()
        .filter(|entry| !seen.contains(&entry.name) && !query.is_blocked(&entry.name))
        .filter(|entry| {
            !entry
                .buff_ids
                .iter()
                .any(|buff_id| forbidden_filler_buff_ids.contains(&buff_id.as_str()))
        })
        .cloned()
        .collect();
    let max_filler_count = requested_filler_count.min(fillers.len());
    let allow_preclaim_shortfall = options.preclaimed_factory_room.as_ref() == Some(room_id);
    let mut best_hit = None;
    let filler_counts: Vec<usize> = if allow_preclaim_shortfall {
        (0..=max_filler_count).rev().collect()
    } else {
        vec![max_filler_count]
    };
    let score_layout = Arc::new(layout.clone());
    for filler_count in filler_counts {
        options.cancel.check()?;
        let mut entries: Vec<_> = anchors.iter().collect();
        let mut ticks = 0usize;
        visit_manu_filler_combos(
            &fillers,
            filler_count,
            0,
            &options.cancel,
            &mut ticks,
            &mut entries,
            &mut |entries| {
                if forbid_same_room.iter().any(|(a, b)| {
                    entries.iter().any(|e| e.name == *a) && entries.iter().any(|e| e.name == *b)
                }) {
                    return Ok(());
                }
                let Some(hit) =
                    score_manu_entries(entries, table, &score_layout, options, recipe, room_level)?
                else {
                    return Ok(());
                };
                let replace = best_hit.as_ref().is_none_or(|best: &ManuSearchHit| {
                    let ordering = hit
                        .final_efficiency
                        .cmp(&best.final_efficiency)
                        .then_with(|| {
                            hit.storage
                                .gold
                                .max(hit.storage.battle_record)
                                .cmp(&best.storage.gold.max(best.storage.battle_record))
                        })
                        .then_with(|| best.names.cmp(&hit.names));
                    // Iterator::max_by retains the last equal maximum.
                    ordering != std::cmp::Ordering::Less
                });
                if replace {
                    best_hit = Some(hit);
                }
                Ok(())
            },
        )?;
        if best_hit.is_some() {
            break;
        }
    }
    let Some(hit) = best_hit else {
        return Err(if allow_preclaim_shortfall {
            Error::ManufactureAnchoredCompletionInfeasible {
                room_id: room_id.0.clone(),
                anchor_count: anchors.len(),
            }
        } else {
            assignment.construction_warnings.push(format!(
                "manufacture {} produced no anchored hit",
                room_id.0
            ));
            return Ok(());
        });
    };
    let required_names: HashSet<String> =
        anchors.iter().map(|anchor| anchor.name.clone()).collect();
    let mut commit_pool = pool.clone();
    for anchor in anchors {
        if commit_pool.entry(&anchor.name).is_none() {
            commit_pool.entries.push(anchor);
        }
    }
    let hit = if options.auto_rotation {
        let Some(pruned) = prune_auto_zero_marginal_manu_hit(
            hit,
            &required_names,
            room_level,
            recipe,
            layout,
            &commit_pool,
            table,
            options,
        )?
        else {
            return Ok(());
        };
        pruned
    } else {
        hit
    };
    commit_manu_room_with_occupancy_allowing(
        assignment,
        room_id,
        &hit,
        &commit_pool,
        occupancy,
        allow_anchor_names,
    )
}

fn visit_manu_filler_combos<'a>(
    entries: &'a [ManuPoolEntry],
    need: usize,
    start: usize,
    cancel: &crate::cancel::CancelToken,
    ticks: &mut usize,
    current: &mut Vec<&'a ManuPoolEntry>,
    visit: &mut impl FnMut(&[&'a ManuPoolEntry]) -> Result<()>,
) -> Result<()> {
    if need == 0 {
        *ticks += 1;
        if (*ticks & 255) == 0 {
            cancel.check()?;
        }
        visit(current)?;
        return Ok(());
    }
    for idx in start..entries.len() {
        if entries.len().saturating_sub(idx) < need {
            break;
        }
        current.push(&entries[idx]);
        visit_manu_filler_combos(entries, need - 1, idx + 1, cancel, ticks, current, visit)?;
        current.pop();
    }
    Ok(())
}

fn score_manu_entries(
    entries: &[&ManuPoolEntry],
    table: &SkillTable,
    layout: &Arc<LayoutContext>,
    options: &AssignBaseOptions,
    recipe: RecipeKind,
    room_level: u8,
) -> Result<Option<ManuSearchHit>> {
    let operators = entries
        .iter()
        .map(|entry| entry.to_manu_operator())
        .collect::<Vec<_>>();
    if !crate::search::manufacture_peers_compatible(&operators, table) {
        return Ok(None);
    }
    let hours = layout.evaluation_hours(options.shift_hours)?;
    let effective_mood = options.effective_mood()?;
    let input = ManuRoomInput {
        level: room_level,
        operators,
        active_recipe: recipe,
        mood: effective_mood,
        layout: Arc::clone(layout),
    };
    let result = match crate::manufacture::solve_manufacture_with_shift_with_model_and_cancel(
        &input,
        table,
        hours,
        options.mood_model.as_deref(),
        &options.cancel,
    ) {
        Ok(result) => result,
        Err(Error::NoCandidate(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let names = entries.iter().map(|entry| entry.name.clone()).collect();
    let mut per_station = crate::manufacture::ManuProdBreakdown::default();
    let mut storage = crate::manufacture::ManuStorageBreakdown::default();
    let recipe_label = match recipe {
        RecipeKind::Gold => {
            per_station.gold = result.final_efficiency;
            storage.gold = result.storage_limit;
            "gold"
        }
        RecipeKind::BattleRecord => {
            per_station.battle_record = result.final_efficiency;
            storage.battle_record = result.storage_limit;
            "battle_record"
        }
        RecipeKind::Originium => {
            per_station.originium = result.final_efficiency;
            storage.originium = result.storage_limit;
            "originium"
        }
        RecipeKind::All => "all",
    };
    Ok(Some(ManuSearchHit {
        names,
        gold_names: vec![],
        battle_record_names: vec![],
        final_efficiency: result.final_efficiency,
        per_station,
        storage,
        breakdown: crate::search::ManuEfficiencyBreakdown {
            base_efficiency: result.base_efficiency,
            occupancy_efficiency: result.occupancy_efficiency,
            skill_efficiency: result.skill_efficiency,
            global_efficiency: result.global_efficiency,
            final_efficiency: result.final_efficiency,
            unit_output_per_day: result.unit_output_per_day,
            output_per_day: result.output_per_day,
            storage_limit: result.storage_limit,
            recipe: recipe_label.to_string(),
        },
    }))
}

pub(super) fn pick_capacity_manu_hit<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    recipe: RecipeKind,
    used: &U,
    room_level: u8,
) -> Result<ManuSearchHit> {
    pick_capacity_manu_hit_with_forbid(pool, table, layout, options, recipe, used, room_level, &[])
}

#[allow(clippy::too_many_arguments)]
pub(super) fn pick_capacity_manu_hit_with_forbid<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    recipe: RecipeKind,
    used: &U,
    room_level: u8,
    forbid_same_room: &[(String, String)],
) -> Result<ManuSearchHit> {
    let capacity = station_operator_capacity(room_level);
    if options.auto_rotation {
        let ready_pool = filter_manufacture_pool_by_lookup(pool, used);
        // 缺员兜底也枚举最终名单（包含自动化等完整合法池）；单人前缀撑不满，不能推出补齐后撑不满。
        for count in (1..=capacity.min(ready_pool.entries.len())).rev() {
            options.cancel.check()?;
            let mut opts = manu_options(layout, options, recipe, room_level)?;
            opts.operator_capacity = count;
            opts.forbid_same_room = forbid_same_room.to_vec();
            match search_manu_hit_in_pool(
                &ready_pool,
                table,
                opts,
                used,
                options.top_k,
                "partial manufacture pool",
            ) {
                Ok(hit) => return Ok(hit),
                Err(Error::NoCandidate(_)) => {}
                Err(err) => return Err(err),
            }
        }
        return Err(Error::no_candidate(
            "no admitted partial manufacture candidate",
        ));
    }
    let effective_mood = options.effective_mood()?;
    let general_pool = filter_general_manufacture_search_pool(pool);
    let mut operators = Vec::with_capacity(capacity);
    for entry in &general_pool.entries {
        if operators.len() == capacity {
            break;
        }
        if used.is_blocked_name(&entry.name) {
            continue;
        }
        let forbidden = forbidden_teammates(&entry.name, forbid_same_room);
        if operators
            .iter()
            .any(|op: &crate::manufacture::ManuOperator| forbidden.contains(&op.name))
        {
            continue;
        }
        operators.push(entry.to_manu_operator());
        if !crate::search::manufacture_peers_compatible(&operators, table) {
            operators.pop();
        }
    }
    let input = crate::manufacture::ManuRoomInput {
        level: room_level,
        operators,
        active_recipe: recipe,
        mood: effective_mood,
        layout: Arc::new(layout.clone()),
    };
    let hours = layout.evaluation_hours(options.shift_hours)?;
    let result = crate::manufacture::solve_manufacture_with_shift_with_model_and_cancel(
        &input,
        table,
        hours,
        options.mood_model.as_deref(),
        &options.cancel,
    )?;
    let names = input.operators.iter().map(|op| op.name.clone()).collect();
    let mut per_station = crate::manufacture::ManuProdBreakdown::default();
    let mut storage = crate::manufacture::ManuStorageBreakdown::default();
    let recipe_label = match recipe {
        RecipeKind::Gold => {
            per_station.gold = result.final_efficiency;
            storage.gold = result.storage_limit;
            "gold"
        }
        RecipeKind::BattleRecord => {
            per_station.battle_record = result.final_efficiency;
            storage.battle_record = result.storage_limit;
            "battle_record"
        }
        RecipeKind::Originium => {
            per_station.originium = result.final_efficiency;
            storage.originium = result.storage_limit;
            "originium"
        }
        RecipeKind::All => "all",
    };

    Ok(ManuSearchHit {
        names,
        gold_names: vec![],
        battle_record_names: vec![],
        final_efficiency: result.final_efficiency,
        per_station,
        storage,
        breakdown: crate::search::ManuEfficiencyBreakdown {
            base_efficiency: result.base_efficiency,
            occupancy_efficiency: result.occupancy_efficiency,
            skill_efficiency: result.skill_efficiency,
            global_efficiency: result.global_efficiency,
            final_efficiency: result.final_efficiency,
            unit_output_per_day: result.unit_output_per_day,
            output_per_day: result.output_per_day,
            storage_limit: result.storage_limit,
            recipe: recipe_label.to_string(),
        },
    })
}

fn search_manu_hit_in_pool<U: BlockedNameLookup + ?Sized>(
    pool: &ManuPool,
    table: &SkillTable,
    search_opts: ManuSearchOptions,
    used: &U,
    top_k: usize,
    label: &str,
) -> Result<ManuSearchHit> {
    let capacity = search_opts.operator_capacity.clamp(1, 3);
    if pool.entries.len() < capacity {
        return Err(Error::no_candidate(format!(
            "{label} has {} ready operators (need {capacity})",
            pool.entries.len(),
        )));
    }
    let mut opts = search_opts;
    opts.top_k = top_k;
    let report = search_manufacture_triples(pool, table, &opts)?;
    if manu_hit_names(&report.best).is_empty()
        && report.top.iter().all(|hit| manu_hit_names(hit).is_empty())
    {
        return Err(Error::no_candidate(format!(
            "{label} produced no manufacture triple"
        )));
    }
    if let Some(used_set) = used.as_hash_set() {
        pick_disjoint_from_report(
            report.best,
            report.top,
            manu_hit_names,
            used_set,
            "no disjoint manufacture triple",
        )
    } else {
        report
            .top
            .into_iter()
            .chain(std::iter::once(report.best))
            .find(|hit| {
                manu_hit_names(hit)
                    .iter()
                    .all(|name| !used.is_blocked_name(name))
            })
            .ok_or_else(|| Error::no_candidate("no disjoint manufacture triple"))
    }
}

pub(super) fn manu_options(
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    recipe: RecipeKind,
    room_level: u8,
) -> Result<ManuSearchOptions> {
    Ok(ManuSearchOptions {
        level: room_level,
        operator_capacity: station_operator_capacity(room_level),
        top_k: options.top_k,
        mood: options.effective_mood()?,
        shift_hours: Some(options.shift_hours),
        layout: Arc::new(layout.clone()),
        recipe_mode: ManuSearchRecipeMode::Single(recipe),
        full_pool: true,
        mood_model: options.mood_model.clone(),
        cancel: options.cancel.clone(),
        ..ManuSearchOptions::default()
    })
}
