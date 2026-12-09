//! A page's memory (td-web/DESIGN.md §10, "Memory"): the terms a page is
//! made in, and storage admitted to a budget before the work that fills
//! it.
pub use td_alloc::Resident;

/// A page's terms: its tree, styled document and layouts; its sheets; its
/// inline pictures. They sum to `PAGES`.
pub const PAGE: usize = td_layout::MAX_PAGE_BYTES;
pub const SHEETS: usize = 48 << 20;
pub const PICTURES: usize = 48 << 20;
pub const PAGES: usize = 320 << 20;
const _: () = assert!(PAGE + SHEETS + PICTURES == PAGES);
// A page's gathered sheets and the set compiled from them share the
// sheets term; its parsed tree fits the page's.
const _: () = assert!(crate::gather::MAX_HELD < SHEETS);
const _: () = assert!(td_html::html5::MAX_TREE_BYTES < PAGE);
