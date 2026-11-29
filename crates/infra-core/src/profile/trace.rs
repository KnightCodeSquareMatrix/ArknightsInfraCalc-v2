use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::counters::{
    start_hot_path_batch, HotPathBatchGuard, HotPathCounters, ResolvePhase, SearchOperation,
    SearchPhaseDurations, SolverPerfSnapshot,
};
use super::json::flush_perf_trace;

// IDs are stable within diagnostic schema v2; the final slot safely combines unknown labels.
pub(super) const STAGE_LABELS: [(&str, &str); 66] = [
    ("search", "control"),
    ("search", "trade"),
    ("search", "manufacture"),
    ("search", "power"),
    ("shift", "plan_build"),
    ("shift", "pipeline"),
    ("shift_pipeline", "plan_execute"),
    ("shift_pipeline", "pool_build"),
    ("shift_pipeline", "peak_prepare_control"),
    ("shift_pipeline", "peak_prefixes"),
    ("shift_pipeline", "final_snapshot_refresh"),
    ("shift_pipeline", "meeting_fill"),
    ("shift_pipeline", "stable_sort"),
    ("shift_pipeline", "total"),
    ("shift_pipeline_resolve", "plan_execute"),
    ("shift_pipeline_resolve", "pool_build"),
    ("shift_pipeline_resolve", "peak_prepare_control"),
    ("shift_pipeline_resolve", "peak_prefixes"),
    ("shift_pipeline_resolve", "final_snapshot_refresh"),
    ("shift_pipeline_resolve", "meeting_fill"),
    ("shift_pipeline_resolve", "stable_sort"),
    ("rotation_finalize", "dorm_prepare"),
    ("rotation_finalize", "rescore"),
    ("rotation_finalize", "dorm_assign_and_totals"),
    ("rotation_finalize", "invariants"),
    ("rotation_finalize", "total"),
    ("rotation_resolve", "total"),
    ("rotation", "total"),
    ("rotation_abc", "shift_1"),
    ("rotation_abc", "shift_2"),
    ("rotation_abc", "shift_3"),
    ("rotation_abc", "peak"),
    ("rotation_abc", "shared_pool_split"),
    ("rotation_abc", "gamma"),
    ("rotation_abc", "shifts_and_postprocess"),
    ("rotation_abc", "total"),
    ("plan_cli", "resource_load"),
    ("plan_cli", "compute_plan"),
    ("plan_cli", "prefix_shadow"),
    ("plan_cli", "output_serialize_write"),
    ("plan_compute", "total"),
    ("plan_compute", "current_probe"),
    ("plan_compute", "explicit_invariants"),
    ("plan_compute", "profile_baseline"),
    ("plan_compute", "maa_build"),
    ("plan_compute_resolve", "current_probe"),
    ("serve_request", "request_parse"),
    ("serve_request", "request_total"),
    ("rotation_abc_candidate", "N"),
    ("rotation_abc_candidate", "A"),
    ("rotation_abc_candidate", "B"),
    ("rotation_abc_control_rebuild", "attempt_0"),
    ("rotation_abc_control_rebuild", "attempt_1"),
    ("rotation_abc_control_rebuild", "attempt_2"),
    ("rotation_abc_control_rebuild", "attempt_3"),
    ("rotation_abc", "gamma_h1"),
    ("rotation_abc", "gamma_h2"),
    ("rotation_abc", "abyssal_backup"),
    ("rotation_abc", "fiammetta_backup"),
    ("rotation_abc", "originium_pair"),
    ("rotation_backup", "disjoint"),
    ("search", "trade_allocation"),
    ("shift", "trade_plan_variants"),
    ("shift_pipeline", "trade_joint_fill"),
    ("office_control", "paper_choice"),
    ("office_control", "occupancy_retry"),
];
const OVERFLOW_STAGE_ID: usize = STAGE_LABELS.len();
const STAGE_SLOT_COUNT: usize = STAGE_LABELS.len() + 1;

