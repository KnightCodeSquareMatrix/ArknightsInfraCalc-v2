use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractBaseBlueprint, ContractBlueprintScenario, ContractFacilityKind,
    ContractFactoryProductSpec, ContractFactoryRecipeKind, ContractFactoryRoomProduct,
    ContractMaaDetailedOperator, ContractMaaDrones, ContractMaaFiammetta, ContractMaaGroup,
    ContractMaaOperatorEntry, ContractMaaPlan, ContractMaaRecycleSlot, ContractMaaRoomSlot,
    ContractMaaRooms, ContractMaaSchedule, ContractMaaTrainingSlot, ContractOperBoxEntry,
    ContractRoomBlueprint, ContractRoomProduct, ContractRotationMode, ContractScheduleDraft,
    ContractScheduleExportRoomInput, ContractScheduleExportShiftInput,
    ContractScheduleImportContext, ContractScheduleImportRoomBaseline,
    ContractScheduleImportShiftBaseline, ContractShiftSlotAssignment, ContractTradeOrderKind,
    ContractTradeProductSpec, ContractTradeRoomProduct, ManualScheduleMode, ScheduleExportRequest,
    ScheduleExportResponse, ScheduleExportSourceKind, ScheduleExternalFormat,
    ScheduleImportFormatHint, ScheduleImportRequest, ScheduleImportResponse, HTTP_CONTRACT_VERSION,
};
use crate::error::{Error, Result};
use crate::layout::{AssignedOperator, BaseAssignment, BaseBlueprint, FacilityKind, RoomProduct};
use crate::manual_eval::{
    find_shift_room, shift_blueprint_with_overrides, validate_training_assist_presence,
    MAX_SHIFT_DURATION_HOURS, MIN_SHIFT_DURATION_HOURS,
};
use crate::operbox::OperBox;
use crate::resolved_shift::{
    resolve_shift_occupancy, CanonicalDormLockTarget, DormLockSource, EffectiveDormBedLock,
    NormalizedDormLocks, ResolveShiftOptions, ResolvedDormRoom, ResolvedDormSlot, ResolvedShift,
    ResolvedWorkRoom,
};
use crate::runtime::SolverCoreData;
use crate::schedule::{DroneAction, TeamLabel, TeamRotationReport, TimedRotationProfile};
use crate::trade::input::TradeOrderKind;
use crate::types::RecipeKind;

mod preset;

#[derive(Debug, Clone)]
pub struct MaaExportOptions {
    pub title: String,
    pub description: Option<String>,
    /// 作者信息，写入导出 JSON 的 `author` 字段。
    pub author: Option<String>,
    /// 排班方案 ID（一图流格式），写入 `id` 字段。
    pub id: Option<u64>,
    /// 基建布局类型（如 243），写入 `buildingType` 字段。
    pub building_type: Option<u32>,
    /// 换班次数说明（如 `"3班"`），写入 `planTimes` 字段。
    pub plan_times: Option<String>,
}

impl MaaExportOptions {
    pub fn for_blueprint(blueprint: &BaseBlueprint) -> Self {
        let template = blueprint
            .template
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("custom");
        Self {
            title: format!("{template} 基建排班"),
            description: Some("由 ArknightsInfraCalc 生成；可导入 MAA 自定义基建换班。".into()),
            author: None,
            id: None,
            building_type: None,
            plan_times: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MaaSchedule {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(rename = "buildingType", skip_serializing_if = "Option::is_none")]
    pub building_type: Option<u32>,
    #[serde(rename = "planTimes", skip_serializing_if = "Option::is_none")]
    pub plan_times: Option<String>,
    pub plans: Vec<MaaPlan>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaaPlan {
    pub name: String,
    pub description: String,
    #[serde(rename = "Fiammetta")]
    pub fiammetta: MaaFiammetta,
    pub drones: MaaDrones,
    pub rooms: MaaRooms,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaaFiammetta {
    pub enable: bool,
    pub target: String,
    pub order: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaaDrones {
    pub enable: bool,
    pub room: &'static str,
    pub index: u8,
    pub order: &'static str,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MaaRooms {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trading: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manufacture: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub power: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dormitory: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub control: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meeting: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hire: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processing: Vec<MaaRoomSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recycle: Vec<MaaRecycleSlot>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaaRoomSlot {
    pub skip: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<&'static str>,
    pub operators: Vec<String>,
    pub sort: bool,
    pub autofill: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset_queue: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaaRecycleSlot {
    pub operators: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset_queue: Option<u8>,
}

struct PlanInput<'a> {
    assignment: &'a BaseAssignment,
    name: String,
    description: String,
    dorm_autofill: bool,
    fiammetta_target: Option<&'a str>,
    drone: Option<&'a crate::schedule::DroneAction>,
}

impl MaaSchedule {
    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| Error::msg(format!("maa schedule serialize: {e}")))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Error::msg(format!("maa schedule mkdir {}: {e}", parent.display()))
                })?;
            }
        }
        std::fs::write(path, json)
            .map_err(|e| Error::msg(format!("maa schedule write {}: {e}", path.display())))
    }
}

pub fn build_from_team_rotation(
    blueprint: &BaseBlueprint,
    report: &TeamRotationReport,
    opts: &MaaExportOptions,
) -> Result<MaaSchedule> {
    let plans = report
        .shifts
        .iter()
        .map(|shift| {
            let active: Vec<&str> = shift
                .active_teams
                .iter()
                .map(|team| team_label_zh(report.profile, *team))
                .collect();
            let fiammetta_action_note = shift
                .fiammetta
                .as_ref()
                .filter(|_| {
                    report.profile == crate::schedule::TimedRotationProfile::MainBackup24_24
                })
                .map(|action| format!("；本班菲亚贸易站目标：{}", action.target))
                .unwrap_or_default();
            PlanInput {
                assignment: &shift.assignment,
                name: format!(
                    "Shift {} · {:.0}h · {}",
                    shift.index + 1,
                    shift.duration_hours,
                    active.join("+")
                ),
                description: format!(
                    "本班 {:.0} 小时；下次在 {:.0} 小时后执行下一计划；{}{}{}",
                    shift.duration_hours,
                    shift.duration_hours,
                    shift
                        .resting_team
                        .map(|team| format!("休息 {} 队", team_label_zh(report.profile, team)))
                        .unwrap_or_else(|| "无休息队".to_string()),
                    if report.profile.maa_uses_rest_team_dorm_autofill() {
                        "；宿舍已设为自动填充，请换班后手动把休息队伍倒入宿舍"
                    } else {
                        ""
                    },
                    fiammetta_action_note
                ),
                // 二班没有逐班的宿舍恢复推演：休息队伍的住宿由 MAA 自动填充，
                // 其他 profile 只在床位不足 warning 时才请求填充。
                dorm_autofill: report.profile.maa_uses_rest_team_dorm_autofill()
                    || shift.assignment.dorm_autofill,
                fiammetta_target: shift
                    .fiammetta
                    .as_ref()
                    .map(|action| action.target.as_str()),
                drone: shift.drone.as_ref(),
            }
        })
        .map(|input| build_plan(blueprint, &input))
        .collect();
    Ok(wrap_schedule(
        opts,
        plans,
        Some(report.profile.plan_times()),
    ))
}

/// 仅投影自动模式的两份最终岗位，不生成定时动作、宿舍补位或菲亚单目标动作。
pub fn build_from_auto_rotation(
    blueprint: &BaseBlueprint,
    report: &crate::schedule::AutoRotationReport,
    opts: &MaaExportOptions,
) -> Result<MaaSchedule> {
    let plans = [(&report.main_assignment, "主力"), (&report.backup_assignment, "替补")]
        .into_iter()
        .zip(report.timing.shift_hours)
        .map(|((assignment, label), hours)| build_plan(blueprint, &PlanInput {
            assignment,
            name: format!("自动轮换 · {label} · {hours}h"),
            description: "逐站队列配置；不表示全基建同步换班。菲亚连续服务记录见 auto_rotation.fiammetta，MAA 单目标动作保持关闭。".into(),
            dorm_autofill: false,
            fiammetta_target: None,
            drone: None,
        }))
        .collect();
    let mut schedule = wrap_schedule(opts, plans, Some("主力/替补"));
    schedule.description = Some(
        "自动轮换两套岗位配置；不包含逐站换班时刻、普通宿舍恢复或菲亚连续交换执行指令。".into(),
    );
    Ok(schedule)
}

fn wrap_schedule(
    opts: &MaaExportOptions,
    plans: Vec<MaaPlan>,
    default_plan_times: Option<&str>,
) -> MaaSchedule {
    MaaSchedule {
        author: opts.author.clone(),
        title: Some(opts.title.clone()),
        description: opts.description.clone(),
        id: opts.id,
        building_type: opts.building_type,
        plan_times: opts
            .plan_times
            .clone()
            .or_else(|| default_plan_times.map(str::to_owned)),
        plans,
    }
}

fn build_plan(blueprint: &BaseBlueprint, input: &PlanInput) -> MaaPlan {
    let mut rooms = build_rooms(blueprint, input.assignment);
    if input.dorm_autofill {
        for slot in &mut rooms.dormitory {
            slot.skip = false;
            slot.autofill = true;
        }
    }
    MaaPlan {
        name: input.name.clone(),
        description: input.description.clone(),
        fiammetta: resolve_scheduled_fiammetta(input.fiammetta_target),
        drones: resolve_drones(blueprint, input.drone),
        rooms,
    }
}

/// 把 schedule 层已决策的无人机动作映射为 MAA 下标。
///
/// schedule 只在班次有合法赤金制造房且非菲亚-only 时给出 `DroneAction`；
/// 这里只做 room_id → MAA `index` 的转换，不再自行选择目标。
fn resolve_drones(blueprint: &BaseBlueprint, drone: Option<&DroneAction>) -> MaaDrones {
    let Some(drone) = drone else {
        return MaaDrones {
            enable: false,
            room: "manufacture",
            index: 1,
            order: "pre",
        };
    };
    let index = blueprint
        .rooms
        .iter()
        .filter(|room| room.kind == FacilityKind::Factory)
        .position(|room| room.id == drone.room_id)
        .map(|i| (i + 1) as u8)
        .unwrap_or(1);
    MaaDrones {
        enable: true,
        room: "manufacture",
        index,
        order: drone.order,
    }
}

fn resolve_scheduled_fiammetta(target: Option<&str>) -> MaaFiammetta {
    match target {
        Some(target) => MaaFiammetta {
            enable: true,
            target: target.to_string(),
            order: "pre",
        },
        None => MaaFiammetta {
            enable: false,
            target: String::new(),
            order: "pre",
        },
    }
}

fn build_rooms(blueprint: &BaseBlueprint, assignment: &BaseAssignment) -> MaaRooms {
    MaaRooms {
        trading: blueprint
            .rooms_of(FacilityKind::TradePost)
            .into_iter()
            .map(|room| {
                let product = room.product.as_ref().and_then(|p| match p {
                    RoomProduct::Trade { order } => Some(maa_trade_product(*order)),
                    _ => None,
                });
                production_slot(assignment, &room.id.0, product)
            })
            .collect(),
        manufacture: blueprint
            .rooms_of(FacilityKind::Factory)
            .into_iter()
            .map(|room| {
                let product = room.product.as_ref().and_then(|p| match p {
                    RoomProduct::Factory { recipe } => Some(maa_factory_product(*recipe)),
                    _ => None,
                });
                production_slot(assignment, &room.id.0, product)
            })
            .collect(),
        power: blueprint
            .rooms_of(FacilityKind::PowerPlant)
            .into_iter()
            .map(|room| production_slot(assignment, &room.id.0, None))
            .collect(),
        dormitory: build_dorm_slots(blueprint, assignment),
        control: if blueprint.count_facility(FacilityKind::ControlCenter) > 0 {
            vec![shared_slot(assignment, "control")]
        } else {
            Vec::new()
        },
        meeting: blueprint
            .rooms_of(FacilityKind::MeetingRoom)
            .into_iter()
            .map(|room| shared_slot(assignment, &room.id.0))
            .collect(),
        hire: blueprint
            .rooms_of(FacilityKind::Office)
            .into_iter()
            .map(|room| shared_slot(assignment, &room.id.0))
            .collect(),
        processing: blueprint
            .rooms_of(FacilityKind::Workshop)
            .into_iter()
            .enumerate()
            .map(|(index, room)| {
                let _ = index;
                shared_slot(assignment, &room.id.0)
            })
            .collect(),
        recycle: blueprint
            .rooms_of(FacilityKind::Recycle)
            .into_iter()
            .map(|room| MaaRecycleSlot {
                preset_queue: None,
                operators: assignment
                    .operators_in(&room.id)
                    .iter()
                    .map(|operator| operator.name.clone())
                    .collect(),
            })
            .collect(),
    }
}

fn production_slot(
    assignment: &BaseAssignment,
    room_id: &str,
    product: Option<&'static str>,
) -> MaaRoomSlot {
    let operators = operator_names(assignment, room_id);
    MaaRoomSlot {
        preset_queue: None,
        skip: false,
        product,
        operators,
        sort: false,
        autofill: false,
    }
}

fn shared_slot(assignment: &BaseAssignment, room_id: &str) -> MaaRoomSlot {
    let operators = operator_names(assignment, room_id);
    MaaRoomSlot {
        preset_queue: None,
        skip: false,
        product: None,
        operators,
        sort: false,
        autofill: false,
    }
}

fn build_dorm_slots(blueprint: &BaseBlueprint, assignment: &BaseAssignment) -> Vec<MaaRoomSlot> {
    blueprint
        .rooms_of(FacilityKind::Dormitory)
        .into_iter()
        .map(|room| {
            let operators = operator_names(assignment, &room.id.0);
            if !operators.is_empty() {
                return MaaRoomSlot {
                    preset_queue: None,
                    skip: false,
                    product: None,
                    operators,
                    sort: false,
                    autofill: false,
                };
            }
            MaaRoomSlot {
                preset_queue: None,
                skip: true,
                product: None,
                operators: Vec::new(),
                sort: false,
                autofill: false,
            }
        })
        .collect()
}

fn operator_names(assignment: &BaseAssignment, room_id: &str) -> Vec<String> {
    assignment
        .operators_in(&room_id.into())
        .iter()
        .map(|op| op.name.clone())
        .collect()
}

fn maa_trade_product(order: TradeOrderKind) -> &'static str {
    match order {
        TradeOrderKind::Gold => "LMD",
        TradeOrderKind::Originium => "Orundum",
    }
}

fn maa_factory_product(recipe: RecipeKind) -> &'static str {
    match recipe {
        RecipeKind::BattleRecord => "Battle Record",
        RecipeKind::Gold => "Pure Gold",
        RecipeKind::Originium => "Originium Shard",
        RecipeKind::All => "Pure Gold",
    }
}

fn team_label_zh(profile: TimedRotationProfile, label: TeamLabel) -> &'static str {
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

// ── 一图流 / MAA 排班 JSON 导入 ─────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct MaaScheduleImport {
    #[serde(default)]
    pub title: Option<String>,
    pub plans: Vec<MaaPlanImport>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MaaPlanImport {
    #[serde(default)]
    pub name: String,
    pub rooms: MaaRoomsImport,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct MaaRoomsImport {
    #[serde(default)]
    pub trading: Vec<MaaRoomSlotImport>,
    #[serde(default)]
    pub manufacture: Vec<MaaRoomSlotImport>,
    #[serde(default)]
    pub power: Vec<MaaRoomSlotImport>,
    #[serde(default)]
    pub dormitory: Vec<MaaRoomSlotImport>,
    #[serde(default)]
    pub control: Vec<MaaRoomSlotImport>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MaaRoomSlotImport {
    #[serde(default)]
    pub skip: bool,
    #[serde(default)]
    pub operators: Vec<String>,
}

pub fn parse_maa_schedule_str(raw: &str) -> Result<MaaScheduleImport> {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    serde_json::from_str(trimmed).map_err(|e| Error::msg(format!("maa schedule parse: {e}")))
}

pub fn parse_maa_schedule_bytes(bytes: &[u8]) -> Result<MaaScheduleImport> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|e| Error::msg(format!("maa schedule UTF-8 decode: {e}")))?;
    parse_maa_schedule_str(raw)
}

pub fn load_maa_schedule(path: &Path) -> Result<MaaScheduleImport> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| Error::msg(format!("maa schedule read {}: {e}", path.display())))?;
    parse_maa_schedule_str(&raw)
        .map_err(|e| Error::msg(format!("maa schedule parse {}: {e}", path.display())))
}

/// 将一图流 plan 转为 `BaseAssignment`；elite 取自 operbox 练度。
pub fn assignment_from_maa_plan(plan: &MaaPlanImport, operbox: &OperBox) -> BaseAssignment {
    let mut assignment = BaseAssignment::default();
    let rooms = &plan.rooms;

    for (i, slot) in rooms.trading.iter().enumerate() {
        if slot.skip {
            continue;
        }
        push_room_ops(&mut assignment, &format!("trade_{}", i + 1), slot, operbox);
    }
    for (i, slot) in rooms.manufacture.iter().enumerate() {
        if slot.skip {
            continue;
        }
        push_room_ops(&mut assignment, &format!("manu_{}", i + 1), slot, operbox);
    }
    for (i, slot) in rooms.power.iter().enumerate() {
        if slot.skip {
            continue;
        }
        push_room_ops(&mut assignment, &format!("power_{}", i + 1), slot, operbox);
    }
    for (i, slot) in rooms.dormitory.iter().enumerate() {
        if slot.skip {
            continue;
        }
        push_room_ops(&mut assignment, &format!("dorm_{}", i + 1), slot, operbox);
    }
    for slot in &rooms.control {
        if slot.skip {
            continue;
        }
        push_room_ops(&mut assignment, "control", slot, operbox);
    }

    assignment
}

fn push_room_ops(
    assignment: &mut BaseAssignment,
    room_id: &str,
    slot: &MaaRoomSlotImport,
    operbox: &OperBox,
) {
    let ops: Vec<AssignedOperator> = slot
        .operators
        .iter()
        .filter(|n| !n.is_empty())
        .map(|name| {
            let elite = operbox.elite_of(name).unwrap_or(0);
            AssignedOperator::new(name, elite)
        })
        .collect();
    if !ops.is_empty() {
        assignment.set_room(room_id, ops);
    }
}

// ── 手动排班 MAA 导出与边缘导入/导出适配器 ────────────────────────────────────

const MINUTES_PER_DAY: u32 = 24 * 60;
const DEFAULT_START_MINUTES: u32 = 8 * 60;
const MAX_MANUAL_SHIFT_COUNT: usize = 12;
pub const MAX_RAW_SCHEDULE_IMPORT_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedScheduleMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub id: Option<u64>,
    pub building_type: Option<u32>,
    pub plan_times: Option<String>,
    pub source_indexes: Option<Vec<Option<usize>>>,
    pub baseline_plans: Option<Vec<ContractMaaPlan>>,
}

pub(crate) fn deserialize_jsonc_value(raw: &str, label: &str) -> Result<serde_json::Value> {
    if raw.len() > MAX_RAW_SCHEDULE_IMPORT_BYTES {
        return Err(Error::msg(format!(
            "{label} raw_text exceeds 5 MiB limit ({} bytes)",
            raw.len()
        )));
    }
    let cleaned = strip_jsonc_comments(raw);
    if cleaned.trim().is_empty() {
        return Err(Error::msg(format!("{label} raw_text must not be empty")));
    }
    serde_json::from_str(&cleaned)
        .map_err(|e| Error::msg(format!("invalid {label} JSON payload: {e}")))
}

/// Edge schedule import entrypoint (`POST /v1/schedule/import`).
pub fn import_schedule_from_raw(
    _core: Option<&SolverCoreData>,
    request: &ScheduleImportRequest,
    cancel: &CancelToken,
) -> Result<ScheduleImportResponse> {
    cancel.check()?;
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(Error::msg(format!(
            "unsupported contract_version {}; expected {HTTP_CONTRACT_VERSION}",
            request.contract_version
        )));
    }
    if request.raw_text.len() > MAX_RAW_SCHEDULE_IMPORT_BYTES {
        return Err(Error::msg(format!(
            "raw_text exceeds 5 MiB UTF-8 byte limit ({} bytes)",
            request.raw_text.len()
        )));
    }
    let value = deserialize_jsonc_value(&request.raw_text, "schedule import")?;
    let is_mower = match request.format_hint {
        Some(ScheduleImportFormatHint::Mower) => {
            if !super::mower::is_mower_json_candidate(&value) {
                return Err(Error::msg(
                    "format_hint 为 mower，但输入 JSON 不符合 Mower plan1 格式（缺少 default=\"plan1\" 或 plan1 对象）",
                ));
            }
            true
        }
        Some(ScheduleImportFormatHint::Maa) => false,
        Some(ScheduleImportFormatHint::Auto) | None => {
            super::mower::is_mower_json_candidate(&value)
        }
    };

    if is_mower {
        return super::mower::import_mower_schedule_value(
            &value,
            request.current_layout.as_ref(),
            request.operbox.as_deref(),
            cancel,
        );
    }

    let imported = parse_imported_maa_schedule_value(&value)?;
    let (contract_sched, meta, convert_notes) =
        imported_schedule_to_contract_maa(&imported, cancel)?;
    let mut resp = contract_maa_schedule_to_import_response(
        contract_sched,
        ScheduleExternalFormat::Maa,
        meta,
        request.current_layout.as_ref(),
        request.operbox.as_deref(),
        cancel,
    )?;
    if !convert_notes.is_empty() {
        let mut combined = convert_notes;
        combined.extend(resp.lossy_notes);
        resp.lossy_notes = combined;
    }
    Ok(resp)
}

