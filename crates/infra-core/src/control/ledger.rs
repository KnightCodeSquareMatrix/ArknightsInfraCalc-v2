use serde::ser::{SerializeMap, SerializeStruct};
use smallvec::SmallVec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlEffectDomain {
    Trade,
    Manufacture,
    Office,
    /// 条件成立后的独立联络加成，与普通办公室区域相加。
    OfficeConditional,
    Meeting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlEffectUnit {
    OrderEfficiencyPct,
    ProductivityPct,
    HireSpeedPct,
    ClueSpeedPct,
}

/// Structured control-center effect region. The first vertical slice covers
/// support-facility injections; trade and manufacture migrate next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub struct ControlEffectKey {
    pub domain: ControlEffectDomain,
    pub unit: ControlEffectUnit,
}

impl ControlEffectKey {
    pub const TRADE_GLOBAL_EFFICIENCY: Self = Self {
        domain: ControlEffectDomain::Trade,
        unit: ControlEffectUnit::OrderEfficiencyPct,
    };
    pub const MANUFACTURE_GLOBAL_PRODUCTIVITY: Self = Self {
        domain: ControlEffectDomain::Manufacture,
        unit: ControlEffectUnit::ProductivityPct,
    };
    pub const OFFICE_HIRE_SPEED: Self = Self {
        domain: ControlEffectDomain::Office,
        unit: ControlEffectUnit::HireSpeedPct,
    };
    pub const OFFICE_CONDITIONAL_HIRE_SPEED: Self = Self {
        domain: ControlEffectDomain::OfficeConditional,
        unit: ControlEffectUnit::HireSpeedPct,
    };
    pub const MEETING_CLUE_SPEED: Self = Self {
        domain: ControlEffectDomain::Meeting,
        unit: ControlEffectUnit::ClueSpeedPct,
    };

    const KNOWN_KEYS: [Self; 5] = [
        Self::TRADE_GLOBAL_EFFICIENCY,
        Self::MANUFACTURE_GLOBAL_PRODUCTIVITY,
        Self::OFFICE_HIRE_SPEED,
        Self::OFFICE_CONDITIONAL_HIRE_SPEED,
        Self::MEETING_CLUE_SPEED,
    ];