fn stage_id(scope: &str, stage: &str) -> usize {
    match (scope, stage) {
        ("search", "trade_allocation") => 61,
        ("shift", "trade_plan_variants") => 62,
        ("shift_pipeline", "trade_joint_fill") => 63,
        ("office_control", "paper_choice") => 64,
        ("office_control", "occupancy_retry") => 65,
        ("search", "control") => 0,
        ("search", "trade") => 1,
        ("search", "manufacture") => 2,
        ("search", "power") => 3,
        ("shift", "plan_build") => 4,
        ("shift", "pipeline") => 5,
        ("shift_pipeline", "plan_execute") => 6,
        ("shift_pipeline", "pool_build") => 7,
        ("shift_pipeline", "peak_prepare_control") => 8,
        ("shift_pipeline", "peak_prefixes") => 9,
        ("shift_pipeline", "final_snapshot_refresh") => 10,
        ("shift_pipeline", "meeting_fill") => 11,
        ("shift_pipeline", "stable_sort") => 12,
        ("shift_pipeline", "total") => 13,
        ("shift_pipeline_resolve", "plan_execute") => 14,
        ("shift_pipeline_resolve", "pool_build") => 15,
        ("shift_pipeline_resolve", "peak_prepare_control") => 16,
        ("shift_pipeline_resolve", "peak_prefixes") => 17,
        ("shift_pipeline_resolve", "final_snapshot_refresh") => 18,
        ("shift_pipeline_resolve", "meeting_fill") => 19,
        ("shift_pipeline_resolve", "stable_sort") => 20,
        ("rotation_finalize", "dorm_prepare") => 21,
        ("rotation_finalize", "rescore") => 22,
        ("rotation_finalize", "dorm_assign_and_totals") => 23,
        ("rotation_finalize", "invariants") => 24,
        ("rotation_finalize", "total") => 25,
        ("rotation_resolve", "total") => 26,
        ("rotation", "total") => 27,
        ("rotation_abc", "shift_1") => 28,
        ("rotation_abc", "shift_2") => 29,
        ("rotation_abc", "shift_3") => 30,
        ("rotation_abc", "peak") => 31,
        ("rotation_abc", "shared_pool_split") => 32,
        ("rotation_abc", "gamma") => 33,
        ("rotation_abc", "shifts_and_postprocess") => 34,
        ("rotation_abc", "total") => 35,
        ("plan_cli", "resource_load") => 36,
        ("plan_cli", "compute_plan") => 37,
        ("plan_cli", "prefix_shadow") => 38,
        ("plan_cli", "output_serialize_write") => 39,
        ("plan_compute", "total") => 40,
        ("plan_compute", "current_probe") => 41,
        ("plan_compute", "explicit_invariants") => 42,
        ("plan_compute", "profile_baseline") => 43,
        ("plan_compute", "maa_build") => 44,
        ("plan_compute_resolve", "current_probe") => 45,
        ("serve_request", "request_parse") => 46,
        ("serve_request", "request_total") => 47,
        ("rotation_abc_candidate", "N") => 48,
        ("rotation_abc_candidate", "A") => 49,
        ("rotation_abc_candidate", "B") => 50,
        ("rotation_abc_control_rebuild", "attempt_0") => 51,
        ("rotation_abc_control_rebuild", "attempt_1") => 52,
        ("rotation_abc_control_rebuild", "attempt_2") => 53,
        ("rotation_abc_control_rebuild", "attempt_3") => 54,
        ("rotation_abc", "gamma_h1") => 55,
        ("rotation_abc", "gamma_h2") => 56,
        ("rotation_abc", "abyssal_backup") => 57,
        ("rotation_abc", "fiammetta_backup") => 58,
        ("rotation_abc", "originium_pair") => 59,
        ("rotation_backup", "disjoint") => 60,
        _ => OVERFLOW_STAGE_ID,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct StageTotals {
    pub(super) calls: u64,
    pub(super) errors: u64,
    pub(super) elapsed_nanos: u64,
    pub(super) metrics: SolverPerfSnapshot,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RawStageEvent {
    pub(super) stage_id: usize,
    pub(super) scope: &'static str,
    pub(super) stage: &'static str,
    pub(super) status: &'static str,
    pub(super) elapsed_nanos: u64,
    pub(super) metrics: SolverPerfSnapshot,
}

#[derive(Debug)]
pub(super) struct PerfTraceState {
    pub(super) trace_id: u64,
    pub(super) layout: String,
    pub(super) operbox: String,
    pub(super) started: Instant,
    pub(super) metrics: SolverPerfSnapshot,
    pub(super) resolve_depth: u32,
    pub(super) stages: Box<[StageTotals; STAGE_SLOT_COUNT]>,
    pub(super) details: Option<Vec<RawStageEvent>>,
}

impl PerfTraceState {
    fn record_stage(&mut self, event: RawStageEvent) {
        let totals = &mut self.stages[event.stage_id];
        totals.calls = totals.calls.saturating_add(1);
        totals.errors = totals
            .errors
            .saturating_add(u64::from(event.status == "error"));
        totals.elapsed_nanos = totals.elapsed_nanos.saturating_add(event.elapsed_nanos);
        totals.metrics.accumulate(event.metrics);
        if let Some(details) = self.details.as_mut() {
            details.push(event);
        }
    }
}

thread_local! {
    static PERF_TRACE: RefCell<Option<PerfTraceState>> = const { RefCell::new(None) };
}

static NEXT_TRACE_ID: AtomicU64 = AtomicU64::new(1);
static SOLVER_PERF_ENABLED: AtomicBool = AtomicBool::new(true);
static SOLVER_PERF_DETAIL_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_solver_perf_detail_enabled(enabled: bool) {
    SOLVER_PERF_DETAIL_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn set_solver_perf_enabled(enabled: bool) {
    SOLVER_PERF_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Restores the previous request-local trace even when the measured operation returns early.
pub struct SolverPerfTraceGuard {
    previous: Option<PerfTraceState>,
    owns_trace: bool,
}

impl Drop for SolverPerfTraceGuard {
    fn drop(&mut self) {
        if self.owns_trace {
            // Release the RefCell borrow before flushing or dropping the completed state.
            let completed = PERF_TRACE
                .with(|trace| std::mem::replace(&mut *trace.borrow_mut(), self.previous.take()));
            if let Some(state) = completed {
                flush_perf_trace(state);
            }
        }
    }
}

pub fn start_solver_perf_trace(layout: &str, operbox: &str) -> SolverPerfTraceGuard {
    if !SOLVER_PERF_ENABLED.load(Ordering::Relaxed) {
        return SolverPerfTraceGuard {
            previous: None,
            owns_trace: false,
        };
    }
    let state = PerfTraceState {
        trace_id: NEXT_TRACE_ID.fetch_add(1, Ordering::Relaxed),
        layout: layout.to_string(),
        operbox: operbox.to_string(),
        started: Instant::now(),
        metrics: SolverPerfSnapshot::default(),
        resolve_depth: 0,
        stages: Box::new([StageTotals::default(); STAGE_SLOT_COUNT]),
        details: SOLVER_PERF_DETAIL_ENABLED
            .load(Ordering::Relaxed)
            .then(Vec::new),
    };
    let previous = PERF_TRACE.with(|trace| trace.borrow_mut().replace(state));
    SolverPerfTraceGuard {
        previous,
        owns_trace: true,
    }
}

pub fn ensure_solver_perf_trace(layout: &str, operbox: &str) -> SolverPerfTraceGuard {
    if PERF_TRACE.with(|trace| trace.borrow().is_some()) {
        update_solver_perf_trace_labels(layout, operbox);
        SolverPerfTraceGuard {
            previous: None,
            owns_trace: false,
        }
    } else {
        start_solver_perf_trace(layout, operbox)
    }
}

pub fn update_solver_perf_trace_labels(layout: &str, operbox: &str) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        state.layout = layout.to_string();
        state.operbox = operbox.to_string();
    });
}

pub fn solver_perf_snapshot() -> SolverPerfSnapshot {
    PERF_TRACE.with(|trace| {
        trace
            .borrow()
            .as_ref()
            .map(|state| state.metrics)
            .unwrap_or_default()
    })
}

pub struct ResolvePerfGuard {
    active: bool,
}

pub fn begin_resolve_perf() -> ResolvePerfGuard {
    let active = PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return false;
        };
        state.resolve_depth = state.resolve_depth.saturating_add(1);
        true
    });
    ResolvePerfGuard { active }
}

