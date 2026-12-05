use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::efficiency::Efficiency;
use crate::error::{Error, Result};
use crate::layout::{AssignmentPlan, BaseAssignment, RoomId};
use crate::mood::ShiftEta;

/// 单房间直接效率快照（用于 CLI 逐房展示）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomEfficiencyLine {
    pub room_id: String,
    pub operator_count: usize,
    /// 干员技能提供的直接效率；发电站包含技能驱动的爬升增量。
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub operator_efficiency: Efficiency,
    /// 基础效率：100% + 非 0 心情入驻人数 × 1%。
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub base_efficiency: Efficiency,
    /// 兼容字段：进驻增量与全局加成的合计，不参与总效率再次求和。
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub station_efficiency: Efficiency,
    /// 中枢/全局效率；贸易与制造统一使用该分量。
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub global_efficiency: Efficiency,
    /// Paper total before an order-specific multiplier is applied.
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub total_efficiency: Efficiency,
    /// Final direct efficiency after the trade unit-output multiplier.
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    #[serde(skip_serializing)]
    pub final_efficiency: Efficiency,
    /// Trade order multiplier; 1.000 for non-trade facilities.
    #[serde(default)]
    pub order_multiplier: Efficiency,
    /// 等效效率：从总效率扣除设施基准与兼容分量，仅供解释。
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub equivalent_efficiency: Efficiency,
    /// 贸易/赤金分别计算的单位时间产出。
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub trade_output_per_day: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    #[serde(skip_serializing)]
    pub gold_consumption_per_day: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    #[serde(skip_serializing)]
    pub originium_shards_per_day: f64,
    #[serde(default, skip_serializing)]
    pub unit_trade_per_day: f64,
    #[serde(default, skip_serializing)]
    pub unit_gold_per_day: f64,
    #[serde(default, skip_serializing)]
    pub unit_originium_per_day: f64,
    #[serde(default, skip_serializing)]
    pub trade_rule_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub trade_equivalent_skill_efficiency: Efficiency,
    #[serde(default, skip_serializing)]
    pub manufacture_storage_limit: i32,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub manufacture_unit_output_per_day: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub manufacture_output_per_day: f64,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub trade_equivalent_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub gold_equivalent_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub combined_output_value: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub trade_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub trade_skill_efficiency: Efficiency,
    #[serde(default, skip_serializing)]
    pub mechanic_equivalent_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub manufacture_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub manufacture_skill_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub power_efficiency: Efficiency,
    #[serde(default, skip_serializing_if = "is_zero_efficiency")]
    pub power_skill_efficiency: Efficiency,
}

