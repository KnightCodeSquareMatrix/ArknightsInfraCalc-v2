//! System 选型：产出 `AssignmentPlan`（不调 solve）。

use crate::error::{Error, Result};
use crate::instances::{default_instances_path, OperatorInstances};
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::BaseBlueprint;
use crate::layout::shift::AssignShiftMode;
use crate::layout::tier::OperatorTier;
use crate::operbox::OperBox;
use crate::skill_table::{default_skill_table_path, SkillTable};

const ABYSSAL_CONTROL_BETA_BUFF: &str = "control_mp_aegir2[010]";
const ABYSSAL_TAG: &str = "cc.g.abyssal";

use super::plan::{AssignmentPlan, SystemConstraint};
use super::rules::{
    compile_rule_specs, compile_rules, default_rule_catalog_for_table, validate_rule_preferences,
    CompiledRules, RuleCatalog, RuleCompileContext,
};

/// 根据 operbox / 蓝图 / 班次模式 / 种子编制构建编排计划。
/// `skip_system_ids`：静默跳过指定体系。
pub fn build_plan(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &std::collections::HashSet<String>,
) -> Result<AssignmentPlan> {
    let instances = OperatorInstances::load(&default_instances_path()?)?;
    let table = SkillTable::load(&default_skill_table_path()?)?;
    build_plan_with_runtime(
        blueprint,
        operbox,
        &instances,
        &table,
        24.0,
        &std::collections::HashMap::new(),
        mode,
        seed,
        skip_system_ids,
    )
}

/// 使用调用方已经加载的机制数据构建计划；资源 gate（例如感知 >= 60）读取候选计划
/// 的真实 resolve 结果。
#[allow(clippy::too_many_arguments)]
pub fn build_plan_with_runtime(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    preferences: &std::collections::HashMap<String, String>,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &std::collections::HashSet<String>,
) -> Result<AssignmentPlan> {
    let mut disabled_conditional_packs = std::collections::HashSet::new();
    let admitted =
        operbox.with_roster_eta(blueprint, instances, seed.work_hours.unwrap_or(24.0))?;
    let operbox = &admitted;
    let cancel = crate::cancel::CancelToken::none();
    build_plan_with_runtime_and_disabled_packs(
        blueprint,
        operbox,
        instances,
        table,
        mood,
        preferences,
        &std::collections::HashSet::new(),
        false,
        None,
        None,
        mode,
        seed,
        skip_system_ids,
        &mut disabled_conditional_packs,
        &cancel,
    )
}

