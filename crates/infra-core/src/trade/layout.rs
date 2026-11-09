//! Trade evaluation borrows the fixed base and only owns candidate changes.
use std::borrow::Cow;
use std::collections::HashMap;

use smallvec::SmallVec;

use crate::global_resource::{GlobalInjectManifest, GlobalResourcePool};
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
    global: &'a GlobalResourcePool,
    inject: &'a GlobalInjectManifest,
    tag_counts: &'a HashMap<String, u8>,
    qualified_counts: &'a HashMap<String, u8>,
    gold_sources: &'a [(String, u32, bool)],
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
            global: &base.global,
            inject: &base.global_inject,
            tag_counts: &base.trade_tagged_count_sum,
            qualified_counts: &base.trade_stations_tagged_gte,
            gold_sources: &base.trade_gold_line_sources,
            durin_lines: base.durin_virtual_lines(),
        }
    }

    pub(crate) fn base_contains(&self, name: &str) -> bool {
        self.base.base_workforce.iter().any(|n| n == name) || self.base_names.contains(&name)
    }

    pub(crate) fn trade_contains(&self, name: &str) -> bool {
        self.base.trade_workforce.iter().any(|n| n == name) || self.trade_names.contains(&name)
    }

    pub(crate) fn global(&self) -> &'a GlobalResourcePool {
        self.global
    }
    pub(crate) fn inject(&self) -> &'a GlobalInjectManifest {
        self.inject
    }
    pub(crate) fn tag_counts(&self) -> &'a HashMap<String, u8> {
        self.tag_counts
    }
    pub(crate) fn qualified_counts(&self) -> &'a HashMap<String, u8> {
        self.qualified_counts
    }
    pub(crate) fn gold_sources(&self) -> &'a [(String, u32, bool)] {
        self.gold_sources
    }
    pub(crate) fn durin_lines(&self) -> u32 {
        self.durin_lines
    }

    pub(crate) fn power_station_count(&self) -> u8 {
        self.global
            .effective_power_station_count(self.base.power_station_count)
    }
}

/// Only fields changed by candidate projection are eligible for copying.
#[derive(Debug)]
pub(crate) struct TradeLayoutProjection<'a> {
    base: &'a LayoutContext,
    pub base_names: SmallVec<[&'a str; 5]>,
    pub trade_names: SmallVec<[&'a str; 5]>,
    pub durin_lines: u32,
    pub global: Cow<'a, GlobalResourcePool>,
    pub inject: Cow<'a, GlobalInjectManifest>,
    pub tag_counts: Cow<'a, HashMap<String, u8>>,
    pub qualified_counts: Cow<'a, HashMap<String, u8>>,
    pub gold_sources: Cow<'a, [(String, u32, bool)]>,
}

impl<'a> TradeLayoutProjection<'a> {
    pub fn new(base: &'a LayoutContext) -> Self {
        Self {
            base,
            base_names: SmallVec::new(),
            trade_names: SmallVec::new(),
            durin_lines: base.durin_virtual_lines(),
            global: Cow::Borrowed(&base.global),
            inject: Cow::Borrowed(&base.global_inject),
            tag_counts: Cow::Borrowed(&base.trade_tagged_count_sum),
            qualified_counts: Cow::Borrowed(&base.trade_stations_tagged_gte),
            gold_sources: Cow::Borrowed(&base.trade_gold_line_sources),
        }
    }

    pub fn as_view(&self) -> TradeLayoutView<'_> {
        TradeLayoutView {
            base: self.base,
            base_names: &self.base_names,
            trade_names: &self.trade_names,
            global: &self.global,
            inject: &self.inject,
            tag_counts: &self.tag_counts,
            qualified_counts: &self.qualified_counts,
            gold_sources: &self.gold_sources,
            durin_lines: self.durin_lines,
        }
    }
}
