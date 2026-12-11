//! 固定排班 eval + 从已结算班次提取分域指标（供用户排班 vs 公孙 baseline）。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cancel::CancelToken;
use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::export::maa::{assignment_from_maa_plan, load_maa_schedule, MaaScheduleImport};
use crate::instances::OperatorInstances;
use crate::layout::{
    AssignedOperator, AssignmentPlan, BaseAssignment, BaseBlueprint, FacilityKind, RoomProduct,
};
use crate::manufacture::solver::{ManuProdBreakdown, ManuStorageBreakdown};
use crate::operbox::OperBox;
use crate::pool::{build_manufacture_pool, build_trade_pool};
use crate::schedule::{
    evaluate_base_assignment_efficiencies,
    evaluate_base_assignment_efficiencies_with_model_and_cancel, DailyTotals, RoomEfficiencyLine,
    ShiftEfficiencies, TeamRotationReport, TeamShiftResult,
};
use crate::search::{
    ManuEfficiencyBreakdown, ManuSearchHit, ManuSearchReport, TradeEfficiencyBreakdown,
    TradeSearchHit, TradeSearchReport,
};
use crate::skill_table::{data_path, SkillTable};
use crate::tier::PromotionTier;
use crate::trade::input::{TradeOrderKind, TradeSearchOrderMode};
use crate::types::RecipeKind;

use super::probe::LayoutProbe;

/// αβγ 日加权：与 `team_rotation` 一致 12h + 6h + 6h。
pub const SHIFT_HOURS: [f64; 3] = [12.0, 6.0, 6.0];

pub fn default_schedule_export_path() -> Result<PathBuf> {
    data_path("fixtures/243/schedule_export.json")
}

/// Default ABC keeps the historical second-shift probe. Explicit profiles use
/// their first declared main state rather than accidentally profiling backup.
pub fn reference_shift(report: &TeamRotationReport) -> &TeamShiftResult {
    let index = if matches!(
        report.profile,
        crate::schedule::TimedRotationProfile::Abc12_6_6
            | crate::schedule::TimedRotationProfile::Abc12_12_12
    ) {
        1
    } else {
        0
    };
    report
        .shifts
        .get(index)
        .or_else(|| report.shifts.first())
        .expect("rotation report has shifts")
}

/// Default ABC keeps the historical second-shift probe. Explicit profiles use
/// their first declared main state rather than accidentally profiling backup.
pub fn reference_shift_assignment(report: &TeamRotationReport) -> &BaseAssignment {
    &reference_shift(report).assignment
}

/// 公孙 `schedule_export` + 给定 operbox 练度 eval（baseline 侧，无 search）。
pub fn run_schedule_eval_probe(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    schedule_path: &Path,
) -> Result<LayoutProbe> {
    run_schedule_eval_probe_with_model(blueprint, operbox, instances, table, schedule_path, None)
}

#[allow(dead_code)]
pub(crate) fn run_schedule_eval_probe_with_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    schedule_path: &Path,
    mood_model: Option<&crate::mood::MoodModel>,
) -> Result<LayoutProbe> {
    run_schedule_eval_probe_with_model_and_cancel(
        blueprint,
        operbox,
        instances,
        table,
        schedule_path,
        mood_model,
        &CancelToken::none(),
    )
}

pub(crate) fn run_schedule_eval_probe_with_model_and_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    schedule_path: &Path,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &CancelToken,
) -> Result<LayoutProbe> {
    cancel.check()?;
    let schedule = load_maa_schedule(schedule_path)?;
    run_schedule_eval_probe_from_schedule_with_model_and_cancel(
        blueprint, operbox, instances, table, &schedule, mood_model, cancel,
    )
}

/// 公孙 `MaaScheduleImport` 快照 + 给定 operbox 练度 eval（baseline 侧，无 search）。
pub fn run_schedule_eval_probe_from_schedule(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    schedule: &MaaScheduleImport,
) -> Result<LayoutProbe> {
    run_schedule_eval_probe_from_schedule_with_model_and_cancel(
        blueprint,
        operbox,
        instances,
        table,
        schedule,
        None,
        &CancelToken::none(),
    )
}

