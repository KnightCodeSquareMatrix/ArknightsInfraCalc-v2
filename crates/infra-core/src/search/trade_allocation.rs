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
    pub gold: Efficiency,
    pub originium: Efficiency,
}

impl TradeAllocationScore {
    pub fn add_room(mut self, order: TradeOrderKind, efficiency: Efficiency) -> Self {
        if order.is_gold() {
            self.gold += efficiency;
        } else {
            self.originium += efficiency;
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

fn room_combinations(
    room: &TradeAllocationRoom,
    forbidden: &[(usize, usize)],
    cancel: &crate::cancel::CancelToken,
) -> Result<Vec<SmallVec<[usize; 3]>>> {
    fn visit(
        available: &[usize],
        next: usize,
        room: &TradeAllocationRoom,
        forbidden: &[(usize, usize)],
        selected: &mut SmallVec<[usize; 3]>,
        required: &[usize],
        cancel: &crate::cancel::CancelToken,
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
        if required.is_empty() {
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
                ticks,
                out,
            )?;
            selected.pop();
        }
        Ok(())
    }
    cancel.check()?;
    let available: Vec<_> = room
        .allowed
        .iter()
        .enumerate()
        .filter_map(|(index, allowed)| allowed.then_some(index))
        .collect();
    let mut required = room.required.clone();
    required.sort_unstable();
    required.dedup();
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
        &mut ticks,
        &mut out,
    )?;
    Ok(out)
}

struct JointSearch<'a> {
    request: &'a TradeAllocationRequest,
    lists: &'a [Vec<Candidate<'a>>],
    required: &'a [usize],
    suffix: Vec<TradeAllocationScore>,
    used: Vec<bool>,
    selected: Vec<&'a [usize]>,
    best: &'a mut Option<TradeAllocationResult>,
    state: usize,
    nodes: usize,
}

impl JointSearch<'_> {
    fn visit(&mut self, room_index: usize, score: TradeAllocationScore) -> Result<()> {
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
            if self.required.iter().all(|&index| self.used[index]) {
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
            return Ok(());
        }
        for candidate in &self.lists[room_index] {
            self.nodes += 1;
            if (self.nodes & 255) == 0 {
                self.request.cancel.check()?;
            }
            let next = score.add_room(self.request.rooms[room_index].order, candidate.score);
            if self
                .best
                .as_ref()
                .is_some_and(|best| next.plus(self.suffix[room_index + 1]) <= best.score)
            {
                break;
            }
            if candidate.members.iter().any(|&index| self.used[index]) {
                continue;
            }
            for &index in candidate.members {
                self.used[index] = true;
            }
            self.selected.push(candidate.members);
            self.visit(room_index + 1, next)?;
            self.selected.pop();
            for &index in candidate.members {
                self.used[index] = false;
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
        let result = Ok(cached);
        stage.record_result(&result);
        return result;
    }
    let prepare_started = Instant::now();
    let total_capacity: usize = request
        .rooms
        .iter()
        .map(|room| room.options.operator_capacity)
        .sum();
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
        let combinations = room_combinations(room, &request.forbidden_pairs, &request.cancel)?;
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
        cancellable_merge_sort_by(&mut group.lex_order, &request.cancel, &|&a, &b| {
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
        let mut required = vec![false; pool.entries.len()];
        for &member in &state.required {
            required[member] = true;
        }
        let required_count = required.iter().filter(|&&value| value).count();
        if required_count > total_capacity {
            continue;
        }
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
                                    )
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
                cancellable_merge_sort_by(&mut sorted, &request.cancel, &|a, b| a.cmp(b))?;
                Ok(sorted)
            })
            .collect::<Result<Vec<_>>>()?;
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
                    list.push(Candidate {
                        members: &group.combinations[slot],
                        score,
                    });
                }
            }
            lists.push(list);
        }
        sort_topk += started.elapsed();
        if lists.iter().any(Vec::is_empty) {
            continue;
        }
        let mut suffix = vec![TradeAllocationScore::default(); lists.len() + 1];
        for index in (0..lists.len()).rev() {
            suffix[index] =
                suffix[index + 1].add_room(request.rooms[index].order, lists[index][0].score);
        }
        JointSearch {
            request,
            lists: &lists,
            required: &state.required,
            suffix,
            used: vec![false; pool.entries.len()],
            selected: Vec::new(),
            best: &mut best,
            state: state_index,
            nodes: 0,
        }
        .visit(0, TradeAllocationScore::default())?;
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
    let result =
        best.ok_or_else(|| Error::no_candidate("no joint trade allocation under Plan bindings"));
    if let (Some(key), Ok(ref ok_result)) = (memo_key, &result) {
        super::memo::trade_allocation_insert(key, ok_result);
    }
    stage.record_result(&result);
    result
}

fn cancellable_merge_sort_by<T: Copy, F>(
    slice: &mut [T],
    cancel: &crate::cancel::CancelToken,
    cmp: &F,
) -> Result<()>
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    cancel.check()?;
    let len = slice.len();
    if len <= 1 {
        return Ok(());
    }
    let mut scratch = slice.to_vec();
    cancellable_merge_sort_impl(slice, &mut scratch, cancel, cmp)
}

fn cancellable_merge_sort_impl<T: Copy, F>(
    slice: &mut [T],
    scratch: &mut [T],
    cancel: &crate::cancel::CancelToken,
    cmp: &F,
) -> Result<()>
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    cancel.check()?;
    let len = slice.len();
    if len <= 32 {
        for i in 1..len {
            let val = slice[i];
            let mut j = i;
            while j > 0 && cmp(&slice[j - 1], &val).is_gt() {
                slice[j] = slice[j - 1];
                j -= 1;
            }
            slice[j] = val;
        }
        return Ok(());
    }
    let mid = len / 2;
    let (left_scratch, right_scratch) = scratch.split_at_mut(mid);
    cancellable_merge_sort_impl(&mut slice[..mid], left_scratch, cancel, cmp)?;
    cancellable_merge_sort_impl(&mut slice[mid..], right_scratch, cancel, cmp)?;
    let (left, right) = slice.split_at(mid);
    let mut i = 0;
    let mut j = 0;
    let mut k = 0;
    while i < left.len() && j < right.len() {
        if k & 255 == 0 {
            cancel.check()?;
        }
        if cmp(&left[i], &right[j]).is_le() {
            scratch[k] = left[i];
            i += 1;
        } else {
            scratch[k] = right[j];
            j += 1;
        }
        k += 1;
    }
    if i < left.len() {
        scratch[k..len].copy_from_slice(&left[i..]);
    } else if j < right.len() {
        scratch[k..len].copy_from_slice(&right[j..]);
    }
    slice.copy_from_slice(&scratch[..len]);
    Ok(())
}