fn is_zero_efficiency(v: &Efficiency) -> bool {
    v.is_zero()
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ShiftEfficiencies {
    pub trade_efficiency: Efficiency,
    pub manufacture_efficiency: Efficiency,
    pub power_efficiency: Efficiency,
    /// 各房间效率明细（按 SHIFT_STATION_ORDER 顺序）。
    pub room_lines: Vec<RoomEfficiencyLine>,
}

impl ShiftEfficiencies {
    /// 贸易效率按时长折算（不与制造/发电混合量纲）。
    pub fn weighted_trade(&self, shift_hours: f64) -> Efficiency {
        weighted_for_hours(self.trade_efficiency, shift_hours)
    }
    /// 制造效率按时长折算。
    pub fn weighted_manufacture(&self, shift_hours: f64) -> Efficiency {
        weighted_for_hours(self.manufacture_efficiency, shift_hours)
    }
    /// 发电效率按时长折算。
    pub fn weighted_power(&self, shift_hours: f64) -> Efficiency {
        weighted_for_hours(self.power_efficiency, shift_hours)
    }

    pub fn weighted_trade_for_cycle(&self, shift_hours: f64, cycle_hours: f64) -> Efficiency {
        try_weighted_for_cycle(self.trade_efficiency, shift_hours, cycle_hours)
            .expect("weighted trade efficiency overflow")
    }

    pub fn weighted_manufacture_for_cycle(&self, shift_hours: f64, cycle_hours: f64) -> Efficiency {
        try_weighted_for_cycle(self.manufacture_efficiency, shift_hours, cycle_hours)
            .expect("weighted manufacture efficiency overflow")
    }

    pub fn weighted_power_for_cycle(&self, shift_hours: f64, cycle_hours: f64) -> Efficiency {
        try_weighted_for_cycle(self.power_efficiency, shift_hours, cycle_hours)
            .expect("weighted power efficiency overflow")
    }

    pub fn try_weighted_trade_for_cycle(
        &self,
        shift_hours: f64,
        cycle_hours: f64,
    ) -> Result<Efficiency> {
        try_weighted_for_cycle(self.trade_efficiency, shift_hours, cycle_hours)
    }

    pub fn try_weighted_manufacture_for_cycle(
        &self,
        shift_hours: f64,
        cycle_hours: f64,
    ) -> Result<Efficiency> {
        try_weighted_for_cycle(self.manufacture_efficiency, shift_hours, cycle_hours)
    }

    pub fn try_weighted_power_for_cycle(
        &self,
        shift_hours: f64,
        cycle_hours: f64,
    ) -> Result<Efficiency> {
        try_weighted_for_cycle(self.power_efficiency, shift_hours, cycle_hours)
    }

    pub fn try_weighted_trade_for_shifts(
        &self,
        shift_hours: f64,
        all_shift_hours: &[f64],
    ) -> Result<Efficiency> {
        try_exact_weighted_efficiency(&[(self.trade_efficiency, shift_hours)], all_shift_hours)
    }

    pub fn try_weighted_manufacture_for_shifts(
        &self,
        shift_hours: f64,
        all_shift_hours: &[f64],
    ) -> Result<Efficiency> {
        try_exact_weighted_efficiency(
            &[(self.manufacture_efficiency, shift_hours)],
            all_shift_hours,
        )
    }

    pub fn try_weighted_power_for_shifts(
        &self,
        shift_hours: f64,
        all_shift_hours: &[f64],
    ) -> Result<Efficiency> {
        try_exact_weighted_efficiency(&[(self.power_efficiency, shift_hours)], all_shift_hours)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BigNat {
    limbs: Vec<u32>,
}

impl BigNat {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn from_u128(mut value: u128) -> Self {
        let mut limbs = Vec::new();
        while value > 0 {
            limbs.push((value & 0xFFFF_FFFF) as u32);
            value >>= 32;
        }
        Self { limbs }
    }

    fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize),
        }
    }

    fn bit(&self, idx: usize) -> u32 {
        let limb_idx = idx / 32;
        let bit_idx = idx % 32;
        self.limbs.get(limb_idx).map_or(0, |&w| (w >> bit_idx) & 1)
    }

    fn set_bit(&mut self, idx: usize) {
        let limb_idx = idx / 32;
        let bit_idx = idx % 32;
        if limb_idx >= self.limbs.len() {
            self.limbs.resize(limb_idx + 1, 0);
        }
        self.limbs[limb_idx] |= 1u32 << bit_idx;
    }

    fn shl_bits(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let word_shift = bits / 32;
        let bit_shift = bits % 32;
        let mut out = vec![0u32; self.limbs.len() + word_shift + 1];
        if bit_shift == 0 {
            out[word_shift..word_shift + self.limbs.len()].copy_from_slice(&self.limbs);
        } else {
            let mut carry = 0u32;
            for (i, &w) in self.limbs.iter().enumerate() {
                out[word_shift + i] = (w << bit_shift) | carry;
                carry = w >> (32 - bit_shift);
            }
            out[word_shift + self.limbs.len()] = carry;
        }
        let mut res = Self { limbs: out };
        res.trim();
        res
    }

    fn shl1_with_bit(&mut self, bit0: u32) {
        let mut carry = bit0 & 1;
        for w in &mut self.limbs {
            let next_carry = *w >> 31;
            *w = (*w << 1) | carry;
            carry = next_carry;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
        self.trim();
    }

    fn add_assign(&mut self, rhs: &Self) {
        let max_len = self.limbs.len().max(rhs.limbs.len());
        self.limbs.resize(max_len, 0);
        let mut carry = 0u64;
        for i in 0..max_len {
            let a = u64::from(self.limbs[i]);
            let b = u64::from(rhs.limbs.get(i).copied().unwrap_or(0));
            let sum = a + b + carry;
            self.limbs[i] = sum as u32;
            carry = sum >> 32;
        }
        if carry > 0 {
            self.limbs.push(carry as u32);
        }
    }

    fn sub_assign(&mut self, rhs: &Self) {
        let mut borrow = 0i64;
        for i in 0..self.limbs.len() {
            let a = i64::from(self.limbs[i]);
            let b = i64::from(rhs.limbs.get(i).copied().unwrap_or(0));
            let mut diff = a - b - borrow;
            if diff < 0 {
                diff += 1i64 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            self.limbs[i] = diff as u32;
        }
        debug_assert_eq!(borrow, 0);
        self.trim();
    }

    fn div_rem(&self, divisor: &Self) -> (Self, Self) {
        debug_assert!(!divisor.is_zero());
        if self < divisor {
            return (Self::zero(), self.clone());
        }
        let bits = self.bit_len();
        let mut q = Self::zero();
        let mut r = Self::zero();
        for idx in (0..bits).rev() {
            r.shl1_with_bit(self.bit(idx));
            if &r >= divisor {
                r.sub_assign(divisor);
                q.set_bit(idx);
            }
        }
        q.trim();
        r.trim();
        (q, r)
    }

    fn to_u128(&self) -> Option<u128> {
        if self.limbs.len() > 4 {
            return None;
        }
        let mut acc = 0u128;
        for (i, &w) in self.limbs.iter().enumerate() {
            acc |= u128::from(w) << (i * 32);
        }
        Some(acc)
    }
}

impl Ord for BigNat {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.limbs
            .len()
            .cmp(&other.limbs.len())
            .then_with(|| self.limbs.iter().rev().cmp(other.limbs.iter().rev()))
    }
}

impl PartialOrd for BigNat {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn decompose_positive_f64(value: f64) -> Result<(u64, i32)> {
    if !value.is_finite() || value <= 0.0 {
        return Err(Error::msg(format!(
            "shift or cycle duration must be finite and positive, got {value}"
        )));
    }
    let bits = value.to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac_bits = bits & ((1u64 << 52) - 1);
    let (mantissa, exponent) = if exp_bits == 0 {
        (frac_bits, -1074)
    } else {
        ((1u64 << 52) | frac_bits, exp_bits - 1075)
    };
    let tz = mantissa.trailing_zeros() as i32;
    Ok((mantissa >> tz, exponent + tz))
}

fn try_exact_weighted_efficiency(
    terms: &[(Efficiency, f64)],
    denom_hours: &[f64],
) -> Result<Efficiency> {
    if denom_hours.is_empty() {
        return Err(Error::msg("cycle duration weight must be positive"));
    }
    let mut denom_decomposed = Vec::with_capacity(denom_hours.len());
    let mut min_exp = i32::MAX;
    for &h in denom_hours {
        let (m, e) = decompose_positive_f64(h)?;
        min_exp = min_exp.min(e);
        denom_decomposed.push((m, e));
    }
    let mut num_decomposed = Vec::with_capacity(terms.len());
    for &(eff, h) in terms {
        let (m, e) = decompose_positive_f64(h)?;
        if eff.millis() != 0 {
            min_exp = min_exp.min(e);
        }
        num_decomposed.push((eff.millis(), m, e));
    }

    let mut den = BigNat::zero();
    for (m, e) in denom_decomposed {
        let shift = usize::try_from(e - min_exp)
            .map_err(|_| Error::msg("cycle duration exponent shift overflow"))?;
        den.add_assign(&BigNat::from_u128(u128::from(m)).shl_bits(shift));
    }
    if den.is_zero() {
        return Err(Error::msg("cycle duration weight must be positive"));
    }

    let mut pos_num = BigNat::zero();
    let mut neg_num = BigNat::zero();
    for (millis, m, e) in num_decomposed {
        if millis == 0 {
            continue;
        }
        let shift = usize::try_from(e - min_exp)
            .map_err(|_| Error::msg("weighted efficiency exponent shift overflow"))?;
        let prod = u128::from(millis.unsigned_abs()) * u128::from(m);
        let term = BigNat::from_u128(prod).shl_bits(shift);
        if millis > 0 {
            pos_num.add_assign(&term);
        } else {
            neg_num.add_assign(&term);
        }
    }

    let (is_neg, abs_num) = if neg_num > pos_num {
        let mut diff = neg_num;
        diff.sub_assign(&pos_num);
        (true, diff)
    } else {
        let mut diff = pos_num;
        diff.sub_assign(&neg_num);
        (false, diff)
    };
    let (mut q, rem) = abs_num.div_rem(&den);
    if rem.shl_bits(1) >= den {
        q.add_assign(&BigNat::from_u128(1));
    }
    let abs_millis = q
        .to_u128()
        .and_then(|v| i128::try_from(v).ok())
        .ok_or_else(|| Error::msg("weighted efficiency out of i128 range"))?;
    let signed_millis = if is_neg { -abs_millis } else { abs_millis };
    Efficiency::try_from_millis(signed_millis)
}

pub(crate) fn try_cycle_weighted_totals<'a>(
    shifts: impl IntoIterator<Item = (f64, &'a ShiftEfficiencies)>,
    cycle_hours: Option<f64>,
) -> Result<(Efficiency, Efficiency, Efficiency)> {
    let mut trade_terms = Vec::new();
    let mut manu_terms = Vec::new();
    let mut power_terms = Vec::new();
    let mut shift_hours = Vec::new();

    for (hours, scores) in shifts {
        let _ = decompose_positive_f64(hours)?;
        shift_hours.push(hours);
        trade_terms.push((scores.trade_efficiency, hours));
        manu_terms.push((scores.manufacture_efficiency, hours));
        power_terms.push((scores.power_efficiency, hours));
    }

    let explicit_cycle;
    let denom_slice: &[f64] = match cycle_hours {
        Some(hours) => {
            let _ = decompose_positive_f64(hours)?;
            explicit_cycle = [hours];
            &explicit_cycle
        }
        None => &shift_hours,
    };

    Ok((
        try_exact_weighted_efficiency(&trade_terms, denom_slice)?,
        try_exact_weighted_efficiency(&manu_terms, denom_slice)?,
        try_exact_weighted_efficiency(&power_terms, denom_slice)?,
    ))
}

fn weighted_for_hours(efficiency: Efficiency, hours: f64) -> Efficiency {
    if hours == 0.0 {
        return Efficiency::ZERO;
    }
    try_weighted_for_cycle(efficiency, hours, 24.0).expect("weighted efficiency overflow")
}

fn try_weighted_for_cycle(
    efficiency: Efficiency,
    hours: f64,
    cycle_hours: f64,
) -> Result<Efficiency> {
    try_exact_weighted_efficiency(&[(efficiency, hours)], &[cycle_hours])
}

// Both ratio terms and the denominator's rounding adjustment must fit in i64
// for any i32 efficiency; the extra two units leave that sign/rounding margin.
const MAX_ROTATION_DURATION_MINUTES: i64 = i64::MAX / (i32::MAX as i64 + 2);

pub(crate) fn validate_rotation_duration_hours(
    hours: impl IntoIterator<Item = f64>,
) -> Result<f64> {
    let max_minutes = MAX_ROTATION_DURATION_MINUTES as f64;
    let mut shift_count = 0usize;
    let mut cycle_hours = 0.0f64;
    let mut cycle_minutes = 0i64;
    for hours in hours {
        shift_count += 1;
        if !hours.is_finite() || hours <= 0.0 {
            return Err(Error::msg(format!(
                "rotation_duration_input: shift {shift_count} must be finite and positive"
            )));
        }
        let minutes = (hours * 60.0).round();
        if !minutes.is_finite() || minutes > max_minutes {
            return Err(Error::msg(format!(
                "rotation_duration_input: shift {shift_count} minutes exceed arithmetic safety limit"
            )));
        }
        if minutes < 1.0 {
            return Err(Error::msg(format!(
                "rotation_duration_input: shift {shift_count} must round to at least one minute"
            )));
        }
        cycle_minutes = cycle_minutes
            .checked_add(minutes as i64)
            .filter(|minutes| *minutes <= MAX_ROTATION_DURATION_MINUTES)
            .ok_or_else(|| {
                Error::msg("rotation_duration_input: cycle minutes exceed arithmetic safety limit")
            })?;
        cycle_hours += hours;
    }
    if shift_count == 0 {
        return Err(Error::msg(
            "rotation_duration_input: at least one shift is required",
        ));
    }
    if !cycle_hours.is_finite() || cycle_hours <= 0.0 {
        return Err(Error::msg(
            "rotation_duration_input: cycle duration must be finite and positive",
        ));
    }
    let rounded_cycle_minutes = (cycle_hours * 60.0).round();
    if !rounded_cycle_minutes.is_finite() || rounded_cycle_minutes > max_minutes {
        return Err(Error::msg(
            "rotation_duration_input: cycle minutes exceed arithmetic safety limit",
        ));
    }
    Ok(cycle_hours)
}

/// 一组须同队、同休的轮换干员（运行期，来自统一 plan）。
#[derive(Debug, Clone)]
pub struct RuntimeShiftBind {
    pub operators: Vec<String>,
    /// 轮换周期内上岗班次数（由 Plan 绑定声明，不从固定时序推导）。
    pub on_shifts: u8,
    pub off_shifts: u8,
}

/// Supported timed-rotation profiles plus a hidden legacy wire tombstone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimedRotationProfile {
    /// Single continuous shift with no backup or resting team.
    #[serde(rename = "single_24")]
    Single24,
    /// Single shift whose explicit duration is supplied separately.
    #[serde(rename = "generic_single")]
    GenericSingle,
    /// Backward-compatible αβγ rotation.
    #[default]
    #[serde(rename = "abc_12_6_6")]
    Abc12_6_6,
    /// ABC rotation with a 36-hour cycle of three 12-hour shifts.
    #[serde(rename = "abc_12_12_12")]
    Abc12_12_12,
    /// Two complete, disjoint main/backup states.
    #[serde(rename = "main_backup_12_12")]
    MainBackup12_12,
    /// Two complete, disjoint 24-hour main/backup states over a 48-hour cycle.
    #[serde(rename = "main_backup_24_24")]
    MainBackup24_24,
    /// An ordinary two-team topology whose ordered durations are supplied separately.
    #[serde(rename = "generic_main_backup")]
    GenericMainBackup,
    /// An ordinary αβγ topology whose ordered durations are supplied separately.
    #[serde(rename = "generic_abc")]
    GenericAbc,
    /// Legacy wire token retained only so older requests can be explicitly rejected.
    #[doc(hidden)]
    #[serde(rename = "fiammetta_witch_12_12")]
    FiammettaWitch12_12,
    /// Split 16/4/4 at the Fiammetta event boundary.
    #[serde(rename = "fiammetta_8_8_4_4")]
    Fiammetta8_8_4_4,
    /// Required Abyssal main alternating with an independent backup.
    #[serde(rename = "abyssal_7_5_7_5")]
    Abyssal7_5_7_5,
}

impl TimedRotationProfile {
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::Single24 => "single-24",
            Self::GenericSingle => "single-custom",
            Self::Abc12_6_6 => "3",
            Self::Abc12_12_12 => "abc-121212",
            Self::MainBackup12_12 => "2",
            Self::MainBackup24_24 => "main-backup-2424",
            Self::GenericMainBackup => "main-backup-custom",
            Self::GenericAbc => "abc-custom",
            Self::FiammettaWitch12_12 => "fiammetta-witch-1212 (removed)",
            Self::Fiammetta8_8_4_4 => "fiammetta-8844",
            Self::Abyssal7_5_7_5 => "abyssal-7575",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Single24 => "单班 24h",
            Self::GenericSingle => "单班自定义时长",
            Self::Abc12_6_6 => "ABC 三班 12/6/6",
            Self::Abc12_12_12 => "ABC 三班 12/12/12",
            Self::MainBackup12_12 => "二班主替 12/12",
            Self::MainBackup24_24 => "二班主替 24/24",
            Self::GenericMainBackup => "二班主替自定义时长",
            Self::GenericAbc => "ABC 三班自定义时长",
            Self::FiammettaWitch12_12 => "已删除的龙巫二班",
            Self::Fiammetta8_8_4_4 => "菲亚插班 8/8/4/4",
            Self::Abyssal7_5_7_5 => "深海四班 7/5/7/5",
        }
    }

    pub const fn plan_times(self) -> &'static str {
        match self {
            Self::Single24 | Self::GenericSingle => "1班",
            Self::Abc12_6_6 => "3班",
            Self::Abc12_12_12 => "3班",
            Self::MainBackup12_12 | Self::MainBackup24_24 => "2班",
            Self::GenericMainBackup => "2班",
            Self::GenericAbc => "3班",
            Self::FiammettaWitch12_12 => "不支持",
            Self::Fiammetta8_8_4_4 | Self::Abyssal7_5_7_5 => "4班",
        }
    }

    pub const fn is_single_shift(self) -> bool {
        matches!(self, Self::Single24 | Self::GenericSingle)
    }

    pub const fn maa_uses_rest_team_dorm_autofill(self) -> bool {
        matches!(
            self,
            Self::MainBackup12_12 | Self::MainBackup24_24 | Self::GenericMainBackup
        )
    }

    pub const fn is_ordinary_abc(self) -> bool {
        matches!(self, Self::Abc12_6_6 | Self::Abc12_12_12 | Self::GenericAbc)
    }

    pub const fn is_ordinary_main_backup(self) -> bool {
        matches!(
            self,
            Self::MainBackup12_12 | Self::MainBackup24_24 | Self::GenericMainBackup
        )
    }

    pub const fn is_two_team(self) -> bool {
        matches!(
            self,
            Self::MainBackup12_12
                | Self::MainBackup24_24
                | Self::GenericMainBackup
                | Self::Abyssal7_5_7_5
        )
    }
}