impl Drop for ResolvePerfGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        PERF_TRACE.with(|trace| {
            if let Some(state) = trace.borrow_mut().as_mut() {
                state.resolve_depth = state.resolve_depth.saturating_sub(1);
            }
        });
    }
}

pub fn record_resolve(elapsed: Duration) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        state.metrics.resolve.calls += 1;
        state.metrics.resolve.wall_nanos = state
            .metrics
            .resolve
            .wall_nanos
            .saturating_add(duration_nanos(elapsed));
    });
}

pub fn record_resolve_phase(phase: ResolvePhase, elapsed: Duration) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        let target = match phase {
            ResolvePhase::Workforce => &mut state.metrics.resolve.workforce_nanos,
            ResolvePhase::Layout => &mut state.metrics.resolve.layout_nanos,
            ResolvePhase::Mechanics => &mut state.metrics.resolve.mechanics_nanos,
            ResolvePhase::CrossFacility => &mut state.metrics.resolve.cross_facility_nanos,
            ResolvePhase::Support => &mut state.metrics.resolve.support_nanos,
            ResolvePhase::RoomMaterialize => &mut state.metrics.resolve.room_materialize_nanos,
        };
        *target = target.saturating_add(duration_nanos(elapsed));
    });
}

pub fn record_resolve_construction(
    support_registry_loads: u64,
    layout_clones: u64,
    blueprint_clones: u64,
    assignment_clones: u64,
    room_context_clones: u64,
) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        let metrics = &mut state.metrics.resolve;
        metrics.support_registry_loads = metrics
            .support_registry_loads
            .saturating_add(support_registry_loads);
        metrics.layout_clones = metrics.layout_clones.saturating_add(layout_clones);
        metrics.blueprint_clones = metrics.blueprint_clones.saturating_add(blueprint_clones);
        metrics.assignment_clones = metrics.assignment_clones.saturating_add(assignment_clones);
        metrics.room_context_clones = metrics
            .room_context_clones
            .saturating_add(room_context_clones);
    });
}

