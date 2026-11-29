//! 单班填房内部运行上下文（ADR 0001 决策 A / `AssignmentRun` 不变式）。
//!
//! 收敛 `blueprint / instances / table / options / durin / assignment / used`，
//! 提供 `resolve_snapshot` 等 helper，避免流水线参数列表继续膨胀。
//! 本结构只用于 `layout::assign` 内部，不对外暴露，也不承载机制公式。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::BaseBlueprint;
use crate::layout::context::LayoutContext;
use crate::layout::orchestrate::DeferredControlClaim;
use crate::layout::resolve::resolve_layout_snapshot;
use crate::operbox::OperBox;
use crate::profile::{
    emit_resolve_stage, emit_solver_stage, solver_perf_snapshot, SolverPerfSnapshot,
};
use crate::skill_table::SkillTable;

use super::AssignBaseOptions;

/// 单班填房运行上下文。`assignment` / `used` 是流水线推进中的可变状态。
#[derive(Clone)]
pub(super) struct AssignmentRun<'a> {
    pub blueprint: &'a BaseBlueprint,
    pub operbox: &'a OperBox,
    pub instances: &'a OperatorInstances,
    pub table: &'a SkillTable,
    pub options: &'a AssignBaseOptions,
    pub durin_plan: u8,
    pub assignment: BaseAssignment,
    pub used: HashSet<String>,
    /// Plan/seed members precede the temporary deferred provider and ordinary fill.
    pub control_prefix_names: HashSet<String>,
    pub resolved_deferred_control_claim: Option<DeferredControlClaim>,
    pub deferred_monster_provider_active: bool,
    pub peak_control_dynamic_set: Option<(HashSet<String>, HashSet<String>)>,
    pub peak_control_saileach_best_office_pct: Option<f64>,
}

impl<'a> AssignmentRun<'a> {
    pub(super) fn new(
        blueprint: &'a BaseBlueprint,
        operbox: &'a OperBox,
        instances: &'a OperatorInstances,
        table: &'a SkillTable,
        options: &'a AssignBaseOptions,
        assignment: BaseAssignment,
        used: HashSet<String>,
    ) -> Self {
        let durin_plan = operbox.durin_dorm_planning_count(instances);
        let control_prefix_names = assignment
            .control_operators()
            .into_iter()
            .map(|operator| operator.name)
            .collect();
        Self {
            blueprint,
            operbox,
            instances,
            table,
            options,
            durin_plan,
            assignment,
            used,
            control_prefix_names,
            resolved_deferred_control_claim: None,
            deferred_monster_provider_active: false,
            peak_control_dynamic_set: None,
            peak_control_saileach_best_office_pct: None,
        }
    }

    /// 取当前编制的 layout 快照。
    ///
    /// `with_table = false` 复刻流水线首个 producer 快照（仅 instances，不传 skill table）；
    /// `with_table = true` 复刻后续 consumer 搜索前的快照（含 skill table 解析效率）。
    pub(super) fn resolve_snapshot(&self, with_table: bool) -> Result<LayoutContext> {
        let table = if with_table { Some(self.table) } else { None };
        resolve_layout_snapshot(
            self.blueprint,
            &self.assignment,
            Some(self.instances),
            table,
            self.options.mood,
            Some(self.durin_plan),
        )
    }

    /// Run a local selection attempt against a clone. `Ok(false)` rolls it back;
    /// errors remain errors and never get converted into a rejected candidate.
    pub(super) fn try_candidate(
        &self,
        attempt: impl FnOnce(&mut Self) -> Result<bool>,
    ) -> Result<Option<Self>> {
        let mut trial = self.clone();
        if attempt(&mut trial)? {
            Ok(Some(trial))
        } else {
            Ok(None)
        }
    }
}

/// 流水线阶段计时器：收敛原先散落的 `Instant` + `eprintln`。
///
/// 行为说明：保留逐阶段计时，但 stderr 输出格式由本 helper 统一，
/// 不再逐行手写宏（ADR 0001：计时日志收进 helper）。
pub(super) struct StageTimer {
    start: Instant,
    last: Instant,
    label: &'static str,
    start_metrics: SolverPerfSnapshot,
    last_metrics: SolverPerfSnapshot,
    stages: Vec<(
        &'static str,
        Duration,
        SolverPerfSnapshot,
        SolverPerfSnapshot,
    )>,
}

impl StageTimer {
    pub(super) fn new(label: &'static str) -> Self {
        let now = Instant::now();
        let metrics = solver_perf_snapshot();
        Self {
            start: now,
            last: now,
            label,
            start_metrics: metrics,
            last_metrics: metrics,
            stages: Vec::new(),
        }
    }

    /// 记录一个阶段耗时（自上次 `mark` 起）。
    pub(super) fn mark(&mut self, stage: &'static str) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last);
        let metrics = solver_perf_snapshot();
        self.stages
            .push((stage, elapsed, self.last_metrics, metrics));
        self.last = now;
        self.last_metrics = metrics;
    }

    /// 输出全部阶段耗时与总计到 stderr。
    pub(super) fn report(&self) {
        let total = self.last.duration_since(self.start).as_secs_f64() * 1000.0;
        let body = self
            .stages
            .iter()
            .map(|(s, elapsed, _, _)| format!("{s}={:.2}ms", elapsed.as_secs_f64() * 1000.0))
            .collect::<Vec<_>>()
            .join("  ");
        eprintln!(
            "[计时] {} {body}  {}总计={total:.2}ms",
            self.label, self.label
        );
        for (stage, elapsed, before, after) in &self.stages {
            emit_solver_stage("shift_pipeline", stage, "ok", *elapsed, *before, *after);
            emit_resolve_stage(
                "shift_pipeline_resolve",
                stage,
                "ok",
                *elapsed,
                *before,
                *after,
            );
        }
        emit_solver_stage(
            "shift_pipeline",
            "total",
            "ok",
            self.last.duration_since(self.start),
            self.start_metrics,
            self.last_metrics,
        );
    }
}
