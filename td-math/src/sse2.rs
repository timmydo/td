use core::arch::x86_64::{
    _mm_cvtsd_f64, _mm_cvtss_f32, _mm_set_sd, _mm_set_ss, _mm_sqrt_sd, _mm_sqrt_ss,
};

#[allow(unsafe_code)]
#[inline]
pub fn sqrt32(value: f32) -> f32 {
    // SAFETY: this module is compiled only for x86_64 with SSE2.
    unsafe { _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(value))) }
}

#[allow(unsafe_code)]
#[inline]
pub fn sqrt64(value: f64) -> f64 {
    // SAFETY: SSE2 is a compile-time target feature. Only registers are used.
    unsafe { _mm_cvtsd_f64(_mm_sqrt_sd(_mm_set_sd(0.0), _mm_set_sd(value))) }
}
