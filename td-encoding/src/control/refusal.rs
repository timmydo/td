//! Parsing hooks and refusals for consumers with their own error codes.

use super::{valid_code, Envelope, Error, ErrorCode, RefusalLine, Result, MAX_REFUSAL};
use td_std::string::String;
use td_std::vec::Vec;

/// A request refused before or after parsing: the recovered ID (zero when
/// the failure came before one was read) and the error whose code the
/// response line carries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refusal<E = Error> {
    pub id: u64,
    pub error: E,
}

impl<E: ErrorCode> Refusal<E> {
    /// `1 ID error CODE HEX`, the diagnostic being the code's own bytes.
    /// If even the error line cannot grow, the empty result fails framing.
    pub fn response(&self) -> String {
        self.response_in(String::new())
    }

    /// Replace the contents of a caller buffer with a refusal or an empty line.
    pub fn response_in(&self, mut out: String) -> String {
        let admission = td_alloc::Alloc::UNLIMITED;
        out.clear();
        if self.append_response(&admission, &mut out).is_err() {
            out.clear();
        }
        out
    }

    /// Append the owned API's line, preserving existing text on refusal.
    pub fn append_response(
        &self,
        admission: &dyn td_alloc::Reservations,
        out: &mut String,
    ) -> Result<()> {
        let code = self.error.code();
        let line = RefusalLine { id: self.id, code };
        if valid_code(code) {
            let mut scratch = [0; MAX_REFUSAL];
            let text = td_alloc::format_into(&mut scratch, format_args!("{line}"))
                .map_err(|_| Error::Limit)?;
            td_alloc::push_str_in(admission, out, text).map_err(|_| Error::Limit)
        } else {
            td_alloc::write_fmt_in(admission, out, format_args!("{line}")).map_err(|_| Error::Limit)
        }
    }

    /// Validate the code before writing. Short storage can contain a prefix.
    pub fn response_into<'a>(&self, out: &'a mut [u8]) -> Result<&'a str> {
        let code = self.error.code();
        if !valid_code(code) {
            return Err(Error::Protocol);
        }
        let line = RefusalLine { id: self.id, code };
        td_alloc::format_into(out, format_args!("{line}")).map_err(|_| Error::Limit)
    }
}

/// A request type the worker parses on its own thread, before any consumer
/// state is touched. The refusal is complete: its response line is written
/// back without consulting the consumer.
pub trait Parse: Sized + Send + 'static {
    type Error: ErrorCode;
    fn parse(payload: &[u8]) -> core::result::Result<Self, Refusal<Self::Error>>;

    /// Apply the same checks as `parse`, optionally retaining the wire buffer.
    fn parse_owned(payload: Vec<u8>) -> core::result::Result<Self, Refusal<Self::Error>> {
        Self::parse(&payload)
    }
}

/// Lift the shared grammar's refusal into the consumer's error type.
pub fn envelope_as<E: From<Error>>(input: &[u8]) -> core::result::Result<Envelope<'_>, Refusal<E>> {
    super::envelope(input).map_err(|(id, error)| Refusal {
        id,
        error: error.into(),
    })
}

/// Replace the previous reply. A returned error replaces even a partial
/// success with a refusal under the recovered ID. An empty reply on storage
/// failure tells the transport to stop.
pub fn respond_into<E: From<Error> + ErrorCode>(
    input: &[u8],
    out: &mut String,
    respond: impl FnOnce(Envelope<'_>, &mut String) -> core::result::Result<(), E>,
) {
    out.clear();
    let result = envelope_as::<E>(input).and_then(|line| {
        let id = line.id;
        respond(line, out).map_err(|error| Refusal { id, error })
    });
    if let Err(refusal) = result {
        *out = refusal.response_in(core::mem::take(out));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn refusal_storage_covers_the_longest_line_and_checks_the_code() {
        struct Code(&'static str);
        impl ErrorCode for Code {
            fn code(&self) -> &'static str {
                self.0
            }
        }
        let mut out = [0; MAX_REFUSAL];
        let refusal = Refusal {
            id: u64::MAX,
            error: Code("0123456789abcdef0123456789abcdef"),
        };
        assert_eq!(refusal.response_into(&mut out).unwrap(), refusal.response());
        assert_eq!(refusal.response().len(), MAX_REFUSAL);
        assert_eq!(
            refusal.response_into(out.get_mut(..MAX_REFUSAL - 1).unwrap()),
            Err(Error::Limit)
        );
        let invalid = Refusal {
            id: 1,
            error: Code("not valid"),
        };
        assert_eq!(invalid.response_into(&mut out), Err(Error::Protocol));
        assert_eq!(
            invalid.response(),
            "1\t1\terror\tnot valid\t6e6f742076616c6964"
        );
    }
    #[test]
    fn refusal_growth_preserves_prefix_and_fails_closed_without_storage() {
        let refusal = Refusal {
            id: 1234,
            error: Error::Limit,
        };
        let none = td_alloc::Alloc::new(0);
        let mut out = String::new();
        assert_eq!(refusal.append_response(&none, &mut out), Err(Error::Limit));
        assert!(out.is_empty());
        let mut out = String::from("prefix");
        assert_eq!(refusal.append_response(&none, &mut out), Err(Error::Limit));
        assert_eq!(out, "prefix");
        out.reserve(MAX_REFUSAL);
        refusal.append_response(&none, &mut out).unwrap();
        assert_eq!(out, format!("prefix{}", refusal.response()));
    }

    #[test]
    fn refusal_reuses_storage_and_retains_a_recovered_id() {
        let mut out = String::with_capacity(MAX_REFUSAL);
        let ptr = out.as_ptr();
        for (bytes, id) in [(b"1\t99".as_slice(), 99), (b"1\t99\t\n", 0)] {
            let refusal = envelope_as::<Error>(bytes).err().unwrap();
            out = refusal.response_in(out);
            assert_eq!(out, format!("1\t{id}\terror\tprotocol\t70726f746f636f6c"));
            assert_eq!(out.as_ptr(), ptr);
        }
    }

    #[test]
    fn envelope_failure_skips_dispatch_and_late_failure_replaces_partial_text() {
        let mut out = String::with_capacity(MAX_REFUSAL);
        let ptr = out.as_ptr();
        let mut calls = 0;
        for (payload, expected) in [
            ("1\t7\tstate", "1\t7\tok\tready"),
            ("1\t8\tbad\n", "1\t0\terror\tprotocol\t70726f746f636f6c"),
            ("1\t9", "1\t9\terror\tprotocol\t70726f746f636f6c"),
            ("1\t10\tlate", "1\t10\terror\tlimit\t6c696d6974"),
        ] {
            respond_into(payload.as_bytes(), &mut out, |line, out| {
                calls += 1;
                assert!(out.is_empty());
                crate::control::append_ok(&td_alloc::Alloc::new(0), out, line.id, "ready")?;
                if line.name == "late" {
                    return Err(Error::Limit);
                }
                Ok(())
            });
            assert_eq!(out, expected);
            assert_eq!(out.as_ptr(), ptr);
        }
        assert_eq!(calls, 2);
    }
}