pub fn record_support_registry_access() {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        if state.resolve_depth == 0 {
            return;
        }
        state.metrics.resolve.support_registry_loads = state
            .metrics
            .resolve
            .support_registry_loads
            .saturating_add(1);
    });
}

pub fn record_support_registry_parse(elapsed: Duration) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        if state.resolve_depth == 0 {
            return;
        }
        state.metrics.resolve.support_registry_parses = state
            .metrics
            .resolve
            .support_registry_parses
            .saturating_add(1);
        state.metrics.resolve.support_registry_load_nanos = state
            .metrics
            .resolve
            .support_registry_load_nanos
            .saturating_add(duration_nanos(elapsed));
    });
}

pub fn record_search(
    operation: SearchOperation,
    elapsed: Duration,
    generated_combinations: u64,
    candidate_attempts: u64,
    accepted_hits: u64,
    selected_assignments: u64,
    live_search: bool,
    phases: SearchPhaseDurations,
) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        let metrics = match operation {
            SearchOperation::Control => &mut state.metrics.control,
            SearchOperation::Trade => &mut state.metrics.trade,
            SearchOperation::Manufacture => &mut state.metrics.manufacture,
            SearchOperation::Power => &mut state.metrics.power,
        };
        metrics.calls += 1;
        metrics.wall_nanos = metrics.wall_nanos.saturating_add(duration_nanos(elapsed));
        metrics.prepare_nanos = metrics
            .prepare_nanos
            .saturating_add(duration_nanos(phases.prepare));
        metrics.evaluate_nanos = metrics
            .evaluate_nanos
            .saturating_add(duration_nanos(phases.evaluate));
        metrics.sort_topk_nanos = metrics
            .sort_topk_nanos
            .saturating_add(duration_nanos(phases.sort_topk));
        metrics.generated_combinations = metrics
            .generated_combinations
            .saturating_add(generated_combinations);
        metrics.candidate_attempts = metrics
            .candidate_attempts
            .saturating_add(candidate_attempts);
        metrics.accepted_hits = metrics.accepted_hits.saturating_add(accepted_hits);
        metrics.selected_assignments = metrics
            .selected_assignments
            .saturating_add(selected_assignments);
        if live_search {
            metrics.live_calls += 1;
        }
    });
}

