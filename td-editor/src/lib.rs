#![deny(unsafe_code)]

//! The editor window and its adapters over td-ui's shared editor core. File
//! and window adapters own I/O; the core has no environment, clock or
//! filesystem access.

// The shared core's refusals are the window's own.
pub use td_ui::editor_error::{Error, Result};

pub mod control;
use td_editor_model::control_frame;
use td_editor_model::control_jobs;
mod directory;
pub mod files;
mod large;
// The compositor's font and wire sources reach this crate through td-ui,
// which mounts them by repository path; nothing here mounts a source.
use td_editor_model::{command, menu, number, replace, search};
pub use td_ui::font;
mod path_completion;
mod path_entry;
pub mod preview;
pub mod remote;
pub mod replay;
mod session;
pub use td_editor_model::spelling;
mod sys;
#[cfg(feature = "test-file-barrier")]
mod test_file_barrier;
#[cfg(test)]
mod test_wait;
pub mod transfer;
pub mod wayland;
pub(crate) use td_ui::wire;
