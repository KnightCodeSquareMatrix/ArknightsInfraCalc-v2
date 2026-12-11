use std::collections::HashSet;

use crate::error::Result;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::FacilityKind;
use crate::layout::shift::AssignShiftMode;

use super::super::plan::{
    ActivatedSystem, ActiveDependency, ContinuousRole, ControlCandidateRequirement,
    DeferredControlClaim, ResolvedRoleReserve, SearchRoleAnchor, SelectedRuleAlternative,
    ShiftBind, SlotFill, SystemAnchor, SystemConstraint,
};
use super::gates::{control_prefix_is_legal, dynamic_gates_match, static_gates_match, GateReserve};
use super::placement::{admit_roles, RolePlacementState, SelectedRoles};
use super::schema::{
    ActiveDependencySpec, AlternativeSpec, CompiledRules, CompiledSearchSlot, ConditionalPackSpec,
    GateSpec, RelationSpec, RoleSpec, RuleCatalog, RuleCompileContext, RuleSpec,
};

#[allow(clippy::too_many_arguments)]
pub(in crate::layout::orchestrate) fn compile_rules(
    catalog: &RuleCatalog,
    ctx: &RuleCompileContext<'_>,
    seed: &BaseAssignment,
    inherited_excluded: &HashSet<String>,
    inherited_exclusive_groups: &HashSet<String>,
    externally_skipped: &HashSet<String>,
    disabled_conditional_packs: &HashSet<String>,
    priority_range: std::ops::RangeInclusive<i32>,
) -> Result<CompiledRules> {
    let rules: Vec<_> = catalog.rules.iter().collect();
    compile_rule_specs(
        &rules,
        &catalog.rules,
        ctx,
        seed,
        inherited_excluded,
        inherited_exclusive_groups,
        externally_skipped,
        disabled_conditional_packs,
        priority_range,
    )
}

