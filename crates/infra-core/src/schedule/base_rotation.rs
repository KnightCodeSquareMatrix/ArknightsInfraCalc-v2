use std::sync::Arc;

use crate::cancel::CancelToken;
use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::instances::OperatorInstances;
use crate::layout::{
    resolve_base, BaseAssignment, BaseBlueprint, FacilityKind, RoomId, RoomProduct,
};
use crate::manufacture::input::ManuRoomInput;
use crate::manufacture::solve_manufacture_with_shift_with_model_and_cancel;
use crate::mood::{resolve_mood_model, MoodModel};
use crate::power::try_aggregate_power_efficiency;
use crate::power::{solve_power, PowerRoomInput};
use crate::recycle::evaluate_recycle;
use crate::skill_table::SkillTable;
use crate::trade::input::TradeRoomInput;
use crate::trade::solve_trade_with_shift;
use crate::trade::solver::solve_trade_with_shift_allow_exclusivity_overlap;

use super::rotation_types::{DailyProduction, RoomEfficiencyLine, ShiftEfficiencies};

/// 对编制逐房求贸易/制造/发电直接效率（满心情）；`shift_hours` 影响发电爬升与产出折算。
pub fn evaluate_base_assignment_efficiencies(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    shift_hours: f64,
) -> Result<ShiftEfficiencies> {
    evaluate_base_assignment_efficiencies_with_model(
        blueprint,
        assignment,
        instances,
        table,
        shift_hours,
        None,
    )
}

