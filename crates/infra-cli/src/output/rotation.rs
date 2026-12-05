use std::path::Path;

use infra_core::box_profile::{render_box_profile_narrative, BoxProfile};
use infra_core::layout::{BaseAssignment, BaseBlueprint};
use infra_core::schedule::{TeamLabel, TeamRotationReport};
use infra_core::Error;

use super::{csv_writer, elapsed_secs, flush_csv, OutputFormat, OutputOptions};

fn team_label(
    profile: infra_core::schedule::TimedRotationProfile,
    label: TeamLabel,
) -> &'static str {
    if profile.is_two_team() {
        return match label {
            TeamLabel::Alpha => "主力",
            TeamLabel::Beta => "替补",
            TeamLabel::Gamma => "γ",
        };
    }
    match label {
        TeamLabel::Alpha => "α",
        TeamLabel::Beta => "β",
        TeamLabel::Gamma => "γ",
    }
}

fn team_by_label(
    teams: &[infra_core::schedule::TeamAssignment],
    label: TeamLabel,
) -> &infra_core::schedule::TeamAssignment {
    teams
        .iter()
        .find(|t| t.label == label)
        .expect("team label in report")
}

fn assignment_room_ops<'a>(assignment: &'a BaseAssignment, room_id: &str) -> Option<Vec<&'a str>> {
    assignment
        .iter_rooms()
        .find(|r| r.room_id.0 == room_id)
        .filter(|r| !r.operators.is_empty())
        .map(|r| r.operators.iter().map(|o| o.name.as_str()).collect())
}

fn shift_room_ops<'a>(
    shift: &'a infra_core::schedule::TeamShiftResult,
    room_id: &str,
) -> Option<Vec<&'a str>> {
    assignment_room_ops(&shift.assignment, room_id)
}

/// 某设施本班由哪支队伍在岗：取其在岗干员所属队伍（同设施同队）。
fn room_active_team(
    op_team: &std::collections::HashMap<String, TeamLabel>,
    ops: &[&str],
    profile: infra_core::schedule::TimedRotationProfile,
    shift: &infra_core::schedule::TeamShiftResult,
    fiammetta_targets: &std::collections::HashSet<String>,
) -> Option<TeamLabel> {
    if profile == infra_core::schedule::TimedRotationProfile::MainBackup24_24
        && ops.iter().any(|name| fiammetta_targets.contains(*name))
    {
        return shift.active_teams.first().copied();
    }
    ops.iter().find_map(|name| op_team.get(*name).copied())
}

fn room_display_name(room_id: &str) -> String {
    if let Some(n) = room_id.strip_prefix("trade_") {
        return format!("贸易站{n}");
    }
    if let Some(n) = room_id.strip_prefix("manu_") {
        return format!("制造站{n}");
    }
    if let Some(n) = room_id.strip_prefix("power_") {
        return format!("发电站{n}");
    }
    if let Some(n) = room_id.strip_prefix("dorm_") {
        return format!("宿舍{n}");
    }
    if let Some(n) = room_id.strip_prefix("office_") {
        return format!("办公室{n}");
    }
    if room_id == "office" {
        return "办公室".to_string();
    }
    match room_id {
        "control" => "中枢".to_string(),
        "meeting" => "会客室".to_string(),
        other => other.to_string(),
    }
}

fn shift_station_order(report: &TeamRotationReport) -> Vec<String> {
    let mut room_ids: std::collections::BTreeSet<String> = report
        .shifts
        .iter()
        .flat_map(|shift| shift.assignment.iter_rooms())
        .map(|room| room.room_id.0.clone())
        .collect();
    room_ids.extend(
        report
            .shifts
            .iter()
            .flat_map(|shift| shift.efficiencies.room_lines.iter())
            .map(|line| line.room_id.clone()),
    );
    let mut room_ids: Vec<_> = room_ids.into_iter().collect();
    room_ids.sort_by_key(|room_id| {
        let (group, index) = if let Some(index) = room_id.strip_prefix("trade_") {
            (0, index.parse::<u32>().unwrap_or(u32::MAX))
        } else if let Some(index) = room_id.strip_prefix("manu_") {
            (1, index.parse::<u32>().unwrap_or(u32::MAX))
        } else if let Some(index) = room_id.strip_prefix("power_") {
            (2, index.parse::<u32>().unwrap_or(u32::MAX))
        } else if room_id == "control" {
            (3, 0)
        } else if room_id == "office" {
            (4, 0)
        } else if let Some(index) = room_id.strip_prefix("office_") {
            (4, index.parse::<u32>().unwrap_or(u32::MAX))
        } else if room_id == "meeting" {
            (5, 0)
        } else if let Some(index) = room_id.strip_prefix("dorm_") {
            (6, index.parse::<u32>().unwrap_or(u32::MAX))
        } else {
            (7, u32::MAX)
        };
        (group, index, room_id.clone())
    });
    room_ids
}

