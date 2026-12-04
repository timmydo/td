//! Scalar arithmetic for td libraries on targets with core alone.
#![no_std]
#![forbid(unsafe_code)]

pub mod f64;

pub mod f32 {
    /// Correctly rounded binary32 square root.
    pub fn sqrt(value: f32) -> f32 {
        // A binary32 rounding midpoint squared has at most 50 significant
        // bits. Widening an input leaves enough precision to distinguish
        // either side when narrowing its binary64 square root.
        super::f64::sqrt(f64::from(value)) as f32
    }
}
