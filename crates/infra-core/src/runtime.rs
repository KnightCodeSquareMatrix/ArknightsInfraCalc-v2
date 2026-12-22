//! Shared read-only runtime state and startup OnceLock warmup.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::box_profile::BaselineSnapshot;
use crate::error::{Error, Result};
use crate::export::maa::parse_maa_schedule_bytes;
use crate::instances::OperatorInstances;
use crate::mood::MoodModel;
use crate::operbox::OperBox;
use crate::skill_table::{data_path, SkillTable};
use crate::training_advice::{load_training_advice_knowledge_from_bytes, TrainingAdviceKnowledge};

const DATA_FINGERPRINT_SCOPE: &str = "arkinfra_runtime_data_v1";
const CUSTOM_PARTS_FINGERPRINT_SCOPE: &str = "arkinfra_custom_parts_v1";
const BASELINE_OPERBOX_FILE: &str = "fixtures/243/operbox_full_e2.json";
const BASELINE_SCHEDULE_FILE: &str = "fixtures/243/schedule_export.json";
const RUNTIME_CATALOG_FILES: &[&str] = &[
    BASELINE_OPERBOX_FILE,
    BASELINE_SCHEDULE_FILE,
    "mood_model.json",
    "operator_instances.json",
    "orchestration_rules.json",
    "producer_rules.json",
    "skill_table.json",
    "standalone_roster.json",
    "support_skill_registry.json",
    "trade_segments.json",
    "trade_shortcuts.json",
    "training_advice_knowledge.json",
];

static REGISTRY_INIT_LOCK: Mutex<()> = Mutex::new(());
static PUBLISHED_RUNTIME_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_CANONICAL_CORE_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_MOOD_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_PRODUCER_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_SUPPORT_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_TRADE_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_ORCHESTRATION_FINGERPRINT: OnceLock<String> = OnceLock::new();
static PUBLISHED_ROSTER_FINGERPRINT: OnceLock<String> = OnceLock::new();

pub(crate) fn lock_registry_init() -> MutexGuard<'static, ()> {
    REGISTRY_INIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(b"\0");
    hasher.update(bytes);
    hasher.finalize_hex()
}

pub(crate) fn trade_registries_fingerprint(seg_bytes: &[u8], shortcut_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"trade_registries_v1\0");
    hasher.update(&(seg_bytes.len() as u64).to_le_bytes());
    hasher.update(b"\0");
    hasher.update(seg_bytes);
    hasher.update(b"\0");
    hasher.update(&(shortcut_bytes.len() as u64).to_le_bytes());
    hasher.update(b"\0");
    hasher.update(shortcut_bytes);
    hasher.finalize_hex()
}

pub(crate) fn record_published_mood_fingerprint_locked(fp: String) {
    let _ = PUBLISHED_MOOD_FINGERPRINT.set(fp);
}

pub(crate) fn record_published_producer_fingerprint_locked(fp: String) {
    let _ = PUBLISHED_PRODUCER_FINGERPRINT.set(fp);
}

pub(crate) fn record_published_support_fingerprint_locked(fp: String) {
    let _ = PUBLISHED_SUPPORT_FINGERPRINT.set(fp);
}

pub(crate) fn record_published_trade_fingerprint_locked(fp: String) {
    let _ = PUBLISHED_TRADE_FINGERPRINT.set(fp);
}

pub(crate) fn record_published_orchestration_fingerprint_locked(fp: String) {
    let _ = PUBLISHED_ORCHESTRATION_FINGERPRINT.set(fp);
}

pub(crate) fn record_published_roster_fingerprint_locked(fp: String) {
    let _ = PUBLISHED_ROSTER_FINGERPRINT.set(fp);
}

#[derive(Clone)]
struct AuxiliaryRuntimeSnapshot {
    baseline_snapshot: Arc<BaselineSnapshot>,
    producer_rules: crate::response_dependency::ProducerRuleCatalog,
    support_registry: Arc<crate::support_facility::SupportRegistry>,
    trade_shortcuts: crate::trade::shortcut::TradeShortcutCache,
    trade_segments: crate::trade::segment::TradeSegmentCache,
    rule_catalogs: crate::layout::PreparedRuleCatalogs,
    standalone_roster: crate::pool::StandaloneRoster,
    roster_label: String,
    data_fingerprint: String,
    canonical_core_fingerprint: String,
    mood_fingerprint: String,
    producer_fingerprint: String,
    support_fingerprint: String,
    trade_fingerprint: String,
    orchestration_fingerprint: String,
    roster_fingerprint: String,
}

impl std::fmt::Debug for AuxiliaryRuntimeSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuxiliaryRuntimeSnapshot")
            .field("roster_label", &self.roster_label)
            .field("data_fingerprint", &self.data_fingerprint)
            .field(
                "canonical_core_fingerprint",
                &self.canonical_core_fingerprint,
            )
            .field("mood_fingerprint", &self.mood_fingerprint)
            .field("producer_fingerprint", &self.producer_fingerprint)
            .field("support_fingerprint", &self.support_fingerprint)
            .field("trade_fingerprint", &self.trade_fingerprint)
            .field("orchestration_fingerprint", &self.orchestration_fingerprint)
            .field("roster_fingerprint", &self.roster_fingerprint)
            .finish()
    }
}

/// Shared read-only runtime datasets required by automatic solve, manual evaluation, and mood simulation.
#[derive(Debug, Clone)]
pub struct SolverCoreData {
    pub instances: OperatorInstances,
    pub table: SkillTable,
    pub mood_model: MoodModel,
    pub training_advice_knowledge: TrainingAdviceKnowledge,
    pub baseline_snapshot: Option<Arc<BaselineSnapshot>>,
    pub data_fingerprint: String,
    auxiliary_snapshot: Option<std::result::Result<Arc<AuxiliaryRuntimeSnapshot>, String>>,
}

impl SolverCoreData {
    /// Load all required runtime datasets fail-fast from the configured data directory and warm up OnceLocks.
    pub fn load_default() -> Result<Self> {
        let catalog = read_default_catalog_files()?;
        Self::from_catalog_files(&catalog)
    }

    /// Load all required runtime datasets fail-fast from an explicit `data_dir` and warm up OnceLocks.
    pub fn load_from_data_dir(data_dir: &Path) -> Result<Self> {
        if !data_dir.is_dir() {
            return Err(Error::msg(format!(
                "data directory {} does not exist or is not a directory",
                data_dir.display()
            )));
        }
        let catalog = read_data_dir_catalog_files(data_dir)?;
        Self::from_catalog_files(&catalog)
    }

