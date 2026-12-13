//! Host preparation tests the static control-plane target. The sandbox
//! inspects the release ELF and exercises list, emit and build-run.

use crate::gates::{GateDef, Pool};

pub fn gate() -> GateDef {
    GateDef {
        name: "recipe-rs",
        pools: &[Pool::Heavy],
        needs: &[],
        build_gate: false,
        specs: &[],
        non_blocking: false,
    }
}
