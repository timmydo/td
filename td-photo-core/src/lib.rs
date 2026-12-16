//! Photo computation over in-memory frames. The caller provides the
//! scoped worker pool. See td-photo/DESIGN.md for the pipeline contract.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod adjust;
pub mod auto;
pub mod avif;
pub mod camera;
pub mod color;
pub mod develop;
pub mod exif;
pub mod histogram;
pub mod image;
pub mod jpeg;
pub mod library;
pub mod look;
pub mod matching;
pub mod nef;
pub mod settings;
pub mod tiff;

pub mod actions;

pub mod zoom;

pub mod grid;

pub mod crop;
