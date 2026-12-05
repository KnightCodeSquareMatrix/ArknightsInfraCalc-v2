use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::efficiency::Efficiency;
use crate::error::Result;
use crate::export::maa::MaaScheduleImport;
use crate::instances::OperatorInstances;
use crate::layout::BaseBlueprint;
use crate::operbox::{default_operbox_full_e2_path, OperBox};
use crate::schedule::{DailyTotals, TimedRotationProfile, TimedRotationRequest};
use crate::search::{ManuSearchReport, TradeSearchReport};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;

use super::eval::{
    default_schedule_export_path, run_schedule_eval_probe_from_schedule_with_model_and_cancel,
    run_schedule_eval_probe_with_model_and_cancel,
};
use super::probe::LayoutProbe;

/// 与运行时 `data_fingerprint` 同批启动字节构建的只读基线快照。
#[derive(Debug, Clone)]
pub struct BaselineSnapshot {
    pub operbox: OperBox,
    pub schedule: MaaScheduleImport,
    pub baseline_label: String,
}

#[derive(Debug, Clone)]
pub struct BoxProfileOptions {
    pub top_k: usize,
    pub rotation_profile: TimedRotationProfile,
    pub rotation_request: Option<TimedRotationRequest>,
    pub system_preferences: std::collections::HashMap<String, String>,
    /// 菲亚梅塔主力回岗覆盖开关；`false` 时 current 排班不生成回岗动作。
    pub fiammetta_enable: bool,
    pub support_combinations_enable: bool,
    /// baseline 练度（默认 full_e2，用于公孙 schedule eval）。
    pub baseline_operbox: Option<PathBuf>,
    /// 公孙参考排班 JSON（默认 `schedule_export.json`）。
    pub baseline_schedule: Option<PathBuf>,
    /// 启动期已锁定与 `data_fingerprint` 绑定的基线快照；无自定义路径时优先使用。
    pub baseline_snapshot: Option<Arc<BaselineSnapshot>>,
    pub mood_model: Option<Arc<crate::mood::MoodModel>>,
    pub gap_warn: f64,
    pub gap_critical: f64,
    pub cancel: crate::cancel::CancelToken,
}