/// Explicit timing input for the ordinary two-team or αβγ rotation topologies.
/// Legacy named profiles remain plain strings on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TimedRotationRequest {
    Named(TimedRotationProfile),
    Generic(GenericRotationTiming),
}

/// Ordered durations for an ordinary rotation topology.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "topology", rename_all = "snake_case")]
pub enum GenericRotationTiming {
    Single { shift_hours: [f64; 1] },
    MainBackup { shift_hours: [f64; 2] },
    Abc { shift_hours: [f64; 3] },
}

/// 自动排班的主力、替补工作时长；不携带定时班次或恢复语义。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AutoRotationTiming {
    pub shift_hours: [f64; 2],
}

impl AutoRotationTiming {
    pub(crate) fn validate(&self) -> Result<()> {
        validate_rotation_duration_hours(self.shift_hours).map(|_| ())
    }
}

/// 排班入口先确定模式与时长，之后才建立候选和Plan。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RotationRequest {
    Timed(TimedRotationRequest),
    Auto(AutoRotationTiming),
}

impl Default for RotationRequest {
    fn default() -> Self {
        Self::Timed(TimedRotationRequest::default())
    }
}

impl std::str::FromStr for RotationRequest {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        if value.trim().eq_ignore_ascii_case("auto") {
            return Err(Error::msg("自动轮换需要主力/替补时长：auto@H1/H2"));
        }
        if let Some((mode, durations)) = value.trim().split_once('@') {
            if mode.trim().eq_ignore_ascii_case("auto") {
                let timing = AutoRotationTiming {
                    shift_hours: parse_rotation_hours(durations, "auto")?,
                };
                timing.validate()?;
                return Ok(Self::Auto(timing));
            }
        }
        value.parse().map(Self::Timed)
    }
}

