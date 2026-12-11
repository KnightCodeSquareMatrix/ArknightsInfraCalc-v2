use std::collections::{HashMap, HashSet};

use crate::instances::OperatorInstances;
use crate::layout::{
    assign_manu_room_with_anchors, AssignBaseOptions, AssignmentPlan, BaseAssignment,
    BaseBlueprint, FacilityKind, LayoutContext, RoomId, RoomProduct,
};
use crate::operbox::OperBox;
use crate::pool::{ManuPool, ManuPoolEntry};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;

use super::*;

// ── 深海链 S2 短班入口 ──

pub(super) const ABYSSAL_CONTROL_BETA_BUFF: &str = "control_mp_aegir2[010]";
pub(super) const ABYSSAL_FORBID_SAME_ROOM_MANU_BUFFS: [&str; 3] = [
    "manu_prod_spd&power[000]",
    "manu_prod_spd&power[010]",
    "manu_prod_spd&power[020]",
];
pub(super) const TAG_ABYSSAL: &str = "cc.g.abyssal";
pub(super) const WARMUP_STICKY_TRADE_OPERATORS: [&str; 2] = ["巫恋", "龙舌兰"];
pub(super) const WARMUP_MANU_BUFF_PREFIX: &str = "manu_prod_spd_addition[";
pub(super) const WARMUP_TRADE_BUFF_PREFIX: &str = "trade_ord_wt&cost[";

pub(super) fn rooms_compatible_for_swap(
    blueprint: &BaseBlueprint,
    a: &RoomId,
    b: &RoomId,
    kind: FacilityKind,
) -> bool {
    if a == b {
        return true;
    }
    let Some(room_a) = blueprint.room(a) else {
        return false;
    };
    let Some(room_b) = blueprint.room(b) else {
        return false;
    };
    room_a.kind == kind
        && room_b.kind == kind
        && room_a.level == room_b.level
        && room_a.product == room_b.product
        && room_a.product.is_some()
}

pub(super) fn swap_room_assignments(
    assignment: &mut BaseAssignment,
    a: &RoomId,
    b: &RoomId,
) -> bool {
    assignment.swap_room_contents(a, b)
}

pub(super) fn room_containing_operator(
    assignment: &BaseAssignment,
    blueprint: &BaseBlueprint,
    name: &str,
    kind: FacilityKind,
) -> Option<RoomId> {
    assignment.iter_rooms().find_map(|room| {
        let bp_room = blueprint.room(&room.room_id)?;
        (bp_room.kind == kind && room.operators.iter().any(|op| op.name == name))
            .then(|| room.room_id.clone())
    })
}

pub(super) fn originium_pair_room_has_pair(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    room_id: &RoomId,
) -> bool {
    let operators = assignment.operators_in(room_id);
    ORIGINIUM_PAIR_OPERATORS
        .iter()
        .all(|name| operators.iter().any(|operator| operator.name == *name))
        && blueprint.room(room_id).is_some_and(|room| {
            room.kind == FacilityKind::Factory
                && matches!(
                    room.product.as_ref(),
                    Some(RoomProduct::Factory {
                        recipe: crate::types::RecipeKind::Originium
                    })
                )
        })
}

pub(super) fn is_warmup_operator(
    name: &str,
    tier: PromotionTier,
    kind: FacilityKind,
    instances: &OperatorInstances,
) -> bool {
    match kind {
        FacilityKind::TradePost => {
            if WARMUP_STICKY_TRADE_OPERATORS.contains(&name) {
                return true;
            }
            instances
                .resolve_trade_buff_ids(name, tier)
                .iter()
                .any(|buff_id| buff_id.starts_with(WARMUP_TRADE_BUFF_PREFIX))
        }
        FacilityKind::Factory => instances
            .resolve_manufacture_buff_ids(name, tier)
            .iter()
            .any(|buff_id| buff_id.starts_with(WARMUP_MANU_BUFF_PREFIX)),
        _ => false,
    }
}

