//! 单个在岗干员的净心情消耗 `x`（每小时），及可工作时长 `mood_cap / x`。
//!
//! 组装顺序（来自公孙长乐规范文档）：
//! ```text
//! x = base_drain
//!   − full_control_reduction        （中枢满 5 人）
//!   − facility_occupancy_reduction   （仅贸易/制造按当前进驻人数）
//!   − control_global_recovery        （玛恩纳/维什戴尔/重岳，取最高，按 covers 命中设施）
//!   − control_smiley_recovery        （笑脸类每名 +0.05；玛恩纳可扩散到全局）
//!   + self_skill_delta               （自身技能，受同房「消除自身消耗」类抵消）
//!   + room_skill_delta               （同设施他人提供的 room/room_others 修正，可叠加）
//! ```
//! `x` 下限为 0；`x ≤ 0` 表示在岗即回复（ETA 无限）。可用心情为
//! `mood_cap - rest_threshold`。

use smallvec::SmallVec;

use crate::layout::FacilityKind;

use super::MoodModel;

/// 计算净消耗所需的房间上下文。所有名字用干员本名（与 assignment 一致）。
#[derive(Clone, Copy)]
pub struct DrainInputs<'a> {
    pub name: &'a str,
    pub elite: u8,
    pub facility: FacilityKind,
    /// 同设施全部在岗干员 `(name, elite)`（含自身）。
    pub room_ops: &'a [(String, u8)],
    /// 中枢是否满 5 人（全局 −0.25 减免生效）。
    pub full_control: bool,
    /// 中枢在岗干员 `(name, elite)`（用于判定玛恩纳等全局回复是否在场）。
    pub control_ops: &'a [(String, u8)],
    /// 当前配方键（"gold"/"battle_record"/"originium"）；用于 recipe 门限技能。`None` = 未知，按不生效处理。
    pub recipe: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(crate) struct DrainInputsRef<'a> {
    pub name: &'a str,
    pub elite: u8,
    pub facility: FacilityKind,
    pub room_ops: &'a [(&'a str, u8)],
    pub full_control: bool,
    pub control_ops: &'a [(String, u8)],
    /// 已解析的当班人间烟火。无全局上下文时只结算恢复的基础值。
    pub human_fireworks: Option<u32>,
    pub recipe: Option<&'a str>,
}

/// 该房间是否有「消除自身心情消耗影响」的干员在场（槐琥·团队精神，制造站）。
fn room_clears_self(model: &MoodModel, inputs: &DrainInputsRef<'_>, sui_member: bool) -> bool {
    let Some(key) = super::facility_key(inputs.facility) else {
        return false;
    };
    model.mood_clear_self.iter().any(|c| {
        c.facility == key
            && (c.scope == "room" || (c.scope == "sui_only" && sui_member))
            && inputs
                .room_ops
                .iter()
                .any(|(n, e)| *n == c.name && *e >= c.elite)
    })
}

/// 自身技能对本人产生的消耗修正（受同房「消除自身消耗」抵消；recipe 门限校验）。
fn collect_self_skill_deltas(
    model: &MoodModel,
    inputs: &DrainInputsRef<'_>,
    sui_member: bool,
    pos_terms: &mut SmallVec<[f64; 16]>,
    neg_terms: &mut SmallVec<[f64; 16]>,
) -> crate::error::Result<()> {
    if room_clears_self(model, inputs, sui_member) {
        return Ok(());
    }
    for skill in model
        .operator_self_skills(inputs.name, inputs.facility, inputs.elite)
        .into_iter()
        .filter(|skill| inputs.room_ops.len() >= skill.min_room_occupancy)
        .filter(|skill| {
            skill
                .recipe
                .as_deref()
                .is_none_or(|want| inputs.recipe == Some(want))
        })
    {
        if !skill.drain_delta.is_finite() {
            return Err(crate::error::Error::msg(format!(
                "mood drain overflow in self_skill_delta for {}",
                inputs.name
            )));
        }
        if skill.drain_delta >= 0.0 {
            pos_terms.push(skill.drain_delta);
        } else {
            neg_terms.push(-skill.drain_delta);
        }
    }
    Ok(())
}

