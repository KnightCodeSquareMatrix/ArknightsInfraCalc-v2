use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;

use crate::cancel::CancelToken;
use crate::contracts::{
    ContractBaseBlueprint, ContractBlueprintScenario, ContractFacilityKind,
    ContractFactoryProductSpec, ContractFactoryRecipeKind, ContractFactoryRoomProduct,
    ContractMaaDetailedOperator, ContractMaaFiammetta, ContractMaaOperatorEntry, ContractMaaPlan,
    ContractMaaRoomSlot, ContractMaaRooms, ContractMaaSchedule, ContractMowerConf,
    ContractMowerFacility, ContractMowerPlanDocument, ContractMowerPlanEntry, ContractOperBoxEntry,
    ContractRoomBlueprint, ContractRoomProduct, ContractRotationMode,
    ContractScheduleExportRoomInput, ContractScheduleExportShiftInput, ContractTradeOrderKind,
    ContractTradeProductSpec, ContractTradeRoomProduct, ScheduleExportRequest,
    ScheduleExternalFormat, ScheduleImportResponse,
};
use crate::error::{Error, Result};
use crate::layout::{BaseBlueprint, FacilityKind};
use crate::manual_eval::find_shift_room;
use crate::resolved_shift::{
    CanonicalDormLockTarget, DormLockSource, EffectiveDormBedLock, NormalizedDormLocks,
    ResolvedDormRoom, ResolvedShift, ResolvedWorkRoom,
};

use super::maa::{
    contract_maa_schedule_to_import_response, deserialize_jsonc_value, ParsedScheduleMetadata,
};

const MOWER_ROOM_KEYS: [&str; 9] = [
    "room_1_1", "room_1_2", "room_1_3", "room_2_1", "room_2_2", "room_2_3", "room_3_1", "room_3_2",
    "room_3_3",
];

#[derive(Debug, Clone, Default, Deserialize)]
struct RawMowerPlanEntry {
    #[serde(default)]
    agent: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawMowerFacility {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    plans: Option<Vec<RawMowerPlanEntry>>,
    #[serde(default)]
    product: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawMowerPlanDocument {
    #[serde(default)]
    default: String,
    plan1: BTreeMap<String, Option<RawMowerFacility>>,
}

pub(crate) fn is_mower_json_candidate(value: &serde_json::Value) -> bool {
    value.get("default").and_then(|v| v.as_str()) == Some("plan1")
        && value.get("plan1").is_some_and(|v| v.is_object())
}

fn default_mower_conf() -> ContractMowerConf {
    ContractMowerConf {
        ling_xi: 1,
        exhaust_require: String::new(),
        rest_in_full: String::new(),
        resting_priority: String::new(),
        workaholic: String::new(),
        refresh_trading: String::new(),
        refresh_drained: String::new(),
        ope_resting_priority: String::new(),
    }
}

fn normalized_facility_name(value: Option<&str>) -> String {
    value
        .unwrap_or("")
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn room_group_for_mower_name(name: Option<&str>) -> Option<&'static str> {
    let normalized = normalized_facility_name(name);
    if normalized.contains("贸易") || normalized.contains("trading") {
        return Some("trading");
    }
    if normalized.contains("制造") || normalized.contains("manufacture") || normalized == "factory"
    {
        return Some("manufacture");
    }
    if normalized.contains("发电") || normalized.contains("power") {
        return Some("power");
    }
    None
}

fn product_for_maa(group: &str, product: Option<&str>) -> Option<String> {
    let raw = product?.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.to_lowercase();
    if group == "trading" {
        if matches!(
            normalized.as_str(),
            "lmd" | "gold" | "pure gold" | "龙门商法"
        ) || raw == "LMD"
        {
            return Some("LMD".to_string());
        }
        if matches!(
            normalized.as_str(),
            "oru" | "orundum" | "originium shard" | "开采协力"
        ) || raw == "Originium Shard"
        {
            return Some("Orundum".to_string());
        }
        return None;
    }
    if group == "manufacture" {
        if matches!(
            normalized.as_str(),
            "exp" | "exp3" | "battle record" | "作战记录"
        ) {
            return Some("Battle Record".to_string());
        }
        if matches!(
            normalized.as_str(),
            "ori" | "orirock" | "originium shard" | "源石碎片"
        ) {
            return Some("Originium Shard".to_string());
        }
        if matches!(normalized.as_str(), "all" | "通用生产") {
            return Some("all".to_string());
        }
        if matches!(normalized.as_str(), "gold" | "pure gold" | "贵金属") {
            return Some("Pure Gold".to_string());
        }
    }
    None
}

fn product_for_mower(group: &str, product: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = product.map(str::trim).filter(|s| !s.is_empty()) else {
        if group == "manufacture" {
            return Err(Error::msg(
                "导出 Mower 需要为每个制造站选择具体产物（Pure Gold / Battle Record / Originium Shard）",
            ));
        }
        return Ok(None);
    };
    let normalized = raw.to_lowercase();
    if group == "trading" {
        if matches!(
            normalized.as_str(),
            "oru" | "orundum" | "originium shard" | "开采协力"
        ) {
            return Ok(Some("orundum".to_string()));
        }
        if matches!(
            normalized.as_str(),
            "lmd" | "gold" | "pure gold" | "龙门商法"
        ) {
            return Ok(Some("lmd".to_string()));
        }
        return Err(Error::msg(format!("不支持的 Mower 贸易站产物：{raw}")));
    }
    if group != "manufacture" {
        return Ok(None);
    }
    if matches!(
        normalized.as_str(),
        "exp" | "exp3" | "battle record" | "作战记录"
    ) {
        return Ok(Some("exp3".to_string()));
    }
    if matches!(
        normalized.as_str(),
        "ori" | "orirock" | "originium shard" | "源石碎片"
    ) {
        return Ok(Some("orirock".to_string()));
    }
    if matches!(normalized.as_str(), "gold" | "pure gold" | "贵金属") {
        return Ok(Some("gold".to_string()));
    }
    Err(Error::msg(
        "导出 Mower 需要为每个制造站选择具体产物（不能为通用 \"all\"）",
    ))
}

fn room_from_mower_facility(facility: &RawMowerFacility, group: &str) -> ContractMaaRoomSlot {
    let entries = facility.plans.as_deref().unwrap_or(&[]);
    let mut free_indices: Vec<usize> = Vec::new();
    let operators = entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let agent = entry.agent.trim();
            if agent == "Free" {
                free_indices.push(idx);
                None
            } else if agent.is_empty() {
                None
            } else {
                Some(ContractMaaOperatorEntry::Name(agent.to_string()))
            }
        })
        .collect();
    let has_free = !free_indices.is_empty();
    ContractMaaRoomSlot {
        preset_queue: None,
        skip: false,
        product: product_for_maa(group, facility.product.as_deref()),
        operators,
        sort: true,
        autofill: if has_free { Some(true) } else { None },
        candidates: None,
        use_operator_groups: None,
        autofill_slots: has_free.then_some(free_indices),
    }
}

