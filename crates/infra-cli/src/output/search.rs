use std::path::Path;
use std::time::Duration;

use csv::Writer;
use infra_core::pool::PoolSkip;
use infra_core::search::{TradeSearchHit, TradeSearchReport};
use infra_core::{Efficiency, Error};
use std::io::Write;

use super::{
    csv_writer, elapsed_secs, facility_label, flush_csv, join_ops, section_label,
    skip_reason_label, OutputFormat, OutputOptions,
};

// ── pool ────────────────────────────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct PoolSummary<'a> {
    pub facility: &'a str,
    pub operbox: Option<&'a str>,
    pub owned: Option<usize>,
    pub roster_size: usize,
    pub ready: usize,
    pub skipped: usize,
    pub combinations_3: u64,
}

pub fn emit_pool(
    opts: &OutputOptions,
    summary: &PoolSummary<'_>,
    skipped: &[(String, u8, PoolSkip)],
) -> Result<(), Error> {
    match opts.format {
        OutputFormat::Csv => write_pool_csv(opts.path.as_deref(), summary, skipped),
        OutputFormat::Text => write_pool_text(summary, skipped),
        OutputFormat::Json => Err(Error::msg("pool does not support --json; use --format csv")),
    }
}

fn write_pool_csv(
    path: Option<&Path>,
    summary: &PoolSummary<'_>,
    skipped: &[(String, u8, PoolSkip)],
) -> Result<(), Error> {
    let mut wtr = csv_writer(path)?;
    wtr.write_record([
        "区块",
        "设施",
        "练度盒",
        "拥有数",
        "名单人数",
        "可求解",
        "跳过数",
        "三人组合数",
        "干员",
        "精英化",
        "跳过原因",
    ])?;
    wtr.write_record([
        section_label("summary"),
        facility_label(summary.facility),
        summary.operbox.unwrap_or(""),
        &summary.owned.map(|n| n.to_string()).unwrap_or_default(),
        &summary.roster_size.to_string(),
        &summary.ready.to_string(),
        &summary.skipped.to_string(),
        &summary.combinations_3.to_string(),
        "",
        "",
        "",
    ])?;
    for (name, elite, reason) in skipped {
        wtr.write_record([
            section_label("skipped"),
            facility_label(summary.facility),
            "",
            "",
            "",
            "",
            "",
            "",
            name,
            &elite.to_string(),
            &skip_reason_label(reason),
        ])?;
    }
    flush_csv(wtr)
}

fn write_pool_text(
    summary: &PoolSummary<'_>,
    skipped: &[(String, u8, PoolSkip)],
) -> Result<(), Error> {
    if let (Some(owned), Some(ob)) = (summary.owned, summary.operbox) {
        eprintln!(
            "operbox: {} owned={} {}_roster={}",
            ob, owned, summary.facility, summary.roster_size
        );
    }
    eprintln!(
        "{} pool: ready={} skipped={} C(ready,3)={}",
        summary.facility, summary.ready, summary.skipped, summary.combinations_3
    );
    for (name, elite, reason) in skipped {
        let detail = match reason {
            PoolSkip::NoTradeBinding => "no binding".to_string(),
            PoolSkip::UnmodeledBuff(id) => format!("unmodeled {id}"),
            PoolSkip::ExcludedMechanic(id) => format!("excluded mechanic {id}"),
        };
        eprintln!("  skip   {name} e{elite}: {detail}");
    }
    Ok(())
}

// ── trade search ────────────────────────────────────────────────────────────

pub struct SearchMeta<'a> {
    pub operbox_owned: Option<usize>,
    pub trade_roster: Option<usize>,
    pub combinations: u64,
    pub evaluated: u64,
    pub elapsed: Duration,
    pub order_mode_label: &'a str,
}

pub fn emit_trade_search(
    opts: &OutputOptions,
    meta: &SearchMeta<'_>,
    report: &TradeSearchReport,
) -> Result<(), Error> {
    match opts.format {
        OutputFormat::Csv => write_trade_search_csv(opts.path.as_deref(), meta, report),
        OutputFormat::Text => write_trade_search_text(meta, report),
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(report)?);
            Ok(())
        }
    }
}