fn format_shift_station_line(
    shift: &infra_core::schedule::TeamShiftResult,
    op_team: &std::collections::HashMap<String, TeamLabel>,
    profile: infra_core::schedule::TimedRotationProfile,
    room_id: &str,
    fiammetta_targets: &std::collections::HashSet<String>,
) -> String {
    let label = room_display_name(room_id);
    // 查找该房间的评分
    let score_hint = shift
        .efficiencies
        .room_lines
        .iter()
        .find(|r| r.room_id == room_id)
        .map(|r| {
            if !r.trade_efficiency.is_zero() {
                format!(
                    " [总效率{} / 基础效率{} / 干员技能效率{} / 全局加成{} / 等效效率{}]",
                    r.total_efficiency,
                    r.base_efficiency,
                    r.operator_efficiency,
                    r.global_efficiency,
                    r.equivalent_efficiency
                )
            } else if !r.manufacture_efficiency.is_zero() {
                format!(
                    " [总效率{} / 基础效率{} / 干员技能效率{} / 全局加成{}]",
                    r.total_efficiency,
                    r.base_efficiency,
                    r.operator_efficiency,
                    r.global_efficiency
                )
            } else if !r.power_efficiency.is_zero() {
                format!(
                    " [发电效率{} / 干员技能效率{}]",
                    r.final_efficiency, r.operator_efficiency
                )
            } else {
                String::new()
            }
        })
        .unwrap_or_default();

    if let Some(ops) = shift_room_ops(shift, room_id) {
        let names = ops.join(", ");
        if let Some(team) = room_active_team(op_team, &ops, profile, shift, fiammetta_targets) {
            format!(
                "  {label}: {names}（{t}队）{score_hint}",
                t = team_label(profile, team)
            )
        } else if matches!(
            room_id,
            "control" | "meeting" | "office" | "office_1" | "office_2"
        ) || room_id.starts_with("office_")
            || room_id.starts_with("dorm_")
        {
            format!("  {label}: {names}（共享）{score_hint}")
        } else {
            format!("  {label}: {names}{score_hint}")
        }
    } else {
        format!("  {label}: —{score_hint}")
    }
}

pub fn emit_team_rotation(
    opts: &OutputOptions,
    blueprint: &BaseBlueprint,
    layout: &str,
    operbox: &str,
    owned: usize,
    report: &TeamRotationReport,
) -> Result<(), Error> {
    match opts.format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(report)?);
            Ok(())
        }
        OutputFormat::Csv => {
            write_team_rotation_csv(opts.path.as_deref(), layout, operbox, owned, report)
        }
        OutputFormat::Text => write_team_rotation_text(blueprint, layout, operbox, owned, report),
    }
}

pub fn print_team_rotation_text(
    blueprint: &BaseBlueprint,
    layout: &str,
    operbox: &str,
    owned: usize,
    report: &TeamRotationReport,
) -> Result<(), Error> {
    write_team_rotation_text(blueprint, layout, operbox, owned, report)
}

fn write_team_rotation_csv(
    path: Option<&Path>,
    layout: &str,
    operbox: &str,
    owned: usize,
    report: &TeamRotationReport,
) -> Result<(), Error> {
    let mut wtr = csv_writer(path)?;
    wtr.write_record([
        "layout",
        "operbox",
        "owned",
        "rotation_profile",
        "班次",
        "时长h",
        "上岗队",
        "休息队",
        "贸易效率",
        "制造效率",
        "发电效率",
        "贸易加权",
        "制造加权",
        "发电加权",
        "peak最长工作h",
        "peak瓶颈",
        "耗时秒",
    ])?;
    for shift in &report.shifts {
        let active: Vec<&str> = shift
            .active_teams
            .iter()
            .map(|team| team_label(report.profile, *team))
            .collect();
        let peak_eta = report
            .peak_mood_eta
            .as_ref()
            .and_then(|eta| eta.eta_hours)
            .map(|hours| format!("{hours:.2}"))
            .unwrap_or_default();
        let peak_bottleneck = report
            .peak_mood_eta
            .as_ref()
            .and_then(|eta| eta.bottleneck.as_deref())
            .unwrap_or("");
        wtr.write_record([
            layout,
            operbox,
            &owned.to_string(),
            report.profile.cli_name(),
            &(shift.index + 1).to_string(),
            &format!("{:.0}", shift.duration_hours),
            &active.join("+"),
            shift
                .resting_team
                .map(|team| team_label(report.profile, team))
                .unwrap_or("无"),
            &shift.efficiencies.trade_efficiency.to_string(),
            &shift.efficiencies.manufacture_efficiency.to_string(),
            &shift.efficiencies.power_efficiency.to_string(),
            &shift.weighted_trade.to_string(),
            &shift.weighted_manufacture.to_string(),
            &shift.weighted_power.to_string(),
            &peak_eta,
            peak_bottleneck,
            &elapsed_secs(report.elapsed),
        ])?;
    }
    flush_csv(wtr)
}