    pub fn ensure_valid(&self) -> Result<()> {
        if let Some(Err(msg)) = &self.auxiliary_snapshot {
            return Err(Error::msg(msg.clone()));
        }
        if self.data_fingerprint.is_empty() {
            return Err(Error::msg("runtime data_fingerprint is empty"));
        }
        let snapshot = self
            .auxiliary_snapshot
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .ok_or_else(|| Error::msg("SolverCoreData missing auxiliary runtime snapshot"))?;
        if self.data_fingerprint != snapshot.data_fingerprint {
            return Err(Error::msg(format!(
                "SolverCoreData data_fingerprint mutated after construction (expected {}, actual {})",
                snapshot.data_fingerprint, self.data_fingerprint
            )));
        }
        if !self
            .baseline_snapshot
            .as_ref()
            .is_some_and(|baseline| Arc::ptr_eq(baseline, &snapshot.baseline_snapshot))
        {
            return Err(Error::msg(
                "SolverCoreData baseline_snapshot mutated after construction",
            ));
        }
        let current_mood_fp = canonical_mood_fingerprint(&self.mood_model);
        if current_mood_fp != snapshot.mood_fingerprint {
            return Err(Error::msg(format!(
                "SolverCoreData mood_model mutated after construction (expected {}, actual {current_mood_fp})",
                snapshot.mood_fingerprint
            )));
        }
        let current_core_fp = hash_canonical_core_parts(
            &self.instances,
            &self.table,
            &self.mood_model,
            &self.training_advice_knowledge,
        );
        if current_core_fp != snapshot.canonical_core_fingerprint {
            return Err(Error::msg(format!(
                "SolverCoreData core datasets mutated after construction (expected {}, actual {current_core_fp})",
                snapshot.canonical_core_fingerprint
            )));
        }
        Ok(())
    }

    fn from_catalog_files(catalog: &LoadedCatalogFiles) -> Result<Self> {
        // Parse and validate every catalog file and registry in memory before
        // publishing any global OnceLock state.
        let (data_fingerprint, baseline_snapshot) =
            build_fingerprint_and_baseline(&catalog.files, catalog.schedule_display_path.clone())?;
        let baseline_snapshot = Arc::new(baseline_snapshot);
        let instances =
            OperatorInstances::from_json_bytes(catalog.bytes("operator_instances.json")?)?;
        let table = SkillTable::from_json_bytes(catalog.bytes("skill_table.json")?)?;
        let unresolved_refs = table.validate_operator_refs(&instances);
        if !unresolved_refs.is_empty() {
            return Err(Error::msg(format!(
                "operator_instances references unknown skill_table ids:\n{}",
                unresolved_refs.join("\n")
            )));
        }
        let mood_model = MoodModel::from_json_bytes(catalog.bytes("mood_model.json")?)?;
        crate::schedule::control_rotation::validate_control_mood_runtime_config(
            &instances,
            &table,
            &mood_model,
        )?;
        let training_advice_knowledge = load_training_advice_knowledge_from_bytes(
            catalog.bytes("training_advice_knowledge.json")?,
            &instances,
            &table,
            catalog.label("training_advice_knowledge.json"),
        )?;
        let producer_bytes = catalog.bytes("producer_rules.json")?;
        let producer_rules =
            crate::response_dependency::parse_and_validate_producer_rule_catalog_from_bytes(
                producer_bytes,
                &table,
                catalog.label("producer_rules.json"),
            )?;
        crate::response_dependency::validate_producer_catalog_for_table(&producer_rules, &table)?;
        let support_bytes = catalog.bytes("support_skill_registry.json")?;
        let support_registry =
            crate::support_facility::SupportRegistry::parse_and_validate_from_bytes(support_bytes)?;
        let shortcut_bytes = catalog.bytes("trade_shortcuts.json")?;
        let trade_shortcuts =
            crate::trade::shortcut::parse_trade_shortcuts_cache_from_bytes(shortcut_bytes)?;
        let segment_bytes = catalog.bytes("trade_segments.json")?;
        let trade_segments =
            crate::trade::segment::parse_trade_segments_cache_from_bytes(segment_bytes)?;
        crate::trade::segment::validate_trade_segments_against_shortcuts(
            &trade_segments,
            &trade_shortcuts,
        )?;
        crate::trade::segment::validate_trade_segments_against_table(&trade_segments, &table)?;
        let orch_bytes = catalog.bytes("orchestration_rules.json")?;
        let rule_catalogs = crate::layout::parse_orchestration_rule_catalogs_from_bytes(
            orch_bytes,
            catalog.label("orchestration_rules.json"),
        )?;
        crate::layout::validate_orchestration_rule_catalogs(&rule_catalogs, &trade_segments)?;
        let roster_bytes = catalog.bytes("standalone_roster.json")?;
        let roster_label = catalog.label("standalone_roster.json").to_string();
        let standalone_roster =
            crate::pool::parse_standalone_roster_from_bytes(roster_bytes, &roster_label)?;

        let canonical_core_fp =
            hash_canonical_core_parts(&instances, &table, &mood_model, &training_advice_knowledge);
        let mood_fp = canonical_mood_fingerprint(&mood_model);
        let producer_fp = sha256_bytes_hex(producer_bytes);
        let support_fp = sha256_bytes_hex(support_bytes);
        let trade_fp = trade_registries_fingerprint(segment_bytes, shortcut_bytes);
        let orch_fp = sha256_bytes_hex(orch_bytes);
        let roster_fp = sha256_bytes_hex(roster_bytes);

        let snapshot = AuxiliaryRuntimeSnapshot {
            baseline_snapshot: Arc::clone(&baseline_snapshot),
            producer_rules,
            support_registry,
            trade_shortcuts,
            trade_segments,
            rule_catalogs,
            standalone_roster,
            roster_label: roster_label.clone(),
            data_fingerprint: data_fingerprint.clone(),
            canonical_core_fingerprint: canonical_core_fp.clone(),
            mood_fingerprint: mood_fp.clone(),
            producer_fingerprint: producer_fp.clone(),
            support_fingerprint: support_fp.clone(),
            trade_fingerprint: trade_fp.clone(),
            orchestration_fingerprint: orch_fp.clone(),
            roster_fingerprint: roster_fp.clone(),
        };

        let mut newly_logged_roster = false;
        {
            let _guard = lock_registry_init();
            if let Some(published_fp) = PUBLISHED_RUNTIME_FINGERPRINT.get() {
                if published_fp != &data_fingerprint {
                    return Err(Error::msg(format!(
                        "runtime datasets already published with fingerprint {published_fp}; refusing to load conflicting dataset {data_fingerprint}"
                    )));
                }
            }
            if let Some(published_core) = PUBLISHED_CANONICAL_CORE_FINGERPRINT.get() {
                if published_core != &canonical_core_fp {
                    return Err(Error::msg(format!(
                        "runtime datasets already published with core fingerprint {published_core}; refusing conflicting dataset {data_fingerprint}"
                    )));
                }
            }

            let need_mood = if crate::mood::is_default_mood_model_initialized() {
                check_published_fp(
                    &PUBLISHED_MOOD_FINGERPRINT,
                    &mood_fp,
                    "mood_model",
                    &data_fingerprint,
                )?;
                false
            } else {
                true
            };
            let need_producer = if let Some(existing) =
                crate::response_dependency::get_producer_rule_catalog()
            {
                check_published_fp(
                    &PUBLISHED_PRODUCER_FINGERPRINT,
                    &producer_fp,
                    "producer_rules",
                    &data_fingerprint,
                )?;
                crate::response_dependency::validate_producer_catalog_for_table(existing, &table)?;
                false
            } else {
                true
            };
            let need_support = if crate::support_facility::is_default_registry_initialized() {
                check_published_fp(
                    &PUBLISHED_SUPPORT_FINGERPRINT,
                    &support_fp,
                    "support_skill_registry",
                    &data_fingerprint,
                )?;
                false
            } else {
                true
            };
            let need_trade =
                if let Some(existing) = crate::trade::segment::get_trade_registry_cache() {
                    check_published_fp(
                        &PUBLISHED_TRADE_FINGERPRINT,
                        &trade_fp,
                        "trade_registries",
                        &data_fingerprint,
                    )?;
                    crate::trade::segment::validate_trade_segments_for_table_cached(
                        &existing.segments,
                        &table,
                    )?;
                    false
                } else {
                    true
                };
            let need_rules = if crate::layout::is_orchestration_rule_catalogs_initialized() {
                check_published_fp(
                    &PUBLISHED_ORCHESTRATION_FINGERPRINT,
                    &orch_fp,
                    "orchestration_rules",
                    &data_fingerprint,
                )?;
                let segs = crate::trade::segment::get_trade_registry_cache()
                    .map(|s| &s.segments)
                    .unwrap_or(&snapshot.trade_segments);
                crate::layout::validate_published_orchestration_rule_catalog(segs)?;
                false
            } else {
                true
            };
            let need_roster = if crate::pool::is_standalone_roster_initialized() {
                check_published_fp(
                    &PUBLISHED_ROSTER_FINGERPRINT,
                    &roster_fp,
                    "standalone_roster",
                    &data_fingerprint,
                )?;
                false
            } else {
                true
            };

            if need_mood {
                crate::mood::publish_default_mood_model_locked(mood_model.clone())?;
                record_published_mood_fingerprint_locked(mood_fp);
            }
            if need_producer {
                crate::response_dependency::publish_producer_rule_catalog_locked(
                    snapshot.producer_rules.clone(),
                )?;
                record_published_producer_fingerprint_locked(producer_fp);
                let _ = table.default_producer_validation.set(Ok(()));
            }
            if need_support {
                crate::support_facility::publish_default_registry_locked(Arc::clone(
                    &snapshot.support_registry,
                ))?;
                record_published_support_fingerprint_locked(support_fp);
            }
            if need_trade {
                crate::trade::segment::publish_trade_registries_locked(
                    snapshot.trade_shortcuts.clone(),
                    snapshot.trade_segments.clone(),
                )?;
                record_published_trade_fingerprint_locked(trade_fp);
                let _ = table.default_trade_segment_validation.set(Ok(()));
            }
            if need_rules {
                crate::layout::publish_orchestration_rule_catalogs_locked(
                    snapshot.rule_catalogs.clone(),
                )?;
                record_published_orchestration_fingerprint_locked(orch_fp);
            }
            if need_roster {
                crate::pool::publish_standalone_roster_locked(snapshot.standalone_roster.clone())?;
                record_published_roster_fingerprint_locked(roster_fp);
                newly_logged_roster = true;
            }
            let _ = PUBLISHED_RUNTIME_FINGERPRINT.set(data_fingerprint.clone());
            let _ = PUBLISHED_CANONICAL_CORE_FINGERPRINT.set(canonical_core_fp);
        }
        if newly_logged_roster {
            crate::pool::log_standalone_roster_loaded(&roster_label);
        }

        let core = Self {
            instances,
            table,
            mood_model,
            training_advice_knowledge,
            baseline_snapshot: Some(baseline_snapshot),
            data_fingerprint,
            auxiliary_snapshot: Some(Ok(Arc::new(snapshot))),
        };
        core.warmup_once_locks()?;
        Ok(core)
    }

