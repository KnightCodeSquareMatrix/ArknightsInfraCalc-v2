//! Single physical-world shift occupancy resolver (`RawSchedule -> ResolvedShift`).
//!
//! Shared by manual evaluation, mood simulation, and MAA/Mower exporters so every
//! downstream consumer observes the exact same fixed-capacity room slots, dorm bed
//! locks, displacements (D9), effective autofill sets, and operator identity sets.

use std::collections::{BTreeMap, BTreeSet};

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractOperBoxEntry, ContractScheduleExportShiftInput, DormSlotLockInput,
    ManualEvaluationWarning, ManualScheduleMode,
};
use crate::error::{Error, Result};
use crate::layout::{BaseBlueprint, FacilityKind, RoomBlueprint};
use crate::manual_eval::{find_shift_room, resolve_training_room_slots};

/// Canonical fixed slot capacity for any blueprint room.
pub fn room_slot_capacity(room: &RoomBlueprint) -> usize {
    match room.kind {
        FacilityKind::Dormitory => room.dorm_bed_count().clamp(1, 5) as usize,
        FacilityKind::ControlCenter => room.level.clamp(1, 5) as usize,
        FacilityKind::TradePost | FacilityKind::Factory => room.level.clamp(1, 3) as usize,
        FacilityKind::MeetingRoom | FacilityKind::TrainingRoom => 2,
        FacilityKind::Recycle => crate::layout::recycle_operator_capacity(room.level),
        _ => 1,
    }
}

/// Explicit per-bed physical state inside a fixed-capacity dormitory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedDormSlot {
    /// Unlocked empty bed, not open for autofill.
    Empty,
    /// Explicitly locked empty bed (`operator: null`); forbids autofill and idle rest placement.
    LockedEmpty,
    /// Unlocked named occupant in this bed.
    Occupied { operator: String },
    /// Locked named occupant in this bed.
    LockedOccupied { operator: String },
    /// Unlocked empty bed open for automatic fill after lock/occupancy filtering.
    AutofillOpen,
}

impl ResolvedDormSlot {
    pub fn operator(&self) -> Option<&str> {
        match self {
            Self::Occupied { operator } | Self::LockedOccupied { operator } => {
                Some(operator.as_str())
            }
            Self::Empty | Self::LockedEmpty | Self::AutofillOpen => None,
        }
    }

    pub fn is_locked(&self) -> bool {
        matches!(self, Self::LockedEmpty | Self::LockedOccupied { .. })
    }

    pub fn is_locked_empty(&self) -> bool {
        matches!(self, Self::LockedEmpty)
    }

    pub fn is_occupied(&self) -> bool {
        matches!(self, Self::Occupied { .. } | Self::LockedOccupied { .. })
    }

    pub fn is_autofill_open(&self) -> bool {
        matches!(self, Self::AutofillOpen)
    }

    /// Whether idle rest placement may legally use this bed.
    pub fn allows_idle_placement(&self) -> bool {
        matches!(self, Self::Empty | Self::AutofillOpen)
    }
}

/// Target of a canonical dormitory bed lock.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CanonicalDormLockTarget {
    /// Empty bed lock (`operator: null`).
    Empty,
    /// Named operator locked to the bed.
    Operator(String),
}

impl CanonicalDormLockTarget {
    pub fn operator(&self) -> Option<&str> {
        match self {
            Self::Empty => None,
            Self::Operator(op) => Some(op.as_str()),
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn display_label(&self) -> String {
        match self {
            Self::Empty => "empty(null)".to_string(),
            Self::Operator(op) => format!("operator '{op}'"),
        }
    }
}

/// Canonical validated typed dormitory bed lock specification.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanonicalDormSlotLock {
    pub room_id: String,
    pub slot_index: usize,
    pub from_shift: usize,
    pub target: CanonicalDormLockTarget,
}

impl CanonicalDormSlotLock {
    /// D8/D9 activation rule:
    /// - Cyclic mode (`!is_sequential`): active when `cycle > 0 || shift >= self.from_shift`.
    /// - Sequential mode (`is_sequential`): active only when `cycle == 0 && shift >= self.from_shift`.
    pub fn effective_at(&self, cycle: u8, shift: usize, is_sequential: bool) -> bool {
        if is_sequential {
            cycle == 0 && shift >= self.from_shift
        } else {
            cycle > 0 || shift >= self.from_shift
        }
    }

    pub fn operator(&self) -> Option<&str> {
        self.target.operator()
    }

    pub fn is_empty_lock(&self) -> bool {
        self.target.is_empty()
    }
}

/// Provenance of an effective bed lock at a `(cycle, shift)` step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DormLockSource {
    TypedSlotLock,
    LegacyStringLock,
    Merged,
}

/// Active dormitory bed lock resolved for a concrete `(cycle, shift)` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveDormBedLock {
    pub room_id: String,
    pub slot_index: usize,
    pub target: CanonicalDormLockTarget,
    pub source: DormLockSource,
}

/// Unified, fail-closed validated dormitory lock table merging legacy `dorm_locks`
/// (`"shift:op"` / `"cycle:shift:op"`) and typed `dorm_slot_locks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedDormLocks {
    cycles: u8,
    shift_count: usize,
    is_sequential: bool,
    canonical_slot_locks: Vec<CanonicalDormSlotLock>,
    effective_by_step: BTreeMap<(u8, usize), BTreeMap<(String, usize), EffectiveDormBedLock>>,
    effective_lock_set: BTreeSet<(u8, usize, String)>,
    effective_formatted: Vec<String>,
}