// ── box profile（用户报告 → stdout）────────────────────────────────────────

pub fn print_box_profile_report(profile: &BoxProfile) {
    print!("{}", render_box_profile_narrative(profile));
}

fn report_line(line: &str) {
    println!("{line}");
}

fn write_team_rotation_text(
    blueprint: &BaseBlueprint,
    layout: &str,
    operbox: &str,
    owned: usize,
    report: &TeamRotationReport,
) -> Result<(), Error> {
    let op_team = infra_core::schedule::operator_team_map(report);
    let fiammetta_targets: std::collections::HashSet<String> =
        if report.profile == infra_core::schedule::TimedRotationProfile::MainBackup24_24 {
            report
                .shifts
                .iter()
                .filter_map(|shift| shift.fiammetta.as_ref())
                .map(|action| action.target.clone())
                .collect()
        } else {
            std::collections::HashSet::new()
        };
    let fiammetta_action_teams: std::collections::HashMap<String, TeamLabel> =
        if report.profile == infra_core::schedule::TimedRotationProfile::MainBackup24_24 {
            report
                .shifts
                .iter()
                .filter_map(|shift| {
                    let action = shift.fiammetta.as_ref()?;
                    let team = *shift.active_teams.first()?;
                    Some((action.target.clone(), team))
                })
                .collect()
        } else {
            std::collections::HashMap::new()
        };

    report_line(&format!(
        "{}: layout={layout} operbox={operbox} owned={owned} elapsed={:.2?}",
        report.profile.display_name(),
        report.elapsed
    ));
    if let Some(eta) = &report.peak_mood_eta {
        match (eta.eta_hours, eta.bottleneck.as_deref()) {
            (Some(hours), Some(bottleneck)) => report_line(&format!(
                "  peak 主力最长工作时间: {hours:.2}h（首个瓶颈: {bottleneck}）"
            )),
            _ => report_line("  peak 主力最长工作时间: 无有限瓶颈"),
        }
    }
    if !report.peak_plan.activated.is_empty() {
        let systems: Vec<&str> = report
            .peak_plan
            .activated
            .iter()
            .map(|system| system.system_id.as_str())
            .collect();
        report_line(&format!("  peak 编排体系: {}", systems.join(", ")));
    }
    let trade_rooms: Vec<String> = report
        .peak_plan
        .meta_trade_room_ids()
        .into_iter()
        .map(|r| r.0)
        .collect();
    if !trade_rooms.is_empty() {
        report_line(&format!(
            "  peak 贸易 meta 房间: {}",
            trade_rooms.join(", ")
        ));
    }
    report_line(&format!(
        "  每日加权效率（三类分开）: 贸易={}  制造={}  发电={}",
        report.daily.trade, report.daily.manufacture, report.daily.power
    ));
    if !fiammetta_targets.is_empty() {
        let action_targets: Vec<_> = report
            .shifts
            .iter()
            .filter_map(|shift| {
                let action = shift.fiammetta.as_ref()?;
                Some(format!(
                    "S{} {}（{}）",
                    shift.index + 1,
                    action.target,
                    room_display_name(&action.room_id.0)
                ))
            })
            .collect();
        report_line(&format!(
            "  菲亚目标（各自动作班最终在岗）: {}",
            action_targets.join("；")
        ));
    }

    let team_roster_note = if fiammetta_targets.is_empty() {
        ""
    } else {
        "；回池菲亚目标只列在其动作班所属队伍，逐班工位表显示实际在岗"
    };
    report_line(&format!(
        "\n--- 轮换队伍花名册（办公室/会客室尽量满编，缺员见 warnings{team_roster_note}）---"
    ));
    for team in &report.teams {
        let operators: Vec<_> = team
            .operators
            .iter()
            .filter(|name| {
                fiammetta_action_teams
                    .get(name.as_str())
                    .map_or(true, |owner| owner == &team.label)
            })
            .collect();
        report_line(&format!(
            "  {} 队 ({} 人): {}",
            team_label(report.profile, team.label),
            operators.len(),
            operators
                .iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !report.warnings.is_empty() {
        report_line("\n--- 缺员提示 ---");
        for warning in &report.warnings {
            report_line(&format!("  {warning}"));
        }
    }

    report_line("\n--- 轮换一览 ---");
    report_line("  班次   时长   上班队        休息队");
    for shift in &report.shifts {
        let active: Vec<&str> = shift
            .active_teams
            .iter()
            .map(|team| team_label(report.profile, *team))
            .collect();
        report_line(&format!(
            "  {:>5}  {:>3.0}h   {:<12}  {}",
            format!("shift{}", shift.index + 1),
            shift.duration_hours,
            active.join("+"),
            shift
                .resting_team
                .map(|team| team_label(report.profile, team))
                .unwrap_or("无"),
        ));
    }

    for shift in &report.shifts {
        let active_names: Vec<&str> = shift
            .active_teams
            .iter()
            .map(|team| team_label(report.profile, *team))
            .collect();
        let resting = shift
            .resting_team
            .map(|label| team_by_label(&report.teams, label));
        let working_fiammetta_targets: std::collections::HashSet<_> =
            if fiammetta_targets.is_empty() {
                std::collections::HashSet::new()
            } else {
                let working_names = shift.assignment.work_position_operator_names(blueprint);
                fiammetta_targets
                    .intersection(&working_names)
                    .cloned()
                    .collect()
            };
        let resting_operators: Vec<_> = resting
            .map(|resting| {
                resting
                    .operators
                    .iter()
                    .filter(|name| !working_fiammetta_targets.contains(*name))
                    .collect()
            })
            .unwrap_or_default();
        report_line(&format!(
            "\n======== Shift {} · {:.0}h · 上班 {} · 休息 {} ========",
            shift.index + 1,
            shift.duration_hours,
            active_names.join("+"),
            shift
                .resting_team
                .map(|team| team_label(report.profile, team))
                .unwrap_or("无"),
        ));
        if report.profile == infra_core::schedule::TimedRotationProfile::MainBackup24_24 {
            if let Some(action) = &shift.fiammetta {
                report_line(&format!(
                    "  本班菲亚目标: {}（{}）",
                    action.target,
                    room_display_name(&action.room_id.0)
                ));
            }
        }
        if let Some(resting_team) = resting {
            report_line(&format!(
                "  休息干员（{}队）: {}",
                team_label(report.profile, resting_team.label),
                resting_operators
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        } else {
            report_line("  休息干员: 无（单班模式无轮换休息队）");
        }
        if let Some(rest) = &shift.dorm_rest {
            report_line(&format!(
                "  指定宿舍恢复（{}）: 单回 {} + 群回 {} + 目标 {}",
                room_display_name(&rest.room_id.0),
                rest.single_manager,
                rest.group_manager,
                rest.target,
            ));
        }
        report_line(&format!(
            "  效率(原值): trade={}  manufacture={}  power={}",
            shift.efficiencies.trade_efficiency,
            shift.efficiencies.manufacture_efficiency,
            shift.efficiencies.power_efficiency,
        ));
        report_line(&format!(
            "  效率(按{:.0}h加权): trade={}  manufacture={}  power={}",
            shift.duration_hours,
            shift.weighted_trade,
            shift.weighted_manufacture,
            shift.weighted_power,
        ));

        report_line("\n  【各设施上岗情况】");
        for room_id in shift_station_order(report) {
            report_line(&format_shift_station_line(
                shift,
                &op_team,
                report.profile,
                &room_id,
                &fiammetta_targets,
            ));
        }
    }

    let formula = report
        .shifts
        .iter()
        .map(|shift| {
            let active = shift
                .active_teams
                .iter()
                .map(|team| team_label(report.profile, *team))
                .collect::<Vec<_>>()
                .join("+");
            format!("{:.0}h×{active}", shift.duration_hours)
        })
        .collect::<Vec<_>>()
        .join(" + ");
    report_line(&format!(
        "\n每日加权效率（三类分开，{formula}）: 贸易={}  制造={}  发电={}",
        report.daily.trade, report.daily.manufacture, report.daily.power
    ));
    Ok(())
}
