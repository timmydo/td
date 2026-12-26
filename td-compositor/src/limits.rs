//! What the machine lets clients make td hold: read once at start, shared
//! by every client (td-compositor/DESIGN.md, "Descriptors").

use crate::allocation::Alloc;
use crate::server::MAX_PORTAL_CLIENTS;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Shm pools and GPU buffers one client may have td hold a descriptor for:
/// each surface of a window has three or four buffers.
pub(crate) const MAX_CLIENT_DESCRIPTORS: usize = 256;
/// Clients whose floors are set aside whoever is connected, so that one
/// large program never has less for their sake. Each beyond them takes its
/// floor from what the others share as it connects.
pub(crate) const SURE_CLIENTS: usize = 32;
/// Of these, what each client always has whatever the others hold: a small
/// window's buffers. More would lower what one program may have, whose end a
/// refusal is.
const DESCRIPTOR_FLOOR: usize = 8;
/// What a client's connection itself takes: its socket for reading and for
/// writing, what names it to be quit, and a sync file or a copy in flight.
const CONNECTION: usize = 4;
/// Descriptors kept for td itself: `SURE_CLIENTS` connections, copy
/// destinations and sync files, the display, input and helpers.
const OWN_DESCRIPTORS: usize = 256;
/// The kernel's default soft limit, assumed when the real one is unreadable.
pub(crate) const DEFAULT_OPEN_FILES: usize = 1024;

/// Of the machine's memory, the share clients together may make td hold of
/// their pictures, and again of their GPU buffers (`Ledger::fits`): a
/// quarter at most, both together.
const PICTURE_SHARE: usize = 8;
/// The least and the most either budget is.
const MIN_PICTURE_BYTES: usize = 128 << 20;
pub(crate) const MAX_PICTURE_BYTES: usize = 2 << 30;

/// Of the machine's memory, the share one whole-screen picture may take. A
/// display holds five or so: two on the card, the one being drawn, the one
/// last written and what a full-screen window shows.
const OUTPUT_SHARE: usize = 32;
/// The least that is, a 3840 by 2160 screen's.
const MIN_OUTPUT_BYTES: usize = 32 << 20;

/// The descriptors every client together may have td hold: each its floor,
/// and beyond that what they share.
pub(crate) struct Descriptors {
    /// A client's own count changes under its lock.
    counts: Mutex<Counts>,
    shared: usize,
}

#[derive(Default)]
struct Counts {
    /// Held by clients beyond their floors.
    above: usize,
    /// Public clients connected.
    public: usize,
}

impl Counts {
    /// What is taken of the shared descriptors: what clients hold beyond
    /// their floors, and the connection and floor of each public client past
    /// the ones set aside, whichever of them leave.
    fn taken(&self) -> usize {
        self.public
            .saturating_sub(SURE_CLIENTS - MAX_PORTAL_CLIENTS)
            .saturating_mul(CONNECTION + DESCRIPTOR_FLOOR)
            .saturating_add(self.above)
    }
}

impl Descriptors {
    /// `open_files` is the process's soft limit.
    pub(crate) fn within(open_files: usize) -> Arc<Descriptors> {
        Arc::new(Descriptors {
            counts: Mutex::new(Counts::default()),
            shared: open_files
                .saturating_sub(OWN_DESCRIPTORS)
                .saturating_sub(DESCRIPTOR_FLOOR * SURE_CLIENTS),
        })
    }

    /// One more client's share, or none where every floor set aside is taken
    /// and too few descriptors are free for another's. The portal's floors
    /// are its own, whatever programs there are; its permits bound them.
    pub(crate) fn client(self: &Arc<Self>, portal: bool) -> Option<Arc<ClientDescriptors>> {
        let mut counts = self.counts();
        if !portal {
            counts.public = counts.public.saturating_add(1);
            if counts.public > SURE_CLIENTS - MAX_PORTAL_CLIENTS && counts.taken() > self.shared {
                counts.public = counts.public.saturating_sub(1);
                return None;
            }
        }
        drop(counts);
        Some(Arc::new(ClientDescriptors {
            all: Arc::clone(self),
            portal,
            held: AtomicUsize::new(0),
            pools: AtomicUsize::new(0),
            pool_bytes: AtomicUsize::new(0),
        }))
    }

