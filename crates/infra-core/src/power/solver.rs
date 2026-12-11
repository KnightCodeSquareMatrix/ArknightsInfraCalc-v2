use serde::Serialize;

use crate::eff_ramp::{eff_ramp_at_shift_hours, EffRampStyle};
use crate::efficiency::Efficiency;
use crate::error::Result;
use crate::global_resource::GlobalResourceKey;
use crate::instances::OperatorInstances;
use crate::layout::LayoutContext;
use crate::layout::{RoomId, WorkforceIndex};
use crate::power::input::{PowerOperator, PowerRoomInput};
use crate::power::interpreter::{apply_power_phases, PowerContext, PowerRoomFlags};
use crate::skill_table::SkillTable;

const ADDITION_ALPHA: &str = "power_rec_spd&addition[000]";
const ADDITION_BETA: &str = "power_rec_spd&addition[001]";

#[derive(Debug, Clone, Serialize)]
pub struct PowerResult {
    /// 发电岗位自身增量；全基建共享的 `1.000` 由跨站聚合注入。
    pub base_efficiency: Efficiency,
    pub skill_efficiency: Efficiency,
    pub ramp_efficiency: Efficiency,
    /// 当前发电岗位的非共享效率增量。
    pub final_efficiency: Efficiency,
    pub mood_drain_delta: f64,
    pub virtual_power_produced: f64,
}

/// 汇总物理发电站的岗位增量，并只注入一次全基建共享基础效率。
pub fn aggregate_power_efficiency(increments: impl IntoIterator<Item = Efficiency>) -> Efficiency {
    try_aggregate_power_efficiency(increments).expect("power efficiency aggregation overflow")
}

pub fn try_aggregate_power_efficiency(
    increments: impl IntoIterator<Item = Efficiency>,
) -> Result<Efficiency> {
    let mut total_millis: i128 = 0;
    for increment in increments {
        total_millis += i128::from(increment.millis());
    }
    Efficiency::try_from_millis(i128::from(Efficiency::ONE.millis()) + total_millis)
}

/// 逐发电站求值，将各站 `StateWrite` 产出的虚拟发电站等资源写回 `layout.global`。
pub fn apply_power_to_layout(
    layout: &mut LayoutContext,
    rooms: &[(RoomId, PowerOperator)],
    table: &SkillTable,
    mood: f64,
    shift_hours: f64,
    workforce: &WorkforceIndex,
    instances: &OperatorInstances,
) -> Result<Vec<PowerResult>> {
    let mut results = Vec::with_capacity(rooms.len());
    for (room_id, operator) in rooms {
        let (other_power_has_platform, other_platform_in_power, other_laterano_in_power) =
            workforce.power_room_flags(room_id, &operator.name, Some(instances));
        let flags = PowerRoomFlags {
            other_power_has_platform,
            other_platform_in_power,
            other_laterano_in_power,
            drone_cap: layout.drone_cap,
        };
        let result = solve_power_with_layout_and_flags(
            operator,
            operator.work_mood.unwrap_or(mood),
            shift_hours,
            layout,
            flags,
            table,
        )?;
        if result.virtual_power_produced > 0.0 {
            layout.global.add(
                GlobalResourceKey::VirtualPower,
                result.virtual_power_produced,
            );
        }
        results.push(result);
    }
    Ok(results)
}

pub fn solve_power(input: &PowerRoomInput, table: &SkillTable) -> Result<PowerResult> {
    solve_power_with_layout_and_flags(
        &input.operator,
        input.mood,
        input.shift_hours,
        &input.layout,
        PowerRoomFlags::from_layout(&input.layout),
        table,
    )
}

pub(crate) fn solve_power_with_layout_and_flags(
    operator: &PowerOperator,
    mood: f64,
    shift_hours: f64,
    layout: &LayoutContext,
    flags: PowerRoomFlags,
    table: &SkillTable,
) -> Result<PowerResult> {
    let mut ctx = PowerContext::from_layout_and_flags(operator, mood, shift_hours, layout, flags);
    let before_vp = ctx
        .state_pool
        .get(&GlobalResourceKey::VirtualPower)
        .copied()
        .unwrap_or(0.0);
    apply_power_phases(&mut ctx, table);

    let ramp = charge_ramp_from_buffs(&ctx.operator.buff_ids, ctx.shift_hours);
    let base = ctx.operator.charge_speed_pct;
    let after_vp = ctx
        .state_pool
        .get(&GlobalResourceKey::VirtualPower)
        .copied()
        .unwrap_or(0.0);

    let zero_mood_work = operator.work_mood.unwrap_or(mood) <= 0.0;
    let base_efficiency = if zero_mood_work {
        Efficiency::ZERO
    } else {
        Efficiency::try_from_percent_points(5.0)?
    };
    let skill_efficiency = if zero_mood_work {
        Efficiency::ZERO
    } else {
        Efficiency::try_from_percent_points(base)?
    };
    let ramp_efficiency = if zero_mood_work {
        Efficiency::ZERO
    } else {
        Efficiency::try_from_percent_points(ramp)?
    };
    let final_efficiency = base_efficiency
        .try_add(skill_efficiency)?
        .try_add(ramp_efficiency)?;
    Ok(PowerResult {
        base_efficiency,
        skill_efficiency,
        ramp_efficiency,
        final_efficiency,
        mood_drain_delta: ctx.operator.mood_drain_delta,
        virtual_power_produced: (after_vp - before_vp).max(0.0),
    })
}

/// 空构·技术交流：首小时 `initial`，此后每小时 +`per_hour`，上限 `cap`。
pub fn charge_ramp_from_buffs(buff_ids: &[String], shift_hours: f64) -> f64 {
    if buff_ids.iter().any(|b| b == ADDITION_BETA) {
        eff_ramp_at_shift_hours(
            EffRampStyle::FirstHourThenHourly,
            15.0,
            1.0,
            20.0,
            shift_hours,
        )
    } else if buff_ids.iter().any(|b| b == ADDITION_ALPHA) {
        eff_ramp_at_shift_hours(
            EffRampStyle::FirstHourThenHourly,
            10.0,
            1.0,
            15.0,
            shift_hours,
        )
    } else {
        0.0
    }
}