    /// Construct and validate from preloaded runtime datasets with an in-memory auxiliary snapshot.
    pub fn try_from_parts(
        instances: OperatorInstances,
        table: SkillTable,
        mood_model: MoodModel,
        training_advice_knowledge: TrainingAdviceKnowledge,
    ) -> Result<Self> {
        let (data_fingerprint, baseline_snapshot, snapshot) =
            try_build_from_parts(&instances, &table, &mood_model, &training_advice_knowledge)?;
        Ok(Self {
            instances,
            table,
            mood_model,
            training_advice_knowledge,
            baseline_snapshot: Some(baseline_snapshot),
            data_fingerprint,
            auxiliary_snapshot: Some(Ok(Arc::new(snapshot))),
        })
    }

    /// Construct from preloaded runtime datasets with an in-memory frozen baseline snapshot.
    /// Any auxiliary file read/validation failure clears `data_fingerprint` and surfaces in `warmup_once_locks`.
    pub fn from_parts(
        instances: OperatorInstances,
        table: SkillTable,
        mood_model: MoodModel,
        training_advice_knowledge: TrainingAdviceKnowledge,
    ) -> Self {
        match try_build_from_parts(&instances, &table, &mood_model, &training_advice_knowledge) {
            Ok((data_fingerprint, baseline_snapshot, snapshot)) => Self {
                instances,
                table,
                mood_model,
                training_advice_knowledge,
                baseline_snapshot: Some(baseline_snapshot),
                data_fingerprint,
                auxiliary_snapshot: Some(Ok(Arc::new(snapshot))),
            },
            Err(err) => {
                let baseline_operbox_bytes =
                    crate::skill_table::embedded_fixture_bytes(BASELINE_OPERBOX_FILE)
                        .expect("embedded baseline operbox fixture");
                let baseline_schedule_bytes =
                    crate::skill_table::embedded_fixture_bytes(BASELINE_SCHEDULE_FILE)
                        .expect("embedded baseline schedule fixture");
                let baseline_snapshot = build_embedded_baseline_snapshot(
                    baseline_operbox_bytes,
                    baseline_schedule_bytes,
                );
                Self {
                    instances,
                    table,
                    mood_model,
                    training_advice_knowledge,
                    baseline_snapshot: Some(Arc::new(baseline_snapshot)),
                    data_fingerprint: String::new(),
                    auxiliary_snapshot: Some(Err(err.to_string())),
                }
            }
        }
    }

