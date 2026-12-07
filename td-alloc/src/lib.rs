#![forbid(unsafe_code)]
//! Fallible growth of std collections, with allocation-free errors.
//! Callers retain their own size/work limits. These helpers do not make
//! allocations inside user callbacks, element destructors or Display fallible.

use std::cell::Cell;
use std::fmt;

/// Capacity overflow, allocator refusal, or scoped reservation refusal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("buffer allocation refused")
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Copy)]
struct Admission {
    left: usize,
    used: usize,
}
thread_local! {
    static ADMISSION: Cell<Option<Admission>> = const { Cell::new(None) };
}

/// Run with at most `limit` new reservation attempts on this thread.
/// Existing capacity costs nothing. Nested scopes cannot replenish an outer
/// allowance; unwinding restores it with successful admissions charged.
/// This is an operation budget and failure-injection seam, not a heap limit:
/// it counts only requests through this instance's scoped reservation policy.
pub fn with_reservation_limit<T>(limit: usize, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Admission>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ADMISSION.with(|cell| {
                let used = cell.get().map_or(0, |a| a.used);
                cell.set(self.0.map(|a| Admission {
                    left: a.left.saturating_sub(used),
                    used: a.used.saturating_add(used),
                }));
            });
        }
    }
    let previous = ADMISSION.with(|cell| {
        let previous = cell.get();
        cell.set(Some(Admission {
            left: previous.map_or(limit, |a| a.left.min(limit)),
            used: 0,
        }));
        previous
    });
    let _restore = Restore(previous);
    run()
}

pub(crate) fn admit() -> Result<(), Error> {
    ADMISSION.with(|cell| {
        if let Some(mut a) = cell.get() {
            a.left = a.left.checked_sub(1).ok_or(Error)?;
            a.used = a.used.saturating_add(1);
            cell.set(Some(a));
        }
        Ok(())
    })
}

/// An operation's allowance of capacity-growing allocation attempts.
pub struct Alloc(core::sync::atomic::AtomicUsize);

impl Alloc {
    pub const UNLIMITED: Self = Self::new(usize::MAX);

    /// A finite allowance, or unlimited for `usize::MAX`.
    pub const fn new(attempts: usize) -> Self {
        Self(core::sync::atomic::AtomicUsize::new(attempts))
    }
}

/// Admission before an allocator request. Spare capacity costs nothing.
pub trait Reservations {
    fn admit_allocation(&self) -> Result<(), Error>;
}

pub fn reserve_vec<T>(
    admission: &(impl Reservations + ?Sized),
    out: &mut Vec<T>,
    additional: usize,
) -> Result<(), Error> {
    if additional > out.capacity().saturating_sub(out.len()) {
        admission.admit_allocation()?;
        out.try_reserve(additional).map_err(|_| Error)?;
    }
    Ok(())
}

pub fn reserve_vec_exact<T>(
    admission: &(impl Reservations + ?Sized),
    out: &mut Vec<T>,
    additional: usize,
) -> Result<(), Error> {
    if additional > out.capacity().saturating_sub(out.len()) {
        admission.admit_allocation()?;
        out.try_reserve_exact(additional).map_err(|_| Error)?;
    }
    Ok(())
}

impl Alloc {
    // An ancestor can refuse after this allowance admits. Restore this
    // attempt only if the request never reached the allocator.
    pub(super) fn admit_with(
        &self,
        ancestors: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        use core::sync::atomic::Ordering::Relaxed;
        if self.0.load(Relaxed) == usize::MAX {
            return ancestors();
        }
        self.0
            .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
            .map_err(|_| Error)?;
        if let Err(error) = ancestors() {
            self.0.fetch_add(1, Relaxed);
            return Err(error);
        }
        Ok(())
    }
}

impl Reservations for Alloc {
    fn admit_allocation(&self) -> Result<(), Error> {
        self.admit_with(|| Ok(()))
    }
}

/// Admission for callers that still own a thread-scoped reservation limit.
pub struct ScopedReservations;

impl Reservations for ScopedReservations {
    fn admit_allocation(&self) -> Result<(), Error> {
        admit()
    }
}

