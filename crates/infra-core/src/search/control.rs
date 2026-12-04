mod classify;
mod policy;
mod sequential;

use std::collections::HashSet;

use serde::Serialize;

use crate::error::Result;
use crate::layout::LayoutContext;
use crate::pool::ControlPool;
use crate::scoring::ScoringPolicyId;
use crate::skill_table::SkillTable;

pub use classify::{
    control_efficiency_fill_sort_weight, control_entry_core_inject_fill,
    control_entry_deferred_trade_tags, control_entry_dynamic_trade_tags,
    control_entry_layered_fill, control_entry_mood_cost_fill, control_entry_plugin_fill,
};
pub(crate) use policy::{
    control_inject_policy_sort_key_for_assignment, control_inject_policy_sort_key_upper_bound,
    project_control_inject,
};
use sequential::search_control_in_order;

/// 木天蓼 consumer：贸易/制造侧的泰拉大陆调查团。
pub const MATATABI_CONSUMER_NAME: &str = "泰拉大陆调查团";

/// 中枢具名排序 policy 的完整分解。
///
/// 当前中枢排序策略（`ControlInjectRawSumV0`）：
/// ```text
/// sort_key = trade_inject + manu_gold_inject + manu_br_inject
/// ```
/// 这是局部注入排序策略：三项均为可解释效率百分比分量。它不是
/// 贸易/制造平衡公式；vpower、木天蓼、心情扣分也不在中枢 policy 里预支，
/// 而是分别在制造 resolve、调查团 consumer、轮换层体现。
#[derive(Debug, Clone, Serialize, Default)]
pub struct ControlPolicyBreakdown {
    /// 具名局部排序策略；不是生产效率。
    pub policy: ScoringPolicyId,
    /// 贸易效率注入%
    pub trade_inject_pct: f64,
    /// 赤金制造效率注入%
    pub manu_gold_inject_pct: f64,
    /// 经验书制造效率注入%
    pub manu_br_inject_pct: f64,
    /// 当前注入排序 key = trade + gold + br；仅用于中枢候选排序。
    pub inject_subtotal: f64,
    /// 虚拟发电站数
    pub virtual_power: f64,
    /// 木天蓼点数
    pub matatabi: f64,
    /// 本班是否有调查团 consumer
    pub matatabi_consumer_active: bool,
    /// 心情消耗总和 (>0 的部分)
    pub mood_penalty: f64,
    /// 体系外散件排序分量（单走八幡海铃等；与 +7/+2 同层比较）。
    pub loose_piece_sort_component: f64,
    /// 心情补位排序分量（EW / 玛恩纳等；低于效率散件）。
    pub mood_fill_sort_component: f64,
    /// 线索补位排序分量（低于心情）。
    pub clue_fill_sort_component: f64,
    /// policy 排序键；中枢补位按 组合体系(pinned) → 散件 → 心情 → 线索。
    pub policy_sort_key: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlSearchHit {
    pub names: Vec<String>,
    pub trade_inject_pct: f64,
    pub manu_gold_inject_pct: f64,
    /// 具名 policy 明细
    pub breakdown: ControlPolicyBreakdown,
}

/// 中枢补位策略：公孙分层补位：注入散件 → 心情 → 线索。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlFillPolicy {
    /// 公孙分层补位：注入散件 → 心情 → 线索。
    #[default]
    LayeredFill,
}

#[derive(Debug, Clone)]
pub struct ControlSearchOptions {
    pub max_operators: u8,
    pub top_k: usize,
    pub mood: f64,
    pub layout: LayoutContext,
    /// 本班编制是否已有调查团在贸易/制造上岗；无 consumer 时木天蓼不计正分。
    pub matatabi_consumer_active: bool,
    /// 组合必须包含这些干员（如 `orchestration_rules` / Plan 已钉死的中枢位）。
    pub must_include: HashSet<String>,
    /// 候选组最低命中数；约束合法组合，不改变实际效率排序。
    pub candidate_requirements: Vec<(HashSet<String>, u8)>,
    pub fill_policy: ControlFillPolicy,
    /// 当前班次可用办公室的最高静态加成；仅用于琴柳的条件准入特判。
    pub saileach_best_office_pct: Option<f64>,
    /// Plan 是否硬要求琴柳。硬要求时不能由该特判移除。
    pub saileach_required: bool,
    pub mood_model: Option<std::sync::Arc<crate::mood::MoodModel>>,
    pub cancel: crate::cancel::CancelToken,
}

impl Default for ControlSearchOptions {
    fn default() -> Self {
        Self {
            max_operators: 5,
            top_k: 20,
            mood: 24.0,
            layout: LayoutContext::default(),
            matatabi_consumer_active: false,
            must_include: HashSet::new(),
            candidate_requirements: Vec::new(),
            fill_policy: ControlFillPolicy::default(),
            saileach_best_office_pct: None,
            saileach_required: false,
            mood_model: None,
            cancel: crate::cancel::CancelToken::none(),
        }
    }
}

/// 中枢满编搜索；使用顺序 policy。
pub fn search_control_combos(
    pool: &ControlPool,
    table: &SkillTable,
    options: &ControlSearchOptions,
) -> Result<Vec<ControlSearchHit>> {
    search_control_combos_with_eligibility(pool, table, options, None)
}

/// Apply a caller-owned feasibility constraint before ranking/top-K. The public
/// search keeps its existing policy when no structural constraint is supplied.
pub(crate) fn search_control_combos_with_eligibility(
    pool: &ControlPool,
    table: &SkillTable,
    options: &ControlSearchOptions,
    eligibility: Option<&(dyn Fn(&[String]) -> bool + Sync)>,
) -> Result<Vec<ControlSearchHit>> {
    search_control_in_order(pool, table, options, eligibility)
}
