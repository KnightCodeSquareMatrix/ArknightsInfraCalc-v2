//! Presets are local to one physical room, across the plans in one final MAA document.
use std::collections::HashMap;

use serde::de::value::{Error as ValueError, StrDeserializer};
use serde::Deserialize;

use super::MaaSchedule;
use crate::contracts::{
    ContractMaaOperatorEntry, ContractMaaPlan, ContractRotationMode, ScheduleExportRequest,
    ScheduleExportSourceKind, ScheduleExternalFormat,
};
use crate::error::{Error, Result};
use crate::layout::FacilityKind::{self, *};
use crate::schedule::TimedRotationProfile;

fn validate_profile(profile: TimedRotationProfile, count: usize) -> Result<()> {
    if (profile.is_ordinary_main_backup() && count == 2)
        || (profile.is_ordinary_abc() && count == 3)
    {
        return Ok(());
    }
    Err(Error::msg(
        "MAA preset_queue 只支持普通定时主备两班或 ABC 三班，班数须与班型一致",
    ))
}

pub(super) fn validate_request(request: &ScheduleExportRequest) -> Result<()> {
    // Imported plans may be cloned verbatim by the period-preserving path. Never execute an
    // externally supplied queue on a manual re-export, even for an inactive plan.
    if let Some(context) = &request.import_context {
        for plan in &context.plans {
            let r = &plan.rooms;
            if [
                &r.control,
                &r.meeting,
                &r.manufacture,
                &r.trading,
                &r.power,
                &r.hire,
                &r.processing,
                &r.dormitory,
            ]
            .into_iter()
            .flatten()
            .flatten()
            .any(|slot| slot.preset_queue.is_some())
                || r.recycle
                    .iter()
                    .flatten()
                    .any(|slot| slot.preset_queue.is_some())
            {
                return Err(Error::msg("import_context 不接受导出专用字段 preset_queue"));
            }
        }
    }
    if !request.options.include_preset_queue {
        return Ok(());
    }
    if request.target_format != ScheduleExternalFormat::Maa
        || request.source_kind != ScheduleExportSourceKind::Calculator
        || request.rotation_mode != ContractRotationMode::Timed
        || !request.effective_execution_complete()
        || request.import_context.is_some()
    {
        return Err(Error::msg(
            "include_preset_queue 只支持计算器完整定时排班的 MAA 导出，不支持导入回写",
        ));
    }
    // Decode only the wire enum. CLI aliases and automatic display profiles are not proof of a
    // valid timed schedule.
    let profile = request
        .profile_key
        .as_deref()
        .and_then(|key| {
            TimedRotationProfile::deserialize(StrDeserializer::<ValueError>::new(key)).ok()
        })
        .ok_or_else(|| Error::msg("include_preset_queue 需要有效的定时排班 profile_key"))?;
    validate_profile(profile, request.shifts.len())
}

#[derive(Default)]
struct PresetQueues<'a> {
    rosters: HashMap<(FacilityKind, usize), Vec<Vec<&'a str>>>,
}

impl<'a> PresetQueues<'a> {
    fn number(
        &mut self,
        kind: FacilityKind,
        index: usize,
        operators: impl ExactSizeIterator<Item = Option<&'a str>>,
    ) -> Option<u8> {
        let capacity = match kind {
            ControlCenter => 5,
            TradePost | Factory => 3,
            MeetingRoom | Recycle => 2,
            PowerPlant | Office => 1,
            _ => return None,
        };
        if operators.len() == 0 || operators.len() > capacity {
            return None;
        }
        let names = operators.collect::<Option<Vec<_>>>()?;
        for (i, name) in names.iter().enumerate() {
            if name.trim().is_empty()
                || *name == "null"
                || name.trim() != *name
                || names[..i].contains(name)
            {
                return None;
            }
        }
        let rosters = self.rosters.entry((kind, index)).or_default();
        if let Some(position) = rosters.iter().position(|roster| *roster == names) {
            return Some((position + 1) as u8);
        }
        if rosters.len() == 3 {
            return None;
        }
        rosters.push(names);
        Some(rosters.len() as u8)
    }

    fn finish(self) -> Result<()> {
        if self.rosters.is_empty() {
            return Err(Error::msg("没有可标注 preset_queue 的固定工作房间名单"));
        }
        Ok(())
    }
}

fn plain_name(entry: &Option<ContractMaaOperatorEntry>) -> Option<&str> {
    match entry {
        Some(ContractMaaOperatorEntry::Name(name)) => Some(name),
        _ => None,
    }
}

pub(super) fn annotate_plans(plans: &mut [ContractMaaPlan]) -> Result<()> {
    let mut queues = PresetQueues::default();
    for plan in plans {
        let r = &mut plan.rooms;
        for (kind, slots) in [
            (ControlCenter, &mut r.control),
            (MeetingRoom, &mut r.meeting),
            (Factory, &mut r.manufacture),
            (TradePost, &mut r.trading),
            (PowerPlant, &mut r.power),
            (Office, &mut r.hire),
        ] {
            for (index, slot) in slots.iter_mut().flatten().enumerate() {
                if slot.skip
                    || slot.use_operator_groups == Some(true)
                    || slot.autofill == Some(true)
                    || slot.autofill_slots.as_ref().is_some_and(|v| !v.is_empty())
                    || slot.candidates.as_ref().is_some_and(|v| !v.is_empty())
                {
                    continue;
                }
                slot.preset_queue =
                    queues.number(kind, index, slot.operators.iter().map(plain_name));
            }
        }
        for (index, slot) in r.recycle.iter_mut().flatten().enumerate() {
            if slot.skip == Some(true)
                || slot.use_operator_groups == Some(true)
                || slot.autofill == Some(true)
                || slot.candidates.as_ref().is_some_and(|v| !v.is_empty())
            {
                continue;
            }
            slot.preset_queue =
                queues.number(Recycle, index, slot.operators.iter().map(plain_name));
        }
    }
    queues.finish()
}

impl MaaSchedule {
    /// Derive a second document from the same timed CLI export, leaving the standard one intact.
    pub fn with_preset_queues(&self, profile: TimedRotationProfile) -> Result<Self> {
        validate_profile(profile, self.plans.len())?;
        let mut schedule = self.clone();
        let mut queues = PresetQueues::default();
        for plan in &mut schedule.plans {
            let r = &mut plan.rooms;
            for (kind, slots) in [
                (ControlCenter, &mut r.control),
                (MeetingRoom, &mut r.meeting),
                (Factory, &mut r.manufacture),
                (TradePost, &mut r.trading),
                (PowerPlant, &mut r.power),
                (Office, &mut r.hire),
            ] {
                for (index, slot) in slots.iter_mut().enumerate() {
                    if !slot.skip && !slot.autofill {
                        slot.preset_queue = queues.number(
                            kind,
                            index,
                            slot.operators.iter().map(|s| Some(s.as_str())),
                        );
                    }
                }
            }
            for (index, slot) in r.recycle.iter_mut().enumerate() {
                slot.preset_queue = queues.number(
                    Recycle,
                    index,
                    slot.operators.iter().map(|s| Some(s.as_str())),
                );
            }
        }
        queues.finish()?;
        Ok(schedule)
    }
}