fn parse_rotation_hours<const N: usize>(durations: &str, mode: &str) -> Result<[f64; N]> {
    durations
        .split('/')
        .map(|part| {
            part.trim()
                .parse::<f64>()
                .map_err(|_| Error::msg(format!("invalid rotation duration {part:?}")))
        })
        .collect::<Result<Vec<_>>>()?
        .try_into()
        .map_err(|durations: Vec<f64>| {
            Error::msg(format!(
                "{mode} rotation requires {N} ordered durations, got {}",
                durations.len()
            ))
        })
}

impl Default for TimedRotationRequest {
    fn default() -> Self {
        Self::Named(TimedRotationProfile::default())
    }
}

impl PartialEq<TimedRotationProfile> for TimedRotationRequest {
    fn eq(&self, other: &TimedRotationProfile) -> bool {
        matches!(self, Self::Named(profile) if profile == other)
    }
}

impl From<TimedRotationProfile> for TimedRotationRequest {
    fn from(profile: TimedRotationProfile) -> Self {
        Self::Named(profile)
    }
}

impl TimedRotationRequest {
    pub fn profile(&self) -> TimedRotationProfile {
        match self {
            Self::Named(profile) => *profile,
            Self::Generic(GenericRotationTiming::Single { .. }) => {
                TimedRotationProfile::GenericSingle
            }
            Self::Generic(GenericRotationTiming::MainBackup { .. }) => {
                TimedRotationProfile::GenericMainBackup
            }
            Self::Generic(GenericRotationTiming::Abc { .. }) => TimedRotationProfile::GenericAbc,
        }
    }

