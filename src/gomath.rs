//! Go's own algorithms for the transcendental `math` functions, from Go 1.27's
//! `src/math`, so a result has the same last bit `go` prints.
//!
//! Go's arm64 compiler fuses `x*y + z` into one rounding wherever a product is
//! added or subtracted (`useFMA` in `cmd/compile`, `ARM64.rules`); its amd64
//! compiler does not. [`F`] and [`P`] reproduce that: multiplying two values
//! gives a [`P`], a product not rounded yet, which an addition or subtraction
//! fuses on arm64 and every other use rounds. The expressions below are then
//! Go's own, operator for operator.
//!
//! Three functions are assembly rather than Go on the architectures go-rs
//! targets: `Exp` on both, `Log` on amd64 and `Exp2` on arm64.

// The constants are Go's text, digit for digit.
#![allow(clippy::excessive_precision, clippy::approx_constant)]

use std::f64::consts::{FRAC_1_SQRT_2, FRAC_2_PI, FRAC_PI_2, FRAC_PI_4, LN_2, LOG10_E, LOG2_E, PI};
use std::ops::{Add, Div, Mul, Neg, Sub};

/// Whether Go's compiler fuses on this architecture.
const FUSES: bool = cfg!(target_arch = "aarch64");

/// A rounded value.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
struct F(f64);

/// The product of two values, not rounded yet.
#[derive(Clone, Copy)]
struct P(f64, f64);

/// What an operand is once rounded, and as the product it may still be.
trait Operand: Copy {
    fn value(self) -> f64;
    fn product(self) -> Option<P> {
        None
    }
}

impl Operand for f64 {
    fn value(self) -> f64 {
        self
    }
}

impl Operand for F {
    fn value(self) -> f64 {
        self.0
    }
}

impl Operand for P {
    fn value(self) -> f64 {
        self.0 * self.1
    }
    fn product(self) -> Option<P> {
        FUSES.then_some(self)
    }
}

/// `a + b`. Of two products the left one is fused and the right one rounded.
/// Which one the compiler takes depends on its value numbering; where it takes
/// the right one, the left is written rounded.
fn add(a: impl Operand, b: impl Operand) -> F {
    F(match (a.product(), b.product()) {
        (Some(P(x, y)), _) => x.mul_add(y, b.value()),
        (None, Some(P(x, y))) => x.mul_add(y, a.value()),
        (None, None) => a.value() + b.value(),
    })
}

/// `a - b`, where it is the right one.
fn sub(a: impl Operand, b: impl Operand) -> F {
    F(match (a.product(), b.product()) {
        (_, Some(P(x, y))) => (-x).mul_add(y, a.value()),
        (Some(P(x, y)), None) => x.mul_add(y, -b.value()),
        (None, None) => a.value() - b.value(),
    })
}

macro_rules! operators {
    ($($a:ty, $b:ty;)*) => { $(
        impl Add<$b> for $a {
            type Output = F;
            fn add(self, b: $b) -> F {
                add(self, b)
            }
        }
        impl Sub<$b> for $a {
            type Output = F;
            fn sub(self, b: $b) -> F {
                sub(self, b)
            }
        }
        impl Mul<$b> for $a {
            type Output = P;
            fn mul(self, b: $b) -> P {
                P(self.value(), b.value())
            }
        }
        impl Div<$b> for $a {
            type Output = F;
            fn div(self, b: $b) -> F {
                F(self.value() / b.value())
            }
        }
    )* };
}
operators! { F, F; F, P; P, F; P, P; F, f64; f64, F; P, f64; f64, P; }

impl Neg for F {
    type Output = F;
    fn neg(self) -> F {
        F(-self.0)
    }
}

impl From<P> for F {
    fn from(p: P) -> F {
        F(p.value())
    }
}

fn sqrt(x: F) -> F {
    F(x.0.sqrt())
}

// ── sin.go, tan.go, trig_reduce.go ─────────────────────────────────────────

const SIN: [f64; 6] = [
    1.58962301576546568060e-10,
    -2.50507477628578072866e-8,
    2.75573136213857245213e-6,
    -1.98412698295895385996e-4,
    8.33333333332211858878e-3,
    -1.66666666666666307295e-1,
];

const COS: [f64; 6] = [
    -1.13585365213876817300e-11,
    2.08757008419747316778e-9,
    -2.75573141792967388112e-7,
    2.48015872888517045348e-5,
    -1.38888888888730564116e-3,
    4.16666666666665929218e-2,
];

const TAN_P: [f64; 3] = [
    -1.30936939181383777646e4,
    1.15351664838587416140e6,
    -1.79565251976484877988e7,
];

const TAN_Q: [f64; 5] = [
    1.0,
    1.36812963470692954678e4,
    -1.32089234440210967447e6,
    2.50083801823357915839e7,
    -5.38695755929454629881e7,
];

/// The binary digits of 4/pi.
const M_PI4: [u64; 20] = [
    0x0000000000000001,
    0x45f306dc9c882a53,
    0xf84eafa3ea69bb81,
    0xb6c52b3278872083,
    0xfca2c757bd778ac3,
    0x6e48dc74849ba5c0,
    0x0c925dd413a32439,
    0xfc3bd63962534e7d,
    0xd1046bea5d768909,
    0xd338e04d68befc82,
    0x7323ac7306a673e9,
    0x3908bf177bf25076,
    0x3ff12fffbc0b301f,
    0xde5e2316b414da3e,
    0xda6cfd9e4f96136e,
    0x9e8c7ecd3cbfd45a,
    0xea4f758fd7cbe2f6,
    0x7a0e73ef14a525d4,
    0xd7f6bf623f1aba10,
    0xac06608df8f6d757,
];

const MASK: u64 = 0x7ff;
const SHIFT: u64 = 52;
const BIAS: i64 = 1023;
const FRAC_MASK: u64 = (1 << SHIFT) - 1;

