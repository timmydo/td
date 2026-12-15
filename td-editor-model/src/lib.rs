//! Editor menus, prompts and dictionary scans over the shared document model.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_widgets::editor_error::{Error, Result};

pub mod command;
pub mod menu;
pub mod number;
pub mod replace;
pub mod search;
pub mod spelling;
