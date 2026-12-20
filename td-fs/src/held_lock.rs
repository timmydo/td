//! A held `flock`, released with `LOCK_UN` before its descriptor closes.
//!
//! A flock belongs to the open file description. A child that another
//! thread forks while the lock file is open shares that description until
//! it execs and close-on-exec drops its copy, so a holder that lets its
//! lock go by closing the file leaves the lock with that child for that
//! moment, which a loaded host stretches past a next locker's wait. The
//! unlock releases the description's lock whatever copies of it exist.
//! A lock meant for a child that keeps it, as a lease, leaves the guard by
//! `hand_off`, after which no unlock follows.
use std::fs::File;
use std::ops::Deref;

/// `file`'s lock, taken by its holder and released when this drops.
#[derive(Debug)]
#[must_use = "dropping the guard releases the lock at once"]
pub struct HeldLock {
    file: File,
    held: bool,
}

impl HeldLock {
    /// Holds `file`, whose `flock` (shared or exclusive) the caller took.
    pub fn new(file: File) -> Self {
        Self { file, held: true }
    }

    /// Leaves the lock to the descriptors the caller duplicated from this
    /// one (with `try_clone`) for a child that keeps it: the guard's own
    /// descriptor closes without an unlock. Call it once the child holds
    /// its copy; until then, a dropped guard unlocks as usual.
    pub fn hand_off(mut self) {
        self.held = false;
    }
}

impl Deref for HeldLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        if self.held {
            // A refused unlock leaves the close to release it.
            let _ = self.file.unlock();
        }
    }
}
