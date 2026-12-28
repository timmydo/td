//! CSS without a tree, layout, I/O or external dependencies. See DESIGN.md.
//!
//! The caller owns the tree and computes parents before their children:
//!
//! ```no_run
//! use td_css::{Origin, StyleSet, HTML_UA_CSS};
//! use td_css::selectors::Element;
//! use td_css::values::{ComputedValue, Length, Property};
//!
//! #[derive(Clone, Copy)]
//! struct Paragraph;
//! impl Element for Paragraph {
//!     fn tag_name(&self) -> &str { "p" }
//!     fn attribute(&self, _: &str) -> Option<&str> { None }
//!     fn parent(&self) -> Option<Self> { None }
//!     fn previous_sibling(&self) -> Option<Self> { None }
//!     fn next_sibling(&self) -> Option<Self> { None }
//!     fn first_child(&self) -> Option<Self> { None }
//!     fn has_text(&self) -> bool { true }
//!     fn is_link(&self) -> bool { false }
//! }
//!
//! let sheets = StyleSet::new(&[
//!     (Origin::UserAgent, HTML_UA_CSS),
//!     (Origin::Author, "p { margin: 2em; font-size: 20px }")
//! ])?;
//! let style = sheets.compute(&Paragraph, None, 16.0, "color: #123")?;
//! assert_eq!(style.font_size(), 20.0);
//! assert_eq!(style.get(Property::MarginTop),
//!            Some(&ComputedValue::Length(Length::Px(40.0))));
//! # Ok::<(), td_css::Error>(())
//! ```
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod calc;
pub mod cascade;
pub mod conditions;
pub mod fonts;
pub mod selectors;
pub mod sharing;
pub mod syntax;
pub mod values;
pub mod variables;

pub use cascade::{ComputeStats, Origin, Refusal, Refused, Sheet, StyleSet, HTML_UA_CSS};
pub use values::{ComputedStyle, ComputedValue, Property};

#[cfg(test)]
mod test_tree;

pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_TOKEN_BYTES: usize = 16 * 1024;
pub const MAX_TOKENS: usize = 131_072;
pub const MAX_NESTING: usize = 32;
pub const MAX_RULES: usize = 8192;
pub const MAX_DECLARATIONS: usize = 32_768;

/// Resource refusal is distinct from recoverable CSS parse errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Limit(&'static str),
    InvalidSelector,
    InvalidContext,
    Memory(td_alloc::BudgetError),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Limit(name) => write!(f, "CSS limit exceeded: {name}"),
            Self::InvalidSelector => f.write_str("unsupported or invalid CSS selector"),
            Self::Memory(error) => write!(f, "CSS allocation refused: {error:?}"),
            Self::InvalidContext => f.write_str("invalid CSS computation context"),
        }
    }
}

impl core::error::Error for Error {}
impl From<td_alloc::BudgetError> for Error {
    fn from(error: td_alloc::BudgetError) -> Self {
        Self::Memory(error)
    }
}
/// Standalone storage ceiling; page callers supply a shared budget instead.
pub const MAX_ALLOCATION_BYTES: usize = 256 * 1024 * 1024;
pub(crate) fn memory() -> Result<td_alloc::Budget, Error> {
    Ok(td_alloc::Budget::with_reservation_limit(
        MAX_ALLOCATION_BYTES + td_alloc::Budget::metadata_bytes(),
        usize::MAX,
    )?)
}

#[cfg(test)]
mod confinement {
    #[test]
    fn standalone_uses_only_owned_allocation_and_math_dependencies() {
        let manifest = include_str!("../Cargo.toml");
        // Spelled with escapes: the recipes' source-closure scanner
        // (recipes/src/source_closure.rs) takes a path key followed by an
        // unescaped quote in a source file for a file it names.
        assert!(manifest.contains("td-alloc = { path = \"../td-alloc\" }"));
        assert!(manifest.contains("td-math = { path = \"../td-math\" }"));
        assert!(!manifest.contains("[dev-dependencies]"));
        let path_dependencies = manifest.lines().filter(|line| line.contains(" = {"));
        assert_eq!(path_dependencies.count(), 2);
        let packages = include_str!("../Cargo.lock")
            .lines()
            .filter_map(|line| line.strip_prefix("name = "));
        assert!(packages.eq(["\"td-alloc\"", "\"td-css\"", "\"td-math\"", "\"td-std\""]));
    }
}
