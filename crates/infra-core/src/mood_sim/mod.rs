//! Mood trajectory simulator and static mood rate probe entry points.

use crate::cancel::CancelToken;
use crate::contracts::{
    MoodRatesSnapshotRequest, MoodRatesSnapshotResponse, MoodSimulateRequest, MoodSimulateResponse,
};
use crate::error::{Error, Result};
use crate::runtime::SolverCoreData;

/// Simulate full multi-cycle mood trajectory with deterministic event ordering and rate ledgers.
pub fn simulate_mood_trajectory(
    _core: &SolverCoreData,
    _request: &MoodSimulateRequest,
    cancel: &CancelToken,
) -> Result<MoodSimulateResponse> {
    cancel.check()?;
    Err(Error::Unsupported("not implemented yet".into()))
}

/// Evaluate exact per-operator mood rates for a single static room/mood snapshot.
pub fn evaluate_mood_rates_snapshot(
    _core: &SolverCoreData,
    _request: &MoodRatesSnapshotRequest,
    cancel: &CancelToken,
) -> Result<MoodRatesSnapshotResponse> {
    cancel.check()?;
    Err(Error::Unsupported("not implemented yet".into()))
}