/// Payne-Hanek range reduction into `[0, Pi/4]` for `x >= 2**29`: the octant
/// modulo 8 and the remainder.
fn trig_reduce(x: f64) -> (u64, F) {
    let bits = x.to_bits();
    let exp = ((bits >> SHIFT & MASK) as i64) - BIAS - SHIFT as i64;
    let ix = bits & FRAC_MASK | 1 << SHIFT;
    let digit = ((exp + 61) as u64 / 64) as usize;
    let bitshift = (exp + 61) as u64 % 64;
    // Go shifts a word by 64 to 0.
    let window = |i: usize| {
        (M_PI4[i] << bitshift) | M_PI4[i + 1].checked_shr(64 - bitshift as u32).unwrap_or(0)
    };
    let mul = |a: u64| {
        let p = u128::from(a) * u128::from(ix);
        ((p >> 64) as u64, p as u64)
    };
    let (z2hi, _) = mul(window(digit + 2));
    let (z1hi, z1lo) = mul(window(digit + 1));
    let z0lo = window(digit).wrapping_mul(ix);
    let (lo, carry) = z1lo.overflowing_add(z2hi);
    let hi = z0lo.wrapping_add(z1hi).wrapping_add(u64::from(carry));
    let mut j = hi >> 61;
    let mut hi = hi << 3 | lo >> 61;
    let lz = u64::from(hi.leading_zeros());
    let e = BIAS as u64 - (lz + 1);
    hi = hi.checked_shl(lz as u32 + 1).unwrap_or(0) | (lo >> (64 - (lz + 1)));
    hi >>= 64 - SHIFT;
    hi |= e << SHIFT;
    let mut z = f64::from_bits(hi);
    if j & 1 == 1 {
        j = (j + 1) & 7;
        z -= 1.0;
    }
    (j, F(z * FRAC_PI_4))
}

/// The octant of `x >= 0`, even, and `x` less that many quarters of pi. The
/// octant is not taken modulo 8.
fn octant(x: f64) -> (u64, F) {
    const PI4A: f64 = 7.85398125648498535156e-1;
    const PI4B: f64 = 3.77489470793079817668e-8;
    const PI4C: f64 = 2.69515142907905952645e-15;
    const REDUCE_THRESHOLD: f64 = (1 << 29) as f64;
    if x >= REDUCE_THRESHOLD {
        return trig_reduce(x);
    }
    let mut j = (x * (2.0 * FRAC_2_PI)) as u64;
    j += j & 1;
    let y = F(j as f64);
    (j, ((x - y * PI4A) - y * PI4B) - y * PI4C)
}

fn cos_poly(z: F) -> F {
    let zz = z * z;
    1.0 - 0.5 * zz
        + zz * zz
            * ((((((COS[0] * zz) + COS[1]) * zz + COS[2]) * zz + COS[3]) * zz + COS[4]) * zz
                + COS[5])
}

fn sin_poly(z: F) -> F {
    let zz = z * z;
    z + z
        * zz
        * ((((((SIN[0] * zz) + SIN[1]) * zz + SIN[2]) * zz + SIN[3]) * zz + SIN[4]) * zz + SIN[5])
}

fn negate_if(sign: bool, y: F) -> f64 {
    if sign {
        -y.0
    } else {
        y.0
    }
}

pub fn cos(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        return f64::NAN;
    }
    let (j, z) = octant(x.abs());
    let mut j = j & 7;
    let mut sign = false;
    if j > 3 {
        j -= 4;
        sign = !sign;
    }
    if j > 1 {
        sign = !sign;
    }
    let y = match j {
        1 | 2 => sin_poly(z),
        _ => cos_poly(z),
    };
    negate_if(sign, y)
}

pub fn sin(x: f64) -> f64 {
    if x == 0.0 || x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return f64::NAN;
    }
    let mut sign = x < 0.0;
    let (j, z) = octant(x.abs());
    let mut j = j & 7;
    if j > 3 {
        sign = !sign;
        j -= 4;
    }
    let y = match j {
        1 | 2 => cos_poly(z),
        _ => sin_poly(z),
    };
    negate_if(sign, y)
}

pub fn tan(x: f64) -> f64 {
    if x == 0.0 || x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return f64::NAN;
    }
    let (j, z) = octant(x.abs());
    let zz = z * z;
    let mut y = z;
    if zz.value() > 1e-14 {
        y = z + z
            * (zz * (((TAN_P[0] * zz) + TAN_P[1]) * zz + TAN_P[2])
                / ((((zz + TAN_Q[1]) * zz + TAN_Q[2]) * zz + TAN_Q[3]) * zz + TAN_Q[4]));
    }
    if j & 2 == 2 {
        y = -1.0 / y;
    }
    negate_if(x < 0.0, y)
}

// ── atan.go, asin.go, atan2.go ─────────────────────────────────────────────

fn xatan(x: F) -> F {
    const P0: f64 = -8.750608600031904122785e-01;
    const P1: f64 = -1.615753718733365076637e+01;
    const P2: f64 = -7.500855792314704667340e+01;
    const P3: f64 = -1.228866684490136173410e+02;
    const P4: f64 = -6.485021904942025371773e+01;
    const Q0: f64 = 2.485846490142306297962e+01;
    const Q1: f64 = 1.650270098316988542046e+02;
    const Q2: f64 = 4.328810604912902668951e+02;
    const Q3: f64 = 4.853903996359136964868e+02;
    const Q4: f64 = 1.945506571482613964425e+02;
    let z = x * x;
    let z = z * ((((P0 * z + P1) * z + P2) * z + P3) * z + P4)
        / (((((z + Q0) * z + Q1) * z + Q2) * z + Q3) * z + Q4);
    x * z + x
}

/// The arctangent of `x > 0`.
fn satan(x: F) -> F {
    const MORE_BITS: f64 = 6.123233995736765886130e-17;
    const TAN_3_PI_8: f64 = 2.41421356237309504880;
    if x.0 <= 0.66 {
        return xatan(x);
    }
    if x.0 > TAN_3_PI_8 {
        return FRAC_PI_2 - xatan(1.0 / x) + MORE_BITS;
    }
    FRAC_PI_4 + xatan((x - 1.0) / (x + 1.0)) + 0.5 * MORE_BITS
}

