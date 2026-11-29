//! 控制中枢：全局资源 producer + 贸易/制造全局 % 注入。

mod input;
mod interpreter;
mod ledger;

pub use crate::global_resource::{
    GlobalInjectManifest, INJECT_FAMILY_MANU_GLOBAL_ALL, INJECT_FAMILY_TRADE_GLOBAL_FLAT,
};
pub use input::{ControlOperator, ControlRoomInput};
pub use interpreter::{
    solve_control, solve_control_with_trace, ControlCenterResult, ControlConditionStatus,
    ControlSettlementTrace, ControlStateValue, ControlTraceEvent, ControlTraceOutcome,
};
pub(crate) use interpreter::{solve_control_with_layout, solve_control_with_trace_and_layout};
pub use ledger::{
    ControlEffectDomain, ControlEffectKey, ControlEffectLedger, ControlEffectRecord,
    ControlEffectStatus, ControlEffectUnit,
};

use crate::layout::LayoutContext;
use crate::skill_table::SkillTable;

/// Project the current control workforce and resources for a single office
/// evaluation. Never feed the projected resource pool back into solve_control.
pub(crate) fn project_office_inputs(
    layout: &LayoutContext,
    ops: &[ControlOperator],
    mood: f64,
    table: &SkillTable,
) -> LayoutContext {
    let mut base = layout.clone();
    base.control_office_hire_spd_pct = 0.;
    base.office_hire_spd_pct = 0.;
    base.control_workforce = ops.iter().map(|op| op.name.clone()).collect();
    base.control_operators = ops.iter().map(|op| (op.name.clone(), op.elite)).collect();
    base.control_buffs = ops
        .iter()
        .flat_map(|op| op.buff_ids.iter().map(|id| (op.name.clone(), id.clone())))
        .collect();
    let r = solve_control_with_layout(ops, mood, &base, table);
    base.global = r.global;
    base.global_inject = r.inject;
    base
}

/// 在中枢编制上求值，将资源池与全局注入写回 `layout`。
pub fn apply_control_to_layout(
    layout: &mut LayoutContext,
    operators: &[ControlOperator],
    table: &SkillTable,
    mood: f64,
) -> ControlCenterResult {
    let result = solve_control_with_layout(operators, mood, layout, table);
    layout.global = result.global.clone();
    layout.global_inject = result.inject.clone();
    layout.control_office_hire_spd_pct = result.office_hire_spd_pct;
    layout.control_meeting_speed_pct = result.meeting_speed_pct;
    result
}

pub fn apply_control_to_layout_with_trace(
    layout: &mut LayoutContext,
    operators: &[ControlOperator],
    table: &SkillTable,
    mood: f64,
) -> (ControlCenterResult, ControlSettlementTrace) {
    let (result, trace) = solve_control_with_trace_and_layout(operators, mood, layout, table);
    layout.global = result.global.clone();
    layout.global_inject = result.inject.clone();
    layout.control_office_hire_spd_pct = result.office_hire_spd_pct;
    layout.control_meeting_speed_pct = result.meeting_speed_pct;
    (result, trace)
}
