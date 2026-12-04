use std::sync::Arc;

use smallvec::SmallVec;

pub use crate::layout::{LayoutContext, SharedLayout, DEFAULT_DORM_OCCUPANT_COUNT};

/// 兼容旧名；新代码请用 [`LayoutContext`]。
pub type TradeLayoutContext = LayoutContext;

use super::layout::TradeLayoutView;
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;
use crate::types::{Action, CompiledAtom, Phase, RecipeKind};

pub(crate) const PRED_DOCUS_BUFF: u16 = 1 << 0;
pub(crate) const PRED_WITCH_E2: u16 = 1 << 1;
pub(crate) const PRED_LONG_INVEST: u16 = 1 << 2;
pub(crate) const PRED_LONG_TIER_UP: u16 = 1 << 3;
pub(crate) const PRED_LONG_TIER_0: u16 = 1 << 4;
pub(crate) const PRED_TAILOR_BETA: u16 = 1 << 5;
pub(crate) const PRED_TAILOR_ALPHA: u16 = 1 << 6;
pub(crate) const PRED_PEPE_EXCLUSIVE: u16 = 1 << 7;
pub(crate) const PRED_PEPE_FORBIDDEN_FLAT_EFF: u16 = 1 << 8;
pub(crate) const PRED_CLOSURE: u16 = 1 << 9;
pub(crate) const PRED_BLACKKEY_PERCEPTION: u16 = 1 << 10;
pub(crate) const PRED_TEX_MOQI: u16 = 1 << 11;
pub(crate) const PRED_EUREKA: u16 = 1 << 12;

/// 德克萨斯 E2「默契」；企鹅物流德能 bond 识别用。
pub(crate) const TEX_MOQI_BUFF: &str = "trade_ord_limit&cost_P[010]";
/// 黑键·乐感（宿舍人数 → 感知）；E2 组合短路识别用。
pub(crate) const BLACKKEY_PERCEPTION_BUFF: &str = "trade_ord_spd_bd_n1[000]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradeOrderKind {
    #[default]
    Gold,
    Originium,
}

impl TradeOrderKind {
    pub fn as_recipe_kind(self) -> RecipeKind {
        match self {
            Self::Gold => RecipeKind::Gold,
            Self::Originium => RecipeKind::Originium,
        }
    }

    pub fn is_gold(self) -> bool {
        matches!(self, Self::Gold)
    }
}

/// 贸易站排班假设：同类订单站共用同一三人组（L1 搜索简化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct TradeStationScenario {
    pub gold_order_stations: u8,
    pub originium_order_stations: u8,
}

impl TradeStationScenario {
    /// 默认基准：3 站 = 2 赤金订单 + 1 源石（固源岩）订单。
    pub fn standard_three_stations() -> Self {
        Self {
            gold_order_stations: 2,
            originium_order_stations: 1,
        }
    }

    pub fn total_stations(self) -> u8 {
        self.gold_order_stations
            .saturating_add(self.originium_order_stations)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum TradeSearchOrderMode {
    /// 单订单类型求值（调试 / 专精站）。
    Single(TradeOrderKind),
    /// 按站数加权求和（默认 2 赤金 + 1 源石）。
    Stations(TradeStationScenario),
}

impl Default for TradeSearchOrderMode {
    fn default() -> Self {
        Self::Stations(TradeStationScenario::standard_three_stations())
    }
}

#[derive(Debug, Clone)]
pub struct TradeOperator {
    pub name: String,
    pub elite: u8,
    pub buff_ids: Vec<String>,
    pub tags: Vec<String>,
    /// 建池时预编译；手动构造的干员用空切片。
    pub compiled_atoms: Arc<[CompiledAtom]>,
}

/// 房间执行期间借用干员身份，不拥有姓名、技能、标签或预编译 atoms。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TradeOperatorRef<'a> {
    pub name: &'a str,
    pub elite: u8,
    pub buff_ids: &'a [String],
    pub tags: &'a [String],
    pub compiled_atoms: &'a [CompiledAtom],
    pub static_predicate_mask: Option<u16>,
}

impl TradeOperatorRef<'_> {
    pub(crate) fn tier(&self) -> PromotionTier {
        PromotionTier::from_elite(self.elite)
    }

    #[inline]
    pub(crate) fn static_predicates(&self) -> Option<u16> {
        self.static_predicate_mask
    }
}