pub fn atan(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    if x > 0.0 {
        satan(F(x)).0
    } else {
        -satan(F(-x)).0
    }
}

pub fn asin(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    let sign = x < 0.0;
    let x = F(if sign { -x } else { x });
    if x.0 > 1.0 {
        return f64::NAN;
    }
    let temp = sqrt(1.0 - x * x);
    let temp = if x.0 > 0.7 {
        FRAC_PI_2 - satan(temp / x)
    } else {
        satan(x / temp)
    };
    negate_if(sign, temp)
}

pub fn acos(x: f64) -> f64 {
    FRAC_PI_2 - asin(x)
}

pub fn atan2(y: f64, x: f64) -> f64 {
    if y.is_nan() || x.is_nan() {
        return f64::NAN;
    }
    if y == 0.0 {
        let zero = x >= 0.0 && !x.is_sign_negative();
        return if zero { 0.0 } else { PI }.copysign(y);
    }
    if x == 0.0 {
        return FRAC_PI_2.copysign(y);
    }
    if x.is_infinite() {
        return match (x > 0.0, y.is_infinite()) {
            (true, true) => FRAC_PI_4,
            (true, false) => 0.0,
            (false, true) => 3.0 * PI / 4.0,
            (false, false) => PI,
        }
        .copysign(y);
    }
    if y.is_infinite() {
        return FRAC_PI_2.copysign(y);
    }
    let q = atan(y / x);
    if x < 0.0 {
        return if q <= 0.0 { q + PI } else { q - PI };
    }
    q
}

// ── sinh.go, tanh.go, asinh.go, acosh.go, atanh.go ─────────────────────────

pub fn sinh(x: f64) -> f64 {
    const P0: f64 = -0.6307673640497716991184787251e+6;
    const P1: f64 = -0.8991272022039509355398013511e+5;
    const P2: f64 = -0.2894211355989563807284660366e+4;
    const P3: f64 = -0.2630563213397497062819489e+2;
    const Q0: f64 = -0.6307673640497716991212077277e+6;
    const Q1: f64 = 0.1521517378790019070696485176e+5;
    const Q2: f64 = -0.173678953558233699533450911e+3;
    let sign = x < 0.0;
    let x = F(if sign { -x } else { x });
    let temp = if x.0 > 21.0 {
        F(exp(x.0) * 0.5)
    } else if x.0 > 0.5 {
        let ex = F(exp(x.0));
        F::from((ex - 1.0 / ex) * 0.5)
    } else {
        let sq = x * x;
        (((P3 * sq + P2) * sq + P1) * sq + P0) * x / (((sq + Q2) * sq + Q1) * sq + Q0)
    };
    negate_if(sign, temp)
}

pub fn cosh(x: f64) -> f64 {
    let x = x.abs();
    let ex = exp(x);
    if x > 21.0 {
        return ex * 0.5;
    }
    (ex + 1.0 / ex) * 0.5
}

pub fn tanh(x: f64) -> f64 {
    const P: [f64; 3] = [
        -9.64399179425052238628e-1,
        -9.92877231001918586564e1,
        -1.61468768441708447952e3,
    ];
    const Q: [f64; 3] = [
        1.12811678491632931402e2,
        2.23548839060100448583e3,
        4.84406305325125486048e3,
    ];
    const MAXLOG: f64 = 8.8029691931113054295988e+01;
    let z = x.abs();
    if z > 0.5 * MAXLOG {
        return 1f64.copysign(x);
    }
    if z >= 0.625 {
        let s = exp(2.0 * z);
        return (1.0 - 2.0 / (s + 1.0)).copysign(x);
    }
    if x == 0.0 {
        return x;
    }
    let x = F(x);
    let s = x * x;
    (x + x * s * ((P[0] * s + P[1]) * s + P[2]) / (((s + Q[0]) * s + Q[1]) * s + Q[2])).0
}

pub fn asinh(x: f64) -> f64 {
    const NEAR_ZERO: f64 = 1.0 / (1 << 28) as f64;
    const LARGE: f64 = (1 << 28) as f64;
    if x.is_nan() || x.is_infinite() {
        return x;
    }
    let sign = x < 0.0;
    let x = F(if sign { -x } else { x });
    let temp = if x.0 > LARGE {
        F(log(x.0) + LN_2)
    } else if x.0 > 2.0 {
        F(log((2.0 * x + 1.0 / (sqrt(x * x + 1.0) + x)).0))
    } else if x.0 < NEAR_ZERO {
        x
    } else {
        F(log1p((x + x * x / (1.0 + sqrt(1.0 + x * x))).0))
    };
    negate_if(sign, temp)
}

pub fn acosh(x: f64) -> f64 {
    const LARGE: f64 = (1 << 28) as f64;
    if x < 1.0 || x.is_nan() {
        return f64::NAN;
    }
    if x == 1.0 {
        return 0.0;
    }
    if x >= LARGE {
        return log(x) + LN_2;
    }
    let x = F(x);
    if x.0 > 2.0 {
        return log((2.0 * x - 1.0 / (x + sqrt(x * x - 1.0))).0);
    }
    let t = x - 1.0;
    // Go compiles `2*t` to `t + t`, leaving `t*t` the one product.
    log1p((t + sqrt(t + t + t * t)).0)
}

pub fn atanh(x: f64) -> f64 {
    const NEAR_ZERO: f64 = 1.0 / (1 << 28) as f64;
    if !(-1.0..=1.0).contains(&x) {
        return f64::NAN;
    }
    if x.abs() == 1.0 {
        return f64::INFINITY.copysign(x);
    }
    let sign = x < 0.0;
    let x = F(if sign { -x } else { x });
    let temp = if x.0 < NEAR_ZERO {
        x
    } else if x.0 < 0.5 {
        let temp = x + x;
        F(0.5 * log1p((temp + temp * x / (1.0 - x)).0))
    } else {
        F(0.5 * log1p(((x + x) / (1.0 - x)).0))
    };
    negate_if(sign, temp)
}