fn claim_control_pins_sustain(
    anchors: &[SystemAnchor],
    hours: f64,
    ctx: &RuleCompileContext<'_>,
    assignment: &BaseAssignment,
) -> Result<bool> {
    let pinned: Vec<(String, u8)> = anchors
        .iter()
        .filter(|anchor| anchor.facility == FacilityKind::ControlCenter)
        .map(|anchor| (anchor.operator.clone(), anchor.elite))
        .collect();
    if pinned.is_empty() {
        return Ok(true);
    }
    let model = crate::mood::resolve_mood_model(ctx.mood_model)?;
    let human_fireworks = crate::mood::try_resolve_mood_fireworks(
        model,
        ctx.blueprint,
        assignment,
        ctx.instances,
        ctx.table,
    )?;
    for (name, elite) in &pinned {
        let inputs = crate::mood::DrainInputs {
            name,
            elite: *elite,
            facility: FacilityKind::ControlCenter,
            room_ops: &pinned,
            full_control: true,
            control_ops: &pinned,
            recipe: None,
        };
        let x = crate::mood::try_operator_net_drain_with_context(
            model,
            &inputs,
            false,
            Some(human_fireworks),
        )?;
        if !crate::mood::try_fits_work_budget(model, model.mood_cap, x, hours)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) struct AdmittedCandidate {
    pub assignment: BaseAssignment,
    pub anchors: Vec<SystemAnchor>,
    pub constraints: Vec<SystemConstraint>,
    pub selected_roles: SelectedRoles,
    pub dependencies: Vec<ActiveDependency>,
    pub conditional_pack_id: Option<String>,
    pub reserves: Vec<GateReserve>,
    pub search_slots: Vec<CompiledSearchSlot>,
    pub control_reservations: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_admit_rule<'a>(
    rule: &'a RuleSpec,
    ctx: &RuleCompileContext<'_>,
    seed: &BaseAssignment,
    used: &HashSet<String>,
    excluded: &HashSet<String>,
    existing_constraints: &[SystemConstraint],
    _existing_anchors: &[SystemAnchor],
    _existing_dependencies: &[ActiveDependency],
    initial_control_reservations: usize,
    disabled_conditional_packs: &HashSet<String>,
) -> Result<Option<(&'a AlternativeSpec, AdmittedCandidate)>> {
    try_admit_rule_with_skipped(
        rule,
        ctx,
        seed,
        used,
        excluded,
        existing_constraints,
        _existing_anchors,
        _existing_dependencies,
        initial_control_reservations,
        disabled_conditional_packs,
        &HashSet::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn try_admit_rule_with_skipped<'a>(
    rule: &'a RuleSpec,
    ctx: &RuleCompileContext<'_>,
    seed: &BaseAssignment,
    used: &HashSet<String>,
    excluded: &HashSet<String>,
    existing_constraints: &[SystemConstraint],
    _existing_anchors: &[SystemAnchor],
    _existing_dependencies: &[ActiveDependency],
    initial_control_reservations: usize,
    disabled_conditional_packs: &HashSet<String>,
    externally_skipped: &HashSet<String>,
) -> Result<Option<(&'a AlternativeSpec, AdmittedCandidate)>> {
    let mut alternatives: Vec<_> = rule.alternatives.iter().collect();
    if let Some(preferred) = ctx.preferences.get(&rule.id) {
        alternatives.sort_by_key(|alternative| (alternative.id != *preferred,));
    }

    for alternative in alternatives {
        ctx.cancel.check()?;
        if alternative.explicit_only && ctx.preferences.get(&rule.id) != Some(&alternative.id) {
            continue;
        }
        if !static_gates_match(&alternative.gates, ctx, excluded) {
            continue;
        }
        if alternative
            .exclude_operators
            .iter()
            .any(|name| used.contains(name))
        {
            continue;
        }
        let mut variants: Vec<(
            Vec<RoleSpec>,
            Vec<RelationSpec>,
            Option<(&str, &[GateSpec])>,
        )> = alternative
            .conditional_packs
            .iter()
            .filter(|pack| {
                !disabled_conditional_packs.contains(&format!("{}:{}", rule.id, pack.id))
            })
            .filter(|pack| static_gates_match(&pack.gates, ctx, excluded))
            .map(|pack| {
                (
                    roles_with_conditional_pack(&alternative.roles, pack),
                    alternative
                        .relations
                        .iter()
                        .chain(&pack.relations)
                        .cloned()
                        .collect(),
                    Some((pack.id.as_str(), pack.gates.as_slice())),
                )
            })
            .collect();
        variants.push((
            alternative.roles.clone(),
            alternative.relations.clone(),
            None,
        ));
        let mut placed = None;
        for (candidate_roles, candidate_relations, conditional_pack) in variants {
            ctx.cancel.check()?;
            let mut candidate_used = used.clone();
            candidate_used.extend(excluded.iter().cloned());
            let candidate_constraints = compile_relations(&candidate_relations);
            let Some(placement) = admit_roles(
                &rule.id,
                &candidate_roles,
                ctx,
                existing_constraints,
                &candidate_constraints,
                seed.clone(),
                candidate_used,
                initial_control_reservations,
            )?
            else {
                continue;
            };
            let RolePlacementState {
                assignment: candidate_assignment,
                used: candidate_used,
                anchors: candidate_anchors,
                selected_roles,
                search_slots,
                control_reservations,
                ..
            } = placement;
            if alternative.require_factory_capacity
                && candidate_anchors
                    .iter()
                    .filter(|anchor| anchor.facility == FacilityKind::Factory)
                    .filter_map(|anchor| anchor.room_id.as_ref())
                    .any(|room_id| {
                        ctx.blueprint.room(room_id).is_none_or(|room| {
                            candidate_assignment.operators_in(room_id).len()
                                != room.operator_capacity()
                        })
                    })
            {
                continue;
            }
            if rule.peak_only {
                if let Some(hours) = ctx.sustain_hours {
                    if !claim_control_pins_sustain(
                        &candidate_anchors,
                        hours,
                        ctx,
                        &candidate_assignment,
                    )? {
                        continue;
                    }
                }
            }
            let mut candidate_reserves = Vec::new();
            if let Some((_, gates)) = conditional_pack {
                let Some(reserves) = dynamic_gates_match(
                    gates,
                    ctx,
                    &candidate_assignment,
                    &candidate_used,
                    &candidate_anchors,
                    externally_skipped,
                )?
                else {
                    continue;
                };
                candidate_reserves.extend(reserves);
            }
            let Some(reserves) = dynamic_gates_match(
                &alternative.gates,
                ctx,
                &candidate_assignment,
                &candidate_used,
                &candidate_anchors,
                externally_skipped,
            )?
            else {
                continue;
            };
            candidate_reserves.extend(reserves);
            if !control_prefix_is_legal(ctx, &candidate_assignment)? {
                continue;
            }
            placed = Some((
                candidate_assignment,
                candidate_anchors,
                candidate_constraints,
                selected_roles,
                conditional_pack.map(|(id, _)| id.to_string()),
                candidate_reserves,
                search_slots,
                control_reservations,
            ));
            break;
        }
        let Some((
            candidate_assignment,
            candidate_anchors,
            candidate_constraints,
            selected_roles,
            conditional_pack_id,
            candidate_reserves,
            search_slots,
            control_reservations,
        )) = placed
        else {
            continue;
        };

        let candidate_dependencies =
            compile_active_dependencies(&alternative.active_dependencies, &selected_roles);
        return Ok(Some((
            alternative,
            AdmittedCandidate {
                assignment: candidate_assignment,
                anchors: candidate_anchors,
                constraints: candidate_constraints,
                selected_roles,
                dependencies: candidate_dependencies,
                conditional_pack_id,
                reserves: candidate_reserves,
                search_slots,
                control_reservations,
            },
        )));
    }
    Ok(None)
}

fn build_deferred_claim(
    rule: &RuleSpec,
    alternative: &AlternativeSpec,
    anchors: Vec<SystemAnchor>,
    search_slots: Vec<CompiledSearchSlot>,
) -> DeferredControlClaim {
    let search_anchors = search_slots
        .into_iter()
        .filter(|slot| slot.facility != FacilityKind::ControlCenter)
        .map(|slot| SearchRoleAnchor {
            system_id: rule.id.clone(),
            tier: rule.tier,
            facility: slot.facility,
            room_id: slot.room_id,
            candidates: slot.candidates,
            required_count: slot.required_count,
        })
        .collect();
    DeferredControlClaim {
        system_id: rule.id.clone(),
        priority: rule.priority,
        tier: rule.tier,
        exclusive_group: rule.exclusive_group.clone(),
        bind_all: alternative.bind_all,
        on_shifts: alternative.on_shifts,
        off_shifts: alternative.off_shifts,
        anchors,
        search_anchors,
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::layout::orchestrate) fn compile_rule_specs(
    rule_specs: &[&RuleSpec],
    all_rules: &[RuleSpec],
    ctx: &RuleCompileContext<'_>,
    seed: &BaseAssignment,
    inherited_excluded: &HashSet<String>,
    inherited_exclusive_groups: &HashSet<String>,
    externally_skipped: &HashSet<String>,
    disabled_conditional_packs: &HashSet<String>,
    priority_range: std::ops::RangeInclusive<i32>,
) -> Result<CompiledRules> {
    let mut rules: Vec<_> = rule_specs.to_vec();
    rules.sort_by_key(|rule| std::cmp::Reverse(rule.priority));

    let mut out = CompiledRules {
        activated: Vec::new(),
        selected: Vec::new(),
        anchors: Vec::new(),
        constraints: Vec::new(),
        excluded_operators: Vec::new(),
        inactive_control_exclusions: Vec::new(),
        shift_binds: Vec::new(),
        active_dependencies: Vec::new(),
        continuous_roles: Vec::new(),
        rotation_reserves: Vec::new(),
        control_candidate_requirements: Vec::new(),
        search_anchors: Vec::new(),
        deferred_control_claims: Vec::new(),
        skip_rule_ids: HashSet::new(),
        claimed_exclusive_groups: inherited_exclusive_groups.clone(),
        control_reservations: 0,
        scratch: seed.clone(),
    };
    // Keep actual placements separate from inherited exclusions. An alternative may repeat an
    // already inherited exclusion, but neither its roles nor later alternatives may select an
    // excluded operator.
    let mut used = seed.operator_names();
    let mut excluded = inherited_excluded.clone();
    let mut skipped = externally_skipped.clone();

    if ctx.mode != AssignShiftMode::Peak {
        return Ok(out);
    }

    for rule in rules {
        ctx.cancel.check()?;
        if rule.peak_only && seed.auto_rotation {
            continue;
        }
        if !priority_range.contains(&rule.priority) {
            continue;
        }
        if skipped.contains(&rule.id) {
            continue;
        }
        if rule
            .exclusive_group
            .as_ref()
            .is_some_and(|group| out.claimed_exclusive_groups.contains(group))
        {
            continue;
        }
        if let Some((alternative, admitted)) = try_admit_rule_with_skipped(
            rule,
            ctx,
            &out.scratch,
            &used,
            &excluded,
            &out.constraints,
            &out.anchors,
            &out.active_dependencies,
            out.control_reservations,
            disabled_conditional_packs,
            &skipped,
        )? {
            if rule.deferred {
                let primary_claim = build_deferred_claim(
                    rule,
                    alternative,
                    admitted.anchors,
                    admitted.search_slots,
                );
                out.deferred_control_claims.push(primary_claim);
                if let Some(fallback_id) = rule.deferred_fallback_rule_id.as_deref() {
                    if !skipped.contains(fallback_id) {
                        if let Some(fallback_rule) = all_rules
                            .iter()
                            .find(|candidate| candidate.id == fallback_id)
                        {
                            if !(fallback_rule.peak_only && seed.auto_rotation) {
                                if let Some((fallback_alt, fallback_admitted)) =
                                    try_admit_rule_with_skipped(
                                        fallback_rule,
                                        ctx,
                                        &out.scratch,
                                        &used,
                                        &excluded,
                                        &out.constraints,
                                        &out.anchors,
                                        &out.active_dependencies,
                                        out.control_reservations,
                                        disabled_conditional_packs,
                                        &skipped,
                                    )?
                                {
                                    out.deferred_control_claims.push(build_deferred_claim(
                                        fallback_rule,
                                        fallback_alt,
                                        fallback_admitted.anchors,
                                        fallback_admitted.search_slots,
                                    ));
                                }
                            }
                        }
                    }
                }
                out.scratch = admitted.assignment;
                used = out.scratch.operator_names();
                out.control_reservations = admitted.control_reservations;
                if let Some(group) = &rule.exclusive_group {
                    out.claimed_exclusive_groups.insert(group.clone());
                }
                for id in &rule.skip_rule_ids {
                    skipped.insert(id.clone());
                    out.skip_rule_ids.insert(id.clone());
                }
            } else {
                AdmittedRule(admitted).commit(
                    rule,
                    alternative,
                    &mut out,
                    &mut used,
                    &mut excluded,
                    &mut skipped,
                );
            }
        } else {
            out.inactive_control_exclusions.extend(
                rule.alternatives.iter().flat_map(|alternative| {
                    alternative.exclude_control_when_inactive.iter().cloned()
                }),
            );
        }
    }

    Ok(out)
}

/// A fully admitted alternative. Dropping a trial leaves the compiled Plan untouched.
/// Only this boundary writes accepted placements, claims and scheduling relations;
/// it never resolves an environment or calls a facility search.
struct AdmittedRule(AdmittedCandidate);

impl AdmittedRule {
    fn commit(
        self,
        rule: &RuleSpec,
        alternative: &AlternativeSpec,
        out: &mut CompiledRules,
        used: &mut HashSet<String>,
        excluded: &mut HashSet<String>,
        skipped: &mut HashSet<String>,
    ) {
        let AdmittedCandidate {
            assignment: candidate_assignment,
            anchors: candidate_anchors,
            constraints: candidate_constraints,
            selected_roles,
            dependencies: candidate_dependencies,
            conditional_pack_id,
            reserves: candidate_reserves,
            search_slots,
            control_reservations,
        } = self.0;
        let operators: Vec<String> = candidate_anchors
            .iter()
            .map(|anchor: &SystemAnchor| anchor.operator.clone())
            .collect();
        let slots = candidate_anchors
            .iter()
            .map(|anchor| SlotFill::Fixed {
                operator: anchor.operator.clone(),
                elite: anchor.elite,
                facility: anchor.facility,
                room_id: anchor.room_id.clone(),
            })
            .collect();
        out.scratch = candidate_assignment;
        used.extend(operators.iter().cloned());
        used.extend(out.scratch.operator_names());
        out.control_reservations = control_reservations;
        excluded.extend(alternative.exclude_operators.iter().cloned());

        let has_control_search = search_slots
            .iter()
            .any(|slot| slot.facility == FacilityKind::ControlCenter && slot.required_count > 0);
        for slot in search_slots {
            if slot.facility == FacilityKind::ControlCenter && slot.required_count > 0 {
                out.control_candidate_requirements
                    .push(ControlCandidateRequirement {
                        system_id: rule.id.clone(),
                        candidates: slot.candidates,
                        min_count: slot.required_count,
                        peer_operators: operators.clone(),
                        bind_all: alternative.bind_all,
                        on_shifts: alternative.on_shifts,
                        off_shifts: alternative.off_shifts,
                    });
            } else {
                out.search_anchors.push(SearchRoleAnchor {
                    system_id: rule.id.clone(),
                    tier: rule.tier,
                    facility: slot.facility,
                    room_id: slot.room_id,
                    candidates: slot.candidates,
                    required_count: slot.required_count,
                });
            }
        }

        if !has_control_search {
            let bound_operators = if alternative.bind_roles.is_empty() {
                operators.clone()
            } else {
                selected_operators_for_roles(&alternative.bind_roles, &selected_roles)
            };
            if (alternative.bind_all || !alternative.bind_roles.is_empty())
                && bound_operators.len() > 1
            {
                out.shift_binds.push(ShiftBind {
                    operators: bound_operators,
                    on_shifts: alternative.on_shifts,
                    off_shifts: alternative.off_shifts,
                });
            }
        }
        for group in &alternative.bind_role_groups {
            let operators = selected_operators_for_roles(group, &selected_roles);
            if operators.len() > 1 {
                out.shift_binds.push(ShiftBind {
                    operators,
                    on_shifts: alternative.on_shifts,
                    off_shifts: alternative.off_shifts,
                });
            }
        }
        out.active_dependencies.extend(candidate_dependencies);
        if alternative.continuous || !alternative.continuous_role_ids.is_empty() {
            let continuous_names: HashSet<_> =
                selected_operators_for_roles(&alternative.continuous_role_ids, &selected_roles)
                    .into_iter()
                    .collect();
            out.continuous_roles
                .extend(candidate_anchors.iter().filter_map(|anchor| {
                    if !alternative.continuous && !continuous_names.contains(&anchor.operator) {
                        return None;
                    }
                    Some(ContinuousRole {
                        operator: anchor.operator.clone(),
                        facility: anchor.facility,
                        room_id: anchor.room_id.clone()?,
                    })
                }));
        }
        out.rotation_reserves
            .extend(
                candidate_reserves
                    .into_iter()
                    .map(|reserve| ResolvedRoleReserve {
                        system_id: rule.id.clone(),
                        reserve_id: reserve.reserve_id,
                        role_id: reserve.role_id,
                        facility: FacilityKind::TradePost,
                        operators: reserve.operators,
                        eligible_rooms: reserve.eligible_rooms,
                        reuse_policy: reserve.reuse_policy,
                        require_pre_split_halves: reserve.require_pre_split_halves,
                    }),
            );
        out.anchors.extend(candidate_anchors);
        out.constraints.extend(candidate_constraints);
        out.excluded_operators
            .extend(alternative.exclude_operators.iter().cloned());
        if let Some(group) = &rule.exclusive_group {
            out.claimed_exclusive_groups.insert(group.clone());
        }
        out.selected.push(SelectedRuleAlternative {
            rule_id: rule.id.clone(),
            alternative_id: alternative.id.clone(),
            conditional_pack_id,
            priority: rule.priority,
            operators,
        });
        out.activated.push(ActivatedSystem {
            system_id: rule.id.clone(),
            priority: rule.priority,
            tier: rule.tier,
            slots,
        });
        for id in &rule.skip_rule_ids {
            skipped.insert(id.clone());
            out.skip_rule_ids.insert(id.clone());
        }
    }
}

pub(in crate::layout::orchestrate) fn roles_with_conditional_pack(
    base_roles: &[RoleSpec],
    pack: &ConditionalPackSpec,
) -> Vec<RoleSpec> {
    let replaced: HashSet<&str> = pack.replace_roles.iter().map(String::as_str).collect();
    let mut roles = Vec::with_capacity(base_roles.len() + pack.roles.len());
    let mut inserted = false;
    for role in base_roles {
        if replaced.contains(role.id.as_str()) {
            if !inserted {
                roles.extend(pack.roles.iter().cloned());
                inserted = true;
            }
        } else {
            roles.push(role.clone());
        }
    }
    if !inserted {
        roles.extend(pack.roles.iter().cloned());
    }
    roles
}

fn compile_active_dependencies(
    specs: &[ActiveDependencySpec],
    selected: &SelectedRoles,
) -> Vec<ActiveDependency> {
    specs
        .iter()
        .filter_map(|spec| {
            let consumers = selected_operators_for_roles(&spec.consumer_roles, selected);
            let required = selected_operators_for_roles(&spec.required_roles, selected);
            (!consumers.is_empty() && !required.is_empty()).then_some(ActiveDependency {
                consumers,
                required,
            })
        })
        .collect()
}

fn selected_operators_for_roles(role_ids: &[String], selected: &SelectedRoles) -> Vec<String> {
    let mut operators = Vec::new();
    for (role, operator) in &selected.0 {
        if role_ids.contains(role) && !operators.contains(operator) {
            operators.push(operator.clone());
        }
    }
    operators
}

fn compile_relations(relations: &[RelationSpec]) -> Vec<SystemConstraint> {
    relations
        .iter()
        .map(|relation| match relation {
            RelationSpec::ForbidSameRoom { a, b } => SystemConstraint::ForbidSameRoom {
                a: a.clone(),
                b: b.clone(),
            },
            RelationSpec::ForbidSameStation { a, b } => SystemConstraint::ForbidSameStation {
                a: a.clone(),
                b: b.clone(),
            },
        })
        .collect()
}
