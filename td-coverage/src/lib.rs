//! td's glyph atlas, outline face, rasterizer and stroker (DESIGN.md): `no_std` over
//! td-std, td-alloc, td-font and td-math, painting nothing itself and
//! opening nothing. `atlas.rs`, `face.rs` and `coverage.rs` are mounted by path by the compositor and
//! the recipe evaluator, so this root gives them, at the same names, what
//! they give them: td-alloc as `allocation`, td-font's `sfnt` and `style`, and
//! the float arithmetic core lacks as `math` (theirs is `std_math.rs`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;
use td_font::{sfnt, style};

mod math;

pub mod atlas;
pub mod coverage;
pub mod face;
mod page;
pub mod stroke;
