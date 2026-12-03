use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 轻量运行时计数器，供 `infra-cli profile` 对比优化前后热路径行为。
#[derive(Debug, Default)]
pub struct HotPathCounters {
    pub shortcut_json_loads: AtomicU64,
    pub exclusive_checks: AtomicU64,
    pub trade_solves: AtomicU64,
}

static COUNTERS: HotPathCounters = HotPathCounters {
    shortcut_json_loads: AtomicU64::new(0),
    exclusive_checks: AtomicU64::new(0),
    trade_solves: AtomicU64::new(0),
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HotPathSnapshot {
    pub shortcut_json_loads: u64,
    pub exclusive_checks: u64,
    pub trade_solves: u64,
}

pub fn reset_hot_path_counters() {
    COUNTERS.shortcut_json_loads.store(0, Ordering::Relaxed);
    COUNTERS.exclusive_checks.store(0, Ordering::Relaxed);
    COUNTERS.trade_solves.store(0, Ordering::Relaxed);
}

pub fn hot_path_snapshot() -> HotPathSnapshot {
    HotPathSnapshot {
        shortcut_json_loads: COUNTERS.shortcut_json_loads.load(Ordering::Relaxed),
        exclusive_checks: COUNTERS.exclusive_checks.load(Ordering::Relaxed),
        trade_solves: COUNTERS.trade_solves.load(Ordering::Relaxed),
    }
}

thread_local! {
    // No atomics, allocation, or request trace borrow at actual solver/check entry.
    static HOT_PATH_BATCH: Cell<Option<HotPathSnapshot>> = const { Cell::new(None) };
}

#[inline]
pub fn record_shortcut_json_load() {
    HOT_PATH_BATCH.with(|batch| {
        if let Some(mut counts) = batch.get() {
            counts.shortcut_json_loads += 1;
            batch.set(Some(counts));
        } else {
            COUNTERS.shortcut_json_loads.fetch_add(1, Ordering::Relaxed);
        }
    });
}

#[inline]
pub fn record_exclusive_check() {
    HOT_PATH_BATCH.with(|batch| {
        if let Some(mut counts) = batch.get() {
            counts.exclusive_checks += 1;
            batch.set(Some(counts));
        } else {
            COUNTERS.exclusive_checks.fetch_add(1, Ordering::Relaxed);
        }
    });
}

#[inline]
pub fn record_trade_solve() {
    HOT_PATH_BATCH.with(|batch| {
        if let Some(mut counts) = batch.get() {
            counts.trade_solves += 1;
            batch.set(Some(counts));
        } else {
            COUNTERS.trade_solves.fetch_add(1, Ordering::Relaxed);
        }
    });
}

impl HotPathCounters {
    fn merge(&self, counts: HotPathSnapshot) {
        for (counter, value) in [
            (&self.shortcut_json_loads, counts.shortcut_json_loads),
            (&self.exclusive_checks, counts.exclusive_checks),
            (&self.trade_solves, counts.trade_solves),
        ] {
            if value != 0 {
                counter.fetch_add(value, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn snapshot(&self) -> HotPathSnapshot {
        HotPathSnapshot {
            shortcut_json_loads: self.shortcut_json_loads.load(Ordering::Relaxed),
            exclusive_checks: self.exclusive_checks.load(Ordering::Relaxed),
            trade_solves: self.trade_solves.load(Ordering::Relaxed),
        }
    }
}

/// Isolates a request root from any outer Rayon-parked `HOT_PATH_BATCH` on the same thread
/// and restores the outer batch (even on unwind) when the request exits.
pub struct HotPathBatchScopeGuard {
    previous: Option<HotPathSnapshot>,
    _thread_bound: PhantomData<Rc<()>>,
}

pub fn start_hot_path_batch_scope() -> HotPathBatchScopeGuard {
    let previous = HOT_PATH_BATCH.with(|batch| batch.replace(None));
    HotPathBatchScopeGuard {
        previous,
        _thread_bound: PhantomData,
    }
}

impl Drop for HotPathBatchScopeGuard {
    fn drop(&mut self) {
        HOT_PATH_BATCH.with(|batch| {
            batch.set(self.previous.take());
        });
    }
}

/// A Rayon task (or serial search) owns plain TLS counts until its guard drops.
/// Nested batches restore the outer counts without counting inner entries twice.
/// The guard must drop on the thread where it installed TLS.
pub struct HotPathBatchGuard {
    totals: Arc<HotPathCounters>,
    previous: Option<HotPathSnapshot>,
    _thread_bound: PhantomData<Rc<()>>,
}

pub fn start_hot_path_batch(totals: Arc<HotPathCounters>) -> HotPathBatchGuard {
    let previous = HOT_PATH_BATCH.with(|batch| batch.replace(Some(HotPathSnapshot::default())));
    HotPathBatchGuard {
        totals,
        previous,
        _thread_bound: PhantomData,
    }
}

impl Drop for HotPathBatchGuard {
    fn drop(&mut self) {
        let counts = HOT_PATH_BATCH
            .with(|batch| batch.replace(self.previous.take()))
            .unwrap_or_default();
        self.totals.merge(counts);
        COUNTERS.merge(counts);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OperationMetrics {
    pub calls: u64,
    pub wall_nanos: u64,
    pub workforce_nanos: u64,
    pub layout_nanos: u64,
    pub mechanics_nanos: u64,
    pub cross_facility_nanos: u64,
    pub support_nanos: u64,
    pub support_registry_load_nanos: u64,
    pub room_materialize_nanos: u64,
    pub support_registry_loads: u64,
    pub layout_clones: u64,
    pub blueprint_clones: u64,
    pub assignment_clones: u64,
    pub room_context_clones: u64,
    pub support_registry_parses: u64,
    pub prepare_nanos: u64,
    pub memo_key_prepare_nanos: u64,
    pub evaluate_nanos: u64,
    pub sort_topk_nanos: u64,
    pub generated_combinations: u64,
    pub candidate_attempts: u64,
    pub accepted_hits: u64,
    pub selected_assignments: u64,
    pub memo_hits: u64,
    pub memo_misses: u64,
    pub live_calls: u64,
    pub actual_trade_solves: u64,
    pub actual_exclusive_checks: u64,
    pub actual_shortcut_json_loads: u64,
}

impl OperationMetrics {
    fn accumulate(&mut self, other: Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.wall_nanos = self.wall_nanos.saturating_add(other.wall_nanos);
        self.workforce_nanos = self.workforce_nanos.saturating_add(other.workforce_nanos);
        self.layout_nanos = self.layout_nanos.saturating_add(other.layout_nanos);
        self.mechanics_nanos = self.mechanics_nanos.saturating_add(other.mechanics_nanos);
        self.cross_facility_nanos = self
            .cross_facility_nanos
            .saturating_add(other.cross_facility_nanos);
        self.support_nanos = self.support_nanos.saturating_add(other.support_nanos);
        self.support_registry_load_nanos = self
            .support_registry_load_nanos
            .saturating_add(other.support_registry_load_nanos);
        self.room_materialize_nanos = self
            .room_materialize_nanos
            .saturating_add(other.room_materialize_nanos);
        self.support_registry_loads = self
            .support_registry_loads
            .saturating_add(other.support_registry_loads);
        self.layout_clones = self.layout_clones.saturating_add(other.layout_clones);
        self.blueprint_clones = self.blueprint_clones.saturating_add(other.blueprint_clones);
        self.assignment_clones = self
            .assignment_clones
            .saturating_add(other.assignment_clones);
        self.room_context_clones = self
            .room_context_clones
            .saturating_add(other.room_context_clones);
        self.support_registry_parses = self
            .support_registry_parses
            .saturating_add(other.support_registry_parses);
        self.prepare_nanos = self.prepare_nanos.saturating_add(other.prepare_nanos);
        self.memo_key_prepare_nanos = self
            .memo_key_prepare_nanos
            .saturating_add(other.memo_key_prepare_nanos);
        self.evaluate_nanos = self.evaluate_nanos.saturating_add(other.evaluate_nanos);
        self.sort_topk_nanos = self.sort_topk_nanos.saturating_add(other.sort_topk_nanos);
        self.generated_combinations = self
            .generated_combinations
            .saturating_add(other.generated_combinations);
        self.candidate_attempts = self
            .candidate_attempts
            .saturating_add(other.candidate_attempts);
        self.accepted_hits = self.accepted_hits.saturating_add(other.accepted_hits);
        self.selected_assignments = self
            .selected_assignments
            .saturating_add(other.selected_assignments);
        self.memo_hits = self.memo_hits.saturating_add(other.memo_hits);
        self.memo_misses = self.memo_misses.saturating_add(other.memo_misses);
        self.live_calls = self.live_calls.saturating_add(other.live_calls);
        self.actual_trade_solves = self
            .actual_trade_solves
            .saturating_add(other.actual_trade_solves);
        self.actual_exclusive_checks = self
            .actual_exclusive_checks
            .saturating_add(other.actual_exclusive_checks);
        self.actual_shortcut_json_loads = self
            .actual_shortcut_json_loads
            .saturating_add(other.actual_shortcut_json_loads);
    }

    fn delta(self, before: Self) -> Self {
        Self {
            calls: self.calls.saturating_sub(before.calls),
            wall_nanos: self.wall_nanos.saturating_sub(before.wall_nanos),
            workforce_nanos: self.workforce_nanos.saturating_sub(before.workforce_nanos),
            layout_nanos: self.layout_nanos.saturating_sub(before.layout_nanos),
            mechanics_nanos: self.mechanics_nanos.saturating_sub(before.mechanics_nanos),
            cross_facility_nanos: self
                .cross_facility_nanos
                .saturating_sub(before.cross_facility_nanos),
            support_nanos: self.support_nanos.saturating_sub(before.support_nanos),
            support_registry_load_nanos: self
                .support_registry_load_nanos
                .saturating_sub(before.support_registry_load_nanos),
            room_materialize_nanos: self
                .room_materialize_nanos
                .saturating_sub(before.room_materialize_nanos),
            support_registry_loads: self
                .support_registry_loads
                .saturating_sub(before.support_registry_loads),
            layout_clones: self.layout_clones.saturating_sub(before.layout_clones),
            blueprint_clones: self
                .blueprint_clones
                .saturating_sub(before.blueprint_clones),
            assignment_clones: self
                .assignment_clones
                .saturating_sub(before.assignment_clones),
            room_context_clones: self
                .room_context_clones
                .saturating_sub(before.room_context_clones),
            support_registry_parses: self
                .support_registry_parses
                .saturating_sub(before.support_registry_parses),
            prepare_nanos: self.prepare_nanos.saturating_sub(before.prepare_nanos),
            memo_key_prepare_nanos: self
                .memo_key_prepare_nanos
                .saturating_sub(before.memo_key_prepare_nanos),
            evaluate_nanos: self.evaluate_nanos.saturating_sub(before.evaluate_nanos),
            sort_topk_nanos: self.sort_topk_nanos.saturating_sub(before.sort_topk_nanos),
            generated_combinations: self
                .generated_combinations
                .saturating_sub(before.generated_combinations),
            candidate_attempts: self
                .candidate_attempts
                .saturating_sub(before.candidate_attempts),
            accepted_hits: self.accepted_hits.saturating_sub(before.accepted_hits),
            selected_assignments: self
                .selected_assignments
                .saturating_sub(before.selected_assignments),
            memo_hits: self.memo_hits.saturating_sub(before.memo_hits),
            memo_misses: self.memo_misses.saturating_sub(before.memo_misses),
            live_calls: self.live_calls.saturating_sub(before.live_calls),
            actual_trade_solves: self
                .actual_trade_solves
                .saturating_sub(before.actual_trade_solves),
            actual_exclusive_checks: self
                .actual_exclusive_checks
                .saturating_sub(before.actual_exclusive_checks),
            actual_shortcut_json_loads: self
                .actual_shortcut_json_loads
                .saturating_sub(before.actual_shortcut_json_loads),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SolverPerfSnapshot {
    pub resolve: OperationMetrics,
    pub control: OperationMetrics,
    pub trade: OperationMetrics,
    pub manufacture: OperationMetrics,
    pub power: OperationMetrics,
}

impl SolverPerfSnapshot {
    pub(super) fn accumulate(&mut self, other: Self) {
        self.resolve.accumulate(other.resolve);
        self.control.accumulate(other.control);
        self.trade.accumulate(other.trade);
        self.manufacture.accumulate(other.manufacture);
        self.power.accumulate(other.power);
    }

    pub fn delta(self, before: Self) -> Self {
        Self {
            resolve: self.resolve.delta(before.resolve),
            control: self.control.delta(before.control),
            trade: self.trade.delta(before.trade),
            manufacture: self.manufacture.delta(before.manufacture),
            power: self.power.delta(before.power),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SearchOperation {
    Control,
    Trade,
    Manufacture,
    Power,
}

#[derive(Debug, Clone, Copy)]
pub enum ResolvePhase {
    Workforce,
    Layout,
    Mechanics,
    CrossFacility,
    Support,
    RoomMaterialize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SearchPhaseDurations {
    pub prepare: Duration,
    pub evaluate: Duration,
    pub sort_topk: Duration,
}
