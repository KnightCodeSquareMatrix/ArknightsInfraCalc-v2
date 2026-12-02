//! Mood simulation rule catalog, variable producers, condition evaluator, and rate ledger.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::contracts::{MoodOperatorRateLedger, MoodRateItem, MoodRateSide};
use crate::instances::OperatorInstances;
use crate::mood::{
    MoodModel, MoodSimCondArg, MoodSimCondition, MoodSimEquip, MoodSimProducer,
    MoodSimProducerHolder, MoodSimSkill,
};
use crate::runtime::SolverCoreData;
use crate::skill_table::SkillTable;
use crate::support_facility::SupportRegistry;
use crate::tier::PromotionTier;
use crate::types::{Action, Condition, MoodDrainScope};

pub(crate) const EPS: f64 = 1e-12;
pub(crate) const FIAMMETTA_SKILL_TEMPLATE: &str = "M15a";
pub(crate) const FIAMMETTA_OPERATOR: &str = "菲亚梅塔";
pub(crate) const MONSTER_CUISINE: &str = "魔物料理";

const WORKPLACE_TYPES: [&str; 5] = ["power", "manufacturing", "trading", "office", "reception"];

#[derive(Debug, Clone)]
pub(crate) struct SimOp {
    pub(crate) id: usize,
    pub(crate) name: String,
    pub(crate) elite: u8,
    pub(crate) level: u32,
    pub(crate) mood: f64,
    pub(crate) skills: Vec<MoodSimSkill>,
}

#[derive(Debug, Clone)]
pub(crate) struct SimRoom {
    pub(crate) id: String,
    pub(crate) room_type: String,
    pub(crate) level: u8,
    pub(crate) capacity: usize,
    pub(crate) op_ids: Vec<usize>,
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
}

pub(crate) fn base_id(id: &str) -> &str {
    id.split('#').next().unwrap_or(id)
}

pub(crate) fn is_working_room(room_type: &str) -> bool {
    !matches!(room_type, "dormitory" | "workshop" | "training")
}

impl ResolvedCatalog {
    pub(crate) fn from_core(core: &SolverCoreData) -> Self {
        if let Some(sim) = &core.mood_model.simulation_catalog {
            return Self {
                known_operators: sim.known_operators.iter().cloned().collect(),
                factions: sim.factions.clone(),
                spread: sim.spread.iter().cloned().collect(),
                producers: sim.producers.clone(),
                skills: sim.skills.clone(),
                operators: sim.operators.clone(),
                equips: sim.equips.clone(),
            };
        }
        Self::synthesize_from_core(&core.mood_model, &core.instances, &core.table)
    }

