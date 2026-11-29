use std::collections::{HashMap, HashSet};

use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::BaseBlueprint;
use crate::layout::shift::AssignShiftMode;
use crate::operbox::OperBox;
use crate::skill_table::SkillTable;

use super::catalog::default_rule_catalog;
use super::compile::try_admit_rule;
use super::schema::{
    RuleCompileContext, SystemExplainEntry, SystemExplainReason, SystemExplainReport,
    SystemExplainStatus, SystemSlotExplain,
};

/// 解释当前编排规则目录在给定蓝图、干员名册与 seed 下的选型结果。
/// 仅做旁路观测，不调用完整设施搜索。
#[allow(clippy::too_many_arguments)]
pub(crate) fn explain_orchestration_rules(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mode: AssignShiftMode,
    seed: &BaseAssignment,
    skip_system_ids: &HashSet<String>,
) -> Result<SystemExplainReport> {
    let catalog = default_rule_catalog()?;
    let mut rules: Vec<_> = catalog.rules.iter().collect();
    rules.sort_by_key(|rule| std::cmp::Reverse(rule.priority));

    let preferences = HashMap::new();
    let disabled_conditional_packs = HashSet::new();
    let ctx = RuleCompileContext {
        blueprint,
        operbox,
        instances,
        table,
        mode,
        mood: 24.0,
        shift_hours: seed.work_hours.unwrap_or(24.0),
        sustain_hours: None,
        preferences: &preferences,
    };

    let mut scratch = seed.clone();
    let mut used = scratch.operator_names();
    let excluded = HashSet::new();
    let mut skipped = skip_system_ids.clone();
    let mut claimed_groups = HashSet::new();
    let mut existing_constraints = Vec::new();
    let mut existing_anchors = Vec::new();
    let mut existing_dependencies = Vec::new();
    let mut control_reservations = 0usize;
    let mut entries = Vec::with_capacity(rules.len());

    for rule in rules {
        let make_entry =
            |status: SystemExplainStatus,
             reason: Option<SystemExplainReason>,
             slots: Vec<SystemSlotExplain>| SystemExplainEntry {
                system_id: rule.id.clone(),
                label: rule.id.clone(),
                priority: rule.priority,
                tier: rule.tier,
                status,
                exclusive_group: rule.exclusive_group.clone(),
                reason,
                slots,
            };
        if mode != AssignShiftMode::Peak {
            entries.push(make_entry(
                SystemExplainStatus::Skipped,
                Some(SystemExplainReason::new(
                    "shift_mode_not_allowed",
                    format!("{mode:?} shift is not allowed for this rule"),
                )),
                Vec::new(),
            ));
            continue;
        }
        if rule.auto_only && !seed.auto_rotation {
            entries.push(make_entry(
                SystemExplainStatus::Skipped,
                Some(SystemExplainReason::new(
                    "auto_rotation_only",
                    "rule is restricted to auto_rotation",
                )),
                Vec::new(),
            ));
            continue;
        }
        if rule.peak_only && seed.auto_rotation {
            entries.push(make_entry(
                SystemExplainStatus::Skipped,
                Some(SystemExplainReason::new(
                    "peak_only",
                    "rule is restricted to peak assignment",
                )),
                Vec::new(),
            ));
            continue;
        }
        if skipped.contains(&rule.id) {
            entries.push(make_entry(
                SystemExplainStatus::Skipped,
                Some(SystemExplainReason::new(
                    "skipped_by_policy",
                    "rule is skipped by assignment policy",
                )),
                Vec::new(),
            ));
            continue;
        }
        if let Some(group) = rule.exclusive_group.as_deref() {
            if claimed_groups.contains(group) {
                entries.push(make_entry(
                    SystemExplainStatus::Skipped,
                    Some(SystemExplainReason::new(
                        "exclusive_group_claimed",
                        format!("exclusive group {group} is already claimed"),
                    )),
                    Vec::new(),
                ));
                continue;
            }
        }
        match try_admit_rule(
            rule,
            &ctx,
            &scratch,
            &used,
            &excluded,
            &existing_constraints,
            &existing_anchors,
            &existing_dependencies,
            control_reservations,
            &disabled_conditional_packs,
        )? {
            Some((_alt, admitted)) => {
                let mut slots = Vec::new();
                for anchor in &admitted.anchors {
                    slots.push(SystemSlotExplain {
                        facility: format!("{:?}", anchor.facility),
                        room_id: anchor.room_id.as_ref().map(|id| id.0.clone()),
                        optional: false,
                        status: SystemExplainStatus::Selected,
                        reason: None,
                        resolved_room_id: anchor.room_id.clone(),
                        operators: vec![anchor.operator.clone()],
                    });
                }
                for slot in &admitted.search_slots {
                    slots.push(SystemSlotExplain {
                        facility: format!("{:?}", slot.facility),
                        room_id: None,
                        optional: false,
                        status: SystemExplainStatus::Selected,
                        reason: None,
                        resolved_room_id: None,
                        operators: slot.candidates.clone(),
                    });
                }
                scratch = admitted.assignment;
                used = scratch.operator_names();
                control_reservations = admitted.control_reservations;
                existing_constraints.extend(admitted.constraints);
                existing_anchors.extend(admitted.anchors);
                existing_dependencies.extend(admitted.dependencies);
                if let Some(group) = &rule.exclusive_group {
                    claimed_groups.insert(group.clone());
                }
                skipped.extend(rule.skip_rule_ids.iter().cloned());
                entries.push(make_entry(SystemExplainStatus::Selected, None, slots));
            }
            None => {
                entries.push(make_entry(
                    SystemExplainStatus::Skipped,
                    Some(SystemExplainReason::new(
                        "no_feasible_alternative",
                        "gates, candidates or room capacity did not match",
                    )),
                    Vec::new(),
                ));
            }
        }
    }

    Ok(SystemExplainReport {
        mode,
        systems: entries,
    })
}
