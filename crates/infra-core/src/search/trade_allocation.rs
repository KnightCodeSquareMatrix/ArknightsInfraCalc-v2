//! Complete room candidates and exact joint selection under a supplied shared state.
//! Plan owns admission/room bindings; the caller owns construction of shared states.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;
use smallvec::SmallVec;

use crate::error::{Error, Result};
use crate::layout::SharedLayout;
use crate::pool::TradePool;
use crate::trade::input::TradeOrderKind;
use crate::{Efficiency, SkillTable};

use super::TradeSearchOptions;

const MAX_REQUIRED_MASK_BITS: usize = 12;

#[derive(Clone)]
pub(crate) struct TradeAllocationRoom {
    pub options: TradeSearchOptions,
    pub order: TradeOrderKind,
    pub allowed: Vec<bool>,
    pub required: Vec<usize>,
}

pub(crate) struct TradeAllocationState {
    pub layout: SharedLayout,
    pub allowed: Vec<bool>,
    pub required: Vec<usize>,
}

pub(crate) struct TradeAllocationRequest {
    pub rooms: Vec<TradeAllocationRoom>,
    pub states: Vec<TradeAllocationState>,
    pub varying: Vec<bool>,
    pub forbidden_pairs: Vec<(usize, usize)>,
    pub cancel: crate::cancel::CancelToken,
}

/// Domain objective: gold first, originium only breaks equal gold scores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TradeAllocationScore {
    pub gold: i128,
    pub originium: i128,
}

impl TradeAllocationScore {
    pub fn add_room(mut self, order: TradeOrderKind, efficiency: Efficiency) -> Self {
        let millis = i128::from(efficiency.millis());
        if order.is_gold() {
            self.gold += millis;
        } else {
            self.originium += millis;
        }
        self
    }

    fn plus(self, other: Self) -> Self {
        Self {
            gold: self.gold + other.gold,
            originium: self.originium + other.originium,
        }
    }
}

#[derive(Clone)]
pub(crate) struct TradeAllocationResult {
    pub state: usize,
    pub rooms: Vec<SmallVec<[usize; 3]>>,
    pub score: TradeAllocationScore,
}

struct Candidate<'a> {
    members: &'a [usize],
    score: Efficiency,
    req_submask: u16,
    req_count: u8,
    member_mask: u128,
}

struct ScoreGroup {
    representative_room: usize,
    combinations: Vec<SmallVec<[usize; 3]>>,
    // Rank -> original slot. The union's insertion order depends on room
    // constraints, so it cannot serve as the members' lexicographic rank.
    lex_order: Vec<usize>,
    room_slots: Vec<Vec<usize>>,
    // Maximum capacity outside any room that admits this combination. Using
    // the maximum is optimistic when a score is shared by several rooms.
    other_capacity: Vec<usize>,
}

fn sorted_unique(members: &[usize]) -> Vec<usize> {
    let mut members = members.to_vec();
    members.sort_unstable();
    members.dedup();
    members
}

fn required_bits(required: &[usize], pool_len: usize) -> Vec<u16> {
    let mut bits = vec![0; pool_len];
    for (bit, &member) in required.iter().enumerate() {
        bits[member] = 1 << bit;
    }
    bits
}

fn required_submask(members: &[usize], bits: &[u16]) -> u16 {
    members.iter().fold(0, |mask, &member| mask | bits[member])
}

fn submasks(mask: usize) -> impl Iterator<Item = usize> {
    std::iter::successors(Some(mask), move |&sub| (sub != 0).then(|| (sub - 1) & mask))
}

// Extend an exact disjoint cover by choosing one admitted subset in this room.
fn cover_with_room(
    covered: &[bool],
    admitted: &[bool],
    cancel: &crate::cancel::CancelToken,
) -> Result<Vec<bool>> {
    let full = covered.len() - 1;
    let mut next = vec![false; covered.len()];
    for (sub, &admitted) in admitted.iter().enumerate() {
        if admitted {
            cancel.check()?;
            for previous in submasks(full ^ sub) {
                next[previous | sub] |= covered[previous];
            }
        }
    }
    Ok(next)
}