impl NormalizedDormLocks {
    pub fn build(
        raw_legacy_locks: &[String],
        raw_slot_locks: &[DormSlotLockInput],
        cycles: u8,
        shifts: &[ContractScheduleExportShiftInput],
        blueprint: &BaseBlueprint,
        schedule_mode: Option<ManualScheduleMode>,
        cancel: &CancelToken,
    ) -> Result<Self> {
        cancel.check()?;
        if cycles == 0 {
            return Err(Error::msg("dorm lock resolution requires cycles >= 1"));
        }
        if shifts.is_empty() {
            return Err(Error::msg(
                "dorm lock resolution requires at least one shift",
            ));
        }

        let is_sequential = matches!(schedule_mode, Some(ManualScheduleMode::Sequential));
        let mut blueprint_kinds = BTreeMap::<&str, FacilityKind>::new();
        let mut dorm_capacities = BTreeMap::<&str, usize>::new();
        for room in &blueprint.rooms {
            blueprint_kinds.insert(room.id.0.as_str(), room.kind);
            if room.kind == FacilityKind::Dormitory {
                dorm_capacities.insert(room.id.0.as_str(), room_slot_capacity(room));
            }
        }

        // 1. Validate & canonicalize typed `dorm_slot_locks`.
        let mut dedup_typed = BTreeMap::<(String, usize, CanonicalDormLockTarget), usize>::new();
        for (idx, lock) in raw_slot_locks.iter().enumerate() {
            if (idx & 63) == 0 {
                cancel.check()?;
            }
            let cap = match dorm_capacities.get(lock.room_id.as_str()) {
                Some(&cap) => cap,
                None => {
                    if blueprint_kinds.contains_key(lock.room_id.as_str()) {
                        return Err(Error::msg(format!(
                            "invalid dorm_slot_lock: room '{}' is not a dormitory",
                            lock.room_id
                        )));
                    }
                    return Err(Error::msg(format!(
                        "invalid dorm_slot_lock: unknown dormitory room '{}'",
                        lock.room_id
                    )));
                }
            };
            if lock.slot_index >= cap {
                return Err(Error::msg(format!(
                    "invalid dorm_slot_lock: room '{}' slot_index {} out of range (capacity={cap})",
                    lock.room_id, lock.slot_index
                )));
            }
            if lock.from_shift >= shifts.len() {
                return Err(Error::msg(format!(
                    "invalid dorm_slot_lock: from_shift {} out of range (shifts={})",
                    lock.from_shift,
                    shifts.len()
                )));
            }
            let target = match lock.operator.as_deref() {
                None => CanonicalDormLockTarget::Empty,
                Some(raw_op) => {
                    let trimmed = raw_op.trim();
                    if trimmed.is_empty() {
                        return Err(Error::msg(
                            "invalid dorm_slot_lock: operator must not be an empty string (use null for empty bed lock)",
                        ));
                    }
                    CanonicalDormLockTarget::Operator(trimmed.to_string())
                }
            };
            dedup_typed
                .entry((lock.room_id.clone(), lock.slot_index, target))
                .and_modify(|existing| {
                    if lock.from_shift < *existing {
                        *existing = lock.from_shift;
                    }
                })
                .or_insert(lock.from_shift);
        }

        let mut canonical_slot_locks: Vec<CanonicalDormSlotLock> = dedup_typed
            .into_iter()
            .map(
                |((room_id, slot_index, target), from_shift)| CanonicalDormSlotLock {
                    room_id,
                    slot_index,
                    from_shift,
                    target,
                },
            )
            .collect();
        canonical_slot_locks.sort();

        // Expand typed locks onto every active `(cycle, shift)` step and fail-closed on any
        // same-bed target conflict or same-operator multi-bed lock conflict.
        let mut effective_by_step =
            BTreeMap::<(u8, usize), BTreeMap<(String, usize), EffectiveDormBedLock>>::new();
        let mut step_op_to_bed = BTreeMap::<(u8, usize), BTreeMap<String, (String, usize)>>::new();

        for cycle in 0..cycles {
            for shift_idx in 0..shifts.len() {
                cancel.check()?;
                let step_key = (cycle, shift_idx);
                for lock in &canonical_slot_locks {
                    if !lock.effective_at(cycle, shift_idx, is_sequential) {
                        continue;
                    }
                    let bed_key = (lock.room_id.clone(), lock.slot_index);
                    let step_beds = effective_by_step.entry(step_key).or_default();
                    if let Some(existing) = step_beds.get(&bed_key) {
                        if existing.target != lock.target {
                            return Err(Error::msg(format!(
                                "conflicting dorm_slot_locks at cycle {cycle} shift {} for room '{}' slot {}: {} vs {}",
                                shift_idx + 1,
                                lock.room_id,
                                lock.slot_index,
                                existing.target.display_label(),
                                lock.target.display_label()
                            )));
                        }
                    } else {
                        step_beds.insert(
                            bed_key.clone(),
                            EffectiveDormBedLock {
                                room_id: lock.room_id.clone(),
                                slot_index: lock.slot_index,
                                target: lock.target.clone(),
                                source: DormLockSource::TypedSlotLock,
                            },
                        );
                    }
                    if let CanonicalDormLockTarget::Operator(ref op) = lock.target {
                        let op_map = step_op_to_bed.entry(step_key).or_default();
                        if let Some((prev_room, prev_slot)) = op_map.get(op) {
                            if prev_room != &lock.room_id || *prev_slot != lock.slot_index {
                                return Err(Error::msg(format!(
                                    "conflicting dorm_slot_locks at cycle {cycle} shift {}: operator '{op}' is locked to multiple beds ('{prev_room}'[{prev_slot}] and '{}' [{}])",
                                    shift_idx + 1,
                                    lock.room_id,
                                    lock.slot_index
                                )));
                            }
                        } else {
                            op_map.insert(op.clone(), bed_key);
                        }
                    }
                }
            }
        }

        // 2. Validate & merge legacy `dorm_locks` (`"shift:op"` / `"cycle:shift:op"`).
        let mut raw_dorm_pos_by_shift: Vec<Option<BTreeMap<String, (String, usize)>>> =
            vec![None; shifts.len()];

        for (lock_idx, raw) in raw_legacy_locks.iter().enumerate() {
            if (lock_idx & 63) == 0 {
                cancel.check()?;
            }
            let mut parts = raw.split(':');
            let (cycle_opt, shift_str, op) = match (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) {
                (Some(shift_str), Some(op), None, None) => (None, shift_str, op),
                (Some(cycle_str), Some(shift_str), Some(op), None) => {
                    (Some(cycle_str), shift_str, op)
                }
                _ => {
                    return Err(Error::msg(format!(
                            "invalid dorm_lock '{raw}': expected 'shift:operator' or 'cycle:shift:operator'"
                        )));
                }
            };

            let parsed_cycle = if let Some(cycle_str) = cycle_opt {
                let c = cycle_str.trim().parse::<u8>().map_err(|_| {
                    Error::msg(format!("invalid dorm_lock '{raw}': invalid cycle index"))
                })?;
                if c >= cycles {
                    return Err(Error::msg(format!(
                        "invalid dorm_lock '{raw}': cycle index {c} out of range (cycles={cycles})"
                    )));
                }
                Some(c)
            } else {
                None
            };

            let shift_idx = shift_str.trim().parse::<usize>().map_err(|_| {
                Error::msg(format!("invalid dorm_lock '{raw}': invalid shift index"))
            })?;
            if shift_idx >= shifts.len() {
                return Err(Error::msg(format!(
                    "invalid dorm_lock '{raw}': shift index {shift_idx} out of range (shifts={})",
                    shifts.len()
                )));
            }
            let op_name = op.trim();
            if op_name.is_empty() {
                return Err(Error::msg(format!(
                    "invalid dorm_lock '{raw}': operator name must not be empty"
                )));
            }

            if raw_dorm_pos_by_shift[shift_idx].is_none() {
                let mut pos_map = BTreeMap::<String, (String, usize)>::new();
                for (room_idx, room_input) in shifts[shift_idx].rooms.iter().enumerate() {
                    if (room_idx & 63) == 0 {
                        cancel.check()?;
                    }
                    let Some(&cap) = dorm_capacities.get(room_input.room_id.as_str()) else {
                        continue;
                    };
                    for (slot_idx, slot) in room_input.slots.iter().enumerate() {
                        if let Some(trimmed) = slot
                            .operator
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if slot_idx >= cap {
                                return Err(Error::msg(format!(
                                    "shift {} room {} capacity {cap} exceeded at slot {slot_idx}",
                                    shift_idx + 1,
                                    room_input.room_id
                                )));
                            }
                            if pos_map
                                .insert(trimmed.to_string(), (room_input.room_id.clone(), slot_idx))
                                .is_some()
                            {
                                return Err(Error::msg(format!(
                                    "shift {} duplicate dormitory assignment: {trimmed}",
                                    shift_idx + 1
                                )));
                            }
                        }
                    }
                }
                raw_dorm_pos_by_shift[shift_idx] = Some(pos_map);
            }

            let raw_pos = raw_dorm_pos_by_shift[shift_idx]
                .as_ref()
                .and_then(|map| map.get(op_name))
                .cloned();

            let target_cycles: Vec<u8> = match parsed_cycle {
                Some(c) => vec![c],
                None => (0..cycles).collect(),
            };

            for c in target_cycles {
                let step_key = (c, shift_idx);
                let typed_pos = step_op_to_bed
                    .get(&step_key)
                    .and_then(|map| map.get(op_name))
                    .cloned();

                match (&raw_pos, typed_pos) {
                    (Some((raw_room, _)), Some((typed_room, typed_slot))) => {
                        if raw_room != &typed_room {
                            return Err(Error::msg(format!(
                                "conflicting dorm_lock '{raw}' and dorm_slot_lock at cycle {c} shift {}: operator '{op_name}' is assigned to dormitory '{raw_room}' but slot-locked to dormitory '{typed_room}'",
                                shift_idx + 1
                            )));
                        }
                        if let Some(bed_lock) = effective_by_step
                            .get_mut(&step_key)
                            .and_then(|beds| beds.get_mut(&(typed_room, typed_slot)))
                        {
                            bed_lock.source = DormLockSource::Merged;
                        }
                    }
                    (None, Some((typed_room, typed_slot))) => {
                        if let Some(bed_lock) = effective_by_step
                            .get_mut(&step_key)
                            .and_then(|beds| beds.get_mut(&(typed_room, typed_slot)))
                        {
                            bed_lock.source = DormLockSource::Merged;
                        }
                    }
                    (Some((raw_room, raw_slot)), None) => {
                        let bed_key = (raw_room.clone(), *raw_slot);
                        let step_beds = effective_by_step.entry(step_key).or_default();
                        if let Some(existing) = step_beds.get(&bed_key) {
                            if existing.target.operator() != Some(op_name) {
                                return Err(Error::msg(format!(
                                    "conflicting dorm_lock '{raw}' at cycle {c} shift {}: bed '{raw_room}'[{raw_slot}] is already locked to {}",
                                    shift_idx + 1,
                                    existing.target.display_label()
                                )));
                            }
                        } else {
                            step_beds.insert(
                                bed_key.clone(),
                                EffectiveDormBedLock {
                                    room_id: raw_room.clone(),
                                    slot_index: *raw_slot,
                                    target: CanonicalDormLockTarget::Operator(op_name.to_string()),
                                    source: DormLockSource::LegacyStringLock,
                                },
                            );
                        }
                        step_op_to_bed
                            .entry(step_key)
                            .or_default()
                            .insert(op_name.to_string(), bed_key);
                    }
                    (None, None) => {
                        return Err(Error::msg(format!(
                            "invalid dorm_lock '{raw}': operator '{op_name}' is not assigned to any dormitory in shift {}",
                            shift_idx + 1
                        )));
                    }
                }
            }
        }

