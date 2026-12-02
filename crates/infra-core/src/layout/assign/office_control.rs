//! Paper candidates only. Production/shift owners commit the surviving identities.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::control::{
    project_office_inputs as projection, solve_control, ControlEffectKey, ControlRoomInput,
};
use crate::error::Result;
use crate::layout::{
    AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext,
    OccupancyState, RoomBlueprint, SeatOrigin, SlotFill,
};
use crate::mood::default_mood_model;
use crate::operbox::OperBox;
use crate::pool::ControlPool;
use crate::skill_table::SkillTable;
use crate::support_facility::{SupportEffect, SupportFacility, SupportOperator, SupportRegistry};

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
    let operators = [SupportOperator {
        name: op.name.clone(),
        elite: op.elite,
        level: op.level,
        rarity: op.rarity,
        mood,
    }];
    Ok(crate::office::evaluate_office_view(
        &crate::support_facility::SupportRoomView {
            facility: SupportFacility::Office,
            operators: &operators,
            capacity: room.operator_capacity(),
            extra_recruit_slots: room.level.saturating_sub(1),
            elapsed_hours: hours,
            external_speed_bonus_pct: 0.,
            layout,
        },
        registry,
    )?
    .skill_speed_bonus_pct)
}

pub(crate) type List = BTreeMap<Vec<String>, BTreeSet<String>>;
struct Offer {
    assignment: BaseAssignment,
    occupancy: OccupancyState,
    offices: BTreeSet<String>,
    seats: usize,
}
/// A nomination is not an assigned office or a reserved worker.
#[derive(Clone, Default)]
pub(crate) struct Nomination {
    pub operator: Option<AssignedOperator>,
    pub contact: i64,
}
impl Nomination {
    pub fn place(&self, bp: &BaseBlueprint, assignment: &mut BaseAssignment) {
        if let (Some(room), Some(op)) = (bp.rooms_of(FacilityKind::Office).first(), &self.operator)
        {
            if assignment.operators_in(&room.id).is_empty() {
                assignment.set_room(room.id.clone(), vec![op.clone()]);
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn place_with_occupancy(
        &self,
        bp: &BaseBlueprint,
        assignment: &mut BaseAssignment,
        occupancy: &mut OccupancyState,
    ) {
        if let (Some(room), Some(op)) = (bp.rooms_of(FacilityKind::Office).first(), &self.operator)
        {
            if assignment.operators_in(&room.id).is_empty()
                && !occupancy.is_blocked(&op.name, Some(FacilityKind::Office), false)
            {
                assignment.set_room(room.id.clone(), vec![op.clone()]);
                occupancy.mark_seat(
                    op.name.clone(),
                    room.id.clone(),
                    FacilityKind::Office,
                    SeatOrigin::PipelineFill,
                );
            }
        }
    }
}
pub(crate) struct Choice {
    pub assignment: BaseAssignment,
    #[allow(dead_code)]
    pub occupancy: OccupancyState,
    pub nomination: Nomination,
}

#[derive(Clone, Copy)]
struct PaperEffects {
    trade: i64,
    manufacture: i64,
    contact: i64,
    tagged: i64,
    legal: bool,
}
fn effects(
    input: &mut ControlRoomInput,
    own: f64,
    occupied_office: bool,
    pinned_saileach: bool,
    table: &SkillTable,
) -> PaperEffects {
    input.layout.office_hire_spd_pct = own;
    let r = solve_control(input, table);
    let ledger = &r.effect_ledger;
    PaperEffects {
        trade: units(ledger.value(ControlEffectKey::TRADE_GLOBAL_EFFICIENCY)),
        manufacture: units(ledger.value(ControlEffectKey::MANUFACTURE_GLOBAL_PRODUCTIVITY)),
        contact: if occupied_office {
            units(5. + own + r.office_hire_spd_pct)
        } else {
            0
        },
        tagged: r
            .inject
            .trade_tagged()
            .iter()
            .filter(|r| r.family == "trade_siracusa_scaling")
            .map(|r| units(r.value_per_operator))
            .max()
            .unwrap_or(0),
        legal: !ledger.has_conflicting_effect_sources()
            && (pinned_saileach
                || !input.operators.iter().any(|o| o.name == "琴柳")
                || ledger.value(ControlEffectKey::OFFICE_CONDITIONAL_HIRE_SPEED) > 0.),
    }
}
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
    plan: &AssignmentPlan,
    occupancy: &OccupancyState,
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
            && !occupancy.is_blocked(name, Some(FacilityKind::TradePost), false)
            && !plan.excluded_operators.iter().any(|n| n == name)
            && !plan
                .rotation_reserves
                .iter()
                .any(|r| r.operators.iter().any(|n| n == name))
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
    occupancy: &OccupancyState,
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
            .filter(|o| {
                office_room.is_some()
                    && !occupancy.is_blocked(&o.name, Some(FacilityKind::Office), false)
                    && !core.contains(&o.name)
            })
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
                && !occupancy.is_blocked(n, Some(FacilityKind::ControlCenter), false)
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
            let e = *scored.entry(own.to_bits()).or_insert_with(|| {
                effects(&mut input, own, o.is_some(), core.contains("琴柳"), table)
            });
            if !e.legal {
                continue;
            }
            let identities = 3
                & !o.map_or(0, |o| named(&o.name))
                & !input.operators.iter().fold(0, |m, o| m | named(&o.name));
            let b = &mut bins[8 * seats + identities + 4 * usize::from(e.tagged > 0)];
            let key = [e.trade, e.manufacture, e.contact, -(seats as i64)];
            if b.best.is_none_or(|old| key > old) {
                b.best = Some(key);
                b.bonus = e.tagged;
                b.members.clear()
            }
            if b.best == Some(key) {
                b.members.push((mask, oi))
            }
        }
    }
    let tagged = bins.iter().any(|b| b.best.is_some() && b.bonus > 0);
    let mut keep = BTreeSet::new();
    for scenario in scenarios(bp, a, bx, plan, occupancy, fixed_trade || !tagged) {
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
    occupancy: &OccupancyState,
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
        occupancy,
        required,
        excluded,
        fixed_trade,
    )?;
    let mut seen = BTreeMap::<_, usize>::new();
    let mut out: Vec<Offer> = Vec::new();
    for (add, office) in lists
        .into_iter()
        .chain(std::iter::once((vec![], BTreeSet::new())))
    {
        let seats = add.len();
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
            let mut occupied = occupancy.clone();
            let mut e = reject.clone();
            if let Some(n) = &skip {
                e.insert(n.clone());
            }
            if !super::control_fill::assign_control_matching_dynamic_set_with_saileach_occupancy(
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
                // An ordinary fill (no nominated office) and a paid prefix have
                // different eligibility and seat cost even if control is identical.
                let id = (ids, seats, office.is_empty());
                if let Some(&index) = seen.get(&id) {
                    out[index].offices.extend(office.iter().cloned());
                } else {
                    seen.insert(id, out.len());
                    out.push(Offer {
                        assignment: trial,
                        occupancy: occupied,
                        offices: office.clone(),
                        seats,
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Compare full control rosters using their effects on the known jobs, never by
/// searching or settling production rooms. Unknown named receivers only enlarge
/// the paper frontier; the caller's existing producer branches own real output.
#[allow(clippy::too_many_arguments)]
pub(crate) fn choose(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    instances: &crate::instances::OperatorInstances,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    offices: &[AssignedOperator],
    used: &HashSet<String>,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
    accepts: impl Fn(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> bool,
) -> Result<Option<Choice>> {
    let occupancy = OccupancyState::from_legacy_used(bp, a, used);
    choose_with_occupancy(
        bp,
        a,
        plan,
        bx,
        pool,
        instances,
        table,
        layout,
        options,
        offices,
        &occupancy,
        required,
        excluded,
        groups,
        fixed_trade,
        accepts,
    )
}

/// Compare full control rosters using their effects on the known jobs, never by
/// searching or settling production rooms. Unknown named receivers only enlarge
/// the paper frontier; the caller's existing producer branches own real output.
#[allow(clippy::too_many_arguments)]
pub(super) fn choose_with_occupancy(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    instances: &crate::instances::OperatorInstances,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    offices: &[AssignedOperator],
    occupancy: &OccupancyState,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
    accepts: impl Fn(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> bool,
) -> Result<Option<Choice>> {
    let mut stage = crate::profile::start_solver_stage("office_control", "paper_choice");
    let Some(room) = bp.rooms_of(FacilityKind::Office).into_iter().next() else {
        stage.finish();
        return Ok(None);
    };
    let fixed = a.operators_in(&room.id).first();
    let registry = SupportRegistry::load_default_shared()?;
    let pinned_saileach =
        a.control_operators().iter().any(|o| o.name == "琴柳") || required_saileach(plan);
    let mut best: Option<([i64; 4], Choice)> = None;
    let mut tried = BTreeSet::new();
    let mut pending = vec![BTreeSet::<String>::new()];
    while let Some(skip) = pending.pop() {
        if !tried.insert(skip.clone()) {
            continue;
        }
        let available: Vec<_> = offices
            .iter()
            .filter(|o| {
                !skip.contains(&o.name)
                    && !occupancy.is_blocked(&o.name, Some(FacilityKind::Office), false)
            })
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
            occupancy,
            required,
            excluded,
            groups,
            fixed_trade,
        )? {
            let ops: Vec<_> = offer
                .assignment
                .control_operators()
                .iter()
                .filter_map(|op| pool.entry(&op.name).map(|e| e.to_control_operator()))
                .collect();
            let projected = projection(layout, &ops, options.mood, table);
            let footprint =
                crate::search::project_control_inject(&projected, bp, &offer.assignment, instances);
            let trade = units(footprint.room_trade);
            let manu = units(footprint.room_manufacture);
            let mut input = ControlRoomInput {
                operators: ops,
                layout: layout.clone(),
                mood: options.mood,
            };
            input.layout.control_office_hire_spd_pct = 0.;
            let mut scores = HashMap::new();
            let mut ranked = Vec::new();
            let names = &offer.offices;
            for op in fixed.into_iter().chain(available.iter().filter(|op| {
                fixed.is_none()
                    && !offer
                        .occupancy
                        .is_blocked(&op.name, Some(FacilityKind::Office), false)
                    && (names.is_empty() || names.contains(&op.name))
            })) {
                let own = speed(
                    op,
                    room,
                    &projected,
                    options.mood,
                    options.shift_hours,
                    &registry,
                )?;
                let e = *scores
                    .entry(own.to_bits())
                    .or_insert_with(|| effects(&mut input, own, true, pinned_saileach, table));
                if e.legal {
                    ranked.push((e.contact, op));
                }
            }
            ranked.sort_by(|(s, a), (t, b)| t.cmp(s).then_with(|| a.name.cmp(&b.name)));
            let mut pick = None;
            let mut could_win = true;
            for (contact, op) in ranked {
                let key = [trade, manu, contact, -(offer.seats as i64)];
                if best.as_ref().is_some_and(|(old, _)| *old >= key) {
                    could_win = false;
                    break;
                }
                if fixed.is_none() {
                    let mut trial = offer.assignment.clone();
                    trial.set_room(room.id.clone(), vec![op.clone()]);
                    if !accepts(&trial, room, op) {
                        continue;
                    }
                }
                pick = Some((
                    key,
                    Nomination {
                        operator: Some(op.clone()),
                        contact,
                    },
                ));
                break;
            }
            if pick.is_none() && could_win && fixed.is_none() {
                if !names.is_empty() {
                    let retry: BTreeSet<_> = skip.union(names).cloned().collect();
                    if retry.len() > skip.len() && !tried.contains(&retry) {
                        pending.push(retry);
                    }
                } else if effects(&mut input, 0., false, pinned_saileach, table).legal {
                    pick = Some((
                        [trade, manu, 0, -(offer.seats as i64)],
                        Nomination::default(),
                    ));
                }
            }
            if let Some((key, nomination)) = pick {
                if best.as_ref().is_none_or(|(old, _)| key > *old) {
                    best = Some((
                        key,
                        Choice {
                            assignment: offer.assignment,
                            occupancy: offer.occupancy,
                            nomination,
                        },
                    ));
                }
            }
        }
    }
    stage.finish();
    Ok(best.map(|(_, choice)| choice))
}
