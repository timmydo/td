//! Bounded control replies in caller-owned storage.

use super::{success_len, Error, Result, Success, MAX_FRAME};
use td_std::string::String;

/// Append one complete success line. The frame encoder checks its size.
pub fn append_ok(
    admission: &dyn td_alloc::Reservations,
    out: &mut String,
    id: u64,
    body: &str,
) -> Result<()> {
    let bytes = success_len(id, body.len())?;
    append_line(admission, out, Success { id, body }, bytes)
}

/// Append a repeatable formatted success with at most one growth.
/// Small lines fit in stack scratch on the sizing pass.
pub fn append_display_ok(
    admission: &dyn td_alloc::Reservations,
    out: &mut String,
    id: u64,
    body: impl core::fmt::Display,
) -> Result<()> {
    let line = Success { id, body };
    let mut scratch = [0; 512];
    let bytes = line.measure(&mut scratch)?;
    if let Some(saved) = scratch.get(..bytes) {
        let text = core::str::from_utf8(saved).map_err(|_| Error::Protocol)?;
        return td_alloc::push_str_in(admission, out, text).map_err(|_| Error::Limit);
    }
    append_line(admission, out, line, bytes)
}

/// The caller has counted the prefix and body. Admit one growth at most.
pub(super) fn append_line(
    admission: &dyn td_alloc::Reservations,
    out: &mut String,
    line: Success<impl core::fmt::Display>,
    bytes: usize,
) -> Result<()> {
    td_alloc::reserve_string_in(admission, out, bytes).map_err(|_| Error::Limit)?;
    let fixed = td_alloc::Alloc::new(0);
    td_alloc::write_fmt_in(&fixed, out, format_args!("{line}")).map_err(|_| Error::Limit)
}

/// Write a success line to caller storage. The body owns its formatting
/// costs. A formatting or space failure can leave a prefix in the output.
pub fn ok_into(id: u64, body: impl core::fmt::Display, out: &mut [u8]) -> Result<&str> {
    let line = Success { id, body };
    td_alloc::format_into(out, format_args!("{line}")).map_err(|_| Error::Limit)
}

/// A control payload in caller storage. The bound includes existing bytes.
pub struct Reply<'a> {
    out: &'a mut String,
    limit: usize,
    admission: &'a dyn td_alloc::Reservations,
}

impl<'a> Reply<'a> {
    pub fn new(out: &'a mut String) -> Self {
        static DEFAULT: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
        Self::bounded(out, MAX_FRAME, &DEFAULT)
    }

    pub fn bounded(
        out: &'a mut String,
        limit: usize,
        admission: &'a dyn td_alloc::Reservations,
    ) -> Self {
        Self {
            out,
            limit: limit.min(MAX_FRAME),
            admission,
        }
    }

    fn check_size(&self, additional: usize) -> Result<()> {
        if self
            .out
            .len()
            .checked_add(additional)
            .is_none_or(|n| n > self.limit)
        {
            return Err(Error::Limit);
        }
        Ok(())
    }

    pub fn reserve_bytes(&mut self, additional: usize) -> Result<()> {
        self.check_size(additional)?;
        td_alloc::reserve_string_in(self.admission, self.out, additional).map_err(|_| Error::Limit)
    }

    /// Append one formatted group or restore the prior contents. The caller
    /// owns the cost of formatting its arguments.
    pub fn write_fmt(&mut self, args: core::fmt::Arguments<'_>) -> Result<()> {
        struct Sink<'s, 'a> {
            reply: &'s mut Reply<'a>,
            failed: bool,
        }
        impl core::fmt::Write for Sink<'_, '_> {
            fn write_str(&mut self, text: &str) -> core::fmt::Result {
                if self.failed
                    || self.reply.check_size(text.len()).is_err()
                    || td_alloc::push_str_in(self.reply.admission, self.reply.out, text).is_err()
                {
                    self.failed = true;
                    return Err(core::fmt::Error);
                }
                Ok(())
            }
        }

        self.check_size(0)?;
        let start = self.out.len();
        let mut sink = Sink {
            reply: self,
            failed: false,
        };
        if core::fmt::write(&mut sink, args).is_err() || sink.failed {
            self.out.truncate(start);
            return Err(Error::Limit);
        }
        Ok(())
    }