    /// Fallback catalog constructed strictly from existing `SolverCoreData` tables when
    /// `MoodModel.simulation_catalog` has not yet been populated by `data/mood_model.json`.
    fn synthesize_from_core(
        model: &MoodModel,
        instances: &OperatorInstances,
        table: &SkillTable,
    ) -> Self {
        let mut known_operators = HashSet::new();
        let mut factions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut spread = HashSet::new();
        let mut producers: Vec<MoodSimProducer> = Vec::new();
        let mut skills: BTreeMap<String, MoodSimSkill> = BTreeMap::new();
        let mut operators: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut equips: BTreeMap<String, BTreeMap<String, MoodSimEquip>> = BTreeMap::new();

        for (key, inst) in instances.iter() {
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
        if let Ok(registry) = SupportRegistry::load_default_shared() {
            for entry in &registry.entries {
                known_operators.insert(entry.operator.clone());
            }
        }

        // Map `operator_mood_skills` from `mood_model.json`
        let mut mood_by_op_slot: HashMap<(&str, &str, u8), Vec<&crate::mood::OperatorMoodSkill>> =
            HashMap::new();
        for s in &model.operator_mood_skills {
            known_operators.insert(s.name.clone());
            mood_by_op_slot
                .entry((s.name.as_str(), s.facility.as_str(), s.slot))
                .or_default()
                .push(s);
        }
        for ((op_name, fac_key, slot), mut group) in mood_by_op_slot {
            group.sort_by_key(|s| s.elite);
            let mut prev_id: Option<String> = None;
            for (idx, s) in group.into_iter().enumerate() {
                if s.recipe.is_some() {
                    // Recipe-gated skills are handled via `SkillTable` if available.
                    continue;
                }
                let sid = format!("mm_work_{op_name}_{fac_key}_{slot}_{idx}#1");
                let kind = match s.scope.as_str() {
                    "room" => "facility_consume",
                    "room_others" => "room_others_consume",
                    _ => "self_consume",
                }
                .to_string();
                let condition = if s.min_room_occupancy >= 2 {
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
                equips.entry(op_name.to_string()).or_default().insert(
                    sid.clone(),
                    MoodSimEquip {
                        unlock_elite: s.elite,
                        unlock_level: 1,
                        replaces: prev_id.take(),
                    },
                );
                prev_id = Some(sid);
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

        // Map `control_global_recovery`
        for (idx, g) in model.control_global_recovery.iter().enumerate() {
            known_operators.insert(g.name.clone());
            let covers: Vec<String> = g
                .covers
                .iter()
                .map(|c| mm_facility_to_sim(c).to_string())
                .collect();
            let sid = format!("mm_cc_global_{idx}#1");
            skills.insert(
                sid.clone(),
                MoodSimSkill {
                    id: sid.clone(),
                    name: g.name.clone(),
                    kind: "cc_recover".to_string(),
                    value: g.value,
                    facility_types: covers.clone(),
                    target_faction: None,
                    condition: None,
                    exclusive: false,
                    pool: false,
                    untranslated: false,
                    count_faction: None,
                    template_id: String::new(),
                    max_group: Some("room2_recover".to_string()),
                    spread_whitelist: g.spread_smiley,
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
                .entry(g.name.clone())
                .or_default()
                .push(sid.clone());
            equips.entry(g.name.clone()).or_default().insert(
                sid,
                MoodSimEquip {
                    unlock_elite: g.elite,
                    unlock_level: 1,
                    replaces: None,
                },
            );
            if let Some(partner) = &g.bonus_when_control_contains {
                if g.bonus_value != 0.0 {
                    let bsid = format!("mm_cc_global_{idx}#2");
                    skills.insert(
                        bsid.clone(),
                        MoodSimSkill {
                            id: bsid.clone(),
                            name: g.name.clone(),
                            kind: "cc_recover".to_string(),
                            value: g.bonus_value,
                            facility_types: covers,
                            target_faction: None,
                            condition: Some(MoodSimCondition {
                                name: "_cond_with_cc_operator".to_string(),
                                args: vec![MoodSimCondArg::Text(partner.clone())],
                            }),
                            exclusive: false,
                            pool: false,
                            untranslated: false,
                            count_faction: None,
                            template_id: String::new(),
                            max_group: Some("room2_recover".to_string()),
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
                        .entry(g.name.clone())
                        .or_default()
                        .push(bsid.clone());
                    equips.entry(g.name.clone()).or_default().insert(
                        bsid,
                        MoodSimEquip {
                            unlock_elite: g.elite,
                            unlock_level: 1,
                            replaces: None,
                        },
                    );
                }
            }
        }

        // Map `control_smiley_recovery`
        if let Some(smiley) = &model.control_smiley_recovery {
            for (idx, p) in smiley.providers.iter().enumerate() {
                known_operators.insert(p.name.clone());
                let base = format!("mm_cc_smiley_{idx}");
                spread.insert(base.clone());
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
        let mut pair_by_key: HashMap<(&str, &str), Vec<&crate::mood::ControlPairRecovery>> =
            HashMap::new();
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
        let mut dorm_by_op_kind: HashMap<(&str, &str), Vec<&crate::mood::DormRecoverySkill>> =
            HashMap::new();
        for d in &model.dorm_recovery_skills {
            known_operators.insert(d.name.clone());
            dorm_by_op_kind
                .entry((d.name.as_str(), d.kind.as_str()))
                .or_default()
                .push(d);
        }
        for ((op_name, kind_str), mut group) in dorm_by_op_kind {
            group.sort_by(|a, b| {
                a.elite
                    .cmp(&b.elite)
                    .then_with(|| a.value.total_cmp(&b.value))
            });
            let mut prev: Option<String> = None;
            for (idx, d) in group.into_iter().enumerate() {
                let base = format!("mm_dorm_{op_name}_{kind_str}_{idx}");
                let sid = format!("{base}#1");
                let sim_kind = match d.kind.as_str() {
                    "single" => "dorm_single",
                    "group" | "pool" => "dorm_group",
                    _ => "dorm_self",
                }
                .to_string();
                skills.insert(
                    sid.clone(),
                    MoodSimSkill {
                        id: sid.clone(),
                        name: d.skill.clone(),
                        kind: sim_kind,
                        value: d.value,
                        facility_types: Vec::new(),
                        target_faction: None,
                        condition: None,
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
                        unlock_elite: d.elite,
                        unlock_level: 1,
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
                            unlock_elite: d.elite,
                            unlock_level: 1,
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
                            unlock_elite: d.elite,
                            unlock_level: 1,
                            replaces: prev.clone(),
                        },
                    );
                }
                prev = Some(base);
            }
        }

        // Supplement conditional trade/manufacture/control mood atoms from `SkillTable` + `OperatorInstances`
        // (such as PartnerInRoom 恩怨/默契/醉翁之意/未偿还的债务) when not already covered by `mood_model`.
        let mut seen_op_name: HashSet<String> = HashSet::new();
        for (key, _) in instances.iter() {
            let Some((op_name, _)) = key.rsplit_once('@') else {
                continue;
            };
            if !seen_op_name.insert(op_name.to_string()) {
                continue;
            }
            for (tier_idx, tier) in [(0u8, PromotionTier::Tier0), (2u8, PromotionTier::TierUp)] {
                let Some(inst) = instances.get(op_name, tier) else {
                    continue;
                };
                for (fac_key, binding) in &inst.facilities {
                    if !matches!(fac_key.as_str(), "trade" | "manufacture" | "control") {
                        continue;
                    }
                    for buff_id in &binding.buff_ids {
                        let Some(skill_def) = table.get(buff_id) else {
                            continue;
                        };
                        for (a_idx, atom) in skill_def.atoms.iter().enumerate() {
                            match &atom.action {
                                Action::MoodDrainDelta { delta, scope } => {
                                    // Only add conditional or state-linked drain skills here if not in `operator_mood_skills`,
                                    // or specifically `PartnerInRoom` skills which `operator_mood_skills` left in `todo`.
                                    let Some(Condition::PartnerInRoom { name: partner }) =
                                        &atom.condition
                                    else {
                                        continue;
                                    };
                                    let sid = format!("st_{op_name}_{buff_id}_{a_idx}#1");
                                    if skills.contains_key(&sid) {
                                        continue;
                                    }
                                    let kind = match scope {
                                        MoodDrainScope::SelfOp => "self_consume",
                                        MoodDrainScope::RoomOperators => "facility_consume",
                                    };
                                    skills.insert(
                                        sid.clone(),
                                        MoodSimSkill {
                                            id: sid.clone(),
                                            name: skill_def.skill_name.clone(),
                                            kind: kind.to_string(),
                                            value: *delta,
                                            facility_types: vec![
                                                mm_facility_to_sim(fac_key).to_string()
                                            ],
                                            target_faction: None,
                                            condition: Some(MoodSimCondition {
                                                name: "_cond_with_facility_operator".to_string(),
                                                args: vec![MoodSimCondArg::Text(partner.clone())],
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
                                    equips.entry(op_name.to_string()).or_default().insert(
                                        sid,
                                        MoodSimEquip {
                                            unlock_elite: tier_idx,
                                            unlock_level: 1,
                                            replaces: None,
                                        },
                                    );
                                }
                                Action::StateProduce { key, amount } => {
                                    producers.push(MoodSimProducer {
                                        id: buff_id.clone(),
                                        var_name: key.clone(),
                                        value: *amount,
                                        count: "flat".to_string(),
                                        condition: String::new(),
                                        skill: skill_def.skill_name.clone(),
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

        Self {
            known_operators,
            factions,
            spread,
            producers,
            skills,
            operators,
            equips,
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
                continue;
            };
            if skill.untranslated {
                continue;
            }
            if let Some(eq) = op_equips.and_then(|m| m.get(sid)) {
                if elite < eq.unlock_elite || level < eq.unlock_level {
                    continue;
                }
                if let Some(rep) = &eq.replaces {
                    replaced_bases.insert(base_id(rep));
                }
            }
            unlocked_ids.push(sid.as_str());
        }

        let active_skills: Vec<MoodSimSkill> = unlocked_ids
            .into_iter()
            .filter(|sid| !replaced_bases.contains(base_id(sid)))
            .filter_map(|sid| self.skills.get(sid).cloned())
            .collect();

        Some(SimOp {
            id,
            name: name.to_string(),
            elite,
            level,
            mood: 24.0,
            skills: active_skills,
        })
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
        "cc.g.snhunt" | "cc.g.monhun" => Some("怪物猎人小队"),
        "cc.g.usaut" => Some("乌萨斯学生自治团"),
        "cc.g.rhine" => Some("莱茵生命"),
        "cc.g.blacksteel" => Some("黑钢国际"),
        "cc.g.rainbow" => Some("彩虹小队"),
        "cc.g.siracusa" => Some("叙拉古"),
        _ => None,
    }
}

fn mm_facility_to_sim(fac: &str) -> &str {
    match fac {
        "trade" => "trading",
        "factory" => "manufacturing",
        "control" => "control_center",
        "dorm" => "dormitory",
        other => other,
    }
}

fn active_skills_of_kind<'a>(op: &'a SimOp, kind: &str) -> Vec<&'a MoodSimSkill> {
    if op.mood <= EPS {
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

pub(crate) fn compute_basis(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    key: Option<&str>,
    room: Option<&SimRoom>,
    op_id: Option<usize>,
) -> f64 {
    match key {
        Some("dorm_operator") => world
            .rooms
            .iter()
            .filter(|r| r.room_type == "dormitory")
            .map(|r| r.op_ids.len())
            .sum::<usize>() as f64,
        Some("recruit_slot") => world
            .rooms
            .iter()
            .find(|r| r.room_type == "office")
            .map(|r| f64::from(r.level))
            .unwrap_or(0.0),
        Some("sui_non_dorm") => {
            let mut count = 0usize;
            for r in &world.rooms {
                if r.room_type != "dormitory" {
                    count += count_faction_in_ops(catalog, ops, &r.op_ids, "岁");
                }
            }
            (count.min(5)) as f64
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
                    .filter(|&&oid| ops[oid].mood < 24.0 - EPS)
                    .count() as f64
            })
            .unwrap_or(0.0),
        Some("dorm_others") => room
            .map(|r| r.op_ids.iter().filter(|&&oid| Some(oid) != op_id).count() as f64)
            .unwrap_or(0.0),
        _ => 1.0,
    }
}

pub(crate) fn compute_variables(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
) -> BTreeMap<String, f64> {
    let mut out = world.initial.clone();
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    for r in &world.rooms {
        for &oid in &r.op_ids {
            by_name.insert(ops[oid].name.as_str(), oid);
        }
    }
    for producer in &catalog.producers {
        for holder in &producer.holders {
            let Some(&oid) = by_name.get(holder.name.as_str()) else {
                continue;
            };
            let op = &ops[oid];
            if op.elite < holder.elite || op.level < holder.level || op.mood <= EPS {
                continue;
            }
            if producer.condition == "mood_below_12" && !(op.mood < 12.0 - EPS) {
                continue;
            }
            if producer.condition == "mood_above_12" && !(op.mood > 12.0 + EPS) {
                continue;
            }
            let mult = compute_basis(
                catalog,
                world,
                ops,
                (!producer.count.is_empty()).then_some(producer.count.as_str()),
                None,
                None,
            );
            *out.entry(producer.var_name.clone()).or_insert(0.0) += producer.value * mult;
        }
    }
    out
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
        "_cond_mood_below_18" => target.mood < 18.0 - EPS,
        "_cond_mood_below_20" => target.mood < 20.0 - EPS,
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
        "_cond_alone_in_facility" => room.op_ids.len() == 1 && room.op_ids[0] == owner_id,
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
        "_cond_self_full_mood" => owner.mood >= 24.0 - EPS,
        "_cond_no_abyssal_outside_dorm" => {
            compute_basis(catalog, world, ops, Some("abyssal_non_dorm"), None, None) <= EPS
        }
        "_cond_dorm_abyssals_full_mood" => {
            if compute_basis(catalog, world, ops, Some("abyssal_non_dorm"), None, None) > EPS {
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
                && dorm_abyssals.iter().all(|&oid| ops[oid].mood >= 24.0 - EPS)
        }
        _ => false,
    }
}

fn scaled_value(
    catalog: &ResolvedCatalog,
    skill: &MoodSimSkill,
    world: &SimWorld,
    ops: &[SimOp],
    room: &SimRoom,
    op_id: usize,
    vars: &BTreeMap<String, f64>,
) -> Option<f64> {
    let mut value = skill.value;
    if let Some(var_name) = &skill.var_name {
        let v = vars.get(var_name).copied().unwrap_or(0.0);
        if let Some(var_min) = skill.var_min {
            if v < var_min - EPS {
                return None;
            }
        }
        if let Some(var_per) = skill.var_per {
            if var_per > 0.0 {
                value *= ((v + EPS) / var_per).floor();
            }
        }
    }
    if let Some(basis_key) = &skill.basis {
        value *= compute_basis(
            catalog,
            world,
            ops,
            Some(basis_key),
            Some(room),
            Some(op_id),
        );
    }
    Some(value)
}

#[derive(Debug, Clone)]
struct RawEntry {
    side: MoodRateSide,
    group: String,
    label: String,
    value: f64,
    owner: Option<String>,
    skill: Option<String>,
    aggregation: Option<String>,
    applied: bool,
}

pub(crate) fn compute_ledger(
    catalog: &ResolvedCatalog,
    world: &SimWorld,
    ops: &[SimOp],
    op_id: usize,
    vars: &BTreeMap<String, f64>,
) -> MoodOperatorRateLedger {
    let Some(room) = world.rooms.iter().find(|r| r.op_ids.contains(&op_id)) else {
        return MoodOperatorRateLedger::default();
    };
    let op = &ops[op_id];
    let op_factions = catalog.factions_of(&op.name);
    let mut entries: Vec<RawEntry> = Vec::new();

    let scope_matches = |s: &MoodSimSkill| -> bool {
        (s.facility_types.is_empty() || s.facility_types.iter().any(|ft| ft == &room.room_type))
            && s.target_faction
                .as_ref()
                .is_none_or(|tf| op_factions.iter().any(|f| f == tf))
    };

    let push_entry = |entries: &mut Vec<RawEntry>,
                      side: MoodRateSide,
                      group: &str,
                      value: f64,
                      owner: Option<&SimOp>,
                      skill: Option<&MoodSimSkill>,
                      aggregation: Option<String>| {
        entries.push(RawEntry {
            side,
            group: group.to_string(),
            label: skill
                .map(|s| s.name.clone())
                .unwrap_or_else(|| group.to_string()),
            value,
            owner: owner.map(|o| o.name.clone()),
            skill: skill.map(|s| s.id.clone()),
            aggregation,
            applied: true,
        });
    };

    let emit_skill = |entries: &mut Vec<RawEntry>,
                      side: MoodRateSide,
                      group: &str,
                      owner_id: usize,
                      s: &MoodSimSkill,
                      aggregation: Option<String>| {
        if !condition_met(catalog, s, world, ops, owner_id, op_id, room) {
            return;
        }
        if let Some(value) = scaled_value(catalog, s, world, ops, room, op_id, vars) {
            push_entry(
                entries,
                side,
                group,
                value,
                Some(&ops[owner_id]),
                Some(s),
                aggregation,
            );
        }
    };

    let center = control_center_room(world);

    if room.room_type != "dormitory" {
        push_entry(
            &mut entries,
            MoodRateSide::Consume,
            "base",
            if is_working_room(&room.room_type) {
                1.0
            } else {
                0.0
            },
            None,
            None,
            None,
        );
        if matches!(room.room_type.as_str(), "manufacturing" | "trading") {
            let red = -((room.op_ids.len().saturating_sub(1) * 5).min(10) as f64) / 100.0;
            push_entry(
                &mut entries,
                MoodRateSide::Consume,
                "facility_reduction",
                red,
                None,
                None,
                None,
            );
        }
        if let Some(cc) = center {
            let cc_red = -((cc.op_ids.len().min(5)) as f64) * 0.05;
            push_entry(
                &mut entries,
                MoodRateSide::Consume,
                "cc_reduction",
                cc_red,
                None,
                None,
                None,
            );
        }
        for s in active_skills_of_kind(op, "self_consume") {
            if scope_matches(s) {
                emit_skill(
                    &mut entries,
                    MoodRateSide::Consume,
                    "self_consume",
                    op_id,
                    s,
                    None,
                );
            }
        }
        for &owner_id in &room.op_ids {
            let owner = &ops[owner_id];
            for s in active_skills_of_kind(owner, "facility_consume") {
                if scope_matches(s) {
                    emit_skill(
                        &mut entries,
                        MoodRateSide::Consume,
                        "facility_consume",
                        owner_id,
                        s,
                        None,
                    );
                }
            }
            if owner_id != op_id {
                for s in active_skills_of_kind(owner, "room_others_consume") {
                    if scope_matches(s)
                        && condition_met(catalog, s, world, ops, owner_id, op_id, room)
                    {
                        push_entry(
                            &mut entries,
                            MoodRateSide::Consume,
                            "facility_consume",
                            s.value,
                            Some(owner),
                            Some(s),
                            None,
                        );
                    }
                }
            }
        }

        // `cc_reduce` (future-proof support)
        let mut best_cc_reduce = 0.0_f64;
        let mut best_owner: Option<&SimOp> = None;
        let mut best_skill: Option<&MoodSimSkill> = None;
        if let Some(cc) = center {
            for &owner_id in &cc.op_ids {
                let owner = &ops[owner_id];
                let mut amount = 0.0;
                for s in active_skills_of_kind(owner, "cc_reduce") {
                    if (s.facility_types.is_empty()
                        || s.facility_types.iter().any(|ft| ft == &room.room_type))
                        && condition_met(catalog, s, world, ops, owner_id, op_id, room)
                    {
                        amount += s.value;
                        if amount > best_cc_reduce {
                            best_owner = Some(owner);
                            best_skill = Some(s);
                        }
                    }
                }
                best_cc_reduce = best_cc_reduce.max(amount);
            }
        }
        if best_cc_reduce.abs() > EPS {
            push_entry(
                &mut entries,
                MoodRateSide::Consume,
                "cc_reduce",
                -best_cc_reduce,
                best_owner,
                best_skill,
                None,
            );
        }

        let eliminate = room.op_ids.iter().any(|&owner_id| {
            active_skills_of_kind(&ops[owner_id], "eliminate_self")
                .into_iter()
                .any(|s| {
                    (!s.self_only || owner_id == op_id)
                        && scope_matches(s)
                        && condition_met(catalog, s, world, ops, owner_id, op_id, room)
                })
        });
        if eliminate {
            for e in &mut entries {
                if e.group == "self_consume" {
                    e.applied = false;
                }
            }
        }

        if let Some(cc) = center {
            for s in active_skills_of_kind(op, "dorm_self") {
                if s.template_id == "M07b" {
                    emit_skill(
                        &mut entries,
                        MoodRateSide::Recover,
                        "self_recover",
                        op_id,
                        s,
                        None,
                    );
                }
            }
            let spread = cc.op_ids.iter().any(|&oid| {
                ops[oid].mood > EPS && ops[oid].skills.iter().any(|s| s.spread_whitelist)
            });
            for &owner_id in &cc.op_ids {
                let owner = &ops[owner_id];
                for s in active_skills_of_kind(owner, "cc_recover") {
                    let reaches = s.facility_types.is_empty()
                        || s.facility_types.iter().any(|ft| ft == &room.room_type)
                        || (spread
                            && catalog.spread.contains(base_id(&s.id))
                            && WORKPLACE_TYPES.contains(&room.room_type.as_str()));
                    if !reaches || !condition_met(catalog, s, world, ops, owner_id, op_id, room) {
                        continue;
                    }
                    let Some(mut amount) = scaled_value(catalog, s, world, ops, room, op_id, vars)
                    else {
                        continue;
                    };
                    if let Some(cf) = &s.count_faction {
                        amount *= count_faction_in_ops(catalog, ops, &room.op_ids, cf) as f64;
                    }
                    let agg = s.max_group.as_ref().map(|g| format!("owner:{g}"));
                    push_entry(
                        &mut entries,
                        MoodRateSide::Recover,
                        "cc_recover",
                        amount,
                        Some(owner),
                        Some(s),
                        agg,
                    );
                }
            }
        }
    } else {
        // Dormitory
        let exclusive = active_skills_of_kind(op, "dorm_self")
            .into_iter()
            .filter(|s| s.exclusive)
            .max_by(|a, b| a.value.total_cmp(&b.value));
        if let Some(excl) = exclusive {
            push_entry(
                &mut entries,
                MoodRateSide::Recover,
                "exclusive",
                excl.value,
                Some(op),
                Some(excl),
                None,
            );
        } else {
            push_entry(
                &mut entries,
                MoodRateSide::Recover,
                "dorm_base",
                1.5 + f64::from(room.level) * 0.5,
                None,
                None,
                None,
            );
            if let Some(cc) = center {
                for &owner_id in &cc.op_ids {
                    let owner = &ops[owner_id];
                    for s in active_skills_of_kind(owner, "cc_recover") {
                        if !s.facility_types.iter().any(|ft| ft == "dormitory")
                            || !condition_met(catalog, s, world, ops, owner_id, op_id, room)
                        {
                            continue;
                        }
                        let Some(mut value) =
                            scaled_value(catalog, s, world, ops, room, op_id, vars)
                        else {
                            continue;
                        };
                        if let Some(cf) = &s.count_faction {
                            value *= count_faction_in_ops(catalog, ops, &room.op_ids, cf) as f64;
                        }
                        push_entry(
                            &mut entries,
                            MoodRateSide::Recover,
                            "cc_dorm",
                            value,
                            Some(owner),
                            Some(s),
                            None,
                        );
                    }
                }
            }

            for s in active_skills_of_kind(op, "dorm_self") {
                if !s.exclusive {
                    emit_skill(
                        &mut entries,
                        MoodRateSide::Recover,
                        "dorm_self",
                        op_id,
                        s,
                        Some("skill:dorm_self".to_string()),
                    );
                }
            }

            let mut pool: Option<&MoodSimSkill> = None;
            for &owner_id in &room.op_ids {
                for s in active_skills_of_kind(&ops[owner_id], "dorm_group") {
                    if s.pool {
                        if pool.is_none_or(|p| s.value > p.value) {
                            pool = Some(s);
                        }
                    } else {
                        emit_skill(
                            &mut entries,
                            MoodRateSide::Recover,
                            "dorm_group",
                            owner_id,
                            s,
                            Some("skill:dorm_group".to_string()),
                        );
                    }
                }
            }

            let providers: Vec<usize> = room
                .op_ids
                .iter()
                .copied()
                .filter(|&oid| !active_skills_of_kind(&ops[oid], "dorm_single").is_empty())
                .collect();
            let beneficiary = room
                .op_ids
                .iter()
                .copied()
                .filter(|&oid| ops[oid].mood < 24.0 - EPS && !providers.contains(&oid))
                .min_by(|&a, &b| {
                    let da = ops[a].mood;
                    let db = ops[b].mood;
                    if (da - db).abs() <= EPS {
                        std::cmp::Ordering::Equal
                    } else {
                        da.total_cmp(&db)
                    }
                });
            if beneficiary == Some(op_id) {
                for provider_id in providers {
                    for s in active_skills_of_kind(&ops[provider_id], "dorm_single") {
                        emit_skill(
                            &mut entries,
                            MoodRateSide::Recover,
                            "dorm_single",
                            provider_id,
                            s,
                            Some("skill:dorm_single".to_string()),
                        );
                    }
                }
            }

            for &owner_id in &room.op_ids {
                for s in active_skills_of_kind(&ops[owner_id], "dorm_targeted") {
                    emit_skill(
                        &mut entries,
                        MoodRateSide::Recover,
                        "dorm_targeted",
                        owner_id,
                        s,
                        None,
                    );
                }
            }

            for &owner_id in &room.op_ids {
                for s in active_skills_of_kind(&ops[owner_id], "dorm_meta") {
                    if !condition_met(catalog, s, world, ops, owner_id, op_id, room) {
                        continue;
                    }
                    let Some(boost_provider) = &s.boost_provider else {
                        continue;
                    };
                    if !room
                        .op_ids
                        .iter()
                        .any(|&oid| &ops[oid].name == boost_provider && ops[oid].mood > EPS)
                    {
                        continue;
                    }
                    let Some(amount) = scaled_value(catalog, s, world, ops, room, op_id, vars)
                    else {
                        continue;
                    };
                    if amount <= EPS {
                        continue;
                    }
                    let extra: Vec<RawEntry> = entries
                        .iter()
                        .filter(|e| {
                            e.side == MoodRateSide::Recover
                                && e.owner.as_deref() == Some(boost_provider.as_str())
                                && s.boost_group.as_deref().is_none_or(|bg| bg == e.group)
                        })
                        .map(|e| RawEntry {
                            value: amount,
                            ..e.clone()
                        })
                        .collect();
                    entries.extend(extra);
                }
            }

            if let Some(pool_skill) = pool {
                let recipients: Vec<usize> = room
                    .op_ids
                    .iter()
                    .copied()
                    .filter(|&oid| ops[oid].mood < 24.0 - EPS)
                    .collect();
                if !recipients.is_empty() && recipients.contains(&op_id) {
                    push_entry(
                        &mut entries,
                        MoodRateSide::Recover,
                        "dorm_pool",
                        pool_skill.value / (recipients.len() as f64),
                        None,
                        Some(pool_skill),
                        None,
                    );
                }
            }
        }
    }

    let consume = aggregate_side(&mut entries, MoodRateSide::Consume).max(0.0);
    let recover = aggregate_side(&mut entries, MoodRateSide::Recover);
    let net = clean_zero(consume - recover);
    let items = entries
        .into_iter()
        .map(|e| MoodRateItem {
            rule_id: e.skill.clone().unwrap_or_else(|| e.group.clone()),
            side: e.side,
            label: e.label,
            delta: e.value,
            scope: e.group,
            owner: e.owner,
            skill: e.skill,
            applied: e.applied,
        })
        .collect();

    MoodOperatorRateLedger {
        consume: clean_zero(consume),
        recover: clean_zero(recover),
        net,
        items,
    }
}

fn aggregate_side(entries: &mut [RawEntry], side: MoodRateSide) -> f64 {
    // Group by (aggregation_name, provider_key), keeping insertion order for deterministic ties.
    let mut groups: HashMap<String, Vec<(String, f64)>> = HashMap::new();
    for e in entries.iter().filter(|e| e.side == side && e.applied) {
        let Some(agg) = &e.aggregation else {
            continue;
        };
        let key = entry_agg_key(e, agg);
        let list = groups.entry(agg.clone()).or_default();
        if let Some(existing) = list.iter_mut().find(|(k, _)| k == &key) {
            existing.1 += e.value;
        } else {
            list.push((key, e.value));
        }
    }

    let winners: HashMap<String, (String, f64)> = groups
        .into_iter()
        .map(|(agg, list)| {
            let mut best = list[0].clone();
            for (k, v) in list.into_iter().skip(1) {
                if v > best.1 + EPS {
                    best = (k, v);
                }
            }
            (agg, best)
        })
        .collect();

    let mut sum = 0.0;
    for e in entries.iter_mut().filter(|e| e.side == side && e.applied) {
        let Some(agg) = &e.aggregation else {
            sum += e.value;
            continue;
        };
        let key = entry_agg_key(e, agg);
        let winner_key = winners.get(agg).map(|(k, _)| k.as_str()).unwrap_or("");
        e.applied = key == winner_key;
    }

    for (agg, (_, val)) in winners {
        if agg.starts_with("owner:") {
            sum += val.max(0.0);
        } else {
            sum += val;
        }
    }
    sum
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

fn clean_zero(v: f64) -> f64 {
    if v.abs() < 1e-14 {
        0.0
    } else {
        v
    }
}
