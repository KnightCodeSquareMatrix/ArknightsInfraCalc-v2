//! Manual schedule evaluation entry point (BySchedule & ByEfficiency dual modes).

use crate::cancel::CancelToken;
use crate::contracts::{ManualEvaluateRequest, ManualEvaluateResponse};
use crate::error::{Error, Result};
use crate::runtime::SolverCoreData;

/// Evaluate a manual schedule draft in `schedule` or `efficiency` mode and project MAA export.
pub fn evaluate_manual_schedule(
    _core: &SolverCoreData,
    _request: &ManualEvaluateRequest,
    cancel: &CancelToken,
) -> Result<ManualEvaluateResponse> {
    cancel.check()?;
    Err(Error::Unsupported("not implemented yet".into()))
}
