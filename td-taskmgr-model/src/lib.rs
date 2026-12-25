//! Bounded task measurements, snapshot history and process projections.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod action_plan;
pub mod actions;
pub mod budget;
pub mod contributors;
pub mod format;
pub mod hierarchy;
pub mod history;
pub mod identities;
pub mod parsers;
pub mod projection;
pub mod ranking;
pub mod search;
pub mod snapshot;
#[path = "../../td-svc-model/src/stat_fields.rs"]
mod stat_fields;

pub mod device_data;
pub mod device_selection;

pub mod axis;