/// Reserve using amortized growth. Existing contents survive refusal.
pub fn reserve<T>(out: &mut Vec<T>, additional: usize) -> Result<(), Error> {
    reserve_vec(&ScopedReservations, out, additional)
}

pub fn reserve_exact<T>(out: &mut Vec<T>, additional: usize) -> Result<(), Error> {
    reserve_vec_exact(&ScopedReservations, out, additional)
}

pub fn with_capacity<T>(capacity: usize) -> Result<Vec<T>, Error> {
    with_capacity_in(&ScopedReservations, capacity)
}

pub fn with_capacity_in<T>(
    admission: &(impl Reservations + ?Sized),
    capacity: usize,
) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    reserve_vec_exact(admission, &mut out, capacity)?;
    Ok(out)
}

/// Copies values directly; never invokes a user-defined Clone implementation.
pub fn filled<T: Copy>(len: usize, value: T) -> Result<Vec<T>, Error> {
    filled_vec(&ScopedReservations, len, value)
}

pub fn filled_vec<T: Copy>(
    admission: &(impl Reservations + ?Sized),
    len: usize,
    value: T,
) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    reserve_vec_exact(admission, &mut out, len)?;
    out.resize_with(len, || value);
    Ok(out)
}

pub fn copy<T: Copy>(source: &[T]) -> Result<Vec<T>, Error> {
    copy_vec(&ScopedReservations, source)
}

pub fn copy_vec<T: Copy>(
    admission: &(impl Reservations + ?Sized),
    source: &[T],
) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    reserve_vec_exact(admission, &mut out, source.len())?;
    for &value in source {
        out.push(value);
    }
    Ok(out)
}

/// The supplied element is dropped on refusal; its destructor is the
/// caller's responsibility, just as constructing the element is.
pub fn push<T>(out: &mut Vec<T>, value: T) -> Result<(), Error> {
    push_in(&ScopedReservations, out, value)
}

pub fn push_in<T>(
    admission: &(impl Reservations + ?Sized),
    out: &mut Vec<T>,
    value: T,
) -> Result<(), Error> {
    reserve_vec(admission, out, 1)?;
    out.push(value);
    Ok(())
}

pub fn extend_from_slice<T: Copy>(out: &mut Vec<T>, source: &[T]) -> Result<(), Error> {
    extend_from_slice_in(&ScopedReservations, out, source)
}

pub fn extend_from_slice_in<T: Copy>(
    admission: &(impl Reservations + ?Sized),
    out: &mut Vec<T>,
    source: &[T],
) -> Result<(), Error> {
    reserve_vec(admission, out, source.len())?;
    for &value in source {
        out.push(value);
    }
    Ok(())
}

/// Resize under the caller's allowance. Truncation and spare capacity are free.
pub fn resize_in<T: Copy>(
    admission: &(impl Reservations + ?Sized),
    out: &mut Vec<T>,
    len: usize,
    value: T,
) -> Result<(), Error> {
    reserve_vec_exact(admission, out, len.saturating_sub(out.len()))?;
    out.resize_with(len, || value);
    Ok(())
}

/// Append to the queue, consulting the caller only when it needs to grow.
pub fn push_back<T>(
    admission: &(impl Reservations + ?Sized),
    out: &mut std::collections::VecDeque<T>,
    value: T,
) -> Result<(), Error> {
    if out.len() == out.capacity() {
        admission.admit_allocation()?;
        out.try_reserve(1).map_err(|_| Error)?;
    }
    out.push_back(value);
    Ok(())
}

pub fn reserve_string(out: &mut String, additional: usize) -> Result<(), Error> {
    reserve_string_in(&ScopedReservations, out, additional)
}

pub fn reserve_string_in(
    admission: &(impl Reservations + ?Sized),
    out: &mut String,
    additional: usize,
) -> Result<(), Error> {
    if additional > out.capacity().saturating_sub(out.len()) {
        admission.admit_allocation()?;
        out.try_reserve(additional).map_err(|_| Error)?;
    }
    Ok(())
}

pub fn push_str(out: &mut String, value: &str) -> Result<(), Error> {
    push_str_in(&ScopedReservations, out, value)
}