        // 3. Build backward-compatible `(cycle, shift, operator)` set and formatted strings.
        let mut effective_lock_set = BTreeSet::new();
        for (&(cycle, shift_idx), beds) in &effective_by_step {
            for bed_lock in beds.values() {
                if let CanonicalDormLockTarget::Operator(ref op) = bed_lock.target {
                    effective_lock_set.insert((cycle, shift_idx, op.clone()));
                }
            }
        }
        let effective_formatted = effective_lock_set
            .iter()
            .map(|(cycle, shift_idx, op)| format!("{cycle}:{shift_idx}:{op}"))
            .collect();

        Ok(Self {
            cycles,
            shift_count: shifts.len(),
            is_sequential,
            canonical_slot_locks,
            effective_by_step,
            effective_lock_set,
            effective_formatted,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.effective_by_step.values().all(BTreeMap::is_empty)
    }

    pub fn cycles(&self) -> u8 {
        self.cycles
    }

    pub fn shift_count(&self) -> usize {
        self.shift_count
    }

    pub fn is_sequential(&self) -> bool {
        self.is_sequential
    }

    pub fn canonical_slot_locks(&self) -> &[CanonicalDormSlotLock] {
        &self.canonical_slot_locks
    }

    pub fn active_locks_at(
        &self,
        cycle: u8,
        shift: usize,
    ) -> Option<&BTreeMap<(String, usize), EffectiveDormBedLock>> {
        self.effective_by_step.get(&(cycle, shift))
    }

    pub fn effective_lock_set(&self) -> &BTreeSet<(u8, usize, String)> {
        &self.effective_lock_set
    }

    pub fn effective_formatted_locks(&self) -> &[String] {
        &self.effective_formatted
    }

    pub fn has_empty_locks(&self) -> bool {
        self.effective_by_step
            .values()
            .any(|beds| beds.values().any(|b| b.target.is_empty()))
    }

    pub fn has_empty_locks_at(&self, cycle: u8, shift: usize) -> bool {
        self.active_locks_at(cycle, shift)
            .is_some_and(|beds| beds.values().any(|b| b.target.is_empty()))
    }
}

/// Options controlling dormitory autofill default behavior during shift resolution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolveShiftOptions {
    /// When `true`, a dormitory with `autofill: None` and no explicit `autofill_slots`
    /// treats unlocked empty beds as `ResolvedDormSlot::AutofillOpen`.
    /// When `false` (default), `autofill: None` leaves unlocked empty beds as `Empty`.
    pub default_dorm_autofill: bool,
}

