//! Mood simulation rule catalog, variable producers, condition evaluator, and rate ledger.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::contracts::{MoodOperatorRateLedger, MoodRateItem, MoodRateSide};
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
    pub(crate) fn from_core(core: &SolverCoreData) -> Result<(Self, Option<String>)> {
        if let Some(sim) = &core.mood_model.simulation_catalog {
            if sim.known_operators.is_empty() || sim.skills.is_empty() {
                return Err(Error::msg(
                    "mood_model.simulation_catalog must not be empty when provided",
                ));
            }
            return Ok((
                Self {
                    known_operators: sim.known_operators.iter().cloned().collect(),
                    factions: sim.factions.clone(),
                    spread: sim.spread.iter().cloned().collect(),
                    producers: sim.producers.clone(),
                    skills: sim.skills.clone(),
                    operators: sim.operators.clone(),
                    equips: sim.equips.clone(),
                },
                None,
            ));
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

        let registry = SupportRegistry::load_default_shared()?;
        for entry in &registry.entries {
            known_operators.insert(entry.operator.clone());
        }

        let mut covered_work_skills: HashSet<(String, String, String)> = HashSet::new();

        // Map `operator_mood_skills` from `mood_model.json`.
        // Group by `(name, facility, slot, scope, sign_family)` so coexisting skills with
        // different `scope` (e.g. 巫恋 E0 `self` vs E2 `room`) or opposite sign/family
        // (e.g. 石棉 `+0.25` vs `-0.25`) do not overwrite each other.
        let mut mood_by_op_family: HashMap<
            (&str, &str, u8, &str, i8),
            Vec<&crate::mood::OperatorMoodSkill>,
        > = HashMap::new();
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
                let mut unlock_elite = s.elite;
                if unlock_elite == 0 {
                    let inst_fac = mm_facility_to_inst(&s.facility);
                    let t0_opt = instances.get(op_name, PromotionTier::Tier0);
                    let tu_opt = instances.get(op_name, PromotionTier::TierUp);
                    let t0_missing = t0_opt.is_none_or(|i| !i.facilities.contains_key(inst_fac));
                    let tu_has = tu_opt.is_some_and(|i| i.facilities.contains_key(inst_fac));
                    if t0_missing && tu_has {
                        unlock_elite = 1;
                    }
                }
                equips.entry(op_name.to_string()).or_default().insert(
                    sid.clone(),
                    MoodSimEquip {
                        unlock_elite,
                        unlock_level: 1,
                        replaces: prev_id.take(),
                    },
                );
                prev_id = Some(sid);
            }
        }

        // Supplement support-facility mood effects (`office` / `meeting`) from `SupportRegistry`
        // when not already covered by `operator_mood_skills`.
        let mut support_by_slot: HashMap<
            (&str, &str, u8),
            Vec<&crate::support_facility::SupportSkillEntry>,
        > = HashMap::new();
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
                let mut unlock_elite = d.elite;
                let mut unlock_level = 1u32;
                if unlock_elite == 0 {
                    let t0_opt = instances.get(op_name, PromotionTier::Tier0);
                    let tu_opt = instances.get(op_name, PromotionTier::TierUp);
                    let t0_missing = t0_opt.is_none_or(|i| !i.facilities.contains_key("dorm"));
                    let tu_has = tu_opt.is_some_and(|i| i.facilities.contains_key("dorm"));
                    if t0_missing && tu_has {
                        let is_platform =
                            tu_opt.is_some_and(|i| i.tags.iter().any(|t| t == "cc.g.platform"));
                        if is_platform {
                            unlock_level = 30;
                        } else {
                            unlock_elite = 1;
                        }
                    }
                }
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
                            unlock_elite,
                            unlock_level: 1,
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
        let mut seen_producers: HashSet<(String, String)> = HashSet::new();
        for (key, _) in instances.iter() {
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
                for (fac_key, binding) in &inst.facilities {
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
                                let special_elite = matching_base_sid
                                    .as_deref()
                                    .and_then(|base_sid| {
                                        equips
                                            .get(op_name)
                                            .and_then(|m| m.get(base_sid))
                                            .map(|e| e.unlock_elite)
                                    })
                                    .or_else(|| {
                                        model
                                            .dorm_recovery_skills
                                            .iter()
                                            .find(|d| d.name == op_name && d.skill == special.name)
                                            .map(|d| d.elite)
                                    })
                                    .unwrap_or(tier_idx);
                                if !skills.contains_key(&sid) {
                                    skills.insert(sid.clone(), special);
                                    operators
                                        .entry(op_name.to_string())
                                        .or_default()
                                        .push(sid.clone());
                                    equips.entry(op_name.to_string()).or_default().insert(
                                        sid.clone(),
                                        MoodSimEquip {
                                            unlock_elite: special_elite,
                                            unlock_level: 1,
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
                                        Some(Condition::ActiveRecipe { .. }) | None => {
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
                                        equips.entry(op_name.to_string()).or_default().insert(
                                            sid.clone(),
                                            MoodSimEquip {
                                                unlock_elite: tier_idx,
                                                unlock_level: 1,
                                                replaces,
                                            },
                                        );
                                    }
                                    prev_st_by_family.insert(fam_key, sid.clone());
                                    if tier_idx == 0 {
                                        prev_t0_st_by_stem.insert(stem_key, sid);
                                    }
                                }
                                Action::MoodDrainPerStateStep {
                                    key: state_key,
                                    step_size,
                                    delta_per_step,
                                    scope,
                                } => {
                                    if !is_new_buff {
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
                                        equips.entry(op_name.to_string()).or_default().insert(
                                            sid.clone(),
                                            MoodSimEquip {
                                                unlock_elite: tier_idx,
                                                unlock_level: 1,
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
                                    if !seen_producers
                                        .insert((buff_id.clone(), op_name.to_string()))
                                    {
                                        continue;
                                    }
                                    let (prod_value, count) = if buff_id == "dorm_bd_num[000]" {
                                        (1.0, "dorm_operator")
                                    } else {
                                        let c = match atom.selector.as_ref() {
                                            Some(crate::types::Selector::DormOccupantCount) => {
                                                "dorm_operator"
                                            }
                                            Some(crate::types::Selector::FacilityLevel) => {
                                                "dorm_level"
                                            }
                                            _ => "flat",
                                        };
                                        (*amount, c)
                                    };
                                    producers.push(MoodSimProducer {
                                        id: buff_id.clone(),
                                        var_name: state_key_to_sim_var(state_key).to_string(),
                                        value: prod_value,
                                        count: count.to_string(),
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

        Ok(Self {
            known_operators,
            factions,
            spread,
            producers,
            skills,
            operators,
            equips,
        })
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
            let mut s2 = make_sim_skill("潮汐守望", "dorm_self", 0.5);
            s2.condition = Some(MoodSimCondition {
                name: "_cond_no_abyssal_outside_dorm".to_string(),
                args: Vec::new(),
            });
            let mut s3 = make_sim_skill("潮汐守望", "dorm_self", 0.5);
            s3.condition = Some(MoodSimCondition {
                name: "_cond_dorm_abyssals_full_mood".to_string(),
                args: Vec::new(),
            });
            vec![s1, s2, s3]
        }
        "control_mp_bd_cost_expand[000]" => {
            let mut s = make_sim_skill("孤光共照", "cc_recover", 0.05);
            s.facility_types = vec!["power", "manufacturing", "trading", "office", "reception"]
                .into_iter()
                .map(str::to_string)
                .collect();
            s.var_name = Some("人间烟火".to_string());
            s.var_per = Some(20.0);
            vec![s]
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
            vec![s]
        }
        "control_dorm_rec2[000]" => {
            let mut s = make_sim_skill("羁绊相生", "cc_recover", 0.1);
            s.facility_types = vec!["dormitory".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_with_cc_xiangzi".to_string(),
                args: Vec::new(),
            });
            vec![s]
        }
        "control_dorm_rec_tag[001]" => {
            let mut s = make_sim_skill("无言的慈爱", "cc_recover", 0.1);
            s.facility_types = vec!["dormitory".to_string()];
            s.count_faction = Some("精英干员".to_string());
            vec![s]
        }
        "control_mp_bd&trade[000]" => {
            let mut s = make_sim_skill("演技的怪物", "self_consume", 0.01);
            s.facility_types = vec!["control_center".to_string()];
            s.var_name = Some("热情值".to_string());
            s.var_per = Some(8.0);
            vec![s]
        }
        "control_mp_cost&bd3[000]" => {
            let mut s = make_sim_skill("生活的重压", "self_consume", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            s.var_name = Some("热情值".to_string());
            s.var_min = Some(40.0);
            vec![s]
        }
        "dorm_rec_all&group[000]" => vec![make_sim_skill("调众口", "dorm_group", 0.06)],
        "dorm_rec_all&profession[000]" => vec![make_sim_skill("火山温泉浴", "dorm_group", 0.06)],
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
        "control_mp_cost&bd3[010]" => {
            let mut s = make_sim_skill("成效优先", "self_consume", 0.05);
            s.facility_types = vec!["control_center".to_string()];
            s.condition = Some(MoodSimCondition {
                name: "_cond_with_cc_operator".to_string(),
                args: vec![MoodSimCondArg::Text("丰川祥子".to_string())],
            });
            vec![s]
        }
        _ => Vec::new(),
    }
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
    raw.replace(['“', '”'], "\"")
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
        // Exclusive recovery (e.g. 菲亚梅塔·自律) applies even at mood == 0.0 and never
        // falls back to base dormitory recovery.
        let exclusive = op
            .skills
            .iter()
            .filter(|s| s.kind == "dorm_self" && s.exclusive)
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