    /// Eagerly initialize and validate all internal `OnceLock` registries fail-fast from the captured snapshot.
    pub fn warmup_once_locks(&self) -> Result<()> {
        self.ensure_valid()?;
        let unresolved_refs = self.table.validate_operator_refs(&self.instances);
        if !unresolved_refs.is_empty() {
            return Err(Error::msg(format!(
                "operator_instances references unknown skill_table ids:\n{}",
                unresolved_refs.join("\n")
            )));
        }
        self.mood_model.validate()?;
        crate::training_advice::validate_training_advice_knowledge(
            &self.training_advice_knowledge,
        )?;
        crate::schedule::control_rotation::validate_control_mood_runtime_config(
            &self.instances,
            &self.table,
            &self.mood_model,
        )?;
        let snapshot = self
            .auxiliary_snapshot
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .ok_or_else(|| Error::msg("SolverCoreData missing auxiliary runtime snapshot"))?;

        let mut newly_logged_roster = false;
        {
            let _guard = lock_registry_init();
            if let Some(published_core) = PUBLISHED_CANONICAL_CORE_FINGERPRINT.get() {
                if published_core != &snapshot.canonical_core_fingerprint {
                    return Err(Error::msg(format!(
                        "runtime datasets already published with core fingerprint {published_core}; refusing mixed runtime dataset {}",
                        self.data_fingerprint
                    )));
                }
            }

            let need_mood = if crate::mood::is_default_mood_model_initialized() {
                check_published_fp(
                    &PUBLISHED_MOOD_FINGERPRINT,
                    &snapshot.mood_fingerprint,
                    "mood_model",
                    &self.data_fingerprint,
                )?;
                false
            } else {
                true
            };
            let need_producer =
                if let Some(existing) = crate::response_dependency::get_producer_rule_catalog() {
                    check_published_fp(
                        &PUBLISHED_PRODUCER_FINGERPRINT,
                        &snapshot.producer_fingerprint,
                        "producer_rules",
                        &self.data_fingerprint,
                    )?;
                    crate::response_dependency::validate_producer_catalog_for_table(
                        existing,
                        &self.table,
                    )?;
                    false
                } else {
                    true
                };
            let need_support = if crate::support_facility::is_default_registry_initialized() {
                check_published_fp(
                    &PUBLISHED_SUPPORT_FINGERPRINT,
                    &snapshot.support_fingerprint,
                    "support_skill_registry",
                    &self.data_fingerprint,
                )?;
                false
            } else {
                true
            };
            let need_trade =
                if let Some(existing) = crate::trade::segment::get_trade_registry_cache() {
                    check_published_fp(
                        &PUBLISHED_TRADE_FINGERPRINT,
                        &snapshot.trade_fingerprint,
                        "trade_registries",
                        &self.data_fingerprint,
                    )?;
                    crate::trade::segment::validate_trade_segments_for_table_cached(
                        &existing.segments,
                        &self.table,
                    )?;
                    false
                } else {
                    true
                };
            let need_rules = if crate::layout::is_orchestration_rule_catalogs_initialized() {
                check_published_fp(
                    &PUBLISHED_ORCHESTRATION_FINGERPRINT,
                    &snapshot.orchestration_fingerprint,
                    "orchestration_rules",
                    &self.data_fingerprint,
                )?;
                let segs = crate::trade::segment::get_trade_registry_cache()
                    .map(|s| &s.segments)
                    .unwrap_or(&snapshot.trade_segments);
                crate::layout::validate_published_orchestration_rule_catalog(segs)?;
                false
            } else {
                true
            };
            let need_roster = if crate::pool::is_standalone_roster_initialized() {
                check_published_fp(
                    &PUBLISHED_ROSTER_FINGERPRINT,
                    &snapshot.roster_fingerprint,
                    "standalone_roster",
                    &self.data_fingerprint,
                )?;
                false
            } else {
                true
            };

            if need_mood {
                crate::mood::publish_default_mood_model_locked(self.mood_model.clone())?;
                record_published_mood_fingerprint_locked(snapshot.mood_fingerprint.clone());
            }
            if need_producer {
                crate::response_dependency::publish_producer_rule_catalog_locked(
                    snapshot.producer_rules.clone(),
                )?;
                record_published_producer_fingerprint_locked(snapshot.producer_fingerprint.clone());
                let _ = self.table.default_producer_validation.set(Ok(()));
            }
            if need_support {
                crate::support_facility::publish_default_registry_locked(Arc::clone(
                    &snapshot.support_registry,
                ))?;
                record_published_support_fingerprint_locked(snapshot.support_fingerprint.clone());
            }
            if need_trade {
                crate::trade::segment::publish_trade_registries_locked(
                    snapshot.trade_shortcuts.clone(),
                    snapshot.trade_segments.clone(),
                )?;
                record_published_trade_fingerprint_locked(snapshot.trade_fingerprint.clone());
                let _ = self.table.default_trade_segment_validation.set(Ok(()));
            }
            if need_rules {
                crate::layout::publish_orchestration_rule_catalogs_locked(
                    snapshot.rule_catalogs.clone(),
                )?;
                record_published_orchestration_fingerprint_locked(
                    snapshot.orchestration_fingerprint.clone(),
                );
            }
            if need_roster {
                crate::pool::publish_standalone_roster_locked(snapshot.standalone_roster.clone())?;
                record_published_roster_fingerprint_locked(snapshot.roster_fingerprint.clone());
                newly_logged_roster = true;
            }
            let _ = PUBLISHED_CANONICAL_CORE_FINGERPRINT
                .set(snapshot.canonical_core_fingerprint.clone());
        }
        if newly_logged_roster {
            crate::pool::log_standalone_roster_loaded(&snapshot.roster_label);
        }
        Ok(())
    }
}

fn check_published_fp(
    published: &OnceLock<String>,
    expected: &str,
    subsystem: &str,
    dataset_fp: &str,
) -> Result<()> {
    match published.get() {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(Error::msg(format!(
            "runtime subsystem {subsystem} already published with fingerprint {actual}; refusing mixed runtime dataset {dataset_fp} (expected {expected})"
        ))),
        None => Err(Error::msg(format!(
            "runtime subsystem {subsystem} was published without a tracked fingerprint; refusing mixed runtime dataset {dataset_fp}"
        ))),
    }
}

