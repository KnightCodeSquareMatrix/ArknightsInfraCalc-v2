//! Paper candidates only. Production/shift owners commit the surviving identities.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::cancel::CancelToken;
use crate::control::{
    project_office_inputs as projection, solve_control, ControlEffectKey, ControlOperator,
    ControlRoomInput,
};
use crate::error::Result;
use crate::instances::OperatorInstances;
use crate::layout::deferred_support::has_perception_consumer;
use crate::layout::{
    AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, LayoutContext,
    OccupancyState, RoomBlueprint, SeatOrigin, SlotFill,
};
use crate::operbox::OperBox;
use crate::pool::ControlPool;
use crate::skill_table::SkillTable;
use crate::support_facility::{SupportEffect, SupportFacility, SupportOperator, SupportRegistry};
use crate::types::Action;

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
        matches!((system.system_id.as_str(), name), ("human_fireworks_pure", "桑葚"))
            && system.slots.iter().any(|s|matches!(s,SlotFill::Fixed{operator,facility:FacilityKind::Office,..} if operator==name))
    })
}
fn saileach_office_ok(
    plan: &AssignmentPlan,
    op: &AssignedOperator,
    prefer_perception_office: bool,
) -> bool {
    system_office(plan, &op.name) || (prefer_perception_office && is_e2_whisperain(op))
}

fn is_e2_whisperain(op: &AssignedOperator) -> bool {
    op.name == "絮雨" && op.elite >= 2
}

fn is_e2_whisperain_in_room(room: &RoomBlueprint, op: &AssignedOperator) -> bool {
    room.level >= 2 && is_e2_whisperain(op)
}

pub(super) fn has_e2_perception_pair(bp: &BaseBlueprint, assignment: &BaseAssignment) -> bool {
    assignment
        .rooms_of_kind(bp, FacilityKind::Factory)
        .any(|room| {
            room.operators
                .iter()
                .any(|op| op.name == "迷迭香" && op.elite >= 2)
        })
        && assignment
            .rooms_of_kind(bp, FacilityKind::TradePost)
            .any(|room| {
                room.operators
                    .iter()
                    .any(|op| op.name == "黑键" && op.elite >= 2)
            })
}

fn available_perception_office_operator(
    operbox: &OperBox,
    occupancy: &OccupancyState,
) -> Option<AssignedOperator> {
    let name = "絮雨";
    if !operbox.admits_facility(name, FacilityKind::Office)
        || occupancy.is_blocked(name, Some(FacilityKind::Office), false)
    {
        return None;
    }
    operbox
        .progress_of(name)
        .filter(|progress| progress.elite >= 2)
        .map(|progress| AssignedOperator::from_progress(name, progress))
}

pub(crate) fn required_saileach(plan: &AssignmentPlan) -> bool {
    plan.anchors.iter().any(|a| a.facility==FacilityKind::ControlCenter && a.operator=="琴柳")
        || plan.activated.iter().flat_map(|s| &s.slots).any(|s|matches!(s,SlotFill::Fixed{operator,facility:FacilityKind::ControlCenter,..} if operator=="琴柳"))
        || plan.control_candidate_requirements.iter().any(|g| g.min_count>0 && g.candidates.as_slice()==["琴柳"])
}
/// Optional 琴柳 needs a system office or E2 絮雨 with a staffed perception consumer.
pub(crate) fn saileach_office_is_legal(
    bp: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
    instances: &OperatorInstances,
    table: &SkillTable,
    pending_office: Option<(&Nomination, &OccupancyState)>,
) -> bool {
    if !assignment
        .control_operators()
        .iter()
        .any(|op| op.name == "琴柳")
        || required_saileach(plan)
    {
        return true;
    }
    let offices = bp.rooms_of(FacilityKind::Office);
    let mut staffed_whisperain = false;
    for room in &offices {
        for op in assignment.operators_in(&room.id) {
            if system_office(plan, &op.name) {
                return true;
            }
            staffed_whisperain |= is_e2_whisperain_in_room(room, op);
        }
    }

    let nominated_whisperain = pending_office.is_some_and(|(nomination, occupancy)| {
        nomination.operator.as_ref().is_some_and(|op| {
            !occupancy.is_blocked(&op.name, Some(FacilityKind::Office), false)
                && offices.first().is_some_and(|room| {
                    assignment.operators_in(&room.id).is_empty()
                        && is_e2_whisperain_in_room(room, op)
                })
        })
    });
    (staffed_whisperain || nominated_whisperain)
        && has_e2_perception_pair(bp, assignment)
        && has_perception_consumer(bp, assignment, instances, table)
}

