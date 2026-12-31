//! 用户主入口：`plan` = 账号分析 + αβγ 三队排班。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::maa_output::MaaOutputPaths;
use super::plan_compute::{compute_plan, PlanComputeInput, PlanResources, RequestedOutputs};
use crate::output::{print_box_profile_report, print_team_rotation_text};
use infra_core::box_profile::baseline_path_or_default;
use infra_core::instances::{default_instances_path, OperatorInstances};
use infra_core::layout::AssignBaseOptions;
use infra_core::layout::BaseBlueprint;
use infra_core::operbox::{default_layout_243_path, default_operbox_full_e2_path, OperBox};
use infra_core::skill_table::{default_skill_table_path, SkillTable};
use infra_core::Error;

use super::prefix_shadow::{prefix_shadow_out_from_args, run_prefix_shadow, PrefixShadowInput};

pub fn plan_cmd(args: &[String]) -> Result<(), Error> {
    let contains_help_flag = args
        .iter()
        .enumerate()
        .any(|(index, arg)| match arg.as_str() {
            "--help" => true,
            "-h" => !index
                .checked_sub(1)
                .and_then(|previous| args.get(previous))
                .is_some_and(|option| option == "--maa-title"),
            _ => false,
        });
    if contains_help_flag {
        return Err(Error::msg("plan does not support --help or -h"));
    }

    let rotation_request = match super::rotation_request_from_args(args)? {
        infra_core::schedule::RotationRequest::Auto(timing) => {
            return auto_rotation_cmd(args, timing)
        }
        infra_core::schedule::RotationRequest::Timed(request) => request,
    };
    let mut maa = MaaOutputPaths::from_args(args, rotation_request.profile())?;
    let operbox_path = operbox_path_from_args(args)?;
    let profile_out = profile_out_path(args, &operbox_path);
    let output_dir = output_dir_from_args(args);
    let rotation_out = rotation_out_from_args(args);
    let candidates = fiammetta_candidates_out_from_args(args);
    maa.protect_outputs(
        args,
        rotation_request.profile(),
        output_dir.as_deref(),
        candidates.as_deref(),
        [Some(profile_out.clone()), rotation_out.clone()],
    )?;
    let layout_path = match layout_path_from_args(args) {
        Some(p) => p,
        None => default_layout_243_path()?,
    };
    let top_k = args
        .windows(2)
        .find(|w| w[0] == "--top")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(20);
    let system_preferences = system_preferences_from_args(args)?;
    let fiammetta_enable = !args.iter().any(|arg| arg == "--no-fiammetta");
    let support_combinations_enable = args
        .iter()
        .any(|arg| arg == "--enable-support-combinations");
    let assert_invariants = args.iter().any(|arg| arg == "--assert-invariants");
    let layout_label = layout_path.to_string_lossy().into_owned();
    let operbox_label = operbox_path.to_string_lossy().into_owned();
    let _trace = infra_core::profile::start_solver_perf_trace(&layout_label, &operbox_label);

    let stage_started = Instant::now();
    let stage_before = infra_core::profile::solver_perf_snapshot();
    let load_result = (|| {
        Ok::<_, Error>((
            BaseBlueprint::load(&layout_path)?,
            OperBox::load(&operbox_path)?,
            OperatorInstances::load(&default_instances_path()?)?,
            SkillTable::load(&default_skill_table_path()?)?,
            baseline_path_or_default(baseline_path_from_args(args).as_deref())?,
        ))
    })();
    let stage_after = infra_core::profile::solver_perf_snapshot();
    infra_core::profile::emit_solver_stage(
        "plan_cli",
        "resource_load",
        if load_result.is_ok() { "ok" } else { "error" },
        stage_started.elapsed(),
        stage_before,
        stage_after,
    );
    let (blueprint, operbox, instances, table, baseline_path) = load_result?;
    let owned = operbox.owned_count();

    let maa_title = args
        .windows(2)
        .find(|w| w[0] == "--maa-title")
        .map(|w| w[1].as_str());
    let stage_started = Instant::now();
    let stage_before = infra_core::profile::solver_perf_snapshot();
    let computed_result = compute_plan(
        PlanResources {
            instances: &instances,
            table: &table,
        },
        PlanComputeInput {
            blueprint: &blueprint,
            operbox: &operbox,
            layout_label: &layout_label,
            operbox_label: &operbox_label,
            baseline_operbox: Some(&baseline_path),
            top_k,
            rotation_request: rotation_request.clone(),
            system_preferences: &system_preferences,
            maa_title,
            fiammetta_candidates_out: candidates,
            fiammetta_enable,
            support_combinations_enable,
            assert_invariants,
        },
        RequestedOutputs {
            profile: true,
            maa: maa.requested(),
        },
    );
    let stage_after = infra_core::profile::solver_perf_snapshot();
    infra_core::profile::emit_solver_stage(
        "plan_cli",
        "compute_plan",
        if computed_result.is_ok() {
            "ok"
        } else {
            "error"
        },
        stage_started.elapsed(),
        stage_before,
        stage_after,
    );
    let computed = computed_result?;
    let profile = computed
        .profile
        .as_ref()
        .expect("profile was requested for plan command");
    let rotation = &computed.current.rotation;
    if let Some(path) = prefix_shadow_out_from_args(args)? {
        maa.check_outputs()?;
        let shadow_options = AssignBaseOptions {
            top_k,
            system_preferences: system_preferences.clone(),
            fiammetta_enable,
            support_combinations_enable,
            ..AssignBaseOptions::default()
        };
        let stage_started = Instant::now();
        let stage_before = infra_core::profile::solver_perf_snapshot();
        let prefix_ok = run_prefix_shadow(PrefixShadowInput {
            path: &path,
            layout_label: &layout_label,
            operbox_label: &operbox_label,
            blueprint: &blueprint,
            operbox: &operbox,
            instances: &instances,
            table: &table,
            baseline_options: &shadow_options,
            rotation_request: rotation_request.clone(),
            baseline: rotation,
        });
        let stage_after = infra_core::profile::solver_perf_snapshot();
        infra_core::profile::emit_solver_stage(
            "plan_cli",
            "prefix_shadow",
            if prefix_ok { "ok" } else { "error" },
            stage_started.elapsed(),
            stage_before,
            stage_after,
        );
    }

    let stage_started = Instant::now();
    let stage_before = infra_core::profile::solver_perf_snapshot();
    let output_result = (|| {
        maa.check_outputs()?;
        let profile_json = serde_json::to_string_pretty(&profile)?;
        ensure_parent_dir(&profile_out)?;
        fs::write(&profile_out, format!("{profile_json}\n"))?;
        eprintln!("profile JSON → {}", profile_out.display());

        if let Some(dir) = output_dir {
            fs::create_dir_all(&dir)?;
            for shift in &rotation.shifts {
                let path = dir.join(format!("team_shift_{}.json", shift.index + 1));
                maa.check_outputs()?;
                shift.assignment.save(&path)?;
                eprintln!("排班 assignment → {}", path.display());
            }
        }

        if let Some(path) = rotation_out {
            maa.check_outputs()?;
            let rotation_json = serde_json::to_string_pretty(rotation)?;
            ensure_parent_dir(&path)?;
            fs::write(&path, format!("{rotation_json}\n"))?;
            eprintln!("rotation JSON → {}", path.display());
        }

        if maa.requested() {
            let schedule = computed.maa.as_ref().expect("MAA schedule was requested");
            maa.write(schedule, rotation.profile, |path| {
                eprintln!("MAA 排班 JSON → {}", path.display());
            })?;
        }

        // ── 3. 输出：分析 + 排班 → stdout；路径提示 → stderr ─────────────────
        let json_only = args.iter().any(|a| a == "--json");
        if json_only {
            print!("{profile_json}");
        } else {
            eprintln!("layout={layout_label}");
            eprintln!("operbox={operbox_label} owned={owned}");
            println!();
            println!("╔══════════════════════════════════════╗");
            println!("║  infra-cli plan · 243 基建方案         ║");
            println!("╚══════════════════════════════════════╝");
            println!();
            print_box_profile_report(profile);
            println!();
            println!("══════════════════════════════════════");
            println!("  {}", rotation.profile.display_name());
            println!("══════════════════════════════════════");
            println!();
            print_team_rotation_text(&blueprint, &layout_label, &operbox_label, owned, rotation)?;
        }
        Ok::<(), Error>(())
    })();
    let stage_after = infra_core::profile::solver_perf_snapshot();
    infra_core::profile::emit_solver_stage(
        "plan_cli",
        "output_serialize_write",
        if output_result.is_ok() { "ok" } else { "error" },
        stage_started.elapsed(),
        stage_before,
        stage_after,
    );
    output_result
}