/// Edge schedule export entrypoint (`POST /v1/schedule/export`).
pub fn export_schedule(
    _core: Option<&SolverCoreData>,
    request: &ScheduleExportRequest,
    cancel: &CancelToken,
) -> Result<ScheduleExportResponse> {
    cancel.check()?;
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(Error::msg(format!(
            "unsupported contract_version {}; expected {HTTP_CONTRACT_VERSION}",
            request.contract_version
        )));
    }
    if request.shifts.is_empty() {
        return Err(Error::msg("schedule export requires at least one shift"));
    }
    preset::validate_request(request)?;
    let cycles = request.cycles.unwrap_or(1);
    if !(1..=7).contains(&cycles) {
        return Err(Error::msg(format!(
            "cycles must be between 1 and 7, got {cycles}"
        )));
    }
    let export_cycle = request.export_cycle.unwrap_or(0);
    if export_cycle >= cycles {
        return Err(Error::msg(format!(
            "export_cycle {export_cycle} out of range for cycles={cycles}"
        )));
    }
    let active_shift = request.active_shift.unwrap_or(0);
    if active_shift >= request.shifts.len() {
        return Err(Error::msg(format!(
            "active_shift {active_shift} out of range for shifts={}",
            request.shifts.len()
        )));
    }
    if request.rotation_mode == ContractRotationMode::AutoRotation && request.shifts.len() != 2 {
        return Err(Error::msg(format!(
            "auto_rotation export requires exactly 2 shifts, got {}",
            request.shifts.len()
        )));
    }
    if let Some(raw_start) = request.start_time.as_deref() {
        validate_start_time_hhmm(raw_start)?;
    }

    let base_blueprint: BaseBlueprint = (&request.layout).into();
    base_blueprint.validate()?;

    let valid_room_ids: HashSet<&str> = base_blueprint
        .rooms
        .iter()
        .map(|r| r.id.0.as_str())
        .collect();
    let mut shift_blueprints = Vec::with_capacity(request.shifts.len());
    for (shift_index, shift) in request.shifts.iter().enumerate() {
        let mut seen_rooms = HashSet::new();
        for room_input in &shift.rooms {
            if !valid_room_ids.contains(room_input.room_id.as_str()) {
                return Err(Error::msg(format!(
                    "shift {} references unknown room: {}",
                    shift_index + 1,
                    room_input.room_id
                )));
            }
            if !seen_rooms.insert(room_input.room_id.as_str()) {
                return Err(Error::msg(format!(
                    "shift {} has duplicate room entry: {}",
                    shift_index + 1,
                    room_input.room_id
                )));
            }
        }
        let (bp, _) = shift_blueprint_with_overrides(&base_blueprint, shift, shift_index)?;
        shift_blueprints.push(bp);
    }

    let normalized_dorm_locks = NormalizedDormLocks::build(
        &request.dorm_locks,
        &request.dorm_slot_locks,
        cycles,
        &request.shifts,
        &base_blueprint,
        request.schedule_mode,
        cancel,
    )?;

    if request.rotation_mode == ContractRotationMode::AutoRotation
        && !request.effective_execution_complete()
    {
        if request.shifts.len() != 2 {
            return Err(Error::msg(format!(
                "auto_rotation export without execution_complete requires exactly 2 shifts, got {}",
                request.shifts.len()
            )));
        }
        let (auto_maa, mut notes) = build_auto_mode_contract_maa(request, &shift_blueprints)?;
        return match request.target_format {
            ScheduleExternalFormat::Maa => Ok(ScheduleExportResponse {
                target_format: ScheduleExternalFormat::Maa,
                maa_document: Some(auto_maa),
                maa_documents_by_cycle: None,
                mower_document: None,
                lossy_notes: notes,
            }),
            ScheduleExternalFormat::Mower => {
                let (mower_doc, mower_notes) = super::mower::export_maa_plan_to_mower(
                    &auto_maa,
                    active_shift,
                    active_shift,
                    &shift_blueprints[active_shift],
                    &request.shifts[active_shift],
                    request,
                    &normalized_dorm_locks,
                    None,
                    export_cycle,
                )?;
                notes.extend(mower_notes);
                Ok(ScheduleExportResponse {
                    target_format: ScheduleExternalFormat::Mower,
                    maa_document: None,
                    maa_documents_by_cycle: None,
                    mower_document: Some(mower_doc),
                    lossy_notes: notes,
                })
            }
        };
    }

    let enforce_maa_dorm_lock_fidelity = request.target_format == ScheduleExternalFormat::Maa;
    let mut per_cycle_schedules = Vec::with_capacity(cycles as usize);
    let mut per_cycle_notes = Vec::with_capacity(cycles as usize);
    let mut per_cycle_shift_plan_indexes = Vec::with_capacity(cycles as usize);
    let mut per_cycle_resolved_shifts = Vec::with_capacity(cycles as usize);
    for cycle in 0..cycles {
        cancel.check()?;
        let (schedule, notes, shift_plan_indexes, resolved_shifts) =
            build_schedule_export_maa_for_cycle_with_locks(
                request,
                &shift_blueprints,
                &normalized_dorm_locks,
                cycle,
                enforce_maa_dorm_lock_fidelity,
                cancel,
            )?;
        per_cycle_schedules.push(schedule);
        per_cycle_notes.push(notes);
        per_cycle_shift_plan_indexes.push(shift_plan_indexes);
        per_cycle_resolved_shifts.push(resolved_shifts);
    }

    let mut lossy_notes = Vec::new();
    let mut seen_notes = HashSet::new();
    if cycles == 1 {
        for note in per_cycle_notes.into_iter().next().unwrap_or_default() {
            if seen_notes.insert(note.clone()) {
                lossy_notes.push(note);
            }
        }
    } else {
        let total_cycles = usize::from(cycles);
        let mut note_cycle_counts: HashMap<String, usize> = HashMap::new();
        for cycle_notes in &mut per_cycle_notes {
            let mut cycle_seen = HashSet::with_capacity(cycle_notes.len());
            let mut deduped = Vec::with_capacity(cycle_notes.len());
            for note in cycle_notes.drain(..) {
                if cycle_seen.insert(note.clone()) {
                    *note_cycle_counts.entry(note.clone()).or_insert(0) += 1;
                    deduped.push(note);
                }
            }
            *cycle_notes = deduped;
        }
        let cycle_order = std::iter::once(export_cycle as usize)
            .chain((0..total_cycles).filter(|&idx| idx != export_cycle as usize));
        for cycle_idx in cycle_order {
            for note in &per_cycle_notes[cycle_idx] {
                let is_common = note_cycle_counts.get(note).copied().unwrap_or(0) == total_cycles;
                let formatted = if is_common {
                    note.clone()
                } else {
                    format!("周期 {}: {note}", cycle_idx + 1)
                };
                if seen_notes.insert(formatted.clone()) {
                    lossy_notes.push(formatted);
                }
            }
        }
    }

    match request.target_format {
        ScheduleExternalFormat::Maa => {
            let maa_document = per_cycle_schedules[export_cycle as usize].clone();
            let has_distinct_cycles = cycles > 1
                && per_cycle_schedules
                    .windows(2)
                    .any(|pair| pair[0] != pair[1]);
            let maa_documents_by_cycle = if has_distinct_cycles {
                let multi_cycle_note =
                    "多周期存在差异化宿舍锁，标准 MAA 单周期格式无法同时表达；完整逐周期导出已附于 maa_documents_by_cycle。"
                        .to_string();
                if seen_notes.insert(multi_cycle_note.clone()) {
                    lossy_notes.push(multi_cycle_note);
                }
                Some(per_cycle_schedules)
            } else {
                None
            };
            Ok(ScheduleExportResponse {
                target_format: ScheduleExternalFormat::Maa,
                maa_document: Some(maa_document),
                maa_documents_by_cycle,
                mower_document: None,
                lossy_notes,
            })
        }
        ScheduleExternalFormat::Mower => {
            let selected_maa = &per_cycle_schedules[export_cycle as usize];
            let plan_idx = per_cycle_shift_plan_indexes[export_cycle as usize]
                .get(active_shift)
                .copied()
                .unwrap_or(active_shift);
            let active_resolved_shift = per_cycle_resolved_shifts
                .get(export_cycle as usize)
                .and_then(|shifts| shifts.get(active_shift));
            let (mower_doc, mower_notes) = super::mower::export_maa_plan_to_mower(
                selected_maa,
                plan_idx,
                active_shift,
                &shift_blueprints[active_shift],
                &request.shifts[active_shift],
                request,
                &normalized_dorm_locks,
                active_resolved_shift,
                export_cycle,
            )?;
            for note in mower_notes {
                if seen_notes.insert(note.clone()) {
                    lossy_notes.push(note);
                }
            }
            Ok(ScheduleExportResponse {
                target_format: ScheduleExternalFormat::Mower,
                maa_document: None,
                maa_documents_by_cycle: None,
                mower_document: Some(mower_doc),
                lossy_notes,
            })
        }
    }
}

