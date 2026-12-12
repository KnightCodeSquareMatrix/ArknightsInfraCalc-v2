//! Dual-format output sinks (v1 legacy & v2 native compact indexed) shared by the
//! pure event-driven mood simulation kernel.

use std::collections::{BTreeMap, HashMap};

use crate::contracts::{
    MoodEventKind, MoodIdleCandidate, MoodIdleCandidateV2, MoodIdleDormOperator,
    MoodIdleDormOption, MoodIdleDormOptionV2, MoodOperatorMoodPairV2, MoodOperatorTrackV2,
    MoodPointRateOverrideV2, MoodRateItemV2, MoodRateLedgerV2, MoodRateSide, MoodRoomAssignmentV2,
    MoodRoomSegmentV2, MoodSimulateResponse, MoodSimulateV2Response, MoodTimelineEvent,
    MoodTimelineEventV2, MoodTimelinePoint, MoodTimelineSegment, MoodTrackPieceV2,
    MOOD_SIMULATE_V2_SCHEMA_VERSION,
};
use crate::error::Result;

use super::catalog::{ExactRateLedger, SimOp, SimWorld};
use super::engine::{
    clone_moods_checked, clone_rooms_checked, commit_timeline_point, emit_boundary_hit_events,
    event_header_cost, exact_ledgers_equal, ledgers_to_contract_checked, locate_room_index,
    push_idle_skipped_event, snapshot_all_moods_checked, snapshot_moods_checked,
    snapshot_rooms_checked,
};
use super::expansion::SimBudget;