// ── exp.go, exp_arm64.s, exp_amd64.s, expm1.go ─────────────────────────────

const LN2_HI: f64 = 6.93147180369123816490e-01;
const LN2_LO: f64 = 1.90821492927058770002e-10;
const LOG2E: f64 = 1.44269504088896338700e+00;

#[cfg(target_arch = "x86_64")]
pub fn exp(x: f64) -> f64 {
    exp_amd64(
        x,
        std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("fma"),
    )
}

#[cfg(not(target_arch = "x86_64"))]
pub fn exp(x: f64) -> f64 {
    const OVERFLOW: f64 = 7.09782712893383973096e+02;
    const UNDERFLOW: f64 = -7.45133219101941108420e+02;
    const NEAR_ZERO: f64 = 1.0 / (1 << 28) as f64;
    if x.is_nan() {
        return x;
    }
    if x > OVERFLOW {
        return f64::INFINITY;
    }
    if x < UNDERFLOW {
        return 0.0;
    }
    if x.abs() < NEAR_ZERO {
        return 1.0 + x;
    }
    let k = match x < 0.0 {
        true => LOG2E * F(x) - 0.5,
        false => LOG2E * F(x) + 0.5,
    }
    .0
    .trunc();
    expmulti(x - F(k) * LN2_HI, F(k * LN2_LO), k as i64)
}

/// `exp_amd64.s`, a different method from the other architectures': a Taylor
/// series of `x/16` squared four times. `fma` is whether the processor fuses.
#[cfg(target_arch = "x86_64")]
fn exp_amd64(x: f64, fma: bool) -> f64 {
    const LN2U: f64 = 0.69314718055966295651160180568695068359375;
    const LN2L: f64 = 0.28235290563031577122588448175013436025525412068e-12;
    const OVERFLOW: f64 = 7.09782712893384e+02;
    const SERIES: [f64; 7] = [
        1.9841269841269841270e-4,
        1.3888888888888888889e-3,
        8.3333333333333333333e-3,
        4.1666666666666666667e-2,
        1.6666666666666666667e-1,
        0.5,
        1.0,
    ];
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x == f64::NEG_INFINITY {
        return 0.0;
    }
    if x > OVERFLOW {
        return f64::INFINITY;
    }
    let mul_add = |a: f64, b: f64, c: f64| match fma {
        true => a.mul_add(b, c),
        false => a * b + c,
    };
    // CVTSD2SL rounds to even; out of range it is the lowest int32.
    let k = (LOG2E_AMD64 * x).round_ties_even();
    let k = if k < f64::from(i32::MIN) {
        f64::from(i32::MIN)
    } else {
        k
    };
    let mut r = mul_add(-LN2U, k, x);
    r = mul_add(-LN2L, k, r);
    r *= 0.0625;
    let mut sum = 2.4801587301587301587e-5;
    for c in SERIES {
        sum = mul_add(sum, r, c);
    }
    r *= sum;
    for _ in 0..3 {
        r *= 2.0 + r;
    }
    let sum = 2.0 + r;
    r = mul_add(r, sum, 1.0);
    let e = k as i64 + 0x3ff;
    let pow2 = |e: i64| f64::from_bits((e as u64) << SHIFT);
    if e >= 0x7ff {
        return f64::INFINITY;
    }
    if e > 0 {
        return r * pow2(e);
    }
    if e < -52 {
        return 0.0;
    }
    r * pow2(e + 0x3fe) * pow2(1)
}

#[cfg(target_arch = "x86_64")]
const LOG2E_AMD64: f64 = 1.4426950408889634073599246810018920;

/// `1 - ((lo - (r*c)/(2-c)) - hi)` scaled by `2**k`.
fn expmulti(hi: F, lo: F, k: i64) -> f64 {
    const P1: f64 = 1.66666666666666657415e-01;
    const P2: f64 = -2.77777777770155933842e-03;
    const P3: f64 = 6.61375632143793436117e-05;
    const P4: f64 = -1.65339022054652515390e-06;
    const P5: f64 = 4.13813679705723846039e-08;
    let r = hi - lo;
    let t = r * r;
    let c = r - t * (P1 + t * (P2 + t * (P3 + t * (P4 + t * P5))));
    let y = 1.0 - ((lo - (r * c) / (2.0 - c)) - hi);
    scale_exp(y.0, k)
}

/// `y * 2**k` for the `y` near 1 of [`expmulti`].
fn scale_exp(y: f64, k: i64) -> f64 {
    if !cfg!(target_arch = "aarch64") {
        return ldexp(y, k);
    }
    // `exp_arm64.s` adds `k` to the exponent field itself, moving a subnormal
    // result up by 2**52 rather than by the 2**53 of `ldexp`. The smallest ones
    // are still subnormal then, and lose the implicit bit: `Exp(-745)` is 0.
    let bits = y.to_bits();
    let exp = (bits >> SHIFT) as i64 + k;
    let (exp, m) = match exp >= 1 {
        true => (exp, 1.0),
        false => (exp + 52, f64::from_bits(0x3cb0000000000000)),
    };
    f64::from_bits((exp as u64) << SHIFT | bits & FRAC_MASK) * m
}

pub fn exp2(x: f64) -> f64 {
    const OVERFLOW: f64 = 1.0239999999999999e+03;
    const UNDERFLOW: f64 = -1.0740e+03;
    if x.is_nan() {
        return x;
    }
    if x > OVERFLOW {
        return f64::INFINITY;
    }
    if x < UNDERFLOW {
        return 0.0;
    }
    let k = (if x > 0.0 { x + 0.5 } else { x - 0.5 }).trunc();
    let t = x - k;
    expmulti(F(t * LN2_HI), F(-t * LN2_LO), k as i64)
}