fn build_auto_mode_contract_maa(
    request: &ScheduleExportRequest,
    shift_blueprints: &[BaseBlueprint],
) -> Result<(ContractMaaSchedule, Vec<String>)> {
    let mut plans = Vec::new();
    let labels = ["主力", "替补"];
    for (idx, (shift, label)) in request.shifts.iter().take(2).zip(labels).enumerate() {
        let bp = &shift_blueprints[idx];
        let mut rooms = ContractMaaRooms::default();
        for room in &bp.rooms {
            let Some(group_key) = maa_group_key(room.kind) else {
                continue;
            };
            if group_key == "recycle" {
                continue;
            }
            let room_input = find_shift_room(shift, &room.id.0);
            let operators: Vec<Option<ContractMaaOperatorEntry>> = room_input
                .map(|r| {
                    r.slots
                        .iter()
                        .filter_map(|slot| {
                            slot.operator
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|name| Some(ContractMaaOperatorEntry::Name(name.to_string())))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let slot = ContractMaaRoomSlot {
                preset_queue: None,
                skip: room_input.is_some_and(|r| r.skip),
                product: effective_maa_product(room, room_input.and_then(|r| r.product.as_ref())),
                operators,
                sort: !request.options.strict_operator_order
                    && request.options.allow_replacement_sort,
                autofill: Some(false),
                candidates: None,
                use_operator_groups: None,
                autofill_slots: None,
            };
            let target_vec = match group_key {
                "trading" => rooms.trading.get_or_insert_with(Vec::new),
                "manufacture" => rooms.manufacture.get_or_insert_with(Vec::new),
                "power" => rooms.power.get_or_insert_with(Vec::new),
                "dormitory" => rooms.dormitory.get_or_insert_with(Vec::new),
                "control" => rooms.control.get_or_insert_with(Vec::new),
                "meeting" => rooms.meeting.get_or_insert_with(Vec::new),
                "hire" => rooms.hire.get_or_insert_with(Vec::new),
                "processing" => rooms.processing.get_or_insert_with(Vec::new),
                _ => continue,
            };
            target_vec.push(slot);
        }
        plans.push(ContractMaaPlan {
            name: format!("自动轮换 · {label} · {:.0}h", shift.duration_hours),
            description: Some(
                "逐站队列配置；不表示全基建同步换班。菲亚连续服务记录见 auto_metadata.fiammetta，MAA 单目标动作保持关闭。"
                    .to_string(),
            ),
            duration: None,
            period: None,
            groups: None,
            fiammetta: ContractMaaFiammetta {
                enable: false,
                target: String::new(),
                order: "pre".to_string(),
            },
            drones: Some(ContractMaaDrones {
                enable: false,
                room: "manufacture".to_string(),
                index: 1,
                rule: None,
                order: "pre".to_string(),
            }),
            rooms,
        });
    }
    let template = shift_blueprints[0]
        .template
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("custom");
    let title = request
        .options
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{template} 自动轮换（非同步换班）"));
    let description = request
        .options
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            Some(
                "自动轮换两套岗位配置；不包含逐站换班时刻、普通宿舍恢复或菲亚连续交换执行指令。"
                    .to_string(),
            )
        });
    let mut notes = vec![
        "自动轮换非完整同步执行计划：已按静态主力/替补 2 套配置投影并关闭普通宿舍 autofill 与 Fiammetta 单目标指令。"
            .to_string(),
    ];
    if !request.dorm_locks.is_empty() || !request.dorm_slot_locks.is_empty() {
        notes.push("自动模式不完整投影已保持固定宿舍辅助，未应用手排宿舍锁。".to_string());
    }
    Ok((
        ContractMaaSchedule {
            author: request.options.author.clone(),
            title: Some(title),
            description,
            id: None,
            building_type: None,
            plan_times: Some("主力/替补".to_string()),
            plans,
        },
        notes,
    ))
}

pub(crate) fn validate_start_time_hhmm(raw: &str) -> Result<u32> {
    parse_hhmm(raw).ok_or_else(|| {
        Error::msg(format!(
            "invalid start_time '{raw}': expected HH:MM in 00:00..=23:59"
        ))
    })
}

/// Build a cycle-specific `ContractMaaSchedule` from `ScheduleExportRequest`, returning `(schedule, lossy_notes, shift_to_plan_index)`.
pub fn build_schedule_export_maa_for_cycle(
    request: &ScheduleExportRequest,
    shift_blueprints: &[BaseBlueprint],
    effective_locks: &BTreeSet<(u8, usize, String)>,
    cycle: u8,
    cancel: &CancelToken,
) -> Result<(ContractMaaSchedule, Vec<String>, Vec<usize>)> {
    preset::validate_request(request)?;
    if request.shifts.is_empty() {
        return Err(Error::msg("manual schedule requires at least one shift"));
    }
    if shift_blueprints.len() != request.shifts.len() {
        return Err(Error::msg(format!(
            "shift_blueprints length {} does not match shifts length {}",
            shift_blueprints.len(),
            request.shifts.len()
        )));
    }
    let cycles = request.cycles.unwrap_or(1).max(cycle.saturating_add(1));
    let mut legacy_locks = request.dorm_locks.clone();
    for (c, s, op) in effective_locks {
        if *c < cycles {
            legacy_locks.push(format!("{c}:{s}:{op}"));
        }
    }
    let normalized_dorm_locks = NormalizedDormLocks::build(
        &legacy_locks,
        &request.dorm_slot_locks,
        cycles,
        &request.shifts,
        &shift_blueprints[0],
        request.schedule_mode,
        cancel,
    )?;
    let (schedule, lossy_notes, shift_to_plan_index, _) =
        build_schedule_export_maa_for_cycle_with_locks(
            request,
            shift_blueprints,
            &normalized_dorm_locks,
            cycle,
            true,
            cancel,
        )?;
    Ok((schedule, lossy_notes, shift_to_plan_index))
}

pub(crate) fn build_schedule_export_maa_for_cycle_with_locks(
    request: &ScheduleExportRequest,
    shift_blueprints: &[BaseBlueprint],
    dorm_locks: &NormalizedDormLocks,
    cycle: u8,
    enforce_maa_dorm_lock_fidelity: bool,
    cancel: &CancelToken,
) -> Result<(
    ContractMaaSchedule,
    Vec<String>,
    Vec<usize>,
    Vec<ResolvedShift>,
)> {
    cancel.check()?;

    let shift_count = request.shifts.len();
    if shift_count == 0 {
        return Err(Error::msg("manual schedule requires at least one shift"));
    }
    if shift_blueprints.len() != shift_count {
        return Err(Error::msg(format!(
            "shift_blueprints length {} does not match shifts length {}",
            shift_blueprints.len(),
            shift_count
        )));
    }
    validate_training_assist_presence(
        &request.shifts,
        shift_blueprints.iter().any(|bp| {
            bp.rooms
                .iter()
                .any(|r| r.kind == FacilityKind::TrainingRoom)
        }),
    )?;

    let imported_schedule = if !request.preserve_fresh_candidates {
        request
            .import_context
            .as_ref()
            .filter(|ctx| !ctx.plans.is_empty())
            .map(imported_schedule_from_context)
    } else {
        None
    };

    let raw_minutes: Vec<f64> = request
        .shifts
        .iter()
        .enumerate()
        .map(|(idx, shift)| {
            if (idx & 1023) == 0 {
                cancel.check()?;
            }
            if !shift.duration_hours.is_finite()
                || shift.duration_hours <= 0.0
                || shift.duration_hours > MAX_SHIFT_DURATION_HOURS
                || shift.duration_hours < MIN_SHIFT_DURATION_HOURS
            {
                return Err(Error::msg(format!(
                    "shift {} duration_hours must be finite, >= 1 minute and <= {MAX_SHIFT_DURATION_HOURS}: {}",
                    idx + 1,
                    shift.duration_hours
                )));
            }
            Ok(shift.duration_hours * 60.0)
        })
        .collect::<Result<Vec<f64>>>()?;
    let total_raw_minutes: f64 = raw_minutes.iter().sum();
    if !total_raw_minutes.is_finite() || total_raw_minutes.round() > f64::from(u32::MAX / 2) {
        return Err(Error::msg("total shift duration exceeds minute range"));
    }
    let target_total = (total_raw_minutes.round() as u32).max(shift_count as u32);
    let mut shift_minutes: Vec<u32> = raw_minutes
        .iter()
        .map(|&m| (m.floor() as u32).max(1))
        .collect();
    let mut cycle_minutes: u32 = shift_minutes
        .iter()
        .try_fold(0_u32, |acc, &m| acc.checked_add(m))
        .ok_or_else(|| Error::msg("cycle minutes overflow"))?;
    if cycle_minutes < target_total {
        let mut order: Vec<usize> = (0..shift_count).collect();
        order.sort_by(|&a, &b| {
            let rem_a = raw_minutes[a] - f64::from(shift_minutes[a]);
            let rem_b = raw_minutes[b] - f64::from(shift_minutes[b]);
            rem_b.total_cmp(&rem_a).then_with(|| a.cmp(&b))
        });
        let mut steps = 0usize;
        while cycle_minutes < target_total {
            let mut progressed = false;
            for &idx in &order {
                if cycle_minutes >= target_total {
                    break;
                }
                if (steps & 1023) == 0 {
                    cancel.check()?;
                }
                steps += 1;
                shift_minutes[idx] = shift_minutes[idx]
                    .checked_add(1)
                    .ok_or_else(|| Error::msg("cycle minutes overflow"))?;
                cycle_minutes += 1;
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
    } else if cycle_minutes > target_total {
        let mut order: Vec<usize> = (0..shift_count).filter(|&i| shift_minutes[i] > 1).collect();
        order.sort_by(|&a, &b| {
            let rem_a = raw_minutes[a] - f64::from(shift_minutes[a]);
            let rem_b = raw_minutes[b] - f64::from(shift_minutes[b]);
            rem_a.total_cmp(&rem_b).then_with(|| a.cmp(&b))
        });
        let mut steps = 0usize;
        while cycle_minutes > target_total {
            let mut progressed = false;
            for &idx in &order {
                if cycle_minutes <= target_total {
                    break;
                }
                if shift_minutes[idx] <= 1 {
                    continue;
                }
                if (steps & 1023) == 0 {
                    cancel.check()?;
                }
                steps += 1;
                shift_minutes[idx] -= 1;
                cycle_minutes -= 1;
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
    }
    let use_daily_periods = request.schedule_mode == Some(ManualScheduleMode::Period)
        && cycle_minutes == MINUTES_PER_DAY;
    let first_start = match request.start_time.as_deref() {
        Some(raw) => validate_start_time_hhmm(raw)?,
        None => DEFAULT_START_MINUTES,
    };

    let mut elapsed_minutes: u32 = 0;
    let mut plans = Vec::with_capacity(shift_count);
    let mut lossy_notes = Vec::new();
    let mut any_locked_in_cycle = false;

    if request.schedule_mode == Some(ManualScheduleMode::Period) && cycle_minutes != MINUTES_PER_DAY
    {
        lossy_notes.push(format!(
            "单周期总时长折合 {cycle_minutes} 分钟（非 1440 分钟），已按无 period 连续班次导出。"
        ));
    }

    type ImportedShiftPair<'a> = (Option<&'a ImportedMaaPlan>, Option<&'a ImportedMaaPlan>);
    let (imported_pairs_by_shift, imported_all_mapped): (Vec<ImportedShiftPair<'_>>, bool) =
        match imported_schedule.as_ref() {
            Some(sched) => {
                if sched.is_import_record {
                    let valid_mapping = !sched.invalid_import_record_mapping
                        && sched
                            .baseline_plans
                            .as_ref()
                            .zip(sched.source_indexes.as_ref())
                            .is_some_and(|(base, indexes)| {
                                !base.is_empty()
                                    && indexes.iter().enumerate().all(|(idx, opt)| {
                                        opt.is_none_or(|si| {
                                            si < sched.plans.len() && idx < base.len()
                                        })
                                    })
                            });
                    if valid_mapping {
                        let base = sched.baseline_plans.as_deref().expect("checked");
                        let indexes = sched.source_indexes.as_deref().expect("checked");
                        let mut pairs = Vec::with_capacity(shift_count);
                        let mut mapped_set: HashSet<usize> = HashSet::new();
                        let mut all_shifts_sourced = true;
                        for i in 0..shift_count {
                            let imp_plan = indexes.get(i).copied().flatten().and_then(|si| {
                                mapped_set.insert(si);
                                sched.plans.get(si)
                            });
                            if imp_plan.is_none() {
                                all_shifts_sourced = false;
                            }
                            let base_plan = imp_plan.and_then(|_| base.get(i));
                            pairs.push((imp_plan, base_plan));
                        }
                        let can_preserve_plan_times = all_shifts_sourced
                            && mapped_set.len() == sched.plans.len()
                            && shift_count == sched.plans.len();
                        (pairs, can_preserve_plan_times)
                    } else {
                        lossy_notes.push(
                            "导入上下文的 source_indexes 与原计划长度或索引不匹配，无法安全确认各班来源；已跳过逐班原计划元信息保留。"
                                .to_string(),
                        );
                        (vec![(None, None); shift_count], false)
                    }
                } else if sched.plans.len() == shift_count {
                    (sched.plans.iter().map(|p| (Some(p), None)).collect(), true)
                } else {
                    lossy_notes.push(format!(
                        "导入的 MAA 排班包含 {} 个班次，与当前 {} 班次数量不一致；无法逐班保留导入分组或候补名单。",
                        sched.plans.len(),
                        shift_count
                    ));
                    (vec![(None, None); shift_count], false)
                }
            }
            None => (vec![(None, None); shift_count], false),
        };

    let mut locks_by_shift: HashMap<usize, BTreeSet<String>> = HashMap::new();
    for (idx, (c, s, op)) in dorm_locks
        .effective_lock_set()
        .range((cycle, 0, String::new())..)
        .enumerate()
    {
        if *c != cycle {
            break;
        }
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        locks_by_shift.entry(*s).or_default().insert(op.clone());
    }
    let empty_locks = BTreeSet::new();
    let resolve_opts = ResolveShiftOptions {
        default_dorm_autofill: request.source_kind == ScheduleExportSourceKind::Manual
            && imported_schedule.is_none(),
    };
    let mut resolved_shifts = Vec::with_capacity(shift_count);

    for (shift_index, shift) in request.shifts.iter().enumerate() {
        cancel.check()?;
        let bp = &shift_blueprints[shift_index];
        let duration_min = shift_minutes[shift_index];
        let period = if use_daily_periods {
            Some(period_for_segment(
                first_start
                    .checked_add(elapsed_minutes)
                    .ok_or_else(|| Error::msg("schedule start minute overflow"))?
                    % MINUTES_PER_DAY,
                duration_min,
            ))
        } else {
            None
        };
        elapsed_minutes = elapsed_minutes
            .checked_add(duration_min)
            .ok_or_else(|| Error::msg("elapsed minute sum overflow"))?;

        let (imported_plan, baseline_plan) = imported_pairs_by_shift
            .get(shift_index)
            .copied()
            .unwrap_or((None, None));
        let baseline_rooms = (!request.preserve_fresh_candidates)
            .then(|| {
                request
                    .import_context
                    .as_ref()
                    .and_then(|ctx| ctx.shift_room_baselines.get(shift_index))
                    .map(Vec::as_slice)
            })
            .flatten();

        let drones = match request.source_kind {
            ScheduleExportSourceKind::Calculator => {
                // Calculator timed reports record shift `k`'s own drone target directly and
                // explicitly emit `enable: false` when that shift has no drone action.
                match shift
                    .drone_target_room_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(target) => resolve_manual_drones(bp, Some(target), shift_index)?,
                    None => Some(ContractMaaDrones {
                        enable: false,
                        room: "manufacture".to_string(),
                        index: 1,
                        rule: None,
                        order: "pre".to_string(),
                    }),
                }
            }
            ScheduleExportSourceKind::Manual => {
                // Shift `k`'s drone target is stored as pre-action on plan `(k + 1) % N`.
                let drone_target_shift_index = (shift_index + shift_count - 1) % shift_count;
                resolve_manual_drones(
                    bp,
                    request.shifts[drone_target_shift_index]
                        .drone_target_room_id
                        .as_deref(),
                    drone_target_shift_index,
                )?
            }
        };

        let fiammetta = match shift
            .fiammetta_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(target) if request.fiammetta_enabled => ContractMaaFiammetta {
                enable: true,
                target: target.to_string(),
                order: "pre".to_string(),
            },
            _ => ContractMaaFiammetta {
                enable: false,
                target: String::new(),
                order: "pre".to_string(),
            },
        };

        let resolved_shift = resolve_shift_occupancy(
            bp,
            shift,
            dorm_locks,
            cycle,
            shift_index,
            resolve_opts,
            cancel,
        )?;
        for warning in &resolved_shift.warnings {
            lossy_notes.push(warning.message.clone());
        }
        let active_bed_locks = dorm_locks.active_locks_at(cycle, shift_index);
        let locked_in_shift = locks_by_shift.get(&shift_index).unwrap_or(&empty_locks);
        let (mut rooms, shift_had_lock) = build_manual_maa_rooms(
            bp,
            shift,
            &resolved_shift,
            active_bed_locks,
            cycle,
            shift_index,
            locked_in_shift,
            imported_plan,
            baseline_plan,
            baseline_rooms,
            request.source_kind,
            request.preserve_fresh_candidates,
            request.options.strict_operator_order,
            request.options.allow_replacement_sort,
            enforce_maa_dorm_lock_fidelity,
            &mut lossy_notes,
            cancel,
        )?;
        resolved_shifts.push(resolved_shift);
        if request.options.strict_operator_order || !request.options.allow_replacement_sort {
            for slot_vec in [
                rooms.trading.as_mut(),
                rooms.manufacture.as_mut(),
                rooms.power.as_mut(),
                rooms.dormitory.as_mut(),
                rooms.control.as_mut(),
                rooms.meeting.as_mut(),
                rooms.hire.as_mut(),
                rooms.processing.as_mut(),
            ]
            .into_iter()
            .flatten()
            {
                for s in slot_vec.iter_mut() {
                    s.sort = false;
                }
            }
            if let Some(recycle_slots) = rooms.recycle.as_mut() {
                for s in recycle_slots.iter_mut() {
                    s.sort = Some(false);
                }
            }
        }
        if shift_had_lock {
            any_locked_in_cycle = true;
        }

        let plan_name = shift
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                imported_plan
                    .and_then(|p| p.name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("班次 {}", shift_index + 1));
        let plan_description = imported_plan
            .and_then(|p| p.description.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let groups = shift.maa_groups.as_ref().filter(|g| !g.is_empty()).cloned();
        let plan_period = if request.schedule_mode == Some(ManualScheduleMode::Sequential) {
            None
        } else {
            shift
                .periods
                .as_ref()
                .filter(|p| !p.is_empty())
                .cloned()
                .or(period)
        };

        plans.push(ContractMaaPlan {
            name: plan_name,
            description: plan_description,
            duration: Some(f64::from(duration_min)),
            period: plan_period,
            groups,
            fiammetta,
            drones,
            rooms,
        });
    }

    // Preserve untouched original inactive plans and period skeleton when exporting with `import_context`.
    let mut shift_to_plan_index: Vec<usize> = (0..shift_count).collect();
    if request.schedule_mode == Some(ManualScheduleMode::Sequential) {
        for plan in &mut plans {
            plan.period = None;
        }
    } else if let Some(ctx) = request
        .import_context
        .as_ref()
        .filter(|_| !request.preserve_fresh_candidates)
    {
        if ctx.source_indexes.len() == shift_count && !ctx.plans.is_empty() {
            let mut orig_run_counts: HashMap<usize, usize> = HashMap::new();
            let mut runs: Vec<(Option<usize>, Vec<usize>)> = Vec::new();
            for (s_idx, opt) in ctx.source_indexes.iter().enumerate() {
                let valid_orig = opt.filter(|&idx| idx < ctx.plans.len());
                if let Some((prev_orig, prev_shifts)) = runs.last_mut() {
                    if *prev_orig == valid_orig {
                        prev_shifts.push(s_idx);
                        continue;
                    }
                }
                if let Some(orig_idx) = valid_orig {
                    *orig_run_counts.entry(orig_idx).or_insert(0) += 1;
                }
                runs.push((valid_orig, vec![s_idx]));
            }

            let shift_unchanged = |s_idx: usize, orig_plan: &ContractMaaPlan| -> bool {
                // Fast-path 2 guard (Counterexample #8): any active dorm lock (including
                // `LockedEmpty` bed locks) or D9 displacement forbids reusing `orig_plan.clone()`.
                let has_active_dorm_locks = dorm_locks
                    .active_locks_at(cycle, s_idx)
                    .is_some_and(|locks| !locks.is_empty());
                let has_displacements = resolved_shifts
                    .get(s_idx)
                    .is_some_and(|rs| !rs.displaced_assignments.is_empty());
                if has_active_dorm_locks || has_displacements {
                    return false;
                }
                let drones_unchanged = match request.source_kind {
                    ScheduleExportSourceKind::Calculator => plans[s_idx].drones == orig_plan.drones,
                    ScheduleExportSourceKind::Manual => {
                        let d_idx = (s_idx + shift_count - 1) % shift_count;
                        if let Some(sb) = ctx.shift_baselines.get(d_idx) {
                            request.shifts[d_idx].drone_target_room_id == sb.drone_target_room_id
                        } else {
                            plans[s_idx].drones == orig_plan.drones
                        }
                    }
                };
                drones_unchanged
                    && plans[s_idx].fiammetta == orig_plan.fiammetta
                    && is_shift_unchanged_from_baseline(
                        &request.shifts[s_idx],
                        &shift_blueprints[s_idx],
                        ctx.shift_baselines.get(s_idx),
                        orig_plan,
                        ctx.shift_room_baselines
                            .get(s_idx)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]),
                        locks_by_shift.get(&s_idx).unwrap_or(&empty_locks),
                    )
            };

            let has_split_non_contiguous = orig_run_counts.values().any(|&cnt| cnt > 1);
            let mut merged_plans: Vec<ContractMaaPlan> = Vec::new();
            if !has_split_non_contiguous {
                // Every mapped `orig_idx` is a single contiguous run: emit strictly in original
                // `ctx.plans` index order `0..ctx.plans.len()` so period overlap precedence and
                // shadowed plans stay intact.
                let mut mapped_by_orig: HashMap<usize, Vec<usize>> = HashMap::new();
                let mut unmapped_shifts: Vec<usize> = Vec::new();
                for (orig_opt, run_shifts) in runs {
                    if let Some(orig_idx) = orig_opt {
                        mapped_by_orig.insert(orig_idx, run_shifts);
                    } else {
                        unmapped_shifts.extend(run_shifts);
                    }
                }
                for (orig_idx, orig_plan) in ctx.plans.iter().enumerate() {
                    if let Some(shift_indices) = mapped_by_orig.get(&orig_idx) {
                        let all_unchanged = shift_indices
                            .iter()
                            .all(|&s_idx| shift_unchanged(s_idx, orig_plan));
                        if all_unchanged && orig_plan.period.as_ref().is_some_and(|p| p.len() > 1) {
                            let out_idx = merged_plans.len();
                            merged_plans.push(orig_plan.clone());
                            for &s_idx in shift_indices {
                                shift_to_plan_index[s_idx] = out_idx;
                            }
                        } else {
                            for &s_idx in shift_indices {
                                let mut plan = plans[s_idx].clone();
                                let periods_edited = ctx
                                    .shift_baselines
                                    .get(s_idx)
                                    .is_some_and(|sb| request.shifts[s_idx].periods != sb.periods);
                                if shift_indices.len() == 1
                                    && !periods_edited
                                    && orig_plan.period.is_some()
                                {
                                    plan.period = orig_plan.period.clone();
                                }
                                let out_idx = merged_plans.len();
                                merged_plans.push(plan);
                                shift_to_plan_index[s_idx] = out_idx;
                            }
                        }
                    } else {
                        merged_plans.push(orig_plan.clone());
                    }
                }
                for s_idx in unmapped_shifts {
                    let out_idx = merged_plans.len();
                    merged_plans.push(plans[s_idx].clone());
                    shift_to_plan_index[s_idx] = out_idx;
                }
            } else {
                // At least one `orig_idx` was split across non-contiguous segments (e.g. `[0,1,0,1]`):
                // emit contiguous runs in strict shift order (never restoring overlapping `orig_plan.period`),
                // and append any truly unmapped plans ONLY at the end so they never steal overlap priority.
                for (orig_opt, run_shifts) in runs {
                    let _ = orig_opt;
                    for s_idx in run_shifts {
                        let out_idx = merged_plans.len();
                        merged_plans.push(plans[s_idx].clone());
                        shift_to_plan_index[s_idx] = out_idx;
                    }
                }
                for (orig_idx, orig_plan) in ctx.plans.iter().enumerate() {
                    if !orig_run_counts.contains_key(&orig_idx) {
                        merged_plans.push(orig_plan.clone());
                    }
                }
            }
            plans = merged_plans;
        }
    }
    if request.options.strict_operator_order || !request.options.allow_replacement_sort {
        for plan in &mut plans {
            for slot_vec in [
                plan.rooms.trading.as_mut(),
                plan.rooms.manufacture.as_mut(),
                plan.rooms.power.as_mut(),
                plan.rooms.dormitory.as_mut(),
                plan.rooms.control.as_mut(),
                plan.rooms.meeting.as_mut(),
                plan.rooms.hire.as_mut(),
                plan.rooms.processing.as_mut(),
            ]
            .into_iter()
            .flatten()
            {
                for s in slot_vec.iter_mut() {
                    s.sort = false;
                }
            }
            if let Some(recycle_slots) = plan.rooms.recycle.as_mut() {
                for s in recycle_slots.iter_mut() {
                    s.sort = Some(false);
                }
            }
        }
    }

    if any_locked_in_cycle {
        lossy_notes.push(
            "标准 MAA 排班 JSON 不原生承载单干员宿舍锁元数据；已保留锁定干员并保护其不被 autofill 覆写。"
                .to_string(),
        );
    }

    let template = shift_blueprints[0]
        .template
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("custom");
    let ctx_meta = request
        .import_context
        .as_ref()
        .filter(|_| !request.preserve_fresh_candidates);
    let title = request
        .options
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            ctx_meta
                .and_then(|m| m.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("手动排班 · {template}"));
    let author = request
        .options
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            ctx_meta
                .and_then(|m| m.author.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let description = request
        .options
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            ctx_meta
                .and_then(|m| m.description.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| Some("由可露希尔基建终端手动排班生成".to_string()));
    let id = ctx_meta.and_then(|s| s.id);
    let building_type = ctx_meta.and_then(|s| s.building_type);
    let plan_times = ctx_meta
        .filter(|_| imported_all_mapped || plans.len() == ctx_meta.map_or(0, |c| c.plans.len()))
        .and_then(|s| s.plan_times.clone())
        .or_else(|| Some(format!("{}班", plans.len())));

    cancel.check()?;
    if request.options.include_preset_queue {
        preset::annotate_plans(&mut plans)?;
    }

    Ok((
        ContractMaaSchedule {
            author,
            title: Some(title),
            description,
            id,
            building_type,
            plan_times,
            plans,
        },
        lossy_notes,
        shift_to_plan_index,
        resolved_shifts,
    ))
}

fn parse_hhmm(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let (h, m) = trimmed.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let hours: u32 = h.parse().ok()?;
    let minutes: u32 = m.parse().ok()?;
    if hours >= 24 || minutes >= 60 {
        return None;
    }
    Some(hours * 60 + minutes)
}

fn format_hhmm(total_minutes: u32) -> String {
    let norm = total_minutes % MINUTES_PER_DAY;
    format!("{:02}:{:02}", norm / 60, norm % 60)
}

fn period_for_segment(start: u32, duration: u32) -> Vec<[String; 2]> {
    if duration >= MINUTES_PER_DAY {
        return vec![["00:00".to_string(), "23:59".to_string()]];
    }
    let end = (start + duration - 1) % MINUTES_PER_DAY;
    if start + duration <= MINUTES_PER_DAY {
        vec![[format_hhmm(start), format_hhmm(end)]]
    } else {
        vec![
            [format_hhmm(start), "23:59".to_string()],
            ["00:00".to_string(), format_hhmm(end)],
        ]
    }
}

fn resolve_manual_drones(
    blueprint: &BaseBlueprint,
    target_room_id: Option<&str>,
    shift_index: usize,
) -> Result<Option<ContractMaaDrones>> {
    let Some(target_id) = target_room_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let room = blueprint
        .rooms
        .iter()
        .find(|r| r.id.0 == target_id)
        .ok_or_else(|| {
            Error::msg(format!(
                "shift {} references unknown drone_target_room_id: {target_id}",
                shift_index + 1
            ))
        })?;
    let (maa_room_kind, target_kind) = match room.kind {
        FacilityKind::TradePost => ("trading", FacilityKind::TradePost),
        FacilityKind::Factory => ("manufacture", FacilityKind::Factory),
        other => {
            return Err(Error::msg(format!(
                "shift {} drone_target_room_id '{}' ({:?}) does not support drone acceleration",
                shift_index + 1,
                target_id,
                other
            )));
        }
    };
    let index = blueprint
        .rooms
        .iter()
        .filter(|r| r.kind == target_kind)
        .position(|r| r.id.0 == target_id)
        .map(|i| (i + 1) as u8)
        .ok_or_else(|| Error::msg(format!("failed to index drone target room {target_id}")))?;
    Ok(Some(ContractMaaDrones {
        enable: true,
        room: maa_room_kind.to_string(),
        index,
        rule: Some("all".to_string()),
        order: "pre".to_string(),
    }))
}

struct ImportedGroup {
    slots: Vec<Option<String>>,
    non_empty_names: Vec<String>,
}

fn extract_shift_groups(
    maa_groups: Option<&[ContractMaaGroup]>,
    cancel: &CancelToken,
) -> Result<HashMap<String, ImportedGroup>> {
    let mut map = HashMap::new();
    let Some(groups) = maa_groups else {
        return Ok(map);
    };
    for (item_idx, group) in groups.iter().enumerate() {
        if (item_idx & 63) == 0 {
            cancel.check()?;
        }
        let name = group.name.trim();
        if name.is_empty() {
            continue;
        }
        let mut slots = Vec::with_capacity(group.operators.len());
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut non_empty_names: Vec<String> = Vec::new();
        for opt in &group.operators {
            let member = opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref m) = member {
                if seen_names.insert(m.clone()) {
                    non_empty_names.push(m.clone());
                }
            }
            slots.push(member);
        }
        map.insert(
            name.to_string(),
            ImportedGroup {
                slots,
                non_empty_names,
            },
        );
    }
    Ok(map)
}

struct ScannedImportedSlots<'a> {
    trimmed_slots: Vec<Option<&'a str>>,
    detailed_slots: Vec<(usize, &'a str, u8)>,
}

fn scan_imported_non_group_slots<'a>(
    imp_ops: &'a [Option<ContractMaaOperatorEntry>],
    cancel: &CancelToken,
) -> Result<ScannedImportedSlots<'a>> {
    let mut trimmed_slots = Vec::with_capacity(imp_ops.len());
    let mut detailed_slots = Vec::new();
    for (idx, opt) in imp_ops.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        let trimmed = opt
            .as_ref()
            .map(entry_name)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (
            Some(name),
            Some(ContractMaaOperatorEntry::Detailed(ContractMaaDetailedOperator {
                skill: Some(skill),
                ..
            })),
        ) = (trimmed, opt.as_ref())
        {
            detailed_slots.push((idx, name, *skill));
        }
        trimmed_slots.push(trimmed);
    }
    while trimmed_slots.last().is_some_and(Option::is_none) {
        trimmed_slots.pop();
    }
    Ok(ScannedImportedSlots {
        trimmed_slots,
        detailed_slots,
    })
}

fn trimmed_slot_slice_checked<'a>(
    slots: impl IntoIterator<Item = Option<&'a str>>,
    cancel: &CancelToken,
) -> Result<Vec<Option<&'a str>>> {
    let mut out = Vec::new();
    for (idx, opt) in slots.into_iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        out.push(opt.map(str::trim).filter(|s| !s.is_empty()));
    }
    while out.last().is_some_and(Option::is_none) {
        out.pop();
    }
    Ok(out)
}

fn occupied_entries_equal_trimmed(
    occupied: &[(usize, String)],
    trimmed: &[Option<&str>],
    cancel: &CancelToken,
) -> Result<bool> {
    let Some(&(last_idx, _)) = occupied.last() else {
        return Ok(trimmed.is_empty());
    };
    if trimmed.len() != last_idx + 1 {
        return Ok(false);
    }
    for (idx, name) in occupied {
        if trimmed.get(*idx).copied().flatten() != Some(name.as_str()) {
            return Ok(false);
        }
    }
    let mut some_count = 0usize;
    for (idx, slot) in trimmed.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        if slot.is_some() {
            some_count += 1;
        }
    }
    Ok(some_count == occupied.len())
}

struct ImportedGroupMatch<'a> {
    selected_slots: Vec<Option<String>>,
    candidate_occupied_slots: HashSet<usize>,
    candidate_members: Vec<&'a ImportedGroup>,
    has_unknown_group: bool,
}

