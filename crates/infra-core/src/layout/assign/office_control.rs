//! Paper candidates only. Production/shift owners commit the surviving identities.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::control::{
    project_office_inputs as projection, solve_control, ControlEffectKey, ControlOperator,
    ControlRoomInput,
};
use crate::error::Result;
use crate::layout::{
    AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext,
    RoomBlueprint, SlotFill,
};
use crate::mood::default_mood_model;
use crate::operbox::OperBox;
use crate::pool::ControlPool;
use crate::skill_table::SkillTable;
use crate::support_facility::{
    SupportEffect, SupportFacility, SupportOperator, SupportRegistry, SupportRoomInput,
};

// A bounded selection policy, not a list of the operators whose skills may settle.
const CONTRIBUTORS: &[&str] = &[
    "琴柳",
    "焰狐龙梓兰",
    "八幡海铃",
    "灰烬",
    "霜华",
    "战车",
    "闪击",
    "阿米娅",
    "明椒",
    "诗怀雅",
    "凯尔希",
    "Mon3tr",
    "凛御银灰",
];
const TRADERS: [&str; 2] = ["伺夜", "贝洛内"];
fn system_office(plan: &AssignmentPlan, name: &str) -> bool {
    plan.activated.iter().any(|system| {
        matches!((system.system_id.as_str(), name), ("rosemary_perception", "絮雨") | ("human_fireworks_pure", "桑葚"))
            && system.slots.iter().any(|s|matches!(s,SlotFill::Fixed{operator,facility:FacilityKind::Office,..} if operator==name))
    })
}
pub(crate) fn required_saileach(plan: &AssignmentPlan) -> bool {
    plan.anchors.iter().any(|a| a.facility==FacilityKind::ControlCenter && a.operator=="琴柳")
        || plan.activated.iter().flat_map(|s| &s.slots).any(|s|matches!(s,SlotFill::Fixed{operator,facility:FacilityKind::ControlCenter,..} if operator=="琴柳"))
        || plan.control_candidate_requirements.iter().any(|g| g.min_count>0 && g.candidates.as_slice()==["琴柳"])
}
pub(crate) fn allows_saileach(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
) -> bool {
    a.rooms_of_kind(bp, FacilityKind::Office)
        .flat_map(|r| &r.operators)
        .any(|op| system_office(plan, &op.name))
}
/// Apply once to every ordinary control candidate pool, including a layout with no office.
pub(crate) fn control_exclusions(
    bp: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
) -> HashSet<String> {
    let mut exclusions = plan
        .control_exclusions
        .iter()
        .cloned()
        .collect::<HashSet<_>>();
    if !required_saileach(plan) && !allows_saileach(bp, assignment, plan) {
        exclusions.insert("琴柳".into());
    }
    exclusions
}
pub(crate) fn office_roster(operbox: &OperBox, plan: &AssignmentPlan) -> Vec<AssignedOperator> {
    let blocked = plan
        .excluded_operators
        .iter()
        .chain(plan.rotation_reserves.iter().flat_map(|r| &r.operators))
        .cloned()
        .collect();
    crate::office::eligible_candidates(operbox, &blocked)
}

fn speed(
    op: &AssignedOperator,
    room: &RoomBlueprint,
    layout: &LayoutContext,
    mood: f64,
    hours: f64,
    registry: &SupportRegistry,
) -> Result<f64> {
    Ok(crate::office::evaluate_office(
        &SupportRoomInput {
            facility: SupportFacility::Office,
            operators: vec![SupportOperator {
                name: op.name.clone(),
                elite: op.elite,
                level: op.level,
                rarity: op.rarity,
                mood,
            }],
            capacity: room.operator_capacity(),
            extra_recruit_slots: room.level.saturating_sub(1),
            elapsed_hours: hours,
            external_speed_bonus_pct: 0.,
            layout: layout.clone(),
        },
        registry,
    )?
    .skill_speed_bonus_pct)
}

pub(crate) type List = BTreeMap<Vec<String>, BTreeSet<String>>;
pub(crate) struct Offer {
    pub assignment: BaseAssignment,
    pub used: HashSet<String>,
    offices: BTreeSet<String>,
}
#[derive(Default)]
pub(crate) struct OfficeSettlement {
    pub speed: f64,
    lost: BTreeSet<String>,
}
pub(crate) type ProductionKey = [i64; 4];
#[derive(Default)]
struct Bin {
    best: Option<[i64; 4]>,
    members: Vec<(usize, usize)>,
    bonus: i64,
}
fn units(v: f64) -> i64 {
    (v * 1000.).round() as i64
}
fn named(n: &str) -> usize {
    TRADERS.iter().position(|t| *t == n).map_or(0, |i| 1 << i)
}

