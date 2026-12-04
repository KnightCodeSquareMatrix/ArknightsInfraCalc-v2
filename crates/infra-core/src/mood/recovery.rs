//! 宿舍每小时心情回复速率（每个在住干员一个值）。
//!
//! 组装（来自公孙长乐规范文档）：
//! ```text
//! 每人回复 = 宿舍基线(查表)
//!          + 群回(group：同宿全员，同类取最高)
//!          + 单回(single：按进驻顺序精确锁定一名受益者，同类取最高)
//!          + 自回(self：仅自身)
//! ```
//! - 同类取最高、不同类相加。
//! - 菲亚梅塔·自律：自身固定 `no_external`，不吃基线/群回/单回，回复恒为其 value。
//! - 单回受益者按进驻顺序快照：宿管在前 → 锁其后第一名非宿管室友；宿管在后 → 已进驻者里当前心情最低的非宿管。
//!   本函数给稳态速率，用「消耗最快 = 稳态最需要」近似「心情最低」；ETA 逐时模拟里再用真实心情细化。
//! - 冰酿（pool，总额 0.8 平摊）：按当前受益人数拆成等额群回，留 TODO 精细化，这里按「未满心情人数」平摊。

use std::collections::HashMap;

use super::MoodModel;

/// 宿舍在住干员上下文。`drain_hint` 为该干员工作时的净消耗（用于单回「最需要」近似）；不参与回复计算的可填 0。
pub struct DormOccupant {
    pub name: String,
    pub elite: u8,
    /// 工作消耗速率提示：越大越「需要」被单回优先照顾。
    pub drain_hint: f64,
}

/// 计算一间宿舍每个在住干员的每小时心情回复速率。
/// `occupants` 顺序即进驻顺序（与 assignment 的 `RoomAssignment.operators` 一致）。
pub fn dorm_recovery_rates(
    model: &MoodModel,
    dorm_level: u8,
    occupants: &[DormOccupant],
) -> HashMap<String, f64> {
    try_dorm_recovery_rates(model, dorm_level, occupants)
        .expect("dorm recovery rate must be finite")
}