    #[inline]
    fn slot_index(self) -> Option<usize> {
        match (self.domain, self.unit) {
            (ControlEffectDomain::Trade, ControlEffectUnit::OrderEfficiencyPct) => Some(0),
            (ControlEffectDomain::Manufacture, ControlEffectUnit::ProductivityPct) => Some(1),
            (ControlEffectDomain::Office, ControlEffectUnit::HireSpeedPct) => Some(2),
            (ControlEffectDomain::OfficeConditional, ControlEffectUnit::HireSpeedPct) => Some(3),
            (ControlEffectDomain::Meeting, ControlEffectUnit::ClueSpeedPct) => Some(4),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlEffectStatus {
    Winner,
    TiedWinner,
    Suppressed,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ControlEffectRecord {
    pub source_operator: String,
    pub source_buff_id: String,
    pub atom_id: String,
    pub key: ControlEffectKey,
    pub candidate_value: f64,
    pub effective_value: f64,
    pub status: ControlEffectStatus,
}

#[derive(Debug, Clone, Default)]
pub struct ControlEffectLedger {
    candidates: Vec<ControlEffectRecord>,
    slot_values: [Option<f64>; 5],
    extra_values: Vec<(ControlEffectKey, f64)>,
}

impl PartialEq for ControlEffectLedger {
    fn eq(&self, other: &Self) -> bool {
        self.candidates == other.candidates
            && self.slot_values == other.slot_values
            && self.extra_values.len() == other.extra_values.len()
            && self.extra_values.iter().all(|(key, value)| {
                other
                    .extra_values
                    .iter()
                    .any(|(other_key, other_val)| other_key == key && other_val == value)
            })
    }
}

struct LedgerValuesSerialize<'a> {
    slot_values: &'a [Option<f64>; 5],
    extra_values: &'a [(ControlEffectKey, f64)],
}

impl serde::Serialize for LedgerValuesSerialize<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.slot_values.iter().filter(|v| v.is_some()).count() + self.extra_values.len();
        let mut map = serializer.serialize_map(Some(len))?;
        for (idx, value) in self.slot_values.iter().enumerate() {
            if let Some(v) = value {
                map.serialize_entry(&ControlEffectKey::KNOWN_KEYS[idx], v)?;
            }
        }
        for (key, value) in self.extra_values {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl serde::Serialize for ControlEffectLedger {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut st = serializer.serialize_struct("ControlEffectLedger", 2)?;
        st.serialize_field("candidates", &self.candidates)?;
        st.serialize_field(
            "values",
            &LedgerValuesSerialize {
                slot_values: &self.slot_values,
                extra_values: &self.extra_values,
            },
        )?;
        st.end()
    }
}

impl ControlEffectLedger {
    fn record_value(&mut self, key: ControlEffectKey, candidate_value: f64) {
        if let Some(slot) = key.slot_index() {
            match &mut self.slot_values[slot] {
                Some(current) => *current = current.max(candidate_value),
                slot_ref @ None => *slot_ref = Some(candidate_value),
            }
            return;
        }
        if let Some((_, current)) = self
            .extra_values
            .iter_mut()
            .find(|(existing, _)| *existing == key)
        {
            *current = current.max(candidate_value);
        } else {
            self.extra_values.push((key, candidate_value));
        }
    }

    pub fn record_max(
        &mut self,
        source_operator: &str,
        source_buff_id: &str,
        atom_id: &str,
        key: ControlEffectKey,
        value: f64,
    ) {
        assert!(
            !atom_id.trim().is_empty(),
            "control ledger requires a non-empty stable atom id"
        );
        self.candidates.push(ControlEffectRecord {
            source_operator: source_operator.to_string(),
            source_buff_id: source_buff_id.to_string(),
            atom_id: atom_id.to_string(),
            key,
            candidate_value: value,
            effective_value: 0.0,
            status: ControlEffectStatus::Suppressed,
        });
    }

    pub fn freeze(&mut self) {
        self.slot_values = [None; 5];
        self.extra_values.clear();
        if self.candidates.is_empty() {
            return;
        }
        for i in 0..self.candidates.len() {
            let key = self.candidates[i].key;
            let candidate_value = self.candidates[i].candidate_value;
            self.record_value(key, candidate_value);
        }

        let mut slot_winner_counts = [0usize; 5];
        let mut slot_first_winner: [Option<f64>; 5] = [None; 5];
        let mut slot_all_exact_equal = [true; 5];

        for record in &self.candidates {
            let Some(slot) = record.key.slot_index() else {
                continue;
            };
            let eff = self.slot_values[slot].expect("slot value recorded");
            if (record.candidate_value - eff).abs() < f64::EPSILON {
                slot_winner_counts[slot] += 1;
                match slot_first_winner[slot] {
                    None => slot_first_winner[slot] = Some(record.candidate_value),
                    Some(first) if record.candidate_value != first => {
                        slot_all_exact_equal[slot] = false;
                    }
                    _ => {}
                }
            }
        }

        for idx in 0..self.candidates.len() {
            let key = self.candidates[idx].key;
            let candidate_value = self.candidates[idx].candidate_value;
            let eff = self.value(key);
            if (candidate_value - eff).abs() >= f64::EPSILON {
                self.candidates[idx].effective_value = eff;
                self.candidates[idx].status = ControlEffectStatus::Suppressed;
                continue;
            }
            let tied = if (candidate_value - eff).abs() < f64::EPSILON
                && candidate_value.is_finite()
                && eff.is_finite()
            {
                if let Some(slot) = key
                    .slot_index()
                    .filter(|&s| slot_all_exact_equal[s] && slot_first_winner[s] == Some(eff))
                {
                    slot_winner_counts[slot] > 1
                } else {
                    let mut count = 0usize;
                    for other in &self.candidates {
                        if other.key == key
                            && (other.candidate_value - candidate_value).abs() < f64::EPSILON
                        {
                            count += 1;
                            if count > 1 {
                                break;
                            }
                        }
                    }
                    count > 1
                }
            } else {
                let mut count = 0usize;
                for other in &self.candidates {
                    if other.key == key
                        && (other.candidate_value - candidate_value).abs() < f64::EPSILON
                    {
                        count += 1;
                        if count > 1 {
                            break;
                        }
                    }
                }
                count > 1
            };
            self.candidates[idx].effective_value = eff;
            self.candidates[idx].status = if tied {
                ControlEffectStatus::TiedWinner
            } else {
                ControlEffectStatus::Winner
            };
        }
    }

    pub fn value(&self, key: ControlEffectKey) -> f64 {
        if let Some(slot) = key.slot_index() {
            return self.slot_values[slot].unwrap_or(0.0);
        }
        self.extra_values
            .iter()
            .find(|(existing, _)| *existing == key)
            .map(|(_, value)| *value)
            .unwrap_or(0.0)
    }

    pub fn office_hire_speed_pct(&self) -> f64 {
        self.value(ControlEffectKey::OFFICE_HIRE_SPEED)
            + self.value(ControlEffectKey::OFFICE_CONDITIONAL_HIRE_SPEED)
    }

    pub fn records(&self) -> &[ControlEffectRecord] {
        &self.candidates
    }

    fn distinct_source_excess(&self, only_winners: bool) -> usize {
        let mut slot_sources: [SmallVec<[&str; 8]>; 5] = Default::default();
        let mut extra_sources: SmallVec<[(ControlEffectKey, SmallVec<[&str; 8]>); 2]> =
            SmallVec::new();
        for record in &self.candidates {
            if only_winners
                && !matches!(
                    record.status,
                    ControlEffectStatus::Winner | ControlEffectStatus::TiedWinner
                )
            {
                continue;
            }
            let op = record.source_operator.as_str();
            if let Some(slot) = record.key.slot_index() {
                let list = &mut slot_sources[slot];
                if !list.contains(&op) {
                    list.push(op);
                }
            } else if let Some((_, list)) = extra_sources
                .iter_mut()
                .find(|(existing, _)| *existing == record.key)
            {
                if !list.contains(&op) {
                    list.push(op);
                }
            } else {
                let mut list = SmallVec::new();
                list.push(op);
                extra_sources.push((record.key, list));
            }
        }
        slot_sources
            .iter()
            .map(|sources| sources.len().saturating_sub(1))
            .sum::<usize>()
            + extra_sources
                .iter()
                .map(|(_, sources)| sources.len().saturating_sub(1))
                .sum::<usize>()
    }

    /// Number of effective sources beyond the first source in the four ledger
    /// regions. A physical operator counts once per key even when it owns
    /// multiple effective atoms. Equal max sources from different operators
    /// are redundant for candidate admission even when they are tied winners.
    pub fn redundant_effect_source_count(&self) -> usize {
        self.distinct_source_excess(true)
    }

    pub fn has_redundant_effect_sources(&self) -> bool {
        self.redundant_effect_source_count() > 0
    }

    /// A control state may retain only one physical source for each EffectKey.
    /// Lower values are still illegal occupants even when their atom is
    /// suppressed by a higher source.
    pub fn has_conflicting_effect_sources(&self) -> bool {
        let mut slot_first: [Option<&str>; 5] = [None; 5];
        let mut extra_first: SmallVec<[(ControlEffectKey, &str); 2]> = SmallVec::new();
        for record in &self.candidates {
            let op = record.source_operator.as_str();
            if let Some(slot) = record.key.slot_index() {
                match slot_first[slot] {
                    None => slot_first[slot] = Some(op),
                    Some(first) if first != op => return true,
                    _ => {}
                }
            } else if let Some((_, first)) = extra_first
                .iter()
                .find(|(existing, _)| *existing == record.key)
            {
                if *first != op {
                    return true;
                }
            } else {
                extra_first.push((record.key, op));
            }
        }
        false
    }

    pub fn conflicting_effect_source_count(&self) -> usize {
        self.distinct_source_excess(false)
    }
}