pub(crate) fn allows_saileach(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> bool {
    let has_consumer =
        has_e2_perception_pair(bp, a) && has_perception_consumer(bp, a, instances, table);
    bp.rooms_of(FacilityKind::Office).into_iter().any(|room| {
        a.operators_in(&room.id).iter().any(|op| {
            system_office(plan, &op.name) || (has_consumer && is_e2_whisperain_in_room(room, op))
        })
    })
}
/// Apply once to every ordinary control candidate pool, including a layout with no office.
pub(crate) fn control_exclusions(
    bp: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> HashSet<String> {
    control_exclusions_with_office(
        plan,
        allows_saileach(bp, assignment, plan, instances, table),
    )
}

pub(super) fn peak_control_exclusions(
    bp: &BaseBlueprint,
    assignment: &BaseAssignment,
    plan: &AssignmentPlan,
    operbox: &OperBox,
    occupancy: &OccupancyState,
) -> HashSet<String> {
    let has_system_office = bp.rooms_of(FacilityKind::Office).into_iter().any(|room| {
        assignment
            .operators_in(&room.id)
            .iter()
            .any(|op| system_office(plan, &op.name))
    });
    let has_whisperain_office = plan.perception_deferred_eligible
        && bp.rooms_of(FacilityKind::Office).into_iter().any(|room| {
            let operators = assignment.operators_in(&room.id);
            room.level >= 2
                && (operators
                    .iter()
                    .any(|op| is_e2_whisperain_in_room(room, op))
                    || (operators.is_empty()
                        && available_perception_office_operator(operbox, occupancy).is_some()))
        });
    let office_ok = has_system_office || has_whisperain_office;
    control_exclusions_with_office(plan, office_ok)
}

fn control_exclusions_with_office(plan: &AssignmentPlan, office_ok: bool) -> HashSet<String> {
    let mut exclusions = plan
        .control_exclusions
        .iter()
        .cloned()
        .collect::<HashSet<_>>();
    if !required_saileach(plan) && !office_ok {
        exclusions.insert("琴柳".into());
    }
    if !plan.perception_deferred_eligible {
        for name in crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS {
            if !plan.has_anchor(name) {
                exclusions.insert((*name).into());
            }
        }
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
            .filter(|r| {
                matches!(
                    r.count_scope,
                    crate::global_resource::TradeTaggedCountScope::CurrentTradeRoom
                )
            })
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

fn perception_efficiency_gain(buff_ids: &[String], table: &SkillTable, perception: f64) -> f64 {
    let actions = || {
        buff_ids
            .iter()
            .filter_map(|id| table.get(id))
            .flat_map(|skill| skill.atoms.iter().map(|atom| &atom.action))
    };
    let mut ratios = HashMap::new();
    for action in actions() {
        if let Action::StateConvert { from, to, ratio } = action {
            if from == "Perception" {
                *ratios.entry(to.as_str()).or_insert(0.0) += ratio;
            }
        }
    }
    actions()
        .filter_map(|action| match action {
            Action::StateConsumeToEff {
                key,
                div,
                multiplier,
            } if *div > 0.0 => {
                let ratio = if key == "Perception" {
                    1.0
                } else {
                    *ratios.get(key.as_str())?
                };
                Some(perception * ratio / div * multiplier.unwrap_or(1.0))
            }
            _ => None,
        })
        .sum()
}

#[allow(clippy::too_many_arguments)]
fn perception_office_bonus(
    op: &AssignedOperator,
    room: &RoomBlueprint,
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    bx: &OperBox,
    plan: &AssignmentPlan,
    instances: &OperatorInstances,
    table: &SkillTable,
    fixed_trade: bool,
) -> (i64, i64) {
    if !plan.perception_deferred_eligible || !is_e2_whisperain_in_room(room, op) {
        return (0, 0);
    }
    let perception = f64::from(room.level - 1) * 10.0;
    let trade_gain = |op: &AssignedOperator| {
        let buffs = instances.resolve_trade_buff_ids(&op.name, op.tier());
        units(perception_efficiency_gain(&buffs, table, perception))
    };
    let manufacture_gain = |op: &AssignedOperator| {
        let buffs = instances.resolve_manufacture_buff_ids(&op.name, op.tier());
        units(perception_efficiency_gain(&buffs, table, perception))
    };
    if !fixed_trade {
        let trade = bx.progress_of("黑键").map_or(0, |progress| {
            trade_gain(&AssignedOperator::from_progress("黑键", progress))
        });
        let manufacture = bx.progress_of("迷迭香").map_or(0, |progress| {
            manufacture_gain(&AssignedOperator::from_progress("迷迭香", progress))
        });
        return (trade, manufacture);
    }

    let mut trade = 0;
    let mut manufacture = 0;
    for room in &bp.rooms {
        match room.kind {
            FacilityKind::TradePost => {
                trade += a.operators_in(&room.id).iter().map(trade_gain).sum::<i64>();
            }
            FacilityKind::Factory => {
                manufacture += a
                    .operators_in(&room.id)
                    .iter()
                    .map(manufacture_gain)
                    .sum::<i64>();
            }
            _ => {}
        }
    }
    (trade, manufacture)
}
fn named(n: &str) -> usize {
    TRADERS.iter().position(|t| *t == n).map_or(0, |i| 1 << i)
}

#[derive(Clone)]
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

struct PaperMaskEntry {
    seats: usize,
    names: Vec<String>,
    ops: Vec<ControlOperator>,
    projected: LayoutContext,
    input: ControlRoomInput,
    ops_named_mask: usize,
    scored_by_own_bits: HashMap<u64, PaperEffects>,
    office_effects: HashMap<usize, PaperEffects>,
    none_effects: Option<PaperEffects>,
}

struct PaperPrecomputed<'a> {
    core: HashSet<String>,
    capacity: usize,
    office_room: Option<&'a RoomBlueprint>,
    all_offices: Vec<&'a AssignedOperator>,
    paper_blanks: Vec<bool>,
    office_perception_bonus: Vec<(i64, i64)>,
    saileach_offices: BTreeSet<String>,
    base_speed: Vec<Option<f64>>,
    masks: Vec<PaperMaskEntry>,
    scenarios_fixed_trade: Vec<Scenario>,
    scenarios_tagged_candidate: Vec<Scenario>,
}

pub(super) struct PreparedOffices {
    candidates: Vec<AssignedOperator>,
    speeds: HashMap<String, f64>,
    paper_blanks: HashSet<String>,
    registry: std::sync::Arc<SupportRegistry>,
}

struct SharedOfficeCandidate<'a> {
    op: &'a AssignedOperator,
    paper_blank: bool,
    base_speed: Option<f64>,
    saileach_ok: bool,
    perception_bonus: (i64, i64),
}

pub(super) struct PaperSharedContext<'a> {
    office_room: &'a RoomBlueprint,
    locked: Option<&'a AssignedOperator>,
    capacity: usize,
    base_control_names: HashSet<String>,
    prefer_perception_office: bool,
    pinned_base_saileach: bool,
    effective_mood: f64,
    model: &'a crate::mood::MoodModel,
    registry: std::sync::Arc<SupportRegistry>,
    office_entries: Vec<SharedOfficeCandidate<'a>>,
    scenarios_fixed_trade: Vec<Scenario>,
    scenarios_tagged_candidate: Vec<Scenario>,
}

fn variable_speed(entry: &crate::support_facility::SupportSkillEntry) -> bool {
    entry.effects.iter().any(|effect| {
        matches!(
            effect,
            SupportEffect::SpeedPerState { .. } | SupportEffect::SpeedIfOperatorInControl { .. }
        )
    })
}

impl PreparedOffices {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn for_plan(
        bp: &BaseBlueprint,
        assignment: &BaseAssignment,
        plan: &AssignmentPlan,
        pool: &ControlPool,
        layout: &LayoutContext,
        options: &super::AssignBaseOptions,
        offices: &[AssignedOperator],
        occupancy: &OccupancyState,
    ) -> Result<Option<Self>> {
        let Some(room) = bp.rooms_of(FacilityKind::Office).into_iter().next() else {
            return Ok(None);
        };
        let registry = SupportRegistry::load_default_shared()?;
        let office_entries: Vec<_> = registry
            .entries
            .iter()
            .filter(|entry| entry.facility == SupportFacility::Office)
            .collect();
        let fixed = assignment.operators_in(&room.id).first();
        let control: HashSet<_> = assignment
            .control_operators()
            .into_iter()
            .map(|op| op.name)
            .collect();
        let mut candidates = Vec::new();
        let mut blanks = Vec::new();
        let mut paper_blanks = HashSet::new();
        for (index, op) in offices.iter().enumerate() {
            if fixed.is_some() || occupancy.is_blocked(&op.name, Some(FacilityKind::Office), false)
            {
                continue;
            }
            let constrained = plan.constraints.iter().any(|constraint| match constraint {
                crate::layout::orchestrate::SystemConstraint::ForbidSameRoom { a, b }
                | crate::layout::orchestrate::SystemConstraint::ForbidSameStation { a, b } => {
                    &op.name == a || &op.name == b
                }
                _ => false,
            });
            let control_entry = pool.entry(&op.name);
            if constrained
                || control.contains(&op.name)
                || CONTRIBUTORS.contains(&op.name.as_str())
                || matches!(op.name.as_str(), "桑葚" | "絮雨")
                || named(&op.name) != 0
                || office_entries.iter().any(|entry| entry.operator == op.name)
                || control_entry.is_some_and(|entry| !entry.buff_ids.is_empty())
            {
                candidates.push(index);
            } else if control_entry.is_some() {
                // Full control completion can still claim a skillless filler.
                // Fold its paper score only, then restore its individual identity.
                candidates.push(index);
                paper_blanks.insert(op.name.clone());
            } else {
                blanks.push(index);
            }
        }
        // This bucket has zero own speed and perception, no named effect, and
        // cannot enter control or fail plan admission in the single-seat office.
        // Retain the first paper member as well as the best final name(s).
        if let Some(&first) = blanks.first() {
            let capacity = bp
                .rooms_of(FacilityKind::ControlCenter)
                .first()
                .map_or(0, |control| control.operator_capacity());
            blanks.sort_by(|&a, &b| offices[a].name.cmp(&offices[b].name));
            candidates.extend(blanks.into_iter().take(capacity.max(1)));
            if capacity > 0 {
                candidates.push(first);
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        let candidates: Vec<_> = candidates.into_iter().map(|i| offices[i].clone()).collect();
        let mood = options.effective_mood()?;
        let mut speeds = HashMap::new();
        for op in fixed.into_iter().chain(&candidates) {
            options.cancel.check()?;
            if !control.contains(&op.name)
                && !office_entries
                    .iter()
                    .any(|entry| entry.operator == op.name && variable_speed(entry))
            {
                let own = if paper_blanks.contains(&op.name)
                    && options.shift_hours.is_finite()
                    && options.shift_hours > 0.
                {
                    0.
                } else {
                    speed(op, room, layout, mood, options.shift_hours, &registry)?
                };
                speeds.insert(op.name.clone(), own);
            }
        }
        Ok(Some(Self {
            candidates,
            speeds,
            paper_blanks,
            registry,
        }))
    }
}

impl<'a> PaperSharedContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn for_plan(
        bp: &'a BaseBlueprint,
        a: &'a BaseAssignment,
        plan: &AssignmentPlan,
        bx: &OperBox,
        instances: &OperatorInstances,
        table: &SkillTable,
        layout: &LayoutContext,
        options: &'a super::AssignBaseOptions,
        offices: &'a [AssignedOperator],
        occupancy: &OccupancyState,
        fixed_trade: bool,
        prepared: Option<&'a PreparedOffices>,
    ) -> Result<Option<Self>> {
        options.cancel.check()?;
        let Some(office_room) = bp.rooms_of(FacilityKind::Office).into_iter().next() else {
            return Ok(None);
        };
        let locked = a.operators_in(&office_room.id).first();
        let base_control_names: HashSet<_> =
            a.control_operators().into_iter().map(|o| o.name).collect();
        let capacity = bp
            .rooms_of(FacilityKind::ControlCenter)
            .first()
            .map_or(0, |r| r.operator_capacity());
        let prefer_perception_office = office_room.level >= 2
            && if fixed_trade {
                has_e2_perception_pair(bp, a) && has_perception_consumer(bp, a, instances, table)
            } else {
                plan.perception_deferred_eligible
            };
        let pinned_base_saileach = base_control_names.contains("琴柳") || required_saileach(plan);
        let effective_mood = options.effective_mood()?;
        let model = crate::mood::resolve_mood_model(options.mood_model.as_deref())?;
        let registry = match prepared {
            Some(prepared) => prepared.registry.clone(),
            None => SupportRegistry::load_default_shared()?,
        };
        let offices = prepared.map_or(offices, |prepared| prepared.candidates.as_slice());
        let variable: HashSet<_> = registry
            .entries
            .iter()
            .filter(|e| e.facility == SupportFacility::Office && variable_speed(e))
            .map(|e| e.operator.as_str())
            .collect();
        let base_offices: Vec<&AssignedOperator> = if let Some(op) = locked {
            vec![op]
        } else {
            offices
                .iter()
                .filter(|o| !occupancy.is_blocked(&o.name, Some(FacilityKind::Office), false))
                .collect()
        };
        let office_entries = base_offices
            .into_iter()
            .map(|op| {
                let paper_blank =
                    locked.is_none() && prepared.is_some_and(|p| p.paper_blanks.contains(&op.name));
                let base_speed = if prepared.is_some() {
                    prepared.and_then(|prepared| prepared.speeds.get(&op.name).copied())
                } else if !variable.contains(op.name.as_str()) {
                    Some(speed(
                        op,
                        office_room,
                        layout,
                        effective_mood,
                        options.shift_hours,
                        &registry,
                    )?)
                } else {
                    None
                };
                let saileach_ok = saileach_office_ok(plan, op, prefer_perception_office);
                let perception_bonus = perception_office_bonus(
                    op,
                    office_room,
                    bp,
                    a,
                    bx,
                    plan,
                    instances,
                    table,
                    fixed_trade,
                );
                Ok(SharedOfficeCandidate {
                    op,
                    paper_blank,
                    base_speed,
                    saileach_ok,
                    perception_bonus,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let scenarios_fixed_trade = scenarios(bp, a, bx, plan, occupancy, true);
        let scenarios_tagged_candidate = if fixed_trade {
            scenarios_fixed_trade.clone()
        } else {
            scenarios(bp, a, bx, plan, occupancy, false)
        };
        Ok(Some(Self {
            office_room,
            locked,
            capacity,
            base_control_names,
            prefer_perception_office,
            pinned_base_saileach,
            effective_mood,
            model,
            registry,
            office_entries,
            scenarios_fixed_trade,
            scenarios_tagged_candidate,
        }))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_paper_precomputed<'a>(
    shared: &PaperSharedContext<'a>,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    hours: f64,
    occupancy: &OccupancyState,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    cancel: &CancelToken,
) -> Result<Option<PaperPrecomputed<'a>>> {
    let _ = hours;
    let office_room = Some(shared.office_room);
    let locked = shared.locked;
    let mut core = shared.base_control_names.clone();
    core.extend(required.iter().cloned());
    let Some(mut base_ops) = core
        .iter()
        .map(|n| pool.entry(n).map(|e| e.to_control_operator()))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    base_ops.sort_by(|a, b| a.name.cmp(&b.name));
    let capacity = shared.capacity;
    if core.len() > capacity {
        return Ok(None);
    }
    let mut all_offices = Vec::new();
    let mut paper_blanks = Vec::new();
    let mut base_speed = Vec::new();
    let mut saileach_offices = BTreeSet::new();
    let mut office_perception_bonus = Vec::new();
    for entry in &shared.office_entries {
        if locked.is_none() && core.contains(&entry.op.name) {
            continue;
        }
        all_offices.push(entry.op);
        paper_blanks.push(entry.paper_blank);
        base_speed.push(entry.base_speed);
        if entry.saileach_ok {
            saileach_offices.insert(entry.op.name.clone());
        }
        office_perception_bonus.push(entry.perception_bonus);
    }
    let extra: Vec<_> = CONTRIBUTORS
        .iter()
        .filter(|&&n| {
            !core.contains(n)
                && !excluded.contains(n)
                && !occupancy.is_blocked(n, Some(FacilityKind::ControlCenter), false)
                && (n != "琴柳" || !saileach_offices.is_empty())
        })
        .filter_map(|n| pool.entry(n))
        .filter(|e| !e.buff_ids.is_empty() || e.tags.iter().any(|t| t == "cc.g.rainbow"))
        .map(|e| e.to_control_operator())
        .collect();
    let max_seats = (capacity - core.len()).min(extra.len());
    let limit = 1usize
        .checked_shl(extra.len() as u32)
        .expect("extra control contributors must fit in usize bitmask");
    let mut masks = Vec::new();
    let mut mask_count = 0usize;
    for seats in 0..=max_seats {
        let mut mask = if seats == 0 {
            0usize
        } else {
            (1usize << seats) - 1
        };
        loop {
            if (mask_count & 15) == 0 {
                cancel.check()?;
            }
            mask_count += 1;
            let mut ops = Vec::with_capacity(base_ops.len() + seats);
            ops.extend(base_ops.iter().cloned());
            let mut names = Vec::with_capacity(seats);
            for (i, o) in extra.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    ops.push(o.clone());
                    names.push(o.name.clone());
                }
            }
            let has_conflict = {
                let control_refs: smallvec::SmallVec<[(&str, u8); 5]> =
                    ops.iter().map(|o| (o.name.as_str(), o.elite)).collect();
                shared
                    .model
                    .control_global_recovery_has_conflict_refs(&control_refs)
            };
            if !has_conflict {
                let projected = projection(layout, &ops, shared.effective_mood, table);
                let ops_named_mask = ops.iter().fold(0, |m, o| m | named(&o.name));
                let mut input = ControlRoomInput {
                    operators: ops.clone(),
                    layout: layout.clone(),
                    mood: shared.effective_mood,
                };
                input.layout.control_office_hire_spd_pct = 0.;
                masks.push(PaperMaskEntry {
                    seats,
                    names,
                    ops,
                    projected,
                    input,
                    ops_named_mask,
                    scored_by_own_bits: HashMap::new(),
                    office_effects: HashMap::new(),
                    none_effects: None,
                });
            }
            if seats == 0 {
                break;
            }
            let c = mask & mask.wrapping_neg();
            let Some(r) = mask.checked_add(c) else {
                break;
            };
            if r >= limit {
                break;
            }
            mask = (((r ^ mask) >> 2) / c) | r;
        }
    }
    Ok(Some(PaperPrecomputed {
        core,
        capacity,
        office_room,
        all_offices,
        paper_blanks,
        office_perception_bonus,
        saileach_offices,
        base_speed,
        masks,
        scenarios_fixed_trade: shared.scenarios_fixed_trade.clone(),
        scenarios_tagged_candidate: shared.scenarios_tagged_candidate.clone(),
    }))
}

/// Enumerate optional contributors including the empty subset. Identity ties
/// survive until real occupancy/shift admission is known; no top-K cutoff.
#[allow(clippy::too_many_arguments)]
fn paper_with_precomputed(
    pre: &mut PaperPrecomputed<'_>,
    locked: bool,
    skip: &BTreeSet<String>,
    table: &SkillTable,
    mood: f64,
    hours: f64,
    fixed_trade: bool,
    registry: &SupportRegistry,
    cancel: &CancelToken,
) -> Result<List> {
    let mut active_blanks = Vec::new();
    let os: Vec<Option<usize>> = if locked {
        vec![Some(0)]
    } else {
        let mut active: Vec<Option<usize>> = pre
            .all_offices
            .iter()
            .enumerate()
            .filter(|(_, o)| !skip.contains(&o.name))
            .filter(|(oi, _)| {
                if !pre.paper_blanks[*oi] {
                    return true;
                }
                active_blanks.push(*oi);
                active_blanks.len() == 1
            })
            .map(|(oi, _)| Some(oi))
            .collect();
        if active.is_empty() {
            active.push(None);
        }
        active
    };
    let pinned_saileach = pre.core.contains("琴柳");
    // A faster option at a higher seat cost cannot eliminate a cheaper one
    // before control has filled the remaining seats. Keep both for settlement.
    let mut bins = (0..8 * (pre.capacity - pre.core.len() + 1))
        .map(|_| Bin::default())
        .collect::<Vec<_>>();
    for (mask_idx, entry) in pre.masks.iter_mut().enumerate() {
        cancel.check()?;
        let has_unpinned_saileach = !pinned_saileach && entry.names.iter().any(|n| n == "琴柳");
        for (oi_idx, &opt_oi) in os.iter().enumerate() {
            if (oi_idx & 15) == 0 {
                cancel.check()?;
            }
            if let Some(oi) = opt_oi {
                let o = pre.all_offices[oi];
                if (has_unpinned_saileach && !pre.saileach_offices.contains(&o.name))
                    || entry.ops.iter().any(|c| c.name == o.name)
                {
                    continue;
                }
                let e = match entry.office_effects.get(&oi) {
                    Some(&cached) => cached,
                    None => {
                        let own = match pre.base_speed[oi] {
                            Some(v) => v,
                            None => speed(
                                o,
                                pre.office_room.unwrap(),
                                &entry.projected,
                                mood,
                                hours,
                                registry,
                            )?,
                        };
                        let computed = *entry
                            .scored_by_own_bits
                            .entry(own.to_bits())
                            .or_insert_with(|| {
                                effects(&mut entry.input, own, true, pinned_saileach, table)
                            });
                        entry.office_effects.insert(oi, computed);
                        computed
                    }
                };
                if !e.legal {
                    continue;
                }
                let identities = 3 & !named(&o.name) & !entry.ops_named_mask;
                let b = &mut bins[8 * entry.seats + identities + 4 * usize::from(e.tagged > 0)];
                let (pt, pm) = pre.office_perception_bonus[oi];
                let key = [
                    e.trade + pt,
                    e.manufacture + pm,
                    e.contact,
                    -(entry.seats as i64),
                ];
                if b.best.is_none_or(|old| key > old) {
                    b.best = Some(key);
                    b.bonus = e.tagged;
                    b.members.clear();
                }
                if b.best == Some(key) {
                    b.members.push((mask_idx, oi));
                }
            } else {
                if has_unpinned_saileach {
                    continue;
                }
                let e = match entry.none_effects {
                    Some(cached) => cached,
                    None => {
                        let computed = effects(&mut entry.input, 0., false, pinned_saileach, table);
                        entry.none_effects = Some(computed);
                        computed
                    }
                };
                if !e.legal {
                    continue;
                }
                let identities = 3 & !entry.ops_named_mask;
                let b = &mut bins[8 * entry.seats + identities + 4 * usize::from(e.tagged > 0)];
                let key = [e.trade, e.manufacture, e.contact, -(entry.seats as i64)];
                if b.best.is_none_or(|old| key > old) {
                    b.best = Some(key);
                    b.bonus = e.tagged;
                    b.members.clear();
                }
                if b.best == Some(key) {
                    b.members.push((mask_idx, usize::MAX));
                }
            }
        }
    }
    let tagged = bins.iter().any(|b| b.best.is_some() && b.bonus > 0);
    let scenarios = if fixed_trade || !tagged {
        &pre.scenarios_fixed_trade
    } else {
        &pre.scenarios_tagged_candidate
    };
    let mut keep = BTreeSet::new();
    for scenario in scenarios {
        cancel.check()?;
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
        for &(mask_idx, oi) in &bins[i].members {
            let names = pre.masks[mask_idx].names.clone();
            let winners = list.entry(names).or_default();
            if oi != usize::MAX {
                if pre.paper_blanks[oi] {
                    winners.extend(
                        active_blanks
                            .iter()
                            .map(|&i| pre.all_offices[i].name.clone()),
                    );
                } else {
                    winners.insert(pre.all_offices[oi].name.clone());
                }
            }
        }
    }
    Ok(list)
}

type CompletionCacheKey = (Vec<String>, Vec<String>);
type CompletionCacheValue = Option<(BaseAssignment, OccupancyState, Vec<String>)>;

/// Complete individual paper prefixes with the normal control policy. Exclude
/// an office identity only if that completion actually tried to take it.
/// 仅在调用 `accepts` 回调前复用纯中枢补齐结果，不在未调用 `accepts` 时跳过或缓存跨候选决策。
#[allow(clippy::too_many_arguments)]
fn completions(
    pre: &mut Option<PaperPrecomputed<'_>>,
    locked: bool,
    skip: &BTreeSet<String>,
    a: &BaseAssignment,
    pool: &ControlPool,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    occupancy: &OccupancyState,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
    registry: &SupportRegistry,
    completion_cache: &mut HashMap<CompletionCacheKey, CompletionCacheValue>,
    pinned_saileach: bool,
) -> Result<Vec<Offer>> {
    let effective_mood = options.effective_mood()?;
    let lists = match pre {
        Some(precomputed) => paper_with_precomputed(
            precomputed,
            locked,
            skip,
            table,
            effective_mood,
            options.shift_hours,
            fixed_trade,
            registry,
            &options.cancel,
        )?,
        None => List::new(),
    };
    let mut seen = BTreeMap::<_, usize>::new();
    let mut out: Vec<Offer> = Vec::new();
    for (add, office) in lists
        .into_iter()
        .chain(std::iter::once((vec![], BTreeSet::new())))
    {
        options.cancel.check()?;
        let seats = add.len();
        let mut need = required.clone();
        need.extend(add);
        let mut reject = excluded.clone();
        let can_offer_saileach = pre.as_ref().is_some_and(|paper| {
            office
                .iter()
                .any(|name| paper.saileach_offices.contains(name))
        });
        if !pinned_saileach && !can_offer_saileach {
            if need.contains("琴柳") {
                continue;
            }
            reject.insert("琴柳".into());
        }
        // Unselected office specialists must not re-enter as ordinary filler:
        // they would invalidate the very effect ledger the paper step compared.
        if !office.is_empty() {
            for &n in &["琴柳", "焰狐龙梓兰", "八幡海铃", "灰烬"] {
                if !need.contains(n) && !a.control_operators().iter().any(|o| o.name == n) {
                    reject.insert(n.into());
                }
            }
        }
        let mut need_key: Vec<String> = need.iter().cloned().collect();
        need_key.sort();
        let mut omit: Vec<Option<String>> = vec![None];
        while let Some(skip_op) = omit.pop() {
            options.cancel.check()?;
            let mut e_key: Vec<String> = reject.iter().cloned().collect();
            if let Some(n) = &skip_op {
                if !reject.contains(n) {
                    e_key.push(n.clone());
                }
            }
            e_key.sort();
            let cache_key = (need_key.clone(), e_key);
            let cached = if let Some(entry) = completion_cache.get(&cache_key) {
                entry.clone()
            } else {
                let mut trial = a.clone();
                let mut occupied = occupancy.clone();
                let mut e = reject.clone();
                if let Some(n) = &skip_op {
                    e.insert(n.clone());
                }
                let solved = if super::control_fill::assign_control_matching_dynamic_set_with_saileach_occupancy(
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
                    let mut ids = trial
                        .control_operators()
                        .into_iter()
                        .map(|o| o.name)
                        .collect::<Vec<_>>();
                    ids.sort();
                    Some((trial, occupied, ids))
                } else {
                    None
                };
                completion_cache.insert(cache_key, solved.clone());
                solved
            };
            let Some((trial, occupied, ids)) = cached else {
                continue;
            };
            if skip_op.is_none() {
                omit.extend(
                    ids.iter()
                        .filter(|n| office.contains(*n) && !need.contains(*n))
                        .cloned()
                        .map(Some),
                );
            }
            let has_unpinned_saileach = !pinned_saileach && ids.iter().any(|n| n == "琴柳");
            let eligible_offices: BTreeSet<_> = if has_unpinned_saileach {
                let Some(paper) = pre.as_ref() else {
                    continue;
                };
                let eligible: BTreeSet<_> = office
                    .intersection(&paper.saileach_offices)
                    .cloned()
                    .collect();
                if !eligible.iter().any(|n| !ids.contains(n)) {
                    continue;
                }
                eligible
            } else {
                office.clone()
            };
            if eligible_offices.is_empty() || eligible_offices.iter().any(|n| !ids.contains(n)) {
                // An ordinary fill (no nominated office) and a paid prefix have
                // different eligibility and seat cost even if control is identical.
                let id = (ids, seats, eligible_offices.is_empty());
                if let Some(&index) = seen.get(&id) {
                    out[index].offices.extend(eligible_offices);
                } else {
                    seen.insert(id, out.len());
                    out.push(Offer {
                        assignment: trial,
                        occupancy: occupied,
                        offices: eligible_offices,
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
    accepts: impl Fn(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> Result<bool>,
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
    accepts: impl Fn(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> Result<bool>,
) -> Result<Option<Choice>> {
    choose_with_prepared_offices(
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
        occupancy,
        required,
        excluded,
        groups,
        fixed_trade,
        None,
        accepts,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn choose_with_prepared_offices(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    instances: &OperatorInstances,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    offices: &[AssignedOperator],
    occupancy: &OccupancyState,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
    prepared: Option<&PreparedOffices>,
    accepts: impl Fn(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> Result<bool>,
) -> Result<Option<Choice>> {
    let shared = PaperSharedContext::for_plan(
        bp,
        a,
        plan,
        bx,
        instances,
        table,
        layout,
        options,
        offices,
        occupancy,
        fixed_trade,
        prepared,
    )?;
    choose_with_paper_context(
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
        occupancy,
        required,
        excluded,
        groups,
        fixed_trade,
        prepared,
        shared.as_ref(),
        accepts,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn choose_with_paper_context(
    bp: &BaseBlueprint,
    a: &BaseAssignment,
    plan: &AssignmentPlan,
    bx: &OperBox,
    pool: &ControlPool,
    instances: &OperatorInstances,
    table: &SkillTable,
    layout: &LayoutContext,
    options: &super::AssignBaseOptions,
    offices: &[AssignedOperator],
    occupancy: &OccupancyState,
    required: &HashSet<String>,
    excluded: &HashSet<String>,
    groups: &[crate::layout::ControlCandidateRequirement],
    fixed_trade: bool,
    prepared: Option<&PreparedOffices>,
    shared: Option<&PaperSharedContext<'_>>,
    accepts: impl Fn(&BaseAssignment, &RoomBlueprint, &AssignedOperator) -> Result<bool>,
) -> Result<Option<Choice>> {
    let mut stage = crate::profile::start_solver_stage("office_control", "paper_choice");
    let Some(shared) = shared else {
        stage.finish();
        return Ok(None);
    };
    let room = shared.office_room;
    let fixed = shared.locked;
    let prefer_perception_office = shared.prefer_perception_office;
    let registry = &shared.registry;
    let offices = prepared.map_or(offices, |prepared| prepared.candidates.as_slice());
    let pinned_saileach = shared.pinned_base_saileach;
    let effective_mood = shared.effective_mood;
    let mut precomputed = build_paper_precomputed(
        shared,
        pool,
        table,
        layout,
        options.shift_hours,
        occupancy,
        required,
        excluded,
        &options.cancel,
    )?;
    let mut completion_cache = HashMap::new();
    let mut best: Option<([i64; 4], Choice)> = None;
    let mut tried = BTreeSet::new();
    let mut pending = vec![BTreeSet::<String>::new()];
    while let Some(skip) = pending.pop() {
        options.cancel.check()?;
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
            &mut precomputed,
            fixed.is_some(),
            &skip,
            a,
            pool,
            table,
            layout,
            options,
            occupancy,
            required,
            excluded,
            groups,
            fixed_trade,
            &registry,
            &mut completion_cache,
            pinned_saileach,
        )? {
            options.cancel.check()?;
            let ops: Vec<_> = offer
                .assignment
                .control_operators()
                .iter()
                .filter_map(|op| pool.entry(&op.name).map(|e| e.to_control_operator()))
                .collect();
            let has_unpinned_saileach = !pinned_saileach
                && offer
                    .assignment
                    .control_operators()
                    .iter()
                    .any(|op| op.name == "琴柳");
            let projected = projection(layout, &ops, effective_mood, table);
            let footprint =
                crate::search::project_control_inject(&projected, bp, &offer.assignment, instances);
            let trade = units(footprint.room_trade);
            let manu = units(footprint.room_manufacture);
            let mut input = ControlRoomInput {
                operators: ops,
                layout: layout.clone(),
                mood: effective_mood,
            };
            input.layout.control_office_hire_spd_pct = 0.;
            let mut scores = HashMap::new();
            let mut ranked = Vec::new();
            let names = &offer.offices;
            if names.is_empty() && has_unpinned_saileach {
                continue;
            }
            for op in fixed.into_iter().chain(available.iter().filter(|op| {
                fixed.is_none()
                    && !offer
                        .occupancy
                        .is_blocked(&op.name, Some(FacilityKind::Office), false)
                    && (names.is_empty() || names.contains(&op.name))
            })) {
                options.cancel.check()?;
                if has_unpinned_saileach && !saileach_office_ok(plan, op, prefer_perception_office)
                {
                    continue;
                }
                let own = match prepared.and_then(|prepared| prepared.speeds.get(&op.name)) {
                    Some(&own) => own,
                    None => speed(
                        op,
                        room,
                        &projected,
                        effective_mood,
                        options.shift_hours,
                        &registry,
                    )?,
                };
                let e = *scores
                    .entry(own.to_bits())
                    .or_insert_with(|| effects(&mut input, own, true, pinned_saileach, table));
                if e.legal {
                    let (pt, pm) = perception_office_bonus(
                        op,
                        room,
                        bp,
                        a,
                        bx,
                        plan,
                        instances,
                        table,
                        fixed_trade,
                    );
                    ranked.push((trade + pt, manu + pm, e.contact, op));
                }
            }
            ranked.sort_by(|s, t| {
                (t.0, t.1, t.2)
                    .cmp(&(s.0, s.1, s.2))
                    .then_with(|| s.3.name.cmp(&t.3.name))
            });
            let mut pick = None;
            let mut could_win = true;
            for (eff_trade, eff_manu, contact, op) in ranked {
                options.cancel.check()?;
                let key = [eff_trade, eff_manu, contact, -(offer.seats as i64)];
                if best.as_ref().is_some_and(|(old, _)| *old >= key) {
                    could_win = false;
                    break;
                }
                if fixed.is_none() {
                    let mut trial = offer.assignment.clone();
                    trial.set_room(room.id.clone(), vec![op.clone()]);
                    if !accepts(&trial, room, op)? {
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