fn write_trade_search_csv(
    path: Option<&Path>,
    meta: &SearchMeta<'_>,
    report: &TradeSearchReport,
) -> Result<(), Error> {
    let mut wtr = csv_writer(path)?;
    wtr.write_record([
        "区块",
        "排名",
        "最终效率",
        "机制等效效率",
        "单位产出倍率",
        "日贸易量",
        "日赤金消耗",
        "日固源岩",
        "规则ID",
        "干员组合",
        "赤金线干员",
        "源石线干员",
        "组合总数",
        "评估数",
        "耗时秒",
        "订单模式",
        "拥有数",
        "贸易名单",
    ])?;
    wtr.write_record([
        section_label("meta"),
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        &meta.combinations.to_string(),
        &meta.evaluated.to_string(),
        &elapsed_secs(meta.elapsed),
        meta.order_mode_label,
        &meta
            .operbox_owned
            .map(|n| n.to_string())
            .unwrap_or_default(),
        &meta.trade_roster.map(|n| n.to_string()).unwrap_or_default(),
    ])?;
    for (i, hit) in report.top.iter().enumerate() {
        write_trade_hit_row(&mut wtr, section_label("result"), i + 1, hit)?;
    }
    if let Some(hit) = &report.gold_order_line {
        write_trade_hit_row(&mut wtr, section_label("gold_line"), 1, hit)?;
    }
    if let Some(hit) = &report.originium_order_line {
        write_trade_hit_row(&mut wtr, section_label("originium_line"), 1, hit)?;
    }
    flush_csv(wtr)
}

fn write_trade_hit_row(
    wtr: &mut Writer<Box<dyn Write>>,
    section: &str,
    rank: usize,
    hit: &TradeSearchHit,
) -> Result<(), Error> {
    wtr.write_record([
        section,
        &rank.to_string(),
        &hit.final_efficiency.to_string(),
        &hit.mechanic_equivalent_efficiency.to_string(),
        &hit.breakdown
            .as_ref()
            .map(|b| b.unit_output_multiplier.to_string())
            .unwrap_or_default(),
        &format!("{:.0}", hit.unit_trade_per_day),
        &format!("{:.1}", hit.unit_gold_per_day),
        &format!("{:.1}", hit.unit_originium_per_day),
        hit.rule_id.as_deref().unwrap_or(""),
        &join_ops(&hit.names),
        &join_ops(&hit.gold_names),
        &join_ops(&hit.originium_names),
        "",
        "",
        "",
        "",
        "",
        "",
    ])?;
    Ok(())
}

pub(super) fn write_trade_search_text(
    meta: &SearchMeta<'_>,
    report: &TradeSearchReport,
) -> Result<(), Error> {
    if let (Some(owned), Some(roster)) = (meta.operbox_owned, meta.trade_roster) {
        eprintln!(
            "operbox: owned={} trade_roster={} ({})",
            owned, roster, meta.order_mode_label
        );
    }
    let rate = if meta.elapsed.as_secs_f64() > 0.0 {
        meta.evaluated as f64 / meta.elapsed.as_secs_f64()
    } else {
        0.0
    };
    eprintln!(
        "combinations={} evaluated={} elapsed={:.2?} ({:.0} eval/s)",
        meta.combinations, meta.evaluated, meta.elapsed, rate
    );
    for (i, hit) in report.top.iter().enumerate() {
        if !hit.gold_names.is_empty() || !hit.originium_names.is_empty() {
            eprintln!(
                "  #{:<2} total_efficiency={} mechanic_efficiency={}",
                i + 1,
                hit.final_efficiency,
                hit.mechanic_equivalent_efficiency,
            );
            eprintln!("         gold_ops={:?}", hit.gold_names);
            eprintln!("         ori_ops={:?}", hit.originium_names);
        } else {
            eprintln!(
                "  #{:<2} total_efficiency={} mechanic_efficiency={} unit_trade={:.0} unit_multiplier={} rule_id={:?} ops={:?}",
                i + 1,
                hit.final_efficiency,
                hit.mechanic_equivalent_efficiency,
                hit.unit_trade_per_day,
                hit.breakdown
                    .as_ref()
                    .map(|b| b.unit_output_multiplier)
                    .unwrap_or_default(),
                hit.rule_id,
                hit.names
            );
        }
    }
    if let (Some(gold), Some(ori)) = (&report.gold_order_line, &report.originium_order_line) {
        eprintln!(
            "  (split) gold_line={} mechanic={} {:?}  ori_line={} {:?} ori/day={:.1}",
            gold.final_efficiency,
            gold.mechanic_equivalent_efficiency,
            gold.names,
            ori.final_efficiency,
            ori.names,
            ori.unit_originium_per_day,
        );
    }
    Ok(())
}