fn try_build_from_parts(
    instances: &OperatorInstances,
    table: &SkillTable,
    mood_model: &MoodModel,
    training_advice_knowledge: &TrainingAdviceKnowledge,
) -> Result<(String, Arc<BaselineSnapshot>, AuxiliaryRuntimeSnapshot)> {
    let unresolved_refs = table.validate_operator_refs(instances);
    if !unresolved_refs.is_empty() {
        return Err(Error::msg(format!(
            "operator_instances references unknown skill_table ids:\n{}",
            unresolved_refs.join("\n")
        )));
    }
    mood_model.validate()?;
    crate::training_advice::validate_training_advice_knowledge(training_advice_knowledge)?;
    crate::schedule::control_rotation::validate_control_mood_runtime_config(
        instances, table, mood_model,
    )?;

    let baseline_operbox_bytes = crate::skill_table::embedded_fixture_bytes(BASELINE_OPERBOX_FILE)
        .ok_or_else(|| Error::msg("missing embedded baseline operbox fixture"))?;
    let baseline_schedule_bytes =
        crate::skill_table::embedded_fixture_bytes(BASELINE_SCHEDULE_FILE)
            .ok_or_else(|| Error::msg("missing embedded baseline schedule fixture"))?;
    let baseline_snapshot = Arc::new(build_embedded_baseline_snapshot(
        baseline_operbox_bytes,
        baseline_schedule_bytes,
    ));

    let (producer_bytes, producer_label) = read_active_auxiliary_file("producer_rules.json")?;
    let producer_rules =
        crate::response_dependency::parse_and_validate_producer_rule_catalog_from_bytes(
            &producer_bytes,
            table,
            &producer_label,
        )?;
    crate::response_dependency::validate_producer_catalog_for_table(&producer_rules, table)?;

    let support_bytes = crate::support_facility::support_registry_source_bytes();
    let support_registry =
        crate::support_facility::SupportRegistry::parse_and_validate_from_bytes(support_bytes)?;

    let (shortcut_bytes, _) = read_active_auxiliary_file("trade_shortcuts.json")?;
    let trade_shortcuts =
        crate::trade::shortcut::parse_trade_shortcuts_cache_from_bytes(&shortcut_bytes)?;

    let (segment_bytes, _) = read_active_auxiliary_file("trade_segments.json")?;
    let trade_segments =
        crate::trade::segment::parse_trade_segments_cache_from_bytes(&segment_bytes)?;
    crate::trade::segment::validate_trade_segments_against_shortcuts(
        &trade_segments,
        &trade_shortcuts,
    )?;
    crate::trade::segment::validate_trade_segments_against_table(&trade_segments, table)?;

    let (orch_bytes, orch_label) = read_active_auxiliary_file("orchestration_rules.json")?;
    let rule_catalogs =
        crate::layout::parse_orchestration_rule_catalogs_from_bytes(&orch_bytes, &orch_label)?;
    crate::layout::validate_orchestration_rule_catalogs(&rule_catalogs, &trade_segments)?;

    let (roster_bytes, roster_label) = read_active_auxiliary_file("standalone_roster.json")?;
    let standalone_roster =
        crate::pool::parse_standalone_roster_from_bytes(&roster_bytes, &roster_label)?;

    let mut aux_bytes = BTreeMap::new();
    aux_bytes.insert("orchestration_rules.json", orch_bytes.as_slice());
    aux_bytes.insert("producer_rules.json", producer_bytes.as_slice());
    aux_bytes.insert("standalone_roster.json", roster_bytes.as_slice());
    aux_bytes.insert("trade_segments.json", segment_bytes.as_slice());
    aux_bytes.insert("trade_shortcuts.json", shortcut_bytes.as_slice());

    let data_fingerprint = hash_custom_parts(
        instances,
        table,
        mood_model,
        training_advice_knowledge,
        baseline_operbox_bytes,
        baseline_schedule_bytes,
        &aux_bytes,
    );

    let canonical_core_fingerprint =
        hash_canonical_core_parts(instances, table, mood_model, training_advice_knowledge);
    let mood_fingerprint = canonical_mood_fingerprint(mood_model);
    let producer_fingerprint = sha256_bytes_hex(&producer_bytes);
    let support_fingerprint = sha256_bytes_hex(support_bytes);
    let trade_fingerprint = trade_registries_fingerprint(&segment_bytes, &shortcut_bytes);
    let orchestration_fingerprint = sha256_bytes_hex(&orch_bytes);
    let roster_fingerprint = sha256_bytes_hex(&roster_bytes);

    let snapshot = AuxiliaryRuntimeSnapshot {
        baseline_snapshot: Arc::clone(&baseline_snapshot),
        producer_rules,
        support_registry,
        trade_shortcuts,
        trade_segments,
        rule_catalogs,
        standalone_roster,
        roster_label,
        data_fingerprint: data_fingerprint.clone(),
        canonical_core_fingerprint,
        mood_fingerprint,
        producer_fingerprint,
        support_fingerprint,
        trade_fingerprint,
        orchestration_fingerprint,
        roster_fingerprint,
    };

    Ok((data_fingerprint, baseline_snapshot, snapshot))
}

fn read_active_auxiliary_file(name: &str) -> Result<(Vec<u8>, String)> {
    let path = data_path(name)?;
    let bytes = fs::read(&path)
        .map_err(|err| Error::msg(format!("read auxiliary data {}: {err}", path.display())))?;
    Ok((bytes, path.display().to_string()))
}

/// Physically isolated Rayon CPU pool for one request lane (slow or fast).
pub struct IsolatedLanePool {
    lane_name: &'static str,
    threads: usize,
    pool: rayon::ThreadPool,
}

impl IsolatedLanePool {
    pub fn new(lane_name: &'static str, threads: usize) -> Result<Self> {
        let threads = threads.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(move |index| format!("infra-{lane_name}-{index}"))
            .build()
            .map_err(|err| Error::msg(format!("build {lane_name} rayon pool: {err}")))?;
        Ok(Self {
            lane_name,
            threads,
            pool,
        })
    }

    pub fn lane_name(&self) -> &'static str {
        self.lane_name
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Execute `f` inside this dedicated Rayon pool with fresh request-scoped
    /// `SearchMemoScopeGuard`, `HotPathBatchScopeGuard`, `SolverPerfTraceGuard`, and
    /// `PerceptionProjectionScope` plus a `catch_unwind` barrier.
    pub fn install_isolated<R: Send>(
        &self,
        f: impl FnOnce() -> R + Send,
    ) -> std::thread::Result<R> {
        self.pool.install(|| {
            let _memo_scope = crate::search::start_search_memo_scope();
            let _hot_path_scope = crate::profile::start_hot_path_batch_scope();
            let _trace_scope = crate::profile::start_solver_perf_trace("http", self.lane_name);
            let _perception_scope =
                crate::layout::deferred_support::enter_perception_projection(false);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        })
    }

