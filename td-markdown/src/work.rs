//! Steps the parser takes, for the tests to hold to the source's length:
//! bytes looked at, and items and delimiters visited. Outside tests nothing
//! is counted.

#[cfg(test)]
std::thread_local!(static DONE: core::cell::Cell<usize> = const { core::cell::Cell::new(0) });

#[cfg(test)]
pub(crate) fn add(steps: usize) {
    DONE.set(DONE.get().saturating_add(steps));
}

#[cfg(not(test))]
pub(crate) fn add(_: usize) {}

/// The steps this thread took in `f`.
#[cfg(test)]
pub(crate) fn during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    DONE.set(0);
    let value = f();
    (value, DONE.get())
}