    pub fn generic_timing(&self) -> Option<&GenericRotationTiming> {
        match self {
            Self::Named(_) => None,
            Self::Generic(timing) => Some(timing),
        }
    }

    pub(crate) fn validate_duration_input(&self) -> Result<()> {
        match self {
            Self::Named(_) => Ok(()),
            Self::Generic(GenericRotationTiming::Single { shift_hours }) => {
                validate_rotation_duration_hours(*shift_hours)?;
                Ok(())
            }
            Self::Generic(GenericRotationTiming::MainBackup { shift_hours }) => {
                validate_rotation_duration_hours(*shift_hours)?;
                Ok(())
            }
            Self::Generic(GenericRotationTiming::Abc { shift_hours }) => {
                validate_rotation_duration_hours(*shift_hours)?;
                Ok(())
            }
        }
    }

    /// Preserve the established profile strategy for named sequences supplied
    /// through the generic syntax; other duration sequences stay generic.
    pub fn preserve_named_timing(self) -> Self {
        match self {
            Self::Generic(GenericRotationTiming::Single { shift_hours })
                if shift_hours == [24.0] =>
            {
                Self::Named(TimedRotationProfile::Single24)
            }
            Self::Generic(GenericRotationTiming::MainBackup { shift_hours })
                if shift_hours == [12.0, 12.0] =>
            {
                Self::Named(TimedRotationProfile::MainBackup12_12)
            }
            Self::Generic(GenericRotationTiming::MainBackup { shift_hours })
                if shift_hours == [24.0, 24.0] =>
            {
                Self::Named(TimedRotationProfile::MainBackup24_24)
            }
            Self::Generic(GenericRotationTiming::Abc { shift_hours })
                if shift_hours == [12.0, 6.0, 6.0] =>
            {
                Self::Named(TimedRotationProfile::Abc12_6_6)
            }
            Self::Generic(GenericRotationTiming::Abc { shift_hours })
                if shift_hours == [12.0, 12.0, 12.0] =>
            {
                Self::Named(TimedRotationProfile::Abc12_12_12)
            }
            request => request,
        }
    }
}

