use std::collections::HashSet;

use crate::control::{solve_control, ControlRoomInput};
use crate::error::{Error, Result};
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{FacilityKind, RoomId};
use crate::layout::context::LayoutContext;
use crate::layout::{BranchDisableScope, OccupancyQuery, OccupancyState, SeatOrigin};
use crate::mood::resolve_mood_model;
use crate::pool::{try_filter_standalone, ControlPool};
use crate::search::{
    search_control_combos_with_eligibility, ControlFillPolicy, ControlSearchOptions,
    MATATABI_CONSUMER_NAME,
};
use crate::skill_table::SkillTable;

use super::AssignBaseOptions;

fn assignment_has_matatabi_consumer(assignment: &BaseAssignment) -> bool {
    assignment.iter_rooms().any(|room| {
        room.operators
            .iter()
            .any(|op| op.name == MATATABI_CONSUMER_NAME)
    })
}

fn occupancy_from_legacy_control_used(
    assignment: &BaseAssignment,
    used: &HashSet<String>,
) -> OccupancyState {
    let mut occupancy = OccupancyState::new();
    for room in assignment.iter_rooms() {
        let facility = if room.room_id.0 == "control" {
            FacilityKind::ControlCenter
        } else {
            FacilityKind::Dormitory
        };
        for op in &room.operators {
            if used.contains(&op.name) {
                occupancy.mark_seat(
                    op.name.clone(),
                    room.room_id.clone(),
                    facility,
                    SeatOrigin::Seed,
                );
            }
        }
    }
    for name in used {
        if !occupancy.is_real_seat(name) {
            occupancy.mark_branch_disabled(name.clone(), BranchDisableScope::BranchAll);
        }
    }
    occupancy
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assign_control_with_saileach(
    assignment: &mut BaseAssignment,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    candidate_requirements: &[crate::layout::ControlCandidateRequirement],
    excluded_control: &HashSet<String>,
    saileach_best_office_pct: Option<f64>,
    saileach_required: bool,
    eligibility: Option<&(dyn Fn(&[String]) -> bool + Sync)>,
    used: &mut HashSet<String>,
) -> Result<()> {
    let mut occupancy = occupancy_from_legacy_control_used(assignment, used);
    assign_control_with_saileach_occupancy(
        assignment,
        pool,
        table,
        layout,
        options,
        candidate_requirements,
        excluded_control,
        saileach_best_office_pct,
        saileach_required,
        eligibility,
        &mut occupancy,
    )?;
    occupancy.sync_legacy_used(Some(FacilityKind::ControlCenter), used);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_control_with_saileach_occupancy(
    assignment: &mut BaseAssignment,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    candidate_requirements: &[crate::layout::ControlCandidateRequirement],
    excluded_control: &HashSet<String>,
    saileach_best_office_pct: Option<f64>,
    saileach_required: bool,
    eligibility: Option<&(dyn Fn(&[String]) -> bool + Sync)>,
    occupancy: &mut OccupancyState,
) -> Result<()> {
    let result = assign_control_room_with_occupancy(
        assignment,
        pool,
        table,
        layout,
        options,
        candidate_requirements,
        None,
        Some(excluded_control),
        saileach_best_office_pct,
        saileach_required,
        eligibility,
        occupancy,
    );
    match result {
        Ok(true) => Ok(()),
        Ok(false) => {
            assignment
                .construction_warnings
                .push("control: no legal fill combo".into());
            Ok(())
        }
        Err(Error::NoCandidate(message)) => {
            assignment.construction_warnings.push(message);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assign_control_matching_dynamic_set_with_saileach_occupancy(
    assignment: &mut BaseAssignment,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    candidate_requirements: &[crate::layout::ControlCandidateRequirement],
    required_all: &HashSet<String>,
    dynamic_excluded: &HashSet<String>,
    excluded_control: &HashSet<String>,
    saileach_best_office_pct: Option<f64>,
    saileach_required: bool,
    eligibility: Option<&(dyn Fn(&[String]) -> bool + Sync)>,
    occupancy: &mut OccupancyState,
) -> Result<bool> {
    let excluded: HashSet<_> = dynamic_excluded.union(excluded_control).cloned().collect();
    assign_control_room_with_occupancy(
        assignment,
        pool,
        table,
        layout,
        options,
        candidate_requirements,
        Some(required_all),
        Some(&excluded),
        saileach_best_office_pct,
        saileach_required,
        eligibility,
        occupancy,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_control_room_with_occupancy(
    assignment: &mut BaseAssignment,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &AssignBaseOptions,
    candidate_requirements: &[crate::layout::ControlCandidateRequirement],
    required_all: Option<&HashSet<String>>,
    excluded: Option<&HashSet<String>>,
    saileach_best_office_pct: Option<f64>,
    saileach_required: bool,
    eligibility: Option<&(dyn Fn(&[String]) -> bool + Sync)>,
    occupancy: &mut OccupancyState,
) -> Result<bool> {
    const MAX_CONTROL: usize = 5;
    let observe_control =
        std::env::var_os("ARKNIGHTS_INFRA_OBSERVE_CONTROL").is_some_and(|value| value == "1");
    macro_rules! observe {
        ($($arg:tt)*) => {
            if observe_control {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "[INFRA-CONTROL-OBSERVE] {}",
                    format_args!($($arg)*)
                );
            }
        };
    }
    let pinned: HashSet<String> = assignment
        .control_operators()
        .into_iter()
        .map(|o| o.name)
        .collect();
    if pinned.len() >= MAX_CONTROL {
        let operators = assignment
            .control_operators()
            .into_iter()
            .map(|operator| {
                pool.entry(&operator.name)
                    .map(|entry| entry.to_control_operator())
                    .ok_or_else(|| {
                        Error::msg(format!(
                            "control: pinned operator {} is absent from pool",
                            operator.name
                        ))
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let mood_model = resolve_mood_model(options.mood_model.as_deref())?;
        let control_operators = operators
            .iter()
            .map(|operator| (operator.name.clone(), operator.elite))
            .collect::<Vec<_>>();
        if mood_model.control_global_recovery_has_conflict(&control_operators) {
            return Err(Error::msg(
                "control: pinned operators contain conflicting global recovery owners",
            ));
        }
        if solve_control(&ControlRoomInput::with_operators(operators.clone()), table)
            .effect_ledger
            .has_conflicting_effect_sources()
        {
            return Err(Error::msg(
                "control: pinned operators contain conflicting EffectKey sources",
            ));
        }
        let names: Vec<_> = pinned.iter().cloned().collect();
        let accepted = pinned.len() == MAX_CONTROL
            && required_all.is_none_or(|required| required.is_subset(&pinned))
            && candidate_requirements.iter().all(|group| {
                pinned
                    .iter()
                    .filter(|name| group.candidates.contains(name))
                    .count()
                    >= usize::from(group.min_count)
            })
            && excluded.is_none_or(|excluded| pinned.is_disjoint(excluded))
            && eligibility.is_none_or(|accept| accept(&names));
        if observe_control {
            let pinned_log: std::collections::BTreeSet<_> = pinned.iter().collect();
            let required_log: Option<std::collections::BTreeSet<_>> =
                required_all.map(|names| names.iter().collect());
            let excluded_log: Option<std::collections::BTreeSet<_>> =
                excluded.map(|names| names.iter().collect());
            observe!(
                "control_fill fixed_prefix={pinned_log:?} required_all={required_log:?} requirements={candidate_requirements:?} excluded={excluded_log:?} accepted={accepted}"
            );
        }
        return Ok(accepted);
    }
    if pool.entries.is_empty() {
        let accepted = required_all.is_none_or(HashSet::is_empty)
            && candidate_requirements
                .iter()
                .all(|group| group.min_count == 0);
        if observe_control {
            let required_log: Option<std::collections::BTreeSet<_>> =
                required_all.map(|names| names.iter().collect());
            observe!(
                "control_fill empty_pool required_all={required_log:?} requirements={candidate_requirements:?} accepted={accepted}"
            );
        }
        return Ok(accepted);
    }
    let requirements: Vec<(HashSet<String>, u8)> = candidate_requirements
        .iter()
        .map(|requirement| {
            (
                requirement.candidates.iter().cloned().collect(),
                requirement.min_count,
            )
        })
        .collect();
    let mut must_include = pinned.clone();
    if let Some(required_all) = required_all {
        must_include.extend(required_all.iter().cloned());
    }
    let effective_mood = options.effective_mood()?;
    let control_opts = ControlSearchOptions {
        max_operators: 5,
        top_k: options.top_k,
        mood: effective_mood,
        layout: layout.clone(),
        matatabi_consumer_active: assignment_has_matatabi_consumer(assignment),
        must_include: must_include.clone(),
        candidate_requirements: requirements,
        fill_policy: ControlFillPolicy::LayeredFill,
        saileach_best_office_pct,
        saileach_required,
        mood_model: options.mood_model.clone(),
        cancel: options.cancel.clone(),
        ..ControlSearchOptions::default()
    };

    let base_pool =
        if options.skip_standalone_control || !pinned.is_empty() || required_all.is_some() {
            pool.clone()
        } else {
            let preferred =
                try_filter_standalone(pool, crate::layout::FacilityKind::ControlCenter, 1);
            if preferred.entries.len() >= MAX_CONTROL {
                preferred
            } else {
                pool.clone()
            }
        };
    let empty_excluded = HashSet::new();
    let mut query = occupancy.query_for_room(Some(FacilityKind::ControlCenter));
    query.allow_names(pinned.iter().cloned());
    let filtered_pool = filter_control_pool_for_fill(
        &base_pool,
        table,
        &query,
        &pinned,
        &must_include,
        excluded.unwrap_or(&empty_excluded),
    )?;
    if observe_control {
        let mut pins_log: Vec<_> = pinned.iter().cloned().collect();
        pins_log.sort();
        let mut must_include_log: Vec<_> = must_include.iter().cloned().collect();
        must_include_log.sort();
        let mut excluded_log: Vec<_> = excluded
            .unwrap_or(&empty_excluded)
            .iter()
            .cloned()
            .collect();
        excluded_log.sort();
        let required_log: Option<std::collections::BTreeSet<_>> =
            required_all.map(|names| names.iter().collect());
        let identities: Vec<_> = filtered_pool
            .entries
            .iter()
            .map(|entry| &entry.name)
            .collect();
        observe!("control_fill pins={pins_log:?} must_include={must_include_log:?} required_all={required_log:?} excluded={excluded_log:?} requirements={:?} filtered_candidates={identities:?}",
            candidate_requirements
                .iter()
                .map(|group| (&group.candidates, group.min_count))
                .collect::<Vec<_>>());
    }

    let mode_eligibility = |names: &[String]| eligibility.is_none_or(|accept| accept(names));
    let combos = search_control_combos_with_eligibility(
        &filtered_pool,
        table,
        &control_opts,
        Some(&mode_eligibility),
    )?;
    let Some(hit) = pick_control_extending_pins(combos, &must_include, &query, &|h| &h.names)
    else {
        observe!("control_fill no_hit_after_policy");
        if options.auto_rotation {
            // 候选耗尽允许留下缺位；既有钉选或必需角色仍不能静默放行。
            return Ok(pinned.is_empty()
                && required_all.is_none_or(HashSet::is_empty)
                && candidate_requirements
                    .iter()
                    .all(|group| group.min_count == 0));
        }
        if required_all.is_some() {
            return Ok(false);
        }
        return Err(Error::no_candidate(
            format!(
                "control: NO_CANDIDATE_UNDER_POLICY LayeredFill; no combo extending pins after pool filter; pinned={:?} must_include={:?} pool={} filtered={} requirements={:?}",
                pinned,
                must_include,
                pool.entries.len(),
                filtered_pool.entries.len(),
                candidate_requirements.iter().map(|group| (&group.candidates, group.min_count)).collect::<Vec<_>>(),
            ),
        ));
    };
    let skillless_fallback_names: Vec<String> = hit
        .names
        .iter()
        .filter(|name| {
            !pinned.contains(*name)
                && pool
                    .entry(name.as_str())
                    .is_some_and(|entry| entry.buff_ids.is_empty())
        })
        .cloned()
        .collect();
    assignment
        .note_facts
        .control_skillless_fallback_names
        .clear();
    let control_id = RoomId::from("control");
    commit_control_combo_with_occupancy(
        assignment,
        &control_id,
        &hit.names,
        |name| {
            pool.entry(name)
                .map(|e| AssignedOperator::from_progress(name, e.progress))
                .unwrap_or_else(|| AssignedOperator::new(name, 0))
        },
        occupancy,
        &pinned,
    )?;
    observe!("control_fill trial_assignment={:?}", hit.names);
    assignment.note_facts.control_skillless_fallback_names = skillless_fallback_names;
    Ok(true)
}

fn filter_control_pool_for_fill(
    pool: &ControlPool,
    table: &SkillTable,
    query: &OccupancyQuery<'_>,
    pinned: &HashSet<String>,
    admitted: &HashSet<String>,
    excluded: &HashSet<String>,
) -> Result<ControlPool> {
    let mut excluded_rule_buffs: Option<HashSet<&str>> = None;
    let mut entries = Vec::with_capacity(pool.entries.len());
    for e in &pool.entries {
        let excluded_set = match &excluded_rule_buffs {
            Some(set) => set,
            None => {
                let catalog = crate::response_dependency::producer_rule_catalog(table)?;
                excluded_rule_buffs.insert(
                    catalog
                        .rules
                        .iter()
                        .filter(|rule| {
                            rule.admission
                                == crate::response_dependency::ProducerAdmission::ExcludedAutomatic
                        })
                        .map(|rule| rule.source_buff_id.as_str())
                        .collect(),
                )
            }
        };
        let is_auto_excluded = !e.buff_ids.is_empty()
            && (e
                .buff_ids
                .iter()
                .any(|bid| excluded_set.contains(bid.as_str()))
                || crate::response_dependency::control_buffs_have_karlan_precision(
                    table,
                    e.buff_ids.iter().map(String::as_str),
                ));
        if !query.is_blocked(&e.name)
            && (pinned.contains(&e.name)
                || (!excluded.contains(&e.name)
                    && (admitted.contains(&e.name) || !is_auto_excluded)))
        {
            entries.push(e.clone());
        }
    }
    Ok(ControlPool {
        entries,
        skipped: pool.skipped.clone(),
    })
}

/// Pick a hit that keeps every existing pin and uses no occupied optional member.
fn pick_control_extending_pins<T: Clone>(
    hits: impl IntoIterator<Item = T>,
    required_names: &HashSet<String>,
    query: &OccupancyQuery<'_>,
    names_of: &impl Fn(&T) -> &[String],
) -> Option<T> {
    hits.into_iter().find(|h| {
        let names = names_of(h);
        required_names.iter().all(|p| names.contains(p))
            && names.iter().all(|n| !query.is_blocked(n))
    })
}

fn commit_control_combo_with_occupancy(
    assignment: &mut BaseAssignment,
    room_id: &RoomId,
    names: &[String],
    operator_of: impl Fn(&str) -> AssignedOperator,
    occupancy: &mut OccupancyState,
    pinned: &HashSet<String>,
) -> Result<()> {
    let mut unique = HashSet::new();
    for name in names {
        if !unique.insert(name)
            || (!pinned.contains(name)
                && occupancy.is_blocked(name, Some(FacilityKind::ControlCenter), false))
        {
            return Err(Error::msg(format!("control duplicate {name}")));
        }
    }
    let ops = names.iter().map(|name| operator_of(name)).collect();
    assignment.set_room(room_id.clone(), ops);
    for name in names {
        let already_seated_here = occupancy
            .seat_of(name)
            .is_some_and(|seat| &seat.room_id == room_id);
        if !already_seated_here {
            occupancy.mark_seat(
                name.clone(),
                room_id.clone(),
                FacilityKind::ControlCenter,
                SeatOrigin::PipelineFill,
            );
        }
    }
    Ok(())
}
