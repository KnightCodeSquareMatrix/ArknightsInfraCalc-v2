//! Trade evaluation borrows the fixed base and only owns candidate changes.
use std::collections::HashMap;
use std::io::Write;

use smallvec::SmallVec;

use crate::global_resource::{GlobalInjectManifest, GlobalResourceKey, RoomState};
use crate::layout::{LayoutContext, SharedLayout};

/// Layout access shared by the public owned context and internal borrowed evaluation.
pub trait TradeLayout {
    fn trade_layout(&self) -> TradeLayoutView<'_>;
}

impl TradeLayout for SharedLayout {
    fn trade_layout(&self) -> TradeLayoutView<'_> {
        TradeLayoutView::new(self)
    }
}

/// A read-only trade view. Candidate changes never mutate the base snapshot.
#[derive(Debug, Clone, Copy)]
pub struct TradeLayoutView<'a> {
    pub(crate) base: &'a LayoutContext,
    base_names: &'a [&'a str],
    trade_names: &'a [&'a str],
    global_overrides: &'a [(GlobalResourceKey, f64)],
    tag_deltas: &'a [(&'a str, u8)],
    qualified_deltas: &'a [(&'a str, u8, u8)],
    refresh_qualified: bool,
    added_gold_sources: &'a [(&'a str, u32)],
    durin_delta: u32,
    durin_lines: u32,
}

impl TradeLayout for TradeLayoutView<'_> {
    fn trade_layout(&self) -> TradeLayoutView<'_> {
        *self
    }
}

impl<'a> TradeLayoutView<'a> {
    pub(crate) fn new(base: &'a LayoutContext) -> Self {
        Self {
            base,
            base_names: &[],
            trade_names: &[],
            global_overrides: &[],
            tag_deltas: &[],
            qualified_deltas: &[],
            refresh_qualified: false,
            added_gold_sources: &[],
            durin_delta: 0,
            durin_lines: base.durin_virtual_lines(),
        }
    }

    pub(crate) fn base_contains(&self, name: &str) -> bool {
        self.base.base_workforce.iter().any(|n| n == name) || self.base_names.contains(&name)
    }

    pub(crate) fn trade_contains(&self, name: &str) -> bool {
        self.base.trade_workforce.iter().any(|n| n == name) || self.trade_names.contains(&name)
    }

    pub(crate) fn inject(&self) -> &'a GlobalInjectManifest {
        &self.base.global_inject
    }

    pub(crate) fn global_get(&self, key: GlobalResourceKey) -> f64 {
        if let Some(&(_, value)) = self.global_overrides.iter().find(|&&(k, _)| k == key) {
            value
        } else {
            self.base.global.get(key)
        }
    }

    pub(crate) fn global_u8(&self, key: GlobalResourceKey) -> u8 {
        self.global_get(key).max(0.0).min(255.0) as u8
    }

    pub(crate) fn global_u32(&self, key: GlobalResourceKey) -> u32 {
        self.global_get(key).max(0.0).min(u32::MAX as f64) as u32
    }

    pub(crate) fn to_fixed_room_state(&self) -> RoomState {
        let mut room = self.base.global.to_fixed_room_state();
        for &(key, value) in self.global_overrides {
            room[key] = value;
        }
        room
    }

    pub(crate) fn tag_count(&self, tag: &str) -> u8 {
        let base = self
            .base
            .trade_tagged_count_sum
            .get(tag)
            .copied()
            .unwrap_or(0);
        let delta = self
            .tag_deltas
            .iter()
            .find(|&&(t, _)| t == tag)
            .map_or(0, |&(_, d)| d);
        base + delta
    }

    pub(crate) fn qualified_count(&self, tag: &str, min: u8) -> u8 {
        let base = lookup_qualified_base(&self.base.trade_stations_tagged_gte, tag, min);
        let delta = self
            .qualified_deltas
            .iter()
            .find(|&&(t, m, _)| t == tag && m == min)
            .map_or(0, |&(_, _, d)| d);
        base + delta
    }

    pub(crate) fn qualified_rule_count(&self, tag: &str, min: u8, resolved_count: u8) -> u8 {
        if self.refresh_qualified {
            self.qualified_count(tag, min)
        } else {
            resolved_count
        }
    }

    pub(crate) fn for_each_gold_source(&self, mut f: impl FnMut(&str, u32)) {
        for (name, amount, durin_scaled) in &self.base.trade_gold_line_sources {
            let effective = if *durin_scaled {
                amount + self.durin_delta
            } else {
                *amount
            };
            f(name.as_str(), effective);
        }
        for &(name, amount) in self.added_gold_sources {
            f(name, amount);
        }
    }

    pub(crate) fn durin_lines(&self) -> u32 {
        self.durin_lines
    }

    pub(crate) fn power_station_count(&self) -> u8 {
        self.base
            .power_station_count
            .saturating_add(self.global_u8(GlobalResourceKey::VirtualPower))
    }
}

