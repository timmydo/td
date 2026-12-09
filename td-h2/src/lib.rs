//! Bounded HTTP/2 (RFC 9113) frame codec, HPACK (RFC 7541) and client
//! connection over caller storage. `DESIGN.md` states the contract and
//! every bound.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod client;
pub mod frame;
pub mod hpack;

/// An HTTP/2 error code (RFC 9113, "Error Codes"). Unknown codes are kept
/// as received; none of them has a special meaning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErrorCode(pub u32);

impl ErrorCode {
    pub const NO_ERROR: ErrorCode = ErrorCode(0x0);
    pub const PROTOCOL_ERROR: ErrorCode = ErrorCode(0x1);
    pub const INTERNAL_ERROR: ErrorCode = ErrorCode(0x2);
    pub const FLOW_CONTROL_ERROR: ErrorCode = ErrorCode(0x3);
    pub const SETTINGS_TIMEOUT: ErrorCode = ErrorCode(0x4);
    pub const STREAM_CLOSED: ErrorCode = ErrorCode(0x5);
    pub const FRAME_SIZE_ERROR: ErrorCode = ErrorCode(0x6);
    pub const REFUSED_STREAM: ErrorCode = ErrorCode(0x7);
    pub const CANCEL: ErrorCode = ErrorCode(0x8);
    pub const COMPRESSION_ERROR: ErrorCode = ErrorCode(0x9);
    pub const CONNECT_ERROR: ErrorCode = ErrorCode(0xa);
    pub const ENHANCE_YOUR_CALM: ErrorCode = ErrorCode(0xb);
    pub const INADEQUATE_SECURITY: ErrorCode = ErrorCode(0xc);
    pub const HTTP_1_1_REQUIRED: ErrorCode = ErrorCode(0xd);

    /// The code's name, or `UNKNOWN` for one RFC 9113 does not define.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self.0 {
            0x0 => "NO_ERROR",
            0x1 => "PROTOCOL_ERROR",
            0x2 => "INTERNAL_ERROR",
            0x3 => "FLOW_CONTROL_ERROR",
            0x4 => "SETTINGS_TIMEOUT",
            0x5 => "STREAM_CLOSED",
            0x6 => "FRAME_SIZE_ERROR",
            0x7 => "REFUSED_STREAM",
            0x8 => "CANCEL",
            0x9 => "COMPRESSION_ERROR",
            0xa => "CONNECT_ERROR",
            0xb => "ENHANCE_YOUR_CALM",
            0xc => "INADEQUATE_SECURITY",
            0xd => "HTTP_1_1_REQUIRED",
            _ => "UNKNOWN",
        }
    }
}

/// A protocol violation and whom it ends: the whole connection (a GOAWAY
/// carrying `code`), or one stream (an RST_STREAM carrying `code`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Connection {
        code: ErrorCode,
        reason: &'static str,
    },
    Stream {
        stream: u32,
        code: ErrorCode,
        reason: &'static str,
    },
}

impl Error {
    #[must_use]
    pub const fn connection(code: ErrorCode, reason: &'static str) -> Error {
        Error::Connection { code, reason }
    }

    #[must_use]
    pub const fn stream(stream: u32, code: ErrorCode, reason: &'static str) -> Error {
        Error::Stream {
            stream,
            code,
            reason,
        }
    }

    #[must_use]
    pub const fn code(self) -> ErrorCode {
        match self {
            Error::Connection { code, .. } | Error::Stream { code, .. } => code,
        }
    }

    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Error::Connection { reason, .. } | Error::Stream { reason, .. } => reason,
        }
    }
}

/// A caller buffer too small for what was asked to be written into it.
/// Nothing was changed: the caller may retry with a larger buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TooSmall;
