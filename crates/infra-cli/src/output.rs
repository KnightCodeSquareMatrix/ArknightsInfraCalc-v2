mod bench;
mod rotation;
mod search;

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use csv::Writer;
use infra_core::pool::PoolSkip;
use infra_core::Error;
use serde::Serialize;

pub use bench::{emit_bench, BenchMeta};
pub use rotation::{emit_team_rotation, print_box_profile_report, print_team_rotation_text};
pub use search::{
    emit_pool, emit_trade_search, emit_trade_yield, PoolSummary, SearchMeta, TradeYieldRow,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Csv,
    Text,
    Json,
}

#[derive(Debug, Clone)]
pub struct OutputOptions {
    pub format: OutputFormat,
    pub path: Option<PathBuf>,
}

impl OutputOptions {
    pub fn from_args(args: &[String]) -> Self {
        let format = if args.iter().any(|a| a == "--json") {
            OutputFormat::Json
        } else if args.iter().any(|a| a == "--text")
            || arg_value(args, "--format").as_deref() == Some("text")
        {
            OutputFormat::Text
        } else {
            OutputFormat::Csv
        };
        Self {
            format,
            path: arg_value(args, "--output")
                .or_else(|| arg_value(args, "-o"))
                .map(PathBuf::from),
        }
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

pub fn join_ops(names: &[String]) -> String {
    names.join("+")
}

pub fn emit_debug_json(value: &impl Serialize, pretty: bool) -> Result<(), Error> {
    if pretty {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        println!("{}", serde_json::to_string(value)?);
    }
    Ok(())
}

fn csv_writer(path: Option<&Path>) -> Result<Writer<Box<dyn Write>>, Error> {
    if let Some(path) = path {
        let mut file = File::create(path)?;
        file.write_all(&[0xEF, 0xBB, 0xBF])?;
        Ok(Writer::from_writer(Box::new(file) as Box<dyn Write>))
    } else {
        Ok(Writer::from_writer(Box::new(io::stdout()) as Box<dyn Write>))
    }
}

fn flush_csv(mut wtr: Writer<Box<dyn Write>>) -> Result<(), Error> {
    wtr.flush()?;
    Ok(())
}

fn skip_reason_label(reason: &PoolSkip) -> String {
    match reason {
        PoolSkip::NoTradeBinding => "无技能绑定".to_string(),
        PoolSkip::UnmodeledBuff(id) => format!("未建模:{id}"),
        PoolSkip::ExcludedMechanic(id) => format!("排除机制:{id}"),
    }
}

fn section_label(section: &str) -> &str {
    match section {
        "summary" => "汇总",
        "skipped" => "跳过",
        "meta" => "元信息",
        "result" => "结果",
        "gold_line" => "赤金线",
        "originium_line" => "源石线",
        "pool" => "干员池",
        "trade" => "贸易",
        "trade_gold_line" => "贸易赤金线",
        "trade_originium_line" => "贸易源石线",
        "manufacture" => "制造",
        "manufacture_gold_line" => "制造赤金线",
        "manufacture_battle_record_line" => "制造经验线",
        "station" => "站点",
        "bench" => "基准测试",
        other => other,
    }
}

fn domain_label(domain: &str) -> &str {
    match domain {
        "trade" => "贸易站",
        "manufacture" => "制造站",
        other => other,
    }
}

fn facility_label(facility: &str) -> &str {
    match facility {
        "trade" => "贸易站",
        "manufacture" => "制造站",
        other => other,
    }
}

fn elapsed_secs(d: Duration) -> String {
    format!("{:.3}", d.as_secs_f64())
}