struct Scenario {
    need: usize,
    counts: Vec<u8>,
}
fn scenarios(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    bx: &OperBox,
    used: &HashSet<String>,
    fixed_trade: bool,
) -> Vec<Scenario> {
    let rooms = bp.rooms_of(FacilityKind::TradePost);
    let mut choices = [vec![None], vec![None]];
    for (i, name) in TRADERS.iter().enumerate() {
        if let Some(r) = rooms
            .iter()
            .position(|r| a.operators_in(&r.id).iter().any(|o| o.name == *name))
        {
            choices[i] = vec![Some(r)];
        } else if !fixed_trade
            && !used.contains(*name)
            && bx.owns(name)
            && bx.admits_facility(name, FacilityKind::TradePost)
        {
            choices[i].extend((0..rooms.len()).map(Some));
        }
    }
    let mut out = Vec::new();
    for &x in &choices[0] {
        for &y in &choices[1] {
            let mut counts = vec![0; rooms.len()];
            let mut new = vec![0; rooms.len()];
            let mut need = 0;
            for (i, r) in [x, y].into_iter().enumerate() {
                if let Some(r) = r {
                    counts[r] += 1;
                    if !a
                        .operators_in(&rooms[r].id)
                        .iter()
                        .any(|o| o.name == TRADERS[i])
                    {
                        new[r] += 1;
                        need |= 1 << i;
                    }
                }
            }
            if rooms
                .iter()
                .enumerate()
                .all(|(i, r)| a.operators_in(&r.id).len() + new[i] <= r.operator_capacity())
            {
                out.push(Scenario { need, counts });
            }
        }
    }
    out
}