pub fn try_dorm_recovery_rates(
    model: &MoodModel,
    dorm_level: u8,
    occupants: &[DormOccupant],
) -> crate::error::Result<HashMap<String, f64>> {
    let base = model.dorm_base_recovery(dorm_level);
    if !base.is_finite() || base < 0.0 {
        return Err(crate::error::Error::msg(format!(
            "invalid dorm base recovery for level {dorm_level}: {base}"
        )));
    }
    let n = occupants.len();
    let mut out: HashMap<String, f64> = HashMap::new();

    // 预取每人宿舍技能。
    let skills: Vec<Vec<&super::DormRecoverySkill>> = occupants
        .iter()
        .map(|o| model.dorm_skills(&o.name, o.elite))
        .collect();

    // 群回：同宿全员，同类取最高（含 also_group 附带的群回）。
    let mut group_max = 0.0_f64;
    for s in skills.iter().flat_map(|entries| entries.iter().copied()) {
        if let Some(v) = s.provided_group_recovery() {
            if !v.is_finite() || v < 0.0 {
                return Err(crate::error::Error::msg(format!(
                    "non-finite or negative dorm group recovery for {}",
                    s.name
                )));
            }
            group_max = group_max.max(v);
        }
        if let Some(g) = s.provided_also_group_recovery() {
            if !g.is_finite() || g < 0.0 {
                return Err(crate::error::Error::msg(format!(
                    "non-finite or negative dorm also_group recovery for {}",
                    s.name
                )));
            }
            group_max = group_max.max(g);
        }
    }
    if !group_max.is_finite() {
        return Err(crate::error::Error::msg("non-finite dorm group recovery"));
    }

    // 单回：按进驻顺序锁定受益者，同类多个取最高值的那一个宿管，受益者唯一。
    let single_beneficiary = try_resolve_single_recovery(occupants, &skills)?;

    // 冰酿 pool：总额 value 平摊给「非宿管且未满心情」——稳态里按非提供者人数平摊近似。
    let mut pool_total = 0.0_f64;
    for s in skills.iter().flat_map(|entries| entries.iter().copied()) {
        if let Some(v) = s.provided_pool_recovery() {
            if !v.is_finite() || v < 0.0 {
                return Err(crate::error::Error::msg(format!(
                    "non-finite or negative dorm pool recovery for {}",
                    s.name
                )));
            }
            pool_total = pool_total.max(v);
        }
    }
    if !pool_total.is_finite() {
        return Err(crate::error::Error::msg("non-finite dorm pool recovery"));
    }

    for (i, occ) in occupants.iter().enumerate() {
        // 菲亚梅塔自律：不吃任何外部来源，恒为自身 value。
        if let Some(s) = skills[i]
            .iter()
            .copied()
            .find(|s| !s.receives_external_recovery())
        {
            if !s.value.is_finite() || s.value < 0.0 {
                return Err(crate::error::Error::msg(format!(
                    "non-finite dorm recovery for {}",
                    occ.name
                )));
            }
            out.insert(occ.name.clone(), s.value);
            continue;
        }

        let mut pos_terms: smallvec::SmallVec<[f64; 16]> = smallvec::SmallVec::new();
        let mut neg_terms: smallvec::SmallVec<[f64; 16]> = smallvec::SmallVec::new();
        pos_terms.push(base);
        pos_terms.push(group_max);

        // 自回以及各技能附带的自身回复修正；不同类型可以叠加。
        for s in &skills[i] {
            if s.is_self() {
                if !s.value.is_finite() || s.value < 0.0 {
                    return Err(crate::error::Error::msg(format!(
                        "non-finite dorm self recovery for {}",
                        occ.name
                    )));
                }
                pos_terms.push(s.value);
            }
            if let Some(sd) = s.self_delta {
                if !sd.is_finite() {
                    return Err(crate::error::Error::msg(format!(
                        "non-finite dorm self_delta for {}",
                        occ.name
                    )));
                }
                if sd >= 0.0 {
                    pos_terms.push(sd);
                } else {
                    neg_terms.push(-sd);
                }
            }
        }

        // 单回：仅锁定的受益者吃。
        if let Some((idx, val)) = single_beneficiary {
            if idx == i {
                if !val.is_finite() || val < 0.0 {
                    return Err(crate::error::Error::msg(format!(
                        "dorm single recovery overflow for {}",
                        occ.name
                    )));
                }
                pos_terms.push(val);
            }
        }

        // pool 平摊：非提供 pool 的人均分。
        if pool_total > 0.0 {
            let providers = skills
                .iter()
                .filter(|entries| entries.iter().any(|s| s.is_pool()))
                .count()
                .max(1);
            let receivers = n.saturating_sub(providers).max(1);
            let is_provider = skills[i].iter().any(|s| s.is_pool());
            if !is_provider {
                let share = pool_total / receivers as f64;
                if !share.is_finite() || share < 0.0 {
                    return Err(crate::error::Error::msg(format!(
                        "dorm pool recovery overflow for {}",
                        occ.name
                    )));
                }
                pos_terms.push(share);
            }
        }

        let pos = super::conservative_nonneg_sum(pos_terms.into_iter());
        let neg = super::conservative_nonneg_sum(neg_terms.into_iter());
        let rate = pos - neg;
        if !pos.is_finite() || !neg.is_finite() || !rate.is_finite() {
            return Err(crate::error::Error::msg(format!(
                "dorm recovery overflow for {}",
                occ.name
            )));
        }

        out.insert(occ.name.clone(), rate);
    }

    Ok(out)
}

/// 按进驻顺序锁定单回受益者，返回 `(occupant_index, recovery_value)`。
///
/// 规则：取值最高的单回宿管为提供者；
/// - 若该宿管**之后**有非宿管室友 → 锁其后第一名非宿管；
/// - 否则从**其之前**已进驻者里挑「最需要」（drain_hint 最大）的非宿管。
fn try_resolve_single_recovery(
    occupants: &[DormOccupant],
    skills: &[Vec<&super::DormRecoverySkill>],
) -> crate::error::Result<Option<(usize, f64)>> {
    for occ in occupants {
        if !occ.drain_hint.is_finite() {
            return Err(crate::error::Error::msg(format!(
                "non-finite dorm occupant drain_hint for {}",
                occ.name
            )));
        }
    }
    // 选出提供单回的宿管：值最高者（同类取最高）；并列取先进驻者。
    let mut provider: Option<(usize, f64)> = None;
    for (i, entries) in skills.iter().enumerate() {
        for s in entries {
            let Some(v) = s.provided_single_recovery() else {
                continue;
            };
            if !v.is_finite() || v < 0.0 {
                return Err(crate::error::Error::msg(format!(
                    "non-finite or negative dorm single recovery for {}",
                    s.name
                )));
            }
            if !matches!(provider, Some((_, bv)) if bv >= v) {
                provider = Some((i, v));
            }
        }
    }
    let Some((provider_idx, value)) = provider else {
        return Ok(None);
    };

    let is_manager = |i: usize| skills[i].iter().any(|s| s.is_manager());

    // 宿管之后第一名非宿管。
    if let Some(after) = (provider_idx + 1..occupants.len()).find(|&i| !is_manager(i)) {
        return Ok(Some((after, value)));
    }
    // 否则之前已进驻的非宿管里挑 drain_hint 最大者。
    Ok((0..provider_idx)
        .filter(|&i| !is_manager(i))
        .max_by(|&a, &b| {
            occupants[a]
                .drain_hint
                .partial_cmp(&occupants[b].drain_hint)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|i| (i, value)))
}