    fn counts(&self) -> MutexGuard<'_, Counts> {
        // Nothing under it can panic halfway.
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One client's share. Counted by the guards themselves, so a descriptor
/// a destroyed object's buffer, a pending attach or a lease still keeps is
/// counted for as long as it is open.
pub(crate) struct ClientDescriptors {
    all: Arc<Descriptors>,
    portal: bool,
    held: AtomicUsize,
    pools: AtomicUsize,
    pool_bytes: AtomicUsize,
}

/// Why a client may hold no more descriptors, with what it asked to hold.
#[derive(Debug)]
pub(crate) enum Refused {
    Own(usize),
    Shared {
        held: usize,
        all: usize,
        shared: usize,
    },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Own(held) => write!(
                f,
                "holds {held} shm pools and GPU buffers, exceeding {MAX_CLIENT_DESCRIPTORS}"
            ),
            Self::Shared { held, all, shared } => write!(
                f,
                "holds {held} shm pools and GPU buffers, and {all} of the {shared} descriptors \
                 clients share would be taken: too few would be left free"
            ),
        }
    }
}

impl Drop for ClientDescriptors {
    fn drop(&mut self) {
        if !self.portal {
            let mut counts = self.all.counts();
            counts.public = counts.public.saturating_sub(1);
        }
    }
}

impl ClientDescriptors {
    /// One more descriptor: any up to the client's floor, and beyond it while
    /// it stays under its own bound and leaves at least as many free of the
    /// shared ones as it holds of them.
    pub(crate) fn admit(self: &Arc<Self>) -> Result<HeldDescriptor, Refused> {
        let mut counts = self.all.counts();
        let held = self.held.load(Ordering::Relaxed).saturating_add(1);
        if held > MAX_CLIENT_DESCRIPTORS {
            return Err(Refused::Own(held));
        }
        let own = held.saturating_sub(DESCRIPTOR_FLOOR);
        if own > 0 {
            let all = counts.taken().saturating_add(1);
            let shared = self.all.shared;
            if own.saturating_add(all) > shared {
                return Err(Refused::Shared { held, all, shared });
            }
            counts.above = counts.above.saturating_add(1);
        }
        self.held.store(held, Ordering::Relaxed);
        Ok(HeldDescriptor(Arc::clone(self)))
    }

    /// One less, which may be of the shared ones.
    fn release(&self) {
        let mut counts = self.all.counts();
        let held = self.held.load(Ordering::Relaxed);
        if held > DESCRIPTOR_FLOOR {
            counts.above = counts.above.saturating_sub(1);
        }
        self.held.store(held.saturating_sub(1), Ordering::Relaxed);
    }

    /// A pool of `bytes`, whose descriptor and declared size stay counted
    /// until its last buffer goes.
    pub(crate) fn admit_pool(self: &Arc<Self>, bytes: usize) -> Result<PoolCharge, Refused> {
        let descriptor = self.admit()?;
        self.pools.fetch_add(1, Ordering::Relaxed);
        self.pool_bytes.fetch_add(bytes, Ordering::Relaxed);
        Ok(PoolCharge {
            bytes: AtomicUsize::new(bytes),
            descriptor,
        })
    }

    /// Pools held, and the bytes they declared.
    pub(crate) fn pools(&self) -> (usize, usize) {
        (
            self.pools.load(Ordering::Relaxed),
            self.pool_bytes.load(Ordering::Relaxed),
        )
    }
}

/// A client descriptor td holds, counted until this drops.
pub(crate) struct HeldDescriptor(Arc<ClientDescriptors>);