impl std::str::FromStr for TimedRotationRequest {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let Some((topology, durations)) = value.trim().split_once('@') else {
            return value.parse::<TimedRotationProfile>().map(Self::Named);
        };
        let request = match topology.trim().to_ascii_lowercase().as_str() {
            "single" | "single_24" | "single-24" => {
                let shift_hours = parse_rotation_hours(durations, "single")?;
                Self::Generic(GenericRotationTiming::Single { shift_hours })
            }
            "main-backup" | "main_backup" => {
                let shift_hours = parse_rotation_hours(durations, "main-backup")?;
                Self::Generic(GenericRotationTiming::MainBackup { shift_hours })
            }
            "abc" => {
                let shift_hours = parse_rotation_hours(durations, "ABC")?;
                Self::Generic(GenericRotationTiming::Abc { shift_hours })
            }
            _ => {
                return Err(Error::msg(format!(
                "unsupported rotation topology {topology:?}; expected single, main-backup, or abc"
            )))
            }
        };
        request.validate_duration_input()?;
        Ok(request.preserve_named_timing())
    }
}

impl std::str::FromStr for TimedRotationProfile {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "single" | "single_24" | "single-24" | "24" | "24/0" => Ok(Self::Single24),
            "3" | "abc" | "12/6/6" | "abc-1266" => Ok(Self::Abc12_6_6),
            "abc-121212" | "12/12/12" | "abc-12-12-12" => Ok(Self::Abc12_12_12),
            "2" | "12/12" | "two-shift" | "main-backup" => Ok(Self::MainBackup12_12),
            "main_backup_24_24" | "main-backup-2424" | "24/24" | "24-24" => {
                Ok(Self::MainBackup24_24)
            }
            "fiammetta-witch-1212" | "witch-1212" | "fiammetta_witch_12_12" => Err(
                Error::msg(
                    "unsupported rotation profile fiammetta_witch_12_12: this product mode was removed; no fallback is performed",
                ),
            ),
            "fiammetta-8844" | "8/8/4/4" => Ok(Self::Fiammetta8_8_4_4),
            "abyssal-7575" | "7/5/7/5" => Ok(Self::Abyssal7_5_7_5),
            "4" => Err(Error::msg(
                "rotation 4 requires a named profile: fiammetta-8844 or abyssal-7575",
            )),
            other => Err(Error::msg(format!(
                "unsupported rotation {other:?}; expected 1, single_24, 2, 3, 12/12/12, 24/24, fiammetta-8844, abyssal-7575, single@H, main-backup@H1/H2 or abc@H1/H2/H3"
            ))),
        }
    }
}