    /// Spawn `f` directly onto this dedicated Rayon pool with fresh request-scoped
    /// TLS memo/hot-path/trace/`PerceptionProjectionScope` guards and run `complete` only after `f`
    /// and its TLS guards have dropped.
    pub fn spawn_isolated<R, F, C>(&self, f: F, complete: C)
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
        C: FnOnce(std::thread::Result<R>) + Send + 'static,
    {
        let lane_name = self.lane_name;
        self.pool.spawn(move || {
            let result = {
                let _memo_scope = crate::search::start_search_memo_scope();
                let _hot_path_scope = crate::profile::start_hot_path_batch_scope();
                let _trace_scope = crate::profile::start_solver_perf_trace("http", lane_name);
                let _perception_scope =
                    crate::layout::deferred_support::enter_perception_projection(false);
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            };
            complete(result);
        });
    }
}

struct LoadedCatalogFiles {
    files: BTreeMap<String, Vec<u8>>,
    labels: BTreeMap<String, String>,
    schedule_display_path: Option<PathBuf>,
}

impl LoadedCatalogFiles {
    fn bytes(&self, name: &str) -> Result<&[u8]> {
        self.files
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| Error::msg(format!("missing catalog {name}")))
    }

    fn label<'a>(&'a self, name: &'a str) -> &'a str {
        self.labels.get(name).map(String::as_str).unwrap_or(name)
    }
}

fn read_data_dir_catalog_files(data_dir: &Path) -> Result<LoadedCatalogFiles> {
    let mut files = BTreeMap::<String, Vec<u8>>::new();
    let mut labels = BTreeMap::<String, String>::new();
    let mut schedule_display_path: Option<PathBuf> = None;
    for name in RUNTIME_CATALOG_FILES {
        let (bytes, label) = if *name == "support_skill_registry.json" {
            (
                crate::support_facility::support_registry_source_bytes().to_vec(),
                (*name).to_string(),
            )
        } else {
            let path = data_dir.join(name);
            if !path.is_file() {
                return Err(Error::msg(format!(
                    "data directory {} missing required catalog {name}",
                    data_dir.display()
                )));
            }
            if *name == BASELINE_SCHEDULE_FILE {
                schedule_display_path = Some(path.clone());
            }
            let bytes = fs::read(&path)
                .map_err(|err| Error::msg(format!("read catalog {}: {err}", path.display())))?;
            (bytes, path.display().to_string())
        };
        files.insert((*name).to_string(), bytes);
        labels.insert((*name).to_string(), label);
    }
    Ok(LoadedCatalogFiles {
        files,
        labels,
        schedule_display_path,
    })
}

fn read_default_catalog_files() -> Result<LoadedCatalogFiles> {
    let mut files = BTreeMap::<String, Vec<u8>>::new();
    let mut labels = BTreeMap::<String, String>::new();
    let mut schedule_display_path: Option<PathBuf> = None;
    for name in RUNTIME_CATALOG_FILES {
        let (bytes, label) = if *name == "support_skill_registry.json" {
            (
                crate::support_facility::support_registry_source_bytes().to_vec(),
                (*name).to_string(),
            )
        } else {
            let path = data_path(name)?;
            if *name == BASELINE_SCHEDULE_FILE {
                schedule_display_path = Some(path.clone());
            }
            let bytes = fs::read(&path)
                .map_err(|err| Error::msg(format!("read catalog {}: {err}", path.display())))?;
            (bytes, path.display().to_string())
        };
        files.insert((*name).to_string(), bytes);
        labels.insert((*name).to_string(), label);
    }
    Ok(LoadedCatalogFiles {
        files,
        labels,
        schedule_display_path,
    })
}

fn build_fingerprint_and_baseline(
    files: &BTreeMap<String, Vec<u8>>,
    schedule_display_path: Option<PathBuf>,
) -> Result<(String, BaselineSnapshot)> {
    let fingerprint = hash_catalog_entries(files);
    let operbox_bytes = files
        .get(BASELINE_OPERBOX_FILE)
        .ok_or_else(|| Error::msg(format!("missing catalog {BASELINE_OPERBOX_FILE}")))?;
    let schedule_bytes = files
        .get(BASELINE_SCHEDULE_FILE)
        .ok_or_else(|| Error::msg(format!("missing catalog {BASELINE_SCHEDULE_FILE}")))?;
    let operbox = OperBox::from_json_bytes(operbox_bytes)
        .map_err(|err| Error::msg(format!("parse catalog {BASELINE_OPERBOX_FILE}: {err}")))?;
    let schedule = parse_maa_schedule_bytes(schedule_bytes)
        .map_err(|err| Error::msg(format!("parse catalog {BASELINE_SCHEDULE_FILE}: {err}")))?;
    if schedule.plans.is_empty() {
        return Err(Error::msg("schedule_export: no plans"));
    }
    let schedule_path_label = schedule_display_path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| BASELINE_SCHEDULE_FILE.to_string());
    let baseline = BaselineSnapshot {
        operbox,
        schedule,
        baseline_label: format!("{schedule_path_label} (full_e2)"),
    };
    Ok((fingerprint, baseline))
}

fn build_embedded_baseline_snapshot(
    operbox_bytes: &[u8],
    schedule_bytes: &[u8],
) -> BaselineSnapshot {
    let operbox =
        OperBox::from_json_bytes(operbox_bytes).expect("embedded baseline operbox fixture parses");
    let schedule = parse_maa_schedule_bytes(schedule_bytes)
        .expect("embedded baseline schedule fixture parses");
    assert!(
        !schedule.plans.is_empty(),
        "embedded baseline schedule fixture must contain plans"
    );
    BaselineSnapshot {
        operbox,
        schedule,
        baseline_label: format!("{BASELINE_SCHEDULE_FILE} (full_e2)"),
    }
}