/// 暖机类技能跨短班连续上岗时保持同一房间；只能在同设施/同等级/同产物房间之间交换。
pub(super) fn align_warmup_rooms(
    blueprint: &BaseBlueprint,
    instances: &OperatorInstances,
    assignment: &mut BaseAssignment,
    sticky_rooms: &mut HashMap<String, RoomId>,
    originium_pair: &OriginiumPairContext,
    peak_active_rooms: &HashSet<RoomId>,
) {
    let ops: Vec<(String, FacilityKind)> = assignment
        .iter_rooms()
        .filter_map(|room| {
            blueprint
                .room(&room.room_id)
                .map(|bp_room| (bp_room.kind, room.operators.as_slice()))
        })
        .filter(|(kind, _)| matches!(kind, FacilityKind::TradePost | FacilityKind::Factory))
        .flat_map(|(kind, ops)| ops.iter().map(move |op| (op.name.clone(), op.tier(), kind)))
        .filter(|(name, tier, kind)| is_warmup_operator(name, *tier, *kind, instances))
        .map(|(name, _, kind)| (name, kind))
        .collect();

    for (name, kind) in ops {
        let Some(current_room) = room_containing_operator(assignment, blueprint, &name, kind)
        else {
            continue;
        };
        let Some(anchor_room) = sticky_rooms.get(&name).cloned() else {
            sticky_rooms.insert(name, current_room);
            continue;
        };
        if current_room == anchor_room {
            continue;
        }
        if originium_pair.matches_room(&current_room)
            || originium_pair.matches_room(&anchor_room)
            || originium_pair_room_has_pair(blueprint, assignment, &current_room)
            || originium_pair_room_has_pair(blueprint, assignment, &anchor_room)
        {
            continue;
        }
        if rooms_compatible_for_swap(blueprint, &current_room, &anchor_room, kind)
            && swap_room_assignments(assignment, &current_room, &anchor_room)
        {
            // Compose the committed room permutation so Plan consumers retain
            // the original anchor identity through compatible warmup moves.
            for room in [&current_room, &anchor_room]
                .into_iter()
                .filter(|room| peak_active_rooms.contains(*room))
            {
                assignment
                    .rotation_room_moves
                    .entry(room.clone())
                    .or_insert_with(|| room.clone());
            }
            for destination in assignment.rotation_room_moves.values_mut() {
                if *destination == current_room {
                    *destination = anchor_room.clone();
                } else if *destination == anchor_room {
                    *destination = current_room.clone();
                }
            }
            clear_room_efficiency(assignment, &current_room);
            clear_room_efficiency(assignment, &anchor_room);
        }
    }
}

pub(super) struct AbyssalCandidate {
    pub(super) assignment: BaseAssignment,
    pub(super) gamma_ops: Vec<String>,
    pub(super) control_producer: String,
}

/// 构造 S2 深海短班候选：至少三名深海猎手视作等价生产锚，按房间人数计数枚举。
/// 歌蕾蒂娅只能承受约 7h 短班；深海链不进入普通 `orchestration_rules` 声明式编排。
pub(super) struct AbyssalBuildCtx<'a> {
    pub(super) operbox: &'a OperBox,
    pub(super) instances: &'a OperatorInstances,
    pub(super) table: &'a SkillTable,
    pub(super) blueprint: &'a BaseBlueprint,
    pub(super) layout: &'a LayoutContext,
    pub(super) options: &'a AssignBaseOptions,
    pub(super) manu_pool: &'a ManuPool,
    pub(super) used_ab: &'a HashSet<String>,
    pub(super) blocked_ops: &'a HashSet<String>,
    pub(super) originium_pair_room: Option<&'a RoomId>,
    pub(super) shared: &'a BaseAssignment,
    pub(super) beta: &'a BaseAssignment,
    pub(super) gamma_h1: &'a BaseAssignment,
    pub(super) mutable_manu_rooms: &'a [RoomId],
    pub(super) required_manu_by_room: &'a HashMap<RoomId, Vec<String>>,
    pub(super) forbid_same_room: &'a [(String, String)],
    pub(super) admitted_control_producer: Option<&'a str>,
    pub(super) peak_plan: &'a AssignmentPlan,
    pub(super) mood: f64,
    pub(super) resting_ops: &'a HashSet<String>,
}

