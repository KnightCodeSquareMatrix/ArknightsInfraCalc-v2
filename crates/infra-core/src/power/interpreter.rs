use std::collections::HashMap;

use crate::layout::LayoutContext;
use crate::power::input::PowerOperator;
use crate::skill_table::SkillTable;
use crate::types::{Action, Condition, EffectAtom, Phase, Selector, StateKey};

#[derive(Debug, Clone, Copy)]
pub(crate) struct PowerRoomFlags {
    pub other_power_has_platform: bool,
    pub other_platform_in_power: bool,
    pub other_laterano_in_power: bool,
    pub drone_cap: u32,
}

impl PowerRoomFlags {
    pub(crate) fn from_layout(layout: &LayoutContext) -> Self {
        Self {
            other_power_has_platform: layout.other_power_has_platform,
            other_platform_in_power: layout.other_platform_in_power,
            other_laterano_in_power: layout.other_laterano_in_power,
            drone_cap: layout.drone_cap,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PowerOperatorRuntime {
    pub name: String,
    pub buff_ids: Vec<String>,
    pub tags: Vec<String>,
    pub charge_speed_pct: f64,
    pub mood_drain_delta: f64,
}

#[derive(Debug, Clone)]
pub struct PowerContext<'a> {
    pub operator: PowerOperatorRuntime,
    pub layout: &'a LayoutContext,
    pub flags: PowerRoomFlags,
    pub mood: f64,
    pub shift_hours: f64,
    pub state_pool: HashMap<StateKey, f64>,
}

impl<'a> PowerContext<'a> {
    pub(crate) fn from_layout_and_flags(
        operator: &PowerOperator,
        mood: f64,
        shift_hours: f64,
        layout: &'a LayoutContext,
        flags: PowerRoomFlags,
    ) -> Self {
        Self {
            operator: PowerOperatorRuntime {
                name: operator.name.clone(),
                buff_ids: operator.buff_ids.clone(),
                tags: operator.tags.clone(),
                ..Default::default()
            },
            layout,
            flags,
            mood,
            shift_hours,
            state_pool: layout.global.to_room_state(),
        }
    }
}

pub fn apply_power_phases(ctx: &mut PowerContext<'_>, table: &SkillTable) {
    let atoms = collect_power_atoms(&ctx.operator, table);
    for (atom, owner) in atoms {
        if !condition_met(&atom.condition, ctx, &owner) {
            continue;
        }
        apply_atom(ctx, atom, &owner);
    }
}

fn collect_power_atoms<'a>(
    op: &PowerOperatorRuntime,
    table: &'a SkillTable,
) -> Vec<(&'a EffectAtom, String)> {
    let mut atoms = Vec::new();
    for bid in &op.buff_ids {
        let Some(skill) = table.get(bid) else {
            continue;
        };
        if skill.facility != "power" {
            continue;
        }
        for atom in &skill.atoms {
            atoms.push((atom, op.name.clone()));
        }
    }
    atoms.sort_by(|(a, _), (b, _)| {
        let pa = a.phase.sort_key();
        let pb = b.phase.sort_key();
        pa.cmp(&pb).then(a.phase_order.cmp(&b.phase_order))
    });
    atoms
}

fn condition_met(cond: &Option<Condition>, ctx: &PowerContext<'_>, owner: &str) -> bool {
    let Some(cond) = cond else { return true };
    match cond {
        Condition::MoodAbove { n } => ctx.mood > *n as f64,
        Condition::MoodAboveOrEq { n } => ctx.mood >= *n as f64,
        Condition::MoodBelow { n } => ctx.mood < *n as f64,
        Condition::MoodBelowOrEq { n } => ctx.mood <= *n as f64,
        Condition::OperatorInBase { name } => ctx.layout.base_workforce.iter().any(|n| n == name),
        Condition::OperatorInTraining { name } => {
            ctx.layout.training_assist.iter().any(|n| n == name)
        }
        Condition::NoPlatformInOtherPower {} => !ctx.flags.other_power_has_platform,
        Condition::OtherPlatformInPower {} => ctx.flags.other_platform_in_power,
        Condition::OtherLateranoInPower {} => ctx.flags.other_laterano_in_power,
        Condition::OperatorInPower { name } => ctx.layout.power_workforce.iter().any(|n| n == name),
        Condition::OperatorInManufacture { name } => {
            ctx.layout.manu_workforce.iter().any(|n| n == name)
        }
        Condition::PartnerInRoom { name } => owner == name,
        Condition::TagPresentInRoom { tag } => ctx.operator.tags.iter().any(|t| t == tag),
        _ => false,
    }
}

fn apply_atom(ctx: &mut PowerContext<'_>, atom: &EffectAtom, owner: &str) {
    match atom.phase {
        Phase::StateWrite => {
            if !ctx.layout.auto_rotation {
                apply_state_write(ctx, atom);
            }
        }
        Phase::Constant | Phase::EffVar => apply_charge_action(ctx, atom, owner),
        Phase::Mood => apply_mood_action(ctx, &atom.action, owner),
        _ => {}
    }
}

fn apply_charge_action(ctx: &mut PowerContext<'_>, atom: &EffectAtom, _owner: &str) {
    let value = resolve_charge_value(ctx, atom);
    ctx.operator.charge_speed_pct += value;
}

fn resolve_charge_value(ctx: &PowerContext<'_>, atom: &EffectAtom) -> f64 {
    match &atom.action {
        Action::AddFlatEff { value, .. } => *value,
        Action::AddFlatEffFromSelector {
            multiplier, cap, ..
        } => {
            let base = resolve_selector_value(ctx, atom.selector.as_ref());
            let mut v = base * multiplier;
            if let Some(c) = cap {
                v = v.min(*c);
            }
            v
        }
        _ => 0.0,
    }
}

fn resolve_selector_value(ctx: &PowerContext<'_>, selector: Option<&Selector>) -> f64 {
    match selector {
        Some(Selector::DroneCap) => ctx.flags.drone_cap as f64,
        Some(Selector::DormLevelSum) => f64::from(ctx.layout.dorm_level_sum),
        Some(Selector::RhineLifeInBase) => f64::from(ctx.layout.rhine_life_in_base),
        Some(Selector::RhineLifeInBaseExcludingSelf) => {
            // rhine_life_in_base 只在本人已经在基建内时才含本人；候选评估时布局里还没有她，
            // 此时不能再减 1，否则会少算一名其他莱茵干员。
            let mut n = ctx.layout.rhine_life_in_base;
            let self_counted = ctx
                .layout
                .base_workforce
                .iter()
                .any(|name| name == &ctx.operator.name);
            if self_counted
                && ctx
                    .operator
                    .tags
                    .iter()
                    .any(|t| t == crate::layout::TAG_RHINE)
            {
                n = n.saturating_sub(1);
            }
            f64::from(n.min(5))
        }
        Some(Selector::PowerStationCount) => f64::from(ctx.layout.effective_power_station_count()),
        Some(Selector::Mood) => ctx.mood,
        None => 0.0,
        _ => 0.0,
    }
}

fn apply_state_write(ctx: &mut PowerContext<'_>, atom: &EffectAtom) {
    if let Action::StateProduce { key, amount } = &atom.action {
        if let Some(sk) = StateKey::parse(key) {
            *ctx.state_pool.entry(sk).or_insert(0.0) += amount;
        }
    }
}

fn apply_mood_action(ctx: &mut PowerContext<'_>, action: &Action, _owner: &str) {
    if let Action::MoodDrainDelta { delta, scope } = action {
        match scope {
            crate::types::MoodDrainScope::SelfOp => {
                ctx.operator.mood_drain_delta += delta;
            }
            crate::types::MoodDrainScope::RoomOperators => {
                ctx.operator.mood_drain_delta += delta;
            }
        }
    }
}
