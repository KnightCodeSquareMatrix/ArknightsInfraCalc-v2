use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId};
use crate::layout::orchestrate::{
    apply_system_anchors_with_origin, AssignmentPlan, DeferredControlClaim,
};
use crate::layout::SeatOrigin;
use crate::pool::ControlPool;
use crate::scoring::ScoringPolicyId;

use super::super::control_fill::assign_control_matching_dynamic_set_with_saileach_occupancy;
use super::super::run::AssignmentRun;

const MONHUN_CONTROL_PAIR: [&str; 2] = ["火龙S黑角", "麒麟R夜刀"];
const MATATABI_CONSUMER_NAME: &str = "泰拉大陆调查团";
const MONHUN_CONTROL_SYSTEM_IDS: [&str; 2] =
    ["snhunt_monhun_control", "snhunt_monhun_control_factory"];
const MONHUN_PAIR_SYSTEM_ID: &str = "snhunt_monhun_control_pair";

pub(super) fn activate_deferred_monster_provider(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
) -> Result<()> {
    let Some(claim) = plan
        .deferred_control_claims
        .iter()
        .find(|claim| MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()))
    else {
        return Ok(());
    };
    let required_control_slots = claim
        .anchors
        .iter()
        .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
        .count();
    if required_control_slots != MONHUN_CONTROL_PAIR.len()
        || run.state.assignment.control_operators().len() + required_control_slots > 5
    {
        return Ok(());
    }

    if let Some(mut trial) = run.try_candidate(|trial| {
        match apply_system_anchors_with_origin(
            trial.blueprint,
            trial.operbox,
            &claim.anchors,
            &mut trial.state.assignment,
            &mut trial.state.occupancy,
            SeatOrigin::DeferredAnchor,
            true,
        ) {
            Ok(()) => Ok(true),
            Err(Error::ScheduleQuality(_)) => Ok(false),
            Err(error) => Err(error),
        }
    })? {
        trial.state.deferred_monster_provider_active = true;
        trial.mark_production_dirty();
        *run = trial;
    }
    Ok(())
}

fn monster_pair_claim(claim: &DeferredControlClaim) -> DeferredControlClaim {
    let mut pair = claim.clone();
    pair.system_id = MONHUN_PAIR_SYSTEM_ID.to_string();
    pair.priority = pair.priority.saturating_sub(1);
    pair.anchors
        .retain(|anchor| anchor.facility == FacilityKind::ControlCenter);
    pair.search_anchors.clear();
    pair
}

impl AssignmentRun<'_> {
    pub(in crate::layout::assign) fn downgrade_unconsumed_monster_claim(&mut self) {
        if assignment_has_matatabi_consumption(self.blueprint, &self.state.assignment) {
            return;
        }
        if let Some(claim) = self.state.resolved_deferred_control_claim.as_ref() {
            if MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()) {
                self.state.resolved_deferred_control_claim = Some(monster_pair_claim(claim));
            }
        }
    }
}

fn assignment_has_matatabi_consumption(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
) -> bool {
    assignment
        .rooms_of_kind(blueprint, FacilityKind::TradePost)
        .any(|room| {
            room.operators
                .iter()
                .any(|operator| operator.name == MATATABI_CONSUMER_NAME)
        })
        || assignment
            .rooms_of_kind(blueprint, FacilityKind::Factory)
            .any(|room| {
                room.operators
                    .iter()
                    .any(|operator| operator.name == MATATABI_CONSUMER_NAME && operator.level >= 30)
            })
}

pub(super) fn preserves_deferred_monster_consumption(
    run: &AssignmentRun<'_>,
    candidate: &BaseAssignment,
) -> bool {
    let resolved_three = run
        .state
        .resolved_deferred_control_claim
        .as_ref()
        .is_some_and(|claim| MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()));
    !resolved_three || assignment_has_matatabi_consumption(run.blueprint, candidate)
}