pub fn expm1(x: f64) -> f64 {
    const OTHRESHOLD: f64 = 7.09782712893383973096e+02;
    const LN2_X56: f64 = 3.88162421113569373274e+01;
    const LN2_HALF_X3: f64 = 1.03972077083991796413e+00;
    const LN2_HALF: f64 = 3.46573590279972654709e-01;
    const TINY: f64 = 1.0 / (1u64 << 54) as f64;
    const Q1: f64 = -3.33333333333331316428e-02;
    const Q2: f64 = 1.58730158725481460165e-03;
    const Q3: f64 = -7.93650757867487942473e-05;
    const Q4: f64 = 4.00821782732936239552e-06;
    const Q5: f64 = -2.01099218183624371326e-07;
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    let sign = x < 0.0;
    let absx = x.abs();
    if absx >= LN2_X56 {
        if sign {
            return -1.0;
        }
        if absx >= OTHRESHOLD {
            return f64::INFINITY;
        }
    }
    if absx < TINY {
        return x;
    }
    let (mut x, mut c, mut k) = (F(x), F(0.0), 0i64);
    if absx > LN2_HALF {
        let (hi, lo);
        if absx < LN2_HALF_X3 {
            k = if sign { -1 } else { 1 };
            hi = x - k as f64 * LN2_HI;
            lo = F(k as f64 * LN2_LO);
        } else {
            let half = if sign { -0.5 } else { 0.5 };
            k = (LOG2E * x + half).0 as i64;
            let t = F(k as f64);
            hi = x - t * LN2_HI;
            lo = F::from(t * LN2_LO);
        }
        x = hi - lo;
        c = (hi - x) - lo;
    }
    let hfx = 0.5 * x;
    let hxs = x * hfx;
    let r1 = 1.0 + hxs * (Q1 + hxs * (Q2 + hxs * (Q3 + hxs * (Q4 + hxs * Q5))));
    let t = 3.0 - r1 * hfx;
    let e = hxs * ((r1 - t) / (6.0 - x * t));
    if k == 0 {
        return (x - (x * e - hxs)).0;
    }
    let e = (x * (e - c) - c) - hxs;
    let scale = |y: F| f64::from_bits(y.0.to_bits().wrapping_add((k as u64) << SHIFT));
    match k {
        -1 => (0.5 * (x - e) - 0.5).0,
        1 if x.0 < -0.25 => (-2.0 * (e - (x + 0.5))).value(),
        1 => (1.0 + 2.0 * (x - e)).0,
        _ if k <= -2 || k > 56 => scale(1.0 - (e - x)) - 1.0,
        _ if k < 20 => {
            let t = f64::from_bits(0x3ff0000000000000 - (0x20000000000000 >> k));
            scale(t - (e - x))
        }
        _ => {
            let t = f64::from_bits(((0x3ff - k) as u64) << SHIFT);
            scale(x - (e + t) + 1.0)
        }
    }
}

// ── log.go, log_amd64.s, log10.go, log1p.go ────────────────────────────────

pub fn log(x: f64) -> f64 {
    const L1: f64 = 6.666666666666735130e-01;
    const L2: f64 = 3.999999999940941908e-01;
    const L3: f64 = 2.857142874366239149e-01;
    const L4: f64 = 2.222219843214978396e-01;
    const L5: f64 = 1.818357216161805012e-01;
    const L6: f64 = 1.531383769920937332e-01;
    const L7: f64 = 1.479819860511658591e-01;
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    // The amd64 assembly takes the fields of a subnormal as they are.
    let (mut f1, mut ki) = match cfg!(target_arch = "x86_64") {
        true => split(x),
        false => frexp(x),
    };
    let half = FRAC_1_SQRT_2;
    if f1 < half || (cfg!(target_arch = "x86_64") && f1 == half) {
        f1 *= 2.0;
        ki -= 1;
    }
    let f = F(f1 - 1.0);
    let k = F(ki as f64);
    let s = f / (2.0 + f);
    let s2 = s * s;
    let s4 = s2 * s2;
    let t1 = s2 * (L1 + s4 * (L3 + s4 * (L5 + s4 * L7)));
    let t2 = s4 * (L2 + s4 * (L4 + s4 * L6));
    let r = t1 + t2;
    let hfsq = 0.5 * f * f;
    (k * LN2_HI - ((hfsq - (s * (hfsq + r) + k * LN2_LO)) - f)).0
}

pub fn log10(x: f64) -> f64 {
    log(x) * LOG10_E
}

pub fn log2(x: f64) -> f64 {
    let (frac, exp) = frexp(x);
    if frac == 0.5 {
        return (exp - 1) as f64;
    }
    (F(log(frac)) * LOG2_E + exp as f64).0
}

