//! td-software: the image's applications and their Flathub caches
//! (`DESIGN.md`). The tables, the control socket's answers and the
//! window's state are library modules so the tests drive them; the binary
//! adds the window, the worker and the files.
#![forbid(unsafe_code)]

pub mod app;
pub mod worker;

pub use td_software_model::{grants, registry, snapshot};
