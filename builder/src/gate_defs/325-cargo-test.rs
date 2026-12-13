//! Host-only gate. Check selects the same roster preflight as affected-checks.
//! This declaration controls tier membership and TD_CHECK_DISABLE.

use crate::gates::{GateDef, Pool};

pub fn gate() -> GateDef {
    GateDef {
        name: "cargo-test",
        pools: &[Pool::Heavy, Pool::Engine],
        needs: &[],
        build_gate: false,
        specs: &[],
        non_blocking: false,
    }
}