#[allow(dead_code)]
pub(crate) fn run_schedule_eval_probe_from_schedule_with_model(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    schedule: &MaaScheduleImport,
    mood_model: Option<&crate::mood::MoodModel>,
) -> Result<LayoutProbe> {
    run_schedule_eval_probe_from_schedule_with_model_and_cancel(
        blueprint,
        operbox,
        instances,
        table,
        schedule,
        mood_model,
        &CancelToken::none(),
    )
}

pub(crate) fn run_schedule_eval_probe_from_schedule_with_model_and_cancel(
    blueprint: &BaseBlueprint,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    schedule: &MaaScheduleImport,
    mood_model: Option<&crate::mood::MoodModel>,
    cancel: &CancelToken,
) -> Result<LayoutProbe> {
    cancel.check()?;
    if schedule.plans.is_empty() {
        return Err(Error::msg("schedule_export: no plans"));
    }
    let ref_index = if schedule.plans.len() > 1 { 1 } else { 0 };

    let mut shift_scores = Vec::with_capacity(schedule.plans.len());
    let mut reference_state = None;
    for (index, (plan, &hours)) in schedule.plans.iter().zip(SHIFT_HOURS.iter()).enumerate() {
        cancel.check()?;
        let assignment = assignment_from_maa_plan(plan, operbox);
        let scores = evaluate_base_assignment_efficiencies_with_model_and_cancel(
            blueprint,
            &assignment,
            instances,
            table,
            hours,
            mood_model,
            cancel,
        )?;
        if index == ref_index {
            reference_state = Some((assignment, scores.clone()));
        }
        shift_scores.push((hours, scores));
    }

    let (daily_trade, daily_manufacture, daily_power) = crate::schedule::try_cycle_weighted_totals(
        shift_scores.iter().map(|(hours, scores)| (*hours, scores)),
        Some(24.0),
    )?;
    let daily = DailyTotals {
        trade: daily_trade,
        manufacture: daily_manufacture,
        power: daily_power,
        production: Default::default(),
    };

    let (ref_assignment, ref_scores) =
        reference_state.ok_or_else(|| Error::msg("schedule_export: no plans"))?;
    let trade_report =
        trade_report_from_shift_efficiencies(blueprint, &ref_assignment, &ref_scores)?;
    let manu_report = manu_report_from_shift_efficiencies(blueprint, &ref_assignment, &ref_scores)?;

    probe_shell(
        operbox,
        instances,
        table,
        trade_report,
        manu_report,
        daily,
        mood_model,
    )
}