pub fn push_str_in(
    admission: &(impl Reservations + ?Sized),
    out: &mut String,
    value: &str,
) -> Result<(), Error> {
    reserve_string_in(admission, out, value.len())?;
    out.push_str(value);
    Ok(())
}

pub fn string(value: &str) -> Result<String, Error> {
    string_in(&ScopedReservations, value)
}

pub fn string_in(admission: &(impl Reservations + ?Sized), value: &str) -> Result<String, Error> {
    let mut out = String::new();
    push_str_in(admission, &mut out, value)?;
    Ok(out)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FormatError {
    Allocation,
    Display,
}
impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Allocation => "text allocation refused",
            Self::Display => "value formatting failed",
        })
    }
}
impl std::error::Error for FormatError {}

/// Format directly into a caller's UTF-8 scratch space. On failure the buffer
/// can contain a prefix. Only a successful call returns usable text.
pub fn format_into<'a>(
    storage: &'a mut [u8],
    args: fmt::Arguments<'_>,
) -> Result<&'a str, fmt::Error> {
    struct SliceWriter<'a> {
        storage: &'a mut [u8],
        used: usize,
        full: bool,
    }
    impl fmt::Write for SliceWriter<'_> {
        fn write_str(&mut self, value: &str) -> fmt::Result {
            if self.full {
                return Err(fmt::Error);
            }
            let Some(slot) = self
                .storage
                .get_mut(self.used..)
                .and_then(|rest| rest.get_mut(..value.len()))
            else {
                self.full = true;
                return Err(fmt::Error);
            };
            slot.copy_from_slice(value.as_bytes());
            self.used += value.len();
            Ok(())
        }
    }
    let mut writer = SliceWriter {
        storage,
        used: 0,
        full: false,
    };
    fmt::write(&mut writer, args)?;
    if writer.full {
        return Err(fmt::Error);
    }
    core::str::from_utf8(writer.storage.get(..writer.used).ok_or(fmt::Error)?)
        .map_err(|_| fmt::Error)
}

/// Formats into fallibly grown storage. Display implementations must themselves
/// be allocation-free (as primitive values and td's small error enums are).
pub fn format(args: fmt::Arguments<'_>) -> Result<String, FormatError> {
    format_in(&ScopedReservations, args)
}

pub fn format_in(
    admission: &(impl Reservations + ?Sized),
    args: fmt::Arguments<'_>,
) -> Result<String, FormatError> {
    let mut text = String::new();
    write_fmt_in(admission, &mut text, args)?;
    Ok(text)
}

