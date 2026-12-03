//! 全基建进驻编排：`Rule → resolved Plan → Execute`。
//!
//! `select` 汇合高优先声明式规则、峰值组合与 late 挂件规则；
//! `execute` 只消费已解析 placement，不按体系 id 重判。

mod execute;
mod plan;
mod rules;
mod select;
mod trade_placement;
pub(crate) use rules::{
    assert_auto_rotation_plan_policy, assert_support_combination_policy,
    commit_orchestration_rule_catalogs_for_warmup_locked, explain_orchestration_rules,
    is_orchestration_rule_catalogs_initialized, parse_orchestration_rule_catalogs_from_bytes,
    prepare_orchestration_rule_catalogs_for_warmup_locked,
    publish_orchestration_rule_catalogs_locked, validate_orchestration_rule_catalogs,
};
pub use rules::{
    SystemExplainEntry, SystemExplainReason, SystemExplainReport, SystemExplainStatus,
    SystemSlotExplain,
};

pub(crate) use execute::{apply_system_anchors_with_origin, execute_plan_with_occupancy};
pub use execute::{execute_plan, ExecuteResult};
pub(crate) use plan::pack_production_components;
pub use plan::{
    ActivatedSystem, ActiveDependency, AnchorFillPolicy, AssignmentPlan, ContinuousRole,
    ControlCandidateRequirement, DeferredControlClaim, ProducerSlot, ReserveReusePolicy,
    ResolvedRoleReserve, SelectedRuleAlternative, ShiftBind, SlotFill, SystemAnchor,
    SystemConstraint,
};
pub use select::{build_plan, build_plan_with_runtime};
pub(crate) use select::{
    build_plan_with_runtime_and_disabled_packs_and_model, guarded_pack_violation,
};