impl Default for BoxProfileOptions {
    fn default() -> Self {
        Self {
            top_k: 10,
            rotation_profile: TimedRotationProfile::default(),
            rotation_request: None,
            system_preferences: std::collections::HashMap::new(),
            fiammetta_enable: true,
            support_combinations_enable: false,
            baseline_operbox: None,
            baseline_schedule: None,
            baseline_snapshot: None,
            mood_model: None,
            gap_warn: 0.08,
            gap_critical: 0.20,
            cancel: crate::cancel::CancelToken::none(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GapSeverity {
    Ok,
    Warn,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComboSnapshot {
    pub operators: Vec<String>,
    pub final_efficiency: Efficiency,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mechanic_equivalent_efficiency: Option<Efficiency>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DomainMetric {
    pub id: Cow<'static, str>,
    pub label: Cow<'static, str>,
    pub current: ComboSnapshot,
    pub baseline: ComboSnapshot,
    pub gap_ratio: f64,
    pub severity: GapSeverity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    PromoteTierUp,
    Acquire,
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProfileAction {
    pub priority: String,
    pub kind: ActionKind,
    pub operator: String,
    pub domain_id: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_elite: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier_up_requirement: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperboxSummary {
    pub owned: usize,
    #[serde(alias = "elite2")]
    pub tier_up_owned: usize,
    pub trade_pool_ready: usize,
    pub manufacture_pool_ready: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RotationSnapshot {
    pub daily_trade_efficiency: Efficiency,
    pub daily_manufacture_efficiency: Efficiency,
    pub daily_power_efficiency: Efficiency,
}

/// 已定岗位的只读画像输入，不负责搜索或排班。
pub struct BoxProfileMetrics<'a> {
    pub owned: usize,
    pub tier_up_owned: usize,
    pub trade_pool_ready: usize,
    pub manufacture_pool_ready: usize,
    pub trade_report: &'a TradeSearchReport,
    pub manu_report: &'a ManuSearchReport,
    pub daily: &'a DailyTotals,
    pub daily_is_estimate: bool,
    pub rotation_profile: TimedRotationProfile,
}

impl<'a> From<&'a LayoutProbe> for BoxProfileMetrics<'a> {
    fn from(probe: &'a LayoutProbe) -> Self {
        Self {
            owned: probe.owned,
            tier_up_owned: probe.tier_up_owned,
            trade_pool_ready: probe.trade_pool_ready,
            manufacture_pool_ready: probe.manufacture_pool_ready,
            trade_report: &probe.trade_report,
            manu_report: &probe.manu_report,
            daily: &probe.rotation.daily,
            rotation_profile: probe.rotation.profile,
            daily_is_estimate: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BoxProfile {
    pub schema_version: u32,
    pub rotation_profile: TimedRotationProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_is_estimate: Option<bool>,
    pub layout_label: String,
    pub operbox_label: String,
    pub baseline_label: String,
    pub summary: OperboxSummary,
    pub domains: Vec<DomainMetric>,
    pub rotation: RotationSnapshot,
    pub baseline_rotation: RotationSnapshot,
    pub actions: Vec<ProfileAction>,
    pub flags: Vec<String>,
    pub narration_hints: Vec<String>,
}

pub fn build_box_profile(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    layout_label: &str,
    operbox_label: &str,
    options: &BoxProfileOptions,
) -> Result<BoxProfile> {
    options.cancel.check()?;
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    // current：用户练度 → solver 排班；baseline：公孙固定编制 + 顶配练度 eval。
    let rotation_request = options
        .rotation_request
        .unwrap_or(TimedRotationRequest::Named(options.rotation_profile));
    let current = super::probe::run_user_rotation_probe_with_request_and_preferences_with_model(
        blueprint,
        operbox,
        instances,
        table,
        options.top_k,
        rotation_request,
        &options.system_preferences,
        options.fiammetta_enable,
        options.support_combinations_enable,
        None,
        options.mood_model.as_deref(),
        &options.cancel,
    )?;
    build_box_profile_from_current_probe(
        &current,
        blueprint,
        operbox,
        instances,
        table,
        layout_label,
        operbox_label,
        options,
    )
}

pub fn build_box_profile_from_current_probe(
    current: &LayoutProbe,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    layout_label: &str,
    operbox_label: &str,
    options: &BoxProfileOptions,
) -> Result<BoxProfile> {
    build_box_profile_from_metrics(
        &BoxProfileMetrics::from(current),
        blueprint,
        operbox,
        instances,
        table,
        layout_label,
        operbox_label,
        options,
    )
}

pub fn build_box_profile_from_metrics(
    current: &BoxProfileMetrics<'_>,
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    layout_label: &str,
    operbox_label: &str,
    options: &BoxProfileOptions,
) -> Result<BoxProfile> {
    options.cancel.check()?;
    if let Some(model) = options.mood_model.as_deref() {
        model.validate()?;
    }
    if options.baseline_schedule.is_none() && options.baseline_operbox.is_none() {
        if let Some(snapshot) = options.baseline_snapshot.as_deref() {
            let baseline = run_schedule_eval_probe_from_schedule_with_model_and_cancel(
                blueprint,
                &snapshot.operbox,
                instances,
                table,
                &snapshot.schedule,
                options.mood_model.as_deref(),
                &options.cancel,
            )?;
            return Ok(assemble_box_profile(
                current,
                &BoxProfileMetrics::from(&baseline),
                operbox,
                layout_label,
                operbox_label,
                snapshot.baseline_label.clone(),
                options,
            ));
        }
    }

    let schedule_path = match options.baseline_schedule.clone() {
        Some(path) => path,
        None => default_schedule_export_path()?,
    };
    let full_e2_path = match options.baseline_operbox.clone() {
        Some(path) => path,
        None => default_operbox_full_e2_path()?,
    };
    let baseline_operbox = OperBox::load(&full_e2_path)?;
    let baseline_label = format!("{} (full_e2)", schedule_path.display());

    let baseline = run_schedule_eval_probe_with_model_and_cancel(
        blueprint,
        &baseline_operbox,
        instances,
        table,
        &schedule_path,
        options.mood_model.as_deref(),
        &options.cancel,
    )?;

    Ok(assemble_box_profile(
        current,
        &BoxProfileMetrics::from(&baseline),
        operbox,
        layout_label,
        operbox_label,
        baseline_label,
        options,
    ))
}

fn assemble_box_profile(
    current: &BoxProfileMetrics<'_>,
    baseline: &BoxProfileMetrics<'_>,
    operbox: &OperBox,
    layout_label: &str,
    operbox_label: &str,
    baseline_label: String,
    options: &BoxProfileOptions,
) -> BoxProfile {
    let domains = build_domains(current, baseline, options);
    let actions = build_actions(operbox, &domains);
    let flags = build_flags(&domains);
    let narration_hints = build_narration_hints(&domains, current, baseline);
    let rotation = rotation_snapshot(current);
    let baseline_rotation = rotation_snapshot(baseline);

    BoxProfile {
        schema_version: 4,
        rotation_profile: current.rotation_profile,
        daily_is_estimate: current.daily_is_estimate.then_some(true),
        layout_label: layout_label.to_string(),
        operbox_label: operbox_label.to_string(),
        baseline_label,
        summary: OperboxSummary {
            owned: current.owned,
            tier_up_owned: current.tier_up_owned,
            trade_pool_ready: current.trade_pool_ready,
            manufacture_pool_ready: current.manufacture_pool_ready,
        },
        domains,
        rotation,
        baseline_rotation,
        actions,
        flags,
        narration_hints,
    }
}

pub(super) fn rotation_snapshot(probe: &BoxProfileMetrics<'_>) -> RotationSnapshot {
    RotationSnapshot {
        daily_trade_efficiency: probe.daily.trade,
        daily_manufacture_efficiency: probe.daily.manufacture,
        daily_power_efficiency: probe.daily.power,
    }
}

fn gap_ratio(current: f64, baseline: f64) -> f64 {
    if baseline.abs() < f64::EPSILON {
        0.0
    } else {
        (current - baseline) / baseline
    }
}

fn efficiency_gap(current: Efficiency, baseline: Efficiency) -> f64 {
    gap_ratio(current.as_f64(), baseline.as_f64())
}

fn severity(gap: f64, warn: f64, critical: f64) -> GapSeverity {
    if gap <= -critical {
        GapSeverity::Critical
    } else if gap <= -warn {
        GapSeverity::Warn
    } else {
        GapSeverity::Ok
    }
}

pub(super) fn build_domains(
    current: &BoxProfileMetrics<'_>,
    baseline: &BoxProfileMetrics<'_>,
    options: &BoxProfileOptions,
) -> Vec<DomainMetric> {
    let mut out = Vec::new();

    if let (Some(g), Some(bg)) = (
        current.trade_report.gold_order_line.as_ref(),
        baseline.trade_report.gold_order_line.as_ref(),
    ) {
        let gap = efficiency_gap(g.final_efficiency, bg.final_efficiency);
        out.push(DomainMetric {
            id: Cow::Borrowed("trade_gold"),
            label: Cow::Borrowed("贸易·赤金线"),
            current: ComboSnapshot {
                operators: g.names.clone(),
                final_efficiency: g.final_efficiency,
                mechanic_equivalent_efficiency: Some(g.mechanic_equivalent_efficiency),
            },
            baseline: ComboSnapshot {
                operators: bg.names.clone(),
                final_efficiency: bg.final_efficiency,
                mechanic_equivalent_efficiency: Some(bg.mechanic_equivalent_efficiency),
            },
            gap_ratio: gap,
            severity: severity(gap, options.gap_warn, options.gap_critical),
        });
    }

    if let (Some(o), Some(bo)) = (
        current.trade_report.originium_order_line.as_ref(),
        baseline.trade_report.originium_order_line.as_ref(),
    ) {
        let gap = efficiency_gap(o.final_efficiency, bo.final_efficiency);
        out.push(DomainMetric {
            id: Cow::Borrowed("trade_originium"),
            label: Cow::Borrowed("贸易·订单/源石线"),
            current: ComboSnapshot {
                operators: o.names.clone(),
                final_efficiency: o.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            baseline: ComboSnapshot {
                operators: bo.names.clone(),
                final_efficiency: bo.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            gap_ratio: gap,
            severity: severity(gap, options.gap_warn, options.gap_critical),
        });
    }

    {
        let c = &current.manu_report.best;
        let b = &baseline.manu_report.best;
        let gap = efficiency_gap(c.final_efficiency, b.final_efficiency);
        out.push(DomainMetric {
            id: Cow::Borrowed("manufacture_total"),
            label: Cow::Borrowed("制造·综合"),
            current: ComboSnapshot {
                operators: c.names.clone(),
                final_efficiency: c.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            baseline: ComboSnapshot {
                operators: b.names.clone(),
                final_efficiency: b.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            gap_ratio: gap,
            severity: severity(gap, options.gap_warn, options.gap_critical),
        });
    }

    if let (Some(g), Some(bg)) = (
        current.manu_report.gold_line.as_ref(),
        baseline.manu_report.gold_line.as_ref(),
    ) {
        let gap = efficiency_gap(g.final_efficiency, bg.final_efficiency);
        out.push(DomainMetric {
            id: Cow::Borrowed("manufacture_gold"),
            label: Cow::Borrowed("制造·赤金产线"),
            current: ComboSnapshot {
                operators: g.names.clone(),
                final_efficiency: g.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            baseline: ComboSnapshot {
                operators: bg.names.clone(),
                final_efficiency: bg.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            gap_ratio: gap,
            severity: severity(gap, options.gap_warn, options.gap_critical),
        });
    }

    if let (Some(e), Some(be)) = (
        current.manu_report.battle_record_line.as_ref(),
        baseline.manu_report.battle_record_line.as_ref(),
    ) {
        let gap = efficiency_gap(e.final_efficiency, be.final_efficiency);
        out.push(DomainMetric {
            id: Cow::Borrowed("manufacture_battle_record"),
            label: Cow::Borrowed("制造·经验产线"),
            current: ComboSnapshot {
                operators: e.names.clone(),
                final_efficiency: e.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            baseline: ComboSnapshot {
                operators: be.names.clone(),
                final_efficiency: be.final_efficiency,
                mechanic_equivalent_efficiency: None,
            },
            gap_ratio: gap,
            severity: severity(gap, options.gap_warn, options.gap_critical),
        });
    }

    let gap = efficiency_gap(current.daily.trade, baseline.daily.trade);
    let (trade_label, manufacture_label) = if current.daily_is_estimate {
        ("自动·按输入时长估算贸易均值", "自动·按输入时长估算制造均值")
    } else if options.rotation_profile == crate::schedule::TimedRotationProfile::Abc12_12_12 {
        (
            "轮休·36h周期归一化日均贸易加权",
            "轮休·36h周期归一化日均制造加权",
        )
    } else {
        ("轮休·24h贸易加权", "轮休·24h制造加权")
    };
    out.push(DomainMetric {
        id: Cow::Borrowed("rotation_trade"),
        label: Cow::Borrowed(trade_label),
        current: ComboSnapshot {
            operators: vec![],
            final_efficiency: current.daily.trade,
            mechanic_equivalent_efficiency: None,
        },
        baseline: ComboSnapshot {
            operators: vec![],
            final_efficiency: baseline.daily.trade,
            mechanic_equivalent_efficiency: None,
        },
        gap_ratio: gap,
        severity: severity(gap, options.gap_warn, options.gap_critical),
    });

    let gap = efficiency_gap(current.daily.manufacture, baseline.daily.manufacture);
    out.push(DomainMetric {
        id: Cow::Borrowed("rotation_manufacture"),
        label: Cow::Borrowed(manufacture_label),
        current: ComboSnapshot {
            operators: vec![],
            final_efficiency: current.daily.manufacture,
            mechanic_equivalent_efficiency: None,
        },
        baseline: ComboSnapshot {
            operators: vec![],
            final_efficiency: baseline.daily.manufacture,
            mechanic_equivalent_efficiency: None,
        },
        gap_ratio: gap,
        severity: severity(gap, options.gap_warn, options.gap_critical),
    });

    out
}

pub(super) fn build_actions(operbox: &OperBox, domains: &[DomainMetric]) -> Vec<ProfileAction> {
    let mut actions = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for domain in domains {
        if domain.severity == GapSeverity::Ok {
            continue;
        }
        let priority = match domain.severity {
            GapSeverity::Critical => "P0",
            GapSeverity::Warn => "P1",
            GapSeverity::Ok => continue,
        };

        for name in &domain.baseline.operators {
            if !seen.insert((name.clone(), domain.id.to_string())) {
                continue;
            }
            if !operbox.owns(name) {
                actions.push(ProfileAction {
                    priority: priority.to_string(),
                    kind: ActionKind::Acquire,
                    operator: name.clone(),
                    domain_id: domain.id.to_string(),
                    message: format!(
                        "获取「{}」——{}参考最优组合需要（现未拥有）",
                        name, domain.label
                    ),
                    current_elite: None,
                    tier_up_requirement: None,
                });
            } else if let Some(action) =
                tier_up_action(operbox, name, priority, domain, "参考组合成员")
            {
                actions.push(action);
            }
        }

        for name in &domain.current.operators {
            if domain.baseline.operators.iter().any(|n| n == name) {
                continue;
            }
            if !seen.insert((name.clone(), format!("{}_sub", domain.id))) {
                continue;
            }
            if let Some(action) = tier_up_action(operbox, name, "P2", domain, "当前在用组合")
            {
                actions.push(action);
            }
        }
    }

    actions.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.operator.cmp(&b.operator))
    });

    // 同一干员只保留最高优先级的一条（跨域参考组合可能重复）。
    let mut deduped = Vec::new();
    let mut seen_ops = std::collections::HashSet::new();
    for action in actions {
        if seen_ops.insert(action.operator.clone()) {
            deduped.push(action);
        }
    }
    deduped
}

fn tier_up_action(
    operbox: &OperBox,
    name: &str,
    priority: &str,
    domain: &DomainMetric,
    role: &str,
) -> Option<ProfileAction> {
    let progress = operbox.progress_of(name)?;
    if PromotionTier::is_tier_up(progress) {
        return None;
    }
    let req = PromotionTier::tier_up_requirement_label(progress);
    let brief = PromotionTier::format_progress_brief(progress);
    Some(ProfileAction {
        priority: priority.to_string(),
        kind: ActionKind::PromoteTierUp,
        operator: name.to_string(),
        domain_id: domain.id.to_string(),
        message: format!(
            "将「{}」升至 tier_up（需{}）——{}{}，现{}",
            name, req, domain.label, role, brief
        ),
        current_elite: Some(progress.elite),
        tier_up_requirement: Some(req.to_string()),
    })
}

pub(super) fn build_flags(domains: &[DomainMetric]) -> Vec<String> {
    let mut flags = Vec::new();
    for d in domains {
        if d.severity == GapSeverity::Critical {
            flags.push(format!("{}_critical", d.id));
        } else if d.severity == GapSeverity::Warn {
            flags.push(format!("{}_warn", d.id));
        }
    }
    if domains
        .iter()
        .any(|d| d.id == "trade_gold" && d.severity == GapSeverity::Ok)
    {
        flags.push("trade_gold_ok".to_string());
    }
    if domains
        .iter()
        .any(|d| d.id == "manufacture_total" && d.severity == GapSeverity::Critical)
    {
        flags.push("manufacture_bottleneck".to_string());
    }
    flags
}

pub(super) fn build_narration_hints(
    domains: &[DomainMetric],
    current: &BoxProfileMetrics<'_>,
    baseline: &BoxProfileMetrics<'_>,
) -> Vec<String> {
    let mut hints = Vec::new();

    if current.daily_is_estimate {
        hints.push(
            "组合指标取主力实际岗位；均值按输入主备时长估算，不模拟逐站换班或普通宿舍恢复。"
                .to_string(),
        );
    }

    if let (Some(g), Some(bg)) = (
        current.trade_report.gold_order_line.as_ref(),
        baseline.trade_report.gold_order_line.as_ref(),
    ) {
        if g.names == bg.names {
            hints.push("赤金贸易代表站组合与公孙参考一致".to_string());
        }
    }

    if let (Some(c), Some(b)) = (
        domains.iter().find(|d| d.id == "manufacture_total"),
        domains.iter().find(|d| d.id == "trade_gold"),
    ) {
        if c.severity == GapSeverity::Critical && b.severity != GapSeverity::Critical {
            hints.push("制造为当前最大短板，优先于贸易".to_string());
        }
    }

    if current.trade_pool_ready < baseline.trade_pool_ready / 2 {
        hints.push(format!(
            "贸易可建模池偏小（{} vs 参考 {}），部分干员未拥有或未录入",
            current.trade_pool_ready, baseline.trade_pool_ready
        ));
    }

    hints
}

pub fn baseline_path_or_default(path: Option<&Path>) -> Result<PathBuf> {
    match path {
        Some(p) => Ok(p.to_path_buf()),
        None => default_operbox_full_e2_path(),
    }
}
