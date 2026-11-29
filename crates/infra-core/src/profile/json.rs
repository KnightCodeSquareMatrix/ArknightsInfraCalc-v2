use super::counters::{OperationMetrics, SolverPerfSnapshot};
use super::trace::{duration_nanos, PerfTraceState, STAGE_LABELS};

pub(super) fn flush_perf_trace(state: PerfTraceState) {
    // Stop the request/run clock before any diagnostic allocation, formatting or I/O.
    let elapsed_nanos = duration_nanos(state.started.elapsed());
    let stages: Vec<_> = state
        .stages
        .iter()
        .enumerate()
        .filter(|(_, totals)| totals.calls != 0)
        .map(|(id, totals)| {
            let (scope, stage) = STAGE_LABELS
                .get(id)
                .copied()
                .unwrap_or(("overflow", "unknown"));
            serde_json::json!({
                "stage_id": id,
                "scope": scope,
                "stage": stage,
                "calls": totals.calls,
                "errors": totals.errors,
                "elapsed_ms": nanos_ms(totals.elapsed_nanos),
                "metrics": snapshot_json(totals.metrics),
            })
        })
        .collect();
    let mut summary = serde_json::json!({
        "schema_version": 2,
        "event": "solver_summary",
        "trace_id": state.trace_id,
        "layout": state.layout,
        "operbox": state.operbox,
        "elapsed_ms": nanos_ms(elapsed_nanos),
        "elapsed_boundary": "trace_start_to_before_perf_format",
        "timing": "inclusive_non_additive",
        "metrics": snapshot_json(state.metrics),
        "stages": stages,
    });
    if let Some(details) = state.details {
        summary["details"] = serde_json::Value::Array(
            details
                .into_iter()
                .map(|event| {
                    serde_json::json!({
                        "stage_id": event.stage_id,
                        "scope": event.scope,
                        "stage": event.stage,
                        "status": event.status,
                        "elapsed_nanos": event.elapsed_nanos,
                        "elapsed_ms": nanos_ms(event.elapsed_nanos),
                        "metrics": snapshot_json(event.metrics),
                    })
                })
                .collect(),
        );
    }
    // Ignore stderr failure: diagnostics must not turn a completed solve into a failure.
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "[perf] {summary}");
}

fn snapshot_json(metrics: SolverPerfSnapshot) -> serde_json::Value {
    let mut operations = serde_json::Map::new();
    for (name, operation) in [
        ("resolve", metrics.resolve),
        ("control", metrics.control),
        ("trade", metrics.trade),
        ("manufacture", metrics.manufacture),
        ("power", metrics.power),
    ] {
        if operation != OperationMetrics::default() {
            operations.insert(name.to_string(), operation_json(operation));
        }
    }
    serde_json::Value::Object(operations)
}

fn retain_nonzero_metrics(value: &mut serde_json::Value) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|_, value| value.as_f64() != Some(0.0));
    }
}

fn operation_json(metrics: OperationMetrics) -> serde_json::Value {
    let mut result = serde_json::json!({
        "calls": metrics.calls,
        "wall_ms": nanos_ms(metrics.wall_nanos),
        "workforce_ms": nanos_ms(metrics.workforce_nanos),
        "layout_ms": nanos_ms(metrics.layout_nanos),
        "mechanics_ms": nanos_ms(metrics.mechanics_nanos),
        "cross_facility_ms": nanos_ms(metrics.cross_facility_nanos),
        "support_ms": nanos_ms(metrics.support_nanos),
        "support_registry_load_ms": nanos_ms(metrics.support_registry_load_nanos),
        "room_materialize_ms": nanos_ms(metrics.room_materialize_nanos),
        "support_registry_loads": metrics.support_registry_loads,
        "layout_clones": metrics.layout_clones,
        "blueprint_clones": metrics.blueprint_clones,
        "assignment_clones": metrics.assignment_clones,
        "room_context_clones": metrics.room_context_clones,
        "support_registry_parses": metrics.support_registry_parses,
        "prepare_ms": nanos_ms(metrics.prepare_nanos),
        "memo_key_prepare_ms": nanos_ms(metrics.memo_key_prepare_nanos),
        "evaluate_ms": nanos_ms(metrics.evaluate_nanos),
        "sort_topk_ms": nanos_ms(metrics.sort_topk_nanos),
        "generated_combinations": metrics.generated_combinations,
        "candidate_attempts": metrics.candidate_attempts,
        "accepted_hits": metrics.accepted_hits,
        "selected_assignments": metrics.selected_assignments,
        "memo_hits": metrics.memo_hits,
        "memo_misses": metrics.memo_misses,
        "live_calls": metrics.live_calls,
        "actual_trade_solves": metrics.actual_trade_solves,
        "actual_exclusive_checks": metrics.actual_exclusive_checks,
        "actual_shortcut_json_loads": metrics.actual_shortcut_json_loads,
    });
    retain_nonzero_metrics(&mut result);
    result
}

fn nanos_ms(nanos: u64) -> f64 {
    (nanos as f64 / 1_000_000.0 * 1000.0).round() / 1000.0
}