#[allow(clippy::too_many_arguments)]
fn match_imported_group<'a>(
    imp_operators: &[Option<ContractMaaOperatorEntry>],
    imported_groups: &'a HashMap<String, ImportedGroup>,
    baseline_operators: Option<&[Option<ContractMaaOperatorEntry>]>,
    baseline_uses_groups: Option<bool>,
    baseline_room_ops: Option<&[Option<String>]>,
    occupied_entries: &[(usize, String)],
    capacity: usize,
    cancel: &CancelToken,
) -> Result<Option<ImportedGroupMatch<'a>>> {
    let mut group_names: Vec<&str> = Vec::new();
    let mut seen_groups: HashSet<&str> = HashSet::new();
    for (idx, opt) in imp_operators.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        if let Some(name) = opt
            .as_ref()
            .map(entry_name)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if seen_groups.insert(name) {
                group_names.push(name);
            }
        }
    }
    if group_names.is_empty() {
        return Ok(occupied_entries.is_empty().then(|| ImportedGroupMatch {
            selected_slots: Vec::new(),
            candidate_occupied_slots: HashSet::new(),
            candidate_members: Vec::new(),
            has_unknown_group: false,
        }));
    }
    let cand_groups: Vec<&'a ImportedGroup> = group_names
        .iter()
        .filter_map(|gname| imported_groups.get(*gname))
        .collect();
    if cand_groups.is_empty() {
        return Ok(None);
    }
    let has_unknown_group = cand_groups.len() != group_names.len();
    if let Some(base_room_ops) = baseline_room_ops {
        let base_room_trimmed = trimmed_slot_slice_checked(
            base_room_ops
                .iter()
                .take(capacity)
                .map(|opt| opt.as_deref()),
            cancel,
        )?;
        if !occupied_entries_equal_trimmed(occupied_entries, &base_room_trimmed, cancel)? {
            return Ok(None);
        }
    }
    let find_matching_candidate_slots = || -> Result<Option<Vec<Option<&'a str>>>> {
        for (g_idx, group) in cand_groups.iter().enumerate() {
            if (g_idx & 63) == 0 {
                cancel.check()?;
            }
            let slots = trimmed_slot_slice_checked(
                group.slots.iter().take(capacity).map(|opt| opt.as_deref()),
                cancel,
            )?;
            if occupied_entries_equal_trimmed(occupied_entries, &slots, cancel)? {
                return Ok(Some(slots));
            }
        }
        Ok(None)
    };
    let expected_slots: Vec<Option<&str>> = if let Some(base_ops) = baseline_operators {
        if baseline_uses_groups != Some(true) {
            let base_slots = trimmed_slot_slice_checked(
                base_ops
                    .iter()
                    .take(capacity)
                    .map(|opt| opt.as_ref().map(entry_name)),
                cancel,
            )?;
            let mut matches_any_candidate = false;
            for (g_idx, group) in cand_groups.iter().enumerate() {
                if (g_idx & 63) == 0 {
                    cancel.check()?;
                }
                if trimmed_slot_slice_checked(
                    group.slots.iter().take(capacity).map(|opt| opt.as_deref()),
                    cancel,
                )? == base_slots
                {
                    matches_any_candidate = true;
                    break;
                }
            }
            if !matches_any_candidate {
                return Ok(None);
            }
            base_slots
        } else {
            let Some(matched) = find_matching_candidate_slots()? else {
                return Ok(None);
            };
            matched
        }
    } else {
        let Some(matched) = find_matching_candidate_slots()? else {
            return Ok(None);
        };
        matched
    };
    if !occupied_entries_equal_trimmed(occupied_entries, &expected_slots, cancel)? {
        return Ok(None);
    }
    let mut candidate_occupied_slots = HashSet::new();
    for (g_idx, group) in cand_groups.iter().enumerate() {
        if (g_idx & 63) == 0 {
            cancel.check()?;
        }
        for (idx, opt) in group.slots.iter().take(capacity).enumerate() {
            if opt.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
                candidate_occupied_slots.insert(idx);
            }
        }
    }
    Ok(Some(ImportedGroupMatch {
        selected_slots: expected_slots
            .into_iter()
            .map(|opt| opt.map(str::to_string))
            .collect(),
        candidate_occupied_slots,
        candidate_members: cand_groups,
        has_unknown_group,
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_manual_maa_rooms(
    blueprint: &BaseBlueprint,
    shift: &ContractScheduleExportShiftInput,
    resolved_shift: &ResolvedShift,
    active_bed_locks: Option<&BTreeMap<(String, usize), EffectiveDormBedLock>>,
    cycle: u8,
    shift_index: usize,
    locked_in_shift: &BTreeSet<String>,
    imported_plan: Option<&ImportedMaaPlan>,
    baseline_plan: Option<&ImportedMaaPlan>,
    baseline_rooms: Option<&[ContractScheduleImportRoomBaseline]>,
    source_kind: ScheduleExportSourceKind,
    preserve_fresh_candidates: bool,
    strict_operator_order: bool,
    allow_replacement_sort: bool,
    enforce_maa_dorm_lock_fidelity: bool,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<(ContractMaaRooms, bool)> {
    let mut rooms = ContractMaaRooms::default();
    let mut had_lock = false;
    let imported_groups = extract_shift_groups(shift.maa_groups.as_deref(), cancel)?;
    let mut locked_dorm_by_op: HashMap<String, String> = HashMap::new();
    for dorm in &resolved_shift.dorm_rooms {
        for (_, op) in dorm.locked_operator_slots() {
            locked_dorm_by_op.insert(op.to_string(), dorm.room_id.clone());
        }
    }
    let displaced_room_ids: HashSet<&str> = resolved_shift
        .displaced_assignments
        .iter()
        .map(|d| d.from_room_id.as_str())
        .collect();

    let mut group_indices: BTreeMap<&'static str, usize> = BTreeMap::new();

    for room in &blueprint.rooms {
        let assignment = find_shift_room(shift, &room.id.0);
        let baseline_room =
            baseline_rooms.and_then(|list| list.iter().find(|b| b.room_id == room.id.0));
        if room.kind == FacilityKind::Recycle {
            let recycle_idx = *group_indices.get("recycle").unwrap_or(&0);
            group_indices.insert("recycle", recycle_idx + 1);
            let capacity = room.operator_capacity();
            let occupied_entries: Vec<(usize, String)> = resolved_shift
                .work_room(&room.id.0)
                .map(|rw| {
                    rw.slots
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, op)| op.as_ref().map(|name| (idx, name.clone())))
                        .collect()
                })
                .unwrap_or_default();
            let has_ops = !occupied_entries.is_empty();
            let has_meta = assignment.is_some_and(|a| {
                a.autofill == Some(true)
                    || (a.autofill != Some(false) && !a.autofill_slots.is_empty())
                    || !a.candidates.is_empty()
                    || a.skip
                    || a.use_groups == Some(true)
            });
            let imported_slot = imported_plan
                .and_then(|p| p.rooms.recycle.as_ref())
                .and_then(|v| v.get(recycle_idx));
            if has_ops || has_meta {
                let baseline_slot = baseline_plan
                    .and_then(|p| p.rooms.recycle.as_ref())
                    .and_then(|v| v.get(recycle_idx));
                let slot = build_recycle_slot(
                    &room.id.0,
                    shift_index,
                    capacity,
                    assignment,
                    occupied_entries,
                    locked_in_shift,
                    imported_slot,
                    baseline_slot,
                    baseline_room,
                    preserve_fresh_candidates,
                    strict_operator_order,
                    allow_replacement_sort,
                    &imported_groups,
                    lossy_notes,
                    cancel,
                )?;
                rooms.recycle = Some(vec![slot]);
            } else {
                if let Some(imp) = imported_slot {
                    if imp.use_operator_groups != Some(true) {
                        collect_lost_detailed_slot_notes(
                            &imp.operators,
                            &HashSet::new(),
                            &room.id.0,
                            shift_index,
                            lossy_notes,
                            cancel,
                        )?;
                    }
                    let lost_fields = collect_recycle_lost_fields(imp, cancel)?;
                    if !lost_fields.is_empty() {
                        lossy_notes.push(format!(
                            "班次 {} {} 当班未启用或已清空导出，原导入 recycle[{}] 的以下配置未保留：{}。",
                            shift_index + 1,
                            room.id.0,
                            recycle_idx,
                            lost_fields.join("、")
                        ));
                    }
                }
                if shift.empty_recycle {
                    rooms.recycle = Some(Vec::new());
                }
            }
            continue;
        }

        if room.kind == FacilityKind::TrainingRoom {
            let resolved_work = resolved_shift.work_room(&room.id.0);
            let trainee = resolved_work.and_then(|rw| rw.slots.first().and_then(|o| o.clone()));
            let trainer = resolved_work.and_then(|rw| rw.slots.get(1).and_then(|o| o.clone()));
            let imported_training = imported_plan
                .and_then(|p| p.rooms.training.as_ref())
                .and_then(|v| v.first());
            let explicit_skip = assignment.map(|a| a.skip);
            let effective_skip = explicit_skip
                .filter(|&s| s)
                .or_else(|| imported_training.and_then(|t| t.skip));
            if trainee.is_some()
                || trainer.is_some()
                || explicit_skip == Some(true)
                || imported_training.and_then(|t| t.skip) == Some(true)
            {
                let mut filtered_training_locked: Vec<String> = Vec::new();
                let mut merge_candidates =
                    |primary: Option<String>, orig: Option<&[String]>| match primary {
                        Some(p) => {
                            let mut list = vec![p.clone()];
                            if let Some(orig_list) = orig {
                                for raw_name in orig_list.iter().skip(1) {
                                    let name = raw_name.trim();
                                    if name.is_empty() || name == p {
                                        continue;
                                    }
                                    if locked_in_shift.contains(name) {
                                        if !filtered_training_locked.iter().any(|x| x == name) {
                                            filtered_training_locked.push(name.to_string());
                                        }
                                        continue;
                                    }
                                    if !list.iter().any(|x| x == name) {
                                        list.push(name.to_string());
                                    }
                                }
                            }
                            Some(list)
                        }
                        None => Some(Vec::new()),
                    };
                let trainer_empty = trainer.is_none();
                let trainee_empty = trainee.is_none();
                let operators_a = merge_candidates(
                    trainer,
                    imported_training.and_then(|t| t.operators_a.as_deref()),
                );
                let operators_b = merge_candidates(
                    trainee,
                    imported_training.and_then(|t| t.operators_b.as_deref()),
                );
                if let Some(imp) = imported_training {
                    let mut dropped_fields: Vec<&'static str> = Vec::new();
                    if trainer_empty
                        && imp
                            .operators_a
                            .as_ref()
                            .is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()))
                    {
                        dropped_fields.push("operatorsA");
                    }
                    if trainee_empty
                        && imp
                            .operators_b
                            .as_ref()
                            .is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()))
                    {
                        dropped_fields.push("operatorsB");
                    }
                    if explicit_skip == Some(false) && imp.skip == Some(true) {
                        dropped_fields.push("skip");
                    }
                    if !dropped_fields.is_empty() {
                        lossy_notes.push(format!(
                            "班次 {} {} 因对应槽位已清空或覆写，原导入 training[0] 的以下配置未保留：{}。",
                            shift_index + 1,
                            room.id.0,
                            dropped_fields.join("、")
                        ));
                    }
                }
                if !filtered_training_locked.is_empty() {
                    lossy_notes.push(format!(
                        "班次 {} {} 的候补名单（operatorsA/operatorsB）包含当班宿舍锁定干员（{}），已从导出候补名单中移除以防冲突。",
                        shift_index + 1,
                        room.id.0,
                        filtered_training_locked.join("、")
                    ));
                }
                rooms.training = Some(vec![ContractMaaTrainingSlot {
                    operators_a,
                    operators_b,
                    skip: effective_skip,
                }]);
            } else if imported_plan.is_some_and(|p| p.rooms.training.is_some()) {
                if let Some(imp) = imported_training {
                    let lost_fields = collect_training_lost_fields(imp, cancel)?;
                    if !lost_fields.is_empty() {
                        lossy_notes.push(format!(
                            "班次 {} {} 当班未启用或已清空导出，原导入 training[0] 的以下配置未保留：{}。",
                            shift_index + 1,
                            room.id.0,
                            lost_fields.join("、")
                        ));
                    }
                }
                rooms.training = Some(Vec::new());
            }
            continue;
        }

        let Some(group_key) = maa_group_key(room.kind) else {
            continue;
        };
        let group_idx = *group_indices.get(group_key).unwrap_or(&0);
        group_indices.insert(group_key, group_idx + 1);

        let imported_slot = imported_room_slot(imported_plan, group_key, group_idx);
        let baseline_slot = imported_room_slot(baseline_plan, group_key, group_idx);

        let (slot, room_locked) = build_standard_room_slot(
            room,
            assignment,
            resolved_shift.work_room(&room.id.0),
            resolved_shift.dorm_room(&room.id.0),
            active_bed_locks,
            displaced_room_ids.contains(room.id.0.as_str()),
            cycle,
            shift_index,
            locked_in_shift,
            &locked_dorm_by_op,
            imported_slot,
            baseline_slot,
            baseline_room,
            source_kind,
            preserve_fresh_candidates,
            strict_operator_order,
            allow_replacement_sort,
            enforce_maa_dorm_lock_fidelity,
            &imported_groups,
            lossy_notes,
            cancel,
        )?;
        if room_locked {
            had_lock = true;
        }

        let target_vec = match group_key {
            "trading" => rooms.trading.get_or_insert_with(Vec::new),
            "manufacture" => rooms.manufacture.get_or_insert_with(Vec::new),
            "power" => rooms.power.get_or_insert_with(Vec::new),
            "dormitory" => rooms.dormitory.get_or_insert_with(Vec::new),
            "control" => rooms.control.get_or_insert_with(Vec::new),
            "meeting" => rooms.meeting.get_or_insert_with(Vec::new),
            "hire" => rooms.hire.get_or_insert_with(Vec::new),
            "processing" => rooms.processing.get_or_insert_with(Vec::new),
            _ => continue,
        };
        target_vec.push(slot);
    }

    if let Some(imp_plan) = imported_plan {
        for (group_key, slots_opt) in [
            ("control", imp_plan.rooms.control.as_deref()),
            ("trading", imp_plan.rooms.trading.as_deref()),
            ("manufacture", imp_plan.rooms.manufacture.as_deref()),
            ("power", imp_plan.rooms.power.as_deref()),
            ("dormitory", imp_plan.rooms.dormitory.as_deref()),
            ("hire", imp_plan.rooms.hire.as_deref()),
            ("meeting", imp_plan.rooms.meeting.as_deref()),
            ("processing", imp_plan.rooms.processing.as_deref()),
        ] {
            let consumed = *group_indices.get(group_key).unwrap_or(&0);
            if let Some(slots) = slots_opt {
                for (imp_room_idx, imp_slot) in slots.iter().enumerate().skip(consumed) {
                    if (imp_room_idx & 63) == 0 {
                        cancel.check()?;
                    }
                    let room_label = format!("{group_key}[{imp_room_idx}]");
                    collect_lost_detailed_slot_notes(
                        &imp_slot.operators,
                        &HashSet::new(),
                        &room_label,
                        shift_index,
                        lossy_notes,
                        cancel,
                    )?;
                    collect_unmapped_standard_room_config_note(
                        imp_slot,
                        group_key,
                        imp_room_idx,
                        shift_index,
                        lossy_notes,
                        cancel,
                    )?;
                }
            }
        }
        let consumed_recycle = *group_indices.get("recycle").unwrap_or(&0);
        if let Some(recycle_slots) = imp_plan.rooms.recycle.as_deref() {
            for (imp_room_idx, imp_slot) in recycle_slots.iter().enumerate().skip(consumed_recycle)
            {
                if (imp_room_idx & 63) == 0 {
                    cancel.check()?;
                }
                let room_label = format!("recycle[{imp_room_idx}]");
                collect_lost_detailed_slot_notes(
                    &imp_slot.operators,
                    &HashSet::new(),
                    &room_label,
                    shift_index,
                    lossy_notes,
                    cancel,
                )?;
                collect_unmapped_recycle_room_config_note(
                    imp_slot,
                    imp_room_idx,
                    shift_index,
                    lossy_notes,
                    cancel,
                )?;
            }
        }
        let consumed_training = usize::from(
            blueprint
                .rooms
                .iter()
                .any(|r| r.kind == FacilityKind::TrainingRoom),
        );
        if let Some(training_slots) = imp_plan.rooms.training.as_deref() {
            for (imp_room_idx, imp_slot) in
                training_slots.iter().enumerate().skip(consumed_training)
            {
                if (imp_room_idx & 63) == 0 {
                    cancel.check()?;
                }
                collect_unmapped_training_room_config_note(
                    imp_slot,
                    imp_room_idx,
                    shift_index,
                    lossy_notes,
                    cancel,
                )?;
            }
        }
    }

    if rooms.recycle.is_none() && shift.empty_recycle {
        rooms.recycle = Some(Vec::new());
    }

    Ok((rooms, had_lock))
}

fn imported_room_slot<'a>(
    plan: Option<&'a ImportedMaaPlan>,
    group_key: &str,
    group_idx: usize,
) -> Option<&'a ImportedMaaRoomSlot> {
    plan.and_then(|p| {
        let vec_ref = match group_key {
            "trading" => p.rooms.trading.as_ref(),
            "manufacture" => p.rooms.manufacture.as_ref(),
            "power" => p.rooms.power.as_ref(),
            "dormitory" => p.rooms.dormitory.as_ref(),
            "control" => p.rooms.control.as_ref(),
            "meeting" => p.rooms.meeting.as_ref(),
            "hire" => p.rooms.hire.as_ref(),
            "processing" => p.rooms.processing.as_ref(),
            _ => None,
        };
        vec_ref.and_then(|v| v.get(group_idx))
    })
}

fn maa_group_key(kind: FacilityKind) -> Option<&'static str> {
    match kind {
        FacilityKind::ControlCenter => Some("control"),
        FacilityKind::TradePost => Some("trading"),
        FacilityKind::Factory => Some("manufacture"),
        FacilityKind::PowerPlant => Some("power"),
        FacilityKind::Dormitory => Some("dormitory"),
        FacilityKind::Office => Some("hire"),
        FacilityKind::MeetingRoom => Some("meeting"),
        FacilityKind::Workshop => Some("processing"),
        FacilityKind::Recycle => Some("recycle"),
        FacilityKind::TrainingRoom => None,
    }
}

fn manual_room_capacity(room: &crate::layout::RoomBlueprint) -> usize {
    match room.kind {
        FacilityKind::Dormitory => room.dorm_bed_count().clamp(1, 5) as usize,
        FacilityKind::ControlCenter => room.level.clamp(1, 5) as usize,
        FacilityKind::TradePost | FacilityKind::Factory => room.level.clamp(1, 3) as usize,
        FacilityKind::MeetingRoom | FacilityKind::TrainingRoom => 2,
        FacilityKind::Recycle => crate::layout::recycle_operator_capacity(room.level),
        _ => 1,
    }
}

pub(crate) fn normalize_occupied_slots<T>(
    occupied_entries: Vec<(usize, T)>,
    capacity: usize,
) -> (Vec<Option<T>>, bool) {
    let fits_positionally = occupied_entries.iter().all(|(idx, _)| *idx < capacity);
    if fits_positionally {
        let max_occ = occupied_entries
            .iter()
            .map(|(i, _)| *i + 1)
            .max()
            .unwrap_or(0);
        let mut slots: Vec<Option<T>> = std::iter::repeat_with(|| None).take(max_occ).collect();
        for (idx, item) in occupied_entries {
            slots[idx] = Some(item);
        }
        (slots, true)
    } else {
        let slots = occupied_entries
            .into_iter()
            .map(|(_, item)| Some(item))
            .collect();
        (slots, false)
    }
}

