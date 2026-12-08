//! td's coverage rasterizer and stroker (DESIGN.md): `no_std` over
//! td-std, td-alloc, td-font and td-math, painting nothing itself and
//! opening nothing. `coverage.rs` is mounted by path by the compositor and
//! the recipe evaluator, so this root gives it, at the same names, what
//! they give it: td-alloc as `allocation`, td-font's reader as `sfnt`, and
//! the float arithmetic core lacks as `math` (theirs is `std_math.rs`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;
use td_font::sfnt;

mod math;

pub mod coverage;
pub mod stroke;