pub(crate) fn compute_trade_static_predicate_mask(
    name: &str,
    elite: u8,
    buff_ids: &[String],
    table: &SkillTable,
) -> u16 {
    let tier = PromotionTier::from_elite(elite);
    let mut mask = 0u16;
    if is_docus_buff_uncached(buff_ids, table) {
        mask |= PRED_DOCUS_BUFF;
    }
    if is_witch_e2_uncached(name, tier, buff_ids, table) {
        mask |= PRED_WITCH_E2;
    }
    if is_long_invest_uncached(name, buff_ids, table) {
        mask |= PRED_LONG_INVEST;
    }
    if name == "龙舌兰" && tier == PromotionTier::TierUp {
        mask |= PRED_LONG_TIER_UP;
    }
    if name == "龙舌兰" && tier == PromotionTier::Tier0 {
        mask |= PRED_LONG_TIER_0;
    }
    if is_tailor_beta_uncached(buff_ids, table) {
        mask |= PRED_TAILOR_BETA;
    }
    if is_tailor_alpha_uncached(buff_ids, table) {
        mask |= PRED_TAILOR_ALPHA;
    }
    if is_pepe_exclusive_uncached(buff_ids, table) {
        mask |= PRED_PEPE_EXCLUSIVE;
    }
    if is_pepe_forbidden_flat_eff_uncached(name, buff_ids, table) {
        mask |= PRED_PEPE_FORBIDDEN_FLAT_EFF;
    }
    if is_closure_uncached(tier, buff_ids, table) {
        mask |= PRED_CLOSURE;
    }
    if is_blackkey_perception_uncached(tier, buff_ids) {
        mask |= PRED_BLACKKEY_PERCEPTION;
    }
    if is_tex_moqi_uncached(name, buff_ids) {
        mask |= PRED_TEX_MOQI;
    }
    if is_eureka_uncached(buff_ids, table) {
        mask |= PRED_EUREKA;
    }
    mask
}

pub(crate) fn is_docus_buff_uncached(buff_ids: &[String], table: &SkillTable) -> bool {
    buff_ids.iter().any(|bid| {
        bid == "trade_ord_law[000]"
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "breach"
                    )
                })
            })
    })
}

pub(crate) fn is_witch_e2_uncached(
    name: &str,
    tier: PromotionTier,
    buff_ids: &[String],
    table: &SkillTable,
) -> bool {
    name == "巫恋"
        && tier == PromotionTier::TierUp
        && buff_ids.iter().any(|bid| {
            table
                .get(bid)
                .and_then(|s| {
                    s.atoms.iter().find_map(|a| match a.action {
                        Action::PeerEffAbsorb { rate_per_peer } => Some(rate_per_peer),
                        _ => None,
                    })
                })
                .is_some_and(|r| r > 0.0)
        })
}

pub(crate) fn is_long_invest_uncached(name: &str, buff_ids: &[String], table: &SkillTable) -> bool {
    name == "龙舌兰"
        && buff_ids.iter().any(|bid| {
            bid.starts_with("trade_ord_long")
                || table.get(bid).is_some_and(|s| {
                    s.atoms.iter().any(|a| {
                        matches!(a.action, Action::AddOrderLmdBonus { .. })
                            || matches!(
                                a.action,
                                Action::TagOrder { ref tag } if tag == "long_invest"
                            )
                    })
                })
        })
}

pub(crate) fn is_tailor_beta_uncached(buff_ids: &[String], table: &SkillTable) -> bool {
    buff_ids.iter().any(|bid| {
        matches!(
            bid.as_str(),
            "trade_ord_wt&cost[010]" | "trade_ord_wt&cost[011]" | "trade_ord_wt&cost[012]"
        ) || table.get(bid).is_some_and(|s| {
            s.atoms.iter().any(|a| {
                matches!(
                    a.action,
                    Action::TagOrder { ref tag } if tag == "tailor_beta"
                )
            })
        })
    })
}

pub(crate) fn is_tailor_alpha_uncached(buff_ids: &[String], table: &SkillTable) -> bool {
    buff_ids.iter().any(|bid| {
        matches!(
            bid.as_str(),
            "trade_ord_wt&cost[000]"
                | "trade_ord_wt&cost[001]"
                | "trade_ord_wt&cost[002]"
                | "trade_ord_wt&cost[003]"
        ) || table.get(bid).is_some_and(|s| {
            s.atoms.iter().any(|a| {
                matches!(
                    a.action,
                    Action::TagOrder { ref tag } if tag == "tailor_alpha"
                )
            })
        })
    })
}

pub(crate) fn is_pepe_exclusive_uncached(buff_ids: &[String], table: &SkillTable) -> bool {
    buff_ids.iter().any(|bid| {
        bid.starts_with("trade_ord_pepe")
            || table.get(bid).is_some_and(|s| {
                s.atoms.iter().any(|a| {
                    matches!(
                        a.action,
                        Action::TagOrder { ref tag } if tag == "pepe_exclusive"
                    )
                })
            })
    })
}

/// `constant` 阶段 `AddFlatEff` 之和（佩佩站互斥判定用）。
pub(crate) fn is_pepe_forbidden_flat_eff_uncached(
    name: &str,
    buff_ids: &[String],
    table: &SkillTable,
) -> bool {
    if name == "佩佩" {
        return false;
    }
    let mut flat = 0.0;
    for bid in buff_ids {
        let Some(skill) = table.get(bid) else {
            continue;
        };
        for atom in &skill.atoms {
            if atom.phase == Phase::Constant {
                if let Action::AddFlatEff { value, .. } = atom.action {
                    flat += value;
                }
            }
        }
    }
    flat > 0.0
}

