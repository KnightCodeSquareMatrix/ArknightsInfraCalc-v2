use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use infra_core::operbox::OperBoxEntry;
use infra_core::schedule::TimedRotationRequest;
use infra_core::Error;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::fingerprint::canonical_sha256;
use super::types::{DebugBundleEnvelope, DebugRerunReport, OptionWithOrigin};
use super::RERUN_SCHEMA_VERSION;

static NEXT_STAGE_ID: AtomicU64 = AtomicU64::new(0);

pub(super) fn normalize_legacy_operbox_progress(entries: &mut [OperBoxEntry]) -> usize {
    let mut normalized = 0;
    for entry in entries {
        let max_elite = match entry.rarity {
            1 | 2 => 0,
            3 => 1,
            4..=6 => 2,
            _ => continue,
        };
        let old = (entry.elite, entry.level);
        entry.elite = entry.elite.min(max_elite);
        if !entry.own {
            normalized += usize::from(old != (entry.elite, entry.level));
            continue;
        }
        let max_level = match (entry.rarity, entry.elite) {
            (1 | 2, 0) => 30,
            (3, 0) => 40,
            (3, 1) => 55,
            (4, 0) => 45,
            (4, 1) => 60,
            (4, 2) => 70,
            (5, 0) => 50,
            (5, 1) => 70,
            (5, 2) => 80,
            (6, 0) => 50,
            (6, 1) => 80,
            (6, 2) => 90,
            _ => unreachable!(),
        };
        entry.level = entry.level.clamp(1, max_level);
        normalized += usize::from(old != (entry.elite, entry.level));
    }
    normalized
}

pub(super) fn normalize_plan_compute_operbox_compat(entries: &mut [OperBoxEntry]) -> usize {
    let mut normalized = 0;
    for entry in entries {
        // Historical plan.compute payloads used rarity=1 as an unknown-rarity
        // sentinel while preserving the real elite and level fields. Record the
        // compatibility case; the dedicated replay constructor accepts it
        // without demoting E1/E2 operators.
        if entry.rarity <= 2 && (entry.elite > 0 || entry.level > 30) {
            normalized += 1;
        }
    }
    normalized
}

pub(super) fn validate_supported_bundle(bundle: &DebugBundleEnvelope) -> Result<(), Error> {
    let version = bundle
        .version
        .as_deref()
        .ok_or_else(|| Error::msg("debug bundle missing version"))?;
    if version != "beta-test-bundle-v2-next-serve" {
        return Err(Error::msg(format!(
            "unsupported debug bundle version {version:?}"
        )));
    }
    let request = bundle
        .serve_request
        .as_ref()
        .ok_or_else(|| Error::msg("debug bundle missing serveRequest"))?;
    if request.method != "plan" && request.method != "plan.compute" {
        return Err(Error::msg(format!(
            "debug rerun supports method=plan and method=plan.compute bundles; got {:?}",
            request.method
        )));
    }
    let response = bundle
        .serve_response
        .as_ref()
        .ok_or_else(|| Error::msg("debug bundle missing serveResponse"))?;
    if !response.ok {
        return Err(Error::msg(
            "debug rerun currently supports successful source invocations only",
        ));
    }
    Ok(())
}

pub(super) fn select_snapshot(
    inline: Option<&Value>,
    sibling: &Path,
    label: &str,
) -> Result<Value, Error> {
    let sibling_value = if sibling.exists() {
        let raw = fs::read(sibling).map_err(|error| {
            Error::msg(format!(
                "{label} sibling read {}: {error}",
                sibling.display()
            ))
        })?;
        Some(serde_json::from_slice::<Value>(&raw).map_err(|error| {
            Error::msg(format!(
                "{label} sibling parse {}: {error}",
                sibling.display()
            ))
        })?)
    } else {
        None
    };
    match (inline, sibling_value) {
        (Some(inline), Some(sibling_snapshot)) => {
            let inline_hash = canonical_sha256(inline)?;
            let sibling_hash = canonical_sha256(&sibling_snapshot)?;
            if inline_hash != sibling_hash {
                return Err(Error::msg(format!(
                    "debug bundle {label} conflicts with sibling {}: inline={inline_hash} sibling={sibling_hash}",
                    sibling.display()
                )));
            }
            Ok(inline.clone())
        }
        (Some(inline), None) => Ok(inline.clone()),
        (None, Some(sibling)) => Ok(sibling),
        (None, None) => Err(Error::msg(format!(
            "debug bundle missing {label}; sibling {} not found",
            sibling.display()
        ))),
    }
}

