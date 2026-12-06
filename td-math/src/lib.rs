//! Scalar arithmetic for td libraries on targets with core alone.
#![no_std]
#![deny(unsafe_code)]

mod exp;
pub mod f64;
mod trig;

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod sse2;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
use sse2 as roots;

#[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
mod soft;
#[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
use soft as roots;

pub mod f32 {
    pub fn sin_cos(value: f32) -> (f32, f32) {
        let (s, c) = super::f64::sin_cos(f64::from(value));
        (s as f32, c as f32)
    }
    pub fn tan(value: f32) -> f32 {
        super::f64::tan(f64::from(value)) as f32
    }
    /// Correctly rounded binary32 square root.
    #[inline]
    pub fn sqrt(value: f32) -> f32 {
        super::roots::sqrt32(value)
    }
}
