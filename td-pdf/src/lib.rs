//! td's PDF reader (DESIGN.md): a document's bytes in, its objects,
//! streams and pages out, every count, depth, byte and unit of work
//! bounded. It opens no file, starts no thread and reads no clock.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod cmap;
mod colour;
mod composite;
mod content;
mod device;
mod document;
mod filter;
mod function;
mod image;
mod lex;
mod security;
pub use security::{Authenticate, Credentials, FileKey};
mod shading;
mod store;
mod text;
mod type1;
mod xref;

use core::sync::atomic::{AtomicBool, Ordering};

pub use device::{
    Area, Device, Face, FillRule, Glyph, GlyphSource, Image, Line, LineCap, LineJoin, Matrix,
    Missing, Rgba, Segment, Shading, ShadingKind,
};
pub use document::{Decoded, Document, Page, Rect};
pub use filter::ImageFilter;
pub use store::{Array, Dict, Object, Ref, Stream, Value};

/// The largest document read. Offsets into one are held in 32 bits, and a
/// caller holds it whole: its own limit is what its machine can spare.
pub const MAX_INPUT: usize = 1 << 30;
/// ISO 32000-2 Annex C's limit on indirect objects.
pub const MAX_OBJECTS: u32 = 8_388_607;
/// Arrays and dictionaries within one object.
pub const MAX_NESTING: usize = 64;
/// Cross-reference sections followed through `/Prev` and `/XRefStm`.
pub const MAX_XREF_SECTIONS: usize = 256;
/// Filters on one stream.
pub const MAX_FILTERS: usize = 8;
/// One stream's decoded bytes, whatever the caller's limit.
pub const MAX_STREAM: usize = 256 << 20;
/// Pages in the page tree.
pub const MAX_PAGES: usize = 1 << 20;
/// Page-tree levels.
pub const MAX_TREE_DEPTH: usize = 64;
/// References followed within one another while resolving an object (a
/// stream's indirect `/Length`, an object stream's container).
pub const MAX_RESOLVE_DEPTH: usize = 8;
/// `q` nesting on one page.
pub const MAX_GSTATE: usize = 256;
/// Form XObjects, Type 3 glyphs and tiling patterns within one another.
pub const MAX_FORM_DEPTH: usize = 12;
/// One operator's top-level operands.
pub const MAX_OPERANDS: usize = 64;
/// Colour spaces within one another (Indexed, Separation, DeviceN,
/// ICCBased's alternate).
pub const MAX_COLOR_DEPTH: usize = 4;
/// Functions within one another (type 3 stitching, arrays).
pub const MAX_FUNCTION_DEPTH: usize = 8;
/// A type 4 calculator's operand stack, as ISO 32000-2 Annex C gives.
pub const MAX_CALC_STACK: usize = 100;
/// Operators one type 4 evaluation runs.
pub const MAX_CALC_STEPS: usize = 4096;
/// Fonts one page holds read at once.
pub const MAX_FONTS: usize = 256;
/// Transparency groups open at once.
pub const MAX_GROUPS: usize = 4;
/// Tiling-pattern cells painted for one fill.
pub const MAX_TILES: usize = 65_536;

/// Why a document, object or stream was refused. Allocation-free.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A budget charge or reservation was refused.
    Resources,
    /// The caller's work allowance ran out.
    Work,
    /// The caller's cancel flag was set.
    Cancelled,
    /// No `%PDF-` header in the first 1024 bytes.
    NotPdf,
    /// The cross-reference could not be read or repaired, or there is no
    /// catalog.
    Structure,
    /// The encryption handler is unavailable or the encrypted data is invalid.
    Encrypted,
    Password,
    /// An object that does not parse.
    Syntax,
    /// A fixed bound of this crate was passed.
    Bound(Bound),
    /// A stream's filter chain could not be decoded.
    Filter(FilterError),
}

impl Error {
    /// Whether this error is the caller's bound rather than the
    /// document's: lenient reading that recovers from a document's fault
    /// passes these on.
    pub fn is_fatal(self) -> bool {
        matches!(self, Self::Resources | Self::Work | Self::Cancelled)
    }

    /// Whether reading stops here: the caller's bound, or a document
    /// found to be encrypted, which no lenient reading may pass.
    pub(crate) fn stops(self) -> bool {
        self.is_fatal() || matches!(self, Self::Encrypted | Self::Password)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Resources => f.write_str("not enough memory for the document"),
            Self::Work => f.write_str("the document took more work than allowed"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::NotPdf => f.write_str("not a PDF document"),
            Self::Structure => f.write_str("the document's structure could not be read"),
            Self::Encrypted => f.write_str("unsupported or damaged encrypted PDF"),
            Self::Password => f.write_str("document password required"),
            Self::Syntax => f.write_str("an object in the document does not parse"),
            Self::Bound(bound) => write!(f, "the document passes td-pdf's bound on {bound}"),
            Self::Filter(error) => write!(f, "a stream could not be decoded: {error}"),
        }
    }
}

/// A fixed bound of this crate, named where it stops an operation.
/// `XrefSections` and `ResolveDepth` are met inside reading and recovered
/// from there, by repair and by reading the reference as null; a stream
/// past `MAX_STREAM` is `FilterError::Limit`, and a page tree past
/// `MAX_TREE_DEPTH` is read to that depth.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bound {
    Input,
    Objects,
    Nesting,
    XrefSections,
    Filters,
    Pages,
    ResolveDepth,
}

impl core::fmt::Display for Bound {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Input => "input size",
            Self::Objects => "object count",
            Self::Nesting => "object nesting",
            Self::XrefSections => "cross-reference sections",
            Self::Filters => "filters on a stream",
            Self::Pages => "page count",
            Self::ResolveDepth => "reference depth",
        })
    }
}

/// Why a filter chain was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterError {
    /// A filter name this crate does not read.
    Unknown,
    /// `/Crypt`, which comes only with encryption.
    Crypt,
    /// Data in another file (`/F`), which this crate never reads.
    External,
    /// The filter's data is malformed.
    Corrupt(&'static str),
    /// The decoded bytes passed the caller's limit.
    Limit,
}

impl core::fmt::Display for FilterError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unknown => f.write_str("unknown filter"),
            Self::Crypt => f.write_str("encrypted stream"),
            Self::External => f.write_str("stream data in another file"),
            Self::Corrupt(what) => write!(f, "corrupt {what} data"),
            Self::Limit => f.write_str("decoded data past its limit"),
        }
    }
}

impl From<td_alloc::BudgetError> for Error {
    fn from(_: td_alloc::BudgetError) -> Self {
        Self::Resources
    }
}

impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Self::Resources
    }
}

/// The caller's work allowance and cancel flag for one operation.
pub struct Effort<'c> {
    left: u64,
    cancel: &'c AtomicBool,
}

impl<'c> Effort<'c> {
    pub fn new(work: u64, cancel: &'c AtomicBool) -> Self {
        Self { left: work, cancel }
    }

    /// The work not yet spent.
    pub fn left(&self) -> u64 {
        self.left
    }

    pub fn charge(&mut self, units: u64) -> Result<(), Error> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        self.left = self.left.checked_sub(units).ok_or(Error::Work)?;
        Ok(())
    }

    /// `units` for a length, which no slice in memory takes past `u64`.
    pub(crate) fn charge_len(&mut self, len: usize) -> Result<(), Error> {
        self.charge(u64::try_from(len).unwrap_or(u64::MAX))
    }
}

#[cfg(test)]
mod tests;
