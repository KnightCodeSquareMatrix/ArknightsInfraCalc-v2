//! Exact arbitrary-precision rational arithmetic (`ExactRational` backed by `BigUint`) for
//! lossless time, rate, threshold, and operator mood tracking across the full IEEE-754 finite range.

use std::cmp::Ordering;

use crate::cancel::CancelToken;
use crate::error::{Error, Result};

pub(crate) const MAX_RATIONAL_BITS: usize = 4_096;
pub(crate) const MAX_TOTAL_SIMULATION_STEPS: usize = 100_000;
pub(crate) const MAX_ARITH_BUDGET_OPS: u64 = 50_000_000;
pub(crate) const MAX_OUTPUT_BUDGET_ITEMS: u64 = 6_000_000;
pub(crate) const MAX_OUTPUT_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

/// Simulation-wide arithmetic budget, output allocation cap, and rational bit-width cap
/// to prevent unbounded denominator/step/memory blowup while keeping generous margin for valid multi-day runs.
#[derive(Debug, Clone)]
pub(crate) struct SimBudget {
    pub(crate) max_rational_bits: usize,
    pub(crate) remaining_arith_ops: u64,
    pub(crate) remaining_output_items: u64,
    pub(crate) remaining_output_bytes: u64,
}

impl Default for SimBudget {
    fn default() -> Self {
        Self {
            max_rational_bits: MAX_RATIONAL_BITS,
            remaining_arith_ops: MAX_ARITH_BUDGET_OPS,
            remaining_output_items: MAX_OUTPUT_BUDGET_ITEMS,
            remaining_output_bytes: MAX_OUTPUT_BUDGET_BYTES,
        }
    }
}

impl SimBudget {
    #[inline]
    pub(crate) fn consume(&mut self, units: u64) -> Result<()> {
        if self.remaining_arith_ops < units {
            return Err(Error::msg(
                "Mood simulation exact arithmetic budget exceeded",
            ));
        }
        self.remaining_arith_ops -= units;
        Ok(())
    }

    #[inline]
    pub(crate) fn ensure_output_fits(&self, items: u64, bytes: u64) -> Result<()> {
        if self.remaining_output_items < items || self.remaining_output_bytes < bytes {
            return Err(Error::msg("Mood simulation output size budget exceeded"));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn consume_output_with_bytes(&mut self, items: u64, bytes: u64) -> Result<()> {
        self.ensure_output_fits(items, bytes)?;
        self.remaining_output_items -= items;
        self.remaining_output_bytes -= bytes;
        Ok(())
    }

    #[inline]
    pub(crate) fn check_rational(&self, r: &ExactRational) -> Result<()> {
        if r.signum() != 0
            && (r.num_bit_len() > self.max_rational_bits
                || r.den_bit_len() > self.max_rational_bits)
        {
            return Err(Error::msg(format!(
                "Mood simulation exact rational bit-width exceeded limit ({} bits)",
                self.max_rational_bits
            )));
        }
        Ok(())
    }
}

/// Arbitrary-precision unsigned integer in little-endian base `2^64` limbs.
/// Canonical invariant: no trailing zero limbs (`0` has `limbs.is_empty()`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BigUint {
    limbs: Vec<u64>,
}

impl BigUint {
    pub(crate) const ZERO: Self = Self { limbs: Vec::new() };

    #[inline]
    pub(crate) fn one() -> Self {
        Self { limbs: vec![1] }
    }