fn system_preferences_from_args(
    args: &[String],
) -> Result<std::collections::HashMap<String, String>, Error> {
    let mut preferences = std::collections::HashMap::new();
    for pair in args.windows(2).filter(|pair| pair[0] == "--prefer") {
        let Some((system, alternative)) = pair[1].split_once('=') else {
            return Err(Error::msg(format!(
                "invalid --prefer {}; expected system=alternative",
                pair[1]
            )));
        };
        if system.is_empty() || alternative.is_empty() {
            return Err(Error::msg(format!(
                "invalid --prefer {}; expected system=alternative",
                pair[1]
            )));
        }
        preferences.insert(system.to_string(), alternative.to_string());
    }
    Ok(preferences)
}

fn operbox_path_from_args(args: &[String]) -> Result<PathBuf, Error> {
    Ok(args
        .windows(2)
        .find(|w| w[0] == "--operbox")
        .map(|w| PathBuf::from(&w[1]))
        .unwrap_or(default_operbox_full_e2_path()?))
}

fn layout_path_from_args(args: &[String]) -> Option<PathBuf> {
    args.windows(2)
        .find(|w| w[0] == "--layout")
        .map(|w| PathBuf::from(&w[1]))
}

fn baseline_path_from_args(args: &[String]) -> Option<PathBuf> {
    args.windows(2)
        .find(|w| w[0] == "--baseline")
        .map(|w| PathBuf::from(&w[1]))
}