/// 同设施他人提供的 room / room_others 修正之和（黍/火哨/巫恋，可叠加）。
fn collect_room_skill_deltas(
    model: &MoodModel,
    inputs: &DrainInputsRef<'_>,
    pos_terms: &mut SmallVec<[f64; 16]>,
    neg_terms: &mut SmallVec<[f64; 16]>,
) -> crate::error::Result<()> {
    for &(peer_name, peer_elite) in inputs.room_ops {
        let Some(skill) = model.operator_room_skill(peer_name, inputs.facility, peer_elite) else {
            continue;
        };
        // room_others：只作用于「除提供者外」的人；提供者本人不吃自己的这份。
        if skill.scope == "room_others" && peer_name == inputs.name {
            continue;
        }
        if !skill.drain_delta.is_finite() {
            return Err(crate::error::Error::msg(format!(
                "mood drain overflow in room_skill_delta for {}",
                inputs.name
            )));
        }
        if skill.drain_delta >= 0.0 {
            pos_terms.push(skill.drain_delta);
        } else {
            neg_terms.push(-skill.drain_delta);
        }
    }
    Ok(())
}

/// 干员净每小时心情消耗 `x`（下限 0）。
pub fn operator_net_drain(model: &MoodModel, inputs: &DrainInputs<'_>) -> f64 {
    try_operator_net_drain(model, inputs).expect("operator net drain must be finite")
}

pub fn try_operator_net_drain(
    model: &MoodModel,
    inputs: &DrainInputs<'_>,
) -> crate::error::Result<f64> {
    try_operator_net_drain_with_sui(model, inputs, false)
}

#[allow(dead_code)]
pub(crate) fn operator_net_drain_refs(model: &MoodModel, inputs: &DrainInputsRef<'_>) -> f64 {
    try_operator_net_drain_refs(model, inputs).expect("operator net drain must be finite")
}

pub(crate) fn try_operator_net_drain_refs(
    model: &MoodModel,
    inputs: &DrainInputsRef<'_>,
) -> crate::error::Result<f64> {
    try_operator_net_drain_refs_with_sui(model, inputs, false)
}

pub(crate) fn try_operator_net_drain_with_sui(
    model: &MoodModel,
    inputs: &DrainInputs<'_>,
    sui_member: bool,
) -> crate::error::Result<f64> {
    try_operator_net_drain_with_context(model, inputs, sui_member, None)
}

pub(crate) fn try_operator_net_drain_with_context(
    model: &MoodModel,
    inputs: &DrainInputs<'_>,
    sui_member: bool,
    human_fireworks: Option<u32>,
) -> crate::error::Result<f64> {
    let room_ops: SmallVec<[(&str, u8); 5]> = inputs
        .room_ops
        .iter()
        .map(|(name, elite)| (name.as_str(), *elite))
        .collect();
    let refs = DrainInputsRef {
        name: inputs.name,
        elite: inputs.elite,
        facility: inputs.facility,
        room_ops: &room_ops,
        full_control: inputs.full_control,
        control_ops: inputs.control_ops,
        human_fireworks,
        recipe: inputs.recipe,
    };
    try_operator_net_drain_refs_with_sui(model, &refs, sui_member)
}