fn contract_product_from_maa_str(
    kind: ContractFacilityKind,
    maa_product: Option<&str>,
) -> Option<ContractRoomProduct> {
    match kind {
        ContractFacilityKind::TradePost => {
            let order = match maa_product {
                Some("Orundum") => ContractTradeOrderKind::Originium,
                _ => ContractTradeOrderKind::Gold,
            };
            Some(ContractRoomProduct::Trade(ContractTradeRoomProduct {
                trade: ContractTradeProductSpec { order },
            }))
        }
        ContractFacilityKind::Factory => {
            let recipe = match maa_product {
                Some("Battle Record") => ContractFactoryRecipeKind::BattleRecord,
                Some("Originium Shard") => ContractFactoryRecipeKind::Originium,
                Some("all") => ContractFactoryRecipeKind::All,
                _ => ContractFactoryRecipeKind::Gold,
            };
            Some(ContractRoomProduct::Factory(ContractFactoryRoomProduct {
                factory: ContractFactoryProductSpec { recipe },
            }))
        }
        _ => None,
    }
}

pub(crate) fn import_mower_schedule_raw(
    raw_text: &str,
    current_layout: Option<&ContractBaseBlueprint>,
    operbox: Option<&[ContractOperBoxEntry]>,
    cancel: &CancelToken,
) -> Result<ScheduleImportResponse> {
    let value = deserialize_jsonc_value(raw_text, "Mower")?;
    import_mower_schedule_value(&value, current_layout, operbox, cancel)
}

