use crate::control::{
    apply_control_to_layout, apply_control_to_layout_with_trace, ControlOperator,
    ControlSettlementTrace,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use crate::error::Result;
use crate::global_resource::GlobalResourceKey;
use crate::instances::OperatorInstances;
use crate::layout::assignment::{AssignedOperator, BaseAssignment};
use crate::layout::blueprint::{BaseBlueprint, FacilityKind, RoomId, RoomProduct};
use crate::layout::context::{LayoutContext, DEFAULT_DORM_OCCUPANT_COUNT};
use crate::layout::deferred_support::{project_optimistic_support_layout, OptimisticSupports};
use crate::layout::workforce::WorkforceIndex;
use crate::manufacture::input::ManuOperator;
use crate::operbox::OperBox;
use crate::pool::compile_operator_atoms;
use crate::power::{apply_power_to_layout, PowerOperator};
use crate::skill_table::SkillTable;
use crate::tier::PromotionTier;
use crate::trade::input::{TradeOperator, TradeOrderKind};
use crate::types::{AtomScope, CompiledAtom, RecipeKind, Selector};

#[derive(Debug, Clone)]
pub struct ResolvedTradeRoom {
    pub id: RoomId,
    pub level: u8,
    pub order: TradeOrderKind,
    pub operators: Vec<TradeOperator>,
    pub layout: LayoutContext,
}

#[derive(Debug, Clone)]
pub struct ResolvedManuRoom {
    pub id: RoomId,
    pub level: u8,
    pub recipe: RecipeKind,
    pub operators: Vec<ManuOperator>,
    pub layout: LayoutContext,
}

#[derive(Debug, Clone)]
pub struct ResolvedPowerRoom {
    pub id: RoomId,
    pub operator: PowerOperator,
    pub layout: LayoutContext,
}

#[derive(Debug, Clone)]
pub struct ResolvedSupportRoom {
    pub id: RoomId,
    pub result: Option<crate::support_facility::SupportRoomResult>,
    pub autofill: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedBase {
    pub blueprint: BaseBlueprint,
    pub assignment: BaseAssignment,
    pub layout: LayoutContext,
    pub trade_rooms: Vec<ResolvedTradeRoom>,
    pub manu_rooms: Vec<ResolvedManuRoom>,
    pub power_rooms: Vec<ResolvedPowerRoom>,
    pub office_rooms: Vec<ResolvedSupportRoom>,
    pub meeting_rooms: Vec<ResolvedSupportRoom>,
}

struct ResolvedBaseCore {
    workforce: WorkforceIndex,
    layout: LayoutContext,
    trace: ResolveTrace,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ResolveTrace {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlSettlementTrace>,
}

impl ResolvedBase {
    pub fn gold_manu_line_count(&self) -> u32 {
        self.manu_rooms
            .iter()
            .filter(|r| r.recipe == RecipeKind::Gold)
            .count() as u32
    }

    pub fn layout_snapshot(&self) -> LayoutContext {
        crate::profile::record_resolve_construction(0, 1, 0, 0, 0);
        self.layout.clone()
    }
}

pub fn resolve_base(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    mood: f64,
) -> Result<ResolvedBase> {
    let started = Instant::now();
    let _resolve_perf = crate::profile::begin_resolve_perf();
    let result = resolve_base_inner(blueprint, assignment, instances, table, mood, false)
        .map(|resolved| resolved.0);
    crate::profile::record_resolve(started.elapsed());
    result
}

pub fn resolve_base_with_trace(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    mood: f64,
) -> Result<(ResolvedBase, ResolveTrace)> {
    let started = Instant::now();
    let _resolve_perf = crate::profile::begin_resolve_perf();
    let result = resolve_base_inner(blueprint, assignment, instances, table, mood, true);
    crate::profile::record_resolve(started.elapsed());
    result
}

/// 蓝图的静态场景输入；实际成员统计在后续结算时填入。
pub(super) fn layout_from_blueprint(blueprint: &BaseBlueprint) -> LayoutContext {
    LayoutContext {
        meeting_max_level: blueprint.meeting_max_level(),
        training_room_level: blueprint.training_room_max_level(),
        dorm_level_sum: blueprint.dorm_level_sum(),
        facility_level_sum_excl_meeting: blueprint.facility_level_sum_excl_meeting(),
        manu_recipe_kinds: blueprint.manu_recipe_kinds(),
        elite_facility_count: blueprint.scenario.elite_facility_count.unwrap_or(0),
        sui_facility_count: blueprint.scenario.sui_facility_count.unwrap_or(0),
        dorm_occupant_count: effective_dorm_occupants(blueprint, &BaseAssignment::default()),
        trade_station_count: blueprint.count_facility(FacilityKind::TradePost),
        power_station_count: blueprint.count_facility(FacilityKind::PowerPlant),
        manufacture_station_count: blueprint.count_facility(FacilityKind::Factory),
        office_room_count: blueprint.count_facility(FacilityKind::Office),
        meeting_room_count: blueprint.count_facility(FacilityKind::MeetingRoom),
        global: blueprint.initial_global_pool(),
        drone_cap: blueprint.drone_cap,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_base_core(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    mood: f64,
    trace_enabled: bool,
    stop_before_control: bool,
    optimistic: Option<OptimisticSupports<'_>>,
) -> Result<ResolvedBaseCore> {
    blueprint.validate()?;
    let mut trace = ResolveTrace::default();

    let phase_started = Instant::now();
    let mut workforce = WorkforceIndex::build(blueprint, assignment, instances);
    crate::profile::record_resolve_phase(
        crate::profile::ResolvePhase::Workforce,
        phase_started.elapsed(),
    );

    let phase_started = Instant::now();
    let mut layout = layout_from_blueprint(blueprint);
    layout.auto_rotation = assignment.auto_rotation;
    layout.work_hours = assignment.work_hours;
    layout.gold_manu_line_count = blueprint.gold_manu_line_count();
    if assignment.auto_rotation {
        // 自动轮换只保留纯物理建筑静态字段与中枢无条件 flat 效率注入，
        // 全部跨设施人员/标签/资源池统计清零；仅保留 control_operators 供制造心情时间积分自洽。
        layout.global = crate::global_resource::GlobalResourcePool::default();
        layout.elite_facility_count = 0;
        layout.sui_facility_count = 0;
        layout.sui_non_dorm_operator_count = 0;
        layout.dorm_occupant_count = 0;
        layout.rhine_life_in_base = 0;
        layout.durin_in_base = 0;
        layout.platform_count_in_power = 0;
        layout.control_operators = workforce.control_operators.clone();
        crate::profile::record_resolve_phase(
            crate::profile::ResolvePhase::Layout,
            phase_started.elapsed(),
        );

        if !stop_before_control {
            if let (Some(instances), Some(table)) = (instances, table) {
                let mechanics_started = Instant::now();
                let control_ops: Vec<ControlOperator> = assignment
                    .control_operators()
                    .iter()
                    .map(|op| to_control_operator(instances, op))
                    .collect();
                if !control_ops.is_empty() {
                    if trace_enabled {
                        let (_, control_trace) = apply_control_to_layout_with_trace(
                            &mut layout,
                            &control_ops,
                            table,
                            mood,
                        );
                        trace.control = Some(control_trace);
                    } else {
                        apply_control_to_layout(&mut layout, &control_ops, table, mood);
                    }
                }
                crate::profile::record_resolve_phase(
                    crate::profile::ResolvePhase::Mechanics,
                    mechanics_started.elapsed(),
                );
            }
        }
        return Ok(ResolvedBaseCore {
            workforce,
            layout,
            trace,
        });
    }
    layout.elite_facility_count =
        effective_elite_facility_count(blueprint, assignment, &workforce, instances);
    if assignment.has_room_staffing() || assignment.training_assist.is_some() {
        layout.sui_facility_count = workforce.sui_facility_count;
        layout.sui_non_dorm_operator_count = workforce.sui_non_dorm_operator_count;
    }
    if assignment.has_room_staffing() {
        let ulpianus = crate::layout::deferred_support::ULPIANUS_NAME;
        let rhine_members = workforce.base_tagged_members.get(crate::layout::TAG_RHINE);
        workforce.effective_base_presence.retain(|name| {
            if name == ulpianus {
                return assignment.is_in_normal_base(blueprint, ulpianus);
            }
            rhine_members.is_some_and(|members| members.contains(name))
                || !instances.is_some_and(|instances| {
                    [
                        crate::tier::PromotionTier::Tier0,
                        crate::tier::PromotionTier::TierUp,
                    ]
                    .into_iter()
                    .any(|tier| {
                        instances.get(name, tier).is_some_and(|inst| {
                            inst.tags.iter().any(|tag| tag == crate::layout::TAG_RHINE)
                        })
                    })
                })
        });
        workforce.rhine_life_in_base =
            rhine_members.map_or(0, |members| members.len().min(6) as u8);
    }
    let mut active_global_buffs = HashSet::new();
    if let (Some(input), Some(instances), Some(table)) = (&optimistic, instances, table) {
        project_optimistic_support_layout(
            blueprint,
            assignment,
            instances,
            table,
            input,
            &mut workforce,
            &mut layout,
            &mut active_global_buffs,
        );
    }
    workforce.apply_to_layout(&mut layout);
    if let Some(instances) = instances {
        workforce.apply_cross_facility_stats(&mut layout, blueprint, Some(instances));
    }
    crate::profile::record_resolve_phase(
        crate::profile::ResolvePhase::Layout,
        phase_started.elapsed(),
    );

    if let (Some(instances), Some(table)) = (instances, table) {
        let mechanics_started = Instant::now();
        let power_ops: Vec<(RoomId, PowerOperator)> = workforce
            .power_stations
            .iter()
            .map(|entry| {
                Ok((
                    entry.room_id.clone(),
                    to_power_operator(Some(instances), &entry.operator)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        apply_power_to_layout(
            &mut layout,
            &power_ops,
            table,
            mood,
            assignment.work_hours.unwrap_or(24.0),
            &workforce,
            instances,
        )?;
        crate::profile::record_resolve_phase(
            crate::profile::ResolvePhase::Mechanics,
            mechanics_started.elapsed(),
        );

        // 琴柳的中枢条件读取办公室当前联络速度。办公室的实际技能值必须在
        // 中枢结算前可见，避免把后续办公室成员错误地当成不存在。
        let support_started = Instant::now();
        let control_ops: Vec<ControlOperator> = assignment
            .control_operators()
            .iter()
            .map(|op| to_control_operator(instances, op))
            .collect();
        let office_projection;
        let office_input = if !control_ops.is_empty()
            && assignment
                .rooms_of_kind(blueprint, FacilityKind::Office)
                .any(|r| !r.operators.is_empty())
        {
            office_projection =
                crate::control::project_office_inputs(&layout, &control_ops, mood, table);
            &office_projection
        } else {
            &layout
        };
        layout.office_hire_spd_pct =
            support_office_hire_speed(blueprint, assignment, office_input, mood)?;
        crate::profile::record_resolve_phase(
            crate::profile::ResolvePhase::Support,
            support_started.elapsed(),
        );
        let mechanics_started = Instant::now();
        if stop_before_control && optimistic.is_none() {
            return Ok(ResolvedBaseCore {
                workforce,
                layout,
                trace,
            });
        }
        if !stop_before_control && !control_ops.is_empty() {
            if trace_enabled {
                let (_, control_trace) =
                    apply_control_to_layout_with_trace(&mut layout, &control_ops, table, mood);
                trace.control = Some(control_trace);
            } else {
                apply_control_to_layout(&mut layout, &control_ops, table, mood);
            }
            layout.control_buffs = control_ops
                .iter()
                .flat_map(|op| {
                    op.buff_ids
                        .iter()
                        .map(move |buff_id| (op.name.clone(), buff_id.clone()))
                })
                .collect();
        }

        if !stop_before_control {
            crate::office::apply_office_to_layout(
                &mut layout,
                blueprint,
                assignment,
                instances,
                table,
                mood,
            );
        }
        crate::profile::record_resolve_phase(
            crate::profile::ResolvePhase::Mechanics,
            mechanics_started.elapsed(),
        );
    }

    // 跨设施编排层 — 执行 scope=Global 的 atom（在 control/power/office 之后）
    if let (Some(instances), Some(table)) = (instances, table) {
        let phase_started = Instant::now();
        let global_atoms = crate::cross_facility::collect_global_atoms(
            blueprint, assignment, instances, table, &layout,
        );
        if !global_atoms.is_empty() {
            active_global_buffs.extend(
                global_atoms
                    .iter()
                    .map(|entry| (entry.owner_name.clone(), entry.buff_id.clone())),
            );
            let snapshot = crate::cross_facility::orchestrate_global_atoms(
                &global_atoms,
                &layout,
                layout.global.clone(),
            );
            layout.global = snapshot.global;
        }
        crate::profile::record_resolve_phase(
            crate::profile::ResolvePhase::CrossFacility,
            phase_started.elapsed(),
        );
    }

    if let Some(instances) = instances {
        collect_active_converter_buffs(blueprint, assignment, instances, &mut active_global_buffs);
    }

    layout.global.run_conversions(&active_global_buffs);

    if let Some(instances) = instances {
        for room in blueprint.rooms_of(FacilityKind::TradePost) {
            for operator in assignment.operators_in(&room.id) {
                let buffs = instances.resolve_trade_buff_ids(&operator.name, operator.tier());
                let amount = crate::trade::gold_flow::virtual_line_yield(
                    &buffs,
                    layout.gold_manu_line_count,
                    layout.durin_virtual_lines(),
                );
                if amount > 0 {
                    layout.trade_gold_line_sources.push((
                        operator.name.clone(),
                        amount,
                        buffs.iter().any(|id| id == "trade_ord_line_durin[010]"),
                    ));
                    layout
                        .global
                        .add(GlobalResourceKey::VirtualGoldLines, amount as f64);
                }
            }
        }
    }

    Ok(ResolvedBaseCore {
        workforce,
        layout,
        trace,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_base_inner(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    mood: f64,
    trace_enabled: bool,
) -> Result<(ResolvedBase, ResolveTrace)> {
    let core = resolve_base_core(
        blueprint,
        assignment,
        instances,
        table,
        mood,
        trace_enabled,
        false,
        None,
    )?;
    let ResolvedBaseCore {
        workforce,
        layout,
        trace,
    } = core;
    let blueprint = blueprint.clone();
    let assignment = assignment.clone();
    let support_started = Instant::now();
    let (office_rooms, meeting_rooms) =
        build_support_rooms(&blueprint, &assignment, &layout, mood)?;
    crate::profile::record_resolve_phase(
        crate::profile::ResolvePhase::Support,
        support_started.elapsed(),
    );

    let materialize_started = Instant::now();
    let trade_rooms = build_trade_rooms(&blueprint, &assignment, instances, table, &layout);
    let manu_rooms = build_manu_rooms(&blueprint, &assignment, instances, table, &layout);
    let power_rooms = build_power_rooms(&workforce, instances, &layout);
    crate::profile::record_resolve_phase(
        crate::profile::ResolvePhase::RoomMaterialize,
        materialize_started.elapsed(),
    );
    crate::profile::record_resolve_construction(0, 0, 1, 1, 0);

    Ok((
        ResolvedBase {
            blueprint,
            assignment,
            layout,
            trade_rooms,
            manu_rooms,
            power_rooms,
            office_rooms,
            meeting_rooms,
        },
        trace,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_layout_snapshot(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    mood: f64,
) -> Result<LayoutContext> {
    resolve_layout_snapshot_inner(blueprint, assignment, instances, table, mood, None)
}

fn resolve_layout_snapshot_inner(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    mood: f64,
    optimistic: Option<OptimisticSupports<'_>>,
) -> Result<LayoutContext> {
    let started = Instant::now();
    let _resolve_perf = crate::profile::begin_resolve_perf();
    let result = resolve_base_core(
        blueprint, assignment, instances, table, mood, false, false, optimistic,
    )
    .and_then(|core| {
        validate_support_room_constraints(
            blueprint,
            assignment,
            core.layout.work_hours,
            instances.is_none() || table.is_none(),
        )?;
        Ok(core.layout)
    });
    crate::profile::record_resolve(started.elapsed());
    result
}

#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn resolve_layout_snapshot_with_optimistic_supports(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    support_combinations_enable: bool,
    auto_rotation: bool,
    excluded_supply: &HashSet<String>,
    assume_four_durin: bool,
    project_rosemary_for_trade: bool,
) -> Result<LayoutContext> {
    if auto_rotation {
        return resolve_layout_snapshot(blueprint, assignment, Some(instances), Some(table), mood);
    }
    resolve_layout_snapshot_inner(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        mood,
        Some(OptimisticSupports {
            operbox,
            support_combinations_enable,
            excluded_supply,
            assume_four_durin,
            perception_only: false,
            project_rosemary_for_trade,
        }),
    )
}

pub(super) fn resolve_perception_gate_snapshot(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    excluded_supply: &HashSet<String>,
) -> Result<LayoutContext> {
    resolve_layout_snapshot_inner(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        mood,
        Some(OptimisticSupports {
            operbox,
            support_combinations_enable: false,
            excluded_supply,
            assume_four_durin: false,
            perception_only: true,
            project_rosemary_for_trade: false,
        }),
    )
}

fn validate_support_room_constraints(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    work_hours: Option<f64>,
    validate_office: bool,
) -> Result<()> {
    use crate::support_facility::SupportFacility;

    crate::support_facility::ensure_default_registry_loaded()?;
    let elapsed_hours = work_hours.unwrap_or(24.0);
    if validate_office {
        for room in blueprint
            .rooms
            .iter()
            .filter(|room| room.kind == FacilityKind::Office)
        {
            validate_support_room(
                assignment.operators_in(&room.id),
                room.operator_capacity(),
                SupportFacility::Office,
                elapsed_hours,
            )?;
        }
    }
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::MeetingRoom)
    {
        validate_support_room(
            assignment.operators_in(&room.id),
            room.operator_capacity(),
            SupportFacility::Meeting,
            elapsed_hours,
        )?;
    }
    Ok(())
}

fn validate_support_room(
    operators: &[AssignedOperator],
    capacity: usize,
    facility: crate::support_facility::SupportFacility,
    elapsed_hours: f64,
) -> Result<()> {
    if operators.is_empty() {
        return Ok(());
    }
    if operators.len() > capacity {
        return Err(crate::error::Error::msg(format!(
            "{facility:?} capacity is {}, got {} operators",
            capacity,
            operators.len()
        )));
    }
    for (idx, operator) in operators.iter().enumerate() {
        if operators[..idx]
            .iter()
            .any(|prev| prev.name == operator.name)
        {
            return Err(crate::error::Error::msg(format!(
                "duplicate operator {} in support facility",
                operator.name
            )));
        }
    }
    if !elapsed_hours.is_finite() || elapsed_hours <= 0.0 {
        return Err(crate::error::Error::msg(
            "elapsed_hours must be finite and greater than zero",
        ));
    }
    Ok(())
}

/// The exact snapshot consumed by control settlement. A complete resolve is
/// not interchangeable with this phase: post-control office projections may
/// overwrite fields that the control conditions read.
pub(crate) fn resolve_control_input_layout(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
) -> Result<LayoutContext> {
    resolve_base_core(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        mood,
        false,
        true,
        None,
    )
    .map(|core| core.layout)
}

#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn resolve_control_input_layout_with_optimistic_supports(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    operbox: &OperBox,
    instances: &OperatorInstances,
    table: &SkillTable,
    mood: f64,
    support_combinations_enable: bool,
    auto_rotation: bool,
    excluded_supply: &HashSet<String>,
    assume_four_durin: bool,
) -> Result<LayoutContext> {
    if auto_rotation {
        return resolve_control_input_layout(blueprint, assignment, instances, table, mood);
    }
    resolve_base_core(
        blueprint,
        assignment,
        Some(instances),
        Some(table),
        mood,
        false,
        true,
        Some(OptimisticSupports {
            operbox,
            support_combinations_enable,
            excluded_supply,
            assume_four_durin,
            perception_only: false,
            project_rosemary_for_trade: false,
        }),
    )
    .map(|core| core.layout)
}

fn support_office_hire_speed(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    layout: &LayoutContext,
    mood: f64,
) -> Result<f64> {
    use crate::support_facility::{SupportFacility, SupportRegistry, SupportRoomView};

    let has_non_empty_office = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
        .any(|room| !assignment.operators_in(&room.id).is_empty());
    if !has_non_empty_office {
        return Ok(0.0);
    }

    let registry = SupportRegistry::load_default_shared()?;
    let extra_recruit_slots = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let mut best: f64 = 0.0;
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
    {
        let operators = support_operators(assignment.operators_in(&room.id), mood);
        if operators.is_empty() {
            continue;
        }
        let result = crate::office::evaluate_office_view(
            &SupportRoomView {
                facility: SupportFacility::Office,
                operators: &operators,
                capacity: room.operator_capacity(),
                extra_recruit_slots,
                elapsed_hours: layout.work_hours.unwrap_or(24.0),
                external_speed_bonus_pct: 0.0,
                layout,
            },
            &registry,
        )?;
        best = best.max(result.skill_speed_bonus_pct);
    }
    Ok(best)
}

fn build_support_rooms(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    layout: &LayoutContext,
    mood: f64,
) -> Result<(Vec<ResolvedSupportRoom>, Vec<ResolvedSupportRoom>)> {
    use crate::support_facility::{SupportFacility, SupportRegistry, SupportRoomView};

    let registry = SupportRegistry::load_default_shared()?;
    let extra_recruit_slots = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
        .map(|room| room.level.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let mut office_rooms = Vec::new();
    let mut meeting_inject = layout.control_meeting_speed_pct;
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Office)
    {
        let operators = support_operators(assignment.operators_in(&room.id), mood);
        if operators.is_empty() {
            office_rooms.push(ResolvedSupportRoom {
                id: room.id.clone(),
                result: None,
                autofill: true,
            });
            continue;
        }
        let result = crate::office::evaluate_office_view(
            &SupportRoomView {
                facility: SupportFacility::Office,
                operators: &operators,
                capacity: room.operator_capacity(),
                extra_recruit_slots,
                elapsed_hours: layout.work_hours.unwrap_or(24.0),
                external_speed_bonus_pct: layout.control_office_hire_spd_pct,
                layout,
            },
            &registry,
        )?;
        if !layout.auto_rotation {
            meeting_inject = meeting_inject.max(result.meeting_speed_inject_pct);
        }
        office_rooms.push(ResolvedSupportRoom {
            id: room.id.clone(),
            result: Some(result),
            autofill: false,
        });
    }

    let mut meeting_rooms = Vec::new();
    for room in blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::MeetingRoom)
    {
        let operators = support_operators(assignment.operators_in(&room.id), mood);
        if operators.is_empty() {
            meeting_rooms.push(ResolvedSupportRoom {
                id: room.id.clone(),
                result: None,
                autofill: true,
            });
            continue;
        }
        let result = crate::meeting::evaluate_meeting_view(
            &SupportRoomView {
                facility: SupportFacility::Meeting,
                operators: &operators,
                capacity: room.operator_capacity(),
                extra_recruit_slots,
                elapsed_hours: layout.work_hours.unwrap_or(24.0),
                external_speed_bonus_pct: meeting_inject,
                layout,
            },
            &registry,
        )?;
        meeting_rooms.push(ResolvedSupportRoom {
            id: room.id.clone(),
            result: Some(result),
            autofill: false,
        });
    }
    Ok((office_rooms, meeting_rooms))
}

fn support_operators(
    operators: &[AssignedOperator],
    mood: f64,
) -> Vec<crate::support_facility::SupportOperator> {
    operators
        .iter()
        .map(|operator| crate::support_facility::SupportOperator {
            name: operator.name.clone(),
            elite: operator.elite,
            rarity: operator.rarity,
            level: operator.level,
            mood: f64::from(operator.work_mood.unwrap_or(mood.max(0.0) as u8)),
        })
        .collect()
}

pub fn resolve_search_baseline_layout() -> Result<LayoutContext> {
    let blueprint = BaseBlueprint::template_243_use_this()?;
    let assignment = BaseAssignment::default();
    resolve_layout_snapshot(&blueprint, &assignment, None, None, 24.0)
}

/// 怪猎联动搜索/评估基准：243c 物理布局 + 中枢怪猎双人 → 木天蓼 12。
pub fn snhunt_default_assignment() -> BaseAssignment {
    snhunt_control_assignment(0)
}

/// `elite`：0 = 精0 木天蓼链；2 = 精2 追加全贸易 +7% / 全制造 +2%（需双人同中枢）。
pub fn snhunt_control_assignment(elite: u8) -> BaseAssignment {
    let mut assignment = BaseAssignment::default();
    assignment.set_room(
        "control",
        vec![
            AssignedOperator::new("火龙S黑角", elite),
            AssignedOperator::new("麒麟R夜刀", elite),
        ],
    );
    assignment
}

pub fn resolve_snhunt_elite2_baseline_layout() -> Result<LayoutContext> {
    let blueprint = BaseBlueprint::template_snhunt()?;
    let assignment = snhunt_control_assignment(2);
    let instances = OperatorInstances::load(&crate::instances::default_instances_path()?)?;
    let table = SkillTable::load(&crate::skill_table::default_skill_table_path()?)?;
    resolve_layout_snapshot(
        &blueprint,
        &assignment,
        Some(&instances),
        Some(&table),
        24.0,
    )
}

pub fn resolve_snhunt_baseline_layout() -> Result<LayoutContext> {
    let blueprint = BaseBlueprint::template_snhunt()?;
    let assignment = snhunt_default_assignment();
    let instances = OperatorInstances::load(&crate::instances::default_instances_path()?)?;
    let table = SkillTable::load(&crate::skill_table::default_skill_table_path()?)?;
    resolve_layout_snapshot(
        &blueprint,
        &assignment,
        Some(&instances),
        Some(&table),
        24.0,
    )
}

pub fn resolve_automation_group_1_layout(
    instances: &OperatorInstances,
    table: &SkillTable,
) -> Result<LayoutContext> {
    let blueprint = BaseBlueprint::template_252_auto1()?;
    let mut assignment = BaseAssignment::default();
    assignment.set_power_operator("power_1", AssignedOperator::new("Lancet-2", 0));
    assignment.set_room("control", vec![AssignedOperator::new("森蚺", 2)]);
    resolve_layout_snapshot(&blueprint, &assignment, Some(instances), Some(table), 24.0)
}

fn effective_elite_facility_count(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    workforce: &WorkforceIndex,
    instances: Option<&OperatorInstances>,
) -> u8 {
    if assignment.has_room_staffing() {
        return workforce.elite_facility_count(blueprint, instances);
    }
    blueprint.scenario.elite_facility_count.unwrap_or(0)
}

fn effective_dorm_occupants(blueprint: &BaseBlueprint, _assignment: &BaseAssignment) -> u8 {
    // 宿舍 producer 上岗 ≠ 全基建休息人数；黑键/迷迭香/乌有链按蓝图规划人数（默认 20）。
    blueprint
        .scenario
        .dorm_occupant_count
        .unwrap_or(DEFAULT_DORM_OCCUPANT_COUNT)
}

/// 通用扣回：对本房干员中 scope=Global 的 StateProduce atom 做扣回。
/// 编排层已统一执行这些 atom 并将结果写入 `layout.global`。
/// Per-room 求解时相同 atom 会再次执行，故须扣回编排层已计数的分量。
pub(crate) fn deduct_room_global_atoms<I>(
    room_global: &mut crate::global_resource::GlobalResourcePool,
    compiled_atoms_iter: I,
    layout: &LayoutContext,
) where
    I: IntoIterator,
    I::Item: AsRef<[CompiledAtom]>,
{
    if layout.auto_rotation {
        return;
    }
    for atoms in compiled_atoms_iter {
        for ca in atoms.as_ref() {
            if ca.atom.scope != AtomScope::Global {
                continue;
            }
            if let crate::types::Action::StateProduce { key, .. } = &ca.atom.action {
                let contribution = scope_global_contribution(&ca.atom, layout);
                if let Some(gk) = crate::global_resource::GlobalResourceKey::parse(key.as_str()) {
                    room_global.add(gk, -contribution);
                }
            }
        }
    }
}

/// 计算 scope=Global 的 StateProduce atom 在跨设施编排层的贡献值。
/// cross_facility/interpreter.rs 的 resolve_selector_value 使用相同的 Selector 求值逻辑。
fn scope_global_contribution(atom: &crate::types::EffectAtom, layout: &LayoutContext) -> f64 {
    let Some(sel) = &atom.selector else {
        return 1.0
            * match &atom.action {
                crate::types::Action::StateProduce { amount, .. } => *amount,
                _ => 0.0,
            };
    };
    let scale = match sel {
        Selector::DormOccupantCount => f64::from(layout.dorm_occupant_count),
        Selector::FacilityLevel => 0.0,
        Selector::FacilityLevelMinusOne => 0.0,
        _ => 0.0,
    };
    match &atom.action {
        crate::types::Action::StateProduce { amount, .. } => scale * amount,
        _ => 0.0,
    }
}

/// 贸易房：扣回 scope=Global atom（编排层已产出）。
fn room_layout_for_trade(layout: &LayoutContext, operators: &[TradeOperator]) -> LayoutContext {
    crate::profile::record_resolve_construction(0, 1, 0, 0, 1);
    let mut room_layout = layout.clone();
    if layout.auto_rotation {
        return room_layout;
    }
    deduct_room_global_atoms(
        &mut room_layout.global,
        operators.iter().map(|op| &op.compiled_atoms),
        layout,
    );
    room_layout
}

/// 制造房：扣回 scope=Global atom（编排层已产出）。
fn room_layout_for_manu(
    layout: &LayoutContext,
    operators: &[crate::manufacture::ManuOperator],
    table: Option<&SkillTable>,
) -> LayoutContext {
    crate::profile::record_resolve_construction(0, 1, 0, 0, 1);
    let mut room_layout = layout.clone();
    if layout.auto_rotation {
        return room_layout;
    }
    for op in operators {
        if let Some(atoms) = op.compiled_atoms.as_deref() {
            deduct_room_global_atoms(&mut room_layout.global, std::iter::once(atoms), layout);
        } else if let Some(table) = table {
            let atoms = compile_operator_atoms(&op.buff_ids, table);
            deduct_room_global_atoms(&mut room_layout.global, std::iter::once(&atoms), layout);
        }
    }
    room_layout
}

/// Materialize trade inputs from the snapshot of this exact assignment.
/// Callers must not change membership, order, or context between resolve and projection.
pub(super) fn build_trade_rooms(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    layout: &LayoutContext,
) -> Vec<ResolvedTradeRoom> {
    blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == FacilityKind::TradePost)
        .filter_map(|room| {
            let RoomProduct::Trade { order } = room.product.as_ref()? else {
                return None;
            };
            let operators: Vec<TradeOperator> = assignment
                .operators_in(&room.id)
                .iter()
                .filter_map(|op| to_trade_operator(instances, table, layout, op).ok())
                .collect();
            Some(ResolvedTradeRoom {
                id: room.id.clone(),
                level: room.level,
                order: *order,
                layout: room_layout_for_trade(layout, &operators),
                operators,
            })
        })
        .collect()
}

fn build_manu_rooms(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    layout: &LayoutContext,
) -> Vec<ResolvedManuRoom> {
    blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == FacilityKind::Factory)
        .filter_map(|room| {
            let RoomProduct::Factory { recipe } = room.product.as_ref()? else {
                return None;
            };
            let operators: Vec<ManuOperator> = assignment
                .operators_in(&room.id)
                .iter()
                .filter_map(|op| to_manu_operator(instances, table, op).ok())
                .collect();
            Some(ResolvedManuRoom {
                id: room.id.clone(),
                level: room.level,
                recipe: *recipe,
                layout: room_layout_for_manu(layout, &operators, table),
                operators,
            })
        })
        .collect()
}

fn build_power_rooms(
    workforce: &WorkforceIndex,
    instances: Option<&OperatorInstances>,
    layout: &LayoutContext,
) -> Vec<ResolvedPowerRoom> {
    workforce
        .power_stations
        .iter()
        .filter_map(|entry| {
            let op = to_power_operator(instances, &entry.operator).ok()?;
            let room_layout = workforce.layout_for_power_room(
                layout,
                &entry.room_id,
                &entry.operator.name,
                instances,
            );
            Some(ResolvedPowerRoom {
                id: entry.room_id.clone(),
                operator: op,
                layout: room_layout,
            })
        })
        .collect()
}

fn to_trade_operator(
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    _layout: &LayoutContext,
    op: &AssignedOperator,
) -> Result<TradeOperator> {
    let tier = op.tier();
    let buff_ids = resolve_buff_ids(instances, op, "trade")?;
    let compiled_atoms = table
        .map(|t| compile_operator_atoms(&buff_ids, t))
        .unwrap_or_else(|| Arc::from([]));
    Ok(TradeOperator {
        name: op.name.clone(),
        elite: op.elite,
        buff_ids,
        tags: instance_tags(instances, &op.name, tier),
        compiled_atoms,
    })
}

fn to_manu_operator(
    instances: Option<&OperatorInstances>,
    table: Option<&SkillTable>,
    op: &AssignedOperator,
) -> Result<ManuOperator> {
    let tier = op.tier();
    let buff_ids = resolve_buff_ids(instances, op, "manufacture")?;
    let tags = instance_tags(instances, &op.name, tier);
    Ok(ManuOperator {
        compiled_atoms: table.map(|table| table.compile_manufacture_atoms(&buff_ids)),
        name: op.name.clone(),
        elite: op.elite,
        buff_ids,
        tags,
    })
}

fn to_power_operator(
    instances: Option<&OperatorInstances>,
    op: &AssignedOperator,
) -> Result<PowerOperator> {
    let buff_ids = resolve_buff_ids(instances, op, "power")?;
    let mut power = PowerOperator::new(op.name.clone(), op.elite, buff_ids);
    power.tags = instance_tags(instances, &op.name, op.tier());
    power.work_mood = op.work_mood.map(f64::from);
    Ok(power)
}

pub(super) fn to_control_operator(
    instances: &OperatorInstances,
    op: &AssignedOperator,
) -> ControlOperator {
    let tier = op.tier();
    let buff_ids = instances.resolve_control_buff_ids(&op.name, tier);
    let tags = instances.tags_for(&op.name, tier);
    ControlOperator {
        name: op.name.clone(),
        elite: op.elite,
        buff_ids,
        tags,
    }
}

fn instance_tags(
    instances: Option<&OperatorInstances>,
    name: &str,
    tier: PromotionTier,
) -> Vec<String> {
    instances
        .map(|inst| inst.tags_for(name, tier))
        .unwrap_or_default()
}

fn collect_active_converter_buffs(
    blueprint: &BaseBlueprint,
    assignment: &BaseAssignment,
    instances: &OperatorInstances,
    active_global_buffs: &mut HashSet<(String, String)>,
) {
    for room in &blueprint.rooms {
        for op in assignment.operators_in(&room.id) {
            if matches!(room.kind, FacilityKind::Dormitory | FacilityKind::Office) && op.elite < 2 {
                continue;
            }
            for bid in resolve_assigned_facility_buff_ids(instances, op, room.kind) {
                if crate::global_resource::CONVERSIONS
                    .iter()
                    .any(|conv| conv.converter_buff_id == bid)
                {
                    active_global_buffs.insert((op.name.clone(), bid));
                }
            }
        }
    }
}

fn resolve_assigned_facility_buff_ids(
    instances: &OperatorInstances,
    op: &AssignedOperator,
    kind: FacilityKind,
) -> Vec<String> {
    let tier = op.tier();
    match kind {
        FacilityKind::TradePost => instances.resolve_trade_buff_ids(&op.name, tier),
        FacilityKind::Factory => instances.resolve_manufacture_buff_ids(&op.name, tier),
        FacilityKind::PowerPlant => instances.resolve_power_buff_ids(&op.name, tier),
        FacilityKind::ControlCenter => instances.resolve_control_buff_ids(&op.name, tier),
        FacilityKind::Dormitory => instances.resolve_dorm_buff_ids(&op.name, tier),
        FacilityKind::Office => instances.resolve_office_buff_ids(&op.name, tier),
        FacilityKind::MeetingRoom
        | FacilityKind::TrainingRoom
        | FacilityKind::Workshop
        | FacilityKind::Recycle => {
            let facility = match kind {
                FacilityKind::MeetingRoom => "meeting",
                FacilityKind::TrainingRoom => "training",
                FacilityKind::Workshop => "workshop",
                FacilityKind::Recycle => "recycle",
                _ => return Vec::new(),
            };
            let Some(binding) = instances
                .get(&op.name, tier)
                .and_then(|inst| inst.facilities.get(facility))
            else {
                return Vec::new();
            };
            let tier0 = (tier == PromotionTier::TierUp)
                .then(|| {
                    instances
                        .get(&op.name, PromotionTier::Tier0)
                        .and_then(|inst| inst.facilities.get(facility))
                })
                .flatten();
            crate::instances::resolve_buff_ids(tier, binding, tier0)
        }
    }
}

fn resolve_buff_ids(
    instances: Option<&OperatorInstances>,
    op: &AssignedOperator,
    facility: &str,
) -> Result<Vec<String>> {
    let Some(instances) = instances else {
        return Ok(Vec::new());
    };
    let tier = op.tier();
    let ids = match facility {
        "trade" => instances.resolve_trade_buff_ids(&op.name, tier),
        "manufacture" => instances.resolve_manufacture_buff_ids(&op.name, tier),
        "power" => instances.resolve_power_buff_ids(&op.name, tier),
        _ => Vec::new(),
    };
    Ok(ids)
}