pub(super) fn abyssal_control_producer(
    operbox: &OperBox,
    instances: &OperatorInstances,
    used: &HashSet<String>,
) -> Option<String> {
    operbox
        .entries
        .iter()
        .filter(|entry| entry.own && !used.contains(&entry.name))
        .find(|entry| {
            let tier =
                PromotionTier::from_elite_rarity_level(entry.elite, entry.rarity, entry.level);
            instances
                .resolve_control_buff_ids(&entry.name, tier)
                .iter()
                .any(|buff_id| buff_id == ABYSSAL_CONTROL_BETA_BUFF)
        })
        .map(|entry| entry.name.clone())
}

pub(super) fn owned_abyssal_hunters(
    operbox: &OperBox,
    instances: &OperatorInstances,
    used_ab: &HashSet<String>,
) -> Vec<String> {
    let mut hunters: Vec<_> = operbox
        .entries
        .iter()
        .filter(|entry| {
            entry.own
                && !used_ab.contains(&entry.name)
                && operbox.admits_facility(&entry.name, FacilityKind::Factory)
        })
        .filter(|entry| {
            let tier =
                PromotionTier::from_elite_rarity_level(entry.elite, entry.rarity, entry.level);
            instances
                .tags_for(&entry.name, tier)
                .iter()
                .any(|tag| tag == TAG_ABYSSAL)
                && !instances
                    .resolve_control_buff_ids(&entry.name, tier)
                    .iter()
                    .any(|buff_id| buff_id == ABYSSAL_CONTROL_BETA_BUFF)
        })
        .map(|entry| entry.name.clone())
        .collect();
    hunters.sort();
    hunters.dedup();
    hunters
}