pub(crate) fn import_mower_schedule_value(
    value: &serde_json::Value,
    current_layout: Option<&ContractBaseBlueprint>,
    operbox: Option<&[ContractOperBoxEntry]>,
    cancel: &CancelToken,
) -> Result<ScheduleImportResponse> {
    let parsed: RawMowerPlanDocument = serde_json::from_value(value.clone())
        .map_err(|e| Error::msg(format!("无效的 Mower plan.json 格式: {e}")))?;
    if parsed.default != "plan1" {
        return Err(Error::msg(
            "无效的 Mower plan.json：要求 default == \"plan1\"",
        ));
    }

    let mut rooms = ContractMaaRooms::default();
    let mut synthesized_rooms: Vec<ContractRoomBlueprint> = Vec::new();
    let mut room_count = 0usize;
    for (mower_key, group, id, kind, default_level) in [
        (
            "central",
            "control",
            "control",
            ContractFacilityKind::ControlCenter,
            5_u8,
        ),
        (
            "meeting",
            "meeting",
            "meeting",
            ContractFacilityKind::MeetingRoom,
            3_u8,
        ),
        (
            "contact",
            "hire",
            "office",
            ContractFacilityKind::Office,
            3_u8,
        ),
        (
            "factory",
            "processing",
            "workshop",
            ContractFacilityKind::Workshop,
            3_u8,
        ),
    ] {
        if let Some(Some(facility)) = parsed.plan1.get(mower_key) {
            let slot = room_from_mower_facility(facility, group);
            room_count += 1;
            synthesized_rooms.push(ContractRoomBlueprint {
                id: id.to_string(),
                kind,
                level: default_level,
                product: None,
                dorm_beds: None,
                dorm_ambience_level: None,
            });
            match group {
                "control" => rooms.control = Some(vec![slot]),
                "meeting" => rooms.meeting = Some(vec![slot]),
                "hire" => rooms.hire = Some(vec![slot]),
                "processing" => rooms.processing = Some(vec![slot]),
                _ => {}
            }
        }
    }

    let mut trade_cnt = 0usize;
    let mut manu_cnt = 0usize;
    let mut power_cnt = 0usize;
    for key in MOWER_ROOM_KEYS {
        let Some(Some(facility)) = parsed.plan1.get(key) else {
            continue;
        };
        let Some(group) = room_group_for_mower_name(facility.name.as_deref()) else {
            if facility.name.as_deref().is_none_or(|s| s.trim().is_empty())
                && facility.plans.as_ref().is_none_or(Vec::is_empty)
            {
                continue;
            }
            return Err(Error::msg(format!(
                "Mower 房间 {key} 名称无法识别：{:?}",
                facility.name
            )));
        };
        if rooms.trading.is_none() && rooms.manufacture.is_none() && rooms.power.is_none() {
            rooms.trading = Some(Vec::new());
            rooms.manufacture = Some(Vec::new());
            rooms.power = Some(Vec::new());
        }
        let slot = room_from_mower_facility(facility, group);
        room_count += 1;
        match group {
            "trading" => {
                trade_cnt += 1;
                synthesized_rooms.push(ContractRoomBlueprint {
                    id: key.to_string(),
                    kind: ContractFacilityKind::TradePost,
                    level: 3,
                    product: contract_product_from_maa_str(
                        ContractFacilityKind::TradePost,
                        slot.product.as_deref(),
                    ),
                    dorm_beds: None,
                    dorm_ambience_level: None,
                });
                rooms.trading.get_or_insert_with(Vec::new).push(slot);
            }
            "manufacture" => {
                manu_cnt += 1;
                synthesized_rooms.push(ContractRoomBlueprint {
                    id: key.to_string(),
                    kind: ContractFacilityKind::Factory,
                    level: 3,
                    product: contract_product_from_maa_str(
                        ContractFacilityKind::Factory,
                        slot.product.as_deref(),
                    ),
                    dorm_beds: None,
                    dorm_ambience_level: None,
                });
                rooms.manufacture.get_or_insert_with(Vec::new).push(slot);
            }
            "power" => {
                power_cnt += 1;
                synthesized_rooms.push(ContractRoomBlueprint {
                    id: key.to_string(),
                    kind: ContractFacilityKind::PowerPlant,
                    level: 3,
                    product: None,
                    dorm_beds: None,
                    dorm_ambience_level: None,
                });
                rooms.power.get_or_insert_with(Vec::new).push(slot);
            }
            _ => {}
        }
    }

    let dorm_keys = ["dormitory_1", "dormitory_2", "dormitory_3", "dormitory_4"];
    let dorm_count = dorm_keys
        .iter()
        .enumerate()
        .filter_map(|(idx, key)| {
            parsed
                .plan1
                .get(*key)
                .and_then(|v| v.as_ref())
                .map(|_| idx + 1)
        })
        .max()
        .unwrap_or(0);
    if dorm_count > 0 {
        let dorms: Vec<ContractMaaRoomSlot> = dorm_keys[..dorm_count]
            .iter()
            .enumerate()
            .map(|(idx, key)| {
                let fac = parsed
                    .plan1
                    .get(*key)
                    .and_then(|v| v.as_ref())
                    .cloned()
                    .unwrap_or_default();
                synthesized_rooms.push(ContractRoomBlueprint {
                    id: format!("dorm_{}", idx + 1),
                    kind: ContractFacilityKind::Dormitory,
                    level: 5,
                    product: None,
                    dorm_beds: Some(5),
                    dorm_ambience_level: Some(5),
                });
                room_from_mower_facility(&fac, "dormitory")
            })
            .collect();
        room_count += dorms.len();
        rooms.dormitory = Some(dorms);
    }

    if room_count == 0 {
        return Err(Error::msg("Mower plan1 未包含任何可识别的基建房间"));
    }

    let has_declared_prod = trade_cnt + manu_cnt + power_cnt > 0;
    let merged_layout = if let Some(cur) = current_layout {
        let mut used_cur_indices: HashSet<usize> = HashSet::new();
        let mut matched_cur_idx: Vec<Option<usize>> = vec![None; synthesized_rooms.len()];
        for (i, room) in synthesized_rooms.iter().enumerate() {
            if let Some(cur_idx) = cur
                .rooms
                .iter()
                .enumerate()
                .find(|(cur_idx, r)| {
                    !used_cur_indices.contains(cur_idx) && r.id == room.id && r.kind == room.kind
                })
                .map(|(cur_idx, _)| cur_idx)
            {
                used_cur_indices.insert(cur_idx);
                matched_cur_idx[i] = Some(cur_idx);
            }
        }
        for (i, room) in synthesized_rooms.iter().enumerate() {
            if matched_cur_idx[i].is_some() {
                continue;
            }
            if let Some(cur_idx) = cur
                .rooms
                .iter()
                .enumerate()
                .find(|(cur_idx, r)| !used_cur_indices.contains(cur_idx) && r.kind == room.kind)
                .map(|(cur_idx, _)| cur_idx)
            {
                used_cur_indices.insert(cur_idx);
                matched_cur_idx[i] = Some(cur_idx);
            }
        }
        let mut used_room_ids: HashSet<String> = HashSet::new();
        if has_declared_prod {
            for r in &synthesized_rooms {
                if matches!(
                    r.kind,
                    ContractFacilityKind::TradePost
                        | ContractFacilityKind::Factory
                        | ContractFacilityKind::PowerPlant
                ) {
                    used_room_ids.insert(r.id.clone());
                }
            }
        } else {
            for r in &cur.rooms {
                if matches!(
                    r.kind,
                    ContractFacilityKind::TradePost
                        | ContractFacilityKind::Factory
                        | ContractFacilityKind::PowerPlant
                ) {
                    used_room_ids.insert(r.id.clone());
                }
            }
        }
        let mut merged_rooms: Vec<ContractRoomBlueprint> =
            Vec::with_capacity(synthesized_rooms.len());
        for (i, mut room) in synthesized_rooms.into_iter().enumerate() {
            let is_prod = matches!(
                room.kind,
                ContractFacilityKind::TradePost
                    | ContractFacilityKind::Factory
                    | ContractFacilityKind::PowerPlant
            );
            if let Some(cur_idx) = matched_cur_idx[i] {
                let cur_room = &cur.rooms[cur_idx];
                room.level = cur_room.level;
                if room.kind == ContractFacilityKind::Dormitory {
                    room.dorm_beds = cur_room.dorm_beds.or(room.dorm_beds);
                    room.dorm_ambience_level =
                        cur_room.dorm_ambience_level.or(room.dorm_ambience_level);
                }
                if !is_prod && !used_room_ids.contains(&cur_room.id) {
                    room.id = cur_room.id.clone();
                }
            }
            if !is_prod {
                if !used_room_ids.insert(room.id.clone()) {
                    let base_id = room.id.clone();
                    let mut suffix = 2usize;
                    while used_room_ids.contains(&format!("{base_id}_{suffix}")) {
                        suffix += 1;
                    }
                    room.id = format!("{base_id}_{suffix}");
                    used_room_ids.insert(room.id.clone());
                }
            }
            merged_rooms.push(room);
        }
        if !has_declared_prod {
            for r in &cur.rooms {
                if matches!(
                    r.kind,
                    ContractFacilityKind::TradePost
                        | ContractFacilityKind::Factory
                        | ContractFacilityKind::PowerPlant
                ) {
                    merged_rooms.push(r.clone());
                }
            }
        }
        if dorm_count == 0 {
            for r in &cur.rooms {
                if r.kind == ContractFacilityKind::Dormitory {
                    let mut extra = r.clone();
                    if !used_room_ids.insert(extra.id.clone()) {
                        let base_id = extra.id.clone();
                        let mut suffix = 2usize;
                        while used_room_ids.contains(&format!("{base_id}_{suffix}")) {
                            suffix += 1;
                        }
                        extra.id = format!("{base_id}_{suffix}");
                        used_room_ids.insert(extra.id.clone());
                    }
                    merged_rooms.push(extra);
                }
            }
        }
        for r in &cur.rooms {
            if matches!(
                r.kind,
                ContractFacilityKind::Recycle | ContractFacilityKind::TrainingRoom
            ) {
                let mut extra = r.clone();
                if !used_room_ids.insert(extra.id.clone()) {
                    let base_id = extra.id.clone();
                    let mut suffix = 2usize;
                    while used_room_ids.contains(&format!("{base_id}_{suffix}")) {
                        suffix += 1;
                    }
                    extra.id = format!("{base_id}_{suffix}");
                    used_room_ids.insert(extra.id.clone());
                }
                merged_rooms.push(extra);
            }
        }
        ContractBaseBlueprint {
            template: if trade_cnt > 0 && manu_cnt > 0 && power_cnt > 0 {
                Some(format!("{trade_cnt}{manu_cnt}{power_cnt}"))
            } else {
                cur.template
                    .clone()
                    .or_else(|| Some("imported".to_string()))
            },
            drone_cap: cur.drone_cap,
            scenario: cur.scenario.clone(),
            rooms: merged_rooms,
        }
    } else {
        ContractBaseBlueprint {
            template: if trade_cnt > 0 && manu_cnt > 0 && power_cnt > 0 {
                Some(format!("{trade_cnt}{manu_cnt}{power_cnt}"))
            } else {
                Some("imported".to_string())
            },
            drone_cap: 135,
            scenario: ContractBlueprintScenario::default(),
            rooms: synthesized_rooms,
        }
    };

    let plan = ContractMaaPlan {
        name: "Mower plan".to_string(),
        description: None,
        duration: Some(1440.0),
        period: None,
        groups: None,
        fiammetta: ContractMaaFiammetta {
            enable: false,
            target: String::new(),
            order: "pre".to_string(),
        },
        drones: None,
        rooms,
    };
    let schedule = ContractMaaSchedule {
        author: None,
        title: Some("Mower plan".to_string()),
        description: Some("由 Mower plan.json 导入".to_string()),
        id: None,
        building_type: None,
        plan_times: Some("1班".to_string()),
        plans: vec![plan],
    };

    let mut resp = contract_maa_schedule_to_import_response(
        schedule,
        ScheduleExternalFormat::Mower,
        ParsedScheduleMetadata::default(),
        Some(&merged_layout),
        operbox,
        cancel,
    )?;
    // Mower imports do not carry an MAA import_context skeleton.
    resp.import_context = None;
    Ok(resp)
}

