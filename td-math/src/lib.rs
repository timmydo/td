//! Scalar arithmetic for td libraries on targets with core alone.
#![no_std]
#![forbid(unsafe_code)]

pub mod f64;
mod trig;

pub mod f32 {
    pub fn sin_cos(value: f32) -> (f32, f32) {
        let (s, c) = super::f64::sin_cos(f64::from(value));
        (s as f32, c as f32)
    }
    pub fn tan(value: f32) -> f32 {
        super::f64::tan(f64::from(value)) as f32
    }
    /// Correctly rounded binary32 square root.
    pub fn sqrt(value: f32) -> f32 {
        // A binary32 rounding midpoint squared has at most 50 significant
        // bits. Widening an input leaves enough precision to distinguish
        // either side when narrowing its binary64 square root.
        super::f64::sqrt(f64::from(value)) as f32
    }
}