    /// Reserve one complete group before invoking the callback. Writes
    /// through its writer cannot grow storage. Choose a bound covering
    /// every outcome before performing effects that cannot be rolled back.
    pub fn reserved<E: From<Error>>(
        &mut self,
        bytes: usize,
        body: impl FnOnce(&mut Reply<'_>) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        self.reserve_bytes(bytes)?;
        let end = self.out.len().checked_add(bytes).ok_or(Error::Limit)?;
        self.group(end, body)
    }

    fn group<E>(
        &mut self,
        limit: usize,
        body: impl FnOnce(&mut Reply<'_>) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        let start = self.out.len();
        let mut fields = Reply::bounded(self.out, limit, self.admission);
        body(&mut fields).inspect_err(|_| self.out.truncate(start))
    }

    /// Append a success prefix and its body together. A body error keeps
    /// its type and discards all bytes appended for this reply.
    /// The body cannot swap in a different writer as the rollback target.
    /// ```compile_fail
    /// use td_encoding::control::{Reply, Error};
    /// let (mut a, mut b) = (String::from("x"), String::from("猫"));
    /// let mut other = Reply::new(&mut b);
    /// let _ = Reply::new(&mut a).success(1, |line| {
    ///     core::mem::swap(line, &mut other);
    ///     Err(Error::Limit)
    /// });
    /// ```
    pub fn success<E: From<Error>>(
        &mut self,
        id: u64,
        body: impl FnOnce(&mut Reply<'_>) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        self.group(self.limit, |out| {
            write!(out, "{}", Success { id, body: "" })?;
            body(out)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::control::HexField;

    #[test]
    fn reply_rolls_back_partial_lines_and_respects_spare_capacity() {
        let mut out = String::from("seed");
        let none = td_alloc::Alloc::new(0);
        let mut short = Reply::bounded(&mut out, 3, &none);
        struct Silent;
        impl core::fmt::Display for Silent {
            fn fmt(&self, _: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                Ok(())
            }
        }
        assert_eq!(write!(short, "{Silent}"), Err(Error::Limit));
        let mut line = Reply::bounded(&mut out, MAX_FRAME, &none);
        let result: Result<()> = line.success(1, |line| write!(line, "abc"));
        assert_eq!(result, Err(Error::Limit));
        assert_eq!(out, "seed");
        out.reserve(64);
        let mut line = Reply::bounded(&mut out, 13, &none);
        let result: Result<()> = line.success(1, |line| write!(line, "猫"));
        assert_eq!(result, Err(Error::Limit));
        let result: Result<()> = line.success(2, |line| {
            write!(line, "x")?;
            Err(Error::Protocol)
        });
        assert_eq!(result, Err(Error::Protocol));
        line.success(3, |line| write!(line, "{}", HexField(b"-")))
            .unwrap();
        assert_eq!(out, "seed1\t3\tok\t2d");
    }

    #[test]
    fn reserved_group_admits_before_effects_and_enforces_its_own_bound() {
        let mut out = String::from("seed");
        let none = td_alloc::Alloc::new(0);
        let mut called = false;
        let mut line = Reply::bounded(&mut out, MAX_FRAME, &none);
        let result: Result<()> = line.reserved(100, |_| {
            called = true;
            Ok(())
        });
        assert_eq!(result, Err(Error::Limit));
        assert!(!called);
        assert_eq!(out, "seed");

        let once = td_alloc::Alloc::new(1);
        let mut line = Reply::bounded(&mut out, 104, &once);
        let result: Result<()> = line.reserved(101, |_| {
            called = true;
            Ok(())
        });
        assert_eq!(result, Err(Error::Limit));
        assert!(!called);
        let result: Result<()> = line.reserved(100, |fields| {
            called = true;
            write!(fields, "{}", "a".repeat(100))
        });
        assert_eq!(result, Ok(()));
        assert!(called);
        assert_eq!(out.len(), 104);
        out.truncate(4);
        let mut line = Reply::bounded(&mut out, MAX_FRAME, &none);
        assert_eq!(
            line.reserved(4, |fields| {
                write!(fields, "abc")?;
                write!(fields, "de")
            }),
            Err(Error::Limit)
        );
        assert_eq!(out, "seed");
    }

    #[test]
    fn nested_reservations_share_the_outer_ceiling_and_rollback() {
        let mut out = String::with_capacity(64);
        let none = td_alloc::Alloc::new(0);
        let mut reply = Reply::bounded(&mut out, usize::MAX, &none);
        assert_eq!(reply.reserve_bytes(usize::MAX), Err(Error::Limit));
        let result: Result<()> = reply.reserved(9, |group| {
            group.success(1, |line| {
                assert_eq!(line.reserve_bytes(3), Err(Error::Limit));
                line.reserved(2, |part| write!(part, "é"))
            })
        });
        assert_eq!(result, Ok(()));
        let result: Result<()> =
            reply.reserved(9, |group| group.success(2, |line| write!(line, "猫")));
        assert_eq!(result, Err(Error::Limit));
        assert_eq!(out, "1\t1\tok\té");
    }
    #[test]
    fn success_append_admits_a_whole_line_and_reuses_capacity() {
        let none = td_alloc::Alloc::new(0);
        let mut out = String::from("猫");
        let body = "x".repeat(MAX_FRAME);
        assert_eq!(append_ok(&none, &mut out, 1, &body), Err(Error::Limit));
        assert_eq!(out, "猫");
        append_ok(&td_alloc::Alloc::new(1), &mut out, u64::MAX, &body).unwrap();
        assert_eq!(out, format!("猫1\t{}\tok\t{body}", u64::MAX));
        out.clear();
        append_ok(&none, &mut out, 0, "").unwrap();
        assert_eq!(out, "1\t0\tok\t");
    }
    #[test]
    fn formatted_success_admits_one_line_or_keeps_the_prefix() {
        let none = td_alloc::Alloc::new(0);
        for len in [30, 512, 4096, MAX_FRAME] {
            let body = "x".repeat(len);
            let mut out = String::from("猫");
            assert_eq!(
                append_display_ok(&none, &mut out, u64::MAX, &body),
                Err(Error::Limit)
            );
            assert_eq!(out, "猫");
            let expected = format!("猫1\t{}\tok\t{body}", u64::MAX);
            append_display_ok(&td_alloc::Alloc::new(1), &mut out, u64::MAX, &body).unwrap();
            assert_eq!(out, expected);
            out.truncate("猫".len());
            append_display_ok(&none, &mut out, u64::MAX, &body).unwrap();
            assert_eq!(out, expected);
        }
        let mut out = String::from("prefix");
        let calls = core::cell::Cell::new(0);
        let large = "x".repeat(4096);
        let bad = core::fmt::from_fn(|f| {
            f.write_str(&large)?;
            if calls.replace(1) == 0 {
                Ok(())
            } else {
                Err(core::fmt::Error)
            }
        });
        assert_eq!(
            append_display_ok(&td_alloc::Alloc::new(1), &mut out, 4, bad),
            Err(Error::Limit)
        );
        assert_eq!(out, "prefix");
    }
}