fn slot_operator_name(entry: &ContractMaaOperatorEntry) -> &str {
    match entry {
        ContractMaaOperatorEntry::Name(name) => name.as_str(),
        ContractMaaOperatorEntry::Detailed(ContractMaaDetailedOperator { name, .. }) => {
            name.as_str()
        }
    }
}

fn push_mower_entry(entries: &mut Vec<ContractMowerPlanEntry>, agent: String) {
    entries.push(ContractMowerPlanEntry {
        agent,
        group: Some(String::new()),
        replacement: Some(Vec::new()),
    });
}

#[allow(clippy::too_many_arguments)]
fn mower_facility(
    room_id: &str,
    label: &str,
    capacity: usize,
    is_dorm: bool,
    maa_room: &ContractMaaRoomSlot,
    shift_room: Option<&ContractScheduleExportRoomInput>,
    resolved_dorm: Option<&ResolvedDormRoom>,
    resolved_work: Option<&ResolvedWorkRoom>,
    active_bed_locks: Option<&BTreeMap<(String, usize), EffectiveDormBedLock>>,
    export_cycle: u8,
    active_shift: usize,
    lossy_notes: &mut Vec<String>,
) -> Result<ContractMowerFacility> {
    if maa_room.use_operator_groups == Some(true) {
        lossy_notes.push(format!(
            "Mower plan1 不支持 MAA 干员分组（{room_id}）；已展开为当前班次的实际干员名单。"
        ));
    }
    let mut plans = Vec::new();
    if is_dorm {
        if let Some(rd) = resolved_dorm {
            let cap = rd.capacity.min(5);
            let af_enabled = maa_room.autofill != Some(false);
            let effective_af_slots: Vec<usize> = if af_enabled {
                rd.effective_autofill_slots
                    .iter()
                    .copied()
                    .filter(|&i| i < cap)
                    .collect()
            } else {
                Vec::new()
            };
            let locked_empty_slots: Vec<usize> = rd
                .locked_empty_slots()
                .into_iter()
                .filter(|&i| i < cap)
                .collect();
            let typed_locked_occupied: Vec<(usize, &str)> = active_bed_locks
                .map(|locks| {
                    locks
                        .iter()
                        .filter_map(|((lock_room, slot_idx), bed_lock)| {
                            if lock_room != room_id
                                || *slot_idx >= cap
                                || bed_lock.source == DormLockSource::LegacyStringLock
                            {
                                return None;
                            }
                            match &bed_lock.target {
                                CanonicalDormLockTarget::Operator(op) => {
                                    Some((*slot_idx, op.as_str()))
                                }
                                CanonicalDormLockTarget::Empty => None,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            // D11 fail-closed checks for Mower plan1 dormitory projection:
            if !locked_empty_slots.is_empty() && !effective_af_slots.is_empty() {
                let empty_labels: Vec<String> = locked_empty_slots
                    .iter()
                    .map(|idx| (idx + 1).to_string())
                    .collect();
                let af_labels: Vec<String> = effective_af_slots
                    .iter()
                    .map(|idx| (idx + 1).to_string())
                    .collect();
                return Err(Error::msg(format!(
                    "无法无损导出 Mower：周期 {} 班次 {} 宿舍 {} 存在显式空床锁（槽位 {}）且同时包含 Free 自动补位槽位（槽位 {}）；Mower plan1 无法阻止 Free 补位占用被锁空床，请关闭该宿舍自动补位或移除空床锁。",
                    export_cycle + 1,
                    active_shift + 1,
                    room_id,
                    empty_labels.join("、"),
                    af_labels.join("、")
                )));
            }
            let last_active = (0..cap).rev().find(|&i| {
                rd.slots[i].is_occupied() || (af_enabled && rd.slots[i].is_autofill_open())
            });
            if !locked_empty_slots.is_empty() {
                if let Some(last) = last_active {
                    if let Some(&empty_idx) = locked_empty_slots.iter().find(|&&i| i < last) {
                        return Err(Error::msg(format!(
                            "无法无损导出 Mower：周期 {} 班次 {} 宿舍 {} 槽位 {} 为中间显式空床锁（其后槽位 {} 存在入驻或补位），Mower plan1 不支持空槽占位，无法保真该空床锁。",
                            export_cycle + 1,
                            active_shift + 1,
                            room_id,
                            empty_idx + 1,
                            last + 1
                        )));
                    }
                }
            }
            for &(lock_idx, op_name) in &typed_locked_occupied {
                if let Some(gap_idx) = (0..lock_idx).find(|&i| {
                    !rd.slots[i].is_occupied() && !(af_enabled && rd.slots[i].is_autofill_open())
                }) {
                    return Err(Error::msg(format!(
                        "无法无损导出 Mower：周期 {} 班次 {} 宿舍 {} 槽位 {} 显式锁定了干员 {}，但其前方槽位 {} 为空槽，Mower plan1 会紧缩空槽导致锁定位移，无法保真该槽位锁。",
                        export_cycle + 1,
                        active_shift + 1,
                        room_id,
                        lock_idx + 1,
                        op_name,
                        gap_idx + 1
                    )));
                }
            }

            let last_occupied = (0..cap).rev().find(|&i| rd.slots[i].is_occupied());
            let limit = last_active.map_or(0, |last| last + 1);
            let mut reported_interior_gap = false;
            for idx in 0..limit {
                if let Some(name) = rd.slots[idx].operator() {
                    push_mower_entry(&mut plans, name.to_string());
                } else if af_enabled && rd.slots[idx].is_autofill_open() {
                    push_mower_entry(&mut plans, "Free".to_string());
                } else if last_occupied.is_some_and(|last| idx < last) && !reported_interior_gap {
                    reported_interior_gap = true;
                    lossy_notes.push(format!(
                        "Mower plan1 不支持非 autofill 的中间空槽位（{room_id} 槽位 {}），已紧缩后续干员位置。",
                        idx + 1
                    ));
                }
            }
            return Ok(ContractMowerFacility {
                name: Some(label.to_string()),
                plans: Some(plans),
                product: None,
            });
        }
    } else if let Some(rw) = resolved_work {
        let cap = rw.capacity.min(5);
        let af_enabled = maa_room.autofill != Some(false);
        let af_set: HashSet<usize> = if af_enabled {
            shift_room
                .map(|sr| {
                    sr.autofill_slots
                        .iter()
                        .copied()
                        .filter(|&i| i < cap && rw.slots.get(i).is_some_and(Option::is_none))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            HashSet::new()
        };
        let last_occupied = rw.slots.iter().take(cap).rposition(Option::is_some);
        let max_af = af_set.iter().copied().max();
        let limit = match (last_occupied, max_af) {
            (Some(a), Some(b)) => a.max(b) + 1,
            (Some(a), None) => a + 1,
            (None, Some(b)) => b + 1,
            (None, None) => 0,
        };
        let mut reported_interior_gap = false;
        for idx in 0..limit {
            if let Some(name) = rw.slots.get(idx).and_then(|o| o.as_deref()) {
                push_mower_entry(&mut plans, name.to_string());
            } else if af_set.contains(&idx) {
                push_mower_entry(&mut plans, "Free".to_string());
            } else if last_occupied.is_some_and(|last| idx < last) && !reported_interior_gap {
                reported_interior_gap = true;
                lossy_notes.push(format!(
                    "Mower plan1 不支持非 autofill 的中间空槽位（{room_id} 槽位 {}），已紧缩后续干员位置。",
                    idx + 1
                ));
            }
        }
        return Ok(ContractMowerFacility {
            name: Some(label.to_string()),
            plans: Some(plans),
            product: None,
        });
    }

    if let Some(sr) = shift_room {
        let cap = capacity.min(5);
        let af_enabled = maa_room.autofill != Some(false);
        let af_set: HashSet<usize> = if af_enabled {
            sr.autofill_slots
                .iter()
                .copied()
                .filter(|&i| i < cap)
                .collect()
        } else {
            HashSet::new()
        };
        if is_dorm && maa_room.autofill == Some(true) && af_set.is_empty() {
            for idx in 0..cap {
                let op = sr
                    .slots
                    .get(idx)
                    .and_then(|s| s.operator.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match op {
                    Some(name) => push_mower_entry(&mut plans, name.to_string()),
                    None => push_mower_entry(&mut plans, "Free".to_string()),
                }
            }
        } else {
            let last_occupied = sr.slots.iter().take(cap).rposition(|s| {
                s.operator
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|n| !n.is_empty())
            });
            let max_af = af_set.iter().copied().max();
            let limit = match (last_occupied, max_af) {
                (Some(a), Some(b)) => a.max(b) + 1,
                (Some(a), None) => a + 1,
                (None, Some(b)) => b + 1,
                (None, None) => 0,
            };
            let mut reported_interior_gap = false;
            for idx in 0..limit {
                let op = sr
                    .slots
                    .get(idx)
                    .and_then(|s| s.operator.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(name) = op {
                    push_mower_entry(&mut plans, name.to_string());
                } else if af_set.contains(&idx) {
                    push_mower_entry(&mut plans, "Free".to_string());
                } else if last_occupied.is_some_and(|last| idx < last) && !reported_interior_gap {
                    reported_interior_gap = true;
                    lossy_notes.push(format!(
                        "Mower plan1 不支持非 autofill 的中间空槽位（{room_id} 槽位 {}），已紧缩后续干员位置。",
                        idx + 1
                    ));
                }
            }
        }
    } else {
        for op in maa_room.operators.iter().flatten() {
            let agent = slot_operator_name(op).trim();
            if !agent.is_empty() {
                push_mower_entry(&mut plans, agent.to_string());
            }
        }
        if is_dorm && maa_room.autofill == Some(true) {
            while plans.len() < capacity.min(5) {
                push_mower_entry(&mut plans, "Free".to_string());
            }
        }
    }
    Ok(ContractMowerFacility {
        name: Some(label.to_string()),
        plans: Some(plans),
        product: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn export_maa_plan_to_mower(
    maa_schedule: &ContractMaaSchedule,
    maa_plan_index: usize,
    active_shift: usize,
    blueprint: &BaseBlueprint,
    active_shift_input: &ContractScheduleExportShiftInput,
    request: &ScheduleExportRequest,
    dorm_locks: &NormalizedDormLocks,
    resolved_shift: Option<&ResolvedShift>,
    export_cycle: u8,
) -> Result<(ContractMowerPlanDocument, Vec<String>)> {
    let plan = maa_schedule.plans.get(maa_plan_index).ok_or_else(|| {
        Error::msg(format!(
            "active_shift {} out of range for exported plans ({})",
            active_shift,
            maa_schedule.plans.len()
        ))
    })?;
    let trading = plan.rooms.trading.as_deref().unwrap_or(&[]);
    let manufacture = plan.rooms.manufacture.as_deref().unwrap_or(&[]);
    let power = plan.rooms.power.as_deref().unwrap_or(&[]);
    let dormitory = plan.rooms.dormitory.as_deref().unwrap_or(&[]);

    let production_count = trading.len() + manufacture.len() + power.len();
    if production_count > 9 || dormitory.len() > 4 {
        return Err(Error::msg(format!(
            "Mower plan1 最多支持 9 个生产设施和 4 个宿舍（当前生产 {} 个、宿舍 {} 个）",
            production_count,
            dormitory.len()
        )));
    }

    let mut lossy_notes = Vec::new();
    let cycles = request.cycles.unwrap_or(1);
    let execution_complete = request.effective_execution_complete();
    if request.rotation_mode == ContractRotationMode::AutoRotation && !execution_complete {
        lossy_notes.push(format!(
            "自动轮换仅投影当前选定状态（班次 {}）至 Mower plan1，不包含动态轮换队列或菲亚连续交换指令。",
            active_shift + 1
        ));
        if !request.dorm_locks.is_empty() || !request.dorm_slot_locks.is_empty() {
            lossy_notes
                .push("自动模式不完整投影已保持固定宿舍辅助，未应用手排宿舍锁。".to_string());
        }
    } else if request.shifts.len() > 1 {
        lossy_notes.push(format!(
            "Mower plan1 为单班次格式，已按 active_shift={}（第 {} 班）导出，其余 {} 个班次未写入 Mower。",
            active_shift,
            active_shift + 1,
            request.shifts.len() - 1
        ));
    }

    if !(request.rotation_mode == ContractRotationMode::AutoRotation && !execution_complete)
        && (cycles > 1 || request.shifts.len() > 1)
    {
        let empty_step_locks = BTreeMap::new();
        let selected_locks = dorm_locks
            .active_locks_at(export_cycle, active_shift)
            .unwrap_or(&empty_step_locks);
        let has_cross_cycle_diff = (0..cycles).any(|c| {
            dorm_locks
                .active_locks_at(c, active_shift)
                .unwrap_or(&empty_step_locks)
                != selected_locks
        });
        let has_cross_shift_diff = (0..request.shifts.len()).any(|s| {
            dorm_locks
                .active_locks_at(export_cycle, s)
                .unwrap_or(&empty_step_locks)
                != selected_locks
        });
        if has_cross_cycle_diff || has_cross_shift_diff {
            lossy_notes.push(format!(
                "Mower plan1 不支持跨周期或跨班次差异化宿舍锁；已按第 {} 周期、第 {} 班次解析有效宿舍锁并丢弃其他周期/班次的差异锁。",
                export_cycle + 1,
                active_shift + 1
            ));
        }
    }

    if plan.fiammetta.enable {
        lossy_notes.push("Mower plan1 不支持 MAA Fiammetta 定向换班动作字段，已忽略。".to_string());
    }
    if plan.drones.as_ref().is_some_and(|d| d.enable) {
        lossy_notes.push("Mower plan1 不支持 MAA drones 目标字段，已忽略。".to_string());
    }
    if plan.rooms.recycle.as_ref().is_some_and(|r| !r.is_empty())
        || plan.rooms.training.as_ref().is_some_and(|t| !t.is_empty())
    {
        lossy_notes.push("Mower plan1 不包含 MAA 回收站/训练室槽位，已忽略。".to_string());
    }

    let mut plan1: BTreeMap<String, Option<ContractMowerFacility>> = BTreeMap::new();
    let mut trade_idx = 0usize;
    let mut manu_idx = 0usize;
    let mut power_idx = 0usize;
    let mut dorm_idx = 0usize;
    let mut control_idx = 0usize;
    let mut meeting_idx = 0usize;
    let mut hire_idx = 0usize;
    let mut processing_idx = 0usize;
    let explicit_prod_keys: HashSet<&str> = blueprint
        .rooms
        .iter()
        .filter(|r| {
            matches!(
                r.kind,
                FacilityKind::TradePost | FacilityKind::Factory | FacilityKind::PowerPlant
            ) && MOWER_ROOM_KEYS.contains(&r.id.0.as_str())
        })
        .map(|r| r.id.0.as_str())
        .collect();
    let active_bed_locks = dorm_locks.active_locks_at(export_cycle, active_shift);
    let mut prod_idx = 0usize;

    for room in &blueprint.rooms {
        let cap = room.operator_capacity();
        let sr = find_shift_room(active_shift_input, &room.id.0);
        let resolved_dorm = resolved_shift.and_then(|rs| rs.dorm_room(&room.id.0));
        let resolved_work = resolved_shift.and_then(|rs| rs.work_room(&room.id.0));
        match room.kind {
            FacilityKind::ControlCenter => {
                if let Some(slot) = plan
                    .rooms
                    .control
                    .as_deref()
                    .and_then(|v| v.get(control_idx))
                {
                    control_idx += 1;
                    if !plan1.contains_key("central") {
                        plan1.insert(
                            "central".to_string(),
                            Some(mower_facility(
                                &room.id.0,
                                "控制中枢",
                                cap,
                                false,
                                slot,
                                sr,
                                None,
                                resolved_work,
                                active_bed_locks,
                                export_cycle,
                                active_shift,
                                &mut lossy_notes,
                            )?),
                        );
                    }
                }
            }
            FacilityKind::MeetingRoom => {
                if let Some(slot) = plan
                    .rooms
                    .meeting
                    .as_deref()
                    .and_then(|v| v.get(meeting_idx))
                {
                    meeting_idx += 1;
                    if !plan1.contains_key("meeting") {
                        plan1.insert(
                            "meeting".to_string(),
                            Some(mower_facility(
                                &room.id.0,
                                "会客室",
                                cap,
                                false,
                                slot,
                                sr,
                                None,
                                resolved_work,
                                active_bed_locks,
                                export_cycle,
                                active_shift,
                                &mut lossy_notes,
                            )?),
                        );
                    }
                }
            }
            FacilityKind::Office => {
                if let Some(slot) = plan.rooms.hire.as_deref().and_then(|v| v.get(hire_idx)) {
                    hire_idx += 1;
                    if !plan1.contains_key("contact") {
                        plan1.insert(
                            "contact".to_string(),
                            Some(mower_facility(
                                &room.id.0,
                                "办公室",
                                cap,
                                false,
                                slot,
                                sr,
                                None,
                                resolved_work,
                                active_bed_locks,
                                export_cycle,
                                active_shift,
                                &mut lossy_notes,
                            )?),
                        );
                    }
                }
            }
            FacilityKind::Workshop => {
                if let Some(slot) = plan
                    .rooms
                    .processing
                    .as_deref()
                    .and_then(|v| v.get(processing_idx))
                {
                    processing_idx += 1;
                    if !plan1.contains_key("factory") {
                        plan1.insert(
                            "factory".to_string(),
                            Some(mower_facility(
                                &room.id.0,
                                "加工站",
                                cap,
                                false,
                                slot,
                                sr,
                                None,
                                resolved_work,
                                active_bed_locks,
                                export_cycle,
                                active_shift,
                                &mut lossy_notes,
                            )?),
                        );
                    }
                }
            }
            FacilityKind::Dormitory => {
                if let Some(slot) = dormitory.get(dorm_idx) {
                    dorm_idx += 1;
                    plan1.insert(
                        format!("dormitory_{dorm_idx}"),
                        Some(mower_facility(
                            &room.id.0,
                            "宿舍",
                            cap,
                            true,
                            slot,
                            sr,
                            resolved_dorm,
                            None,
                            active_bed_locks,
                            export_cycle,
                            active_shift,
                            &mut lossy_notes,
                        )?),
                    );
                }
            }
            FacilityKind::TradePost => {
                if let Some(slot) = trading.get(trade_idx) {
                    trade_idx += 1;
                    let key = if MOWER_ROOM_KEYS.contains(&room.id.0.as_str()) {
                        room.id.0.as_str()
                    } else {
                        while prod_idx < MOWER_ROOM_KEYS.len()
                            && explicit_prod_keys.contains(MOWER_ROOM_KEYS[prod_idx])
                        {
                            prod_idx += 1;
                        }
                        let k = MOWER_ROOM_KEYS[prod_idx];
                        prod_idx += 1;
                        k
                    };
                    let product = product_for_mower("trading", slot.product.as_deref())?;
                    let mut fac = mower_facility(
                        &room.id.0,
                        "贸易站",
                        cap,
                        false,
                        slot,
                        sr,
                        None,
                        resolved_work,
                        active_bed_locks,
                        export_cycle,
                        active_shift,
                        &mut lossy_notes,
                    )?;
                    fac.product = product;
                    plan1.insert(key.to_string(), Some(fac));
                }
            }
            FacilityKind::Factory => {
                if let Some(slot) = manufacture.get(manu_idx) {
                    manu_idx += 1;
                    let key = if MOWER_ROOM_KEYS.contains(&room.id.0.as_str()) {
                        room.id.0.as_str()
                    } else {
                        while prod_idx < MOWER_ROOM_KEYS.len()
                            && explicit_prod_keys.contains(MOWER_ROOM_KEYS[prod_idx])
                        {
                            prod_idx += 1;
                        }
                        let k = MOWER_ROOM_KEYS[prod_idx];
                        prod_idx += 1;
                        k
                    };
                    let product = product_for_mower("manufacture", slot.product.as_deref())?;
                    let mut fac = mower_facility(
                        &room.id.0,
                        "制造站",
                        cap,
                        false,
                        slot,
                        sr,
                        None,
                        resolved_work,
                        active_bed_locks,
                        export_cycle,
                        active_shift,
                        &mut lossy_notes,
                    )?;
                    fac.product = product;
                    plan1.insert(key.to_string(), Some(fac));
                }
            }
            FacilityKind::PowerPlant => {
                if let Some(slot) = power.get(power_idx) {
                    power_idx += 1;
                    let key = if MOWER_ROOM_KEYS.contains(&room.id.0.as_str()) {
                        room.id.0.as_str()
                    } else {
                        while prod_idx < MOWER_ROOM_KEYS.len()
                            && explicit_prod_keys.contains(MOWER_ROOM_KEYS[prod_idx])
                        {
                            prod_idx += 1;
                        }
                        let k = MOWER_ROOM_KEYS[prod_idx];
                        prod_idx += 1;
                        k
                    };
                    let mut fac = mower_facility(
                        &room.id.0,
                        "发电站",
                        cap,
                        false,
                        slot,
                        sr,
                        None,
                        resolved_work,
                        active_bed_locks,
                        export_cycle,
                        active_shift,
                        &mut lossy_notes,
                    )?;
                    fac.product = None;
                    plan1.insert(key.to_string(), Some(fac));
                }
            }
            FacilityKind::Recycle | FacilityKind::TrainingRoom => {}
        }
    }

    Ok((
        ContractMowerPlanDocument {
            default_plan: "plan1".to_string(),
            plan1,
            conf: default_mower_conf(),
            backup_plans: Vec::new(),
        },
        lossy_notes,
    ))
}