impl Drop for HeldDescriptor {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// What a shm pool counts for, shared by every buffer made from it.
pub(crate) struct PoolCharge {
    bytes: AtomicUsize,
    descriptor: HeldDescriptor,
}

impl PoolCharge {
    /// The pool grew: a resize never shrinks one.
    pub(crate) fn grow(&self, bytes: usize) {
        let before = self.bytes.fetch_max(bytes, Ordering::Relaxed);
        self.descriptor
            .0
            .pool_bytes
            .fetch_add(bytes.saturating_sub(before), Ordering::Relaxed);
    }
}

impl Drop for PoolCharge {
    fn drop(&mut self) {
        let client = &self.descriptor.0;
        client.pools.fetch_sub(1, Ordering::Relaxed);
        client
            .pool_bytes
            .fetch_sub(self.bytes.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

/// The soft limit on open files a `/proc/self/limits` states.
fn open_files(limits: &str) -> Option<usize> {
    limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Each picture budget on a machine with `total_kb` of memory.
fn picture_bytes(total_kb: usize) -> usize {
    (total_kb.saturating_mul(1024) / PICTURE_SHARE).clamp(MIN_PICTURE_BYTES, MAX_PICTURE_BYTES)
}

/// What one picture of the whole screen may take on such a machine.
fn output_bytes(total_kb: usize) -> usize {
    (total_kb.saturating_mul(1024) / OUTPUT_SHARE)
        .clamp(MIN_OUTPUT_BYTES, crate::MAX_UI_FRAME_BYTES)
}

/// The machine's limits as `proc_root` states them.
pub(crate) struct Limits {
    pub(crate) open_files: usize,
    pub(crate) picture_bytes: usize,
    pub(crate) output_bytes: usize,
}

impl Limits {
    pub(crate) fn read(proc_root: &Path) -> Limits {
        let admission = Alloc::UNLIMITED;
        let mut bytes = Vec::new();
        let open_files = crate::bar::proc_text(&admission, proc_root, b"self/limits", &mut bytes)
            .and_then(open_files)
            .unwrap_or(DEFAULT_OPEN_FILES);
        let total_kb = crate::bar::proc_text(&admission, proc_root, b"meminfo", &mut bytes)
            .and_then(|text| crate::bar::meminfo_kb(text, "MemTotal"))
            .and_then(|kb| usize::try_from(kb).ok());
        Limits {
            open_files,
            picture_bytes: picture_bytes(total_kb.unwrap_or(0)),
            output_bytes: output_bytes(total_kb.unwrap_or(0)),
        }
    }
}

impl fmt::Display for Limits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} bytes for clients' pictures and as many of GPU buffers; {} open files, {} of them \
             for clients' pools and GPU buffers",
            self.picture_bytes,
            self.open_files,
            self.open_files.saturating_sub(OWN_DESCRIPTORS)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl PoolCharge {
        /// A pool of a client of its own.
        pub(crate) fn for_test(bytes: usize) -> Arc<PoolCharge> {
            let client = Descriptors::within(DEFAULT_OPEN_FILES)
                .client(false)
                .unwrap();
            Arc::new(client.admit_pool(bytes).unwrap())
        }
    }

    impl HeldDescriptor {
        /// A descriptor of a client of its own.
        pub(crate) fn for_test() -> HeldDescriptor {
            Descriptors::within(DEFAULT_OPEN_FILES)
                .client(false)
                .unwrap()
                .admit()
                .unwrap()
        }
    }

    #[test]
    fn the_soft_open_file_limit_is_the_first_column() {
        let text = "Limit                     Soft Limit           Hard Limit           Units\n\
                    Max processes             31000                31000                processes\n\
                    Max open files            1024                 524288               files\n";
        assert_eq!(open_files(text), Some(1024));
        assert_eq!(
            open_files("Max open files            unlimited x files\n"),
            None
        );
        assert_eq!(open_files(""), None);
        assert!(Limits::read(Path::new("/proc")).open_files > 0);
        assert_eq!(
            Limits::read(Path::new("/nonexistent")).open_files,
            DEFAULT_OPEN_FILES
        );
    }

    #[test]
    fn the_picture_budget_follows_the_machine() {
        // A 2 GiB check guest, a 4 GB and a 32 GB machine as their kernels
        // report them.
        assert_eq!(picture_bytes(2_005_000), 2_005_000 * 128);
        assert_eq!(picture_bytes(3_900_000), 499_200_000);
        assert_eq!(picture_bytes(32_000_000), MAX_PICTURE_BYTES);
        assert_eq!(picture_bytes(0), MIN_PICTURE_BYTES);
        let here = Limits::read(Path::new("/proc")).picture_bytes;
        assert!((MIN_PICTURE_BYTES..=MAX_PICTURE_BYTES).contains(&here));
    }

    /// A 4K screen on any machine, a 5K one from 2 GB, an 8K one from 8 GB.
    #[test]
    fn the_largest_screen_follows_the_machine() {
        let picture = |width: usize, height: usize| width * height * 4;
        assert!(picture(3840, 2160) <= output_bytes(0));
        assert!(picture(5120, 2880) > output_bytes(1_000_000));
        assert!(picture(5120, 2880) <= output_bytes(2_005_000));
        assert!(picture(7680, 4320) > output_bytes(3_900_000));
        assert!(picture(7680, 4320) <= output_bytes(8_000_000));
        assert_eq!(output_bytes(usize::MAX), crate::MAX_UI_FRAME_BYTES);
    }

    /// Past the clients whose floors are set aside each takes its own as it
    /// connects, with room for its connection, until too few are free; one
    /// that leaves makes room for one.
    #[test]
    fn more_clients_connect_while_descriptors_are_free() {
        let all = Descriptors::within(DEFAULT_OPEN_FILES);
        let mut clients = Vec::new();
        while let Some(client) = all.client(false) {
            clients.push(client);
        }
        assert_eq!(clients.len(), SURE_CLIENTS - MAX_PORTAL_CLIENTS + 42);
        // The portal always gets in, with its floor.
        for _ in 0..MAX_PORTAL_CLIENTS {
            clients.push(all.client(true).unwrap());
        }
        // Each still has its floor.
        let held: Vec<_> = clients
            .iter()
            .flat_map(|client| (0..DESCRIPTOR_FLOOR).map(|_| client.admit().unwrap()))
            .collect();
        assert!(held.len() + 42 * CONNECTION <= DEFAULT_OPEN_FILES - OWN_DESCRIPTORS);
        // What is left of the shared ones goes as before.
        let last = clients.last().unwrap();
        let more: Vec<_> = std::iter::from_fn(|| last.admit().ok()).collect();
        assert_eq!(more.len(), 4);
        drop((held, more));
        clients.remove(0);
        assert!(all.client(false).is_some());
        clients.clear();
        let counts = all.counts();
        assert_eq!((counts.above, counts.public), (0, 0));
        drop(counts);
        // A machine that allows more open files has room for as many as td
        // serves.
        let wide = Descriptors::within(4096);
        let most: Vec<_> = (0..crate::server::MAX_PUBLIC_CLIENTS)
            .map_while(|_| wide.client(false))
            .collect();
        assert_eq!(most.len(), crate::server::MAX_PUBLIC_CLIENTS);
    }

    /// The room past the floors set aside goes to whoever is connected,
    /// whichever clients leave: those that came late and stay hold no more
    /// of it than those that came first would.
    #[test]
    fn clients_that_stay_give_back_the_room_of_those_that_leave() {
        let all = Descriptors::within(DEFAULT_OPEN_FILES);
        let mut clients: Vec<_> = std::iter::from_fn(|| all.client(false)).collect();
        clients.drain(..clients.len() - 20);
        let large = clients.first().unwrap();
        let held: Vec<_> = std::iter::from_fn(|| large.admit().ok()).collect();
        assert_eq!(held.len(), MAX_CLIENT_DESCRIPTORS);
    }

    /// Clients that each ask without end leave room: the first is stopped
    /// at its own bound, every later one while as many as it holds of the
    /// shared ones are free. However many there are, the last client there
    /// may be still gets its floor, and td keeps to its limit.
    #[test]
    fn greedy_clients_leave_every_other_its_floor() {
        let all = Descriptors::within(DEFAULT_OPEN_FILES);
        let mut held = Vec::new();
        let mut most = Vec::new();
        for n in 1..SURE_CLIENTS {
            let client = all.client(n <= MAX_PORTAL_CLIENTS).unwrap();
            let before = held.len();
            while let Ok(guard) = client.admit() {
                held.push(guard);
            }
            most.push(held.len() - before);
        }
        assert_eq!(most[..4], [256, 140, 74, 41]);
        assert!(most.iter().all(|most| *most >= DESCRIPTOR_FLOOR));
        let last = all.client(false).unwrap();
        held.extend((0..DESCRIPTOR_FLOOR).map(|_| last.admit().unwrap()));
        assert!(held.len() <= DEFAULT_OPEN_FILES - OWN_DESCRIPTORS);
        // In any order.
        while !held.is_empty() {
            held.swap_remove(held.len() / 2);
        }
        assert_eq!(all.counts().above, 0);
        assert_eq!(last.held.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_pool_counts_until_its_last_reference_and_grows_once() {
        let client = Descriptors::within(DEFAULT_OPEN_FILES)
            .client(false)
            .unwrap();
        let pool = Arc::new(client.admit_pool(4096).unwrap());
        let buffer = Arc::clone(&pool);
        pool.grow(8192);
        pool.grow(4096);
        drop(pool);
        assert_eq!(client.pools(), (1, 8192));
        drop(buffer);
        assert_eq!(client.pools(), (0, 0));
        assert_eq!(client.held.load(Ordering::Relaxed), 0);
    }
}