pub(crate) fn is_closure_uncached(
    tier: PromotionTier,
    buff_ids: &[String],
    table: &SkillTable,
) -> bool {
    if tier == PromotionTier::Tier0 {
        return false;
    }
    buff_ids.iter().any(|bid| {
        table.get(bid).is_some_and(|s| {
            s.atoms.iter().any(|a| {
                matches!(
                    a.action,
                    Action::TagOrder { ref tag } if tag == "closure_special"
                )
            })
        })
    })
}

pub(crate) fn is_blackkey_perception_uncached(tier: PromotionTier, buff_ids: &[String]) -> bool {
    tier == PromotionTier::TierUp && buff_ids.iter().any(|b| b == BLACKKEY_PERCEPTION_BUFF)
}

pub(crate) fn is_tex_moqi_uncached(name: &str, buff_ids: &[String]) -> bool {
    name == "德克萨斯" && buff_ids.iter().any(|b| b == TEX_MOQI_BUFF)
}

pub(crate) fn is_eureka_uncached(buff_ids: &[String], table: &SkillTable) -> bool {
    buff_ids.iter().any(|bid| {
        table.get(bid).is_some_and(|s| {
            s.atoms.iter().any(|a| {
                matches!(
                    a.action,
                    Action::TagOrder { ref tag } if tag == "eureka"
                )
            })
        })
    })
}

impl Default for TradeOperator {
    fn default() -> Self {
        Self::new("", 0, Vec::new())
    }
}

impl TradeOperator {
    pub(crate) fn as_ref(&self) -> TradeOperatorRef<'_> {
        TradeOperatorRef {
            name: &self.name,
            elite: self.elite,
            buff_ids: &self.buff_ids,
            tags: &self.tags,
            compiled_atoms: &self.compiled_atoms,
            static_predicate_mask: None,
        }
    }

    pub fn tier(&self) -> PromotionTier {
        PromotionTier::from_elite(self.elite)
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t == tag)
    }

    pub fn new(name: impl Into<String>, elite: u8, buff_ids: Vec<String>) -> Self {
        Self {
            name: name.into(),
            elite,
            buff_ids,
            tags: Vec::new(),
            compiled_atoms: Arc::from([]),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TradeRoomInput {
    pub level: u8,
    pub operators: Vec<TradeOperator>,
    pub order_count: Option<i32>,
    pub mood: f64,
    /// 基建内制造站赤金真实生产线数（默认 0；搜索常用 4）。
    pub gold_production_lines: Option<u32>,
    /// 杜林族干员提供的虚拟赤金线（鸿雪精2「际崖居民」）。
    pub durin_virtual_lines: Option<u32>,
    /// 进驻贸易站前已积累的人间烟火（铎铃心情链）。
    pub human_fireworks: Option<f64>,
    pub layout: SharedLayout,
    /// 当前贸易站处理的订单类型（赤金 / 固源岩源石订单）。
    pub active_order_kind: TradeOrderKind,
}

/// 自持引用槽位，借用生命周期只依赖真实身份和共享布局。
#[derive(Debug, Clone)]
pub(crate) struct TradeRoomView<'a, 'layout> {
    pub level: u8,
    pub operators: SmallVec<[TradeOperatorRef<'a>; 5]>,
    pub order_count: Option<i32>,
    pub mood: f64,
    pub gold_production_lines: Option<u32>,
    pub durin_virtual_lines: Option<u32>,
    pub human_fireworks: Option<f64>,
    pub layout: TradeLayoutView<'layout>,
    pub active_order_kind: TradeOrderKind,
}

impl TradeRoomInput {
    pub(crate) fn as_view(&self) -> TradeRoomView<'_, '_> {
        TradeRoomView {
            level: self.level,
            operators: self.operators.iter().map(TradeOperator::as_ref).collect(),
            order_count: self.order_count,
            mood: self.mood,
            gold_production_lines: self.gold_production_lines,
            durin_virtual_lines: self.durin_virtual_lines,
            human_fireworks: self.human_fireworks,
            layout: TradeLayoutView::new(&self.layout),
            active_order_kind: self.active_order_kind,
        }
    }

    pub fn operator_names(&self) -> Vec<&str> {
        self.operators.iter().map(|o| o.name.as_str()).collect()
    }

    pub fn with_operators(level: u8, operators: Vec<TradeOperator>) -> Self {
        Self {
            level,
            operators,
            order_count: None,
            mood: 24.0,
            gold_production_lines: None,
            durin_virtual_lines: None,
            human_fireworks: None,
            layout: Arc::new(LayoutContext::default()),
            active_order_kind: TradeOrderKind::Gold,
        }
    }

    pub fn with_order_kind(mut self, kind: TradeOrderKind) -> Self {
        self.active_order_kind = kind;
        self
    }
}