/// How the executor reaches a state from the preceding state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShiftTransition {
    #[default]
    ReplaceRooms,
    /// Run Fiammetta and restore the target room; all other rooms remain untouched.
    FiammettaOnly,
}

/// αβγ 三队标签。每班两队上岗、一队休息；设施每班全部满编（不空转）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamLabel {
    Alpha,
    Beta,
    Gamma,
}

impl TeamLabel {
    pub const ALL: [TeamLabel; 3] = [TeamLabel::Alpha, TeamLabel::Beta, TeamLabel::Gamma];
}

/// 一支队伍（轮休 cohort）：休息一个班次的一批干员。
#[derive(Debug, Clone, Serialize)]
pub struct TeamAssignment {
    pub label: TeamLabel,
    pub operators: Vec<String>,
}

/// 菲亚梅塔在某个班次边界执行的一次心情交换。
#[derive(Debug, Clone, Serialize)]
pub struct FiammettaShiftAction {
    /// 获得换心情，并由下一班正常搜索重新选中的干员。
    pub target: String,
    /// 旧导出兼容字段。菲亚不再直接替换当前岗位，因此为空。
    pub displaced: String,
    /// 目标由下一班正常搜索选中的工作房。
    pub room_id: RoomId,
}

/// Explicit same-dorm recovery group confirmed by the schedule layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DormRestPlan {
    pub room_id: RoomId,
    pub target: String,
    pub single_manager: String,
    pub group_manager: String,
}

