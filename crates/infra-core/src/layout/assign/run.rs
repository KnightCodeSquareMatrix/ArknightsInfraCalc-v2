//! 单班填房内部运行上下文（ADR 0001 决策 A / `AssignmentRun` 不变式）。
//!
//! 收敛不可变上下文引用与完整可变候选状态 [`CandidateState`]，
//! 提供 `resolve_snapshot`、`try_candidate`、`mark_production_dirty` 与
//! `ensure_production_snapshots_fresh` 等 helper。
//! 本结构只用于 `layout::assign` 内部，不对外暴露，也不承载机制公式。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::assignment::BaseAssignment;
use crate::layout::blueprint::{BaseBlueprint, FacilityKind};
use crate::layout::context::LayoutContext;
use crate::layout::orchestrate::DeferredControlClaim;
use crate::layout::resolve::resolve_layout_snapshot;
use crate::layout::OccupancyState;
use crate::operbox::OperBox;
use crate::profile::{
    emit_resolve_stage, emit_solver_stage, solver_perf_snapshot, SolverPerfSnapshot,
};
use crate::skill_table::SkillTable;

use super::AssignBaseOptions;

/// 单班流水线内的完整可变候选试算单元（克隆/回滚/缓存恢复的最小边界）。
#[derive(Clone)]
pub(super) struct CandidateState {
    pub assignment: BaseAssignment,
    pub occupancy: OccupancyState,
    pub resolved_deferred_control_claim: Option<DeferredControlClaim>,
    pub deferred_monster_provider_active: bool,
    /// `(required, excluded)` 动态中枢集合；与 `occupancy` 中
    /// `BranchDisableScope::Facility(FacilityKind::ControlCenter)` 保持同步。
    pub peak_control_dynamic_set: Option<(HashSet<String>, HashSet<String>)>,
    pub peak_control_saileach_best_office_pct: Option<f64>,
    /// 尚未落位的办公室提名（仅在终态落位或临时评分副本上落位）。
    pub nomination: Option<super::office_control::Nomination>,
    /// 生产域效率快照脏标记；任何影响结算输入的落位/撤岗/换房均置 `true`。
    pub production_dirty: bool,
}

/// 单班填房运行上下文：`state` 是流水线推进中的完整可变候选状态。
#[derive(Clone)]
pub(super) struct AssignmentRun<'a> {
    pub blueprint: &'a BaseBlueprint,
    pub operbox: &'a OperBox,
    pub instances: &'a OperatorInstances,
    pub table: &'a SkillTable,
    pub options: &'a AssignBaseOptions,
    /// Plan/seed members precede the temporary deferred provider and ordinary fill.
    pub control_prefix_names: HashSet<String>,
    pub state: CandidateState,
}

impl<'a> AssignmentRun<'a> {
    pub(super) fn new(
        blueprint: &'a BaseBlueprint,
        operbox: &'a OperBox,
        instances: &'a OperatorInstances,
        table: &'a SkillTable,
        options: &'a AssignBaseOptions,
        assignment: BaseAssignment,
        occupancy: OccupancyState,
    ) -> Self {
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
            control_prefix_names,
            state: CandidateState {
                assignment,
                occupancy,
                resolved_deferred_control_claim: None,
                deferred_monster_provider_active: false,
                peak_control_dynamic_set: None,
                peak_control_saileach_best_office_pct: None,
                nomination: None,
                production_dirty: true,
            },
        }
    }

    /// 保守标脏全部生产相关（贸易/制造）效率快照，并清空残留在这些房间上的旧中间快照；
    /// 保留发电站快照以免在非 `auto_rotation` 下丢失充能展示。
    pub(super) fn mark_production_dirty(&mut self) {
        self.state.production_dirty = true;
        for room in &self.blueprint.rooms {
            if matches!(room.kind, FacilityKind::TradePost | FacilityKind::Factory) {
                self.state.assignment.clear_room_efficiency(&room.id);
            }
        }
    }

    /// 若生产快照处于脏态，则在当前完整编制上重算全部贸易/制造效率快照并清脏。
    pub(super) fn ensure_production_snapshots_fresh(&mut self) -> Result<()> {
        if self.state.production_dirty {
            super::refresh_production_efficiency_snapshots(
                self.blueprint,
                &mut self.state.assignment,
                self.instances,
                self.table,
                self.options,
            )?;
            self.state.production_dirty = false;
        }
        Ok(())
    }

    /// 取当前编制的 layout 快照。
    ///
    /// `with_table = false` 复刻流水线首个 producer 快照（仅 instances，不传 skill table）；
    /// `with_table = true` 复刻后续 consumer 搜索前的快照（含 skill table 解析效率）。
    pub(super) fn resolve_snapshot(&self, with_table: bool) -> Result<LayoutContext> {
        if !self.options.auto_rotation {
            return resolve_work_layout(
                self.blueprint,
                &self.state.assignment,
                self.operbox,
                self.instances,
                self.table,
                self.options,
                &self.state.occupancy,
                false,
            );
        }
        let table = if with_table { Some(self.table) } else { None };
        let mood = self.options.effective_mood()?;
        resolve_layout_snapshot(
            self.blueprint,
            &self.state.assignment,
            Some(self.instances),
            table,
            mood,
        )
    }

    /// Run a local selection attempt against a clone of `CandidateState`. `Ok(false)` rolls it back;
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

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_work_layout(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    occupancy: &OccupancyState,
    assume_four_durin: bool,
) -> Result<LayoutContext> {
    resolve_work_layout_with_projection(
        blueprint,
        assignment,
        operbox,
        instances,
        table,
        options,
        occupancy,
        assume_four_durin,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_work_layout_for_trade(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    occupancy: &OccupancyState,
    assume_four_durin: bool,
) -> Result<LayoutContext> {
    resolve_work_layout_with_projection(
        blueprint,
        assignment,
        operbox,
        instances,
        table,
        options,
        occupancy,
        assume_four_durin,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_work_layout_with_projection(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    options: &AssignBaseOptions,
    occupancy: &OccupancyState,
    assume_four_durin: bool,
    project_rosemary_for_trade: bool,
) -> Result<LayoutContext> {
    crate::layout::resolve::resolve_layout_snapshot_with_optimistic_supports(
        blueprint,
        assignment,
        operbox,
        instances,
        table,
        options.effective_mood()?,
        options.support_combinations_enable,
        options.auto_rotation,
        &occupancy.project_blocking_names(None),
        assume_four_durin,
        project_rosemary_for_trade
            && crate::layout::deferred_support::perception_projection_is_eligible(),
    )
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