pub fn trade_report_from_shift_efficiencies(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    efficiencies: &ShiftEfficiencies,
) -> Result<TradeSearchReport> {
    let line_by_room: HashMap<&str, &RoomEfficiencyLine> = efficiencies
        .room_lines
        .iter()
        .map(|line| (line.room_id.as_str(), line))
        .collect();

    let mut gold_samples = Vec::new();
    let mut originium_samples = Vec::new();
    let mut best_sample: Option<(TradeOrderKind, TradeRoomSample<'_>)> = None;

    for room in &blueprint.rooms {
        if room.kind != FacilityKind::TradePost {
            continue;
        }
        let Some(RoomProduct::Trade { order }) = room.product else {
            continue;
        };
        let operators = assignment.operators_in(&room.id);
        if operators.is_empty() {
            continue;
        }
        let line = line_by_room
            .get(room.id.0.as_str())
            .copied()
            .ok_or_else(|| Error::msg(format!("missing room efficiency line for {}", room.id.0)))?;
        let sample = TradeRoomSample {
            room_id: &room.id.0,
            operators,
            line,
        };
        if best_sample
            .as_ref()
            .is_none_or(|(_, current)| compare_trade_representative(&sample, current).is_lt())
        {
            best_sample = Some((order, sample));
        }
        match order {
            TradeOrderKind::Gold => gold_samples.push(sample),
            TradeOrderKind::Originium => originium_samples.push(sample),
        }
    }

    let gold_line = aggregate_trade_hits(&gold_samples, TradeOrderKind::Gold)?;
    let originium_line = aggregate_trade_hits(&originium_samples, TradeOrderKind::Originium)?;
    let best = match best_sample {
        Some((order, sample)) => trade_hit_from_single_sample(&sample, order)?,
        None => empty_trade_hit(),
    };

    Ok(TradeSearchReport {
        order_mode: TradeSearchOrderMode::default(),
        best: best.clone(),
        top: vec![best],
        combinations: 0,
        evaluated: 0,
        elapsed: Duration::ZERO,
        gold_order_line: gold_line,
        originium_order_line: originium_line,
    })
}

pub fn trade_report_from_assignment(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<TradeSearchReport> {
    let shift_hours = assignment.work_hours.unwrap_or(24.0);
    let efficiencies = evaluate_base_assignment_efficiencies(
        blueprint,
        assignment,
        instances,
        table,
        shift_hours,
    )?;
    trade_report_from_shift_efficiencies(blueprint, assignment, &efficiencies)
}

pub fn manu_report_from_shift_efficiencies(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    efficiencies: &ShiftEfficiencies,
) -> Result<ManuSearchReport> {
    let line_by_room: HashMap<&str, &RoomEfficiencyLine> = efficiencies
        .room_lines
        .iter()
        .map(|line| (line.room_id.as_str(), line))
        .collect();

    let scenario = blueprint.manu_line_scenario();
    let mut gold_hits = Vec::new();
    let mut br_hits = Vec::new();
    let mut originium_hits = Vec::new();
    let mut other_hits = Vec::new();

    for room in &blueprint.rooms {
        if room.kind != FacilityKind::Factory {
            continue;
        }
        let Some(RoomProduct::Factory { recipe }) = room.product else {
            continue;
        };
        let operators = assignment.operators_in(&room.id);
        if operators.is_empty() {
            continue;
        }
        let line = line_by_room
            .get(room.id.0.as_str())
            .copied()
            .ok_or_else(|| Error::msg(format!("missing room efficiency line for {}", room.id.0)))?;
        let hit = manu_hit_from_room_line(recipe, operators, line)?;
        match recipe {
            RecipeKind::Gold => gold_hits.push(hit),
            RecipeKind::BattleRecord => br_hits.push(hit),
            RecipeKind::Originium => originium_hits.push(hit),
            RecipeKind::All => other_hits.push(hit),
        }
    }

    let gold_line = average_manu_hit(&gold_hits)?;
    let br_line = average_manu_hit(&br_hits)?;
    let originium_line = average_manu_hit(&originium_hits)?;
    let (breakdown, final_efficiency) =
        aggregate_actual_manu_groups(&[&gold_hits, &br_hits, &originium_hits, &other_hits])?;
    debug_assert_eq!(breakdown.final_efficiency, final_efficiency);

    let total_occupied = gold_hits.len() + br_hits.len() + originium_hits.len() + other_hits.len();
    let best_names = if total_occupied == 1 {
        gold_hits
            .first()
            .or_else(|| br_hits.first())
            .or_else(|| originium_hits.first())
            .or_else(|| other_hits.first())
            .map(|h| h.names.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let best = ManuSearchHit {
        names: best_names,
        gold_names: gold_line
            .as_ref()
            .map(|h| h.names.clone())
            .unwrap_or_default(),
        battle_record_names: br_line
            .as_ref()
            .map(|h| h.names.clone())
            .unwrap_or_default(),
        final_efficiency,
        per_station: ManuProdBreakdown {
            gold: gold_line
                .as_ref()
                .map(|hit| hit.final_efficiency)
                .unwrap_or_default(),
            battle_record: br_line
                .as_ref()
                .map(|hit| hit.final_efficiency)
                .unwrap_or_default(),
            originium: originium_line
                .as_ref()
                .map(|hit| hit.final_efficiency)
                .unwrap_or_default(),
        },
        storage: ManuStorageBreakdown {
            gold: gold_line
                .as_ref()
                .map(|hit| hit.breakdown.storage_limit)
                .unwrap_or_default(),
            battle_record: br_line
                .as_ref()
                .map(|hit| hit.breakdown.storage_limit)
                .unwrap_or_default(),
            originium: originium_line
                .as_ref()
                .map(|hit| hit.breakdown.storage_limit)
                .unwrap_or_default(),
        },
        breakdown,
    };

    Ok(ManuSearchReport {
        recipe_mode: crate::manufacture::input::ManuSearchRecipeMode::Lines(scenario),
        best: best.clone(),
        top: vec![best],
        combinations: 0,
        evaluated: 0,
        elapsed: Duration::ZERO,
        gold_line,
        battle_record_line: br_line,
    })
}

pub fn manu_report_from_assignment(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<ManuSearchReport> {
    let shift_hours = assignment.work_hours.unwrap_or(24.0);
    let efficiencies = evaluate_base_assignment_efficiencies(
        blueprint,
        assignment,
        instances,
        table,
        shift_hours,
    )?;
    manu_report_from_shift_efficiencies(blueprint, assignment, &efficiencies)
}

fn probe_shell(
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    trade_report: TradeSearchReport,
    manu_report: ManuSearchReport,
    daily: DailyTotals,
    mood_model: Option<&crate::mood::MoodModel>,
) -> Result<LayoutProbe> {
    let initial_mood = crate::mood::resolve_mood_model(mood_model)?.mood_cap;
    let tier_up_owned = operbox
        .owned
        .values()
        .filter(|p| PromotionTier::is_tier_up(**p))
        .count();
    let trade_pool = build_trade_pool(&operbox.trade_roster(instances), instances, table)?;
    let manu_pool =
        build_manufacture_pool(&operbox.manufacture_roster(instances), instances, table)?;

    Ok(LayoutProbe {
        owned: operbox.owned_count(),
        tier_up_owned,
        trade_pool_ready: trade_pool.stats(3).ready,
        manufacture_pool_ready: manu_pool.stats(3).ready,
        trade_report,
        manu_report,
        rotation: TeamRotationReport {
            profile: crate::schedule::TimedRotationProfile::default(),
            auxiliary_initial_mood: initial_mood,
            peak_plan: AssignmentPlan::empty(),
            assignment_plans: vec![AssignmentPlan::empty()],
            runtime_shift_binds: vec![],
            peak_mood_eta: None,
            teams: vec![],
            shifts: vec![],
            daily,
            warnings: vec![],
            elapsed: Duration::ZERO,
        },
    })
}

fn empty_trade_hit() -> TradeSearchHit {
    TradeSearchHit {
        names: vec![],
        gold_names: vec![],
        originium_names: vec![],
        final_efficiency: Efficiency::ZERO,
        ranking_efficiency: Efficiency::ZERO,
        mechanic_equivalent_efficiency: Efficiency::ZERO,
        rule_id: None,
        unit_trade_per_day: 0.0,
        unit_gold_per_day: 0.0,
        unit_originium_per_day: 0.0,
        breakdown: None,
    }
}

#[derive(Clone, Copy)]
struct TradeRoomSample<'a> {
    room_id: &'a str,
    operators: &'a [AssignedOperator],
    line: &'a RoomEfficiencyLine,
}

/// R1 效率优先平局全序：`a` 优于 `b` 时返回 `Ordering::Less`。
fn compare_trade_representative(a: &TradeRoomSample<'_>, b: &TradeRoomSample<'_>) -> Ordering {
    b.line
        .trade_efficiency
        .cmp(&a.line.trade_efficiency)
        .then_with(|| {
            b.line
                .mechanic_equivalent_efficiency
                .cmp(&a.line.mechanic_equivalent_efficiency)
        })
        .then_with(|| {
            b.line
                .trade_output_per_day
                .total_cmp(&a.line.trade_output_per_day)
        })
        .then_with(|| b.operators.len().cmp(&a.operators.len()))
        .then_with(|| a.room_id.cmp(b.room_id))
}

fn trade_breakdown_from_room_line(line: &RoomEfficiencyLine) -> Result<TradeEfficiencyBreakdown> {
    let occupancy_millis =
        i128::from(line.station_efficiency.millis()) - i128::from(line.global_efficiency.millis());
    let occupancy_efficiency = Efficiency::try_from_millis(occupancy_millis)
        .map_err(|err| Error::msg(format!("room {} occupancy_efficiency: {err}", line.room_id)))?;
    let total_millis = i128::from(line.equivalent_efficiency.millis())
        + i128::from(Efficiency::ONE.millis())
        + i128::from(line.station_efficiency.millis());
    let total_efficiency = Efficiency::try_from_millis(total_millis)
        .map_err(|err| Error::msg(format!("room {} total_efficiency: {err}", line.room_id)))?;
    Ok(TradeEfficiencyBreakdown {
        base_efficiency: line.base_efficiency,
        occupancy_efficiency,
        skill_efficiency: line.trade_skill_efficiency,
        control_efficiency: line.global_efficiency,
        global_efficiency: line.global_efficiency,
        paper_efficiency: line.total_efficiency,
        total_efficiency,
        mechanic_equivalent_efficiency: line.mechanic_equivalent_efficiency,
        unit_output_multiplier: line.order_multiplier,
        final_efficiency: line.trade_efficiency,
        equivalent_skill_efficiency: line.trade_equivalent_skill_efficiency,
        trade_equivalent_efficiency: line.trade_equivalent_efficiency,
        gold_equivalent_efficiency: line.gold_equivalent_efficiency,
        combined_output_value: line.combined_output_value,
        unit_trade_per_day: line.unit_trade_per_day,
        unit_gold_per_day: line.unit_gold_per_day,
        trade_output_per_day: line.trade_output_per_day,
        gold_consumption_per_day: line.gold_consumption_per_day,
        originium_shards_per_day: line.originium_shards_per_day,
        rule_id: line.trade_rule_id.clone(),
    })
}

fn trade_hit_from_single_sample(
    sample: &TradeRoomSample<'_>,
    order: TradeOrderKind,
) -> Result<TradeSearchHit> {
    let names: Vec<_> = sample.operators.iter().map(|o| o.name.clone()).collect();
    let (gold_names, originium_names) = if order == TradeOrderKind::Gold {
        (names.clone(), vec![])
    } else {
        (vec![], names.clone())
    };
    let ranking_efficiency = crate::trade::efficiency::ranking_efficiency_from_parts(
        sample.line.trade_efficiency,
        sample.line.gold_equivalent_efficiency,
    )?;
    Ok(TradeSearchHit {
        names,
        gold_names,
        originium_names,
        final_efficiency: sample.line.trade_efficiency,
        ranking_efficiency,
        mechanic_equivalent_efficiency: sample.line.mechanic_equivalent_efficiency,
        rule_id: sample.line.trade_rule_id.clone(),
        unit_trade_per_day: sample.line.unit_trade_per_day,
        unit_gold_per_day: sample.line.unit_gold_per_day,
        unit_originium_per_day: sample.line.unit_originium_per_day,
        breakdown: Some(trade_breakdown_from_room_line(sample.line)?),
    })
}

fn aggregate_trade_hits(
    samples: &[TradeRoomSample<'_>],
    order: TradeOrderKind,
) -> Result<Option<TradeSearchHit>> {
    let Some(representative) = samples
        .iter()
        .min_by(|a, b| compare_trade_representative(a, b))
    else {
        return Ok(None);
    };
    let count_f64 = samples.len() as f64;
    let breakdowns: Vec<_> = samples
        .iter()
        .map(|sample| trade_breakdown_from_room_line(sample.line))
        .collect::<Result<Vec<_>>>()?;
    let average_efficiency = |value: fn(&TradeEfficiencyBreakdown) -> Efficiency| {
        Efficiency::average(breakdowns.iter().map(value)).expect("non-empty trade samples")
    };
    let average_f64 = |value: fn(&TradeEfficiencyBreakdown) -> f64| {
        breakdowns.iter().map(value).sum::<f64>() / count_f64
    };
    let rule_id = representative.line.trade_rule_id.clone();
    let breakdown = TradeEfficiencyBreakdown {
        base_efficiency: average_efficiency(|b| b.base_efficiency),
        occupancy_efficiency: average_efficiency(|b| b.occupancy_efficiency),
        skill_efficiency: average_efficiency(|b| b.skill_efficiency),
        control_efficiency: average_efficiency(|b| b.control_efficiency),
        global_efficiency: average_efficiency(|b| b.global_efficiency),
        paper_efficiency: average_efficiency(|b| b.paper_efficiency),
        total_efficiency: average_efficiency(|b| b.total_efficiency),
        mechanic_equivalent_efficiency: average_efficiency(|b| b.mechanic_equivalent_efficiency),
        unit_output_multiplier: average_efficiency(|b| b.unit_output_multiplier),
        final_efficiency: average_efficiency(|b| b.final_efficiency),
        equivalent_skill_efficiency: average_efficiency(|b| b.equivalent_skill_efficiency),
        trade_equivalent_efficiency: average_efficiency(|b| b.trade_equivalent_efficiency),
        gold_equivalent_efficiency: average_efficiency(|b| b.gold_equivalent_efficiency),
        combined_output_value: average_efficiency(|b| b.combined_output_value),
        unit_trade_per_day: average_f64(|b| b.unit_trade_per_day),
        unit_gold_per_day: average_f64(|b| b.unit_gold_per_day),
        trade_output_per_day: average_f64(|b| b.trade_output_per_day),
        gold_consumption_per_day: average_f64(|b| b.gold_consumption_per_day),
        originium_shards_per_day: average_f64(|b| b.originium_shards_per_day),
        rule_id: rule_id.clone(),
    };
    let unit_originium_per_day = samples
        .iter()
        .map(|sample| sample.line.unit_originium_per_day)
        .sum::<f64>()
        / count_f64;
    let names: Vec<_> = representative
        .operators
        .iter()
        .map(|o| o.name.clone())
        .collect();
    let (gold_names, originium_names) = if order == TradeOrderKind::Gold {
        (names.clone(), vec![])
    } else {
        (vec![], names.clone())
    };
    let ranking_efficiency = crate::trade::efficiency::ranking_efficiency_from_parts(
        breakdown.final_efficiency,
        breakdown.gold_equivalent_efficiency,
    )?;
    Ok(Some(TradeSearchHit {
        names,
        gold_names,
        originium_names,
        final_efficiency: breakdown.final_efficiency,
        ranking_efficiency,
        mechanic_equivalent_efficiency: breakdown.mechanic_equivalent_efficiency,
        rule_id,
        unit_trade_per_day: breakdown.unit_trade_per_day,
        unit_gold_per_day: breakdown.unit_gold_per_day,
        unit_originium_per_day,
        breakdown: Some(breakdown),
    }))
}

fn manu_hit_from_room_line(
    recipe: RecipeKind,
    operators: &[AssignedOperator],
    line: &RoomEfficiencyLine,
) -> Result<ManuSearchHit> {
    let names: Vec<_> = operators.iter().map(|o| o.name.clone()).collect();
    let final_efficiency = line.manufacture_efficiency;
    let base_efficiency = line.base_efficiency;
    let skill_efficiency = line.manufacture_skill_efficiency;
    // FiammettaOnly 续段整数舍入可能导致 0.001 误差，统一按恒等余项推算 global_efficiency，
    // 确保 ManuEfficiencyBreakdown::aggregate_lines 保持精确闭合。
    let global_millis = i128::from(final_efficiency.millis())
        - i128::from(base_efficiency.millis())
        - i128::from(skill_efficiency.millis());
    let global_efficiency = Efficiency::try_from_millis(global_millis)
        .map_err(|err| Error::msg(format!("room {} global_efficiency: {err}", line.room_id)))?;
    let occupancy_millis =
        i128::from(line.station_efficiency.millis()) - i128::from(line.global_efficiency.millis());
    let occupancy_efficiency = Efficiency::try_from_millis(occupancy_millis)
        .map_err(|err| Error::msg(format!("room {} occupancy_efficiency: {err}", line.room_id)))?;
    let mut per_station = ManuProdBreakdown::default();
    let mut storage = ManuStorageBreakdown::default();
    match recipe {
        RecipeKind::Gold => {
            per_station.gold = final_efficiency;
            storage.gold = line.manufacture_storage_limit;
        }
        RecipeKind::BattleRecord => {
            per_station.battle_record = final_efficiency;
            storage.battle_record = line.manufacture_storage_limit;
        }
        RecipeKind::Originium => {
            per_station.originium = final_efficiency;
            storage.originium = line.manufacture_storage_limit;
        }
        RecipeKind::All => {}
    }
    let recipe_str = match recipe {
        RecipeKind::Gold => "gold",
        RecipeKind::BattleRecord => "battle_record",
        RecipeKind::Originium => "originium",
        RecipeKind::All => "all",
    };
    Ok(ManuSearchHit {
        names: names.clone(),
        gold_names: if recipe == RecipeKind::Gold {
            names.clone()
        } else {
            vec![]
        },
        battle_record_names: if recipe == RecipeKind::BattleRecord {
            names
        } else {
            vec![]
        },
        final_efficiency,
        per_station,
        storage,
        breakdown: ManuEfficiencyBreakdown {
            base_efficiency,
            occupancy_efficiency,
            skill_efficiency,
            global_efficiency,
            final_efficiency,
            storage_limit: line.manufacture_storage_limit,
            recipe: recipe_str.to_string(),
            unit_output_per_day: line.manufacture_unit_output_per_day,
            output_per_day: line.manufacture_output_per_day,
        },
    })
}

fn round_i128_div(sum: i128, count: i128) -> Result<i128> {
    if count <= 0 {
        return Err(Error::msg("manufacture average divisor must be positive"));
    }
    let half = count / 2;
    let adjusted = if sum >= 0 {
        sum.checked_add(half)
    } else {
        sum.checked_sub(half)
    }
    .ok_or_else(|| Error::msg("manufacture average rounding overflow"))?;
    Ok(adjusted / count)
}

fn aggregate_actual_manu_groups(
    groups: &[&[ManuSearchHit]],
) -> Result<(ManuEfficiencyBreakdown, Efficiency)> {
    let mut base_millis: i128 = 0;
    let mut occupancy_millis: i128 = 0;
    let mut skill_millis: i128 = 0;
    let mut final_millis: i128 = 0;
    let mut storage_limit: i128 = 0;
    let mut output_per_day: f64 = 0.0;

    for hit in groups.iter().flat_map(|group| group.iter()) {
        base_millis = base_millis
            .checked_add(i128::from(hit.breakdown.base_efficiency.millis()))
            .ok_or_else(|| Error::msg("manufacture report base_efficiency overflow"))?;
        occupancy_millis = occupancy_millis
            .checked_add(i128::from(hit.breakdown.occupancy_efficiency.millis()))
            .ok_or_else(|| Error::msg("manufacture report occupancy_efficiency overflow"))?;
        skill_millis = skill_millis
            .checked_add(i128::from(hit.breakdown.skill_efficiency.millis()))
            .ok_or_else(|| Error::msg("manufacture report skill_efficiency overflow"))?;
        final_millis = final_millis
            .checked_add(i128::from(hit.final_efficiency.millis()))
            .ok_or_else(|| Error::msg("manufacture report final_efficiency overflow"))?;
        storage_limit = storage_limit
            .checked_add(i128::from(hit.breakdown.storage_limit))
            .ok_or_else(|| Error::msg("manufacture report storage_limit overflow"))?;
        output_per_day += hit.breakdown.output_per_day;
    }

    let base_efficiency = Efficiency::try_from_millis(base_millis)?;
    let occupancy_efficiency = Efficiency::try_from_millis(occupancy_millis)?;
    let skill_efficiency = Efficiency::try_from_millis(skill_millis)?;
    let final_efficiency = Efficiency::try_from_millis(final_millis)?;
    let global_millis = final_millis
        .checked_sub(base_millis)
        .and_then(|v| v.checked_sub(skill_millis))
        .ok_or_else(|| Error::msg("manufacture report global_efficiency overflow"))?;
    let global_efficiency = Efficiency::try_from_millis(global_millis)?;
    if !output_per_day.is_finite() {
        return Err(Error::msg("manufacture report output_per_day overflow"));
    }
    let storage_limit = i32::try_from(storage_limit)
        .map_err(|_| Error::msg("manufacture report storage_limit overflow"))?;

    Ok((
        ManuEfficiencyBreakdown {
            base_efficiency,
            occupancy_efficiency,
            skill_efficiency,
            global_efficiency,
            final_efficiency,
            storage_limit,
            recipe: "lines".to_string(),
            unit_output_per_day: 0.0,
            output_per_day,
        },
        final_efficiency,
    ))
}

fn average_manu_hit(hits: &[ManuSearchHit]) -> Result<Option<ManuSearchHit>> {
    if hits.is_empty() {
        return Ok(None);
    }
    if hits.len() == 1 {
        return Ok(Some(hits[0].clone()));
    }
    let count = hits.len() as i128;
    let avg_eff = |f: fn(&ManuEfficiencyBreakdown) -> Efficiency| -> Result<Efficiency> {
        let sum: i128 = hits
            .iter()
            .map(|hit| i128::from(f(&hit.breakdown).millis()))
            .sum();
        Efficiency::try_from_millis(round_i128_div(sum, count)?)
    };
    let final_sum: i128 = hits
        .iter()
        .map(|hit| i128::from(hit.final_efficiency.millis()))
        .sum();
    let final_efficiency = Efficiency::try_from_millis(round_i128_div(final_sum, count)?)?;
    let base_efficiency = avg_eff(|b| b.base_efficiency)?;
    let occupancy_efficiency = avg_eff(|b| b.occupancy_efficiency)?;
    let skill_efficiency = avg_eff(|b| b.skill_efficiency)?;
    let global_efficiency = Efficiency::try_from_millis(
        i128::from(final_efficiency.millis())
            - i128::from(base_efficiency.millis())
            - i128::from(skill_efficiency.millis()),
    )?;
    let storage_sum: i128 = hits
        .iter()
        .map(|hit| i128::from(hit.breakdown.storage_limit))
        .sum();
    let storage_limit = i32::try_from(round_i128_div(storage_sum, count)?)
        .map_err(|_| Error::msg("manufacture average storage_limit overflow"))?;
    let count_f64 = hits.len() as f64;
    let unit_output_per_day = hits
        .iter()
        .map(|hit| hit.breakdown.unit_output_per_day)
        .sum::<f64>()
        / count_f64;
    let output_per_day = hits
        .iter()
        .map(|hit| hit.breakdown.output_per_day)
        .sum::<f64>()
        / count_f64;
    if !unit_output_per_day.is_finite() || !output_per_day.is_finite() {
        return Err(Error::msg("manufacture average output overflow"));
    }
    let breakdown = ManuEfficiencyBreakdown {
        base_efficiency,
        occupancy_efficiency,
        skill_efficiency,
        global_efficiency,
        final_efficiency,
        storage_limit,
        recipe: hits[0].breakdown.recipe.clone(),
        unit_output_per_day,
        output_per_day,
    };
    let mut per_station = ManuProdBreakdown::default();
    let mut storage = ManuStorageBreakdown::default();
    match hits[0].breakdown.recipe.as_str() {
        "gold" => {
            per_station.gold = final_efficiency;
            storage.gold = storage_limit;
        }
        "battle_record" => {
            per_station.battle_record = final_efficiency;
            storage.battle_record = storage_limit;
        }
        "originium" => {
            per_station.originium = final_efficiency;
            storage.originium = storage_limit;
        }
        _ => {}
    }
    Ok(Some(ManuSearchHit {
        names: Vec::new(),
        gold_names: Vec::new(),
        battle_record_names: Vec::new(),
        final_efficiency,
        per_station,
        storage,
        breakdown,
    }))
}