/// 使用调用方持有的 conditional-pack 禁用集合构建计划；用于最终生产填充暴露新的
/// exact-presence 关系后，事务性重编译同一个 Plan。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_plan_with_runtime_and_disabled_packs(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    preferences: &std::collections::HashMap<String, String>,
    skipped_optional_trade_roles: &std::collections::HashSet<(String, String, String)>,
    support_combinations_enable: bool,
    registry_sustain_hours: Option<f64>,
    control_work_hours: Option<f64>,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &std::collections::HashSet<String>,
    disabled_conditional_packs: &mut std::collections::HashSet<String>,
    cancel: &crate::cancel::CancelToken,
) -> Result<AssignmentPlan> {
    build_plan_with_runtime_and_disabled_packs_and_model(
        blueprint,
        operbox,
        instances,
        table,
        mood,
        preferences,
        skipped_optional_trade_roles,
        support_combinations_enable,
        registry_sustain_hours,
        control_work_hours,
        mode,
        seed,
        skip_system_ids,
        disabled_conditional_packs,
        None,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_plan_with_runtime_and_disabled_packs_and_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    preferences: &std::collections::HashMap<String, String>,
    skipped_optional_trade_roles: &std::collections::HashSet<(String, String, String)>,
    support_combinations_enable: bool,
    registry_sustain_hours: Option<f64>,
    control_work_hours: Option<f64>,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &std::collections::HashSet<String>,
    disabled_conditional_packs: &mut std::collections::HashSet<String>,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<AssignmentPlan> {
    cancel.check()?;
    if crate::layout::blackkey_witch_same_trade_room(seed, blueprint) {
        return Err(Error::msg("trade seed cannot colocate 黑键 and 巫恋"));
    }

    let mut catalog = default_rule_catalog_for_table(table)?.clone();
    validate_rule_preferences(&catalog, preferences)?;
    if seed.auto_rotation {
        super::rules::restrict_auto_rotation_catalog(&mut catalog);
    }
    super::rules::configure_support_admission(&mut catalog, support_combinations_enable);
    // Admit each possible fixed Rule member before a concrete alternative is
    // claimed. Removing an unqualified choice does not dismantle a live bind.
    if let Some(hours) = control_work_hours.or(registry_sustain_hours) {
        let model = crate::mood::resolve_mood_model(mood_model)?;
        for rule in &mut catalog.rules {
            for alternative in &mut rule.alternatives {
                for role in alternative.roles.iter_mut().chain(
                    alternative
                        .conditional_packs
                        .iter_mut()
                        .flat_map(|pack| &mut pack.roles),
                ) {
                    if role.facility != crate::layout::FacilityKind::ControlCenter {
                        continue;
                    }
                    let mut kept = Vec::with_capacity(role.candidates.len());
                    for candidate in role.candidates.drain(..) {
                        let fits = match operbox.progress_of(&candidate.name) {
                            Some(progress) => crate::mood::control_roster_fits(
                                model,
                                &candidate.name,
                                progress.elite,
                                mood,
                                hours,
                            )?,
                            None => false,
                        };
                        if fits {
                            kept.push(candidate);
                        }
                    }
                    role.candidates = kept;
                }
            }
        }
    }
    loop {
        for rule in &mut catalog.rules {
            for alternative in &mut rule.alternatives {
                for role in alternative.roles.iter_mut().chain(
                    alternative
                        .conditional_packs
                        .iter_mut()
                        .flat_map(|pack| &mut pack.roles),
                ) {
                    if !role.optional_trade_recommendation {
                        continue;
                    }
                    for (system_id, role_id, name) in skipped_optional_trade_roles {
                        if system_id == &rule.id && role_id == &role.id {
                            role.candidates.retain(|candidate| candidate.name != *name);
                        }
                    }
                }
            }
        }
        let (mut plan, scratch) = compile_plan_once(
            &catalog,
            blueprint,
            operbox,
            instances,
            table,
            mood,
            preferences,
            mode,
            seed,
            skip_system_ids,
            disabled_conditional_packs,
            registry_sustain_hours,
            control_work_hours,
            mood_model,
            cancel,
        )?;
        plan.support_combinations_enable = support_combinations_enable;
        plan.auto_rotation = seed.auto_rotation;
        if crate::layout::blackkey_witch_same_trade_room(&scratch, blueprint) {
            return Err(Error::msg("trade plan cannot colocate 黑键 and 巫恋"));
        }
        let Some(pack_key) = guarded_pack_violation(blueprint, &scratch, &plan)? else {
            return Ok(plan);
        };
        if !disabled_conditional_packs.insert(pack_key.clone()) {
            return Err(Error::msg(format!(
                "conditional pack {pack_key} remained rotation-infeasible after downgrade"
            )));
        }
    }
}

fn merge_compiled_rules(dst: &mut CompiledRules, src: CompiledRules) {
    dst.activated.extend(src.activated);
    dst.selected.extend(src.selected);
    dst.anchors.extend(src.anchors);
    dst.constraints.extend(src.constraints);
    dst.excluded_operators.extend(src.excluded_operators);
    dst.inactive_control_exclusions
        .extend(src.inactive_control_exclusions);
    dst.shift_binds.extend(src.shift_binds);
    dst.active_dependencies.extend(src.active_dependencies);
    dst.continuous_roles.extend(src.continuous_roles);
    dst.rotation_reserves.extend(src.rotation_reserves);
    dst.control_candidate_requirements
        .extend(src.control_candidate_requirements);
    dst.search_anchors.extend(src.search_anchors);
    dst.deferred_control_claims
        .extend(src.deferred_control_claims);
    dst.skip_rule_ids.extend(src.skip_rule_ids);
    dst.claimed_exclusive_groups
        .extend(src.claimed_exclusive_groups);
    dst.scratch = src.scratch;
}

#[allow(clippy::too_many_arguments)]
fn compile_plan_once(
    catalog: &RuleCatalog,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    preferences: &std::collections::HashMap<String, String>,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &std::collections::HashSet<String>,
    disabled_conditional_packs: &std::collections::HashSet<String>,
    registry_sustain_hours: Option<f64>,
    control_work_hours: Option<f64>,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &crate::cancel::CancelToken,
) -> Result<(AssignmentPlan, BaseAssignment)> {
    cancel.check()?;
    let shift_hours = seed.work_hours.unwrap_or(24.0);
    // 阶段 A（>=18）：先行体系（含 4gold/trade_core/automation_group/pinus/human_fireworks_perception）。
    let mut compiled = compile_rules(
        catalog,
        &RuleCompileContext {
            blueprint,
            operbox,
            instances,
            table,
            mode,
            mood,
            shift_hours,
            sustain_hours: None,
            preferences,
            mood_model,
            cancel,
        },
        seed,
        &std::collections::HashSet::new(),
        &std::collections::HashSet::new(),
        skip_system_ids,
        disabled_conditional_packs,
        18..=i32::MAX,
    )?;
    let mut rule_skip = skip_system_ids.clone();
    rule_skip.extend(compiled.skip_rule_ids.iter().cloned());
    let mut inherited_excluded: std::collections::HashSet<_> =
        compiled.excluded_operators.iter().cloned().collect();

    let perception_deferred_eligible = crate::layout::deferred_support::perception_chain_eligible(
        blueprint,
        &compiled.scratch,
        operbox,
        instances,
        table,
        mood,
        &inherited_excluded,
        skip_system_ids,
    );
    if perception_deferred_eligible {
        rule_skip.insert("human_fireworks_pure".into());
        for teammate in ["清流", "温蒂"] {
            let already_forbidden = compiled.constraints.iter().any(|constraint| {
                matches!(constraint, SystemConstraint::ForbidSameRoom { a, b }
                    if (a == "迷迭香" && b == teammate) || (a == teammate && b == "迷迭香"))
            });
            if !already_forbidden {
                compiled.constraints.push(SystemConstraint::ForbidSameRoom {
                    a: "迷迭香".into(),
                    b: teammate.into(),
                });
            }
        }
    }

    // 阶段 B（15..=17）：峰值专用组合（纯人间烟火 17 -> 龙门 16 -> 怪猎延迟双路径 15）。
    let mid = compile_rules(
        catalog,
        &RuleCompileContext {
            blueprint,
            operbox,
            instances,
            table,
            mode,
            mood,
            shift_hours,
            sustain_hours: registry_sustain_hours.filter(|_| mode == AssignShiftMode::Peak),
            preferences,
            mood_model,
            cancel,
        },
        &compiled.scratch,
        &inherited_excluded,
        &compiled.claimed_exclusive_groups,
        &rule_skip,
        disabled_conditional_packs,
        15..=17,
    )?;
    merge_compiled_rules(&mut compiled, mid);
    rule_skip.extend(compiled.skip_rule_ids.iter().cloned());
    inherited_excluded.extend(compiled.excluded_operators.iter().cloned());

    // 阶段 C（<=14）：后序挂件体系只读取先行体系与阶段 B 落位后的真实空位。
    let mid_scratch = compiled.scratch.clone();
    let late = compile_rules(
        catalog,
        &RuleCompileContext {
            blueprint,
            operbox,
            instances,
            table,
            mode,
            mood,
            shift_hours,
            sustain_hours: None,
            preferences,
            mood_model,
            cancel,
        },
        &compiled.scratch,
        &inherited_excluded,
        &compiled.claimed_exclusive_groups,
        &rule_skip,
        disabled_conditional_packs,
        i32::MIN..=14,
    )?;
    merge_compiled_rules(&mut compiled, late);
    rule_skip.extend(compiled.skip_rule_ids.iter().cloned());
    inherited_excluded.extend(compiled.excluded_operators.iter().cloned());

    // Mujica is the lowest-priority complete control combination: any other
    // combination that can claim control, including ABC's deferred Abyssal
    // branch, must suppress it. Generic bonuses do not set this flag.
    let has_other_cross_station = !compiled.control_candidate_requirements.is_empty()
        || compiled.deferred_control_claims.iter().any(|claim| {
            claim.tier == OperatorTier::CrossStation
                && claim
                    .anchors
                    .iter()
                    .any(|anchor| anchor.facility == crate::layout::FacilityKind::ControlCenter)
        })
        || compiled.activated.iter().any(|system| {
            system.tier == OperatorTier::CrossStation
                && system.system_id != "trade_core"
                && system.slots.iter().any(|slot| {
                    matches!(
                        slot,
                        super::plan::SlotFill::Fixed {
                            facility: crate::layout::FacilityKind::ControlCenter,
                            ..
                        } | super::plan::SlotFill::OptionalFixed {
                            facility: crate::layout::FacilityKind::ControlCenter,
                            ..
                        } | super::plan::SlotFill::PickOne {
                            facility: crate::layout::FacilityKind::ControlCenter,
                            ..
                        }
                    )
                })
        })
        || has_usable_abyssal_combination(operbox, instances, &mid_scratch);
    let mujica_rules: Vec<_> = catalog
        .rules
        .iter()
        .filter(|rule| rule.id == "mujica_fallback")
        .collect();
    let mujica_inactive = compile_rule_specs(
        &mujica_rules,
        &catalog.rules,
        &RuleCompileContext {
            blueprint,
            operbox,
            instances,
            table,
            mode,
            mood,
            shift_hours,
            sustain_hours: None,
            preferences: &std::collections::HashMap::new(),
            mood_model,
            cancel,
        },
        &compiled.scratch,
        &inherited_excluded,
        &compiled.claimed_exclusive_groups,
        &rule_skip,
        disabled_conditional_packs,
        i32::MIN..=i32::MAX,
    )?;
    compiled
        .inactive_control_exclusions
        .extend(mujica_inactive.inactive_control_exclusions);

    if !has_other_cross_station {
        let mut mujica_preferences = preferences.clone();
        mujica_preferences.insert("mujica_fallback".to_string(), "full_mujica".to_string());
        let mujica = compile_rule_specs(
            &mujica_rules,
            &catalog.rules,
            &RuleCompileContext {
                blueprint,
                operbox,
                instances,
                table,
                mode,
                mood,
                shift_hours,
                sustain_hours: None,
                preferences: &mujica_preferences,
                mood_model,
                cancel,
            },
            &compiled.scratch,
            &inherited_excluded,
            &compiled.claimed_exclusive_groups,
            &rule_skip,
            disabled_conditional_packs,
            i32::MIN..=i32::MAX,
        )?;
        merge_compiled_rules(&mut compiled, mujica);
    }
    // 有序集合：该列表会原样写入 rotation 输出，HashSet 的迭代顺序每次运行都不同。
    let mut control_exclusions: std::collections::BTreeSet<_> =
        compiled.inactive_control_exclusions.into_iter().collect();
    for anchor in compiled
        .anchors
        .iter()
        .filter(|anchor| anchor.facility == crate::layout::FacilityKind::ControlCenter)
    {
        control_exclusions.remove(&anchor.operator);
    }
    control_exclusions.extend(compiled.excluded_operators.iter().cloned());

    if perception_deferred_eligible
        && mood >= 12.0
        && !compiled
            .anchors
            .iter()
            .any(|anchor| anchor.operator == "夕")
        && !compiled.scratch.has_operator("夕")
        && !compiled.excluded_operators.iter().any(|name| name == "夕")
        && !control_exclusions.contains("夕")
        && operbox.admits_facility("夕", crate::layout::FacilityKind::ControlCenter)
    {
        if let (Some(progress), Some(control_room)) = (
            operbox.progress_of("夕"),
            blueprint
                .rooms_of(crate::layout::FacilityKind::ControlCenter)
                .into_iter()
                .next(),
        ) {
            let reserved_control: usize = compiled
                .control_candidate_requirements
                .iter()
                .map(|req| usize::from(req.min_count))
                .sum::<usize>()
                + compiled
                    .search_anchors
                    .iter()
                    .filter(|anchor| anchor.facility == crate::layout::FacilityKind::ControlCenter)
                    .map(|anchor| usize::from(anchor.required_count))
                    .sum::<usize>();
            let anchored_control = compiled
                .anchors
                .iter()
                .filter(|anchor| anchor.facility == crate::layout::FacilityKind::ControlCenter)
                .count();
            let seated_control = compiled.scratch.operators_in(&control_room.id).len();
            let has_capacity = anchored_control + reserved_control
                < control_room.operator_capacity()
                && seated_control + reserved_control < control_room.operator_capacity();
            let fits_mood = match control_work_hours.or(registry_sustain_hours) {
                Some(hours) => {
                    let model = crate::mood::resolve_mood_model(mood_model)?;
                    crate::mood::control_roster_fits(model, "夕", progress.elite, mood, hours)?
                }
                None => true,
            };
            if has_capacity && fits_mood {
                let mut operators = compiled.scratch.operators_in(&control_room.id).to_vec();
                operators.push(crate::layout::AssignedOperator::from_progress(
                    "夕", progress,
                ));
                compiled
                    .scratch
                    .set_room(control_room.id.clone(), operators);
                compiled.anchors.push(super::plan::SystemAnchor {
                    system_id: "rosemary_perception".to_string(),
                    operator: "夕".to_string(),
                    proactive_support: false,
                    optional_trade_role: None,
                    elite: progress.elite,
                    facility: crate::layout::FacilityKind::ControlCenter,
                    room_id: Some(control_room.id.clone()),
                    recipe: None,
                    trade_order: None,
                    work_mood: None,
                    rest_facility: None,
                    fill_policy: super::plan::AnchorFillPolicy::Plain,
                });
            }
        }
    }
    let final_scratch = compiled.scratch.clone();
    let plan = AssignmentPlan {
        skipped_system_ids: skip_system_ids.clone(),
        support_combinations_enable: false,
        auto_rotation: seed.auto_rotation,
        perception_deferred_eligible,
        committed_deferred_claims: Vec::new(),
        mode,
        activated: compiled.activated,
        deferred_control_claims: compiled.deferred_control_claims,
        search_anchors: compiled.search_anchors,
        selected_rules: compiled.selected,
        anchors: compiled.anchors,
        producers: Vec::new(),
        constraints: compiled.constraints,
        excluded_operators: compiled.excluded_operators,
        control_exclusions: control_exclusions.into_iter().collect(),
        degradations: Vec::new(),
        shift_binds: compiled.shift_binds,
        active_dependencies: compiled.active_dependencies,
        resolved_producer_dependencies: Vec::new(),
        continuous_roles: compiled.continuous_roles,
        rotation_reserves: compiled.rotation_reserves,
        control_candidate_requirements: compiled.control_candidate_requirements,
    };
    Ok((plan, final_scratch))
}

fn has_usable_abyssal_combination(
    operbox: &OperBox,
    instances: &OperatorInstances,
    seed: &BaseAssignment,
) -> bool {
    let used = seed.operator_names();
    let mut producer_available = false;
    let mut hunters = 0usize;
    for entry in operbox
        .entries
        .iter()
        .filter(|entry| entry.own && !used.contains(&entry.name))
    {
        let tier = crate::tier::PromotionTier::from_elite_rarity_level(
            entry.elite,
            entry.rarity,
            entry.level,
        );
        let control_buffs = instances.resolve_control_buff_ids(&entry.name, tier);
        if control_buffs
            .iter()
            .any(|buff| buff == ABYSSAL_CONTROL_BETA_BUFF)
        {
            producer_available = true;
        }
        let is_hunter = instances
            .tags_for(&entry.name, tier)
            .iter()
            .any(|tag| tag == ABYSSAL_TAG)
            && !control_buffs
                .iter()
                .any(|buff| buff == ABYSSAL_CONTROL_BETA_BUFF);
        if is_hunter {
            hunters += 1;
        }
    }
    // The control bonus is enabled once Gladia and three other Abyssal
    // hunters are available. Room and skill feasibility is resolved by S2.
    producer_available && hunters >= 3
}

pub(crate) fn guarded_pack_violation(
    blueprint: &BaseBlueprint,
    scratch: &BaseAssignment,
    plan: &AssignmentPlan,
) -> Result<Option<String>> {
    let guarded: Vec<_> = plan
        .rotation_reserves
        .iter()
        .filter(|reserve| {
            reserve.require_pre_split_halves
                && reserve.reuse_policy == super::plan::ReserveReusePolicy::EveryEligibleHalf
        })
        .collect();
    if guarded.is_empty() {
        return Ok(None);
    }
    let halves = super::pack_production_components(
        blueprint,
        scratch,
        plan.shift_binds
            .iter()
            .map(|bind| bind.operators.as_slice()),
    )
    .map_err(Error::msg)?;
    for reserve in guarded {
        let eligible_count = |component: &[crate::layout::RoomId]| {
            component
                .iter()
                .filter(|room| reserve.eligible_rooms.contains(room))
                .count()
        };
        let has_target = |components: &[Vec<crate::layout::RoomId>]| {
            components
                .iter()
                .any(|component| eligible_count(component) > 0)
        };
        if has_target(&halves[0]) && has_target(&halves[1]) {
            continue;
        }
        let selected = plan
            .selected_rules
            .iter()
            .find(|selected| selected.rule_id == reserve.system_id)
            .ok_or_else(|| {
                Error::msg(format!(
                    "rotation reserve {} has no selected rule owner {}",
                    reserve.reserve_id, reserve.system_id
                ))
            })?;
        let pack_id = selected.conditional_pack_id.as_deref().ok_or_else(|| {
            Error::msg(format!(
                "guarded rotation reserve {} is not owned by a conditional pack",
                reserve.reserve_id
            ))
        })?;
        return Ok(Some(format!("{}:{pack_id}", reserve.system_id)));
    }
    Ok(None)
}