fn canonical_mood_bytes(mood_model: &MoodModel) -> Vec<u8> {
    struct CanonicalF64(f64);

    impl serde::Serialize for CanonicalF64 {
        fn serialize<S: serde::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            let normalized = if self.0 == 0.0 { 0.0 } else { self.0 };
            if normalized.is_finite() {
                serializer.serialize_f64(normalized)
            } else {
                serializer.serialize_u64(normalized.to_bits())
            }
        }
    }

    #[derive(serde::Serialize)]
    struct CanonicalMoodClear<'a> {
        name: &'a str,
        facility: &'a str,
        elite: u8,
        scope: &'a str,
    }

    #[derive(serde::Serialize)]
    struct CanonicalOperatorMoodSkill<'a> {
        slot: u8,
        min_room_occupancy: usize,
        name: &'a str,
        facility: &'a str,
        elite: u8,
        scope: &'a str,
        drain_delta: CanonicalF64,
        recipe: Option<&'a str>,
        skill: &'a str,
    }

    #[derive(serde::Serialize)]
    struct CanonicalControlGlobalRecovery<'a> {
        name: &'a str,
        elite: u8,
        value: CanonicalF64,
        covers: &'a [String],
        spread_smiley: bool,
        bonus_when_control_contains: Option<&'a str>,
        bonus_value: CanonicalF64,
        human_fireworks_step: Option<u32>,
        human_fireworks_bonus_per_step: CanonicalF64,
    }

    #[derive(serde::Serialize)]
    struct CanonicalControlPairRecovery<'a> {
        source: &'a str,
        partner: &'a str,
        elite: u8,
        value: CanonicalF64,
        source_buff_id: &'a str,
    }

    #[derive(serde::Serialize)]
    struct CanonicalControlSmileyProvider<'a> {
        name: &'a str,
        elite: u8,
    }

    #[derive(serde::Serialize)]
    struct CanonicalControlSmileyRecovery<'a> {
        per_provider: CanonicalF64,
        providers: Vec<CanonicalControlSmileyProvider<'a>>,
    }

    #[derive(serde::Serialize)]
    struct CanonicalControlFactionRecovery<'a> {
        id: &'a str,
        providers: &'a [String],
        members: &'a [String],
        per_member: CanonicalF64,
    }

    #[derive(serde::Serialize)]
    struct CanonicalDormRecoverySkill<'a> {
        name: &'a str,
        elite: u8,
        kind: &'a str,
        value: CanonicalF64,
        also_group: Option<CanonicalF64>,
        self_delta: Option<CanonicalF64>,
        no_external: bool,
        skill: &'a str,
    }

    #[derive(serde::Serialize)]
    struct CanonicalMoodModel<'a> {
        mood_cap: CanonicalF64,
        base_drain_per_hour: CanonicalF64,
        full_control_reduction: CanonicalF64,
        rest_threshold: CanonicalF64,
        facility_occupancy_reduction: BTreeMap<&'a str, BTreeMap<&'a str, CanonicalF64>>,
        dorm_recovery_by_level: BTreeMap<&'a str, CanonicalF64>,
        mood_clear_self: Vec<CanonicalMoodClear<'a>>,
        operator_mood_skills: Vec<CanonicalOperatorMoodSkill<'a>>,
        control_global_recovery: Vec<CanonicalControlGlobalRecovery<'a>>,
        control_pair_recovery: Vec<CanonicalControlPairRecovery<'a>>,
        control_smiley_recovery: Option<CanonicalControlSmileyRecovery<'a>>,
        control_faction_recovery: Vec<CanonicalControlFactionRecovery<'a>>,
        dorm_recovery_skills: Vec<CanonicalDormRecoverySkill<'a>>,
        simulation_catalog: Option<&'a crate::mood::MoodSimulationCatalog>,
    }

    let canonical_mood = CanonicalMoodModel {
        mood_cap: CanonicalF64(mood_model.mood_cap),
        base_drain_per_hour: CanonicalF64(mood_model.base_drain_per_hour),
        full_control_reduction: CanonicalF64(mood_model.full_control_reduction),
        rest_threshold: CanonicalF64(mood_model.rest_threshold),
        facility_occupancy_reduction: mood_model
            .facility_occupancy_reduction
            .iter()
            .map(|(facility, counts)| {
                (
                    facility.as_str(),
                    counts
                        .iter()
                        .map(|(count, val)| (count.as_str(), CanonicalF64(*val)))
                        .collect(),
                )
            })
            .collect(),
        dorm_recovery_by_level: mood_model
            .dorm_recovery_by_level
            .iter()
            .map(|(level, val)| (level.as_str(), CanonicalF64(*val)))
            .collect(),
        mood_clear_self: mood_model
            .mood_clear_self
            .iter()
            .map(|entry| CanonicalMoodClear {
                name: &entry.name,
                facility: &entry.facility,
                elite: entry.elite,
                scope: &entry.scope,
            })
            .collect(),
        operator_mood_skills: mood_model
            .operator_mood_skills
            .iter()
            .map(|entry| CanonicalOperatorMoodSkill {
                slot: entry.slot,
                min_room_occupancy: entry.min_room_occupancy,
                name: &entry.name,
                facility: &entry.facility,
                elite: entry.elite,
                scope: &entry.scope,
                drain_delta: CanonicalF64(entry.drain_delta),
                recipe: entry.recipe.as_deref(),
                skill: &entry.skill,
            })
            .collect(),
        control_global_recovery: mood_model
            .control_global_recovery
            .iter()
            .map(|entry| CanonicalControlGlobalRecovery {
                name: &entry.name,
                elite: entry.elite,
                value: CanonicalF64(entry.value),
                covers: &entry.covers,
                spread_smiley: entry.spread_smiley,
                bonus_when_control_contains: entry.bonus_when_control_contains.as_deref(),
                bonus_value: CanonicalF64(entry.bonus_value),
                human_fireworks_step: entry.human_fireworks_step,
                human_fireworks_bonus_per_step: CanonicalF64(entry.human_fireworks_bonus_per_step),
            })
            .collect(),
        control_pair_recovery: mood_model
            .control_pair_recovery
            .iter()
            .map(|entry| CanonicalControlPairRecovery {
                source: &entry.source,
                partner: &entry.partner,
                elite: entry.elite,
                value: CanonicalF64(entry.value),
                source_buff_id: &entry.source_buff_id,
            })
            .collect(),
        control_smiley_recovery: mood_model.control_smiley_recovery.as_ref().map(|entry| {
            CanonicalControlSmileyRecovery {
                per_provider: CanonicalF64(entry.per_provider),
                providers: entry
                    .providers
                    .iter()
                    .map(|p| CanonicalControlSmileyProvider {
                        name: &p.name,
                        elite: p.elite,
                    })
                    .collect(),
            }
        }),
        control_faction_recovery: mood_model
            .control_faction_recovery
            .iter()
            .map(|entry| CanonicalControlFactionRecovery {
                id: &entry.id,
                providers: &entry.providers,
                members: &entry.members,
                per_member: CanonicalF64(entry.per_member),
            })
            .collect(),
        dorm_recovery_skills: mood_model
            .dorm_recovery_skills
            .iter()
            .map(|entry| CanonicalDormRecoverySkill {
                name: &entry.name,
                elite: entry.elite,
                kind: &entry.kind,
                value: CanonicalF64(entry.value),
                also_group: entry.also_group.map(CanonicalF64),
                self_delta: entry.self_delta.map(CanonicalF64),
                no_external: entry.no_external,
                skill: &entry.skill,
            })
            .collect(),
        simulation_catalog: mood_model.simulation_catalog.as_ref(),
    };
    serde_json::to_vec(&canonical_mood).expect("canonical mood serializes")
}

