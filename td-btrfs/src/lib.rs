//! td's Btrfs: a writer of new single-device filesystems from a
//! directory tree (`mkfs.btrfs --rootdir`), and a reader that checks and
//! restores what it wrote. See DESIGN.md.

// The recipe compiles with rustc directly, which reads no Cargo lints.
#![forbid(unsafe_code)]

pub mod check;
pub mod export;
pub mod format;
pub mod fs;
pub mod mkfs;
pub mod read;
pub mod source;
pub use td_btrfs_format::{crc32c, fstree, layout, tree};