/// Enumerate optional contributors including the empty subset. Identity ties
/// survive until real occupancy/shift admission is known; no top-K cutoff.
#[allow(clippy::too_many_arguments)]
fn paper(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    mood: f64,
    hours: f64,
    office_pool: &[AssignedOperator],
    used: &HashSet<String>,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    fixed_trade: bool,
) -> Result<List> {
    let office_room = bp.rooms_of(FacilityKind::Office).into_iter().next();
    let locked = office_room.and_then(|r| a.operators_in(&r.id).first());
    let core: HashSet<_> = a
        .control_operators()
        .into_iter()
        .map(|o| o.name)
        .chain(required.iter().cloned())
        .collect();
    let Some(mut base_ops) = core
        .iter()
        .map(|n| pool.entry(n).map(|e| e.to_control_operator()))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(List::new());
    };
    base_ops.sort_by(|a, b| a.name.cmp(&b.name));
    let capacity = bp
        .rooms_of(FacilityKind::ControlCenter)
        .first()
        .map_or(0, |r| r.operator_capacity());
    if core.len() > capacity {
        return Ok(List::new());
    }
    let office: Vec<Option<&AssignedOperator>> = if let Some(op) = locked {
        vec![Some(op)]
    } else {
        let mut os: Vec<_> = office_pool
            .iter()
            .filter(|o| office_room.is_some() && !used.contains(&o.name) && !core.contains(&o.name))
            .map(Some)
            .collect();
        if os.is_empty() {
            os.push(None)
        }
        os
    };
    let registry = SupportRegistry::load_default_shared()?;
    let model = default_mood_model()?;
    let variable: HashSet<_> = registry
        .entries
        .iter()
        .filter(|e| {
            e.facility == SupportFacility::Office
                && e.effects.iter().any(|ef| {
                    matches!(
                        ef,
                        SupportEffect::SpeedPerState { .. }
                            | SupportEffect::SpeedIfOperatorInControl { .. }
                    )
                })
        })
        .map(|e| e.operator.as_str())
        .collect();
    let base_speed = office
        .iter()
        .map(|op| match (op, office_room) {
            (Some(op), Some(r)) if !variable.contains(op.name.as_str()) => {
                speed(op, r, layout, mood, hours, &registry).map(Some)
            }
            (None, _) => Ok(Some(0.)),
            _ => Ok(None),
        })
        .collect::<Result<Vec<_>>>()?;
    let source = locked.is_some_and(|o| system_office(plan, &o.name));
    let extra: Vec<_> = CONTRIBUTORS
        .iter()
        .filter(|&&n| {
            !core.contains(n)
                && !excluded.contains(n)
                && !used.contains(n)
                && (n != "琴柳" || source)
        })
        .filter_map(|n| pool.entry(n))
        .filter(|e| !e.buff_ids.is_empty() || e.tags.iter().any(|t| t == "cc.g.rainbow"))
        .map(|e| e.to_control_operator())
        .collect();
    // A faster option at a higher seat cost cannot eliminate a cheaper one
    // before control has filled the remaining seats. Keep both for settlement.
    let mut bins = (0..8 * (capacity - core.len() + 1))
        .map(|_| Bin::default())
        .collect::<Vec<_>>();
    for mask in 0usize..(1 << extra.len()) {
        let seats = mask.count_ones() as usize;
        if core.len() + seats > capacity {
            continue;
        }
        let mut ops = base_ops.clone();
        ops.extend(
            extra
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, o)| o.clone()),
        );
        if model.control_global_recovery_has_conflict(
            &ops.iter()
                .map(|o| (o.name.clone(), o.elite))
                .collect::<Vec<_>>(),
        ) {
            continue;
        }
        let projected = projection(layout, &ops, mood, table);
        let mut input = ControlRoomInput {
            operators: ops,
            layout: layout.clone(),
            mood,
        };
        input.layout.control_office_hire_spd_pct = 0.;
        let mut scored = HashMap::new();
        for (oi, &o) in office.iter().enumerate() {
            if o.is_some_and(|o| input.operators.iter().any(|c| c.name == o.name)) {
                continue;
            }
            let own = match base_speed[oi] {
                Some(v) => v,
                None => speed(
                    o.unwrap(),
                    office_room.unwrap(),
                    &projected,
                    mood,
                    hours,
                    &registry,
                )?,
            };
            let (legal, trade, manu, contact, bonus) =
                *scored.entry(own.to_bits()).or_insert_with(|| {
                    input.layout.office_hire_spd_pct = own;
                    let r = solve_control(&input, table);
                    let l = &r.effect_ledger;
                    let bonus = r
                        .inject
                        .trade_tagged()
                        .iter()
                        .filter(|r| r.family == "trade_siracusa_scaling")
                        .map(|r| units(r.value_per_operator))
                        .max()
                        .unwrap_or(0);
                    (
                        !l.has_conflicting_effect_sources()
                            && (core.contains("琴柳")
                                || !input.operators.iter().any(|o| o.name == "琴柳")
                                || l.value(ControlEffectKey::OFFICE_CONDITIONAL_HIRE_SPEED) > 0.),
                        units(l.value(ControlEffectKey::TRADE_GLOBAL_EFFICIENCY)),
                        units(l.value(ControlEffectKey::MANUFACTURE_GLOBAL_PRODUCTIVITY)),
                        units(5. + own + r.office_hire_spd_pct),
                        bonus,
                    )
                });
            if !legal {
                continue;
            }
            let identities = 3
                & !o.map_or(0, |o| named(&o.name))
                & !input.operators.iter().fold(0, |m, o| m | named(&o.name));
            let b = &mut bins[8 * seats + identities + 4 * usize::from(bonus > 0)];
            let key = [trade, manu, contact, -(seats as i64)];
            if b.best.is_none_or(|old| key > old) {
                b.best = Some(key);
                b.bonus = bonus;
                b.members.clear()
            }
            if b.best == Some(key) {
                b.members.push((mask, oi))
            }
        }
    }
    let tagged = bins.iter().any(|b| b.best.is_some() && b.bonus > 0);
    let mut keep = BTreeSet::new();
    for scenario in scenarios(bp, a, bx, used, fixed_trade || !tagged) {
        let valid: Vec<_> = bins
            .iter()
            .enumerate()
            .filter(|(i, b)| b.best.is_some() && i & scenario.need == scenario.need)
            .collect();
        for &(i, b) in &valid {
            let k = b.best.unwrap();
            let dominated = valid.iter().any(|(_, z)| {
                let v = z.best.unwrap();
                let delta = |n: u8| v[0] - k[0] + i64::from(n) * (z.bonus - b.bonus);
                v[3] >= k[3]
                    && scenario.counts.iter().all(|&n| delta(n) >= 0)
                    && (scenario.counts.iter().any(|&n| delta(n) > 0) || v[1..] > k[1..])
            });
            if !dominated {
                keep.insert(i);
            }
        }
    }
    let mut list = List::new();
    for i in keep {
        for &(mask, oi) in &bins[i].members {
            let names = extra
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, o)| o.name.clone())
                .collect();
            let winners = list.entry(names).or_default();
            if let Some(op) = office[oi] {
                winners.insert(op.name.clone());
            }
        }
    }
    Ok(list)
}