#[inline]
fn norm_f64(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

#[inline]
fn rate_side_tag(side: MoodRateSide) -> u8 {
    match side {
        MoodRateSide::Consume => 0,
        MoodRateSide::Recover => 1,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RateItemKeyV2 {
    rule_id: String,
    side: u8,
    label: String,
    delta_bits: u64,
    scope: String,
    owner: Option<usize>,
    skill: Option<String>,
    applied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LedgerKeyV2 {
    c_bits: u64,
    r_bits: u64,
    n_bits: u64,
    items: Vec<RateItemKeyV2>,
}

fn append_v2_piece(pieces: &mut Vec<MoodTrackPieceV2>, piece: MoodTrackPieceV2) -> bool {
    let (start, end, m0, m1, ledger) = piece;
    if let Some(prev) = pieces.last_mut() {
        let (t0, t1, pm0, pm1, prev_ledger) = *prev;
        if t1 == start
            && pm1 == m0
            && prev_ledger == ledger
            && (pm0 == pm1) == (m0 == m1)
            && (m0 - (pm0 + (m1 - pm0) * (start - t0) / (end - t0))).abs() <= 1e-9
        {
            prev.1 = end;
            prev.3 = m1;
            return false;
        }
    }
    pieces.push(piece);
    true
}

pub(crate) struct V1Sink {
    pub(crate) names: Vec<String>,
    pub(crate) points: Vec<MoodTimelinePoint>,
    pub(crate) events: Vec<MoodTimelineEvent>,
    pub(crate) segments: Vec<MoodTimelineSegment>,
    pub(crate) idle_candidates: Vec<MoodIdleCandidate>,
    pub(crate) cycle_ends: Vec<BTreeMap<String, f64>>,
    pub(crate) prev_rooms: BTreeMap<String, Vec<String>>,
    pub(crate) current_rooms: BTreeMap<String, Vec<String>>,
    pub(crate) last_seg_exact_rates: Option<BTreeMap<String, ExactRateLedger>>,
}

impl V1Sink {
    pub(crate) fn new(ops: &[SimOp], cycles: u8, budget: &mut SimBudget) -> Result<Self> {
        let names_bytes: u64 = ops
            .iter()
            .map(|o| (std::mem::size_of::<String>() as u64).saturating_add(o.name.len() as u64))
            .sum();
        budget.consume_output_with_bytes(ops.len() as u64, names_bytes)?;
        let names: Vec<String> = ops.iter().map(|o| o.name.clone()).collect();
        Ok(Self {
            names,
            points: Vec::new(),
            events: Vec::new(),
            segments: Vec::new(),
            idle_candidates: Vec::new(),
            cycle_ends: Vec::with_capacity(cycles as usize),
            prev_rooms: BTreeMap::new(),
            current_rooms: BTreeMap::new(),
            last_seg_exact_rates: None,
        })
    }

    pub(crate) fn finish(
        self,
        input_version: String,
        total_hours: f64,
        effective_dorm_locks: Vec<String>,
        warnings: Vec<String>,
        elapsed_ms: u64,
        budget: &mut SimBudget,
    ) -> Result<MoodSimulateResponse> {
        let bp_cap = self
            .segments
            .len()
            .saturating_mul(2)
            .saturating_add(self.events.len())
            .saturating_add(2);
        budget.ensure_output_fits(
            bp_cap as u64,
            (bp_cap as u64).saturating_mul(std::mem::size_of::<f64>() as u64),
        )?;
        let mut bp_times: Vec<f64> = Vec::with_capacity(bp_cap);
        bp_times.push(0.0);
        bp_times.push(total_hours);
        for seg in &self.segments {
            bp_times.push(seg.start);
            bp_times.push(seg.end);
        }
        for ev in &self.events {
            bp_times.push(ev.time);
        }
        bp_times.sort_by(f64::total_cmp);
        let mut breakpoints: Vec<f64> = Vec::with_capacity(bp_times.len());
        for t in bp_times {
            if breakpoints.last().is_none_or(|&prev| t > prev) {
                breakpoints.push(t);
            }
        }
        budget.consume_output_with_bytes(
            breakpoints.len() as u64,
            (breakpoints.len() as u64).saturating_mul(std::mem::size_of::<f64>() as u64),
        )?;

        Ok(MoodSimulateResponse {
            input_version,
            names: self.names,
            total_hours,
            breakpoints,
            points: self.points,
            events: self.events,
            segments: self.segments,
            idle_candidates: self.idle_candidates,
            cycle_ends: self.cycle_ends,
            effective_dorm_locks,
            warnings,
            elapsed_ms,
        })
    }
}

pub(crate) struct V2Sink {
    operators: Vec<String>,
    op_index: HashMap<String, usize>,
    rooms: Vec<String>,
    rate_ledgers: Vec<MoodRateLedgerV2>,
    ledger_intern: HashMap<LedgerKeyV2, usize>,
    tracks_pieces: Vec<Vec<MoodTrackPieceV2>>,
    has_point_rate: Vec<bool>,
    point_snapshots: Vec<(f64, Vec<(usize, usize)>)>,
    room_segments: Vec<MoodRoomSegmentV2>,
    events: Vec<MoodTimelineEventV2>,
    cycle_ends: Vec<Vec<MoodOperatorMoodPairV2>>,
    idle_candidates: Vec<MoodIdleCandidateV2>,
    step_ledger_buf: Vec<usize>,
    step_touched_ops: Vec<usize>,
    prev_moods_buf: Vec<f64>,
}

impl V2Sink {
    pub(crate) fn new(
        ops: &[SimOp],
        name_to_id: &HashMap<String, usize>,
        layout_rooms: &[crate::contracts::ContractRoomBlueprint],
        cycles: u8,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        let ops_bytes: u64 = ops
            .iter()
            .map(|o| (std::mem::size_of::<String>() as u64).saturating_add(o.name.len() as u64))
            .sum();
        budget.consume_output_with_bytes(ops.len() as u64, ops_bytes)?;
        let rooms_bytes: u64 = layout_rooms
            .iter()
            .map(|r| (std::mem::size_of::<String>() as u64).saturating_add(r.id.len() as u64))
            .sum();
        budget.consume_output_with_bytes(layout_rooms.len() as u64, rooms_bytes)?;
        budget.consume_output_with_bytes(1, std::mem::size_of::<MoodRateLedgerV2>() as u64)?;

        let op_count = ops.len();
        Ok(Self {
            operators: ops.iter().map(|o| o.name.clone()).collect(),
            op_index: name_to_id.clone(),
            rooms: layout_rooms.iter().map(|r| r.id.clone()).collect(),
            rate_ledgers: vec![MoodRateLedgerV2 {
                c: 0.0,
                r: 0.0,
                n: 0.0,
                items: Vec::new(),
            }],
            ledger_intern: HashMap::new(),
            tracks_pieces: vec![Vec::new(); op_count],
            has_point_rate: vec![false; op_count],
            point_snapshots: Vec::new(),
            room_segments: Vec::new(),
            events: Vec::new(),
            cycle_ends: Vec::with_capacity(cycles as usize),
            idle_candidates: Vec::new(),
            step_ledger_buf: vec![0; op_count],
            step_touched_ops: Vec::new(),
            prev_moods_buf: ops.iter().map(|o| o.mood).collect(),
        })
    }

    fn intern_op(&mut self, name: &str, budget: &mut SimBudget) -> Result<usize> {
        if let Some(&id) = self.op_index.get(name) {
            return Ok(id);
        }
        budget.consume_output_with_bytes(
            1,
            (std::mem::size_of::<String>() as u64).saturating_add(name.len() as u64),
        )?;
        let id = self.operators.len();
        self.operators.push(name.to_string());
        self.op_index.insert(name.to_string(), id);
        Ok(id)
    }

    fn intern_ledger(&mut self, exact: &ExactRateLedger, budget: &mut SimBudget) -> Result<usize> {
        let c = norm_f64(exact.consume);
        let r = norm_f64(exact.recover);
        let n = norm_f64(exact.net);
        if c == 0.0 && r == 0.0 && n == 0.0 && exact.items.is_empty() {
            return Ok(0);
        }
        let mut items = Vec::with_capacity(exact.items.len());
        let mut key_items = Vec::with_capacity(exact.items.len());
        for item in &exact.items {
            let delta = norm_f64(item.delta);
            let owner = match item.owner.as_ref() {
                Some(owner_name) => Some(self.intern_op(owner_name.as_str(), budget)?),
                None => None,
            };
            let skill = item.skill.as_ref().map(|s| s.as_str().to_string());
            let rule_id = item.rule_id.as_str().to_string();
            let label = item.label.as_str().to_string();
            let scope = item.scope.as_str().to_string();
            key_items.push(RateItemKeyV2 {
                rule_id: rule_id.clone(),
                side: rate_side_tag(item.side),
                label: label.clone(),
                delta_bits: delta.to_bits(),
                scope: scope.clone(),
                owner,
                skill: skill.clone(),
                applied: item.applied,
            });
            items.push(MoodRateItemV2 {
                rule_id,
                side: item.side,
                label,
                delta,
                scope,
                owner,
                skill,
                applied: item.applied,
            });
        }
        let key = LedgerKeyV2 {
            c_bits: c.to_bits(),
            r_bits: r.to_bits(),
            n_bits: n.to_bits(),
            items: key_items,
        };
        if let Some(&id) = self.ledger_intern.get(&key) {
            return Ok(id);
        }
        let item_bytes: u64 = items
            .iter()
            .map(|it| {
                (std::mem::size_of::<MoodRateItemV2>() as u64)
                    .saturating_add(it.rule_id.len() as u64)
                    .saturating_add(it.label.len() as u64)
                    .saturating_add(it.scope.len() as u64)
                    .saturating_add(it.skill.as_ref().map_or(0, |s| s.len() as u64))
            })
            .sum();
        budget.consume_output_with_bytes(
            1 + items.len() as u64,
            (std::mem::size_of::<MoodRateLedgerV2>() as u64).saturating_add(item_bytes),
        )?;
        let id = self.rate_ledgers.len();
        self.rate_ledgers.push(MoodRateLedgerV2 { c, r, n, items });
        self.ledger_intern.insert(key, id);
        Ok(id)
    }
}

impl V2Sink {
    fn push_event_v2(
        &mut self,
        time: f64,
        cycle: u8,
        shift: usize,
        kind: MoodEventKind,
        op: Option<usize>,
        target: Option<String>,
        room: Option<usize>,
        reason: Option<String>,
        budget: &mut SimBudget,
    ) -> Result<()> {
        let bytes = (std::mem::size_of::<MoodTimelineEventV2>() as u64)
            .saturating_add(target.as_ref().map_or(0, |s| s.len() as u64))
            .saturating_add(reason.as_ref().map_or(0, |s| s.len() as u64));
        budget.consume_output_with_bytes(1, bytes)?;
        let seq = self.events.len();
        self.events.push(MoodTimelineEventV2 {
            seq,
            time,
            cycle,
            shift,
            kind,
            op,
            target,
            room,
            reason,
        });
        Ok(())
    }

    pub(crate) fn finish(
        mut self,
        ops: &[SimOp],
        input_version: String,
        total_hours: f64,
        effective_dorm_locks: Vec<String>,
        warnings: Vec<String>,
        elapsed_ms: u64,
        budget: &mut SimBudget,
    ) -> Result<MoodSimulateV2Response> {
        let mut tracks: Vec<MoodOperatorTrackV2> = Vec::new();
        for op in ops {
            let op_id = op.id;
            let pieces = std::mem::take(&mut self.tracks_pieces[op_id]);
            let final_mood = norm_f64(op.mood);
            let end_baseline = match pieces.last() {
                Some(last) if last.1 == total_hours => last.3,
                _ => 24.0,
            };
            let end_mood = if (final_mood - end_baseline).abs() > 1e-12 {
                Some(final_mood)
            } else {
                None
            };
            if pieces.is_empty() && end_mood.is_none() && !self.has_point_rate[op_id] {
                continue;
            }
            let mut overrides: Vec<MoodPointRateOverrideV2> = Vec::new();
            let mut cursor = 0usize;
            for (time, snap_rates) in &self.point_snapshots {
                let time = *time;
                while cursor < pieces.len() {
                    let end = pieces[cursor].1;
                    if end > time || (end == time && time == total_hours) {
                        break;
                    }
                    cursor += 1;
                }
                let default_ledger = pieces
                    .get(cursor)
                    .filter(|p| p.0 <= time && (time < total_hours || p.1 == time))
                    .map_or(0, |p| p.4);
                let point_ledger = snap_rates
                    .binary_search_by_key(&op_id, |&(oid, _)| oid)
                    .map_or(0, |idx| snap_rates[idx].1);
                if point_ledger != default_ledger {
                    overrides.push((time, point_ledger));
                }
            }
            let has_non_trivial_piece = pieces
                .iter()
                .any(|&(_, _, m0, m1, ledger)| m0 != 24.0 || m1 != 24.0 || ledger != 0);
            if end_mood.is_none() && overrides.is_empty() && !has_non_trivial_piece {
                continue;
            }
            if !overrides.is_empty() {
                budget.consume_output_with_bytes(
                    overrides.len() as u64,
                    (overrides.len() as u64)
                        .saturating_mul(std::mem::size_of::<MoodPointRateOverrideV2>() as u64),
                )?;
            }
            budget
                .consume_output_with_bytes(1, std::mem::size_of::<MoodOperatorTrackV2>() as u64)?;
            tracks.push(MoodOperatorTrackV2 {
                op: op_id,
                pieces,
                end_mood,
                point_rate_overrides: (!overrides.is_empty()).then_some(overrides),
            });
        }

        Ok(MoodSimulateV2Response {
            schema_version: MOOD_SIMULATE_V2_SCHEMA_VERSION,
            input_version,
            total_hours,
            operators: self.operators,
            rooms: self.rooms,
            rate_ledgers: self.rate_ledgers,
            tracks,
            room_segments: self.room_segments,
            events: self.events,
            cycle_ends: self.cycle_ends,
            idle_candidates: self.idle_candidates,
            effective_dorm_locks,
            warnings,
            elapsed_ms,
        })
    }
}

pub(crate) enum SimSink {
    V1(V1Sink),
    V2(V2Sink),
}

pub(crate) struct V1PreSwapSnapshot {
    moods_before: BTreeMap<String, f64>,
}

pub(crate) struct V1PreIdleSnapshot {
    rooms_before: BTreeMap<String, Vec<String>>,
    moods_now: BTreeMap<String, f64>,
}

impl SimSink {
    pub(crate) fn begin_shift(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        time: f64,
        cycle: u8,
        shift: usize,
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let initial_rooms = snapshot_rooms_checked(world, ops, budget)?;
                let moods_snap = snapshot_moods_checked(ops, budget)?;
                budget.consume_output_with_bytes(
                    1,
                    std::mem::size_of::<MoodTimelineEvent>() as u64,
                )?;
                let moods_before = clone_moods_checked(&moods_snap, budget)?;
                let rooms_before = std::mem::take(&mut v1.prev_rooms);
                let rooms_after = clone_rooms_checked(&initial_rooms, budget)?;
                let seq = v1.events.len();
                v1.events.push(MoodTimelineEvent {
                    seq,
                    time,
                    cycle,
                    shift,
                    kind: MoodEventKind::ShiftChange,
                    operator: String::new(),
                    target: None,
                    room: None,
                    reason: None,
                    moods_before,
                    moods_after: moods_snap,
                    rooms_before,
                    rooms_after,
                });
                v1.current_rooms = initial_rooms;
                v1.last_seg_exact_rates = None;
                Ok(())
            }
            SimSink::V2(v2) => v2.push_event_v2(
                time,
                cycle,
                shift,
                MoodEventKind::ShiftChange,
                None,
                None,
                None,
                None,
                budget,
            ),
        }
    }

    pub(crate) fn finish_shift_setup(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        budget: &mut SimBudget,
    ) -> Result<()> {
        if let SimSink::V1(v1) = self {
            let rooms_map = snapshot_rooms_checked(world, ops, budget)?;
            v1.prev_rooms = clone_rooms_checked(&rooms_map, budget)?;
            v1.current_rooms = rooms_map;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_swap_skipped(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        o_id: usize,
        target: Option<&str>,
        room_idx: Option<usize>,
        reason: &str,
        time: f64,
        cycle: u8,
        shift: usize,
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let room_id = room_idx.map(|r_idx| world.rooms[r_idx].id.clone());
                let (ev_items, ev_bytes) =
                    event_header_cost(&ops[o_id].name, target, room_id.as_deref(), Some(reason));
                budget.consume_output_with_bytes(ev_items, ev_bytes)?;
                let moods_snap = snapshot_moods_checked(ops, budget)?;
                let moods_before = clone_moods_checked(&moods_snap, budget)?;
                let rooms_before = clone_rooms_checked(&v1.current_rooms, budget)?;
                let rooms_after = clone_rooms_checked(&v1.current_rooms, budget)?;
                let seq = v1.events.len();
                v1.events.push(MoodTimelineEvent {
                    seq,
                    time,
                    cycle,
                    shift,
                    kind: MoodEventKind::Skipped,
                    operator: ops[o_id].name.clone(),
                    target: target.map(str::to_string),
                    room: room_id,
                    reason: Some(reason.to_string()),
                    moods_before,
                    moods_after: moods_snap,
                    rooms_before,
                    rooms_after,
                });
                Ok(())
            }
            SimSink::V2(v2) => v2.push_event_v2(
                time,
                cycle,
                shift,
                MoodEventKind::Skipped,
                Some(o_id),
                target.map(str::to_string),
                room_idx,
                Some(reason.to_string()),
                budget,
            ),
        }
    }

    pub(crate) fn capture_pre_swap(
        &mut self,
        ops: &[SimOp],
        budget: &mut SimBudget,
    ) -> Result<Option<V1PreSwapSnapshot>> {
        match self {
            SimSink::V1(_) => Ok(Some(V1PreSwapSnapshot {
                moods_before: snapshot_moods_checked(ops, budget)?,
            })),
            SimSink::V2(_) => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_swap_entry(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        o_id: usize,
        tid: usize,
        swap_room_idx: usize,
        time: f64,
        cycle: u8,
        shift: usize,
        pre_swap: Option<V1PreSwapSnapshot>,
        boundary_hits: &[(usize, MoodEventKind)],
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let swap_room_id = world.rooms[swap_room_idx].id.clone();
                let (ev_items, ev_bytes) = event_header_cost(
                    &ops[o_id].name,
                    Some(ops[tid].name.as_str()),
                    Some(swap_room_id.as_str()),
                    None,
                );
                budget.consume_output_with_bytes(ev_items, ev_bytes)?;
                let moods_before = match pre_swap {
                    Some(s) => s.moods_before,
                    None => snapshot_moods_checked(ops, budget)?,
                };
                let moods_after = snapshot_moods_checked(ops, budget)?;
                let rooms_before = clone_rooms_checked(&v1.current_rooms, budget)?;
                let rooms_after = clone_rooms_checked(&v1.current_rooms, budget)?;
                let seq = v1.events.len();
                v1.events.push(MoodTimelineEvent {
                    seq,
                    time,
                    cycle,
                    shift,
                    kind: MoodEventKind::Entry,
                    operator: ops[o_id].name.clone(),
                    target: Some(ops[tid].name.clone()),
                    room: Some(swap_room_id),
                    reason: None,
                    moods_before,
                    moods_after: clone_moods_checked(&moods_after, budget)?,
                    rooms_before,
                    rooms_after,
                });
                if !boundary_hits.is_empty() {
                    emit_boundary_hit_events(
                        world,
                        ops,
                        boundary_hits,
                        time,
                        cycle,
                        shift,
                        &moods_after,
                        &v1.current_rooms,
                        &mut v1.events,
                        budget,
                    )?;
                }
                Ok(())
            }
            SimSink::V2(v2) => {
                v2.push_event_v2(
                    time,
                    cycle,
                    shift,
                    MoodEventKind::Entry,
                    Some(o_id),
                    Some(ops[tid].name.clone()),
                    Some(swap_room_idx),
                    None,
                    budget,
                )?;
                for &(oid, kind) in boundary_hits {
                    let room_idx = locate_room_index(world, oid);
                    v2.push_event_v2(
                        time,
                        cycle,
                        shift,
                        kind,
                        Some(oid),
                        None,
                        room_idx,
                        None,
                        budget,
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl SimSink {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_idle_candidate(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        o_id: usize,
        dorm_indices: &[usize],
        cycle: u8,
        shift: usize,
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let idle_opt_items: u64 = 1 + dorm_indices
                    .iter()
                    .map(|&idx| 1 + world.rooms[idx].op_ids.len() as u64)
                    .sum::<u64>();
                let idle_opt_bytes: u64 = (std::mem::size_of::<MoodIdleCandidate>() as u64)
                    .saturating_add(ops[o_id].name.len() as u64)
                    .saturating_add(
                        dorm_indices
                            .iter()
                            .map(|&idx| {
                                let r = &world.rooms[idx];
                                (std::mem::size_of::<MoodIdleDormOption>() as u64)
                                    .saturating_add(r.id.len() as u64)
                                    .saturating_add(
                                        r.op_ids
                                            .iter()
                                            .map(|&pid| {
                                                (std::mem::size_of::<MoodIdleDormOperator>() as u64)
                                                    .saturating_add(ops[pid].name.len() as u64)
                                            })
                                            .sum::<u64>(),
                                    )
                            })
                            .sum::<u64>(),
                    );
                budget.consume_output_with_bytes(idle_opt_items, idle_opt_bytes)?;
                let options: Vec<MoodIdleDormOption> = dorm_indices
                    .iter()
                    .map(|&r_idx| {
                        let r = &world.rooms[r_idx];
                        MoodIdleDormOption {
                            room: r.id.clone(),
                            free: r.has_available_bed(),
                            operators: r
                                .op_ids
                                .iter()
                                .map(|&pid| MoodIdleDormOperator {
                                    name: ops[pid].name.clone(),
                                    mood: ops[pid].mood,
                                })
                                .collect(),
                        }
                    })
                    .collect();
                v1.idle_candidates.push(MoodIdleCandidate {
                    cycle,
                    shift,
                    operator: ops[o_id].name.clone(),
                    mood: ops[o_id].mood,
                    room: None,
                    options,
                });
                Ok(())
            }
            SimSink::V2(v2) => {
                let idle_opt_items: u64 = 1 + dorm_indices
                    .iter()
                    .map(|&idx| 1 + world.rooms[idx].op_ids.len() as u64)
                    .sum::<u64>();
                let idle_opt_bytes: u64 = (std::mem::size_of::<MoodIdleCandidateV2>() as u64)
                    .saturating_add(
                        dorm_indices
                            .iter()
                            .map(|&idx| {
                                (std::mem::size_of::<MoodIdleDormOptionV2>() as u64).saturating_add(
                                    (world.rooms[idx].op_ids.len() as u64).saturating_mul(
                                        std::mem::size_of::<MoodOperatorMoodPairV2>() as u64,
                                    ),
                                )
                            })
                            .sum::<u64>(),
                    );
                budget.consume_output_with_bytes(idle_opt_items, idle_opt_bytes)?;
                let options: Vec<MoodIdleDormOptionV2> = dorm_indices
                    .iter()
                    .map(|&r_idx| {
                        let r = &world.rooms[r_idx];
                        MoodIdleDormOptionV2 {
                            room: r_idx,
                            free: r.has_available_bed(),
                            ops: r
                                .op_ids
                                .iter()
                                .map(|&pid| (pid, norm_f64(ops[pid].mood)))
                                .collect(),
                        }
                    })
                    .collect();
                v2.idle_candidates.push(MoodIdleCandidateV2 {
                    cycle,
                    shift,
                    op: o_id,
                    mood: norm_f64(ops[o_id].mood),
                    room: None,
                    options,
                });
                Ok(())
            }
        }
    }

    pub(crate) fn capture_pre_idle(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        budget: &mut SimBudget,
    ) -> Result<Option<V1PreIdleSnapshot>> {
        match self {
            SimSink::V1(_) => Ok(Some(V1PreIdleSnapshot {
                rooms_before: snapshot_rooms_checked(world, ops, budget)?,
                moods_now: snapshot_moods_checked(ops, budget)?,
            })),
            SimSink::V2(_) => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_idle_skipped(
        &mut self,
        ops: &[SimOp],
        o_id: usize,
        target: Option<String>,
        reason: &str,
        time: f64,
        cycle: u8,
        shift: usize,
        pre_idle: Option<V1PreIdleSnapshot>,
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let Some(snap) = pre_idle else {
                    return Ok(());
                };
                push_idle_skipped_event(
                    &mut v1.events,
                    time,
                    cycle,
                    shift,
                    &ops[o_id].name,
                    target,
                    reason,
                    &snap.moods_now,
                    &snap.rooms_before,
                    budget,
                )
            }
            SimSink::V2(v2) => v2.push_event_v2(
                time,
                cycle,
                shift,
                MoodEventKind::Skipped,
                Some(o_id),
                target,
                None,
                Some(reason.to_string()),
                budget,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_idle_placed(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        o_id: usize,
        target_dorm_idx: usize,
        time: f64,
        cycle: u8,
        shift: usize,
        pre_idle: Option<V1PreIdleSnapshot>,
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let target_room_id = &world.rooms[target_dorm_idx].id;
                let (ev_items, ev_bytes) =
                    event_header_cost(&ops[o_id].name, None, Some(target_room_id.as_str()), None);
                budget.consume_output_with_bytes(ev_items, ev_bytes)?;
                let (rooms_before, moods_now) = match pre_idle {
                    Some(snap) => (snap.rooms_before, snap.moods_now),
                    None => (
                        snapshot_rooms_checked(world, ops, budget)?,
                        snapshot_moods_checked(ops, budget)?,
                    ),
                };
                let moods_before = clone_moods_checked(&moods_now, budget)?;
                let rooms_after = snapshot_rooms_checked(world, ops, budget)?;
                let seq = v1.events.len();
                v1.events.push(MoodTimelineEvent {
                    seq,
                    time,
                    cycle,
                    shift,
                    kind: MoodEventKind::Idle,
                    operator: ops[o_id].name.clone(),
                    target: None,
                    room: Some(target_room_id.clone()),
                    reason: None,
                    moods_before,
                    moods_after: moods_now,
                    rooms_before,
                    rooms_after,
                });
                Ok(())
            }
            SimSink::V2(v2) => v2.push_event_v2(
                time,
                cycle,
                shift,
                MoodEventKind::Idle,
                Some(o_id),
                None,
                Some(target_dorm_idx),
                None,
                budget,
            ),
        }
    }

    pub(crate) fn commit_point(
        &mut self,
        ops: &[SimOp],
        t: f64,
        point_ledgers: &BTreeMap<String, ExactRateLedger>,
        budget: &mut SimBudget,
    ) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                let point_moods = snapshot_moods_checked(ops, budget)?;
                let point_contract = ledgers_to_contract_checked(point_ledgers, budget)?;
                commit_timeline_point(&mut v1.points, t, point_moods, point_contract, budget)
            }
            SimSink::V2(v2) => {
                let mut rates: Vec<(usize, usize)> = Vec::with_capacity(point_ledgers.len());
                for (op_name, exact) in point_ledgers {
                    let Some(&op_id) = v2.op_index.get(op_name) else {
                        continue;
                    };
                    let ledger_id = v2.intern_ledger(exact, budget)?;
                    if ledger_id != 0 {
                        if op_id < v2.has_point_rate.len() {
                            v2.has_point_rate[op_id] = true;
                        }
                        rates.push((op_id, ledger_id));
                    }
                }
                rates.sort_unstable_by_key(|&(oid, _)| oid);
                if let Some(last) = v2.point_snapshots.last_mut() {
                    if last.0 == t {
                        last.1 = rates;
                        return Ok(());
                    }
                }
                budget.consume_output_with_bytes(
                    1 + rates.len() as u64,
                    (std::mem::size_of::<(f64, Vec<(usize, usize)>)>() as u64).saturating_add(
                        (rates.len() as u64)
                            .saturating_mul(std::mem::size_of::<(usize, usize)>() as u64),
                    ),
                )?;
                v2.point_snapshots.push((t, rates));
                Ok(())
            }
        }
    }

    pub(crate) fn capture_pre_step_moods(&mut self, ops: &[SimOp]) {
        if let SimSink::V2(v2) = self {
            for op in ops {
                v2.prev_moods_buf[op.id] = op.mood;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_step_segment(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        t_prev: f64,
        t: f64,
        cycle: u8,
        shift: usize,
        interval_ledgers: &BTreeMap<String, ExactRateLedger>,
        can_merge_next_segment: bool,
        budget: &mut SimBudget,
    ) -> Result<()> {
        if t <= t_prev {
            return Ok(());
        }
        match self {
            SimSink::V1(v1) => {
                let merged = if can_merge_next_segment
                    && v1
                        .last_seg_exact_rates
                        .as_ref()
                        .is_some_and(|prev| exact_ledgers_equal(prev, interval_ledgers))
                {
                    if let Some(last_seg) = v1.segments.last_mut() {
                        if last_seg.cycle == cycle
                            && last_seg.shift == shift
                            && last_seg.end == t_prev
                            && last_seg.rooms == v1.current_rooms
                        {
                            last_seg.end = t;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !merged {
                    budget.consume_output_with_bytes(
                        1,
                        std::mem::size_of::<MoodTimelineSegment>() as u64,
                    )?;
                    let seg_rooms = clone_rooms_checked(&v1.current_rooms, budget)?;
                    let seg_rates = ledgers_to_contract_checked(interval_ledgers, budget)?;
                    v1.segments.push(MoodTimelineSegment {
                        start: t_prev,
                        end: t,
                        cycle,
                        shift,
                        rooms: seg_rooms,
                        rates: seg_rates,
                    });
                    v1.last_seg_exact_rates = Some(interval_ledgers.clone());
                }
                Ok(())
            }
            SimSink::V2(v2) => {
                let rooms_v2: Vec<MoodRoomAssignmentV2> = world
                    .rooms
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| !r.op_ids.is_empty())
                    .map(|(idx, r)| (idx, r.op_ids.clone()))
                    .collect();
                let merged_room_seg = if let Some(prev) = v2.room_segments.last_mut() {
                    if prev.cycle == cycle
                        && prev.shift == shift
                        && prev.end == t_prev
                        && prev.rooms == rooms_v2
                    {
                        prev.end = t;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !merged_room_seg {
                    let room_items: u64 = 1 + rooms_v2
                        .iter()
                        .map(|(_, op_ids)| 1 + op_ids.len() as u64)
                        .sum::<u64>();
                    let room_bytes: u64 = (std::mem::size_of::<MoodRoomSegmentV2>() as u64)
                        .saturating_add(
                            rooms_v2
                                .iter()
                                .map(|(_, op_ids)| {
                                    (std::mem::size_of::<MoodRoomAssignmentV2>() as u64)
                                        .saturating_add(
                                        (op_ids.len() as u64).saturating_mul(std::mem::size_of::<
                                            usize,
                                        >(
                                        )
                                            as u64),
                                    )
                                })
                                .sum::<u64>(),
                        );
                    budget.consume_output_with_bytes(room_items, room_bytes)?;
                    v2.room_segments.push(MoodRoomSegmentV2 {
                        start: t_prev,
                        end: t,
                        cycle,
                        shift,
                        rooms: rooms_v2,
                    });
                }

                for (op_name, exact) in interval_ledgers {
                    let Some(&op_id) = v2.op_index.get(op_name) else {
                        continue;
                    };
                    if op_id >= v2.step_ledger_buf.len() {
                        continue;
                    }
                    let ledger_id = v2.intern_ledger(exact, budget)?;
                    if ledger_id != 0 {
                        v2.step_ledger_buf[op_id] = ledger_id;
                        v2.step_touched_ops.push(op_id);
                    }
                }

                for op in ops {
                    let op_id = op.id;
                    let m0 = norm_f64(v2.prev_moods_buf[op_id]);
                    let m1 = norm_f64(op.mood);
                    let ledger = v2.step_ledger_buf[op_id];
                    if m0 != 24.0 || m1 != 24.0 || ledger != 0 {
                        if append_v2_piece(
                            &mut v2.tracks_pieces[op_id],
                            (t_prev, t, m0, m1, ledger),
                        ) {
                            budget.consume_output_with_bytes(
                                1,
                                std::mem::size_of::<MoodTrackPieceV2>() as u64,
                            )?;
                        }
                    }
                }

                for oid in v2.step_touched_ops.drain(..) {
                    v2.step_ledger_buf[oid] = 0;
                }
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_boundary_hits(
        &mut self,
        world: &SimWorld,
        ops: &[SimOp],
        boundary_hits: &[(usize, MoodEventKind)],
        time: f64,
        cycle: u8,
        shift: usize,
        budget: &mut SimBudget,
    ) -> Result<()> {
        if boundary_hits.is_empty() {
            return Ok(());
        }
        match self {
            SimSink::V1(v1) => {
                let moods_at_t = snapshot_moods_checked(ops, budget)?;
                emit_boundary_hit_events(
                    world,
                    ops,
                    boundary_hits,
                    time,
                    cycle,
                    shift,
                    &moods_at_t,
                    &v1.current_rooms,
                    &mut v1.events,
                    budget,
                )
            }
            SimSink::V2(v2) => {
                for &(oid, kind) in boundary_hits {
                    let room_idx = locate_room_index(world, oid);
                    v2.push_event_v2(
                        time,
                        cycle,
                        shift,
                        kind,
                        Some(oid),
                        None,
                        room_idx,
                        None,
                        budget,
                    )?;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn record_cycle_end(&mut self, ops: &[SimOp], budget: &mut SimBudget) -> Result<()> {
        match self {
            SimSink::V1(v1) => {
                budget.consume_output_with_bytes(
                    1,
                    std::mem::size_of::<BTreeMap<String, f64>>() as u64,
                )?;
                v1.cycle_ends.push(snapshot_all_moods_checked(ops, budget)?);
                Ok(())
            }
            SimSink::V2(v2) => {
                let mut pairs: Vec<MoodOperatorMoodPairV2> = Vec::new();
                for op in ops {
                    let mood = norm_f64(op.mood);
                    if mood != 24.0 {
                        pairs.push((op.id, mood));
                    }
                }
                budget.consume_output_with_bytes(
                    1 + pairs.len() as u64,
                    (std::mem::size_of::<Vec<MoodOperatorMoodPairV2>>() as u64).saturating_add(
                        (pairs.len() as u64)
                            .saturating_mul(std::mem::size_of::<MoodOperatorMoodPairV2>() as u64),
                    ),
                )?;
                v2.cycle_ends.push(pairs);
                Ok(())
            }
        }
    }
}