// ── trade yield ─────────────────────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct TradeYieldRow<'a> {
    pub fixture: &'a str,
    pub level: u8,
    pub shift_hours: f64,
    pub paper_efficiency: Efficiency,
    pub total_efficiency: Efficiency,
    pub mechanic_equivalent_efficiency: Efficiency,
    pub trade_equivalent_efficiency: Efficiency,
    pub gold_equivalent_efficiency: Efficiency,
    pub rule_id: Option<&'a str>,
    pub unit_trade: f64,
    pub unit_gsl_gold: f64,
    pub unit_output_multiplier: Efficiency,
    pub trade_output_per_day: f64,
    #[serde(skip_serializing)]
    pub gold_consumption_per_day: f64,
    pub daily_trade: f64,
    pub daily_gold: f64,
    pub drone_trade: f64,
}

pub fn emit_trade_yield(opts: &OutputOptions, row: &TradeYieldRow<'_>) -> Result<(), Error> {
    match opts.format {
        OutputFormat::Csv => write_trade_yield_csv(opts.path.as_deref(), row),
        OutputFormat::Text => write_trade_yield_text(row),
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(row)?);
            Ok(())
        }
    }
}

fn write_trade_yield_csv(path: Option<&Path>, row: &TradeYieldRow<'_>) -> Result<(), Error> {
    let mut wtr = csv_writer(path)?;
    wtr.write_record([
        "夹具",
        "贸易站等级",
        "上班时长",
        "纸面效率",
        "总效率",
        "机制等效效率",
        "贸易等效效率",
        "赤金等效效率",
        "规则ID",
        "日贸易量",
        "日GSL赤金",
        "单位产出倍率",
        "日产贸易",
        "日产赤金",
        "贸易单位时间产出",
        "赤金单位时间产出",
        "无人机贸易",
    ])?;
    wtr.write_record([
        row.fixture,
        &row.level.to_string(),
        &format!("{:.1}", row.shift_hours),
        &row.paper_efficiency.to_string(),
        &row.total_efficiency.to_string(),
        &row.mechanic_equivalent_efficiency.to_string(),
        &row.trade_equivalent_efficiency.to_string(),
        &row.gold_equivalent_efficiency.to_string(),
        row.rule_id.unwrap_or(""),
        &format!("{:.1}", row.unit_trade),
        &format!("{:.1}", row.unit_gsl_gold),
        &row.unit_output_multiplier.to_string(),
        &format!("{:.0}", row.daily_trade),
        &format!("{:.1}", row.daily_gold),
        &format!("{:.1}", row.trade_output_per_day),
        &format!("{:.1}", row.gold_consumption_per_day),
        &format!("{:.0}", row.drone_trade),
    ])?;
    flush_csv(wtr)
}

fn write_trade_yield_text(row: &TradeYieldRow<'_>) -> Result<(), Error> {
    eprintln!(
        "fixture={} level={} shift={}h paper_efficiency={} total_efficiency={} mechanic_efficiency={} trade_equivalent={} gold_equivalent={} rule_id={:?}",
        row.fixture,
        row.level,
        row.shift_hours,
        row.paper_efficiency,
        row.total_efficiency,
        row.mechanic_equivalent_efficiency,
        row.trade_equivalent_efficiency,
        row.gold_equivalent_efficiency,
        row.rule_id
    );
    eprintln!(
        "  unit_trade={:.1} unit_gsl_gold={:.1} trade_output_per_day={:.1} gold_consumption_per_day={:.1} unit_output_multiplier={}",
        row.unit_trade,
        row.unit_gsl_gold,
        row.trade_output_per_day,
        row.gold_consumption_per_day,
        row.unit_output_multiplier
    );
    eprintln!(
        "  daily_trade={:.0} daily_gold={:.1} drone_trade={:.0}",
        row.daily_trade, row.daily_gold, row.drone_trade
    );
    Ok(())
}
