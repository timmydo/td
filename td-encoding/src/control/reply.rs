//! Bounded control replies in caller-owned storage.

use super::{Error, Result, Success, MAX_FRAME};
use td_std::string::String;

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
}