pub fn log1p(x: f64) -> f64 {
    const SQRT2_M1: f64 = 4.142135623730950488017e-01;
    const SQRT2_HALF_M1: f64 = -2.928932188134524755992e-01;
    const SMALL: f64 = 1.0 / (1 << 29) as f64;
    const TINY: f64 = 1.0 / (1u64 << 54) as f64;
    const TWO53: f64 = (1u64 << 53) as f64;
    const LP1: f64 = 6.666666666666735130e-01;
    const LP2: f64 = 3.999999999940941908e-01;
    const LP3: f64 = 2.857142874366239149e-01;
    const LP4: f64 = 2.222219843214978396e-01;
    const LP5: f64 = 1.818357216161805012e-01;
    const LP6: f64 = 1.531383769920937332e-01;
    const LP7: f64 = 1.479819860511658591e-01;
    if x < -1.0 || x.is_nan() {
        return f64::NAN;
    }
    if x == -1.0 {
        return f64::NEG_INFINITY;
    }
    if x == f64::INFINITY {
        return x;
    }
    let absx = x.abs();
    let x = F(x);
    let (mut f, mut iu, mut k, mut c) = (F(0.0), 0u64, 1i64, F(0.0));
    if absx < SQRT2_M1 {
        if absx < TINY {
            return x.0;
        }
        if absx < SMALL {
            return (x - x * x * 0.5).0;
        }
        if x.0 > SQRT2_HALF_M1 {
            (k, f, iu) = (0, x, 1);
        }
    }
    if k != 0 {
        let mut u = x;
        if absx < TWO53 {
            u = 1.0 + x;
        }
        iu = u.0.to_bits();
        k = (iu >> SHIFT) as i64 - BIAS;
        if absx < TWO53 {
            c = match k > 0 {
                true => 1.0 - (u - x),
                false => x - (u - 1.0),
            } / u;
        }
        iu &= FRAC_MASK;
        if iu < 0x0006a09e667f3bcd {
            u = F(f64::from_bits(iu | 0x3ff0000000000000));
        } else {
            k += 1;
            u = F(f64::from_bits(iu | 0x3fe0000000000000));
            iu = (0x0010000000000000 - iu) >> 2;
        }
        f = u - 1.0;
    }
    let hfsq = 0.5 * f * f;
    let kf = F(k as f64);
    if iu == 0 {
        if f.0 == 0.0 {
            if k == 0 {
                return 0.0;
            }
            c = c + kf * LN2_LO;
            return (kf * LN2_HI + c).0;
        }
        let r = hfsq * (1.0 - 0.66666666666666666 * f);
        if k == 0 {
            return (f - r).0;
        }
        return (kf * LN2_HI - ((r - (kf * LN2_LO + c)) - f)).0;
    }
    let s = f / (2.0 + f);
    let z = s * s;
    let r = z * (LP1 + z * (LP2 + z * (LP3 + z * (LP4 + z * (LP5 + z * (LP6 + z * LP7))))));
    if k == 0 {
        return (f - (hfsq - s * (hfsq + r))).0;
    }
    (kf * LN2_HI - ((hfsq - (s * (hfsq + r) + (kf * LN2_LO + c))) - f)).0
}

// ── pow.go, cbrt.go, hypot.go ──────────────────────────────────────────────

fn is_odd_int(x: f64) -> bool {
    x.abs() < (1u64 << 53) as f64 && x.fract() == 0.0 && x as i64 & 1 == 1
}