/// Append formatted text to caller storage, retaining capacity and restoring
/// the original contents if formatting fails or unwinds.
pub fn write_fmt_in(
    admission: &(impl Reservations + ?Sized),
    text: &mut String,
    args: fmt::Arguments<'_>,
) -> Result<(), FormatError> {
    struct Writer<'a, P: ?Sized> {
        admission: &'a P,
        text: &'a mut String,
        keep: usize,
        allocation_failed: bool,
    }
    impl<P: Reservations + ?Sized> fmt::Write for Writer<'_, P> {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            if self.allocation_failed || push_str_in(self.admission, self.text, text).is_err() {
                self.allocation_failed = true;
                return Err(fmt::Error);
            }
            Ok(())
        }
    }
    impl<P: ?Sized> Drop for Writer<'_, P> {
        fn drop(&mut self) {
            self.text.truncate(self.keep);
        }
    }
    let mut writer = Writer {
        admission,
        keep: text.len(),
        text,
        allocation_failed: false,
    };
    let formatted = fmt::write(&mut writer, args);
    if writer.allocation_failed {
        Err(FormatError::Allocation)
    } else if formatted.is_err() {
        Err(FormatError::Display)
    } else {
        writer.keep = writer.text.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    #[test]
    fn fixed_formatting_requires_a_complete_result_and_no_reservations() {
        struct IgnoreFull;
        impl fmt::Display for IgnoreFull {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a")?;
                let _ = f.write_str("over");
                let _ = f.write_str("x");
                Ok(())
            }
        }
        struct Reject;
        impl fmt::Display for Reject {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        with_reservation_limit(0, || {
            let mut bytes = [0xff; 3];
            assert_eq!(format_into(&mut bytes, format_args!("a")), Ok("a"));
            assert_eq!(format_into(&mut bytes, format_args!("é{}", 2)), Ok("é2"));
            assert!(format_into(&mut bytes, format_args!("{}", IgnoreFull)).is_err());
            assert!(format_into(&mut bytes, format_args!("{}", Reject)).is_err());
            assert_eq!(format_into(&mut [], format_args!("")), Ok(""));
            assert!(format_into(&mut [], format_args!("x")).is_err());
        });
    }

    #[test]
    fn an_empty_vector_spends_one_attempt_only_for_backing_storage() {
        let one = Alloc::new(1);
        let admission: &dyn Reservations = &one;
        with_reservation_limit(0, || {
            assert!(with_capacity_in::<()>(admission, usize::MAX).is_ok());
            assert!(with_capacity_in::<u8>(admission, 0).is_ok());
            let v = with_capacity_in::<u8>(admission, 4).unwrap();
            assert!(v.is_empty() && v.capacity() >= 4);
            assert_eq!(with_capacity_in::<u8>(admission, 1), Err(Error));
        });
        let one = Alloc::new(1);
        assert_eq!(with_capacity_in::<u16>(&one, usize::MAX), Err(Error));
        assert_eq!(with_capacity_in::<u8>(&one, 1), Err(Error));
    }

    #[test]
    fn caller_owned_push_and_string_charge_only_growth() {
        with_reservation_limit(0, || {
            let none = Alloc::new(0);
            let one = Alloc::new(1);
            let mut values = Vec::new();
            assert_eq!(push_in(&none, &mut values, 1u8), Err(Error));
            reserve_vec_exact(&one, &mut values, 2).unwrap();
            push_in(&none, &mut values, 1u8).unwrap();
            push_in(&none, &mut values, 2u8).unwrap();
            assert_eq!(values, [1, 2]);
            assert_eq!(push_in(&none, &mut Vec::new(), ()), Ok(()));
            assert_eq!(string_in(&none, "").unwrap(), "");
            assert_eq!(string_in(&none, "é"), Err(Error));
            assert_eq!(string_in(&Alloc::new(1), "é").unwrap(), "é");
        });
    }

    #[test]
    fn explicit_string_growth_preserves_text_on_refusal() {
        with_reservation_limit(0, || {
            let policy = Alloc::new(1);
            let mut text = String::new();
            reserve_string_in(&policy, &mut text, 8).unwrap();
            push_str_in(&policy, &mut text, "abc").unwrap();
            let more = text.capacity();
            assert_eq!(reserve_string_in(&policy, &mut text, more), Err(Error));
            let overflow = Alloc::new(1);
            assert_eq!(
                reserve_string_in(&overflow, &mut text, usize::MAX),
                Err(Error)
            );
            assert_eq!(overflow.admit_allocation(), Err(Error));
            assert_eq!(text, "abc");
        });
    }

    #[test]
    fn explicit_attempts_are_shared_without_using_the_thread_scope() {
        let policy = Alloc::new(1);
        let mut bytes = Vec::<u8>::new();
        with_reservation_limit(0, || {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| reserve_vec_exact(&policy, &mut bytes, 4))
                    .join()
                    .unwrap()
                    .unwrap();
            });
            reserve_vec_exact(&policy, &mut bytes, 4).unwrap();
            let more = bytes.capacity() + 1;
            assert_eq!(reserve_vec_exact(&policy, &mut bytes, more), Err(Error));
            assert!(reserve_vec_exact(&Alloc::UNLIMITED, &mut bytes, more).is_ok());
            let copies = Alloc::new(2);
            assert_eq!(copy_vec(&copies, b"ab").unwrap(), b"ab");
            assert_eq!(filled_vec(&copies, 2, 7).unwrap(), [7, 7]);
            assert_eq!(copy_vec(&copies, b"a"), Err(Error));
            assert_eq!(filled_vec(&copies, 1, 7), Err(Error));
            assert_eq!(filled(1, 0u8), Err(Error));
        });
        let overflow = Alloc::new(1);
        assert_eq!(
            reserve_vec(&overflow, &mut Vec::<u64>::new(), usize::MAX),
            Err(Error)
        );
        assert_eq!(overflow.admit_allocation(), Err(Error));
    }

    #[test]
    fn resizing_uses_the_caller_only_for_new_capacity() {
        with_reservation_limit(0, || {
            let one = Alloc::new(1);
            let policy: &dyn Reservations = &one;
            let mut bytes = Vec::new();
            resize_in(policy, &mut bytes, 8, 7u8).unwrap();
            let too_many = bytes.capacity() + 1;
            assert_eq!(resize_in(policy, &mut bytes, too_many, 0), Err(Error));
            assert_eq!(bytes, [7; 8]);
            resize_in(policy, &mut bytes, 3, 0).unwrap();
            resize_in(policy, &mut bytes, 5, 1).unwrap();
            assert_eq!(bytes, [7, 7, 7, 1, 1]);
            resize_in(policy, &mut Vec::new(), 4, ()).unwrap();

            let overflow = Alloc::new(1);
            assert_eq!(resize_in(&overflow, &mut bytes, usize::MAX, 0), Err(Error));
            assert_eq!(bytes, [7, 7, 7, 1, 1]);
            assert_eq!(overflow.admit_allocation(), Err(Error));
        });
    }

    #[test]
    fn capacity_and_admission_failures_preserve_contents() {
        let mut bytes = copy(b"abc").unwrap();
        assert_eq!(reserve_exact(&mut bytes, usize::MAX), Err(Error));
        assert_eq!(bytes, b"abc");
        with_reservation_limit(0, || {
            let additional = bytes.capacity() + 1;
            assert_eq!(reserve(&mut bytes, additional), Err(Error));
            assert_eq!(filled(1, 0u8), Err(Error));
            assert_eq!(string("hello"), Err(Error));
            assert_eq!(format(format_args!("{}", 42)), Err(FormatError::Allocation));
        });
        assert_eq!(bytes, b"abc");
        push(&mut bytes, b'd').unwrap();
        assert_eq!(bytes, b"abcd");
    }

    #[test]
    fn spare_capacity_and_zero_sized_types_do_not_allocate() {
        let mut bytes = with_capacity(8).unwrap();
        with_reservation_limit(0, || {
            push(&mut bytes, 1u8).unwrap();
            extend_from_slice(&mut bytes, &[2, 3]).unwrap();
            resize_in(&Alloc::new(0), &mut bytes, 8, 4).unwrap();
            resize_in(&Alloc::new(0), &mut bytes, 1, 0).unwrap();
            let mut zst = Vec::new();
            push(&mut zst, ()).unwrap();
            assert_eq!(zst.len(), 1);
        });
        assert_eq!(bytes, [1]);
    }

    #[test]
    fn nested_scopes_charge_the_outer_scope_and_unwinding_restores_it() {
        with_reservation_limit(2, || {
            with_reservation_limit(100, || {
                filled(1, 1u8).unwrap();
            });
            let failed = std::panic::catch_unwind(|| {
                with_reservation_limit(1, || {
                    filled(1, 1u8).unwrap();
                    panic!("exercise scope cleanup");
                })
            });
            assert!(failed.is_err());
            assert_eq!(filled(1, 1u8), Err(Error));
        });
        assert_eq!(filled(1, 1u8).unwrap(), [1]);
    }

    #[test]
    fn explicit_copy_and_format_spend_only_growth_attempts() {
        struct Retry;
        impl fmt::Display for Retry {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                let _ = out.write_str("first");
                let _ = out.write_str("retry");
                Ok(())
            }
        }
        let one = Alloc::new(1);
        let policy: &dyn Reservations = &one;
        with_reservation_limit(0, || {
            let mut bytes = Vec::new();
            reserve_vec_exact(policy, &mut bytes, 2).unwrap();
            extend_from_slice_in(policy, &mut bytes, &[1, 2]).unwrap();
            let full = vec![3; bytes.capacity()];
            assert_eq!(extend_from_slice_in(policy, &mut bytes, &full), Err(Error));
            assert_eq!(bytes, [1, 2]);
            assert_eq!(
                format_in(policy, format_args!("{Retry}")),
                Err(FormatError::Allocation)
            );
            assert_eq!(format_in(&Alloc::new(1), format_args!("ok")).unwrap(), "ok");
        });
    }

    #[test]
    fn formatting_into_reserved_storage_rolls_back_partial_appends() {
        struct Pieces(&'static str);
        impl fmt::Display for Pieces {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("λ")?;
                match self.0 {
                    "refuse" => {
                        let _ = out.write_str("too large for the remaining capacity");
                        Ok(())
                    }
                    "error" => Err(fmt::Error),
                    "unwind" => panic!("interrupted Display"),
                    _ => Ok(()),
                }
            }
        }
        let none = Alloc::new(0);
        let mut out = String::from("pré");
        out.reserve_exact(2);
        let capacity = out.capacity();
        for (why, error) in [
            ("refuse", FormatError::Allocation),
            ("error", FormatError::Display),
        ] {
            assert_eq!(
                write_fmt_in(&none, &mut out, format_args!("{}", Pieces(why))),
                Err(error)
            );
            assert_eq!(out, "pré");
        }
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = write_fmt_in(&none, &mut out, format_args!("{}", Pieces("unwind")));
        }))
        .is_err());
        assert_eq!(out, "pré");
        with_reservation_limit(0, || {
            write_fmt_in(&none, &mut out, format_args!("{}", Pieces("ok")))
        })
        .unwrap();
        assert_eq!(out, "préλ");
        assert_eq!(out.capacity(), capacity);

        let mut full = "x".repeat(capacity);
        while full.len() < full.capacity() {
            full.push('x');
        }
        let prefix = full.clone();
        let one = Alloc::new(1);
        with_reservation_limit(0, || {
            assert_eq!(
                write_fmt_in(&one, &mut full, format_args!("{}", Pieces("error"))),
                Err(FormatError::Display)
            );
            assert_eq!(full, prefix);
            assert!(full.capacity() >= prefix.len() + "λ".len());
            assert_eq!(one.admit_allocation(), Err(Error));
            write_fmt_in(&none, &mut full, format_args!("{}", Pieces("ok"))).unwrap();
        });
        assert_eq!(full, format!("{prefix}λ"));
    }

    #[test]
    fn formatting_reports_the_origin_of_failure() {
        struct Bad;
        impl fmt::Display for Bad {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        assert_eq!(format(format_args!("{Bad}")), Err(FormatError::Display));
        assert_eq!(format(format_args!("{} {}", "λ", 42)).unwrap(), "λ 42");
    }

    #[test]
    #[allow(clippy::non_canonical_clone_impl)]
    fn copy_helpers_never_invoke_user_clone() {
        #[derive(Copy)]
        struct Value;
        impl Clone for Value {
            fn clone(&self) -> Self {
                panic!("Clone must not run")
            }
        }
        let mut values = filled(2, Value).unwrap();
        resize_in(&Alloc::new(0), &mut values, 3, Value).unwrap();
        extend_from_slice(&mut values, &[Value]).unwrap();
        assert_eq!(copy(&values).unwrap().len(), 4);
    }

    #[test]
    fn queues_and_thread_scopes_refuse_independently() {
        let mut queue = std::collections::VecDeque::new();
        let none = Alloc::new(0);
        let one = Alloc::new(1);
        with_reservation_limit(0, || {
            assert_eq!(push_back(&none, &mut queue, 3), Err(Error));
            push_back(&one, &mut queue, 3).unwrap();
            let slots = queue.capacity();
            for i in 1..slots {
                push_back(&none, &mut queue, i).unwrap();
            }
            assert_eq!(push_back(&one, &mut queue, 42), Err(Error));
            assert_eq!(queue.pop_front(), Some(3));
            push_back(&none, &mut queue, 42).unwrap();
            assert!(queue.into_iter().eq((1..slots).chain([42])));
            assert_eq!(
                push_back(&none, &mut std::collections::VecDeque::new(), ()),
                Ok(())
            );
            assert!(std::thread::spawn(|| filled(1, 4u8))
                .join()
                .unwrap()
                .is_ok());
            assert_eq!(filled(1, 4u8), Err(Error));
        });
    }
}
