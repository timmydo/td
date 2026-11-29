#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! `Rasterizer::stroke` against an independent point-sampling oracle,
//! from the review of td-ui's stroker (`stroke_oracle/oracle.rs`): seeded
//! batteries of holes, deviation, whole against tiles and cubic
//! junctions; the named regressions; and the costliest strokes per unit
//! of `Work`. The quick set runs here; the long batteries, the timing
//! and the memory probes are `#[ignore]`:
//!
//! ```text
//! cargo test --release --manifest-path td-ui/Cargo.toml \
//!     --test stroke_oracle -- --include-ignored --test-threads=1
//! ```

#[path = "stroke_oracle/oracle.rs"]
mod oracle;

#[path = "stroke_oracle/batteries.rs"]
mod batteries;

#[path = "stroke_oracle/regressions.rs"]
mod regressions;

#[path = "stroke_oracle/time_probe.rs"]
mod time_probe;