fn suffix_covers(
    room_masks: &[Vec<bool>],
    mask_count: usize,
    cancel: &crate::cancel::CancelToken,
) -> Result<Vec<Vec<bool>>> {
    let mut suffix = vec![vec![false; mask_count]; room_masks.len() + 1];
    suffix[room_masks.len()][0] = true;
    for (index, admitted) in room_masks.iter().enumerate().rev() {
        suffix[index] = cover_with_room(&suffix[index + 1], admitted, cancel)?;
    }
    Ok(suffix)
}

// ExactOptimal: every feasible allocation induces a disjoint partition of the
// common required set, with each part satisfying the static room constraints.
fn completable_common(
    request: &TradeAllocationRequest,
    common: &[usize],
    bits: &[u16],
) -> Result<Vec<Vec<bool>>> {
    let mask_count = 1 << common.len();
    let full = mask_count - 1;
    let mut admitted = Vec::with_capacity(request.rooms.len());
    for room in &request.rooms {
        request.cancel.check()?;
        let required = sorted_unique(&room.required);
        let mut room_masks = vec![false; mask_count];
        if required
            .iter()
            .all(|&member| room.allowed.get(member).copied().unwrap_or(false))
        {
            let bit_of = |member: usize| usize::from(bits.get(member).copied().unwrap_or(0));
            let bound = required
                .iter()
                .fold(0, |mask, &member| mask | bit_of(member));
            let non_common = required.len() - bound.count_ones() as usize;
            let allowed = common
                .iter()
                .filter(|&&member| room.allowed.get(member).copied().unwrap_or(false))
                .fold(0, |mask, &member| mask | bit_of(member));
            let conflicts: Vec<_> = request
                .forbidden_pairs
                .iter()
                .filter_map(|&(a, b)| {
                    (a != b
                        && (bit_of(a) != 0 || required.binary_search(&a).is_ok())
                        && (bit_of(b) != 0 || required.binary_search(&b).is_ok()))
                    .then(|| bit_of(a) | bit_of(b))
                })
                .collect();
            for (offset, sub) in submasks(allowed).enumerate() {
                if (offset & 255) == 0 {
                    request.cancel.check()?;
                }
                room_masks[sub] = sub & bound == bound
                    && sub.count_ones() as usize + non_common <= room.options.operator_capacity
                    && !conflicts.iter().any(|&pair| sub & pair == pair);
            }
        }
        admitted.push(room_masks);
    }
    let suffix = suffix_covers(&admitted, mask_count, &request.cancel)?;
    let mut prefix = vec![false; mask_count];
    prefix[0] = true;
    for (index, room_masks) in admitted.iter_mut().enumerate() {
        let next_prefix = cover_with_room(&prefix, room_masks, &request.cancel)?;
        for (sub, admitted) in room_masks.iter_mut().enumerate() {
            if *admitted {
                request.cancel.check()?;
                let rest = full ^ sub;
                *admitted = submasks(rest).any(|pre| prefix[pre] && suffix[index + 1][rest ^ pre]);
            }
        }
        prefix = next_prefix;
    }
    Ok(admitted)
}

