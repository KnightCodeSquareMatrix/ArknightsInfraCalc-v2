//! 声明式体系规则编译器。
//!
//! 这里没有“每个体系一个函数”。所有体系共享同一套 gate / role / relation 编译流程；
//! 体系差异只存在于 `data/orchestration_rules.json`。

mod catalog;
mod compile;
mod domain_fill;
mod explain;
mod gates;
mod placement;
mod schema;

use crate::error::{Error, Result};

use catalog::{auto_rotation_rule_catalog, init_default_rule_catalog_from_bytes};
pub(super) use catalog::{
    configure_support_admission, default_rule_catalog, restrict_auto_rotation_catalog,
    validate_rule_preferences,
};

pub(crate) fn warmup_rule_catalogs() -> Result<()> {
    let _ = default_rule_catalog()?;
    let _ = auto_rotation_rule_catalog()?;
    Ok(())
}

pub(crate) fn warmup_rule_catalogs_from_bytes(bytes: &[u8], label: &str) -> Result<()> {
    init_default_rule_catalog_from_bytes(bytes, label)?;
    let _ = auto_rotation_rule_catalog()?;
    Ok(())
}
pub(super) use compile::{compile_rule_specs, compile_rules, roles_with_conditional_pack};
pub(crate) use explain::explain_orchestration_rules;
pub(super) use placement::role_matches_room;
pub(super) use schema::{CompiledRules, RuleCatalog, RuleCompileContext};
pub use schema::{
    SystemExplainEntry, SystemExplainReason, SystemExplainReport, SystemExplainStatus,
    SystemSlotExplain,
};

/// 仅显式 gate 检查 Plan 的来源，不在生产候选中重新证明协同。
pub(crate) fn assert_auto_rotation_plan_policy(
    plans: &[super::plan::AssignmentPlan],
) -> Result<()> {
    let catalog = auto_rotation_rule_catalog()?;
    for plan in plans {
        if !plan.auto_rotation {
            return Err(Error::msg(
                "assert-invariants auto_plan_capability failed: registry or mode",
            ));
        }
        for selected in &plan.selected_rules {
            let allowed = catalog
                .rules
                .iter()
                .find(|rule| rule.id == selected.rule_id)
                .and_then(|rule| {
                    rule.alternatives
                        .iter()
                        .find(|alt| alt.id == selected.alternative_id)
                });
            if allowed.is_none_or(|alt| {
                selected
                    .conditional_pack_id
                    .as_ref()
                    .is_some_and(|id| !alt.conditional_packs.iter().any(|pack| pack.id == *id))
            }) {
                return Err(Error::msg(format!(
                    "assert-invariants auto_plan_capability failed: {}={}",
                    selected.rule_id, selected.alternative_id
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn assert_support_combination_policy(
    plans: &[super::plan::AssignmentPlan],
    shifts: &[crate::schedule::TeamShiftResult],
) -> Result<()> {
    for shift in shifts {
        let plan = plans.get(shift.plan_index).ok_or_else(|| {
            Error::msg("assert-invariants support_combination_policy failed: missing Plan")
        })?;
        if plan.support_combinations_enable {
            continue;
        }
        // Candidate lists overlap with ordinary domain winners; preserve role provenance.
        if let Some(anchor) = plan.anchors.iter().find(|anchor| anchor.proactive_support) {
            let present = anchor.room_id.as_ref().is_some_and(|room| {
                shift
                    .assignment
                    .operators_in(room)
                    .iter()
                    .any(|op| op.name == anchor.operator)
            });
            return Err(Error::msg(format!(
                "assert-invariants support_combination_policy failed in shift {}: proactive claim {} (present={present}) while disabled",
                shift.index + 1, anchor.operator,
            )));
        }
    }
    Ok(())
}