fn try_commit_deferred_control_claim(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
    claim: Option<&DeferredControlClaim>,
) -> Result<bool> {
    let mut trial = run.clone();
    let (mut required, excluded) = run
        .state
        .peak_control_dynamic_set
        .clone()
        .unwrap_or_default();
    let mut protected = run.control_prefix_names.clone();
    protected.extend(required.iter().cloned());
    if let Some(claim) = claim {
        let mut claimed = Vec::new();
        for anchor in claim
            .anchors
            .iter()
            .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
        {
            if let Some(progress) = run.operbox.progress_of(&anchor.operator) {
                claimed.push(
                    crate::layout::AssignedOperator::from_progress(&anchor.operator, progress)
                        .with_work_mood(anchor.work_mood),
                );
            }
        }
        let claimed_names: HashSet<_> = claimed
            .iter()
            .map(|operator| operator.name.clone())
            .collect();
        required.extend(claimed_names.iter().cloned());
        let mut control = trial.state.assignment.control_operators();
        for operator in claimed {
            if !control
                .iter()
                .any(|existing| existing.name == operator.name)
            {
                control.push(operator);
            }
        }
        let effective_mood = run.options.effective_mood()?;
        let result = crate::control::solve_control(
            &crate::control::ControlRoomInput {
                operators: control
                    .iter()
                    .map(|operator| crate::control::ControlOperator {
                        name: operator.name.clone(),
                        elite: operator.elite,
                        buff_ids: run
                            .instances
                            .resolve_control_buff_ids(&operator.name, operator.tier()),
                        tags: run.instances.tags_for(&operator.name, operator.tier()),
                    })
                    .collect(),
                mood: effective_mood,
                layout: trial.resolve_snapshot(true)?,
            },
            run.table,
        );
        let claimed_keys: HashSet<_> = result
            .effect_ledger
            .records()
            .iter()
            .filter(|record| claimed_names.contains(&record.source_operator))
            .map(|record| record.key)
            .collect();
        let released: HashSet<_> = result
            .effect_ledger
            .records()
            .iter()
            .filter(|record| {
                claimed_keys.contains(&record.key)
                    && !claimed_names.contains(&record.source_operator)
                    && !protected.contains(&record.source_operator)
            })
            .map(|record| record.source_operator.clone())
            .collect();
        let control_room_id = RoomId::from("control");
        trial
            .state
            .assignment
            .remove_operators_where(|room_id, operator| {
                room_id == &control_room_id && released.contains(&operator.name)
            });
        for name in &released {
            trial
                .state
                .occupancy
                .revoke_seat_in_room(name, &control_room_id);
        }
        // Control members enter through the common search as required sources;
        // appending them after ordinary fill would bypass EffectKey admission.
        let non_control_anchors: Vec<_> = claim
            .anchors
            .iter()
            .filter(|anchor| anchor.facility != FacilityKind::ControlCenter)
            .cloned()
            .collect();
        match apply_system_anchors_with_origin(
            run.blueprint,
            run.operbox,
            &non_control_anchors,
            &mut trial.state.assignment,
            &mut trial.state.occupancy,
            SeatOrigin::DeferredAnchor,
            true,
        ) {
            Ok(()) => {}
            Err(Error::ScheduleQuality(_)) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    let effective_mood = run.options.effective_mood()?;
    let producer_layout = crate::layout::resolve_control_input_layout(
        run.blueprint,
        &trial.state.assignment,
        run.instances,
        run.table,
        effective_mood,
    )?;
    let saileach_required = required.contains("琴柳")
        || trial
            .state
            .assignment
            .control_operators()
            .iter()
            .any(|operator| operator.name == "琴柳")
        || plan
            .control_candidate_requirements
            .iter()
            .any(|requirement| {
                requirement.min_count > 0
                    && requirement.candidates.len() == 1
                    && requirement.candidates.iter().any(|name| name == "琴柳")
            });
    if !assign_control_matching_dynamic_set_with_saileach_occupancy(
        &mut trial.state.assignment,
        control_pool,
        run.table,
        &producer_layout,
        run.options,
        &plan.control_candidate_requirements,
        &required,
        &excluded,
        control_exclusions,
        run.state.peak_control_saileach_best_office_pct,
        saileach_required,
        None,
        &mut trial.state.occupancy,
    )? {
        return Ok(false);
    }
    let control = trial.state.assignment.control_operators();
    let capacity = run
        .blueprint
        .rooms
        .iter()
        .find(|room| room.kind == FacilityKind::ControlCenter)
        .map(|room| room.operator_capacity())
        .unwrap_or(0);
    if control.len() != capacity {
        return Ok(false);
    }
    trial.state.resolved_deferred_control_claim = claim.cloned();
    trial.mark_production_dirty();
    *run = trial;
    Ok(true)
}

pub(super) fn finalize_deferred_monster_claim(
    run: &mut AssignmentRun<'_>,
    plan: &AssignmentPlan,
    control_pool: &ControlPool,
    control_exclusions: &HashSet<String>,
) -> Result<()> {
    if !run.state.deferred_monster_provider_active {
        return Ok(());
    }
    let Some(monster) = plan
        .deferred_control_claims
        .iter()
        .find(|claim| MONHUN_CONTROL_SYSTEM_IDS.contains(&claim.system_id.as_str()))
    else {
        return Ok(());
    };
    if assignment_has_matatabi_consumption(run.blueprint, &run.state.assignment) {
        run.state.resolved_deferred_control_claim = Some(monster.clone());
        return Ok(());
    }

    let control_room_id = RoomId::from("control");
    run.state
        .assignment
        .remove_operators_where(|room_id, operator| {
            room_id == &control_room_id && MONHUN_CONTROL_PAIR.contains(&operator.name.as_str())
        });
    for name in MONHUN_CONTROL_PAIR {
        run.state
            .occupancy
            .revoke_seat_in_room(name, &control_room_id);
    }
    run.mark_production_dirty();

    let fallback = plan
        .deferred_control_claims
        .iter()
        .find(|claim| claim.system_id != monster.system_id);
    if let Some(fallback) = fallback {
        if try_commit_deferred_control_claim(
            run,
            plan,
            control_pool,
            control_exclusions,
            Some(fallback),
        )? {
            return Ok(());
        }
    }

    if try_commit_deferred_control_claim(run, plan, control_pool, control_exclusions, None)? {
        let control = run.state.assignment.control_operators();
        let pair_is_selected = MONHUN_CONTROL_PAIR
            .iter()
            .all(|name| control.iter().any(|operator| operator.name == *name));
        if pair_is_selected {
            run.state.resolved_deferred_control_claim = Some(monster_pair_claim(monster));
        }
        return Ok(());
    }

    if !try_commit_deferred_control_claim(
        run,
        plan,
        control_pool,
        control_exclusions,
        Some(&monster_pair_claim(monster)),
    )? {
        run.state
            .assignment
            .construction_warnings
            .push("control: no legal fill after deferred monster withdrawal".into());
    }
    Ok(())
}

pub(super) fn producer_pruning_enabled(requested: bool, policy: ScoringPolicyId) -> bool {
    requested && policy == ScoringPolicyId::ControlInjectRawSumV0
}