fn room_combinations(
    room: &TradeAllocationRoom,
    forbidden: &[(usize, usize)],
    cancel: &crate::cancel::CancelToken,
    common: Option<(&[u16], &[bool])>,
) -> Result<Vec<SmallVec<[usize; 3]>>> {
    fn visit(
        available: &[usize],
        next: usize,
        room: &TradeAllocationRoom,
        forbidden: &[(usize, usize)],
        selected: &mut SmallVec<[usize; 3]>,
        required: &[usize],
        cancel: &crate::cancel::CancelToken,
        common: Option<(&[u16], &[bool])>,
        ticks: &mut usize,
        out: &mut Vec<SmallVec<[usize; 3]>>,
    ) -> Result<()> {
        *ticks += 1;
        if (*ticks & 255) == 0 {
            cancel.check()?;
        }
        if required.len() > room.options.operator_capacity - selected.len() {
            return Ok(());
        }
        if required.is_empty()
            && common.is_none_or(|(bits, admitted)| {
                admitted[usize::from(required_submask(selected, bits))]
            })
        {
            out.push(selected.clone());
        }
        if selected.len() == room.options.operator_capacity {
            return Ok(());
        }
        for offset in next..available.len() {
            let index = available[offset];
            if required.first().is_some_and(|required| index > *required) {
                break;
            }
            if forbidden.iter().any(|&(a, b)| {
                (index == a && selected.contains(&b)) || (index == b && selected.contains(&a))
            }) {
                continue;
            }
            selected.push(index);
            let remaining_required = if required.first() == Some(&index) {
                &required[1..]
            } else {
                required
            };
            visit(
                available,
                offset + 1,
                room,
                forbidden,
                selected,
                remaining_required,
                cancel,
                common,
                ticks,
                out,
            )?;
            selected.pop();
        }
        Ok(())
    }
    cancel.check()?;
    if common.is_some_and(|(_, admitted)| !admitted.iter().any(|&allowed| allowed)) {
        return Ok(Vec::new());
    }
    let available: Vec<_> = room
        .allowed
        .iter()
        .enumerate()
        .filter_map(|(index, allowed)| allowed.then_some(index))
        .collect();
    let required = sorted_unique(&room.required);
    if required.iter().any(|index| !available.contains(index)) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut ticks = 0usize;
    visit(
        &available,
        0,
        room,
        forbidden,
        &mut SmallVec::new(),
        &required,
        cancel,
        common,
        &mut ticks,
        &mut out,
    )?;
    Ok(out)
}

struct JointSearch<'a> {
    request: &'a TradeAllocationRequest,
    lists: &'a [Vec<Candidate<'a>>],
    can_cover_from: Option<&'a [Vec<bool>]>,
    after_capacity: &'a [usize],
    suffix: Vec<TradeAllocationScore>,
    used: Option<Vec<bool>>,
    selected: Vec<&'a [usize]>,
    best: &'a mut Option<TradeAllocationResult>,
    state: usize,
    nodes: usize,
}

