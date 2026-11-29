use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use infra_core::skill_table::data_path;
use infra_core::Error;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::types::{CurrentRuntimeFingerprint, FingerprintEntry};

const FINGERPRINT_SCOPE: &str = "current_runtime_catalogs_v1";
const RUNTIME_CATALOGS: &[&str] = &[
    "skill_table.json",
    "operator_instances.json",
    "orchestration_rules.json",
    "trade_segments.json",
    "trade_shortcuts.json",
    "producer_rules.json",
    "standalone_roster.json",
    "support_skill_registry.json",
];

pub(super) fn current_runtime_fingerprint() -> CurrentRuntimeFingerprint {
    let executable = match std::env::current_exe() {
        Ok(path) => fingerprint_path("infra-cli", &path),
        Err(error) => FingerprintEntry {
            name: "infra-cli".to_string(),
            resolved_path: None,
            sha256: None,
            error: Some(error.to_string()),
        },
    };
    let catalogs = RUNTIME_CATALOGS
        .iter()
        .map(|name| match data_path(name) {
            Ok(path) => fingerprint_path(name, &path),
            Err(error) => FingerprintEntry {
                name: (*name).to_string(),
                resolved_path: None,
                sha256: None,
                error: Some(error.to_string()),
            },
        })
        .collect();
    CurrentRuntimeFingerprint {
        scope: FINGERPRINT_SCOPE,
        cli_version: env!("CARGO_PKG_VERSION"),
        executable,
        catalogs,
    }
}

fn fingerprint_path(name: &str, path: &Path) -> FingerprintEntry {
    match fs::read(path) {
        Ok(bytes) => FingerprintEntry {
            name: name.to_string(),
            resolved_path: Some(path.to_string_lossy().into_owned()),
            sha256: Some(sha256_bytes(&bytes)),
            error: None,
        },
        Err(error) => FingerprintEntry {
            name: name.to_string(),
            resolved_path: Some(path.to_string_lossy().into_owned()),
            sha256: None,
            error: Some(error.to_string()),
        },
    }
}

pub(super) fn canonical_sha256(value: &Value) -> Result<String, Error> {
    let normalized = canonicalize(value);
    Ok(sha256_bytes(&serde_json::to_vec(&normalized)?))
}

fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.iter().map(canonicalize).collect()),
        Value::Object(values) => {
            let ordered = values
                .iter()
                .map(|(key, value)| (key.clone(), canonicalize(value)))
                .collect::<BTreeMap<_, _>>();
            Value::Object(ordered.into_iter().collect())
        }
        _ => value.clone(),
    }
}

pub(super) fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
