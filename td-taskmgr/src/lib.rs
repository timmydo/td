#![deny(unsafe_code)]

pub use td_taskmgr_model::{
    budget, contributors, format, hierarchy, history, identities, parsers, projection, ranking,
    search,
};

pub mod collector;
pub mod control;
pub use td_taskmgr_model::device_selection;
pub mod devices;
pub mod linux_read;
pub mod model;
pub mod plots;
pub mod snapshot;
pub mod ui;
pub mod view;
pub mod worker;

mod action_linux;
pub use action_linux::{deliver_workload_signal, force_quit_peer};
use td_taskmgr_model::action_plan;
pub mod action_worker;
pub use td_taskmgr_model::actions;
mod signal_sys;

pub mod action_ui;