impl JointSearch<'_> {
    fn record_best(&mut self, score: TradeAllocationScore) {
        *self.best = Some(TradeAllocationResult {
            state: self.state,
            rooms: self
                .selected
                .iter()
                .map(|members| SmallVec::from_slice(members))
                .collect(),
            score,
        });
    }

    fn visit(
        &mut self,
        room_index: usize,
        score: TradeAllocationScore,
        used_mask: u128,
        missing_req_mask: u16,
        missing_req_count: usize,
    ) -> Result<()> {
        self.nodes += 1;
        if (self.nodes & 255) == 0 {
            self.request.cancel.check()?;
        }
        if self
            .best
            .as_ref()
            .is_some_and(|best| score.plus(self.suffix[room_index]) <= best.score)
        {
            return Ok(());
        }
        if room_index == self.lists.len() {
            if missing_req_count == 0 {
                self.record_best(score);
            }
            return Ok(());
        }
        let next_room = room_index + 1;
        let last_room = next_room == self.lists.len();
        let next_cover = self.can_cover_from.map(|rows| &rows[next_room]);
        let need_here = missing_req_count.saturating_sub(self.after_capacity[room_index]);
        for candidate in &self.lists[room_index] {
            self.nodes += 1;
            if (self.nodes & 255) == 0 {
                self.request.cancel.check()?;
            }
            let next = score.add_room(self.request.rooms[room_index].order, candidate.score);
            if self
                .best
                .as_ref()
                .is_some_and(|best| next.plus(self.suffix[next_room]) <= best.score)
            {
                break;
            }
            let next_missing_mask = missing_req_mask ^ candidate.req_submask;
            let req_count = usize::from(candidate.req_count);
            if let Some(next_cover) = next_cover {
                if candidate.req_submask & !missing_req_mask != 0
                    || !next_cover[usize::from(next_missing_mask)]
                {
                    continue;
                }
            } else if req_count < need_here {
                continue;
            }
            let overlaps = match &self.used {
                Some(used) => candidate.members.iter().any(|&index| used[index]),
                None => candidate.member_mask & used_mask != 0,
            };
            if overlaps {
                continue;
            }
            self.selected.push(candidate.members);
            let next_missing_count = missing_req_count - req_count;
            // At the final room the cover or capacity check forces every
            // remaining requirement into this candidate. The existing order
            // makes the first strictly better completion the only winner here.
            if last_room && next_missing_count == 0 {
                self.record_best(next);
                self.selected.pop();
                break;
            }
            if let Some(used) = &mut self.used {
                for &index in candidate.members {
                    used[index] = true;
                }
            }
            self.visit(
                next_room,
                next,
                used_mask | candidate.member_mask,
                next_missing_mask,
                next_missing_count,
            )?;
            self.selected.pop();
            if let Some(used) = &mut self.used {
                for &index in candidate.members {
                    used[index] = false;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn search_trade_allocation(
    pool: &TradePool,
    table: &SkillTable,
    request: &TradeAllocationRequest,
) -> Result<TradeAllocationResult> {
    request.cancel.check()?;
    crate::trade::segment::ensure_trade_segments_loaded_for_table(table)?;
    let mut stage = crate::profile::start_solver_stage("search", "trade_allocation");
    let mut perf = crate::profile::start_search_perf(crate::profile::SearchOperation::Trade);
    let memo_key_started = Instant::now();
    let memo_key = super::memo::trade_allocation_key(pool, table, request)
        .ok()
        .flatten();
    let memo_key_elapsed = memo_key_started.elapsed();
    let cached_result = memo_key
        .as_deref()
        .and_then(super::memo::trade_allocation_get);
    perf.set_memo_lookup(
        memo_key_elapsed,
        memo_key.as_ref().map(|_| cached_result.is_some()),
    );
    if let Some(cached) = cached_result {
        perf.finish(0, 0, 0, 1, Default::default());
        let result = request.cancel.check().map(|()| cached);
        stage.record_result(&result);
        return result;
    }
    let prepare_started = Instant::now();
    let total_capacity: usize = request
        .rooms
        .iter()
        .map(|room| room.options.operator_capacity)
        .sum();
    let mut remaining_capacity = total_capacity;
    let after_capacity: Vec<_> = request
        .rooms
        .iter()
        .map(|room| {
            remaining_capacity -= room.options.operator_capacity;
            remaining_capacity
        })
        .collect();
    let pool_len = pool.entries.len();
    let use_member_masks = pool_len <= u128::BITS as usize;
    let mut common_required = request
        .states
        .first()
        .map_or_else(Vec::new, |state| sorted_unique(&state.required));
    for state in request.states.iter().skip(1) {
        if common_required.is_empty() {
            break;
        }
        request.cancel.check()?;
        common_required.retain(|member| state.required.contains(member));
    }
    if common_required.len() > total_capacity {
        perf.finish(
            0,
            0,
            0,
            0,
            crate::profile::SearchPhaseDurations {
                prepare: prepare_started.elapsed(),
                ..Default::default()
            },
        );
        let result = request.cancel.check().and_then(|()| {
            Err(Error::no_candidate(
                "no joint trade allocation under Plan bindings",
            ))
        });
        stage.record_result(&result);
        return result;
    }
    let common_filter = if (1..=MAX_REQUIRED_MASK_BITS).contains(&common_required.len()) {
        let bits = required_bits(&common_required, pool_len);
        let masks = completable_common(request, &common_required, &bits)?;
        Some((bits, masks))
    } else {
        None
    };
    let mut groups = Vec::<ScoreGroup>::new();
    let mut group_by_context = HashMap::new();
    let mut group_slots = Vec::<HashMap<SmallVec<[usize; 3]>, usize>>::new();
    let mut room_groups = Vec::with_capacity(request.rooms.len());
    let mut generated = 0u64;
    for (room_index, room) in request.rooms.iter().enumerate() {
        request.cancel.check()?;
        let context = room.options.allocation_score_context(room.order);
        let group_index = *group_by_context.entry(context).or_insert_with(|| {
            let index = groups.len();
            groups.push(ScoreGroup {
                representative_room: room_index,
                combinations: Vec::new(),
                lex_order: Vec::new(),
                room_slots: vec![Vec::new(); request.rooms.len()],
                other_capacity: Vec::new(),
            });
            group_slots.push(HashMap::new());
            index
        });
        let group = &mut groups[group_index];
        let common = common_filter
            .as_ref()
            .map(|(bits, masks)| (bits.as_slice(), masks[room_index].as_slice()));
        let combinations =
            room_combinations(room, &request.forbidden_pairs, &request.cancel, common)?;
        generated += combinations.len() as u64;
        let mut slots = Vec::with_capacity(combinations.len());
        for (idx, combo) in combinations.iter().enumerate() {
            if idx % 256 == 0 {
                request.cancel.check()?;
            }
            let slot = *group_slots[group_index]
                .entry(combo.clone())
                .or_insert_with(|| {
                    let slot = group.combinations.len();
                    group.combinations.push(combo.clone());
                    slot
                });
            slots.push(slot);
        }
        group.room_slots[room_index] = slots;
        room_groups.push(group_index);
    }
    drop(group_by_context);
    drop(group_slots);
    for group in &mut groups {
        request.cancel.check()?;
        group.lex_order = (0..group.combinations.len()).collect();
        super::cancellable_merge_sort_by(&mut group.lex_order, &request.cancel, &|&a, &b| {
            group.combinations[a].cmp(&group.combinations[b])
        })?;
        group.other_capacity = vec![0; group.combinations.len()];
        for (room_index, slots) in group.room_slots.iter().enumerate() {
            let capacity = total_capacity - request.rooms[room_index].options.operator_capacity;
            for (idx, &slot) in slots.iter().enumerate() {
                if idx % 256 == 0 {
                    request.cancel.check()?;
                }
                group.other_capacity[slot] = group.other_capacity[slot].max(capacity);
            }
        }
    }
    // Outer None means not evaluated yet; Some(None) caches a rejected score.
    // Capacity pruning can defer a stable combination's first evaluation beyond
    // the first state. Membership and feasibility are checked before cache use.
    let mut stable: Vec<Vec<Option<Option<Efficiency>>>> = groups
        .iter()
        .map(|group| vec![None; group.combinations.len()])
        .collect();
    let prepare = prepare_started.elapsed();
    let entry_masks = crate::pool::compute_trade_pool_static_predicates(pool, table);
    perf.mark_live_started();
    let counters = perf.hot_path_batch_counters();
    let mut best = None;
    let mut attempts = 0;
    let mut evaluated = 0;
    let mut evaluate = Default::default();
    let mut sort_topk = Default::default();
    for (state_index, state) in request.states.iter().enumerate() {
        request.cancel.check()?;
        let req_list = sorted_unique(&state.required);
        let required_count = req_list.len();
        if required_count > total_capacity {
            continue;
        }
        let mut required = vec![false; pool_len];
        for &member in &req_list {
            required[member] = true;
        }
        let req_bits =
            (required_count <= MAX_REQUIRED_MASK_BITS).then(|| required_bits(&req_list, pool_len));
        let scores_by_group: Vec<Vec<(Option<Efficiency>, bool)>> = groups
            .iter()
            .enumerate()
            .map(
                |(group_index, group)| -> Result<Vec<(Option<Efficiency>, bool)>> {
                    request.cancel.check()?;
                    let representative = &request.rooms[group.representative_room];
                    let mut options = representative.options.clone();
                    options.layout = Arc::clone(&state.layout);
                    let order = representative.order;
                    let started = Instant::now();
                    let scores: Vec<_> = group
                        .combinations
                        .par_iter()
                        .enumerate()
                        .map_init(
                            || crate::profile::start_hot_path_batch(Arc::clone(&counters)),
                            |_, (slot, combo)| -> Result<(Option<Efficiency>, bool)> {
                                request.cancel.check()?;
                                if combo.iter().any(|&member| !state.allowed[member]) {
                                    return Ok((None, false));
                                }
                                // Any completion must seat every remaining required
                                // member outside this room. In a full-required state
                                // this also removes every non-required roster member.
                                let minimum_required =
                                    required_count.saturating_sub(group.other_capacity[slot]);
                                if minimum_required > 0
                                    && combo.iter().filter(|&&member| required[member]).count()
                                        < minimum_required
                                {
                                    return Ok((None, false));
                                }
                                let varies = combo.iter().any(|&member| request.varying[member]);
                                if !varies {
                                    if let Some(score) = stable[group_index][slot] {
                                        return Ok((score, false));
                                    }
                                }
                                let score = if combo.is_empty() {
                                    Some(Efficiency::ZERO)
                                } else {
                                    options.solve_trade_combo_efficiency_with_masks(
                                        pool,
                                        Some(&entry_masks),
                                        table,
                                        order,
                                        combo,
                                    )?
                                };
                                Ok((score, !combo.is_empty()))
                            },
                        )
                        .try_fold(
                            Vec::new,
                            |mut acc, item: Result<(Option<Efficiency>, bool)>| -> Result<_> {
                                acc.push(item?);
                                Ok(acc)
                            },
                        )
                        .try_reduce(Vec::new, |mut left, mut right| {
                            request.cancel.check()?;
                            left.append(&mut right);
                            Ok(left)
                        })?;
                    evaluate += started.elapsed();
                    Ok(scores)
                },
            )
            .collect::<Result<Vec<_>>>()?;
        for (group_index, group) in groups.iter().enumerate() {
            request.cancel.check()?;
            for (slot, (score, solved)) in scores_by_group[group_index].iter().enumerate() {
                if (slot & 255) == 0 {
                    request.cancel.check()?;
                }
                attempts += u64::from(*solved);
                evaluated += u64::from(*solved && score.is_some());
                if *solved
                    && !group.combinations[slot]
                        .iter()
                        .any(|&member| request.varying[member])
                {
                    stable[group_index][slot] = Some(*score);
                }
            }
        }
        let started = Instant::now();
        // A room's sorted subset is the stable projection of this same total
        // order. Group members are unique, so the comparator has no equal keys.
        let sorted_by_group: Vec<Vec<(Reverse<Efficiency>, usize)>> = groups
            .iter()
            .enumerate()
            .map(|(group_index, group)| -> Result<_> {
                request.cancel.check()?;
                let mut sorted = Vec::new();
                for (rank, &slot) in group.lex_order.iter().enumerate() {
                    if (rank & 255) == 0 {
                        request.cancel.check()?;
                    }
                    if let Some(score) = scores_by_group[group_index][slot].0 {
                        sorted.push((Reverse(score), rank));
                    }
                }
                // The rank makes every key unique, including equal scores.
                // Preserving the exact traversal order while remaining cancellable.
                super::cancellable_merge_sort_by(&mut sorted, &request.cancel, &|a, b| a.cmp(b))?;
                Ok(sorted)
            })
            .collect::<Result<Vec<_>>>()?;
        let mask_count = req_bits.as_ref().map_or(1, |_| 1 << required_count);
        let mut present_submasks = req_bits
            .as_ref()
            .map(|_| vec![vec![false; mask_count]; request.rooms.len()]);
        let mut lists = Vec::with_capacity(request.rooms.len());
        for room_index in 0..request.rooms.len() {
            request.cancel.check()?;
            let group_index = room_groups[room_index];
            let group = &groups[group_index];
            let mut allowed_slots = vec![false; group.combinations.len()];
            let minimum_required = required_count.saturating_sub(
                total_capacity - request.rooms[room_index].options.operator_capacity,
            );
            for (idx, slot) in group.room_slots[room_index].iter().copied().enumerate() {
                if (idx & 255) == 0 {
                    request.cancel.check()?;
                }
                allowed_slots[slot] = minimum_required == 0
                    || group.combinations[slot]
                        .iter()
                        .filter(|&&member| required[member])
                        .count()
                        >= minimum_required;
            }
            let mut list = Vec::new();
            for (idx, &(Reverse(score), rank)) in sorted_by_group[group_index].iter().enumerate() {
                if (idx & 255) == 0 {
                    request.cancel.check()?;
                }
                let slot = group.lex_order[rank];
                if allowed_slots[slot] {
                    let members = &group.combinations[slot];
                    let req_submask = req_bits
                        .as_ref()
                        .map_or(0, |bits| required_submask(members, bits));
                    let req_count = if let Some(present) = &mut present_submasks {
                        present[room_index][usize::from(req_submask)] = true;
                        req_submask.count_ones() as u8
                    } else {
                        // Trade rooms contain at most three members.
                        members.iter().filter(|&&member| required[member]).count() as u8
                    };
                    let member_mask = if use_member_masks {
                        members
                            .iter()
                            .fold(0, |mask, &member| mask | (1u128 << member))
                    } else {
                        0
                    };
                    list.push(Candidate {
                        members,
                        score,
                        req_submask,
                        req_count,
                        member_mask,
                    });
                }
            }
            lists.push(list);
        }
        sort_topk += started.elapsed();
        if lists.iter().any(Vec::is_empty) {
            continue;
        }
        // Non-required overlaps remain the joint search's responsibility.
        let full_required_mask = mask_count - 1;
        let can_cover_from = if let Some(present) = present_submasks {
            let cover = suffix_covers(&present, mask_count, &request.cancel)?;
            if !cover[0][full_required_mask] {
                continue;
            }
            Some(cover)
        } else {
            None
        };
        let mut suffix = vec![TradeAllocationScore::default(); lists.len() + 1];
        for index in (0..lists.len()).rev() {
            suffix[index] =
                suffix[index + 1].add_room(request.rooms[index].order, lists[index][0].score);
        }
        JointSearch {
            request,
            lists: &lists,
            can_cover_from: can_cover_from.as_deref(),
            after_capacity: &after_capacity,
            suffix,
            used: (!use_member_masks).then(|| vec![false; pool_len]),
            selected: Vec::new(),
            best: &mut best,
            state: state_index,
            nodes: 0,
        }
        .visit(
            0,
            TradeAllocationScore::default(),
            0,
            full_required_mask as u16,
            required_count,
        )?;
    }
    perf.finish(
        generated,
        attempts,
        evaluated,
        u64::from(best.is_some()),
        crate::profile::SearchPhaseDurations {
            prepare,
            evaluate,
            sort_topk,
            ..Default::default()
        },
    );
    let result = match request.cancel.check() {
        Ok(()) => {
            best.ok_or_else(|| Error::no_candidate("no joint trade allocation under Plan bindings"))
        }
        Err(err) => Err(err),
    };
    if let (Some(key), Ok(ref ok_result)) = (memo_key, &result) {
        super::memo::trade_allocation_insert(key, ok_result);
    }
    let result = match request.cancel.check() {
        Ok(()) => result,
        Err(err) => Err(err),
    };
    stage.record_result(&result);
    result
}
