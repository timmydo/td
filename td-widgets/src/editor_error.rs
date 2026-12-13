//! The text editor's refusals, shared by its core and every adapter that
//! embeds it, with the codes its control transport carries.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidText,
    InvalidPosition,
    InvalidArgument,
    Limit,
    MissingTab,
    StaleRevision,
    Dirty,
    Exhausted,
    Protocol,
    Unavailable,
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidText => "invalid-text",
            Self::InvalidPosition => "invalid-position",
            Self::InvalidArgument => "invalid-argument",
            Self::Limit => "limit",
            Self::MissingTab => "missing-tab",
            Self::StaleRevision => "stale-revision",
            Self::Dirty => "dirty",
            Self::Exhausted => "exhausted",
            Self::Protocol => "protocol",
            Self::Unavailable => "unavailable",
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}

impl core::error::Error for Error {}

/// The toolkit's raster refusals are the editor's own: an argument outside
/// the contract, or a size past a ceiling.
impl From<td_font::prose::GeometryError> for Error {
    fn from(error: td_font::prose::GeometryError) -> Self {
        match error {
            td_font::prose::GeometryError::InvalidArgument => Self::InvalidArgument,
            td_font::prose::GeometryError::Limit => Self::Limit,
        }
    }
}

/// The toolkit's transport refusals are the editor's own two wire errors,
/// so a control parser can `?` through the shared envelope and codecs.
impl From<td_encoding::control::Error> for Error {
    fn from(error: td_encoding::control::Error) -> Self {
        match error {
            td_encoding::control::Error::Protocol => Self::Protocol,
            td_encoding::control::Error::Limit => Self::Limit,
        }
    }
}

/// The editor's codes travel in the toolkit's refusal line unchanged.
impl td_encoding::control::ErrorCode for Error {
    fn code(&self) -> &'static str {
        Error::code(*self)
    }
}

pub type Result<T> = core::result::Result<T, Error>;
