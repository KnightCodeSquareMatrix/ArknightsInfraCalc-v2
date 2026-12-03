//! Adaptive exact floating-point expansion arithmetic (Shewchuk 1997) for lossless time and
//! operator mood residual tracking.

use std::cmp::Ordering;

#[inline]
pub(crate) fn f64_next_up(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(1);
    }
    let bits = x.to_bits();
    let next = if x > 0.0 { bits + 1 } else { bits - 1 };
    f64::from_bits(next)
}

#[inline]
pub(crate) fn f64_next_down(x: f64) -> f64 {
    if x.is_nan() || x == f64::NEG_INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(0x8000_0000_0000_0001);
    }
    let bits = x.to_bits();
    let next = if x > 0.0 { bits - 1 } else { bits + 1 };
    f64::from_bits(next)
}

/// Knuth's error-free floating-point sum: `s + e == a + b` exactly.
#[inline]
pub(crate) fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let b_virt = s - a;
    let a_virt = s - b_virt;
    let b_err = b - b_virt;
    let a_err = a - a_virt;
    (s, a_err + b_err)
}

/// Error-free floating-point product via IEEE-754 FMA: `p + e == a * b` exactly.
#[inline]
pub(crate) fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    let e = a.mul_add(b, -p);
    (p, e)
}

/// Non-overlapping floating-point expansion ordered by increasing magnitude.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ExpansionAccumulator {
    limbs: Vec<f64>,
}

impl ExpansionAccumulator {
    pub(crate) const ZERO: Self = Self { limbs: Vec::new() };

    #[inline]
    pub(crate) fn from_f64(x: f64) -> Self {
        if x == 0.0 {
            Self::ZERO
        } else {
            debug_assert!(x.is_finite());
            Self { limbs: vec![x] }
        }
    }

    pub(crate) fn compress(&mut self) {
        let m = self.limbs.len();
        if m <= 1 {
            if m == 1 && self.limbs[0] == 0.0 {
                self.limbs.clear();
            }
            return;
        }
        let mut stack_buf = [0.0f64; 16];
        let mut heap_buf: Vec<f64>;
        let b: &mut [f64] = if m <= stack_buf.len() {
            &mut stack_buf[..m]
        } else {
            heap_buf = vec![0.0f64; m];
            &mut heap_buf[..m]
        };

        let mut q = self.limbs[m - 1];
        let mut bottom = m - 1;
        for i in (0..m - 1).rev() {
            let (q_new, h) = two_sum(q, self.limbs[i]);
            if h != 0.0 {
                b[bottom] = q_new;
                bottom -= 1;
                q = h;
            } else {
                q = q_new;
            }
        }
        b[bottom] = q;

        let mut top = 0usize;
        q = b[bottom];
        for &bi in &b[(bottom + 1)..m] {
            let (q_new, h) = two_sum(bi, q);
            if h != 0.0 {
                self.limbs[top] = h;
                top += 1;
            }
            q = q_new;
        }
        if q != 0.0 {
            self.limbs[top] = q;
            top += 1;
        }
        self.limbs.truncate(top);
    }

    /// Shewchuk `Grow-Expansion`: adds `b` with zero rounding error and maintains non-overlapping
    /// strongly-compressed limbs.
    pub(crate) fn add_assign_f64(&mut self, b: f64) {
        if b == 0.0 {
            return;
        }
        debug_assert!(b.is_finite());
        if self.limbs.is_empty() {
            self.limbs.push(b);
            return;
        }
        let mut q = b;
        let mut write = 0usize;
        for i in 0..self.limbs.len() {
            let (q_new, h) = two_sum(q, self.limbs[i]);
            q = q_new;
            if h != 0.0 {
                self.limbs[write] = h;
                write += 1;
            }
        }
        self.limbs.truncate(write);
        if q != 0.0 {
            self.limbs.push(q);
        }
        if self.limbs.len() >= 2 {
            self.compress();
        }
    }

    #[inline]
    pub(crate) fn add_f64(&self, b: f64) -> Self {
        let mut out = self.clone();
        out.add_assign_f64(b);
        out
    }

    #[inline]
    pub(crate) fn sub_f64(&self, b: f64) -> Self {
        self.add_f64(-b)
    }