pub(super) fn abyssal_manu_entry(
    name: &str,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Option<ManuPoolEntry> {
    if !operbox.admits_facility(name, FacilityKind::Factory) {
        return None;
    }
    let progress = operbox.progress_of(name)?;
    let tier = PromotionTier::from_progress(progress);
    let buff_ids = instances.resolve_manufacture_buff_ids(name, tier);
    for buff_id in &buff_ids {
        let skill = table.get(buff_id)?;
        if skill.facility != "manufacture" {
            return None;
        }
    }
    let mut tags = instances.tags_for(name, tier);
    if !tags.iter().any(|tag| tag == TAG_ABYSSAL) {
        tags.push(TAG_ABYSSAL.to_string());
    }
    Some(ManuPoolEntry {
        compiled_atoms: Some(table.compile_manufacture_atoms(&buff_ids)),
        name: name.to_string(),
        elite: progress.elite,
        progress,
        buff_ids,
        tags,
        flat_eff_hint: 0.0,
        has_l2_delegate: false,
        tier: crate::layout::OperatorTier::CrossStation,
    })
}

pub(super) fn build_abyssal_s2_candidates(
    ctx: &AbyssalBuildCtx<'_>,
) -> Result<Vec<AbyssalCandidate>> {
    ctx.options.cancel.check()?;
    let Some(control_producer) = ctx.admitted_control_producer.map(str::to_string) else {
        return Ok(Vec::new());
    };

    let hunters = owned_abyssal_hunters(ctx.operbox, ctx.instances, ctx.used_ab);
    if hunters.len() < 3 {
        return Ok(Vec::new());
    }

    // The originium pair is a cross-shift hard anchor.  Its first-shift room
    // must survive the abyssal rebuild instead of being cleared as mutable H1.
    let mutable_manu_rooms: Vec<RoomId> = ctx
        .mutable_manu_rooms
        .iter()
        .filter(|room_id| ctx.originium_pair_room != Some(*room_id))
        .cloned()
        .collect();
    if mutable_manu_rooms.is_empty() {
        return Ok(Vec::new());
    }

    let mut base = ctx.shared.clone();
    merge_rooms(&mut base, ctx.beta);
    merge_rooms(&mut base, ctx.gamma_h1);

    let hunter_entries: Vec<ManuPoolEntry> = hunters
        .iter()
        .filter_map(|name| abyssal_manu_entry(name, ctx.operbox, ctx.instances, ctx.table))
        .collect();
    if hunter_entries.len() != hunters.len() {
        return Ok(Vec::new());
    }

    let mut count_vectors = Vec::new();
    enumerate_abyssal_counts(
        hunters.len(),
        mutable_manu_rooms.len(),
        &mut Vec::new(),
        &mut count_vectors,
        &ctx.options.cancel,
    )?;

    let mut perception_excluded: HashSet<String> =
        ctx.peak_plan.excluded_operators.iter().cloned().collect();
    perception_excluded.extend(ctx.resting_ops.iter().cloned());
    let perception_active = crate::layout::deferred_support::plan_allows_perception_consumers(
        ctx.peak_plan,
        ctx.blueprint,
        ctx.operbox,
        ctx.instances,
        ctx.table,
        ctx.mood,
        Some(&perception_excluded),
    );

    let mut out = Vec::new();
    for counts in count_vectors {
        ctx.options.cancel.check()?;
        let mut candidate = base.clone();
        for room_id in &mutable_manu_rooms {
            clear_room(&mut candidate, room_id.0.as_str());
        }
        let mut used = candidate.operator_names();
        used.extend(ctx.blocked_ops.iter().cloned());
        if !perception_active {
            for name in crate::layout::deferred_support::PERCEPTION_CONSUMER_OPERATORS {
                if !ctx.peak_plan.has_anchor(name) {
                    used.insert(name.to_string());
                }
            }
        }
        let mut next_hunter = 0;
        let mut ok = true;
        for (room_idx, count) in counts.iter().copied().enumerate() {
            let room_id = &mutable_manu_rooms[room_idx];
            let required = ctx
                .required_manu_by_room
                .get(room_id)
                .cloned()
                .unwrap_or_default();
            if count == 0 && required.is_empty() {
                continue;
            }
            let Some(room) = ctx.blueprint.room(room_id) else {
                ok = false;
                break;
            };
            let Some(RoomProduct::Factory { recipe }) = room.product.as_ref() else {
                ok = false;
                break;
            };
            let mut anchors: Vec<ManuPoolEntry> = required
                .iter()
                .filter_map(|name| ctx.manu_pool.entry(name).cloned())
                .collect();
            anchors.extend(
                hunter_entries[next_hunter..next_hunter + count]
                    .iter()
                    .cloned(),
            );
            next_hunter += count;
            match assign_manu_room_with_anchors(
                &mut candidate,
                room_id,
                anchors,
                ctx.manu_pool,
                ctx.table,
                ctx.layout,
                ctx.options,
                *recipe,
                room.level,
                &mut used,
                &ABYSSAL_FORBID_SAME_ROOM_MANU_BUFFS,
                ctx.forbid_same_room,
            ) {
                Ok(_) => {}
                Err(Error::NoCandidate(_)) => {
                    ok = false;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if !ok {
            continue;
        }

        let mut gamma_ops: Vec<String> = candidate
            .iter_rooms()
            .filter(|room| mutable_manu_rooms.contains(&room.room_id))
            .flat_map(|room| room.operators.iter())
            .map(|op| op.name.clone())
            .collect();
        gamma_ops.sort();
        gamma_ops.dedup();
        out.push(AbyssalCandidate {
            assignment: candidate,
            gamma_ops,
            control_producer: control_producer.clone(),
        });
    }

    Ok(out)
}

pub(super) fn enumerate_abyssal_counts(
    remaining: usize,
    room_count: usize,
    current: &mut Vec<usize>,
    out: &mut Vec<Vec<usize>>,
    cancel: &crate::cancel::CancelToken,
) -> Result<()> {
    cancel.check()?;
    if current.len() == room_count {
        if remaining == 0 {
            out.push(current.clone());
        }
        return Ok(());
    }
    for count in 0..=remaining.min(3) {
        current.push(count);
        enumerate_abyssal_counts(remaining - count, room_count, current, out, cancel)?;
        current.pop();
    }
    Ok(())
}

// ── 深海链短班入口结束 ──