/// Reason why a raw slot occupant was vacated during D9 lock resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplacementReason {
    /// Operator was locked into a dormitory bed, vacating their original slot.
    LockedToDorm {
        target_room_id: String,
        target_slot_index: usize,
    },
    /// Raw unlocked dormitory occupant was displaced because that bed is locked to another operator.
    OverriddenByDormLock { locking_operator: String },
    /// Raw unlocked dormitory occupant was displaced because that bed is locked empty (`null`).
    OverriddenByEmptyDormLock,
}

/// Explicit record of an assignment vacated by active dormitory locks (D9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplacedAssignment {
    pub operator: String,
    pub from_room_id: String,
    pub from_facility: FacilityKind,
    pub from_slot_index: usize,
    pub reason: DisplacementReason,
}

/// Resolved fixed-capacity work (non-dormitory) room occupancy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkRoom {
    pub room_id: String,
    pub facility: FacilityKind,
    pub level: u8,
    pub capacity: usize,
    /// Fixed length `== capacity`. For `TrainingRoom`, slot 0 is trainee and slot 1 is trainer.
    pub slots: Vec<Option<String>>,
}

impl ResolvedWorkRoom {
    pub fn occupants(&self) -> Vec<&str> {
        self.slots.iter().filter_map(|s| s.as_deref()).collect()
    }
}

/// Resolved fixed-capacity dormitory occupancy and effective autofill state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDormRoom {
    pub room_id: String,
    pub level: u8,
    pub capacity: usize,
    /// Fixed length `== capacity`. Every bed is explicitly classified.
    pub slots: Vec<ResolvedDormSlot>,
    /// Raw `autofill` flag from shift input (if any).
    pub raw_autofill: Option<bool>,
    /// Whether raw input specified explicit `autofill_slots` or per-slot `is_autofill`.
    pub had_explicit_autofill_slots: bool,
    /// Effective autofill flag after filtering locked-empty and occupied beds.
    /// Guaranteed `false` when `effective_autofill_slots` is empty (fixes Counterexample #8).
    pub effective_autofill: bool,
    /// Sorted, deduplicated bed indices (`< capacity`) that are `ResolvedDormSlot::AutofillOpen`.
    pub effective_autofill_slots: Vec<usize>,
}

impl ResolvedDormRoom {
    pub fn occupants(&self) -> Vec<&str> {
        self.slots
            .iter()
            .filter_map(ResolvedDormSlot::operator)
            .collect()
    }

    pub fn occupied_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_occupied()).count()
    }

    pub fn anonymous_autofill_count(&self) -> usize {
        self.effective_autofill_slots.len()
    }

    /// Named occupants + anonymous autofill beds (D10 headcount-only projection).
    pub fn projected_occupant_count(&self) -> usize {
        self.occupied_count() + self.anonymous_autofill_count()
    }

    pub fn locked_empty_slots(&self) -> Vec<usize> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| s.is_locked_empty().then_some(idx))
            .collect()
    }

    pub fn locked_operator_slots(&self) -> Vec<(usize, &str)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| match s {
                ResolvedDormSlot::LockedOccupied { operator } => Some((idx, operator.as_str())),
                _ => None,
            })
            .collect()
    }

    pub fn idle_open_slots(&self) -> Vec<usize> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| s.allows_idle_placement().then_some(idx))
            .collect()
    }

    pub fn has_any_lock(&self) -> bool {
        self.slots.iter().any(ResolvedDormSlot::is_locked)
    }

    pub fn has_locked_empty(&self) -> bool {
        self.slots.iter().any(ResolvedDormSlot::is_locked_empty)
    }
}