/// 无人机动作由 schedule 层决策：目标必须是实际产品为赤金的制造房；
/// 无合法赤金房或菲亚-only 班次时不启用。export 只负责序列化映射。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DroneAction {
    pub room_id: RoomId,
    pub order: &'static str,
}

/// 单个班次结果：当班两队合起来铺满全部设施。
#[derive(Debug, Clone, Serialize)]
pub struct TeamShiftResult {
    pub index: usize,
    /// Owning entry in `TeamRotationReport.assignment_plans`.
    pub plan_index: usize,
    pub duration_hours: f64,
    pub active_teams: Vec<TeamLabel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resting_team: Option<TeamLabel>,
    pub assignment: BaseAssignment,
    /// 本班消费开始前执行的菲亚梅塔心情交换；没有可接受目标时为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fiammetta: Option<FiammettaShiftAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dorm_rest: Option<DormRestPlan>,
    /// 班次无人机动作；菲亚-only 或无赤金制造房时为 `None`（export 输出 `enable:false`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drone: Option<DroneAction>,
    pub transition: ShiftTransition,
    pub efficiencies: ShiftEfficiencies,
    /// 贸易效率按时长折算（三类各自独立，不混合量纲）。
    pub weighted_trade: Efficiency,
    /// 制造效率按时长折算。
    pub weighted_manufacture: Efficiency,
    /// 发电效率按时长折算。
    pub weighted_power: Efficiency,
}

/// 三类各自的每日加权产出（贸易/制造/发电分开，不相加）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct DailyTotals {
    pub trade: Efficiency,
    pub manufacture: Efficiency,
    pub power: Efficiency,
    /// 按完整轮换周期折算的 24h 平均产物。
    pub production: DailyProduction,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct DailyProduction {
    pub lmd: f64,
    pub pure_gold: f64,
    pub battle_records: f64,
    pub orundum: f64,
    pub originium_shards: f64,
}

/// αβγ 三队轮换报告。
#[derive(Debug, Clone, Serialize)]
pub struct TeamRotationReport {
    pub profile: TimedRotationProfile,
    /// 普通辅助岗位的逐班心情状态起点；不改变报告 wire。
    #[serde(skip)]
    pub(crate) auxiliary_initial_mood: f64,
    /// peak 班编排计划（只读；α/β 切半与 γ 贸易 role 填充均据此对齐）。
    pub peak_plan: AssignmentPlan,
    /// Every independently solved assignment keeps its own Plan owner.
    pub assignment_plans: Vec<AssignmentPlan>,
    /// Peak-dependent bind closures used while constructing this final rotation.
    #[serde(skip)]
    pub runtime_shift_binds: Vec<RuntimeShiftBind>,
    /// 最高效率 peak 编制从满心情工作到首个瓶颈触发的最长时间。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_mood_eta: Option<ShiftEta>,
    pub teams: Vec<TeamAssignment>,
    pub shifts: Vec<TeamShiftResult>,
    /// 三类各自按完整轮换周期时长归一到 24h 的加权产出。
    pub daily: DailyTotals,
    /// 报告级质量诊断（缺员、整周期无休班等）；空时省略。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub elapsed: Duration,
}

/// 生产设施一个半区（trade/manu/power 各一组完整房间）。
#[derive(Debug, Clone, Default)]
pub struct FacilityHalf {
    pub trade: Vec<RoomId>,
    pub manu: Vec<RoomId>,
    pub power: Vec<RoomId>,
}

impl FacilityHalf {
    pub(crate) fn contains(&self, room: &RoomId) -> bool {
        self.trade.iter().any(|candidate| candidate == room)
            || self.manu.iter().any(|candidate| candidate == room)
            || self.power.iter().any(|candidate| candidate == room)
    }
}