pub(crate) fn evaluate_base_assignment_efficiencies_with_model(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    shift_hours: f64,
    mood_model: Option<&MoodModel>,
) -> Result<ShiftEfficiencies> {
    evaluate_base_assignment_efficiencies_with_model_and_cancel(
        blueprint,
        assignment,
        instances,
        table,
        shift_hours,
        mood_model,
        &CancelToken::none(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_base_assignment_efficiencies_with_model_and_cancel(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    shift_hours: f64,
    mood_model: Option<&MoodModel>,
    cancel: &CancelToken,
) -> Result<ShiftEfficiencies> {
    evaluate_base_assignment_efficiencies_inner(
        blueprint,
        assignment,
        instances,
        table,
        shift_hours,
        mood_model,
        cancel,
        false,
    )
}

pub(crate) fn evaluate_base_assignment_efficiencies_for_manual(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    shift_hours: f64,
) -> Result<ShiftEfficiencies> {
    evaluate_base_assignment_efficiencies_inner(
        blueprint,
        assignment,
        instances,
        table,
        shift_hours,
        None,
        &CancelToken::none(),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_base_assignment_efficiencies_inner(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    shift_hours: f64,
    mood_model: Option<&MoodModel>,
    cancel: &CancelToken,
    allow_trade_exclusivity_overlap: bool,
) -> Result<ShiftEfficiencies> {
    cancel.check()?;
    if let Some(model) = mood_model {
        model.validate()?;
    }
    let model = resolve_mood_model(mood_model)?;
    let full_mood = model.mood_cap;
    let mood_model_key = crate::search::memo::encode_deterministic_mood_model(model)?;
    let mut evaluation_assignment = assignment.clone();
    evaluation_assignment.work_hours = Some(shift_hours);
    let resolved = resolve_base(
        blueprint,
        &evaluation_assignment,
        Some(instances),
        Some(table),
        full_mood,
    )?;

    let mut trade_efficiency = Efficiency::ZERO;
    let mut manufacture_efficiency = Efficiency::ZERO;
    let mut power_increments = Vec::new();
    let mut room_lines: Vec<RoomEfficiencyLine> = Vec::new();

    for room in &resolved.trade_rooms {
        cancel.check()?;
        let mut line = RoomEfficiencyLine {
            room_id: room.id.0.clone(),
            operator_count: room.operators.len(),
            order_multiplier: Efficiency::ONE,
            ..RoomEfficiencyLine::default()
        };
        if let Some(snapshot) = assignment.efficiency_in(&room.id).filter(|s| {
            s.matches_trade_context(
                table,
                room,
                resolved.gold_manu_line_count(),
                evaluation_assignment.auto_rotation,
                full_mood,
                shift_hours,
                assignment.operators_in(&room.id),
            )
        }) {
            let final_efficiency = snapshot.trade_final_efficiency;
            trade_efficiency = trade_efficiency.try_add(final_efficiency)?;
            line.trade_efficiency = final_efficiency;
            line.trade_skill_efficiency = snapshot.trade_skill_efficiency;
            line.mechanic_equivalent_efficiency = snapshot.trade_mechanic_equivalent_efficiency;
            line.operator_efficiency = snapshot.trade_skill_efficiency;
            line.base_efficiency = snapshot.trade_base_efficiency;
            line.global_efficiency = snapshot.trade_control_efficiency;
            line.order_multiplier = snapshot.trade_unit_output_multiplier;
            line.total_efficiency = snapshot.trade_paper_efficiency;
            line.final_efficiency = final_efficiency;
            line.trade_output_per_day = snapshot.trade_output_per_day;
            line.gold_consumption_per_day = snapshot.gold_consumption_per_day;
            line.originium_shards_per_day = snapshot.trade_originium_shards_per_day;
            line.unit_trade_per_day = snapshot.trade_unit_trade_per_day;
            line.unit_gold_per_day = snapshot.trade_unit_gold_per_day;
            line.unit_originium_per_day = snapshot.trade_unit_originium_per_day;
            line.trade_rule_id = snapshot.trade_rule_id.clone();
            line.trade_equivalent_skill_efficiency = snapshot.trade_equivalent_skill_efficiency;
            line.trade_equivalent_efficiency = snapshot.trade_equivalent_trade_efficiency;
            line.gold_equivalent_efficiency = snapshot.trade_equivalent_gold_efficiency;
            line.combined_output_value = snapshot.trade_combined_output_value;
            let station_millis = i128::from(snapshot.trade_occupancy_efficiency.millis())
                + i128::from(snapshot.trade_control_efficiency.millis());
            line.station_efficiency =
                Efficiency::try_from_millis(station_millis).map_err(|err| {
                    Error::msg(format!("room {} station_efficiency: {err}", room.id.0))
                })?;
            let eq_millis = i128::from(snapshot.trade_total_efficiency.millis())
                - i128::from(Efficiency::ONE.millis())
                - station_millis;
            line.equivalent_efficiency = Efficiency::try_from_millis(eq_millis).map_err(|err| {
                Error::msg(format!("room {} equivalent_efficiency: {err}", room.id.0))
            })?;
        } else if !room.operators.is_empty() {
            let input = TradeRoomInput {
                level: room.level,
                operators: room.operators.clone(),
                order_count: None,
                mood: full_mood,
                gold_production_lines: Some(resolved.gold_manu_line_count()),
                durin_virtual_lines: None,
                human_fireworks: None,
                layout: Arc::new(room.layout.clone()),
                active_order_kind: room.order,
            };
            let result = if allow_trade_exclusivity_overlap {
                solve_trade_with_shift_allow_exclusivity_overlap(&input, table, shift_hours)?
            } else {
                solve_trade_with_shift(&input, table, shift_hours)?
            };
            trade_efficiency = trade_efficiency.try_add(result.efficiency.final_efficiency)?;
            line.trade_efficiency = result.efficiency.final_efficiency;
            line.trade_skill_efficiency = result.efficiency.paper.skill_efficiency;
            line.mechanic_equivalent_efficiency =
                result.order_mechanic.mechanic_equivalent_efficiency;
            line.operator_efficiency = result.efficiency.paper.skill_efficiency;
            line.base_efficiency = result.efficiency.paper.base_efficiency;
            line.global_efficiency = result.efficiency.paper.control_efficiency;
            line.total_efficiency = result.efficiency.paper.paper_efficiency;
            line.final_efficiency = result.efficiency.final_efficiency;
            line.trade_output_per_day = result.production.unit.unit_trade_per_day
                * result.efficiency.total_efficiency.as_f64();
            line.gold_consumption_per_day = result.production.unit.gold_consumption_per_day
                * crate::trade::unit_output::GSL_GOLD_UNIT_SCALE
                * result.efficiency.total_efficiency.as_f64();
            line.combined_output_value = result.efficiency.combined_output_value;
            line.originium_shards_per_day = result.production.unit.unit_originium_per_day
                * result.efficiency.total_efficiency.as_f64();
            line.unit_trade_per_day = result.production.unit.unit_trade_per_day;
            line.unit_gold_per_day = result.production.unit.unit_gold_per_day;
            line.unit_originium_per_day = result.production.unit.unit_originium_per_day;
            line.trade_rule_id = result.rule_id.clone();
            line.trade_equivalent_skill_efficiency = result.efficiency.equivalent_skill_efficiency;
            line.trade_equivalent_efficiency = result.efficiency.trade_equivalent_efficiency;
            line.gold_equivalent_efficiency = result.efficiency.gold_equivalent_efficiency;
            let station_millis = i128::from(result.efficiency.paper.occupancy_efficiency.millis())
                + i128::from(result.efficiency.paper.control_efficiency.millis());
            line.station_efficiency =
                Efficiency::try_from_millis(station_millis).map_err(|err| {
                    Error::msg(format!("room {} station_efficiency: {err}", room.id.0))
                })?;
            line.order_multiplier = result.efficiency.production_basis.unit_output_multiplier;
            let eq_millis = i128::from(result.efficiency.total_efficiency.millis())
                - i128::from(Efficiency::ONE.millis())
                - station_millis;
            line.equivalent_efficiency = Efficiency::try_from_millis(eq_millis).map_err(|err| {
                Error::msg(format!("room {} equivalent_efficiency: {err}", room.id.0))
            })?;
        }
        room_lines.push(line);
    }

    for room in &resolved.manu_rooms {
        cancel.check()?;
        let mut line = RoomEfficiencyLine {
            room_id: room.id.0.clone(),
            operator_count: room.operators.len(),
            order_multiplier: Efficiency::ONE,
            ..RoomEfficiencyLine::default()
        };
        if let Some(snapshot) = assignment.efficiency_in(&room.id).filter(|s| {
            s.matches_manufacture_context(
                table,
                room,
                evaluation_assignment.auto_rotation,
                full_mood,
                shift_hours,
                &mood_model_key,
                assignment.operators_in(&room.id),
            )
        }) {
            manufacture_efficiency =
                manufacture_efficiency.try_add(snapshot.manufacture_final_efficiency)?;
            line.manufacture_efficiency = snapshot.manufacture_final_efficiency;
            line.manufacture_skill_efficiency = snapshot.manufacture_skill_efficiency;
            line.operator_efficiency = snapshot.manufacture_skill_efficiency;
            line.base_efficiency = snapshot.manufacture_base_efficiency;
            line.global_efficiency = snapshot.manufacture_global_efficiency;
            line.manufacture_unit_output_per_day = snapshot.manufacture_unit_output_per_day;
            line.manufacture_output_per_day = snapshot.manufacture_output_per_day;
            line.manufacture_storage_limit = snapshot.manufacture_storage_limit;
            let station_millis = i128::from(snapshot.manufacture_occupancy_efficiency.millis())
                + i128::from(snapshot.manufacture_global_efficiency.millis());
            line.station_efficiency =
                Efficiency::try_from_millis(station_millis).map_err(|err| {
                    Error::msg(format!("room {} station_efficiency: {err}", room.id.0))
                })?;
            line.total_efficiency = snapshot.manufacture_final_efficiency;
            line.final_efficiency = snapshot.manufacture_final_efficiency;
            let eq_millis = i128::from(line.manufacture_efficiency.millis())
                - i128::from(Efficiency::ONE.millis())
                - station_millis;
            line.equivalent_efficiency = Efficiency::try_from_millis(eq_millis).map_err(|err| {
                Error::msg(format!("room {} equivalent_efficiency: {err}", room.id.0))
            })?;
        } else if !room.operators.is_empty() {
            let input = ManuRoomInput {
                level: room.level,
                operators: room.operators.clone(),
                active_recipe: room.recipe,
                mood: full_mood,
                layout: Arc::new(room.layout.clone()),
            };
            let result = solve_manufacture_with_shift_with_model_and_cancel(
                &input,
                table,
                shift_hours,
                Some(model),
                cancel,
            )?;
            manufacture_efficiency = manufacture_efficiency.try_add(result.final_efficiency)?;
            line.manufacture_efficiency = result.final_efficiency;
            line.manufacture_skill_efficiency = result.skill_efficiency;
            line.operator_efficiency = result.skill_efficiency;
            line.base_efficiency = result.base_efficiency;
            line.global_efficiency = result.global_efficiency;
            line.manufacture_unit_output_per_day = result.unit_output_per_day;
            line.manufacture_output_per_day = result.output_per_day;
            line.manufacture_storage_limit = result.storage_limit;
            let station_millis = i128::from(result.occupancy_efficiency.millis())
                + i128::from(result.global_efficiency.millis());
            line.station_efficiency =
                Efficiency::try_from_millis(station_millis).map_err(|err| {
                    Error::msg(format!("room {} station_efficiency: {err}", room.id.0))
                })?;
            line.total_efficiency = result.final_efficiency;
            line.final_efficiency = result.final_efficiency;
            let eq_millis = i128::from(result.final_efficiency.millis())
                - i128::from(Efficiency::ONE.millis())
                - station_millis;
            line.equivalent_efficiency = Efficiency::try_from_millis(eq_millis).map_err(|err| {
                Error::msg(format!("room {} equivalent_efficiency: {err}", room.id.0))
            })?;
        }
        room_lines.push(line);
    }

    for room in &resolved.power_rooms {
        cancel.check()?;
        let mut line = RoomEfficiencyLine {
            room_id: room.id.0.clone(),
            operator_count: 1,
            order_multiplier: Efficiency::ONE,
            ..RoomEfficiencyLine::default()
        };
        let input = PowerRoomInput {
            operator: room.operator.clone(),
            mood: full_mood,
            shift_hours,
            layout: room.layout.clone(),
        };
        let result = solve_power(&input, table)?;
        let efficiency = result.final_efficiency;
        power_increments.push(efficiency);
        line.base_efficiency = result.base_efficiency;
        line.power_efficiency = efficiency;
        line.power_skill_efficiency = result.skill_efficiency;
        let op_eff_millis = i128::from(result.skill_efficiency.millis())
            + i128::from(result.ramp_efficiency.millis());
        line.operator_efficiency = Efficiency::try_from_millis(op_eff_millis)
            .map_err(|err| Error::msg(format!("room {} operator_efficiency: {err}", room.id.0)))?;
        line.total_efficiency = efficiency;
        line.final_efficiency = efficiency;
        line.equivalent_efficiency = line.operator_efficiency;
        room_lines.push(line);
    }

    // 回收站：空站也出一行（基础效率照常转化）。不并入贸易/制造/发电三个域汇总，
    // 也不进 daily；`order_multiplier` 必须显式设为 1，否则默认 0 会被序列化。
    for room in blueprint.rooms_of(FacilityKind::Recycle) {
        cancel.check()?;
        let evaluated = evaluate_recycle(
            room.level,
            assignment.operators_in(&room.id),
            instances,
            table,
        )?;
        room_lines.push(RoomEfficiencyLine {
            room_id: room.id.0.clone(),
            operator_count: evaluated.operator_count,
            operator_efficiency: evaluated.operator_efficiency,
            base_efficiency: evaluated.base_efficiency,
            total_efficiency: evaluated.total_efficiency,
            order_multiplier: Efficiency::ONE,
            ..RoomEfficiencyLine::default()
        });
    }

    let power_efficiency = try_aggregate_power_efficiency(power_increments)?;

    Ok(ShiftEfficiencies {
        trade_efficiency,
        manufacture_efficiency,
        power_efficiency,
        room_lines,
    })
}

/// 对既定岗位的单位日产出按输入时长加权；调用方负责说明周期或估算语义。
pub fn average_assignment_production(
    blueprint: &BaseBlueprint,
    states: &[(f64, &ShiftEfficiencies)],
) -> DailyProduction {
    let total_hours: f64 = states.iter().map(|(hours, _)| hours).sum();
    if total_hours <= 0.0 {
        return DailyProduction::default();
    }
    let mut output = DailyProduction::default();
    for (hours, efficiencies) in states {
        for line in &efficiencies.room_lines {
            let Some(room) = blueprint.room(&RoomId::new(line.room_id.clone())) else {
                continue;
            };
            let weight = hours / total_hours;
            match room.product {
                Some(RoomProduct::Trade {
                    order: crate::trade::input::TradeOrderKind::Gold,
                }) => {
                    output.lmd += line.trade_output_per_day * weight;
                }
                Some(RoomProduct::Trade {
                    order: crate::trade::input::TradeOrderKind::Originium,
                }) => {
                    output.orundum += line.trade_output_per_day * weight;
                }
                Some(RoomProduct::Factory {
                    recipe: crate::types::RecipeKind::Gold,
                }) => {
                    output.pure_gold += line.manufacture_output_per_day * weight;
                }
                Some(RoomProduct::Factory {
                    recipe: crate::types::RecipeKind::BattleRecord,
                }) => {
                    output.battle_records += line.manufacture_output_per_day * weight;
                }
                Some(RoomProduct::Factory {
                    recipe: crate::types::RecipeKind::Originium,
                }) => {
                    output.originium_shards += line.manufacture_output_per_day * weight;
                }
                _ => {}
            }
        }
    }
    output
}