/// Complete individual paper prefixes with the normal control policy. Exclude
/// an office identity only if that completion actually tried to take it.
#[allow(clippy::too_many_arguments)]
fn completions(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    offices: &[AssignedOperator],
    used: &HashSet<String>,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
) -> Result<Vec<Offer>> {
    let lists = paper(
        bp,
        a,
        plan,
        bx,
        pool,
        table,
        layout,
        options.mood,
        options.shift_hours,
        offices,
        used,
        required,
        excluded,
        fixed_trade,
    )?;
    let mut seen = BTreeMap::<Vec<String>, usize>::new();
    let mut out: Vec<Offer> = Vec::new();
    for (add, office) in lists
        .into_iter()
        .chain(std::iter::once((vec![], BTreeSet::new())))
    {
        let mut need = required.clone();
        need.extend(add);
        let mut reject = excluded.clone();
        // Unselected office specialists must not re-enter as ordinary filler:
        // they would invalidate the very effect ledger the paper step compared.
        if !office.is_empty() {
            for &n in &["琴柳", "焰狐龙梓兰", "八幡海铃", "灰烬"] {
                if !need.contains(n) && !a.control_operators().iter().any(|o| o.name == n) {
                    reject.insert(n.into());
                }
            }
        }
        let mut omit: Vec<Option<String>> = vec![None];
        while let Some(skip) = omit.pop() {
            let mut trial = a.clone();
            let mut occupied = used.clone();
            let mut e = reject.clone();
            if let Some(n) = &skip {
                e.insert(n.clone());
            }
            if !super::control_fill::assign_control_matching_dynamic_set_with_saileach(
                &mut trial,
                pool,
                table,
                layout,
                options,
                groups,
                &need,
                &e,
                &HashSet::new(),
                None,
                false,
                None,
                &mut occupied,
            )? {
                continue;
            }
            let mut ids = trial
                .control_operators()
                .into_iter()
                .map(|o| o.name)
                .collect::<Vec<_>>();
            ids.sort();
            if skip.is_none() {
                omit.extend(
                    ids.iter()
                        .filter(|n| office.contains(*n) && !need.contains(*n))
                        .cloned()
                        .map(Some),
                );
            }
            if office.is_empty() || office.iter().any(|n| !ids.contains(n)) {
                if let Some(&index) = seen.get(&ids) {
                    out[index].offices.extend(office.iter().cloned());
                } else {
                    seen.insert(ids, out.len());
                    out.push(Offer {
                        assignment: trial,
                        used: occupied,
                        offices: office.clone(),
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Only unavailable paper winners trigger another search. The exclusion set is local to
/// this paper branch and grows strictly on retry; no physical job is reserved by it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn choose<T>(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    offices: &[AssignedOperator],
    used: &HashSet<String>,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
    mut settle: impl FnMut(
        BaseAssignment,
        HashSet<String>,
        &BTreeSet<String>,
    ) -> Result<Option<(ProductionKey, T, OfficeSettlement)>>,
) -> Result<Option<(ProductionKey, T)>> {
    let mut best = None;
    let mut tried = BTreeSet::new();
    let mut pending = vec![BTreeSet::<String>::new()];
    while let Some(skip) = pending.pop() {
        if !tried.insert(skip.clone()) {
            continue;
        }
        let available: Vec<_> = offices
            .iter()
            .filter(|o| !skip.contains(&o.name))
            .cloned()
            .collect();
        for offer in completions(
            bp,
            a,
            plan,
            bx,
            pool,
            table,
            layout,
            options,
            &available,
            used,
            required,
            excluded,
            groups,
            fixed_trade,
        )? {
            if let Some((key, value, result)) =
                settle(offer.assignment, offer.used, &offer.offices)?
            {
                if !result.lost.is_empty() {
                    let retry = skip.union(&result.lost).cloned().collect::<BTreeSet<_>>();
                    if retry.len() > skip.len() && !tried.contains(&retry) {
                        pending.push(retry);
                    }
                }
                if best.as_ref().is_none_or(|(old, _)| key > *old) {
                    best = Some((key, value));
                }
            }
        }
    }
    Ok(best)
}

pub(crate) fn final_office(
    bp: &BaseBlueprint,
    a: &mut BaseAssignment,
    pool: &[AssignedOperator],
    excluded: &HashSet<String>,
    nominated: &BTreeSet<String>,
    layout: &LayoutContext,
    instances: &crate::instances::OperatorInstances,
    table: &SkillTable,
    mood: f64,
    hours: f64,
    mut accepts: impl FnMut(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> bool,
) -> Result<OfficeSettlement> {
    let Some(room) = bp.rooms_of(FacilityKind::Office).into_iter().next() else {
        return Ok(OfficeSettlement::default());
    };
    let registry = SupportRegistry::load_default_shared()?;
    let ops = a
        .control_operators()
        .into_iter()
        .map(|o| ControlOperator {
            name: o.name.clone(),
            elite: o.elite,
            buff_ids: instances.resolve_control_buff_ids(&o.name, o.tier()),
            tags: instances.tags_for(&o.name, o.tier()),
        })
        .collect::<Vec<_>>();
    let projected = projection(layout, &ops, mood, table);
    let mut input = ControlRoomInput {
        operators: ops,
        layout: layout.clone(),
        mood,
    };
    input.layout.control_office_hire_spd_pct = 0.;
    let mut values = HashMap::new();
    let fixed = a.operators_in(&room.id).first();
    let occupied = a.occupied_operator_names();
    let mut ranked = Vec::new();
    for op in
        fixed.into_iter().chain(pool.iter().filter(|o| {
            fixed.is_none() && !occupied.contains(&o.name) && !excluded.contains(&o.name)
        }))
    {
        let own = speed(op, room, &projected, mood, hours, &registry)?;
        let pct = *values.entry(own.to_bits()).or_insert_with(|| {
            input.layout.office_hire_spd_pct = own;
            5. + own + solve_control(&input, table).office_hire_spd_pct
        });
        ranked.push((pct, op.clone()));
    }
    ranked.sort_by(|(s, a), (t, b)| t.total_cmp(s).then_with(|| a.name.cmp(&b.name)));
    if fixed.is_some() {
        return Ok(OfficeSettlement {
            speed: ranked.first().map_or(0., |r| r.0),
            ..Default::default()
        });
    }
    let mut selected = None;
    let mut witness = nominated.is_empty();
    for (score, op) in ranked {
        let nominee = nominated.contains(&op.name);
        if selected.is_some() && !nominee {
            continue;
        }
        let mut trial = a.clone();
        trial.set_room(room.id.clone(), vec![op.clone()]);
        if !accepts(&trial, room, &op) {
            continue;
        }
        witness |= nominee;
        if selected.is_none() {
            selected = Some((score, trial));
        }
        if witness {
            break;
        }
    }
    let speed = selected.map_or(0., |(score, trial)| {
        *a = trial;
        score
    });
    Ok(OfficeSettlement {
        speed,
        lost: if witness {
            BTreeSet::new()
        } else {
            nominated.clone()
        },
    })
}

/// Actual production, never the hypothetical receiver count. Existing room
/// owners settle the chosen roster, with its real order/unit-output changes.
pub(crate) fn actual_key(
    bp: &BaseBlueprint,
    a: &mut BaseAssignment,
    instances: &crate::instances::OperatorInstances,
    table: &SkillTable,
    options: &super::AssignBaseOptions,
    durin: u8,
    contact: f64,
) -> Result<[i64; 4]> {
    super::refresh_production_efficiency_snapshots(bp, a, instances, table, options, Some(durin))?;
    let mut lmd = 0.;
    let mut shards = 0.;
    let mut manu = crate::Efficiency::ZERO;
    for r in a.iter_rooms() {
        if let Some(e) = &r.efficiency {
            lmd += e.trade_output_per_day;
            shards += e.trade_originium_shards_per_day;
            manu += e.manufacture_total_efficiency;
        }
    }
    Ok([
        units(lmd),
        units(shards),
        units(manu.as_f64()),
        units(contact),
    ])
}
