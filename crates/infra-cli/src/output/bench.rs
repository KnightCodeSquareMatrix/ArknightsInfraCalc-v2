use std::io::Write;
use std::path::Path;

use csv::Writer;
use infra_core::search::{ManuSearchHit, ManuSearchReport, TradeSearchHit, TradeSearchReport};
use infra_core::Error;

use super::search::{write_trade_search_text, PoolSummary, SearchMeta};
use super::{
    csv_writer, domain_label, elapsed_secs, flush_csv, join_ops, section_label, OutputFormat,
    OutputOptions,
};

#[derive(serde::Serialize)]
pub struct BenchMeta<'a> {
    pub operbox: &'a str,
    pub owned: usize,
    pub layout: Option<&'a str>,
    pub manufacture_scenario: &'a str,
    pub trade_order_mode: &'a str,
}

pub fn emit_bench(
    opts: &OutputOptions,
    meta: &BenchMeta<'_>,
    trade_pool: PoolSummary<'_>,
    trade_report: &TradeSearchReport,
    manu_pool: PoolSummary<'_>,
    manu_report: &ManuSearchReport,
) -> Result<(), Error> {
    match opts.format {
        OutputFormat::Csv => write_bench_csv(
            opts.path.as_deref(),
            meta,
            &trade_pool,
            trade_report,
            &manu_pool,
            manu_report,
        ),
        OutputFormat::Text => {
            write_bench_text(meta, &trade_pool, trade_report, &manu_pool, manu_report)
        }
        OutputFormat::Json => {
            let value = serde_json::json!({
                "meta": meta,
                "trade": {
                    "pool": trade_pool,
                    "report": trade_report,
                },
                "manufacture": {
                    "pool": manu_pool,
                    "report": manu_report,
                },
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(())
        }
    }
}

fn write_bench_csv(
    path: Option<&Path>,
    meta: &BenchMeta<'_>,
    trade_pool: &PoolSummary<'_>,
    trade_report: &TradeSearchReport,
    manu_pool: &PoolSummary<'_>,
    manu_report: &ManuSearchReport,
) -> Result<(), Error> {
    let mut wtr = csv_writer(path)?;
    wtr.write_record([
        "区块",
        "域",
        "排名",
        "最终效率",
        "基础效率",
        "人头效率",
        "技能效率",
        "全局/中枢效率",
        "机制等效效率",
        "单位产出倍率",
        "赤金线效率",
        "赤金仓储",
        "经验线效率",
        "经验仓储",
        "干员组合",
        "赤金线干员",
        "源石线干员",
        "经验线干员",
        "规则ID",
        "组合总数",
        "评估数",
        "耗时秒",
        "练度盒",
        "拥有数",
        "场景",
        "池可求解",
        "池跳过数",
        "池三人组合数",
    ])?;
    let mut meta_row = vec![String::new(); 28];
    meta_row[0] = section_label("meta").to_string();
    meta_row[1] = section_label("bench").to_string();
    meta_row[22] = meta.operbox.to_string();
    meta_row[23] = meta.owned.to_string();
    meta_row[24] = format!(
        "layout:{};trade:{};manufacture:{}",
        meta.layout.unwrap_or("search_baseline"),
        meta.trade_order_mode,
        meta.manufacture_scenario
    );
    wtr.write_record(meta_row)?;
    write_bench_pool_row(&mut wtr, "trade", trade_pool)?;
    for (i, hit) in trade_report.top.iter().enumerate() {
        write_bench_trade_row(&mut wtr, section_label("trade"), i + 1, hit, trade_report)?;
    }
    if let Some(hit) = &trade_report.gold_order_line {
        write_bench_trade_row(
            &mut wtr,
            section_label("trade_gold_line"),
            1,
            hit,
            trade_report,
        )?;
    }
    if let Some(hit) = &trade_report.originium_order_line {
        write_bench_trade_row(
            &mut wtr,
            section_label("trade_originium_line"),
            1,
            hit,
            trade_report,
        )?;
    }
    write_bench_pool_row(&mut wtr, "manufacture", manu_pool)?;
    for (i, hit) in manu_report.top.iter().enumerate() {
        write_bench_manu_row(
            &mut wtr,
            section_label("manufacture"),
            i + 1,
            hit,
            manu_report,
        )?;
    }
    if let Some(hit) = &manu_report.gold_line {
        write_bench_manu_row(
            &mut wtr,
            section_label("manufacture_gold_line"),
            1,
            hit,
            manu_report,
        )?;
    }
    if let Some(hit) = &manu_report.battle_record_line {
        write_bench_manu_row(
            &mut wtr,
            section_label("manufacture_battle_record_line"),
            1,
            hit,
            manu_report,
        )?;
    }
    flush_csv(wtr)
}

fn write_bench_pool_row(
    wtr: &mut Writer<Box<dyn Write>>,
    domain: &str,
    pool: &PoolSummary<'_>,
) -> Result<(), Error> {
    let mut row = vec![String::new(); 28];
    row[0] = section_label("pool").to_string();
    row[1] = domain_label(domain).to_string();
    row[25] = pool.ready.to_string();
    row[26] = pool.skipped.to_string();
    row[27] = pool.combinations_3.to_string();
    wtr.write_record(row)?;
    Ok(())
}

fn write_bench_trade_row(
    wtr: &mut Writer<Box<dyn Write>>,
    section: &str,
    rank: usize,
    hit: &TradeSearchHit,
    report: &TradeSearchReport,
) -> Result<(), Error> {
    let mut row = vec![String::new(); 28];
    row[0] = section.to_string();
    row[1] = domain_label("trade").to_string();
    row[2] = rank.to_string();
    row[3] = hit.final_efficiency.to_string();
    if let Some(breakdown) = hit.breakdown.as_ref() {
        row[4] = breakdown.base_efficiency.to_string();
        row[5] = breakdown.occupancy_efficiency.to_string();
        row[6] = breakdown.skill_efficiency.to_string();
        row[7] = breakdown.control_efficiency.to_string();
        row[9] = breakdown.unit_output_multiplier.to_string();
    }
    row[8] = hit.mechanic_equivalent_efficiency.to_string();
    row[14] = join_ops(&hit.names);
    row[15] = join_ops(&hit.gold_names);
    row[16] = join_ops(&hit.originium_names);
    row[18] = hit.rule_id.clone().unwrap_or_default();
    row[19] = report.combinations.to_string();
    row[20] = report.evaluated.to_string();
    row[21] = elapsed_secs(report.elapsed);
    wtr.write_record(row)?;
    Ok(())
}

fn write_bench_manu_row(
    wtr: &mut Writer<Box<dyn Write>>,
    section: &str,
    rank: usize,
    hit: &ManuSearchHit,
    report: &ManuSearchReport,
) -> Result<(), Error> {
    let mut row = vec![String::new(); 28];
    row[0] = section.to_string();
    row[1] = domain_label("manufacture").to_string();
    row[2] = rank.to_string();
    row[3] = hit.final_efficiency.to_string();
    row[4] = hit.breakdown.base_efficiency.to_string();
    row[5] = hit.breakdown.occupancy_efficiency.to_string();
    row[6] = hit.breakdown.skill_efficiency.to_string();
    row[7] = hit.breakdown.global_efficiency.to_string();
    row[10] = hit.per_station.gold.to_string();
    row[11] = hit.storage.gold.to_string();
    row[12] = hit.per_station.battle_record.to_string();
    row[13] = hit.storage.battle_record.to_string();
    row[14] = join_ops(&hit.names);
    row[15] = join_ops(&hit.gold_names);
    row[17] = join_ops(&hit.battle_record_names);
    row[19] = report.combinations.to_string();
    row[20] = report.evaluated.to_string();
    row[21] = elapsed_secs(report.elapsed);
    wtr.write_record(row)?;
    Ok(())
}

fn write_bench_text(
    meta: &BenchMeta<'_>,
    trade_pool: &PoolSummary<'_>,
    trade_report: &TradeSearchReport,
    manu_pool: &PoolSummary<'_>,
    manu_report: &ManuSearchReport,
) -> Result<(), Error> {
    eprintln!(
        "bench operbox={} owned={} layout={} manufacture={}",
        meta.operbox,
        meta.owned,
        meta.layout.unwrap_or("search_baseline"),
        meta.manufacture_scenario
    );
    eprintln!(
        "trade pool: ready={} skipped={} C(ready,3)={}",
        trade_pool.ready, trade_pool.skipped, trade_pool.combinations_3
    );
    let trade_meta = SearchMeta {
        operbox_owned: None,
        trade_roster: None,
        combinations: trade_report.combinations,
        evaluated: trade_report.evaluated,
        elapsed: trade_report.elapsed,
        order_mode_label: meta.trade_order_mode,
    };
    write_trade_search_text(&trade_meta, trade_report)?;
    eprintln!(
        "manufacture pool: ready={} skipped={} C(ready,3)={}",
        manu_pool.ready, manu_pool.skipped, manu_pool.combinations_3
    );
    eprintln!(
        "manufacture search ({}): combos={} evaluated={} elapsed={:.2?}",
        meta.manufacture_scenario,
        manu_report.combinations,
        manu_report.evaluated,
        manu_report.elapsed
    );
    for (i, hit) in manu_report.top.iter().enumerate() {
        if !hit.gold_names.is_empty() || !hit.battle_record_names.is_empty() {
            eprintln!(
                "  manufacture #{:<2} total_efficiency={} gold_efficiency={} storage={} battle_record_efficiency={} storage={}",
                i + 1,
                hit.final_efficiency,
                hit.per_station.gold,
                hit.storage.gold,
                hit.per_station.battle_record,
                hit.storage.battle_record,
            );
            eprintln!("         gold_ops={:?}", hit.gold_names);
            eprintln!("         exp_ops={:?}", hit.battle_record_names);
        } else {
            eprintln!(
                "  manufacture #{:<2} total_efficiency={} gold_efficiency={} storage={} battle_record_efficiency={} storage={} ops={:?}",
                i + 1,
                hit.final_efficiency,
                hit.per_station.gold,
                hit.storage.gold,
                hit.per_station.battle_record,
                hit.storage.battle_record,
                hit.names
            );
        }
    }
    if let (Some(gold), Some(br)) = (&manu_report.gold_line, &manu_report.battle_record_line) {
        eprintln!(
            "  (split) gold_line={} {:?}  battle_record_line={} {:?}",
            gold.final_efficiency, gold.names, br.final_efficiency, br.names
        );
    }
    Ok(())
}
