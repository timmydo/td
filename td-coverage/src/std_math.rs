//! `math` for a program that links std and mounts `coverage.rs` and `face.rs`
//! (the compositor, the recipe evaluator): the functions `coverage.rs`
//! and `face.rs` take from td-coverage's own `math.rs`, by std's methods. A test in
//! td-coverage holds every one of them to be in both.

pub fn floor32(value: f32) -> f32 {
    value.floor()
}

pub fn ceil32(value: f32) -> f32 {
    value.ceil()
}

pub fn round32(value: f32) -> f32 {
    value.round()
}

pub fn sqrt32(value: f32) -> f32 {
    value.sqrt()
}

pub fn floor(value: f64) -> f64 {
    value.floor()
}

pub fn ceil(value: f64) -> f64 {
    value.ceil()
}

pub fn round(value: f64) -> f64 {
    value.round()
}

pub fn sqrt(value: f64) -> f64 {
    value.sqrt()
}

pub fn hypot(x: f64, y: f64) -> f64 {
    x.hypot(y)
}
