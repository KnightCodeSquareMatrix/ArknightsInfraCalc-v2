use infra_core::schedule::TeamRotationReport;
use infra_core::schedule::TimedRotationRequest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub(super) struct DebugBundleEnvelope {
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(rename = "startedAt", default)]
    pub(super) started_at: Option<String>,
    #[serde(default)]
    pub(super) layout: Option<Value>,
    #[serde(default)]
    pub(super) operbox: Option<Value>,
    #[serde(rename = "inputSummary", default)]
    pub(super) input_summary: Option<InputSummary>,
    #[serde(rename = "serveRequest", default)]
    pub(super) serve_request: Option<RecordedRequest>,
    #[serde(rename = "serveResponse", default)]
    pub(super) serve_response: Option<RecordedResponse>,
}

#[derive(Debug, Deserialize)]
pub(super) struct InputSummary {
    #[serde(rename = "sourceName", default)]
    pub(super) source_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RecordedRequest {
    pub(super) method: String,
    #[serde(default)]
    pub(super) params: Value,
}

#[derive(Debug, Deserialize)]
pub(super) struct RecordedResponse {
    pub(super) ok: bool,
    #[serde(default)]
    pub(super) result: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct OptionWithOrigin<T: Serialize> {
    pub(super) value: T,
    pub(super) origin: &'static str,
}

#[derive(Debug, Serialize)]
pub(super) struct RerunInputSummary {
    pub(super) layout_rooms: usize,
    pub(super) operbox_entries: usize,
    pub(super) owned_operators: usize,
    pub(super) legacy_progress_normalized_entries: usize,
    pub(super) layout_sha256: String,
    pub(super) operbox_sha256: String,
    pub(super) top_k: OptionWithOrigin<usize>,
    pub(super) rotation: OptionWithOrigin<TimedRotationRequest>,
}

#[derive(Debug, Serialize)]
pub(super) struct SourceSummary {
    pub(super) bundle_version: Option<String>,
    pub(super) started_at: Option<String>,
    pub(super) source_name: Option<String>,
    pub(super) request_method: String,
    pub(super) original_runtime_fingerprint: &'static str,
}

#[derive(Debug, Serialize)]
pub(super) struct CurrentRuntimeFingerprint {
    pub(super) scope: &'static str,
    pub(super) cli_version: &'static str,
    pub(super) executable: FingerprintEntry,
    pub(super) catalogs: Vec<FingerprintEntry>,
}

#[derive(Debug, Serialize)]
pub(super) struct FingerprintEntry {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct BehaviorProjection {
    pub(super) rotation: String,
    pub(super) daily_trade: f64,
    pub(super) daily_manufacture: f64,
    pub(super) daily_power: f64,
    pub(super) shifts: Vec<ShiftProjection>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct ShiftProjection {
    pub(super) index: usize,
    pub(super) duration_hours: f64,
    pub(super) transition: String,
    pub(super) rooms: Vec<RoomProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct RoomProjection {
    pub(super) room_id: String,
    pub(super) operators: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ProjectionComparison {
    pub(super) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<String>,
    pub(super) local_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expected_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expected: Option<BehaviorProjection>,
}

#[derive(Debug, Serialize)]
pub(super) struct DebugRerunReport {
    pub(super) schema_version: u32,
    pub(super) mode: &'static str,
    pub(super) bundle_sha256: String,
    pub(super) source: SourceSummary,
    pub(super) current_runtime: CurrentRuntimeFingerprint,
    pub(super) inputs: RerunInputSummary,
    pub(super) projection: BehaviorProjection,
    pub(super) comparison: ProjectionComparison,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) focus: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) artifact_directory: Option<String>,
    pub(super) rotation: TeamRotationReport,
}

#[derive(Debug, Serialize)]
pub(super) struct DebugRerunSummary<'a> {
    pub(super) schema_version: u32,
    pub(super) mode: &'static str,
    pub(super) bundle_sha256: &'a str,
    pub(super) source: PublicSourceSummary<'a>,
    pub(super) current_runtime: &'a CurrentRuntimeFingerprint,
    pub(super) inputs: &'a RerunInputSummary,
    pub(super) comparison: PublicComparison<'a>,
    pub(super) private_report_written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) artifact_directory: Option<&'a str>,
}

#[derive(Debug, Serialize)]
pub(super) struct PublicSourceSummary<'a> {
    pub(super) bundle_version: Option<&'a str>,
    pub(super) request_method: &'a str,
    pub(super) original_runtime_fingerprint: &'static str,
}

#[derive(Debug, Serialize)]
pub(super) struct PublicComparison<'a> {
    pub(super) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<&'a str>,
    pub(super) local_sha256: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expected_sha256: Option<&'a str>,
}
