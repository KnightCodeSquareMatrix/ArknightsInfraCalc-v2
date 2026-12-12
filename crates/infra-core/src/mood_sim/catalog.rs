//! Mood simulation rule catalog, variable producers, condition evaluator, and rate ledger.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::expansion::{ExactRational, SimBudget};

use crate::cancel::CancelToken;

use crate::contracts::{
    ContractFacilityKind, ContractFactoryRecipeKind, ContractRoomProduct, MoodOperatorRateLedger,
    MoodRateItem, MoodRateSide,
};
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::mood::{
    MoodModel, MoodSimCondArg, MoodSimCondition, MoodSimEquip, MoodSimProducer,
    MoodSimProducerHolder, MoodSimSkill,
};
use crate::runtime::SolverCoreData;
use crate::skill_table::SkillTable;
use crate::support_facility::{SupportEffect, SupportFacility, SupportRegistry};
use crate::tier::PromotionTier;
use crate::types::{Action, Condition, MoodDrainScope, RecipeKind, Selector};

pub(crate) const FIAMMETTA_SKILL_TEMPLATE: &str = "M15a";
pub(crate) const FIAMMETTA_OPERATOR: &str = "菲亚梅塔";
pub(crate) const MONSTER_CUISINE: &str = "魔物料理";

const WORKPLACE_TYPES: [&str; 5] = ["power", "manufacturing", "trading", "office", "reception"];
const WANDERMEDIC_OPERATORS: [&str; 5] = ["纯烬艾雅法拉", "桑葚", "蜜莓", "褐果", "哈洛德"];

#[derive(Debug, Clone, Copy)]
pub(crate) enum EvalBoundaryMode<'a> {
    ExactPoint,
    RightLimit { dirs: &'a [i8] },
}

#[inline]
fn cmp_mood_thresh(mood_acc: &ExactRational, thresh: f64) -> Ordering {
    if thresh >= 0.0 && thresh <= 24.0 && thresh.fract() == 0.0 {
        mood_acc.cmp_u64(thresh as u64)
    } else if let Ok(r) = ExactRational::from_decimal_f64(thresh) {
        mood_acc.cmp(&r)
    } else {
        Ordering::Equal
    }
}

#[inline]
pub(crate) fn is_op_active(op: &SimOp, mode: EvalBoundaryMode<'_>) -> bool {
    match mode {
        EvalBoundaryMode::ExactPoint => op.mood_acc.signum() > 0,
        EvalBoundaryMode::RightLimit { dirs } => {
            op.mood_acc.signum() > 0
                || (op.mood_acc.signum() >= 0 && dirs.get(op.id).copied().unwrap_or(0) > 0)
        }
    }
}

/// D6: Whether an operator rejects external dormitory recovery (e.g. 菲亚梅塔「自律」).
/// Independent of `is_op_active`: exclusive self-recovery applies even at 0 mood, while
/// ordinary 0-mood operators return `false` so they still receive dorm recovery (Counterexample #3).
#[inline]
pub(crate) fn rejects_external_dorm_recovery(op: &SimOp) -> bool {
    op.skills
        .iter()
        .any(|s| s.kind == "dorm_self" && s.exclusive)
}

/// `#18.1`: Active worker headcount for facility/control-center occupancy drain reduction.
#[inline]
fn active_worker_count(ops: &[SimOp], op_ids: &[usize], mode: EvalBoundaryMode<'_>) -> usize {
    op_ids
        .iter()
        .filter(|&&oid| is_op_active(&ops[oid], mode))
        .count()
}

#[inline]
pub(crate) fn mood_lt(op: &SimOp, thresh: f64, mode: EvalBoundaryMode<'_>) -> bool {
    let cmp = cmp_mood_thresh(&op.mood_acc, thresh);
    match mode {
        EvalBoundaryMode::ExactPoint => cmp == Ordering::Less,
        EvalBoundaryMode::RightLimit { dirs } => match cmp {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => dirs.get(op.id).copied().unwrap_or(0) < 0,
        },
    }
}

#[inline]
pub(crate) fn mood_le(op: &SimOp, thresh: f64, mode: EvalBoundaryMode<'_>) -> bool {
    let cmp = cmp_mood_thresh(&op.mood_acc, thresh);
    match mode {
        EvalBoundaryMode::ExactPoint => cmp != Ordering::Greater,
        EvalBoundaryMode::RightLimit { dirs } => match cmp {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => dirs.get(op.id).copied().unwrap_or(0) <= 0,
        },
    }
}

#[inline]
pub(crate) fn mood_gt(op: &SimOp, thresh: f64, mode: EvalBoundaryMode<'_>) -> bool {
    let cmp = cmp_mood_thresh(&op.mood_acc, thresh);
    match mode {
        EvalBoundaryMode::ExactPoint => cmp == Ordering::Greater,
        EvalBoundaryMode::RightLimit { dirs } => match cmp {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => dirs.get(op.id).copied().unwrap_or(0) > 0,
        },
    }
}

#[inline]
pub(crate) fn mood_ge(op: &SimOp, thresh: f64, mode: EvalBoundaryMode<'_>) -> bool {
    let cmp = cmp_mood_thresh(&op.mood_acc, thresh);
    match mode {
        EvalBoundaryMode::ExactPoint => cmp != Ordering::Less,
        EvalBoundaryMode::RightLimit { dirs } => match cmp {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => dirs.get(op.id).copied().unwrap_or(0) >= 0,
        },
    }
}

pub(crate) fn contract_recipe_to_str(recipe: ContractFactoryRecipeKind) -> &'static str {
    match recipe {
        ContractFactoryRecipeKind::All => "all",
        ContractFactoryRecipeKind::BattleRecord => "battle_record",
        ContractFactoryRecipeKind::Gold => "gold",
        ContractFactoryRecipeKind::Originium => "originium",
    }
}

pub(crate) fn contract_room_product_to_recipe(
    kind: ContractFacilityKind,
    product: Option<&ContractRoomProduct>,
) -> Result<Option<String>> {
    match (kind, product) {
        (
            ContractFacilityKind::Factory,
            Some(ContractRoomProduct::Factory(crate::contracts::ContractFactoryRoomProduct {
                factory,
            })),
        ) => Ok(Some(contract_recipe_to_str(factory.recipe).to_string())),
        (ContractFacilityKind::Factory, None) => Ok(Some("gold".to_string())),
        (ContractFacilityKind::TradePost, Some(ContractRoomProduct::Trade(_)) | None) => Ok(None),
        (_, None) => Ok(None),
        _ => Err(Error::msg(format!(
            "room kind {:?} does not accept product {:?}",
            kind, product
        ))),
    }
}

fn recipe_kind_to_str(recipe: RecipeKind) -> &'static str {
    match recipe {
        RecipeKind::All => "all",
        RecipeKind::BattleRecord => "battle_record",
        RecipeKind::Gold => "gold",
        RecipeKind::Originium => "originium",
    }
}

#[derive(Debug, Clone)]
pub(crate) enum SharedStr {
    Static(&'static str),
    Shared(Arc<str>),
}

impl SharedStr {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Shared(s) => s,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.as_str().len()
    }
}

impl PartialEq for SharedStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for SharedStr {}

