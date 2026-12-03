mod counters;
mod json;
mod trace;

pub use counters::{
    hot_path_snapshot, record_exclusive_check, record_shortcut_json_load, record_trade_solve,
    reset_hot_path_counters, start_hot_path_batch, start_hot_path_batch_scope, HotPathBatchGuard,
    HotPathBatchScopeGuard, HotPathCounters, HotPathSnapshot, OperationMetrics, ResolvePhase,
    SearchOperation, SearchPhaseDurations, SolverPerfSnapshot,
};
pub use trace::{
    begin_resolve_perf, emit_resolve_stage, emit_solver_stage, emit_solver_stage_metrics,
    ensure_solver_perf_trace, record_resolve, record_resolve_construction, record_resolve_phase,
    record_search, record_support_registry_access, record_support_registry_parse,
    set_solver_perf_detail_enabled, set_solver_perf_enabled, solver_perf_snapshot,
    start_search_perf, start_solver_perf_trace, start_solver_stage,
    update_solver_perf_trace_labels, ResolvePerfGuard, SearchPerfGuard, SolverPerfTraceGuard,
    SolverStageGuard,
};