fn lookup_qualified_base(map: &HashMap<String, u8>, tag: &str, min: u8) -> u8 {
    if map.is_empty() {
        return 0;
    }
    let mut buf = [0u8; 96];
    if tag.len() + 4 <= buf.len() {
        let mut cursor = std::io::Cursor::new(&mut buf[..]);
        if write!(cursor, "{tag}@{min}").is_ok() {
            let len = cursor.position() as usize;
            if let Ok(key) = std::str::from_utf8(&buf[..len]) {
                return map.get(key).copied().unwrap_or(0);
            }
        }
    }
    let key = crate::layout::trade_station_tagged_gte_key(tag, min);
    map.get(&key).copied().unwrap_or(0)
}

/// Only fields changed by candidate projection are held as stack deltas.
#[derive(Debug)]
pub(crate) struct TradeLayoutProjection<'a> {
    base: &'a LayoutContext,
    pub base_names: SmallVec<[&'a str; 5]>,
    pub trade_names: SmallVec<[&'a str; 5]>,
    pub durin_lines: u32,
    global_overrides: SmallVec<[(GlobalResourceKey, f64); 4]>,
    tag_deltas: SmallVec<[(&'a str, u8); 8]>,
    qualified_deltas: SmallVec<[(&'a str, u8, u8); 4]>,
    refresh_qualified: bool,
    added_gold_sources: SmallVec<[(&'a str, u32); 3]>,
    durin_delta: u32,
}

impl<'a> TradeLayoutProjection<'a> {
    pub fn new(base: &'a LayoutContext) -> Self {
        Self {
            base,
            base_names: SmallVec::new(),
            trade_names: SmallVec::new(),
            durin_lines: base.durin_virtual_lines(),
            global_overrides: SmallVec::new(),
            tag_deltas: SmallVec::new(),
            qualified_deltas: SmallVec::new(),
            refresh_qualified: false,
            added_gold_sources: SmallVec::new(),
            durin_delta: 0,
        }
    }

    pub fn add_global(&mut self, key: GlobalResourceKey, delta: f64) {
        if delta == 0.0 {
            return;
        }
        if let Some((_, value)) = self.global_overrides.iter_mut().find(|(k, _)| *k == key) {
            let next = *value + delta;
            *value = if next == 0.0 { 0.0 } else { next };
        } else {
            let next = self.base.global.get(key) + delta;
            self.global_overrides
                .push((key, if next == 0.0 { 0.0 } else { next }));
        }
    }

    pub fn set_durin_delta(&mut self, delta: u32) {
        self.durin_delta = delta;
    }

    pub fn push_gold_source(&mut self, name: &'a str, amount: u32) {
        self.added_gold_sources.push((name, amount));
    }

    pub fn increment_tag_count(&mut self, tag: &'a str) {
        if let Some((_, count)) = self.tag_deltas.iter_mut().find(|(t, _)| *t == tag) {
            *count += 1;
        } else {
            self.tag_deltas.push((tag, 1));
        }
    }

    pub fn mark_refresh_qualified(&mut self) {
        self.refresh_qualified = true;
    }

    pub fn increment_qualified_count(&mut self, tag: &'a str, min: u8) {
        if let Some((_, _, count)) = self
            .qualified_deltas
            .iter_mut()
            .find(|(t, m, _)| *t == tag && *m == min)
        {
            *count += 1;
        } else {
            self.qualified_deltas.push((tag, min, 1));
        }
    }

    pub fn as_view(&self) -> TradeLayoutView<'_> {
        TradeLayoutView {
            base: self.base,
            base_names: &self.base_names,
            trade_names: &self.trade_names,
            global_overrides: &self.global_overrides,
            tag_deltas: &self.tag_deltas,
            qualified_deltas: &self.qualified_deltas,
            refresh_qualified: self.refresh_qualified,
            added_gold_sources: &self.added_gold_sources,
            durin_delta: self.durin_delta,
            durin_lines: self.durin_lines,
        }
    }
}
