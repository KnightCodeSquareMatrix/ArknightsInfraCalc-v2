//! Shared read-only runtime state and startup OnceLock warmup.

use crate::error::Result;
use crate::instances::{default_instances_path, OperatorInstances};
use crate::mood::{default_mood_model, MoodModel};
use crate::skill_table::{default_skill_table_path, SkillTable};
use crate::training_advice::{
    default_training_advice_knowledge_path, load_training_advice_knowledge, TrainingAdviceKnowledge,
};

/// Shared read-only runtime datasets required by automatic solve, manual evaluation, and mood simulation.
#[derive(Debug, Clone)]
pub struct SolverCoreData {
    pub instances: OperatorInstances,
    pub table: SkillTable,
    pub mood_model: MoodModel,
    pub training_advice_knowledge: TrainingAdviceKnowledge,
}

impl SolverCoreData {
    /// Load all required runtime datasets fail-fast from the configured data directory and warm up OnceLocks.
    pub fn load_default() -> Result<Self> {
        let instances = OperatorInstances::load(&default_instances_path()?)?;
        let table = SkillTable::load(&default_skill_table_path()?)?;
        let mood_model = default_mood_model()?.clone();
        let training_advice_knowledge =
            load_training_advice_knowledge(&default_training_advice_knowledge_path()?)?;
        let core = Self {
            instances,
            table,
            mood_model,
            training_advice_knowledge,
        };
        core.warmup_once_locks()?;
        Ok(core)
    }

    /// Construct from preloaded runtime datasets.
    pub fn from_parts(
        instances: OperatorInstances,
        table: SkillTable,
        mood_model: MoodModel,
        training_advice_knowledge: TrainingAdviceKnowledge,
    ) -> Self {
        Self {
            instances,
            table,
            mood_model,
            training_advice_knowledge,
        }
    }

    /// Eagerly initialize and validate all internal `OnceLock` registries fail-fast.
    pub fn warmup_once_locks(&self) -> Result<()> {
        let _ = default_mood_model()?;
        let _ = crate::response_dependency::producer_rule_catalog(&self.table)?;
        crate::support_facility::ensure_default_registry_loaded()?;
        crate::trade::shortcut::ensure_trade_shortcuts_loaded()?;
        crate::trade::segment::ensure_trade_segments_loaded()?;
        crate::layout::warmup_rule_catalogs()?;
        crate::pool::ensure_standalone_roster_loaded()?;
        Ok(())
    }
}