/// Single physical-world resolved occupancy for one `(cycle, shift_index)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedShift {
    pub cycle: u8,
    pub shift_index: usize,
    /// Non-dormitory rooms in blueprint order.
    pub work_rooms: Vec<ResolvedWorkRoom>,
    /// Dormitory rooms in blueprint order.
    pub dorm_rooms: Vec<ResolvedDormRoom>,
    /// Effective `training_assist` after resolving any dorm-lock displacement.
    pub training_assist: Option<String>,
    /// All operators occupying any work or dormitory room in this resolved shift.
    pub assigned_operators: BTreeSet<String>,
    /// Explicit displacement records caused by active dorm locks (D9).
    pub displaced_assignments: Vec<DisplacedAssignment>,
    /// Structured warnings emitted during resolution (including all D9 displacements).
    pub warnings: Vec<ManualEvaluationWarning>,
}

impl ResolvedShift {
    pub fn work_room(&self, room_id: &str) -> Option<&ResolvedWorkRoom> {
        self.work_rooms.iter().find(|r| r.room_id == room_id)
    }

    pub fn dorm_room(&self, room_id: &str) -> Option<&ResolvedDormRoom> {
        self.dorm_rooms.iter().find(|r| r.room_id == room_id)
    }

    pub fn total_dorm_occupied_count(&self) -> usize {
        self.dorm_rooms
            .iter()
            .map(ResolvedDormRoom::occupied_count)
            .sum()
    }

    pub fn total_dorm_projected_occupant_count(&self) -> usize {
        self.dorm_rooms
            .iter()
            .map(ResolvedDormRoom::projected_occupant_count)
            .sum()
    }

    pub fn operator_location(&self, operator: &str) -> Option<(&str, FacilityKind, usize)> {
        for room in &self.work_rooms {
            for (idx, slot) in room.slots.iter().enumerate() {
                if slot.as_deref() == Some(operator) {
                    return Some((room.room_id.as_str(), room.facility, idx));
                }
            }
        }
        for dorm in &self.dorm_rooms {
            for (idx, slot) in dorm.slots.iter().enumerate() {
                if slot.operator() == Some(operator) {
                    return Some((dorm.room_id.as_str(), FacilityKind::Dormitory, idx));
                }
            }
        }
        None
    }
}

/// Canonical 5-way operator identity split (`owned / participating / assigned / standby / external`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperatorIdentitySets {
    /// Operators owned in `operbox` (`own == true`).
    pub owned: BTreeSet<String>,
    /// Operators participating anywhere in the schedule (resolved assignments, displacements,
    /// `fiammetta_target`, `training_assist`, and explicit `external`).
    pub participating: BTreeSet<String>,
    /// Operators occupying a room in the target shift (or across all shifts when schedule-wide).
    pub assigned: BTreeSet<String>,
    /// Participating operators not currently occupying any room (`participating \ assigned`).
    pub standby: BTreeSet<String>,
    /// Explicitly declared external operators (`external_operator_names` and `is_external` slots).
    pub external: BTreeSet<String>,
}

impl OperatorIdentitySets {
    /// Build identity sets across `all_resolved_shifts`, optionally anchored to `current_shift`
    /// for per-shift `assigned` and `standby`.
    pub fn build(
        operbox: &[ContractOperBoxEntry],
        external_operator_names: &[String],
        shifts: &[ContractScheduleExportShiftInput],
        all_resolved_shifts: &[ResolvedShift],
        current_shift: Option<&ResolvedShift>,
    ) -> Self {
        let mut owned = BTreeSet::new();
        for entry in operbox {
            if !entry.own {
                continue;
            }
            let trimmed = entry.name.trim();
            if !trimmed.is_empty() {
                owned.insert(trimmed.to_string());
            }
        }

        let mut external = BTreeSet::new();
        for raw_name in external_operator_names {
            let trimmed = raw_name.trim();
            if !trimmed.is_empty() {
                external.insert(trimmed.to_string());
            }
        }

        let mut participating = BTreeSet::new();
        for shift in shifts {
            if let Some(target) = shift
                .fiammetta_target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                participating.insert(target.to_string());
            }
            if let Some(trainer) = shift
                .training_assist
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                participating.insert(trainer.to_string());
            }
            for room in &shift.rooms {
                for slot in &room.slots {
                    if let Some(op) = slot
                        .operator
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if slot.is_external {
                            external.insert(op.to_string());
                        }
                    }
                }
            }
        }

        for rs in all_resolved_shifts {
            for op in &rs.assigned_operators {
                participating.insert(op.clone());
            }
            for disp in &rs.displaced_assignments {
                participating.insert(disp.operator.clone());
            }
        }
        for op in &external {
            participating.insert(op.clone());
        }

        let assigned: BTreeSet<String> = match current_shift {
            Some(rs) => rs.assigned_operators.clone(),
            None => all_resolved_shifts
                .iter()
                .flat_map(|rs| rs.assigned_operators.iter().cloned())
                .collect(),
        };
        let standby: BTreeSet<String> = participating.difference(&assigned).cloned().collect();

        Self {
            owned,
            participating,
            assigned,
            standby,
            external,
        }
    }

    /// Derive a shift-specific view sharing the same schedule-wide `owned / participating / external`.
    pub fn for_shift(&self, shift: &ResolvedShift) -> Self {
        let assigned = shift.assigned_operators.clone();
        let standby = self.participating.difference(&assigned).cloned().collect();
        Self {
            owned: self.owned.clone(),
            participating: self.participating.clone(),
            assigned,
            standby,
            external: self.external.clone(),
        }
    }

    /// Participating operators who are neither owned in `operbox` nor explicitly marked `external`.
    pub fn unowned_participants(&self) -> BTreeSet<String> {
        self.participating
            .iter()
            .filter(|op| !self.owned.contains(*op) && !self.external.contains(*op))
            .cloned()
            .collect()
    }

    /// D4 Fiammetta eligible target pool: all schedule participants plus explicit external operators.
    pub fn fiammetta_candidates(&self) -> BTreeSet<String> {
        self.participating.union(&self.external).cloned().collect()
    }
}