fn canonical_parts_bytes(
    instances: &OperatorInstances,
    table: &SkillTable,
    mood_model: &MoodModel,
    training_advice_knowledge: &TrainingAdviceKnowledge,
) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    #[derive(serde::Serialize)]
    struct CanonicalFacilityBinding<'a> {
        buff_ids: &'a [String],
        stepwise: bool,
        min_elite: u8,
    }

    #[derive(serde::Serialize)]
    struct CanonicalOperatorInstance<'a> {
        name: &'a str,
        tier: &'a str,
        tags: &'a [String],
        facilities: BTreeMap<&'a str, CanonicalFacilityBinding<'a>>,
    }

    let instances_map: BTreeMap<&str, CanonicalOperatorInstance<'_>> = instances
        .iter()
        .map(|(key, inst)| {
            let facilities = inst
                .facilities
                .iter()
                .map(|(facility, binding)| {
                    (
                        facility.as_str(),
                        CanonicalFacilityBinding {
                            buff_ids: &binding.buff_ids,
                            stepwise: binding.stepwise,
                            min_elite: binding.min_elite,
                        },
                    )
                })
                .collect();
            (
                key.as_str(),
                CanonicalOperatorInstance {
                    name: &inst.name,
                    tier: &inst.tier,
                    tags: &inst.tags,
                    facilities,
                },
            )
        })
        .collect();
    let instances_bytes = serde_json::to_vec(&instances_map)
        .unwrap_or_else(|_| format!("{instances:?}").into_bytes());

    let mut skills = Vec::new();
    for dense_id in 0..=u16::MAX {
        let Some(skill) = table.get_by_dense_id(dense_id) else {
            break;
        };
        skills.push(skill);
    }
    skills.sort_by(|left, right| left.id.cmp(&right.id));
    let table_bytes =
        serde_json::to_vec(&skills).unwrap_or_else(|_| format!("{skills:?}").into_bytes());

    let mood_bytes = canonical_mood_bytes(mood_model);
    let advice_bytes = serde_json::to_vec(training_advice_knowledge)
        .unwrap_or_else(|_| format!("{training_advice_knowledge:?}").into_bytes());
    (instances_bytes, table_bytes, mood_bytes, advice_bytes)
}

fn update_hash_section(hasher: &mut Sha256, label: &str, bytes: &[u8]) {
    hasher.update(label.as_bytes());
    hasher.update(b"\0");
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(b"\0");
    hasher.update(bytes);
    hasher.update(b"\0");
}

pub(crate) fn canonical_mood_fingerprint(mood_model: &MoodModel) -> String {
    sha256_bytes_hex(&canonical_mood_bytes(mood_model))
}

fn hash_canonical_core_parts(
    instances: &OperatorInstances,
    table: &SkillTable,
    mood_model: &MoodModel,
    training_advice_knowledge: &TrainingAdviceKnowledge,
) -> String {
    let (instances_bytes, table_bytes, mood_bytes, advice_bytes) =
        canonical_parts_bytes(instances, table, mood_model, training_advice_knowledge);
    let mut hasher = Sha256::new();
    hasher.update(b"arkinfra_canonical_core_v1\0");
    update_hash_section(&mut hasher, "operator_instances", &instances_bytes);
    update_hash_section(&mut hasher, "skill_table", &table_bytes);
    update_hash_section(&mut hasher, "mood_model", &mood_bytes);
    update_hash_section(&mut hasher, "training_advice_knowledge", &advice_bytes);
    hasher.finalize_hex()
}

fn hash_custom_parts(
    instances: &OperatorInstances,
    table: &SkillTable,
    mood_model: &MoodModel,
    training_advice_knowledge: &TrainingAdviceKnowledge,
    baseline_operbox_bytes: &[u8],
    baseline_schedule_bytes: &[u8],
    aux_bytes: &BTreeMap<&str, &[u8]>,
) -> String {
    let (instances_bytes, table_bytes, mood_bytes, advice_bytes) =
        canonical_parts_bytes(instances, table, mood_model, training_advice_knowledge);

    let mut hasher = Sha256::new();
    hasher.update(CUSTOM_PARTS_FINGERPRINT_SCOPE.as_bytes());
    hasher.update(b"\0");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    hasher.update(crate::contracts::HTTP_API_VERSION.as_bytes());
    hasher.update(b"\0");
    update_hash_section(&mut hasher, "operator_instances", &instances_bytes);
    update_hash_section(&mut hasher, "skill_table", &table_bytes);
    update_hash_section(&mut hasher, "mood_model", &mood_bytes);
    update_hash_section(&mut hasher, "training_advice_knowledge", &advice_bytes);
    update_hash_section(
        &mut hasher,
        "support_skill_registry",
        crate::support_facility::support_registry_source_bytes(),
    );
    update_hash_section(&mut hasher, "baseline_operbox", baseline_operbox_bytes);
    update_hash_section(&mut hasher, "baseline_schedule", baseline_schedule_bytes);
    for (aux_name, bytes) in aux_bytes {
        update_hash_section(&mut hasher, aux_name, bytes);
    }
    hasher.finalize_hex()
}

fn hash_catalog_entries(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DATA_FINGERPRINT_SCOPE.as_bytes());
    hasher.update(b"\0");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    hasher.update(crate::contracts::HTTP_API_VERSION.as_bytes());
    hasher.update(b"\0");
    for (name, bytes) in files {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(b"\0");
        hasher.update(bytes);
        hasher.update(b"\0");
    }
    hasher.finalize_hex()
}

struct Sha256 {
    state: [u32; 8],
    bit_len: u64,
    buffer: [u8; 64],
    buffer_len: usize,
}

impl Sha256 {
    const H_INIT: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H_INIT,
            bit_len: 0,
            buffer: [0u8; 64],
            buffer_len: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        let mut offset = 0;
        self.bit_len = self.bit_len.wrapping_add((data.len() as u64) * 8);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            offset += take;
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while offset + 64 <= data.len() {
            let block: &[u8; 64] = data[offset..offset + 64]
                .try_into()
                .expect("64-byte SHA-256 block");
            self.compress(block);
            offset += 64;
        }
        if offset < data.len() {
            let rem = data.len() - offset;
            self.buffer[..rem].copy_from_slice(&data[offset..]);
            self.buffer_len = rem;
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..(i + 1) * 4].try_into().expect("u32 chunk"));
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let add = [a, b, c, d, e, f, g, h];
        for (slot, delta) in self.state.iter_mut().zip(add) {
            *slot = slot.wrapping_add(delta);
        }
    }

    fn finalize_hex(mut self) -> String {
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&self.bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(out, "{word:08x}");
        }
        out
    }
}