fn collect_lost_detailed_slots_from_scanned(
    detailed_slots: &[(usize, &str, u8)],
    reused_imp_indices: &HashSet<usize>,
    room_id: &str,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<()> {
    for (scan_pos, &(imp_idx, trimmed, skill)) in detailed_slots.iter().enumerate() {
        if (scan_pos & 255) == 0 {
            cancel.check()?;
        }
        if reused_imp_indices.contains(&imp_idx) {
            continue;
        }
        lossy_notes.push(format!(
            "班次 {} {} 槽位 {} 原导入干员「{}」的技能配置（skill={}）因槽位变更已无法保留。",
            shift_index + 1,
            room_id,
            imp_idx + 1,
            trimmed,
            skill
        ));
    }
    Ok(())
}

fn collect_lost_detailed_slot_notes(
    imported_slot_ops: &[Option<ContractMaaOperatorEntry>],
    reused_imp_indices: &HashSet<usize>,
    room_id: &str,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<()> {
    for (imp_idx, opt_entry) in imported_slot_ops.iter().enumerate() {
        if (imp_idx & 255) == 0 {
            cancel.check()?;
        }
        if reused_imp_indices.contains(&imp_idx) {
            continue;
        }
        if let Some(ContractMaaOperatorEntry::Detailed(ContractMaaDetailedOperator {
            name,
            skill: Some(skill),
        })) = opt_entry
        {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                lossy_notes.push(format!(
                    "班次 {} {} 槽位 {} 原导入干员「{}」的技能配置（skill={}）因槽位变更已无法保留。",
                    shift_index + 1,
                    room_id,
                    imp_idx + 1,
                    trimmed,
                    skill
                ));
            }
        }
    }
    Ok(())
}

fn push_unmapped_room_config_note(
    group_key: &str,
    imp_room_idx: usize,
    shift_index: usize,
    lost_fields: &[&str],
    lossy_notes: &mut Vec<String>,
) {
    if lost_fields.is_empty() {
        return;
    }
    lossy_notes.push(format!(
        "班次 {} 未映射的导入房间 {}[{}] 因当前基建布局无对应房间已省略，以下配置未保留：{}。",
        shift_index + 1,
        group_key,
        imp_room_idx,
        lost_fields.join("、")
    ));
}

fn has_non_empty_entry_checked(
    operators: &[Option<ContractMaaOperatorEntry>],
    cancel: &CancelToken,
) -> Result<bool> {
    for (idx, opt) in operators.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        if let Some(entry) = opt {
            if !entry_name(entry).trim().is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn has_non_empty_string_checked(values: &[String], cancel: &CancelToken) -> Result<bool> {
    for (idx, s) in values.iter().enumerate() {
        if (idx & 255) == 0 {
            cancel.check()?;
        }
        if !s.trim().is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_unmapped_standard_room_config_note(
    imp_slot: &ImportedMaaRoomSlot,
    group_key: &str,
    imp_room_idx: usize,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<()> {
    let mut lost_fields: Vec<&'static str> = Vec::new();
    if has_non_empty_entry_checked(&imp_slot.operators, cancel)? {
        lost_fields.push("operators");
    }
    if imp_slot.product.as_ref().is_some_and(|v| !v.is_null()) {
        lost_fields.push("product");
    }
    if imp_slot.skip == Some(true) {
        lost_fields.push("skip");
    }
    if imp_slot.sort == Some(false) {
        lost_fields.push("sort");
    }
    if imp_slot.autofill == Some(true)
        || (group_key == "dormitory" && imp_slot.autofill == Some(false))
    {
        lost_fields.push("autofill");
    }
    if imp_slot
        .autofill_slots
        .as_ref()
        .is_some_and(|v| !v.is_empty())
    {
        lost_fields.push("autofill_slots");
    }
    if let Some(candidates) = imp_slot.candidates.as_deref() {
        if has_non_empty_string_checked(candidates, cancel)? {
            lost_fields.push("candidates");
        }
    }
    if imp_slot.use_operator_groups == Some(true) {
        lost_fields.push("use_operator_groups");
    }
    push_unmapped_room_config_note(
        group_key,
        imp_room_idx,
        shift_index,
        &lost_fields,
        lossy_notes,
    );
    Ok(())
}

fn collect_recycle_lost_fields(
    imp_slot: &ImportedMaaRecycleSlot,
    cancel: &CancelToken,
) -> Result<Vec<&'static str>> {
    let mut lost_fields: Vec<&'static str> = Vec::new();
    if has_non_empty_entry_checked(&imp_slot.operators, cancel)? {
        lost_fields.push("operators");
    }
    if imp_slot.skip == Some(true) {
        lost_fields.push("skip");
    }
    if imp_slot.sort == Some(false) {
        lost_fields.push("sort");
    }
    if imp_slot.autofill == Some(true) {
        lost_fields.push("autofill");
    }
    if let Some(candidates) = imp_slot.candidates.as_deref() {
        if has_non_empty_string_checked(candidates, cancel)? {
            lost_fields.push("candidates");
        }
    }
    if imp_slot.use_operator_groups == Some(true) {
        lost_fields.push("use_operator_groups");
    }
    Ok(lost_fields)
}

fn collect_unmapped_recycle_room_config_note(
    imp_slot: &ImportedMaaRecycleSlot,
    imp_room_idx: usize,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<()> {
    let lost_fields = collect_recycle_lost_fields(imp_slot, cancel)?;
    push_unmapped_room_config_note(
        "recycle",
        imp_room_idx,
        shift_index,
        &lost_fields,
        lossy_notes,
    );
    Ok(())
}

fn collect_training_lost_fields(
    imp_slot: &ImportedMaaTrainingSlot,
    cancel: &CancelToken,
) -> Result<Vec<&'static str>> {
    let mut lost_fields: Vec<&'static str> = Vec::new();
    if let Some(ops_a) = imp_slot.operators_a.as_deref() {
        if has_non_empty_string_checked(ops_a, cancel)? {
            lost_fields.push("operatorsA");
        }
    }
    if let Some(ops_b) = imp_slot.operators_b.as_deref() {
        if has_non_empty_string_checked(ops_b, cancel)? {
            lost_fields.push("operatorsB");
        }
    }
    if imp_slot.skip == Some(true) {
        lost_fields.push("skip");
    }
    Ok(lost_fields)
}

fn collect_unmapped_training_room_config_note(
    imp_slot: &ImportedMaaTrainingSlot,
    imp_room_idx: usize,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<()> {
    let lost_fields = collect_training_lost_fields(imp_slot, cancel)?;
    push_unmapped_room_config_note(
        "training",
        imp_room_idx,
        shift_index,
        &lost_fields,
        lossy_notes,
    );
    Ok(())
}

fn resolve_non_group_entries(
    occupied_entries: &[(usize, String)],
    imported_slot_ops: Option<&[Option<ContractMaaOperatorEntry>]>,
    scanned_detailed_slots: Option<&[(usize, &str, u8)]>,
    room_id: &str,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<Vec<(usize, ContractMaaOperatorEntry)>> {
    let mut reused_imp_indices: HashSet<usize> = HashSet::new();
    let resolved = occupied_entries
        .iter()
        .map(|(idx, expected_name)| {
            let reused = imported_slot_ops.and_then(|ops| {
                ops.get(*idx).and_then(|opt| opt.as_ref()).filter(|e| {
                    let name = entry_name(e).trim();
                    !name.is_empty() && name == expected_name
                })
            });
            let entry = match reused {
                Some(e) => {
                    reused_imp_indices.insert(*idx);
                    e.clone()
                }
                None => ContractMaaOperatorEntry::Name(expected_name.clone()),
            };
            (*idx, entry)
        })
        .collect();

    if let Some(detailed_slots) = scanned_detailed_slots {
        collect_lost_detailed_slots_from_scanned(
            detailed_slots,
            &reused_imp_indices,
            room_id,
            shift_index,
            lossy_notes,
            cancel,
        )?;
    } else if let Some(ops) = imported_slot_ops {
        collect_lost_detailed_slot_notes(
            ops,
            &reused_imp_indices,
            room_id,
            shift_index,
            lossy_notes,
            cancel,
        )?;
    }

    Ok(resolved)
}

#[allow(clippy::too_many_arguments)]
fn build_standard_room_slot(
    room: &crate::layout::RoomBlueprint,
    assignment: Option<&ContractScheduleExportRoomInput>,
    resolved_work: Option<&ResolvedWorkRoom>,
    resolved_dorm: Option<&ResolvedDormRoom>,
    active_bed_locks: Option<&BTreeMap<(String, usize), EffectiveDormBedLock>>,
    room_was_displaced: bool,
    cycle: u8,
    shift_index: usize,
    locked_in_shift: &BTreeSet<String>,
    locked_dorm_by_op: &HashMap<String, String>,
    imported_slot: Option<&ImportedMaaRoomSlot>,
    baseline_slot: Option<&ImportedMaaRoomSlot>,
    baseline_room: Option<&ContractScheduleImportRoomBaseline>,
    source_kind: ScheduleExportSourceKind,
    preserve_fresh_candidates: bool,
    strict_operator_order: bool,
    allow_replacement_sort: bool,
    enforce_maa_dorm_lock_fidelity: bool,
    imported_groups: &HashMap<String, ImportedGroup>,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<(ContractMaaRoomSlot, bool)> {
    let capacity = manual_room_capacity(room);
    let raw_slots = assignment.map(|a| a.slots.as_slice()).unwrap_or(&[]);
    let is_dorm = room.kind == FacilityKind::Dormitory;
    let occupied_entries: Vec<(usize, String)> = if is_dorm {
        resolved_dorm
            .map(|rd| {
                rd.slots
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, slot)| slot.operator().map(|op| (idx, op.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        resolved_work
            .map(|rw| {
                rw.slots
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, opt)| opt.as_ref().map(|op| (idx, op.clone())))
                    .collect()
            })
            .unwrap_or_default()
    };
    let primary_names: Vec<String> = occupied_entries
        .iter()
        .map(|(_, name)| name.clone())
        .collect();

    let locked_empty_slots: Vec<usize> = if is_dorm {
        resolved_dorm
            .map(ResolvedDormRoom::locked_empty_slots)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let typed_locked_occupied_slots: Vec<(usize, &str)> = if is_dorm {
        active_bed_locks
            .map(|locks| {
                locks
                    .iter()
                    .filter_map(|((lock_room, slot_idx), bed_lock)| {
                        if lock_room != &room.id.0
                            || bed_lock.source == DormLockSource::LegacyStringLock
                        {
                            return None;
                        }
                        match &bed_lock.target {
                            CanonicalDormLockTarget::Operator(op) => Some((*slot_idx, op.as_str())),
                            CanonicalDormLockTarget::Empty => None,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let has_any_typed_lock =
        is_dorm && (!locked_empty_slots.is_empty() || !typed_locked_occupied_slots.is_empty());
    let locked_in_room: Vec<&str> = if is_dorm {
        primary_names
            .iter()
            .map(String::as_str)
            .filter(|name| locked_in_shift.contains(*name))
            .collect()
    } else {
        Vec::new()
    };
    let has_locked = is_dorm && resolved_dorm.is_some_and(ResolvedDormRoom::has_any_lock);

    let imp_uses_groups = imported_slot.is_some_and(|imp| imp.use_operator_groups == Some(true));
    let want_groups = assignment
        .and_then(|a| a.use_groups)
        .unwrap_or(imp_uses_groups);

    let matched_group: Option<ImportedGroupMatch<'_>> = match imported_slot {
        Some(imp) if imp.use_operator_groups == Some(true) => match_imported_group(
            &imp.operators,
            imported_groups,
            baseline_slot.map(|b| b.operators.as_slice()),
            baseline_slot.and_then(|b| b.use_operator_groups),
            baseline_room.map(|b| b.operators.as_slice()),
            &occupied_entries,
            capacity,
            cancel,
        )?,
        _ => None,
    };
    let scanned_imp = match imported_slot {
        Some(imp) if imp.use_operator_groups != Some(true) => {
            Some(scan_imported_non_group_slots(&imp.operators, cancel)?)
        }
        _ => None,
    };
    let imported_matches = if imp_uses_groups {
        matched_group.is_some()
    } else if let Some(ref scanned) = scanned_imp {
        occupied_entries_equal_trimmed(&occupied_entries, &scanned.trimmed_slots, cancel)?
    } else {
        false
    };

    let mut had_imported_explicit_autofill_slots = false;
    let raw_autofill_slots: Vec<usize> = if let Some(rd) = resolved_dorm.filter(|_| is_dorm) {
        if rd.had_explicit_autofill_slots {
            rd.effective_autofill_slots.clone()
        } else if baseline_room.is_none()
            && assignment.is_none_or(|a| a.autofill != Some(false))
            && !preserve_fresh_candidates
        {
            let imp_slots = imported_slot
                .and_then(|s| s.autofill_slots.as_ref())
                .cloned()
                .unwrap_or_default();
            if !imp_slots.is_empty() {
                had_imported_explicit_autofill_slots = true;
            }
            let mut valid: Vec<usize> = imp_slots
                .into_iter()
                .filter(|&raw_idx| {
                    raw_idx < rd.capacity
                        && matches!(
                            rd.slots[raw_idx],
                            ResolvedDormSlot::Empty | ResolvedDormSlot::AutofillOpen
                        )
                })
                .collect();
            valid.sort_unstable();
            valid.dedup();
            valid
        } else {
            Vec::new()
        }
    } else {
        let source_slots: Vec<usize> = if let Some(a) = assignment {
            if !a.autofill_slots.is_empty() {
                a.autofill_slots.clone()
            } else if baseline_room.is_none()
                && a.autofill != Some(false)
                && !preserve_fresh_candidates
            {
                imported_slot
                    .and_then(|s| s.autofill_slots.as_ref())
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        } else if !preserve_fresh_candidates {
            imported_slot
                .and_then(|s| s.autofill_slots.as_ref())
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut valid: Vec<usize> = Vec::new();
        for (idx, raw_idx) in source_slots.into_iter().enumerate() {
            if (idx & 255) == 0 {
                cancel.check()?;
            }
            let slot_empty = resolved_work
                .and_then(|rw| rw.slots.get(raw_idx))
                .map(|o| o.is_none())
                .unwrap_or(true);
            if raw_idx < capacity && slot_empty {
                valid.push(raw_idx);
            }
        }
        valid.sort_unstable();
        valid.dedup();
        valid
    };

    let group_autofill_conflict = matched_group.as_ref().is_some_and(|m| {
        raw_autofill_slots
            .iter()
            .any(|idx| m.candidate_occupied_slots.contains(idx))
    });
    let mut group_dorm_lock_conflict = false;
    if !locked_in_shift.is_empty() || has_any_typed_lock {
        if let Some(ref m) = matched_group {
            if m.has_unknown_group {
                group_dorm_lock_conflict = true;
            } else {
                for (g_idx, group) in m.candidate_members.iter().enumerate() {
                    if (g_idx & 63) == 0 {
                        cancel.check()?;
                    }
                    let missing_room_lock = is_dorm
                        && locked_in_room.iter().any(|locked| {
                            !group
                                .slots
                                .iter()
                                .take(capacity)
                                .any(|opt| opt.as_deref().map(str::trim) == Some(*locked))
                        });
                    let violates_empty_lock = is_dorm
                        && locked_empty_slots.iter().any(|&empty_idx| {
                            group
                                .slots
                                .get(empty_idx)
                                .and_then(|opt| opt.as_deref())
                                .map(str::trim)
                                .is_some_and(|s| !s.is_empty())
                        });
                    let violates_typed_slot_lock = is_dorm
                        && typed_locked_occupied_slots
                            .iter()
                            .any(|&(lock_idx, op_name)| {
                                group
                                    .slots
                                    .get(lock_idx)
                                    .and_then(|opt| opt.as_deref())
                                    .map(str::trim)
                                    != Some(op_name)
                            });
                    if missing_room_lock || violates_empty_lock || violates_typed_slot_lock {
                        group_dorm_lock_conflict = true;
                        break;
                    }
                    for (m_idx, name) in group.non_empty_names.iter().enumerate() {
                        if (m_idx & 255) == 0 {
                            cancel.check()?;
                        }
                        if locked_in_shift.contains(name.as_str())
                            && (!is_dorm
                                || locked_dorm_by_op.get(name.as_str()).map(String::as_str)
                                    != Some(room.id.0.as_str()))
                        {
                            group_dorm_lock_conflict = true;
                            break;
                        }
                    }
                    if group_dorm_lock_conflict {
                        break;
                    }
                }
            }
        }
    }
    let group_skill_modified = raw_slots.iter().enumerate().any(|(idx, s)| {
        let base_skill = baseline_room
            .and_then(|b| b.skill_indexes.get(idx))
            .copied()
            .flatten();
        s.skill_index.is_some() || s.skill_index != base_skill
    });
    let group_has_missing_ref = matched_group.as_ref().is_some_and(|m| m.has_unknown_group);
    let preserve_group_refs = want_groups
        && imp_uses_groups
        && imported_matches
        && !group_has_missing_ref
        && !group_autofill_conflict
        && !group_dorm_lock_conflict
        && !group_skill_modified;
    if want_groups && !preserve_group_refs {
        if group_has_missing_ref {
            lossy_notes.push(format!(
                "班次 {} {} 引用的分组名称在当前 maa_groups 中已不存在，无法保留分组引用；已改为导出具体干员并关闭 use_operator_groups。",
                shift_index + 1,
                room.id.0
            ));
        } else if group_dorm_lock_conflict {
            lossy_notes.push(format!(
                "班次 {} {} 的候选分组存在与宿舍锁约束冲突的备选组（未包含本宿舍锁定干员或占用了锁定在宿舍的干员），无法在保留分组引用的同时满足宿舍锁约束；已退回导出当前具体干员。",
                shift_index + 1,
                room.id.0
            ));
        } else if group_autofill_conflict {
            lossy_notes.push(format!(
                "班次 {} {} 的候选分组存在与 autofill_slots 重叠的成员位置，无法同时无损保留分组与槽位自动填充；已退回导出具体干员并保留 autofill_slots。",
                shift_index + 1,
                room.id.0
            ));
        } else if group_skill_modified {
            lossy_notes.push(format!(
                "班次 {} {} 已修改干员技能序号（skill_index），MAA 分组引用无法表达逐槽技能；已退回导出具体干员与 Detailed 技能。",
                shift_index + 1,
                room.id.0
            ));
        } else {
            lossy_notes.push(format!(
                "班次 {} {} 的干员或分组映射已变更，无法保留原 MAA 分组引用；已改为导出具体干员并关闭 use_operator_groups。",
                shift_index + 1,
                room.id.0
            ));
        }
    }

    let (operators, physical_slots, slot_remap): (
        Vec<Option<ContractMaaOperatorEntry>>,
        Vec<Option<ContractMaaOperatorEntry>>,
        Vec<Option<usize>>,
    ) = if preserve_group_refs {
        let ops_vec = imported_slot
            .expect("checked imported_matches")
            .operators
            .clone();
        let phys_vec = matched_group
            .expect("checked matched_group")
            .selected_slots
            .into_iter()
            .map(|opt| opt.map(ContractMaaOperatorEntry::Name))
            .collect();
        let remap = (0..capacity).map(Some).collect();
        (ops_vec, phys_vec, remap)
    } else {
        let imported_ops = (!imp_uses_groups)
            .then(|| imported_slot.map(|imp| imp.operators.as_slice()))
            .flatten();
        let mut positioned_entries = resolve_non_group_entries(
            &occupied_entries,
            imported_ops,
            scanned_imp.as_ref().map(|s| s.detailed_slots.as_slice()),
            &room.id.0,
            shift_index,
            lossy_notes,
            cancel,
        )?;
        // Apply explicit skill_index from input slots (overwriting or clearing imported Detailed skill when edited).
        for (slot_idx, entry) in &mut positioned_entries {
            let input_skill = raw_slots.get(*slot_idx).and_then(|s| s.skill_index);
            if let Some(skill) = input_skill {
                let name = entry_name(entry).to_string();
                *entry = ContractMaaOperatorEntry::Detailed(ContractMaaDetailedOperator {
                    name,
                    skill: Some(skill),
                });
            } else if baseline_room.is_some() || preserve_fresh_candidates {
                let name = entry_name(entry).to_string();
                *entry = ContractMaaOperatorEntry::Name(name);
            }
        }
        let (ops_vec, fits_positionally) = normalize_occupied_slots(positioned_entries, capacity);
        if fits_positionally {
            let remap = (0..capacity).map(Some).collect();
            (ops_vec.clone(), ops_vec, remap)
        } else {
            let mut remap = vec![None; capacity];
            let mut used: HashSet<usize> = (0..ops_vec.len()).collect();
            for &raw_idx in &raw_autofill_slots {
                if raw_idx >= ops_vec.len() && raw_idx < capacity && used.insert(raw_idx) {
                    remap[raw_idx] = Some(raw_idx);
                }
            }
            for &raw_idx in &raw_autofill_slots {
                if remap[raw_idx].is_some() {
                    continue;
                }
                if let Some(free_slot) = (ops_vec.len()..capacity).find(|c| used.insert(*c)) {
                    remap[raw_idx] = Some(free_slot);
                }
            }
            (ops_vec.clone(), ops_vec, remap)
        }
    };

    let filtered_autofill_slots: Vec<usize> = {
        let mut valid: Vec<usize> = raw_autofill_slots
            .iter()
            .copied()
            .filter_map(|raw_idx| slot_remap.get(raw_idx).copied().flatten())
            .filter(|&mapped_idx| {
                mapped_idx < capacity
                    && physical_slots
                        .get(mapped_idx)
                        .and_then(Option::as_ref)
                        .is_none()
                    && !resolved_dorm.is_some_and(|rd| {
                        rd.slots
                            .get(mapped_idx)
                            .is_some_and(ResolvedDormSlot::is_locked_empty)
                    })
            })
            .collect();
        valid.sort_unstable();
        valid.dedup();
        valid
    };

    let product = effective_maa_product(room, assignment.and_then(|a| a.product.as_ref()));
    let use_operator_groups = preserve_group_refs.then_some(true);
    let raw_candidates: Option<Vec<String>> = if let Some(a) = assignment {
        if !a.candidates.is_empty() {
            Some(a.candidates.clone())
        } else if baseline_room.is_none() && !preserve_fresh_candidates {
            imported_slot.and_then(|s| s.candidates.clone())
        } else {
            None
        }
    } else if !preserve_fresh_candidates {
        imported_slot.and_then(|s| s.candidates.clone())
    } else {
        None
    };
    let candidates = filter_non_group_candidates(
        raw_candidates,
        &room.id.0,
        is_dorm,
        shift_index,
        locked_in_shift,
        locked_dorm_by_op,
        lossy_notes,
    );

    let room_unchanged = !preserve_fresh_candidates
        && !has_locked
        && !room_was_displaced
        && baseline_room.is_some_and(|b| {
            let cur_pairs: Vec<(Option<String>, Option<u8>)> = raw_slots
                .iter()
                .map(|s| {
                    let op = s
                        .operator
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string);
                    (op, s.skill_index)
                })
                .collect();
            let mut base_pairs: Vec<(Option<String>, Option<u8>)> = b
                .operators
                .iter()
                .enumerate()
                .map(|(i, op)| (op.clone(), b.skill_indexes.get(i).copied().flatten()))
                .collect();
            let mut cur_trimmed = cur_pairs;
            while cur_trimmed
                .last()
                .is_some_and(|(op, sk)| op.is_none() && sk.is_none())
            {
                cur_trimmed.pop();
            }
            while base_pairs
                .last()
                .is_some_and(|(op, sk)| op.is_none() && sk.is_none())
            {
                base_pairs.pop();
            }
            cur_trimmed == base_pairs
                && raw_slots.iter().any(|s| s.is_locked) == b.locked
                && assignment.and_then(|a| a.autofill) == b.autofill
                && assignment
                    .map(|a| a.autofill_slots.as_slice())
                    .unwrap_or(&[])
                    == b.autofill_slots.as_slice()
                && assignment.map(|a| a.candidates.as_slice()).unwrap_or(&[])
                    == b.candidates.as_slice()
                && want_groups == (b.use_groups == Some(true))
                && assignment.and_then(|a| a.maa_group_name.as_deref())
                    == b.maa_group_name.as_deref()
                && assignment.and_then(|a| a.product.as_ref()) == b.product.as_ref()
                && assignment.is_some_and(|a| a.skip) == b.skip
        });

    let free_beds = capacity.saturating_sub(primary_names.len());
    let has_non_empty_candidates = candidates.as_ref().is_some_and(|c| !c.is_empty());

    // Autofill policy (seals Counterexample #8 fast-path 1 for dormitories using `ResolvedDormRoom`):
    let (autofill, autofill_slots) = if let Some(rd) = resolved_dorm.filter(|_| is_dorm) {
        if rd.raw_autofill == Some(false) {
            (Some(false), None)
        } else if rd.had_explicit_autofill_slots || had_imported_explicit_autofill_slots {
            // Explicit `autofill_slots` filtered to empty (e.g. by `LockedEmpty` or occupied beds)
            // MUST force `autofill = false`, never falling back to whole-room `autofill = true`.
            if filtered_autofill_slots.is_empty() {
                (Some(false), None)
            } else if has_non_empty_candidates {
                lossy_notes.push(format!(
                    "班次 {} {} 同时存在 candidates 与 autofill_slots；按互斥规则优先保留 candidates 并清空 autofill_slots（autofill=false）。",
                    shift_index + 1,
                    room.id.0
                ));
                (Some(false), None)
            } else {
                (Some(true), Some(filtered_autofill_slots))
            }
        } else if rd.effective_autofill {
            (Some(true), None)
        } else if rd.raw_autofill == Some(true) || (has_locked && free_beds == 0) {
            (Some(false), None)
        } else if imported_slot.is_some_and(|s| s.autofill.is_none()) && room_unchanged {
            (None, None)
        } else if let Some(orig_af) = imported_slot
            .and_then(|s| s.autofill)
            .filter(|_| room_unchanged)
        {
            (Some(orig_af), None)
        } else if !has_locked
            && imported_slot.is_some_and(|s| s.autofill.is_none())
            && assignment.is_some_and(|a| a.autofill.is_none())
        {
            (None, None)
        } else {
            (Some(false), None)
        }
    } else if assignment.is_some_and(|a| a.autofill == Some(false)) {
        // 2) Explicit close -> `Some(false)` and clear `autofill_slots`.
        (Some(false), None)
    } else if !filtered_autofill_slots.is_empty() {
        // 3) Enabled with `autofill_slots`: enforce `candidates` mutual exclusion (keep candidates & clear slots if both present).
        if has_non_empty_candidates {
            lossy_notes.push(format!(
                "班次 {} {} 同时存在 candidates 与 autofill_slots；按互斥规则优先保留 candidates 并清空 autofill_slots（autofill=false）。",
                shift_index + 1,
                room.id.0
            ));
            (Some(false), None)
        } else {
            (Some(true), Some(filtered_autofill_slots))
        }
    } else if assignment.is_some_and(|a| a.autofill == Some(true)) {
        (Some(true), None)
    } else if imported_slot.is_some_and(|s| s.autofill.is_none()) && room_unchanged {
        // 1) Imported room omitted `autofill` (`None`) and remains untouched -> keep `None` (omitted in JSON).
        (None, None)
    } else if let Some(orig_af) = imported_slot
        .and_then(|s| s.autofill)
        .filter(|_| room_unchanged)
    {
        (Some(orig_af), None)
    } else if source_kind == ScheduleExportSourceKind::Calculator && imported_slot.is_none() {
        // Calculator timed export preserves explicit solver intent (`autofill: false` unless explicitly enabled).
        (Some(false), None)
    } else if imported_slot.is_some_and(|s| s.autofill.is_none())
        && assignment.is_some_and(|a| a.autofill.is_none())
    {
        (None, None)
    } else {
        (Some(false), None)
    };

    // D11 fail-closed fidelity checks for MAA dormitory export:
    // MAA dormitory JSON only supports `operators` list + boolean `autofill` (no per-slot empty-bed mask).
    if is_dorm && enforce_maa_dorm_lock_fidelity {
        if let Some(rd) = resolved_dorm {
            if !locked_empty_slots.is_empty() && autofill == Some(true) {
                let slot_labels: Vec<String> = locked_empty_slots
                    .iter()
                    .map(|idx| (idx + 1).to_string())
                    .collect();
                return Err(Error::msg(format!(
                    "无法无损导出 MAA：周期 {} 班次 {} 宿舍 {} 存在显式空床锁（槽位 {}）且同时开启了自动补位（autofill=true）；MAA 协议不支持按槽位屏蔽自动补位，会填满被锁空床，请关闭该宿舍 autofill 或移除空床锁。",
                    cycle + 1,
                    shift_index + 1,
                    room.id.0,
                    slot_labels.join("、")
                )));
            }
            if !locked_empty_slots.is_empty() {
                if let Some(last_occ) = rd.slots.iter().rposition(ResolvedDormSlot::is_occupied) {
                    if let Some(&empty_idx) = locked_empty_slots.iter().find(|&&i| i < last_occ) {
                        return Err(Error::msg(format!(
                            "无法无损导出 MAA：周期 {} 班次 {} 宿舍 {} 槽位 {} 为中间显式空床锁（其后槽位 {} 存在入驻干员），MAA 协议不支持宿舍空槽占位，无法保真该空床锁。",
                            cycle + 1,
                            shift_index + 1,
                            room.id.0,
                            empty_idx + 1,
                            last_occ + 1
                        )));
                    }
                }
            }
            for &(lock_idx, op_name) in &typed_locked_occupied_slots {
                if let Some(gap_idx) = (0..lock_idx).find(|&i| !rd.slots[i].is_occupied()) {
                    return Err(Error::msg(format!(
                        "无法无损导出 MAA：周期 {} 班次 {} 宿舍 {} 槽位 {} 显式锁定了干员 {}，但其前方槽位 {} 未入驻；MAA 协议不支持宿舍空槽占位，会前移压缩槽位，无法保真该精确槽位锁。",
                        cycle + 1,
                        shift_index + 1,
                        room.id.0,
                        lock_idx + 1,
                        op_name,
                        gap_idx + 1
                    )));
                }
            }
        }
    }

    // Final invariant check on exported MAA slot: locked operators, locked-empty beds,
    // and `autofill_slots` must never share a coordinate.
    if let Some(ref af_slots) = autofill_slots {
        for &af_idx in af_slots {
            if is_dorm && locked_empty_slots.contains(&af_idx) {
                return Err(Error::msg(format!(
                    "internal error: locked-empty bed {af_idx} overlaps autofill_slot in {}",
                    room.id.0
                )));
            }
            if let Some(Some(entry)) = physical_slots.get(af_idx) {
                let name = entry_name(entry);
                if is_dorm && locked_in_shift.contains(name) {
                    return Err(Error::msg(format!(
                        "internal error: locked operator {name} overlaps autofill_slot {af_idx} in {}",
                        room.id.0
                    )));
                }
                return Err(Error::msg(format!(
                    "internal error: occupied slot {af_idx} ({name}) overlaps autofill_slot in {}",
                    room.id.0
                )));
            }
        }
    }

    let skip = assignment
        .map(|a| a.skip)
        .or_else(|| imported_slot.and_then(|s| s.skip))
        .unwrap_or_else(|| {
            source_kind == ScheduleExportSourceKind::Calculator
                && is_dorm
                && primary_names.is_empty()
                && autofill != Some(true)
        });
    let default_sort = !strict_operator_order && allow_replacement_sort;
    let preserve_imported_sort = imported_matches && (!imp_uses_groups || preserve_group_refs);
    let sort = if strict_operator_order || !allow_replacement_sort || has_any_typed_lock {
        false
    } else if preserve_imported_sort {
        imported_slot.and_then(|s| s.sort).unwrap_or(default_sort)
    } else {
        default_sort
    };

    Ok((
        ContractMaaRoomSlot {
            preset_queue: None,
            skip,
            product,
            operators,
            sort,
            autofill,
            candidates,
            use_operator_groups,
            autofill_slots,
        },
        has_locked,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_recycle_slot(
    room_id: &str,
    shift_index: usize,
    capacity: usize,
    assignment: Option<&ContractScheduleExportRoomInput>,
    occupied_entries: Vec<(usize, String)>,
    locked_in_shift: &BTreeSet<String>,
    imported_slot: Option<&ImportedMaaRecycleSlot>,
    baseline_slot: Option<&ImportedMaaRecycleSlot>,
    baseline_room: Option<&ContractScheduleImportRoomBaseline>,
    preserve_fresh_candidates: bool,
    strict_operator_order: bool,
    allow_replacement_sort: bool,
    imported_groups: &HashMap<String, ImportedGroup>,
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<ContractMaaRecycleSlot> {
    let imp_uses_groups = imported_slot.is_some_and(|imp| imp.use_operator_groups == Some(true));
    let want_groups = assignment
        .and_then(|a| a.use_groups)
        .unwrap_or(imp_uses_groups);

    let matched_group: Option<ImportedGroupMatch<'_>> = match imported_slot {
        Some(imp) if imp.use_operator_groups == Some(true) => match_imported_group(
            &imp.operators,
            imported_groups,
            baseline_slot.map(|b| b.operators.as_slice()),
            baseline_slot.and_then(|b| b.use_operator_groups),
            baseline_room.map(|b| b.operators.as_slice()),
            &occupied_entries,
            capacity,
            cancel,
        )?,
        _ => None,
    };
    let scanned_imp = match imported_slot {
        Some(imp) if imp.use_operator_groups != Some(true) => {
            Some(scan_imported_non_group_slots(&imp.operators, cancel)?)
        }
        _ => None,
    };
    let imported_matches = if imp_uses_groups {
        matched_group.is_some()
    } else if let Some(ref scanned) = scanned_imp {
        occupied_entries_equal_trimmed(&occupied_entries, &scanned.trimmed_slots, cancel)?
    } else {
        false
    };

    let mut group_dorm_lock_conflict = false;
    if !locked_in_shift.is_empty() {
        if let Some(ref m) = matched_group {
            if m.has_unknown_group {
                group_dorm_lock_conflict = true;
            } else {
                for (g_idx, group) in m.candidate_members.iter().enumerate() {
                    if (g_idx & 63) == 0 {
                        cancel.check()?;
                    }
                    for (m_idx, name) in group.non_empty_names.iter().enumerate() {
                        if (m_idx & 255) == 0 {
                            cancel.check()?;
                        }
                        if locked_in_shift.contains(name.as_str()) {
                            group_dorm_lock_conflict = true;
                            break;
                        }
                    }
                    if group_dorm_lock_conflict {
                        break;
                    }
                }
            }
        }
    }
    let raw_slots = assignment.map(|a| a.slots.as_slice()).unwrap_or(&[]);
    let group_skill_modified = raw_slots.iter().enumerate().any(|(idx, s)| {
        let base_skill = baseline_room
            .and_then(|b| b.skill_indexes.get(idx))
            .copied()
            .flatten();
        s.skill_index.is_some() || s.skill_index != base_skill
    });
    let group_has_missing_ref = matched_group.as_ref().is_some_and(|m| m.has_unknown_group);
    let preserve_group_refs = want_groups
        && imp_uses_groups
        && imported_matches
        && !group_has_missing_ref
        && !group_dorm_lock_conflict
        && !group_skill_modified;
    if want_groups && !preserve_group_refs {
        if group_has_missing_ref {
            lossy_notes.push(format!(
                "班次 {} {} 引用的分组名称在当前 maa_groups 中已不存在，无法保留分组引用；已改为导出具体干员并关闭 use_operator_groups。",
                shift_index + 1,
                room_id
            ));
        } else if group_dorm_lock_conflict {
            lossy_notes.push(format!(
                "班次 {} {} 的候选分组存在与宿舍锁约束冲突的备选组（占用了锁定在宿舍的干员），无法在保留分组引用的同时满足宿舍锁约束；已退回导出当前具体干员。",
                shift_index + 1,
                room_id
            ));
        } else if group_skill_modified {
            lossy_notes.push(format!(
                "班次 {} {} 已修改干员技能序号（skill_index），MAA 分组引用无法表达逐槽技能；已退回导出具体干员与 Detailed 技能。",
                shift_index + 1,
                room_id
            ));
        } else {
            lossy_notes.push(format!(
                "班次 {} {} 的干员或分组映射已变更，无法保留原 MAA 分组引用；已改为导出具体干员并关闭 use_operator_groups。",
                shift_index + 1,
                room_id
            ));
        }
    }

    let operators = if preserve_group_refs {
        imported_slot
            .expect("checked imported_matches")
            .operators
            .clone()
    } else {
        let imported_ops = (!imp_uses_groups)
            .then(|| imported_slot.map(|imp| imp.operators.as_slice()))
            .flatten();
        let mut positioned_entries = resolve_non_group_entries(
            &occupied_entries,
            imported_ops,
            scanned_imp.as_ref().map(|s| s.detailed_slots.as_slice()),
            room_id,
            shift_index,
            lossy_notes,
            cancel,
        )?;
        for (slot_idx, entry) in &mut positioned_entries {
            let input_skill = raw_slots.get(*slot_idx).and_then(|s| s.skill_index);
            if let Some(skill) = input_skill {
                let name = entry_name(entry).to_string();
                *entry = ContractMaaOperatorEntry::Detailed(ContractMaaDetailedOperator {
                    name,
                    skill: Some(skill),
                });
            } else if baseline_room.is_some() || preserve_fresh_candidates {
                let name = entry_name(entry).to_string();
                *entry = ContractMaaOperatorEntry::Name(name);
            }
        }
        let (ops_vec, _) = normalize_occupied_slots(positioned_entries, capacity);
        ops_vec
    };

    let autofill = if assignment.is_some_and(|a| a.autofill == Some(false)) {
        Some(false)
    } else if assignment.is_some_and(|a| a.autofill == Some(true) || !a.autofill_slots.is_empty()) {
        Some(true)
    } else if imported_matches {
        imported_slot.and_then(|s| s.autofill)
    } else {
        None
    };

    let raw_candidates = if let Some(a) = assignment {
        if !a.candidates.is_empty() {
            Some(a.candidates.clone())
        } else if baseline_room.is_none() && !preserve_fresh_candidates {
            imported_slot.and_then(|s| s.candidates.clone())
        } else {
            None
        }
    } else if !preserve_fresh_candidates {
        imported_slot.and_then(|s| s.candidates.clone())
    } else {
        None
    };
    let empty_dorm_map = HashMap::new();
    let candidates = filter_non_group_candidates(
        raw_candidates,
        room_id,
        false,
        shift_index,
        locked_in_shift,
        &empty_dorm_map,
        lossy_notes,
    );
    let default_sort = !strict_operator_order && allow_replacement_sort;
    let preserve_imported_sort = imported_matches && (!imp_uses_groups || preserve_group_refs);
    let sort = Some(if strict_operator_order || !allow_replacement_sort {
        false
    } else if preserve_imported_sort {
        imported_slot.and_then(|s| s.sort).unwrap_or(default_sort)
    } else {
        default_sort
    });

    Ok(ContractMaaRecycleSlot {
        preset_queue: None,
        operators,
        autofill,
        skip: assignment
            .map(|a| a.skip)
            .filter(|&s| s)
            .or_else(|| imported_slot.and_then(|s| s.skip)),
        sort,
        candidates,
        use_operator_groups: preserve_group_refs.then_some(true),
    })
}

fn filter_non_group_candidates(
    raw_candidates: Option<Vec<String>>,
    room_id: &str,
    is_dorm: bool,
    shift_index: usize,
    locked_in_shift: &BTreeSet<String>,
    locked_dorm_by_op: &HashMap<String, String>,
    lossy_notes: &mut Vec<String>,
) -> Option<Vec<String>> {
    let list = raw_candidates?;
    if locked_in_shift.is_empty() {
        return Some(list);
    }
    let was_empty = list.is_empty();
    let mut kept = Vec::with_capacity(list.len());
    let mut removed_locked: Vec<String> = Vec::new();
    for raw_name in list {
        let trimmed = raw_name.trim();
        let is_locked_conflict = !trimmed.is_empty()
            && locked_in_shift.contains(trimmed)
            && (!is_dorm || locked_dorm_by_op.get(trimmed).map(String::as_str) != Some(room_id));
        if is_locked_conflict {
            if !removed_locked.iter().any(|x| x == trimmed) {
                removed_locked.push(trimmed.to_string());
            }
            continue;
        }
        kept.push(raw_name);
    }
    if !removed_locked.is_empty() {
        lossy_notes.push(format!(
            "班次 {} {} 的候补名单（candidates）包含锁定在其他宿舍的干员（{}），已从导出候补名单中移除以防冲突。",
            shift_index + 1,
            room_id,
            removed_locked.join("、")
        ));
    }
    if !was_empty && kept.is_empty() {
        None
    } else {
        Some(kept)
    }
}

fn entry_name(entry: &ContractMaaOperatorEntry) -> &str {
    match entry {
        ContractMaaOperatorEntry::Name(name) => name.as_str(),
        ContractMaaOperatorEntry::Detailed(d) => d.name.as_str(),
    }
}

fn effective_maa_product(
    room: &crate::layout::RoomBlueprint,
    override_product: Option<&crate::contracts::ContractRoomProduct>,
) -> Option<String> {
    let product: Option<RoomProduct> = override_product
        .cloned()
        .map(Into::into)
        .or_else(|| room.product.clone());
    match (room.kind, product) {
        (FacilityKind::TradePost, Some(RoomProduct::Trade { order })) => {
            let effective = if room.level < 3 && order == TradeOrderKind::Originium {
                TradeOrderKind::Gold
            } else {
                order
            };
            Some(maa_trade_product(effective).to_string())
        }
        (FacilityKind::TradePost, None) => Some("LMD".to_string()),
        (FacilityKind::Factory, Some(RoomProduct::Factory { recipe })) => {
            if recipe == RecipeKind::All {
                Some("all".to_string())
            } else {
                Some(maa_factory_product(recipe).to_string())
            }
        }
        (FacilityKind::Factory, None) => Some("Pure Gold".to_string()),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ImportedMaaRoomSlot {
    #[serde(default)]
    skip: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    product: Option<serde_json::Value>,
    #[serde(default)]
    operators: Vec<Option<ContractMaaOperatorEntry>>,
    #[serde(default)]
    sort: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    autofill: Option<bool>,
    #[serde(default)]
    candidates: Option<Vec<String>>,
    #[serde(default)]
    use_operator_groups: Option<bool>,
    #[serde(default)]
    autofill_slots: Option<Vec<usize>>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ImportedMaaRecycleSlot {
    #[serde(default)]
    operators: Vec<Option<ContractMaaOperatorEntry>>,
    #[serde(default)]
    #[allow(dead_code)]
    autofill: Option<bool>,
    #[serde(default)]
    skip: Option<bool>,
    #[serde(default)]
    sort: Option<bool>,
    #[serde(default)]
    candidates: Option<Vec<String>>,
    #[serde(default)]
    use_operator_groups: Option<bool>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ImportedMaaTrainingSlot {
    #[serde(rename = "operatorsA", default)]
    operators_a: Option<Vec<String>>,
    #[serde(rename = "operatorsB", default)]
    operators_b: Option<Vec<String>>,
    #[serde(default)]
    skip: Option<bool>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ImportedMaaRooms {
    #[serde(default)]
    trading: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    manufacture: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    power: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    dormitory: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    control: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    meeting: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    hire: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    processing: Option<Vec<ImportedMaaRoomSlot>>,
    #[serde(default)]
    recycle: Option<Vec<ImportedMaaRecycleSlot>>,
    #[serde(default)]
    training: Option<Vec<ImportedMaaTrainingSlot>>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct ImportedMaaPlan {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    duration: Option<serde_json::Value>,
    #[serde(default)]
    period: Option<serde_json::Value>,
    #[serde(default)]
    groups: Option<serde_json::Value>,
    #[serde(skip)]
    contract_groups: Option<Vec<ContractMaaGroup>>,
    #[serde(rename = "Fiammetta", default)]
    fiammetta: Option<serde_json::Value>,
    #[serde(default)]
    drones: Option<serde_json::Value>,
    #[serde(default)]
    rooms: ImportedMaaRooms,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ImportedMaaId {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Text(String),
    Other(serde_json::Value),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ImportedMaaPlanTimes {
    Text(String),
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Other(serde_json::Value),
}

#[derive(Debug, Clone, Deserialize)]
struct ImportedMaaSchedule {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    id: Option<ImportedMaaId>,
    #[serde(rename = "buildingType", default)]
    building_type: Option<u32>,
    #[serde(rename = "planTimes", default)]
    plan_times: Option<ImportedMaaPlanTimes>,
    plans: Vec<ImportedMaaPlan>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
    #[serde(skip)]
    is_import_record: bool,
    #[serde(skip)]
    baseline_plans: Option<Vec<ImportedMaaPlan>>,
    #[serde(skip)]
    source_indexes: Option<Vec<Option<usize>>>,
    #[serde(skip)]
    invalid_import_record_mapping: bool,
}

fn collect_imported_plan_lossy_notes(
    plan: &ImportedMaaPlan,
    shift_index: usize,
    lossy_notes: &mut Vec<String>,
) {
    if !plan.extra.is_empty() {
        let keys: Vec<&str> = plan.extra.keys().map(String::as_str).collect();
        lossy_notes.push(format!(
            "班次 {} 包含当前导出结构无法表达的原始字段：{}。",
            shift_index + 1,
            keys.join("、")
        ));
    }
    if !plan.rooms.extra.is_empty() {
        let keys: Vec<&str> = plan.rooms.extra.keys().map(String::as_str).collect();
        lossy_notes.push(format!(
            "班次 {} rooms 包含无法表达的原始设施分类：{}。",
            shift_index + 1,
            keys.join("、")
        ));
    }
    if plan
        .fiammetta
        .as_ref()
        .and_then(|v| v.get("order"))
        .and_then(|v| v.as_str())
        .is_some_and(|o| o != "pre")
    {
        lossy_notes.push(format!(
            "班次 {} 原始 Fiammetta.order 非 \"pre\"，标准手动导出已统一为 \"pre\"。",
            shift_index + 1
        ));
    }
    if let Some(drones) = plan.drones.as_ref() {
        if drones
            .get("order")
            .and_then(|v| v.as_str())
            .is_some_and(|o| o != "pre")
        {
            lossy_notes.push(format!(
                "班次 {} 原始 drones.order 非 \"pre\"，标准手动导出已统一为 \"pre\"。",
                shift_index + 1
            ));
        }
        if drones
            .get("rule")
            .and_then(|v| v.as_str())
            .is_some_and(|r| r != "all")
        {
            lossy_notes.push(format!(
                "班次 {} 原始 drones.rule 非 \"all\"，标准手动导出已统一为 \"all\"。",
                shift_index + 1
            ));
        }
    }
    let mut extra_room_keys: BTreeSet<&str> = BTreeSet::new();
    for slots in [
        plan.rooms.trading.as_deref(),
        plan.rooms.manufacture.as_deref(),
        plan.rooms.power.as_deref(),
        plan.rooms.dormitory.as_deref(),
        plan.rooms.control.as_deref(),
        plan.rooms.meeting.as_deref(),
        plan.rooms.hire.as_deref(),
        plan.rooms.processing.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for s in slots {
            for k in s.extra.keys() {
                extra_room_keys.insert(k.as_str());
            }
        }
    }
    for s in plan.rooms.recycle.iter().flatten() {
        for k in s.extra.keys() {
            extra_room_keys.insert(k.as_str());
        }
    }
    for s in plan.rooms.training.iter().flatten() {
        for k in s.extra.keys() {
            extra_room_keys.insert(k.as_str());
        }
    }
    if !extra_room_keys.is_empty() {
        let keys: Vec<&str> = extra_room_keys.into_iter().collect();
        lossy_notes.push(format!(
            "班次 {} 房间配置包含当前导出结构无法表达的原始字段：{}。",
            shift_index + 1,
            keys.join("、")
        ));
    }
}

fn strip_jsonc_comments(raw: &str) -> String {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_string {
            let b = bytes[i];
            let ch = trimmed[i..].chars().next().expect("valid utf8 boundary");
            out.push(ch);
            i += ch.len_utf8();
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            out.push(' ');
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            out.push(' ');
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
            continue;
        }
        let ch = trimmed[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_imported_maa_schedule_value(value: &serde_json::Value) -> Result<ImportedMaaSchedule> {
    let mut is_import_record = false;
    let mut baseline_plans: Option<Vec<ImportedMaaPlan>> = None;
    let mut source_indexes: Option<Vec<Option<usize>>> = None;
    let mut invalid_import_record_mapping = false;
    let sched_value = if value.get("plans").is_none() {
        if let Some(original) = value.get("original") {
            if original.get("plans").is_some() {
                is_import_record = true;
                if let Some(si_val) = value.get("sourceIndexes") {
                    match serde_json::from_value::<Vec<Option<usize>>>(si_val.clone()) {
                        Ok(indexes) => source_indexes = Some(indexes),
                        Err(_) => invalid_import_record_mapping = true,
                    }
                } else {
                    invalid_import_record_mapping = true;
                }
                if let Some(base_val) = value.get("baseline") {
                    if let Some(base_plans_val) = base_val.get("plans") {
                        match serde_json::from_value::<Vec<ImportedMaaPlan>>(base_plans_val.clone())
                        {
                            Ok(plans) => baseline_plans = Some(plans),
                            Err(_) => invalid_import_record_mapping = true,
                        }
                    } else {
                        invalid_import_record_mapping = true;
                    }
                } else {
                    invalid_import_record_mapping = true;
                }
                original.clone()
            } else {
                value.clone()
            }
        } else {
            value.clone()
        }
    } else {
        value.clone()
    };
    let mut sched: ImportedMaaSchedule = serde_json::from_value(sched_value)
        .map_err(|e| Error::msg(format!("invalid maa_import raw_json: {e}")))?;
    sched.is_import_record = is_import_record;
    sched.baseline_plans = baseline_plans;
    sched.source_indexes = source_indexes;
    sched.invalid_import_record_mapping = invalid_import_record_mapping;
    if sched.plans.is_empty() {
        return Err(Error::msg(
            "invalid maa_import raw_json: plans must not be empty",
        ));
    }
    for (idx, plan) in sched.plans.iter().enumerate() {
        if plan.rooms.training.as_ref().is_some_and(|v| v.len() > 1) {
            return Err(Error::msg(format!(
                "invalid maa_import raw_json: plan {} training exceeds 1 slot",
                idx + 1
            )));
        }
        if plan.rooms.recycle.as_ref().is_some_and(|v| v.len() > 1) {
            return Err(Error::msg(format!(
                "invalid maa_import raw_json: plan {} recycle exceeds 1 slot",
                idx + 1
            )));
        }
    }
    Ok(sched)
}

fn imported_schedule_from_context(ctx: &ContractScheduleImportContext) -> ImportedMaaSchedule {
    let to_imp_slot = |s: &ContractMaaRoomSlot| ImportedMaaRoomSlot {
        skip: Some(s.skip),
        product: s
            .product
            .as_ref()
            .map(|p| serde_json::Value::String(p.clone())),
        operators: s.operators.clone(),
        sort: Some(s.sort),
        autofill: s.autofill,
        candidates: s.candidates.clone(),
        use_operator_groups: s.use_operator_groups,
        autofill_slots: s.autofill_slots.clone(),
        extra: BTreeMap::new(),
    };
    let to_imp_recycle = |s: &ContractMaaRecycleSlot| ImportedMaaRecycleSlot {
        operators: s.operators.clone(),
        autofill: s.autofill,
        skip: s.skip,
        sort: s.sort,
        candidates: s.candidates.clone(),
        use_operator_groups: s.use_operator_groups,
        extra: BTreeMap::new(),
    };
    let to_imp_training = |s: &ContractMaaTrainingSlot| ImportedMaaTrainingSlot {
        operators_a: s.operators_a.clone(),
        operators_b: s.operators_b.clone(),
        skip: s.skip,
        extra: BTreeMap::new(),
    };
    let to_imp_plan = |p: &ContractMaaPlan| ImportedMaaPlan {
        name: Some(p.name.clone()),
        description: p.description.clone(),
        duration: p.duration.map(serde_json::Value::from),
        period: None,
        groups: None,
        contract_groups: p.groups.clone(),
        fiammetta: None,
        drones: None,
        rooms: ImportedMaaRooms {
            trading: p
                .rooms
                .trading
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            manufacture: p
                .rooms
                .manufacture
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            power: p
                .rooms
                .power
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            dormitory: p
                .rooms
                .dormitory
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            control: p
                .rooms
                .control
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            meeting: p
                .rooms
                .meeting
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            hire: p
                .rooms
                .hire
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            processing: p
                .rooms
                .processing
                .as_ref()
                .map(|v| v.iter().map(to_imp_slot).collect()),
            recycle: p
                .rooms
                .recycle
                .as_ref()
                .map(|v| v.iter().map(to_imp_recycle).collect()),
            training: p
                .rooms
                .training
                .as_ref()
                .map(|v| v.iter().map(to_imp_training).collect()),
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    };

    let plans: Vec<ImportedMaaPlan> = ctx.plans.iter().map(to_imp_plan).collect();
    let baseline_plans: Vec<ImportedMaaPlan> = ctx
        .source_indexes
        .iter()
        .map(|opt| {
            opt.and_then(|si| plans.get(si))
                .cloned()
                .unwrap_or_else(|| plans[0].clone())
        })
        .collect();
    let is_import_record = !ctx.source_indexes.is_empty();
    ImportedMaaSchedule {
        title: ctx.title.clone(),
        author: ctx.author.clone(),
        description: ctx.description.clone(),
        id: ctx.id.map(ImportedMaaId::Unsigned),
        building_type: ctx.building_type,
        plan_times: ctx
            .plan_times
            .as_ref()
            .map(|s| ImportedMaaPlanTimes::Text(s.clone())),
        plans,
        extra: BTreeMap::new(),
        is_import_record,
        baseline_plans: is_import_record.then_some(baseline_plans),
        source_indexes: is_import_record.then(|| ctx.source_indexes.clone()),
        invalid_import_record_mapping: false,
    }
}

fn is_shift_unchanged_from_baseline(
    shift: &ContractScheduleExportShiftInput,
    blueprint: &BaseBlueprint,
    shift_baseline: Option<&ContractScheduleImportShiftBaseline>,
    orig_plan: &ContractMaaPlan,
    baselines: &[ContractScheduleImportRoomBaseline],
    locked_in_shift: &BTreeSet<String>,
) -> bool {
    if !locked_in_shift.is_empty() || baselines.is_empty() {
        return false;
    }
    if let Some(sb) = shift_baseline {
        if shift.name != sb.name
            || (shift.duration_hours - sb.duration_hours).abs() > 1e-6
            || shift.periods != sb.periods
            || shift.fiammetta_target != sb.fiammetta_target
            || shift.drone_target_room_id != sb.drone_target_room_id
            || shift.training_assist != sb.training_assist
            || shift.empty_recycle != sb.empty_recycle
            || shift.maa_groups != sb.maa_groups
        {
            return false;
        }
    } else if shift.maa_groups != orig_plan.groups
        || (shift.periods.is_some() && shift.periods != orig_plan.period)
        || shift.empty_recycle
            != orig_plan
                .rooms
                .recycle
                .as_ref()
                .is_some_and(|v| v.is_empty())
    {
        return false;
    }
    for room in &blueprint.rooms {
        let cur = find_shift_room(shift, &room.id.0);
        let base = baselines.iter().find(|b| b.room_id == room.id.0);
        match (cur, base) {
            (None, None) => {}
            (Some(c), Some(b)) => {
                let mut cur_pairs: Vec<(Option<String>, Option<u8>)> = c
                    .slots
                    .iter()
                    .map(|s| {
                        let op = s
                            .operator
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_string);
                        (op, s.skill_index)
                    })
                    .collect();
                let mut base_pairs: Vec<(Option<String>, Option<u8>)> = b
                    .operators
                    .iter()
                    .enumerate()
                    .map(|(i, op)| (op.clone(), b.skill_indexes.get(i).copied().flatten()))
                    .collect();
                while cur_pairs
                    .last()
                    .is_some_and(|(op, sk)| op.is_none() && sk.is_none())
                {
                    cur_pairs.pop();
                }
                while base_pairs
                    .last()
                    .is_some_and(|(op, sk)| op.is_none() && sk.is_none())
                {
                    base_pairs.pop();
                }
                if cur_pairs != base_pairs
                    || c.slots.iter().any(|s| s.is_locked) != b.locked
                    || c.autofill != b.autofill
                    || c.autofill_slots != b.autofill_slots
                    || c.candidates != b.candidates
                    || c.skip != b.skip
                    || c.use_groups != b.use_groups
                    || c.maa_group_name != b.maa_group_name
                    || c.product != b.product
                {
                    return false;
                }
            }
            (Some(c), None) => {
                if c.slots.iter().any(|s| {
                    s.operator.as_ref().is_some_and(|n| !n.trim().is_empty())
                        || s.skill_index.is_some()
                        || s.is_locked
                }) || c.autofill.is_some()
                    || !c.autofill_slots.is_empty()
                    || !c.candidates.is_empty()
                    || c.skip
                    || c.use_groups.is_some()
                    || c.maa_group_name.is_some()
                    || c.product.is_some()
                {
                    return false;
                }
            }
            (None, Some(b)) => {
                if b.operators.iter().any(Option::is_some)
                    || b.skill_indexes.iter().any(Option::is_some)
                    || b.locked
                    || b.autofill.is_some()
                    || !b.autofill_slots.is_empty()
                    || !b.candidates.is_empty()
                    || b.skip
                    || b.use_groups.is_some()
                    || b.maa_group_name.is_some()
                    || b.product.is_some()
                {
                    return false;
                }
            }
        }
    }
    true
}

fn parse_groups_value(groups_val: Option<&serde_json::Value>) -> Option<Vec<ContractMaaGroup>> {
    match groups_val? {
        serde_json::Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(name) = obj.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let ops = obj
                    .get("operators")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .map(|v| {
                                v.as_str()
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(ContractMaaGroup {
                    name: name.trim().to_string(),
                    operators: ops,
                });
            }
            (!out.is_empty()).then_some(out)
        }
        serde_json::Value::Object(map) => {
            let out: Vec<ContractMaaGroup> = map
                .iter()
                .filter_map(|(k, v)| {
                    let arr = v.as_array()?;
                    let ops = arr
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                        })
                        .collect();
                    Some(ContractMaaGroup {
                        name: k.trim().to_string(),
                        operators: ops,
                    })
                })
                .collect();
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn imported_slot_to_contract(slot: &ImportedMaaRoomSlot) -> ContractMaaRoomSlot {
    let product = slot.product.as_ref().and_then(|v| match v {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    });
    ContractMaaRoomSlot {
        preset_queue: None,
        skip: slot.skip.unwrap_or(false),
        product,
        operators: slot.operators.clone(),
        sort: slot.sort.unwrap_or(true),
        autofill: slot.autofill,
        candidates: slot.candidates.clone(),
        use_operator_groups: slot.use_operator_groups,
        autofill_slots: slot.autofill_slots.clone(),
    }
}

fn imported_plan_to_contract(
    plan: &ImportedMaaPlan,
    shift_index: usize,
    notes: &mut Vec<String>,
) -> ContractMaaPlan {
    collect_imported_plan_lossy_notes(plan, shift_index, notes);
    let duration = plan
        .duration
        .as_ref()
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0);
    let period = plan.period.as_ref().and_then(|v| {
        let arr = v.as_array()?;
        let ranges: Vec<[String; 2]> = arr
            .iter()
            .filter_map(|item| {
                let pair = item.as_array()?;
                if pair.len() != 2 {
                    return None;
                }
                let a = pair[0].as_str()?.trim().to_string();
                let b = pair[1].as_str()?.trim().to_string();
                Some([a, b])
            })
            .collect();
        (!ranges.is_empty()).then_some(ranges)
    });
    let fiammetta = match plan.fiammetta.as_ref().and_then(|v| v.as_object()) {
        Some(obj) => {
            let enable = obj.get("enable").and_then(|v| v.as_bool()).unwrap_or(false);
            let target = match obj.get("target") {
                Some(serde_json::Value::String(s)) => s.trim().to_string(),
                Some(serde_json::Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .next()
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            };
            let order = obj
                .get("order")
                .and_then(|v| v.as_str())
                .unwrap_or("pre")
                .to_string();
            ContractMaaFiammetta {
                enable,
                target,
                order,
            }
        }
        None => ContractMaaFiammetta {
            enable: false,
            target: String::new(),
            order: "pre".to_string(),
        },
    };
    let drones = plan.drones.as_ref().and_then(|v| {
        let obj = v.as_object()?;
        let enable = obj.get("enable").and_then(|v| v.as_bool()).unwrap_or(false);
        let room = obj.get("room").and_then(|v| v.as_str())?.to_string();
        let index = obj.get("index").and_then(|v| v.as_u64()).unwrap_or(1) as u8;
        let rule = obj.get("rule").and_then(|v| v.as_str()).map(str::to_string);
        let order = obj
            .get("order")
            .and_then(|v| v.as_str())
            .unwrap_or("pre")
            .to_string();
        Some(ContractMaaDrones {
            enable,
            room,
            index,
            rule,
            order,
        })
    });
    let map_slots = |v: &Option<Vec<ImportedMaaRoomSlot>>| {
        v.as_ref()
            .map(|list| list.iter().map(imported_slot_to_contract).collect())
    };
    let rooms = ContractMaaRooms {
        trading: map_slots(&plan.rooms.trading),
        manufacture: map_slots(&plan.rooms.manufacture),
        power: map_slots(&plan.rooms.power),
        dormitory: map_slots(&plan.rooms.dormitory),
        control: map_slots(&plan.rooms.control),
        meeting: map_slots(&plan.rooms.meeting),
        hire: map_slots(&plan.rooms.hire),
        processing: map_slots(&plan.rooms.processing),
        recycle: plan.rooms.recycle.as_ref().map(|list| {
            list.iter()
                .map(|r| ContractMaaRecycleSlot {
                    preset_queue: None,
                    operators: r.operators.clone(),
                    autofill: r.autofill,
                    skip: r.skip,
                    sort: r.sort,
                    candidates: r.candidates.clone(),
                    use_operator_groups: r.use_operator_groups,
                })
                .collect()
        }),
        training: plan.rooms.training.as_ref().map(|list| {
            list.iter()
                .map(|t| ContractMaaTrainingSlot {
                    operators_a: t.operators_a.clone(),
                    operators_b: t.operators_b.clone(),
                    skip: t.skip,
                })
                .collect()
        }),
    };

    ContractMaaPlan {
        name: plan
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&format!("班次 {}", shift_index + 1))
            .to_string(),
        description: plan.description.clone(),
        duration,
        period,
        groups: parse_groups_value(plan.groups.as_ref()),
        fiammetta,
        drones,
        rooms,
    }
}

fn imported_schedule_to_contract_maa(
    sched: &ImportedMaaSchedule,
    cancel: &CancelToken,
) -> Result<(ContractMaaSchedule, ParsedScheduleMetadata, Vec<String>)> {
    let mut notes = Vec::new();
    if !sched.extra.is_empty() {
        let keys: Vec<&str> = sched.extra.keys().map(String::as_str).collect();
        notes.push(format!(
            "导入的 MAA 排班包含当前导出结构无法表达的顶层字段：{}。",
            keys.join("、")
        ));
    }
    let id = match sched.id.as_ref() {
        Some(ImportedMaaId::Unsigned(n)) => Some(*n),
        Some(ImportedMaaId::Signed(n)) if *n >= 0 => Some(*n as u64),
        _ => None,
    };
    let plan_times = sched.plan_times.as_ref().and_then(|pt| match pt {
        ImportedMaaPlanTimes::Text(s) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        ImportedMaaPlanTimes::Unsigned(n) => Some(n.to_string()),
        ImportedMaaPlanTimes::Signed(n) => Some(n.to_string()),
        ImportedMaaPlanTimes::Float(v) => v.is_finite().then(|| v.to_string()),
        ImportedMaaPlanTimes::Other(_) => None,
    });
    let plans: Vec<ContractMaaPlan> = sched
        .plans
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if (i & 31) == 0 {
                cancel.check()?;
            }
            Ok(imported_plan_to_contract(p, i, &mut notes))
        })
        .collect::<Result<Vec<_>>>()?;
    let baseline_plans = sched
        .baseline_plans
        .as_ref()
        .map(|bps| {
            bps.iter()
                .enumerate()
                .map(|(i, p)| {
                    if (i & 31) == 0 {
                        cancel.check()?;
                    }
                    Ok(imported_plan_to_contract(p, i, &mut Vec::new()))
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    let meta = ParsedScheduleMetadata {
        title: sched.title.clone(),
        author: sched.author.clone(),
        description: sched.description.clone(),
        id,
        building_type: sched.building_type,
        plan_times: plan_times.clone(),
        source_indexes: sched.source_indexes.clone(),
        baseline_plans,
    };
    Ok((
        ContractMaaSchedule {
            author: sched.author.clone(),
            title: sched.title.clone(),
            description: sched.description.clone(),
            id,
            building_type: sched.building_type,
            plan_times,
            plans,
        },
        meta,
        notes,
    ))
}

fn normalize_maa_plans_for_import(
    plans: &[ContractMaaPlan],
    lossy_notes: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<(Vec<ContractMaaPlan>, Vec<Option<usize>>)> {
    cancel.check()?;
    let has_timed = plans
        .iter()
        .any(|p| p.period.as_ref().is_some_and(|arr| !arr.is_empty()));
    if !has_timed {
        if plans.len() > MAX_MANUAL_SHIFT_COUNT {
            return Err(Error::msg(format!(
                "手动排班最多支持 {MAX_MANUAL_SHIFT_COUNT} 班（当前 {} 班）",
                plans.len()
            )));
        }
        let indexes = (0..plans.len()).map(Some).collect();
        return Ok((plans.to_vec(), indexes));
    }

    let mut coverage = [-1_i32; MINUTES_PER_DAY as usize];
    for (plan_idx, plan) in plans.iter().enumerate() {
        cancel.check()?;
        for range in plan.period.as_deref().unwrap_or(&[]) {
            let start = parse_hhmm(&range[0]).ok_or_else(|| {
                Error::msg(format!(
                    "第 {} 个班次包含无效时间区间 {:?}",
                    plan_idx + 1,
                    range
                ))
            })?;
            let end = parse_hhmm(&range[1]).ok_or_else(|| {
                Error::msg(format!(
                    "第 {} 个班次包含无效时间区间 {:?}",
                    plan_idx + 1,
                    range
                ))
            })?;
            let duration = ((end + MINUTES_PER_DAY - start) % MINUTES_PER_DAY) + 1;
            for offset in 0..duration {
                let minute = ((start + offset) % MINUTES_PER_DAY) as usize;
                if coverage[minute] == -1 {
                    coverage[minute] = plan_idx as i32;
                }
            }
        }
    }
    let mut had_gap = false;
    for cell in &mut coverage {
        if *cell == -1 {
            *cell = 0;
            had_gap = true;
        }
    }
    if had_gap {
        lossy_notes.push(
            "导入 MAA 的 period 时间段未覆盖完整 24 小时，空档时段已按第 1 个计划兜底展开。"
                .to_string(),
        );
    }

    let preferred_start = plans[0]
        .period
        .as_ref()
        .and_then(|v| v.first())
        .and_then(|r| parse_hhmm(&r[0]))
        .unwrap_or(0) as usize;
    let mut cycle_start = preferred_start;
    let day = MINUTES_PER_DAY as usize;
    if coverage[cycle_start] == coverage[(cycle_start + day - 1) % day] {
        if let Some(boundary) = (0..day).find(|&m| coverage[m] != coverage[(m + day - 1) % day]) {
            cycle_start = boundary;
        }
    }

    let mut segments: Vec<(usize, u32, u32)> = Vec::new();
    let mut elapsed = 0usize;
    while elapsed < day {
        let start = (cycle_start + elapsed) % day;
        let plan_idx = coverage[start] as usize;
        let mut duration = 1usize;
        while elapsed + duration < day && coverage[(start + duration) % day] as usize == plan_idx {
            duration += 1;
        }
        segments.push((plan_idx, start as u32, duration as u32));
        elapsed += duration;
    }
    if segments.len() > MAX_MANUAL_SHIFT_COUNT {
        return Err(Error::msg(format!(
            "排班文件按 period 展开后共有 {} 个时间班次，超过支持上限 {MAX_MANUAL_SHIFT_COUNT} 班",
            segments.len()
        )));
    }

    let mut expanded = Vec::with_capacity(segments.len());
    let mut source_indexes = Vec::with_capacity(segments.len());
    for (idx, (plan_idx, start, duration)) in segments.into_iter().enumerate() {
        cancel.check()?;
        let mut p = plans[plan_idx].clone();
        p.name = format!("班次 {}", idx + 1);
        p.period = Some(period_for_segment(start, duration));
        p.duration = Some(f64::from(duration));
        expanded.push(p);
        source_indexes.push(Some(plan_idx));
    }
    Ok((expanded, source_indexes))
}

fn recycle_room_blueprint(id: String) -> ContractRoomBlueprint {
    ContractRoomBlueprint {
        id,
        kind: ContractFacilityKind::Recycle,
        level: 3,
        product: None,
        dorm_beds: None,
        dorm_ambience_level: None,
    }
}

fn default_243_contract_blueprint() -> ContractBaseBlueprint {
    let mut rooms = vec![ContractRoomBlueprint {
        id: "control".to_string(),
        kind: ContractFacilityKind::ControlCenter,
        level: 5,
        product: None,
        dorm_beds: None,
        dorm_ambience_level: None,
    }];
    for i in 1..=2 {
        rooms.push(ContractRoomBlueprint {
            id: format!("trade_{i}"),
            kind: ContractFacilityKind::TradePost,
            level: 3,
            product: Some(ContractRoomProduct::Trade(ContractTradeRoomProduct {
                trade: ContractTradeProductSpec {
                    order: ContractTradeOrderKind::Gold,
                },
            })),
            dorm_beds: None,
            dorm_ambience_level: None,
        });
    }
    for i in 1..=4 {
        rooms.push(ContractRoomBlueprint {
            id: format!("manu_{i}"),
            kind: ContractFacilityKind::Factory,
            level: 3,
            product: Some(ContractRoomProduct::Factory(ContractFactoryRoomProduct {
                factory: ContractFactoryProductSpec {
                    recipe: ContractFactoryRecipeKind::Gold,
                },
            })),
            dorm_beds: None,
            dorm_ambience_level: None,
        });
    }
    for i in 1..=3 {
        rooms.push(ContractRoomBlueprint {
            id: format!("power_{i}"),
            kind: ContractFacilityKind::PowerPlant,
            level: 3,
            product: None,
            dorm_beds: None,
            dorm_ambience_level: None,
        });
    }
    for i in 1..=4 {
        rooms.push(ContractRoomBlueprint {
            id: format!("dorm_{i}"),
            kind: ContractFacilityKind::Dormitory,
            level: 5,
            product: None,
            dorm_beds: Some(5),
            dorm_ambience_level: Some(5),
        });
    }
    rooms.push(ContractRoomBlueprint {
        id: "meeting".to_string(),
        kind: ContractFacilityKind::MeetingRoom,
        level: 3,
        product: None,
        dorm_beds: None,
        dorm_ambience_level: None,
    });
    rooms.push(ContractRoomBlueprint {
        id: "workshop".to_string(),
        kind: ContractFacilityKind::Workshop,
        level: 3,
        product: None,
        dorm_beds: None,
        dorm_ambience_level: None,
    });
    rooms.push(ContractRoomBlueprint {
        id: "office".to_string(),
        kind: ContractFacilityKind::Office,
        level: 3,
        product: None,
        dorm_beds: None,
        dorm_ambience_level: None,
    });
    rooms.push(recycle_room_blueprint("recycle".to_string()));
    ContractBaseBlueprint {
        template: Some("243".to_string()),
        drone_cap: 135,
        scenario: ContractBlueprintScenario::default(),
        rooms,
    }
}

fn parse_imported_room_product(
    kind: ContractFacilityKind,
    raw: Option<&str>,
) -> Option<ContractRoomProduct> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_lowercase();
    match kind {
        ContractFacilityKind::TradePost => {
            if matches!(
                lower.as_str(),
                "orundum" | "originium shard" | "originium" | "oru" | "开采协力"
            ) || s == "Orundum"
            {
                Some(ContractRoomProduct::Trade(ContractTradeRoomProduct {
                    trade: ContractTradeProductSpec {
                        order: ContractTradeOrderKind::Originium,
                    },
                }))
            } else if matches!(lower.as_str(), "lmd" | "gold" | "pure gold" | "龙门商法")
                || s == "LMD"
            {
                Some(ContractRoomProduct::Trade(ContractTradeRoomProduct {
                    trade: ContractTradeProductSpec {
                        order: ContractTradeOrderKind::Gold,
                    },
                }))
            } else {
                None
            }
        }
        ContractFacilityKind::Factory => {
            let recipe = if lower == "all" || s == "通用生产" {
                Some(ContractFactoryRecipeKind::All)
            } else if matches!(
                lower.as_str(),
                "battle record" | "exp" | "exp3" | "作战记录"
            ) {
                Some(ContractFactoryRecipeKind::BattleRecord)
            } else if matches!(
                lower.as_str(),
                "originium shard" | "originium" | "ori" | "orirock" | "源石碎片"
            ) {
                Some(ContractFactoryRecipeKind::Originium)
            } else if matches!(lower.as_str(), "pure gold" | "gold" | "贵金属") {
                Some(ContractFactoryRecipeKind::Gold)
            } else {
                None
            }?;
            Some(ContractRoomProduct::Factory(ContractFactoryRoomProduct {
                factory: ContractFactoryProductSpec { recipe },
            }))
        }
        _ => None,
    }
}

fn layout_from_contract_maa(
    plans: &[ContractMaaPlan],
    current_layout: Option<&ContractBaseBlueprint>,
) -> ContractBaseBlueprint {
    let has_current_layout = current_layout.is_some();
    let base = current_layout
        .cloned()
        .unwrap_or_else(default_243_contract_blueprint);

    fn group_slots(
        plan: &ContractMaaPlan,
        kind: ContractFacilityKind,
    ) -> Option<&[ContractMaaRoomSlot]> {
        match kind {
            ContractFacilityKind::ControlCenter => plan.rooms.control.as_deref(),
            ContractFacilityKind::TradePost => plan.rooms.trading.as_deref(),
            ContractFacilityKind::Factory => plan.rooms.manufacture.as_deref(),
            ContractFacilityKind::PowerPlant => plan.rooms.power.as_deref(),
            ContractFacilityKind::Dormitory => plan.rooms.dormitory.as_deref(),
            ContractFacilityKind::Office => plan.rooms.hire.as_deref(),
            ContractFacilityKind::MeetingRoom => plan.rooms.meeting.as_deref(),
            ContractFacilityKind::Workshop => plan.rooms.processing.as_deref(),
            _ => None,
        }
    }

    let kind_meta = [
        (ContractFacilityKind::ControlCenter, "control", 5_u8),
        (ContractFacilityKind::TradePost, "trade", 3_u8),
        (ContractFacilityKind::Factory, "manu", 3_u8),
        (ContractFacilityKind::PowerPlant, "power", 3_u8),
        (ContractFacilityKind::Dormitory, "dorm", 5_u8),
        (ContractFacilityKind::MeetingRoom, "meeting", 3_u8),
        (ContractFacilityKind::Office, "office", 3_u8),
        (ContractFacilityKind::Workshop, "workshop", 3_u8),
    ];

    let apply_product_override = |room: &mut ContractRoomBlueprint, kind_idx: usize| {
        if let Some(imported_prod) = plans
            .iter()
            .filter_map(|p| group_slots(p, room.kind))
            .filter_map(|s| s.get(kind_idx))
            .find_map(|slot| parse_imported_room_product(room.kind, slot.product.as_deref()))
        {
            room.product = Some(match imported_prod {
                ContractRoomProduct::Trade(mut t) if room.level < 3 => {
                    t.trade.order = ContractTradeOrderKind::Gold;
                    ContractRoomProduct::Trade(t)
                }
                other => other,
            });
        }
    };

    let make_extra_room =
        |kind: ContractFacilityKind, prefix: &str, default_level: u8, idx: usize| {
            let id = if matches!(
                kind,
                ContractFacilityKind::ControlCenter
                    | ContractFacilityKind::MeetingRoom
                    | ContractFacilityKind::Office
                    | ContractFacilityKind::Workshop
            ) && idx == 0
            {
                prefix.to_string()
            } else {
                format!("{prefix}_{}", idx + 1)
            };
            let mut room = ContractRoomBlueprint {
                id,
                kind,
                level: default_level,
                product: match kind {
                    ContractFacilityKind::TradePost => {
                        Some(ContractRoomProduct::Trade(ContractTradeRoomProduct {
                            trade: ContractTradeProductSpec {
                                order: ContractTradeOrderKind::Gold,
                            },
                        }))
                    }
                    ContractFacilityKind::Factory => {
                        Some(ContractRoomProduct::Factory(ContractFactoryRoomProduct {
                            factory: ContractFactoryProductSpec {
                                recipe: ContractFactoryRecipeKind::Gold,
                            },
                        }))
                    }
                    _ => None,
                },
                dorm_beds: (kind == ContractFacilityKind::Dormitory).then_some(5),
                dorm_ambience_level: (kind == ContractFacilityKind::Dormitory).then_some(5),
            };
            apply_product_override(&mut room, idx);
            room
        };

    let mut rooms: Vec<ContractRoomBlueprint> = Vec::new();
    if has_current_layout {
        // Preserve room order while updating products and normalizing the legacy recycle ID.
        let mut recycle_id_available = !base.rooms.iter().any(|r| r.id == "recycle");
        let mut seen_counts: HashMap<ContractFacilityKind, usize> = HashMap::new();
        for existing_room in &base.rooms {
            let mut room = existing_room.clone();
            if room.kind == ContractFacilityKind::Recycle
                && room.id == "recycling_station"
                && recycle_id_available
            {
                room.id = "recycle".to_string();
                recycle_id_available = false;
            }
            let idx = *seen_counts.get(&room.kind).unwrap_or(&0);
            seen_counts.insert(room.kind, idx + 1);
            if kind_meta.iter().any(|(k, _, _)| *k == room.kind) {
                apply_product_override(&mut room, idx);
            }
            rooms.push(room);
        }
        for (kind, prefix, default_level) in kind_meta {
            let existing_cnt = *seen_counts.get(&kind).unwrap_or(&0);
            let spec_max = plans
                .iter()
                .filter_map(|p| group_slots(p, kind))
                .map(|s| s.len())
                .max()
                .unwrap_or(0);
            for idx in existing_cnt..spec_max {
                rooms.push(make_extra_room(kind, prefix, default_level, idx));
            }
        }
        if !seen_counts.contains_key(&ContractFacilityKind::Recycle) {
            let mut id = "recycle".to_string();
            let mut suffix = 2;
            while rooms.iter().any(|r| r.id == id) {
                id = format!("recycle_{suffix}");
                suffix += 1;
            }
            rooms.push(recycle_room_blueprint(id));
        }
        if !seen_counts.contains_key(&ContractFacilityKind::TrainingRoom)
            && plans
                .iter()
                .any(|p| p.rooms.training.as_ref().is_some_and(|v| !v.is_empty()))
        {
            rooms.push(ContractRoomBlueprint {
                id: "training_room".to_string(),
                kind: ContractFacilityKind::TrainingRoom,
                level: 3,
                product: None,
                dorm_beds: None,
                dorm_ambience_level: None,
            });
        }
    } else {
        for (kind, prefix, default_level) in kind_meta {
            let existing: Vec<&ContractRoomBlueprint> =
                base.rooms.iter().filter(|r| r.kind == kind).collect();
            let specified: Vec<&[ContractMaaRoomSlot]> =
                plans.iter().filter_map(|p| group_slots(p, kind)).collect();
            if specified.is_empty() {
                rooms.extend(existing.into_iter().cloned());
                continue;
            }
            let max_len = specified
                .iter()
                .map(|s| s.len())
                .max()
                .unwrap_or(0)
                .max(existing.len());
            for idx in 0..max_len {
                let mut room = existing
                    .get(idx)
                    .copied()
                    .cloned()
                    .unwrap_or_else(|| make_extra_room(kind, prefix, default_level, idx));
                apply_product_override(&mut room, idx);
                rooms.push(room);
            }
        }

        if let Some(recycle_bp) = base
            .rooms
            .iter()
            .find(|r| r.kind == ContractFacilityKind::Recycle)
        {
            rooms.push(recycle_bp.clone());
        } else {
            rooms.push(recycle_room_blueprint("recycle".to_string()));
        }

        if let Some(training_bp) = base
            .rooms
            .iter()
            .find(|r| r.kind == ContractFacilityKind::TrainingRoom)
        {
            rooms.push(training_bp.clone());
        } else if plans
            .iter()
            .any(|p| p.rooms.training.as_ref().is_some_and(|v| !v.is_empty()))
        {
            rooms.push(ContractRoomBlueprint {
                id: "training_room".to_string(),
                kind: ContractFacilityKind::TrainingRoom,
                level: 3,
                product: None,
                dorm_beds: None,
                dorm_ambience_level: None,
            });
        }
    }

    let trading_cnt = rooms
        .iter()
        .filter(|r| r.kind == ContractFacilityKind::TradePost)
        .count();
    let manu_cnt = rooms
        .iter()
        .filter(|r| r.kind == ContractFacilityKind::Factory)
        .count();
    let power_cnt = rooms
        .iter()
        .filter(|r| r.kind == ContractFacilityKind::PowerPlant)
        .count();
    let template = if trading_cnt > 0 && manu_cnt > 0 && power_cnt > 0 {
        Some(format!("{trading_cnt}{manu_cnt}{power_cnt}"))
    } else {
        base.template
            .clone()
            .or_else(|| Some("imported".to_string()))
    };

    ContractBaseBlueprint {
        template,
        drone_cap: base.drone_cap,
        scenario: base.scenario,
        rooms,
    }
}

fn period_duration_minutes(period: Option<&[[String; 2]]>) -> Option<u32> {
    let ranges = period?;
    if ranges.is_empty() {
        return None;
    }
    let mut total = 0_u32;
    for [start_s, end_s] in ranges {
        let start = parse_hhmm(start_s)?;
        let end = parse_hhmm(end_s)?;
        total = total.saturating_add(((end + MINUTES_PER_DAY - start) % MINUTES_PER_DAY) + 1);
    }
    (total > 0).then_some(total)
}

pub(crate) fn contract_maa_schedule_to_import_response(
    orig_schedule: ContractMaaSchedule,
    detected_format: ScheduleExternalFormat,
    meta: ParsedScheduleMetadata,
    current_layout: Option<&ContractBaseBlueprint>,
    operbox: Option<&[ContractOperBoxEntry]>,
    cancel: &CancelToken,
) -> Result<ScheduleImportResponse> {
    cancel.check()?;
    let mut lossy_notes = Vec::new();

    let (expanded_plans, source_indexes) = if let (Some(base_plans), Some(indexes)) =
        (meta.baseline_plans.as_ref(), meta.source_indexes.as_ref())
    {
        if !base_plans.is_empty() && indexes.len() == base_plans.len() {
            (base_plans.clone(), indexes.clone())
        } else {
            normalize_maa_plans_for_import(&orig_schedule.plans, &mut lossy_notes, cancel)?
        }
    } else {
        normalize_maa_plans_for_import(&orig_schedule.plans, &mut lossy_notes, cancel)?
    };

    let layout = layout_from_contract_maa(&orig_schedule.plans, current_layout);
    let owned_names: Option<HashSet<&str>> = operbox.map(|list| {
        list.iter()
            .filter(|e| e.own)
            .map(|e| e.name.as_str())
            .collect()
    });

    let schedule_mode = if orig_schedule
        .plans
        .iter()
        .any(|p| p.period.as_ref().is_some_and(|v| !v.is_empty()))
    {
        ManualScheduleMode::Period
    } else {
        ManualScheduleMode::Sequential
    };
    let start_time = expanded_plans
        .first()
        .and_then(|p| p.period.as_ref())
        .and_then(|v| v.first())
        .map(|r| r[0].clone());

    let shift_count = expanded_plans.len();
    let mut shifts = Vec::with_capacity(shift_count);
    let mut shift_baselines = Vec::with_capacity(shift_count);
    let mut shift_room_baselines = Vec::with_capacity(shift_count);
    let mut external_names_seen: HashSet<String> = HashSet::new();
    let mut external_operator_names: Vec<String> = Vec::new();
    let mut drone_targets: Vec<Option<String>> = vec![None; shift_count];

    for (shift_idx, plan) in expanded_plans.iter().enumerate() {
        if let Some(drones) = plan.drones.as_ref() {
            if drones.enable && matches!(drones.room.as_str(), "trading" | "manufacture") {
                let target_kind = if drones.room == "trading" {
                    ContractFacilityKind::TradePost
                } else {
                    ContractFacilityKind::Factory
                };
                if let Some(room_bp) = layout
                    .rooms
                    .iter()
                    .filter(|r| r.kind == target_kind)
                    .nth(usize::from(drones.index.saturating_sub(1)))
                {
                    let target_shift = (shift_idx + shift_count - 1) % shift_count;
                    drone_targets[target_shift] = Some(room_bp.id.clone());
                }
            }
        }
    }

    let base_bp: BaseBlueprint = (&layout).into();
    for (shift_idx, plan) in expanded_plans.iter().enumerate() {
        cancel.check()?;
        let period_min = period_duration_minutes(plan.period.as_deref());
        let duration_hours = period_min
            .map(|m| f64::from(m) / 60.0)
            .or_else(|| {
                plan.duration
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .map(|d| d / 60.0)
            })
            .unwrap_or(if shift_count == 1 { 24.0 } else { 12.0 });

        let group_map: HashMap<&str, &[Option<String>]> = plan
            .groups
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|g| (g.name.as_str(), g.operators.as_slice()))
            .collect();

        let mut group_indices: HashMap<ContractFacilityKind, usize> = HashMap::new();
        let mut room_inputs = Vec::new();
        let mut room_baselines = Vec::new();
        let mut training_assist: Option<String> = None;

        for (bp_room_idx, bp_room) in layout.rooms.iter().enumerate() {
            let core_room = &base_bp.rooms[bp_room_idx];
            let cap = manual_room_capacity(core_room);
            let idx = *group_indices.get(&bp_room.kind).unwrap_or(&0);
            group_indices.insert(bp_room.kind, idx + 1);

            if bp_room.kind == ContractFacilityKind::TrainingRoom {
                if let Some(t) = plan.rooms.training.as_deref().and_then(|v| v.get(idx)) {
                    let trainee = t
                        .operators_b
                        .as_deref()
                        .and_then(|v| v.first())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let trainer = t
                        .operators_a
                        .as_deref()
                        .and_then(|v| v.first())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    if let Some(ref tr) = trainer {
                        training_assist = Some(tr.clone());
                    }
                    let mut slots = Vec::new();
                    if trainee.is_some() || trainer.is_some() {
                        for name_opt in [trainee.clone(), trainer.clone()] {
                            let is_ext = name_opt.as_deref().is_some_and(|n| {
                                owned_names.as_ref().is_some_and(|o| !o.contains(n))
                            });
                            if let (true, Some(ref n)) = (is_ext, &name_opt) {
                                if external_names_seen.insert(n.clone()) {
                                    external_operator_names.push(n.clone());
                                }
                            }
                            slots.push(ContractShiftSlotAssignment {
                                operator: name_opt,
                                skill_index: None,
                                is_locked: false,
                                is_autofill: false,
                                is_external: is_ext,
                            });
                        }
                    }
                    let base_ops = slots.iter().map(|s| s.operator.clone()).collect();
                    let base_skills = slots.iter().map(|s| s.skill_index).collect();
                    room_inputs.push(ContractScheduleExportRoomInput {
                        room_id: bp_room.id.clone(),
                        facility: Some(bp_room.kind),
                        level: Some(bp_room.level),
                        slots,
                        autofill: None,
                        autofill_slots: Vec::new(),
                        candidates: Vec::new(),
                        skip: t.skip.unwrap_or(false),
                        use_groups: None,
                        maa_group_name: None,
                        product: None,
                        manual_skill_efficiency_pct: None,
                    });
                    room_baselines.push(ContractScheduleImportRoomBaseline {
                        room_id: bp_room.id.clone(),
                        operators: base_ops,
                        skill_indexes: base_skills,
                        locked: false,
                        autofill: None,
                        autofill_slots: Vec::new(),
                        candidates: Vec::new(),
                        skip: t.skip.unwrap_or(false),
                        use_groups: None,
                        maa_group_name: None,
                        product: None,
                    });
                }
                continue;
            }

            if bp_room.kind == ContractFacilityKind::Recycle {
                if let Some(r) = plan.rooms.recycle.as_deref().and_then(|v| v.get(idx)) {
                    let mut maa_group_name: Option<String> = None;
                    let resolved_slots: Vec<(Option<String>, Option<u8>)> =
                        if r.use_operator_groups == Some(true) {
                            let candidate_group_names: Vec<&str> = r
                                .operators
                                .iter()
                                .flatten()
                                .map(|e| entry_name(e).trim())
                                .filter(|s| !s.is_empty())
                                .collect();
                            let picked = candidate_group_names
                                .iter()
                                .find_map(|gname| {
                                    let ops = group_map.get(gname)?;
                                    let all_owned = owned_names.as_ref().is_none_or(|owned| {
                                        ops.iter().flatten().all(|n| owned.contains(n.as_str()))
                                    });
                                    all_owned.then_some((*gname, *ops))
                                })
                                .or_else(|| {
                                    candidate_group_names.iter().find_map(|gname| {
                                        group_map.get(gname).map(|ops| (*gname, *ops))
                                    })
                                });
                            if let Some((gname, ops)) = picked {
                                maa_group_name = Some(gname.to_string());
                                ops.iter().take(cap).map(|o| (o.clone(), None)).collect()
                            } else {
                                Vec::new()
                            }
                        } else {
                            r.operators
                                .iter()
                                .take(cap)
                                .map(|entry_opt| match entry_opt {
                                    Some(ContractMaaOperatorEntry::Name(n)) => {
                                        let t = n.trim();
                                        ((!t.is_empty()).then(|| t.to_string()), None)
                                    }
                                    Some(ContractMaaOperatorEntry::Detailed(
                                        ContractMaaDetailedOperator { name, skill },
                                    )) => {
                                        let t = name.trim();
                                        (
                                            (!t.is_empty()).then(|| t.to_string()),
                                            skill.as_ref().copied(),
                                        )
                                    }
                                    None => (None, None),
                                })
                                .collect()
                        };
                    let slots: Vec<ContractShiftSlotAssignment> = resolved_slots
                        .into_iter()
                        .map(|(name, skill)| {
                            let is_ext = name.as_deref().is_some_and(|n| {
                                owned_names.as_ref().is_some_and(|o| !o.contains(n))
                            });
                            if let (true, Some(ref n)) = (is_ext, &name) {
                                if external_names_seen.insert(n.clone()) {
                                    external_operator_names.push(n.clone());
                                }
                            }
                            ContractShiftSlotAssignment {
                                operator: name,
                                skill_index: skill,
                                is_locked: false,
                                is_autofill: false,
                                is_external: is_ext,
                            }
                        })
                        .collect();
                    let base_ops: Vec<Option<String>> =
                        slots.iter().map(|s| s.operator.clone()).collect();
                    let base_skills: Vec<Option<u8>> =
                        slots.iter().map(|s| s.skill_index).collect();
                    room_inputs.push(ContractScheduleExportRoomInput {
                        room_id: bp_room.id.clone(),
                        facility: Some(bp_room.kind),
                        level: Some(bp_room.level),
                        slots,
                        autofill: r.autofill,
                        autofill_slots: Vec::new(),
                        candidates: r.candidates.clone().unwrap_or_default(),
                        skip: r.skip.unwrap_or(false),
                        use_groups: r.use_operator_groups,
                        maa_group_name: maa_group_name.clone(),
                        product: None,
                        manual_skill_efficiency_pct: None,
                    });
                    room_baselines.push(ContractScheduleImportRoomBaseline {
                        room_id: bp_room.id.clone(),
                        operators: base_ops,
                        skill_indexes: base_skills,
                        locked: false,
                        autofill: r.autofill,
                        autofill_slots: Vec::new(),
                        candidates: r.candidates.clone().unwrap_or_default(),
                        skip: r.skip.unwrap_or(false),
                        use_groups: r.use_operator_groups,
                        maa_group_name,
                        product: None,
                    });
                }
                continue;
            }

            let slot_opt = match bp_room.kind {
                ContractFacilityKind::ControlCenter => {
                    plan.rooms.control.as_deref().and_then(|v| v.get(idx))
                }
                ContractFacilityKind::TradePost => {
                    plan.rooms.trading.as_deref().and_then(|v| v.get(idx))
                }
                ContractFacilityKind::Factory => {
                    plan.rooms.manufacture.as_deref().and_then(|v| v.get(idx))
                }
                ContractFacilityKind::PowerPlant => {
                    plan.rooms.power.as_deref().and_then(|v| v.get(idx))
                }
                ContractFacilityKind::Dormitory => {
                    plan.rooms.dormitory.as_deref().and_then(|v| v.get(idx))
                }
                ContractFacilityKind::Office => plan.rooms.hire.as_deref().and_then(|v| v.get(idx)),
                ContractFacilityKind::MeetingRoom => {
                    plan.rooms.meeting.as_deref().and_then(|v| v.get(idx))
                }
                ContractFacilityKind::Workshop => {
                    plan.rooms.processing.as_deref().and_then(|v| v.get(idx))
                }
                _ => None,
            };

            let Some(src) = slot_opt else {
                continue;
            };

            let mut maa_group_name: Option<String> = None;
            let resolved_slots: Vec<(Option<String>, Option<u8>)> =
                if src.use_operator_groups == Some(true) {
                    let candidate_group_names: Vec<&str> = src
                        .operators
                        .iter()
                        .flatten()
                        .map(|e| entry_name(e).trim())
                        .filter(|s| !s.is_empty())
                        .collect();
                    let picked = candidate_group_names
                        .iter()
                        .find_map(|gname| {
                            let ops = group_map.get(gname)?;
                            let all_owned = owned_names.as_ref().is_none_or(|owned| {
                                ops.iter().flatten().all(|n| owned.contains(n.as_str()))
                            });
                            all_owned.then_some((*gname, *ops))
                        })
                        .or_else(|| {
                            candidate_group_names
                                .iter()
                                .find_map(|gname| group_map.get(gname).map(|ops| (*gname, *ops)))
                        });
                    if let Some((gname, ops)) = picked {
                        maa_group_name = Some(gname.to_string());
                        ops.iter().take(cap).map(|o| (o.clone(), None)).collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    src.operators
                        .iter()
                        .take(cap)
                        .map(|entry_opt| match entry_opt {
                            Some(ContractMaaOperatorEntry::Name(n)) => {
                                let t = n.trim();
                                ((!t.is_empty()).then(|| t.to_string()), None)
                            }
                            Some(ContractMaaOperatorEntry::Detailed(
                                ContractMaaDetailedOperator { name, skill },
                            )) => {
                                let t = name.trim();
                                (
                                    (!t.is_empty()).then(|| t.to_string()),
                                    skill.as_ref().copied(),
                                )
                            }
                            None => (None, None),
                        })
                        .collect()
                };

            let slots: Vec<ContractShiftSlotAssignment> = resolved_slots
                .into_iter()
                .map(|(name, skill)| {
                    let is_ext = name
                        .as_deref()
                        .is_some_and(|n| owned_names.as_ref().is_some_and(|o| !o.contains(n)));
                    if let (true, Some(ref n)) = (is_ext, &name) {
                        if external_names_seen.insert(n.clone()) {
                            external_operator_names.push(n.clone());
                        }
                    }
                    ContractShiftSlotAssignment {
                        operator: name,
                        skill_index: skill,
                        is_locked: false,
                        is_autofill: false,
                        is_external: is_ext,
                    }
                })
                .collect();

            let mut af_slots: Vec<usize> = if src.autofill == Some(false) {
                Vec::new()
            } else {
                src.autofill_slots
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .copied()
                    .filter(|&i| {
                        i < cap
                            && slots
                                .get(i)
                                .and_then(|s| s.operator.as_deref())
                                .is_none_or(|n| n.trim().is_empty())
                    })
                    .collect()
            };
            af_slots.sort_unstable();
            af_slots.dedup();

            let product = parse_imported_room_product(bp_room.kind, src.product.as_deref()).map(
                |p| match p {
                    ContractRoomProduct::Trade(mut t) if bp_room.level < 3 => {
                        t.trade.order = ContractTradeOrderKind::Gold;
                        ContractRoomProduct::Trade(t)
                    }
                    other => other,
                },
            );

            let base_ops: Vec<Option<String>> = slots.iter().map(|s| s.operator.clone()).collect();
            let base_skills: Vec<Option<u8>> = slots.iter().map(|s| s.skill_index).collect();
            let candidates = src.candidates.clone().unwrap_or_default();

            room_inputs.push(ContractScheduleExportRoomInput {
                room_id: bp_room.id.clone(),
                facility: Some(bp_room.kind),
                level: Some(bp_room.level),
                slots,
                // Bug #2: preserve original `autofill: Option<bool>` verbatim (keep `None` when omitted!).
                autofill: src.autofill,
                autofill_slots: af_slots.clone(),
                candidates: candidates.clone(),
                skip: src.skip,
                use_groups: src.use_operator_groups,
                maa_group_name: maa_group_name.clone(),
                product: product.clone(),
                manual_skill_efficiency_pct: None,
            });
            room_baselines.push(ContractScheduleImportRoomBaseline {
                room_id: bp_room.id.clone(),
                operators: base_ops,
                skill_indexes: base_skills,
                locked: false,
                autofill: src.autofill,
                autofill_slots: af_slots,
                candidates,
                skip: src.skip,
                use_groups: src.use_operator_groups,
                maa_group_name,
                product,
            });
        }

        let fiammetta_target = if plan.fiammetta.enable && !plan.fiammetta.target.trim().is_empty()
        {
            let t = plan.fiammetta.target.trim().to_string();
            if owned_names
                .as_ref()
                .is_some_and(|o| !o.contains(t.as_str()))
                && external_names_seen.insert(t.clone())
            {
                external_operator_names.push(t.clone());
            }
            Some(t)
        } else {
            None
        };

        let shift_name = Some(plan.name.clone());
        let shift_periods = plan.period.clone();
        let shift_drone_target = drone_targets[shift_idx].clone();
        let shift_empty_recycle = plan.rooms.recycle.as_ref().is_some_and(|v| v.is_empty());
        let shift_maa_groups = plan.groups.clone();

        shift_baselines.push(ContractScheduleImportShiftBaseline {
            name: shift_name.clone(),
            duration_hours,
            periods: shift_periods.clone(),
            fiammetta_target: fiammetta_target.clone(),
            drone_target_room_id: shift_drone_target.clone(),
            training_assist: training_assist.clone(),
            empty_recycle: shift_empty_recycle,
            maa_groups: shift_maa_groups.clone(),
        });
        shifts.push(ContractScheduleExportShiftInput {
            name: shift_name,
            duration_hours,
            periods: shift_periods,
            rooms: room_inputs,
            fiammetta_target,
            drone_target_room_id: shift_drone_target,
            training_assist,
            empty_recycle: shift_empty_recycle,
            maa_groups: shift_maa_groups,
        });
        shift_room_baselines.push(room_baselines);
    }

    let import_context = Some(ContractScheduleImportContext {
        title: meta.title,
        author: meta.author,
        description: meta.description,
        id: meta.id,
        building_type: meta.building_type,
        plan_times: meta.plan_times,
        plans: orig_schedule.plans,
        source_indexes,
        shift_baselines,
        shift_room_baselines,
    });

    Ok(ScheduleImportResponse {
        detected_format,
        layout,
        schedule: ContractScheduleDraft {
            schedule_mode,
            start_time,
            external_operator_names,
            shifts,
        },
        import_context,
        lossy_notes,
    })
}