    #[inline]
    pub(crate) fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::ZERO
        } else {
            Self { limbs: vec![v] }
        }
    }

    #[inline]
    pub(crate) fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    #[inline]
    pub(crate) fn is_one(&self) -> bool {
        self.limbs.len() == 1 && self.limbs[0] == 1
    }

    #[inline]
    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    #[inline]
    pub(crate) fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 64 + (64 - top.leading_zeros() as usize),
        }
    }

    #[inline]
    fn bit(&self, idx: usize) -> bool {
        let word = idx / 64;
        let offset = idx % 64;
        self.limbs
            .get(word)
            .is_some_and(|&w| ((w >> offset) & 1) != 0)
    }

    #[inline]
    pub(crate) fn trailing_zeros(&self) -> usize {
        for (i, &w) in self.limbs.iter().enumerate() {
            if w != 0 {
                return i * 64 + w.trailing_zeros() as usize;
            }
        }
        0
    }

    pub(crate) fn shl(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let word_shift = bits / 64;
        let bit_shift = (bits % 64) as u32;
        if bit_shift == 0 {
            let mut out = vec![0u64; word_shift + self.limbs.len()];
            out[word_shift..].copy_from_slice(&self.limbs);
            return Self { limbs: out };
        }
        let mut out = Vec::with_capacity(word_shift + self.limbs.len() + 1);
        out.resize(word_shift, 0);
        let mut carry = 0u64;
        for &x in &self.limbs {
            out.push((x << bit_shift) | carry);
            carry = x >> (64 - bit_shift);
        }
        if carry != 0 {
            out.push(carry);
        }
        Self { limbs: out }
    }

    pub(crate) fn shl1_assign(&mut self) {
        if self.is_zero() {
            return;
        }
        let mut carry = 0u64;
        for limb in &mut self.limbs {
            let next_carry = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = next_carry;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    pub(crate) fn shr(&self, bits: usize) -> Self {
        let mut out = self.clone();
        out.shr_assign(bits);
        out
    }

    pub(crate) fn shr_assign(&mut self, bits: usize) {
        if bits == 0 || self.is_zero() {
            return;
        }
        let word_shift = bits / 64;
        if word_shift >= self.limbs.len() {
            self.limbs.clear();
            return;
        }
        let bit_shift = (bits % 64) as u32;
        if bit_shift == 0 {
            self.limbs.drain(0..word_shift);
            return;
        }
        let new_len = self.limbs.len() - word_shift;
        for i in 0..new_len {
            let lo = self.limbs[i + word_shift] >> bit_shift;
            let hi = if i + word_shift + 1 < self.limbs.len() {
                self.limbs[i + word_shift + 1] << (64 - bit_shift)
            } else {
                0
            };
            self.limbs[i] = lo | hi;
        }
        self.limbs.truncate(new_len);
        self.trim();
    }

    pub(crate) fn add(&self, other: &Self) -> Self {
        let max_len = self.limbs.len().max(other.limbs.len());
        let mut out = Vec::with_capacity(max_len + 1);
        let mut carry = 0u128;
        for i in 0..max_len {
            let a = u128::from(self.limbs.get(i).copied().unwrap_or(0));
            let b = u128::from(other.limbs.get(i).copied().unwrap_or(0));
            let sum = a + b + carry;
            out.push(sum as u64);
            carry = sum >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        Self { limbs: out }
    }

    /// Requires `*self >= *other`.
    pub(crate) fn sub(&self, other: &Self) -> Self {
        let mut out = self.clone();
        out.sub_assign(other);
        out
    }

    /// Requires `*self >= *other`.
    pub(crate) fn sub_assign(&mut self, other: &Self) {
        let mut borrow = 0u128;
        for i in 0..self.limbs.len() {
            let a = u128::from(self.limbs[i]);
            let b = u128::from(other.limbs.get(i).copied().unwrap_or(0)) + borrow;
            if a >= b {
                self.limbs[i] = (a - b) as u64;
                borrow = 0;
            } else {
                self.limbs[i] = ((1u128 << 64) + a - b) as u64;
                borrow = 1;
            }
        }
        debug_assert_eq!(borrow, 0);
        self.trim();
    }

    fn add_u64(&mut self, k: u64) {
        if k == 0 {
            return;
        }
        if self.limbs.is_empty() {
            self.limbs.push(k);
            return;
        }
        let mut carry = u128::from(k);
        for limb in &mut self.limbs {
            let sum = u128::from(*limb) + carry;
            *limb = sum as u64;
            carry = sum >> 64;
            if carry == 0 {
                return;
            }
        }
        if carry != 0 {
            self.limbs.push(carry as u64);
        }
    }

    fn div_rem_u64(&self, d: u64) -> (Self, u64) {
        assert!(d != 0, "division by zero in BigUint::div_rem_u64");
        if self.is_zero() {
            return (Self::ZERO, 0);
        }
        if d == 1 {
            return (self.clone(), 0);
        }
        let d128 = u128::from(d);
        let mut q = vec![0u64; self.limbs.len()];
        let mut rem = 0u128;
        for i in (0..self.limbs.len()).rev() {
            let cur = (rem << 64) | u128::from(self.limbs[i]);
            q[i] = (cur / d128) as u64;
            rem = cur % d128;
        }
        let mut quot = Self { limbs: q };
        quot.trim();
        (quot, rem as u64)
    }

    fn pow_u64(base: u64, mut exp: usize) -> Self {
        if exp == 0 {
            return Self::one();
        }
        if base == 0 {
            return Self::ZERO;
        }
        let mut result = Self::one();
        let mut cur = Self::from_u64(base);
        while exp > 0 {
            if (exp & 1) == 1 {
                result = result.mul(&cur);
            }
            exp >>= 1;
            if exp > 0 {
                cur = cur.mul(&cur);
            }
        }
        result
    }

    pub(crate) fn mul_u64(&self, k: u64) -> Self {
        if self.is_zero() || k == 0 {
            return Self::ZERO;
        }
        if k == 1 {
            return self.clone();
        }
        let k128 = u128::from(k);
        let mut out = Vec::with_capacity(self.limbs.len() + 1);
        let mut carry = 0u128;
        for &a in &self.limbs {
            let prod = u128::from(a) * k128 + carry;
            out.push(prod as u64);
            carry = prod >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        Self { limbs: out }
    }

    pub(crate) fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::ZERO;
        }
        if self.limbs.len() == 1 {
            return other.mul_u64(self.limbs[0]);
        }
        if other.limbs.len() == 1 {
            return self.mul_u64(other.limbs[0]);
        }
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let a128 = u128::from(a);
            let mut carry = 0u128;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = a128 * u128::from(b) + u128::from(out[i + j]) + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + other.limbs.len()] = carry as u64;
        }
        let mut res = Self { limbs: out };
        res.trim();
        res
    }

    /// Returns `(quotient, remainder)` for `self / divisor`. Panics if `divisor` is zero.
    pub(crate) fn div_rem(&self, divisor: &Self) -> (Self, Self) {
        self.div_rem_with_guard(divisor, None)
            .expect("unchecked BigUint::div_rem cannot fail")
    }

    pub(crate) fn div_rem_checked(
        &self,
        divisor: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<(Self, Self)> {
        self.div_rem_with_guard(divisor, Some((cancel, budget)))
    }

    fn div_rem_with_guard(
        &self,
        divisor: &Self,
        mut guard: Option<(&CancelToken, &mut SimBudget)>,
    ) -> Result<(Self, Self)> {
        assert!(!divisor.is_zero(), "division by zero in BigUint::div_rem");
        match self.cmp(divisor) {
            Ordering::Less => return Ok((Self::ZERO, self.clone())),
            Ordering::Equal => return Ok((Self::one(), Self::ZERO)),
            Ordering::Greater => {}
        }
        if divisor.limbs.len() == 1 {
            let d = u128::from(divisor.limbs[0]);
            if d == 1 {
                return Ok((self.clone(), Self::ZERO));
            }
            if let Some((cancel, budget)) = guard.as_mut() {
                if self.limbs.len() >= 256 {
                    cancel.check()?;
                }
                budget.consume(self.limbs.len() as u64)?;
            }
            let mut q = vec![0u64; self.limbs.len()];
            let mut rem = 0u128;
            for i in (0..self.limbs.len()).rev() {
                let cur = (rem << 64) | u128::from(self.limbs[i]);
                q[i] = (cur / d) as u64;
                rem = cur % d;
            }
            let mut quot = Self { limbs: q };
            quot.trim();
            let rem_big = if rem == 0 {
                Self::ZERO
            } else {
                Self {
                    limbs: vec![rem as u64],
                }
            };
            return Ok((quot, rem_big));
        }

        let shift = self.bit_len() - divisor.bit_len();
        let mut rem = self.shr(shift + 1);
        let mut q = vec![0u64; (shift / 64) + 1];
        let mut step = 0usize;
        let div_limb_work = (divisor.limbs.len() as u64).max(1);
        for bit in (0..=shift).rev() {
            if let Some((cancel, budget)) = guard.as_mut() {
                if (step & 255) == 0 {
                    cancel.check()?;
                }
                budget.consume(div_limb_work)?;
                step += 1;
            }
            rem.shl1_assign();
            if self.bit(bit) {
                if rem.limbs.is_empty() {
                    rem.limbs.push(1);
                } else {
                    rem.limbs[0] |= 1;
                }
            }
            if rem.cmp(divisor) != Ordering::Less {
                rem.sub_assign(divisor);
                q[bit / 64] |= 1u64 << (bit % 64);
            }
        }
        if let Some((cancel, _)) = guard.as_mut() {
            if step >= 256 {
                cancel.check()?;
            }
        }
        let mut quot = Self { limbs: q };
        quot.trim();
        Ok((quot, rem))
    }

    /// Stein's binary GCD.
    pub(crate) fn gcd(a: Self, b: Self) -> Self {
        Self::gcd_with_guard(a, b, None).expect("unchecked BigUint::gcd cannot fail")
    }

    pub(crate) fn gcd_checked(
        a: Self,
        b: Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        Self::gcd_with_guard(a, b, Some((cancel, budget)))
    }

    fn gcd_with_guard(
        mut a: Self,
        mut b: Self,
        mut guard: Option<(&CancelToken, &mut SimBudget)>,
    ) -> Result<Self> {
        if a.is_zero() {
            return Ok(b);
        }
        if b.is_zero() {
            return Ok(a);
        }
        let tz_a = a.trailing_zeros();
        let tz_b = b.trailing_zeros();
        let common_shift = tz_a.min(tz_b);
        a.shr_assign(tz_a);
        b.shr_assign(tz_b);
        let mut step = 0usize;
        loop {
            if let Some((cancel, budget)) = guard.as_mut() {
                if (step & 255) == 0 {
                    cancel.check()?;
                }
                let limb_work = (a.limbs.len().max(b.limbs.len()) as u64).max(1);
                budget.consume(limb_work)?;
                step += 1;
            }
            match a.cmp(&b) {
                Ordering::Equal => break,
                Ordering::Less => std::mem::swap(&mut a, &mut b),
                Ordering::Greater => {}
            }
            a.sub_assign(&b);
            let tz = a.trailing_zeros();
            a.shr_assign(tz);
        }
        if let Some((cancel, _)) = guard.as_mut() {
            if step >= 256 {
                cancel.check()?;
            }
        }
        Ok(a.shl(common_shift))
    }
}

