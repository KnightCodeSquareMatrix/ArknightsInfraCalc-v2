//! Exact arbitrary-precision rational arithmetic (`ExactRational` backed by `BigUint`) for
//! lossless time, rate, threshold, and operator mood tracking across the full IEEE-754 finite range.

use std::cmp::Ordering;

use crate::error::{Error, Result};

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
        assert!(!divisor.is_zero(), "division by zero in BigUint::div_rem");
        match self.cmp(divisor) {
            Ordering::Less => return (Self::ZERO, self.clone()),
            Ordering::Equal => return (Self::one(), Self::ZERO),
            Ordering::Greater => {}
        }
        if divisor.limbs.len() == 1 {
            let d = u128::from(divisor.limbs[0]);
            if d == 1 {
                return (self.clone(), Self::ZERO);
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
            return (quot, rem_big);
        }

        let shift = self.bit_len() - divisor.bit_len();
        let mut rem = self.shr(shift + 1);
        let mut q = vec![0u64; (shift / 64) + 1];
        for bit in (0..=shift).rev() {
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
        let mut quot = Self { limbs: q };
        quot.trim();
        (quot, rem)
    }

    /// Stein's binary GCD.
    pub(crate) fn gcd(mut a: Self, mut b: Self) -> Self {
        if a.is_zero() {
            return b;
        }
        if b.is_zero() {
            return a;
        }
        let tz_a = a.trailing_zeros();
        let tz_b = b.trailing_zeros();
        let common_shift = tz_a.min(tz_b);
        a.shr_assign(tz_a);
        b.shr_assign(tz_b);
        loop {
            match a.cmp(&b) {
                Ordering::Equal => break,
                Ordering::Less => std::mem::swap(&mut a, &mut b),
                Ordering::Greater => {}
            }
            a.sub_assign(&b);
            let tz = a.trailing_zeros();
            a.shr_assign(tz);
        }
        a.shl(common_shift)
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

    /// Exact conversion from any finite IEEE-754 `f64` (including subnormals `2^-1074` and `2^1023`).
    pub(crate) fn from_f64(x: f64) -> Result<Self> {
        if !x.is_finite() {
            return Err(Error::msg(format!(
                "Non-finite floating-point value rejected in mood simulation: {x}"
            )));
        }
        if x == 0.0 {
            return Ok(Self::ZERO);
        }
        let bits = x.to_bits();
        let sign = if (bits >> 63) != 0 { -1i8 } else { 1i8 };
        let exp_bits = ((bits >> 52) & 0x7ff) as i32;
        let frac_bits = bits & ((1u64 << 52) - 1);
        let (mantissa, exp2) = if exp_bits == 0 {
            (frac_bits, -1074i32)
        } else {
            ((1u64 << 52) | frac_bits, exp_bits - 1023 - 52)
        };
        let tz = mantissa.trailing_zeros() as i32;
        let odd_m = mantissa >> tz;
        let e = exp2 + tz;
        if e >= 0 {
            Ok(Self {
                sign,
                num: BigUint::from_u64(odd_m).shl(e as usize),
                den: BigUint::one(),
            })
        } else {
            Ok(Self {
                sign,
                num: BigUint::from_u64(odd_m),
                den: BigUint::one().shl((-e) as usize),
            })
        }
    }

    /// Exact IEEE-754 round-to-nearest, ties-to-even projection to `f64`.
    pub(crate) fn to_f64(&self) -> f64 {
        if self.sign == 0 {
            return 0.0;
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
            return if negative { -0.0 } else { 0.0 };
        }
        if k >= 1024 {
            return if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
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

        let (q_big, mut r_big) = scaled_num.div_rem(&scaled_den);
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
                return if negative {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                };
            }
        }

        let frac = q & ((1u64 << 52) - 1);
        let sign_bit = if negative { 1u64 << 63 } else { 0 };
        f64::from_bits(sign_bit | (biased_exp << 52) | frac)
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

    pub(crate) fn add(&self, other: &Self) -> Self {
        if self.sign == 0 {
            return other.clone();
        }
        if other.sign == 0 {
            return self.clone();
        }
        if self.den == other.den {
            let (sign, num) = if self.sign == other.sign {
                (self.sign, self.num.add(&other.num))
            } else {
                match self.num.cmp(&other.num) {
                    Ordering::Equal => return Self::ZERO,
                    Ordering::Greater => (self.sign, self.num.sub(&other.num)),
                    Ordering::Less => (other.sign, other.num.sub(&self.num)),
                }
            };
            return Self::from_parts(sign, num, self.den.clone());
        }

        let g = BigUint::gcd(self.den.clone(), other.den.clone());
        let (b1, d1) = if g.is_one() {
            (self.den.clone(), other.den.clone())
        } else {
            (self.den.div_rem(&g).0, other.den.div_rem(&g).0)
        };
        let lhs = self.num.mul(&d1);
        let rhs = other.num.mul(&b1);
        let (sign, mut num) = if self.sign == other.sign {
            (self.sign, lhs.add(&rhs))
        } else {
            match lhs.cmp(&rhs) {
                Ordering::Equal => return Self::ZERO,
                Ordering::Greater => (self.sign, lhs.sub(&rhs)),
                Ordering::Less => (other.sign, rhs.sub(&lhs)),
            }
        };
        let mut den = b1.mul(&other.den);
        if !g.is_one() {
            let g2 = BigUint::gcd(num.clone(), g);
            if !g2.is_one() {
                num = num.div_rem(&g2).0;
                den = den.div_rem(&g2).0;
            }
        }
        Self { sign, num, den }
    }

    #[inline]
    pub(crate) fn sub(&self, other: &Self) -> Self {
        if other.sign == 0 {
            return self.clone();
        }
        if self.sign == 0 {
            return other.neg();
        }
        let neg_other = Self {
            sign: -other.sign,
            num: other.num.clone(),
            den: other.den.clone(),
        };
        self.add(&neg_other)
    }

    pub(crate) fn mul(&self, other: &Self) -> Self {
        if self.sign == 0 || other.sign == 0 {
            return Self::ZERO;
        }
        let sign = self.sign * other.sign;
        let g1 = if other.den.is_one() {
            BigUint::one()
        } else {
            BigUint::gcd(self.num.clone(), other.den.clone())
        };
        let g2 = if self.den.is_one() {
            BigUint::one()
        } else {
            BigUint::gcd(other.num.clone(), self.den.clone())
        };
        let a = if g1.is_one() {
            self.num.clone()
        } else {
            self.num.div_rem(&g1).0
        };
        let d = if g1.is_one() {
            other.den.clone()
        } else {
            other.den.div_rem(&g1).0
        };
        let c = if g2.is_one() {
            other.num.clone()
        } else {
            other.num.div_rem(&g2).0
        };
        let b = if g2.is_one() {
            self.den.clone()
        } else {
            self.den.div_rem(&g2).0
        };
        Self {
            sign,
            num: a.mul(&c),
            den: b.mul(&d),
        }
    }

    pub(crate) fn div(&self, other: &Self) -> Result<Self> {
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
        Ok(self.mul(&inv))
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