enum RawOpLocation {
    Work {
        room_vec_idx: usize,
        slot_idx: usize,
    },
    Dorm {
        room_vec_idx: usize,
        slot_idx: usize,
    },
}

/// Resolve a single `(cycle, shift_index)` into the canonical fixed-capacity [`ResolvedShift`].
///
/// Enforces D9 execution order:
/// 1. Validate raw shift rooms, capacities, and raw operator uniqueness;
/// 2. Apply active dormitory real-name and empty-bed locks, vacating & recording any
///    displaced raw work/dorm assignments (never silently dropped);
/// 3. Verify final shift uniqueness and fixed capacities;
/// 4. Compute effective dormitory autofill strictly excluding `LockedEmpty` and occupied beds
///    (and forcing `effective_autofill = false` when explicit `autofill_slots` filters to empty).
pub fn resolve_shift_occupancy(
    blueprint: &BaseBlueprint,
    shift_input: &ContractScheduleExportShiftInput,
    dorm_locks: &NormalizedDormLocks,
    cycle: u8,
    shift_index: usize,
    options: ResolveShiftOptions,
    cancel: &CancelToken,
) -> Result<ResolvedShift> {
    cancel.check()?;
    if cycle >= dorm_locks.cycles() {
        return Err(Error::msg(format!(
            "resolve_shift_occupancy: cycle {cycle} out of range (cycles={})",
            dorm_locks.cycles()
        )));
    }
    if shift_index >= dorm_locks.shift_count() {
        return Err(Error::msg(format!(
            "resolve_shift_occupancy: shift_index {shift_index} out of range (shifts={})",
            dorm_locks.shift_count()
        )));
    }

    let valid_room_ids: BTreeSet<&str> = blueprint.rooms.iter().map(|r| r.id.0.as_str()).collect();
    let mut seen_input_rooms = BTreeSet::new();
    for room_input in &shift_input.rooms {
        if !seen_input_rooms.insert(room_input.room_id.as_str()) {
            return Err(Error::msg(format!(
                "shift {} has duplicate room entry: {}",
                shift_index + 1,
                room_input.room_id
            )));
        }
        if !valid_room_ids.contains(room_input.room_id.as_str()) {
            return Err(Error::msg(format!(
                "shift {} references unknown room: {}",
                shift_index + 1,
                room_input.room_id
            )));
        }
    }

    let has_training_room = blueprint
        .rooms
        .iter()
        .any(|r| r.kind == FacilityKind::TrainingRoom);
    let mut effective_training_assist = shift_input
        .training_assist
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if !has_training_room {
        if let Some(ref trainer) = effective_training_assist {
            return Err(Error::msg(format!(
                "shift {} specifies training_assist '{}' without a training_room in layout",
                shift_index + 1,
                trainer
            )));
        }
    }

    // 1. Extract fixed-capacity raw slots and verify raw uniqueness before applying locks.
    let mut raw_work: Vec<(&RoomBlueprint, usize, Vec<Option<String>>)> = Vec::new();
    let mut raw_dorm: Vec<(&RoomBlueprint, usize, Vec<Option<String>>)> = Vec::new();
    let mut dorm_index_by_id = BTreeMap::<&str, usize>::new();
    let mut raw_op_loc = BTreeMap::<String, RawOpLocation>::new();

    for room in &blueprint.rooms {
        cancel.check()?;
        let cap = room_slot_capacity(room);
        let room_input = find_shift_room(shift_input, &room.id.0);
        let mut slots = vec![None; cap];

        if room.kind == FacilityKind::TrainingRoom {
            let resolved = resolve_training_room_slots(
                room_input,
                shift_input,
                shift_index,
                &room.id.0,
                cancel,
            )?;
            if cap >= 1 {
                slots[0] = resolved.trainee;
            }
            if cap >= 2 {
                slots[1] = resolved.trainer;
            }
        } else if let Some(ri) = room_input {
            for (slot_idx, slot) in ri.slots.iter().enumerate() {
                if (slot_idx & 255) == 0 {
                    cancel.check()?;
                }
                if let Some(trimmed) = slot
                    .operator
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if slot_idx >= cap {
                        return Err(Error::msg(format!(
                            "shift {} room {} capacity {cap} exceeded at slot {slot_idx}",
                            shift_index + 1,
                            room.id.0
                        )));
                    }
                    slots[slot_idx] = Some(trimmed.to_string());
                }
            }
        }

        if room.kind == FacilityKind::Dormitory {
            let room_vec_idx = raw_dorm.len();
            dorm_index_by_id.insert(room.id.0.as_str(), room_vec_idx);
            for (slot_idx, maybe_op) in slots.iter().enumerate() {
                if let Some(op) = maybe_op {
                    if raw_op_loc
                        .insert(
                            op.clone(),
                            RawOpLocation::Dorm {
                                room_vec_idx,
                                slot_idx,
                            },
                        )
                        .is_some()
                    {
                        return Err(Error::msg(format!(
                            "shift {} duplicate assignment: {op}",
                            shift_index + 1
                        )));
                    }
                }
            }
            raw_dorm.push((room, cap, slots));
        } else {
            let room_vec_idx = raw_work.len();
            for (slot_idx, maybe_op) in slots.iter().enumerate() {
                if let Some(op) = maybe_op {
                    if raw_op_loc
                        .insert(
                            op.clone(),
                            RawOpLocation::Work {
                                room_vec_idx,
                                slot_idx,
                            },
                        )
                        .is_some()
                    {
                        return Err(Error::msg(format!(
                            "shift {} duplicate assignment: {op}",
                            shift_index + 1
                        )));
                    }
                }
            }
            raw_work.push((room, cap, slots));
        }
    }

    // 2. Apply active dorm locks for `(cycle, shift_index)` in two deterministic passes (D9):
    //    (a) relocate locked operators out of any conflicting raw slot;
    //    (b) evict any remaining unlocked raw occupant on a locked bed.
    let active_locks = dorm_locks.active_locks_at(cycle, shift_index);
    let mut displaced_assignments = Vec::new();
    let mut warnings = Vec::new();

    if let Some(locks_map) = active_locks {
        for ((lock_room_id, lock_slot_idx), bed_lock) in locks_map {
            let Some(&dorm_vec_idx) = dorm_index_by_id.get(lock_room_id.as_str()) else {
                return Err(Error::msg(format!(
                    "resolve_shift_occupancy: active dorm lock references unknown dormitory '{lock_room_id}'"
                )));
            };
            let dorm_cap = raw_dorm[dorm_vec_idx].1;
            if *lock_slot_idx >= dorm_cap {
                return Err(Error::msg(format!(
                    "resolve_shift_occupancy: active dorm lock on '{lock_room_id}'[{lock_slot_idx}] exceeds capacity {dorm_cap}"
                )));
            }

            if let CanonicalDormLockTarget::Operator(ref op) = bed_lock.target {
                if let Some(loc) = raw_op_loc.get(op) {
                    match *loc {
                        RawOpLocation::Work {
                            room_vec_idx,
                            slot_idx,
                        } => {
                            let (from_room, _, ref mut slots) = raw_work[room_vec_idx];
                            slots[slot_idx] = None;
                            if from_room.kind == FacilityKind::TrainingRoom
                                && slot_idx == 1
                                && effective_training_assist.as_deref() == Some(op.as_str())
                            {
                                effective_training_assist = None;
                            }
                            displaced_assignments.push(DisplacedAssignment {
                                operator: op.clone(),
                                from_room_id: from_room.id.0.clone(),
                                from_facility: from_room.kind,
                                from_slot_index: slot_idx,
                                reason: DisplacementReason::LockedToDorm {
                                    target_room_id: lock_room_id.clone(),
                                    target_slot_index: *lock_slot_idx,
                                },
                            });
                            warnings.push(ManualEvaluationWarning {
                                code: "dorm-lock-displaced-assignment".to_string(),
                                room_id: Some(from_room.id.0.clone()),
                                operator: Some(op.clone()),
                                operators: Vec::new(),
                                shift_index: Some(shift_index),
                                message: format!(
                                    "周期 {} 班次 {} 中干员 {} 因宿舍锁（{} 槽位 {}）已从 {} 槽位 {} 腾空",
                                    cycle + 1,
                                    shift_index + 1,
                                    op,
                                    lock_room_id,
                                    lock_slot_idx + 1,
                                    from_room.id.0,
                                    slot_idx + 1
                                ),
                            });
                        }
                        RawOpLocation::Dorm {
                            room_vec_idx,
                            slot_idx,
                        } => {
                            let (from_room, _, ref mut slots) = raw_dorm[room_vec_idx];
                            if from_room.id.0 != *lock_room_id || slot_idx != *lock_slot_idx {
                                slots[slot_idx] = None;
                                displaced_assignments.push(DisplacedAssignment {
                                    operator: op.clone(),
                                    from_room_id: from_room.id.0.clone(),
                                    from_facility: FacilityKind::Dormitory,
                                    from_slot_index: slot_idx,
                                    reason: DisplacementReason::LockedToDorm {
                                        target_room_id: lock_room_id.clone(),
                                        target_slot_index: *lock_slot_idx,
                                    },
                                });
                                warnings.push(ManualEvaluationWarning {
                                    code: "dorm-lock-displaced-assignment".to_string(),
                                    room_id: Some(from_room.id.0.clone()),
                                    operator: Some(op.clone()),
                                    operators: Vec::new(),
                                    shift_index: Some(shift_index),
                                    message: format!(
                                        "周期 {} 班次 {} 中干员 {} 因宿舍锁（{} 槽位 {}）已从 {} 槽位 {} 移出",
                                        cycle + 1,
                                        shift_index + 1,
                                        op,
                                        lock_room_id,
                                        lock_slot_idx + 1,
                                        from_room.id.0,
                                        slot_idx + 1
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }

        for ((lock_room_id, lock_slot_idx), bed_lock) in locks_map {
            let Some(&dorm_vec_idx) = dorm_index_by_id.get(lock_room_id.as_str()) else {
                continue;
            };
            let (_, _, ref mut slots) = raw_dorm[dorm_vec_idx];
            match &bed_lock.target {
                CanonicalDormLockTarget::Empty => {
                    if let Some(evicted) = slots[*lock_slot_idx].take() {
                        displaced_assignments.push(DisplacedAssignment {
                            operator: evicted.clone(),
                            from_room_id: lock_room_id.clone(),
                            from_facility: FacilityKind::Dormitory,
                            from_slot_index: *lock_slot_idx,
                            reason: DisplacementReason::OverriddenByEmptyDormLock,
                        });
                        warnings.push(ManualEvaluationWarning {
                            code: "dorm-lock-displaced-assignment".to_string(),
                            room_id: Some(lock_room_id.clone()),
                            operator: Some(evicted.clone()),
                            operators: Vec::new(),
                            shift_index: Some(shift_index),
                            message: format!(
                                "周期 {} 班次 {} 中 {} 槽位 {} 被空床锁覆盖，原排班干员 {} 已腾空",
                                cycle + 1,
                                shift_index + 1,
                                lock_room_id,
                                lock_slot_idx + 1,
                                evicted
                            ),
                        });
                    }
                }
                CanonicalDormLockTarget::Operator(op) => {
                    let should_evict = slots[*lock_slot_idx]
                        .as_deref()
                        .is_some_and(|prev| prev != op.as_str());
                    if should_evict {
                        if let Some(evicted) = slots[*lock_slot_idx].take() {
                            displaced_assignments.push(DisplacedAssignment {
                                operator: evicted.clone(),
                                from_room_id: lock_room_id.clone(),
                                from_facility: FacilityKind::Dormitory,
                                from_slot_index: *lock_slot_idx,
                                reason: DisplacementReason::OverriddenByDormLock {
                                    locking_operator: op.clone(),
                                },
                            });
                            warnings.push(ManualEvaluationWarning {
                                code: "dorm-lock-displaced-assignment".to_string(),
                                room_id: Some(lock_room_id.clone()),
                                operator: Some(evicted.clone()),
                                operators: Vec::new(),
                                shift_index: Some(shift_index),
                                message: format!(
                                    "周期 {} 班次 {} 中 {} 槽位 {} 被干员 {} 锁定覆盖，原排班干员 {} 已腾空",
                                    cycle + 1,
                                    shift_index + 1,
                                    lock_room_id,
                                    lock_slot_idx + 1,
                                    op,
                                    evicted
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    // 3. Assemble final `ResolvedWorkRoom` and `ResolvedDormRoom`, verifying final uniqueness
    //    and computing effective autofill strictly excluding locked-empty and occupied beds.
    let mut assigned_operators = BTreeSet::new();
    let mut work_rooms = Vec::with_capacity(raw_work.len());
    for (room, cap, slots) in raw_work {
        for op in slots.iter().flatten() {
            if !assigned_operators.insert(op.clone()) {
                return Err(Error::msg(format!(
                    "cycle {} shift {} duplicate resolved assignment: {op}",
                    cycle + 1,
                    shift_index + 1
                )));
            }
        }
        work_rooms.push(ResolvedWorkRoom {
            room_id: room.id.0.clone(),
            facility: room.kind,
            level: room.level,
            capacity: cap,
            slots,
        });
    }

    let mut dorm_rooms = Vec::with_capacity(raw_dorm.len());
    for (room, cap, raw_slots) in raw_dorm {
        let room_input = find_shift_room(shift_input, &room.id.0);
        let mut slots = Vec::with_capacity(cap);
        for (slot_idx, raw_op) in raw_slots.into_iter().enumerate() {
            let bed_key = (room.id.0.clone(), slot_idx);
            let resolved_slot =
                if let Some(bed_lock) = active_locks.and_then(|locks| locks.get(&bed_key)) {
                    match &bed_lock.target {
                        CanonicalDormLockTarget::Empty => ResolvedDormSlot::LockedEmpty,
                        CanonicalDormLockTarget::Operator(op) => ResolvedDormSlot::LockedOccupied {
                            operator: op.clone(),
                        },
                    }
                } else if let Some(op) = raw_op {
                    ResolvedDormSlot::Occupied { operator: op }
                } else {
                    ResolvedDormSlot::Empty
                };
            if let Some(op) = resolved_slot.operator() {
                if !assigned_operators.insert(op.to_string()) {
                    return Err(Error::msg(format!(
                        "cycle {} shift {} duplicate resolved assignment: {op}",
                        cycle + 1,
                        shift_index + 1
                    )));
                }
            }
            slots.push(resolved_slot);
        }

        let raw_autofill = room_input.and_then(|r| r.autofill);
        let mut explicit_slot_set = BTreeSet::new();
        let mut had_explicit_autofill_slots = false;
        if let Some(ri) = room_input {
            if !ri.autofill_slots.is_empty() {
                had_explicit_autofill_slots = true;
                for &idx in &ri.autofill_slots {
                    if idx < cap {
                        explicit_slot_set.insert(idx);
                    }
                }
            }
            for (idx, s) in ri.slots.iter().take(cap).enumerate() {
                if s.is_autofill {
                    had_explicit_autofill_slots = true;
                    explicit_slot_set.insert(idx);
                }
            }
        }

        let effective_autofill_slots: Vec<usize> = if raw_autofill == Some(false) {
            Vec::new()
        } else if had_explicit_autofill_slots {
            // Strictly filter explicit slots; if all are blocked by LockedEmpty/occupied,
            // leave empty so `effective_autofill` becomes `false` (fixes Counterexample #8).
            explicit_slot_set
                .into_iter()
                .filter(|&idx| matches!(slots[idx], ResolvedDormSlot::Empty))
                .collect()
        } else if raw_autofill == Some(true)
            || (raw_autofill.is_none() && options.default_dorm_autofill)
        {
            (0..cap)
                .filter(|&idx| matches!(slots[idx], ResolvedDormSlot::Empty))
                .collect()
        } else {
            Vec::new()
        };

        for &idx in &effective_autofill_slots {
            slots[idx] = ResolvedDormSlot::AutofillOpen;
        }
        let effective_autofill = !effective_autofill_slots.is_empty();

        dorm_rooms.push(ResolvedDormRoom {
            room_id: room.id.0.clone(),
            level: room.level,
            capacity: cap,
            slots,
            raw_autofill,
            had_explicit_autofill_slots,
            effective_autofill,
            effective_autofill_slots,
        });
    }

    Ok(ResolvedShift {
        cycle,
        shift_index,
        work_rooms,
        dorm_rooms,
        training_assist: effective_training_assist,
        assigned_operators,
        displaced_assignments,
        warnings,
    })
}