impl Ord for BigUint {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.limbs.len().cmp(&other.limbs.len()).then_with(|| {
            for i in (0..self.limbs.len()).rev() {
                let ord = self.limbs[i].cmp(&other.limbs[i]);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        })
    }
}

impl PartialOrd for BigUint {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Canonical exact rational number `sign * (num / den)` with `den > 0`, `gcd(num, den) == 1`.
/// When `sign == 0`, `num == 0` and `den == 1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExactRational {
    sign: i8,
    num: BigUint,
    den: BigUint,
}

impl Default for ExactRational {
    fn default() -> Self {
        Self::ZERO
    }
}

impl ExactRational {
    pub(crate) const ZERO: Self = Self {
        sign: 0,
        num: BigUint::ZERO,
        den: BigUint::ZERO, // Only valid when `sign == 0`; `den()` treats `sign == 0` as `1`.
    };

    #[inline]
    pub(crate) fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::ZERO
        } else {
            Self {
                sign: 1,
                num: BigUint::from_u64(v),
                den: BigUint::one(),
            }
        }
    }

    #[inline]
    pub(crate) fn new_u64(num: u64, den: u64) -> Self {
        assert!(den != 0, "zero denominator in ExactRational::new_u64");
        if num == 0 {
            return Self::ZERO;
        }
        Self::from_parts(1, BigUint::from_u64(num), BigUint::from_u64(den))
    }

    #[inline]
    pub(crate) fn from_ratio(num: i64, den: u64) -> Self {
        assert!(den != 0, "zero denominator in ExactRational::from_ratio");
        if num == 0 {
            return Self::ZERO;
        }
        let sign = if num > 0 { 1 } else { -1 };
        Self::from_parts(
            sign,
            BigUint::from_u64(num.unsigned_abs()),
            BigUint::from_u64(den),
        )
    }

    #[inline]
    pub(crate) fn num_bit_len(&self) -> usize {
        self.num.bit_len()
    }

    #[inline]
    pub(crate) fn den_bit_len(&self) -> usize {
        if self.sign == 0 {
            1
        } else {
            self.den.bit_len()
        }
    }

    fn from_parts(sign: i8, mut num: BigUint, mut den: BigUint) -> Self {
        debug_assert!(!den.is_zero());
        if sign == 0 || num.is_zero() {
            return Self::ZERO;
        }
        if !den.is_one() {
            let g = BigUint::gcd(num.clone(), den.clone());
            if !g.is_one() {
                num = num.div_rem(&g).0;
                den = den.div_rem(&g).0;
            }
        }
        Self {
            sign: if sign > 0 { 1 } else { -1 },
            num,
            den,
        }
    }

    fn from_parts_checked(
        sign: i8,
        mut num: BigUint,
        mut den: BigUint,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        debug_assert!(!den.is_zero());
        if sign == 0 || num.is_zero() {
            return Ok(Self::ZERO);
        }
        if !den.is_one() {
            let g = BigUint::gcd_checked(num.clone(), den.clone(), cancel, budget)?;
            if !g.is_one() {
                num = num.div_rem_checked(&g, cancel, budget)?.0;
                den = den.div_rem_checked(&g, cancel, budget)?.0;
            }
        }
        let res = Self {
            sign: if sign > 0 { 1 } else { -1 },
            num,
            den,
        };
        budget.check_rational(&res)?;
        Ok(res)
    }

    /// Exact decimal parser (`sign * p / 10^k`, reduced to lowest terms) supporting standard
    /// decimal and scientific notation (`e`/`E`). Enforces `MAX_RATIONAL_BITS` fail-closed.
    pub(crate) fn from_decimal_str(raw: &str) -> Result<Self> {
        // 10^1234 > 2^4096 and 5^1765 > 2^4096.
        const MAX_POW10_EXP: usize = 1_233;
        const MAX_POW5_EXP: usize = 1_764;
        const MAX_MANTISSA_DIGITS: usize = 2_048;

        let s = raw.trim();
        if s.is_empty() {
            return Err(Error::msg(
                "Empty decimal string rejected in mood simulation",
            ));
        }

        let (sign, rest) = if let Some(stripped) = s.strip_prefix('-') {
            (-1i8, stripped)
        } else if let Some(stripped) = s.strip_prefix('+') {
            (1i8, stripped)
        } else {
            (1i8, s)
        };

        let (mantissa_str, exp_part): (&str, i64) = match rest.find(['e', 'E']) {
            Some(pos) => {
                let exp_str = &rest[pos + 1..];
                if exp_str.is_empty() || exp_str.contains(['e', 'E']) {
                    return Err(Error::msg(format!(
                        "Invalid decimal exponent in mood simulation: {raw}"
                    )));
                }
                let parsed_exp = exp_str.parse::<i64>().map_err(|_| {
                    Error::msg(format!(
                        "Invalid decimal exponent in mood simulation: {raw}"
                    ))
                })?;
                (&rest[..pos], parsed_exp)
            }
            None => (rest, 0i64),
        };

        let (int_part, frac_part) = match mantissa_str.split_once('.') {
            Some((a, b)) => {
                if b.contains('.') {
                    return Err(Error::msg(format!(
                        "Invalid decimal string in mood simulation: {raw}"
                    )));
                }
                (a, b)
            }
            None => (mantissa_str, ""),
        };

        if int_part.is_empty() && frac_part.is_empty() {
            return Err(Error::msg(format!(
                "Invalid decimal string in mood simulation: {raw}"
            )));
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::msg(format!(
                "Invalid decimal string in mood simulation: {raw}"
            )));
        }

        // Collect significant digits by stripping leading zeros and trailing zeros.
        let mut digits = Vec::with_capacity(int_part.len() + frac_part.len());
        let mut started = false;
        for b in int_part.bytes().chain(frac_part.bytes()) {
            if !started {
                if b == b'0' {
                    continue;
                }
                started = true;
            }
            digits.push(b);
        }
        if digits.is_empty() {
            return Ok(Self::ZERO);
        }

        let mut trailing_zeros = 0usize;
        while digits.last() == Some(&b'0') {
            digits.pop();
            trailing_zeros += 1;
        }
        if digits.len() > MAX_MANTISSA_DIGITS {
            return Err(Error::msg(format!(
                "Mood simulation exact rational bit-width exceeded limit ({MAX_RATIONAL_BITS} bits)"
            )));
        }

        let exp10: i128 =
            i128::from(exp_part) - (frac_part.len() as i128) + (trailing_zeros as i128);

        // Pre-check guaranteed denominator/numerator bit-width lower bounds before allocation.
        let Some(&last_digit) = digits.last() else {
            return Ok(Self::ZERO);
        };
        if exp10 >= 0 {
            if exp10 > MAX_POW10_EXP as i128
                || (digits.len() as i128) + exp10 > (MAX_POW10_EXP as i128) + 2
            {
                return Err(Error::msg(format!(
                    "Mood simulation exact rational bit-width exceeded limit ({MAX_RATIONAL_BITS} bits)"
                )));
            }
        } else {
            let neg_exp = (-exp10) as u128;
            let limit = match last_digit {
                b'2' | b'4' | b'6' | b'8' => MAX_POW5_EXP as u128,
                b'5' => (MAX_RATIONAL_BITS - 1) as u128,
                _ => MAX_POW10_EXP as u128,
            };
            if neg_exp > limit {
                return Err(Error::msg(format!(
                    "Mood simulation exact rational bit-width exceeded limit ({MAX_RATIONAL_BITS} bits)"
                )));
            }
        }

        // Parse significant digits into BigUint in base 10^18 chunks.
        let mut mantissa = BigUint::ZERO;
        let mut idx = 0usize;
        while idx < digits.len() {
            let end = (idx + 18).min(digits.len());
            let mut chunk: u64 = 0;
            let mut scale: u64 = 1;
            for &b in &digits[idx..end] {
                chunk = chunk * 10 + u64::from(b - b'0');
                scale *= 10;
            }
            if !mantissa.is_zero() {
                mantissa = mantissa.mul_u64(scale);
            }
            mantissa.add_u64(chunk);
            idx = end;
        }

        let (num, den) = if exp10 >= 0 {
            let k = exp10 as usize;
            let num = if k == 0 {
                mantissa
            } else {
                mantissa.mul(&BigUint::pow_u64(5, k)).shl(k)
            };
            (num, BigUint::one())
        } else {
            let k = (-exp10) as usize;
            // Reduce factors of 2 and 5 directly against 10^k = 2^k * 5^k.
            // Because trailing zeros were stripped, 2 and 5 cannot both divide `mantissa`.
            let t2 = mantissa.trailing_zeros().min(k);
            if t2 > 0 {
                mantissa.shr_assign(t2);
            }
            let p2 = k - t2;
            let mut t5 = 0usize;
            if t2 == 0 {
                while t5 < k {
                    let (q, rem) = mantissa.div_rem_u64(5);
                    if rem != 0 {
                        break;
                    }
                    mantissa = q;
                    t5 += 1;
                }
            }
            let p5 = k - t5;
            if p5 > MAX_POW5_EXP {
                return Err(Error::msg(format!(
                    "Mood simulation exact rational bit-width exceeded limit ({MAX_RATIONAL_BITS} bits)"
                )));
            }
            let den = BigUint::pow_u64(5, p5).shl(p2);
            (mantissa, den)
        };

        let res = Self { sign, num, den };
        if res.num_bit_len() > MAX_RATIONAL_BITS || res.den_bit_len() > MAX_RATIONAL_BITS {
            return Err(Error::msg(format!(
                "Mood simulation exact rational bit-width exceeded limit ({MAX_RATIONAL_BITS} bits)"
            )));
        }
        Ok(res)
    }

    /// Exact decimal conversion from any finite `f64` via its shortest round-trip decimal
    /// representation (`p / 10^k`), avoiding IEEE-754 binary approximation noise such as
    /// `0.20 = 3602879701896397 / 2^54`.
    pub(crate) fn from_decimal_f64(x: f64) -> Result<Self> {
        if !x.is_finite() {
            return Err(Error::msg(format!(
                "Non-finite floating-point value rejected in mood simulation: {x}"
            )));
        }
        if x == 0.0 {
            return Ok(Self::ZERO);
        }
        let text = format!("{x:e}");
        Self::from_decimal_str(&text)
    }

    /// Exact IEEE-754 round-to-nearest, ties-to-even projection to `f64`.
    pub(crate) fn to_f64(&self) -> f64 {
        self.to_f64_with_guard(None)
            .expect("unchecked ExactRational::to_f64 cannot fail")
    }

    pub(crate) fn to_f64_checked(
        &self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<f64> {
        self.to_f64_with_guard(Some((cancel, budget)))
    }

    fn to_f64_with_guard(&self, mut guard: Option<(&CancelToken, &mut SimBudget)>) -> Result<f64> {
        if self.sign == 0 {
            return Ok(0.0);
        }
        let negative = self.sign < 0;
        let bn = self.num.bit_len() as i64;
        let bd = self.den.bit_len() as i64;
        let s = bn - bd;
        let ge = if s >= 0 {
            self.num.cmp(&self.den.shl(s as usize)) != Ordering::Less
        } else {
            self.num.shl((-s) as usize).cmp(&self.den) != Ordering::Less
        };
        let k = if ge { s } else { s - 1 };

        if k < -1075 {
            return Ok(if negative { -0.0 } else { 0.0 });
        }
        if k >= 1024 {
            return Ok(if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            });
        }

        let (mut biased_exp, shift_exp): (u64, i64) = if k >= -1022 {
            ((k + 1023) as u64, 52 - k)
        } else {
            (0u64, 1074)
        };

        let (scaled_num, scaled_den) = if shift_exp >= 0 {
            (self.num.shl(shift_exp as usize), self.den.clone())
        } else {
            (self.num.clone(), self.den.shl((-shift_exp) as usize))
        };

        let (q_big, mut r_big) = match guard.as_mut() {
            Some((cancel, budget)) => scaled_num.div_rem_checked(&scaled_den, cancel, budget)?,
            None => scaled_num.div_rem(&scaled_den),
        };
        let mut q: u64 = q_big.limbs.first().copied().unwrap_or(0);
        r_big.shl1_assign();
        let round_up = match r_big.cmp(&scaled_den) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => (q & 1) == 1,
        };
        if round_up {
            q += 1;
        }

        if biased_exp == 0 {
            if q == (1u64 << 52) {
                biased_exp = 1;
                q = 0;
            }
        } else {
            if q == (1u64 << 53) {
                q = 1u64 << 52;
                biased_exp += 1;
            }
            if biased_exp >= 2047 {
                return Ok(if negative {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                });
            }
        }

        let frac = q & ((1u64 << 52) - 1);
        let sign_bit = if negative { 1u64 << 63 } else { 0 };
        Ok(f64::from_bits(sign_bit | (biased_exp << 52) | frac))
    }

    #[inline]
    pub(crate) fn is_zero(&self) -> bool {
        self.sign == 0
    }

    #[inline]
    pub(crate) fn signum(&self) -> i8 {
        self.sign
    }

    #[inline]
    pub(crate) fn neg(&self) -> Self {
        if self.sign == 0 {
            Self::ZERO
        } else {
            Self {
                sign: -self.sign,
                num: self.num.clone(),
                den: self.den.clone(),
            }
        }
    }

    pub(crate) fn add_checked(
        &self,
        other: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        self.add_with_guard(other, Some((cancel, budget)))
    }

    fn add_with_guard(
        &self,
        other: &Self,
        mut guard: Option<(&CancelToken, &mut SimBudget)>,
    ) -> Result<Self> {
        if self.sign == 0 {
            if let Some((_, budget)) = guard.as_mut() {
                budget.check_rational(other)?;
            }
            return Ok(other.clone());
        }
        if other.sign == 0 {
            if let Some((_, budget)) = guard.as_mut() {
                budget.check_rational(self)?;
            }
            return Ok(self.clone());
        }
        if self.den == other.den {
            let (sign, num) = if self.sign == other.sign {
                (self.sign, self.num.add(&other.num))
            } else {
                match self.num.cmp(&other.num) {
                    Ordering::Equal => return Ok(Self::ZERO),
                    Ordering::Greater => (self.sign, self.num.sub(&other.num)),
                    Ordering::Less => (other.sign, other.num.sub(&self.num)),
                }
            };
            return match guard {
                Some((cancel, budget)) => {
                    budget.consume(1 + self.den.limbs.len() as u64)?;
                    Self::from_parts_checked(sign, num, self.den.clone(), cancel, budget)
                }
                None => Ok(Self::from_parts(sign, num, self.den.clone())),
            };
        }

        let g = match guard.as_mut() {
            Some((cancel, budget)) => {
                BigUint::gcd_checked(self.den.clone(), other.den.clone(), cancel, budget)?
            }
            None => BigUint::gcd(self.den.clone(), other.den.clone()),
        };
        let (b1, d1) = if g.is_one() {
            (self.den.clone(), other.den.clone())
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => (
                    self.den.div_rem_checked(&g, cancel, budget)?.0,
                    other.den.div_rem_checked(&g, cancel, budget)?.0,
                ),
                None => (self.den.div_rem(&g).0, other.den.div_rem(&g).0),
            }
        };
        if let Some((_, budget)) = guard.as_mut() {
            let cost = 1
                + (self.num.limbs.len() * d1.limbs.len()) as u64
                + (other.num.limbs.len() * b1.limbs.len()) as u64
                + (b1.limbs.len() * other.den.limbs.len()) as u64;
            budget.consume(cost)?;
        }
        let lhs = self.num.mul(&d1);
        let rhs = other.num.mul(&b1);
        let (sign, mut num) = if self.sign == other.sign {
            (self.sign, lhs.add(&rhs))
        } else {
            match lhs.cmp(&rhs) {
                Ordering::Equal => return Ok(Self::ZERO),
                Ordering::Greater => (self.sign, lhs.sub(&rhs)),
                Ordering::Less => (other.sign, rhs.sub(&lhs)),
            }
        };
        let mut den = b1.mul(&other.den);
        if !g.is_one() {
            let g2 = match guard.as_mut() {
                Some((cancel, budget)) => BigUint::gcd_checked(num.clone(), g, cancel, budget)?,
                None => BigUint::gcd(num.clone(), g),
            };
            if !g2.is_one() {
                match guard.as_mut() {
                    Some((cancel, budget)) => {
                        num = num.div_rem_checked(&g2, cancel, budget)?.0;
                        den = den.div_rem_checked(&g2, cancel, budget)?.0;
                    }
                    None => {
                        num = num.div_rem(&g2).0;
                        den = den.div_rem(&g2).0;
                    }
                }
            }
        }
        let res = Self { sign, num, den };
        if let Some((_, budget)) = guard {
            budget.check_rational(&res)?;
        }
        Ok(res)
    }

    #[inline]
    pub(crate) fn sub_checked(
        &self,
        other: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        if other.sign == 0 {
            budget.check_rational(self)?;
            return Ok(self.clone());
        }
        if self.sign == 0 {
            let neg = other.neg();
            budget.check_rational(&neg)?;
            return Ok(neg);
        }
        let neg_other = Self {
            sign: -other.sign,
            num: other.num.clone(),
            den: other.den.clone(),
        };
        self.add_checked(&neg_other, cancel, budget)
    }

    pub(crate) fn mul_checked(
        &self,
        other: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        self.mul_with_guard(other, Some((cancel, budget)))
    }

    fn mul_with_guard(
        &self,
        other: &Self,
        mut guard: Option<(&CancelToken, &mut SimBudget)>,
    ) -> Result<Self> {
        if self.sign == 0 || other.sign == 0 {
            return Ok(Self::ZERO);
        }
        let sign = self.sign * other.sign;
        let g1 = if other.den.is_one() {
            BigUint::one()
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => {
                    BigUint::gcd_checked(self.num.clone(), other.den.clone(), cancel, budget)?
                }
                None => BigUint::gcd(self.num.clone(), other.den.clone()),
            }
        };
        let g2 = if self.den.is_one() {
            BigUint::one()
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => {
                    BigUint::gcd_checked(other.num.clone(), self.den.clone(), cancel, budget)?
                }
                None => BigUint::gcd(other.num.clone(), self.den.clone()),
            }
        };
        let a = if g1.is_one() {
            self.num.clone()
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => self.num.div_rem_checked(&g1, cancel, budget)?.0,
                None => self.num.div_rem(&g1).0,
            }
        };
        let d = if g1.is_one() {
            other.den.clone()
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => other.den.div_rem_checked(&g1, cancel, budget)?.0,
                None => other.den.div_rem(&g1).0,
            }
        };
        let c = if g2.is_one() {
            other.num.clone()
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => other.num.div_rem_checked(&g2, cancel, budget)?.0,
                None => other.num.div_rem(&g2).0,
            }
        };
        let b = if g2.is_one() {
            self.den.clone()
        } else {
            match guard.as_mut() {
                Some((cancel, budget)) => self.den.div_rem_checked(&g2, cancel, budget)?.0,
                None => self.den.div_rem(&g2).0,
            }
        };
        if let Some((_, budget)) = guard.as_mut() {
            let cost =
                1 + (a.limbs.len() * c.limbs.len()) as u64 + (b.limbs.len() * d.limbs.len()) as u64;
            budget.consume(cost)?;
        }
        let res = Self {
            sign,
            num: a.mul(&c),
            den: b.mul(&d),
        };
        if let Some((_, budget)) = guard {
            budget.check_rational(&res)?;
        }
        Ok(res)
    }

    pub(crate) fn div_checked(
        &self,
        other: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        if other.sign == 0 {
            return Err(Error::msg("Division by zero in ExactRational::div"));
        }
        if self.sign == 0 {
            return Ok(Self::ZERO);
        }
        let inv = Self {
            sign: other.sign,
            num: other.den.clone(),
            den: other.num.clone(),
        };
        self.mul_checked(&inv, cancel, budget)
    }

    pub(crate) fn floor_div_checked(
        &self,
        divisor: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Self> {
        let q = self.div_checked(divisor, cancel, budget)?;
        if q.sign == 0 || q.den.is_one() {
            return Ok(q);
        }
        let (int_part, rem) = q.num.div_rem_checked(&q.den, cancel, budget)?;
        if q.sign > 0 {
            if int_part.is_zero() {
                Ok(Self::ZERO)
            } else {
                let res = Self {
                    sign: 1,
                    num: int_part,
                    den: BigUint::one(),
                };
                budget.check_rational(&res)?;
                Ok(res)
            }
        } else {
            let mag = if rem.is_zero() {
                int_part
            } else {
                int_part.add(&BigUint::one())
            };
            let res = Self {
                sign: -1,
                num: mag,
                den: BigUint::one(),
            };
            budget.check_rational(&res)?;
            Ok(res)
        }
    }

    pub(crate) fn cmp_checked(
        &self,
        other: &Self,
        cancel: &CancelToken,
        budget: &mut SimBudget,
    ) -> Result<Ordering> {
        let sign_ord = self.sign.cmp(&other.sign);
        if sign_ord != Ordering::Equal || self.sign == 0 {
            return Ok(sign_ord);
        }
        let mag_ord = if self.den == other.den {
            self.num.cmp(&other.num)
        } else {
            let b1 = self.num.bit_len() + other.den.bit_len();
            let b2 = other.num.bit_len() + self.den.bit_len();
            if b1 + 1 < b2 {
                Ordering::Less
            } else if b2 + 1 < b1 {
                Ordering::Greater
            } else {
                if self.num.limbs.len().max(other.den.limbs.len()) >= 64 {
                    cancel.check()?;
                }
                let cost = 1
                    + (self.num.limbs.len() * other.den.limbs.len()) as u64
                    + (other.num.limbs.len() * self.den.limbs.len()) as u64;
                budget.consume(cost)?;
                self.num.mul(&other.den).cmp(&other.num.mul(&self.den))
            }
        };
        Ok(if self.sign > 0 {
            mag_ord
        } else {
            mag_ord.reverse()
        })
    }

    #[inline]
    pub(crate) fn cmp_u64(&self, rhs: u64) -> Ordering {
        if self.sign < 0 {
            return Ordering::Less;
        }
        if self.sign == 0 {
            return if rhs == 0 {
                Ordering::Equal
            } else {
                Ordering::Less
            };
        }
        if rhs == 0 {
            return Ordering::Greater;
        }
        self.num.cmp(&self.den.mul_u64(rhs))
    }
}

impl Ord for ExactRational {
    fn cmp(&self, other: &Self) -> Ordering {
        let sign_ord = self.sign.cmp(&other.sign);
        if sign_ord != Ordering::Equal || self.sign == 0 {
            return sign_ord;
        }
        let mag_ord = if self.den == other.den {
            self.num.cmp(&other.num)
        } else {
            let b1 = self.num.bit_len() + other.den.bit_len();
            let b2 = other.num.bit_len() + self.den.bit_len();
            if b1 + 1 < b2 {
                Ordering::Less
            } else if b2 + 1 < b1 {
                Ordering::Greater
            } else {
                self.num.mul(&other.den).cmp(&other.num.mul(&self.den))
            }
        };
        if self.sign > 0 {
            mag_ord
        } else {
            mag_ord.reverse()
        }
    }
}

impl PartialOrd for ExactRational {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
