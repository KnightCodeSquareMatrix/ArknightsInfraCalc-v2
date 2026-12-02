//! Shared application-layer entry points for `serve` (NDJSON) and `http-serve` (Tokio HTTP).

use crate::cancel::CancelToken;
use crate::contracts::{SolveRequest, SolveResponse};
use crate::error::{Error, Result};
use crate::runtime::SolverCoreData;

/// Execute a unified solve request (timed or auto rotation) against preloaded runtime datasets.
pub fn execute_solve_request(
    _core: &SolverCoreData,
    _request: &SolveRequest,
    cancel: &CancelToken,
) -> Result<SolveResponse> {
    cancel.check()?;
    Err(Error::Unsupported("not implemented yet".into()))
}
