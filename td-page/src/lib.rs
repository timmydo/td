//! A styled page, made, laid out and painted (DESIGN.md): td-html's tree,
//! its sheets gathered and compiled by td-css, cascaded and laid out by
//! td-layout over td-font metrics, and painted with td-draw commands, with
//! the places, text, find and selection over a layout. No fetching, no
//! threads and no window: the caller brings the markup, the sheets and
//! the pictures, runs each step where it likes and shows the frame.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod backdrop;
pub mod canvas;
pub mod charset;
pub mod controls;
mod copy_oracle;
pub mod faces;
pub mod fonts;
pub mod gather;
pub mod inline;
pub mod memory;
pub mod page;
pub mod paint;
pub mod pipeline;
#[cfg(test)]
mod scroll_tests;
pub mod search;
pub mod selection;
pub mod sheets;
pub mod sources;
mod stack;
pub mod text;
pub mod tree;
pub mod validity;
pub use td_svg_paint as vector;
pub mod view;