pub fn pow(x: f64, y: f64) -> f64 {
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if y == 1.0 {
        return x;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x == 0.0 {
        let size = if y < 0.0 { f64::INFINITY } else { 0.0 };
        return match is_odd_int(y) {
            true => size.copysign(x),
            false => size,
        };
    }
    // The limit for a `y` too large to be odd or to multiply out.
    let limit = || {
        if x == -1.0 {
            1.0
        } else if (x.abs() < 1.0) == (y > 0.0) {
            0.0
        } else {
            f64::INFINITY
        }
    };
    if y.is_infinite() {
        return limit();
    }
    if x.is_infinite() {
        if x < 0.0 {
            return pow(1.0 / x, -y);
        }
        return if y < 0.0 { 0.0 } else { f64::INFINITY };
    }
    if y == 0.5 {
        return x.sqrt();
    }
    if y == -0.5 {
        return 1.0 / x.sqrt();
    }
    let (mut yi, mut yf) = (y.abs().trunc(), y.abs().fract());
    if yf != 0.0 && x < 0.0 {
        return f64::NAN;
    }
    if yi >= (1u64 << 63) as f64 {
        return limit();
    }
    // ans = a1 * 2**ae
    let (mut a1, mut ae) = (1.0, 0i64);
    if yf != 0.0 {
        if yf > 0.5 {
            yf -= 1.0;
            yi += 1.0;
        }
        a1 = exp(yf * log(x));
    }
    let (mut x1, mut xe) = frexp(x);
    let mut i = yi as i64;
    while i != 0 {
        if !(-(1 << 12)..=1 << 12).contains(&xe) {
            // The exponent overflows Ldexp whatever the rest multiplies to.
            ae += xe;
            break;
        }
        if i & 1 == 1 {
            a1 *= x1;
            ae += xe;
        }
        x1 *= x1;
        xe <<= 1;
        if x1 < 0.5 {
            x1 += x1;
            xe -= 1;
        }
        i >>= 1;
    }
    if y < 0.0 {
        a1 = 1.0 / a1;
        ae = -ae;
    }
    ldexp(a1, ae)
}

pub fn cbrt(x: f64) -> f64 {
    const B1: u64 = 715094163;
    const B2: u64 = 696219795;
    const C: f64 = 5.42857142857142815906e-01;
    const D: f64 = -7.05306122448979611050e-01;
    const E: f64 = 1.41428571428571436819e+00;
    const F_: f64 = 1.60714285714285720630e+00;
    const G: f64 = 3.57142857142857150787e-01;
    const SMALLEST_NORMAL: f64 = 2.22507385850720138309e-308;
    if x == 0.0 || x.is_nan() || x.is_infinite() {
        return x;
    }
    let sign = x < 0.0;
    let x = F(x.abs());
    let mut t = F(f64::from_bits(x.0.to_bits() / 3 + (B1 << 32)));
    if x.0 < SMALLEST_NORMAL {
        let scaled = (1u64 << 54) as f64 * x.0;
        t = F(f64::from_bits(scaled.to_bits() / 3 + (B2 << 32)));
    }
    let r = t * t / x;
    let s = C + r * t;
    let t = (t * (G + F_ / (s + E + D / s))).value();
    let t = F(f64::from_bits(
        (t.to_bits() & (0xFFFFFFFFC << 28)) + (1 << 30),
    ));
    let s = t * t;
    let r = x / s;
    let w = t + t;
    let r = (r - t) / (w + r);
    negate_if(sign, t + t * r)
}

pub fn hypot(p: f64, q: f64) -> f64 {
    let (p, q) = (p.abs(), q.abs());
    if p.is_infinite() || q.is_infinite() {
        return f64::INFINITY;
    }
    if p.is_nan() || q.is_nan() {
        return f64::NAN;
    }
    let (p, q) = if p < q { (q, p) } else { (p, q) };
    if p == 0.0 {
        return 0.0;
    }
    let q = F(q / p);
    p * sqrt(1.0 + q * q).0
}

// ── erf.go ─────────────────────────────────────────────────────────────────

const ERX: f64 = 8.45062911510467529297e-01;
const EFX: f64 = 1.28379167095512586316e-01;
const EFX8: f64 = 1.02703333676410069053e+00;

/// `erf` on `[0, 0.84375]`, lowest power first, as the tables below.
const ERF_PP: [f64; 5] = [
    1.28379167095512558561e-01,
    -3.25042107247001499370e-01,
    -2.84817495755985104766e-02,
    -5.77027029648944159157e-03,
    -2.37630166566501626084e-05,
];

/// Its denominator.
const ERF_QQ: [f64; 6] = [
    1.0,
    3.97917223959155352819e-01,
    6.50222499887672944485e-02,
    5.08130628187576562776e-03,
    1.32494738004321644526e-04,
    -3.96022827877536812320e-06,
];

/// On `[0.84375, 1.25]`.
const ERF_PA: [f64; 7] = [
    -2.36211856075265944077e-03,
    4.14856118683748331666e-01,
    -3.72207876035701323847e-01,
    3.18346619901161753674e-01,
    -1.10894694282396677476e-01,
    3.54783043256182359371e-02,
    -2.16637559486879084300e-03,
];

/// Its denominator.
const ERF_QA: [f64; 7] = [
    1.0,
    1.06420880400844228286e-01,
    5.40397917702171048937e-01,
    7.18286544141962662868e-02,
    1.26171219808761642112e-01,
    1.36370839120290507362e-02,
    1.19844998467991074170e-02,
];

/// `erfc` on `[1.25, 1/0.35]`.
const ERF_RA: [f64; 8] = [
    -9.86494403484714822705e-03,
    -6.93858572707181764372e-01,
    -1.05586262253232909814e+01,
    -6.23753324503260060396e+01,
    -1.62396669462573470355e+02,
    -1.84605092906711035994e+02,
    -8.12874355063065934246e+01,
    -9.81432934416914548592e+00,
];

/// Its denominator.
const ERF_SA: [f64; 9] = [
    1.0,
    1.96512716674392571292e+01,
    1.37657754143519042600e+02,
    4.34565877475229228821e+02,
    6.45387271733267880336e+02,
    4.29008140027567833386e+02,
    1.08635005541779435134e+02,
    6.57024977031928170135e+00,
    -6.04244152148580987438e-02,
];

/// `erfc` on `[1/0.35, 28]`.
const ERF_RB: [f64; 7] = [
    -9.86494292470009928597e-03,
    -7.99283237680523006574e-01,
    -1.77579549177547519889e+01,
    -1.60636384855821916062e+02,
    -6.37566443368389627722e+02,
    -1.02509513161107724954e+03,
    -4.83519191608651397019e+02,
];

/// Its denominator.
const ERF_SB: [f64; 8] = [
    1.0,
    3.03380607434824582924e+01,
    3.25792512996573918826e+02,
    1.53672958608443695994e+03,
    3.19985821950859553908e+03,
    2.55305040643316442583e+03,
    4.74528541206955367215e+02,
    -2.24409524465858183362e+01,
];

/// `c[0] + z*(c[1] + z*(…))`.
fn series(z: impl Operand, c: &[f64]) -> F {
    let z = F(z.value());
    let (last, rest) = c.split_last().expect("a coefficient");
    rest.iter().rev().fold(F(*last), |sum, &c| c + z * sum)
}

/// `((c[0]*x + c[1])*x + …)`.
fn horner(x: F, c: &[f64]) -> F {
    c[1..].iter().fold(F(c[0]), |sum, &c| sum * x + c)
}

/// `erfc(x) * x` for `x` in `[1.25, 28)`.
fn erfc_tail(x: F) -> F {
    let s = 1.0 / (x * x);
    let (r, s) = if x.0 < 20.0 / 7.0 {
        (series(s, &ERF_RA), series(s, &ERF_SA))
    } else {
        (series(s, &ERF_RB), series(s, &ERF_SB))
    };
    // x to 20 bits, so that z*z is exact.
    let z = F(f64::from_bits(x.0.to_bits() & 0xffffffff00000000));
    F(exp((-z * z - 0.5625).0) * exp(((z - x) * (z + x) + r / s).0))
}

pub fn erf(x: f64) -> f64 {
    const VERY_TINY: f64 = 2.848094538889218e-306;
    const SMALL: f64 = 1.0 / (1 << 28) as f64;
    if x.is_nan() {
        return x;
    }
    let sign = x < 0.0;
    let x = F(if sign { -x } else { x });
    let y = if x.0 < VERY_TINY {
        F::from(0.125 * (F::from(8.0 * x) + EFX8 * x))
    } else if x.0 < SMALL {
        x + EFX * x
    } else if x.0 < 0.84375 {
        let z = x * x;
        x + x * (series(z, &ERF_PP) / series(z, &ERF_QQ))
    } else if x.0 < 1.25 {
        let s = x - 1.0;
        ERX + series(s, &ERF_PA) / series(s, &ERF_QA)
    } else if x.0 >= 6.0 {
        F(1.0)
    } else {
        1.0 - erfc_tail(x) / x
    };
    negate_if(sign, y)
}

pub fn erfc(x: f64) -> f64 {
    const TINY: f64 = 1.0 / (1u64 << 56) as f64;
    if x.is_nan() {
        return x;
    }
    let sign = x < 0.0;
    let x = F(x.abs());
    if x.0 < 0.84375 {
        let mut temp = x;
        if x.0 >= TINY {
            let z = x * x;
            let y = series(z, &ERF_PP) / series(z, &ERF_QQ);
            temp = match x.0 < 0.25 {
                true => x + x * y,
                false => 0.5 + (x * y + (x - 0.5)),
            };
        }
        return if sign { 1.0 + temp.0 } else { 1.0 - temp.0 };
    }
    if x.0 < 1.25 {
        let s = x - 1.0;
        let q = series(s, &ERF_PA) / series(s, &ERF_QA);
        return if sign {
            (1.0 + ERX + q).0
        } else {
            (1.0 - ERX - q).0
        };
    }
    if x.0 < 28.0 && !(sign && x.0 > 6.0) {
        let tail = (erfc_tail(x) / x).0;
        return if sign { 2.0 - tail } else { tail };
    }
    if sign {
        2.0
    } else {
        0.0
    }
}

// ── gamma.go ───────────────────────────────────────────────────────────────

const GAMMA_P: [f64; 7] = [
    1.60119522476751861407e-04,
    1.19135147006586384913e-03,
    1.04213797561761569935e-02,
    4.76367800457137231464e-02,
    2.07448227648435975150e-01,
    4.94214826801497100753e-01,
    9.99999999999999996796e-01,
];

const GAMMA_Q: [f64; 8] = [
    -2.31581873324120129819e-05,
    5.39605580493303397842e-04,
    -4.45641913851797240494e-03,
    1.18139785222060435552e-02,
    3.58236398605498653373e-02,
    -2.34591795718243348568e-01,
    7.14304917030273074085e-02,
    1.00000000000000000320e+00,
];

const GAMMA_S: [f64; 5] = [
    7.87311395793093628397e-04,
    -2.29549961613378126380e-04,
    -2.68132617805781232825e-03,
    3.47222221605458667310e-03,
    8.33333333333482257126e-02,
];

/// Stirling's formula for `gamma(x)`, as a pair of factors since the product
/// may overflow before the result does.
fn stirling(x: F) -> (f64, f64) {
    const SQRT_TWO_PI: f64 = 2.506628274631000502417;
    const MAX_STIRLING: f64 = 143.01608;
    if x.0 > 200.0 {
        return (f64::INFINITY, 1.0);
    }
    let w = 1.0 / x;
    let w = 1.0 + w * horner(w, &GAMMA_S);
    let y1 = exp(x.0);
    if x.0 > MAX_STIRLING {
        let v = pow(x.0, (0.5 * x - 0.25).0);
        return (v, SQRT_TWO_PI * w.0 * (v / y1));
    }
    (pow(x.0, x.0 - 0.5) / y1, SQRT_TWO_PI * w.0)
}

pub fn gamma(x: f64) -> f64 {
    const EULER: f64 = 0.57721566490153286060651209008240243104215933593992;
    if x.is_nan() || x == f64::NEG_INFINITY || (x < 0.0 && x.fract() == 0.0) {
        return f64::NAN;
    }
    if x == f64::INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::INFINITY.copysign(x);
    }
    let q = x.abs();
    if q > 33.0 {
        if x >= 0.0 {
            let (y1, y2) = stirling(F(x));
            return y1 * y2;
        }
        let mut p = q.floor();
        let sign = if p as i64 & 1 == 0 { -1.0 } else { 1.0 };
        let mut z = q - p;
        if z > 0.5 {
            p += 1.0;
            z = q - p;
        }
        z = q * sin(PI * z);
        if z == 0.0 {
            return f64::INFINITY.copysign(sign);
        }
        let (sq1, sq2) = stirling(F(q));
        let absz = z.abs();
        let d = absz * sq1 * sq2;
        let z = match d.is_infinite() {
            true => PI / absz / sq1 / sq2,
            false => PI / d,
        };
        return sign * z;
    }
    // Reduce to [2, 3).
    let (mut x, mut z) = (F(x), 1.0);
    while x.0 >= 3.0 {
        x = x - 1.0;
        z *= x.0;
    }
    while x.0 < 2.0 {
        if (-1e-09..1e-09).contains(&x.0) {
            if x.0 == 0.0 {
                return f64::INFINITY;
            }
            return z / ((1.0 + EULER * x) * x).value();
        }
        z /= x.0;
        x = x + 1.0;
    }
    if x.0 == 2.0 {
        return z;
    }
    let x = x - 2.0;
    z * horner(x, &GAMMA_P).0 / horner(x, &GAMMA_Q).0
}