pub(super) fn select_compute_snapshot(
    inline: Option<&Value>,
    request: Option<&Value>,
    sibling: &Path,
    label: &str,
) -> Result<Value, Error> {
    if let (Some(inline), Some(request)) = (inline, request) {
        if canonical_sha256(inline)? != canonical_sha256(request)? {
            return Err(Error::msg(format!(
                "plan.compute {label} conflicts between bundle and request"
            )));
        }
        return Ok(inline.clone());
    }
    if let Some(value) = inline.or(request) {
        return Ok(value.clone());
    }
    select_snapshot(None, sibling, label)
}

pub(super) fn rerun_top_k(
    args: &[String],
    bundle: &DebugBundleEnvelope,
) -> Result<OptionWithOrigin<usize>, Error> {
    if let Some(value) = optional_value(args, "--top") {
        return Ok(OptionWithOrigin {
            value: value
                .parse()
                .map_err(|_| Error::msg(format!("invalid --top {value:?}")))?,
            origin: "explicit_override",
        });
    }
    if let Some(top) = bundle
        .serve_request
        .as_ref()
        .and_then(|request| {
            request.params.get("top").or_else(|| {
                request
                    .params
                    .get("options")
                    .and_then(|options| options.get("top"))
            })
        })
        .and_then(Value::as_u64)
    {
        return Ok(OptionWithOrigin {
            value: usize::try_from(top).map_err(|_| Error::msg("recorded top exceeds usize"))?,
            origin: "recorded_request",
        });
    }
    Ok(OptionWithOrigin {
        value: 20,
        origin: "historical_default",
    })
}

pub(super) fn rerun_rotation(
    args: &[String],
    bundle: &DebugBundleEnvelope,
) -> Result<OptionWithOrigin<TimedRotationRequest>, Error> {
    if let Some(value) = optional_value(args, "--rotation") {
        return Ok(OptionWithOrigin {
            value: value.parse()?,
            origin: "explicit_override",
        });
    }
    if let Some(value) = bundle.serve_request.as_ref().and_then(|request| {
        request.params.get("rotation").or_else(|| {
            request
                .params
                .get("options")
                .and_then(|options| options.get("rotation"))
        })
    }) {
        // serve 侧协议名（serde wire name）只通过 serde 反序列化，不走 CLI FromStr 别名。
        let rotation = TimedRotationRequest::deserialize(value)?;
        return Ok(OptionWithOrigin {
            value: rotation,
            origin: "recorded_request",
        });
    }
    Ok(OptionWithOrigin {
        value: TimedRotationRequest::default(),
        origin: "historical_default",
    })
}

pub(super) fn write_rerun_artifacts(
    output_dir: &Path,
    layout: &Value,
    operbox: &Value,
    report: &DebugRerunReport,
) -> Result<(), Error> {
    if output_dir.exists() {
        return Err(Error::msg(format!(
            "debug output directory already exists: {}",
            output_dir.display()
        )));
    }
    let parent = output_dir.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = parent.join(format!(
        ".infra-debug-rerun-{}-{}",
        std::process::id(),
        NEXT_STAGE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    if stage.exists() {
        return Err(Error::msg(format!(
            "debug staging directory collision: {}",
            stage.display()
        )));
    }
    create_private_dir(&stage)?;
    let result = (|| {
        write_private_json(&stage.join("layout.json"), layout)?;
        write_private_json(&stage.join("operbox.json"), operbox)?;
        for shift in &report.rotation.shifts {
            write_private_json(
                &stage.join(format!("team_shift_{}.json", shift.index + 1)),
                &shift.assignment,
            )?;
        }
        write_private_json(&stage.join("rerun-report.json"), report)?;
        write_private_json(
            &stage.join("complete.json"),
            &json!({
                "schema_version": RERUN_SCHEMA_VERSION,
                "private_evidence": true,
                "complete": true,
            }),
        )?;
        fs::rename(&stage, output_dir)?;
        Ok(())
    })();
    if result.is_err() && stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

fn create_private_dir(path: &Path) -> Result<(), Error> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

fn write_private_json(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    Ok(())
}

pub(super) fn required_path(args: &[String], flag: &str) -> Result<PathBuf, Error> {
    optional_value(args, flag)
        .map(PathBuf::from)
        .ok_or_else(|| Error::msg(format!("missing {flag} <path>")))
}

pub(super) fn optional_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}