/// Captures leaf-search failures before `?` returns from a solver path.
pub struct SearchPerfGuard {
    operation: SearchOperation,
    started: Instant,
    before: SolverPerfSnapshot,
    generated_combinations: u64,
    candidate_attempts: u64,
    accepted_hits: u64,
    selected_assignments: u64,
    phases: SearchPhaseDurations,
    memo_key_prepare: Duration,
    memo_hit: Option<bool>,
    live_started: bool,
    finished: bool,
    hot_path_totals: Option<Arc<HotPathCounters>>,
    hot_path_batch: Option<HotPathBatchGuard>,
}

pub fn start_search_perf(operation: SearchOperation) -> SearchPerfGuard {
    let hot_path_totals = matches!(
        operation,
        SearchOperation::Trade | SearchOperation::Manufacture
    )
    .then(|| Arc::new(HotPathCounters::default()));
    let hot_path_batch = hot_path_totals
        .as_ref()
        .map(|totals| start_hot_path_batch(Arc::clone(totals)));
    SearchPerfGuard {
        operation,
        started: Instant::now(),
        before: solver_perf_snapshot(),
        generated_combinations: 0,
        candidate_attempts: 0,
        accepted_hits: 0,
        selected_assignments: 0,
        phases: SearchPhaseDurations::default(),
        memo_key_prepare: Duration::ZERO,
        memo_hit: None,
        live_started: false,
        finished: false,
        hot_path_totals,
        hot_path_batch,
    }
}

impl SearchPerfGuard {
    /// 叶入口只记录一次数字；None 表示查询不具备缓存资格或键编码失败。
    pub fn set_memo_lookup(&mut self, key_prepare: Duration, hit: Option<bool>) {
        self.memo_key_prepare = key_prepare;
        self.memo_hit = hit;
    }

    /// Share numeric counts explicitly with Rayon tasks; request TLS is not inherited.
    pub fn hot_path_batch_counters(&self) -> Arc<HotPathCounters> {
        Arc::clone(
            self.hot_path_totals
                .as_ref()
                .expect("trade/manufacture search batch"),
        )
    }

    pub fn mark_live_started(&mut self) {
        self.live_started = true;
    }

    pub fn set_progress(
        &mut self,
        generated_combinations: u64,
        candidate_attempts: u64,
        accepted_hits: u64,
        phases: SearchPhaseDurations,
    ) {
        self.generated_combinations = generated_combinations;
        self.candidate_attempts = candidate_attempts;
        self.accepted_hits = accepted_hits;
        self.phases = phases;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &mut self,
        generated_combinations: u64,
        candidate_attempts: u64,
        accepted_hits: u64,
        selected_assignments: u64,
        phases: SearchPhaseDurations,
    ) {
        self.generated_combinations = generated_combinations;
        self.candidate_attempts = candidate_attempts;
        self.accepted_hits = accepted_hits;
        self.selected_assignments = selected_assignments;
        self.phases = phases;
        self.record();
        emit_solver_stage_metrics(
            "search",
            search_operation_name(self.operation),
            "ok",
            self.started.elapsed(),
            self.before,
            solver_perf_snapshot(),
        );
        self.finished = true;
    }

    fn record(&mut self) {
        // Rayon collection has dropped every task guard. Flush serial entries before
        // sampling totals, including preparation failures and full materialization.
        drop(self.hot_path_batch.take());
        PERF_TRACE.with(|trace| {
            if let Some(state) = trace.borrow_mut().as_mut() {
                let metrics = match self.operation {
                    SearchOperation::Trade => &mut state.metrics.trade,
                    SearchOperation::Manufacture => &mut state.metrics.manufacture,
                    SearchOperation::Control => &mut state.metrics.control,
                    SearchOperation::Power => &mut state.metrics.power,
                };
                metrics.memo_key_prepare_nanos = metrics
                    .memo_key_prepare_nanos
                    .saturating_add(duration_nanos(self.memo_key_prepare));
                match self.memo_hit {
                    Some(true) => metrics.memo_hits = metrics.memo_hits.saturating_add(1),
                    Some(false) => metrics.memo_misses = metrics.memo_misses.saturating_add(1),
                    None => {}
                }
            }
        });
        if let Some(totals) = self.hot_path_totals.as_ref() {
            let counts = totals.snapshot();
            PERF_TRACE.with(|trace| {
                if let Some(state) = trace.borrow_mut().as_mut() {
                    let metrics = match self.operation {
                        SearchOperation::Trade => &mut state.metrics.trade,
                        SearchOperation::Manufacture => &mut state.metrics.manufacture,
                        SearchOperation::Control => &mut state.metrics.control,
                        SearchOperation::Power => &mut state.metrics.power,
                    };
                    metrics.actual_trade_solves = metrics
                        .actual_trade_solves
                        .saturating_add(counts.trade_solves);
                    metrics.actual_exclusive_checks = metrics
                        .actual_exclusive_checks
                        .saturating_add(counts.exclusive_checks);
                    metrics.actual_shortcut_json_loads = metrics
                        .actual_shortcut_json_loads
                        .saturating_add(counts.shortcut_json_loads);
                }
            });
        }
        record_search(
            self.operation,
            self.started.elapsed(),
            self.generated_combinations,
            self.candidate_attempts,
            self.accepted_hits,
            self.selected_assignments,
            self.live_started,
            self.phases,
        );
    }
}