    pub(crate) fn add(&self, other: &Self) -> Self {
        if other.limbs.is_empty() {
            return self.clone();
        }
        if self.limbs.is_empty() {
            return other.clone();
        }
        let (base, addends) = if self.limbs.len() >= other.limbs.len() {
            (self, other)
        } else {
            (other, self)
        };
        let mut out = base.clone();
        for &x in &addends.limbs {
            out.add_assign_f64(x);
        }
        out
    }

    pub(crate) fn sub(&self, other: &Self) -> Self {
        let mut out = self.clone();
        for &x in &other.limbs {
            out.add_assign_f64(-x);
        }
        out
    }

    pub(crate) fn mul_f64(&self, k: f64) -> Self {
        if k == 0.0 || self.limbs.is_empty() {
            return Self::ZERO;
        }
        debug_assert!(k.is_finite());
        let mut out = Self::ZERO;
        for &x in &self.limbs {
            let (p, e) = two_prod(x, k);
            out.add_assign_f64(p);
            out.add_assign_f64(e);
        }
        out
    }

    #[inline]
    pub(crate) fn signum(&self) -> i8 {
        match self.limbs.last() {
            None => 0,
            Some(&top) if top > 0.0 => 1,
            Some(_) => -1,
        }
    }

    pub(crate) fn abs(&self) -> Self {
        if self.signum() < 0 {
            let mut out = self.clone();
            for limb in &mut out.limbs {
                *limb = -*limb;
            }
            out
        } else {
            self.clone()
        }
    }

    #[inline]
    pub(crate) fn cmp(&self, other: &Self) -> Ordering {
        match self.sub(other).signum() {
            1 => Ordering::Greater,
            -1 => Ordering::Less,
            _ => Ordering::Equal,
        }
    }

    #[inline]
    pub(crate) fn cmp_f64(&self, x: f64) -> Ordering {
        match self.sub_f64(x).signum() {
            1 => Ordering::Greater,
            -1 => Ordering::Less,
            _ => Ordering::Equal,
        }
    }

    /// Correctly rounded nearest-even `f64` of the exact expansion sum.
    pub(crate) fn to_f64(&self) -> f64 {
        let m = self.limbs.len();
        if m == 0 {
            return 0.0;
        }
        if m == 1 {
            return self.limbs[0];
        }
        let hi = self.limbs[m - 1];
        let mid = self.limbs[m - 2];
        let (s, r) = two_sum(hi, mid);
        if m == 2 || r == 0.0 {
            return s;
        }
        let tail_sign = self.limbs[m - 3];
        let half_step = if r > 0.0 {
            0.5 * (f64_next_up(s) - s)
        } else {
            0.5 * (f64_next_down(s) - s)
        };
        if r == half_step && ((r > 0.0 && tail_sign > 0.0) || (r < 0.0 && tail_sign < 0.0)) {
            if r > 0.0 {
                f64_next_up(s)
            } else {
                f64_next_down(s)
            }
        } else {
            s
        }
    }

    /// Greatest representable `f64` value `<= self` (for `self > 0`, returns `0.0` otherwise).
    pub(crate) fn floor_f64(&self) -> f64 {
        if self.signum() <= 0 {
            return 0.0;
        }
        let s = self.to_f64();
        if self.cmp_f64(s) == Ordering::Less {
            f64_next_down(s)
        } else {
            s
        }
    }
}

/// Exact comparison of `|num_a| / |den_a|` vs `|num_b| / |den_b|` (`den_a != 0, den_b != 0`) via
/// cross-multiplication without division rounding.
#[inline]
pub(crate) fn cmp_ratio(
    num_a: &ExpansionAccumulator,
    den_a: f64,
    num_b: &ExpansionAccumulator,
    den_b: f64,
) -> Ordering {
    let lhs = num_a.abs().mul_f64(den_b.abs());
    let rhs = num_b.abs().mul_f64(den_a.abs());
    lhs.cmp(&rhs)
}

/// Greatest representable `f64` `q` such that `q * den <= num` (assuming `num > 0`, `den > 0`).
pub(crate) fn floor_div_f64(num: &ExpansionAccumulator, den: f64) -> f64 {
    let mut q = num.to_f64() / den;
    if !q.is_finite() || q <= 0.0 {
        return 0.0;
    }
    for _ in 0..4 {
        let (p, e) = two_prod(q, den);
        let mut diff = num.clone();
        diff.add_assign_f64(-p);
        diff.add_assign_f64(-e);
        if diff.signum() >= 0 {
            return q;
        }
        q = f64_next_down(q);
        if q <= 0.0 {
            return 0.0;
        }
    }
    q
}