fn try_operator_net_drain_refs_with_sui(
    model: &MoodModel,
    inputs: &DrainInputsRef<'_>,
    sui_member: bool,
) -> crate::error::Result<f64> {
    if !model.base_drain_per_hour.is_finite() {
        return Err(crate::error::Error::msg("non-finite base_drain_per_hour"));
    }
    let mut pos_terms: SmallVec<[f64; 16]> = SmallVec::new();
    let mut neg_terms: SmallVec<[f64; 16]> = SmallVec::new();
    if model.base_drain_per_hour >= 0.0 {
        pos_terms.push(model.base_drain_per_hour);
    } else {
        neg_terms.push(-model.base_drain_per_hour);
    }
    if inputs.full_control {
        if !model.full_control_reduction.is_finite() || model.full_control_reduction < 0.0 {
            return Err(crate::error::Error::msg(format!(
                "mood drain overflow after full_control_reduction for {}",
                inputs.name
            )));
        }
        neg_terms.push(model.full_control_reduction);
    }
    let occ_reduction = model.occupancy_reduction(inputs.facility, inputs.room_ops.len());
    if !occ_reduction.is_finite() || occ_reduction < 0.0 {
        return Err(crate::error::Error::msg(format!(
            "mood drain overflow after occupancy_reduction for {}",
            inputs.name
        )));
    }
    neg_terms.push(occ_reduction);
    let control_ops: SmallVec<[(&str, u8); 5]> = inputs
        .control_ops
        .iter()
        .map(|(name, elite)| (name.as_str(), *elite))
        .collect();
    let uniform_terms = model.try_control_uniform_recovery_terms_for_facility_refs(
        inputs.facility,
        &control_ops,
        inputs.human_fireworks.unwrap_or_default(),
    )?;
    neg_terms.extend_from_slice(&uniform_terms);
    collect_self_skill_deltas(model, inputs, sui_member, &mut pos_terms, &mut neg_terms)?;
    collect_room_skill_deltas(model, inputs, &mut pos_terms, &mut neg_terms)?;
    for pair_term in model.control_pair_recovery_terms_for_operator_refs(
        inputs.facility,
        inputs.name,
        inputs.room_ops,
    ) {
        if !pair_term.is_finite() || pair_term < 0.0 {
            return Err(crate::error::Error::msg(format!(
                "mood drain overflow after control_pair_recovery for {}",
                inputs.name
            )));
        }
        neg_terms.push(pair_term);
    }
    let pos = super::conservative_nonneg_sum(pos_terms.into_iter());
    let neg = super::conservative_nonneg_sum(neg_terms.into_iter());
    let net = pos - neg;
    if !pos.is_finite() || !neg.is_finite() || !net.is_finite() {
        return Err(crate::error::Error::msg(format!(
            "mood drain arithmetic overflow for {}",
            inputs.name
        )));
    }
    Ok(net.max(0.0))
}

/// 从满心情工作到休息阈值的可工作时长（小时）；`x ≤ 0` 返回 `f64::INFINITY`。
pub fn workable_hours(model: &MoodModel, inputs: &DrainInputs<'_>) -> f64 {
    try_workable_hours(model, inputs).expect("workable hours drain must be finite")
}

pub fn try_workable_hours(
    model: &MoodModel,
    inputs: &DrainInputs<'_>,
) -> crate::error::Result<f64> {
    let x = try_operator_net_drain(model, inputs)?;
    if x <= 0.0 {
        Ok(f64::INFINITY)
    } else {
        let workable = model.workable_mood();
        let hours = workable / x;
        if !workable.is_finite() || workable < 0.0 || !hours.is_finite() {
            return Err(crate::error::Error::msg(format!(
                "workable_hours overflow for {} (workable={workable}, drain={x})",
                inputs.name
            )));
        }
        Ok(hours)
    }
}

/// 深海中枢修正；ETA与候选房窗口共享，名单统计由调用方提供。
#[allow(dead_code)]
pub(crate) fn control_tag_drain(
    drain: f64,
    recovery: bool,
    buffs: &[String],
    abyssal_outside_dorm: usize,
) -> f64 {
    try_control_tag_drain(drain, recovery, buffs, abyssal_outside_dorm)
        .expect("control_tag_drain result must be finite")
}

pub(crate) fn try_control_tag_drain(
    mut drain: f64,
    recovery: bool,
    buffs: &[String],
    abyssal_outside_dorm: usize,
) -> crate::error::Result<f64> {
    if !drain.is_finite() {
        return Err(crate::error::Error::msg(
            "control_tag_drain input must be finite",
        ));
    }
    if recovery {
        drain -= 0.05;
    }
    if buffs.iter().any(|buff| buff == "control_mp_aegir2[010]") {
        drain += abyssal_outside_dorm as f64 * 0.5;
    }
    if !drain.is_finite() {
        return Err(crate::error::Error::msg(
            "control_tag_drain result must be finite",
        ));
    }
    Ok(drain.max(0.0))
}