impl Drop for SearchPerfGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.record();
        emit_solver_stage_metrics(
            "search",
            search_operation_name(self.operation),
            "error",
            self.started.elapsed(),
            self.before,
            solver_perf_snapshot(),
        );
    }
}

/// Main-thread inclusive stage timing and operation delta. Mark successful exit
/// explicitly; unwinding and early error returns still record the entered stage.
pub struct SolverStageGuard {
    scope: &'static str,
    stage: &'static str,
    started: Instant,
    before: SolverPerfSnapshot,
    status: &'static str,
}

pub fn start_solver_stage(scope: &'static str, stage: &'static str) -> SolverStageGuard {
    SolverStageGuard {
        scope,
        stage,
        started: Instant::now(),
        before: solver_perf_snapshot(),
        status: "error",
    }
}

impl SolverStageGuard {
    pub fn finish(&mut self) {
        self.status = "ok";
    }

    pub fn record_result<T, E>(&mut self, result: &Result<T, E>) {
        if result.is_ok() {
            self.finish();
        }
    }
}

impl Drop for SolverStageGuard {
    fn drop(&mut self) {
        emit_solver_stage_metrics(
            self.scope,
            self.stage,
            self.status,
            self.started.elapsed(),
            self.before,
            solver_perf_snapshot(),
        );
    }
}

pub fn emit_solver_stage(
    scope: &'static str,
    stage: &'static str,
    status: &'static str,
    elapsed: Duration,
    before: SolverPerfSnapshot,
    after: SolverPerfSnapshot,
) {
    emit_solver_stage_metrics(scope, stage, status, elapsed, before, after);
}

pub fn emit_solver_stage_metrics(
    scope: &'static str,
    stage: &'static str,
    status: &'static str,
    elapsed: Duration,
    before: SolverPerfSnapshot,
    after: SolverPerfSnapshot,
) {
    record_stage_event(scope, stage, status, elapsed, after.delta(before));
}

pub fn emit_resolve_stage(
    scope: &'static str,
    stage: &'static str,
    status: &'static str,
    elapsed: Duration,
    before: SolverPerfSnapshot,
    after: SolverPerfSnapshot,
) {
    let resolve = after.delta(before).resolve;
    if resolve.calls == 0 {
        return;
    }
    record_stage_event(
        scope,
        stage,
        status,
        elapsed,
        SolverPerfSnapshot {
            resolve,
            ..SolverPerfSnapshot::default()
        },
    );
}

fn record_stage_event(
    scope: &'static str,
    stage: &'static str,
    status: &'static str,
    elapsed: Duration,
    metrics: SolverPerfSnapshot,
) {
    PERF_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let Some(state) = trace.as_mut() else {
            return;
        };
        state.record_stage(RawStageEvent {
            stage_id: stage_id(scope, stage),
            scope,
            stage,
            status,
            elapsed_nanos: duration_nanos(elapsed),
            metrics,
        });
    });
}

fn search_operation_name(operation: SearchOperation) -> &'static str {
    match operation {
        SearchOperation::Control => "control",
        SearchOperation::Trade => "trade",
        SearchOperation::Manufacture => "manufacture",
        SearchOperation::Power => "power",
    }
}

pub(super) fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