// ── frexp.go, ldexp.go ─────────────────────────────────────────────────────

/// The fraction in `[0.5, 1)` and exponent the fields of `x` spell, which for a
/// subnormal is not its value.
fn split(x: f64) -> (f64, i64) {
    let bits = x.to_bits();
    let exp = (bits >> SHIFT & MASK) as i64 - BIAS + 1;
    let frac = bits & !(MASK << SHIFT) | ((BIAS - 1) as u64) << SHIFT;
    (f64::from_bits(frac), exp)
}

/// A normal number `y` and `exp` with `x == y * 2**exp`.
fn normalize(x: f64) -> (f64, i64) {
    if x.abs() < f64::MIN_POSITIVE {
        return (x * (1u64 << 52) as f64, -52);
    }
    (x, 0)
}

fn frexp(x: f64) -> (f64, i64) {
    if x == 0.0 || x.is_infinite() || x.is_nan() {
        return (x, 0);
    }
    let (x, e) = normalize(x);
    let (frac, exp) = split(x);
    (frac, exp + e)
}

fn ldexp(frac: f64, exp: i64) -> f64 {
    if frac == 0.0 || frac.is_infinite() || frac.is_nan() {
        return frac;
    }
    let (frac, e) = normalize(frac);
    let bits = frac.to_bits();
    let mut exp = exp + e + (bits >> SHIFT & MASK) as i64 - BIAS;
    if exp < -1075 {
        return 0f64.copysign(frac);
    }
    if exp > 1023 {
        return f64::INFINITY.copysign(frac);
    }
    let mut m = 1.0;
    if exp < -1022 {
        exp += 53;
        m = 1.0 / (1u64 << 53) as f64;
    }
    m * f64::from_bits(bits & !(MASK << SHIFT) | ((exp + BIAS) as u64) << SHIFT)
}