fn output_dir_from_args(args: &[String]) -> Option<PathBuf> {
    args.windows(2)
        .find(|w| w[0] == "--output-dir")
        .map(|w| PathBuf::from(&w[1]))
}

fn fiammetta_candidates_out_from_args(args: &[String]) -> Option<PathBuf> {
    args.windows(2)
        .find(|w| w[0] == "--fiammetta-candidates-out")
        .map(|w| PathBuf::from(&w[1]))
}

fn rotation_out_from_args(args: &[String]) -> Option<PathBuf> {
    args.windows(2)
        .find(|w| w[0] == "--rotation-out")
        .map(|w| PathBuf::from(&w[1]))
}

fn profile_out_path(args: &[String], operbox_path: &Path) -> PathBuf {
    if let Some(p) = args
        .windows(2)
        .find(|w| w[0] == "--profile-out")
        .map(|w| PathBuf::from(&w[1]))
    {
        return p;
    }
    if let Some(dir) = output_dir_from_args(args) {
        return dir.join("box_profile.json");
    }
    operbox_path.with_file_name(format!(
        "{}_profile.json",
        operbox_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("operbox")
    ))
}

fn ensure_parent_dir(path: &Path) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

fn auto_rotation_cmd(
    args: &[String],
    timing: infra_core::schedule::AutoRotationTiming,
) -> Result<(), Error> {
    for option in [
        "--maa-out",
        "--maa-preset-out",
        "--profile-out",
        "--baseline",
        "--prefix-shadow-out",
        "--fiammetta-candidates-out",
    ] {
        if args.iter().any(|arg| arg == option) {
            return Err(Error::msg(format!("自动轮换排班不支持 {option}")));
        }
    }
    let operbox_path = operbox_path_from_args(args)?;
    let layout_path = layout_path_from_args(args).unwrap_or(default_layout_243_path()?);
    let layout_label = layout_path.display().to_string();
    let operbox_label = operbox_path.display().to_string();
    let _trace = infra_core::profile::start_solver_perf_trace(&layout_label, &operbox_label);
    let blueprint = BaseBlueprint::load(&layout_path)?;
    let operbox = OperBox::load(&operbox_path)?;
    let instances = OperatorInstances::load(&default_instances_path()?)?;
    let table = SkillTable::load(&default_skill_table_path()?)?;
    let options = AssignBaseOptions {
        fiammetta_enable: !args.iter().any(|arg| arg == "--no-fiammetta"),
        top_k: args
            .windows(2)
            .find(|value| value[0] == "--top")
            .and_then(|value| value[1].parse().ok())
            .unwrap_or(20),
        system_preferences: system_preferences_from_args(args)?,
        ..AssignBaseOptions::default()
    };
    let infra_core::schedule::RotationReport::Auto(report) =
        infra_core::schedule::schedule_rotation(
            &blueprint,
            &operbox,
            &instances,
            &table,
            &options,
            infra_core::schedule::RotationRequest::Auto(timing),
        )?
    else {
        unreachable!("auto request produces auto report")
    };
    if args.iter().any(|arg| arg == "--assert-invariants") {
        infra_core::schedule::assert_auto_rotation_invariants(
            &blueprint,
            &operbox,
            &instances,
            &table,
            &report,
            options.fiammetta_enable,
        )?;
    }
    if let Some(path) = rotation_out_from_args(args)
        .or_else(|| output_dir_from_args(args).map(|dir| dir.join("auto_rotation.json")))
    {
        ensure_parent_dir(&path)?;
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&report)?),
        )?;
        eprintln!("自动轮换排班 JSON → {}", path.display());
    }
    if args.iter().any(|arg| arg == "--json") {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "自动轮换排班 · 主力/替补 · {}",
        if report.complete {
            "完整"
        } else {
            "不完整"
        }
    );
    for room in &report.rooms {
        let facility = match room.facility {
            infra_core::layout::FacilityKind::ControlCenter => "控制中枢",
            infra_core::layout::FacilityKind::TradePost => "贸易站",
            infra_core::layout::FacilityKind::Factory => "制造站",
            infra_core::layout::FacilityKind::PowerPlant => "发电站",
            infra_core::layout::FacilityKind::Office => "人力办公室",
            infra_core::layout::FacilityKind::MeetingRoom => "会客室",
            _ => "工作站",
        };
        println!("{} {facility}", room.room_id.0);
        for (label, state) in [("主力", &room.main), ("替补", &room.backup)] {
            let names = state
                .operators
                .iter()
                .map(|operator| operator.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ");
            let mut efficiency = state
                .efficiency
                .as_ref()
                .map(|snapshot| {
                    if !snapshot.trade_total_efficiency.is_zero() {
                        format!("效率 {}", snapshot.trade_total_efficiency)
                    } else if !snapshot.manufacture_total_efficiency.is_zero() {
                        format!("效率 {}", snapshot.manufacture_total_efficiency)
                    } else if !snapshot.power_final_efficiency.is_zero() {
                        format!("充能 {}", snapshot.power_final_efficiency)
                    } else {
                        String::new()
                    }
                })
                .unwrap_or_default();
            if let Some(speed) = state.support_speed_bonus_pct {
                efficiency = format!("速度 +{speed:.1}%");
            }
            if let Some(effects) = &state.control_effects {
                efficiency = format!(
                    "贸易 +{:.1}%，制造赤金/经验/源石 +{:.1}/{:.1}/{:.1}%，办公 +{:.1}%，会客 +{:.1}%",
                    effects.trade_bonus_pct,
                    effects.manufacture_gold_bonus_pct,
                    effects.manufacture_battle_record_bonus_pct,
                    effects.manufacture_originium_bonus_pct,
                    effects.office_speed_bonus_pct,
                    effects.meeting_speed_bonus_pct,
                );
            }
            println!(
                "  {label}: {names}  {efficiency}  评估 {:.2} 小时{}",
                state.evaluation_hours,
                if state.missing_seats > 0 {
                    format!("，缺 {} 人", state.missing_seats)
                } else {
                    String::new()
                }
            );
        }
    }
    for (room, operators) in &report.constant_dorm_support {
        println!(
            "宿舍 {} 常驻挂件（主备共用）：{}",
            room.0,
            operators
                .iter()
                .map(|operator| operator.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        );
    }
    if report.fiammetta.enabled {
        println!("菲亚梅塔优先级：{}", report.fiammetta.priority.join(" → "));
        for target in &report.fiammetta.targets {
            println!(
                "  {} · {} · {}",
                target.target, target.room_id.0, "主力 / 替补同房持续留岗"
            );
        }
        if let Some(dorm) = &report.fiammetta.dorm_room_id {
            println!(
                "  菲亚常驻宿舍 {}；目标交换后返回原岗；服务周期 {} 小时",
                dorm.0, report.fiammetta.service_period_hours
            );
            for event in &report.fiammetta.exchanges {
                println!("  {}：心情 {:.3} → {:.3}；菲亚 {:.3} → {:.3}，{:.3} 小时后恢复满心情；周期内偏移 {:.3} 小时",
                    event.target, event.target_mood_before, event.target_mood_after,
                    event.fiammetta_mood_before, event.fiammetta_mood_after, event.ready_after_hours, event.at_hours);
            }
        }
        if report.fiammetta.targets.is_empty() {
            println!(
                "  {}",
                if report.fiammetta.available {
                    "当前没有可确认持续留岗的菲亚目标"
                } else {
                    "Box 未持有菲亚梅塔"
                }
            );
        }
    }
    for warning in &report.warnings {
        println!("提示：{warning}");
    }
    Ok(())
}