impl PartialOrd for SharedStr {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SharedStr {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl std::hash::Hash for SharedStr {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl std::ops::Deref for SharedStr {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SimSkill {
    pub(crate) inner: MoodSimSkill,
    pub(crate) id_arc: Arc<str>,
    pub(crate) name_arc: Arc<str>,
    pub(crate) owner_max_group_arc: Option<Arc<str>>,
}

impl SimSkill {
    fn from_mood_skill(skill: MoodSimSkill) -> Self {
        let id_arc: Arc<str> = Arc::from(skill.id.as_str());
        let name_arc: Arc<str> = Arc::from(skill.name.as_str());
        let owner_max_group_arc: Option<Arc<str>> = skill
            .max_group
            .as_ref()
            .map(|g| Arc::from(format!("owner:{g}")));
        Self {
            inner: skill,
            id_arc,
            name_arc,
            owner_max_group_arc,
        }
    }
}

impl std::ops::Deref for SimSkill {
    type Target = MoodSimSkill;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SimOp {
    pub(crate) id: usize,
    pub(crate) name: String,
    pub(crate) name_arc: Arc<str>,
    pub(crate) elite: u8,
    pub(crate) level: u32,
    pub(crate) mood: f64,
    pub(crate) mood_acc: ExactRational,
    pub(crate) skills: Vec<SimSkill>,
}

impl SimOp {
    #[inline]
    pub(crate) fn set_mood_f64(&mut self, value: f64) -> Result<()> {
        self.mood_acc = ExactRational::from_decimal_f64(value)?;
        self.mood = self.mood_acc.to_f64();
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SimRoom {
    pub(crate) id: String,
    pub(crate) room_type: String,
    pub(crate) level: u8,
    pub(crate) capacity: usize,
    pub(crate) recipe: Option<String>,
    pub(crate) op_ids: Vec<usize>,
    pub(crate) slot_op_ids: Vec<Option<usize>>,
    /// Explicitly locked empty dormitory bed indices (`ResolvedDormSlot::LockedEmpty`).
    pub(crate) locked_empty_slots: Vec<usize>,
    /// Explicitly locked named operators in this dormitory (`ResolvedDormSlot::LockedOccupied`),
    /// retained on the single physical-world room model for downstream v2 projection & lock queries.
    #[allow(dead_code)]
    pub(crate) locked_op_ids: Vec<usize>,
    /// Unified occupancy entry order (retained occupants ahead in prior order, newly entered
    /// occupants behind in slot / idle insertion order). Shared by Fiammetta `Previous` and
    /// `DormSingleTracker` (Counterexample #5).
    pub(crate) entry_order: Vec<usize>,
    /// Effective dormitory bed indices open for anonymous autofill (strictly excluding `LockedEmpty`).
    pub(crate) autofill_open_slots: Vec<usize>,
    /// D10 headcount-only projection (`occupied + effective anonymous autofill beds`).
    /// Used exclusively by headcount-only basis formulas (`dorm_operator`, `dorm_room_operator`).
    pub(crate) autofill_projected_count: usize,
}

impl SimRoom {
    #[inline]
    pub(crate) fn projected_occupant_count(&self) -> usize {
        self.autofill_projected_count.max(self.op_ids.len())
    }

    #[inline]
    pub(crate) fn is_locked_empty_slot(&self, slot_idx: usize) -> bool {
        self.locked_empty_slots.contains(&slot_idx)
    }

    #[inline]
    pub(crate) fn is_slot_available_for_placement(&self, slot_idx: usize) -> bool {
        slot_idx < self.capacity
            && self.slot_op_ids.get(slot_idx).copied().flatten().is_none()
            && !self.is_locked_empty_slot(slot_idx)
    }

    #[inline]
    pub(crate) fn first_available_bed(&self) -> Option<usize> {
        (0..self.capacity).find(|&idx| self.is_slot_available_for_placement(idx))
    }

    #[inline]
    pub(crate) fn has_available_bed(&self) -> bool {
        self.first_available_bed().is_some()
    }

    pub(crate) fn sync_op_ids_and_projection(&mut self) {
        self.op_ids = self.slot_op_ids.iter().flatten().copied().collect();
        self.entry_order.retain(|oid| self.op_ids.contains(oid));
        for &oid in &self.op_ids {
            if !self.entry_order.contains(&oid) {
                self.entry_order.push(oid);
            }
        }
        let open_unoccupied_autofill = self
            .autofill_open_slots
            .iter()
            .filter(|&&idx| {
                self.slot_op_ids.get(idx).copied().flatten().is_none()
                    && !self.is_locked_empty_slot(idx)
            })
            .count();
        self.autofill_projected_count = self.op_ids.len() + open_unoccupied_autofill;
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SimWorld {
    pub(crate) rooms: Vec<SimRoom>,
    pub(crate) initial: BTreeMap<String, f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedCatalog {
    pub(crate) known_operators: HashSet<String>,
    pub(crate) factions: BTreeMap<String, Vec<String>>,
    pub(crate) spread: HashSet<String>,
    pub(crate) producers: Vec<MoodSimProducer>,
    pub(crate) skills: BTreeMap<String, MoodSimSkill>,
    pub(crate) operators: BTreeMap<String, Vec<String>>,
    pub(crate) equips: BTreeMap<String, BTreeMap<String, MoodSimEquip>>,
    pub(crate) tier_up_gated_skills: HashSet<String>,
}

pub(crate) fn base_id(id: &str) -> &str {
    id.split('#').next().unwrap_or(id)
}

pub(crate) fn is_working_room(room_type: &str) -> bool {
    !matches!(room_type, "dormitory" | "workshop" | "training")
}

impl ResolvedCatalog {
    pub(crate) fn from_core(core: &SolverCoreData) -> Result<(Self, Option<String>)> {
        if let Some(sim) = &core.mood_model.simulation_catalog {
            if sim.known_operators.is_empty() || sim.skills.is_empty() {
                return Err(Error::msg(
                    "mood_model.simulation_catalog must not be empty when provided",
                ));
            }
            let mut catalog = Self {
                known_operators: sim.known_operators.iter().cloned().collect(),
                factions: sim.factions.clone(),
                spread: sim.spread.iter().cloned().collect(),
                producers: sim.producers.clone(),
                skills: sim.skills.clone(),
                operators: sim.operators.clone(),
                equips: sim.equips.clone(),
                tier_up_gated_skills: HashSet::new(),
            };
            Self::enrich_simulation_catalog(&mut catalog, core);
            return Ok((catalog, None));
        }
        let catalog = Self::synthesize_from_core(&core.mood_model, &core.instances, &core.table)?;
        Ok((
            catalog,
            Some(
                "simulation_catalog_missing: using fallback catalog synthesized from SolverCoreData"
                    .to_string(),
            ),
        ))
    }

    fn enrich_simulation_catalog(catalog: &mut Self, core: &SolverCoreData) {
        catalog.sync_control_global_recovery(&core.mood_model);

        for op in WANDERMEDIC_OPERATORS {
            let entry = catalog.factions.entry(op.to_string()).or_default();
            if !entry.iter().any(|f| f == "行医") {
                entry.push("行医".to_string());
            }
        }

        for producer in &mut catalog.producers {
            if producer.facility_types.is_empty() {
                producer.facility_types = infer_producer_facilities(
                    &producer.id,
                    &producer.holders,
                    &core.table,
                    &core.instances,
                );
            }
            let Some(buff_id) = producer_id_to_buff_id(&producer.id)
                .or_else(|| core.table.get(&producer.id).map(|_| producer.id.clone()))
            else {
                continue;
            };
            let Some(skill_def) = core.table.get(&buff_id) else {
                continue;
            };
            for atom in &skill_def.atoms {
                let Action::StateProduce { key, amount } = &atom.action else {
                    continue;
                };
                if producer_var(&buff_id, key) == producer.var_name
                    && atom_condition_to_producer_str(atom.condition.as_ref()) == producer.condition
                {
                    producer.value = *amount;
                    producer.count = producer_basis(
                        &buff_id,
                        mm_facility_to_sim(&skill_def.facility),
                        atom.selector.as_ref(),
                    );
                    break;
                }
            }
        }

        // Preserve dual conditional StateProduce actions from `SkillTable` (e.g. 令 5198
        // `mood_below_or_eq_12 -> 感知信息` and 夕 `mood_above_or_eq_12 -> 感知信息`).
        for (buff_id, op_name, tier_idx) in [
            ("control_costToBD[000]", "令", 2u8),
            ("control_mp_cost&bd2[000]", "夕", 0u8),
        ] {
            let Some(skill_def) = core.table.get(buff_id) else {
                continue;
            };
            let fac_sim = mm_facility_to_sim(&skill_def.facility).to_string();
            for atom in &skill_def.atoms {
                let Action::StateProduce {
                    key: state_key,
                    amount,
                } = &atom.action
                else {
                    continue;
                };
                let cond_str = atom_condition_to_producer_str(atom.condition.as_ref());
                let var_name = state_key_to_sim_var(state_key).to_string();
                let already_present = catalog.producers.iter().any(|p| {
                    p.var_name == var_name
                        && p.condition == cond_str
                        && p.holders.iter().any(|h| h.name == op_name)
                });
                if !already_present {
                    catalog.producers.push(MoodSimProducer {
                        id: buff_id.to_string(),
                        var_name,
                        value: *amount,
                        count: producer_basis(buff_id, &fac_sim, atom.selector.as_ref()),
                        condition: cond_str,
                        skill: skill_def.skill_name.clone(),
                        facility_types: vec![fac_sim.clone()],
                        holders: vec![MoodSimProducerHolder {
                            name: op_name.to_string(),
                            elite: tier_idx,
                            level: 1,
                        }],
                    });
                }
            }
        }

        // Align `余`「调众口」 & `纯烬艾雅法拉`「火山温泉浴」 dynamic base count basis.
        if let Some(s) = catalog.skills.get_mut("dorm_rec_all&group_000#1") {
            if s.basis.is_none() {
                s.basis = Some("sui_in_base_cap4".to_string());
            }
        }
        if let Some(s) = catalog.skills.get_mut("dorm_rec_all&profession_000#1") {
            if s.basis.is_none() {
                s.basis = Some("wandermedic_in_base_cap4".to_string());
            }
        }

        // Align `祐天寺若麦`「成效优先」 target (`丰川祥子`, not `若麦`).
        for sid in ["control_mp&meet_spd_000#1", "control_mp_cost&bd3_010#1"] {
            if let Some(s) = catalog.skills.get_mut(sid) {
                s.kind = "room_others_consume".to_string();
                s.condition = Some(MoodSimCondition {
                    name: "_cond_target_is".to_string(),
                    args: vec![MoodSimCondArg::List(vec!["丰川祥子".to_string()])],
                });
            }
        }

        // Align `赫拉格`「挣脱」: `dorm_group` for all dorm operators EXCEPT self (`owner_id != op_id`).
        if let Some(s) = catalog.skills.get_mut("dorm_rec_all&oneself_011#1") {
            s.kind = "dorm_group".to_string();
            s.condition = Some(MoodSimCondition {
                name: "_cond_exclude_self".to_string(),
                args: Vec::new(),
            });
        }

        // Align control-center dormitory recovery max-group (`领袖`/`战纹`/`巡心`/`羁绊相生#1`).
        for sid in [
            "control_dorm_rec_000#1",
            "control_dorm_rec_001#1",
            "control_dorm_rec_002#1",
            "control_dorm_rec2_000#1",
        ] {
            if let Some(s) = catalog.skills.get_mut(sid) {
                if s.max_group.is_none() {
                    s.max_group = Some("cc_dorm_recover".to_string());
                }
            }
        }

        // Align `三角初华`「羁绊相生」#2: applies +0.1 ONLY to `丰川祥子` in `control_center`.
        if let Some(s) = catalog.skills.get_mut("control_dorm_rec2_000#2") {
            s.facility_types = vec!["control_center".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_is".to_string(),
                args: vec![MoodSimCondArg::List(vec!["丰川祥子".to_string()])],
            });
        }

        // Align `电弧`「无言的慈爱」: +0.1 only for `精英干员` targets in dormitories (not headcount multiplier).
        if let Some(s) = catalog.skills.get_mut("control_dorm_rec_tag_001#1") {
            s.count_faction = None;
            s.target_faction = Some("精英干员".to_string());
            if s.max_group.is_none() {
                s.max_group = Some("cc_dorm_elite_recover".to_string());
            }
        }

        // Align `歌蕾蒂娅`「潮汐守望」M07b: scoped strictly to `control_center` to prevent dorm leakage.
        for sid in ["control_mp_aegir1_000#2", "control_mp_aegir1_000#3"] {
            if let Some(s) = catalog.skills.get_mut(sid) {
                s.facility_types = vec!["control_center".to_string()];
            }
        }

        // `夕`「不以物喜」仅作用于控制中枢内部，不随玛恩纳「公事公办」向外扩散。
        catalog.spread.remove("control_mp_cost&bd1");
        catalog.spread.remove("control_mp_cost&bd1_000");
        let ineligible_spread_bases: Vec<String> = catalog
            .operators
            .iter()
            .filter(|(op_name, _)| !crate::mood::is_control_smiley_spread_eligible(op_name))
            .flat_map(|(_, sids)| sids.iter().map(|sid| base_id(sid).to_string()))
            .collect();
        for base in ineligible_spread_bases {
            catalog.spread.remove(&base);
        }

        // Align recipe-gated skills declared in `mood_model.operator_mood_skills` (e.g. 阿罗玛 `gold`).
        for mm_skill in &core.mood_model.operator_mood_skills {
            let Some(recipe) = mm_skill.recipe.as_deref() else {
                continue;
            };
            let target_title = normalize_skill_title(&mm_skill.skill);
            let target_fac = mm_facility_to_sim(&mm_skill.facility);
            if let Some(op_sids) = catalog.operators.get(&mm_skill.name) {
                for sid in op_sids {
                    if let Some(s) = catalog.skills.get_mut(sid) {
                        if s.condition.is_none()
                            && normalize_skill_title(&s.name) == target_title
                            && (s.facility_types.is_empty()
                                || s.facility_types.iter().any(|ft| ft == target_fac))
                        {
                            s.condition = Some(MoodSimCondition {
                                name: "_cond_active_recipe".to_string(),
                                args: vec![MoodSimCondArg::Text(recipe.to_string())],
                            });
                        }
                    }
                }
            }
        }

        // Align recipe-gated MoodDrainDelta skills from `SkillTable` + `OperatorInstances`
        // for all operators (e.g. 卡达 `Vlog` `battle_record` omitted from `operator_mood_skills`).
        for (key, inst) in core.instances.iter() {
            let op_name = key.rsplit_once('@').map(|(n, _)| n).unwrap_or(&inst.name);
            let Some(op_sids) = catalog.operators.get(op_name) else {
                continue;
            };
            for (fac_key, binding) in &inst.facilities {
                let target_fac = mm_facility_to_sim(fac_key);
                for buff_id in &binding.buff_ids {
                    let Some(skill_def) = core.table.get(buff_id) else {
                        continue;
                    };
                    for atom in &skill_def.atoms {
                        if let (
                            Some(Condition::ActiveRecipe { kind }),
                            Action::MoodDrainDelta { .. },
                        ) = (&atom.condition, &atom.action)
                        {
                            let target_title = normalize_skill_title(&skill_def.skill_name);
                            let recipe_str = recipe_kind_to_str(*kind);
                            for sid in op_sids {
                                if let Some(s) = catalog.skills.get_mut(sid) {
                                    if s.condition.is_none()
                                        && normalize_skill_title(&s.name) == target_title
                                        && (s.facility_types.is_empty()
                                            || s.facility_types.iter().any(|ft| ft == target_fac))
                                    {
                                        s.condition = Some(MoodSimCondition {
                                            name: "_cond_active_recipe".to_string(),
                                            args: vec![MoodSimCondArg::Text(
                                                recipe_str.to_string(),
                                            )],
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Fallback catalog constructed strictly from existing `SolverCoreData` tables when
    /// `MoodModel.simulation_catalog` has not yet been populated by `data/mood_model.json`.
    fn synthesize_from_core(
        model: &MoodModel,
        instances: &OperatorInstances,
        table: &SkillTable,
    ) -> Result<Self> {
        let mut known_operators = HashSet::new();
        let mut factions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut spread = HashSet::new();
        let mut producers: Vec<MoodSimProducer> = Vec::new();
        let mut skills: BTreeMap<String, MoodSimSkill> = BTreeMap::new();
        let mut operators: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut equips: BTreeMap<String, BTreeMap<String, MoodSimEquip>> = BTreeMap::new();
        let mut tier_up_gated_skills: HashSet<String> = HashSet::new();

        let mut sorted_instances: Vec<(&str, &crate::instances::OperatorInstance)> =
            instances.iter().map(|(k, v)| (k.as_str(), v)).collect();
        sorted_instances.sort_by_key(|(k, _)| *k);

        for (key, inst) in &sorted_instances {
            let name = key.rsplit_once('@').map(|(n, _)| n).unwrap_or(&inst.name);
            known_operators.insert(name.to_string());
            let entry = factions.entry(name.to_string()).or_default();
            for tag in &inst.tags {
                if let Some(faction) = tag_to_faction(tag) {
                    if !entry.iter().any(|f| f == faction) {
                        entry.push(faction.to_string());
                    }
                }
            }
        }
        for (op, faction) in [
            ("森西", "莱欧斯小队"),
            ("玛露西尔", "莱欧斯小队"),
            ("莱欧斯", "莱欧斯小队"),
            ("齐尔查克", "莱欧斯小队"),
            ("吽", "鲤氏侦探事务所"),
            ("槐琥", "鲤氏侦探事务所"),
            ("老鲤", "鲤氏侦探事务所"),
            ("阿", "鲤氏侦探事务所"),
            ("寒檀", "萨米"),
            ("凛视", "萨米"),
            ("提丰", "萨米"),
            ("柏喙", "萨米"),
            ("远山", "萨米"),
            ("雪绒", "萨米"),
            ("新约能天使", "拉特兰"),
            ("摆渡人", "米诺斯"),
            ("帕拉斯", "米诺斯"),
        ] {
            if known_operators.contains(op) {
                let entry = factions.entry(op.to_string()).or_default();
                if !entry.iter().any(|f| f == faction) {
                    entry.push(faction.to_string());
                }
            }
        }
        for op in WANDERMEDIC_OPERATORS {
            let entry = factions.entry(op.to_string()).or_default();
            if !entry.iter().any(|f| f == "行医") {
                entry.push("行医".to_string());
            }
        }

        let registry = SupportRegistry::load_default_shared()?;
        for entry in &registry.entries {
            known_operators.insert(entry.operator.clone());
        }

        let mut covered_work_skills: HashSet<(String, String, String)> = HashSet::new();

        // Map `operator_mood_skills` from `mood_model.json`.
        // Group by `(name, facility, slot, scope, sign_family)` so coexisting skills with
        // different `scope` (e.g. 巫恋 E0 `self` vs E2 `room`) or opposite sign/family
        // (e.g. 石棉 `+0.25` vs `-0.25`) do not overwrite each other.
        let mut mood_by_op_family: BTreeMap<
            (&str, &str, u8, &str, i8),
            Vec<&crate::mood::OperatorMoodSkill>,
        > = BTreeMap::new();
        for s in &model.operator_mood_skills {
            known_operators.insert(s.name.clone());
            covered_work_skills.insert((
                s.name.clone(),
                mm_facility_to_sim(&s.facility).to_string(),
                normalize_skill_title(&s.skill),
            ));
            let sign_family = if s.drain_delta > 0.0 {
                1
            } else if s.drain_delta < 0.0 {
                -1
            } else {
                0
            };
            mood_by_op_family
                .entry((
                    s.name.as_str(),
                    s.facility.as_str(),
                    s.slot,
                    s.scope.as_str(),
                    sign_family,
                ))
                .or_default()
                .push(s);
        }
        for ((op_name, fac_key, slot, scope_key, sign_family), mut group) in mood_by_op_family {
            group.sort_by_key(|s| s.elite);
            let mut prev_id: Option<String> = None;
            let fam_tag = match sign_family {
                1 => "pos",
                -1 => "neg",
                _ => "zero",
            };
            for (idx, s) in group.into_iter().enumerate() {
                let sid =
                    format!("mm_work_{op_name}_{fac_key}_{slot}_{scope_key}_{fam_tag}_{idx}#1");
                let kind = match s.scope.as_str() {
                    "room" => "facility_consume",
                    "room_others" => "room_others_consume",
                    _ => "self_consume",
                }
                .to_string();
                let condition = if let Some(recipe) = s.recipe.as_deref() {
                    Some(MoodSimCondition {
                        name: "_cond_active_recipe".to_string(),
                        args: vec![MoodSimCondArg::Text(recipe.to_string())],
                    })
                } else if s.min_room_occupancy >= 2 {
                    Some(MoodSimCondition {
                        name: "_cond_with_other_operator".to_string(),
                        args: Vec::new(),
                    })
                } else {
                    None
                };
                skills.insert(
                    sid.clone(),
                    MoodSimSkill {
                        id: sid.clone(),
                        name: s.skill.clone(),
                        kind,
                        value: s.drain_delta,
                        facility_types: vec![mm_facility_to_sim(&s.facility).to_string()],
                        target_faction: None,
                        condition,
                        exclusive: false,
                        pool: false,
                        untranslated: false,
                        count_faction: None,
                        template_id: String::new(),
                        max_group: None,
                        spread_whitelist: false,
                        var_name: None,
                        var_per: None,
                        var_min: None,
                        basis: None,
                        self_only: false,
                        boost_provider: None,
                        boost_group: None,
                    },
                );
                operators
                    .entry(op_name.to_string())
                    .or_default()
                    .push(sid.clone());
                let mut unlock_elite = s.elite;
                let mut unlock_level = 1u32;
                if unlock_elite == 0 {
                    let inst_fac = mm_facility_to_inst(&s.facility);
                    let t0_opt = instances.get(op_name, PromotionTier::Tier0);
                    let tu_opt = instances.get(op_name, PromotionTier::TierUp);
                    let t0_missing = t0_opt.is_none_or(|i| !i.facilities.contains_key(inst_fac));
                    let tu_has = tu_opt.is_some_and(|i| i.facilities.contains_key(inst_fac));
                    let is_platform =
                        tu_opt.is_some_and(|i| i.tags.iter().any(|t| t == "cc.g.platform"));
                    let target_title = normalize_skill_title(&s.skill);
                    let t0_has_title =
                        t0_opt
                            .and_then(|i| i.facilities.get(inst_fac))
                            .is_some_and(|b| {
                                b.buff_ids.iter().any(|bid| {
                                    table.get(bid).is_some_and(|sd| {
                                        normalize_skill_title(&sd.skill_name) == target_title
                                    })
                                })
                            });
                    let tu_has_title =
                        tu_opt
                            .and_then(|i| i.facilities.get(inst_fac))
                            .is_some_and(|b| {
                                b.buff_ids.iter().any(|bid| {
                                    table.get(bid).is_some_and(|sd| {
                                        normalize_skill_title(&sd.skill_name) == target_title
                                    })
                                })
                            });
                    if (t0_missing && tu_has) || (!t0_has_title && tu_has_title) {
                        if is_platform {
                            unlock_level = 30;
                        } else {
                            unlock_elite = 2;
                            tier_up_gated_skills.insert(sid.clone());
                        }
                    }
                }
                equips.entry(op_name.to_string()).or_default().insert(
                    sid.clone(),
                    MoodSimEquip {
                        unlock_elite,
                        unlock_level,
                        replaces: prev_id.take(),
                    },
                );
                prev_id = Some(sid);
            }
        }

        // Supplement support-facility mood effects (`office` / `meeting`) from `SupportRegistry`
        // when not already covered by `operator_mood_skills`.
        let mut support_by_slot: BTreeMap<
            (&str, &str, u8),
            Vec<&crate::support_facility::SupportSkillEntry>,
        > = BTreeMap::new();
        for entry in &registry.entries {
            let fac_sim = match entry.facility {
                SupportFacility::Office => "office",
                SupportFacility::Meeting => "reception",
            };
            support_by_slot
                .entry((entry.operator.as_str(), fac_sim, entry.slot))
                .or_default()
                .push(entry);
        }
        for ((op_name, fac_sim, slot), mut group) in support_by_slot {
            group.sort_by_key(|e| (e.min_elite, e.min_level));
            let mut prev_base: Option<String> = None;
            for (idx, entry) in group.into_iter().enumerate() {
                if covered_work_skills.contains(&(
                    op_name.to_string(),
                    fac_sim.to_string(),
                    normalize_skill_title(&entry.skill),
                )) {
                    continue;
                }
                let is_solo = entry
                    .effects
                    .iter()
                    .any(|e| matches!(e, SupportEffect::SpeedIfSolo { .. }));
                let mut emitted_base = None;
                for (e_idx, eff) in entry.effects.iter().enumerate() {
                    let (value, basis, cond) = match eff {
                        SupportEffect::MoodDelta { value } => (
                            *value,
                            None,
                            is_solo.then(|| MoodSimCondition {
                                name: "_cond_alone_in_facility".to_string(),
                                args: Vec::new(),
                            }),
                        ),
                        SupportEffect::MoodPerExtraRecruitSlot { value } => {
                            (*value, Some("recruit_slot".to_string()), None)
                        }
                        SupportEffect::MoodIfRoomOccupancyAtLeast { count, value } => (
                            *value,
                            None,
                            (*count >= 2).then(|| MoodSimCondition {
                                name: "_cond_with_other_operator".to_string(),
                                args: Vec::new(),
                            }),
                        ),
                        _ => continue,
                    };
                    let base = format!("sr_{op_name}_{fac_sim}_{slot}_{idx}");
                    let sid = format!("{base}#{}", e_idx + 1);
                    skills.insert(
                        sid.clone(),
                        MoodSimSkill {
                            id: sid.clone(),
                            name: entry.skill.clone(),
                            kind: "self_consume".to_string(),
                            value,
                            facility_types: vec![fac_sim.to_string()],
                            target_faction: None,
                            condition: cond,
                            exclusive: false,
                            pool: false,
                            untranslated: false,
                            count_faction: None,
                            template_id: String::new(),
                            max_group: None,
                            spread_whitelist: false,
                            var_name: None,
                            var_per: None,
                            var_min: None,
                            basis,
                            self_only: false,
                            boost_provider: None,
                            boost_group: None,
                        },
                    );
                    operators
                        .entry(op_name.to_string())
                        .or_default()
                        .push(sid.clone());
                    equips.entry(op_name.to_string()).or_default().insert(
                        sid,
                        MoodSimEquip {
                            unlock_elite: entry.min_elite,
                            unlock_level: entry.min_level.max(1),
                            replaces: prev_base.clone(),
                        },
                    );
                    emitted_base = Some(base);
                }
                if emitted_base.is_some() {
                    prev_base = emitted_base;
                }
            }
        }

        // Map `mood_clear_self`
        for (idx, c) in model.mood_clear_self.iter().enumerate() {
            known_operators.insert(c.name.clone());
            let sid = format!("mm_clear_{}_{idx}#1", c.name);
            let target_faction = (c.scope == "sui_only").then(|| "岁".to_string());
            let self_only = c.scope == "self";
            let condition =
                (c.facility == "control" && c.scope == "self").then(|| MoodSimCondition {
                    name: "_cond_with_cc_xiangzi".to_string(),
                    args: Vec::new(),
                });
            skills.insert(
                sid.clone(),
                MoodSimSkill {
                    id: sid.clone(),
                    name: "消除消耗".to_string(),
                    kind: "eliminate_self".to_string(),
                    value: 0.0,
                    facility_types: vec![mm_facility_to_sim(&c.facility).to_string()],
                    target_faction,
                    condition,
                    exclusive: false,
                    pool: false,
                    untranslated: false,
                    count_faction: None,
                    template_id: String::new(),
                    max_group: None,
                    spread_whitelist: false,
                    var_name: None,
                    var_per: None,
                    var_min: None,
                    basis: None,
                    self_only,
                    boost_provider: None,
                    boost_group: None,
                },
            );
            operators
                .entry(c.name.clone())
                .or_default()
                .push(sid.clone());
            equips.entry(c.name.clone()).or_default().insert(
                sid,
                MoodSimEquip {
                    unlock_elite: c.elite,
                    unlock_level: 1,
                    replaces: None,
                },
            );
        }

        // Map `control_smiley_recovery`
        if let Some(smiley) = &model.control_smiley_recovery {
            for (idx, p) in smiley.providers.iter().enumerate() {
                known_operators.insert(p.name.clone());
                let base = format!("mm_cc_smiley_{idx}");
                // `夕`「不以物喜」仅作用于控制中枢内部，不在玛恩纳「公事公办」的扩散列表内。
                if crate::mood::is_control_smiley_spread_eligible(&p.name) {
                    spread.insert(base.clone());
                }
                let sid = format!("{base}#1");
                skills.insert(
                    sid.clone(),
                    MoodSimSkill {
                        id: sid.clone(),
                        name: "控制中枢心情恢复".to_string(),
                        kind: "cc_recover".to_string(),
                        value: smiley.per_provider,
                        facility_types: vec!["control_center".to_string()],
                        target_faction: None,
                        condition: None,
                        exclusive: false,
                        pool: false,
                        untranslated: false,
                        count_faction: None,
                        template_id: String::new(),
                        max_group: None,
                        spread_whitelist: false,
                        var_name: None,
                        var_per: None,
                        var_min: None,
                        basis: None,
                        self_only: false,
                        boost_provider: None,
                        boost_group: None,
                    },
                );
                operators
                    .entry(p.name.clone())
                    .or_default()
                    .push(sid.clone());
                equips.entry(p.name.clone()).or_default().insert(
                    sid,
                    MoodSimEquip {
                        unlock_elite: p.elite,
                        unlock_level: 1,
                        replaces: None,
                    },
                );
            }
        }

        // Map `control_pair_recovery`
        let mut pair_by_key: BTreeMap<(&str, &str), Vec<&crate::mood::ControlPairRecovery>> =
            BTreeMap::new();
        for p in &model.control_pair_recovery {
            known_operators.insert(p.source.clone());
            known_operators.insert(p.partner.clone());
            pair_by_key
                .entry((p.source.as_str(), p.partner.as_str()))
                .or_default()
                .push(p);
        }
        for ((src, partner), mut group) in pair_by_key {
            group.sort_by_key(|p| p.elite);
            let mut prev: Option<String> = None;
            for (idx, p) in group.into_iter().enumerate() {
                let sid = format!("mm_cc_pair_{src}_{partner}_{idx}#1");
                skills.insert(
                    sid.clone(),
                    MoodSimSkill {
                        id: sid.clone(),
                        name: p.source_buff_id.clone(),
                        kind: "cc_recover".to_string(),
                        value: p.value,
                        facility_types: vec!["control_center".to_string()],
                        target_faction: None,
                        condition: Some(MoodSimCondition {
                            name: "_cond_with_cc_operator".to_string(),
                            args: vec![MoodSimCondArg::Text(partner.to_string())],
                        }),
                        exclusive: false,
                        pool: false,
                        untranslated: false,
                        count_faction: None,
                        template_id: String::new(),
                        max_group: None,
                        spread_whitelist: false,
                        var_name: None,
                        var_per: None,
                        var_min: None,
                        basis: None,
                        self_only: false,
                        boost_provider: None,
                        boost_group: None,
                    },
                );
                operators
                    .entry(src.to_string())
                    .or_default()
                    .push(sid.clone());
                equips.entry(src.to_string()).or_default().insert(
                    sid.clone(),
                    MoodSimEquip {
                        unlock_elite: p.elite,
                        unlock_level: 1,
                        replaces: prev.take(),
                    },
                );
                prev = Some(sid);
            }
        }

        // Map `control_faction_recovery`
        for grp in &model.control_faction_recovery {
            for m in &grp.members {
                known_operators.insert(m.clone());
                let entry = factions.entry(m.clone()).or_default();
                if !entry.iter().any(|f| f == &grp.id) {
                    entry.push(grp.id.clone());
                }
            }
            for prov in &grp.providers {
                known_operators.insert(prov.clone());
                let sid = format!("mm_cc_faction_{}_{}#1", grp.id, prov);
                skills.insert(
                    sid.clone(),
                    MoodSimSkill {
                        id: sid.clone(),
                        name: grp.id.clone(),
                        kind: "cc_recover".to_string(),
                        value: grp.per_member,
                        facility_types: vec!["control_center".to_string()],
                        target_faction: None,
                        condition: None,
                        exclusive: false,
                        pool: false,
                        untranslated: false,
                        count_faction: Some(grp.id.clone()),
                        template_id: String::new(),
                        max_group: None,
                        spread_whitelist: false,
                        var_name: None,
                        var_per: None,
                        var_min: None,
                        basis: None,
                        self_only: false,
                        boost_provider: None,
                        boost_group: None,
                    },
                );
                operators.entry(prov.clone()).or_default().push(sid.clone());
                equips.entry(prov.clone()).or_default().insert(
                    sid,
                    MoodSimEquip {
                        unlock_elite: 0,
                        unlock_level: 1,
                        replaces: None,
                    },
                );
            }
        }

        // Map `dorm_recovery_skills`
        let mut dorm_by_op_chain: BTreeMap<(&str, &str), Vec<&crate::mood::DormRecoverySkill>> =
            BTreeMap::new();
        for d in &model.dorm_recovery_skills {
            known_operators.insert(d.name.clone());
            let chain_key = if d.kind == "single" {
                "single"
            } else {
                "non_single"
            };
            dorm_by_op_chain
                .entry((d.name.as_str(), chain_key))
                .or_default()
                .push(d);
        }
        for ((op_name, chain_key), mut group) in dorm_by_op_chain {
            group.sort_by(|a, b| {
                a.elite
                    .cmp(&b.elite)
                    .then_with(|| a.value.total_cmp(&b.value))
            });
            let group_len = group.len();
            let t0_opt = instances.get(op_name, PromotionTier::Tier0);
            let tu_opt = instances.get(op_name, PromotionTier::TierUp);
            let t0_dorm = t0_opt.and_then(|i| i.facilities.get("dorm"));
            let tu_dorm = tu_opt.and_then(|i| i.facilities.get("dorm"));
            let t0_missing = t0_dorm.is_none();
            let tu_has = tu_dorm.is_some();
            let is_platform = tu_opt.is_some_and(|i| i.tags.iter().any(|t| t == "cc.g.platform"));
            let mut prev: Option<String> = None;
            for (idx, d) in group.into_iter().enumerate() {
                let mut unlock_elite = d.elite;
                let mut unlock_level = 1u32;
                let base = format!("mm_dorm_{op_name}_{chain_key}_{idx}");
                let tu_added_in_group = match (t0_dorm, tu_dorm) {
                    (Some(t0_b), Some(tu_b)) => {
                        group_len == tu_b.buff_ids.len() && idx >= t0_b.buff_ids.len()
                    }
                    _ => false,
                };
                if unlock_elite == 0 && ((t0_missing && tu_has) || tu_added_in_group) {
                    if is_platform {
                        unlock_level = 30;
                    } else {
                        unlock_elite = 2;
                        tier_up_gated_skills.insert(base.clone());
                    }
                }
                let sid = format!("{base}#1");
                let sim_kind = match d.kind.as_str() {
                    "single" => "dorm_single",
                    "group" | "pool" => "dorm_group",
                    _ => "dorm_self",
                }
                .to_string();
                let condition = if d.excludes_self() {
                    Some(MoodSimCondition {
                        name: "_cond_exclude_self".to_string(),
                        args: Vec::new(),
                    })
                } else {
                    None
                };
                skills.insert(
                    sid.clone(),
                    MoodSimSkill {
                        id: sid.clone(),
                        name: d.skill.clone(),
                        kind: sim_kind,
                        value: d.value,
                        facility_types: Vec::new(),
                        target_faction: None,
                        condition,
                        exclusive: d.no_external,
                        pool: d.is_pool(),
                        untranslated: false,
                        count_faction: None,
                        template_id: if d.no_external {
                            FIAMMETTA_SKILL_TEMPLATE.to_string()
                        } else {
                            String::new()
                        },
                        max_group: None,
                        spread_whitelist: false,
                        var_name: None,
                        var_per: None,
                        var_min: None,
                        basis: None,
                        self_only: false,
                        boost_provider: None,
                        boost_group: None,
                    },
                );
                operators
                    .entry(op_name.to_string())
                    .or_default()
                    .push(sid.clone());
                equips.entry(op_name.to_string()).or_default().insert(
                    sid.clone(),
                    MoodSimEquip {
                        unlock_elite,
                        unlock_level,
                        replaces: prev.clone(),
                    },
                );

                if let Some(also_g) = d.also_group {
                    let gsid = format!("{base}#2");
                    skills.insert(
                        gsid.clone(),
                        MoodSimSkill {
                            id: gsid.clone(),
                            name: d.skill.clone(),
                            kind: "dorm_group".to_string(),
                            value: also_g,
                            facility_types: Vec::new(),
                            target_faction: None,
                            condition: None,
                            exclusive: false,
                            pool: false,
                            untranslated: false,
                            count_faction: None,
                            template_id: String::new(),
                            max_group: None,
                            spread_whitelist: false,
                            var_name: None,
                            var_per: None,
                            var_min: None,
                            basis: None,
                            self_only: false,
                            boost_provider: None,
                            boost_group: None,
                        },
                    );
                    operators
                        .entry(op_name.to_string())
                        .or_default()
                        .push(gsid.clone());
                    equips.entry(op_name.to_string()).or_default().insert(
                        gsid,
                        MoodSimEquip {
                            unlock_elite,
                            unlock_level,
                            replaces: prev.clone(),
                        },
                    );
                }

                if let Some(sd) = d.self_delta {
                    let ssid = format!("{base}#3");
                    skills.insert(
                        ssid.clone(),
                        MoodSimSkill {
                            id: ssid.clone(),
                            name: d.skill.clone(),
                            kind: "dorm_self".to_string(),
                            value: sd,
                            facility_types: Vec::new(),
                            target_faction: None,
                            condition: None,
                            exclusive: false,
                            pool: false,
                            untranslated: false,
                            count_faction: None,
                            template_id: String::new(),
                            max_group: None,
                            spread_whitelist: false,
                            var_name: None,
                            var_per: None,
                            var_min: None,
                            basis: None,
                            self_only: false,
                            boost_provider: None,
                            boost_group: None,
                        },
                    );
                    operators
                        .entry(op_name.to_string())
                        .or_default()
                        .push(ssid.clone());
                    equips.entry(op_name.to_string()).or_default().insert(
                        ssid,
                        MoodSimEquip {
                            unlock_elite,
                            unlock_level,
                            replaces: prev.clone(),
                        },
                    );
                }
                prev = Some(base);
            }
        }

        // Supplement conditional & state-linked mood skills/producers from `SkillTable` +
        // `OperatorInstances` (including PartnerInRoom, ActiveRecipe, StateProduce, StateStep,
        // α -> β upgrade chains, and buff_id-mapped conditional/basis rules from `mood_model`).
        let mut seen_op_name: HashSet<String> = HashSet::new();
        let mut seen_producers: HashSet<(String, usize, String)> = HashSet::new();
        for (key, _) in &sorted_instances {
            let Some((op_name, _)) = key.rsplit_once('@') else {
                continue;
            };
            if !seen_op_name.insert(op_name.to_string()) {
                continue;
            }
            let mut seen_st_buffs: HashSet<String> = HashSet::new();
            let mut prev_st_by_family: HashMap<(String, String, String, i8), String> =
                HashMap::new();
            let mut prev_t0_st_by_stem: HashMap<(String, String, String, i8), String> =
                HashMap::new();
            let mut prev_special_by_family: HashMap<String, String> = HashMap::new();
            let mut seen_special_buffs: HashSet<String> = HashSet::new();

            for (tier_idx, tier) in [(0u8, PromotionTier::Tier0), (2u8, PromotionTier::TierUp)] {
                let Some(inst) = instances.get(op_name, tier) else {
                    continue;
                };
                let is_platform_op = inst.tags.iter().any(|t| t == "cc.g.platform");
                let (default_tu_elite, default_tu_level) = if tier_idx == 2 && is_platform_op {
                    (0u8, 30u32)
                } else {
                    (tier_idx, 1u32)
                };
                let mut sorted_facilities: Vec<(&String, &crate::instances::FacilityBinding)> =
                    inst.facilities.iter().collect();
                sorted_facilities.sort_by_key(|(k, _)| k.as_str());
                for (fac_key, binding) in sorted_facilities {
                    let fac_sim = mm_facility_to_sim(fac_key).to_string();
                    for buff_id in &binding.buff_ids {
                        if seen_special_buffs.insert(buff_id.clone()) {
                            for (s_idx, mut special) in synthesize_buff_id_special_skills(buff_id)
                                .into_iter()
                                .enumerate()
                            {
                                let family_key = format!(
                                    "{}:{}:{}",
                                    crate::instances::buff_stem(buff_id),
                                    special.kind,
                                    s_idx
                                );
                                let replaces = prev_special_by_family.get(&family_key).cloned();
                                let matching_base_sid = operators.get(op_name).and_then(|sids| {
                                    sids.iter()
                                        .find(|id| {
                                            skills.get(id.as_str()).is_some_and(|existing| {
                                                existing.name == special.name
                                                    && existing.kind == special.kind
                                            })
                                        })
                                        .cloned()
                                });
                                let sid = if let Some(ref base_sid) = matching_base_sid {
                                    let base = base_sid.split('#').next().unwrap_or(base_sid);
                                    let mut sub = 2usize;
                                    loop {
                                        let cand = format!("{base}#{sub}");
                                        if !skills.contains_key(&cand) {
                                            break cand;
                                        }
                                        sub += 1;
                                    }
                                } else {
                                    format!("inst_{op_name}_{buff_id}_{s_idx}#1")
                                };
                                special.id = sid.clone();
                                let (special_elite, special_level, special_gated) =
                                    if let Some(base_sid) = matching_base_sid.as_deref() {
                                        let eq = equips.get(op_name).and_then(|m| m.get(base_sid));
                                        (
                                            eq.map(|e| e.unlock_elite).unwrap_or(default_tu_elite),
                                            eq.map(|e| e.unlock_level).unwrap_or(default_tu_level),
                                            tier_up_gated_skills.contains(base_sid)
                                                || tier_up_gated_skills.contains(base_id(base_sid)),
                                        )
                                    } else if let Some(d) = model
                                        .dorm_recovery_skills
                                        .iter()
                                        .find(|d| d.name == op_name && d.skill == special.name)
                                    {
                                        (d.elite, 1u32, false)
                                    } else {
                                        (
                                            default_tu_elite,
                                            default_tu_level,
                                            tier_idx == 2 && !is_platform_op,
                                        )
                                    };
                                if !skills.contains_key(&sid) {
                                    skills.insert(sid.clone(), special);
                                    operators
                                        .entry(op_name.to_string())
                                        .or_default()
                                        .push(sid.clone());
                                    if special_gated {
                                        tier_up_gated_skills.insert(sid.clone());
                                    }
                                    equips.entry(op_name.to_string()).or_default().insert(
                                        sid.clone(),
                                        MoodSimEquip {
                                            unlock_elite: special_elite,
                                            unlock_level: special_level,
                                            replaces,
                                        },
                                    );
                                }
                                prev_special_by_family.insert(family_key, sid);
                            }
                        }

                        let Some(skill_def) = table.get(buff_id) else {
                            continue;
                        };
                        let is_new_buff = seen_st_buffs.insert(buff_id.clone());
                        for (a_idx, atom) in skill_def.atoms.iter().enumerate() {
                            match &atom.action {
                                Action::MoodDrainDelta { delta, scope } => {
                                    if !is_new_buff {
                                        continue;
                                    }
                                    let cond_sim = match &atom.condition {
                                        Some(Condition::PartnerInRoom { name: partner }) => {
                                            Some(MoodSimCondition {
                                                name: "_cond_with_facility_operator".to_string(),
                                                args: vec![MoodSimCondArg::Text(partner.clone())],
                                            })
                                        }
                                        Some(Condition::ActiveRecipe { kind }) => {
                                            if covered_work_skills.contains(&(
                                                op_name.to_string(),
                                                fac_sim.clone(),
                                                normalize_skill_title(&skill_def.skill_name),
                                            )) {
                                                continue;
                                            }
                                            Some(MoodSimCondition {
                                                name: "_cond_active_recipe".to_string(),
                                                args: vec![MoodSimCondArg::Text(
                                                    recipe_kind_to_str(*kind).to_string(),
                                                )],
                                            })
                                        }
                                        None => {
                                            if covered_work_skills.contains(&(
                                                op_name.to_string(),
                                                fac_sim.clone(),
                                                normalize_skill_title(&skill_def.skill_name),
                                            )) {
                                                continue;
                                            }
                                            None
                                        }
                                        _ => continue,
                                    };
                                    let kind = match scope {
                                        MoodDrainScope::SelfOp => "self_consume",
                                        MoodDrainScope::RoomOperators => "facility_consume",
                                    };
                                    let sign_fam = if *delta > 0.0 {
                                        1i8
                                    } else if *delta < 0.0 {
                                        -1i8
                                    } else {
                                        0i8
                                    };
                                    let fam_key = (
                                        fac_key.clone(),
                                        skill_family_stem(&skill_def.skill_name).to_string(),
                                        kind.to_string(),
                                        sign_fam,
                                    );
                                    let stem_key = (
                                        fac_key.clone(),
                                        crate::instances::buff_stem(buff_id).to_string(),
                                        kind.to_string(),
                                        sign_fam,
                                    );
                                    let replaces =
                                        prev_st_by_family.get(&fam_key).cloned().or_else(|| {
                                            if tier_idx > 0 && binding.stepwise {
                                                prev_t0_st_by_stem.get(&stem_key).cloned()
                                            } else {
                                                None
                                            }
                                        });
                                    let sid = format!("st_{op_name}_{buff_id}_{a_idx}#1");
                                    if !skills.contains_key(&sid) {
                                        skills.insert(
                                            sid.clone(),
                                            MoodSimSkill {
                                                id: sid.clone(),
                                                name: skill_def.skill_name.clone(),
                                                kind: kind.to_string(),
                                                value: *delta,
                                                facility_types: vec![fac_sim.clone()],
                                                target_faction: None,
                                                condition: cond_sim,
                                                exclusive: false,
                                                pool: false,
                                                untranslated: false,
                                                count_faction: None,
                                                template_id: String::new(),
                                                max_group: None,
                                                spread_whitelist: false,
                                                var_name: None,
                                                var_per: None,
                                                var_min: None,
                                                basis: None,
                                                self_only: false,
                                                boost_provider: None,
                                                boost_group: None,
                                            },
                                        );
                                        operators
                                            .entry(op_name.to_string())
                                            .or_default()
                                            .push(sid.clone());
                                        if tier_idx == 2 && !is_platform_op {
                                            tier_up_gated_skills.insert(sid.clone());
                                        }
                                        equips.entry(op_name.to_string()).or_default().insert(
                                            sid.clone(),
                                            MoodSimEquip {
                                                unlock_elite: default_tu_elite,
                                                unlock_level: default_tu_level,
                                                replaces,
                                            },
                                        );
                                    }
                                    prev_st_by_family.insert(fam_key, sid.clone());
                                    if tier_idx == 0 {
                                        prev_t0_st_by_stem.insert(stem_key, sid);
                                    }
                                }
                                Action::MoodDrainDeltaForOperator { operator, delta } => {
                                    if !is_new_buff {
                                        continue;
                                    }
                                    let sid = format!("st_{op_name}_{buff_id}_{a_idx}#1");
                                    if !skills.contains_key(&sid) {
                                        skills.insert(
                                            sid.clone(),
                                            MoodSimSkill {
                                                id: sid.clone(),
                                                name: skill_def.skill_name.clone(),
                                                kind: "room_others_consume".to_string(),
                                                value: *delta,
                                                facility_types: vec![fac_sim.clone()],
                                                target_faction: None,
                                                condition: Some(MoodSimCondition {
                                                    name: "_cond_target_is".to_string(),
                                                    args: vec![MoodSimCondArg::List(vec![
                                                        operator.clone(),
                                                    ])],
                                                }),
                                                exclusive: false,
                                                pool: false,
                                                untranslated: false,
                                                count_faction: None,
                                                template_id: String::new(),
                                                max_group: None,
                                                spread_whitelist: false,
                                                var_name: None,
                                                var_per: None,
                                                var_min: None,
                                                basis: None,
                                                self_only: false,
                                                boost_provider: None,
                                                boost_group: None,
                                            },
                                        );
                                        operators
                                            .entry(op_name.to_string())
                                            .or_default()
                                            .push(sid.clone());
                                        if tier_idx == 2 && !is_platform_op {
                                            tier_up_gated_skills.insert(sid.clone());
                                        }
                                        equips.entry(op_name.to_string()).or_default().insert(
                                            sid,
                                            MoodSimEquip {
                                                unlock_elite: default_tu_elite,
                                                unlock_level: default_tu_level,
                                                replaces: None,
                                            },
                                        );
                                    }
                                }
                                Action::MoodDrainPerStateStep {
                                    key: state_key,
                                    step_size,
                                    delta_per_step,
                                    scope,
                                } => {
                                    if !is_new_buff || buff_id == "control_mp_cost&bd3[000]" {
                                        continue;
                                    }
                                    let kind = match scope {
                                        MoodDrainScope::SelfOp => "self_consume",
                                        MoodDrainScope::RoomOperators => "facility_consume",
                                    };
                                    let sign_fam = if *delta_per_step > 0.0 {
                                        1i8
                                    } else if *delta_per_step < 0.0 {
                                        -1i8
                                    } else {
                                        0i8
                                    };
                                    let fam_key = (
                                        fac_key.clone(),
                                        format!("step:{}", state_key),
                                        kind.to_string(),
                                        sign_fam,
                                    );
                                    let stem_key = (
                                        fac_key.clone(),
                                        crate::instances::buff_stem(buff_id).to_string(),
                                        kind.to_string(),
                                        sign_fam,
                                    );
                                    let replaces =
                                        prev_st_by_family.get(&fam_key).cloned().or_else(|| {
                                            if tier_idx > 0 && binding.stepwise {
                                                prev_t0_st_by_stem.get(&stem_key).cloned()
                                            } else {
                                                None
                                            }
                                        });
                                    let sid = format!("st_{op_name}_{buff_id}_{a_idx}#1");
                                    if !skills.contains_key(&sid) {
                                        skills.insert(
                                            sid.clone(),
                                            MoodSimSkill {
                                                id: sid.clone(),
                                                name: skill_def.skill_name.clone(),
                                                kind: kind.to_string(),
                                                value: *delta_per_step,
                                                facility_types: vec![fac_sim.clone()],
                                                target_faction: None,
                                                condition: None,
                                                exclusive: false,
                                                pool: false,
                                                untranslated: false,
                                                count_faction: None,
                                                template_id: String::new(),
                                                max_group: None,
                                                spread_whitelist: false,
                                                var_name: Some(
                                                    state_key_to_sim_var(state_key).to_string(),
                                                ),
                                                var_per: Some(*step_size),
                                                var_min: None,
                                                basis: None,
                                                self_only: false,
                                                boost_provider: None,
                                                boost_group: None,
                                            },
                                        );
                                        operators
                                            .entry(op_name.to_string())
                                            .or_default()
                                            .push(sid.clone());
                                        if tier_idx == 2 && !is_platform_op {
                                            tier_up_gated_skills.insert(sid.clone());
                                        }
                                        equips.entry(op_name.to_string()).or_default().insert(
                                            sid.clone(),
                                            MoodSimEquip {
                                                unlock_elite: default_tu_elite,
                                                unlock_level: default_tu_level,
                                                replaces,
                                            },
                                        );
                                    }
                                    prev_st_by_family.insert(fam_key, sid.clone());
                                    if tier_idx == 0 {
                                        prev_t0_st_by_stem.insert(stem_key, sid);
                                    }
                                }
                                Action::StateProduce {
                                    key: state_key,
                                    amount,
                                } => {
                                    if !seen_producers.insert((
                                        buff_id.clone(),
                                        a_idx,
                                        op_name.to_string(),
                                    )) {
                                        continue;
                                    }
                                    let condition =
                                        atom_condition_to_producer_str(atom.condition.as_ref());
                                    producers.push(MoodSimProducer {
                                        id: buff_id.clone(),
                                        var_name: producer_var(buff_id, state_key).to_string(),
                                        value: *amount,
                                        count: producer_basis(
                                            buff_id,
                                            &fac_sim,
                                            atom.selector.as_ref(),
                                        ),
                                        condition,
                                        skill: skill_def.skill_name.clone(),
                                        facility_types: vec![fac_sim.clone()],
                                        holders: vec![MoodSimProducerHolder {
                                            name: op_name.to_string(),
                                            elite: tier_idx,
                                            level: 1,
                                        }],
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        for flist in factions.values_mut() {
            flist.sort();
            flist.dedup();
        }
        let mut catalog = Self {
            known_operators,
            factions,
            spread,
            producers,
            skills,
            operators,
            equips,
            tier_up_gated_skills,
        };
        catalog.sync_control_global_recovery(model);
        Ok(catalog)
    }

    fn sync_control_global_recovery(&mut self, model: &MoodModel) {
        const GROUP: &str = "room2_recover";
        const FIREWORKS: &str = "人间烟火";

        // Keep the embedded catalog's ledger IDs and labels for the corresponding terms.
        let mut previous = BTreeMap::new();
        let mut replaced_ids = HashSet::new();
        for (name, ids) in &mut self.operators {
            ids.retain(|id| {
                let Some(skill) = self.skills.get(id) else {
                    return true;
                };
                if skill.kind != "cc_recover" || skill.max_group.as_deref() != Some(GROUP) {
                    return true;
                }
                let part = if skill.var_name.as_deref() == Some(FIREWORKS) {
                    3
                } else if skill.condition.is_some() {
                    2
                } else {
                    1
                };
                previous
                    .entry((name.clone(), part))
                    .or_insert_with(|| skill.clone());
                if let Some(equips) = self.equips.get_mut(name) {
                    equips.remove(id);
                }
                replaced_ids.insert(id.clone());
                false
            });
        }
        for id in replaced_ids {
            self.skills.remove(&id);
        }

        for (idx, g) in model.control_global_recovery.iter().enumerate() {
            self.known_operators.insert(g.name.clone());
            let mut base = make_sim_skill(&g.name, "cc_recover", g.value);
            base.facility_types = g
                .covers
                .iter()
                .map(|cover| mm_facility_to_sim(cover).to_string())
                .collect();
            // All terms from one provider are added before the group takes the maximum.
            base.max_group = Some(GROUP.to_string());
            let mut parts = Vec::new();
            if let Some(partner) = &g.bonus_when_control_contains {
                if g.bonus_value != 0.0 {
                    let mut bonus = base.clone();
                    bonus.value = g.bonus_value;
                    bonus.condition = Some(MoodSimCondition {
                        name: "_cond_with_cc_operator".to_string(),
                        args: vec![MoodSimCondArg::Text(partner.clone())],
                    });
                    parts.push((2, bonus));
                }
            }
            if let Some(step) = g.human_fireworks_step {
                if g.human_fireworks_bonus_per_step != 0.0 {
                    let mut bonus = base.clone();
                    bonus.value = g.human_fireworks_bonus_per_step;
                    bonus.var_name = Some(FIREWORKS.to_string());
                    bonus.var_per = Some(f64::from(step));
                    parts.push((3, bonus));
                }
            }
            base.spread_whitelist = g.spread_smiley;
            parts.insert(0, (1, base));

            for (part, mut skill) in parts {
                if let Some(old) = previous.remove(&(g.name.clone(), part)) {
                    skill.name = old.name;
                    skill.template_id = old.template_id;
                    skill.id = old.id;
                }
                if skill.id.is_empty() || self.skills.contains_key(&skill.id) {
                    skill.id = format!("mm_cc_global_{idx}#{part}");
                }
                let id = skill.id.clone();
                self.skills.insert(id.clone(), skill);
                self.operators
                    .entry(g.name.clone())
                    .or_default()
                    .push(id.clone());
                self.equips.entry(g.name.clone()).or_default().insert(
                    id,
                    MoodSimEquip {
                        unlock_elite: g.elite,
                        unlock_level: 1,
                        replaces: None,
                    },
                );
            }
        }
    }

    pub(crate) fn factions_of(&self, op_name: &str) -> &[String] {
        self.factions.get(op_name).map(Vec::as_slice).unwrap_or(&[])
    }

    pub(crate) fn build_operator(
        &self,
        id: usize,
        name: &str,
        elite: u8,
        level: u32,
        rarity: u8,
        warnings: &mut BTreeSet<String>,
    ) -> Option<SimOp> {
        if !self.known_operators.contains(name) {
            return None;
        }
        let op_skills = self.operators.get(name).map(Vec::as_slice).unwrap_or(&[]);
        let op_equips = self.equips.get(name);

        let mut unlocked_ids: Vec<&str> = Vec::new();
        let mut replaced_bases: HashSet<&str> = HashSet::new();

        for sid in op_skills {
            let Some(skill) = self.skills.get(sid) else {
                warnings.insert(format!(
                    "mood_sim_missing_skill: operator={name} buff_id={sid} reason=skill_not_found_in_catalog"
                ));
                continue;
            };
            if let Some(eq) = op_equips.and_then(|m| m.get(sid)) {
                let is_tier_up_gated = self.tier_up_gated_skills.contains(sid)
                    || self.tier_up_gated_skills.contains(base_id(sid));
                let unlocked = if is_tier_up_gated {
                    PromotionTier::from_elite_rarity_level(elite, rarity, level)
                        == PromotionTier::TierUp
                } else {
                    elite >= eq.unlock_elite && level >= eq.unlock_level
                };
                if !unlocked {
                    continue;
                }
                if let Some(rep) = &eq.replaces {
                    replaced_bases.insert(base_id(rep));
                }
            }
            if skill.untranslated {
                warnings.insert(format!(
                    "mood_sim_untranslated_skill: operator={name} skill={} buff_id={} reason=untranslated",
                    skill.name, skill.id
                ));
                continue;
            }
            unlocked_ids.push(sid.as_str());
        }

        let active_skills: Vec<SimSkill> = unlocked_ids
            .into_iter()
            .filter(|sid| !replaced_bases.contains(base_id(sid)))
            .filter_map(|sid| {
                let skill = self.skills.get(sid)?;
                validate_skill_semantics(name, skill, warnings);
                Some(SimSkill::from_mood_skill(skill.clone()))
            })
            .collect();

        Some(SimOp {
            id,
            name: name.to_string(),
            name_arc: Arc::from(name),
            elite,
            level,
            mood: 24.0,
            mood_acc: ExactRational::from_u64(24),
            skills: active_skills,
        })
    }

    /// `#18.5`: Validate unlocked producers held by `ops` so unknown condition / basis / scope
    /// entries emit explicit deterministic warnings instead of silently degrading.
    pub(crate) fn collect_producer_warnings_for_ops(
        &self,
        ops: &[SimOp],
        warnings: &mut BTreeSet<String>,
    ) {
        let ops_by_name: HashMap<&str, &SimOp> =
            ops.iter().map(|op| (op.name.as_str(), op)).collect();
        for producer in &self.producers {
            for holder in &producer.holders {
                let Some(op) = ops_by_name.get(holder.name.as_str()) else {
                    continue;
                };
                if op.elite < holder.elite || op.level < holder.level {
                    continue;
                }
                if !is_known_producer_condition(&producer.condition) {
                    warnings.insert(format!(
                        "mood_sim_unsupported_producer_condition: operator={} skill={} buff_id={} condition={}",
                        holder.name, producer.skill, producer.id, producer.condition
                    ));
                }
                if !producer.count.is_empty() && !is_known_basis_key(&producer.count) {
                    warnings.insert(format!(
                        "mood_sim_unsupported_producer_basis: operator={} skill={} buff_id={} basis={}",
                        holder.name, producer.skill, producer.id, producer.count
                    ));
                }
                for ft in &producer.facility_types {
                    if !is_known_facility_scope(ft) {
                        warnings.insert(format!(
                            "mood_sim_unsupported_producer_scope: operator={} skill={} buff_id={} scope={ft}",
                            holder.name, producer.skill, producer.id
                        ));
                    }
                }
            }
        }
    }
}

fn is_known_skill_kind(kind: &str) -> bool {
    matches!(
        kind,
        "self_consume"
            | "facility_consume"
            | "room_others_consume"
            | "cc_reduce"
            | "eliminate_self"
            | "cc_recover"
            | "dorm_self"
            | "dorm_group"
            | "dorm_single"
            | "dorm_targeted"
            | "dorm_meta"
    )
}

fn is_known_facility_scope(scope: &str) -> bool {
    matches!(
        scope,
        "control_center"
            | "power"
            | "manufacturing"
            | "trading"
            | "office"
            | "reception"
            | "dormitory"
            | "workshop"
            | "training"
            | "recycle"
    )
}

fn is_known_condition_name(name: &str) -> bool {
    matches!(
        name,
        "_cond_mood_below_18"
            | "_cond_mood_below_20"
            | "_cond_active_recipe"
            | "_cond_with_cc_mogui"
            | "_cond_with_cc_xiangzi"
            | "_cond_with_cc_operator"
            | "_cond_with_cc_faction"
            | "_cond_with_facility_operator"
            | "_cond_with_other_operator"
            | "_cond_alone_in_facility"
            | "_cond_target_in_faction"
            | "_cond_target_is"
            | "_cond_exclude_self"
            | "_cond_self_full_mood"
            | "_cond_no_abyssal_outside_dorm"
            | "_cond_dorm_abyssals_full_mood"
    )
}

fn is_known_basis_key(key: &str) -> bool {
    matches!(
        key,
        "flat"
            | "dorm_operator"
            | "dorm_room_operator"
            | "recruit_slot"
            | "sui_in_base_cap4"
            | "wandermedic_in_base_cap4"
            | "abyssal_non_dorm"
            | "power_count"
            | "dorm_level"
            | "dorm_unfull"
            | "dorm_others"
            | "sui_non_dorm"
            | "sui_non_dorm_raw"
            | "sui_facility_count"
    ) || key
        .strip_prefix("sui_non_dorm_cap_")
        .or_else(|| key.strip_prefix("sui_facility_cap_"))
        .is_some_and(|cap| cap.parse::<u8>().is_ok())
}

fn is_known_max_group(group: &str) -> bool {
    matches!(
        group,
        "room2_recover" | "cc_dorm_recover" | "cc_dorm_elite_recover"
    )
}

fn is_known_producer_condition(cond: &str) -> bool {
    matches!(
        cond,
        "" | "mood_below_12" | "mood_above_12" | "mood_below_or_eq_12" | "mood_above_or_eq_12"
    )
}

fn validate_skill_semantics(op_name: &str, skill: &MoodSimSkill, warnings: &mut BTreeSet<String>) {
    if !is_known_skill_kind(&skill.kind) {
        warnings.insert(format!(
            "mood_sim_unsupported_kind: operator={op_name} skill={} buff_id={} kind={}",
            skill.name, skill.id, skill.kind
        ));
    }
    for ft in &skill.facility_types {
        if !is_known_facility_scope(ft) {
            warnings.insert(format!(
                "mood_sim_unsupported_scope: operator={op_name} skill={} buff_id={} scope={ft}",
                skill.name, skill.id
            ));
        }
    }
    if let Some(cond) = &skill.condition {
        if !is_known_condition_name(&cond.name) {
            warnings.insert(format!(
                "mood_sim_unsupported_condition: operator={op_name} skill={} buff_id={} condition={}",
                skill.name, skill.id, cond.name
            ));
        }
    }
    if let Some(basis) = &skill.basis {
        if !is_known_basis_key(basis) {
            warnings.insert(format!(
                "mood_sim_unsupported_basis: operator={op_name} skill={} buff_id={} basis={basis}",
                skill.name, skill.id
            ));
        }
    }
    if let Some(mg) = &skill.max_group {
        if !is_known_max_group(mg) {
            warnings.insert(format!(
                "mood_sim_unsupported_aggregation: operator={op_name} skill={} buff_id={} max_group={mg}",
                skill.name, skill.id
            ));
        }
    }
}

fn tag_to_faction(tag: &str) -> Option<&'static str> {
    match tag {
        "cc.g.sui" => Some("岁"),
        "cc.g.abyssal" => Some("深海猎人"),
        "cc.g.glasgow" => Some("格拉斯哥帮"),
        "cc.g.laterano" => Some("拉特兰"),
        "cc.g.karlan" => Some("谢拉格"),
        "cc.g.lgd" => Some("龙门近卫局"),
        "cc.g.lee" => Some("鲤氏侦探事务所"),
        "cc.g.minos" => Some("米诺斯"),
        "cc.g.sami" => Some("萨米"),
        "cc.g.sargon" => Some("萨尔贡"),
        "cc.g.snhunt" | "cc.g.monhun" => Some("怪物猎人小队"),
        "cc.g.usaut" => Some("乌萨斯学生自治团"),
        "cc.g.rhine" => Some("莱茵生命"),
        "cc.g.blacksteel" => Some("黑钢国际"),
        "cc.g.rainbow" => Some("彩虹小队"),
        "cc.g.siracusa" => Some("叙拉古"),
        "cc.g.elite_op" => Some("精英干员"),
        "cc.g.knight" => Some("骑士"),
        "cc.g.pinus" => Some("红松骑士团"),
        "cc.g.a1" => Some("A1小队"),
        "cc.g.durin" => Some("杜林族"),
        "cc.g.platform" => Some("作业平台"),
        "cc_tag_sees" => Some("S.E.E.S."),
        _ => None,
    }
}

fn state_key_to_sim_var(key: &str) -> &str {
    match key {
        "Passion" => "热情值",
        "HumanFireworks" => "人间烟火",
        "MonsterCuisine" => "魔物料理",
        "SilentEcho" => "无声共鸣",
        other => other,
    }
}

fn skill_family_stem(skill_name: &str) -> &str {
    skill_name
        .strip_suffix("·α")
        .or_else(|| skill_name.strip_suffix("·β"))
        .or_else(|| skill_name.strip_suffix("·γ"))
        .unwrap_or(skill_name)
}

fn make_sim_skill(name: &str, kind: &str, value: f64) -> MoodSimSkill {
    MoodSimSkill {
        id: String::new(),
        name: name.to_string(),
        kind: kind.to_string(),
        value,
        facility_types: Vec::new(),
        target_faction: None,
        condition: None,
        exclusive: false,
        pool: false,
        untranslated: false,
        count_faction: None,
        template_id: String::new(),
        max_group: None,
        spread_whitelist: false,
        var_name: None,
        var_per: None,
        var_min: None,
        basis: None,
        self_only: false,
        boost_provider: None,
        boost_group: None,
    }
}

/// Synthesize conditional / basis-linked mood rules identified by `OperatorInstances` buff IDs
/// when `mood_model.json` has not yet populated `simulation_catalog`.
fn synthesize_buff_id_special_skills(buff_id: &str) -> Vec<MoodSimSkill> {
    match buff_id {
        "dorm_rec_all&tired[000]" => {
            let mut s = make_sim_skill("芬芳疗养·β", "dorm_targeted", 0.1);
            s.condition = Some(MoodSimCondition {
                name: "_cond_mood_below_18".to_string(),
                args: Vec::new(),
            });
            vec![s]
        }
        "dorm_rec_all&tired[100]" => {
            let mut s = make_sim_skill("净化呼吸", "dorm_targeted", 0.1);
            s.condition = Some(MoodSimCondition {
                name: "_cond_mood_below_20".to_string(),
                args: Vec::new(),
            });
            vec![s]
        }
        "dorm_rec_oneself2[000]" => {
            let mut s = make_sim_skill("“独处”", "dorm_self", 0.05);
            s.basis = Some("dorm_others".to_string());
            vec![s]
        }
        "dorm_rec_oneself2[001]" => {
            let mut s = make_sim_skill("赋格融汇", "dorm_self", 0.05);
            s.basis = Some("dorm_others".to_string());
            vec![s]
        }
        "dorm_rec_all&unfull[001]" => {
            let mut s = make_sim_skill("倾谈者", "dorm_group", 0.01);
            s.basis = Some("dorm_unfull".to_string());
            vec![s]
        }
        "dorm_rec_all&lv[100]" => {
            let mut s = make_sim_skill("死前必做清单", "dorm_group", 0.02);
            s.basis = Some("dorm_level".to_string());
            vec![s]
        }
        "dorm_powToRecAll[000]" => {
            let mut s = make_sim_skill("柔和微光·α", "dorm_group", 0.05);
            s.basis = Some("power_count".to_string());
            vec![s]
        }
        "dorm_powToRecAll[010]" => {
            let mut s = make_sim_skill("柔和微光·β", "dorm_group", 0.05);
            s.basis = Some("power_count".to_string());
            vec![s]
        }
        "dorm_hireToRecAll[000]" => {
            let mut s = make_sim_skill("寻同路人", "dorm_group", 0.05);
            s.basis = Some("recruit_slot".to_string());
            vec![s]
        }
        "dorm_hireToRecAll[001]" => {
            let mut s = make_sim_skill("无瑕心·α", "dorm_group", 0.05);
            s.basis = Some("recruit_slot".to_string());
            vec![s]
        }
        "dorm_hireToRecAll[021]" => {
            let mut s = make_sim_skill("无瑕心·β", "dorm_group", 0.1);
            s.basis = Some("recruit_slot".to_string());
            vec![s]
        }
        "dorm_hireToRecAll[002]" => {
            let mut s = make_sim_skill("忠实拥趸", "dorm_group", 0.05);
            s.basis = Some("recruit_slot".to_string());
            vec![s]
        }
        "dorm_rec_all&bd[000]" => {
            let mut s = make_sim_skill("无词颂歌", "dorm_group", 0.01);
            s.var_name = Some("无声共鸣".to_string());
            s.var_per = Some(5.0);
            vec![s]
        }
        "dorm_rec_all&tag[000]" => {
            let mut s = make_sim_skill("资深料理人", "dorm_group", 0.15);
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_in_faction".to_string(),
                args: vec![MoodSimCondArg::List(vec!["莱欧斯小队".to_string()])],
            });
            vec![s]
        }
        "dorm_rec_toone[000]" => {
            let mut s = make_sim_skill("头号陪练", "dorm_meta", 0.3);
            s.boost_provider = Some("推进之王".to_string());
            s.boost_group = Some("dorm_group".to_string());
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_in_faction".to_string(),
                args: vec![MoodSimCondArg::List(vec!["格拉斯哥帮".to_string()])],
            });
            vec![s]
        }
        "dorm_rec_single_P[000]" => {
            let mut s = make_sim_skill("沏茶", "dorm_single", 0.45);
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_is".to_string(),
                args: vec![MoodSimCondArg::List(vec!["锡兰".to_string()])],
            });
            vec![s]
        }
        "dorm_rec_single_P[001]" => {
            let mut s = make_sim_skill("烤肉大师", "dorm_single", 0.45);
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_is".to_string(),
                args: vec![MoodSimCondArg::List(vec!["嘉维尔".to_string()])],
            });
            vec![s]
        }
        "dorm_rec_single_P[002]" => {
            let mut s = make_sim_skill("毒剂师之友", "dorm_single", 0.45);
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_is".to_string(),
                args: vec![MoodSimCondArg::List(vec!["蓝毒".to_string()])],
            });
            vec![s]
        }
        "dorm_rec_single_power[000]" => {
            let mut s = make_sim_skill("降生于冰寒", "dorm_single", 0.45);
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_in_faction".to_string(),
                args: vec![MoodSimCondArg::List(vec!["萨米".to_string()])],
            });
            vec![s]
        }
        "dorm_rec_single_power[001]" => {
            let mut s = make_sim_skill("圣城趣事通", "dorm_single", 0.45);
            s.condition = Some(MoodSimCondition {
                name: "_cond_target_in_faction".to_string(),
                args: vec![MoodSimCondArg::List(vec!["拉特兰".to_string()])],
            });
            vec![s]
        }
        "trade_ord_spd&cost_P[000]" => {
            let mut s = make_sim_skill("恩怨", "self_consume", 0.3);
            s.facility_types = vec!["trading".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_with_facility_operator".to_string(),
                args: vec![MoodSimCondArg::Text("拉普兰德".to_string())],
            });
            vec![s]
        }
        "trade_ord_limit&cost_P[020]" => {
            let mut s = make_sim_skill("未偿还的债务", "self_consume", -0.1);
            s.facility_types = vec!["trading".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_with_facility_operator".to_string(),
                args: vec![MoodSimCondArg::Text("伺夜".to_string())],
            });
            vec![s]
        }
        "control_mp_aegir1[000]" => {
            let mut s1 = make_sim_skill("潮汐守望", "self_consume", 0.5);
            s1.facility_types = vec!["control_center".to_string()];
            s1.basis = Some("abyssal_non_dorm".to_string());
            s1.template_id = "M07a".to_string();
            let mut s2 = make_sim_skill("潮汐守望", "dorm_self", 0.5);
            s2.facility_types = vec!["control_center".to_string()];
            s2.template_id = "M07b".to_string();
            s2.condition = Some(MoodSimCondition {
                name: "_cond_no_abyssal_outside_dorm".to_string(),
                args: Vec::new(),
            });
            let mut s3 = make_sim_skill("潮汐守望", "dorm_self", 0.5);
            s3.facility_types = vec!["control_center".to_string()];
            s3.template_id = "M07b".to_string();
            s3.condition = Some(MoodSimCondition {
                name: "_cond_dorm_abyssals_full_mood".to_string(),
                args: Vec::new(),
            });
            vec![s1, s2, s3]
        }
        "control_allCost_condChar[000]" => {
            let mut s = make_sim_skill("浮生得闲", "cc_recover", 0.25);
            s.facility_types = vec!["control_center".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_with_cc_operator".to_string(),
                args: vec![MoodSimCondArg::Text("阿".to_string())],
            });
            vec![s]
        }
        "control_mp_cost&faction[000]" => {
            let mut s = make_sim_skill("德才兼备", "cc_recover", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            s.count_faction = Some("龙门近卫局".to_string());
            vec![s]
        }
        "control_mp_cost&faction[020]" => {
            let mut s = make_sim_skill("学生会会长", "cc_recover", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            s.count_faction = Some("乌萨斯学生自治团".to_string());
            vec![s]
        }
        "control_mp_cost&faction[030]" => {
            let mut s = make_sim_skill("幕后指挥", "cc_recover", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            s.count_faction = Some("谢拉格".to_string());
            vec![s]
        }
        "control_mp_cost&faction2[000]" => {
            let mut s = make_sim_skill("坚毅随和", "cc_recover", 0.2);
            s.facility_types = vec!["control_center".to_string()];
            s.count_faction = Some("鲤氏侦探事务所".to_string());
            vec![s]
        }
        "control_dorm_rec[000]" | "control_dorm_rec[001]" | "control_dorm_rec[002]" => {
            let name = match buff_id {
                "control_dorm_rec[000]" => "领袖",
                "control_dorm_rec[001]" => "战纹",
                _ => "巡心",
            };
            let mut s = make_sim_skill(name, "cc_recover", 0.05);
            s.facility_types = vec!["dormitory".to_string()];
            s.max_group = Some("cc_dorm_recover".to_string());
            vec![s]
        }
        "control_dorm_rec2[000]" => {
            let mut s1 = make_sim_skill("羁绊相生", "cc_recover", 0.05);
            s1.facility_types = vec!["dormitory".to_string()];
            s1.max_group = Some("cc_dorm_recover".to_string());
            let mut s2 = make_sim_skill("羁绊相生", "cc_recover", 0.1);
            s2.facility_types = vec!["control_center".to_string()];
            s2.condition = Some(MoodSimCondition {
                name: "_cond_target_is".to_string(),
                args: vec![MoodSimCondArg::List(vec!["丰川祥子".to_string()])],
            });
            vec![s1, s2]
        }
        "control_dorm_rec_tag[001]" => {
            let mut s = make_sim_skill("无言的慈爱", "cc_recover", 0.1);
            s.facility_types = vec!["dormitory".to_string()];
            s.target_faction = Some("精英干员".to_string());
            s.max_group = Some("cc_dorm_elite_recover".to_string());
            vec![s]
        }
        "control_meeting&mp_cost[000]" | "control_meeting&mp_cost[100]" => {
            let name = if buff_id == "control_meeting&mp_cost[000]" {
                "英雄的骄傲·α"
            } else {
                "英雄的骄傲·β"
            };
            let mut s = make_sim_skill(name, "self_consume", 0.02);
            s.facility_types = vec!["control_center".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_with_cc_faction".to_string(),
                args: vec![MoodSimCondArg::Text("萨尔贡".to_string())],
            });
            vec![s]
        }
        "control_mp_cost&bd3[000]" => {
            let mut s = make_sim_skill("生活的重压", "self_consume", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            s.var_name = Some("热情值".to_string());
            s.var_min = Some(40.0);
            vec![s]
        }
        "dorm_rec_all&group[000]" => {
            let mut s = make_sim_skill("调众口", "dorm_group", 0.06);
            s.basis = Some("sui_in_base_cap4".to_string());
            vec![s]
        }
        "dorm_rec_all&profession[000]" => {
            let mut s = make_sim_skill("火山温泉浴", "dorm_group", 0.06);
            s.basis = Some("wandermedic_in_base_cap4".to_string());
            vec![s]
        }
        "manu_formula_spd&cost_bd[000]" => {
            let mut s = make_sim_skill("挑大梁", "self_consume", -0.15);
            s.facility_types = vec!["manufacturing".to_string()];
            vec![s]
        }
        "control_mp_aegir2[000]" => {
            let mut s = make_sim_skill("集群狩猎·α", "cc_recover", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            vec![s]
        }
        "control_mp_aegir2[010]" => {
            let mut s = make_sim_skill("集群狩猎·β", "cc_recover", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            vec![s]
        }
        _ => Vec::new(),
    }
}

fn producer_var<'a>(buff_id: &str, key: &'a str) -> &'a str {
    match buff_id {
        "dorm_bd_num[000]" | "trade_ord_spd_bd_n1[000]" => "无声共鸣",
        _ => state_key_to_sim_var(key),
    }
}

fn producer_basis(buff_id: &str, facility: &str, selector: Option<&Selector>) -> String {
    match (buff_id, selector) {
        ("dorm_bd_num[000]", _) => "dorm_room_operator".to_string(),
        ("trade_ord_spd_bd_n1[000]", _) | (_, Some(Selector::DormOccupantCount)) => {
            "dorm_operator".to_string()
        }
        (_, Some(Selector::FacilityLevel)) if facility == "dormitory" => "dorm_level".to_string(),
        (_, Some(Selector::FacilityLevelMinusOne)) => "recruit_slot".to_string(),
        (_, Some(Selector::SuiFacilityCount)) => "sui_facility_count".to_string(),
        (_, Some(Selector::CappedSuiFacilityCount { max })) => format!("sui_facility_cap_{max}"),
        (_, Some(Selector::CappedSuiNonDormOperatorCount { max })) => {
            format!("sui_non_dorm_cap_{max}")
        }
        (_, Some(Selector::SuiNonDormOperatorCount)) => "sui_non_dorm_raw".to_string(),
        _ => "flat".to_string(),
    }
}

fn atom_condition_to_producer_str(cond: Option<&Condition>) -> String {
    match cond {
        Some(Condition::MoodBelow { n: 12 }) => "mood_below_12".to_string(),
        Some(Condition::MoodBelowOrEq { n: 12 }) => "mood_below_or_eq_12".to_string(),
        Some(Condition::MoodAbove { n: 12 }) => "mood_above_12".to_string(),
        Some(Condition::MoodAboveOrEq { n: 12 }) => "mood_above_or_eq_12".to_string(),
        _ => String::new(),
    }
}

fn producer_id_to_buff_id(id: &str) -> Option<String> {
    if let Some((prefix, suffix)) = id.rsplit_once('_') {
        if suffix.len() == 3 && suffix.chars().all(|c| c.is_ascii_digit()) {
            return Some(format!("{prefix}[{suffix}]"));
        }
    }
    None
}

fn infer_producer_facilities(
    id: &str,
    holders: &[MoodSimProducerHolder],
    table: &SkillTable,
    instances: &OperatorInstances,
) -> Vec<String> {
    if let Some(buff_id) =
        producer_id_to_buff_id(id).or_else(|| table.get(id).map(|_| id.to_string()))
    {
        if let Some(skill_def) = table.get(&buff_id) {
            return vec![mm_facility_to_sim(&skill_def.facility).to_string()];
        }
    }
    if let Some(buff_id) = producer_id_to_buff_id(id) {
        let mut out = Vec::new();
        for holder in holders {
            for tier in [PromotionTier::Tier0, PromotionTier::TierUp] {
                if let Some(inst) = instances.get(&holder.name, tier) {
                    for (fac_key, binding) in &inst.facilities {
                        if binding.buff_ids.iter().any(|b| b == &buff_id) {
                            let sim_fac = mm_facility_to_sim(fac_key).to_string();
                            if !out.contains(&sim_fac) {
                                out.push(sim_fac);
                            }
                        }
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    for (prefix, sim_fac) in [
        ("control_", "control_center"),
        ("hire_", "office"),
        ("trade_", "trading"),
        ("dorm_", "dormitory"),
        ("manu_", "manufacturing"),
        ("power_", "power"),
        ("meet_", "reception"),
    ] {
        if id.starts_with(prefix) {
            return vec![sim_fac.to_string()];
        }
    }
    Vec::new()
}

fn mm_facility_to_sim(fac: &str) -> &str {
    match fac {
        "trade" => "trading",
        "factory" | "manufacture" => "manufacturing",
        "control" => "control_center",
        "dorm" => "dormitory",
        "meeting" => "reception",
        other => other,
    }
}

fn mm_facility_to_inst(fac: &str) -> &str {
    match fac {
        "factory" | "manufacturing" => "manufacture",
        "reception" => "meeting",
        "trading" => "trade",
        "control_center" => "control",
        "dormitory" => "dorm",
        other => other,
    }
}

fn normalize_skill_title(raw: &str) -> String {
    raw.replace(['“', '”', '"', '‘', '’', '\''], "")
}

pub(crate) fn active_skills_of_kind<'a>(
    op: &'a SimOp,
    kind: &str,
    mode: EvalBoundaryMode<'_>,
) -> Vec<&'a SimSkill> {
    if !is_op_active(op, mode) {
        return Vec::new();
    }
    op.skills.iter().filter(|s| s.kind == kind).collect()
}

fn control_center_room(world: &SimWorld) -> Option<&SimRoom> {
    world.rooms.iter().find(|r| r.room_type == "control_center")
}

fn count_faction_in_ops(
    catalog: &ResolvedCatalog,
    ops: &[SimOp],
    op_ids: &[usize],
    faction: &str,
) -> usize {
    op_ids
        .iter()
        .filter(|&&oid| {
            catalog
                .factions_of(&ops[oid].name)
                .iter()
                .any(|f| f == faction)
        })
        .count()
}

fn count_faction_in_base_capped(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    faction: &str,
    cap: usize,
) -> usize {
    let mut seen: HashSet<usize> = HashSet::new();
    for r in &world.rooms {
        for &oid in &r.op_ids {
            if catalog
                .factions_of(&ops[oid].name)
                .iter()
                .any(|f| f == faction)
            {
                seen.insert(oid);
            }
        }
    }
    seen.len().min(cap)
}

pub(crate) fn compute_basis(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    key: Option<&str>,
    room: Option<&SimRoom>,
    op_id: Option<usize>,
    mode: EvalBoundaryMode<'_>,
) -> f64 {
    match key {
        Some("flat") => 1.0,
        // D10: Headcount-only formulas include effective anonymous autofill beds
        // (strictly excluding `LockedEmpty`), while named/mood/faction formulas below
        // strictly use known named occupants (`room.op_ids`).
        Some("dorm_operator") => world
            .rooms
            .iter()
            .filter(|r| r.room_type == "dormitory")
            .map(SimRoom::projected_occupant_count)
            .sum::<usize>() as f64,
        Some("dorm_room_operator") => room
            .map(|r| r.projected_occupant_count() as f64)
            .unwrap_or(0.0),
        Some("recruit_slot") => world
            .rooms
            .iter()
            .find(|r| r.room_type == "office")
            .map(|r| f64::from(r.level.saturating_sub(1)))
            .unwrap_or(0.0),
        Some("sui_in_base_cap4") => {
            count_faction_in_base_capped(catalog, world, ops, "岁", 4) as f64
        }
        Some("wandermedic_in_base_cap4") => {
            count_faction_in_base_capped(catalog, world, ops, "行医", 4) as f64
        }
        Some("abyssal_non_dorm") => {
            let mut count = 0usize;
            for r in &world.rooms {
                if r.room_type != "dormitory" {
                    count += count_faction_in_ops(catalog, ops, &r.op_ids, "深海猎人");
                }
            }
            count as f64
        }
        Some("power_count") => world
            .rooms
            .iter()
            .filter(|r| r.room_type == "power")
            .count() as f64,
        Some("dorm_level") => room.map(|r| f64::from(r.level)).unwrap_or(0.0),
        Some("dorm_unfull") => room
            .map(|r| {
                r.op_ids
                    .iter()
                    .filter(|&&oid| mood_lt(&ops[oid], 24.0, mode))
                    .count() as f64
            })
            .unwrap_or(0.0),
        Some("dorm_others") => room
            .map(|r| r.op_ids.iter().filter(|&&oid| Some(oid) != op_id).count() as f64)
            .unwrap_or(0.0),
        Some(key) => {
            let cap = match key {
                "sui_non_dorm" => Some(5),
                "sui_non_dorm_raw" | "sui_facility_count" => Some(usize::MAX),
                _ => key
                    .strip_prefix("sui_non_dorm_cap_")
                    .or_else(|| key.strip_prefix("sui_facility_cap_"))
                    .and_then(|cap| cap.parse::<u8>().ok())
                    .map(usize::from),
            };
            let Some(cap) = cap else {
                // Fail-closed: unknown basis never silently degrades to 1.0 (warned in catalog validation).
                return 0.0;
            };
            let sui_per_room = world
                .rooms
                .iter()
                .filter(|room| room.room_type != "dormitory")
                .map(|room| count_faction_in_ops(catalog, ops, &room.op_ids, "岁"));
            let count = if key.starts_with("sui_facility_") {
                sui_per_room.filter(|&count| count > 0).count()
            } else {
                sui_per_room.sum()
            };
            count.min(cap) as f64
        }
        None => 1.0,
    }
}

pub(crate) fn compute_variables(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, ExactRational>> {
    compute_variables_with_mode(
        catalog,
        world,
        ops,
        EvalBoundaryMode::ExactPoint,
        cancel,
        budget,
    )
}

pub(crate) fn compute_variables_with_mode(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    mode: EvalBoundaryMode<'_>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<BTreeMap<String, ExactRational>> {
    let mut out: BTreeMap<String, ExactRational> = BTreeMap::new();
    for (k, &v) in &world.initial {
        let r = ExactRational::from_decimal_f64(v)?;
        budget.check_rational(&r)?;
        out.insert(k.clone(), r);
    }
    let mut by_name: HashMap<&str, (usize, &SimRoom)> = HashMap::new();
    for r in &world.rooms {
        for &oid in &r.op_ids {
            by_name.insert(ops[oid].name.as_str(), (oid, r));
        }
    }
    for (p_idx, producer) in catalog.producers.iter().enumerate() {
        if (p_idx & 63) == 0 {
            cancel.check()?;
        }
        for holder in &producer.holders {
            let Some(&(oid, room)) = by_name.get(holder.name.as_str()) else {
                continue;
            };
            if !producer.facility_types.is_empty()
                && !producer.facility_types.contains(&room.room_type)
            {
                continue;
            }
            let op = &ops[oid];
            if op.elite < holder.elite || op.level < holder.level || !is_op_active(op, mode) {
                continue;
            }
            match producer.condition.as_str() {
                "" => {}
                "mood_below_12" if !mood_lt(op, 12.0, mode) => continue,
                "mood_above_12" if !mood_gt(op, 12.0, mode) => continue,
                "mood_below_or_eq_12" if !mood_le(op, 12.0, mode) => continue,
                "mood_above_or_eq_12" if !mood_ge(op, 12.0, mode) => continue,
                "mood_below_12"
                | "mood_above_12"
                | "mood_below_or_eq_12"
                | "mood_above_or_eq_12" => {}
                // Fail-closed: unknown producer condition never silently evaluates as unconditional.
                _ => continue,
            }
            let mult = compute_basis(
                catalog,
                world,
                ops,
                (!producer.count.is_empty()).then_some(producer.count.as_str()),
                matches!(producer.count.as_str(), "dorm_room_operator" | "dorm_level")
                    .then_some(room),
                None,
                mode,
            );
            let prod_val = ExactRational::from_decimal_f64(producer.value)?;
            let mult_val = ExactRational::from_decimal_f64(mult)?;
            let term = prod_val.mul_checked(&mult_val, cancel, budget)?;
            let entry = out
                .entry(producer.var_name.clone())
                .or_insert(ExactRational::ZERO);
            *entry = entry.add_checked(&term, cancel, budget)?;
        }
    }
    for (var_name, val) in &out {
        let f = val.to_f64_checked(cancel, budget)?;
        if !f.is_finite() {
            return Err(Error::msg(format!(
                "Non-finite mood simulation variable sum for {var_name}: {f}"
            )));
        }
    }
    Ok(out)
}

fn first_arg_text(cond: &MoodSimCondition) -> Option<&str> {
    cond.args.first().and_then(|arg| match arg {
        MoodSimCondArg::Text(s) => Some(s.as_str()),
        MoodSimCondArg::List(v) => v.first().map(String::as_str),
    })
}

fn first_arg_list(cond: &MoodSimCondition) -> &[String] {
    match cond.args.first() {
        Some(MoodSimCondArg::List(v)) => v.as_slice(),
        _ => &[],
    }
}

fn condition_met(
    catalog: &ResolvedCatalog,
    skill: &MoodSimSkill,
    world: &SimWorld,
    ops: &[SimOp],
    owner_id: usize,
    target_id: usize,
    room: &SimRoom,
    mode: EvalBoundaryMode<'_>,
) -> bool {
    let Some(cond) = &skill.condition else {
        return true;
    };
    let center = control_center_room(world)
        .map(|r| r.op_ids.as_slice())
        .unwrap_or(&[]);
    let target = &ops[target_id];
    let owner = &ops[owner_id];
    match cond.name.as_str() {
        "_cond_mood_below_18" => mood_lt(target, 18.0, mode),
        "_cond_mood_below_20" => mood_lt(target, 20.0, mode),
        "_cond_active_recipe" => {
            let want = first_arg_text(cond).unwrap_or("");
            room.recipe.as_deref() == Some(want)
        }
        "_cond_with_cc_mogui" => center.iter().any(|&oid| ops[oid].name == "魔王"),
        "_cond_with_cc_xiangzi" => center.iter().any(|&oid| ops[oid].name == "丰川祥子"),
        "_cond_with_cc_operator" => {
            let arg = first_arg_text(cond).unwrap_or("");
            center.iter().any(|&oid| ops[oid].name == arg)
        }
        "_cond_with_cc_faction" => {
            let arg = first_arg_text(cond).unwrap_or("");
            center.iter().any(|&oid| {
                oid != owner_id && catalog.factions_of(&ops[oid].name).iter().any(|f| f == arg)
            })
        }
        "_cond_with_facility_operator" => {
            let arg = first_arg_text(cond).unwrap_or("");
            room.op_ids.iter().any(|&oid| ops[oid].name == arg)
        }
        "_cond_with_other_operator" => room.op_ids.iter().any(|&oid| oid != owner_id),
        // D2: Skill text specifies "只有自身处于工作状态时" (only self actively working).
        "_cond_alone_in_facility" => {
            let mut active = room
                .op_ids
                .iter()
                .copied()
                .filter(|&oid| is_op_active(&ops[oid], mode));
            active.next() == Some(owner_id) && active.next().is_none()
        }
        "_cond_target_in_faction" => {
            let list = first_arg_list(cond);
            let target_factions = catalog.factions_of(&target.name);
            list.iter()
                .any(|f| target_factions.iter().any(|tf| tf == f))
        }
        "_cond_target_is" => {
            let list = first_arg_list(cond);
            list.iter().any(|n| n == &target.name)
        }
        "_cond_exclude_self" => owner_id != target_id,
        "_cond_self_full_mood" => mood_ge(owner, 24.0, mode),
        "_cond_no_abyssal_outside_dorm" => {
            compute_basis(
                catalog,
                world,
                ops,
                Some("abyssal_non_dorm"),
                None,
                None,
                mode,
            ) == 0.0
        }
        "_cond_dorm_abyssals_full_mood" => {
            if compute_basis(
                catalog,
                world,
                ops,
                Some("abyssal_non_dorm"),
                None,
                None,
                mode,
            ) > 0.0
            {
                return false;
            }
            let dorm_abyssals: Vec<usize> = world
                .rooms
                .iter()
                .filter(|r| r.room_type == "dormitory")
                .flat_map(|r| r.op_ids.iter().copied())
                .filter(|&oid| {
                    oid != owner_id
                        && catalog
                            .factions_of(&ops[oid].name)
                            .iter()
                            .any(|f| f == "深海猎人")
                })
                .collect();
            !dorm_abyssals.is_empty()
                && dorm_abyssals
                    .iter()
                    .all(|&oid| mood_ge(&ops[oid], 24.0, mode))
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn scaled_value_exact(
    catalog: &ResolvedCatalog,
    skill: &MoodSimSkill,
    world: &SimWorld,
    ops: &[SimOp],
    room: &SimRoom,
    op_id: usize,
    vars: &BTreeMap<String, ExactRational>,
    mode: EvalBoundaryMode<'_>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<Option<(f64, ExactRational)>> {
    let mut value = ExactRational::from_decimal_f64(skill.value)?;
    budget.check_rational(&value)?;
    if let Some(var_name) = &skill.var_name {
        let zero = ExactRational::ZERO;
        let v = vars.get(var_name).unwrap_or(&zero);
        if let Some(var_min) = skill.var_min {
            let var_min_rat = ExactRational::from_decimal_f64(var_min)?;
            if v.cmp_checked(&var_min_rat, cancel, budget)? == Ordering::Less {
                return Ok(None);
            }
        }
        if let Some(var_per) = skill.var_per {
            let var_per_rat = ExactRational::from_decimal_f64(var_per)?;
            if var_per_rat.signum() > 0 {
                let mult = v.floor_div_checked(&var_per_rat, cancel, budget)?;
                value = value.mul_checked(&mult, cancel, budget)?;
            }
        }
    }
    if let Some(basis_key) = &skill.basis {
        let basis_val = compute_basis(
            catalog,
            world,
            ops,
            Some(basis_key),
            Some(room),
            Some(op_id),
            mode,
        );
        let basis_rat = ExactRational::from_decimal_f64(basis_val)?;
        value = value.mul_checked(&basis_rat, cancel, budget)?;
    }
    let value_f64 = value.to_f64_checked(cancel, budget)?;
    if !value_f64.is_finite() {
        return Err(Error::msg(format!(
            "Non-finite scaled mood rate value for skill {}: {value_f64}",
            skill.name
        )));
    }
    Ok(Some((value_f64, value)))
}

#[derive(Debug, Clone)]
struct RawEntry {
    side: MoodRateSide,
    group: &'static str,
    label: SharedStr,
    value: f64,
    value_acc: ExactRational,
    owner: Option<SharedStr>,
    skill: Option<SharedStr>,
    aggregation: Option<SharedStr>,
    applied: bool,
}

#[inline]
fn raw_entry_materialized_bytes(e: &RawEntry) -> u64 {
    let rule_id_len = e.skill.as_ref().map_or(e.group.len(), SharedStr::len) as u64;
    (std::mem::size_of::<MoodRateItem>() as u64)
        .saturating_add(rule_id_len)
        .saturating_add(e.label.len() as u64)
        .saturating_add(e.group.len() as u64)
        .saturating_add(e.owner.as_ref().map_or(0, |s| s.len() as u64))
        .saturating_add(e.skill.as_ref().map_or(0, |s| s.len() as u64))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SharedMoodRateItem {
    pub(crate) rule_id: SharedStr,
    pub(crate) side: MoodRateSide,
    pub(crate) label: SharedStr,
    pub(crate) delta: f64,
    pub(crate) scope: SharedStr,
    pub(crate) owner: Option<SharedStr>,
    pub(crate) skill: Option<SharedStr>,
    pub(crate) applied: bool,
}

impl SharedMoodRateItem {
    #[inline]
    pub(crate) fn materialized_bytes(&self) -> u64 {
        (std::mem::size_of::<MoodRateItem>() as u64)
            .saturating_add(self.rule_id.len() as u64)
            .saturating_add(self.label.len() as u64)
            .saturating_add(self.scope.len() as u64)
            .saturating_add(self.owner.as_ref().map_or(0, |s| s.len() as u64))
            .saturating_add(self.skill.as_ref().map_or(0, |s| s.len() as u64))
    }

    #[inline]
    pub(crate) fn to_contract(&self) -> MoodRateItem {
        MoodRateItem {
            rule_id: self.rule_id.as_str().to_string(),
            side: self.side,
            label: self.label.as_str().to_string(),
            delta: self.delta,
            scope: self.scope.as_str().to_string(),
            owner: self.owner.as_ref().map(|s| s.as_str().to_string()),
            skill: self.skill.as_ref().map(|s| s.as_str().to_string()),
            applied: self.applied,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ExactRateLedger {
    pub(crate) consume: f64,
    pub(crate) recover: f64,
    pub(crate) net: f64,
    pub(crate) items: Vec<SharedMoodRateItem>,
    pub(crate) consume_acc: ExactRational,
    pub(crate) recover_acc: ExactRational,
    pub(crate) net_acc: ExactRational,
    /// D1 / Contract II: Effective mood slope used for interval integration, threshold hits,
    /// and same-room crossing prediction. Equals `net_acc` normally and `ExactRational::ZERO`
    /// when held on the zero boundary (`boundary_hold == true`).
    pub(crate) effective_slope_acc: ExactRational,
    pub(crate) boundary_hold: bool,
}

impl ExactRateLedger {
    pub(crate) fn to_contract_ledger(&self) -> MoodOperatorRateLedger {
        MoodOperatorRateLedger {
            consume: self.consume,
            recover: self.recover,
            net: self.net,
            items: self
                .items
                .iter()
                .map(SharedMoodRateItem::to_contract)
                .collect(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_ledger_with_mode_exact(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    op_id: usize,
    vars: &BTreeMap<String, ExactRational>,
    mode: EvalBoundaryMode<'_>,
    dorm_single_locks: Option<&HashMap<String, usize>>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<ExactRateLedger> {
    compute_ledger_inner_exact(
        catalog,
        world,
        ops,
        op_id,
        vars,
        mode,
        dorm_single_locks,
        false,
        cancel,
        budget,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_dorm_single_beneficiary(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    room: &SimRoom,
    vars: &BTreeMap<String, ExactRational>,
    mode: EvalBoundaryMode<'_>,
    candidate_subset: Option<&[usize]>,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<Option<usize>> {
    let providers: Vec<usize> = room
        .op_ids
        .iter()
        .copied()
        .filter(|&oid| !active_skills_of_kind(&ops[oid], "dorm_single", mode).is_empty())
        .collect();
    if providers.is_empty() {
        return Ok(None);
    }
    let pool: &[usize] = candidate_subset.unwrap_or(room.op_ids.as_slice());
    let mut best: Option<(usize, ExactRational)> = None;
    for &oid in pool {
        if !(room.op_ids.contains(&oid)
            && !providers.contains(&oid)
            && !rejects_external_dorm_recovery(&ops[oid])
            && mood_lt(&ops[oid], 24.0, mode))
        {
            continue;
        }
        let net_acc = compute_ledger_inner_exact(
            catalog, world, ops, oid, vars, mode, None, true, cancel, budget,
        )?
        .net_acc;
        let replace = match &best {
            None => true,
            Some((best_id, best_net)) => {
                match ops[oid]
                    .mood_acc
                    .cmp_checked(&ops[*best_id].mood_acc, cancel, budget)?
                {
                    Ordering::Less => true,
                    Ordering::Greater => false,
                    Ordering::Equal => {
                        // Higher `net` recovers slower (or drains faster), so after dt > 0 it is lower.
                        best_net.cmp_checked(&net_acc, cancel, budget)? == Ordering::Less
                    }
                }
            }
        };
        if replace {
            best = Some((oid, net_acc));
        }
    }
    Ok(best.map(|(oid, _)| oid))
}

#[allow(clippy::too_many_arguments)]
fn compute_ledger_inner_exact(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    op_id: usize,
    vars: &BTreeMap<String, ExactRational>,
    mode: EvalBoundaryMode<'_>,
    dorm_single_locks: Option<&HashMap<String, usize>>,
    skip_dorm_single: bool,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<ExactRateLedger> {
    let Some(room) = world.rooms.iter().find(|r| r.op_ids.contains(&op_id)) else {
        return Ok(ExactRateLedger::default());
    };
    let op = &ops[op_id];
    let op_factions = catalog.factions_of(&op.name);

    struct LedgerEntryBuf {
        entries: Vec<RawEntry>,
        potential_items: u64,
        potential_bytes: u64,
    }

    impl LedgerEntryBuf {
        #[allow(clippy::too_many_arguments)]
        fn push_exact(
            &mut self,
            side: MoodRateSide,
            group: &'static str,
            value: f64,
            value_acc: ExactRational,
            owner: Option<&SimOp>,
            skill: Option<&SimSkill>,
            aggregation: Option<SharedStr>,
            budget: &SimBudget,
        ) -> Result<()> {
            let entry = RawEntry {
                side,
                group,
                label: skill
                    .map(|s| SharedStr::Shared(s.name_arc.clone()))
                    .unwrap_or(SharedStr::Static(group)),
                value,
                value_acc,
                owner: owner.map(|o| SharedStr::Shared(o.name_arc.clone())),
                skill: skill.map(|s| SharedStr::Shared(s.id_arc.clone())),
                aggregation,
                applied: true,
            };
            let next_items = self.potential_items.saturating_add(1);
            let next_bytes = self
                .potential_bytes
                .saturating_add(raw_entry_materialized_bytes(&entry));
            budget.ensure_output_fits(next_items, next_bytes)?;
            self.potential_items = next_items;
            self.potential_bytes = next_bytes;
            self.entries.push(entry);
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn push_f64(
            &mut self,
            side: MoodRateSide,
            group: &'static str,
            value: f64,
            owner: Option<&SimOp>,
            skill: Option<&SimSkill>,
            aggregation: Option<SharedStr>,
            budget: &SimBudget,
        ) -> Result<()> {
            let value_acc = ExactRational::from_decimal_f64(value)?;
            self.push_exact(
                side,
                group,
                value,
                value_acc,
                owner,
                skill,
                aggregation,
                budget,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn push_ratio(
            &mut self,
            side: MoodRateSide,
            group: &'static str,
            num: i64,
            den: u64,
            owner: Option<&SimOp>,
            skill: Option<&SimSkill>,
            aggregation: Option<SharedStr>,
            budget: &SimBudget,
        ) -> Result<()> {
            let value_acc = ExactRational::from_ratio(num, den);
            let value = value_acc.to_f64();
            self.push_exact(
                side,
                group,
                value,
                value_acc,
                owner,
                skill,
                aggregation,
                budget,
            )
        }
    }

    let mut buf = LedgerEntryBuf {
        entries: Vec::new(),
        potential_items: 0,
        potential_bytes: 0,
    };

    let scope_matches = |s: &MoodSimSkill| -> bool {
        (s.facility_types.is_empty() || s.facility_types.iter().any(|ft| ft == &room.room_type))
            && s.target_faction
                .as_ref()
                .is_none_or(|tf| op_factions.iter().any(|f| f == tf))
    };

    let emit_skill = |buf: &mut LedgerEntryBuf,
                      side: MoodRateSide,
                      group: &'static str,
                      owner_id: usize,
                      s: &SimSkill,
                      aggregation: Option<SharedStr>,
                      budget: &mut SimBudget|
     -> Result<()> {
        if !condition_met(catalog, s, world, ops, owner_id, op_id, room, mode) {
            return Ok(());
        }
        if let Some((value, value_acc)) = scaled_value_exact(
            catalog, s, world, ops, room, op_id, vars, mode, cancel, budget,
        )? {
            buf.push_exact(
                side,
                group,
                value,
                value_acc,
                Some(&ops[owner_id]),
                Some(s),
                aggregation,
                budget,
            )?;
        }
        Ok(())
    };

    let center = control_center_room(world);

    if room.room_type != "dormitory" {
        buf.push_ratio(
            MoodRateSide::Consume,
            "base",
            if is_working_room(&room.room_type) {
                1
            } else {
                0
            },
            1,
            None,
            None,
            None,
            budget,
        )?;
        if matches!(room.room_type.as_str(), "manufacturing" | "trading") {
            // `#18.1`: Occupancy drain reduction counts only active (non-0-mood) workers.
            let active_room_count = active_worker_count(ops, &room.op_ids, mode);
            let red_pct = ((active_room_count.saturating_sub(1) * 5).min(10)) as i64;
            buf.push_ratio(
                MoodRateSide::Consume,
                "facility_reduction",
                -red_pct,
                100,
                None,
                None,
                None,
                budget,
            )?;
        }
        if let Some(cc) = center {
            // `#18.1`: Control center drain reduction counts only active (non-0-mood) operators.
            let active_cc_count = active_worker_count(ops, &cc.op_ids, mode);
            let cc_red_pct = (active_cc_count.min(5) as i64) * 5;
            buf.push_ratio(
                MoodRateSide::Consume,
                "cc_reduction",
                -cc_red_pct,
                100,
                None,
                None,
                None,
                budget,
            )?;
        }
        for s in active_skills_of_kind(op, "self_consume", mode) {
            if scope_matches(s) {
                emit_skill(
                    &mut buf,
                    MoodRateSide::Consume,
                    "self_consume",
                    op_id,
                    s,
                    None,
                    budget,
                )?;
            }
        }
        for &owner_id in &room.op_ids {
            let owner = &ops[owner_id];
            for s in active_skills_of_kind(owner, "facility_consume", mode) {
                if scope_matches(s) {
                    emit_skill(
                        &mut buf,
                        MoodRateSide::Consume,
                        "facility_consume",
                        owner_id,
                        s,
                        None,
                        budget,
                    )?;
                }
            }
            if owner_id != op_id {
                for s in active_skills_of_kind(owner, "room_others_consume", mode) {
                    if scope_matches(s)
                        && condition_met(catalog, s, world, ops, owner_id, op_id, room, mode)
                    {
                        buf.push_f64(
                            MoodRateSide::Consume,
                            "facility_consume",
                            s.value,
                            Some(owner),
                            Some(s),
                            None,
                            budget,
                        )?;
                    }
                }
            }
        }

        // `cc_reduce` (future-proof support)
        let mut best_cc_reduce = ExactRational::ZERO;
        let mut best_owner: Option<&SimOp> = None;
        let mut best_skill: Option<&SimSkill> = None;
        if let Some(cc) = center {
            for &owner_id in &cc.op_ids {
                let owner = &ops[owner_id];
                let mut amount = ExactRational::ZERO;
                let mut last_matching_skill: Option<&SimSkill> = None;
                for s in active_skills_of_kind(owner, "cc_reduce", mode) {
                    if (s.facility_types.is_empty()
                        || s.facility_types.iter().any(|ft| ft == &room.room_type))
                        && condition_met(catalog, s, world, ops, owner_id, op_id, room, mode)
                    {
                        let s_val = ExactRational::from_decimal_f64(s.value)?;
                        amount = amount.add_checked(&s_val, cancel, budget)?;
                        last_matching_skill = Some(s);
                    }
                }
                if let Some(last_s) = last_matching_skill {
                    let amount_f64 = amount.to_f64_checked(cancel, budget)?;
                    if !amount_f64.is_finite() {
                        return Err(Error::msg(format!(
                            "Non-finite cc_reduce mood rate subtotal for {}: {amount_f64}",
                            owner.name
                        )));
                    }
                    if amount.cmp_checked(&best_cc_reduce, cancel, budget)? == Ordering::Greater {
                        best_cc_reduce = amount;
                        best_owner = Some(owner);
                        best_skill = Some(last_s);
                    }
                }
            }
        }
        if best_cc_reduce.signum() > 0 {
            let neg_best = best_cc_reduce.neg();
            let neg_f64 = neg_best.to_f64_checked(cancel, budget)?;
            if !neg_f64.is_finite() {
                return Err(Error::msg(format!(
                    "Non-finite cc_reduce mood rate value for {}: {neg_f64}",
                    op.name
                )));
            }
            buf.push_exact(
                MoodRateSide::Consume,
                "cc_reduce",
                neg_f64,
                neg_best,
                best_owner,
                best_skill,
                None,
                budget,
            )?;
        }

        let eliminate = room.op_ids.iter().any(|&owner_id| {
            active_skills_of_kind(&ops[owner_id], "eliminate_self", mode)
                .into_iter()
                .any(|s| {
                    (!s.self_only || owner_id == op_id)
                        && scope_matches(s)
                        && condition_met(catalog, s, world, ops, owner_id, op_id, room, mode)
                })
        });
        if eliminate {
            for e in &mut buf.entries {
                if e.group == "self_consume" {
                    e.applied = false;
                }
            }
        }

        if let Some(cc) = center {
            for s in active_skills_of_kind(op, "dorm_self", mode) {
                if s.template_id == "M07b" && scope_matches(s) {
                    emit_skill(
                        &mut buf,
                        MoodRateSide::Recover,
                        "self_recover",
                        op_id,
                        s,
                        None,
                        budget,
                    )?;
                }
            }
            let spread = cc.op_ids.iter().any(|&oid| {
                is_op_active(&ops[oid], mode) && ops[oid].skills.iter().any(|s| s.spread_whitelist)
            });
            for &owner_id in &cc.op_ids {
                let owner = &ops[owner_id];
                for s in active_skills_of_kind(owner, "cc_recover", mode) {
                    let reaches = (s.facility_types.is_empty()
                        && s.max_group.as_deref() != Some("room2_recover"))
                        || s.facility_types.iter().any(|ft| ft == &room.room_type)
                        || (spread
                            && crate::mood::is_control_smiley_spread_eligible(&owner.name)
                            && catalog.spread.contains(base_id(&s.id))
                            && WORKPLACE_TYPES.contains(&room.room_type.as_str()));
                    let faction_matches = s
                        .target_faction
                        .as_ref()
                        .is_none_or(|tf| op_factions.iter().any(|f| f == tf));
                    if !reaches
                        || !faction_matches
                        || !condition_met(catalog, s, world, ops, owner_id, op_id, room, mode)
                    {
                        continue;
                    }
                    let Some((mut amount_f64, mut amount_acc)) = scaled_value_exact(
                        catalog, s, world, ops, room, op_id, vars, mode, cancel, budget,
                    )?
                    else {
                        continue;
                    };
                    if let Some(cf) = &s.count_faction {
                        let cf_count = count_faction_in_ops(catalog, ops, &room.op_ids, cf) as u64;
                        amount_acc = amount_acc.mul_checked(
                            &ExactRational::from_u64(cf_count),
                            cancel,
                            budget,
                        )?;
                        amount_f64 = amount_acc.to_f64_checked(cancel, budget)?;
                        if !amount_f64.is_finite() {
                            return Err(Error::msg(format!(
                                "Non-finite cc_recover mood rate value for {}: {amount_f64}",
                                owner.name
                            )));
                        }
                    }
                    let agg = s.owner_max_group_arc.clone().map(SharedStr::Shared);
                    buf.push_exact(
                        MoodRateSide::Recover,
                        "cc_recover",
                        amount_f64,
                        amount_acc,
                        Some(owner),
                        Some(s),
                        agg,
                        budget,
                    )?;
                }
            }
        }
    } else {
        // Dormitory
        // Exclusive recovery (e.g. 菲亚梅塔·自律) applies even at mood == 0.0 and never
        // falls back to base dormitory recovery.
        let exclusive = op
            .skills
            .iter()
            .filter(|s| s.kind == "dorm_self" && s.exclusive)
            .max_by(|a, b| a.value.total_cmp(&b.value));
        if let Some(excl) = exclusive {
            buf.push_f64(
                MoodRateSide::Recover,
                "exclusive",
                excl.value,
                Some(op),
                Some(excl),
                None,
                budget,
            )?;
        } else {
            buf.push_ratio(
                MoodRateSide::Recover,
                "dorm_base",
                3 + i64::from(room.level),
                2,
                None,
                None,
                None,
                budget,
            )?;
            if let Some(cc) = center {
                for &owner_id in &cc.op_ids {
                    let owner = &ops[owner_id];
                    for s in active_skills_of_kind(owner, "cc_recover", mode) {
                        let faction_matches = s
                            .target_faction
                            .as_ref()
                            .is_none_or(|tf| op_factions.iter().any(|f| f == tf));
                        if !s.facility_types.iter().any(|ft| ft == "dormitory")
                            || !faction_matches
                            || !condition_met(catalog, s, world, ops, owner_id, op_id, room, mode)
                        {
                            continue;
                        }
                        let Some((mut value_f64, mut value_acc)) = scaled_value_exact(
                            catalog, s, world, ops, room, op_id, vars, mode, cancel, budget,
                        )?
                        else {
                            continue;
                        };
                        if let Some(cf) = &s.count_faction {
                            let cf_count =
                                count_faction_in_ops(catalog, ops, &room.op_ids, cf) as u64;
                            value_acc = value_acc.mul_checked(
                                &ExactRational::from_u64(cf_count),
                                cancel,
                                budget,
                            )?;
                            value_f64 = value_acc.to_f64_checked(cancel, budget)?;
                            if !value_f64.is_finite() {
                                return Err(Error::msg(format!(
                                    "Non-finite cc_dorm mood rate value for {}: {value_f64}",
                                    owner.name
                                )));
                            }
                        }
                        let agg = s.owner_max_group_arc.clone().map(SharedStr::Shared);
                        buf.push_exact(
                            MoodRateSide::Recover,
                            "cc_dorm",
                            value_f64,
                            value_acc,
                            Some(owner),
                            Some(s),
                            agg,
                            budget,
                        )?;
                    }
                }
            }

            for s in active_skills_of_kind(op, "dorm_self", mode) {
                if !s.exclusive && scope_matches(s) {
                    emit_skill(
                        &mut buf,
                        MoodRateSide::Recover,
                        "dorm_self",
                        op_id,
                        s,
                        Some(SharedStr::Static("skill:dorm_self")),
                        budget,
                    )?;
                }
            }

            let mut pool: Option<(usize, &SimSkill)> = None;
            for &owner_id in &room.op_ids {
                for s in active_skills_of_kind(&ops[owner_id], "dorm_group", mode) {
                    if s.pool {
                        if pool.is_none_or(|(_, p)| s.value > p.value) {
                            pool = Some((owner_id, s));
                        }
                    } else {
                        emit_skill(
                            &mut buf,
                            MoodRateSide::Recover,
                            "dorm_group",
                            owner_id,
                            s,
                            Some(SharedStr::Static("skill:dorm_group")),
                            budget,
                        )?;
                    }
                }
            }

            if !skip_dorm_single {
                let providers: Vec<usize> = room
                    .op_ids
                    .iter()
                    .copied()
                    .filter(|&oid| {
                        !active_skills_of_kind(&ops[oid], "dorm_single", mode).is_empty()
                    })
                    .collect();
                let locked = dorm_single_locks
                    .and_then(|locks| locks.get(&room.id).copied())
                    .filter(|&oid| {
                        room.op_ids.contains(&oid)
                            && !providers.contains(&oid)
                            && !rejects_external_dorm_recovery(&ops[oid])
                            && mood_lt(&ops[oid], 24.0, mode)
                    });
                let beneficiary = if dorm_single_locks.is_some() {
                    match locked {
                        Some(oid) => Some(oid),
                        None if providers.is_empty() => None,
                        None => select_dorm_single_beneficiary(
                            catalog, world, ops, room, vars, mode, None, cancel, budget,
                        )?,
                    }
                } else {
                    select_dorm_single_beneficiary(
                        catalog, world, ops, room, vars, mode, None, cancel, budget,
                    )?
                };
                if beneficiary == Some(op_id) {
                    for provider_id in providers {
                        for s in active_skills_of_kind(&ops[provider_id], "dorm_single", mode) {
                            emit_skill(
                                &mut buf,
                                MoodRateSide::Recover,
                                "dorm_single",
                                provider_id,
                                s,
                                Some(SharedStr::Static("skill:dorm_single")),
                                budget,
                            )?;
                        }
                    }
                }
            }

            for &owner_id in &room.op_ids {
                for s in active_skills_of_kind(&ops[owner_id], "dorm_targeted", mode) {
                    emit_skill(
                        &mut buf,
                        MoodRateSide::Recover,
                        "dorm_targeted",
                        owner_id,
                        s,
                        None,
                        budget,
                    )?;
                }
            }

            let base_entries_len = buf.entries.len();
            let mut boost_entries: Vec<RawEntry> = Vec::new();
            let mut recover_index_built = false;
            let mut by_owner_group: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
            let mut by_owner: HashMap<&str, Vec<usize>> = HashMap::new();
            let mut room_active_ops: Option<HashSet<&str>> = None;

            for (r_pos, &owner_id) in room.op_ids.iter().enumerate() {
                if (r_pos & 63) == 0 {
                    cancel.check()?;
                }
                for (s_pos, s) in active_skills_of_kind(&ops[owner_id], "dorm_meta", mode)
                    .into_iter()
                    .enumerate()
                {
                    if (s_pos & 63) == 0 {
                        cancel.check()?;
                    }
                    budget.consume(1)?;
                    if !condition_met(catalog, s, world, ops, owner_id, op_id, room, mode) {
                        continue;
                    }
                    let Some(boost_provider) = &s.boost_provider else {
                        continue;
                    };
                    let active_set = room_active_ops.get_or_insert_with(|| {
                        room.op_ids
                            .iter()
                            .copied()
                            .filter(|&oid| is_op_active(&ops[oid], mode))
                            .map(|oid| ops[oid].name.as_str())
                            .collect()
                    });
                    if !active_set.contains(boost_provider.as_str()) {
                        continue;
                    }
                    let Some((amount_f64, amount_acc)) = scaled_value_exact(
                        catalog, s, world, ops, room, op_id, vars, mode, cancel, budget,
                    )?
                    else {
                        continue;
                    };
                    if amount_acc.signum() <= 0 {
                        continue;
                    }
                    if !recover_index_built {
                        for (entry_idx, e) in buf.entries[..base_entries_len].iter().enumerate() {
                            if (entry_idx & 63) == 0 {
                                cancel.check()?;
                            }
                            budget.consume(1)?;
                            if e.side != MoodRateSide::Recover {
                                continue;
                            }
                            let Some(owner_name) = e.owner.as_deref() else {
                                continue;
                            };
                            by_owner.entry(owner_name).or_default().push(entry_idx);
                            by_owner_group
                                .entry((owner_name, e.group))
                                .or_default()
                                .push(entry_idx);
                        }
                        recover_index_built = true;
                    }
                    let matched_indices: &[usize] = match s.boost_group.as_deref() {
                        Some(bg) => by_owner_group
                            .get(&(boost_provider.as_str(), bg))
                            .map(Vec::as_slice)
                            .unwrap_or(&[]),
                        None => by_owner
                            .get(boost_provider.as_str())
                            .map(Vec::as_slice)
                            .unwrap_or(&[]),
                    };
                    if matched_indices.is_empty() {
                        continue;
                    }
                    budget.consume(matched_indices.len() as u64)?;
                    let added_items = matched_indices.len() as u64;
                    let mut added_bytes: u64 = 0;
                    for (m_pos, &entry_idx) in matched_indices.iter().enumerate() {
                        if (m_pos & 63) == 0 {
                            cancel.check()?;
                        }
                        added_bytes = added_bytes
                            .saturating_add(raw_entry_materialized_bytes(&buf.entries[entry_idx]));
                    }
                    let next_items = buf.potential_items.saturating_add(added_items);
                    let next_bytes = buf.potential_bytes.saturating_add(added_bytes);
                    budget.ensure_output_fits(next_items, next_bytes)?;
                    buf.potential_items = next_items;
                    buf.potential_bytes = next_bytes;
                    boost_entries.reserve(matched_indices.len());
                    for (m_pos, &entry_idx) in matched_indices.iter().enumerate() {
                        if (m_pos & 63) == 0 {
                            cancel.check()?;
                        }
                        let e = &buf.entries[entry_idx];
                        boost_entries.push(RawEntry {
                            value: amount_f64,
                            value_acc: amount_acc.clone(),
                            ..e.clone()
                        });
                    }
                }
            }
            buf.entries.extend(boost_entries);

            if let Some((pool_owner_id, pool_skill)) = pool {
                // D6: Exclude operators that reject external dorm recovery (e.g. 菲亚梅塔「自律」).
                let recipients: Vec<usize> = room
                    .op_ids
                    .iter()
                    .copied()
                    .filter(|&oid| {
                        !rejects_external_dorm_recovery(&ops[oid]) && mood_lt(&ops[oid], 24.0, mode)
                    })
                    .collect();
                if !recipients.is_empty() && recipients.contains(&op_id) {
                    let pool_exact = ExactRational::from_decimal_f64(pool_skill.value)?;
                    let count_exact = ExactRational::from_u64(recipients.len() as u64);
                    let share_acc = pool_exact.div_checked(&count_exact, cancel, budget)?;
                    let share_f64 = share_acc.to_f64_checked(cancel, budget)?;
                    if !share_f64.is_finite() {
                        return Err(Error::msg(format!(
                            "Non-finite dorm_pool mood rate value for {}: {share_f64}",
                            op.name
                        )));
                    }
                    // Official rule: 小酌怡情 takes max with single-target recovery when applied to 1 recipient,
                    // and takes max with group recovery when shared among >= 2 recipients.
                    let pool_agg = if recipients.len() == 1 {
                        SharedStr::Static("skill:dorm_single")
                    } else {
                        SharedStr::Static("skill:dorm_group")
                    };
                    buf.push_exact(
                        MoodRateSide::Recover,
                        "dorm_pool",
                        share_f64,
                        share_acc,
                        Some(&ops[pool_owner_id]),
                        Some(pool_skill),
                        Some(pool_agg),
                        budget,
                    )?;
                }
            }
        }
    }

    let mut entries = buf.entries;
    for e in &entries {
        if !e.value.is_finite() {
            return Err(Error::msg(format!(
                "Non-finite floating-point mood rate item rejected for {}: {}",
                op.name, e.value
            )));
        }
    }

    let raw_consume_acc =
        aggregate_side_exact(&mut entries, MoodRateSide::Consume, cancel, budget)?;
    let raw_consume_f64 = raw_consume_acc.to_f64_checked(cancel, budget)?;
    if !raw_consume_f64.is_finite() {
        return Err(Error::msg(format!(
            "Non-finite consume mood rate sum for {}: {raw_consume_f64}",
            op.name
        )));
    }
    let consume_acc = if raw_consume_acc.signum() < 0 {
        ExactRational::ZERO
    } else {
        raw_consume_acc
    };

    let recover_acc = aggregate_side_exact(&mut entries, MoodRateSide::Recover, cancel, budget)?;
    let recover = recover_acc.to_f64_checked(cancel, budget)?;
    if !recover.is_finite() {
        return Err(Error::msg(format!(
            "Non-finite recover mood rate sum for {}: {recover}",
            op.name
        )));
    }

    let net_acc = consume_acc.sub_checked(&recover_acc, cancel, budget)?;
    let consume = consume_acc.to_f64_checked(cancel, budget)?;
    let net = net_acc.to_f64_checked(cancel, budget)?;
    if !consume.is_finite() || !net.is_finite() {
        return Err(Error::msg(format!(
            "Non-finite mood rate ledger computed for {}",
            op.name
        )));
    }

    let items = entries
        .into_iter()
        .map(|e| {
            let scope = SharedStr::Static(e.group);
            let rule_id = e.skill.clone().unwrap_or_else(|| scope.clone());
            SharedMoodRateItem {
                rule_id,
                side: e.side,
                label: e.label,
                delta: e.value,
                scope,
                owner: e.owner,
                skill: e.skill,
                applied: e.applied,
            }
        })
        .collect();

    Ok(ExactRateLedger {
        consume,
        recover,
        net,
        items,
        consume_acc,
        recover_acc,
        effective_slope_acc: net_acc.clone(),
        net_acc,
        boundary_hold: false,
    })
}

fn aggregate_side_exact(
    entries: &mut [RawEntry],
    side: MoodRateSide,
    cancel: &CancelToken,
    budget: &mut SimBudget,
) -> Result<ExactRational> {
    // Group by (aggregation_name, provider_key) in deterministic BTreeMap order,
    // preserving first-seen insertion order within each group for deterministic ties.
    type AggBucket = (Vec<(String, ExactRational)>, HashMap<String, usize>);
    let mut groups: BTreeMap<SharedStr, AggBucket> = BTreeMap::new();
    for (idx, e) in entries
        .iter()
        .filter(|e| e.side == side && e.applied)
        .enumerate()
    {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        let Some(agg) = &e.aggregation else {
            continue;
        };
        let key = entry_agg_key(e, agg.as_str());
        let (list, index_by_key) = groups.entry(agg.clone()).or_default();
        if let Some(&pos) = index_by_key.get(&key) {
            list[pos].1 = list[pos].1.add_checked(&e.value_acc, cancel, budget)?;
        } else {
            let pos = list.len();
            index_by_key.insert(key.clone(), pos);
            list.push((key, e.value_acc.clone()));
        }
    }

    let mut winners: BTreeMap<SharedStr, (String, ExactRational)> = BTreeMap::new();
    for (agg, (list, _)) in groups {
        let mut iter = list.into_iter();
        let mut best = iter.next().expect("non-empty aggregation group");
        for (k, v) in iter {
            if v.cmp_checked(&best.1, cancel, budget)? == Ordering::Greater {
                best = (k, v);
            }
        }
        winners.insert(agg, best);
    }

    let mut sum = ExactRational::ZERO;
    for (idx, e) in entries
        .iter_mut()
        .filter(|e| e.side == side && e.applied)
        .enumerate()
    {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        let Some(agg) = &e.aggregation else {
            sum = sum.add_checked(&e.value_acc, cancel, budget)?;
            continue;
        };
        let key = entry_agg_key(e, agg.as_str());
        let winner_key = winners.get(agg).map(|(k, _)| k.as_str()).unwrap_or("");
        e.applied = key == winner_key;
    }

    for (agg, (_, val)) in winners {
        let val_f64 = val.to_f64_checked(cancel, budget)?;
        if !val_f64.is_finite() {
            return Err(Error::msg(format!(
                "Non-finite aggregated mood rate group {}: {val_f64}",
                agg.as_str()
            )));
        }
        let contribution = if agg.starts_with("owner:") && val.signum() < 0 {
            ExactRational::ZERO
        } else {
            val
        };
        sum = sum.add_checked(&contribution, cancel, budget)?;
    }
    Ok(sum)
}

fn entry_agg_key(e: &RawEntry, agg: &str) -> String {
    let owner = e.owner.as_deref().unwrap_or("");
    if agg.starts_with("owner:") {
        owner.to_string()
    } else {
        let skill_base = e.skill.as_deref().map(base_id).unwrap_or("");
        format!("{owner}:{skill_base}")
    }
}
