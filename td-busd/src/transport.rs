//! The socket, and one connection's life on it.
//!
//! Everything here is safe `std` but for what it borrows from `sys`: the
//! listener, the accept loop and the byte buffers are ordinary Rust, and the
//! three rostered syscalls appear only through `sys`'s wrappers.
//!
//! **One thread per connection**, which is a decision rather than a default. A
//! single-threaded broker would `poll(2)` or `epoll(7)`, and neither is in
//! stable `std` — so the design that looks cheaper would cost a fourth syscall
//! on UNSAFE.md, td-busd, for a session bus whose peer count is the number of
//! applications a person has open. Threads are `std`, so they cost nothing on
//! the roster, and routing gets a registry behind a lock rather than
//! a readiness set to rebuild on every wakeup.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::allocation::{self, Alloc};
use crate::auth::{Guid, Handshake, PeerIdentity, GUID_LEN};
use crate::bus_client;
use crate::lineage::{
    Caller, GrantError, Identity, Instances, Named, Procfs, Reading, RealProcfs, Registration, Stat,
};
use crate::message;
use crate::policy;
use crate::registry::{
    Bus, ChargeError, Credentials, DescriptorCharge, DescriptorCounter, DescriptorError,
    Descriptors, Outbox, Overflow, PortalActivation, PortalRequested, QueuedFrame, Rejected,
    Released, Routing, SharedOutbox,
};
use crate::sys::{self, PeerCredential};
use crate::wire::{WireError, Writer};

/// The bus's own name, path and interface. A message addressed here is for the
/// broker itself; anything else is for another peer.
pub const BUS_NAME: &str = "org.freedesktop.DBus";
pub const BUS_PATH: &str = "/org/freedesktop/DBus";
pub const PEER_INTERFACE: &str = "org.freedesktop.DBus.Peer";
/// td's own interface and object, for the jail registration applications/bus.md specifies.
///
/// Versioned in the name from the start, the way `org.freedesktop.systemd1`
/// is: this is a private protocol between two td programs, and the cost of
/// being able to run an old registrant against a new broker later is one digit
/// now. It is deliberately NOT hung off `org.freedesktop.DBus` — that
/// interface belongs to the specification, and adding private methods to it
/// would make td's extension indistinguishable from standard surface to
/// anything that introspects the bus.
pub const JAIL_INTERFACE: &str = "td.Jail1";
pub const JAIL_PATH: &str = "/td/Jail1";
/// Root-supervisor activation of the exact process allowed to own the
/// reserved portal namespace.
pub const PORTAL_INTERFACE: &str = "td.Portal1";
pub const PORTAL_PATH: &str = "/td/Portal1";
/// The most bytes an instance name may carry.
///
/// It is a registry key and it reaches diagnostics, so it is bounded and
/// spelled from a closed character set rather than trusted: `open` stores it,
/// `resolve` reports it, and an unbounded string from a peer would be a way to
/// put arbitrary bytes into the broker's own log lines.
pub const MAX_INSTANCE_NAME: usize = 64;

/// The largest frame `message::frame_len` can return, and so the most this
/// will ever hold for one message.
///
/// DERIVED from the bounds applications/bus.md states — a 16 MiB body and 64 KiB of header
/// fields — rather than chosen. A first draft picked a round 8 MiB, which is
/// not a smaller version of applications/bus.md's bound but a DIFFERENT one: it refused legal
/// messages between 8 and 16 MiB that the codec had already accepted.
///
/// The correction had its own bug, and it is worth recording because it is the
/// same shape twice. The derivation carried a `+ 8` for the padding between
/// the header fields and the body — padding that `pad8(16 + 65536)` never
/// needs, since 65552 is already 8-aligned. So the constant sat exactly EIGHT
/// bytes above any frame `frame_len` can produce, and the `length >
/// MAX_MESSAGE` refusal it was written for could not fire. That refusal is
/// gone: what bounds a message is the codec refusing an oversized body or
/// field array, and a second check that cannot fire is a dead branch shaped
/// like a safety check.
pub const MAX_MESSAGE: usize = (message::HEADER_LEN + message::MAX_HEADER_FIELDS_BYTES as usize)
    .next_multiple_of(8)
    + message::MAX_BODY_BYTES as usize;

/// applications/bus.md's connection ceiling. A bus that accepted without bound would hand one
/// silent client a thread and a descriptor apiece until it had neither left
/// for the portal, the compositor or anything else.
///
/// The resource is the process's 1024 descriptors: a connection is one, the
/// bus's queued attachments at most `MAX_QUEUED_FDS_TOTAL`, and a quarter is
/// left for the listener, identification and receives in flight. A program
/// holds one or two connections, so this is a few hundred open programs. An
/// idle connection costs two threads and its read chunk, some 30 KiB.
pub const MAX_CONNECTIONS: usize = 512;
const _: () = assert!(MAX_CONNECTIONS + MAX_QUEUED_FDS_TOTAL + 256 <= 1024);

/// The same ceiling's other half. applications/bus.md asks for one share per jail instance as
/// well as a global cap, and says why in terms: a global cap alone is the
/// denial of service, since one multiprocess application can consume it by
/// opening sockets and every other application is then locked off the bus.
///
/// One share is a quarter of the ceiling, so four busy instances still fit.
/// Peers proved to belong to the same registered instance use the same key
/// regardless of their host pids. A proved unconfined peer falls back to its
/// process key. Unidentifiable peers share one fail-closed key, so rotating a
/// reaped connecting pid cannot rotate quota shares; neither fallback is ever
/// collapsed into somebody else's jail.
pub const MAX_CONNECTIONS_PER_INSTANCE: usize = MAX_CONNECTIONS / 4;

/// Descriptors queued across the WHOLE bus, not per connection.
///
/// A per-connection cap alone does not do what it was added for. `MAX_FDS` is
/// 64 because one legal message may carry that many, and `MAX_CONNECTIONS` is
/// 512, so the product is far past a 1024 `RLIMIT_NOFILE`,
/// and reachable by one client with one descriptor to resend. The refusal that
/// was meant to keep this "a disconnect rather than an `EMFILE` somewhere
/// unrelated" would have produced exactly that `EMFILE`. Four messages' worth
/// across the bus leaves the sockets, the listener and stdio their room.
pub const MAX_QUEUED_FDS_TOTAL: usize = sys::MAX_FDS * 4;

/// Descriptors one admission key may be HOLDING across every connection it
/// has: a quarter of the ceiling, the share `MAX_CONNECTIONS_PER_INSTANCE`
/// gives the connection table, and for the same reason. The holder is
/// charged, not the sender: a key's own unclaimed freight here at the
/// receive path, and each recipient's key as a frame with attachments is
/// queued to it, in `registry::Outbox::push_frame`. A sender key at its share
/// is refused as one connection's unclaimed bound refuses it; a recipient key
/// at its share is refused the attachment with the sender told, as one
/// recipient's own ceiling is; and only the bus's ceiling, which one key's
/// two counts cannot reach, relieves a holder.
pub const MAX_QUEUED_FDS_PER_INSTANCE: usize = crate::registry::MAX_QUEUED_FDS_PER_KEY;
// The quarter the documents claim, pinned where the two constants meet:
// they are defined apart, and a test that divides one by the other would
// pass with any divisor.
const _: () = assert!(MAX_QUEUED_FDS_PER_INSTANCE * 4 == MAX_QUEUED_FDS_TOTAL);

/// One read's worth. Large enough that an ordinary method call arrives whole,
/// small enough that a connection's idle cost is a page rather than a message.
const READ_CHUNK: usize = 8192;

/// How long `probe` waits for a bus to say anything. A bus that accepts and
/// then stalls — a wedged thread, or a non-td process squatting the path —
/// would otherwise block it for ever, and applications/architecture.md's `ready=` line
/// is what calls it. A supervision check that can hang is one that reports
/// nothing rather than failure, which is the shape of mistake `guid_text`
/// above already records.
/// How long a connection that is ending waits for what it has already
/// queued to reach the socket. Bounded: a peer that is alive and not reading
/// would otherwise hold the reader thread for as long as it liked, which is a
/// denial of service dressed as politeness.
const FAREWELL: std::time::Duration = std::time::Duration::from_secs(2);

const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the selftest's one-peer listener waits to be probed before giving
/// up. Longer than the probe's own wait, so the probe is what reports.
const LOOPBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The most descriptors that may be queued for a connection before it is
/// refused. A peer that sends descriptors and never the messages claiming them
/// is a peer filling this process's descriptor table, and the refusal is what
/// keeps that a disconnect rather than an `EMFILE` somewhere unrelated.
const MAX_QUEUED_FDS: usize = sys::MAX_FDS;

/// What the bus may hand out at once, and to whom. One per `run`, shared by
/// every connection thread.
///
/// Both counts are the bus's, not a connection's: a per-connection limit
/// cannot see the peer that opens many connections, which is the shape of
/// every abuse applications/bus.md describes here.
pub struct Quota {
    storage: allocation::Budget,
    /// One stable slot per live reservation or connection.
    live: std::sync::Mutex<Vec<Option<LiveAdmission>>>,
    /// Descriptors queued and unclaimed across every connection.
    queued_fds: DescriptorCounter,
    /// The same, per admission key and in two counts: what each key's
    /// connections hold as unclaimed freight, and what is queued to them.
    /// Two counts rather than one because different hands fill them: what
    /// is queued to a key is what its peers send while one of its
    /// connections is not reading, and one count would make a sibling
    /// connection's next descriptor, its own sending, the price of that
    /// stall. A `Vec` scanned under its lock, like `live`: it holds one
    /// entry per key with something held or a connection open, and the
    /// scan happens once per accept.
    shares: std::sync::Mutex<Vec<KeyedDescriptors>>,
    /// Consecutive admission refusals, shared because identity resolution now
    /// runs in bounded worker threads rather than on the listener thread.
    refused: std::sync::atomic::AtomicUsize,
}

struct LiveAdmission {
    pid: i32,
    key: Option<AdmissionKey>,
}

/// One admission key's held descriptors. Every charge against the key and
/// every outbox and connection of the key holds a clone of the counter it
/// draws on, so an entry whose only holder is the table is a key with
/// nothing held and no connection, and is dropped on the next scan.
struct KeyedDescriptors {
    key: AdmissionKey,
    shares: KeyShares,
}

/// The counters one admission key's connections draw on: `freight` for what
/// they have sent and the broker has not yet handed to every recipient,
/// `queued` for what is queued to them. Each is bounded at
/// `MAX_QUEUED_FDS_PER_INSTANCE`.
pub(crate) struct KeyShares {
    freight: DescriptorCounter,
    queued: DescriptorCounter,
}

impl KeyShares {
    fn try_clone(&self) -> Result<Self, allocation::Error> {
        Ok(Self {
            freight: self.freight.try_clone().map_err(|_| allocation::Error)?,
            queued: self.queued.try_clone().map_err(|_| allocation::Error)?,
        })
    }
}

/// Why unclaimed freight was not charged. The receive path treats the two
/// differently: a key over its share of unclaimed freight is refused, since
/// the pressure is its own, and only the bus's ceiling is relieved by
/// disconnecting a holder.
#[derive(Debug)]
pub enum DescriptorRefusal {
    NoMemory,
    OverShare { key: AdmissionKey, wanted: usize },
    OverBus { wanted: usize },
}

impl std::fmt::Display for DescriptorRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoMemory => formatter.write_str("cannot share descriptor counter"),
            Self::OverShare { key, wanted } => write!(
                formatter,
                "{wanted} descriptors held as freight by {key}, over its share of {MAX_QUEUED_FDS_PER_INSTANCE}"
            ),
            Self::OverBus { wanted } => write!(
                formatter,
                "{wanted} descriptors queued across the bus, over {MAX_QUEUED_FDS_TOTAL}"
            ),
        }
    }
}

/// What unclaimed freight is charged: the bus's budget and the sender key's
/// freight share of it, together. At dispatch the bus charge goes with the
/// descriptors into the frame, each recipient's key is charged as the frame
/// is queued to it, and only then is the share given back — the descriptors
/// are no longer this key's to hold, and were never in nobody's count.
#[derive(Debug)]
pub(crate) struct FreightCharge {
    bus: DescriptorCharge,
    share: DescriptorCharge,
}

impl FreightCharge {
    /// Merge `other` into this pair, or hand it back whole when either half
    /// was charged against a different counter: a connection's bus and key
    /// are fixed at accept, so a mismatch is an ownership invariant broken
    /// rather than peer input, and the pair is not split over it.
    pub(crate) fn absorb(&mut self, other: Self) -> Result<(), Self> {
        if !self.bus.same_counter(&other.bus) || !self.share.same_counter(&other.share) {
            return Err(other);
        }
        let Self { bus, share } = other;
        self.bus.merge(bus);
        self.share.merge(share);
        Ok(())
    }

    pub(crate) fn split(&mut self, count: usize) -> Option<Self> {
        let bus = self.bus.split(count)?;
        let Some(share) = self.share.split(count) else {
            // Impossible after the bus half split, since the two halves are
            // charged and split together; give the bus half back rather than
            // leave the pair uneven.
            self.bus.merge(bus);
            return None;
        };
        Some(Self { bus, share })
    }

    /// The two halves apart: the bus half travels with the descriptors into
    /// the frame, and the share half is the dispatch's to hold until each
    /// recipient's key is charged for its copy or the message is dropped.
    /// Given back here instead, several connections of one key could each
    /// hold a batch in dispatch that no count of the key's saw, and the bus
    /// could fill with one key's traffic.
    pub(crate) fn into_halves(self) -> (DescriptorCharge, DescriptorCharge) {
        let Self { bus, share } = self;
        (bus, share)
    }
}

/// Charge under bus pressure: relieve the largest holder and try again,
/// until the charge is taken, nobody is left to relieve, or `MAX_CONNECTIONS`
/// holders have gone. A retry refused OVER SHARE ends it at once, with that
/// refusal: another connection of the same key filled the share between the
/// relief and the retry, and that is a refusal no relief can clear, so a
/// loop that went on would evict holder after holder for pressure that is
/// the sender's own — the eviction the share exists to prevent, reached
/// through a race. Returns the outcome and how many holders were relieved.
fn charge_under_pressure(
    mut refusal: DescriptorRefusal,
    mut take: impl FnMut() -> Result<FreightCharge, DescriptorRefusal>,
    mut relieve: impl FnMut() -> Option<()>,
) -> (Result<FreightCharge, DescriptorRefusal>, usize) {
    let mut relieved = 0usize;
    loop {
        if relieved >= MAX_CONNECTIONS {
            return (Err(refusal), relieved);
        }
        if relieve().is_none() {
            return (Err(refusal), relieved);
        }
        relieved = relieved.saturating_add(1);
        match take() {
            Ok(charge) => return (Ok(charge), relieved),
            Err(again @ DescriptorRefusal::OverBus { .. }) => refusal = again,
            Err(again) => return (Err(again), relieved),
        }
    }
}

/// One global place reserved cheaply before the lineage walk starts.
///
/// It bounds both the number of identification workers and the connections
/// they may become. The per-instance decision follows once the worker has the
/// identity, and converting this place does not open a gap in the global cap.
pub struct Reservation {
    place: QuotaPlace,
}

/// A live connection's place in the quota, given back when it ends — however
/// it ends. Counted by hand at each exit, this is a ceiling that only falls.
///
/// It OWNS its share of the quota rather than borrowing it, because the thread
/// it travels to outlives the frame that admitted it: connection threads are
/// detached, so there is no scope whose lifetime a borrow could use.
pub struct Admitted {
    place: QuotaPlace,
}

struct QuotaPlace {
    quota: std::sync::Arc<Quota>,
    slot: usize,
}

#[derive(Debug)]
pub enum AdmissionError {
    NoMemory,
    Unavailable,
    Missing,
    Full(usize),
    Provisional { pid: i32, held: usize },
    Share { key: AdmissionKey, held: usize },
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoMemory => f.write_str("no storage for another admission"),
            Self::Unavailable => f.write_str("the connection table is poisoned"),
            Self::Missing => f.write_str("the admission reservation is absent"),
            Self::Full(held) => write!(f, "already serving {held} connections, the bus's limit"),
            Self::Provisional { pid, held } => {
                write!(f, "pid {pid} already holds {held} provisional places")
            }
            Self::Share { key, held } => {
                write!(f, "{key} already holds {held} connections, its share")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InstanceName {
    bytes: [u8; MAX_INSTANCE_NAME],
    len: u8,
}

impl InstanceName {
    fn copy(instance: &str) -> Option<Self> {
        // Registration has already checked MAX_INSTANCE_NAME.
        let mut bytes = [0; MAX_INSTANCE_NAME];
        bytes
            .get_mut(..instance.len())?
            .copy_from_slice(instance.as_bytes());
        Some(Self {
            bytes,
            len: u8::try_from(instance.len()).ok()?,
        })
    }
}

impl std::fmt::Display for InstanceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self
            .bytes
            .get(..usize::from(self.len))
            .ok_or(std::fmt::Error)?;
        f.write_str(std::str::from_utf8(bytes).map_err(|_| std::fmt::Error)?)
    }
}

/// The authority unit charged for accepting a connection.
///
/// A jailed key is the registered instance, not the connecting process: GTK
/// and Firefox legitimately spread one application over several processes,
/// and a per-pid share would give each child another admission budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionKey {
    Instance(InstanceName),
    Process(i32),
    Unknown,
}

impl std::fmt::Display for AdmissionKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instance(instance) => write!(formatter, "instance {instance}"),
            Self::Process(pid) => write!(formatter, "pid {pid}"),
            Self::Unknown => formatter.write_str("unidentified peers"),
        }
    }
}

/// The once-at-accept kernel credential and lineage answer.
///
/// `main` needs the answer before it admits a peer, and `Connection` needs the
/// exact same answer for policy. Keeping both in one value prevents a second
/// lineage walk from charging one identity and serving another.
pub struct IdentifiedPeer {
    credential: PeerCredential,
    identity: Identity,
    authentication: PeerIdentity,
}

enum PeerUidMap<'a> {
    SameNamespace,
    Extent(&'a [u8]),
}

#[derive(Debug)]
enum MapError {
    Read(io::ErrorKind),
    Invalid(&'static str),
}

impl From<io::Error> for MapError {
    fn from(error: io::Error) -> Self {
        Self::Read(error.kind())
    }
}

type MapStorage = [u8; crate::auth::MAX_UID_MAP_BYTES + 1];

fn read_map_bytes(bytes: &mut MapStorage, mut input: impl io::Read) -> io::Result<&[u8]> {
    let used = crate::lineage::fill(bytes, &mut input)?;
    bytes
        .get(..used)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn peer_extent(bytes: &[u8]) -> Result<PeerUidMap<'_>, MapError> {
    if bytes.len() > crate::auth::MAX_UID_MAP_BYTES {
        return Err(MapError::Invalid("the peer UID map is too long"));
    }
    Ok(PeerUidMap::Extent(bytes))
}

/// A same-namespace UID map reports its parent column. In a remapped broker,
/// prove namespace equality before interpreting that column as broker UIDs.
fn read_peer_uid_map(pid: i32, bytes: &mut MapStorage) -> Result<PeerUidMap<'_>, MapError> {
    // An oversized broker map still requires the namespace comparison.
    let identity = crate::auth::broker_uid_map_is_identity(read_map_bytes(
        bytes,
        fs::File::open("/proc/self/uid_map")?,
    )?);
    fn load(pid: i32, bytes: &mut MapStorage) -> io::Result<&[u8]> {
        let mut path = [0; b"/proc/-2147483648/uid_map".len()];
        let path = allocation::format_into(&mut path, format_args!("/proc/{pid}/uid_map"))
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        read_map_bytes(bytes, fs::File::open(path)?)
    }
    if identity {
        return peer_extent(load(pid, bytes)?);
    }
    let own = fs::File::open("/proc/self/ns/user")?;
    let mut path = [0; b"/proc/-2147483648/ns/user".len()];
    let path = allocation::format_into(&mut path, format_args!("/proc/{pid}/ns/user"))
        .map_err(|_| MapError::Invalid("the peer namespace path is too long"))?;
    let peer = fs::File::open(path)?;
    read_namespace_map(&own, &peer, || load(pid, bytes), || fs::metadata(path))
}

/// Keep namespace objects alive while sampling. A peer may enter a child
/// namespace without changing its process pin; that is a different mapping.
fn read_namespace_map<'m>(
    own: &fs::File,
    peer: &fs::File,
    read_map: impl FnOnce() -> io::Result<&'m [u8]>,
    current: impl FnOnce() -> io::Result<fs::Metadata>,
) -> Result<PeerUidMap<'m>, MapError> {
    let own = own.metadata()?;
    let before = peer.metadata()?;
    let identity = |metadata: &fs::Metadata| (metadata.dev(), metadata.ino());
    let map = if identity(&own) == identity(&before) {
        PeerUidMap::SameNamespace
    } else {
        let bytes = read_map()?;
        if crate::auth::broker_uid_map_is_identity(bytes) {
            return Err(MapError::Invalid(
                "a remapped broker requires a count-one peer UID map",
            ));
        }
        peer_extent(bytes)?
    };
    if identity(&before) != identity(&current()?) {
        return Err(MapError::Invalid(
            "peer user namespace changed during admission",
        ));
    }
    Ok(map)
}

impl IdentifiedPeer {
    pub fn pid(&self) -> i32 {
        self.credential.pid
    }

    pub fn admission_key(&self) -> AdmissionKey {
        if let Some(instance) = self.identity.admission_instance() {
            InstanceName::copy(instance)
                .map(AdmissionKey::Instance)
                .unwrap_or(AdmissionKey::Unknown)
        } else if self.identity.is_unknown() {
            AdmissionKey::Unknown
        } else {
            AdmissionKey::Process(self.credential.pid)
        }
    }
}

impl Admitted {
    pub fn quota(&self) -> &Quota {
        &self.place.quota
    }
}

impl Drop for QuotaPlace {
    fn drop(&mut self) {
        if let Ok(mut live) = self.quota.live.lock() {
            if let Some(entry) = live.get_mut(self.slot) {
                *entry = None;
            }
            // A place keeps its index until drop. Reclaim only a vacant suffix.
            while matches!(live.last(), Some(None)) {
                let _ = live.pop();
            }
        }
    }
}

/// The kernel's cheap account of the peer. The listener uses its UID for
/// session admission and its PID for provisional process reservations;
/// the pidfd lineage answer that establishes authority is taken by the
/// bounded worker afterwards.
pub fn peer_of(stream: &UnixStream) -> io::Result<PeerCredential> {
    sys::peer_credential(stream)
}

impl Reservation {
    /// Convert this globally reserved place to the identified authority key.
    /// Refusal drops the reservation and returns the global place.
    pub fn admit(self, key: AdmissionKey) -> Result<Admitted, AdmissionError> {
        let place = self.place;
        let mut live = place
            .quota
            .live
            .lock()
            .map_err(|_| AdmissionError::Unavailable)?;
        let held = live
            .iter()
            .flatten()
            .filter(|entry| entry.key.as_ref() == Some(&key))
            .count();
        if held >= MAX_CONNECTIONS_PER_INSTANCE {
            return Err(AdmissionError::Share { key, held });
        }
        let entry = live
            .get_mut(place.slot)
            .and_then(Option::as_mut)
            .ok_or(AdmissionError::Missing)?;
        entry.key = Some(key);
        drop(live);
        Ok(Admitted { place })
    }
}

impl Quota {
    pub fn start(storage: allocation::Budget) -> Result<Self, &'static str> {
        let queued_fds = DescriptorCounter::new(&storage, std::sync::atomic::AtomicUsize::new(0))
            .map_err(|_| "no storage for the bus descriptor counter")?;
        Ok(Self {
            storage,
            live: std::sync::Mutex::new(Vec::new()),
            shares: std::sync::Mutex::new(Vec::new()),
            queued_fds,
            refused: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn new() -> Self {
        let admission = Alloc::UNLIMITED;
        let storage = allocation::Budget::root_in(&admission, usize::MAX, usize::MAX).unwrap();
        Self::start(storage).unwrap()
    }

    /// Reserve a global place before doing a lineage walk. The provisional
    /// per-pid share makes reconnect refusal cheap for one process; the
    /// instance share is enforced by `Reservation::admit` after resolution.
    pub fn try_reserve(self: &Arc<Self>, pid: i32) -> Result<Reservation, AdmissionError> {
        let mut live = self.live.lock().map_err(|_| AdmissionError::Unavailable)?;
        let mut vacant = None;
        let mut held = 0usize;
        for (at, entry) in live.iter().enumerate() {
            match entry {
                None => {
                    vacant.get_or_insert(at);
                }
                Some(peer) if peer.pid == pid => held = held.saturating_add(1),
                _ => {}
            }
        }
        if vacant.is_none() && live.len() >= MAX_CONNECTIONS {
            return Err(AdmissionError::Full(live.len()));
        }
        if held >= MAX_CONNECTIONS_PER_INSTANCE {
            return Err(AdmissionError::Provisional { pid, held });
        }
        let peer = Some(LiveAdmission { pid, key: None });
        let slot = if let Some(at) = vacant {
            *live.get_mut(at).ok_or(AdmissionError::Missing)? = peer;
            at
        } else {
            let at = live.len();
            allocation::push_in(&self.storage, &mut live, peer)
                .map_err(|_| AdmissionError::NoMemory)?;
            at
        };
        Ok(Reservation {
            place: QuotaPlace {
                quota: Arc::clone(self),
                slot,
            },
        })
    }

    pub fn admission_succeeded(&self) {
        self.refused.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn admission_refused(&self) -> usize {
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1)
    }

    #[cfg(test)]
    fn live_count(&self) -> usize {
        self.live
            .lock()
            .map(|live| live.iter().flatten().count())
            .unwrap_or(0)
    }

    /// `charge_freight` for a key by name, for a test that holds no
    /// connection of it.
    #[cfg(test)]
    fn take_fds(
        &self,
        key: &AdmissionKey,
        count: usize,
    ) -> Result<FreightCharge, DescriptorRefusal> {
        self.charge_freight(&self.try_share_of(key).unwrap().freight, key, count)
    }

    /// Charge `count` descriptors against a key's freight counter and then
    /// the bus's budget, or refuse. The share goes first, so an instance over
    /// its own share is refused before the bus's count moves and nothing is
    /// left to give back. The counter is in the caller's hand: a connection
    /// keeps its key's from accept, so its reads look nothing up.
    fn charge_freight(
        &self,
        freight: &DescriptorCounter,
        key: &AdmissionKey,
        count: usize,
    ) -> Result<FreightCharge, DescriptorRefusal> {
        let share = DescriptorCharge::take(freight, count, MAX_QUEUED_FDS_PER_INSTANCE).map_err(
            |error| match error {
                ChargeError::Full(held) => DescriptorRefusal::OverShare {
                    key: *key,
                    wanted: held.saturating_add(count),
                },
                ChargeError::NoMemory => DescriptorRefusal::NoMemory,
            },
        )?;
        // The share was taken first, so a refusal here drops it on the way
        // out and a refusal charges nothing anywhere.
        let bus = DescriptorCharge::take(&self.queued_fds, count, MAX_QUEUED_FDS_TOTAL).map_err(
            |error| match error {
                ChargeError::Full(held) => DescriptorRefusal::OverBus {
                    wanted: held.saturating_add(count),
                },
                ChargeError::NoMemory => DescriptorRefusal::NoMemory,
            },
        )?;
        Ok(FreightCharge { bus, share })
    }

    /// The counters for `key`'s held descriptors, made on first use. Entries
    /// nothing holds any more are dropped on the way: a charge, a
    /// connection or a connection's outbox keeps its key's counters alive,
    /// so an entry whose only holder is this table counts nothing.
    fn try_share_of(&self, key: &AdmissionKey) -> Result<KeyShares, allocation::Error> {
        let mut shares = self
            .shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        shares.retain(|entry| {
            !entry.shares.freight.is_sole_owner() || !entry.shares.queued.is_sole_owner()
        });
        if let Some(entry) = shares.iter().find(|entry| &entry.key == key) {
            return entry.shares.try_clone();
        }
        allocation::reserve_vec(&self.storage, &mut shares, 1)?;
        let counter = || {
            DescriptorCounter::new(&self.storage, std::sync::atomic::AtomicUsize::new(0))
                .map_err(|_| allocation::Error)
        };
        let made = KeyShares {
            freight: counter()?,
            queued: counter()?,
        };
        allocation::push_in(
            &self.storage,
            &mut shares,
            KeyedDescriptors {
                key: *key,
                shares: made.try_clone()?,
            },
        )?;
        Ok(made)
    }
}

/// Where the bus listens, and the directory it needs first.
pub struct Bound {
    listener: UnixListener,
    path: PathBuf,
}

impl Bound {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn listener(&self) -> &UnixListener {
        &self.listener
    }
}

/// Prepare a private host/test socket with a 0600 ceiling. Newly created
/// parents get mode 0700; an existing parent keeps its caller-chosen mode.
/// Explicitly setting the socket mode removes dependence on the umask.
/// The stock profile checks its protected runtime and uses `bind_session`.
pub fn bind(path: &Path) -> io::Result<Bound> {
    bind_mode(path, 0o600, true)
}

/// Bind the public endpoint after the caller checks its protected runtime.
/// This never creates a parent; peer admission is enforced by the serve loop.
pub fn bind_session(path: &Path) -> io::Result<Bound> {
    bind_mode(path, 0o666, false)
}

fn bind_mode(path: &Path, mode: u32, create_parent: bool) -> io::Result<Bound> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    // Only a directory this call CREATES gets its mode set. `bind` takes its
    // path from argv, so an unconditional chmod means `run --socket /tmp/bus`
    // makes `/tmp` private to this uid — a broker reaching outside its own
    // business to break every other user of a directory it was merely passed.
    //
    // An existing parent is left exactly as it is, rather than narrowed OR
    // refused. Refusing a parent that is not already private was the first
    // attempt and would reject a host/test caller that creates its own
    // directory first — the selftest below does — even at a path it owns.
    // The socket's 0600 defends it where the caller owns the parent mode.
    if create_parent {
        let existed = parent.exists();
        fs::create_dir_all(parent)?;
        if !existed {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
    }

    // A stale socket from a previous boot would make `bind` fail with
    // EADDRINUSE though nothing is listening. Only a socket is removed: if
    // something else is at that path, that is a misconfiguration to report
    // rather than a file to delete.
    match fs::symlink_metadata(path) {
        Ok(existing) => {
            if !is_socket(existing.permissions().mode()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            // A socket at this path is not necessarily STALE. Unlinking one
            // that still has a listener leaves the running broker alive and
            // unreachable — every client that connects afterwards reaches this
            // process instead, and the first one's peers are stranded on a
            // socket with no name. Connecting is the only way to tell the two
            // apart: a stale socket refuses with ECONNREFUSED, a live one
            // accepts. The connection made to find out is dropped at once.
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{} already has a listener", path.display()),
                ));
            }
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(Bound {
        listener,
        path: path.to_path_buf(),
    })
}

fn is_socket(mode: u32) -> bool {
    mode & 0o170_000 == 0o140_000
}

/// The bus's GUID, one per `run`, as the specification requires: it identifies
/// this bus instance so a client that reconnects can tell it is the same one.
///
/// Read from `/dev/urandom` as a FILE. The kernel's `getrandom(2)` would be a
/// fourth syscall on the roster to obtain 16 bytes that a read already gives.
///
/// `read_exact` of a fixed buffer, never `fs::read`: that reads to EOF, and a
/// character device has none. The first draft did, and the test below hung
/// rather than failed — which is the useful shape of that mistake, since a
/// broker that hangs at startup is one `ready=` waits out.
pub fn guid_text(text: &mut [u8; GUID_LEN]) -> io::Result<&str> {
    use std::io::Read;
    let mut file = fs::File::open("/dev/urandom")?;
    let mut bytes = [0u8; GUID_LEN / 2];
    file.read_exact(&mut bytes)?;
    allocation::format_into(text, format_args!("{:032x}", u128::from_be_bytes(bytes)))
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

/// What a connection is doing with a peer.
pub struct Connection<'a> {
    shake: Handshake<'a>,
    /// The GUID this bus advertised, kept for `GetId`: a client that asks must
    /// be told the same one the handshake agreed, not a fresh one.
    guid: &'a str,
    credential: PeerCredential,
    /// The bus's budget, which this connection's queued descriptors are
    /// charged against and returned to.
    quota: &'a Quota,
    /// The directory this connection is routed through.
    bus: &'a Bus,
    /// Every jail instance the broker knows, for the registration methods and
    /// for the identity below.
    instances: &'a Instances,
    /// Which jailed instance this peer belongs to, decided ONCE at accept.
    ///
    /// applications/bus.md says "at accept", and the timing is the point rather than an
    /// optimisation: a lineage is a statement about a process tree at an
    /// instant, and the instant that matters is the one the kernel attached
    /// this socket to a pid. Resolving later would let an application change
    /// what it is by outliving its own ancestors.
    identity: Identity,
    /// The authority unit this connection's descriptors are charged to: the
    /// same key admission charged, derived once from the identity above.
    key: AdmissionKey,
    /// Where this connection's outgoing frames go. Written by a thread of its
    /// own, so a peer that will not read cannot stall whoever sent to it. It
    /// owns the socket the reader reads too: one descriptor a connection.
    outbox: SharedOutbox,
    /// This connection's unique name, once it has said `Hello`. applications/bus.md: anything
    /// before `Hello` disconnects, so `None` here is a peer that has not
    /// earned the right to send anything else.
    unique: Option<String>,
    admission: Alloc,
    owners: allocation::Budget,
    /// Bytes read and not yet consumed — by the handshake before BEGIN, by the
    /// framer after it.
    inbox: Vec<u8>,
    /// Descriptors received and not yet claimed by a message's `UNIX_FDS`.
    freight: Vec<OwnedFd>,
    /// The bus-wide descriptor charge that travels with `freight`, and this
    /// key's share charge for it. Splitting the pair when a message claims
    /// descriptors moves the bus charge into that message's outgoing frame
    /// without a moment in which open descriptors are invisible to the
    /// quota, and gives the share back, since the descriptors are the
    /// recipient's to hold from there.
    freight_charge: FreightCharge,
    /// The key's freight counter, looked up once at accept; every later
    /// charge is against it, so a descriptor-bearing read scans no table.
    freight_share: DescriptorCounter,
    /// One read's bytes, reused to avoid zeroing the buffer on every read.
    chunk: [u8; READ_CHUNK],
}

/// Reserve both buffers before a method changes state. Serial assignment
/// stays at send time so ownership signals can precede their reply.
struct PreparedFrame<'a> {
    builder: message::Builder<'a>,
    signature: &'a str,
    body: Vec<u8>,
    frame: Vec<u8>,
}

impl<'a> PreparedFrame<'a> {
    fn reserve(
        storage: &Alloc,
        builder: message::Builder<'a>,
        signature: &'a str,
        bytes: usize,
    ) -> Result<Self, Ended> {
        let size = builder
            .encoded_len_for(signature, bytes)
            .map_err(|_| Ended::NoMemory)?;
        Ok(Self {
            builder,
            signature,
            body: allocation::with_capacity_in(storage, bytes).map_err(|_| Ended::NoMemory)?,
            frame: allocation::with_capacity_in(storage, size).map_err(|_| Ended::NoMemory)?,
        })
    }

    fn encode(
        self,
        serial: u32,
        fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
    ) -> Result<Vec<u8>, message::MessageError> {
        self.builder
            .serial(serial)
            .body_in(self.signature, self.body, fill)?
            .encode_in(self.frame)
    }
}

/// Strings start on a four-byte boundary and include a u32 length and NUL.
fn string_end(offset: usize, bytes: usize) -> usize {
    offset.next_multiple_of(4) + 5 + bytes
}

/// Only a method name reported before Hello comes from a borrowed frame.
/// Keep everything else in its original form until the reader logs it.
#[derive(Debug)]
pub enum Diagnostic {
    Fixed(&'static str),
    BeforeHello(String),
    Io(&'static str, io::Error),
    Authentication(crate::auth::AuthError),
    Codec(&'static str, message::MessageError),
    Unclaimed(usize),
    Descriptors(DescriptorRefusal),
    Unnegotiated(usize),
    Incomplete(usize),
    Backlog {
        bytes: usize,
        frames: usize,
        fds: usize,
    },
    Share(usize),
    Bus(usize),
}

fn write_io_error(
    out: &mut std::fmt::Formatter<'_>,
    operation: &str,
    error: &io::Error,
) -> std::fmt::Result {
    if let Some(errno) = error.raw_os_error() {
        write!(out, "{operation}: {} (os error {errno})", error.kind())
    } else {
        write!(out, "{operation}: {error}")
    }
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(text) => out.write_str(text),
            Self::BeforeHello(name) => write!(out, "{name} before Hello"),
            Self::Io(operation, error) => write_io_error(out, operation, error),
            Self::Authentication(error) => write!(out, "authentication: {error:?}"),
            Self::Codec(part, error) => write!(out, "{part}: {error}"),
            Self::Unclaimed(count) => write!(out, "{count} descriptors queued and unclaimed"),
            Self::Descriptors(refusal) => refusal.fmt(out),
            Self::Unnegotiated(count) => write!(
                out,
                "{count} descriptors arrived before BEGIN or without AGREE_UNIX_FD"
            ),
            Self::Incomplete(bytes) => write!(out, "buffered {bytes} bytes without a complete message"),
            Self::Backlog { bytes, frames, fds } => write!(
                out,
                "{bytes} bytes in {frames} frames with {fds} descriptor attachments queued and unread"
            ),
            Self::Share(held) => write!(out, "a broker message was refused by a descriptor share holding {held}"),
            Self::Bus(bytes) => write!(out, "the bus is {bytes} bytes behind"),
        }
    }
}

/// Why a connection ended. Every one of these closes the socket; they differ in
/// what gets logged, and in whether the peer did something or merely left.
#[derive(Debug)]
pub enum Ended {
    /// The peer closed its end. The ordinary case.
    PeerLeft,
    /// A waiting peer cannot be answered without more queue storage.
    NoMemory,
    /// This peer's incoming message could not be buffered.
    NoInboxMemory,
    /// Descriptor count and quota charge disagreed after decoding.
    InvalidFreight,
    /// The broker cannot safely relay the call without tracking its reply.
    NoPendingMemory,
    /// A requested name list or credential snapshot could not be stored.
    NoQueryMemory,
    /// A jail registration or portal preparation could not be stored.
    NoGrantMemory,
    PortalToken(io::Error),
    PortalPreparation(&'static str),
    /// This peer's match request could not be stored.
    NoMatchMemory,
    /// An ownership change or handover notice could not be stored.
    NoNameMemory,
    /// The peer could not be registered for Hello.
    Registration(crate::registry::RegistrationError),
    /// The peer broke the protocol. applications/bus.md's rule is that every auth error and
    /// every malformed message ends the connection.
    Refused(Diagnostic),
    /// This side could not go on.
    Failed(Diagnostic),
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        // Off the directory before anything else: a name that outlived its
        // connection would route a message to a socket nobody is reading.
        if let Some(unique) = self.unique.take() {
            // Once the pending entry is gone, either answer its caller
            // or wake it for shutdown if the error cannot be allocated.
            // Serialized with every other ownership change, so a peer's
            // `NameLost` and the next holder's `NameAcquired` cannot
            // interleave with a third transition's.
            let ordering = self.bus.ordering();
            let departure = self.bus.leave(&unique);
            // Names first, and the order is immaterial: the announcements
            // and the `NoReply`s go to disjoint sets of connections, since a
            // peer waiting on a call to this one cannot also be the peer
            // inheriting a name from it without being told two separate
            // things it can read in either order.
            for handover in &departure.handovers {
                self.announce(handover);
            }
            if departure.unique_lost {
                self.announce_change(&unique, Some(&unique), None);
            }
            drop(ordering);
            for call in departure.abandoned {
                let Some(caller) = call.caller() else {
                    call.outbox.end_wait();
                    continue;
                };
                // Numbered from the CALLER's stream, not this one. The sender
                // stamped below is the broker, which is one sender across the
                // whole bus, so two peers departing at the same counter value
                // would otherwise hand one caller two messages from
                // `org.freedesktop.DBus` carrying the same serial — and that
                // caller's ordinary broker replies are numbered from the same
                // place, so the collision does not need two departures.
                let error = message::Builder::error(
                    crate::wire::Endian::Little,
                    "org.freedesktop.DBus.Error.NoReply",
                    call.serial,
                )
                .sender(BUS_NAME)
                .destination(caller);
                self.deliver_answer(
                    &call.outbox,
                    error,
                    "the peer this call was sent to disconnected",
                );
            }
        }
        self.outbox.close();
    }
}

impl<'a> Connection<'a> {
    /// Resolve the peer once, before admission as well as authentication.
    pub fn identify(stream: &UnixStream, instances: &Instances) -> io::Result<IdentifiedPeer> {
        let mut storage = [0; crate::auth::MAX_UID_MAP_BYTES + 1];
        Self::identify_with_map(stream, instances, |pid| {
            read_peer_uid_map(pid, &mut storage)
        })
    }

    fn identify_with_map<'m>(
        stream: &UnixStream,
        instances: &Instances,
        read_map: impl FnOnce(i32) -> Result<PeerUidMap<'m>, MapError>,
    ) -> io::Result<IdentifiedPeer> {
        let credential = sys::peer_credential(stream)?;
        // Before the handshake, because this is the kernel's account of the
        // peer and the handshake is the peer's account of itself. It is taken
        // once, here, so admission and every later policy answer describe the
        // same process tree at the same instant.
        //
        // The pidfd rather than `credential.pid`: the credential carries a
        // NUMBER sampled at connect, and a peer that has since been reaped can
        // have had that number handed to somebody else. `lineage` says why the
        // handle answers it and the number cannot.
        //
        // A pidfd this kernel will not give is an identity this broker cannot
        // establish, so it is `Unknown` — which `policy` denies every peer to
        // — rather than an accept failure. The connection is still SERVED
        // because a denial a peer can read beats a socket that closed without
        // saying why; it is not served because it is trusted. Below Linux 6.5
        // no peer can be identified at all, so on such a host every
        // connection lands here and this bus routes nothing between peers.
        // That is fail-closed working as intended rather than a fallback, and
        // it is why the image pins 7.x.
        let mut authentication = PeerIdentity::unmapped(credential.uid);
        let identity = match sys::peer_pidfd(stream) {
            // Dropped at the end of this expression, and deliberately: the
            // answer is taken once, here, and never recomputed, so holding one
            // descriptor per connection would spend an fd on a question
            // nothing asks again.
            Ok(pidfd) => match Self::peer_authentication(
                &RealProcfs,
                pidfd.as_raw_fd(),
                credential,
                read_map,
            ) {
                Ok(resolved) => {
                    authentication = resolved;
                    instances.resolve(&RealProcfs, pidfd.as_raw_fd())
                }
                Err(MapError::Invalid(reason)) => {
                    Identity::Unknown(std::borrow::Cow::Borrowed(reason))
                }
                Err(MapError::Read(io::ErrorKind::OutOfMemory)) => {
                    Identity::Unknown(std::borrow::Cow::Borrowed("no memory for the peer UID map"))
                }
                Err(MapError::Read(kind)) => {
                    instances.unknown(format_args!("peer authentication identity failed: {kind}"))
                }
            },
            Err(why) => Self::unidentifiable(instances, why),
        };
        Ok(IdentifiedPeer {
            credential,
            identity: instances.constrain(credential.uid, identity),
            authentication,
        })
    }

    /// Bracket the UID-map read with the same process pin used for lineage.
    /// The map selects only the EXTERNAL claim; it grants no application role.
    fn peer_authentication<'m>(
        procfs: &dyn Procfs,
        pidfd: RawFd,
        credential: PeerCredential,
        read_map: impl FnOnce(i32) -> Result<PeerUidMap<'m>, MapError>,
    ) -> Result<PeerIdentity, MapError> {
        let invalid = || MapError::Invalid("the peer process pin could not be established");
        let Named::Pid(pid) = procfs.named_by(pidfd) else {
            return Err(invalid());
        };
        if pid <= 0 || pid != credential.pid {
            return Err(invalid());
        }
        let identity = match read_map(pid)? {
            PeerUidMap::SameNamespace => PeerIdentity::unmapped(credential.uid),
            PeerUidMap::Extent(map) => {
                PeerIdentity::from_uid_map(credential.uid, map).ok_or(MapError::Invalid(
                    "the peer UID map is malformed, unsupported or lacks UID coverage",
                ))?
            }
        };
        if procfs.named_by(pidfd) != Named::Pid(pid) {
            return Err(invalid());
        }
        Ok(identity)
    }

    /// Take a peer the listener accepted. Test callers that do not have an
    /// outer admission loop use this convenience path; the daemon uses
    /// `identify` followed by `accept_identified` so quota and policy consume
    /// one answer.
    pub fn accept(
        stream: UnixStream,
        guid: Guid<'a>,
        quota: &'a Quota,
        bus: &'a Bus,
        instances: &'a Instances,
    ) -> io::Result<Self> {
        let identified = Self::identify(&stream, instances)?;
        Self::accept_identified(stream, guid, quota, bus, instances, identified)
    }

    pub fn accept_identified(
        stream: UnixStream,
        guid: Guid<'a>,
        quota: &'a Quota,
        bus: &'a Bus,
        instances: &'a Instances,
        identified: IdentifiedPeer,
    ) -> io::Result<Self> {
        let owners = allocation::Budget::root_in(&quota.storage, usize::MAX, usize::MAX)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        Self::accept_in(stream, guid, quota, bus, instances, identified, owners)
    }

    fn accept_in(
        stream: UnixStream,
        guid: Guid<'a>,
        quota: &'a Quota,
        bus: &'a Bus,
        instances: &'a Instances,
        identified: IdentifiedPeer,
        owners: allocation::Budget,
    ) -> io::Result<Self> {
        let guid_text = guid.as_str();
        let key = identified.admission_key();
        // The key's two counters, looked up once: the outbox draws on the
        // queued count and every read on the freight count.
        let shares = quota
            .try_share_of(&key)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let outbox = bus
            .try_outbox_for(&owners, stream, shares.queued)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        Ok(Connection {
            shake: Handshake::new(identified.authentication, guid),
            guid: guid_text,
            credential: identified.credential,
            quota,
            bus,
            instances,
            identity: identified.identity,
            outbox,
            unique: None,
            admission: Alloc::UNLIMITED,
            owners,
            chunk: [0; READ_CHUNK],
            inbox: Vec::new(),
            freight: Vec::new(),
            freight_charge: quota
                .charge_freight(&shares.freight, &key, 0)
                .map_err(|_| io::ErrorKind::OutOfMemory)?,
            freight_share: shares.freight,
            key,
        })
    }

    /// Which process is on this connection, proved rather than sampled.
    ///
    /// **What the pidfd buys is liveness, not a different number**, and a
    /// review corrected an earlier draft of this comment that implied
    /// otherwise. `SO_PEERCRED` and `SO_PEERPIDFD` render the same
    /// `sk->sk_peer_pid`, so whenever `named_by` answers a pid at all it is
    /// the pid `credential.pid` already held. The difference is the question
    /// each can answer: the socket's number is a value the kernel sampled at
    /// `connect(2)` and will keep reporting after the process behind it has
    /// been reaped and the allocator has handed the number on, at which point
    /// a registry keyed on it attributes the registration to whoever holds it
    /// now. The descriptor answers whether that has happened. So this is
    /// `credential.pid` plus the kernel's word that it has not been freed --
    /// and the word is the whole of the value.
    ///
    /// Taken fresh at each registry call rather than kept from accept. Kept,
    /// it would be one descriptor per connection held for the whole of its
    /// life to answer a question two methods ask at most twice per launch --
    /// and `Complete` arrives on a DIFFERENT connection from `Register`
    /// anyway, because td-jail closes every descriptor above stderr between
    /// the two, so a handle cached at accept would not span the pair that
    /// needs it.
    ///
    /// `None` means the peer could not be identified, and both callers refuse
    /// on it. What this proves is exactly one thing: the pair names a process
    /// that is this connection's peer and has NOT BEEN REAPED, so its number
    /// is still exclusively its own. Not "is running" -- a zombie's `fdinfo`
    /// still reports its pid, which is right, because an unreaped pid is an
    /// unavailable pid and availability is the only property at issue.
    /// Proving the two PHASES are the same process is the registry's job, and
    /// it uses the start time.
    ///
    /// `Unreadable` is `None` as firmly as `Reaped` is, and that arm is why
    /// this takes an injected `/proc` rather than reaching for `RealProcfs`
    /// itself. It means the broker could not read the descriptor's `fdinfo` —
    /// `EMFILE`, or a format it does not recognise — which is precisely the
    /// state in which falling back to the sampled number would be worst. No
    /// live kernel can be made to produce it on demand, so a version that
    /// answered `Some(self.credential.pid)` there survived the whole suite
    /// until the seam was here.
    ///
    /// The `/proc` read is BRACKETED by two reads of the pidfd, exactly as
    /// `resolve`'s walk is, and a review found the version without it. One
    /// read is not enough: the peer can be reaped and its number reused
    /// between the pidfd read and the `stat`, and phase one would then record
    /// the impostor's start time — while the peer that transferred its socket
    /// away before dying still has a controller on the other end to take
    /// delivery of the token. Both later checks would agree with each other
    /// about a process that was never this connection's peer. With the second
    /// read the argument is the walk's: if the pidfd names the same pid
    /// afterwards, the peer was never reaped in between, so its number was
    /// never free, so the `/proc` entry read while it ran was the peer's.
    ///
    /// The descriptor is held across both reads. Dropping it in between would
    /// return its NUMBER to this process's descriptor table, and the second
    /// read could then be of something else entirely.
    fn caller_process(&self, procfs: &dyn Procfs) -> Option<(Caller, Stat, OwnedFd)> {
        let pidfd = sys::peer_pidfd(self.outbox.stream()).ok()?;
        let Named::Pid(pid) = procfs.named_by(pidfd.as_raw_fd()) else {
            return None;
        };
        let Reading::Of(stat) = procfs.stat(pid) else {
            return None;
        };
        match procfs.named_by(pidfd.as_raw_fd()) {
            Named::Pid(again) if again == pid => Some((
                Caller {
                    pid,
                    starttime: stat.starttime,
                },
                stat,
                pidfd,
            )),
            _ => None,
        }
    }

    fn caller(&self, procfs: &dyn Procfs) -> Option<Caller> {
        self.caller_process(procfs)
            .map(|(caller, _stat, _pidfd)| caller)
    }

    /// A peer whose pidfd the kernel would not give.
    ///
    /// Split out of `accept` so the arm can be redded at all: every kernel td
    /// runs on answers `SO_PEERPIDFD`, so nothing a test can do reaches this
    /// branch through the real call, and a mutation of it to `Unconfined` —
    /// which is the whole failure this design exists to prevent — survived the
    /// entire suite before the seam was here.
    fn unidentifiable(instances: &Instances, why: io::Error) -> Identity {
        let error = Diagnostic::Io("getsockopt(SO_PEERPIDFD)", why);
        instances.unknown(format_args!("the peer's pidfd could not be taken: {error}"))
    }

    pub fn credential(&self) -> PeerCredential {
        self.credential
    }

    pub fn authenticated_uid(&self) -> Option<u32> {
        self.shake.uid()
    }

    /// Serve this peer until it leaves or breaks the protocol.
    ///
    /// Two threads: this one reads, and the writer below drains the outbox.
    /// EVERY outgoing byte goes through that one writer, the handshake's OK
    /// line included. Writing the handshake here and routed messages there
    /// would be two writers on one socket, and nothing but the order things
    /// happen to occur in would stop them interleaving halfway through a
    /// frame — a bug that would appear only once a peer was busy.
    pub fn serve(&mut self) -> Ended {
        let Ok(writing) = self.outbox.try_clone() else {
            return Ended::NoMemory;
        };
        let writer = std::thread::Builder::new().spawn(move || {
            let mut numbers = [0; sys::MAX_FDS];
            while let Some(frame) = writing.take() {
                let size = frame.bytes.len();
                let raw = frame
                    .descriptors
                    .as_ref()
                    .map(|fds| fds.raw(&mut numbers))
                    .unwrap_or(&[]);
                let fds = raw.len();
                let outcome = write_frame(writing.stream(), &frame.bytes, raw);
                // Dropped BEFORE the bytes and descriptor count are given
                // back, so the moment the budgets say this connection is
                // holding nothing is a moment at which it really is.
                drop(frame);
                writing.finished(size, fds);
                if let Err(why) = outcome {
                    // The peer is unreachable. Closing is what tells everyone
                    // queuing to it to stop, and what wakes the reader.
                    use io::Write;
                    let _ = writeln!(io::stderr().lock(), "td-busd: {why}");
                    writing.close();
                    return;
                }
            }
        });
        let writer = match writer {
            Ok(handle) => handle,
            Err(error) => return Ended::Failed(Diagnostic::Io("cannot spawn a writer", error)),
        };
        let ended = loop {
            match self.pump() {
                Ok(true) => {}
                Ok(false) => break Ended::PeerLeft,
                Err(ended) => break ended,
            }
        };
        // Seal, then flush, then close. The last thing a connection is told
        // is usually WHY it is ending, and closing on the spot throws that
        // away: a peer that makes a bad call and then a fatal one would get a
        // bare EOF rather than the error reply the broker had already written
        // for it. The flush is bounded because the peer may be alive and
        // simply not reading, in which case the writer is blocked in `sendmsg`
        // and would never finish on its own.
        self.outbox.seal();
        self.outbox.flush_within(FAREWELL);
        self.outbox.close();
        let _ = writer.join();
        ended
    }

    /// Charge `arrived` descriptors this read installed, against this
    /// connection's unclaimed bound, its key's share and the bus's budget, in
    /// that order, and fold the charge into the freight's. A refusal ends the
    /// connection with the descriptors still owned by the caller's receive,
    /// which drops them on the way out.
    fn charge_arrivals(&mut self, arrived: usize) -> Result<(), Ended> {
        // This connection's own unclaimed bound first: it is the narrower
        // diagnosis, and the share below is the same size, so a single
        // flooding connection would otherwise always be named by its share.
        let unclaimed = self.freight.len().saturating_add(arrived);
        if unclaimed > MAX_QUEUED_FDS {
            return Err(Ended::Refused(Diagnostic::Unclaimed(unclaimed)));
        }
        allocation::reserve_vec(&self.admission, &mut self.freight, arrived)
            .map_err(|_| Ended::NoInboxMemory)?;
        // Charged BEFORE they join the queue, so a refusal drops them here
        // rather than leaving the bus's count and this connection's disagreeing.
        let charge = match self
            .quota
            .charge_freight(&self.freight_share, &self.key, arrived)
        {
            Ok(charge) => charge,
            // An instance over its own share is refused and nobody else
            // pays: the pressure is its own, and relieving a holder would
            // make another peer's connection the price of it.
            Err(refusal @ (DescriptorRefusal::OverShare { .. } | DescriptorRefusal::NoMemory)) => {
                return Err(Ended::Refused(Diagnostic::Descriptors(refusal)));
            }
            Err(refusal @ DescriptorRefusal::OverBus { .. }) => {
                let (charge, relieved) = charge_under_pressure(
                    refusal,
                    || {
                        self.quota
                            .charge_freight(&self.freight_share, &self.key, arrived)
                    },
                    || self.bus.relieve_largest_descriptors(),
                );
                if relieved != 0 {
                    eprintln!(
                        "td-busd: descriptor budget pressure disconnected {relieved} holders"
                    );
                }
                charge.map_err(|refusal| Ended::Refused(Diagnostic::Descriptors(refusal)))?
            }
        };
        // `charge_freight` above and the zero charge installed by `accept`
        // both draw on the counters this connection kept. A different owner
        // means an internal ownership invariant was broken; it is not peer
        // input.
        self.freight_charge.absorb(charge).map_err(|_| {
            Ended::Failed(Diagnostic::Fixed(
                "descriptor charges came from different buses or keys",
            ))
        })?;
        Ok(())
    }

    /// One read, and everything that read makes possible. `Ok(false)` means the
    /// peer closed its end.
    fn pump(&mut self) -> Result<bool, Ended> {
        // A Linux stream's ancillary data is a barrier: one `recvmsg` may
        // return bytes sent before the control-bearing write together with
        // that write and its descriptors. D-Bus requires those descriptors
        // to occur between the first and last bytes of their own message, so
        // never let one receive cross the end of the frame currently being
        // assembled. Otherwise a descriptor attached to the next message can
        // be offered to this one. Authentication is read one byte at a time
        // for the same reason: until BEGIN is complete there is no message
        // boundary to cap against, and this is a cold, bounded prefix.
        let limit = if !self.shake.begun() {
            1
        } else {
            match message::frame_len(&self.inbox) {
                Ok(Some(length)) => length.saturating_sub(self.inbox.len()),
                Ok(None) => message::HEADER_LEN.saturating_sub(self.inbox.len()),
                // `advance_messages` reports this after every receive. This
                // arm exists only to keep an invalid buffered header from
                // turning the receive window into an accidental whole chunk.
                Err(_) => 1,
            }
            .clamp(1, self.chunk.len())
        };
        let read = match self.chunk.get_mut(..limit) {
            Some(window) => sys::receive(self.outbox.stream(), window),
            None => {
                return Err(Ended::Failed(Diagnostic::Fixed(
                    "the receive window exceeds its buffer",
                )))
            }
        };
        let received = read.map_err(|error| {
            // `InvalidData` is this layer's word for "the peer sent something
            // the protocol does not allow" — a truncated control buffer is
            // the peer over-sending descriptors, not this side failing. Logged
            // as `Failed` it would read as our fault in the one log an
            // operator has, which is how an attack goes down as a glitch.
            if error.kind() == io::ErrorKind::InvalidData {
                Ended::Refused(Diagnostic::Fixed(
                    "read: ancillary descriptor data was truncated",
                ))
            } else {
                Ended::Failed(Diagnostic::Io("read: recvmsg", error))
            }
        })?;
        if received.count == 0 {
            return Ok(false);
        }
        // applications/bus.md: a client that skips `NEGOTIATE_UNIX_FD` is refused any message
        // carrying a descriptor, per the specification. `AGREE_UNIX_FD` is the
        // server's half of that exchange, and a peer that never asked has no
        // business sending one.
        //
        // BEGIN is required too. The one-byte authentication reads above mean
        // a descriptor observed before BEGIN was attached to an auth byte,
        // before the first byte of any D-Bus message, and is invalid rather
        // than freight a future message may claim.
        //
        // The descriptors are already owned by `received`, so this refusal
        // CLOSES them on the way out: the ordering rule holds through this
        // path exactly as it does through a truncated control buffer.
        if received.fd_count != 0 && (!self.shake.unix_fd() || !self.shake.begun()) {
            return Err(Ended::Refused(Diagnostic::Unnegotiated(received.fd_count)));
        }
        // Descriptors are queued the moment they arrive, already owned. They
        // are claimed later by the message whose UNIX_FDS says so — which may
        // be in this read or a later one, since the kernel attaches them to
        // whichever write carried them and a peer may split a message anywhere.
        // Reserve both buffers before charging or appending either part.
        let read = received.count.min(self.chunk.len());
        allocation::reserve_vec(&self.admission, &mut self.inbox, read)
            .map_err(|_| Ended::NoInboxMemory)?;
        if received.fd_count != 0 {
            self.charge_arrivals(received.fd_count)?;
            for fd in received.into_fds() {
                allocation::push_in(&self.admission, &mut self.freight, fd)
                    .map_err(|_| Ended::NoInboxMemory)?;
            }
        }
        // The reservation above covers this resize. Copy a whole chunk
        // instead of pushing individual bytes in the receive loop.
        let start = self.inbox.len();
        let end = start.checked_add(read).ok_or(Ended::NoInboxMemory)?;
        allocation::resize_in(&self.admission, &mut self.inbox, end, 0)
            .map_err(|_| Ended::NoInboxMemory)?;
        if let (Some(target), Some(source)) =
            (self.inbox.get_mut(start..end), self.chunk.get(..read))
        {
            target.copy_from_slice(source);
        } else {
            return Err(Ended::NoInboxMemory);
        }
        if !self.shake.begun() {
            self.advance_handshake()?;
        }
        if self.shake.begun() {
            self.advance_messages()?;
        }
        // AFTER the drain, never before it. What bounds this buffer is
        // `message::frame_len` refusing a body past `MAX_BODY_BYTES` or a
        // field array past `MAX_HEADER_FIELDS_BYTES` — not anything in this
        // module — and, before BEGIN, `auth`'s own line and command caps. So
        // what remains here is always an incomplete message and always
        // smaller than the largest complete one. Checked ahead of the drain
        // instead — where the first draft had it — the only thing it can
        // catch is a legitimate maximum-sized message whose last read
        // straddled the end of it, which is a refusal of a peer that did
        // nothing wrong. It stays as a backstop against those codec ceilings
        // changing, and is deliberately NOT the thing relied on.
        if self.inbox.len() > MAX_MESSAGE {
            return Err(Ended::Refused(Diagnostic::Incomplete(self.inbox.len())));
        }
        Ok(true)
    }

    fn advance_handshake(&mut self) -> Result<(), Ended> {
        let fed =
            self.shake
                .feed_in(&self.admission, &self.inbox)
                .map_err(|error| match error {
                    crate::auth::AuthError::NoMemory => Ended::NoInboxMemory,
                    other => Ended::Refused(Diagnostic::Authentication(other)),
                })?;
        if !fed.reply.is_empty() {
            self.queue_own(fed.reply)?;
        }
        self.outbox.set_unix_fd(self.shake.unix_fd());
        // `consumed` stops at BEGIN, so whatever a client pipelined behind it
        // stays in the inbox and is framed below rather than swallowed here.
        self.inbox.drain(..fed.consumed.min(self.inbox.len()));
        Ok(())
    }

    fn advance_messages(&mut self) -> Result<(), Ended> {
        loop {
            let length = match message::frame_len(&self.inbox) {
                Ok(Some(length)) => length,
                Ok(None) => return Ok(()),
                Err(error) => {
                    return Err(Ended::Refused(Diagnostic::Codec("frame", error)));
                }
            };
            // Dispatch from the inbox itself. Restore its storage even if
            // the message is refused, without retaining a second full frame.
            let mut inbox = std::mem::take(&mut self.inbox);
            let Some(frame) = inbox.get(..length) else {
                self.inbox = inbox;
                return Ok(());
            };
            let dispatched = self.dispatch(frame);
            inbox.drain(..length);
            self.inbox = inbox;
            dispatched?;
        }
    }

    /// One complete message and the descriptor freight received while reading
    /// only that frame. `pump` caps every receive at this frame's end, so the
    /// codec's equality check is both directions: missing and surplus
    /// descriptors disconnect the sender here rather than drifting into an
    /// adjacent message.
    fn dispatch(&mut self, frame: &[u8]) -> Result<(), Ended> {
        let available = u32::try_from(self.freight.len()).unwrap_or(u32::MAX);
        let (message, _) = message::decode_from_client_in(frame, available, |args, value| {
            allocation::push_in(&self.admission, args, value)
                .map_err(|_| message::MessageError::NoStorage)
        })
        .map_err(|error| match error {
            message::MessageError::NoStorage => Ended::NoInboxMemory,
            other => Ended::Refused(Diagnostic::Codec("message", other)),
        })?;
        let wanted = usize::try_from(message.fields.unix_fds.unwrap_or(0)).unwrap_or(0);
        // Equality was established by `decode_from_client_in`, and every charge
        // was absorbed before its fd joined `freight`. Failure here therefore
        // names an internal ownership invariant rather than a second peer
        // input check.
        let (charge, sender_share) = self
            .freight_charge
            .split(wanted)
            .ok_or(Ended::InvalidFreight)?
            .into_halves();
        let descriptors = if wanted == 0 {
            drop(charge);
            None
        } else {
            let claimed = std::mem::take(&mut self.freight);
            Some(
                Descriptors::new(&self.owners, claimed, charge).map_err(|error| match error {
                    DescriptorError::InvalidCharge => Ended::InvalidFreight,
                    DescriptorError::NoMemory => Ended::NoInboxMemory,
                })?,
            )
        };

        // A message type this version does not know is IGNORED, which the
        // specification requires and which has to be decided HERE rather than
        // in the relay. A draft refused it in `restamp`, so the disposition
        // depended on whether the destination happened to exist: the same
        // message was silently dropped when addressed to a name nobody owned
        // and disconnected the sender when addressed to a live peer. One rule,
        // one place, before anything looks at where it was going.
        //
        // Below the Hello gate, so an unknown type from a nameless connection
        // still disconnects: applications/bus.md's rule is that ANYTHING before `Hello` does.
        //
        // applications/bus.md: `Hello` first, and anything before it disconnects. The rule is
        // the specification's and it is load-bearing here rather than
        // ceremonial — a peer with no unique name has no SENDER to stamp on
        // what it sends, so routing it would mean delivering a message whose
        // origin the recipient cannot check.
        //
        // A `Hello` with no DESTINATION counts. Real clients set one and the
        // specification says to, but there is nothing else a connection with
        // no name could be addressing: the broker is the only peer it can
        // reach. Requiring the field made the `None` alternative in the match
        // below unreachable — a dead arm shaped like a live case, which is the
        // same fault as the dead branch this file removed above — and it turned
        // a lenient case into a disconnect whose reason read "Hello before
        // Hello". The INTERFACE is not checked for the same reason.
        let is_hello = message.kind == message::MessageType::MethodCall
            && message.fields.member == Some("Hello")
            && matches!(message.fields.destination, None | Some(BUS_NAME))
            && matches!(message.fields.interface, None | Some(BUS_NAME))
            && on_the_bus_object(&message);
        if self.unique.is_none() && !is_hello {
            // The reason is spelled out rather than reported as "Hello before
            // Hello", which is what a peer got when it sent a `Hello` this
            // broker did not recognise AS one.
            let unnamed = Diagnostic::Fixed("a message before Hello");
            let why = match message.fields.member {
                Some("Hello") => Diagnostic::Fixed(
                    "a Hello that is not org.freedesktop.DBus.Hello \
                     at /org/freedesktop/DBus before Hello",
                ),
                Some(member) => allocation::string_in(&self.admission, member)
                    .map(Diagnostic::BeforeHello)
                    .unwrap_or(unnamed),
                None => unnamed,
            };
            return Err(Ended::Refused(why));
        }

        // What may be answered at all. Replying to a signal, a method return
        // or an error is itself a protocol violation — the specification
        // reserves replies for METHOD_CALL — and a message type this version
        // does not know must be IGNORED rather than answered or refused.
        // `NO_REPLY_EXPECTED` withdraws the reply from a call that would
        // otherwise take one, and a sender that set it is not waiting.
        //
        // The first draft answered everything, which is the more obvious
        // reading of "never leave a caller waiting" and the wrong one: a
        // caller that is not waiting cannot be left waiting, and an error
        // addressed to a signal is a message its sender has no serial for.
        let wants_reply = message.kind == message::MessageType::MethodCall
            && message.flags & message::FLAG_NO_REPLY_EXPECTED == 0;

        // Stated once, here, rather than left to emerge from three places
        // that each happen to drop it: `wants_reply` is false for any type
        // that is not a method call, so the bus path and both routing paths
        // would all fall through to `Ok(())` on their own. That makes this
        // early return invisible to behaviour — the red-check records it as
        // uncoverable for exactly that reason — and keeping it is still right.
        // A rule that holds because three unrelated branches agree is a rule
        // that stops holding when one of them changes. It also keeps a peer
        // from writing one relay-failure line to the journal per message.
        if matches!(message.kind, message::MessageType::Unknown(_)) {
            return Ok(());
        }

        // Addressed to the broker, or to a peer?
        let mut descriptors = descriptors;
        let outcome = match message.fields.destination {
            Some(BUS_NAME) | None if is_hello => self.say_hello(&message, wants_reply),
            Some(BUS_NAME) => self.bus_method(&message, wants_reply),
            Some(destination) => self.route(&message, destination, wants_reply, descriptors.take()),
            // No DESTINATION and not `Hello`. A SIGNAL without one is a
            // broadcast and is selected by each recipient's installed match
            // rules. A method CALL without one is the opposite case: the
            // caller is waiting on a serial but named no callee, so it is told
            // rather than left to time out.
            None if message.kind == message::MessageType::Signal => {
                self.broadcast(&message, descriptors.take())
            }
            None if wants_reply => self.refuse(
                &message,
                "org.freedesktop.DBus.Error.NotSupported",
                "a method call must name a destination on this bus",
            ),
            None => Ok(()),
        };
        // The sender's share is given back only now, with each recipient's
        // key charged for its copy or the message dropped: given back at the
        // split, a batch in dispatch was in nobody's count, and several
        // connections of one key could fill the bus with such batches.
        drop(sender_share);
        outcome
    }

    /// `Hello`: the connection earns its unique name and is told what it is.
    ///
    /// `wants_reply` is honoured here as everywhere else. A `Hello` carrying
    /// `NO_REPLY_EXPECTED` is a strange thing for a client to send, but it
    /// changes state, so it still earns the name and simply is not answered —
    /// a draft answered it regardless, which made this the single method that
    /// ignored the flag. The `td.Jail1` pair follows the same rule from the
    /// other side of `bus_method`'s guard.
    fn say_hello(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        if self.unique.is_some() {
            // The specification says a second `Hello` is an error, and applications/bus.md says
            // the connection ends. A peer that asks twice has lost track of
            // its own identity, which is not a state to keep serving.
            return Err(Ended::Refused(Diagnostic::Fixed("Hello twice")));
        }
        let (unique, pending) = self
            .bus
            .reserve(
                &self.admission,
                &self.outbox,
                self.credential.uid,
                self.credential.pid,
                &self.identity,
            )
            .map_err(Ended::Registration)?;
        if wants_reply {
            let builder = message::Builder::method_return(message.endian, message.serial)
                .sender(BUS_NAME)
                .destination(&unique);
            let reply =
                PreparedFrame::reserve(&self.admission, builder, "s", string_end(0, unique.len()))?;
            let reply = self.encode_reply(reply, |writer| writer.string(&unique))?;
            self.queue_own(reply)?;
        }
        // Routable only now: the reply is already ahead of anything another
        // peer can aim at this name.
        pending.publish().map_err(Ended::Registration)?;
        self.unique = Some(unique);
        // A unique name is a name this connection now OWNS, and the reference
        // daemon announces it like any other. The `Hello` reply carries the
        // same fact, so this is compatibility rather than news: a client that
        // waits for `NameAcquired` before it considers itself connected would
        // otherwise wait for ever. After `publish`, because the announcement
        // is routed through the directory to reach this connection's outbox.
        if let Some(name) = self.unique.as_deref() {
            self.announce_change(name, None, Some(name));
        }
        Ok(())
    }

    /// The bus's own interface: what a peer may ask the broker itself.
    ///
    /// Everything here is answered from the directory, and none of it reaches
    /// another peer. applications/bus.md's rule for the rest is `UnknownMethod` rather than
    /// silence — a client that calls a method this bus does not have should
    /// find out now, not on a reply that never comes. A missing method is
    /// honestly absent rather than quietly accepted, because a client told an
    /// operation succeeded and then given none of its effects is worse off
    /// than one told there is no such method.
    fn bus_method(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        let member = message.fields.member.unwrap_or("");
        let interface = message.fields.interface;
        // INTERFACE is optional in a method call, so a message that omits it is
        // taken at its member. One that names a DIFFERENT interface is not: a
        // `Ping` sent to the bus on some application's interface is that
        // application's method, and answering it here would be the broker
        // impersonating a peer.
        let on = |name: &str| interface.is_none() || interface == Some(name);
        // `org.freedesktop.DBus`'s methods live on ONE object. `Peer` does
        // not — the specification puts it on every object a connection
        // exposes — so `Ping` is answered wherever it is addressed and the
        // rest is answered only at the broker's own path. Without this, a
        // call to `/org/example/Thing` addressed to the bus name would be
        // answered by the broker as though it were that object.
        let here = on_the_bus_object(message);
        // td's own interface, at td's own object. It is NOT on
        // `org.freedesktop.DBus`: that interface is the specification's, and a
        // broker that hangs private methods off it is inventing standard
        // surface. A separate object keeps the rule that applications/bus.md's "the broker's
        // own methods are at the broker's own object" states — each interface
        // answers where it lives, and nothing else.
        //
        // These two sit ABOVE the no-reply guard, which a draft did not do.
        // `NO_REPLY_EXPECTED` means "do not send me the reply", not "do not do
        // the work", and together with `Hello` these are the only bus methods
        // that change anything. A `Complete` dropped for want of a reply would
        // leave a jailed application with no registration on record, which
        // resolves `Unconfined` — the one answer applications/portals.md exists to prevent.
        //
        // Which makes the TYPE guard explicit rather than incidental. The
        // no-reply guard was doing that job by accident: `wants_reply` is
        // false for every message type that is not a method call, so nothing
        // below it could ever run for a signal. Moving these two above it took
        // them out from behind that, and a review found a SIGNAL named
        // `Register` at this path registering an instance. `say_hello`'s
        // caller has always tested the kind explicitly; these two now do too.
        let is_call = message.kind == message::MessageType::MethodCall;
        let jail_method = matches!(member, "Register" | "Complete")
            && is_call
            && on_the_jail_object(message)
            && on(JAIL_INTERFACE);
        if jail_method {
            // A jailed peer cannot rewrite its own confinement record.
            // Unconfined peers reach the registry. The stock registry refuses
            // human-UID registration and binds application principals to their
            // deployment grants before creating a pending instance.
            if !policy::may_register(&self.identity) {
                return self.refuse_if_wanted(
                    message,
                    "org.freedesktop.DBus.Error.AccessDenied",
                    "td.Jail1 is for callers this broker has placed outside a jail",
                    wants_reply,
                );
            }
            return match member {
                "Register" => self.jail_register(message, wants_reply),
                "Complete" => self.jail_complete(message, wants_reply),
                // Unreachable through `jail_method`, which names the same two.
                // Spelled out anyway: a third member added to that list would
                // otherwise arrive here and be COMPLETED, twenty lines away
                // from the edit that caused it.
                _ => Ok(()),
            };
        }
        let portal_method = matches!(member, "Prepare" | "Activate")
            && is_call
            && on_the_portal_object(message)
            && on(PORTAL_INTERFACE);
        if portal_method {
            return match member {
                "Prepare" => self.portal_prepare(message, wants_reply),
                "Activate" => self.portal_activate(message, wants_reply),
                _ => Ok(()),
            };
        }
        // `RequestName` and `ReleaseName` CHANGE something, so they belong up
        // here with the jail methods rather than below the gate: a caller that
        // set `NO_REPLY_EXPECTED` has withdrawn the REPLY, not the work, and a
        // draft that left them below silently did nothing at all for it.
        let name_method =
            matches!(member, "RequestName" | "ReleaseName") && is_call && here && on(BUS_NAME);
        if name_method {
            return match member {
                "RequestName" => self.acquire_name(message, wants_reply),
                "ReleaseName" => self.give_up_name(message, wants_reply),
                // Unreachable through `name_method`, which names the same two,
                // and spelled out for the reason the jail dispatch above is.
                _ => Ok(()),
            };
        }
        let match_method =
            matches!(member, "AddMatch" | "RemoveMatch") && is_call && here && on(BUS_NAME);
        if match_method {
            return self.change_match(message, member == "AddMatch", wants_reply);
        }
        // Everything below is a question rather than a change, so a peer that
        // is not waiting for an answer simply gets none.
        if !wants_reply {
            return Ok(());
        }
        match member {
            "Ping" if on(PEER_INTERFACE) => {
                if !self.takes(message, "")? {
                    return Ok(());
                }
                self.answer(message, "", 0, |_| Ok(()))
            }
            "GetId" if here && on(BUS_NAME) => {
                if !self.takes(message, "")? {
                    return Ok(());
                }
                self.answer(message, "s", string_end(0, self.guid.len()), |writer| {
                    writer.string(self.guid)
                })
            }
            "ListNames" if here && on(BUS_NAME) => {
                if !self.takes(message, "")? {
                    return Ok(());
                }
                let names = self
                    .bus
                    .visible_names(&self.admission, &self.identity, self.unique.as_deref())
                    .map_err(|_| Ended::NoQueryMemory)?;
                let visible = policy::may_see(&self.identity, self.unique.as_deref(), BUS_NAME)
                    .then_some(BUS_NAME);
                let listed = || visible.into_iter().chain(names.iter());
                let bytes = listed().fold(4, |end, name| string_end(end, name.len()));
                self.answer(message, "as", bytes, |writer| {
                    writer.array("s", |inner| {
                        for name in listed() {
                            inner.string(name)?;
                        }
                        Ok(())
                    })
                })
            }
            // td has no service activation: nothing on this bus starts because
            // it was called. An empty list is the true answer, and it is the
            // one that lets a client get on with its life.
            "ListActivatableNames" if here && on(BUS_NAME) => {
                if !self.takes(message, "")? {
                    return Ok(());
                }
                self.answer(message, "as", 4, |writer| writer.array("s", |_| Ok(())))
            }
            // No activation is performed. GDBus nevertheless probes this
            // method while constructing a proxy for an already-running
            // service, and treats `UnknownMethod` as fatal before it can ask
            // `GetNameOwner`. Report that a visible live service is already
            // running and report every other name as unavailable, without
            // starting a process or revealing a hidden owner.
            "StartServiceByName" if here && on(BUS_NAME) => {
                let Some(asked) = self.start_service_arguments(message)? else {
                    return Ok(());
                };
                let running = self.may_see(asked)
                    && (asked == BUS_NAME || self.bus.owner_of(asked).is_some());
                if running {
                    self.answer(message, "u", 4, |writer| {
                        writer.uint32(2);
                        Ok(())
                    })
                } else {
                    self.refuse(
                        message,
                        "org.freedesktop.DBus.Error.ServiceUnknown",
                        "the service is not available on this bus",
                    )
                }
            }
            "NameHasOwner" if here && on(BUS_NAME) => {
                let Some(asked) = self.bus_name_argument(message)? else {
                    return Ok(());
                };
                let held = self.may_see(asked)
                    && (asked == BUS_NAME || self.bus.owner_of(asked).is_some());
                self.answer(message, "b", 4, move |writer| {
                    writer.bool(held);
                    Ok(())
                })
            }
            "GetNameOwner" if here && on(BUS_NAME) => {
                let Some(asked) = self.bus_name_argument(message)? else {
                    return Ok(());
                };
                // The bus owns its own name, and says so: a client that asks
                // who `org.freedesktop.DBus` is should not be told nobody.
                //
                // The answer is the OWNER's unique name, which for a unique
                // name is itself and for a well-known one is whoever holds
                // it. That is the whole use of the method: a client resolves
                // a name once and then matches the sender of what arrives.
                //
                // The policy is asked BEFORE the directory, as everywhere
                // else here: `route` gives the reason — deciding after the
                // lookup leaves the refusal's TIMING dependent on the fact
                // the refusal exists to withhold — and a draft of this arm
                // resolved first and filtered the result.
                if !self.may_see(asked) {
                    return self.no_such_owner(message);
                }
                if asked == BUS_NAME {
                    return self.answer(message, "s", string_end(0, BUS_NAME.len()), |writer| {
                        writer.string(BUS_NAME)
                    });
                }
                let owner = self.bus.owner_of(asked);
                let Some(unique) = owner.as_ref().and_then(|owner| owner.as_str()) else {
                    return self.no_such_owner(message);
                };
                self.answer(message, "s", string_end(0, unique.len()), |writer| {
                    writer.string(unique)
                })
            }
            // What the kernel says about whoever is behind a name. td's
            // confinement story rests on this being the broker's answer rather
            // than the peer's: an application that asks who called it is asking
            // `SO_PEERCRED`, taken once at accept and not re-derived from
            // anything the caller sent.
            "GetConnectionUnixUser" if here && on(BUS_NAME) => {
                let Some(asked) = self.bus_name_argument(message)? else {
                    return Ok(());
                };
                match self.credentials_for(asked) {
                    // A uid of 0 is root, not "unknown", so this needs no
                    // guard where the pid below does.
                    Some((uid, _)) => self.answer(message, "u", 4, move |writer| {
                        writer.uint32(uid);
                        Ok(())
                    }),
                    None => self.no_such_owner(message),
                }
            }
            "GetConnectionUnixProcessID" if here && on(BUS_NAME) => {
                let Some(asked) = self.bus_name_argument(message)? else {
                    return Ok(());
                };
                match self.credentials_for(asked) {
                    None => self.no_such_owner(message),
                    Some((_, pid)) => match self.pid_to_tell(pid) {
                        Some(pid) => self.answer(message, "u", 4, move |writer| {
                            writer.uint32(pid);
                            Ok(())
                        }),
                        // The name IS here; its pid is not knowable, or not
                        // this caller's to know. A draft answered
                        // `NameHasNoOwner`, which `ListNames` and
                        // `GetNameOwner` contradict one call later. The
                        // specification has an error for exactly this case.
                        None => self.refuse(
                            message,
                            "org.freedesktop.DBus.Error.UnixProcessIdUnknown",
                            "no pid is reported for that connection to this caller",
                        ),
                    },
                }
            }
            "GetConnectionCredentials" if here && on(BUS_NAME) => {
                let Some(asked) = self.bus_name_argument(message)? else {
                    return Ok(());
                };
                // As many credentials as are known, which is what the
                // `a{sv}` shape is for. Two drafts got this wrong in opposite
                // directions: the first reported `ProcessID: 0` for a peer
                // whose pid was not knowable, and the second refused the whole
                // call and threw away a uid the kernel HAD reported. An entry
                // that is absent says "not known"; a zero says "pid zero".
                match self.about(asked)? {
                    Some(Credentials { uid, pid, app_id }) => {
                        let pid = self.pid_to_tell(pid);
                        // Eight bytes for the array prefix and padding. Each u32
                        // entry occupies 24 bytes. The application entry starts
                        // with its 13-byte key and three-byte variant signature.
                        let mut bytes = 8 + 24 + if pid.is_some() { 24 } else { 0 };
                        if let Some(id) = &app_id {
                            bytes = string_end(bytes + 16, id.len());
                        }
                        self.answer(message, "a{sv}", bytes, move |writer| {
                            writer.array("{sv}", |array| {
                                array.dict_entry(|entry| {
                                    entry.string("UnixUserID")?;
                                    entry.variant("u", |value| {
                                        value.uint32(uid);
                                        Ok(())
                                    })
                                })?;
                                if let Some(pid) = pid {
                                    array.dict_entry(|entry| {
                                        entry.string("ProcessID")?;
                                        entry.variant("u", |value| {
                                            value.uint32(pid);
                                            Ok(())
                                        })
                                    })?;
                                }
                                // applications/bus.md's td-owned extension, present only for a
                                // peer whose lineage PROVED an instance. An
                                // `Unconfined` or `Unknown` peer has no entry
                                // rather than an empty one: this key means
                                // "the broker established that this
                                // connection is this application", and a
                                // sentinel would invite a reader to treat a
                                // failure to establish that as an answer.
                                if let Some(app_id) = app_id {
                                    array.dict_entry(|entry| {
                                        entry.string("td.AppId")?;
                                        entry.variant("s", |value| value.string(&app_id))
                                    })?;
                                }
                                Ok(())
                            })
                        })
                    }
                    None => self.no_such_owner(message),
                }
            }
            _ => self.refuse(
                message,
                "org.freedesktop.DBus.Error.UnknownMethod",
                "td-busd does not serve that bus method",
            ),
        }
    }

    /// Phase one:
    /// `Register(s instance, s app_id, as services, as owned) -> s token`.
    ///
    /// Called before entering a jail. Stock registration is constrained by
    /// the immutable deployment table and the external kernel UID. Human-UID
    /// callers cannot register an installed application.
    fn jail_register(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        let Some(registration) = self.registration_arguments(message, wants_reply)? else {
            return Ok(());
        };
        let Some(registrant) = self.caller(&RealProcfs) else {
            return self.refuse_if_wanted(
                message,
                "td.Jail1.Error.Refused",
                "the registering process could not be identified",
                wants_reply,
            );
        };
        let reply = self.prepare_reply(message, wants_reply, "s", string_end(0, GUID_LEN))?;
        let mut text = [0; GUID_LEN];
        match self.instances.open_into(
            &RealProcfs,
            registration,
            self.credential.uid,
            registrant,
            &mut text,
        ) {
            Ok(token) => self.send_reply(reply, |writer| writer.string(token)),
            Err(why) => self.refuse_registration(message, why, wants_reply),
        }
    }

    /// Phase two: `Complete(s token, u pid) -> ()`.
    ///
    /// The start time is not an argument. It is the field every later reuse
    /// check rests on, so the broker reads it out of `/proc` for itself rather
    /// than accepting the one number of the record that the registrant would
    /// otherwise choose.
    fn jail_complete(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        let Some((token, pid)) = self.completion_arguments(message, wants_reply)? else {
            return Ok(());
        };
        // The completing connection's own caller is an argument the registry
        // needs and the caller cannot supply: it is what makes "a registrant
        // may bind its own child and nothing else" checkable. Proved rather
        // than sampled, and this is the only reader of the completer's
        // `/proc` entry now -- the registry stopped reading it, because a read
        // outside the pidfd bracket cannot say whose entry it read. A
        // completer already REAPED (not merely exited: a zombie still has an
        // entry and an unavailable number) is refused here.
        let Some(completer) = self.caller(&RealProcfs) else {
            return self.refuse_if_wanted(
                message,
                "td.Jail1.Error.Refused",
                "the completing process could not be identified",
                wants_reply,
            );
        };
        let reply = self.prepare_reply(message, wants_reply, "", 0)?;
        match self
            .instances
            .complete(&RealProcfs, token, pid, self.credential.uid, completer)
        {
            Ok(()) => self.send_reply(reply, |_| Ok(())),
            Err(why) => self.refuse_registration(message, why, wants_reply),
        }
    }

    fn refuse_registration(
        &mut self,
        message: &message::Message<'_>,
        why: GrantError,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        if matches!(why, GrantError::NoMemory) {
            return Err(Ended::NoGrantMemory);
        }
        if !wants_reply {
            return Ok(());
        }
        // A refusal includes at most one validated instance name or
        // two decimal process or user IDs.
        let mut text = [0; MAX_INSTANCE_NAME + 128];
        let reason = allocation::format_into(&mut text, format_args!("{why}"))
            .unwrap_or("registration refused");
        self.refuse(message, "td.Jail1.Error.Refused", reason)
    }

    /// The kernel's word on whoever owns `name`, or `None` for a name that is
    /// not here. The broker's own name is answered from this process, which is
    /// the truthful answer: `org.freedesktop.DBus` IS td-busd.
    fn credentials_for(&self, name: &str) -> Option<(u32, i32)> {
        // Gated here rather than at each of the three callers: applications/bus.md singles
        // these out because another instance's host pid is both an identifier
        // for `/proc` spelunking outside the jail and the input to the
        // lineage walk this broker's identity story rests on. `None` is the
        // same answer the callers already give for a name that is not here,
        // which is what makes an invisible peer indistinguishable from an
        // absent one.
        //
        // `may_ask_credentials` and NOT `may_see`: neither portal access nor
        // a permission file's name grant carries process identity. A granted
        // name resolves to whoever holds it, so a gate that admitted every
        // visible name would hand one instance the uid and pid of another the
        // moment two windows shared a grant — reached through a widening that
        // was about names rather than about peers.
        let name = self.askable(name)?;
        if name == BUS_NAME {
            // The bus is this process. Reading `/proc/self` rather than calling
            // `getuid` keeps the roster at three syscalls, for the reason
            // `main`'s `current_uid` gives.
            let entry = fs::metadata("/proc/self").ok()?;
            let uid = std::os::unix::fs::MetadataExt::uid(&entry);
            let pid = fs::read_link("/proc/self").ok()?;
            let pid = pid.file_name()?.to_str()?.parse().ok()?;
            return Some((uid, pid));
        }
        self.bus.credentials(name)
    }

    /// The pid a reply to this caller may carry: the kernel's, when it
    /// reported one and the caller is one that may learn host pids
    /// (`policy::may_learn_pid`). `None` reads the same as an unknowable pid
    /// at every caller, which is what makes a withheld pid indistinguishable
    /// from one the kernel could not report.
    fn pid_to_tell(&self, pid: i32) -> Option<u32> {
        if policy::may_learn_pid(&self.identity) {
            usable_pid(pid)
        } else {
            None
        }
    }

    /// The one refusal every name lookup shares.
    fn no_such_owner(&mut self, message: &message::Message<'_>) -> Result<(), Ended> {
        self.refuse(
            message,
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "no such connection on this bus",
        )
    }

    /// Everything `GetConnectionCredentials` reports, gated as
    /// `credentials_for` is and taken under ONE lock.
    ///
    /// Two lookups would let the name change hands between them and report
    /// one peer's uid and pid beside another peer's application id, which is
    /// the claim `td.AppId` exists to make truthfully.
    fn about(&self, name: &str) -> Result<Option<Credentials>, Ended> {
        // The same narrower gate as `credentials_for`, and for a reason of
        // its own on top: this one also answers `td.AppId`, which names the
        // APPLICATION behind a peer. Telling one sandbox which application
        // holds a name it merely shares a grant with is the disclosure this
        // whole filter exists to prevent.
        let Some(name) = self.askable(name) else {
            return Ok(None);
        };
        if name == BUS_NAME {
            // The broker has no application id of its own; its uid and pid
            // come from the same place `credentials_for` reads them.
            return Ok(self.credentials_for(name).map(|(uid, pid)| Credentials {
                uid,
                pid,
                app_id: None,
            }));
        }
        self.bus
            .about(&self.admission, name)
            .map_err(|_| Ended::NoQueryMemory)
    }

    /// Whether this caller may learn that `name` exists.
    ///
    /// ListNames applies the same rule while it holds the directory
    /// lock for the complete snapshot.
    fn may_see(&self, name: &str) -> bool {
        self.bus
            .may_see(&self.identity, self.unique.as_deref(), name)
    }

    /// The narrower question the two credential answers ask.
    ///
    /// Separate from `may_see` because portal and permission-file grants
    /// widen that one: a granted name and its current holder may be looked up
    /// and addressed, while the uid and pid still belong to the peer behind
    /// them. See `policy::may_ask_credentials`.
    fn may_ask_credentials(&self, name: &str) -> bool {
        policy::may_ask_credentials(&self.identity, self.unique.as_deref(), name)
    }

    /// The name this connection may be told about, having asked about `name`.
    ///
    /// `None` refuses, and every caller reports that as an absent name. The
    /// interesting case is the SECOND arm: a peer that HOLDS the name it is
    /// asking about is asking about itself, and the first arm refuses it,
    /// because `policy::may_ask_credentials` compares against the caller's
    /// UNIQUE name and a holder's well-known name is not that. The result was
    /// a broker that answered `NameHasOwner` yes, `GetNameOwner` with the
    /// caller's own `:1.N`, and `GetConnectionUnixUser` with "that name has
    /// no owner" -- three answers about one name, one of them contradicting
    /// the other two, to the peer in the best position to notice. That is the
    /// same self-contradiction this landing removed from `may_see`, arriving
    /// through the narrower gate that replaced it. A reviewer found it by
    /// asking what the HOLDER sees rather than what a neighbour sees.
    ///
    /// It returns the name to answer ABOUT rather than a `bool`, and that is
    /// what keeps the second arm honest. Resolving the well-known name here
    /// and then looking the answer up by that same well-known name would be
    /// two lookups with a gap: the name can change hands between them, and
    /// the reply would carry the NEW holder's uid and pid to a caller that
    /// was admitted for holding it a moment ago. Answering by the caller's
    /// own unique name cannot do that whatever happens in the gap, because
    /// the caller is the peer it describes.
    fn askable<'n>(&'n self, name: &'n str) -> Option<&'n str> {
        if self.may_ask_credentials(name) {
            return Some(name);
        }
        let unique = self.unique.as_deref()?;
        let owner = self.bus.owner_of(name)?;
        (owner.as_str()? == unique).then_some(unique)
    }

    /// This connection's unique name.
    ///
    /// Every path that builds an outgoing message runs after `dispatch`'s
    /// `Hello` gate, so the name is always there. Saying so in the signature
    /// rather than writing `unwrap_or_default` is the difference between an
    /// impossible case that fails loudly and a silent fallback shaped like a
    /// default: an empty SENDER is not a legal bus name, so the "default"
    /// would have produced a message the codec then refused, one layer away
    /// from where the mistake was.
    fn named(&self) -> Result<&str, Ended> {
        self.unique
            .as_deref()
            .ok_or(Ended::Failed(Diagnostic::Fixed(
                "a reply was built before Hello",
            )))
    }

    /// Check a call's arguments against the signature the method takes, and
    /// answer `InvalidArgs` if they disagree.
    ///
    /// The SIGNATURE is the whole check, not the first argument's type. A
    /// draft read `args()[0]` and ignored everything else, so `GetNameOwner`
    /// with a spare argument, or `Ping` with a body, ran as though it had been
    /// called correctly. Comparing signatures rejects both, and rejects a
    /// wrongly typed argument as a side effect rather than as a special case.
    ///
    /// `Hello` is not checked here and cannot be: an error reply has to be
    /// ADDRESSED, and a connection that has not yet said `Hello` has no name
    /// to address it to. Its arguments are ignored, which is what every other
    /// implementation does with them.
    fn takes(&mut self, message: &message::Message<'_>, signature: &str) -> Result<bool, Ended> {
        if message.fields.signature.unwrap_or("") == signature {
            return Ok(true);
        }
        let mut scratch = [0u8; 128];
        let why = if signature.is_empty() {
            "this method takes no arguments"
        } else {
            allocation::format_into(
                &mut scratch,
                format_args!("this method takes arguments of signature '{signature}'"),
            )
            .unwrap_or("this method takes different arguments")
        };
        self.refuse(message, "org.freedesktop.DBus.Error.InvalidArgs", why)?;
        Ok(false)
    }

    /// `takes`, for a method that runs whether or not its caller is waiting.
    ///
    /// The check is the same; only the complaint is conditional. A caller that
    /// set `NO_REPLY_EXPECTED` gets no `InvalidArgs` — sending one would be the
    /// unsolicited reply the flag forbids — but its message is still graded,
    /// because the answer decides whether the state change below happens.
    fn takes_if_wanted(
        &mut self,
        message: &message::Message<'_>,
        signature: &str,
        wants_reply: bool,
    ) -> Result<bool, Ended> {
        if !wants_reply {
            return Ok(message.fields.signature.unwrap_or("") == signature);
        }
        self.takes(message, signature)
    }

    /// `refuse`, suppressed for a caller that said it does not want a reply.
    fn refuse_if_wanted(
        &mut self,
        message: &message::Message<'_>,
        name: &str,
        text: &str,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        if !wants_reply {
            return Ok(());
        }
        self.refuse(message, name, text)
    }

    /// The one bus name a name lookup was called with, or an `InvalidArgs`
    /// reply for the caller.
    ///
    /// A missing, wrongly typed, or syntactically invalid argument is a
    /// MALFORMED CALL, not a broken connection: the specification has an error
    /// name for exactly this, and a draft disconnected instead — which its own
    /// comment said it did not do. It is also not a lookup of the empty
    /// string, which would be answered truthfully and uselessly with "nobody
    /// owns that".
    fn bus_name_argument<'msg>(
        &mut self,
        message: &message::Message<'msg>,
    ) -> Result<Option<&'msg str>, Ended> {
        if !self.takes(message, "s")? {
            return Ok(None);
        }
        let asked = message.args().first().and_then(crate::wire::Value::as_str);
        match asked {
            // Validated rather than looked up: a string that is not a bus name
            // cannot be owned by anyone, so answering "nobody owns it" is true
            // and unhelpful — it reads as a fact about the bus rather than
            // about the question.
            Some(text) if crate::name::valid_bus_name(text) => Ok(Some(text)),
            _ => {
                self.refuse(
                    message,
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "that is not a bus name",
                )?;
                Ok(None)
            }
        }
    }

    /// `StartServiceByName(s name, u flags)`, validated for td's no-activation
    /// compatibility answer.
    fn start_service_arguments<'msg>(
        &mut self,
        message: &message::Message<'msg>,
    ) -> Result<Option<&'msg str>, Ended> {
        if !self.takes(message, "su")? {
            return Ok(None);
        }
        let args = message.args();
        let name = args.first().and_then(crate::wire::Value::as_str);
        let flags = args.get(1).and_then(crate::wire::Value::as_u32);
        let (Some(name), Some(0)) = (name, flags) else {
            self.refuse(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "StartServiceByName takes a name and zero flags",
            )?;
            return Ok(None);
        };
        if !crate::name::valid_well_known_name(name) {
            self.refuse(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "that is not a well-known bus name",
            )?;
            return Ok(None);
        }
        Ok(Some(name))
    }

    /// `AddMatch` and `RemoveMatch`, including the per-connection count and
    /// text budgets applications/bus.md assigns them.
    fn change_match(
        &mut self,
        message: &message::Message<'_>,
        add: bool,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        if !self.takes_if_wanted(message, "s", wants_reply)? {
            return Ok(());
        }
        let Some(text) = message.args().first().and_then(crate::wire::Value::as_str) else {
            return self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "a match rule must be a string",
                wants_reply,
            );
        };
        let rule = match crate::match_rule::Rule::parse_in(&self.admission, text) {
            Err(crate::match_rule::RuleError::NoMemory) => return Err(Ended::NoMatchMemory),
            Ok(rule) => rule,
            Err(crate::match_rule::RuleError::TooLong) => {
                return self.refuse_if_wanted(
                    message,
                    "org.freedesktop.DBus.Error.LimitsExceeded",
                    "this match rule exceeds the text ceiling",
                    wants_reply,
                );
            }
            Err(_) if !wants_reply => return Ok(()),
            Err(error) => {
                let why = allocation::format_in(&self.admission, format_args!("{error}"))
                    .map_err(|_| Ended::NoMatchMemory)?;
                return self.refuse_if_wanted(
                    message,
                    "org.freedesktop.DBus.Error.MatchRuleInvalid",
                    &why,
                    wants_reply,
                );
            }
        };
        let unique = self.named()?;
        let reply = self.prepare_reply(message, wants_reply, "", 0)?;
        let changed = if add {
            self.bus.add_match(unique, text.len(), rule)
        } else {
            self.bus.remove_match(unique, &rule)
        };
        match changed {
            Err(crate::registry::MatchChange::NoMemory) => Err(Ended::NoMatchMemory),
            Ok(()) => self.send_reply(reply, |_| Ok(())),
            Err(crate::registry::MatchChange::NotFound) => self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.MatchRuleNotFound",
                "this connection did not install that match rule",
                wants_reply,
            ),
            Err(crate::registry::MatchChange::TooMany)
            | Err(crate::registry::MatchChange::TooMuchText) => self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.LimitsExceeded",
                "this connection has reached its match-rule ceiling",
                wants_reply,
            ),
            Err(crate::registry::MatchChange::NoSuchPeer) => Err(Ended::Failed(Diagnostic::Fixed(
                "the named connection vanished from its bus",
            ))),
        }
    }

    /// applications/bus.md's `RequestName`, with the specification's three flags and four
    /// answers.
    ///
    /// The whole operation is serialized against every other ownership
    /// change on this bus, announcements included. Without that, two peers
    /// racing for one name can have their directed signals interleave with
    /// somebody else's: B replaces A, C replaces B, and if C's `NameLost` for
    /// B is queued before B's own `NameAcquired`, B is told it lost the name
    /// and then that it holds it, while C is the holder. The signals are a
    /// state machine, so their ORDER is the state.
    fn acquire_name(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        let Some((asked, flags)) = self.name_and_flags(message, wants_reply)? else {
            return Ok(());
        };
        let ordinarily_allowed = policy::may_own(&self.identity, asked);
        let portal_process = if policy::is_portal_service_name(asked)
            && policy::may_hold_portal_service(&self.identity)
        {
            self.caller(&RealProcfs)
        } else {
            None
        };
        if !ordinarily_allowed && portal_process.is_none() {
            return self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.AccessDenied",
                if policy::is_reserved_name(asked) {
                    "that name is reserved for this broker and the portal"
                } else {
                    // Not "may own no name": a peer whose permission file
                    // granted it one may own THAT one and is refused here for
                    // every other, so the old wording became false for the
                    // callers most likely to read it.
                    "this connection was not granted that name"
                },
                wants_reply,
            );
        }
        let mine = self.named()?;
        let reply = self.prepare_reply(message, wants_reply, "u", 4)?;
        let ordering = self.bus.ordering();
        let (outcome, handover) = match portal_process {
            Some(process) => match self.bus.request_portal_name(process, mine, asked, flags) {
                PortalRequested::Requested(outcome, handover) => (outcome, handover),
                PortalRequested::Unauthorized => {
                    return self.refuse_if_wanted(
                        message,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "this process was not activated to own that portal name",
                        wants_reply,
                    );
                }
                PortalRequested::NoMemory => return Err(Ended::NoNameMemory),
                PortalRequested::Unavailable => {
                    return Err(Ended::Failed(Diagnostic::Fixed(
                        "the bus directory is unavailable",
                    )));
                }
            },
            None => self
                .bus
                .request_name(mine, asked, flags)
                .map_err(|_| Ended::NoNameMemory)?,
        };
        // The news BEFORE the answer, which is the reference daemon's order
        // and not `say_hello`'s. `say_hello` puts its reply first because the
        // peer has no name until it arrives, so anything ahead of it reaches a
        // connection that does not yet know who it is; here the connection is
        // established and the question is only which of two of the broker's
        // own messages a client library sees first. Matching `dbus-daemon` is
        // worth more than an argument of our own on a point where clients are
        // tested against it.
        //
        // Neither order closes the window this leaves: the name is routable
        // the moment `request_name` returns, so another peer can land a call
        // for it ahead of both. That is the shape `say_hello` was restructured
        // to remove, and it is much less serious here — the recipient has a
        // name, knows it, and a client library queues an incoming call while
        // it waits for a reply — but it is a deviation and not a claim to the
        // contrary.
        if let Some(handover) = handover {
            self.announce(&handover);
        }
        let code = outcome.code();
        self.send_reply(reply, |writer| {
            writer.uint32(code);
            Ok(())
        })?;
        drop(ordering);
        Ok(())
    }

    /// applications/bus.md's `ReleaseName`, serialized with the rest for the same reason.
    fn give_up_name(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        let Some(asked) = self.well_known_argument(message, wants_reply)? else {
            return Ok(());
        };
        let mine = self.named()?;
        let reply = self.prepare_reply(message, wants_reply, "u", 4)?;
        let ordering = self.bus.ordering();
        let (outcome, handover) = self
            .bus
            .release_name(mine, asked)
            .map_err(|_| Ended::NoNameMemory)?;
        // `NON_EXISTENT` and `NOT_OWNER` are a two-valued oracle for "does
        // anybody hold this name", and without this any peer could ask it
        // about any name — straight past the filter the last two landings
        // built, and past this file's own rule that a name the caller may not
        // see is reported ABSENT rather than as an error confirming it
        // exists. Answered as nobody's, which is indistinguishable from the
        // truth for a name this caller may not see.
        //
        // Only the refusal is rewritten. A caller that HELD the name or was
        // queued for it gets `Done` either way, so nothing legitimate is
        // touched: a peer cannot be holding a name it may not see without
        // this broker having granted it one.
        let outcome = match outcome {
            Released::NotOwner if !self.may_see(asked) => Released::NonExistent,
            outcome => outcome,
        };
        let code = outcome.code();
        if let Some(handover) = handover {
            self.announce(&handover);
        }
        self.send_reply(reply, |writer| {
            writer.uint32(code);
            Ok(())
        })?;
        drop(ordering);
        Ok(())
    }

    /// A well-known name argument, validated, or a refusal already sent.
    ///
    /// Well-known rather than any bus name: a unique name is the broker's to
    /// hand out and never a peer's to ask for, so a request for one is
    /// refused as an argument rather than answered as a name nobody holds.
    fn well_known_argument<'msg>(
        &mut self,
        message: &message::Message<'msg>,
        wants_reply: bool,
    ) -> Result<Option<&'msg str>, Ended> {
        if !self.takes_if_wanted(message, "s", wants_reply)? {
            return Ok(None);
        }
        match message.args().first().and_then(crate::wire::Value::as_str) {
            Some(text) if crate::name::valid_well_known_name(text) => Ok(Some(text)),
            _ => {
                self.refuse_if_wanted(
                    message,
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "that is not a well-known bus name",
                    wants_reply,
                )?;
                Ok(None)
            }
        }
    }

    /// `td.Portal1.Prepare(as names) -> s token`.
    ///
    /// The root supervisor proves itself through this socket and leaves its
    /// pidfd with the registry. The intended direct child receives the random
    /// token out of band and proves the other half from its own connection;
    /// no peer-supplied pid is ever trusted as the portal process.
    fn portal_prepare(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        self.portal_prepare_using(message, wants_reply, &RealProcfs)
    }

    fn portal_prepare_using(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
        procfs: &dyn Procfs,
    ) -> Result<(), Ended> {
        if self.credential.uid != 0 || !policy::may_hold_portal_service(&self.identity) {
            return self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.AccessDenied",
                "td.Portal1.Prepare is for the root service supervisor",
                wants_reply,
            );
        }
        if !self.takes_if_wanted(message, "as", wants_reply)? {
            return Ok(());
        }
        let Some(seq) = message.args().first().and_then(crate::wire::Value::as_seq) else {
            return self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "Prepare takes a list of portal names",
                wants_reply,
            );
        };
        let mut slots = [""; crate::registry::MAX_NAMES_PER_CONNECTION];
        let Some(names) = self.well_known_names(
            message,
            &seq,
            &mut slots,
            "that portal name list cannot be read",
            "an activated portal service must be a well-known bus name",
            wants_reply,
        )?
        else {
            return Ok(());
        };
        if Bus::validate_portal_names(names).is_err() {
            return self.refuse_if_wanted(
                message,
                "td.Portal1.Error.Refused",
                "portal activation names must be distinct members of the reserved namespaces",
                wants_reply,
            );
        }
        let Some((supervisor, _stat, pidfd)) = self.caller_process(procfs) else {
            return self.refuse_if_wanted(
                message,
                "td.Portal1.Error.Refused",
                "the preparing supervisor could not be identified",
                wants_reply,
            );
        };
        let names = self.copy_names(names)?;
        let mut text = [0; GUID_LEN];
        let token = guid_text(&mut text).map_err(Ended::PortalToken)?;
        let reply = self.prepare_reply(message, wants_reply, "s", string_end(0, token.len()))?;
        self.bus
            .prepare_portal(supervisor, pidfd, names, token)
            .map_err(Ended::PortalPreparation)?;
        self.send_reply(reply, |writer| writer.string(token))
    }

    /// `td.Portal1.Activate(s token) -> ()`.
    ///
    /// The child is sampled only through its own socket's pidfd, and the
    /// registry still holds the supervisor's pidfd while it checks direct
    /// ancestry and replaces the preceding capability and every claim made
    /// through it.
    fn portal_activate(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<(), Ended> {
        self.portal_activate_using(message, wants_reply, &RealProcfs)
    }

    fn portal_activate_using(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
        procfs: &dyn Procfs,
    ) -> Result<(), Ended> {
        if !policy::may_hold_portal_service(&self.identity) {
            return self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.AccessDenied",
                "td.Portal1.Activate is for an unconfined portal process",
                wants_reply,
            );
        }
        if !self.takes_if_wanted(message, "s", wants_reply)? {
            return Ok(());
        }
        let token = message
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .filter(|token| Guid::new(token).is_ok());
        let Some(token) = token else {
            return self.refuse_if_wanted(
                message,
                "td.Portal1.Error.Refused",
                "that is not a portal activation token",
                wants_reply,
            );
        };
        let Some((process, stat, _pidfd)) = self.caller_process(procfs) else {
            return self.refuse_if_wanted(
                message,
                "td.Portal1.Error.Refused",
                "the portal process could not be identified",
                wants_reply,
            );
        };
        let reply = self.prepare_reply(message, wants_reply, "", 0)?;
        let ordering = self.bus.ordering();
        match self.bus.complete_portal(procfs, token, process, stat.ppid) {
            PortalActivation::Unauthorized => {
                return self.refuse_if_wanted(
                    message,
                    "td.Portal1.Error.Refused",
                    "the portal process is not the prepared supervisor's live child",
                    wants_reply,
                )
            }
            PortalActivation::NoMemory => return Err(Ended::NoNameMemory),
            PortalActivation::Unavailable => {
                return Err(Ended::Failed(Diagnostic::Fixed(
                    "cannot activate the portal",
                )))
            }
            PortalActivation::Activated(handovers) => {
                for handover in &handovers {
                    self.announce(handover);
                }
            }
        }
        self.send_reply(reply, |_| Ok(()))?;
        drop(ordering);
        Ok(())
    }

    /// `RequestName`'s name and flags, validated, or a refusal already sent.
    ///
    /// Unknown flag bits are IGNORED rather than refused, which is what the
    /// specification says and what a client library built against a later
    /// version needs: a bit this broker does not implement is a request it
    /// does not honour, not a message it cannot read.
    fn name_and_flags<'msg>(
        &mut self,
        message: &message::Message<'msg>,
        wants_reply: bool,
    ) -> Result<Option<(&'msg str, u32)>, Ended> {
        if !self.takes_if_wanted(message, "su", wants_reply)? {
            return Ok(None);
        }
        let args = message.args();
        let name = args.first().and_then(crate::wire::Value::as_str);
        let flags = args.get(1).and_then(crate::wire::Value::as_u32);
        let (Some(name), Some(flags)) = (name, flags) else {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "RequestName takes a name and flags",
                wants_reply,
            )?;
            return Ok(None);
        };
        if !crate::name::valid_well_known_name(name) {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "that is not a well-known bus name",
                wants_reply,
            )?;
            return Ok(None);
        }
        Ok(Some((name, flags)))
    }

    /// `Register`'s four arguments, validated, or a refusal already sent.
    ///
    /// Every one of them is checked here rather than in the registry, for the
    /// reason every other wire argument in this file is: the registry's job is
    /// to say what may be registered, and the wire's job is to make sure what
    /// reached it is the shape it claims. A registry that also had to defend
    /// against malformed strings would be two graders for one rule.
    ///
    /// The fourth argument supplies `own` entries. This layer checks their
    /// syntax and reserved names. The stock registry additionally requires
    /// the canonical deployment list; generic brokers retain the supplied
    /// claims. The application UID, never a wire field, selects its role.
    fn registration_arguments(
        &mut self,
        message: &message::Message<'_>,
        wants_reply: bool,
    ) -> Result<Option<Registration>, Ended> {
        if !self.takes_if_wanted(message, "ssasas", wants_reply)? {
            return Ok(None);
        }
        let args = message.args();
        let instance = args.first().and_then(crate::wire::Value::as_str);
        let app_id = args.get(1).and_then(crate::wire::Value::as_str);
        let names = args.get(2).and_then(|value| value.as_seq());
        let grants = args.get(3).and_then(|value| value.as_seq());
        let (Some(instance), Some(app_id), Some(names), Some(grants)) =
            (instance, app_id, names, grants)
        else {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "Register takes an instance name, an application id, a list of \
                 service names and a list of names it may own",
                wants_reply,
            )?;
            return Ok(None);
        };
        if !valid_instance_name(instance) {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "that is not an instance name",
                wants_reply,
            )?;
            return Ok(None);
        }
        if !valid_application_id(app_id) {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "that is not an application id",
                wants_reply,
            )?;
            return Ok(None);
        }
        let mut service_slots = [""; crate::lineage::MAX_SERVICES];
        let Some(services) = self.well_known_names(
            message,
            &names,
            &mut service_slots,
            "that service list cannot be read",
            "a predeclared service must be a bus name",
            wants_reply,
        )?
        else {
            return Ok(None);
        };
        let mut owned_slots = [""; crate::lineage::MAX_OWNED_NAMES];
        let Some(owned) = self.graded_names(
            message,
            &grants,
            &mut owned_slots,
            (
                "that list of names cannot be read",
                "a name an instance may own must be a bus name",
            ),
            wants_reply,
            owned_grant,
        )?
        else {
            return Ok(None);
        };
        // The reservation, refused where a name is RECORDED as well as where
        // one is taken. `may_own` checks it again and would refuse the
        // request anyway, so this is not what keeps the portal's names safe —
        // it is what keeps a permission file from claiming something the
        // broker will never honour. A claim recorded and then silently
        // ignored is a file that lies about what it does, and the launcher
        // finds out at registration instead of at first use. `engine`'s
        // permission parser refuses the same set a third time, one layer
        // further out; none of the three is the others' spare, because this
        // argument arrives over a socket rather than out of that parser.
        //
        // BOTH lists, which a reviewer asked for and which costs one
        // iterator. A predeclared service is a name the instance intends to
        // answer on, so a reserved one is the same lie in the same file.
        // App-local service activation has not landed, but the supervised
        // portal path has; relying on today's unused list would turn this
        // omission into a privilege widening when the first app service does.
        let mut claimed = owned.iter().chain(services.iter());
        if let Some(reserved) = claimed.find(|name| policy::is_reserved_name(name)) {
            if wants_reply {
                // A checked bus name contains neither quotes nor escapes.
                const SUFFIX: &str = " is reserved for this broker and the portal";
                let mut text = [0; crate::name::MAX_NAME_LEN + 2 + SUFFIX.len()];
                let why =
                    allocation::format_into(&mut text, format_args!("\"{reserved}\"{SUFFIX}"))
                        .map_err(|_| Ended::NoGrantMemory)?;
                self.refuse(message, "td.Jail1.Error.Refused", why)?;
            }
            return Ok(None);
        }
        let services = self.copy_names(services)?;
        let owned = self.copy_names(owned)?;
        Ok(Some(Registration {
            instance: allocation::string_in(&self.admission, instance)
                .map_err(|_| Ended::NoGrantMemory)?,
            app_id: allocation::string_in(&self.admission, app_id)
                .map_err(|_| Ended::NoGrantMemory)?,
            services,
            owned,
        }))
    }

    /// Read one `as` argument into the caller's slots for well-known names.
    ///
    /// Both of `Register`'s name lists want the identical grading and differ
    /// only in what they are FOR, so the two refusals are parameters rather
    /// than a second copy of the loop. A unique name — `:1.7` — fails it:
    /// those are the broker's to hand out and nobody's to claim, which makes
    /// `valid_bus_name` the wrong grader for either list.
    fn well_known_names<'m, 's>(
        &mut self,
        message: &message::Message<'_>,
        seq: &crate::wire::Seq<'m>,
        slots: &'s mut [&'m str],
        unreadable: &str,
        malformed: &str,
        wants_reply: bool,
    ) -> Result<Option<&'s [&'m str]>, Ended> {
        self.graded_names(
            message,
            seq,
            slots,
            (unreadable, malformed),
            wants_reply,
            crate::name::valid_well_known_name,
        )
    }

    /// `Register`'s owned list also admits a `BASE.*` suffix grant.
    fn graded_names<'m, 's>(
        &mut self,
        message: &message::Message<'_>,
        seq: &crate::wire::Seq<'m>,
        storage: &'s mut [&'m str],
        (unreadable, malformed): (&str, &str),
        wants_reply: bool,
        grade: fn(&str) -> bool,
    ) -> Result<Option<&'s [&'m str]>, Ended> {
        // Finish the walk even after a malformed name. An overlong
        // list must still take precedence as unreadable.
        let limit = storage.len();
        let mut slots = storage.iter_mut();
        let mut valid = true;
        let read = seq.walk(limit, |value| {
            match (slots.next(), value.as_str()) {
                (Some(slot), Some(name)) => {
                    *slot = name;
                    valid &= grade(name);
                }
                _ => valid = false,
            }
            true
        });
        if read.is_err() || !valid {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                if read.is_err() { unreadable } else { malformed },
                wants_reply,
            )?;
            return Ok(None);
        }
        let count = limit.saturating_sub(slots.len());
        Ok(storage.get(..count))
    }

    fn copy_names(&self, values: &[&str]) -> Result<Vec<String>, Ended> {
        let mut names = allocation::with_capacity_in(&self.admission, values.len())
            .map_err(|_| Ended::NoGrantMemory)?;
        for value in values {
            let name =
                allocation::string_in(&self.admission, value).map_err(|_| Ended::NoGrantMemory)?;
            allocation::push_in(&self.admission, &mut names, name)
                .map_err(|_| Ended::NoGrantMemory)?;
        }
        Ok(names)
    }

    /// `Complete`'s two arguments, validated, or a refusal already sent.
    fn completion_arguments<'m>(
        &mut self,
        message: &message::Message<'m>,
        wants_reply: bool,
    ) -> Result<Option<(&'m str, i32)>, Ended> {
        if !self.takes_if_wanted(message, "su", wants_reply)? {
            return Ok(None);
        }
        let args = message.args();
        let token = args.first().and_then(crate::wire::Value::as_str);
        let pid = args.get(1).and_then(crate::wire::Value::as_u32);
        let (Some(token), Some(pid)) = (token, pid) else {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "Complete takes a token and a pid",
                wants_reply,
            )?;
            return Ok(None);
        };
        // `u` on the wire and `i32` in `/proc`: a pid that does not survive the
        // conversion is not a pid this kernel ever issued, and refusing it here
        // keeps the registry from having to have an opinion about it.
        let Ok(pid) = i32::try_from(pid) else {
            self.refuse_if_wanted(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "that is not a pid",
                wants_reply,
            )?;
            return Ok(None);
        };
        Ok(Some((token, pid)))
    }

    fn prepare_reply(
        &self,
        message: &message::Message<'_>,
        wants_reply: bool,
        signature: &'static str,
        bytes: usize,
    ) -> Result<Option<PreparedFrame<'_>>, Ended> {
        if !wants_reply {
            return Ok(None);
        }
        let builder = message::Builder::method_return(message.endian, message.serial)
            .sender(BUS_NAME)
            .destination(self.named()?);
        PreparedFrame::reserve(&self.admission, builder, signature, bytes).map(Some)
    }

    fn send_reply(
        &self,
        reply: Option<PreparedFrame<'_>>,
        fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
    ) -> Result<(), Ended> {
        let Some(reply) = reply else { return Ok(()) };
        self.queue_own(self.encode_reply(reply, fill)?)
    }

    fn encode_reply(
        &self,
        reply: PreparedFrame<'_>,
        fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
    ) -> Result<Vec<u8>, Ended> {
        reply
            .encode(self.take_serial(), fill)
            .map_err(|error| match error {
                message::MessageError::NoStorage => Ended::NoMemory,
                other => Ended::Failed(Diagnostic::Codec("reply", other)),
            })
    }

    /// A read-only method can reserve immediately before encoding.
    fn answer(
        &self,
        message: &message::Message<'_>,
        signature: &'static str,
        bytes: usize,
        fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
    ) -> Result<(), Ended> {
        self.send_reply(self.prepare_reply(message, true, signature, bytes)?, fill)
    }

    /// Tell the connections a name changed hands about.
    ///
    /// `NameAcquired` and `NameLost` are DIRECTED signals -- each goes to the
    /// one connection it is about -- so they need no subscription and no match
    /// rule. `NameOwnerChanged` is the subscribed broadcast form of the same
    /// news and is filtered per caller by the name whose ownership changed.
    ///
    /// Best effort, and the cost of that is worth stating: these are
    /// STATE-MACHINE signals, not news. A peer that misses `NameLost` goes on
    /// believing it holds a name that now routes elsewhere. There is nothing
    /// better available — this runs from `Drop` as well, so there is nowhere
    /// to report to, and disconnecting a recipient for being behind is the
    /// thing applications/bus.md's budget remedy exists to avoid, since it did not choose when
    /// this fired. So it is LOGGED: a broker-level condition, apart from an
    /// ordinary refusal, because reaching it means a peer's view of the bus
    /// and the bus's view of it have parted.
    fn announce(&self, handover: &crate::registry::Handover) {
        self.announce_change(&handover.name, handover.lost(), handover.gained());
    }

    fn announce_change(&self, name: &str, lost: Option<&str>, gained: Option<&str>) {
        for (unique, member) in [(lost, "NameLost"), (gained, "NameAcquired")] {
            let Some(unique) = unique else {
                continue;
            };
            let Some(outbox) = self.bus.route(unique) else {
                continue;
            };
            let builder =
                message::Builder::signal(crate::wire::Endian::Little, BUS_PATH, BUS_NAME, member)
                    .sender(BUS_NAME)
                    .destination(unique);
            if self
                .text_notice(&outbox, builder, name)
                .is_none_or(|frame| self.deliver(&outbox, frame).is_err())
            {
                use io::Write;
                let _ = writeln!(
                    io::stderr().lock(),
                    "td-busd: {unique} missed {member} for {name}"
                );
            }
        }
        self.announce_owner_change(name, lost.unwrap_or(""), gained.unwrap_or(""));
    }

    /// The subscribed, per-recipient-filtered form of an ownership change.
    fn announce_owner_change(&self, name: &str, old_owner: &str, new_owner: &str) {
        use io::Write;

        let builder = message::Builder::signal(
            crate::wire::Endian::Little,
            BUS_PATH,
            BUS_NAME,
            "NameOwnerChanged",
        )
        .sender(BUS_NAME);
        let fields = [name, old_owner, new_owner];
        let bytes = fields
            .iter()
            .fold(0, |end, text| string_end(end, text.len()));
        let candidate = PreparedFrame::reserve(&self.admission, builder, "sss", bytes)
            .ok()
            .and_then(|prepared| {
                prepared
                    .encode(1, |writer| {
                        for text in fields {
                            writer.string(text)?;
                        }
                        Ok(())
                    })
                    .ok()
            });
        let Some(mut candidate) = candidate else {
            let _ = writeln!(
                io::stderr().lock(),
                "td-busd: cannot prepare NameOwnerChanged for {name}"
            );
            return;
        };
        let Ok((decoded, _)) = message::decode_in(&candidate, 0, |args, value| {
            allocation::push_in(&self.admission, args, value)
                .map_err(|_| message::MessageError::NoStorage)
        }) else {
            let _ = writeln!(
                io::stderr().lock(),
                "td-busd: cannot read NameOwnerChanged for {name}"
            );
            return;
        };
        let Ok(subscribers) = self
            .bus
            .subscribers(&self.admission, &decoded, BUS_NAME, Some(name))
        else {
            let _ = writeln!(
                io::stderr().lock(),
                "td-busd: no memory to select NameOwnerChanged recipients for {name}"
            );
            return;
        };
        // Only the recipient's serial varies. The final subscriber takes
        // the original even if one of the preceding copies was refused.
        let mut recipients = subscribers.into_iter();
        while let Some(subscriber) = recipients.next() {
            let mut frame = if recipients.len() == 0 {
                std::mem::take(&mut candidate)
            } else if let Ok(copy) = allocation::copy_vec(&self.admission, &candidate) {
                copy
            } else {
                let _ = writeln!(
                    io::stderr().lock(),
                    "td-busd: no storage for NameOwnerChanged for {}",
                    subscriber.unique()
                );
                continue;
            };
            if message::set_serial(&mut frame, subscriber.outbox.take_serial()).is_err()
                || self.deliver(&subscriber.outbox, frame).is_err()
            {
                let _ = writeln!(
                    io::stderr().lock(),
                    "td-busd: {} missed NameOwnerChanged for {name}",
                    subscriber.unique()
                );
            }
        }
    }

    /// Route one client broadcast once to each matching, permitted subscriber.
    fn broadcast(
        &self,
        message: &message::Message<'_>,
        descriptors: Option<Descriptors>,
    ) -> Result<(), Ended> {
        if !policy::may_signal(&self.identity) {
            return Ok(());
        }
        let sender = self.named()?;
        let Ok(mut forwarded) = self.restamp(message, sender) else {
            // A legal incoming header can sit too close to the field ceiling
            // for the authenticated SENDER the broker must add. A signal has
            // no error-reply channel, so that relay limit drops it rather than
            // disconnecting a peer for input the decoder accepted.
            return Ok(());
        };
        let Ok(subscribers) = self.bus.subscribers(&self.admission, message, sender, None) else {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "td-busd: no memory to select broadcast recipients"
            );
            return Ok(());
        };
        let mut recipients = subscribers
            .into_iter()
            .filter(|subscriber| descriptors.is_none() || subscriber.outbox.accepts_unix_fd())
            .peekable();
        let mut missed = 0usize;
        while let Some(subscriber) = recipients.next() {
            // Only an earlier recipient needs a new copy. The last can
            // take the original frame even when storage runs out.
            let bytes = if recipients.peek().is_none() {
                std::mem::take(&mut forwarded)
            } else {
                let Ok(bytes) = allocation::copy_vec(&self.admission, &forwarded) else {
                    missed = missed.saturating_add(1);
                    continue;
                };
                bytes
            };
            let frame = match descriptors.as_ref() {
                Some(descriptors) => {
                    let Ok(copy) = descriptors.try_clone() else {
                        missed = missed.saturating_add(1);
                        continue;
                    };
                    QueuedFrame::carrying(bytes, copy)
                }
                None => QueuedFrame::plain(bytes),
            };
            let _ = self.deliver_frame(&subscriber.outbox, frame);
        }
        if missed != 0 {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "td-busd: no storage for {missed} broadcast copies"
            );
        }
        Ok(())
    }

    /// Un-record a call this connection recorded and then could not send.
    ///
    /// Nameless is not a case: a connection cannot route anything before
    /// `Hello`, so nothing it recorded can be waiting when `self.unique` is
    /// `None`.
    fn forget(&self, recorded: bool, serial: u32) {
        if !recorded {
            return;
        }
        if let Some(caller) = self.unique.as_deref() {
            self.bus.forget_reply(caller, serial);
        }
    }

    /// Deliver to another peer, with this connection's name stamped on it.
    fn route(
        &mut self,
        message: &message::Message<'_>,
        destination: &str,
        wants_reply: bool,
        descriptors: Option<Descriptors>,
    ) -> Result<(), Ended> {
        // A destination this caller may not reach is reported ABSENT, not
        // denied, and that is deliberate. applications/bus.md asks for `AccessDenied` for what
        // the default policy does not permit, and separately that a name the
        // caller may not see is reported as absent "rather than as an error
        // that confirms it exists". For a DIRECTED SEND the two rules meet,
        // and the second one governs: a sandboxed peer's talk set and see set
        // are the same set, so anything it may not send to is also something
        // it may not know is there, and answering `AccessDenied` would
        // announce the peer it was refused. `AccessDenied` is reached where a
        // caller may see the interface and still not use it, which is
        // `td.Jail1`.
        //
        // Asked BEFORE the directory: `route` walks the peer list and stops
        // early when it finds the name, so deciding after it would leave the
        // refusal's TIMING dependent on the fact the refusal exists to
        // withhold. The lookups above short-circuit for the same reason.
        //
        // A REPLY is not filtered by the TALK SET, and that is the
        // difference between a policy on who may be addressed and one on what
        // may be sent. A method return or an error is addressed by
        // `reply_serial` to a caller that already reached this connection, so
        // filtering it by the sender's talk set drops the answer to a call the
        // broker itself delivered — the caller times out and the callee is
        // told nothing. applications/bus.md grants a sandbox the portal's REPLIES, so the
        // symmetric direction cannot be a denial.
        //
        // It is filtered by OWNERSHIP instead, which is the stricter test: a
        // reply is carried only if this connection is the one that call was
        // routed to. applications/bus.md wants that for the integrity half — libdbus and GDBus
        // both match a pending call by serial without checking who answered,
        // so without this any peer can answer a call another peer made to a
        // third, and the client library hands it over as the answer.
        let reply = match message.kind {
            message::MessageType::MethodReturn | message::MessageType::Error => {
                message.fields.reply_serial
            }
            _ => None,
        };
        let reply_permitted = match reply {
            // A method return or an error with no `reply_serial` answers
            // nothing, and the codec refuses one on those two types, so this
            // arm is dead. It falls through to the rules below rather than
            // being refused here: writing a second refusal for a case the
            // decoder has already taken would be a branch shaped like a check
            // that never runs, and `restamp` rejects the message afterwards
            // in any event.
            Some(serial) => self.bus.claim_reply(self.named()?, destination, serial),
            None => {
                let direct = policy::may_talk(&self.identity, self.unique.as_deref(), destination);
                let permitted = direct
                    || self
                        .bus
                        .may_talk(&self.identity, self.unique.as_deref(), destination);
                permitted
                    && (message.kind != message::MessageType::Signal
                        || policy::may_signal(&self.identity))
            }
        };
        // Recorded BEFORE the message is queued, so the answer cannot reach
        // a table that does not know the question yet: the callee's reader is
        // a different thread and is free to run the moment the frame lands in
        // its outbox.
        //
        // Resolved and recorded as ONE act, for the symmetric reason. A
        // lookup here and a record afterwards leave a window in which the
        // callee departs: its `leave` sweeps a table that does not mention
        // this call yet, the record lands behind the sweep, and the caller
        // waits for ever on a connection that has gone.
        //
        // Only a call that WANTS a reply is recorded, because only that has a
        // serial anybody is waiting on. `NO_REPLY_EXPECTED` says the caller
        // is not listening, so a "reply" to one is forged by construction and
        // the ownership test above refuses it without a rule of its own.
        // `wants_reply` alone: `dispatch` sets it only for a method call
        // that did not withdraw its reply, and states so once rather than
        // leaving three places to each happen to drop it. A second test here
        // would be a dead branch shaped like a safety check, which this file
        // argues is worse than none because the next reader trusts it.
        let recorded = wants_reply;
        let found = if !reply_permitted {
            None
        } else if reply.is_some() {
            self.bus.route_reply(destination)
        } else if recorded {
            match self.bus.route_expecting(
                destination,
                self.named()?,
                message.serial,
                &self.identity,
                self.unique.as_deref(),
            ) {
                Routing::Ready(outbox) => Some(outbox),
                Routing::Absent => None,
                Routing::NoMemory => return Err(Ended::NoPendingMemory),
                Routing::TooMany => {
                    return self.refuse(
                        message,
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                        "this connection has too many calls outstanding",
                    )
                }
                // The specification already requires a serial to be unique
                // among a connection's undelivered messages. The table needs
                // it too: with a duplicate allowed, two answers carry one
                // `reply_serial` to a client that cannot tell them apart.
                Routing::Repeated => {
                    return self.refuse(
                        message,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "this connection already has a call outstanding on that serial",
                    )
                }
            }
        } else {
            self.bus
                .route_authorized(destination, &self.identity, self.unique.as_deref())
        };
        let Some(outbox) = found else {
            // applications/bus.md's one consistent story: a name with no owner is absent, and
            // the caller is told so rather than left waiting.
            return if wants_reply {
                self.refuse(
                    message,
                    "org.freedesktop.DBus.Error.NameHasNoOwner",
                    "no such connection on this bus",
                )
            } else {
                Ok(())
            };
        };
        if descriptors.is_some() && !outbox.accepts_unix_fd() {
            self.forget(recorded, message.serial);
            if let Some(reply_serial) = reply {
                // Ownership has already been consumed by `claim_reply`, so a
                // silent drop here would strand the caller permanently: the
                // callee's later departure would no longer find a pending
                // call to sweep. Answer the original call from the broker.
                let error = message::Builder::error(
                    message.endian,
                    "org.freedesktop.DBus.Error.NotSupported",
                    reply_serial,
                )
                .sender(BUS_NAME)
                .destination(destination);
                self.deliver_answer(
                    &outbox,
                    error,
                    "this caller did not negotiate UNIX_FD passing",
                );
                return Ok(());
            }
            return if wants_reply {
                self.refuse(
                    message,
                    "org.freedesktop.DBus.Error.NotSupported",
                    "the recipient did not negotiate UNIX_FD passing",
                )
            } else {
                Ok(())
            };
        }
        let sender = self.named()?;
        // Re-encoding can FAIL on a message the broker itself accepted, and
        // the sender must be told rather than torn down for it. The broker
        // adds a SENDER field, and the cap on an incoming header-fields array
        // is the same number as the cap on an outgoing one — object paths have
        // no length bound of their own — so a legal message whose fields are
        // within a couple of dozen bytes of the ceiling cannot be relayed. A
        // draft propagated that as `Ended::Failed`, which disconnected the
        // sender with NO reply at all and logged it as a BROKER fault. Peer
        // input must not produce a broker fault.
        // Rebuilt rather than relayed: the SENDER field is the broker's word
        // about who sent this, and applications/bus.md refuses a client-supplied one. The BODY
        // is copied byte for byte — a broker has no business re-marshalling a
        // payload it does not read.
        let delivered = match self.restamp(message, sender) {
            Ok(forwarded) => {
                let frame = match descriptors {
                    Some(descriptors) => QueuedFrame::carrying(forwarded, descriptors),
                    None => QueuedFrame::plain(forwarded),
                };
                self.deliver_frame(&outbox, frame)
            }
            Err(message::MessageError::NoStorage) => Err(Overflow::NoMemory),
            Err(why) => {
                eprintln!("td-busd: cannot relay from {sender}: {why}");
                self.forget(recorded, message.serial);
                if reply.is_some() {
                    outbox.end_wait();
                }
                return if wants_reply {
                    let explanation = allocation::format_in(
                        &self.admission,
                        format_args!("this message cannot be relayed: relay: {why}"),
                    )
                    .map_err(|_| Ended::NoMemory)?;
                    self.refuse(
                        message,
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                        &explanation,
                    )
                } else {
                    Ok(())
                };
            }
        };
        match delivered {
            Ok(()) => Ok(()),
            Err(Overflow::NoMemory) => {
                self.forget(recorded, message.serial);
                // Encoding an error reply would itself need memory. End only
                // the caller that would otherwise wait indefinitely.
                if wants_reply {
                    return Err(Ended::NoMemory);
                }
                if reply.is_some() {
                    // claim_reply has consumed this caller's pending entry.
                    outbox.end_wait();
                }
                Ok(())
            }
            // The recipient's queue is full, and the SENDER is told. The
            // recipient is NOT disconnected: it did not choose when this
            // fired. See `registry::MAX_OUTGOING_BYTES` — two maximum messages
            // back to back exceed the ceiling by construction, so a draft that
            // disconnected here let any peer evict any other with two frames.
            // A peer that genuinely never reads is removed by the BUS ceiling's
            // remedy instead, which picks the largest consumer.
            Err(Overflow::Connection { bytes, frames, fds }) => {
                self.forget(recorded, message.serial);
                if wants_reply {
                    let mut scratch = [0u8; 160];
                    let why = allocation::format_into(
                        &mut scratch,
                        format_args!(
                            "the recipient is {bytes} bytes behind in {frames} frames \
                             with {fds} descriptor attachments"
                        ),
                    )
                    .unwrap_or("the recipient's outbound queue is full");
                    self.refuse(message, "org.freedesktop.DBus.Error.LimitsExceeded", why)
                } else {
                    Ok(())
                }
            }
            // The recipient's KEY is holding its share of the bus's
            // descriptor budget across its connections, and the sender is
            // told the same way. Nobody is disconnected: a draft charged the
            // sender's key for what recipients held, and a recipient that
            // stopped reading then cost an honest sender its connection.
            Err(Overflow::Share(held)) => {
                self.forget(recorded, message.serial);
                if wants_reply {
                    let mut scratch = [0u8; 160];
                    let why = allocation::format_into(
                        &mut scratch,
                        format_args!(
                            "the recipient's instance is holding {held} descriptor \
                             attachments across its connections, its share of the bus"
                        ),
                    )
                    .unwrap_or("the recipient's instance reached its descriptor share");
                    self.refuse(message, "org.freedesktop.DBus.Error.LimitsExceeded", why)
                } else {
                    Ok(())
                }
            }
            Err(Overflow::Bus(_)) => {
                self.forget(recorded, message.serial);
                if wants_reply {
                    self.refuse(
                        message,
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                        "the bus is over its queue ceiling",
                    )
                } else {
                    Ok(())
                }
            }
            Err(Overflow::Closed) => {
                self.forget(recorded, message.serial);
                if wants_reply {
                    self.refuse(
                        message,
                        "org.freedesktop.DBus.Error.NameHasNoOwner",
                        "that connection has gone",
                    )
                } else {
                    Ok(())
                }
            }
        }
    }

    /// The same message with the broker's SENDER on it and nothing else
    /// changed.
    fn restamp(
        &self,
        message: &message::Message<'_>,
        sender: &str,
    ) -> Result<Vec<u8>, message::MessageError> {
        // Every field taken here is one `message.rs` already refused the
        // message for lacking, so none of these can be absent. A draft wrote
        // `unwrap_or` at each of them, which reads as a default and is not
        // one: `path.unwrap_or(BUS_PATH)` would have relabelled a peer's call
        // as addressed to the BROKER's own object. An impossible case gets a
        // loud error, not a plausible substitute.
        let missing = || message::MessageError::MissingField("relay field");
        let mut builder = match message.kind {
            message::MessageType::MethodCall => {
                let (Some(path), Some(member)) = (message.fields.path, message.fields.member)
                else {
                    return Err(missing());
                };
                message::Builder::method_call(
                    message.endian,
                    path,
                    message.fields.interface,
                    member,
                )
            }
            message::MessageType::Signal => {
                let (Some(path), Some(interface), Some(member)) = (
                    message.fields.path,
                    message.fields.interface,
                    message.fields.member,
                ) else {
                    return Err(missing());
                };
                message::Builder::signal(message.endian, path, interface, member)
            }
            message::MessageType::MethodReturn => {
                let Some(reply_serial) = message.fields.reply_serial else {
                    return Err(missing());
                };
                message::Builder::method_return(message.endian, reply_serial)
            }
            message::MessageType::Error => {
                let (Some(name), Some(reply_serial)) =
                    (message.fields.error_name, message.fields.reply_serial)
                else {
                    return Err(missing());
                };
                message::Builder::error(message.endian, name, reply_serial)
            }
            message::MessageType::Unknown(_) => {
                // Unreachable: `dispatch` ignores an unknown type before it
                // looks at the destination. Named rather than silent, because a
                // silent fallback here would forward it as something else.
                return Err(message::MessageError::InvalidType);
            }
        };
        builder = builder
            .sender(sender)
            .serial(message.serial)
            .flags(message.flags);
        if let Some(destination) = message.fields.destination {
            builder = builder.destination(destination);
        }
        if let Some(unix_fds) = message.fields.unix_fds {
            builder = builder.unix_fds(unix_fds);
        }
        let builder =
            builder.body_raw(message.fields.signature.unwrap_or(""), message.body_bytes())?;
        let storage = allocation::with_capacity_in(&self.admission, builder.encoded_len()?)
            .map_err(|_| message::MessageError::NoStorage)?;
        builder.encode_in(storage)
    }

    /// An error reply to the peer that sent this, queued like any other.
    fn refuse(
        &mut self,
        message: &message::Message<'_>,
        name: &str,
        why: &str,
    ) -> Result<(), Ended> {
        let builder = message::Builder::error(message.endian, name, message.serial)
            .sender(BUS_NAME)
            .destination(self.named()?);
        let reply =
            PreparedFrame::reserve(&self.admission, builder, "s", string_end(0, why.len()))?;
        self.send_reply(Some(reply), |writer| writer.string(why))
    }

    fn text_notice(
        &self,
        outbox: &Outbox,
        builder: message::Builder<'_>,
        text: &str,
    ) -> Option<Vec<u8>> {
        let prepared =
            PreparedFrame::reserve(&self.admission, builder, "s", string_end(0, text.len()))
                .ok()?;
        prepared
            .encode(outbox.take_serial(), |writer| writer.string(text))
            .ok()
    }

    /// The pending call has already been removed. If the broker cannot
    /// allocate its answer, the caller must not wait for another reply.
    fn deliver_answer(&self, outbox: &Outbox, builder: message::Builder<'_>, text: &str) {
        let Some(frame) = self.text_notice(outbox, builder, text) else {
            use io::Write;
            let _ = writeln!(
                io::stderr().lock(),
                "td-busd: cannot prepare a pending call error for the waiting caller"
            );
            outbox.end_wait();
            return;
        };
        if let Err(Overflow::NoMemory) = self.deliver(outbox, frame) {
            outbox.end_wait();
        }
    }

    /// Append a frame to an outbox, applying applications/bus.md's remedy if the BUS is full.
    ///
    /// The remedy belongs wherever the condition is seen, not only on the
    /// routing path. A draft ran it only in `route` and turned a bus overflow
    /// into `Ended::Failed` everywhere else, which made the ceiling a weapon
    /// rather than a bound: four peers that stop reading fill the budget, and
    /// the next INNOCENT peer to call `GetId` — or the next connection to
    /// reach its `Hello` reply, or even its `OK` line — is the one
    /// disconnected, while the four sit there untouched.
    ///
    /// One retry. If the bus is still over its ceiling after its largest
    /// consumer has gone, the answer really is that the bus is full.
    fn deliver(&self, outbox: &Outbox, frame: Vec<u8>) -> Result<(), Overflow> {
        self.deliver_frame(outbox, QueuedFrame::plain(frame))
    }

    /// Append bytes and any descriptor ownership to an outbox, applying the
    /// same bus-level remedy as a broker-originated plain frame.
    fn deliver_frame(&self, outbox: &Outbox, frame: QueuedFrame) -> Result<(), Overflow> {
        let result = match outbox.push_frame(frame) {
            Err(Rejected {
                why: Overflow::Bus(bytes),
                frame,
            }) => {
                let relieved = self.bus.relieve_largest();
                eprintln!(
                    "td-busd: the bus is {bytes} bytes behind; disconnected {}",
                    relieved
                        .as_ref()
                        .and_then(|name| name.as_str())
                        .unwrap_or("nobody")
                );
                outbox.push_frame(frame)
            }
            result => result,
        };
        result.map_err(|rejected| {
            if matches!(rejected.why, Overflow::NoMemory) {
                use io::Write;
                let _ = writeln!(
                    io::stderr().lock(),
                    "td-busd: no memory for an outbound queue slot"
                );
            }
            rejected.why
        })
    }

    /// Queue a frame this broker generated for its own peer.
    fn queue_own(&self, frame: Vec<u8>) -> Result<(), Ended> {
        match self.deliver(&self.outbox, frame) {
            Ok(()) => Ok(()),
            Err(Overflow::Closed) => Err(Ended::PeerLeft),
            Err(Overflow::NoMemory) => Err(Ended::NoMemory),
            Err(Overflow::Connection { bytes, frames, fds }) => {
                Err(Ended::Refused(Diagnostic::Backlog { bytes, frames, fds }))
            }
            // A broker-originated frame carries no attachment, so its own
            // peer's share is never what refuses it.
            Err(Overflow::Share(held)) => Err(Ended::Failed(Diagnostic::Share(held))),
            Err(Overflow::Bus(bytes)) => Err(Ended::Failed(Diagnostic::Bus(bytes))),
        }
    }

    /// This connection's next outgoing serial. Unique per connection, as the
    /// specification requires, and never zero.
    /// The serial for a message the broker ORIGINATES to this peer.
    ///
    /// Kept on the outbox rather than here, because the sender it numbers for
    /// is `org.freedesktop.DBus` and the stream those numbers must stay
    /// distinct in is the recipient's. A departing peer writes a `NoReply`
    /// into a caller's outbox from its own thread, so a counter kept per
    /// connection would number two of the broker's messages to one caller
    /// from two different places.
    fn take_serial(&self) -> u32 {
        self.outbox.take_serial()
    }
}

/// Is this message addressed to the broker's own object?
///
/// PATH is mandatory on a method call, so an absent one is a message the codec
/// has already refused; it is spelled out rather than defaulted for the reason
/// `restamp` gives.
fn on_the_bus_object(message: &message::Message<'_>) -> bool {
    message.fields.path == Some(BUS_PATH)
}

fn on_the_jail_object(message: &message::Message<'_>) -> bool {
    message.fields.path == Some(JAIL_PATH)
}

fn on_the_portal_object(message: &message::Message<'_>) -> bool {
    message.fields.path == Some(PORTAL_PATH)
}

/// One `Register` owned entry: a well-known name, or a applications/packages.md#what-a-package-is
/// `BASE.*` suffix grant over one (`app_policy::owned_grant`). An exact reserved name is refused
/// after grading, with its own `Refused` error.
fn owned_grant(name: &str) -> bool {
    match name.strip_suffix(".*") {
        Some(base) => {
            crate::name::valid_well_known_name(base) && crate::app_policy::owned_grant(name)
        }
        None => crate::name::valid_well_known_name(name),
    }
}

/// The most bytes in a td application identity.
const MAX_APPLICATION_ID: usize = 32;

/// An application identity, in the language applications/bus.md's identity section defines.
///
/// NOT a bus name, which a draft used and a review caught. A td application's
/// identity is a short flat name — `firefox`, `darktable` — and reverse DNS is
/// an alias for wires td does not own, not the identity. `valid_bus_name` is
/// wrong in both directions here: it refuses every real td identity, because
/// a bus name needs a `.` and these do not have one, and it accepts `:1.7`,
/// which is a unique connection name the broker hands out. td-jail carries
/// this same grammar in `validate_application_name`; the crates were separate
/// one-package locks when this was written, so this is a second copy of one
/// normative rule rather than a second rule (the gate now admits a sibling
/// roster crate by path; folding the copy is its own reviewed change).
fn valid_application_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_APPLICATION_ID
        && !name.starts_with('-')
        && name != "."
        && !name.contains("..")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// An instance name: non-empty, bounded, and drawn from a closed set.
///
/// Not a bus name, because it is not one — it names a launch rather than
/// something ownable, and borrowing that grammar would imply it could be
/// owned. It is the application-id language with a longer ceiling and no
/// leading-dash rule, for the ordinary reason: this string is compared,
/// logged and reported, and a name that can look like a path invites
/// somebody later to treat it as one. `/` is excluded by the character set;
/// `..` anywhere and a bare `.` are excluded by name, which is broader than
/// "a `.` run and nothing else" and deliberately so — `a..b` is refused.
fn valid_instance_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_INSTANCE_NAME
        && name != "."
        && !name.contains("..")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// A pid this broker is willing to report, or `None` for one it cannot.
///
/// `SO_PEERCRED` answers 0 for a peer whose pid does not exist in the reader's
/// namespace, and 0 is not a process. Reporting it would hand a caller a
/// number that looks like an answer and names nothing, and `/proc/0` is a
/// lookup that fails much later and somewhere else. `None` means "not
/// knowable" and NOT "no such connection" — the two are different answers and
/// a draft gave the second for the first.
fn usable_pid(pid: i32) -> Option<u32> {
    if pid <= 0 {
        return None;
    }
    u32::try_from(pid).ok()
}

#[derive(Debug)]
pub(crate) enum WriteError {
    Empty(usize),
    NoProgress,
    Io(io::Error),
}

impl WriteError {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Empty(_) => "refusing to write an empty frame",
            Self::NoProgress => "write made no progress",
            Self::Io(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                "peer closed while being written to"
            }
            Self::Io(_) => "cannot write a bus frame",
        }
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty(count) => write!(out, "{} carrying {count} descriptors", self.reason()),
            Self::Io(error) if error.kind() != io::ErrorKind::BrokenPipe => {
                write_io_error(out, "write: sendmsg", error)
            }
            _ => out.write_str(self.reason()),
        }
    }
}

/// Write a whole frame, attaching descriptors to the FIRST write only: a
/// partial `sendmsg` that re-attached them would deliver each one twice.
///
/// Free rather than a method on `Connection` because the writer thread outlives
/// every borrow of one: the reader owns the `Connection`, the writer owns only
/// a `SharedOutbox` and the socket it hands over.
pub(crate) fn write_frame(
    stream: &UnixStream,
    bytes: &[u8],
    fds: &[RawFd],
) -> Result<(), WriteError> {
    if bytes.is_empty() {
        // The loop below is `while sent < bytes.len()`, so an empty frame
        // returns `Ok(())` without one `sendmsg` — and any descriptors handed
        // with it are dropped having gone nowhere. No caller does this today;
        // the guard is here so that none can start.
        return Err(WriteError::Empty(fds.len()));
    }
    let mut sent = 0usize;
    let mut attach = fds;
    while sent < bytes.len() {
        let rest = bytes.get(sent..).unwrap_or(&[]);
        match sys::send(stream, rest, attach) {
            Ok(0) => return Err(WriteError::NoProgress),
            Ok(count) => {
                sent = sent.saturating_add(count);
                attach = &[];
            }
            // No `Interrupted` arm: `sys::send` retries `EINTR` itself, so
            // it never surfaces one. A draft added it here by symmetry with
            // the READ path, where it is live — a dead branch shaped like a
            // safety check, which `dispatch`'s own comment two hundred lines
            // above warns against, and which the red-check could not catch
            // because reverting it changes nothing.
            Err(error) => return Err(WriteError::Io(error)),
        }
    }
    Ok(())
}

/// Connect to a running bus and complete the client half of `EXTERNAL`. This is
/// what `td-busd probe` does, and what applications/architecture.md's `ready=` line calls: a bus
/// that has bound its socket but cannot authenticate is not ready, and a readiness check that only
/// connected would not know the difference.
pub fn probe(path: &Path, uid: u32) -> Result<String, String> {
    probe_within(path, uid, PROBE_TIMEOUT)
}

/// `UnixStream::connect` with a deadline, which `std` does not offer for a
/// unix socket the way it does for TCP: `bus_client::connect_within`, whose
/// helper thread is left to a connect that never returns. That is sound
/// only because of what this is for: `probe` is one short-lived process
/// whose next act is to exit, so the thread is reclaimed by process teardown
/// a moment later. Do not lift this into a long-lived process without giving
/// the thread a way to be cancelled.
fn connect_within(path: &Path, timeout: std::time::Duration) -> Result<UnixStream, String> {
    bus_client::connect_within(path, timeout, "td-busd-probe-connect")
        .map_err(|error| format!("connect {}: {error}", path.display()))
}

/// `probe` with the wait as an argument, so a test can prove the timeout
/// exists without spending `PROBE_TIMEOUT` to do it.
fn probe_within(path: &Path, uid: u32, timeout: std::time::Duration) -> Result<String, String> {
    let (_, _, guid) = authenticate_probe(path, uid, timeout)?;
    Ok(format!("bus at {} answered OK {guid}", path.display()))
}

fn authenticate_probe(
    path: &Path,
    uid: u32,
    timeout: std::time::Duration,
) -> Result<(UnixStream, std::time::Instant, String), String> {
    authenticate_client(path, uid, timeout, false)
}

pub(crate) fn authenticate_client(
    path: &Path,
    uid: u32,
    timeout: std::time::Duration,
    descriptors: bool,
) -> Result<(UnixStream, std::time::Instant, String), String> {
    // ONE deadline for the whole probe, and it starts HERE rather than after
    // the connect. `connect(2)` on a unix socket whose accept queue is full
    // blocks against the SENDER's `SO_SNDTIMEO`, which is unset until the
    // socket exists — so a timeout installed after the call cannot bound the
    // call. A listener that binds and never accepts therefore held this for
    // ever, and once `/etc/bootsuccess` calls the probe with no wrapper of its
    // own, "for ever" is the health target and then the boot: the host kills
    // the VM on its own ceiling and reports a bare timeout with no guest-side
    // reason in it, which is the one failure the whole timeout chain exists to
    // prevent. td-svc's `ready=` survived it by group-killing each attempt;
    // nothing else did.
    let deadline = std::time::Instant::now() + timeout;
    let stream = connect_within(path, timeout)?;
    authenticate_connected(stream, uid, timeout, deadline, descriptors)
}

fn authenticate_connected(
    stream: UnixStream,
    uid: u32,
    timeout: std::time::Duration,
    deadline: std::time::Instant,
    descriptors: bool,
) -> Result<(UnixStream, std::time::Instant, String), String> {
    use std::io::Read;
    // Safe `std` on a descriptor this process owns, so nothing joins the
    // roster for it.
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("set read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| format!("set write timeout: {error}"))?;
    let mut stream = stream;
    probe_write_all(
        &mut stream,
        deadline,
        bus_client::auth_line(uid).as_bytes(),
        "AUTH",
    )?;

    // The same deadline the connect was held to, so the answer gets what the
    // connect did not spend rather than a fresh allowance. A socket timeout is
    // an INACTIVITY timeout: a wedged or squatting listener that dribbles a
    // byte just inside it holds the probe for `MAX_LINE` times the timeout —
    // hours, on a check `ready=` is waiting for. The per-read timeout is
    // narrowed to what is left of the deadline as it goes.
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err("read: the bus did not answer in time".into());
        }
        stream
            .set_read_timeout(Some(left))
            .map_err(|error| format!("set read timeout: {error}"))?;
        match stream.read(&mut byte) {
            Ok(0) => return Err("the bus closed the connection during AUTH".into()),
            Ok(_) => line.push(byte[0]),
            // A signal is not an answer and not a failure. Every other read on
            // this surface retries through `sys::receive`; this one is plain
            // `std`, so it must say so itself.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read: {error}")),
        }
        if line.len() > crate::auth::MAX_LINE {
            return Err("the bus answered with an overlong line".into());
        }
    }
    let text = String::from_utf8_lossy(&line).trim_end().to_string();
    let guid = text
        .strip_prefix("OK ")
        .ok_or_else(|| format!("the bus refused this uid: {text}"))?;
    if guid.len() != GUID_LEN || !guid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("the bus answered OK with a bad guid: {guid}"));
    }
    if descriptors {
        probe_write_all(
            &mut stream,
            deadline,
            b"NEGOTIATE_UNIX_FD\r\n",
            "negotiate descriptors",
        )?;
        let mut agreed = [0; b"AGREE_UNIX_FD\r\n".len()];
        probe_read_exact(&mut stream, deadline, &mut agreed, "descriptor agreement")?;
        if &agreed != b"AGREE_UNIX_FD\r\n" {
            return Err("bus refused descriptor passing".into());
        }
    }
    probe_write_all(&mut stream, deadline, b"BEGIN\r\n", "BEGIN")?;
    Ok((stream, deadline, guid.to_string()))
}

const MAX_PROBE_NAMES: usize =
    1 + MAX_CONNECTIONS * (1 + crate::registry::MAX_NAMES_PER_CONNECTION);
// One fixed header, the broker's complete bounded header-field array and
// alignment, then the array length and every maximum-length encoded name.
const MAX_PROBE_FRAME: usize = message::HEADER_LEN
    + message::MAX_HEADER_FIELDS_BYTES as usize
    + 7
    + 4
    + MAX_PROBE_NAMES * (4 + crate::name::MAX_NAME_LEN + 1 + 3);

fn probe_read_exact(
    stream: &mut UnixStream,
    deadline: std::time::Instant,
    bytes: &mut [u8],
    what: &str,
) -> Result<(), String> {
    read_exact_until(stream, deadline, bytes).map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => {
            format!("read {what}: the bus identity probe exceeded its deadline")
        }
        io::ErrorKind::UnexpectedEof => format!("read {what}: the bus closed the connection"),
        _ => format!("read {what}: {error}"),
    })
}

pub(crate) fn read_exact_until(
    stream: &mut UnixStream,
    deadline: std::time::Instant,
    mut bytes: &mut [u8],
) -> io::Result<()> {
    use std::io::Read;
    while !bytes.is_empty() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(left))?;
        let count = match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Err(error) => return Err(error),
        };
        bytes = bytes.get_mut(count..).ok_or(io::ErrorKind::InvalidData)?;
    }
    Ok(())
}

fn probe_write_all(
    stream: &mut UnixStream,
    deadline: std::time::Instant,
    mut bytes: &[u8],
    what: &str,
) -> Result<(), String> {
    use std::io::Write;

    while !bytes.is_empty() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(format!(
                "write {what}: the bus identity probe exceeded its deadline"
            ));
        }
        stream
            .set_write_timeout(Some(left))
            .map_err(|error| format!("set identity-probe write timeout: {error}"))?;
        let count = match stream.write(bytes) {
            Ok(0) => return Err(format!("write {what}: the bus stopped accepting bytes")),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(format!(
                    "write {what}: the bus identity probe exceeded its deadline"
                ));
            }
            Err(error) => return Err(format!("write {what}: {error}")),
        };
        bytes = bytes
            .get(count..)
            .ok_or_else(|| format!("write {what}: byte count escaped the source"))?;
    }
    Ok(())
}

pub(crate) fn probe_frame(
    stream: &mut UnixStream,
    deadline: std::time::Instant,
) -> Result<Vec<u8>, String> {
    let mut frame = vec![0_u8; message::HEADER_LEN];
    probe_read_exact(
        stream,
        deadline,
        &mut frame,
        "identity-probe message header",
    )?;
    let total = message::frame_len(&frame)
        .map_err(|error| format!("decode identity-probe message length: {error}"))?
        .ok_or_else(|| "identity-probe message has no complete header".to_string())?;
    if total > MAX_PROBE_FRAME {
        return Err(format!(
            "identity-probe message is {total} bytes, over the {MAX_PROBE_FRAME}-byte bound"
        ));
    }
    frame.resize(total, 0);
    let body = frame
        .get_mut(message::HEADER_LEN..)
        .ok_or_else(|| "identity-probe message body escaped its frame".to_string())?;
    probe_read_exact(stream, deadline, body, "identity-probe message body")?;
    Ok(frame)
}

fn probe_call(
    stream: &mut UnixStream,
    deadline: std::time::Instant,
    bytes: &[u8],
) -> Result<(), String> {
    probe_write_all(stream, deadline, bytes, "identity-probe call")
}

pub(crate) fn probe_string_reply(
    frame: &[u8],
    serial: u32,
    destination: Option<&str>,
    what: &str,
) -> Result<String, String> {
    let (reply, used) =
        message::decode(frame, 0).map_err(|error| format!("decode {what}: {error}"))?;
    let Some(value) = reply.args().first().and_then(crate::wire::Value::as_str) else {
        return Err(format!("{what} has the wrong reply shape"));
    };
    if used != frame.len()
        || reply.kind != message::MessageType::MethodReturn
        || reply.fields.sender != Some(BUS_NAME)
        || reply.fields.reply_serial != Some(serial)
        || destination.is_some_and(|expected| reply.fields.destination != Some(expected))
        || reply.fields.unix_fds.unwrap_or(0) != 0
        || reply.args().len() != 1
    {
        return Err(format!("{what} has the wrong reply shape"));
    }
    Ok(value.to_string())
}

fn probe_list_names_reply(
    frame: &[u8],
    serial: u32,
    destination: &str,
) -> Result<Vec<String>, String> {
    let (reply, used) =
        message::decode(frame, 0).map_err(|error| format!("decode ListNames reply: {error}"))?;
    let Some(names) = reply.args().first().and_then(crate::wire::Value::as_seq) else {
        return Err("ListNames reply has the wrong reply shape".into());
    };
    if used != frame.len()
        || reply.kind != message::MessageType::MethodReturn
        || reply.fields.sender != Some(BUS_NAME)
        || reply.fields.reply_serial != Some(serial)
        || reply.fields.destination != Some(destination)
        || reply.fields.signature != Some("as")
        || reply.fields.unix_fds.unwrap_or(0) != 0
        || reply.args().len() != 1
        || names.signature() != "s"
    {
        return Err("ListNames reply has the wrong reply shape".into());
    }
    let values = names
        .values(MAX_PROBE_NAMES)
        .map_err(|error| format!("read ListNames reply: {error}"))?;
    let mut listed = Vec::with_capacity(values.len());
    let mut distinct = BTreeSet::new();
    for value in &values {
        let Some(name) = value.as_str() else {
            return Err("ListNames reply has a non-string name".into());
        };
        if !(crate::name::valid_unique_name(name) || crate::name::valid_well_known_name(name)) {
            return Err("ListNames reply has an invalid bus name".into());
        }
        if !distinct.insert(name.to_string()) {
            return Err("ListNames reply has a duplicate bus name".into());
        }
        listed.push(name.to_string());
    }
    Ok(listed)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ProbeCredentials<'a> {
    pub(crate) uid: u32,
    pid: Option<u32>,
    pub(crate) app_id: Option<&'a str>,
}

fn probe_credentials_reply<'a>(
    frame: &'a [u8],
    serial: u32,
    destination: &str,
) -> Result<Option<ProbeCredentials<'a>>, String> {
    let (reply, used) = message::decode(frame, 0)
        .map_err(|error| format!("decode GetConnectionCredentials reply: {error}"))?;
    if used != frame.len() {
        return Err("GetConnectionCredentials reply has trailing bytes".into());
    }
    Ok(credentials_reply(&reply, serial, destination)?)
}

pub(crate) fn credentials_reply<'a>(
    reply: &message::Message<'a>,
    serial: u32,
    destination: &str,
) -> Result<Option<ProbeCredentials<'a>>, &'static str> {
    if reply.fields.sender != Some(BUS_NAME)
        || reply.fields.reply_serial != Some(serial)
        || reply.fields.destination != Some(destination)
        || reply.fields.unix_fds.unwrap_or(0) != 0
    {
        return Err("GetConnectionCredentials reply has the wrong reply shape");
    }
    if reply.kind == message::MessageType::Error
        && reply.fields.error_name == Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        && reply.fields.signature == Some("s")
        && reply.args().len() == 1
        && reply.args().first().and_then(crate::wire::Value::as_str)
            == Some("no such connection on this bus")
    {
        return Ok(None);
    }
    let Some(entries) = reply.args().first().and_then(crate::wire::Value::as_seq) else {
        return Err("GetConnectionCredentials reply has the wrong reply shape");
    };
    if reply.kind != message::MessageType::MethodReturn
        || reply.fields.signature != Some("a{sv}")
        || reply.args().len() != 1
        || entries.signature() != "{sv}"
    {
        return Err("GetConnectionCredentials reply has the wrong reply shape");
    }
    // At most the uid, pid and application id, each once.
    let mut values = [crate::wire::Value::Byte(0); 3];
    let mut slots = values.iter_mut();
    entries
        .walk(3, |entry| {
            if let Some(slot) = slots.next() {
                *slot = entry;
            }
            true
        })
        .map_err(|_| "GetConnectionCredentials has malformed or excess entries")?;
    let count = 3 - slots.len();
    let mut uid = None;
    let mut pid = None;
    let mut app_id = None;
    for entry in values.iter().take(count) {
        let Some(pair) = entry.as_seq() else {
            return Err("GetConnectionCredentials reply has a malformed entry");
        };
        let [key, variant] = pair.fixed().map_err(|_| "malformed credential entry")?;
        let key = key.as_str().ok_or("credential key is not a string")?;
        let variant = variant
            .as_seq()
            .ok_or("credential value is not a variant")?;
        let [value] = variant.fixed().map_err(|_| "malformed credential value")?;
        match key {
            "UnixUserID" if variant.signature() == "u" => {
                let Some(value) = value.as_u32() else {
                    return Err("GetConnectionCredentials has a mistyped UnixUserID");
                };
                if uid.replace(value).is_some() {
                    return Err("GetConnectionCredentials repeats UnixUserID");
                }
            }
            "ProcessID" if variant.signature() == "u" => {
                let Some(value) = value.as_u32() else {
                    return Err("GetConnectionCredentials has a mistyped ProcessID");
                };
                if value == 0 {
                    return Err("GetConnectionCredentials has a zero ProcessID");
                }
                if pid.replace(value).is_some() {
                    return Err("GetConnectionCredentials repeats ProcessID");
                }
            }
            "td.AppId" if variant.signature() == "s" => {
                let Some(value) = value.as_str() else {
                    return Err("GetConnectionCredentials has a mistyped td.AppId");
                };
                if !valid_application_id(value) {
                    return Err("GetConnectionCredentials has an invalid td.AppId");
                }
                if app_id.replace(value).is_some() {
                    return Err("GetConnectionCredentials repeats td.AppId");
                }
            }
            "UnixUserID" | "ProcessID" | "td.AppId" => {
                return Err("GetConnectionCredentials has a mistyped field");
            }
            _ => return Err("GetConnectionCredentials has an unknown key"),
        }
    }
    let uid = uid.ok_or("GetConnectionCredentials omitted UnixUserID")?;
    Ok(Some(ProbeCredentials { uid, pid, app_id }))
}

fn probe_application_connection(
    name: &str,
    credentials: &ProbeCredentials,
    uid: u32,
    app_id: &str,
) -> Result<Option<(String, u32)>, String> {
    if credentials.app_id != Some(app_id) {
        return Ok(None);
    }
    if credentials.uid != uid {
        return Err(format!(
            "application connection {name} belongs to uid {}, not assigned uid {uid}",
            credentials.uid
        ));
    }
    let pid = credentials
        .pid
        .ok_or_else(|| format!("application connection {name} has no kernel process id"))?;
    Ok(Some((name.to_string(), pid)))
}

/// Return the bus generation and every connection authenticated as one td
/// application. The Firefox soak compares the complete stable record: a new
/// GUID closes broker restart, while unique names and kernel pids close
/// replacement of any connection present at the first snapshot.
pub fn probe_application(path: &Path, uid: u32, app_id: &str) -> Result<String, String> {
    let policy = crate::app_policy::load()?;
    let application_uid = application_probe_subject(&policy, uid, app_id)?;
    probe_application_within(path, uid, application_uid, app_id, PROBE_TIMEOUT)
}

fn application_probe_subject(
    policy: &crate::app_policy::Policy,
    observer: u32,
    app_id: &str,
) -> Result<u32, String> {
    if observer != policy.owner() {
        return Err("application evidence requires the human session observer".into());
    }
    policy
        .for_name(app_id)
        .map(|rule| rule.uid)
        .ok_or_else(|| "application evidence requires an installed application".into())
}

fn probe_application_within(
    path: &Path,
    uid: u32,
    application_uid: u32,
    app_id: &str,
    timeout: std::time::Duration,
) -> Result<String, String> {
    if !valid_application_id(app_id) {
        return Err("application probe requires one valid td application id".into());
    }
    let (mut stream, deadline, guid) = authenticate_probe(path, uid, timeout)?;
    let hello = message::Builder::method_call(
        crate::wire::Endian::Little,
        BUS_PATH,
        Some(BUS_NAME),
        "Hello",
    )
    .destination(BUS_NAME)
    .serial(1)
    .encode()
    .map_err(|error| format!("encode identity-probe Hello: {error}"))?;
    probe_call(&mut stream, deadline, &hello)?;
    let hello = probe_string_reply(&probe_frame(&mut stream, deadline)?, 1, None, "Hello reply")?;
    if !crate::name::valid_unique_name(&hello) {
        return Err("Hello reply did not contain a unique name".into());
    }
    let gained_frame = probe_frame(&mut stream, deadline)?;
    let (gained, used) = message::decode(&gained_frame, 0)
        .map_err(|error| format!("decode NameAcquired: {error}"))?;
    if used != gained_frame.len()
        || gained.kind != message::MessageType::Signal
        || gained.fields.sender != Some(BUS_NAME)
        || gained.fields.path != Some(BUS_PATH)
        || gained.fields.interface != Some(BUS_NAME)
        || gained.fields.member != Some("NameAcquired")
        || gained.fields.destination != Some(hello.as_str())
        || gained.fields.unix_fds.unwrap_or(0) != 0
        || gained.args().len() != 1
        || gained.args().first().and_then(crate::wire::Value::as_str) != Some(hello.as_str())
    {
        return Err("Hello was not followed by its exact NameAcquired signal".into());
    }
    let list = message::Builder::method_call(
        crate::wire::Endian::Little,
        BUS_PATH,
        Some(BUS_NAME),
        "ListNames",
    )
    .destination(BUS_NAME)
    .serial(2)
    .encode()
    .map_err(|error| format!("encode application-probe ListNames: {error}"))?;
    probe_call(&mut stream, deadline, &list)?;
    let listed = probe_list_names_reply(&probe_frame(&mut stream, deadline)?, 2, &hello)?;
    let mut connections = Vec::new();
    let mut serial = 3u32;
    for name in listed
        .iter()
        .filter(|name| crate::name::valid_unique_name(name))
    {
        let credentials = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "GetConnectionCredentials",
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("s", |writer| writer.string(name))
        .map_err(|error| format!("encode application-probe name: {error}"))?
        .encode()
        .map_err(|error| format!("encode application-probe call: {error}"))?;
        probe_call(&mut stream, deadline, &credentials)?;
        let frame = probe_frame(&mut stream, deadline)?;
        let Some(credentials) = probe_credentials_reply(&frame, serial, &hello)? else {
            serial = serial
                .checked_add(1)
                .ok_or_else(|| "application-probe serial overflow".to_string())?;
            continue;
        };
        if let Some(connection) =
            probe_application_connection(name, &credentials, application_uid, app_id)?
        {
            connections.push(connection);
        }
        serial = serial
            .checked_add(1)
            .ok_or_else(|| "application-probe serial overflow".to_string())?;
    }
    if connections.is_empty() {
        return Err(format!(
            "the bus has no connection authenticated as application {app_id:?}"
        ));
    }
    connections.sort();
    let connections = connections
        .iter()
        .map(|(name, pid)| format!("{name}/{pid}"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        "guid={guid} application={app_id} connections={connections}"
    ))
}

/// Bind a socket, serve one peer on it, and probe it — end to end, through
/// all three rostered syscalls, on the machine that will run the result.
///
/// This is what puts the transport inside the recipe's realized-output check.
/// `td-busd selftest` is the step the recipe runs, and until this existed that
/// step exercised the wire format alone: the socket, `SO_PEERCRED` and the
/// handshake were covered by host-side tests and by nothing the target build
/// ever ran. A codec that round-trips on a machine whose broker cannot bind is
/// not the thing the recipe means to be asserting.
pub fn loopback(uid: u32, quota: Quota) -> Result<String, String> {
    // Unique per CALL, not per process. Keyed on the pid alone, two concurrent
    // selftests share a path: the second `bind` finds the first still
    // listening, refuses, and its probe never connects — leaving the accept
    // below waiting for a peer that will never come. Which is how this was
    // found: two tests calling `selftest` deadlocked the suite while passing
    // one at a time.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let nth = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("td-busd-selftest-{}-{nth}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|error| format!("cannot make {}: {error}", dir.display()))?;
    let path = dir.join("bus");
    let outcome = loopback_at(&path, uid, quota);
    // Best effort: a selftest that passed and then failed to tidy up has still
    // answered the question it was asked.
    fs::remove_dir_all(&dir).ok();
    outcome
}

fn loopback_at(path: &Path, uid: u32, quota: Quota) -> Result<String, String> {
    let bound =
        bind(path).map_err(|error| format!("cannot listen on {}: {error}", path.display()))?;
    let mut bytes = [0; GUID_LEN];
    let text = guid_text(&mut bytes).map_err(|error| format!("cannot make a guid: {error}"))?;
    let guid = Guid::new(text).map_err(|error| format!("bad guid: {error:?}"))?;

    // A blocking `accept` inside a `scope` is a deadlock waiting for a reason:
    // `scope` will not return until the thread does, and the thread returns
    // only when a peer arrives. Any failure that stops the probe reaching the
    // listener therefore hangs the selftest — and a hang is the one failure
    // that reports nothing. A deadline removes the whole class rather than the
    // one instance that was found.
    bound
        .listener()
        .set_nonblocking(true)
        .map_err(|error| format!("cannot poll the listener: {error}"))?;
    std::thread::scope(|scope| {
        // `Builder::spawn_scoped`, not `scope.spawn`: the latter PANICS when
        // the OS refuses a thread, and this binary is built `panic=abort`, so
        // it would abort `td-busd selftest` — the recipe's realized-output
        // check. `run` was changed for exactly this reason and this site was
        // missed, which is what a second review cycle is for.
        let listening = std::thread::Builder::new().spawn_scoped(scope, || {
            let deadline = std::time::Instant::now() + LOOPBACK_TIMEOUT;
            loop {
                match bound.listener().accept() {
                    // Accepted sockets do not inherit the listener's
                    // non-blocking flag on Linux, so the connection below is
                    // an ordinary blocking one.
                    Ok((stream, _)) => {
                        let bus = Bus::new();
                        let instances = Instances::new();
                        let accepted = Connection::accept(stream, guid, &quota, &bus, &instances);
                        if let Ok(mut connection) = accepted {
                            let _ = connection.serve();
                        }
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        if let Err(error) = listening {
            return Err(format!("cannot spawn the selftest listener: {error}"));
        }
        probe(path, uid)
    })?;
    Ok(format!(
        "td-busd: a bus bound at {}, authenticated a peer by its kernel credential, and answered the handshake with its guid",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_application_names_are_registerable() {
        for name in [
            "firefox", "mail", "a.b-c_d0", "App", "1app", "a..b", ".", "-app",
        ] {
            if crate::app_policy::application_name(name) {
                assert!(valid_application_id(name), "{name}");
            }
        }
        for length in [1, 31, 32, 33, 64] {
            let name = "a".repeat(length);
            assert_eq!(crate::app_policy::application_name(&name), length <= 32);
            if crate::app_policy::application_name(&name) {
                assert!(valid_application_id(&name));
            }
        }
    }

    use crate::lineage::Procfs;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::sync::mpsc;
    use std::thread;

    const GUID: &str = "00112233445566778899aabbccddeeff";

    /// The ignored helper's full test path, and the variable that tells it
    /// where to connect.
    const REAPED_HELPER: &str = "transport::tests::connects_to_the_socket_named_in_the_environment";
    const REAPED_SOCKET: &str = "TD_BUSD_TEST_REAPED_SOCKET";

    fn scratch(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "td-busd-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        path
    }

    /// Whether this kernel answers `SO_PEERPIDFD` at all.
    ///
    /// Below Linux 6.5 it does not, and on such a host NO peer can be
    /// identified — so the tests that are about identity have nothing to
    /// assert rather than something to fail. The image pins 7.x, so on the
    /// target none of these guards is taken; they are for developer and CI
    /// hosts, which `cargo test` also runs on.
    fn pidfd_available() -> bool {
        match UnixStream::pair() {
            Ok((_client, server)) => sys::peer_pidfd(&server).is_ok(),
            Err(_) => false,
        }
    }

    fn this_uid() -> u32 {
        let entry = fs::metadata("/proc/self").expect("procfs");
        std::os::unix::fs::MetadataExt::uid(&entry)
    }

    /// What a served connection reports when it is over.
    #[derive(Debug)]
    struct Outcome {
        ended: Ended,
        credential: PeerCredential,
        /// What the connection was CHARGED to, which is the credential's uid
        /// whatever the peer claimed.
        uid: Option<u32>,
    }

    /// Wait for a connection to end, but not forever. A bare `recv()` here
    /// turns "the bus failed to end this connection" — which is what a
    /// regression in any of the refusals below looks like — into a test run
    /// that hangs instead of one that fails, and a hang reports nothing.
    fn ended(hear: &mpsc::Receiver<Outcome>) -> Outcome {
        match hear.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(outcome) => outcome,
            Err(_) => panic!("the connection never ended"),
        }
    }

    /// A `td.Jail1` call, at td's own object.
    fn jail_call<F>(member: &str, serial: u32, signature: &str, fill: F) -> Vec<u8>
    where
        F: FnOnce(&mut Writer) -> Result<(), WireError>,
    {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            JAIL_PATH,
            Some(JAIL_INTERFACE),
            member,
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body(signature, fill)
        .expect("encode a jail call")
        .encode()
        .expect("encode a jail call")
    }

    fn portal_prepare(names: &[&str], serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            PORTAL_PATH,
            Some(PORTAL_INTERFACE),
            "Prepare",
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("as", |writer| {
            writer.array("s", |array| {
                for name in names {
                    array.string(name)?;
                }
                Ok(())
            })
        })
        .expect("encode a portal activation")
        .encode()
        .expect("encode a portal activation")
    }

    fn portal_activate(token: &str, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            PORTAL_PATH,
            Some(PORTAL_INTERFACE),
            "Activate",
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("s", |writer| writer.string(token))
        .expect("encode a portal activation")
        .encode()
        .expect("encode a portal activation")
    }

    fn register_call(instance: &str, app_id: &str, serial: u32) -> Vec<u8> {
        let instance = instance.to_string();
        let app_id = app_id.to_string();
        jail_call("Register", serial, "ssasas", move |writer| {
            writer.string(&instance)?;
            writer.string(&app_id)?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |_| Ok(()))
        })
    }

    /// The reply's error name, or `None` for a method return.
    fn error_of(frame: &[u8]) -> Option<String> {
        let (reply, _) = message::decode(frame, 0).expect("decode a reply");
        reply.fields.error_name.map(str::to_string)
    }

    /// A served connection whose PEER is already a registered instance.
    ///
    /// The client end of a socketpair made in this process has this process's
    /// own pid, so registering that pid as an instance's stage-2 pid is what
    /// makes the accepted connection resolve `Jailed` — the same thing a real
    /// jailed application achieves by descending from its stage 2. Registering
    /// through the library rather than over the wire is deliberate: the
    /// identity is taken AT ACCEPT, so a registration that arrived on this
    /// same connection would be too late to describe it.
    ///
    /// The registrant is this process's PARENT rather than this process,
    /// because that is the shape the registry insists on: a registrant may
    /// bind its own child and nothing else. The test harness stands in for
    /// stage 1 and this process stands in for the stage 2 it spawned.
    fn serving_as(app_id: &str) -> (UnixStream, mpsc::Receiver<Outcome>) {
        serving_granted(app_id, &[])
    }

    /// `serving_as` for an instance whose permission file granted it `owned`.
    ///
    /// The grant travels through the REGISTRY rather than being set on the
    /// connection, which is the whole point of the arrangement under test: a
    /// jailed peer's grant is whatever the instance it descends from was
    /// registered with, and nothing the connection itself says can alter it.
    fn serving_granted(app_id: &str, owned: &[&str]) -> (UnixStream, mpsc::Receiver<Outcome>) {
        let (client, server) = UnixStream::pair().expect("socketpair");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .expect("client read timeout");
        let app_id = app_id.to_string();
        let owned: Vec<String> = owned.iter().map(|name| (*name).to_string()).collect();
        let (tell, hear) = mpsc::channel();
        thread::spawn(move || {
            let guid = Guid::new(GUID).expect("guid");
            let quota = Quota::new();
            let bus = Bus::new();
            let instances = Instances::new();
            let pid = i32::try_from(std::process::id()).expect("a pid fits");
            let crate::lineage::Reading::Of(mine) = RealProcfs.stat(pid) else {
                panic!("this process has a /proc entry");
            };
            let parent = mine.ppid;
            // The registrant is this process's PARENT, which is what makes
            // the accepted connection a strict descendant of a live instance.
            // A pidfd for an arbitrary process is unobtainable here --
            // `pidfd_open` is not on the td-busd roster — so the pair the
            // transport would have proved is stated instead.
            let crate::lineage::Reading::Of(theirs) = RealProcfs.stat(parent) else {
                panic!("this process's parent has a /proc entry");
            };
            let registrant = crate::lineage::Caller {
                pid: parent,
                starttime: theirs.starttime,
            };
            let token = instances
                .open(
                    &RealProcfs,
                    Registration {
                        instance: "fixture".to_string(),
                        app_id,
                        services: Vec::new(),
                        owned,
                    },
                    this_uid(),
                    registrant,
                )
                .expect("phase one");
            instances
                .complete(&RealProcfs, &token, pid, this_uid(), registrant)
                .expect("phase two");
            let mut connection =
                Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
            let ended = connection.serve();
            let _ = tell.send(Outcome {
                ended,
                credential: connection.credential(),
                uid: connection.authenticated_uid(),
            });
        });
        (client, hear)
    }

    /// A served connection, and the client end of it.
    ///
    /// The client carries a read timeout for the reason `ended` above carries
    /// one: a regression that stops the bus answering should fail this suite,
    /// not stop it. Two mutations in the red-check hung here before it did.
    fn serving() -> (UnixStream, mpsc::Receiver<Outcome>) {
        let (client, hear, _instances) = serving_watching();
        (client, hear)
    }

    /// The same, handing back the registry the connection registers into.
    ///
    /// What a registration RECORDED is not visible from the wire — `Register`
    /// answers a token and nothing else — so a test that wants to know
    /// whether the right list was stored has to read the registry.
    fn serving_watching() -> (UnixStream, mpsc::Receiver<Outcome>, Arc<Instances>) {
        let (client, server) = UnixStream::pair().expect("socketpair");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .expect("client read timeout");
        let (tell, hear) = mpsc::channel();
        let instances = Arc::new(Instances::new());
        let registry = Arc::clone(&instances);
        thread::spawn(move || {
            let guid = Guid::new(GUID).expect("guid");
            let quota = Quota::new();
            let bus = Bus::new();
            let mut connection =
                Connection::accept(server, guid, &quota, &bus, &registry).expect("accept");
            let ended = connection.serve();
            let _ = tell.send(Outcome {
                ended,
                credential: connection.credential(),
                uid: connection.authenticated_uid(),
            });
        });
        (client, hear, instances)
    }

    /// A bus with several served connections on it, and the client end of
    /// each.
    ///
    /// ONE `Bus` behind all of them, which is the whole point: routing is a
    /// property of the directory, and a harness that gave each connection its
    /// own directory would prove only that a message goes nowhere.
    fn bus_of(peers: usize) -> (Arc<Bus>, Vec<UnixStream>) {
        let mut clients = Vec::new();
        let mut servers = Vec::new();
        for _ in 0..peers {
            let (client, server) = UnixStream::pair().expect("socketpair");
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .expect("client read timeout");
            clients.push(client);
            servers.push(server);
        }
        // Handed back so a test can reach the directory the connections share
        // — filling the bus's budget, say, which no client can do cheaply.
        let bus = Arc::new(Bus::new());
        let serving = Arc::clone(&bus);
        thread::spawn(move || {
            let quota = Quota::new();
            let bus = serving;
            let instances = Instances::new();
            thread::scope(|scope| {
                for server in servers {
                    let quota = &quota;
                    let bus = &*bus;
                    let instances = &instances;
                    let spawned = thread::Builder::new().spawn_scoped(scope, move || {
                        let guid = Guid::new(GUID).expect("guid");
                        if let Ok(mut connection) =
                            Connection::accept(server, guid, quota, bus, instances)
                        {
                            let _ = connection.serve();
                        }
                    });
                    spawned.expect("spawn a connection thread");
                }
            });
        });
        (bus, clients)
    }

    /// A bus whose peers are all CONFINED, which is what makes the filter
    /// observable.
    ///
    /// Both ends of a socketpair are this test process, so every connection
    /// resolves to the same identity — register the fixture instance against
    /// this process and every peer on the bus is `Jailed`. That is the shape
    /// the filter is about: a sandboxed peer looking at another peer it has
    /// no business seeing. `bus_of` registers nothing and so is the
    /// unconfined control for the same tests.
    fn confined_bus_of(peers: usize) -> (Arc<Bus>, Vec<UnixStream>) {
        let (bus, _instances, clients) = confined_bus_watching(peers);
        (bus, clients)
    }

    /// A bus with one UNCONFINED peer and one CONFINED one, in that order.
    ///
    /// Every other helper here gives every peer the same identity, because
    /// both ends of a socketpair are this process and `Instances` answers
    /// about a process. The way out is that identity is resolved ONCE, at
    /// accept, and never recomputed: accepting one connection while no
    /// instance record exists places it outside a jail, and registering the
    /// fixture before accepting the second places that one inside. Neither
    /// accept reads the socket — the answer comes from `SO_PEERPIDFD` — so
    /// the order is this thread's to choose and does not depend on when a
    /// client speaks.
    ///
    /// It is the only shape in this suite where a message crosses a policy
    /// boundary, which is what the reply rules are about.
    fn mixed_bus() -> (Arc<Bus>, UnixStream, UnixStream) {
        mixed_bus_granting(&[])
    }

    /// `mixed_bus` where the confined peer's instance was granted `owned`.
    ///
    /// This is the arrangement applications/packages.md#the-firefox-platform-stop-line describes
    /// and the only one in this suite that can show it working: a sandboxed application holding its
    /// own well-known name while an unconfined peer on the same bus reaches it by that name.
    fn mixed_bus_granting(owned: &[&str]) -> (Arc<Bus>, UnixStream, UnixStream) {
        mixed_bus_for("fixture", owned)
    }

    fn mixed_bus_for(app_id: &'static str, owned: &[&str]) -> (Arc<Bus>, UnixStream, UnixStream) {
        let owned: Vec<String> = owned.iter().map(|name| (*name).to_string()).collect();
        let (free_client, free_server) = UnixStream::pair().expect("socketpair");
        let (jailed_client, jailed_server) = UnixStream::pair().expect("socketpair");
        for client in [&free_client, &jailed_client] {
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .expect("client read timeout");
        }
        let bus = Arc::new(Bus::new());
        let serving = Arc::clone(&bus);
        thread::spawn(move || {
            let quota = Quota::new();
            let bus = serving;
            let instances = Instances::new();
            // Accepted with the registry EMPTY, so this process has no
            // instance and this connection is placed outside a jail.
            let free = Connection::accept(
                free_server,
                Guid::new(GUID).expect("guid"),
                &quota,
                &bus,
                &instances,
            );

            let pid = i32::try_from(std::process::id()).expect("a pid fits");
            let crate::lineage::Reading::Of(mine) = RealProcfs.stat(pid) else {
                panic!("this process has a /proc entry");
            };
            let crate::lineage::Reading::Of(theirs) = RealProcfs.stat(mine.ppid) else {
                panic!("this process's parent has a /proc entry");
            };
            let registrant = crate::lineage::Caller {
                pid: mine.ppid,
                starttime: theirs.starttime,
            };
            let token = instances
                .open(
                    &RealProcfs,
                    Registration {
                        instance: "fixture".to_string(),
                        app_id: app_id.to_string(),
                        services: Vec::new(),
                        owned,
                    },
                    this_uid(),
                    registrant,
                )
                .expect("phase one");
            instances
                .complete(&RealProcfs, &token, pid, this_uid(), registrant)
                .expect("phase two");

            // And this one with the record in place.
            let jailed = Connection::accept(
                jailed_server,
                Guid::new(GUID).expect("guid"),
                &quota,
                &bus,
                &instances,
            );
            thread::scope(|scope| {
                for connection in [free, jailed] {
                    let spawned = thread::Builder::new().spawn_scoped(scope, move || {
                        if let Ok(mut connection) = connection {
                            let _ = connection.serve();
                        }
                    });
                    spawned.expect("spawn a connection thread");
                }
            });
        });
        (bus, free_client, jailed_client)
    }

    /// The same, handing back the registry. A refusal that nevertheless did
    /// the work is invisible from the wire, so the test that cares reads the
    /// registry instead.
    fn confined_bus_watching(peers: usize) -> (Arc<Bus>, Arc<Instances>, Vec<UnixStream>) {
        confined_bus_granting(peers, &[])
    }

    /// `confined_bus_of` where the one registered instance was granted
    /// `owned`.
    ///
    /// Every peer here descends from the same instance, so every peer carries
    /// the same grant — which is the shape of two windows of one application,
    /// and the only way this harness can put a granted CALLER and a granted
    /// HOLDER on one bus.
    fn confined_bus_granting(
        peers: usize,
        owned: &[&str],
    ) -> (Arc<Bus>, Arc<Instances>, Vec<UnixStream>) {
        let owned: Vec<String> = owned.iter().map(|name| (*name).to_string()).collect();
        let mut clients = Vec::new();
        let mut servers = Vec::new();
        for _ in 0..peers {
            let (client, server) = UnixStream::pair().expect("socketpair");
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .expect("client read timeout");
            clients.push(client);
            servers.push(server);
        }
        let bus = Arc::new(Bus::new());
        let serving = Arc::clone(&bus);
        let instances = Arc::new(Instances::new());
        let registry = Arc::clone(&instances);
        thread::spawn(move || {
            let quota = Quota::new();
            let bus = serving;
            let instances = registry;
            let pid = i32::try_from(std::process::id()).expect("a pid fits");
            let crate::lineage::Reading::Of(mine) = RealProcfs.stat(pid) else {
                panic!("this process has a /proc entry");
            };
            let crate::lineage::Reading::Of(theirs) = RealProcfs.stat(mine.ppid) else {
                panic!("this process's parent has a /proc entry");
            };
            let registrant = crate::lineage::Caller {
                pid: mine.ppid,
                starttime: theirs.starttime,
            };
            let token = instances
                .open(
                    &RealProcfs,
                    Registration {
                        instance: "fixture".to_string(),
                        app_id: "fixture".to_string(),
                        services: Vec::new(),
                        owned,
                    },
                    this_uid(),
                    registrant,
                )
                .expect("phase one");
            instances
                .complete(&RealProcfs, &token, pid, this_uid(), registrant)
                .expect("phase two");
            thread::scope(|scope| {
                for server in servers {
                    let quota = &quota;
                    let bus = &*bus;
                    let instances = &*instances;
                    let spawned = thread::Builder::new().spawn_scoped(scope, move || {
                        let guid = Guid::new(GUID).expect("guid");
                        if let Ok(mut connection) =
                            Connection::accept(server, guid, quota, bus, instances)
                        {
                            let _ = connection.serve();
                        }
                    });
                    spawned.expect("spawn a connection thread");
                }
            });
        });
        (bus, instances, clients)
    }

    /// A bus whose peers all resolve `Unknown`, which nothing else here can
    /// produce.
    ///
    /// Phase one is opened against this process's parent and never completed.
    /// applications/portals.md refuses a strict descendant of a PENDING registrant — deliberately,
    /// since a connection arriving between the two phases is ambiguous — so
    /// every connection from this process resolves `Unknown` for as long as
    /// the registration stays open. That is the only way to reach the arm
    /// from a test, and without it the `Unknown` policy is asserted only
    /// where it is written.
    fn unknown_bus_of(peers: usize) -> (Arc<Bus>, Vec<UnixStream>) {
        let mut clients = Vec::new();
        let mut servers = Vec::new();
        for _ in 0..peers {
            let (client, server) = UnixStream::pair().expect("socketpair");
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .expect("client read timeout");
            clients.push(client);
            servers.push(server);
        }
        let bus = Arc::new(Bus::new());
        let serving = Arc::clone(&bus);
        thread::spawn(move || {
            let quota = Quota::new();
            let bus = serving;
            let instances = Instances::new();
            let pid = i32::try_from(std::process::id()).expect("a pid fits");
            let crate::lineage::Reading::Of(mine) = RealProcfs.stat(pid) else {
                panic!("this process has a /proc entry");
            };
            let crate::lineage::Reading::Of(theirs) = RealProcfs.stat(mine.ppid) else {
                panic!("this process's parent has a /proc entry");
            };
            let registrant = crate::lineage::Caller {
                pid: mine.ppid,
                starttime: theirs.starttime,
            };
            // Opened and deliberately NOT completed.
            instances
                .open(
                    &RealProcfs,
                    Registration {
                        instance: "pending".to_string(),
                        app_id: "pending".to_string(),
                        services: Vec::new(),
                        owned: Vec::new(),
                    },
                    this_uid(),
                    registrant,
                )
                .expect("phase one");
            thread::scope(|scope| {
                for server in servers {
                    let quota = &quota;
                    let bus = &*bus;
                    let instances = &instances;
                    let spawned = thread::Builder::new().spawn_scoped(scope, move || {
                        let guid = Guid::new(GUID).expect("guid");
                        if let Ok(mut connection) =
                            Connection::accept(server, guid, quota, bus, instances)
                        {
                            let _ = connection.serve();
                        }
                    });
                    spawned.expect("spawn a connection thread");
                }
            });
        });
        (bus, clients)
    }

    /// One client's side of a connection: writes what a peer writes, and hands
    /// back whole frames.
    struct Peer {
        stream: UnixStream,
        held: Vec<u8>,
        /// How many handshake lines are still to be stepped over. One for the
        /// `OK`, two when `AGREE_UNIX_FD` follows it.
        lines: usize,
        /// Frames `answer` stepped over, in arrival order, waiting for a
        /// `frame` that wants them.
        ///
        /// The broker announces a name changing hands BEFORE it answers the
        /// call that changed it, which is the reference daemon's order. A test
        /// that asks for the ANSWER should not have to know that, and a test
        /// that asks for the announcement should still find it, so the one
        /// that arrives early waits here rather than being discarded.
        deferred: Vec<Vec<u8>>,
    }

    /// The serial `arriving` spends on its barrier call. Far above anything a
    /// test writes by hand, so a reply to it can never be mistaken for a reply
    /// to the test's own first message.
    const ARRIVAL_BARRIER: u32 = 0xa55e_d000;

    impl Peer {
        /// Authenticate, BEGIN, say `Hello`, and return the unique name the
        /// bus handed out — once that name is actually reachable.
        fn arrive(stream: UnixStream) -> (Self, String) {
            Self::arriving(stream, false)
        }

        /// The same, having negotiated descriptor passing.
        fn arrive_with_fds(stream: UnixStream) -> (Self, String) {
            Self::arriving(stream, true)
        }

        fn arriving(stream: UnixStream, descriptors: bool) -> (Self, String) {
            let mut peer = Peer {
                stream,
                held: Vec::new(),
                lines: if descriptors { 2 } else { 1 },
                deferred: Vec::new(),
            };
            let negotiate = if descriptors {
                "NEGOTIATE_UNIX_FD\r\n"
            } else {
                ""
            };
            let mut opening =
                format!("\0AUTH EXTERNAL {}\r\n{negotiate}BEGIN\r\n", uid_hex()).into_bytes();
            opening.extend_from_slice(&bus_call("Hello", 1));
            peer.send(&opening);
            let frame = peer.frame();
            let (reply, _) = message::decode(&frame, 0).expect("decode Hello's reply");
            assert_eq!(
                reply.kind,
                message::MessageType::MethodReturn,
                "Hello was not answered with a name"
            );
            let name = reply
                .args()
                .first()
                .and_then(crate::wire::Value::as_str)
                .expect("Hello answers with a name")
                .to_string();
            // The unique name is announced like any other name gained, and
            // it arrives after the `Hello` reply because `publish` — which is
            // what makes this connection routable enough to be told anything
            // — happens after that reply is queued.
            let frame = peer.frame();
            let (gained, _) = message::decode(&frame, 0).expect("decode the arrival announcement");
            assert_eq!(
                (
                    gained.kind,
                    gained.fields.sender,
                    gained.fields.member,
                    gained.args().first().and_then(crate::wire::Value::as_str),
                ),
                (
                    message::MessageType::Signal,
                    Some(BUS_NAME),
                    Some("NameAcquired"),
                    Some(name.as_str()),
                ),
                "a peer was not told the name it had just been given"
            );
            // `say_hello` queues this reply BEFORE `publish` makes the name
            // routable, so a peer that has read its Hello can still be
            // invisible to the peer about to look for it. Neither a sleep nor
            // a poll: the broker serves one connection's messages in order and
            // `publish` is the last thing `say_hello` does, so a call made
            // here is necessarily handled after it. Asking for this
            // connection's own owner both waits for that and asserts it.
            peer.send(&name_query("GetNameOwner", &name, ARRIVAL_BARRIER));
            let frame = peer.frame();
            let (settled, _) = message::decode(&frame, 0).expect("decode the arrival barrier");
            // Type and sender as well as serial: a reply serial names nothing
            // on its own, since any peer may route a method return carrying
            // one.
            assert_eq!(
                (
                    settled.kind,
                    settled.fields.sender,
                    settled.fields.reply_serial
                ),
                (
                    message::MessageType::MethodReturn,
                    Some(BUS_NAME),
                    Some(ARRIVAL_BARRIER)
                ),
                "the arrival barrier was answered by another message"
            );
            assert_eq!(
                settled.args().first().and_then(crate::wire::Value::as_str),
                Some(name.as_str()),
                "{name} was not on the bus when its own Hello came back"
            );
            (peer, name)
        }

        fn send(&mut self, bytes: &[u8]) {
            self.stream.write_all(bytes).expect("write");
        }

        /// Send a frame with a descriptor attached, the way a client that
        /// negotiated `UNIX_FD` does.
        fn send_with_fd(&mut self, frame: &[u8], fd: RawFd) {
            let sent = sys::send(&self.stream, frame, &[fd]).expect("sendmsg");
            assert_eq!(sent, frame.len(), "the test wrote only part of a frame");
        }

        /// Read several descriptor-carrying frames without losing ancillary
        /// data when one `recvmsg` contains more than one of them.
        fn frames_with_fds(&mut self, count: usize) -> Vec<(Vec<u8>, Vec<OwnedFd>)> {
            assert_eq!(self.lines, 0, "the descriptor reader saw handshake lines");
            assert!(self.deferred.is_empty(), "a plain frame was deferred");
            let mut freight = Vec::new();
            let mut frames = Vec::new();
            let mut chunk = [0u8; 1024];
            while frames.len() < count {
                while let Ok(Some(length)) = message::frame_len(&self.held) {
                    if self.held.len() < length || frames.len() >= count {
                        break;
                    }
                    let frame: Vec<u8> = self.held.drain(..length).collect();
                    let available =
                        u32::try_from(freight.len()).expect("the test descriptor count fits u32");
                    let (decoded, _) = message::decode(&frame, available)
                        .expect("decode the descriptor-bearing frame");
                    let declared = usize::try_from(decoded.fields.unix_fds.unwrap_or(0))
                        .expect("the descriptor count fits usize");
                    let fds = freight.drain(..declared).collect();
                    frames.push((frame, fds));
                }
                if frames.len() >= count {
                    break;
                }
                let received = sys::receive(&self.stream, &mut chunk).expect("recvmsg");
                assert_ne!(received.count, 0, "the bus closed without answering");
                self.held
                    .extend_from_slice(chunk.get(..received.count).unwrap_or(&[]));
                freight.extend(received.into_fds());
            }
            assert!(
                freight.is_empty(),
                "descriptors arrived without a requested frame"
            );
            frames
        }

        /// The next whole frame, reading until there is one. The handshake's
        /// lines are stepped over on the way past.
        fn frame(&mut self) -> Vec<u8> {
            if !self.deferred.is_empty() {
                return self.deferred.remove(0);
            }
            let mut chunk = [0u8; 1024];
            loop {
                while self.lines > 0 {
                    match self.held.windows(2).position(|pair| pair == b"\r\n") {
                        Some(at) => {
                            self.held.drain(..at + 2);
                            self.lines -= 1;
                        }
                        None => break,
                    }
                }
                if self.lines == 0 {
                    if let Ok(Some(length)) = message::frame_len(&self.held) {
                        if self.held.len() >= length {
                            return self.held.drain(..length).collect();
                        }
                    }
                }
                let read = self.stream.read(&mut chunk).expect("read");
                assert_ne!(read, 0, "the bus closed without answering");
                self.held.extend_from_slice(&chunk[..read]);
            }
        }

        /// Nothing more arrives. The wait is short because the assertion is
        /// that nothing comes, and a long one would only make the suite slow
        /// at proving it.
        /// The next frame that ANSWERS a call, holding aside any signal that
        /// arrives ahead of it.
        ///
        /// A name changing hands is announced before the call that changed it
        /// is answered. Tests that care about the announcement read it with
        /// `frame`; this is for the ones that care about the answer, and what
        /// it steps over is kept rather than dropped so a later `frame` still
        /// sees it.
        fn answer(&mut self) -> Vec<u8> {
            let mut stepped: Vec<Vec<u8>> = Vec::new();
            let found = loop {
                let frame = self.frame();
                let Ok((message, _)) = message::decode(&frame, 0) else {
                    break frame;
                };
                if message.kind != message::MessageType::Signal {
                    break frame;
                }
                stepped.push(frame);
            };
            // Put back AFTER the loop, never during it: `frame` drains this
            // list, so a frame deferred inside the loop would be handed
            // straight back and deferred again, for ever.
            //
            // Stepped-over frames first, because `frame` drains from the
            // front: anything still deferred arrived later than everything
            // this call passed.
            stepped.append(&mut self.deferred);
            self.deferred = stepped;
            found
        }

        fn expect_silence(&mut self) {
            assert!(
                self.deferred.is_empty(),
                "a frame this test stepped over is still waiting"
            );
            assert!(self.held.is_empty(), "a frame was already waiting");
            self.stream
                .set_read_timeout(Some(std::time::Duration::from_millis(200)))
                .expect("read timeout");
            let mut chunk = [0u8; 64];
            match self.stream.read(&mut chunk) {
                Ok(0) => {}
                Ok(read) => panic!("{read} unexpected bytes: {:?}", &chunk[..read]),
                Err(error) => assert!(
                    matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ),
                    "read failed for the wrong reason: {error}"
                ),
            }
            // Put it back. The short wait belongs to this assertion and to
            // nothing after it: a test that proves silence and then waits for
            // a frame was waiting 200ms for it, which under load is a
            // "read: timed out" in place of whatever the test meant to say.
            self.stream
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .expect("read timeout");
        }

        /// The connection is gone: the far end has hung up.
        fn expect_disconnect(&mut self) {
            self.stream
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .expect("read timeout");
            let mut chunk = [0u8; 256];
            loop {
                match self.stream.read(&mut chunk) {
                    Ok(0) => return,
                    // Bytes already in flight when the bus decided are not a
                    // failure — the disconnect is what is being asserted.
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return,
                    Err(error) => panic!("read failed: {error}"),
                }
            }
        }
    }

    /// A method call addressed to the broker itself.
    fn bus_call(member: &str, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            member,
        )
        .destination(BUS_NAME)
        .serial(serial)
        .encode()
        .expect("encode a bus call")
    }

    fn match_call(member: &str, rule: &str, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            member,
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("s", |writer| writer.string(rule))
        .expect("match-rule body")
        .encode()
        .expect("encode a match-rule call")
    }

    fn broadcast_signal(serial: u32, text: &str) -> Vec<u8> {
        message::Builder::signal(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            "org.example.Thing",
            "Changed",
        )
        .serial(serial)
        .body("s", |writer| writer.string(text))
        .expect("broadcast body")
        .encode()
        .expect("encode a broadcast")
    }

    /// A method call addressed to another peer, carrying a string so the test
    /// can tell a forwarded body from a rebuilt one.
    fn peer_call(destination: &str, serial: u32, text: &str) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Do",
        )
        .destination(destination)
        .serial(serial)
        .body("s", |writer| writer.string(text))
        .expect("body")
        .encode()
        .expect("encode a peer call")
    }

    fn descriptor_call(destination: &str, serial: u32) -> Vec<u8> {
        descriptor_call_flagged(destination, serial, 0)
    }

    fn descriptor_call_flagged(destination: &str, serial: u32, flags: u8) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Take",
        )
        .destination(destination)
        .serial(serial)
        .flags(flags)
        .unix_fds(1)
        .body("h", |writer| {
            writer.unix_fd(0);
            Ok(())
        })
        .expect("descriptor body")
        .encode()
        .expect("encode a descriptor call")
    }

    /// A key share nothing else draws on, for a test outbox.
    fn fresh_share() -> DescriptorCounter {
        let storage = allocation::Budget::new(usize::MAX).unwrap();
        DescriptorCounter::new(&storage, std::sync::atomic::AtomicUsize::new(0)).unwrap()
    }

    fn descriptor_signal(serial: u32) -> Vec<u8> {
        message::Builder::signal(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            "org.example.Thing",
            "Changed",
        )
        .serial(serial)
        .unix_fds(1)
        .body("h", |writer| {
            writer.unix_fd(0);
            Ok(())
        })
        .expect("descriptor body")
        .encode()
        .expect("encode a descriptor signal")
    }

    fn descriptor_return(destination: &str, answers: u32, serial: u32) -> Vec<u8> {
        message::Builder::method_return(crate::wire::Endian::Little, answers)
            .destination(destination)
            .serial(serial)
            .unix_fds(1)
            .body("h", |writer| {
                writer.unix_fd(0);
                Ok(())
            })
            .expect("descriptor body")
            .encode()
            .expect("encode a descriptor return")
    }

    /// A method call whose sender is not listening for the answer.
    fn unanswerable_call(destination: &str, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Do",
        )
        .destination(destination)
        .serial(serial)
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .encode()
        .expect("encode a call that wants no reply")
    }

    /// A signal aimed at one connection rather than broadcast.
    fn directed_signal(destination: &str, serial: u32) -> Vec<u8> {
        message::Builder::signal(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            "org.example.Thing",
            "Happened",
        )
        .destination(destination)
        .serial(serial)
        .encode()
        .expect("encode a directed signal")
    }

    /// A method return addressed to `destination`, answering `answers`.
    fn reply_to(destination: &str, answers: u32, serial: u32) -> Vec<u8> {
        message::Builder::method_return(crate::wire::Endian::Little, answers)
            .destination(destination)
            .serial(serial)
            .encode()
            .expect("encode a reply")
    }

    /// Read the `NameAcquired` a connection is sent for its own unique name.
    ///
    /// `Peer::arrive` accounts for it; the tests that lay out their own
    /// opening bytes have to as well. Asserted rather than discarded, so each
    /// of them keeps checking that the announcement is where this says it is.
    fn takes_its_name(peer: &mut Peer) -> String {
        let frame = peer.frame();
        let (gained, _) = message::decode(&frame, 0).expect("decode the arrival announcement");
        assert_eq!(
            (gained.kind, gained.fields.sender, gained.fields.member),
            (
                message::MessageType::Signal,
                Some(BUS_NAME),
                Some("NameAcquired")
            ),
            "a peer was not told the name it had just been given"
        );
        gained
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    /// A peer that has connected, authenticated and said `Hello`, ready to
    /// register.
    ///
    /// `serving()` and not a confined fixture: `td.Jail1` answers only a
    /// caller this broker has placed OUTSIDE a jail, so a confined peer would
    /// be refused at the gate and never reach the argument grading these
    /// tests are about.
    fn registering_peer() -> (Peer, mpsc::Receiver<Outcome>) {
        let (peer, hear, _instances) = registering_peer_watching();
        (peer, hear)
    }

    /// The same, handing back the registry it registers into.
    fn registering_peer_watching() -> (Peer, mpsc::Receiver<Outcome>, Arc<Instances>) {
        let (mut client, hear, instances) = serving_watching();
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        client.write_all(&opening).expect("write");
        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let _hello = peer.frame();
        let _gained = takes_its_name(&mut peer);
        (peer, hear, instances)
    }

    /// `RequestName(name, flags)`.
    fn request_name(name: &str, flags: u32, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "RequestName",
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("su", |writer| {
            writer.string(name)?;
            writer.uint32(flags);
            Ok(())
        })
        .expect("body")
        .encode()
        .expect("encode a RequestName")
    }

    /// `StartServiceByName(name, flags)`.
    fn start_service(name: &str, flags: u32, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "StartServiceByName",
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("su", |writer| {
            writer.string(name)?;
            writer.uint32(flags);
            Ok(())
        })
        .expect("body")
        .encode()
        .expect("encode StartServiceByName")
    }

    /// `ReleaseName(name)`.
    fn release_name(name: &str, serial: u32) -> Vec<u8> {
        name_query("ReleaseName", name, serial)
    }

    /// The `u` a name method answered with, and the serial it answers.
    fn name_code(frame: &[u8]) -> (u32, Option<u32>) {
        let (reply, _) = message::decode(frame, 0).expect("decode a name reply");
        assert_eq!(
            reply.kind,
            message::MessageType::MethodReturn,
            "the broker refused rather than answering: {:?}",
            reply.fields.error_name
        );
        (
            reply
                .args()
                .first()
                .and_then(crate::wire::Value::as_u32)
                .unwrap_or(0),
            reply.fields.reply_serial,
        )
    }

    /// The name a `NameAcquired` or `NameLost` signal carries.
    fn announced(frame: &[u8]) -> (String, String) {
        let (signal, _) = message::decode(frame, 0).expect("decode an announcement");
        assert_eq!(signal.kind, message::MessageType::Signal);
        assert_eq!(signal.fields.sender, Some(BUS_NAME));
        (
            signal.fields.member.unwrap_or("").to_string(),
            signal
                .args()
                .first()
                .and_then(crate::wire::Value::as_str)
                .unwrap_or("")
                .to_string(),
        )
    }

    /// A directed message reaches the connection its DESTINATION names, and
    /// arrives with the broker's word about who sent it.
    #[test]
    fn a_message_reaches_the_peer_it_names() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        assert_ne!(name_one, name_two, "two connections shared a name");

        one.send(&peer_call(&name_two, 7, "over here"));
        let frame = two.frame();
        let (got, _) = message::decode(&frame, 0).expect("decode what arrived");
        assert_eq!(got.kind, message::MessageType::MethodCall);
        assert_eq!(got.fields.member, Some("Do"));
        assert_eq!(got.fields.path, Some("/org/example/Thing"));
        assert_eq!(got.fields.interface, Some("org.example.Thing"));
        assert_eq!(got.fields.destination, Some(name_two.as_str()));
        // The serial is the SENDER's, unchanged: it is what the sender will
        // match a reply against.
        assert_eq!(got.serial, 7);
        assert_eq!(
            got.fields.sender,
            Some(name_one.as_str()),
            "the broker did not stamp the sender"
        );
        assert_eq!(
            got.args().first().and_then(crate::wire::Value::as_str),
            Some("over here"),
            "the body did not survive the relay"
        );
        // The sender is told nothing: a delivered call is answered by the
        // peer that received it, not by the broker.
        one.expect_silence();
    }

    /// A client cannot forge who a message came from. applications/bus.md refuses a
    /// client-supplied SENDER outright rather than overwriting it, because a
    /// client that sets one is either broken or lying and neither should be
    /// quietly corrected.
    #[test]
    fn a_client_may_not_supply_its_own_sender() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        let forged = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Do",
        )
        .destination(&name_two)
        .sender(":1.99")
        .serial(7)
        .encode()
        .expect("encode");
        one.send(&forged);
        one.expect_disconnect();
        // And nothing reached the peer it was addressed to.
        two.expect_silence();
    }

    /// A call to a name nobody owns is REFUSED rather than dropped. A caller
    /// left waiting on a serial hangs; a caller told `NameHasNoOwner` fails.
    #[test]
    fn a_call_to_a_name_nobody_owns_is_refused() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        peer.send(&peer_call(":1.404", 5, "anyone there"));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        );
        assert_eq!(reply.fields.reply_serial, Some(5));
        assert_eq!(reply.fields.sender, Some(BUS_NAME));
    }

    /// Registration is two calls, and the second is what makes the instance
    /// resolvable. applications/bus.md splits it because the pid the record needs does not
    /// exist when the instance does.
    #[test]
    fn registration_takes_two_calls_over_the_bus() {
        let (mut client, _hear) = serving();
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        opening.extend_from_slice(&register_call("fixture", "fixture", 2));
        client.write_all(&opening).expect("write");

        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let _hello = peer.frame();
        let _gained = takes_its_name(&mut peer);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode Register's reply");
        assert_eq!(
            reply.kind,
            message::MessageType::MethodReturn,
            "Register was refused: {:?}",
            reply.fields.error_name
        );
        // The SENDER on this reply is a cross-crate contract, not decoration.
        // td-jail authenticates the broker's answers by it — a peer on a
        // shared session bus can otherwise forge a `Complete` success and free
        // an unregistered jail — and `answer()` is the path that produces both
        // of its replies. Deleting `.sender(BUS_NAME)` from it left this
        // crate's 214 tests and td-jail's 96 all green, and hung the real
        // client for a full deadline per launch, because a reply this client
        // does not recognise is SKIPPED rather than refused. That is the
        // "fails at boot and nowhere earlier" shape, so it is pinned here.
        assert_eq!(
            reply.fields.sender,
            Some(BUS_NAME),
            "a jail reply lost its SENDER, which is what td-jail authenticates \
             the broker by"
        );
        let token = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .expect("Register answers with a token")
            .to_string();

        // Phase two, with this process's own pid — and it is REFUSED, which
        // is the rule rather than a limitation of the harness. A registrant
        // may bind its own CHILD, and this connection's process is not its own
        // child. A test living in one process cannot stage a real stage 2
        // without spawning a binary it would then have to declare as an input,
        // so the successful path is pinned in `lineage`'s tests where `/proc`
        // is injected. What the wire has to show is that both calls travel,
        // that phase one's token comes back, and that the registry's refusal
        // reaches the caller as an error rather than being swallowed.
        let pid = std::process::id();
        let token_again = token.clone();
        peer.send(&jail_call("Complete", 3, "su", move |writer| {
            writer.string(&token_again)?;
            writer.uint32(pid);
            Ok(())
        }));
        let frame = peer.frame();
        assert_eq!(
            error_of(&frame).as_deref(),
            Some("td.Jail1.Error.Refused"),
            "a pid the registrant did not spawn was bound to its instance"
        );

        // And the token survives that refusal. A registration burned by a
        // failed attempt would be a way for one bad argument — or one hostile
        // guess — to kill a launch that is still in progress.
        peer.send(&jail_call("Complete", 4, "su", move |writer| {
            writer.string(&token)?;
            writer.uint32(1);
            Ok(())
        }));
        let frame = peer.frame();
        assert_eq!(
            error_of(&frame).as_deref(),
            Some("td.Jail1.Error.Refused"),
            "the second attempt failed for the wrong reason"
        );
    }

    /// A SIGNAL named `Register` is not a call to `Register`.
    ///
    /// The specification reserves method dispatch for `METHOD_CALL`, and until
    /// these two arms moved above the no-reply guard that was enforced by
    /// accident: `wants_reply` is false for every other type, so nothing below
    /// the guard could run for a signal. A review found the gap by sending
    /// one, and it registered.
    #[test]
    fn a_signal_named_register_does_not_register() {
        let (mut client, _hear) = serving();
        let shout = message::Builder::signal(
            crate::wire::Endian::Little,
            JAIL_PATH,
            JAIL_INTERFACE,
            "Register",
        )
        .destination(BUS_NAME)
        .serial(2)
        .body("ssasas", |writer| {
            writer.string("shouted")?;
            writer.string("fixture")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |_| Ok(()))
        })
        .expect("encode")
        .encode()
        .expect("encode");

        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        opening.extend_from_slice(&shout);
        client.write_all(&opening).expect("write");

        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let _hello = peer.frame();
        let _gained = takes_its_name(&mut peer);

        // If the signal had registered, this would be refused as a duplicate.
        peer.send(&register_call("shouted", "fixture", 3));
        assert_eq!(
            error_of(&peer.frame()),
            None,
            "a signal registered the instance"
        );
    }

    /// `NO_REPLY_EXPECTED` withdraws the REPLY, not the work.
    ///
    /// A draft returned from `bus_method`'s no-reply guard before reaching the
    /// two `td.Jail1` arms, on the strength of a comment saying no bus method
    /// changed state — true when it was written and false once these landed.
    /// A `Complete` dropped that way is the dangerous one: stage 2 is already
    /// running, and an application with no registration on record resolves
    /// `Unconfined`.
    #[test]
    fn a_registration_that_wants_no_reply_still_registers() {
        let (mut client, _hear) = serving();
        let quiet = message::Builder::method_call(
            crate::wire::Endian::Little,
            JAIL_PATH,
            Some(JAIL_INTERFACE),
            "Register",
        )
        .destination(BUS_NAME)
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(2)
        .body("ssasas", |writer| {
            writer.string("quiet")?;
            writer.string("fixture")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |_| Ok(()))
        })
        .expect("encode")
        .encode()
        .expect("encode");

        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        opening.extend_from_slice(&quiet);
        client.write_all(&opening).expect("write");

        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let _hello = peer.frame();
        let _gained = takes_its_name(&mut peer);

        // Nothing comes back for the quiet call, so the only way to see it is
        // its effect: the instance name is taken, and a second registration
        // under the same name is refused.
        peer.send(&register_call("quiet", "fixture", 3));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.reply_serial,
            Some(3),
            "the quiet Register was answered after all"
        );
        assert_eq!(
            error_of(&frame).as_deref(),
            Some("td.Jail1.Error.Refused"),
            "the quiet Register did not register"
        );

        // And the same for `Complete`, which is the one that matters: a
        // dropped completion leaves a running stage 2 with no record. Sent
        // quietly with a token that was never issued, the refusal it would
        // have produced is suppressed and the connection carries on — so what
        // this leg shows is that the message was consumed rather than
        // disconnecting the peer, and the arm above it that the registry
        // reached at all.
        let quiet_complete = message::Builder::method_call(
            crate::wire::Endian::Little,
            JAIL_PATH,
            Some(JAIL_INTERFACE),
            "Complete",
        )
        .destination(BUS_NAME)
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(4)
        .body("su", |writer| {
            writer.string("not-a-token")?;
            writer.uint32(1);
            Ok(())
        })
        .expect("encode")
        .encode()
        .expect("encode");
        peer.send(&quiet_complete);
        peer.send(&bus_call("GetId", 5));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.reply_serial,
            Some(5),
            "the quiet Complete was answered"
        );
    }

    /// A helper that exists to be somebody's child.
    ///
    /// It blocks until its stdin closes, so the test that spawned it decides
    /// when it ends, and it does nothing at all unless that test spawned it.
    #[test]
    fn a_child_that_waits_for_its_parent() {
        if std::env::var_os("TD_BUSD_TEST_CHILD").is_none() {
            return;
        }
        let mut ignored = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut ignored);
    }

    fn waiting_child() -> std::io::Result<std::process::Child> {
        std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "transport::tests::a_child_that_waits_for_its_parent",
                "--nocapture",
            ])
            .env("TD_BUSD_TEST_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    }

    /// Phase two, completed for real, over the wire.
    ///
    /// The registry's rule is that a registrant may bind its own CHILD, so a
    /// test in one process needs an actual child to reach the successful path
    /// at all. A draft asserted only the refusal and claimed a real child
    /// would mean declaring a binary as a build input; a review pointed out
    /// that `current_exe()` is this test binary, already a build output, and
    /// that td-jail's own suite re-enters it exactly this way. Without this,
    /// a broker that refused every completion would pass the wire suite.
    #[test]
    fn a_registration_completes_over_the_bus_for_a_real_child() {
        let Ok(mut child) = waiting_child() else {
            return;
        };
        let held = child.stdin.take();

        let (mut client, _hear) = serving();
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        opening.extend_from_slice(&register_call("real", "fixture", 2));
        client.write_all(&opening).expect("write");
        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let _hello = peer.frame();
        let _gained = takes_its_name(&mut peer);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode Register's reply");
        let token = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .map(str::to_string);

        let outcome = token.map(|token| {
            let pid = child.id();
            peer.send(&jail_call("Complete", 3, "su", move |writer| {
                writer.string(&token)?;
                writer.uint32(pid);
                Ok(())
            }));
            error_of(&peer.frame())
        });

        // Release the child before asserting, so a failure does not leave it
        // running.
        drop(held);
        let _ = child.wait();

        assert_eq!(
            outcome,
            Some(None),
            "completing with the registrant's own child was refused"
        );
    }

    /// Every argument is checked at the wire rather than in the registry.
    #[test]
    fn registration_refuses_arguments_that_are_not_what_they_claim() {
        let (mut peer, _hear) = registering_peer();

        // A name that is a `.` run and nothing else, which the grammar's
        // comment claims to exclude and a draft did not: `/` was refused and
        // `..` — the one the comment names — was not.
        for path_shaped in ["..", ".", "a..b"] {
            peer.send(&register_call(path_shaped, "fixture", 2));
            assert_eq!(
                error_of(&peer.frame()).as_deref(),
                Some("org.freedesktop.DBus.Error.InvalidArgs"),
                "instance name {path_shaped:?} was accepted"
            );
        }

        // An instance name that could be read as a path.
        peer.send(&register_call("../elsewhere", "fixture", 2));
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "a path-shaped instance name was accepted"
        );

        // An application id that could never be a bus name, which is what applications/bus.md
        // reports it as.
        peer.send(&register_call("fixture", "not a name", 3));
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "an unnameable application id was accepted"
        );

        // A predeclared service that is not a bus name either.
        peer.send(&jail_call("Register", 4, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |array| array.string("nope"))?;
            writer.array("s", |_| Ok(()))
        }));
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "an unnameable service was accepted"
        );

        // A predeclared service that IS a bus name and still cannot be one:
        // `:1.7` is a unique name, which the broker hands out and nobody may
        // claim. A draft graded services with `valid_bus_name`, which accepts
        // it.
        peer.send(&jail_call("Register", 5, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |array| array.string(":1.7"))?;
            writer.array("s", |_| Ok(()))
        }));
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "a unique name was accepted as a predeclared service"
        );

        // A token nobody issued.
        peer.send(&jail_call("Complete", 6, "su", |writer| {
            writer.string("not-a-token")?;
            writer.uint32(std::process::id());
            Ok(())
        }));
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("td.Jail1.Error.Refused"),
            "an unissued token completed a registration"
        );
    }

    /// The app id is a td identity, not a bus name.
    ///
    /// A draft graded it with `valid_bus_name`, which a review showed is wrong
    /// in both directions: applications/bus.md's identity section defines a td application's
    /// identity as a short FLAT name — `firefox`, `darktable` — with reverse
    /// DNS reserved as an alias for wires td does not own. A bus name requires
    /// an interior `.`, so every real td identity would have been refused, and
    /// `:1.7` would have been accepted although it is a unique connection name
    /// the broker hands out and nobody can be.
    #[test]
    fn the_application_id_is_a_flat_td_name() {
        let (mut peer, _hear) = registering_peer();

        let mut serial = 2;
        for (which, good) in ["fixture", "firefox", "td-jail-fixture", "org.td.Alias"]
            .into_iter()
            .enumerate()
        {
            // A fresh instance name each time, or the second one is refused
            // for the name rather than graded on its id.
            peer.send(&register_call(&format!("i{which}"), good, serial));
            assert_eq!(
                error_of(&peer.frame()),
                None,
                "application id {good:?} was refused"
            );
            serial += 1;
        }

        for bad in [
            ":1.7",          // the broker's to hand out
            "org.td..alias", // a `.` run
            "-leading",      // an id that reads as a flag
            ".",
            "",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", // 33 bytes
        ] {
            peer.send(&register_call("rejected", bad, serial));
            assert_eq!(
                error_of(&peer.frame()).as_deref(),
                Some("org.freedesktop.DBus.Error.InvalidArgs"),
                "application id {bad:?} was accepted"
            );
            serial += 1;
        }
    }

    /// `td.Jail1` answers at td's own object and nowhere else.
    ///
    /// The same rule applications/bus.md states for the broker's own interface, applied to
    /// td's: a `Register` addressed to `/org/freedesktop/DBus` is not this
    /// method, and answering it there would put private surface on the
    /// specification's object.
    #[test]
    fn jail_registration_is_not_answered_on_the_bus_object() {
        let (mut client, _hear) = serving();
        let misplaced = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(JAIL_INTERFACE),
            "Register",
        )
        .destination(BUS_NAME)
        .serial(2)
        .body("ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |_| Ok(()))
        })
        .expect("body")
        .encode()
        .expect("encode");
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        opening.extend_from_slice(&misplaced);
        client.write_all(&opening).expect("write");
        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let _hello = peer.frame();
        let _gained = takes_its_name(&mut peer);
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("org.freedesktop.DBus.Error.UnknownMethod"),
            "td.Jail1 answered on the specification's own object"
        );
    }

    /// A confined peer's credentials carry `td.AppId`; an unconfined one's do
    /// not.
    ///
    /// The absence is as load-bearing as the presence: the key means "the
    /// broker established that this connection is this application", and an
    /// empty or sentinel value would invite a reader to treat a failure to
    /// establish that as an answer.
    #[test]
    fn a_confined_peers_credentials_carry_its_app_id() {
        // The `Jailed` half of this rests on the accept path identifying the
        // peer, which needs the option.
        if !pidfd_available() {
            return;
        }
        for (harness, expected) in [(serving_as("fixture"), Some("fixture")), (serving(), None)] {
            let (mut client, _hear) = harness;
            let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
            opening.extend_from_slice(&bus_call("Hello", 1));
            client.write_all(&opening).expect("write");
            let mut peer = Peer {
                stream: client,
                held: Vec::new(),
                lines: 1,
                deferred: Vec::new(),
            };
            let frame = peer.frame();
            let (hello, _) = message::decode(&frame, 0).expect("decode Hello");
            let me = hello
                .args()
                .first()
                .and_then(crate::wire::Value::as_str)
                .expect("a unique name")
                .to_string();
            assert_eq!(takes_its_name(&mut peer), me);

            peer.send(&name_query("GetConnectionCredentials", &me, 2));
            let frame = peer.frame();
            let (reply, _) = message::decode(&frame, 0).expect("decode credentials");
            let parsed = probe_credentials_reply(&frame, 2, &me)
                .expect("the production probe parses the broker's reply")
                .expect("the connection remains live");
            assert_eq!(parsed.uid, this_uid());
            // A confined caller is told no host pid, its own included; see
            // `a_confined_caller_is_told_no_host_pid`.
            let pid_told = if expected.is_some() {
                None
            } else {
                Some(std::process::id())
            };
            assert_eq!(parsed.pid, pid_told, "as {expected:?}");
            assert_eq!(parsed.app_id, expected);
            let entries = reply
                .args()
                .first()
                .and_then(crate::wire::Value::as_seq)
                .expect("a dictionary came back")
                .values(16)
                .expect("read the dictionary");
            let mut app_id = None;
            for entry in &entries {
                let pair = entry
                    .as_seq()
                    .expect("a dict entry")
                    .values(2)
                    .expect("read the entry");
                if pair.first().and_then(crate::wire::Value::as_str) != Some("td.AppId") {
                    continue;
                }
                app_id = pair
                    .get(1)
                    .and_then(crate::wire::Value::as_seq)
                    .and_then(|variant| variant.values(1).ok())
                    .and_then(|held| held.first().and_then(crate::wire::Value::as_str))
                    .map(str::to_string);
            }
            assert_eq!(app_id.as_deref(), expected, "td.AppId was {app_id:?}");
        }
    }

    /// A confined caller is told no host pid, about itself or the broker:
    /// the number is one in the broker's PID namespace, which the caller's
    /// own closes, and the only use it has there is `/proc` spelunking
    /// outside the jail. `GetConnectionUnixProcessID` says the pid is
    /// unknown, as it does for a pid the kernel could not report, and
    /// `GetConnectionCredentials` still carries the uid.
    #[test]
    fn a_confined_caller_is_told_no_host_pid() {
        if !pidfd_available() {
            return;
        }
        let (client, _hear) = serving_as("fixture");
        let (mut peer, me) = Peer::arrive(client);

        for (serial, about) in [(2, me.as_str()), (3, BUS_NAME)] {
            peer.send(&name_query("GetConnectionUnixProcessID", about, serial));
            assert_eq!(
                error_of(&peer.frame()).as_deref(),
                Some("org.freedesktop.DBus.Error.UnixProcessIdUnknown"),
                "asked about {about}"
            );
        }
        for (serial, about) in [(4, me.as_str()), (5, BUS_NAME)] {
            peer.send(&name_query("GetConnectionCredentials", about, serial));
            let frame = peer.frame();
            let parsed = probe_credentials_reply(&frame, serial, &me)
                .expect("the production probe parses the broker's reply")
                .expect("the connection remains live");
            assert_eq!(parsed.uid, this_uid(), "asked about {about}");
            assert_eq!(parsed.pid, None, "asked about {about}");
        }
    }

    /// The same call with NO_REPLY_EXPECTED gets no error either: a sender
    /// that is not waiting must not be sent a message it has no serial for.
    #[test]
    fn an_undeliverable_message_that_wants_no_reply_is_silently_dropped() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let quiet = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Do",
        )
        .destination(":1.404")
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(5)
        .encode()
        .expect("encode");
        peer.send(&quiet);
        peer.expect_silence();
    }

    #[test]
    fn a_pre_hello_refusal_survives_a_missing_name_buffer() {
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut sender =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let call = bus_call("ListNames", 1);
        sender.admission = Alloc::new(0);
        let Err(Ended::Refused(why)) = sender.dispatch(&call) else {
            panic!("lost the protocol refusal when the name did not fit");
        };
        assert_eq!(why.to_string(), "a message before Hello");
        assert!(sender.unique.is_none());
        drop(sender);

        let (_client, server) = UnixStream::pair().unwrap();
        let mut next =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        next.dispatch(&bus_call("Hello", 1)).unwrap();
        next.dispatch(&call).unwrap();
    }

    /// Anything before `Hello` ends the connection. A peer with no unique name
    /// has no SENDER to be stamped with, so routing it would mean delivering a
    /// message whose origin the recipient cannot check.
    #[test]
    fn nothing_may_be_sent_before_hello() {
        let (mut client, hear) = serving();
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("ListNames", 1));
        client.write_all(&opening).expect("write");
        match ended(&hear).ended {
            Ended::Refused(why) => assert!(why.to_string().contains("before Hello"), "{why}"),
            other => panic!("a call before Hello gave {other:?}"),
        }
    }

    /// A SECOND `Hello` ends it too. A peer that asks twice has lost track of
    /// its own identity, which is not a state to keep serving.
    #[test]
    fn a_second_hello_ends_the_connection() {
        let (client, hear) = serving();
        let (mut peer, _) = Peer::arrive(client);
        peer.send(&bus_call("Hello", 2));
        match ended(&hear).ended {
            Ended::Refused(why) => assert!(why.to_string().contains("Hello twice"), "{why}"),
            other => panic!("a second Hello gave {other:?}"),
        }
    }

    #[test]
    fn refused_freight_arguments_or_owner_allow_the_next_sender() {
        use std::sync::atomic::Ordering;

        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let (_other, server) = UnixStream::pair().unwrap();
        let recipient = bus.outbox_for(server, fresh_share());
        recipient.set_unix_fd(true);
        let callee = bus.join(&recipient, this_uid(), 9101).unwrap();
        let call = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Take",
        )
        .destination(&callee)
        .serial(7)
        .unix_fds(1)
        .body("huuuuuuu", |writer| {
            writer.unix_fd(0);
            for n in 1..8 {
                writer.uint32(n);
            }
            Ok(())
        })
        .unwrap()
        .encode()
        .unwrap();

        for (attempts, owners) in [(0, 1), (2, 1), (usize::MAX, 0), (usize::MAX, 1)] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let mut sender =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            begin_fd_handshake(&mut sender, &mut client);
            sender.dispatch(&bus_call("Hello", 1)).unwrap();
            let share = sender.freight_share.try_clone().unwrap();
            let (mut witness, attached) = UnixStream::pair().unwrap();
            witness.set_nonblocking(true).unwrap();
            assert_eq!(
                sys::send(&client, &call, &[attached.as_raw_fd()]).unwrap(),
                call.len()
            );
            drop(attached);
            // The bytes fit. Refuse the descriptor vector, argument
            // growth, then shared ownership after decoding the call.
            sender.owners = allocation::Budget::with_reservation_limit(usize::MAX, owners).unwrap();
            let storage = sender.owners.try_clone().unwrap();
            let baseline = storage.used();
            sender.inbox = Vec::with_capacity(call.len());
            sender.freight = Vec::new();
            sender.admission = Alloc::new(attempts);
            let result = loop {
                match sender.pump() {
                    Ok(true) if !sender.inbox.is_empty() => continue,
                    result => break result,
                }
            };
            if attempts != usize::MAX || owners == 0 {
                assert_eq!(recipient.frames_pending(), 0, "{result:?}");
                assert!(matches!(result, Err(Ended::NoInboxMemory)), "{result:?}");
                // A refused owner already consumed and closed the freight.
                let held = usize::from(attempts == 2);
                assert_eq!(sender.freight.len(), held);
                assert_eq!(share.load(Ordering::Acquire), held);
                assert_eq!(quota.queued_fds.load(Ordering::Acquire), held);
                assert_eq!(bus.pending_replies(), 0);
            } else {
                assert!(result.unwrap());
                assert_eq!(recipient.frames_pending(), 1);
                let frame = recipient.take().unwrap();
                assert!(storage.used() > baseline);
                let (forwarded, _) = message::decode(&frame.bytes, 1).unwrap();
                assert_eq!(forwarded.fields.sender, sender.unique.as_deref());
                assert_eq!(forwarded.args().len(), 8);
                let mut numbers = [0; sys::MAX_FDS];
                let raw = frame.descriptors.as_ref().unwrap().raw(&mut numbers);
                assert_eq!(raw.len(), 1);
                let size = frame.bytes.len();
                drop(frame);
                recipient.finished(size, 1);
            }
            assert_eq!(storage.used(), baseline);
            drop(sender);
            assert_eq!(quota.queued_fds.load(Ordering::Acquire), 0);
            assert_eq!(share.load(Ordering::Acquire), 0);
            assert_eq!(witness.read(&mut [0]).unwrap(), 0);
        }
        recipient.close();
    }

    #[test]
    fn exhausted_receive_storage_keeps_errno_and_the_next_connection_works() {
        use crate::allocation::Reservations;

        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let mut first = Connection::accept(server, guid, &quota, &bus, &instances).unwrap();
        first.admission = Alloc::new(1);
        client.write_all(&[0]).unwrap();
        assert!(first.pump().unwrap());
        assert!(first.admission.admit_allocation().is_err());
        match first.pump() {
            Err(Ended::Failed(Diagnostic::Io(_, error))) => {
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                assert!(error.raw_os_error().is_some(), "{error:?}");
            }
            other => panic!("unexpected receive result {other:?}"),
        }
        drop(first);
        assert!(bus.names().is_empty());

        let (mut client, server) = UnixStream::pair().unwrap();
        let mut next = Connection::accept(server, guid, &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut next, &mut client);
        next.dispatch(&bus_call("Hello", 1)).unwrap();
        assert_eq!(next.unique.as_deref(), Some(":1.1"));
    }

    #[test]
    fn a_broken_writer_preserves_errno_and_the_next_frame_arrives() {
        let (peer, writer) = UnixStream::pair().unwrap();
        drop(peer);
        let error = sys::send(&writer, b"frame", &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.raw_os_error().is_some(), "{error:?}");
        let failure = write_frame(&writer, b"frame", &[]).unwrap_err();
        assert!(
            matches!(&failure, WriteError::Io(io) if io.raw_os_error() == error.raw_os_error())
        );
        assert_eq!(failure.to_string(), "peer closed while being written to");

        let (mut peer, writer) = UnixStream::pair().unwrap();
        write_frame(&writer, b"frame", &[]).unwrap();
        let mut bytes = [0; 5];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"frame");
    }

    #[test]
    fn malformed_frames_keep_the_exact_refusal_without_receive_storage() {
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut sender =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        sender.admission = Alloc::new(0);
        sender.inbox = vec![0; message::HEADER_LEN];
        assert!(matches!(
            sender.advance_messages(),
            Err(Ended::Refused(Diagnostic::Codec(
                "frame",
                message::MessageError::BadEndianness(0)
            )))
        ));
        let hello = bus_call("Hello", 1);
        assert!(matches!(
            sender.dispatch(&hello[..message::HEADER_LEN]),
            Err(Ended::Refused(Diagnostic::Codec(
                "message",
                message::MessageError::Truncated
            )))
        ));
    }

    #[test]
    fn refused_reply_buffers_leave_the_directory_usable() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_peer, server) = UnixStream::pair().unwrap();
        let owner = bus.outbox_for(server, fresh_share());
        let unique = bus.join(&owner, this_uid(), 9100).unwrap();
        let name = "org.example.Reserved";
        bus.request_name(&unique, name, 0).unwrap();
        let list = bus_call("ListNames", 2);

        for permits in [2, 3, 4] {
            let (_client, server) = UnixStream::pair().unwrap();
            let mut caller =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            caller.unique = Some(bus.join(&caller.outbox, this_uid(), 9101).unwrap());
            // Two reservations for the snapshot, then its body and frame.
            caller.admission = Alloc::new(permits);
            let result = caller.dispatch(&list);
            if permits < 4 {
                assert!(matches!(result, Err(Ended::NoMemory)), "{result:?}");
                assert_eq!(caller.outbox.frames_pending(), 0);
            } else {
                result.unwrap();
                assert_eq!(caller.outbox.frames_pending(), 1);
                let frame = caller.outbox.take().unwrap();
                let (reply, _) = message::decode(&frame.bytes, 0).unwrap();
                let items = reply
                    .args()
                    .first()
                    .unwrap()
                    .as_seq()
                    .unwrap()
                    .values(4)
                    .unwrap();
                assert!(items.iter().any(|item| item.as_str() == Some(name)));
                caller.outbox.finished(frame.bytes.len(), 0);
            }
            assert!(bus.holds(&unique, name));
        }
        owner.close();
    }

    #[test]
    fn refused_reply_buffers_do_not_publish_a_name() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let name = "org.example.Refusal";
        let unique = bus.join(&caller.outbox, this_uid(), 9100).unwrap();
        caller.unique = Some(unique.clone());
        let bytes = request_name(name, 0, 2);
        let (request, _) = message::decode(&bytes, 0).unwrap();
        // The status code fits, but its enclosing frame does not.
        caller.admission = Alloc::new(1);
        let result = caller.bus_method(&request, true);
        assert!(!bus.holds(&unique, name));
        assert!(matches!(result, Err(Ended::NoMemory)), "{result:?}");
        assert_eq!(caller.outbox.frames_pending(), 0);

        caller.admission = Alloc::UNLIMITED;
        caller.bus_method(&request, true).unwrap();
        assert!(bus.holds(&unique, name));
    }

    #[test]
    fn refused_reply_buffers_do_not_queue_partial_errors() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        caller.unique = Some(bus.join(&caller.outbox, this_uid(), 9100).unwrap());
        let unknown = bus_call("NotABusMethod", 2);
        caller.admission = Alloc::new(1);
        let result = caller.dispatch(&unknown);
        assert!(matches!(result, Err(Ended::NoMemory)), "{result:?}");
        assert_eq!(caller.outbox.frames_pending(), 0);
        caller.admission = Alloc::new(2);
        caller.dispatch(&unknown).unwrap();
        assert_eq!(caller.outbox.frames_pending(), 1);
        let frame = caller.outbox.take().unwrap();
        let (error, _) = message::decode(&frame.bytes, 0).unwrap();
        assert_eq!(error.kind, message::MessageType::Error);
        assert_eq!(error.fields.reply_serial, Some(2));
        caller.outbox.finished(frame.bytes.len(), 0);
    }

    #[test]
    fn refused_unsupported_descriptor_reply_wakes_only_the_waiting_caller() {
        for attempts in 0..=1 {
            let bus = Bus::new();
            let quota = Quota::new();
            let instances = Instances::new();
            let (_client, server) = UnixStream::pair().unwrap();
            let mut caller =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            let first = bus.join(&caller.outbox, this_uid(), 9100).unwrap();
            caller.unique = Some(first.clone());
            let (_client2, server) = UnixStream::pair().unwrap();
            let mut callee =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            let second = bus.join(&callee.outbox, this_uid(), 9101).unwrap();
            callee.unique = Some(second.clone());
            caller.dispatch(&peer_call(&second, 7, "question")).unwrap();
            assert_eq!(bus.pending_replies(), 1);
            caller.outbox.push(vec![42]).unwrap();
            let (charge, _) = quota.take_fds(&callee.key, 1).unwrap().into_halves();
            let descriptors = Descriptors::new(
                &callee.owners,
                vec![fs::File::open("/dev/null").unwrap().into()],
                charge,
            )
            .unwrap();
            let frame = descriptor_return(&first, 7, 8);
            let (reply, _) = message::decode(&frame, 1).unwrap();
            callee.admission = Alloc::new(attempts);
            callee
                .route(&reply, &first, false, Some(descriptors))
                .unwrap();
            assert!(bus.route(&second).is_some());
            assert_eq!(bus.pending_replies(), 0);
            assert_eq!(caller.outbox.frames_pending(), 1);
            assert!(matches!(
                caller.outbox.push(vec![1]).unwrap_err().why,
                Overflow::Closed
            ));
            assert_eq!(caller.outbox.take().unwrap().bytes, [42]);
            caller.outbox.finished(1, 0);

            let (_client3, server) = UnixStream::pair().unwrap();
            let mut next =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            next.unique = Some(bus.join(&next.outbox, this_uid(), 9102).unwrap());
            next.dispatch(&bus_call("GetId", 9)).unwrap();
            assert_eq!(next.outbox.frames_pending(), 1);
        }
    }

    #[test]
    fn refused_credential_answer_keeps_the_callers_id_for_a_retry() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut caller, &mut client);
        caller.identity = Identity::Jailed {
            app_id: "fixture".into(),
            instance: "window".into(),
            owned: Vec::new(),
        };
        let hello = bus_call("Hello", 1);
        caller
            .say_hello(&message::decode(&hello, 0).unwrap().0, true)
            .unwrap();
        let unique = caller.named().unwrap().to_string();
        while caller.outbox.frames_pending() != 0 {
            let frame = caller.outbox.take().unwrap();
            caller.outbox.finished(frame.bytes.len(), 0);
        }
        let bytes = name_query("GetConnectionCredentials", &unique, 2);
        let (request, _) = message::decode(&bytes, 0).unwrap();
        caller.admission = Alloc::new(0);
        assert!(matches!(
            caller.bus_method(&request, true),
            Err(Ended::NoQueryMemory)
        ));
        assert_eq!(caller.outbox.frames_pending(), 0);

        caller.admission = Alloc::UNLIMITED;
        caller.bus_method(&request, true).unwrap();
        assert_eq!(caller.outbox.frames_pending(), 1);
        let frame = caller.outbox.take().unwrap();
        let (reply, _) = message::decode(&frame.bytes, 0).unwrap();
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(2));
        let credentials = credentials_reply(&reply, 2, &unique).unwrap().unwrap();
        assert_eq!(credentials.app_id, Some("fixture"));
        caller.outbox.finished(frame.bytes.len(), 0);
    }

    #[test]
    fn refused_name_snapshot_preserves_the_directory_and_serves_a_retry() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut caller, &mut client);
        let hello = bus_call("Hello", 1);
        caller
            .say_hello(&message::decode(&hello, 0).unwrap().0, true)
            .unwrap();
        let unique = caller.named().unwrap().to_string();
        let name = "org.example.Snapshot";
        bus.request_name(&unique, name, 0).unwrap();
        let frames = caller.outbox.frames_pending();
        let request = bus_call("ListNames", 2);
        let (list, _) = message::decode(&request, 0).unwrap();

        for permitted in 0..2 {
            caller.admission = Alloc::new(permitted);
            assert!(matches!(
                caller.bus_method(&list, true),
                Err(Ended::NoQueryMemory)
            ));
            assert_eq!(caller.outbox.frames_pending(), frames);
            assert!(bus.holds(&unique, name));
        }

        caller.admission = Alloc::new(4);
        caller.bus_method(&list, true).unwrap();
        assert_eq!(caller.outbox.frames_pending(), frames + 1);
        caller.admission = Alloc::UNLIMITED;
    }

    /// The bus answers for itself: who is here, who owns a name, and what this
    /// bus is called. `busctl list` is these three and little else.
    #[test]
    fn the_bus_answers_for_its_own_names() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (_two, name_two) = Peer::arrive(second);

        one.send(&bus_call("ListNames", 2));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode ListNames");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        let listed: Vec<String> = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("an array came back")
            .values(64)
            .expect("read the array")
            .iter()
            .filter_map(crate::wire::Value::as_str)
            .map(str::to_string)
            .collect();
        assert!(listed.contains(&BUS_NAME.to_string()), "{listed:?}");
        assert!(listed.contains(&name_one), "{listed:?}");
        assert!(listed.contains(&name_two), "{listed:?}");

        // A name that is here.
        one.send(&name_query("GetNameOwner", &name_two, 3));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode GetNameOwner");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_str),
            Some(name_two.as_str())
        );

        // And one that is not.
        one.send(&name_query("GetNameOwner", ":1.404", 4));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        );

        // `GetId` answers with the GUID the handshake agreed, not a fresh one.
        one.send(&bus_call("GetId", 5));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode GetId");
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_str),
            Some(GUID),
            "GetId answered with a different GUID than the handshake"
        );
    }

    /// `StartServiceByName` is a compatibility QUERY, not activation. A
    /// visible name that is already owned earns the specified `2`; an absent
    /// one gets `ServiceUnknown`, and neither call changes the directory.
    #[test]
    fn start_service_only_reports_visible_live_names() {
        let (bus, mut clients) = bus_of(2);
        let holder = clients.pop().expect("two clients");
        let caller = clients.pop().expect("two clients");
        let (mut caller, _) = Peer::arrive(caller);
        let (mut holder, holder_name) = Peer::arrive(holder);

        holder.send(&request_name("org.example.Service", 0, 2));
        assert_eq!(name_code(&holder.answer()).0, 1);
        let _acquired = holder.frame();

        caller.send(&start_service("org.example.Service", 0, 2));
        assert_eq!(name_code(&caller.answer()), (2, Some(2)));
        assert!(bus.holds(&holder_name, "org.example.Service"));

        caller.send(&start_service("org.example.Absent", 0, 3));
        let frame = caller.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode ServiceUnknown");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.ServiceUnknown")
        );
        assert!(!bus.holds(&holder_name, "org.example.Absent"));
    }

    /// A hidden live service is indistinguishable from an absent one on the
    /// activation-compatibility path, just as it is for every name query.
    #[test]
    fn start_service_does_not_reveal_a_hidden_owner() {
        if !pidfd_available() {
            return;
        }
        let (_bus, free, jailed) = mixed_bus();
        let (mut holder, _) = Peer::arrive(free);
        let (mut app, _) = Peer::arrive(jailed);

        holder.send(&request_name("org.example.Hidden", 0, 2));
        assert_eq!(name_code(&holder.answer()).0, 1);
        let _acquired = holder.frame();

        app.send(&start_service("org.example.Hidden", 0, 2));
        let frame = app.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode hidden refusal");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.ServiceUnknown")
        );
    }

    /// The compatibility path is deliberately narrower than RequestName:
    /// only a well-known name and the currently specified zero flags are
    /// accepted, with exact signature checking.
    #[test]
    fn start_service_refuses_malformed_arguments() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        for (serial, call) in [
            (2, start_service(":1.2", 0, 2)),
            (3, start_service("org.example.Service", 1, 3)),
            (
                4,
                name_query("StartServiceByName", "org.example.Service", 4),
            ),
        ] {
            peer.send(&call);
            let frame = peer.answer();
            let (reply, _) = message::decode(&frame, 0).expect("decode InvalidArgs");
            assert_eq!(reply.kind, message::MessageType::Error);
            assert_eq!(reply.fields.reply_serial, Some(serial));
            assert_eq!(
                reply.fields.error_name,
                Some("org.freedesktop.DBus.Error.InvalidArgs")
            );
        }

        peer.send(&bus_call("GetId", 5));
        let frame = peer.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode GetId");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
    }

    /// The broker answers who is behind a name from the KERNEL, not from
    /// anything the caller said. td's confinement story rests on this: an
    /// application asking who called it is asking `SO_PEERCRED`, taken once at
    /// accept, and a peer cannot describe itself into a different answer.
    #[test]
    fn the_bus_reports_the_kernels_word_on_who_owns_a_name() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (_two, name_two) = Peer::arrive(second);

        one.send(&name_query("GetConnectionUnixUser", &name_two, 2));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the uid");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_u32),
            Some(this_uid())
        );

        // Both peers are this test process, so the pid is known exactly.
        one.send(&name_query("GetConnectionUnixProcessID", &name_two, 3));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the pid");
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_u32),
            Some(std::process::id())
        );

        // The dictionary form carries the same two numbers.
        one.send(&name_query("GetConnectionCredentials", &name_two, 4));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the credentials");
        assert_eq!(reply.fields.signature, Some("a{sv}"));
        let mut found = Vec::new();
        let entries = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("a dictionary came back")
            .values(16)
            .expect("read the dictionary");
        for entry in &entries {
            let pair = entry
                .as_seq()
                .expect("a dict entry")
                .values(2)
                .expect("read the entry");
            let key = pair.first().and_then(crate::wire::Value::as_str);
            let value = pair
                .get(1)
                .and_then(crate::wire::Value::as_seq)
                .and_then(|variant| variant.values(1).ok())
                .and_then(|held| held.first().and_then(crate::wire::Value::as_u32));
            if let (Some(key), Some(value)) = (key, value) {
                found.push((key.to_string(), value));
            }
        }
        assert!(
            found.contains(&("UnixUserID".to_string(), this_uid())),
            "{found:?}"
        );
        assert!(
            found.contains(&("ProcessID".to_string(), std::process::id())),
            "{found:?}"
        );

        // A name nobody owns has no credentials, and says so rather than
        // answering with a zero that reads like root and pid 0. All THREE
        // lookups: a draft covered only the first, and the red-check found
        // that the other two could each be made to answer zero with every
        // test still green.
        for (which, member) in [
            "GetConnectionUnixUser",
            "GetConnectionUnixProcessID",
            "GetConnectionCredentials",
        ]
        .into_iter()
        .enumerate()
        {
            let serial = 5u32.saturating_add(u32::try_from(which).unwrap_or(0));
            one.send(&name_query(member, ":1.404", serial));
            let frame = one.frame();
            let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
            assert_eq!(reply.kind, message::MessageType::Error, "{member} answered");
            assert_eq!(
                reply.fields.error_name,
                Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
                "{member} refused for the wrong reason"
            );
            assert_eq!(reply.fields.reply_serial, Some(serial));
        }
    }

    /// A message with no DESTINATION splits by type. A signal is a broadcast,
    /// and without a matching subscription it is accepted and goes nowhere —
    /// it has no reply to be missing. A method CALL is the
    /// opposite: its sender is waiting on a serial no route can currently
    /// answer, so it is told rather than left to time out.
    #[test]
    fn an_undirected_message_is_dropped_or_refused_by_type() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let broadcast = message::Builder::signal(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            "org.example.Thing",
            "Happened",
        )
        .serial(2)
        .encode()
        .expect("encode the signal");
        peer.send(&broadcast);
        peer.expect_silence();

        let undirected = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some("org.example.Thing"),
            "Do",
        )
        .serial(3)
        .encode()
        .expect("encode the call");
        peer.send(&undirected);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NotSupported")
        );
        assert_eq!(reply.fields.reply_serial, Some(3));
    }

    #[test]
    fn unwanted_match_errors_cost_no_diagnostic_and_the_connection_recovers() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut caller, &mut client);
        let hello = bus_call("Hello", 1);
        caller
            .say_hello(&message::decode(&hello, 0).unwrap().0, true)
            .unwrap();
        let frames = caller.outbox.frames_pending();

        for (method, add) in [("AddMatch", true), ("RemoveMatch", false)] {
            let bad = match_call(method, "missing-equals", 2);
            let (msg, _) = message::decode(&bad, 0).unwrap();
            caller.admission = Alloc::new(0);
            caller.change_match(&msg, add, false).unwrap();
            assert!(matches!(
                caller.change_match(&msg, add, true),
                Err(Ended::NoMatchMemory)
            ));
            assert_eq!(caller.outbox.frames_pending(), frames);
        }
        let request = match_call("AddMatch", "type='signal',member='Changed'", 3);
        let (msg, _) = message::decode(&request, 0).unwrap();
        caller.admission = Alloc::new(2);
        assert!(matches!(
            caller.change_match(&msg, true, false),
            Err(Ended::NoMatchMemory)
        ));
        assert_eq!(caller.outbox.frames_pending(), frames);
        caller.admission = Alloc::UNLIMITED;
        caller.change_match(&msg, true, true).unwrap();
        assert_eq!(caller.outbox.frames_pending(), frames + 1);
    }

    #[test]
    fn refused_subscriber_storage_preserves_rules_and_the_next_signal() {
        let quota = Quota::new();
        let instances = Instances::new();
        let bus = Bus::new();
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut sender =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut sender, &mut client);
        let hello = bus_call("Hello", 1);
        sender
            .say_hello(&message::decode(&hello, 0).unwrap().0, true)
            .unwrap();
        let source = "org.example.Emitter";
        for suffix in 1..crate::registry::MAX_NAMES_PER_CONNECTION {
            let alias = format!("org.example.Other{suffix}");
            bus.request_name(sender.named().unwrap(), &alias, 0)
                .unwrap();
        }
        bus.request_name(sender.named().unwrap(), source, 0)
            .unwrap();
        let rule = "type='signal',sender='org.example.Emitter'";
        let mut listeners = Vec::new();
        for pid in 5100..5106 {
            let (peer, server) = UnixStream::pair().unwrap();
            let recipient = bus.outbox_for(server, fresh_share());
            let unique = bus.join(&recipient, this_uid(), pid).unwrap();
            bus.add_match(
                &unique,
                rule.len(),
                crate::match_rule::Rule::parse(rule).unwrap(),
            )
            .unwrap();
            listeners.push((peer, recipient));
        }
        let bytes = broadcast_signal(2, "first");
        let (signal, _) = message::decode(&bytes, 0).unwrap();
        assert!(bus.holds(sender.named().unwrap(), source));
        // Both reservations are for recipients even at the name ceiling.
        let chosen = bus
            .subscribers(&Alloc::new(2), &signal, sender.named().unwrap(), None)
            .unwrap();
        assert_eq!(chosen.len(), listeners.len());
        drop(chosen);
        // The relay frame and two expansions of the recipient list must all
        // fit before the first delivery.
        for n in 0..3 {
            sender.admission = Alloc::new(n);
            sender.broadcast(&signal, None).unwrap();
            assert!(bus.holds(sender.named().unwrap(), source));
            assert!(listeners
                .iter()
                .all(|(_, recipient)| recipient.frames_pending() == 0));
        }
        // Each further reservation supplies another copy. The last
        // recipient always gets the original.
        for copies in 0..listeners.len() {
            let counts: Vec<_> = listeners.iter().map(|(_, r)| r.frames_pending()).collect();
            sender.admission = Alloc::new(3 + copies);
            sender.broadcast(&signal, None).unwrap();
            for (i, ((_, recipient), count)) in listeners.iter().zip(counts).enumerate() {
                let delivered = i < copies || i + 1 == listeners.len();
                assert_eq!(recipient.frames_pending(), count + usize::from(delivered));
            }
        }
        sender.admission = Alloc::UNLIMITED;
        sender.broadcast(&signal, None).unwrap();
        for (i, (_, recipient)) in listeners.iter().enumerate() {
            let prior = if i + 1 == listeners.len() {
                listeners.len()
            } else {
                listeners.len() - 1 - i
            };
            assert_eq!(recipient.frames_pending(), prior + 1);
        }
        for (_, recipient) in listeners {
            recipient.close();
        }
    }

    #[test]
    fn refused_match_storage_ends_only_the_requester() {
        let (bus, mut peers) = bus_of(3);
        let (mut refused, _) = Peer::arrive(peers.pop().unwrap());
        let (mut next, _) = Peer::arrive(peers.pop().unwrap());
        let (mut sender, _) = Peer::arrive(peers.pop().unwrap());
        let rule = "type='signal',member='Changed'";
        bus.allow_directory_growth(0);
        refused.send(&match_call("AddMatch", rule, 2));
        refused.expect_disconnect();

        bus.allow_directory_growth(8);
        next.send(&match_call("AddMatch", rule, 2));
        let answer = next.frame();
        assert_eq!(
            message::decode(&answer, 0).unwrap().0.fields.reply_serial,
            Some(2)
        );
        sender.send(&broadcast_signal(2, "after"));
        let signal = next.frame();
        assert_eq!(
            message::decode(&signal, 0).unwrap().0.fields.member,
            Some("Changed")
        );
    }

    #[test]
    fn match_rules_select_one_copy_and_remove_semantically() {
        let (_bus, mut clients) = bus_of(2);
        let sending = clients.pop().expect("two clients");
        let receiving = clients.pop().expect("two clients");
        let (mut sender, sender_name) = Peer::arrive(sending);
        let (mut recipient, _) = Peer::arrive(receiving);

        let exact = "type='signal',interface='org.example.Thing',member='Changed'";
        recipient.send(&match_call("AddMatch", exact, 2));
        let frame = recipient.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode AddMatch");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        // Two matching rules still mean one delivery to this connection.
        recipient.send(&match_call("AddMatch", "type='signal'", 3));
        let _ = recipient.answer();
        sender.send(&broadcast_signal(2, "first"));
        let frame = recipient.frame();
        let (signal, _) = message::decode(&frame, 0).expect("decode the broadcast");
        assert_eq!(signal.fields.sender, Some(sender_name.as_str()));
        assert_eq!(
            signal.args().first().and_then(crate::wire::Value::as_str),
            Some("first")
        );
        recipient.expect_silence();

        // Term order and quoting are not the identity of a rule.
        let reordered = " member = 'Changed' , type = 'signal' , interface = 'org.example.Thing' ";
        recipient.send(&match_call("RemoveMatch", reordered, 4));
        let frame = recipient.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode RemoveMatch");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        recipient.send(&match_call("RemoveMatch", "type=signal", 5));
        let _ = recipient.answer();
        sender.send(&broadcast_signal(3, "gone"));
        recipient.expect_silence();
    }

    #[test]
    fn match_rule_count_and_text_ceilings_answer_limits_exceeded() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let mut serial = 2u32;
        for _ in 0..crate::match_rule::MAX_RULES_PER_CONNECTION {
            peer.send(&match_call("AddMatch", "type='signal'", serial));
            let frame = peer.answer();
            let (reply, _) = message::decode(&frame, 0).expect("decode AddMatch");
            assert_eq!(reply.kind, message::MessageType::MethodReturn);
            serial = serial.saturating_add(1);
        }
        peer.send(&match_call("AddMatch", "type='signal'", serial));
        let frame = peer.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode count refusal");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );

        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);
        let half = "x".repeat(crate::match_rule::MAX_RULE_TEXT_PER_CONNECTION / 2);
        let large = format!("arg0='{half}'");
        peer.send(&match_call("AddMatch", &large, 2));
        let frame = peer.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode first large rule");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        peer.send(&match_call("AddMatch", &large, 3));
        let frame = peer.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode text refusal");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );
    }

    /// A visible sender may hold a second name the recipient cannot see. A
    /// `sender=` rule for that hidden alias must not become an ownership
    /// oracle merely because a visible alias lets the signal cross policy.
    #[test]
    fn a_sender_match_cannot_resolve_a_hidden_alias() {
        if !pidfd_available() {
            return;
        }
        let (_bus, free, jailed) = mixed_bus_granting(&["org.example.Visible"]);
        let (mut sender, sender_name) = Peer::arrive(free);
        let (mut recipient, _) = Peer::arrive(jailed);

        for (serial, name) in [(2, "org.example.Visible"), (3, "org.example.Hidden")] {
            sender.send(&request_name(name, 0, serial));
            assert_eq!(name_code(&sender.answer()).0, 1);
            let _ = sender.frame();
        }
        recipient.send(&match_call(
            "AddMatch",
            "type='signal',sender='org.example.Hidden'",
            2,
        ));
        let _ = recipient.answer();
        sender.send(&broadcast_signal(4, "hidden alias"));
        recipient.expect_silence();

        recipient.send(&match_call(
            "AddMatch",
            "type='signal',sender='org.example.Visible'",
            3,
        ));
        let _ = recipient.answer();
        sender.send(&broadcast_signal(5, "visible alias"));
        let frame = recipient.frame();
        let (signal, _) = message::decode(&frame, 0).expect("decode visible broadcast");
        assert_eq!(signal.fields.sender, Some(sender_name.as_str()));
    }

    #[test]
    fn refused_notice_storage_skips_only_the_missed_notifications() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut origin =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let name = "org.example.Notice";
        let rule = "type='signal',member='NameOwnerChanged',arg0='org.example.Notice'";
        let mut listeners = Vec::new();
        for n in 0..3 {
            let (peer, server) = UnixStream::pair().unwrap();
            let recipient = bus.outbox_for(server, fresh_share());
            let unique = bus.join(&recipient, this_uid(), 9100 + n).unwrap();
            bus.add_match(
                &unique,
                rule.len(),
                crate::match_rule::Rule::parse(rule).unwrap(),
            )
            .unwrap();
            for _ in 0..n {
                recipient.take_serial();
            }
            listeners.push((peer, recipient));
        }
        // Refuse the body, frame, arguments and subscriber storage in
        // turn. Even the last refusal must leave all serials untouched.
        for n in 0..=3 {
            origin.admission = Alloc::new(n);
            origin.announce_owner_change(name, "", ":1.7");
            assert!(listeners
                .iter()
                .all(|(_, outbox)| outbox.frames_pending() == 0));
        }

        // Admit argument storage, recipients and just the first copy.
        // The final recipient can take the original signal.
        origin.admission = Alloc::new(5);
        origin.announce_owner_change(name, ":1.7", ":1.8");
        for (index, (_, outbox)) in listeners.iter().enumerate() {
            if index == 1 {
                assert_eq!(outbox.frames_pending(), 0);
                continue;
            }
            assert_eq!(outbox.frames_pending(), 1);
            let frame = outbox.take().unwrap();
            let (signal, _) = message::decode(&frame.bytes, 0).unwrap();
            assert_eq!(signal.serial, index as u32 + 1);
            assert_eq!(signal.fields.sender, Some(BUS_NAME));
            assert_eq!(signal.args().last().unwrap().as_str(), Some(":1.8"));
            outbox.finished(frame.bytes.len(), 0);
        }
        origin.admission = Alloc::UNLIMITED;
        origin.announce_owner_change(name, ":1.8", "");
        for (_, outbox) in listeners {
            assert_eq!(outbox.frames_pending(), 1);
            outbox.close();
        }
    }

    #[test]
    fn refused_notice_storage_does_not_undo_a_handover() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut owner =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let first = bus.join(&owner.outbox, this_uid(), 9100).unwrap();
        owner.unique = Some(first.clone());
        let (_other, server) = UnixStream::pair().unwrap();
        let next = bus.outbox_for(server, fresh_share());
        let second = bus.join(&next, this_uid(), 9101).unwrap();
        let name = "org.example.HandedOver";
        bus.request_name(&first, name, 0).unwrap();
        bus.request_name(&second, name, 0).unwrap();
        owner.admission = Alloc::new(1);
        drop(owner);
        assert!(bus.holds(&second, name));
        assert_eq!(next.frames_pending(), 0);
        next.push(vec![1]).unwrap();
        next.close();
    }

    #[test]
    fn refused_notice_storage_wakes_only_the_waiting_caller() {
        for reply_with_fd in [false, true] {
            let bus = Bus::new();
            let quota = Quota::new();
            let instances = Instances::new();
            let (_client, server) = UnixStream::pair().unwrap();
            let mut caller =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            let first = bus.join(&caller.outbox, this_uid(), 9100).unwrap();
            caller.unique = Some(first.clone());
            let (_client2, server) = UnixStream::pair().unwrap();
            let mut callee =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            let second = bus.join(&callee.outbox, this_uid(), 9101).unwrap();
            callee.unique = Some(second.clone());
            caller.dispatch(&peer_call(&second, 7, "question")).unwrap();
            assert_eq!(bus.pending_replies(), 1);
            caller.outbox.push(vec![42]).unwrap();
            if reply_with_fd {
                let (charge, _) = quota.take_fds(&callee.key, 1).unwrap().into_halves();
                let descriptors = Descriptors::new(
                    &allocation::Budget::new(usize::MAX).unwrap(),
                    vec![fs::File::open("/dev/null").unwrap().into()],
                    charge,
                )
                .unwrap();
                let frame = descriptor_return(&first, 7, 8);
                let (reply, _) = message::decode(&frame, 1).unwrap();
                callee.admission = Alloc::new(1);
                callee
                    .route(&reply, &first, false, Some(descriptors))
                    .unwrap();
                assert!(bus.route(&second).is_some());
            } else {
                // Three reservations for the unique-name announcement,
                // then only the body of the NoReply error.
                callee.admission = Alloc::new(4);
                drop(callee);
            }
            assert_eq!(bus.pending_replies(), 0);
            assert_eq!(caller.outbox.frames_pending(), 1);
            assert!(matches!(
                caller.outbox.push(vec![1]).unwrap_err().why,
                Overflow::Closed
            ));
            assert_eq!(caller.outbox.take().unwrap().bytes, [42]);
            caller.outbox.finished(1, 0);

            let (_client3, server) = UnixStream::pair().unwrap();
            let mut next =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            next.unique = Some(bus.join(&next.outbox, this_uid(), 9102).unwrap());
            next.dispatch(&bus_call("GetId", 9)).unwrap();
            assert_eq!(next.outbox.frames_pending(), 1);
        }
    }

    #[test]
    fn name_owner_changed_is_subscribed_and_filtered_per_recipient() {
        let rule = "type='signal',sender='org.freedesktop.DBus',\
                    interface='org.freedesktop.DBus',member='NameOwnerChanged'";

        let (_bus, mut clients) = bus_of(2);
        let newcomer = clients.pop().expect("two clients");
        let waiting = clients.pop().expect("two clients");
        let (mut visible, _) = Peer::arrive(waiting);
        visible.send(&match_call("AddMatch", rule, 2));
        let _ = visible.answer();
        let (_newcomer, new_name) = Peer::arrive(newcomer);
        let frame = visible.frame();
        let (changed, _) = message::decode(&frame, 0).expect("decode NameOwnerChanged");
        assert_eq!(changed.fields.member, Some("NameOwnerChanged"));
        assert_eq!(
            changed.args().first().and_then(crate::wire::Value::as_str),
            Some(new_name.as_str())
        );

        if !pidfd_available() {
            return;
        }
        let (_bus, mut clients) = confined_bus_of(2);
        let hidden_newcomer = clients.pop().expect("two confined clients");
        let waiting = clients.pop().expect("two confined clients");
        let (mut confined, _) = Peer::arrive(waiting);
        confined.send(&match_call("AddMatch", rule, 2));
        let _ = confined.answer();
        let (_newcomer, _) = Peer::arrive(hidden_newcomer);
        confined.expect_silence();
    }

    /// A bus method this version does not have is `UnknownMethod`, not
    /// silence. This exercises the fallback on the broker's own interface and
    /// object rather than a wrong-path or wrong-interface refusal.
    #[test]
    fn an_absent_bus_method_is_an_error_rather_than_silence() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        peer.send(&bus_call("GetMachineId", 2));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.UnknownMethod")
        );
        assert_eq!(reply.fields.reply_serial, Some(2));
    }

    /// Both ends must negotiate descriptor passing. A sender's agreement does
    /// not let it install descriptors in a recipient that never agreed.
    #[test]
    fn a_descriptor_message_is_refused_when_the_recipient_did_not_negotiate() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive_with_fds(first);
        let (mut two, name_two) = Peer::arrive(second);

        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let carrying = descriptor_call(&name_two, 7);
        one.send_with_fd(&carrying, spare.as_raw_fd());

        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NotSupported")
        );
        assert_eq!(reply.fields.reply_serial, Some(7));
        // And nothing at all reached the peer it was addressed to.
        two.expect_silence();
    }

    #[test]
    fn a_descriptor_reaches_a_peer_that_negotiated_it() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut sender, sender_name) = Peer::arrive_with_fds(first);
        let (mut recipient, recipient_name) = Peer::arrive_with_fds(second);

        let spare = fs::File::open("/dev/null").expect("/dev/null");
        sender.send_with_fd(&descriptor_call(&recipient_name, 7), spare.as_raw_fd());

        let mut arrived = recipient.frames_with_fds(1);
        let (frame, fds) = arrived.pop().expect("one descriptor frame");
        let count = u32::try_from(fds.len()).expect("descriptor count fits");
        let (call, _) = message::decode(&frame, count).expect("decode descriptor call");
        assert_eq!(call.fields.sender, Some(sender_name.as_str()));
        assert_eq!(call.fields.unix_fds, Some(1));
        assert_eq!(fds.len(), 1);
    }

    #[test]
    fn a_descriptor_reply_to_an_unnegotiated_caller_is_answered_by_the_bus() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut caller, caller_name) = Peer::arrive(first);
        let (mut callee, callee_name) = Peer::arrive_with_fds(second);

        caller.send(&peer_call(&callee_name, 7, "give me a file"));
        let frame = callee.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.fields.sender, Some(caller_name.as_str()));

        let spare = fs::File::open("/dev/null").expect("/dev/null");
        callee.send_with_fd(&descriptor_return(&caller_name, 7, 8), spare.as_raw_fd());

        let frame = caller.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode broker refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(reply.fields.sender, Some(BUS_NAME));
        assert_eq!(reply.fields.reply_serial, Some(7));
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NotSupported")
        );
    }

    /// Several control-bearing sends may be pipelined without waiting for the
    /// first delivery. The receive path must stop at each D-Bus frame boundary
    /// so each frame is decoded against the descriptors sent within it.
    #[test]
    fn pipelined_descriptor_messages_keep_receive_boundaries() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut sender, _) = Peer::arrive_with_fds(first);
        let (mut recipient, recipient_name) = Peer::arrive_with_fds(second);

        let first_fd = fs::File::open("/dev/null").expect("/dev/null");
        let second_fd = fs::File::open("/proc/self/stat").expect("/proc/self/stat");
        sender.send_with_fd(&descriptor_call(&recipient_name, 7), first_fd.as_raw_fd());
        sender.send_with_fd(&descriptor_call(&recipient_name, 8), second_fd.as_raw_fd());

        let arrived = recipient.frames_with_fds(2);
        assert_eq!(arrived.len(), 2);
        for (index, (frame, fds)) in arrived.iter().enumerate() {
            assert_eq!(fds.len(), 1, "frame {index} did not get one descriptor");
            let (call, _) = message::decode(frame, 1).expect("decode descriptor call");
            assert_eq!(call.serial, 7 + u32::try_from(index).unwrap_or(0));
            assert_eq!(call.fields.unix_fds, Some(1));
        }
    }

    fn begin_fd_handshake(connection: &mut Connection<'_>, client: &mut UnixStream) {
        let opening = format!(
            "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
            uid_hex()
        );
        client.write_all(opening.as_bytes()).expect("write opening");
        while !connection.shake.begun() {
            assert!(connection.pump().expect("advance handshake"));
        }
    }

    /// The kernel may return bytes preceding a control-bearing send together
    /// with that send's descriptors. A receive capped at the current frame's
    /// end prevents a missing descriptor in this frame from stealing the one
    /// sent inside the next frame.
    #[test]
    fn a_descriptor_sent_in_the_next_message_cannot_satisfy_this_one() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);

        client
            .write_all(&descriptor_call(":1.404", 7))
            .expect("write first frame without its descriptor");
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let second = descriptor_call(":1.404", 8);
        let sent = sys::send(&client, &second, &[spare.as_raw_fd()]).expect("send second frame");
        assert_eq!(sent, second.len());

        loop {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed before its malformed frame was judged"),
                Err(Ended::Refused(why)) => {
                    assert!(why.to_string().contains("UNIX_FDS disagrees"), "{why}");
                    break;
                }
                Err(other) => panic!("the frame ended the connection as {other:?}"),
            }
        }
    }

    #[test]
    fn a_surplus_descriptor_cannot_drift_into_a_later_message() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);

        let first = peer_call(":1.404", 7, "no descriptor declared");
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let sent = sys::send(&client, &first, &[spare.as_raw_fd()]).expect("send surplus fd");
        assert_eq!(sent, first.len());

        loop {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed before its malformed frame was judged"),
                Err(Ended::Refused(why)) => {
                    assert!(why.to_string().contains("UNIX_FDS disagrees"), "{why}");
                    break;
                }
                Err(other) => panic!("the frame ended the connection as {other:?}"),
            }
        }
    }

    #[test]
    fn a_descriptor_broadcast_reaches_each_negotiated_subscriber() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut sender, sender_name) = Peer::arrive_with_fds(first);
        let (mut recipient, _) = Peer::arrive_with_fds(second);

        recipient.send(&match_call(
            "AddMatch",
            "type='signal',interface='org.example.Thing',member='Changed'",
            2,
        ));
        let _ = recipient.answer();
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        sender.send_with_fd(&descriptor_signal(3), spare.as_raw_fd());

        let mut arrived = recipient.frames_with_fds(1);
        let (frame, fds) = arrived.pop().expect("one descriptor signal");
        let (signal, _) = message::decode(&frame, 1).expect("decode descriptor signal");
        assert_eq!(signal.fields.sender, Some(sender_name.as_str()));
        assert_eq!(signal.fields.unix_fds, Some(1));
        assert_eq!(fds.len(), 1);
    }

    /// A name leaves the bus with its connection. A unique name that outlived
    /// the socket behind it would send a message to nobody, and the directory
    /// would grow for the life of the broker.
    #[test]
    fn a_name_leaves_the_bus_with_its_connection() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (two, name_two) = Peer::arrive(second);

        // While it is here, it is findable.
        one.send(&name_query("GetNameOwner", &name_two, 2));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);

        drop(two);

        // The bus notices asynchronously: the reading thread has to come back
        // from `recvmsg` before it can leave the directory. So this polls to a
        // DEADLINE rather than sleeping a guessed interval — a fixed sleep is
        // either flaky or slow, and usually both.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut serial = 3u32;
        loop {
            one.send(&name_query("GetNameOwner", &name_two, serial));
            let frame = one.frame();
            let (reply, _) = message::decode(&frame, 0).expect("decode");
            if reply.kind == message::MessageType::Error {
                assert_eq!(
                    reply.fields.error_name,
                    Some("org.freedesktop.DBus.Error.NameHasNoOwner")
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{name_two} is still on the bus after its connection ended"
            );
            serial = serial.saturating_add(1);
        }

        // And a message to it is refused rather than queued for a socket
        // nobody is reading.
        one.send(&peer_call(&name_two, 99, "anyone"));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        );
    }

    /// A name lookup with no name to look up is a malformed CALL, answered
    /// with `InvalidArgs`. It is not a question about the empty string, which
    /// would be answered truthfully and uselessly with "nobody owns that", and
    /// it is not a broken connection: the specification has an error name for
    /// exactly this, and a draft disconnected instead — which its own comment
    /// said it did not do.
    #[test]
    fn a_name_lookup_without_a_name_is_refused_rather_than_answered() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        peer.send(&bus_call("GetNameOwner", 2));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
        assert_eq!(reply.fields.reply_serial, Some(2));

        // And the connection is still usable afterwards, which is the whole
        // difference between a bad call and a bad peer.
        peer.send(&bus_call("GetId", 3));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(3));
    }

    /// A member the broker knows, on an interface that is not the broker's, is
    /// not the broker's method. Answering it would be td-busd impersonating a
    /// peer — and `Ping` is the one every implementation puts on every
    /// connection, so it is the one this is most likely to get wrong.
    #[test]
    fn a_known_member_on_a_foreign_interface_is_not_the_brokers() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let call = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some("org.example.Thing"),
            "Ping",
        )
        .destination(BUS_NAME)
        .serial(2)
        .encode()
        .expect("encode");
        peer.send(&call);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.UnknownMethod")
        );
    }

    /// `Hello` with no DESTINATION is still `Hello`. There is nothing else a
    /// connection with no name could be addressing, and the alternative — the
    /// `None` arm of the destination match being unreachable — is a dead case
    /// dressed as a live one.
    #[test]
    fn hello_without_a_destination_is_still_hello() {
        let (mut client, _hear) = serving();
        let bare = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "Hello",
        )
        .serial(1)
        .encode()
        .expect("encode");
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bare);
        client.write_all(&opening).expect("write");

        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_str),
            Some(":1.1")
        );
    }

    /// The filter, end to end: a confined peer is not told about a peer it
    /// may not see, whichever way it asks.
    ///
    /// Four questions with one answer between them. applications/bus.md's objection to doing
    /// this piecemeal is that an error which confirms a name exists is not a
    /// filter, so the interesting assertion is not that any one call refuses
    /// — it is that all four agree, and that the unconfined control below
    /// disagrees with all four.
    #[test]
    fn a_confined_peer_is_told_nothing_about_a_peer_it_may_not_see() {
        if !pidfd_available() {
            return;
        }
        let (_bus, mut clients) = confined_bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (_two, name_two) = Peer::arrive(second);

        // ListNames: the broker and itself, and nothing else.
        one.send(&bus_call("ListNames", 2));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode ListNames");
        let listed: Vec<String> = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("an array came back")
            .values(64)
            .expect("read the array")
            .iter()
            .filter_map(crate::wire::Value::as_str)
            .map(str::to_string)
            .collect();
        assert!(listed.contains(&BUS_NAME.to_string()), "{listed:?}");
        assert!(
            listed.contains(&name_one),
            "a peer cannot see itself: {listed:?}"
        );
        assert!(
            !listed.contains(&name_two),
            "the filter leaked a name: {listed:?}"
        );

        // GetNameOwner: absent.
        one.send(&name_query("GetNameOwner", &name_two, 3));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode GetNameOwner");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        );

        // NameHasOwner: false, rather than an error that admits it.
        one.send(&name_query("NameHasOwner", &name_two, 4));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode NameHasOwner");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert!(
            matches!(reply.args().first(), Some(crate::wire::Value::Bool(false))),
            "the filter admitted a name it had just hidden: {:?}",
            reply.args().first()
        );

        // And the credentials, which are what applications/bus.md singles out: another
        // instance's host pid is the input to the lineage walk itself.
        one.send(&name_query("GetConnectionUnixProcessID", &name_two, 5));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the pid lookup");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
            "a sandbox was handed another peer's host pid"
        );
    }

    /// The control. The same questions on a bus with no registered instance
    /// are answered in full, because an unconfined peer is a positive grant
    /// rather than a peer the broker failed to place.
    #[test]
    fn an_unconfined_peer_is_still_told_everything() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (_two, name_two) = Peer::arrive(second);

        one.send(&name_query("GetNameOwner", &name_two, 2));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);

        one.send(&name_query("GetConnectionUnixProcessID", &name_two, 3));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_u32),
            Some(std::process::id())
        );

        // The POSITIVE half of `NameHasOwner`, which nothing else asserts: a
        // reviewer replaced the whole expression with `false` and the entire
        // suite stayed green, because the confined test wants `false` and no
        // other test reads the boolean at all. Without this the one assertion
        // that is ABOUT "false rather than an error" cannot fail.
        one.send(&name_query("NameHasOwner", &name_two, 4));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert!(
            matches!(reply.args().first(), Some(crate::wire::Value::Bool(true))),
            "a visible name was reported absent: {:?}",
            reply.args().first()
        );

        one.send(&bus_call("ListNames", 5));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode ListNames");
        let listed: Vec<String> = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("an array came back")
            .values(64)
            .expect("read the array")
            .iter()
            .filter_map(crate::wire::Value::as_str)
            .map(str::to_string)
            .collect();
        assert!(listed.contains(&name_two), "{listed:?}");
    }

    /// A confined peer cannot reach a peer it cannot see, and is told the
    /// same story on the send path as on the lookup path.
    #[test]
    fn a_confined_peer_cannot_send_to_a_peer_it_may_not_see() {
        if !pidfd_available() {
            return;
        }
        let (_bus, mut clients) = confined_bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&peer_call(&name_two, 2, "anyone"));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
            "a refusal that names the peer is not a filter"
        );
        // And it did not arrive anyway, which the error alone does not say.
        two.expect_silence();
    }

    /// `td.Jail1` is the one place a confined caller is DENIED rather than
    /// told nothing is there. It is the interface that decides what a
    /// confined application is, and registration is authenticated only by
    /// uid — which in v1 every session peer shares.
    #[test]
    fn a_confined_peer_may_not_register_an_instance() {
        if !pidfd_available() {
            return;
        }
        let (client, _hear) = serving_as("fixture");
        let (mut peer, _) = Peer::arrive(client);
        let call = message::Builder::method_call(
            crate::wire::Endian::Little,
            JAIL_PATH,
            Some(JAIL_INTERFACE),
            "Register",
        )
        .destination(BUS_NAME)
        .serial(2)
        .body("ssasas", |writer| {
            writer.string("mine")?;
            writer.string("mine")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |_| Ok(()))
        })
        .expect("body")
        .encode()
        .expect("encode");
        peer.send(&call);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied"),
            "a confined peer registered an instance"
        );
    }

    /// A peer the broker could not place gets less than a sandboxed one, and
    /// gets it consistently.
    ///
    /// The consistency is the point and a draft failed it: `Unknown` denied
    /// everything including the caller's OWN name, while `Hello` had just
    /// handed that name over and the broker went on answering `GetId` and
    /// `Ping` — so the bus both told a peer its name and denied it had one.
    /// The rule is that an unplaceable peer keeps what it has already been
    /// told and gets nothing else, portal included.
    #[test]
    fn an_unplaceable_peer_keeps_only_what_it_has_been_told() {
        if !pidfd_available() {
            return;
        }
        let (_bus, mut clients) = unknown_bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (_two, name_two) = Peer::arrive(second);

        // Its own name resolves — `Peer::arrive`'s barrier already proved
        // that, since the barrier IS a GetNameOwner for the caller's own
        // name and it would have failed for a peer denied its own name.
        one.send(&name_query("GetNameOwner", &name_one, 2));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode own name");
        assert_eq!(
            reply.kind,
            message::MessageType::MethodReturn,
            "the bus denied a peer the name it had just given it"
        );

        // And the broker still answers it, which is what makes the above a
        // consistency requirement rather than a courtesy.
        one.send(&bus_call("GetId", 3));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode GetId");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);

        // Another peer: absent.
        one.send(&name_query("GetNameOwner", &name_two, 4));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        );

        // That this peer really is UNPLACEABLE rather than confined, which
        // the assertions above do not settle on their own: a `Jailed` peer
        // would answer them identically. `td.AppId` is present exactly when
        // the lineage proved an application, so its absence rules out
        // `Jailed` — and the hidden peer above rules out `Unconfined`, which
        // would have been told everything. Between them the arm is pinned.
        //
        // The remaining difference between this arm and `Jailed` — the
        // portal grant — is NOT observable on this isolated bus because this
        // fixture installed no supervisor activation. It is pinned at the
        // activation and end-to-end portal tests instead.
        one.send(&name_query("GetConnectionCredentials", &name_one, 5));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode credentials");
        let entries = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("a dictionary came back")
            .values(16)
            .expect("read the dictionary");
        for entry in &entries {
            let pair = entry
                .as_seq()
                .expect("a dict entry")
                .values(2)
                .expect("read the entry");
            let key = pair.first().and_then(crate::wire::Value::as_str);
            assert_ne!(
                key,
                Some("td.AppId"),
                "an unplaceable peer was reported as a confined application"
            );
            // And not told its host pid either: `may_learn_pid`'s `Unknown`
            // arm, driven end to end. Unplaceable is treated as confined
            // here, since a disclosure that fails open is privilege up.
            assert_ne!(
                key,
                Some("ProcessID"),
                "an unplaceable peer was told its host pid"
            );
        }
        for (serial, about) in [(6, name_one.as_str()), (7, BUS_NAME)] {
            one.send(&name_query("GetConnectionUnixProcessID", about, serial));
            assert_eq!(
                error_of(&one.frame()).as_deref(),
                Some("org.freedesktop.DBus.Error.UnixProcessIdUnknown"),
                "an unplaceable peer asked about {about}"
            );
        }

        // And ListNames shows it the broker and itself, and no one else.
        one.send(&bus_call("ListNames", 8));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode ListNames");
        let listed: Vec<String> = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("an array came back")
            .values(64)
            .expect("read the array")
            .iter()
            .filter_map(crate::wire::Value::as_str)
            .map(str::to_string)
            .collect();
        assert!(listed.contains(&name_one), "{listed:?}");
        assert!(!listed.contains(&name_two), "the filter leaked: {listed:?}");
    }

    /// The registration gate covers BOTH phases and does not depend on
    /// anybody waiting for the answer.
    ///
    /// `Complete` matters at least as much as `Register` — it is the call
    /// that binds a pid to an instance — and `NO_REPLY_EXPECTED` matters
    /// because applications/bus.md is explicit that withdrawing the reply withdraws the reply
    /// and NOT the work, so a gate placed after that check would do nothing
    /// for a caller that simply did not ask for an answer.
    #[test]
    fn the_registration_gate_holds_for_both_phases_and_without_a_reply() {
        if !pidfd_available() {
            return;
        }
        let (_bus, instances, mut clients) = confined_bus_watching(1);
        let only = clients.pop().expect("one client");
        let (mut peer, name) = Peer::arrive(only);

        // That this peer is JAILED rather than merely unplaceable, which the
        // refusals below cannot say for themselves: `may_register` denies
        // both arms with the same error, so a regression that made every peer
        // `Unknown` would leave this test green while proving nothing about
        // confinement. `td.AppId` is present exactly when a lineage proved an
        // application.
        peer.send(&name_query("GetConnectionCredentials", &name, 9));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode credentials");
        let entries = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("a dictionary came back")
            .values(16)
            .expect("read the dictionary");
        let confined = entries.iter().any(|entry| {
            entry
                .as_seq()
                .and_then(|pair| pair.values(2).ok())
                .and_then(|pair| pair.first().and_then(crate::wire::Value::as_str))
                == Some("td.AppId")
        });
        assert!(confined, "this peer is not a confined application");
        let before = instances.pending_count();

        let register = |serial: u32, flags: u8| {
            let mut call = message::Builder::method_call(
                crate::wire::Endian::Little,
                JAIL_PATH,
                Some(JAIL_INTERFACE),
                "Register",
            )
            .destination(BUS_NAME)
            .serial(serial);
            if flags != 0 {
                call = call.flags(flags);
            }
            call.body("ssasas", |writer| {
                writer.string("mine")?;
                writer.string("mine")?;
                writer.array("s", |_| Ok(()))?;
                writer.array("s", |_| Ok(()))
            })
            .expect("body")
            .encode()
            .expect("encode")
        };

        // Phase one, refused.
        peer.send(&register(2, 0));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied")
        );

        // Phase two, refused — and named separately because it is the call
        // that binds a pid to an instance.
        let complete = message::Builder::method_call(
            crate::wire::Endian::Little,
            JAIL_PATH,
            Some(JAIL_INTERFACE),
            "Complete",
        )
        .destination(BUS_NAME)
        .serial(3)
        .body("su", |writer| {
            writer.string("a token this peer should never get to spend")?;
            writer.uint32(1);
            Ok(())
        })
        .expect("body")
        .encode()
        .expect("encode");
        peer.send(&complete);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied"),
            "a confined peer completed a registration"
        );

        // And with the reply withdrawn there is no answer — but the WORK
        // must not have happened either, which no answer can report. applications/bus.md is
        // explicit that withdrawing the reply withdraws the reply and not the
        // work, so a gate that sat below the no-reply check would register
        // this instance and say nothing. The registry is what says so: a
        // successful phase one leaves a pending registration behind.
        peer.send(&register(4, message::FLAG_NO_REPLY_EXPECTED));
        peer.expect_silence();
        peer.send(&bus_call("GetId", 5));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.fields.reply_serial, Some(5), "the connection broke");
        assert_eq!(
            instances.pending_count(),
            before,
            "a refused Register opened a registration anyway"
        );
    }

    #[test]
    fn refused_name_storage_leaves_no_owner_and_accepts_the_next_request() {
        let (bus, mut clients) = bus_of(2);
        let (mut rejected, _) = Peer::arrive(clients.pop().unwrap());
        let (mut next, unique) = Peer::arrive(clients.pop().unwrap());
        let service = "org.example.Refused";
        bus.allow_directory_growth(2);
        rejected.send(&request_name(service, 0, 2));
        rejected.expect_disconnect();
        assert_eq!(bus.wanting(service), 0);

        bus.allow_directory_growth(10);
        next.send(&request_name(service, 0, 2));
        assert_eq!(name_code(&next.answer()), (1, Some(2)));
        assert!(bus.holds(&unique, service));
    }

    #[test]
    fn refused_relay_storage_cancels_calls_and_wakes_claimed_replies() {
        let quota = Quota::new();
        let instances = Instances::new();
        let bus = Bus::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut sender =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let caller = bus.join(&sender.outbox, this_uid(), 9100).unwrap();
        sender.unique = Some(caller.clone());
        let (_client2, server) = UnixStream::pair().unwrap();
        let mut receiver =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let callee = bus.join(&receiver.outbox, this_uid(), 9101).unwrap();
        receiver.unique = Some(callee.clone());
        let bytes = peer_call(&callee, 5, "a question");
        let (call, _) = message::decode(&bytes, 0).unwrap();
        sender.admission = Alloc::new(0);
        assert!(matches!(
            sender.route(&call, &callee, true, None),
            Err(Ended::NoMemory)
        ));
        assert_eq!(bus.pending_replies(), 0);
        assert_eq!(receiver.outbox.frames_pending(), 0);

        sender.admission = Alloc::new(1);
        sender.route(&call, &callee, true, None).unwrap();
        assert_eq!(bus.pending_replies(), 1);
        let frame = receiver.outbox.take().unwrap();
        let (forwarded, _) = message::decode(&frame.bytes, 0).unwrap();
        assert_eq!(forwarded.fields.sender, Some(caller.as_str()));
        assert_eq!(forwarded.body_bytes(), call.body_bytes());

        receiver.admission = Alloc::new(0);
        let answer = reply_to(&caller, 5, 2);
        receiver
            .route(
                &message::decode(&answer, 0).unwrap().0,
                &caller,
                false,
                None,
            )
            .unwrap();
        assert_eq!(bus.pending_replies(), 0);
        assert!(matches!(
            sender.outbox.push(vec![1]).unwrap_err().why,
            Overflow::Closed
        ));
        assert!(receiver.outbox.push(vec![1]).is_ok());
    }

    #[test]
    fn pending_refusal_sends_nothing_and_the_next_peer_can_call() {
        let (bus, mut clients) = bus_of(2);
        let (mut first, _) = Peer::arrive(clients.pop().unwrap());
        let (mut second, _) = Peer::arrive(clients.pop().unwrap());
        let (_client, server) = UnixStream::pair().unwrap();
        let recipient = bus.outbox_for(server, fresh_share());
        let name = bus.join(&recipient, this_uid(), 9100).unwrap();
        bus.allow_directory_growth(0);
        first.send(&peer_call(&name, 2, "refused"));
        first.expect_disconnect();
        assert_eq!(recipient.frames_pending(), 0);
        assert_eq!(bus.pending_replies(), 0);
        bus.allow_directory_growth(1);
        second.send(&peer_call(&name, 2, "accepted"));
        second.send(&bus_call("GetId", 3));
        let answer = second.frame();
        assert_eq!(
            message::decode(&answer, 0).unwrap().0.fields.reply_serial,
            Some(3)
        );
        assert_eq!(recipient.frames_pending(), 1);
        assert_eq!(bus.pending_replies(), 1);
        recipient.close();
    }

    #[test]
    fn refused_outbox_storage_releases_the_socket_and_serves_the_next_peer() {
        let quota = Quota::new();
        let instances = Instances::new();
        let bus = Bus::new();
        let (_other, server) = UnixStream::pair().unwrap();
        let held = bus.outbox_for(server, fresh_share());
        let name = bus.join(&held, this_uid(), 9100).unwrap();
        held.push(vec![42]).unwrap();
        let bytes = bus.queued_bytes();
        for attempts in [0, 1] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            let identified = Connection::identify(&server, &instances).unwrap();
            let storage = allocation::Budget::with_reservation_limit(usize::MAX, attempts).unwrap();
            let baseline = storage.used();
            let result = Connection::accept_in(
                server,
                Guid::new(GUID).unwrap(),
                &quota,
                &bus,
                &instances,
                identified,
                storage.try_clone().unwrap(),
            );
            if attempts == 0 {
                assert!(
                    matches!(result, Err(ref error) if error.kind() == io::ErrorKind::OutOfMemory)
                );
                assert_eq!(client.read(&mut [0]).unwrap(), 0);
                assert_eq!(bus.names(), [name.as_str()]);
                assert_eq!(bus.queued_bytes(), bytes);
            } else {
                let mut next = result.unwrap();
                next.dispatch(&bus_call("Hello", 1)).unwrap();
                assert_eq!(next.unique.as_deref(), Some(":1.2"));
                let writer = bus.route(":1.2").unwrap();
                drop(next);
                assert!(storage.used() > baseline);
                assert!(bus.route(":1.2").is_none());
                drop(writer);
            }
            assert_eq!(storage.used(), baseline);
            assert_eq!(held.frames_pending(), 1);
        }
        assert_eq!(held.take().unwrap().bytes, [42]);
        held.finished(1, 0);
        assert_eq!(bus.queued_bytes(), 0);
    }

    #[test]
    fn refused_hello_storage_leaves_no_reply_or_routable_peer() {
        let quota = Quota::new();
        let instances = Instances::new();
        let bus = Bus::new();
        let bytes = bus_call("Hello", 1);
        let (hello, _) = message::decode(&bytes, 0).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut rejected =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut rejected, &mut client);
        let pending = rejected.outbox.frames_pending();
        // Room for the caller and directory names, no room to grow peers.
        rejected.admission = Alloc::new(2);
        let result = rejected.say_hello(&hello, true);
        assert!(
            matches!(
                result,
                Err(Ended::Registration(
                    crate::registry::RegistrationError::NoMemory
                ))
            ),
            "{result:?}"
        );
        assert_eq!(rejected.unique, None);
        assert_eq!(rejected.outbox.frames_pending(), pending);
        assert!(bus.names().is_empty());
        assert!(bus.route(":1.1").is_none());

        let (mut client, server) = UnixStream::pair().unwrap();
        let mut next =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut next, &mut client);
        next.say_hello(&hello, true).unwrap();
        assert_eq!(next.unique.as_deref(), Some(":1.1"));
        assert!(SharedOutbox::ptr_eq(
            &bus.route(":1.1").unwrap(),
            &next.outbox
        ));
    }

    #[test]
    fn a_refused_hello_reply_cancels_publication() {
        let quota = Quota::new();
        let instances = Instances::new();
        let bus = Bus::new();
        let bytes = bus_call("Hello", 1);
        let (hello, _) = message::decode(&bytes, 0).unwrap();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut connection =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        connection.outbox.allow_growth(0);
        assert!(matches!(
            connection.say_hello(&hello, true),
            Err(Ended::NoMemory)
        ));
        assert!(connection.unique.is_none());
        assert!(bus.names().is_empty());
        let (_client, server) = UnixStream::pair().unwrap();
        let next = bus.outbox_for(server, fresh_share());
        assert_eq!(bus.join(&next, this_uid(), 9100).unwrap(), ":1.2");
    }

    #[test]
    fn refused_receive_growth_preserves_prior_bytes_and_descriptor_charges() {
        use std::sync::atomic::Ordering;
        for refuse_bytes in [true, false] {
            let quota = Quota::new();
            let bus = Bus::new();
            let instances = Instances::new();
            let (mut client, server) = UnixStream::pair().unwrap();
            let mut connection =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            begin_fd_handshake(&mut connection, &mut client);
            connection.admission = crate::allocation::Alloc::new(1);
            // Grow one buffer while the other has exactly one slot.
            connection.inbox = Vec::with_capacity(usize::from(refuse_bytes));
            connection.freight = Vec::with_capacity(usize::from(!refuse_bytes));
            let share = connection.freight_share.try_clone().unwrap();
            let first = fs::File::open("/dev/null").unwrap();
            assert_eq!(sys::send(&client, b"l", &[first.as_raw_fd()]).unwrap(), 1);
            assert!(connection.pump().unwrap());
            let (mut witness, second) = UnixStream::pair().unwrap();
            witness.set_nonblocking(true).unwrap();
            assert_eq!(sys::send(&client, &[1], &[second.as_raw_fd()]).unwrap(), 1);
            drop(second);
            let result = connection.pump();
            assert!(matches!(result, Err(Ended::NoInboxMemory)), "{result:?}");
            assert_eq!(witness.read(&mut [0]).unwrap(), 0);
            assert_eq!(connection.inbox, b"l");
            assert_eq!(connection.freight.len(), 1);
            assert_eq!(share.load(Ordering::Acquire), 1);
            assert_eq!(quota.queued_fds.load(Ordering::Acquire), 1);
            drop(connection);
            assert_eq!(share.load(Ordering::Acquire), 0);
            assert_eq!(quota.queued_fds.load(Ordering::Acquire), 0);

            let (mut client, server) = UnixStream::pair().unwrap();
            let mut next =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            begin_fd_handshake(&mut next, &mut client);
            client.write_all(&bus_call("Hello", 1)).unwrap();
            while next.unique.is_none() {
                assert!(next.pump().unwrap());
            }
            assert!(next.outbox.frames_pending() > 0);
        }
    }

    #[test]
    fn a_first_fragment_needs_both_reservations_before_either_charge() {
        use std::sync::atomic::Ordering;
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        for attempts in 0..=2 {
            let (mut client, server) = UnixStream::pair().unwrap();
            let mut connection =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            begin_fd_handshake(&mut connection, &mut client);
            connection.inbox = Vec::new();
            connection.admission = crate::allocation::Alloc::new(attempts);
            let (mut witness, attached) = UnixStream::pair().unwrap();
            witness.set_nonblocking(true).unwrap();
            assert_eq!(
                sys::send(&client, b"l", &[attached.as_raw_fd()]).unwrap(),
                1
            );
            drop(attached);
            let result = connection.pump();
            let charged = usize::from(attempts == 2);
            if charged == 0 {
                assert!(matches!(result, Err(Ended::NoInboxMemory)), "{result:?}");
                assert_eq!(witness.read(&mut [0]).unwrap(), 0);
            } else {
                assert!(result.unwrap());
            }
            assert_eq!(connection.inbox.len(), charged);
            assert_eq!(connection.freight.len(), charged);
            assert_eq!(connection.freight_share.load(Ordering::Acquire), charged);
            assert_eq!(quota.queued_fds.load(Ordering::Acquire), charged);
            drop(connection);
            assert_eq!(quota.queued_fds.load(Ordering::Acquire), 0);
            assert_eq!(witness.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn refused_handshake_storage_and_error_formatting_disconnect_only_this_peer() {
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let opening = format!(
            "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
            uid_hex()
        );
        let mut succeeded_at = None;
        for attempts in 0..=16 {
            let (mut client, server) = UnixStream::pair().unwrap();
            let mut connection =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            // Pre-size inbox so refusals come from Handshake::feed_in itself.
            connection.inbox = Vec::with_capacity(opening.len());
            connection.admission = crate::allocation::Alloc::new(attempts);
            client.write_all(opening.as_bytes()).unwrap();
            let mut ended = None;
            while !connection.shake.begun() {
                match connection.pump() {
                    Ok(true) => {}
                    other => {
                        ended = Some(other);
                        break;
                    }
                }
            }
            match ended {
                Some(Err(Ended::NoInboxMemory)) => {
                    assert_eq!(connection.shake.uid(), None);
                    assert!(!connection.shake.unix_fd());
                    assert!(!connection.shake.begun());
                    if attempts == 0 {
                        assert_eq!(connection.outbox.frames_pending(), 0);
                    } else {
                        assert!(connection.outbox.frames_pending() <= 1);
                    }
                    drop(connection);
                    match client.read(&mut [0]) {
                        Ok(0) => {}
                        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                        other => panic!("expected closed peer socket, got {other:?}"),
                    }
                }
                None => {
                    assert!(connection.shake.begun());
                    assert!(connection.shake.unix_fd());
                    assert_eq!(connection.shake.uid(), Some(this_uid()));
                    succeeded_at = Some(attempts);
                    break;
                }
                other => panic!("unexpected pump result at {attempts}: {other:?}"),
            }
        }
        assert!(
            succeeded_at.is_some_and(|needed| needed >= 2),
            "expected handshake refusals before success, got {succeeded_at:?}"
        );

        // A protocol error during handshake with zero allowance keeps its
        // typed diagnostic without allocating.
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut connection =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        connection.inbox = Vec::with_capacity(16);
        connection.admission = crate::allocation::Alloc::new(0);
        client.write_all(b"X").unwrap();
        let result = connection.pump();
        assert!(
            matches!(
                result,
                Err(Ended::Refused(Diagnostic::Authentication(
                    crate::auth::AuthError::MissingNulPrefix(b'X')
                )))
            ),
            "{result:?}"
        );
        assert_eq!(connection.outbox.frames_pending(), 0);
        drop(connection);
        match client.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!("expected closed peer socket, got {other:?}"),
        }

        // A fresh peer on the same broker still authenticates and joins.
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut next =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut next, &mut client);
        client.write_all(&bus_call("Hello", 1)).unwrap();
        while next.unique.is_none() {
            assert!(next.pump().unwrap());
        }
        assert!(next.outbox.frames_pending() > 0);
    }

    #[test]
    fn refused_queue_growth_ends_only_the_waiting_caller() {
        let (bus, mut clients) = bus_of(2);
        let (mut first, _) = Peer::arrive(clients.pop().unwrap());
        let (mut second, _) = Peer::arrive(clients.pop().unwrap());
        let (_client, server) = UnixStream::pair().unwrap();
        let recipient = bus.outbox_for(server, fresh_share());
        recipient.allow_growth(0);
        let name = bus.join(&recipient, this_uid(), 9100).unwrap();

        first.send(&unanswerable_call(&name, 2));
        first.send(&bus_call("GetId", 3));
        let frame = first.frame();
        assert_eq!(
            message::decode(&frame, 0).unwrap().0.fields.reply_serial,
            Some(3)
        );
        first.send(&peer_call(&name, 4, "a question"));
        first.expect_disconnect();
        assert_eq!(bus.pending_replies(), 0);
        assert_eq!(recipient.frames_pending(), 0);

        recipient.allow_growth(1);
        second.send(&unanswerable_call(&name, 5));
        second.send(&bus_call("GetId", 6));
        let frame = second.frame();
        assert_eq!(
            message::decode(&frame, 0).unwrap().0.fields.reply_serial,
            Some(6)
        );
        assert_eq!(recipient.frames_pending(), 1);
        recipient.close();
    }

    #[test]
    fn a_reply_with_no_queue_slot_wakes_its_caller_and_spares_the_replier() {
        let (bus, mut clients) = bus_of(1);
        let (mut replier, callee) = Peer::arrive(clients.pop().unwrap());
        let (_client, server) = UnixStream::pair().unwrap();
        let quota = Quota::new();
        let instances = Instances::new();
        let mut connection =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let caller = connection.outbox.try_clone().unwrap();
        caller.allow_growth(0);
        let name = bus.join(&caller, this_uid(), 9100).unwrap();
        connection.unique = Some(name.clone());
        let bytes = peer_call(&callee, 5, "a question");
        let (call, _) = message::decode(&bytes, 0).unwrap();
        connection.route(&call, &callee, true, None).unwrap();
        let forwarded = replier.frame();
        assert_eq!(message::decode(&forwarded, 0).unwrap().0.serial, 5);
        replier.send(&reply_to(&name, 5, 2));
        replier.send(&bus_call("GetId", 3));
        let frame = replier.frame();
        assert_eq!(
            message::decode(&frame, 0).unwrap().0.fields.reply_serial,
            Some(3)
        );
        assert_eq!(bus.pending_replies(), 0);
        caller.stream().set_nonblocking(true).unwrap();
        assert_eq!(caller.stream().read(&mut [0]).unwrap(), 0);
        assert!(matches!(
            caller.push(vec![1]).unwrap_err().why,
            Overflow::Closed
        ));
    }

    /// A reply reaches the caller that asked for it.
    ///
    /// The ordinary case, and the one every other test here is the negative
    /// of: the broker carries an answer because it routed the question.
    #[test]
    fn a_reply_reaches_the_caller_that_asked_for_it() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&peer_call(&name_two, 5, "a question"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.fields.sender, Some(name_one.as_str()));

        two.send(&reply_to(&name_one, call.serial, 2));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.kind, message::MessageType::MethodReturn);
        assert_eq!(answer.fields.reply_serial, Some(5));
        assert_eq!(answer.fields.sender, Some(name_two.as_str()));
    }

    /// A reply nobody asked for is not carried.
    ///
    /// libdbus and GDBus both match a pending call by serial without checking
    /// who answered, so a peer that can place a `METHOD_RETURN` in front of a
    /// client is answering on somebody else's behalf. Before the table there
    /// was nothing to check it against; a draft of the previous commit even
    /// asserted the delivery, to record the gap honestly.
    #[test]
    fn a_reply_nobody_asked_for_is_not_delivered() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        two.send(&reply_to(&name_one, 4321, 2));
        one.expect_silence();

        // And the connection that tried it is still serving, because a
        // forged reply is a bad MESSAGE and not a bad peer: there is no reply
        // to refuse it with, so it is dropped rather than made fatal.
        two.send(&bus_call("GetId", 3));
        let frame = two.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.fields.reply_serial, Some(3));
    }

    /// The answer must come from the peer the question went to.
    ///
    /// This is the case the SENDER field alone cannot fix: the broker stamps
    /// a truthful sender, and the client library never looks at it. Three
    /// peers, because two cannot express "somebody else answered".
    #[test]
    fn a_reply_from_a_peer_that_was_not_asked_is_not_delivered() {
        let (_bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let (mut three, _) = Peer::arrive(third);

        one.send(&peer_call(&name_two, 9, "a question for two"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");

        // Three answers a question it was never asked, with the right serial.
        three.send(&reply_to(&name_one, 9, 2));
        one.expect_silence();

        // And the peer that WAS asked can still answer, so the refusal above
        // did not consume the record it was checked against.
        two.send(&reply_to(&name_one, call.serial, 2));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.fields.reply_serial, Some(9));
        assert_eq!(answer.fields.sender, Some(name_two.as_str()));
    }

    /// An answer goes to the peer that ASKED, and nowhere else.
    ///
    /// The conjunct this pins is `call.caller == to`. Without it a peer that
    /// was legitimately called by one peer could address its answer to a
    /// THIRD, whose client library would match it against whatever that peer
    /// happens to have outstanding on the same serial.
    #[test]
    fn a_reply_may_not_be_readdressed_to_a_peer_that_did_not_ask() {
        let (_bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let (mut three, name_three) = Peer::arrive(third);

        one.send(&peer_call(&name_two, 31, "a question from one"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");

        // Two was asked, and answers THREE with the serial one is waiting on.
        two.send(&reply_to(&name_three, call.serial, 2));
        three.expect_silence();

        // The record was not consumed by the attempt, so the peer that asked
        // is still answerable.
        two.send(&reply_to(&name_one, call.serial, 3));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.fields.reply_serial, Some(31));
        assert_eq!(answer.fields.sender, Some(name_two.as_str()));
    }

    /// An answer carries the serial of the question it answers.
    ///
    /// The conjunct this pins is `call.serial == reply_serial`. Without it a
    /// peer that was genuinely called could answer with any serial it liked,
    /// and the caller's library would match it against a DIFFERENT call it
    /// has outstanding — the same confusion as an answer from a stranger,
    /// arriving from a peer the caller really is talking to.
    #[test]
    fn a_reply_may_not_answer_a_serial_that_was_never_asked() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&peer_call(&name_two, 41, "a question from one"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.serial, 41);

        // A serial one never sent, from the peer one really did call.
        two.send(&reply_to(&name_one, 4141, 2));
        one.expect_silence();

        two.send(&reply_to(&name_one, 41, 3));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.fields.reply_serial, Some(41));
        assert_eq!(answer.fields.sender, Some(name_two.as_str()));
    }

    /// Two callees departing hand one caller two DIFFERENT serials.
    ///
    /// The broker is ONE sender, `org.freedesktop.DBus`, and a serial has to
    /// be unique among a sender's undelivered messages. A sweep is written
    /// into the caller's outbox by the DEPARTING connection's thread, so a
    /// counter kept per connection numbered these from two places: two peers
    /// leaving at the same counter value handed one caller two messages from
    /// one sender carrying one serial. The counter belongs to the stream the
    /// messages land in.
    #[test]
    fn a_swept_call_is_numbered_from_the_stream_it_lands_in() {
        let (_bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let (mut three, name_three) = Peer::arrive(third);

        one.send(&peer_call(&name_two, 81, "a question for two"));
        let _ = two.frame();
        one.send(&peer_call(&name_three, 82, "a question for three"));
        let _ = three.frame();

        drop(two);
        drop(three);

        let mut serials = Vec::new();
        let mut answered = Vec::new();
        for _ in 0..2 {
            let frame = one.frame();
            let (told, _) = message::decode(&frame, 0).expect("decode the error");
            assert_eq!(told.fields.sender, Some(BUS_NAME));
            assert_eq!(
                told.fields.error_name,
                Some("org.freedesktop.DBus.Error.NoReply")
            );
            serials.push(told.serial);
            answered.push(told.fields.reply_serial);
        }
        assert_ne!(
            serials.first(),
            serials.get(1),
            "two peers left at the same counter value and collided"
        );
        answered.sort_unstable();
        assert_eq!(answered, vec![Some(81), Some(82)]);
    }

    /// A departing CALLER takes its unanswered questions with it.
    ///
    /// The other half of the sweep, and the one nothing was pinning. Without
    /// it the table only ever grows: a caller that leaves mid-call would hold
    /// its share of the bound against a name that no longer exists, for as
    /// long as the broker runs.
    #[test]
    fn a_departing_caller_releases_what_it_was_waiting_on() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&peer_call(&name_two, 51, "a question never answered"));
        let _ = two.frame();
        assert_eq!(bus.pending_replies(), 1);

        drop(one);
        // The departure is another thread's work, so this waits for it rather
        // than assuming it has happened.
        let mut left = false;
        for _ in 0..200 {
            if bus.pending_replies() == 0 {
                left = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(left, "a departed caller is still holding its share");
    }

    /// A caller that withdrew its reply is not recorded, and cannot be
    /// answered.
    ///
    /// `NO_REPLY_EXPECTED` says the sender is not listening, so there is no
    /// serial anybody waits on. That makes a "reply" to one forged by
    /// construction: the ownership test refuses it without needing a rule of
    /// its own, which is the argument for recording only calls that want one.
    #[test]
    fn a_call_that_wants_no_reply_is_neither_recorded_nor_answerable() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&unanswerable_call(&name_two, 61));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.serial, 61, "the call was delivered all the same");
        assert_eq!(
            bus.pending_replies(),
            0,
            "a call nobody is waiting on took a place in the table"
        );

        two.send(&reply_to(&name_one, 61, 2));
        one.expect_silence();
    }

    /// A caller may not have two calls outstanding on one serial.
    ///
    /// The specification asks for this anyway — a serial is unique among a
    /// connection's undelivered messages — and the table needs it: with a
    /// duplicate allowed, `(caller, serial)` stops naming ONE call, two
    /// answers carry the same `reply_serial` to a client that cannot tell
    /// them apart, and un-recording an undelivered call could remove the
    /// wrong entry and leave a live one untracked.
    #[test]
    fn a_caller_may_not_reuse_a_serial_it_is_still_waiting_on() {
        let (bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let (mut three, name_three) = Peer::arrive(third);

        one.send(&peer_call(&name_two, 71, "a question"));
        let _ = two.frame();
        // The same serial, to a different peer.
        one.send(&peer_call(&name_three, 71, "the same serial"));
        let frame = one.frame();
        let (refusal, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(refusal.kind, message::MessageType::Error);
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
        assert_eq!(refusal.fields.reply_serial, Some(71));
        three.expect_silence();
        assert_eq!(bus.pending_replies(), 1, "the first call was disturbed");

        // Once the first is answered the serial is free again.
        two.send(&reply_to(&name_one, 71, 2));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.fields.reply_serial, Some(71));
        one.send(&peer_call(&name_three, 71, "free again"));
        let frame = three.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.fields.sender, Some(name_one.as_str()));
    }

    /// One question, one answer. A second reply carrying the same serial is
    /// as forged as a first from the wrong peer.
    #[test]
    fn a_serial_is_answered_once() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&peer_call(&name_two, 11, "a question"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");

        two.send(&reply_to(&name_one, call.serial, 2));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(answer.fields.reply_serial, Some(11));

        two.send(&reply_to(&name_one, call.serial, 3));
        one.expect_silence();
    }

    /// A caller whose callee disconnects is TOLD, rather than left waiting on
    /// a serial that will never come.
    ///
    /// applications/bus.md argues against the "left waiting" failure everywhere else and this
    /// was the one place the broker still committed it.
    #[test]
    fn a_caller_is_told_when_the_peer_it_called_disconnects() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&peer_call(&name_two, 13, "a question never answered"));
        // Read at the callee before dropping it, or the call races the
        // departure and is refused `NameHasNoOwner` by the route instead --
        // which is the right answer to a different question.
        let _ = two.frame();
        drop(two);

        let frame = one.frame();
        let (told, _) = message::decode(&frame, 0).expect("decode the error");
        assert_eq!(told.kind, message::MessageType::Error);
        assert_eq!(
            told.fields.error_name,
            Some("org.freedesktop.DBus.Error.NoReply")
        );
        assert_eq!(
            told.fields.reply_serial,
            Some(13),
            "the error answers the call that was lost"
        );
        assert_eq!(told.fields.sender, Some(BUS_NAME));
    }

    /// A confined peer may ANSWER a call it was sent, even though it could
    /// not have placed that call itself.
    ///
    /// The talk set governs who may be ADDRESSED; a reply is governed by
    /// whether it answers a real question. This is the case that separates
    /// them, and it needs two peers with DIFFERENT identities: the caller is
    /// outside a jail and may address anybody, the callee is inside one and
    /// may address only the broker, the portal and itself. Its answer reaches
    /// a peer it could not have called.
    #[test]
    fn a_confined_peer_may_answer_a_call_it_was_sent() {
        if !pidfd_available() {
            return;
        }
        let (_bus, free, jailed) = mixed_bus();
        let (mut caller, name_caller) = Peer::arrive(free);
        let (mut callee, name_callee) = Peer::arrive(jailed);

        // The callee cannot place a call to the caller: it cannot see it.
        callee.send(&peer_call(&name_caller, 2, "refused"));
        let frame = callee.frame();
        let (refusal, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
            "the two peers are not on opposite sides of the policy"
        );

        // The caller can, because it is outside the jail.
        caller.send(&peer_call(
            &name_callee,
            3,
            "a question across the boundary",
        ));
        let frame = callee.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.fields.sender, Some(name_caller.as_str()));

        // And the answer crosses back, though the address it is going to is
        // one the callee may not send anything else to.
        callee.send(&reply_to(&name_caller, call.serial, 4));
        let frame = caller.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.kind, message::MessageType::MethodReturn);
        assert_eq!(answer.fields.reply_serial, Some(3));
        assert_eq!(answer.fields.sender, Some(name_callee.as_str()));
    }

    /// A confined peer may call, and may not signal.
    ///
    /// Addressed to its OWN name, which is the one destination a confined
    /// peer may reach — so the talk set is satisfied and the only thing left
    /// to refuse the signal is the rule about what may be SENT. Any other
    /// destination would be refused for being unseeable and would prove
    /// nothing about message type.
    #[test]
    fn a_confined_peer_may_call_but_may_not_signal() {
        if !pidfd_available() {
            return;
        }
        let (_bus, mut clients) = confined_bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, name) = Peer::arrive(only);

        peer.send(&directed_signal(&name, 2));
        peer.expect_silence();

        // A CALL to the same destination is carried, so the refusal above is
        // about the message type and not about the address.
        peer.send(&peer_call(&name, 3, "to myself"));
        let frame = peer.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.kind, message::MessageType::MethodCall);
        assert_eq!(call.fields.sender, Some(name.as_str()));
    }

    /// The same signal-origin policy applies before broadcast matching. A
    /// match rule must not turn a confined peer's otherwise-forbidden signal
    /// into a channel to an unconfined subscriber.
    #[test]
    fn a_confined_peer_may_not_broadcast() {
        if !pidfd_available() {
            return;
        }
        let (_bus, free, jailed) = mixed_bus();
        let (mut recipient, _) = Peer::arrive(free);
        let (mut sender, _) = Peer::arrive(jailed);

        recipient.send(&match_call("AddMatch", "type='signal'", 2));
        let _ = recipient.answer();
        sender.send(&broadcast_signal(2, "not permitted"));
        recipient.expect_silence();
    }

    /// The control: an unconfined peer's directed signal is carried.
    #[test]
    fn an_unconfined_peer_may_signal() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, name) = Peer::arrive(only);

        peer.send(&directed_signal(&name, 2));
        let frame = peer.frame();
        let (signal, _) = message::decode(&frame, 0).expect("decode the signal");
        assert_eq!(signal.kind, message::MessageType::Signal);
        assert_eq!(signal.fields.sender, Some(name.as_str()));
    }

    /// A call the broker could not relay is not left outstanding.
    ///
    /// The record is written BEFORE the queue push, so every path that fails
    /// after it has to undo it. Left in place the entry is a call nobody will
    /// ever answer, and it holds the caller's share of the bound until the
    /// connection ends — and since a relay can fail for reasons a THIRD peer
    /// caused, one peer could otherwise spend another's whole allowance.
    ///
    /// Provoked through re-encoding, which is the one relay failure a test can
    /// cause deterministically: the broker adds a SENDER field, so a legal
    /// message whose header fields sit just under the cap cannot be rebuilt.
    #[test]
    fn a_call_that_was_not_relayed_is_not_left_outstanding() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        // The longest object path this codec accepts in a message with these
        // fields — asked rather than restated, as the re-encoding test does.
        let mut brimful = None;
        for len in (65_000..65_500).rev() {
            let path = format!("/{}", "a".repeat(len));
            let built = message::Builder::method_call(
                crate::wire::Endian::Little,
                &path,
                Some("org.example.Thing"),
                "Do",
            )
            .destination(&name_two)
            .serial(21)
            .encode();
            if let Ok(frame) = built {
                brimful = Some(frame);
                break;
            }
        }
        let brimful = brimful.expect("no path length fits inside the field cap");

        one.send(&brimful);
        let frame = one.frame();
        let (refusal, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );
        assert_eq!(
            bus.pending_replies(),
            0,
            "a call that never reached its callee is still holding a place"
        );

        // And the caller can still use the place it did not spend: a call
        // that CAN be relayed is recorded and delivered as usual.
        one.send(&peer_call(&name_two, 22, "a question that fits"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.kind, message::MessageType::MethodCall);
        assert_eq!(bus.pending_replies(), 1);
    }

    /// A name goes to whoever asks first, and the asking is announced.
    #[test]
    fn a_name_goes_to_whoever_asks_for_it_first() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(
            name_code(&one.answer()),
            (1, Some(2)),
            "not the primary owner"
        );
        // The answer comes first, then the news, in the order `say_hello`
        // uses: what this peer asked about goes ahead of what it did not.
        assert_eq!(
            announced(&one.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );

        // A second asker without DO_NOT_QUEUE waits.
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()), (2, Some(2)), "not queued");
        two.expect_silence();

        // Asking again updates the flags and says which place it holds.
        one.send(&request_name("org.example.Thing", 0, 3));
        assert_eq!(name_code(&one.answer()), (4, Some(3)), "not already owner");
        two.send(&request_name("org.example.Thing", 0, 3));
        assert_eq!(name_code(&two.answer()), (2, Some(3)), "not still queued");
    }

    /// A caller that will not wait is told the name exists.
    #[test]
    fn a_caller_that_will_not_queue_is_told_the_name_exists() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        assert_eq!(name_code(&two.answer()), (3, Some(2)), "not told it exists");
        assert!(
            bus.holds(&name_one, "org.example.Thing"),
            "the refused caller took the name anyway"
        );
    }

    /// A well-known name ROUTES, which is the whole use of holding one.
    ///
    /// And the reply comes back, which is what the previous rung could not
    /// test: it recorded the callee as the connection it RESOLVED rather than
    /// the name the caller wrote, precisely so that a reply from the holder
    /// would still claim its record. Nothing could observe that while only
    /// unique names routed.
    #[test]
    fn a_call_to_a_well_known_name_reaches_its_holder_and_is_answered() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 1);
        let _ = two.frame();

        one.send(&peer_call("org.example.Thing", 5, "a question by name"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.fields.sender, Some(name_one.as_str()));
        assert_eq!(
            call.fields.destination,
            Some("org.example.Thing"),
            "the destination a caller wrote is not rewritten"
        );

        // The holder answers under its UNIQUE name, and the record was
        // written against that, so the answer is carried.
        two.send(&reply_to(&name_one, call.serial, 3));
        let frame = one.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(answer.fields.reply_serial, Some(5));
        assert_eq!(answer.fields.sender, Some(name_two.as_str()));
    }

    /// A caller waiting on a well-known name is told when its holder goes.
    ///
    /// The other half of the same guard: the departure sweep looks for the
    /// departing peer's UNIQUE name, so a call recorded against the written
    /// name would be invisible to it and its caller would wait for ever.
    #[test]
    fn a_call_by_name_is_answered_when_the_holder_departs() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 1);
        let _ = two.frame();

        one.send(&peer_call("org.example.Thing", 7, "a question by name"));
        let _ = two.frame();
        drop(two);

        let frame = one.frame();
        let (told, _) = message::decode(&frame, 0).expect("decode the error");
        assert_eq!(
            told.fields.error_name,
            Some("org.freedesktop.DBus.Error.NoReply")
        );
        assert_eq!(told.fields.reply_serial, Some(7));
    }

    /// Releasing a name hands it to whoever was waiting.
    #[test]
    fn releasing_a_name_advances_the_queue() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);

        one.send(&release_name("org.example.Thing", 3));
        assert_eq!(name_code(&one.answer()), (1, Some(3)), "not released");
        assert_eq!(
            announced(&one.frame()),
            ("NameLost".to_string(), "org.example.Thing".to_string())
        );
        assert_eq!(
            announced(&two.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert!(bus.holds(&name_two, "org.example.Thing"));
        assert!(!bus.holds(&name_one, "org.example.Thing"));

        // And it routes to the new holder.
        one.send(&peer_call("org.example.Thing", 8, "for the new holder"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.fields.sender, Some(name_one.as_str()));
    }

    /// A departing holder hands the name on in the same act as its departure.
    #[test]
    fn a_departing_holder_hands_the_name_on() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);

        drop(one);
        assert_eq!(
            announced(&two.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert!(bus.holds(&name_two, "org.example.Thing"));
    }

    /// A holder that consents may be replaced, and goes to the FRONT of the
    /// queue rather than the back.
    #[test]
    fn a_consenting_holder_is_replaced_and_keeps_its_place() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            2,
        ));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(name_code(&two.answer()), (1, Some(2)), "not the new owner");
        assert_eq!(
            announced(&two.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert_eq!(
            announced(&one.frame()),
            ("NameLost".to_string(), "org.example.Thing".to_string())
        );
        assert!(bus.holds(&name_two, "org.example.Thing"));

        // The displaced holder is still waiting, and at the front: when the
        // replacement leaves, the name comes back to it.
        drop(two);
        assert_eq!(
            announced(&one.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert!(bus.holds(&name_one, "org.example.Thing"));
    }

    /// The other half of "both sides": a holder that CONSENTS is still not
    /// replaced by a caller that did not ask to replace it.
    #[test]
    fn a_caller_that_did_not_ask_to_replace_does_not() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        one.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            2,
        ));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()), (2, Some(2)), "it took the name");
        assert!(
            bus.holds(&name_one, "org.example.Thing"),
            "a consenting holder was replaced by a caller that did not ask"
        );
        one.expect_silence();
    }

    /// A displaced holder goes to the FRONT of the queue, ahead of anyone who
    /// was already waiting.
    ///
    /// Three peers, because with two the front and the back of the queue are
    /// the same place and the rule cannot be told from its opposite.
    #[test]
    fn a_displaced_holder_goes_ahead_of_whoever_was_waiting() {
        let (bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);
        let (mut three, _) = Peer::arrive(third);

        one.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            2,
        ));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        // Two is waiting BEFORE three arrives, so a queue that appended the
        // displaced holder would hand the name to two next.
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);

        three.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(name_code(&three.answer()).0, 1);
        let _ = three.frame();
        assert_eq!(
            announced(&one.frame()),
            ("NameLost".to_string(), "org.example.Thing".to_string())
        );

        drop(three);
        assert_eq!(
            announced(&one.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string()),
            "the name went to whoever asked longest ago rather than back"
        );
        assert!(bus.holds(&name_one, "org.example.Thing"));
        two.expect_silence();
    }

    /// A displaced holder that asked NOT to be queued is not queued.
    ///
    /// The flag says what happens when the name is taken away as well as
    /// whether to wait for it in the first place.
    #[test]
    fn a_displaced_holder_that_will_not_queue_does_not_come_back() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT | crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(name_code(&two.answer()).0, 1);
        let _ = two.frame();
        assert_eq!(
            announced(&one.frame()),
            ("NameLost".to_string(), "org.example.Thing".to_string())
        );

        // And when the new holder goes, the name goes with it rather than
        // back to the peer that said it would not wait.
        drop(two);
        one.expect_silence();
        assert!(!bus.holds(&name_one, "org.example.Thing"));
        assert!(!bus.holds(&name_two, "org.example.Thing"));
    }

    /// Asking again with different flags CHANGES them.
    ///
    /// Nothing pinned this: the one test that re-requested did so with the
    /// same flags it started with, so an implementation that dropped the
    /// update on the floor answered identically.
    #[test]
    fn asking_again_changes_the_flags_it_carries() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        // Held WITHOUT consent to replacement, so a replacement now fails.
        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(name_code(&two.answer()).0, 2, "it was replaced too early");

        // The same peer asks again and now consents.
        one.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            3,
        ));
        assert_eq!(name_code(&one.answer()), (4, Some(3)), "not already owner");

        // Which the next replacement can now use.
        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            4,
        ));
        assert_eq!(
            name_code(&two.answer()),
            (1, Some(4)),
            "the flags never changed"
        );
        assert!(bus.holds(&name_two, "org.example.Thing"));
        assert!(!bus.holds(&name_one, "org.example.Thing"));
    }

    /// A departing connection gives up EVERY name it held, not the first.
    ///
    /// Three at once, because the cleanup removes emptied entries by index
    /// with `swap_remove` — which moves the last entry into the hole — and
    /// with one name that arithmetic cannot be told from its opposite. One of
    /// the three has a peer waiting behind it, so the walk has to both hand a
    /// name on and drop two entries in the same pass.
    #[test]
    fn a_departing_holder_gives_up_every_name_it_held() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        let mut serial = 2u32;
        for name in [
            "org.example.First",
            "org.example.Second",
            "org.example.Third",
        ] {
            one.send(&request_name(name, 0, serial));
            assert_eq!(name_code(&one.answer()).0, 1, "{name} was refused");
            let _ = one.frame();
            serial = serial.saturating_add(1);
        }
        // Two waits behind the middle one only.
        two.send(&request_name("org.example.Second", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);

        drop(one);

        assert_eq!(
            announced(&two.frame()),
            ("NameAcquired".to_string(), "org.example.Second".to_string())
        );
        assert!(bus.holds(&name_two, "org.example.Second"));

        // The other two are nobody's, and can be taken. `DO_NOT_QUEUE`, so an
        // entry that survived its holder would answer `EXISTS` rather than
        // quietly queueing behind a connection that has gone.
        let mut serial = 3u32;
        for name in ["org.example.First", "org.example.Third"] {
            two.send(&request_name(
                name,
                crate::registry::NAME_FLAG_DO_NOT_QUEUE,
                serial,
            ));
            assert_eq!(
                name_code(&two.answer()),
                (1, Some(serial)),
                "{name} outlived the connection that held it"
            );
            let _ = two.frame();
            serial = serial.saturating_add(1);
        }
    }

    /// A handover does not grow the queue past its bound.
    ///
    /// The replacement itself is not refused for want of room — a queue full
    /// of bystanders must not be able to freeze a handover two peers have
    /// agreed on — so what gives way is the courtesy of re-queueing the
    /// displaced holder. The bound holds either way, and the queue's length
    /// is invisible from the wire, so this asks the directory.
    #[test]
    fn a_handover_does_not_grow_the_queue_past_its_bound() {
        let peers = crate::registry::MAX_NAME_QUEUE + 1;
        let (bus, clients) = bus_of(peers);
        let mut arrived: Vec<Peer> = clients
            .into_iter()
            .map(|client| Peer::arrive(client).0)
            .collect();

        // The holder consents, and the queue fills behind it.
        for (which, peer) in arrived.iter_mut().enumerate() {
            if which == crate::registry::MAX_NAME_QUEUE {
                break;
            }
            let flags = if which == 0 {
                crate::registry::NAME_FLAG_ALLOW_REPLACEMENT
            } else {
                0
            };
            peer.send(&request_name("org.example.Thing", flags, 2));
            let expected = if which == 0 { 1 } else { 2 };
            assert_eq!(name_code(&peer.answer()).0, expected, "peer {which}");
        }
        assert_eq!(
            bus.wanting("org.example.Thing"),
            crate::registry::MAX_NAME_QUEUE
        );

        // The last one takes the name from a queue with no room to put the
        // displaced holder back into.
        let Some(last) = arrived.get_mut(crate::registry::MAX_NAME_QUEUE) else {
            panic!("a peer for every place and one more");
        };
        last.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(name_code(&last.answer()).0, 1, "the handover was refused");
        assert!(
            bus.wanting("org.example.Thing") <= crate::registry::MAX_NAME_QUEUE,
            "a handover grew the queue to {}",
            bus.wanting("org.example.Thing")
        );
    }

    /// A WAITING caller's flags are updated too, not only a holder's.
    ///
    /// They matter when it reaches the front: a peer that queued without
    /// consenting to replacement and then changed its mind has to be
    /// replaceable once it holds the name.
    #[test]
    fn asking_again_changes_the_flags_of_a_caller_that_is_waiting() {
        let (bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);
        let (mut three, name_three) = Peer::arrive(third);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        // Two queues WITHOUT consenting, then changes its mind.
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);
        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            3,
        ));
        assert_eq!(name_code(&two.answer()), (2, Some(3)), "not still queued");

        // It reaches the front, carrying the flags it asked for second.
        one.send(&release_name("org.example.Thing", 4));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        assert_eq!(
            announced(&two.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );

        three.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(
            name_code(&three.answer()),
            (1, Some(2)),
            "a waiting caller's change of mind was dropped"
        );
        assert!(bus.holds(&name_three, "org.example.Thing"));
    }

    /// A name given up completely can be taken again.
    ///
    /// The entry has to GO when its queue empties, not linger holding a name
    /// nobody owns: a lingering entry answers `EXISTS` to a caller that will
    /// not queue, and queues a caller that will — behind nobody, for ever.
    #[test]
    fn a_name_given_up_completely_can_be_taken_again() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        one.send(&release_name("org.example.Thing", 3));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        // With DO_NOT_QUEUE, so a lingering entry would answer `EXISTS`
        // rather than quietly queueing behind nobody.
        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        assert_eq!(
            name_code(&two.answer()),
            (1, Some(2)),
            "a name nobody holds was not free"
        );
        assert!(bus.holds(&name_two, "org.example.Thing"));
    }

    /// A departing peer leaves the QUEUE as well as the ownership.
    ///
    /// Otherwise the name is handed to a connection that has gone: it routes
    /// nowhere, the announcement reaches nobody, and the name is held by a
    /// socket that is closed.
    #[test]
    fn a_departing_peer_leaves_the_queue_it_was_waiting_in() {
        let (bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let (mut three, name_three) = Peer::arrive(third);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);

        // The waiter goes before the holder does.
        drop(two);
        // The departure is another thread's work; wait for it rather than
        // assuming it has happened.
        let mut gone = false;
        for _ in 0..200 {
            if bus.route(&name_two).is_none() {
                gone = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(gone, "the waiter never left");

        one.send(&release_name("org.example.Thing", 3));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        // Nobody holds it now, so it is there to be taken.
        three.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        assert_eq!(
            name_code(&three.answer()),
            (1, Some(2)),
            "the name was handed to a connection that had gone"
        );
        assert!(bus.holds(&name_three, "org.example.Thing"));
    }

    /// Replacement needs BOTH sides to agree.
    #[test]
    fn a_holder_that_did_not_consent_is_not_replaced() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            2,
        ));
        assert_eq!(name_code(&two.answer()), (2, Some(2)), "it was replaced");
        assert!(bus.holds(&name_one, "org.example.Thing"));
        one.expect_silence();
    }

    /// Asking again with `DO_NOT_QUEUE` is how a client LEAVES a queue.
    ///
    /// A draft updated the flags of a caller already in the queue and
    /// returned `IN_QUEUE` whatever they said, so a client that changed its
    /// mind stayed down as a future owner and was told `EXISTS` by a broker
    /// that still had it waiting.
    #[test]
    fn asking_again_without_queueing_leaves_the_queue() {
        let (bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);
        let (mut three, name_three) = Peer::arrive(third);

        one.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2);
        three.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&three.answer()).0, 2);

        // Two changes its mind, and is told the name exists rather than that
        // it is still queued.
        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            3,
        ));
        assert_eq!(
            name_code(&two.answer()),
            (3, Some(3)),
            "it stayed in the queue"
        );

        // And it really left: the holder's release goes past it to three.
        one.send(&release_name("org.example.Thing", 4));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();
        assert_eq!(
            announced(&three.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert!(bus.holds(&name_three, "org.example.Thing"));
        two.expect_silence();
    }

    /// A caller already in the queue may still REPLACE a consenting holder.
    ///
    /// A draft answered "still queued" to a client that had queued and then
    /// asked again with `REPLACE_EXISTING`, leaving it waiting on a holder
    /// that had agreed to be replaced.
    #[test]
    fn a_queued_caller_may_still_replace_a_consenting_holder() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            2,
        ));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 2, "not queued to begin with");

        two.send(&request_name(
            "org.example.Thing",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            3,
        ));
        assert_eq!(
            name_code(&two.answer()),
            (1, Some(3)),
            "a queued caller could not take a name offered to it"
        );
        assert!(bus.holds(&name_two, "org.example.Thing"));
        assert_eq!(
            announced(&two.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert_eq!(
            announced(&one.frame()),
            ("NameLost".to_string(), "org.example.Thing".to_string())
        );
        // And it is in the queue ONCE: when the new holder goes, the name
        // comes back to the peer that consented, not to a stale second copy
        // of the peer that took it.
        drop(two);
        assert_eq!(
            announced(&one.frame()),
            ("NameAcquired".to_string(), "org.example.Thing".to_string())
        );
        assert!(bus.holds(&name_one, "org.example.Thing"));
    }

    /// The per-connection bound is charged when a name is TAKEN as well as
    /// when it is queued for.
    ///
    /// A draft checked it only on the queueing path, so a peer at its bound
    /// could go on collecting names by displacing consenting owners.
    #[test]
    fn taking_a_name_from_its_holder_is_charged_to_the_bound() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, name_one) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        // Two fills its allowance with names of its own.
        let mut serial = 2u32;
        for which in 0..crate::registry::MAX_NAMES_PER_CONNECTION {
            two.send(&request_name(&format!("org.example.N{which}"), 0, serial));
            assert_eq!(name_code(&two.answer()).0, 1);
            let _ = two.frame();
            serial = serial.saturating_add(1);
        }

        // One offers a name up.
        one.send(&request_name(
            "org.example.Offered",
            crate::registry::NAME_FLAG_ALLOW_REPLACEMENT,
            2,
        ));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        two.send(&request_name(
            "org.example.Offered",
            crate::registry::NAME_FLAG_REPLACE_EXISTING,
            serial,
        ));
        assert_eq!(
            name_code(&two.answer()),
            (3, Some(serial)),
            "the bound did not hold against a replacement"
        );
        assert!(
            bus.holds(&name_one, "org.example.Offered"),
            "a peer at its bound took another name anyway"
        );
        one.expect_silence();
    }

    /// `ReleaseName`'s three answers.
    #[test]
    fn releasing_says_which_of_the_three_things_happened() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, _) = Peer::arrive(second);

        // Nobody holds it.
        one.send(&release_name("org.example.Nothing", 2));
        assert_eq!(name_code(&one.answer()), (2, Some(2)), "not non-existent");

        one.send(&request_name("org.example.Thing", 0, 3));
        assert_eq!(name_code(&one.answer()).0, 1);
        let _ = one.frame();

        // Somebody holds it and it is not this caller.
        two.send(&release_name("org.example.Thing", 4));
        assert_eq!(name_code(&two.answer()), (3, Some(4)), "not refused");

        // A caller that was only WAITING releases too: it no longer wants it.
        two.send(&request_name("org.example.Thing", 0, 5));
        assert_eq!(name_code(&two.answer()).0, 2);
        two.send(&release_name("org.example.Thing", 6));
        assert_eq!(
            name_code(&two.answer()),
            (1, Some(6)),
            "a waiter cannot leave"
        );
        // And leaving the queue is not a handover: the holder keeps it and is
        // told nothing.
        one.expect_silence();
    }

    /// `NO_REPLY_EXPECTED` withdraws the REPLY, not the work.
    ///
    /// Both of these CHANGE something, so they sit above the gate that answers
    /// nothing to a caller that is not waiting. A draft left them below it and
    /// silently did nothing at all — the same shape of mistake the jail
    /// registration made, and caught the same way: by reading the effect
    /// rather than the wire, since a call that wants no reply has no wire to
    /// read.
    #[test]
    fn a_name_call_that_wants_no_reply_is_still_performed() {
        let (bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, name) = Peer::arrive(only);

        fn quiet(member: &str, serial: u32) -> message::Builder<'_> {
            message::Builder::method_call(
                crate::wire::Endian::Little,
                BUS_PATH,
                Some(BUS_NAME),
                member,
            )
            .destination(BUS_NAME)
            .flags(message::FLAG_NO_REPLY_EXPECTED)
            .serial(serial)
        }

        let taken = quiet("RequestName", 2)
            .body("su", |writer| {
                writer.string("org.example.Quiet")?;
                writer.uint32(0);
                Ok(())
            })
            .expect("body")
            .encode()
            .expect("encode");
        peer.send(&taken);

        // No reply — but the announcement still comes, and the directory
        // agrees.
        assert_eq!(
            announced(&peer.frame()),
            ("NameAcquired".to_string(), "org.example.Quiet".to_string())
        );
        assert!(
            bus.holds(&name, "org.example.Quiet"),
            "a quiet RequestName did nothing"
        );

        let given = quiet("ReleaseName", 3)
            .body("s", |writer| writer.string("org.example.Quiet"))
            .expect("body")
            .encode()
            .expect("encode");
        peer.send(&given);
        assert_eq!(
            announced(&peer.frame()),
            ("NameLost".to_string(), "org.example.Quiet".to_string())
        );
        assert!(
            !bus.holds(&name, "org.example.Quiet"),
            "a quiet ReleaseName did nothing"
        );

        // And a quiet call with the WRONG arguments earns no error, because
        // the caller said it is not listening for one.
        let malformed = quiet("RequestName", 4)
            .body("s", |writer| writer.string("org.example.Quiet"))
            .expect("body")
            .encode()
            .expect("encode");
        peer.send(&malformed);
        peer.expect_silence();
        assert!(!bus.holds(&name, "org.example.Quiet"));
    }

    /// A reserved name is refused to everyone, including a caller this design
    /// otherwise leaves unrestricted.
    #[test]
    fn a_reserved_name_is_refused_to_an_unconfined_caller() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let mut serial = 2u32;
        for name in [
            "org.freedesktop.DBus",
            "org.freedesktop.portal.Desktop",
            "org.freedesktop.impl.portal.Access",
        ] {
            peer.send(&request_name(name, 0, serial));
            let frame = peer.frame();
            let (refusal, _) = message::decode(&frame, 0).expect("decode");
            assert_eq!(
                refusal.fields.error_name,
                Some("org.freedesktop.DBus.Error.AccessDenied"),
                "{name} was not refused"
            );
            assert_eq!(refusal.fields.reply_serial, Some(serial));
            serial = serial.saturating_add(1);
        }
    }

    /// The reservation has one narrow crossing: a root-issued record naming
    /// this exact process and service. A confined connection from the same
    /// process still cannot borrow it, which pins both halves of the gate.
    #[test]
    fn only_the_activated_unconfined_process_claims_a_portal_name() {
        if !pidfd_available() {
            return;
        }
        let (bus, free, jailed) = mixed_bus();
        let pid = i32::try_from(std::process::id()).expect("a pid fits");
        let Reading::Of(stat) = RealProcfs.stat(pid) else {
            panic!("this process has a /proc entry");
        };
        bus.activate_portal_for_test(
            Caller {
                pid,
                starttime: stat.starttime,
            },
            vec!["org.freedesktop.portal.Desktop".to_string()],
        )
        .expect("activate the portal");
        let (mut portal, portal_unique) = Peer::arrive(free);
        let (mut app, app_unique) = Peer::arrive(jailed);

        portal.send(&request_name(
            "org.freedesktop.portal.Desktop",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        assert_eq!(name_code(&portal.answer()), (1, Some(2)));
        let _acquired = portal.frame();
        assert!(bus.holds(&portal_unique, "org.freedesktop.portal.Desktop"));

        app.send(&request_name(
            "org.freedesktop.portal.Desktop",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        let frame = app.answer();
        let (refusal, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied")
        );
        assert!(!bus.holds(&app_unique, "org.freedesktop.portal.Desktop"));
    }

    fn bounded_pipe<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let _ = tx.send(work());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap()
    }

    struct ProxyStop(UnixStream);

    impl Drop for ProxyStop {
        fn drop(&mut self) {
            let _ = self.0.shutdown(std::net::Shutdown::Both);
        }
    }

    #[test]
    #[ignore = "pipe fixture started by the Firefox proxy test"]
    fn native_host_fixture() {
        if std::env::var_os("TD_TEST_FIREFOX_PIPES").is_none() {
            return;
        }
        let mut frame = [0; 4];
        std::io::stdin().read_exact(&mut frame).unwrap();
        std::io::stderr().write_all(&frame).unwrap();
        let _ = std::io::stdin().read(&mut frame);
    }

    fn start_fixture() -> io::Result<std::process::Child> {
        use std::process::{Command, Stdio};
        Command::new(std::env::current_exe()?)
            .env("TD_TEST_FIREFOX_PIPES", "1")
            .args([
                "--exact",
                "transport::tests::native_host_fixture",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    }

    fn proxy_call(index: u32, method: &str) -> message::Builder<'_> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/freedesktop/nativemessagingproxy",
            Some(if method == "GetAll" {
                "org.freedesktop.DBus.Properties"
            } else {
                crate::tabs::SERVICE
            }),
            method,
        )
        .destination(crate::tabs::SERVICE)
        .serial(index)
    }

    fn start_tabs(index: u32, id: &str) -> Vec<u8> {
        proxy_call(index, "Start")
            .body("sssa{sv}", |w| {
                w.string("org.tdlinux.tabs")?;
                w.string(id)?;
                w.string("mozilla")?;
                w.array("{sv}", |_| Ok(()))
            })
            .unwrap()
            .encode()
            .unwrap()
    }

    fn proxy_fixture(
        free: UnixStream,
        uid: Option<u32>,
        miss_disconnect: bool,
    ) -> (
        ProxyStop,
        thread::JoinHandle<Result<String, std::borrow::Cow<'static, str>>>,
    ) {
        let wait = std::time::Duration::from_secs(10);
        let (mut connection, deadline, _) = authenticate_connected(
            free,
            this_uid(),
            wait,
            std::time::Instant::now() + wait,
            true,
        )
        .unwrap();
        let registration = crate::tabs::register(&mut connection, deadline).unwrap();
        if miss_disconnect {
            connection
                .write_all(&match_call(
                    "RemoveMatch",
                    crate::tabs::OWNER_MATCH,
                    u32::MAX,
                ))
                .unwrap();
            loop {
                let frame = probe_frame(&mut connection, deadline).unwrap();
                let (m, _) = message::decode(&frame, 0).unwrap();
                if m.kind == message::MessageType::Signal {
                    continue;
                }
                assert_eq!(m.fields.reply_serial, Some(u32::MAX));
                assert_eq!(m.kind, message::MessageType::MethodReturn);
                break;
            }
        }
        let stop = ProxyStop(connection.try_clone().unwrap());
        (
            stop,
            thread::spawn(move || {
                crate::tabs::serve_connected(connection, registration, || uid, start_fixture)
            }),
        )
    }

    #[test]
    fn firefox_proxy_answers_calls_before_the_name_reply() {
        use crate::wire::Endian::Little;
        let (mut broker, mut client) = UnixStream::pair().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let answer = |serial| {
            message::Builder::method_return(Little, serial)
                .serial(serial)
                .sender(BUS_NAME)
                .destination(":1.42")
        };
        let service = crate::tabs::SERVICE;
        for message in [
            answer(1).body("s", |w| w.string(":1.42")).unwrap(),
            answer(2),
            proxy_call(10, "GetAll")
                .sender(":1.7")
                .body("s", |w| w.string(service))
                .unwrap(),
            proxy_call(11, "Start")
                .sender(":1.7")
                .body("sssa{sv}", |w| {
                    w.string("org.tdlinux.tabs")?;
                    w.string("tabs@tdlinux.org")?;
                    w.string("mozilla")?;
                    w.array("{sv}", |_| Ok(()))
                })
                .unwrap(),
            answer(3)
                .body("u", |w| {
                    w.uint32(1);
                    Ok(())
                })
                .unwrap(),
        ] {
            broker.write_all(&message.encode().unwrap()).unwrap();
        }
        let _registered = crate::tabs::register(&mut client, deadline).unwrap();
        for member in ["Hello", "AddMatch", "RequestName"] {
            let bytes = probe_frame(&mut broker, deadline).unwrap();
            assert_eq!(
                message::decode(&bytes, 0).unwrap().0.fields.member,
                Some(member)
            );
        }
        let version = probe_frame(&mut broker, deadline).unwrap();
        let (reply, _) = message::decode(&version, 0).unwrap();
        assert_eq!(reply.fields.reply_serial, Some(10));
        assert_eq!(reply.fields.signature, Some("a{sv}"));
        let query = probe_frame(&mut broker, deadline).unwrap();
        let (query, _) = message::decode(&query, 0).unwrap();
        assert_eq!(query.fields.member, Some("GetConnectionCredentials"));
        assert_eq!(query.args()[0].as_str(), Some(":1.7"));
    }

    #[test]
    fn firefox_proxy_only_delivers_the_three_pipes_to_the_browser() {
        if !pidfd_available() {
            return;
        }
        use crate::wire::Value;
        let (_bus, free, jailed) = mixed_bus_for("firefox", &[]);
        let (stop, proxy) = proxy_fixture(free, Some(this_uid()), false);
        let (mut browser, _) = Peer::arrive_with_fds(jailed);
        browser.send(&name_query("GetNameOwner", crate::tabs::SERVICE, 2));
        let owner = browser.answer();
        let (reply, _) = message::decode(&owner, 0).unwrap();
        let unique = reply.args()[0].as_str().unwrap();
        browser.send(
            &proxy_call(3, "GetAll")
                .destination(unique)
                .body("s", |w| w.string(crate::tabs::SERVICE))
                .unwrap()
                .encode()
                .unwrap(),
        );
        let frame = browser.answer();
        let (version, _) = message::decode(&frame, 0).unwrap();
        assert_eq!(version.fields.signature, Some("a{sv}"));
        assert!(frame.windows(7).any(|s| s == b"version"));
        browser.send(
            &proxy_call(4, "GetManifest")
                .destination(unique)
                .body("ssa{sv}", |w| {
                    w.string("org.tdlinux.tabs")?;
                    w.string("mozilla")?;
                    w.array("{sv}", |_| Ok(()))
                })
                .unwrap()
                .encode()
                .unwrap(),
        );
        let frame = browser.answer();
        let (manifest, _) = message::decode(&frame, 0).unwrap();
        assert!(manifest.args()[0]
            .as_str()
            .unwrap()
            .contains("tabs@tdlinux.org"));
        browser.send(&start_tabs(5, "other@tdlinux.org"));
        assert_eq!(
            message::decode(&browser.answer(), 0).unwrap().0.kind,
            message::MessageType::Error
        );
        for round in [6, 10] {
            browser.send(&start_tabs(round, "tabs@tdlinux.org"));
            let (frame, pipes) = browser.frames_with_fds(1).pop().unwrap();
            let (reply, _) = message::decode(&frame, pipes.len() as u32).unwrap();
            assert_eq!(reply.kind, message::MessageType::MethodReturn, "{reply:?}");
            let [Value::UnixFd(0), Value::UnixFd(1), Value::UnixFd(2), Value::ObjectPath(handle)] =
                reply.args()
            else {
                panic!("unexpected host shape")
            };
            let [write, read, error]: [OwnedFd; 3] = pipes.try_into().unwrap();
            let mut input = fs::File::from(write);
            let mut output = fs::File::from(read);
            let mut error = fs::File::from(error);
            input.write_all(b"tabs").unwrap();
            let close = |index, path: &str| {
                proxy_call(index, "Close")
                    .body("oa{sv}", |w| {
                        w.object_path(path)?;
                        w.array("{sv}", |_| Ok(()))
                    })
                    .unwrap()
                    .encode()
                    .unwrap()
            };
            browser.send(&close(round + 1, "/wrong"));
            assert_eq!(
                message::decode(&browser.answer(), 0).unwrap().0.kind,
                message::MessageType::Error
            );
            let echoed = bounded_pipe(move || {
                let mut echoed = [0; 4];
                error.read_exact(&mut echoed).unwrap();
                echoed
            });
            assert_eq!(&echoed, b"tabs");
            browser.send(&start_tabs(round + 2, "tabs@tdlinux.org"));
            assert_eq!(
                message::decode(&browser.answer(), 0).unwrap().0.kind,
                message::MessageType::Error
            );
            let assert_eof = move || {
                let mut bytes = Vec::new();
                output.read_to_end(&mut bytes).unwrap();
                assert!(!bytes.is_empty());
            };
            if round == 6 {
                browser.send(&close(round + 3, handle));
                assert_eq!(
                    message::decode(&browser.answer(), 0).unwrap().0.kind,
                    message::MessageType::MethodReturn
                );
                bounded_pipe(assert_eof);
            } else {
                drop(browser);
                bounded_pipe(assert_eof);
                break;
            }
        }
        drop(stop);
        assert!(proxy.join().unwrap().is_err());
    }

    #[test]
    fn firefox_proxy_rejects_unsupported_frames_and_recovers_a_missed_departure() {
        if !pidfd_available() {
            return;
        }
        let (_bus, free, jailed) = mixed_bus_for("firefox", &[]);
        let (stop, proxy) = proxy_fixture(free, Some(this_uid()), true);
        let (mut browser, _) = Peer::arrive_with_fds(jailed);
        let service = crate::tabs::SERVICE;
        let spare = fs::File::open("/dev/null").unwrap();
        browser.send_with_fd(&descriptor_call(service, 2), spare.as_raw_fd());
        browser.send(&peer_call(service, 3, &"x".repeat(70_000)));
        for serial in [2, 3] {
            let frame = browser.answer();
            let (reply, _) = message::decode(&frame, 0).unwrap();
            assert_eq!(reply.fields.reply_serial, Some(serial));
            assert_eq!(
                reply.fields.error_name,
                Some("org.freedesktop.DBus.Error.InvalidArgs")
            );
        }
        browser.send(&start_tabs(4, "tabs@tdlinux.org"));
        let (_, pipes) = browser.frames_with_fds(1).pop().unwrap();
        let [input, output, err]: [OwnedFd; 3] = pipes.try_into().unwrap();
        drop(browser);
        bounded_pipe(move || {
            let mut bytes = Vec::new();
            fs::File::from(output).read_to_end(&mut bytes).unwrap();
        });
        drop((input, err, stop));
        assert!(proxy.join().unwrap().is_err());
    }

    #[test]
    fn firefox_proxy_requires_both_registered_lineage_and_the_assigned_account() {
        if !pidfd_available() {
            return;
        }
        for (application, expected) in [
            ("fixture", Some(this_uid())),
            ("firefox", None),
            ("firefox", Some(this_uid().wrapping_add(1))),
        ] {
            let (_bus, free, jailed) = mixed_bus_for(application, &[]);
            let (stop, proxy) = proxy_fixture(free, expected, false);
            let (mut browser, _) = Peer::arrive_with_fds(jailed);
            browser.send(&start_tabs(2, "tabs@tdlinux.org"));
            let response = browser.answer();
            assert_eq!(
                message::decode(&response, 0).unwrap().0.kind,
                message::MessageType::Error
            );
            drop(stop);
            assert!(proxy.join().unwrap().is_err());
        }
    }

    /// Portal handles are ordinary object paths on one directed conversation:
    /// the application calls the public service, the portal answers with a
    /// Request or Session path, and later signals that path back to the same
    /// application. Drive both forms over the wire so no special-case router
    /// can claim the service name while dropping the handle traffic.
    #[test]
    fn portal_request_and_session_handles_route_end_to_end() {
        if !pidfd_available() {
            return;
        }
        let (bus, free, jailed) = mixed_bus();
        let pid = i32::try_from(std::process::id()).expect("a pid fits");
        let Reading::Of(stat) = RealProcfs.stat(pid) else {
            panic!("this process has a /proc entry");
        };
        bus.activate_portal_for_test(
            Caller {
                pid,
                starttime: stat.starttime,
            },
            vec!["org.freedesktop.portal.Desktop".to_string()],
        )
        .expect("activate the portal");
        let (mut portal, portal_unique) = Peer::arrive(free);
        let (mut app, app_unique) = Peer::arrive(jailed);
        portal.send(&request_name(
            "org.freedesktop.portal.Desktop",
            crate::registry::NAME_FLAG_DO_NOT_QUEUE,
            2,
        ));
        assert_eq!(name_code(&portal.answer()).0, 1);
        let _acquired = portal.frame();

        app.send(&name_query(
            "GetNameOwner",
            "org.freedesktop.portal.Desktop",
            5,
        ));
        let frame = app.answer();
        let (owner, _) = message::decode(&frame, 0).expect("decode GetNameOwner");
        assert_eq!(
            owner.args().first().and_then(crate::wire::Value::as_str),
            Some(portal_unique.as_str())
        );
        app.send(&start_service("org.freedesktop.portal.Desktop", 0, 6));
        assert_eq!(
            name_code(&app.answer()),
            (2, Some(6)),
            "the visible supervised portal was not reported already running"
        );
        for (serial, target) in [
            (7, "org.freedesktop.portal.Desktop"),
            (8, portal_unique.as_str()),
        ] {
            app.send(&name_query("GetConnectionCredentials", target, serial));
            let frame = app.answer();
            let (refusal, _) = message::decode(&frame, 0).expect("decode refusal");
            assert_eq!(
                refusal.fields.error_name,
                Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
                "portal credentials leaked through {target}"
            );
        }
        let direct = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.FileChooser"),
            "OpenFile",
        )
        .destination(&portal_unique)
        .serial(9)
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .encode()
        .expect("encode a call to the portal's unique alias");
        app.send(&direct);
        let frame = portal.frame();
        let (direct, _) = message::decode(&frame, 0).expect("decode the direct call");
        assert_eq!(direct.fields.destination, Some(portal_unique.as_str()));

        let request_path = "/org/freedesktop/portal/desktop/request/1_2/open";
        let open = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.FileChooser"),
            "OpenFile",
        )
        .destination("org.freedesktop.portal.Desktop")
        .serial(10)
        .encode()
        .expect("encode a portal call");
        app.send(&open);
        let frame = portal.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the portal call");
        assert_eq!(call.fields.sender, Some(app_unique.as_str()));
        assert_eq!(
            call.fields.destination,
            Some("org.freedesktop.portal.Desktop")
        );
        let answer = message::Builder::method_return(crate::wire::Endian::Little, call.serial)
            .destination(&app_unique)
            .serial(3)
            .body("o", |writer| writer.object_path(request_path))
            .expect("encode a request handle")
            .encode()
            .expect("encode a portal answer");
        portal.send(&answer);
        let frame = app.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the portal answer");
        assert_eq!(answer.kind, message::MessageType::MethodReturn);
        assert_eq!(answer.fields.reply_serial, Some(10));
        assert_eq!(answer.fields.sender, Some(portal_unique.as_str()));
        assert_eq!(
            answer.args().first().and_then(crate::wire::Value::as_str),
            Some(request_path)
        );

        let response = message::Builder::signal(
            crate::wire::Endian::Little,
            request_path,
            "org.freedesktop.portal.Request",
            "Response",
        )
        .destination(&app_unique)
        .serial(4)
        .body("ua{sv}", |writer| {
            writer.uint32(0);
            writer.array("{sv}", |_| Ok(()))
        })
        .expect("encode a request response")
        .encode()
        .expect("encode a request response");
        portal.send(&response);
        let frame = app.frame();
        let (response, _) = message::decode(&frame, 0).expect("decode the response");
        assert_eq!(response.kind, message::MessageType::Signal);
        assert_eq!(response.fields.path, Some(request_path));
        assert_eq!(response.fields.member, Some("Response"));
        assert_eq!(response.fields.destination, Some(app_unique.as_str()));
        assert_eq!(response.fields.sender, Some(portal_unique.as_str()));

        let session_path = "/org/freedesktop/portal/desktop/session/1_2/shortcuts";
        let create = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.GlobalShortcuts"),
            "CreateSession",
        )
        .destination("org.freedesktop.portal.Desktop")
        .serial(11)
        .encode()
        .expect("encode a session call");
        app.send(&create);
        let frame = portal.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the session call");
        assert_eq!(call.fields.sender, Some(app_unique.as_str()));
        let answer = message::Builder::method_return(crate::wire::Endian::Little, call.serial)
            .destination(&app_unique)
            .serial(5)
            .body("o", |writer| writer.object_path(session_path))
            .expect("encode a session handle")
            .encode()
            .expect("encode a session answer");
        portal.send(&answer);
        let frame = app.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the session answer");
        assert_eq!(answer.fields.reply_serial, Some(11));
        assert_eq!(
            answer.args().first().and_then(crate::wire::Value::as_str),
            Some(session_path)
        );

        let closed = message::Builder::signal(
            crate::wire::Endian::Little,
            session_path,
            "org.freedesktop.portal.Session",
            "Closed",
        )
        .destination(&app_unique)
        .serial(6)
        .encode()
        .expect("encode a session closure");
        portal.send(&closed);
        let frame = app.frame();
        let (closed, _) = message::decode(&frame, 0).expect("decode the session closure");
        assert_eq!(closed.kind, message::MessageType::Signal);
        assert_eq!(closed.fields.path, Some(session_path));
        assert_eq!(closed.fields.member, Some("Closed"));
        assert_eq!(closed.fields.sender, Some(portal_unique.as_str()));
    }

    /// applications/bus.md's default sandboxed policy owns no name.
    #[test]
    fn a_confined_peer_may_own_no_name() {
        if !pidfd_available() {
            return;
        }
        let (bus, mut clients) = confined_bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, name) = Peer::arrive(only);

        peer.send(&request_name("org.example.Thing", 0, 2));
        let frame = peer.frame();
        let (refusal, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied")
        );
        assert!(!bus.holds(&name, "org.example.Thing"));
    }

    /// A confined peer takes the name its permission file granted it.
    ///
    /// applications/packages.md#the-firefox-platform-stop-line's second bullet, on the mixed bus
    /// because a grant is only interesting beside a peer that did not get one: both connections
    /// here are the same process, and what separates them is which of them was accepted while the
    /// instance record existed.
    #[test]
    fn a_confined_peer_takes_the_name_it_was_granted() {
        if !pidfd_available() {
            return;
        }
        let (bus, _free, jailed) = mixed_bus_granting(&["org.mozilla.firefox"]);
        let (mut app, app_name) = Peer::arrive(jailed);

        app.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(
            name_code(&app.answer()),
            (1, Some(2)),
            "a granted name was refused"
        );
        assert!(bus.holds(&app_name, "org.mozilla.firefox"));
        assert_eq!(
            announced(&app.frame()),
            (
                "NameAcquired".to_string(),
                "org.mozilla.firefox".to_string()
            )
        );

        // A grant is one name. Everything else is still applications/bus.md's default.
        app.send(&request_name("org.gnome.Nautilus", 0, 3));
        let frame = app.answer();
        let (refusal, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied"),
            "an ungranted name was taken"
        );
        assert!(!bus.holds(&app_name, "org.gnome.Nautilus"));
    }

    /// A granted name is a name it can give back, and take again.
    ///
    /// `ReleaseName` has no grant of its own to consult — a caller releases
    /// what it holds — so what this pins is that the grant is not consumed by
    /// being used, which a design storing the own-set on the connection and
    /// removing entries as they were claimed would get wrong.
    #[test]
    fn a_granted_name_can_be_given_back_and_taken_again() {
        if !pidfd_available() {
            return;
        }
        let (bus, _free, jailed) = mixed_bus_granting(&["org.mozilla.firefox"]);
        let (mut app, app_name) = Peer::arrive(jailed);

        app.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(name_code(&app.answer()).0, 1);
        let _acquired = app.frame();

        app.send(&release_name("org.mozilla.firefox", 3));
        assert_eq!(name_code(&app.answer()), (1, Some(3)), "released");
        assert!(!bus.holds(&app_name, "org.mozilla.firefox"));
        let _lost = app.frame();

        app.send(&request_name("org.mozilla.firefox", 0, 4));
        assert_eq!(
            name_code(&app.answer()),
            (1, Some(4)),
            "the grant was spent by using it"
        );
        assert!(bus.holds(&app_name, "org.mozilla.firefox"));
    }

    /// The whole point of the grant: the application is reachable BY the name.
    ///
    /// A grant that let a peer hold a name nothing could then address would
    /// discharge the mechanism and none of the purpose, so this drives the
    /// message across the boundary in both directions — an unconfined caller
    /// addressing the sandbox by its well-known name, and the sandbox's reply
    /// getting back. The reply half rests on the pending-reply table rather
    /// than on the talk set, which is what lets a confined peer answer a peer
    /// it may not itself see.
    #[test]
    fn a_granted_name_routes_to_the_application_holding_it() {
        if !pidfd_available() {
            return;
        }
        let (_bus, free, jailed) = mixed_bus_granting(&["org.mozilla.firefox"]);
        let (mut app, app_name) = Peer::arrive(jailed);
        let (mut caller, caller_name) = Peer::arrive(free);

        app.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(name_code(&app.answer()).0, 1);
        let _acquired = app.frame();

        caller.send(&peer_call("org.mozilla.firefox", 7, "over here"));
        let frame = app.frame();
        let (arrived, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(arrived.kind, message::MessageType::MethodCall);
        assert_eq!(
            arrived.fields.sender,
            Some(caller_name.as_str()),
            "the broker's word about who called"
        );
        assert_eq!(
            arrived.fields.destination,
            Some("org.mozilla.firefox"),
            "the destination is the name the caller wrote"
        );
        assert_eq!(
            arrived.args().first().and_then(crate::wire::Value::as_str),
            Some("over here")
        );

        app.send(&reply_to(&caller_name, 7, 2));
        let frame = caller.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the reply");
        assert_eq!(answer.kind, message::MessageType::MethodReturn);
        assert_eq!(answer.fields.reply_serial, Some(7));
        assert_eq!(answer.fields.sender, Some(app_name.as_str()));
    }

    /// applications/bus.md's suffix grant: Firefox's profile-derived remote-control name is
    /// taken under `org.mozilla.firefox.*` and reached by an unconfined
    /// caller, while the bare base stays outside the suffix grant.
    #[test]
    fn a_suffix_grant_takes_and_routes_a_name_under_its_base() {
        if !pidfd_available() {
            return;
        }
        let remote = "org.mozilla.firefox.ZGVmYXVsdC1yZWxlYXNl";
        let (bus, free, jailed) = mixed_bus_granting(&["org.mozilla.firefox.*"]);
        let (mut app, app_name) = Peer::arrive(jailed);
        let (mut caller, _) = Peer::arrive(free);

        app.send(&request_name("org.mozilla.firefox", 0, 2));
        let frame = app.answer();
        let (refusal, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.AccessDenied"),
            "the suffix grant covered its own base"
        );

        app.send(&request_name(remote, 0, 3));
        assert_eq!(name_code(&app.answer()), (1, Some(3)));
        assert!(bus.holds(&app_name, remote));
        let _acquired = app.frame();

        caller.send(&peer_call(remote, 7, "https://example.org/"));
        let frame = app.frame();
        let (arrived, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(arrived.fields.destination, Some(remote));
    }

    #[test]
    fn registration_storage_failure_closes_only_for_missing_slots() {
        if !pidfd_available() {
            return;
        }
        let bus = Bus::new();
        let quota = Quota::new();
        let frame = register_call("fixture", "org.td.One", 2);
        let (request, _) = message::decode(&frame, 0).unwrap();
        for (permits, wants_reply) in [(0, true), (1, false), (1, true)] {
            let instances = Instances::with_storage(permits);
            let (_client, server) = UnixStream::pair().unwrap();
            // Charge the registration, independently of the process
            // ancestry allocations required to identify this peer.
            let peer = Connection::identify(&server, &Instances::new()).unwrap();
            let mut caller = Connection::accept_identified(
                server,
                Guid::new(GUID).unwrap(),
                &quota,
                &bus,
                &instances,
                peer,
            )
            .unwrap();
            caller.unique = Some(":1.1".to_string());
            if permits == 0 {
                assert!(matches!(
                    caller.jail_register(&request, true),
                    Err(Ended::NoGrantMemory)
                ));
                assert_eq!(caller.outbox.frames_pending(), 0);
                assert_eq!(instances.pending_count(), 0);
                continue;
            }
            caller.jail_register(&request, wants_reply).unwrap();
            if !wants_reply {
                assert_eq!(instances.pending_count(), 1);
                assert_eq!(caller.outbox.frames_pending(), 0);
                continue;
            }
            let answer = caller.outbox.take().unwrap();
            caller.outbox.finished(answer.bytes.len(), 0);
            let (reply, _) = message::decode(&answer.bytes, 0).unwrap();
            let token = reply
                .args()
                .first()
                .and_then(crate::wire::Value::as_str)
                .unwrap();
            assert_eq!(token.len(), GUID_LEN);
            // A duplicate and a missing pid are ordinary refusals even
            // when the pending entry used the last registry allowance.
            caller.jail_register(&request, false).unwrap();
            assert_eq!(caller.outbox.frames_pending(), 0);
            caller.jail_register(&request, true).unwrap();
            let refused = caller.outbox.take().unwrap();
            assert_eq!(
                error_of(&refused.bytes).as_deref(),
                Some("td.Jail1.Error.Refused")
            );
            caller.outbox.finished(refused.bytes.len(), 0);
            let complete = |pid| {
                jail_call("Complete", 3, "su", |writer| {
                    writer.string(token)?;
                    writer.uint32(pid);
                    Ok(())
                })
            };
            let missing = complete(0);
            let (missing, _) = message::decode(&missing, 0).unwrap();
            caller.jail_complete(&missing, false).unwrap();
            assert_eq!(caller.outbox.frames_pending(), 0);
            let mut child = waiting_child().unwrap();
            let frame = complete(child.id());
            let (request, _) = message::decode(&frame, 0).unwrap();
            let result = caller.jail_complete(&request, true);
            child.wait().unwrap();
            assert!(matches!(result, Err(Ended::NoGrantMemory)));
            assert_eq!(caller.outbox.frames_pending(), 0);
            assert_eq!(instances.pending_count(), 1);
        }
    }

    #[test]
    fn invalid_grants_need_no_copies_and_silent_refusals_need_no_text() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        caller.unique = Some(":1.1".to_string());
        let prefix = "org.freedesktop.portal.";
        let longest = format!(
            "{prefix}{}",
            "a".repeat(crate::name::MAX_NAME_LEN - prefix.len())
        );
        for (bad, expected) in [
            (longest.as_str(), "td.Jail1.Error.Refused"),
            ("org.freedesktop.DBus", "td.Jail1.Error.Refused"),
            (":1.3", "org.freedesktop.DBus.Error.InvalidArgs"),
        ] {
            let frame = jail_call("Register", 2, "ssasas", |writer| {
                writer.string("fixture")?;
                writer.string("fixture")?;
                writer.array("s", |array| array.string("org.example.Service"))?;
                writer.array("s", |array| {
                    array.string("org.example.First")?;
                    array.string(bad)
                })
            });
            let (request, _) = message::decode(&frame, 0).unwrap();
            // Two list allocations and three names used to precede the
            // diagnostic. No silent refusal needs any of them.
            for permits in (0..=5).rev() {
                caller.admission = Alloc::new(permits);
                caller.jail_register(&request, false).unwrap();
                assert_eq!(caller.outbox.frames_pending(), 0);
            }
            assert_eq!(instances.granted("fixture"), None);
            // Only the error body and its enclosing frame need storage.
            for permits in 0..2 {
                caller.admission = Alloc::new(permits);
                assert!(matches!(
                    caller.jail_register(&request, true),
                    Err(Ended::NoMemory)
                ));
                assert_eq!(caller.outbox.frames_pending(), 0);
                assert_eq!(instances.granted("fixture"), None);
            }
            caller.admission = Alloc::new(2);
            caller.jail_register(&request, true).unwrap();
            assert_eq!(caller.outbox.frames_pending(), 1);
            let refusal = caller.outbox.take().unwrap();
            assert_eq!(error_of(&refusal.bytes).as_deref(), Some(expected));
            if expected == "td.Jail1.Error.Refused" {
                let (reply, _) = message::decode(&refusal.bytes, 0).unwrap();
                let text = format!("{bad:?} is reserved for this broker and the portal");
                assert_eq!(reply.args(), &[crate::wire::Value::Str(&text)]);
            }
            caller.outbox.finished(refusal.bytes.len(), 0);
        }
        caller.admission = Alloc::UNLIMITED;
        let frame = jail_call("Register", 3, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |array| array.string("org.example.Next"))
        });
        let (request, _) = message::decode(&frame, 0).unwrap();
        caller.jail_register(&request, false).unwrap();
        assert_eq!(
            instances.granted("fixture"),
            Some(vec!["org.example.Next".into()])
        );
    }

    #[test]
    fn refused_grant_storage_records_nothing_and_allows_retry() {
        let bus = Bus::new();
        let quota = Quota::new();
        let instances = Instances::new();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut caller =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        let frame = jail_call("Register", 2, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |array| array.string("org.example.Service"))?;
            writer.array("s", |array| array.string("org.mozilla.firefox.*"))
        });
        let (request, _) = message::decode(&frame, 0).unwrap();

        // Refuse each list, name and identifier in turn.
        for permits in 0..6 {
            caller.admission = Alloc::new(permits);
            assert!(matches!(
                caller.jail_register(&request, false),
                Err(Ended::NoGrantMemory)
            ));
            assert_eq!(instances.granted("fixture"), None);
        }

        // A requested token needs both its body and its frame before
        // the registry can publish the pending entry.
        caller.unique = Some(":1.1".to_string());
        for permits in 6..8 {
            caller.admission = Alloc::new(permits);
            let result = caller.jail_register(&request, true);
            assert_eq!(instances.pending_count(), 0);
            assert_eq!(caller.outbox.frames_pending(), 0);
            assert!(matches!(result, Err(Ended::NoMemory)), "{result:?}");
        }
        caller.admission = Alloc::new(6);
        caller.jail_register(&request, false).unwrap();
        assert_eq!(
            instances.granted("fixture"),
            Some(vec!["org.mozilla.firefox.*".into()])
        );
    }

    /// `Register` records a suffix grant and refuses one wider than applications/bus.md admits.
    #[test]
    fn registration_admits_only_a_narrow_suffix_grant() {
        let (mut peer, hear, instances) = registering_peer_watching();
        peer.send(&jail_call("Register", 2, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |array| array.string("org.mozilla.firefox.*"))
        }));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode Register's reply");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(
            instances.granted("fixture"),
            Some(vec!["org.mozilla.firefox.*".to_string()])
        );
        for (serial, wide) in [(3, "org.mozilla.*"), (4, "org.freedesktop.impl.*")] {
            peer.send(&jail_call("Register", serial, "ssasas", |writer| {
                writer.string("other")?;
                writer.string("other")?;
                writer.array("s", |_| Ok(()))?;
                writer.array("s", |array| array.string(wide))
            }));
            let frame = peer.frame();
            let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
            assert_eq!(
                reply.fields.error_name,
                Some("org.freedesktop.DBus.Error.InvalidArgs"),
                "{wide} was recorded"
            );
        }
        assert_eq!(instances.granted("other"), None);
        drop(peer);
        let _ = ended(&hear);
    }

    /// The grant a registration carried is the grant the registry recorded.
    ///
    /// `Register` answers a token and says nothing about what it stored, so
    /// this reads the registry. The two lists are deliberately DIFFERENT: a
    /// registration that recorded its predeclared services as its grant, or
    /// recorded no grant at all, answers exactly the same token, and a test
    /// passing one list twice could not tell either mistake from correct
    /// behaviour.
    #[test]
    fn a_registration_records_the_grant_it_carried_and_not_its_services() {
        let (mut peer, hear, instances) = registering_peer_watching();

        peer.send(&jail_call("Register", 2, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |array| array.string("ca.desrt.dconf"))?;
            writer.array("s", |array| array.string("org.mozilla.firefox"))
        }));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode Register's reply");
        assert_eq!(
            reply.kind,
            message::MessageType::MethodReturn,
            "Register was refused: {:?}",
            reply.fields.error_name
        );
        assert_eq!(
            instances.granted("fixture"),
            Some(vec!["org.mozilla.firefox".to_string()]),
            "the registry recorded the wrong list"
        );
        drop(peer);
        let _ = ended(&hear);
    }

    /// A confined peer can SEE the well-known name it holds.
    ///
    /// The broker sends `NameAcquired` for the name and then has to answer
    /// questions about it consistently. Before the `own` grant reached
    /// `may_see`, this peer was told by `GetNameOwner` that the name it was
    /// holding had no owner, and `ListNames` omitted it — the broker denying
    /// a fact it had just stated. Two reviewers and a probe found it
    /// independently; the argument that settles it is that `BusAccess::Own`
    /// allows `See`, so the permission file had already granted this.
    #[test]
    fn a_confined_peer_sees_and_lists_the_name_it_holds() {
        if !pidfd_available() {
            return;
        }
        let (bus, _free, jailed) = mixed_bus_granting(&["org.mozilla.firefox"]);
        let (mut app, app_name) = Peer::arrive(jailed);

        app.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(name_code(&app.answer()).0, 1);
        assert_eq!(
            announced(&app.frame()),
            (
                "NameAcquired".to_string(),
                "org.mozilla.firefox".to_string()
            )
        );
        assert!(bus.holds(&app_name, "org.mozilla.firefox"));

        // `GetNameOwner` answers with the holder, which is this peer.
        app.send(&name_query("GetNameOwner", "org.mozilla.firefox", 3));
        let frame = app.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.kind,
            message::MessageType::MethodReturn,
            "the holder was told its own name has no owner: {:?}",
            reply.fields.error_name
        );
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_str),
            Some(app_name.as_str())
        );

        // And `ListNames` carries it beside the unique name.
        app.send(&bus_call("ListNames", 4));
        let frame = app.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        let listed: Vec<String> = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .and_then(|seq| seq.values(64).ok())
            .map(|values| {
                values
                    .iter()
                    .filter_map(crate::wire::Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        assert!(listed.contains(&app_name), "its own unique name");
        assert!(
            listed.contains(&"org.mozilla.firefox".to_string()),
            "the name it holds is missing from {listed:?}"
        );

        // A name it was NOT granted stays invisible, so the widening is the
        // grant and not the act of holding something.
        app.send(&name_query("GetNameOwner", "org.gnome.Nautilus", 5));
        let frame = app.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        );
    }

    /// A granted name is ADDRESSABLE by the peers granted it, not only by
    /// unconfined callers.
    ///
    /// `BusAccess::Own` allows `Talk`, so a permission file naming a name has
    /// licensed reaching whoever holds it. Both peers here descend from one
    /// instance and so carry one grant, which is what two windows of an
    /// application look like: the second asks the first to do something, and
    /// before this the broker reported the name absent to it.
    #[test]
    fn a_confined_caller_reaches_a_granted_name_another_peer_holds() {
        if !pidfd_available() {
            return;
        }
        let (_bus, _instances, mut clients) = confined_bus_granting(2, &["org.mozilla.firefox"]);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut holder, holder_name) = Peer::arrive(first);
        let (mut caller, caller_name) = Peer::arrive(second);

        holder.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(name_code(&holder.answer()).0, 1);
        let _acquired = holder.frame();

        caller.send(&peer_call("org.mozilla.firefox", 7, "over here"));
        let frame = holder.frame();
        let (arrived, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(
            arrived.kind,
            message::MessageType::MethodCall,
            "a granted caller was refused: {:?}",
            arrived.fields.error_name
        );
        assert_eq!(arrived.fields.sender, Some(caller_name.as_str()));
        assert_eq!(
            arrived.fields.destination,
            Some("org.mozilla.firefox"),
            "the destination is the name the caller wrote"
        );

        holder.send(&reply_to(&caller_name, 7, 3));
        let frame = caller.frame();
        let (answer, _) = message::decode(&frame, 0).expect("decode the reply");
        assert_eq!(answer.kind, message::MessageType::MethodReturn);
        assert_eq!(answer.fields.reply_serial, Some(7));
        assert_eq!(answer.fields.sender, Some(holder_name.as_str()));
    }

    /// A registration may not grant a reserved name, and the grant that got
    /// past registration would not be honoured either.
    ///
    /// Two refusals, and this covers the first. The second is `may_own`'s and
    /// is pinned in `policy`; neither is the other's spare, because this one
    /// grades an argument that arrived over a socket and that one guards the
    /// point where the name is actually taken.
    #[test]
    fn a_registration_may_not_grant_a_reserved_name() {
        let (mut peer, hear) = registering_peer();

        let mut serial = 2u32;
        for name in [
            "org.freedesktop.DBus",
            "org.freedesktop.portal.Desktop",
            "org.freedesktop.impl.portal.Access",
        ] {
            let owned = name.to_string();
            peer.send(&jail_call("Register", serial, "ssasas", move |writer| {
                writer.string("fixture")?;
                writer.string("fixture")?;
                writer.array("s", |_| Ok(()))?;
                writer.array("s", |array| array.string(&owned))
            }));
            assert_eq!(
                error_of(&peer.frame()).as_deref(),
                Some("td.Jail1.Error.Refused"),
                "{name} was recorded as a grant"
            );
            serial = serial.saturating_add(1);
        }
        drop(peer);
        let _ = ended(&hear);
    }

    /// Seeing a granted name is not asking who holds it.
    ///
    /// The widening that let a granted peer address a granted name went
    /// through `may_see`, which at the time also gated
    /// `GetConnectionUnixUser`,
    /// `GetConnectionUnixProcessID`, `GetConnectionCredentials` and
    /// `td.AppId`. A reviewer pointed out where that lands: two windows of one
    /// application share one grant, so each could have read the other's uid,
    /// host pid and application id — a host pid being the input to exactly the
    /// `/proc` walk applications/portals.md's identity story rests on. `may_ask_credentials` is the
    /// narrower gate that stayed behind, and this is the end-to-end statement
    /// of the difference: the caller below can see the name, list it, and call
    /// it, and is told nothing about the process on the other end.
    #[test]
    fn a_granted_name_does_not_hand_over_its_holders_credentials() {
        if !pidfd_available() {
            return;
        }
        let (_bus, _instances, mut clients) = confined_bus_granting(2, &["org.mozilla.firefox"]);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut holder, holder_name) = Peer::arrive(first);
        let (mut caller, _caller_name) = Peer::arrive(second);

        holder.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(name_code(&holder.answer()).0, 1);
        let _acquired = holder.frame();

        // It is there, and the caller can prove it -- and learns the
        // holder's UNIQUE name doing so, which is the routing fact applications/bus.md grants
        // and the thread this test then has to follow.
        caller.send(&name_query("GetNameOwner", "org.mozilla.firefox", 5));
        let frame = caller.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.fields.error_name, None,
            "the grant no longer makes the name visible, which is the \
             premise this test refuses to extend"
        );
        let unique = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .map(str::to_string)
            .expect("GetNameOwner answers with a unique name");
        assert_eq!(unique, holder_name, "the owner is the peer that took it");

        // And every question about the process behind it is answered the way
        // an absent name is -- asked by the GRANTED name, and asked again by
        // the unique name the answer above just handed over. The second half
        // is the one worth having: a gate that refused only the well-known
        // spelling would be one `GetNameOwner` away from useless, since the
        // caller can always convert one into the other.
        let mut serial = 6u32;
        for query in [
            "GetConnectionUnixUser",
            "GetConnectionUnixProcessID",
            "GetConnectionCredentials",
        ] {
            for target in ["org.mozilla.firefox", unique.as_str()] {
                caller.send(&name_query(query, target, serial));
                let frame = caller.answer();
                let (reply, _) = message::decode(&frame, 0).expect("decode");
                assert_eq!(
                    reply.fields.error_name,
                    Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
                    "{query} told a sandboxed peer about its neighbour, \
                     asked as {target}"
                );
                serial = serial.saturating_add(1);
            }
        }

        // The unique name is addressable while it is the current holder. A
        // portal client resolves the public service and then directs Request
        // and Session traffic to the sender it learned, so the alias is part
        // of routing even though it carries no credential authority.
        caller.send(&peer_call(&unique, serial, "over here"));
        let frame = holder.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            call.fields.destination,
            Some(unique.as_str()),
            "the holder's unique alias did not route"
        );

        holder.send(&release_name("org.mozilla.firefox", 3));
        assert_eq!(name_code(&holder.answer()).0, 1);
        let _lost = holder.frame();
        caller.send(&peer_call(&unique, serial.saturating_add(1), "too late"));
        let frame = caller.answer();
        let (refusal, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.NameHasNoOwner"),
            "the unique alias outlived its well-known name"
        );
    }

    /// The HOLDER of a granted name may ask about that name, because the
    /// answer is itself.
    ///
    /// `policy::may_ask_credentials` compares the target against the caller's
    /// UNIQUE name, and a holder's well-known name is not that -- so the
    /// narrower gate refused a peer asking about a name it was holding. The
    /// broker then answered `NameHasOwner` yes, `GetNameOwner` with the
    /// caller's own `:1.N`, and `GetConnectionUnixUser` with "that name has
    /// no owner": three answers about one name, one contradicting the other
    /// two, delivered to the one peer certain to notice. `dbus-daemon`
    /// answers all three. A reviewer found it by asking what the HOLDER sees
    /// rather than what its neighbour sees.
    ///
    /// Nothing is disclosed by fixing it -- the caller is the subject -- and
    /// the neighbour case above is untouched, which is what the pair of tests
    /// is for.
    #[test]
    fn a_holder_may_ask_about_the_name_it_holds() {
        if !pidfd_available() {
            return;
        }
        let (_bus, _instances, mut clients) = confined_bus_granting(1, &["org.mozilla.firefox"]);
        let only = clients.pop().expect("one client");
        let (mut holder, holder_name) = Peer::arrive(only);

        holder.send(&request_name("org.mozilla.firefox", 0, 2));
        assert_eq!(name_code(&holder.answer()).0, 1);
        let _acquired = holder.frame();

        // The three answers that disagreed.
        holder.send(&name_query("GetNameOwner", "org.mozilla.firefox", 3));
        let frame = holder.answer();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_str),
            Some(holder_name.as_str()),
            "the holder no longer resolves the name it holds"
        );

        let mut serial = 4u32;
        for (query, expected) in [
            ("GetConnectionUnixUser", None),
            // The name is answered about; what is withheld from a confined
            // caller is the pid, which is a different refusal from "no
            // owner" and the one `a_confined_caller_is_told_no_host_pid`
            // pins.
            (
                "GetConnectionUnixProcessID",
                Some("org.freedesktop.DBus.Error.UnixProcessIdUnknown"),
            ),
            ("GetConnectionCredentials", None),
        ] {
            holder.send(&name_query(query, "org.mozilla.firefox", serial));
            let frame = holder.answer();
            let (reply, _) = message::decode(&frame, 0).expect("decode");
            assert_eq!(
                reply.fields.error_name, expected,
                "{query} answered a holder about its OWN held name with the \
                 wrong refusal, or with one where none is due"
            );
            serial = serial.saturating_add(1);
        }

        // And the answer is the holder, not merely non-empty: asking by the
        // well-known name and by its own unique name agree.
        holder.send(&name_query(
            "GetConnectionUnixUser",
            "org.mozilla.firefox",
            serial,
        ));
        let by_name = holder.answer();
        let (by_name, _) = message::decode(&by_name, 0).expect("decode");
        serial = serial.saturating_add(1);
        holder.send(&name_query("GetConnectionUnixUser", &holder_name, serial));
        let by_unique = holder.answer();
        let (by_unique, _) = message::decode(&by_unique, 0).expect("decode");
        assert_eq!(
            by_name.args().first().and_then(crate::wire::Value::as_u32),
            by_unique
                .args()
                .first()
                .and_then(crate::wire::Value::as_u32),
            "the two spellings of one peer answered differently"
        );
    }

    /// The reservation covers the PREDECLARED SERVICES too.
    ///
    /// `services` and `owned` are graded by one iterator over both, and this
    /// is the half a reviewer noticed was missing. Nothing activates a service
    /// yet, so a reserved name recorded there is inert today — which is
    /// precisely why it would be easy to leave unrefused until the rung that
    /// makes it live.
    #[test]
    fn a_registration_may_not_predeclare_a_reserved_service() {
        let (mut peer, hear) = registering_peer();

        let mut serial = 2u32;
        for name in [
            "org.freedesktop.DBus",
            "org.freedesktop.portal",
            "org.freedesktop.impl.portal.Access",
        ] {
            let service = name.to_string();
            peer.send(&jail_call("Register", serial, "ssasas", move |writer| {
                writer.string("fixture")?;
                writer.string("fixture")?;
                writer.array("s", |array| array.string(&service))?;
                writer.array("s", |_| Ok(()))
            }));
            assert_eq!(
                error_of(&peer.frame()).as_deref(),
                Some("td.Jail1.Error.Refused"),
                "{name} was recorded as a predeclared service"
            );
            serial = serial.saturating_add(1);
        }
        drop(peer);
        let _ = ended(&hear);
    }

    /// A granted name is graded the way a service name is.
    ///
    /// The same two mistakes are available: something that is not a bus name
    /// at all, and a UNIQUE name, which is a legal bus name and is the
    /// broker's to hand out. A grant list read with `valid_bus_name` would
    /// admit `:1.7`, and `may_own` would then compare a caller's request
    /// against it.
    #[test]
    fn a_granted_name_must_be_a_well_known_name() {
        let (mut peer, hear) = registering_peer();

        let mut serial = 2u32;
        for name in ["nope", ":1.7", "", "org..double"] {
            let owned = name.to_string();
            peer.send(&jail_call("Register", serial, "ssasas", move |writer| {
                writer.string("fixture")?;
                writer.string("fixture")?;
                writer.array("s", |_| Ok(()))?;
                writer.array("s", |array| array.string(&owned))
            }));
            assert_eq!(
                error_of(&peer.frame()).as_deref(),
                Some("org.freedesktop.DBus.Error.InvalidArgs"),
                "{name:?} was accepted as a grant"
            );
            serial = serial.saturating_add(1);
        }
        drop(peer);
        let _ = ended(&hear);
    }

    /// The grant list is bounded on the wire, not only in the registry.
    ///
    /// `MAX_OWNED_NAMES` is charged by `Instances::open`, but a list longer
    /// than the reader will read is refused before that — and the two limits
    /// are the same number so the refusal is one rule with two enforcement
    /// points rather than a reader that silently truncates.
    #[test]
    fn a_registration_may_not_grant_more_names_than_the_bound() {
        let (mut peer, hear) = registering_peer();

        peer.send(&jail_call("Register", 2, "ssasas", |writer| {
            writer.string("fixture")?;
            writer.string("fixture")?;
            writer.array("s", |_| Ok(()))?;
            writer.array("s", |array| {
                for which in 0..=crate::lineage::MAX_OWNED_NAMES {
                    array.string(&format!("org.example.N{which}"))?;
                }
                Ok(())
            })
        }));
        assert_eq!(
            error_of(&peer.frame()).as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "an oversized grant list was accepted"
        );
        drop(peer);
        let _ = ended(&hear);
    }

    /// `ReleaseName` tells a caller nothing the filter would withhold.
    ///
    /// Its `NON_EXISTENT` and `NOT_OWNER` answers are a two-valued oracle for
    /// "does anybody hold this name", and a draft let any peer ask it about
    /// any name — straight past the filter, and past this file's rule that a
    /// name the caller may not see is reported ABSENT rather than as an error
    /// confirming it exists. A confined caller now gets the same answer for a
    /// name that is held as for one that is not.
    ///
    /// The mixed bus, because the two answers have to differ for a caller
    /// that MAY see the name or the test proves only that the method is
    /// broken.
    #[test]
    fn releasing_a_name_it_may_not_see_tells_a_confined_caller_nothing() {
        if !pidfd_available() {
            return;
        }
        let (bus, free, jailed) = mixed_bus();
        let (mut owner, name_owner) = Peer::arrive(free);
        let (mut confined, _) = Peer::arrive(jailed);

        owner.send(&request_name("org.example.Held", 0, 2));
        assert_eq!(name_code(&owner.answer()).0, 1);
        let _ = owner.frame();
        assert!(bus.holds(&name_owner, "org.example.Held"));

        // Held and unheld are the same answer to a caller that may see
        // neither.
        confined.send(&release_name("org.example.Held", 2));
        let held = name_code(&confined.answer());
        confined.send(&release_name("org.example.NotHeld", 3));
        let unheld = name_code(&confined.answer());
        assert_eq!(
            (held.0, unheld.0),
            (2, 2),
            "a confined caller learned which names are taken"
        );

        // And the name is still held: the refusal did not release it.
        assert!(bus.holds(&name_owner, "org.example.Held"));

        // A caller that MAY see the name is still told the truth, so the
        // answers above are a withholding rather than a method that never
        // works. `NOT_OWNER` for a visible name is the third answer and is
        // covered by `releasing_says_which_of_the_three_things_happened`;
        // what this adds is that the holder can still give its own name up.
        owner.send(&release_name("org.example.Held", 3));
        assert_eq!(
            name_code(&owner.answer()).0,
            1,
            "the holder could not release its own name"
        );
        assert!(!bus.holds(&name_owner, "org.example.Held"));
    }

    /// A unique name is the broker's to hand out, never a peer's to ask for.
    #[test]
    fn a_unique_name_may_not_be_requested() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, name) = Peer::arrive(only);

        for asked in [name.as_str(), ":1.999", "not a name"] {
            peer.send(&request_name(asked, 0, 2));
            let frame = peer.frame();
            let (refusal, _) = message::decode(&frame, 0).expect("decode");
            assert_eq!(
                refusal.fields.error_name,
                Some("org.freedesktop.DBus.Error.InvalidArgs"),
                "{asked} was accepted"
            );
        }
    }

    /// The lookups answer about a well-known name, and about its HOLDER.
    #[test]
    fn the_lookups_answer_about_a_name_and_name_its_holder() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        one.send(&name_query("NameHasOwner", "org.example.Thing", 2));
        let frame = one.frame();
        let (before, _) = message::decode(&frame, 0).expect("decode");
        assert!(
            matches!(before.args().first(), Some(crate::wire::Value::Bool(false))),
            "an unheld name has an owner"
        );

        two.send(&request_name("org.example.Thing", 0, 2));
        assert_eq!(name_code(&two.answer()).0, 1);
        let _ = two.frame();

        one.send(&name_query("NameHasOwner", "org.example.Thing", 3));
        let frame = one.frame();
        let (after, _) = message::decode(&frame, 0).expect("decode");
        assert!(matches!(
            after.args().first(),
            Some(crate::wire::Value::Bool(true))
        ));

        // The OWNER's unique name, not the name that was asked about.
        one.send(&name_query("GetNameOwner", "org.example.Thing", 4));
        let frame = one.frame();
        let (owner, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            owner.args().first().and_then(crate::wire::Value::as_str),
            Some(name_two.as_str())
        );

        one.send(&bus_call("ListNames", 5));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        let listed: Vec<String> = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("an array came back")
            .values(64)
            .expect("read the array")
            .iter()
            .filter_map(crate::wire::Value::as_str)
            .map(str::to_string)
            .collect();
        assert!(
            listed.contains(&"org.example.Thing".to_string()),
            "a held name is missing from ListNames: {listed:?}"
        );
        assert!(listed.contains(&name_two), "{listed:?}");
    }

    /// The queue is bounded, and a caller refused for want of room is told
    /// the same thing a caller that declined to wait is told.
    #[test]
    fn the_owner_queue_is_bounded() {
        let peers = crate::registry::MAX_NAME_QUEUE + 1;
        let (_bus, clients) = bus_of(peers);
        let mut arrived: Vec<Peer> = clients
            .into_iter()
            .map(|client| Peer::arrive(client).0)
            .collect();

        for (which, peer) in arrived.iter_mut().enumerate() {
            peer.send(&request_name("org.example.Thing", 0, 2));
            let expected = if which == 0 {
                1
            } else if which < crate::registry::MAX_NAME_QUEUE {
                2
            } else {
                3
            };
            assert_eq!(
                name_code(&peer.answer()).0,
                expected,
                "peer {which} got the wrong answer"
            );
        }
    }

    /// One connection may not hold more names than its bound.
    #[test]
    fn a_connection_may_not_hold_more_names_than_its_bound() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let mut serial = 2u32;
        for which in 0..crate::registry::MAX_NAMES_PER_CONNECTION {
            peer.send(&request_name(&format!("org.example.N{which}"), 0, serial));
            assert_eq!(name_code(&peer.answer()).0, 1, "name {which} was refused");
            let _ = peer.frame();
            serial = serial.saturating_add(1);
        }
        peer.send(&request_name("org.example.OneTooMany", 0, serial));
        assert_eq!(
            name_code(&peer.answer()),
            (3, Some(serial)),
            "the bound did not hold"
        );
    }

    /// applications/bus.md's bound, charged per CALLER and refused rather than trimmed.
    ///
    /// Trimming an old entry to make room would un-track a call that is still
    /// outstanding, sending its caller back to waiting for ever — the failure
    /// the table exists to remove, reintroduced by the mechanism meant to
    /// bound it.
    ///
    /// Three peers, because two cannot tell a per-caller bound from a global
    /// one: an implementation counting the whole table would pass a test that
    /// only ever fills it from one connection, and one peer could then stop
    /// every other peer on the bus from calling anything.
    #[test]
    fn a_caller_may_not_outrun_the_pending_reply_bound() {
        let (bus, mut clients) = bus_of(3);
        let third = clients.pop().expect("three clients");
        let second = clients.pop().expect("three clients");
        let first = clients.pop().expect("three clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let (mut three, _) = Peer::arrive(third);

        // Two never answers, so every call stays outstanding.
        let mut serial = 2u32;
        for _ in 0..crate::registry::MAX_PENDING_REPLIES {
            one.send(&peer_call(&name_two, serial, "unanswered"));
            let _ = two.frame();
            serial = serial.saturating_add(1);
        }
        assert_eq!(bus.pending_replies(), crate::registry::MAX_PENDING_REPLIES);

        one.send(&peer_call(&name_two, serial, "one too many"));
        let frame = one.frame();
        let (refusal, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(refusal.kind, message::MessageType::Error);
        assert_eq!(
            refusal.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );
        // The refused call was not recorded, and none of the others was
        // dropped to make room for it.
        assert_eq!(bus.pending_replies(), crate::registry::MAX_PENDING_REPLIES);
        two.expect_silence();

        // And ANOTHER caller is unaffected: the bound is one peer's share of
        // the table, not the table.
        three.send(&peer_call(&name_two, 2, "from a caller at nobody's bound"));
        let frame = two.frame();
        let (call, _) = message::decode(&frame, 0).expect("decode the call");
        assert_eq!(call.kind, message::MessageType::MethodCall);
        assert_eq!(
            bus.pending_replies(),
            crate::registry::MAX_PENDING_REPLIES.saturating_add(1),
            "a second caller's call was charged to the first caller's share"
        );
    }

    /// A full BUS does not disconnect whoever calls next. applications/bus.md's remedy is that
    /// the largest consumer goes; a draft ran it only on the routing path and
    /// turned a bus overflow into `Ended::Failed` everywhere else, which made
    /// the ceiling a weapon aimed at every peer except the ones responsible.
    #[test]
    fn a_full_bus_relieves_its_largest_consumer_rather_than_the_caller() {
        let (bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        // The four pushes below need the WHOLE budget, and this peer's
        // arrival replies are still charged for it after the peer has read
        // them: an in-flight frame's bytes come back only from the writer's
        // `finished`, once the frame is written AND dropped, because the
        // ceiling bounds live memory rather than queue depth. So the empty bus
        // this test always assumed is waited for rather than presumed.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while bus.queued_bytes() != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "this peer's arrival is still charged {} bytes",
                bus.queued_bytes()
            );
            std::thread::yield_now();
        }

        // Four hoarders fill the whole budget between them. They are not real
        // connections — they do not need to be. What is being tested is what
        // happens to the peer that calls NEXT.
        let mut kept = Vec::new();
        for which in 0..4i32 {
            let (client, server) = UnixStream::pair().expect("socketpair");
            kept.push(client);
            let outbox = bus.outbox_for(server, fresh_share());
            bus.join(&outbox, 1000, 9100 + which).expect("join");
            outbox
                .push(vec![0u8; crate::registry::MAX_OUTGOING_BYTES])
                .expect("push");
        }
        assert_eq!(
            bus.queued_bytes(),
            crate::registry::MAX_OUTGOING_BYTES_TOTAL
        );

        // An ordinary call from an innocent peer. It is answered.
        peer.send(&bus_call("GetId", 2));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.kind,
            message::MessageType::MethodReturn,
            "a full bus disconnected the peer that asked rather than the one holding it"
        );
        assert_eq!(reply.fields.reply_serial, Some(2));
        // And the budget really did come down, so a hoarder went.
        assert!(
            bus.queued_bytes() < crate::registry::MAX_OUTGOING_BYTES_TOTAL,
            "nothing was relieved"
        );
    }

    /// What is already queued survives the connection ending. The last thing a
    /// peer is told is usually WHY it is ending, and a draft threw it away:
    /// `close` cleared the queue on every exit path, so a peer that made a bad
    /// call and then a fatal one got a bare EOF instead of the reply the
    /// broker had already written for it.
    #[test]
    fn the_reply_before_a_fatal_error_still_reaches_the_peer() {
        let (client, hear) = serving();
        let (mut peer, _) = Peer::arrive(client);

        // Both in ONE write, so the reader dispatches the call and then hits
        // the fatal frame without ever going back to the socket in between.
        let mut together = bus_call("GetId", 2);
        together.extend_from_slice(&[0u8; 16]);
        peer.send(&together);

        // The connection is ENDED first, and only then is anything read. A
        // draft read first, which let the test pass whenever the writer
        // happened to be scheduled before the teardown — it detected the
        // regression sometimes, which for a race is the same as not at all.
        // Waiting means the reply has to have survived seal-flush-close, not
        // merely raced it.
        match ended(&hear).ended {
            Ended::Refused(_) => {}
            other => panic!("a malformed frame gave {other:?}"),
        }
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the answer");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(2));
    }

    /// A message type this version does not know is IGNORED, and the same way
    /// whoever it was addressed to. A draft refused it inside the relay, so
    /// the disposition depended on whether the destination happened to exist:
    /// silently dropped for a name nobody owned, a disconnect for a live peer.
    #[test]
    fn an_unknown_message_type_is_ignored_wherever_it_is_addressed() {
        let (bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);
        let _ = &bus;

        // The SAME message to a live peer and to a name nobody owns. Both
        // must be ignored; the draft disconnected for the first and dropped
        // the second, so the disposition turned on a third party.
        for (which, destination) in [name_two.as_str(), ":1.404"].into_iter().enumerate() {
            let serial = 2u32.saturating_add(u32::try_from(which).unwrap_or(0));
            let mut frame = peer_call(destination, serial, "unknown to you");
            // Type 9 is not a type this version knows. The header's type byte
            // is at offset 1, and nothing else about the frame changes.
            if let Some(kind) = frame.get_mut(1) {
                *kind = 9;
            }
            one.send(&frame);
        }
        // Nothing comes back, and the connection is still alive: an ordinary
        // call after them is answered.
        one.send(&bus_call("GetId", 9));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(
            reply.fields.reply_serial,
            Some(9),
            "an unknown type was answered rather than ignored"
        );
        two.expect_silence();
    }

    /// `Hello` honours `NO_REPLY_EXPECTED` like every other method. It still
    /// earns the name, because it changes state, but a draft answered it
    /// regardless, which made it the single method that ignored the flag.
    #[test]
    fn a_hello_that_wants_no_reply_still_earns_a_name() {
        let (bus, mut clients) = bus_of(1);
        let mut client = clients.pop().expect("one client");
        let quiet = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "Hello",
        )
        .destination(BUS_NAME)
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(1)
        .encode()
        .expect("encode");
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&quiet);
        client.write_all(&opening).expect("write");

        let mut peer = Peer {
            stream: client,
            held: Vec::new(),
            lines: 1,
            deferred: Vec::new(),
        };
        // No Hello REPLY — but the name is still announced, because a name
        // gained is announced whether or not the call that gained it was
        // answered, and the directory says the same thing.
        assert_eq!(takes_its_name(&mut peer), ":1.1");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !bus.names().iter().any(|name| name == ":1.1") {
            assert!(deadline > std::time::Instant::now(), "no name was assigned");
            std::thread::yield_now();
        }
        // And the connection is usable, which proves it got past the gate.
        peer.send(&bus_call("GetId", 2));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.fields.reply_serial, Some(2), "the Hello was answered");
    }

    /// The bus's own methods live on ONE object; `Peer` lives on every object.
    /// Without the distinction, a call to some application's path addressed to
    /// the bus name would be answered by the broker as though it were that
    /// application's object.
    #[test]
    fn the_brokers_methods_are_at_the_brokers_path_and_ping_is_everywhere() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let elsewhere = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some(BUS_NAME),
            "ListNames",
        )
        .destination(BUS_NAME)
        .serial(2)
        .encode()
        .expect("encode");
        peer.send(&elsewhere);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.UnknownMethod")
        );

        // `Peer.Ping` is answered wherever it is sent.
        let ping = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some(PEER_INTERFACE),
            "Ping",
        )
        .destination(BUS_NAME)
        .serial(3)
        .encode()
        .expect("encode");
        peer.send(&ping);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(3));
    }

    /// `Hello` is held to the same rule as the rest of the broker's
    /// interface: the broker's name, at the broker's object. One sent to
    /// another path is not this broker's `Hello`, and a connection that sends
    /// it has still not said `Hello` — so it is disconnected, and told why in
    /// those words rather than the "Hello before Hello" a draft reported.
    #[test]
    fn a_hello_at_another_object_is_not_hello() {
        let (mut client, hear) = serving();
        let elsewhere = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/example/Thing",
            Some(BUS_NAME),
            "Hello",
        )
        .destination(BUS_NAME)
        .serial(1)
        .encode()
        .expect("encode");
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&elsewhere);
        client.write_all(&opening).expect("write");
        match ended(&hear).ended {
            Ended::Refused(why) => {
                assert!(why.to_string().contains("before Hello"), "{why}");
                assert!(
                    why.to_string().contains("/org/freedesktop/DBus"),
                    "the reason does not say what was wrong with it: {why}"
                );
            }
            other => panic!("a Hello at another object gave {other:?}"),
        }
    }

    /// A pid of zero is not a process. `SO_PEERCRED` answers 0 for a peer
    /// whose pid does not exist in the reader's namespace, and reporting it
    /// would hand a caller a number that looks like an answer and names
    /// nothing — worse than "no such name", because `/proc/0` fails much later
    /// and somewhere else.
    ///
    /// Pinned on the function rather than through a connection: a test cannot
    /// make a live peer have an unmappable pid, and the rule is worth having
    /// anyway.
    #[test]
    fn a_pid_that_names_nothing_is_not_reported() {
        assert_eq!(usable_pid(42), Some(42));
        assert_eq!(usable_pid(0), None, "pid 0 is not a process");
        assert_eq!(usable_pid(-1), None, "a negative pid is not one");
    }

    /// A message the broker cannot RE-ENCODE is refused, and the sender stays.
    ///
    /// The broker adds a SENDER field, and the cap on an incoming header-field
    /// array is the same number as the cap on an outgoing one — object paths
    /// have no length bound of their own — so a legal message whose fields sit
    /// within a couple of dozen bytes of the ceiling cannot be relayed. A
    /// draft propagated that as a broker FAULT: the sender was torn down with
    /// no reply at all, for a message this broker had itself accepted.
    #[test]
    fn a_message_that_cannot_be_re_encoded_is_refused_not_fatal() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        // The longest object path this codec will accept in a message with
        // these fields — found by asking it, so the test tracks the constant
        // rather than restating it.
        let mut brimful = None;
        for len in (65_000..65_500).rev() {
            let path = format!("/{}", "a".repeat(len));
            let built = message::Builder::method_call(
                crate::wire::Endian::Little,
                &path,
                Some("org.example.Thing"),
                "Do",
            )
            .destination(&name_two)
            .serial(7)
            .encode();
            if let Ok(frame) = built {
                brimful = Some(frame);
                break;
            }
        }
        let brimful = brimful.expect("no path length fits inside the field cap");
        one.send(&brimful);

        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the refusal");
        assert_eq!(
            reply.kind,
            message::MessageType::Error,
            "the sender was not told"
        );
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded")
        );
        assert_eq!(reply.fields.reply_serial, Some(7));

        // The sender is still here — that is the half a draft got wrong.
        one.send(&bus_call("GetId", 8));
        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(8));
        two.expect_silence();
    }

    /// Broadcasts have no error-reply channel, but a relay limit is still not
    /// grounds to tear down a sender whose input passed validation.
    #[test]
    fn a_broadcast_that_cannot_be_re_encoded_is_dropped_not_fatal() {
        let (_bus, mut clients) = bus_of(2);
        let receiving = clients.pop().expect("two clients");
        let sending = clients.pop().expect("two clients");
        let (mut sender, _) = Peer::arrive(sending);
        let (mut recipient, _) = Peer::arrive(receiving);
        recipient.send(&match_call("AddMatch", "type='signal'", 2));
        let _ = recipient.answer();

        let mut brimful = None;
        for len in (65_000..65_500).rev() {
            let path = format!("/{}", "a".repeat(len));
            let built = message::Builder::signal(
                crate::wire::Endian::Little,
                &path,
                "org.example.Thing",
                "Changed",
            )
            .serial(7)
            .encode();
            if let Ok(frame) = built {
                brimful = Some(frame);
                break;
            }
        }
        sender.send(&brimful.expect("no signal path fits inside the field cap"));
        recipient.expect_silence();

        sender.send(&bus_call("GetId", 8));
        let frame = sender.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the later reply");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(8));
    }

    /// A SENDER cannot evict a RECIPIENT by writing at it.
    ///
    /// The per-connection ceiling is one whole maximum message, so two large
    /// messages back to back exceed it however promptly the recipient reads —
    /// the first is still in the writer's hands when the second arrives. A
    /// draft disconnected the recipient for that, and `ListNames` hands every
    /// name to every caller, so one application could walk the bus and evict
    /// every other application two frames at a time, at no cost to itself.
    #[test]
    fn a_sender_cannot_evict_the_peer_it_writes_to() {
        let (_bus, mut clients) = bus_of(2);
        let second = clients.pop().expect("two clients");
        let first = clients.pop().expect("two clients");
        let (mut one, _) = Peer::arrive(first);
        let (mut two, name_two) = Peer::arrive(second);

        // Two of these are over the recipient's ceiling; one is not. The
        // recipient never reads either of them.
        let big = 9 * 1024 * 1024;
        for serial in 1..=2u32 {
            let call = message::Builder::method_call(
                crate::wire::Endian::Little,
                "/org/example/Thing",
                Some("org.example.Thing"),
                "Do",
            )
            .destination(&name_two)
            .serial(serial)
            .body("ay", |writer| {
                writer.array("y", |inner| {
                    inner.append(&vec![0u8; big]);
                    Ok(())
                })
            })
            .expect("body")
            .encode()
            .expect("encode");
            one.send(&call);
        }

        let frame = one.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.LimitsExceeded"),
            "the sender was not the one refused"
        );

        // And the recipient is still THERE — reading proves it, where the
        // directory does not: `close` shuts the socket down without leaving
        // the bus, so a name stays listed for as long as it takes the victim's
        // own thread to notice. A draft of this test asserted on `names()` and
        // so passed against the very behaviour it was written to forbid.
        let frame = two.frame();
        let (got, _) = message::decode(&frame, 0).expect("decode what arrived");
        assert_eq!(got.kind, message::MessageType::MethodCall);
        assert_eq!(
            got.serial, 1,
            "the recipient got something other than the first message"
        );
    }

    /// A bus method checks the SIGNATURE it was called with, not just the
    /// first argument's type. A draft read `args()[0]` and ignored the rest,
    /// so a call with a spare argument, or a no-argument method called with a
    /// body, ran as though it had been called correctly.
    #[test]
    fn a_bus_method_checks_the_signature_it_was_called_with() {
        let (_bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        // A no-argument method, called with one.
        let noisy = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(PEER_INTERFACE),
            "Ping",
        )
        .destination(BUS_NAME)
        .serial(2)
        .body("s", |writer| writer.string("unasked for"))
        .expect("body")
        .encode()
        .expect("encode");
        peer.send(&noisy);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error, "Ping took a body");
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );

        // A one-argument method, called with two.
        let extra = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "GetNameOwner",
        )
        .destination(BUS_NAME)
        .serial(3)
        .body("ss", |writer| {
            writer.string(BUS_NAME)?;
            writer.string("and one more")
        })
        .expect("body")
        .encode()
        .expect("encode");
        peer.send(&extra);
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.kind,
            message::MessageType::Error,
            "a spare argument was ignored"
        );
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );

        // A string that is not a bus name at all.
        peer.send(&name_query("GetNameOwner", "not a bus name", 4));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "a string that cannot be owned was looked up rather than refused"
        );

        // And the connection survives all three.
        peer.send(&bus_call("GetId", 5));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.fields.reply_serial, Some(5));
    }

    /// `Hello` on a foreign INTERFACE is not this broker's `Hello`, on the
    /// same rule that puts the rest of the interface at one object. A draft
    /// checked the destination and the path and left the interface out, so
    /// `org.example.Thing.Hello` earned a unique name.
    #[test]
    fn a_hello_on_a_foreign_interface_is_not_hello() {
        let (mut client, hear) = serving();
        let foreign = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some("org.example.Thing"),
            "Hello",
        )
        .destination(BUS_NAME)
        .serial(1)
        .encode()
        .expect("encode");
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&foreign);
        client.write_all(&opening).expect("write");
        match ended(&hear).ended {
            Ended::Refused(why) => assert!(why.to_string().contains("before Hello"), "{why}"),
            other => panic!("a Hello on a foreign interface gave {other:?}"),
        }
    }

    /// A peer whose pid is not knowable is not a peer that is absent.
    ///
    /// `SO_PEERCRED` answers 0 for a pid that does not exist in the reader's
    /// namespace — the case td's jails will produce. A draft answered
    /// `NameHasNoOwner` for it, which `ListNames` and `GetNameOwner`
    /// contradict one call later, and made `GetConnectionCredentials` throw
    /// away a uid the kernel HAD reported. An absent dictionary entry says
    /// "not known"; a zero says "pid zero"; and "no such name" says something
    /// else entirely.
    ///
    /// A socketpair cannot be made to have such a peer, so the connection is
    /// put into the directory directly. What is under test is the LOOKUP.
    #[test]
    fn a_peer_whose_pid_is_unknown_is_not_a_peer_that_is_absent() {
        let (bus, mut clients) = bus_of(1);
        let only = clients.pop().expect("one client");
        let (mut peer, _) = Peer::arrive(only);

        let (_held, server) = UnixStream::pair().expect("socketpair");
        let outbox = bus.outbox_for(server, fresh_share());
        let placeless = bus.join(&outbox, 1000, 0).expect("join");

        // The name is here.
        peer.send(&name_query("NameHasOwner", &placeless, 2));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);

        // Its uid is knowable.
        peer.send(&name_query("GetConnectionUnixUser", &placeless, 3));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(
            reply.args().first().and_then(crate::wire::Value::as_u32),
            Some(1000)
        );

        // Its pid is not, and that is its own answer.
        peer.send(&name_query("GetConnectionUnixProcessID", &placeless, 4));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::Error);
        assert_eq!(
            reply.fields.error_name,
            Some("org.freedesktop.DBus.Error.UnixProcessIdUnknown"),
            "an unknowable pid was reported as an unknown name"
        );

        // And the dictionary reports what it can rather than nothing.
        peer.send(&name_query("GetConnectionCredentials", &placeless, 5));
        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        let entries = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_seq)
            .expect("a dictionary")
            .values(16)
            .expect("read it");
        let mut keys = Vec::new();
        for entry in &entries {
            let pair = entry
                .as_seq()
                .expect("an entry")
                .values(2)
                .expect("read it");
            if let Some(key) = pair.first().and_then(crate::wire::Value::as_str) {
                keys.push(key.to_string());
            }
        }
        assert!(keys.contains(&"UnixUserID".to_string()), "{keys:?}");
        assert!(
            !keys.contains(&"ProcessID".to_string()),
            "an unknowable pid was reported anyway: {keys:?}"
        );
    }

    /// A name lookup called with one string argument.
    fn name_query(member: &str, name: &str, serial: u32) -> Vec<u8> {
        message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            member,
        )
        .destination(BUS_NAME)
        .serial(serial)
        .body("s", |writer| writer.string(name))
        .expect("body")
        .encode()
        .expect("encode a name query")
    }

    #[test]
    fn the_parent_directory_is_private_and_a_stale_socket_is_replaced() {
        let dir = scratch("dir");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        assert_eq!(bound.path(), path.as_path());
        let mode = fs::metadata(&dir).expect("parent").permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "parent is {mode:o}");

        // Binding again over a socket whose listener is GONE succeeds: the
        // stale one is removed, which is what a restart after an unclean exit
        // needs. The live case is the opposite and is its own test below —
        // this comment named it for a while, which made the pair read as one
        // contradiction rather than two rules.
        drop(bound);
        let again = bind(&path).expect("rebind");
        assert!(again.path().exists());
        drop(again);

        // Something that is not a socket is reported, not deleted.
        fs::remove_file(&path).ok();
        fs::write(&path, b"not a socket").expect("write");
        let refusal = match bind(&path) {
            Ok(_) => panic!("bound over a regular file"),
            Err(error) => error,
        };
        assert_eq!(refusal.kind(), io::ErrorKind::AlreadyExists);
        assert!(path.exists(), "the file was deleted");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_guid_is_thirty_two_hex_digits_and_differs_per_bus() {
        let mut first = [0; GUID_LEN];
        let mut second = [0; GUID_LEN];
        let one = guid_text(&mut first).expect("guid");
        let two = guid_text(&mut second).expect("guid");
        assert_eq!(one.len(), GUID_LEN);
        assert!(one.bytes().all(|byte| byte.is_ascii_hexdigit()), "{one}");
        assert!(Guid::new(one).is_ok(), "{one} is not a guid");
        assert_ne!(one, two, "two buses would claim the same identity");
    }

    /// A kernel that will not give a pidfd leaves the peer UNIDENTIFIED, not
    /// unconfined.
    ///
    /// `ENOPROTOOPT` is what a kernel below 6.5 answers, and the tempting
    /// reading of it is "no jails here, carry on" — which hands full portal
    /// access to every confined process on the machine. There is no way to
    /// provoke this branch on a kernel that has the option, so the mapping is
    /// asserted directly.
    #[test]
    fn a_kernel_that_gives_no_pidfd_leaves_the_peer_unidentified() {
        // ENOPROTOOPT, which is what the option's absence looks like.
        let refusal = io::Error::from_raw_os_error(92);
        match Connection::unidentifiable(&Instances::new(), refusal) {
            Identity::Unknown(why) => {
                assert!(why.contains("pidfd"), "{why}");
                assert!(
                    why.contains("SO_PEERPIDFD") && why.contains("os error 92"),
                    "{why}"
                );
            }
            other => panic!("a missing pidfd resolved {other:?}"),
        }
    }

    /// The socket a reaped peer left behind, staged against the live kernel.
    ///
    /// This is the attack the commit exists for, so it is worth STAGING
    /// rather than describing. A peer connects, exits, and is reaped while
    /// its connection sits in the listen backlog — a delay a real peer
    /// controls by filling that backlog. `SO_PEERCRED` still reports its
    /// number, which the allocator has already taken back; the pidfd reports
    /// that there is no longer a process there.
    ///
    /// Everywhere else this transition is a fixture the author wrote, which
    /// proves the parser agrees with the author rather than with the kernel.
    /// Three reviews said so independently.
    ///
    /// The connector has to be a separate PROCESS, and this crate has no
    /// `fork`: the td-busd roster is three syscalls and `fork` is not one
    /// of them. So the test binary re-runs ITSELF with a filter naming the
    /// ignored helper below. Waiting for that child is what reaps it.
    #[test]
    fn a_peer_reaped_before_accept_is_not_unconfined() {
        let Some(stream) = a_reaped_peers_connection("reaped") else {
            return;
        };

        let credential = sys::peer_credential(&stream).expect("peercred");
        assert!(
            credential.pid > 0,
            "SO_PEERCRED reported no pid for a peer it sampled at connect"
        );

        let Ok(pidfd) = sys::peer_pidfd(&stream) else {
            // A kernel that refuses outright for a reaped peer is the other
            // denial, and accept maps it to the same answer.
            let refused =
                Connection::unidentifiable(&Instances::new(), io::Error::from_raw_os_error(3));
            assert!(matches!(refused, Identity::Unknown(_)));
            return;
        };
        assert_eq!(
            RealProcfs.named_by(pidfd.as_raw_fd()),
            crate::lineage::Named::Reaped,
            "a reaped peer's pidfd still named a live process"
        );
        // The registry is empty, so a walk from `credential.pid` would answer
        // `Unconfined` — full portal access for a connection whose owner is
        // gone and whose number may already be somebody else's.
        let instances = Instances::new();
        match instances.resolve(&RealProcfs, pidfd.as_raw_fd()) {
            Identity::Unknown(why) => assert!(why.contains("reaped"), "{why}"),
            other => panic!("a reaped peer resolved {other:?}"),
        }
    }

    /// A connection whose peer is gone, or `None` where one cannot be staged.
    ///
    /// The connector has to be a separate PROCESS, and this crate has no
    /// `fork`: the td-busd roster is three syscalls and `fork` is not one
    /// of them. So the test binary re-runs ITSELF with a filter naming the
    /// ignored helper below. Waiting for that child is what reaps it, and the
    /// connection it left sits in the backlog until the caller accepts it.
    fn a_reaped_peers_connection(tag: &str) -> Option<UnixStream> {
        if !pidfd_available() {
            return None;
        }
        let path = scratch(tag);
        let listener = UnixListener::bind(&path).ok()?;
        let exe = std::env::current_exe().ok()?;
        let ran = std::process::Command::new(exe)
            .args([
                "--exact",
                "--ignored",
                "--quiet",
                "--test-threads=1",
                REAPED_HELPER,
            ])
            .env(REAPED_SOCKET, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = fs::remove_file(&path);
        let status = ran.ok()?;
        assert!(status.success(), "the helper process did not connect");
        // `status()` waited, so the connector is reaped. Whatever is in the
        // backlog now belongs to a process that does not exist.
        let (stream, _) = listener.accept().expect("the helper's connection");
        Some(stream)
    }

    /// A connection whose owner is gone REGISTERS NOTHING.
    ///
    /// The identity walk stopped trusting `SO_PEERCRED`'s number one commit
    /// ago; the registry went on trusting it, and `Register` is where trusting
    /// it costs something — the number names whoever holds it now, and the
    /// instance's name and services would be recorded against them. The peer
    /// here is genuinely reaped, so the sampled number is stale by
    /// construction, and it is still positive and plausible, which is why the
    /// contrast is asserted rather than described.
    ///
    /// The recycled-number half of the same attack cannot be staged — a test
    /// cannot make the allocator wrap — so it is pinned in `lineage`'s tests
    /// against an injected `/proc`. Between them the two halves cover the pair
    /// this commit adds.
    #[test]
    fn a_reaped_peer_registers_nothing() {
        let Some(stream) = a_reaped_peers_connection("reaped-register") else {
            return;
        };
        let guid = Guid::new(GUID).expect("guid");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let mut connection =
            Connection::accept(stream, guid, &quota, &bus, &instances).expect("accept");

        // The number the registry used to be handed is right there, and it
        // looks like every other pid.
        assert!(
            connection.credential.pid > 0,
            "the sampled number this refusal has to beat was not there"
        );
        assert_eq!(
            connection.caller(&RealProcfs),
            None,
            "a peer that no longer exists was identified as the caller"
        );

        // This connection never said `Hello` and never will: its peer was gone
        // before the socket was accepted. A refusal has to be ADDRESSED, so
        // the name that Hello would have assigned is set here directly —
        // otherwise this arm reports "a reply was built before Hello" and the
        // refusal under test never gets built.
        connection.unique = Some(":1.1".to_string());
        let call = register_call("one", "org.td.One", 2);
        let (message, _) = message::decode(&call, 0).expect("decode a Register");
        connection
            .jail_register(&message, true)
            .expect("the arm ran");

        let frame = connection.outbox.take().expect("a refusal was queued");
        assert_eq!(
            error_of(&frame.bytes).as_deref(),
            Some("td.Jail1.Error.Refused"),
            "a registration was answered for a process that does not exist"
        );
        let (reply, _) = message::decode(&frame.bytes, 0).expect("decode the refusal");
        let why = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .unwrap_or("")
            .to_string();
        assert!(why.contains("could not be identified"), "{why}");
        assert_eq!(
            instances.pending_count(),
            0,
            "a registration was opened for a process that does not exist"
        );
    }

    /// A `/proc` the test drives, because the states this seam has to refuse
    /// are ones no live kernel produces on demand.
    ///
    /// `after_stat` is what the SECOND pidfd read answers, and it is keyed on
    /// a `stat` having happened rather than on a count of pidfd reads. That
    /// distinction is the whole point of the knob: a count says "the second
    /// one" wherever the second one sits, so it cannot tell a read taken after
    /// the `/proc` read from one taken immediately after the first — and the
    /// mutation that deletes the bracket's second read entirely has to fail
    /// this fake, not satisfy it. The same lesson, and the same shape, as
    /// `lineage`'s own table.
    struct Staged {
        first: Named,
        after_stat: Option<Named>,
        stat: Reading,
        read: std::cell::Cell<bool>,
    }

    impl Staged {
        fn new(first: Named, stat: Reading) -> Self {
            Staged {
                first,
                after_stat: None,
                stat,
                read: std::cell::Cell::new(false),
            }
        }

        fn then(mut self, after_stat: Named) -> Self {
            self.after_stat = Some(after_stat);
            self
        }
    }

    fn a_stat(starttime: u64) -> Reading {
        Reading::Of(crate::lineage::Stat { ppid: 1, starttime })
    }

    impl Procfs for Staged {
        fn stat(&self, _pid: i32) -> Reading {
            self.read.set(true);
            self.stat
        }

        fn named_by(&self, _pidfd: std::os::fd::RawFd) -> Named {
            match (self.read.get(), self.after_stat) {
                (true, Some(after)) => after,
                _ => self.first,
            }
        }
    }

    #[test]
    fn the_namespace_reader_refuses_a_full_map_plus_one_byte_then_recovers() {
        let own = fs::File::open("/proc/self/ns/mnt").unwrap();
        let peer = fs::File::open("/proc/self/ns/user").unwrap();
        let mut bytes = [b' '; crate::auth::MAX_UID_MAP_BYTES + 1];
        let extent = b"1000 65537 1\n";
        let full = crate::auth::MAX_UID_MAP_BYTES;
        bytes[full - extent.len()..full].copy_from_slice(extent);
        let read =
            |limit| read_namespace_map(&own, &peer, || Ok(&bytes[..limit]), || peer.metadata());
        assert!(read(full + 1).is_err());
        let PeerUidMap::Extent(map) = read(full).unwrap() else {
            panic!("expected distinct namespaces");
        };
        assert!(PeerIdentity::from_uid_map(65537, map)
            .unwrap()
            .resolves(1000));
    }

    #[test]
    fn uid_map_read_failure_discards_a_valid_prefix_before_the_next_peer() {
        struct FailedTail;
        impl io::Read for FailedTail {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::OutOfMemory.into())
            }
        }

        let instances = Instances::new();
        let mut storage = [0; crate::auth::MAX_UID_MAP_BYTES + 1];
        let (_client, server) = UnixStream::pair().unwrap();
        let uid = sys::peer_credential(&server).unwrap().uid;
        let tail = format!("{uid} 1\n");
        let map = format!("1000 {tail}");
        let refused = Connection::identify_with_map(&server, &instances, |_| {
            let source = io::Read::chain(map.as_bytes(), FailedTail);
            peer_extent(read_map_bytes(&mut storage, source)?)
        })
        .unwrap();
        assert!(matches!(
            refused.identity,
            Identity::Unknown(std::borrow::Cow::Borrowed(_))
        ));
        assert_eq!(refused.admission_key(), AdmissionKey::Unknown);
        assert_eq!(&storage[..map.len()], map.as_bytes());

        let (_next, server) = UnixStream::pair().unwrap();
        let mapped = Connection::identify_with_map(&server, &instances, |_| {
            let source = io::Read::chain(&b"42 "[..], tail.as_bytes());
            peer_extent(read_map_bytes(&mut storage, source)?)
        })
        .unwrap();
        assert!(!mapped.identity.is_unknown());
        assert!(mapped.authentication.resolves(42));
        assert_eq!(mapped.credential.uid, uid);
    }

    #[test]
    fn remapped_broker_refuses_namespace_changes_on_both_read_paths() {
        let peer = fs::File::open("/proc/self/ns/user").unwrap();
        let other = fs::File::open("/proc/self/ns/mnt").unwrap();
        assert_ne!(
            peer.metadata().unwrap().ino(),
            other.metadata().unwrap().ino()
        );
        for own in [&peer, &other] {
            assert!(
                read_namespace_map(own, &peer, || Ok(b"1000 65537 1\n"), || other.metadata(),)
                    .is_err()
            );
            assert!(read_namespace_map(
                own,
                &peer,
                || Ok(b"1000 65537 1\n"),
                || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            )
            .is_err());
        }
        assert!(matches!(
            read_namespace_map(
                &peer,
                &peer,
                || panic!("same namespace reads no map"),
                || peer.metadata()
            )
            .unwrap(),
            PeerUidMap::SameNamespace
        ));
        assert!(read_namespace_map(
            &other,
            &peer,
            || Ok(b"0 0 4294967295\n"),
            || peer.metadata(),
        )
        .is_err());
        assert!(matches!(
            read_namespace_map(
                &other,
                &peer,
                || Ok(b"1000 65537 1\n"),
                || peer.metadata(),
            ).unwrap(),
            PeerUidMap::Extent(bytes) if bytes == b"1000 65537 1\n"
        ));
    }

    #[test]
    fn authentication_maps_a_pinned_peer_but_keeps_its_external_uid() {
        let process = Staged::new(Named::Pid(71), a_stat(1));
        let credential = PeerCredential {
            pid: 71,
            uid: 65537,
            gid: 65537,
        };
        let identity = Connection::peer_authentication(&process, 4, credential, |pid| {
            assert_eq!(pid, 71);
            Ok(PeerUidMap::Extent(b"1000 65537 1\n"))
        })
        .unwrap();
        assert!(identity.resolves(1000));
        assert!(!identity.resolves(65537));
        assert_eq!(identity.credential(), 65537);
        let same = Connection::peer_authentication(&process, 4, credential, |_| {
            Ok(PeerUidMap::SameNamespace)
        })
        .unwrap();
        assert!(same.resolves(65537));
        assert_eq!(same.credential(), 65537);
    }

    #[test]
    fn authentication_refuses_reaping_across_the_uid_map_read() {
        let credential = PeerCredential {
            pid: 71,
            uid: 65537,
            gid: 65537,
        };
        for first in [
            Named::Reaped,
            Named::Unreadable,
            Named::Pid(72),
            Named::Pid(0),
        ] {
            let process = Staged::new(first, a_stat(1));
            assert!(
                Connection::peer_authentication(&process, 4, credential, |_| {
                    panic!("an unpinned peer reached the UID map read")
                })
                .is_err()
            );
        }
        for last in [Named::Reaped, Named::Unreadable, Named::Pid(72)] {
            let process = Staged::new(Named::Pid(71), a_stat(1)).then(last);
            assert!(
                Connection::peer_authentication(&process, 4, credential, |_| {
                    process.read.set(true);
                    Ok(PeerUidMap::Extent(b"1000 65537 1\n"))
                })
                .is_err()
            );
        }
        let changed = Staged::new(Named::Pid(71), a_stat(1)).then(Named::Reaped);
        assert!(
            Connection::peer_authentication(&changed, 4, credential, |_| {
                changed.read.set(true);
                Ok(PeerUidMap::SameNamespace)
            })
            .is_err()
        );
        let process = Staged::new(Named::Pid(71), a_stat(1));
        assert!(
            Connection::peer_authentication(&process, 4, credential, |_| {
                Err(io::Error::from(io::ErrorKind::PermissionDenied).into())
            })
            .is_err()
        );
        assert!(
            Connection::peer_authentication(&process, 4, credential, |_| {
                Ok(PeerUidMap::Extent(b"1000 65538 1\n"))
            })
            .is_err()
        );
    }

    #[test]
    fn uid_map_failure_withholds_identity_in_the_actual_accept_path() {
        let (_client, server) = UnixStream::pair().unwrap();
        let instances = Instances::new();
        let refused = Connection::identify_with_map(&server, &instances, |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied).into())
        })
        .unwrap();
        assert!(matches!(refused.identity, Identity::Unknown(_)));
        assert_eq!(refused.admission_key(), AdmissionKey::Unknown);
        let malformed = Connection::identify_with_map(&server, &instances, |_| {
            Ok(PeerUidMap::Extent(b"not a UID map\n"))
        })
        .unwrap();
        assert!(matches!(malformed.identity, Identity::Unknown(_)));
        let credential = sys::peer_credential(&server).unwrap();
        let map = format!("1000 {} 1\n", credential.uid);
        let mapped = Connection::identify_with_map(&server, &instances, |_| {
            Ok(PeerUidMap::Extent(map.as_bytes()))
        })
        .unwrap();
        assert!(!mapped.identity.is_unknown());
        assert!(mapped.authentication.resolves(1000));
        assert_eq!(mapped.authentication.credential(), credential.uid);
        assert_eq!(mapped.credential.uid, credential.uid);
    }

    #[test]
    fn role_and_registration_modules_do_not_use_external_claim_resolution() {
        for source in [
            include_str!("policy.rs"),
            include_str!("registry.rs"),
            include_str!("lineage.rs"),
        ] {
            assert!(!source.contains(".resolves("));
        }
    }

    #[test]
    fn live_peer_admission_carries_the_kernel_uid_map_to_authentication() {
        let (_client, server) = UnixStream::pair().unwrap();
        let credential = sys::peer_credential(&server).unwrap();
        let identified = Connection::identify(&server, &Instances::new()).unwrap();
        assert!(!identified.identity.is_unknown());
        assert_eq!(identified.authentication.credential(), credential.uid);
        assert!(identified.authentication.resolves(credential.uid));
    }

    struct PortalProcfs {
        supervisor: Caller,
        child: Caller,
        child_parent: i32,
        supervisor_fd: std::cell::Cell<Option<RawFd>>,
        supervisor_alive: std::cell::Cell<bool>,
    }

    impl PortalProcfs {
        fn new(supervisor: Caller, child: Caller, child_parent: i32) -> Self {
            Self {
                supervisor,
                child,
                child_parent,
                supervisor_fd: std::cell::Cell::new(None),
                supervisor_alive: std::cell::Cell::new(true),
            }
        }
    }

    impl Procfs for PortalProcfs {
        fn stat(&self, pid: i32) -> Reading {
            if pid == self.supervisor.pid {
                Reading::Of(crate::lineage::Stat {
                    ppid: 1,
                    starttime: self.supervisor.starttime,
                })
            } else if pid == self.child.pid {
                Reading::Of(crate::lineage::Stat {
                    ppid: self.child_parent,
                    starttime: self.child.starttime,
                })
            } else {
                Reading::Gone
            }
        }

        fn named_by(&self, pidfd: std::os::fd::RawFd) -> Named {
            let supervisor_fd = match self.supervisor_fd.get() {
                Some(supervisor_fd) => supervisor_fd,
                None => {
                    self.supervisor_fd.set(Some(pidfd));
                    pidfd
                }
            };
            if pidfd == supervisor_fd {
                if self.supervisor_alive.get() {
                    Named::Pid(self.supervisor.pid)
                } else {
                    Named::Reaped
                }
            } else {
                Named::Pid(self.child.pid)
            }
        }
    }

    #[test]
    fn portal_revocation_preserves_both_queues_and_the_token_on_refusal() {
        use crate::registry::Requested;

        if !pidfd_available() {
            return;
        }
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let old = Caller {
            pid: 4090,
            starttime: 60,
        };
        let supervisor = Caller {
            pid: 4100,
            starttime: 70,
        };
        let child = Caller {
            pid: 4101,
            starttime: 71,
        };
        let direct = PortalProcfs::new(supervisor, child, supervisor.pid);
        let names = [
            "org.freedesktop.portal.Desktop",
            "org.freedesktop.impl.portal.FileChooser",
        ];
        let grants = || names.into_iter().map(str::to_string).collect();
        bus.activate_portal_for_test(old, grants()).unwrap();
        for name in names {
            for (unique, expected) in [
                (":1.1", Requested::PrimaryOwner),
                (":1.2", Requested::InQueue),
            ] {
                assert!(matches!(
                    bus.request_portal_name(old, unique, name, 0),
                    PortalRequested::Requested(result, _) if result == expected
                ));
            }
        }

        let (_supervisor, server) = UnixStream::pair().unwrap();
        let pidfd = sys::peer_pidfd(&server).unwrap();
        direct.supervisor_fd.set(Some(pidfd.as_raw_fd()));
        bus.prepare_portal(supervisor, pidfd, grants(), GUID)
            .unwrap();
        let bytes = portal_activate(GUID, 2);
        let (activate, _) = message::decode(&bytes, 0).unwrap();
        // One name and the handover vector fit. Refuse the second name.
        for (unique, attempts) in [(":1.3", 2), (":1.4", 4)] {
            let (_client, server) = UnixStream::pair().unwrap();
            let mut connection =
                Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances)
                    .unwrap();
            connection.unique = Some(unique.into());
            connection.credential.uid = 1000;
            bus.allow_directory_growth(attempts);
            let result = connection.portal_activate_using(&activate, true, &direct);
            if attempts == 2 {
                assert!(matches!(result, Err(Ended::NoNameMemory)), "{result:?}");
                assert_eq!(connection.outbox.frames_pending(), 0);
                for name in names {
                    assert!(bus.holds(":1.1", name));
                    assert_eq!(bus.wanting(name), 2);
                    assert!(matches!(
                        bus.request_portal_name(old, ":1.1", name, 0),
                        PortalRequested::Requested(Requested::AlreadyOwner, None)
                    ));
                    assert!(matches!(
                        bus.request_portal_name(child, unique, name, 0),
                        PortalRequested::Unauthorized
                    ));
                }
            } else {
                result.unwrap();
                assert_eq!(connection.outbox.frames_pending(), 1);
                let reply = connection.outbox.take().unwrap();
                assert_eq!(error_of(&reply.bytes), None);
                bus.allow_directory_growth(usize::MAX);
                for name in names {
                    assert_eq!(bus.wanting(name), 0);
                    assert!(matches!(
                        bus.request_portal_name(child, unique, name, 0),
                        PortalRequested::Requested(Requested::PrimaryOwner, Some(_))
                    ));
                }
            }
        }
    }

    /// Preparation is a root capability and activation belongs only to the
    /// direct child returning its token from a separately proved socket. The
    /// injected procfs makes the ancestry and retained-supervisor refusals
    /// deterministic while both connections still supply real pidfds.
    #[test]
    fn portal_activation_requires_root_token_and_a_direct_live_child() {
        if !pidfd_available() {
            return;
        }
        let (supervisor_client, supervisor_server) = UnixStream::pair().expect("socketpair");
        let (child_client, child_server) = UnixStream::pair().expect("socketpair");
        let guid = Guid::new(GUID).expect("guid");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let mut supervisor_connection =
            Connection::accept(supervisor_server, guid, &quota, &bus, &instances)
                .expect("accept the supervisor");
        supervisor_connection.unique = Some(":1.1".to_string());
        let mut child_connection = Connection::accept(child_server, guid, &quota, &bus, &instances)
            .expect("accept the child");
        child_connection.unique = Some(":1.2".to_string());
        let supervisor = Caller {
            pid: 4100,
            starttime: 70,
        };
        let child = Caller {
            pid: 4101,
            starttime: 71,
        };
        let direct = PortalProcfs::new(supervisor, child, supervisor.pid);
        let call = portal_prepare(&["org.freedesktop.portal.Desktop"], 2);
        let (message, _) = message::decode(&call, 0).expect("decode Prepare");

        supervisor_connection.credential.uid = 1000;
        supervisor_connection
            .bus_method(&message, true)
            .expect("the non-root refusal was sent through dispatch");
        let frame = supervisor_connection
            .outbox
            .take()
            .expect("a refusal was queued");
        assert_eq!(
            error_of(&frame.bytes).as_deref(),
            Some("org.freedesktop.DBus.Error.AccessDenied")
        );

        supervisor_connection.credential.uid = 0;
        for (serial, names) in [
            (3, Vec::new()),
            (4, vec!["org.example.NotPortal"]),
            (5, vec!["org.freedesktop.portal"]),
            (
                6,
                vec![
                    "org.freedesktop.portal.Desktop",
                    "org.freedesktop.portal.Desktop",
                ],
            ),
        ] {
            let invalid = portal_prepare(&names, serial);
            let (invalid, _) = message::decode(&invalid, 0).expect("decode Prepare");
            supervisor_connection.admission = Alloc::new(0);
            supervisor_connection
                .portal_prepare_using(&invalid, false, &direct)
                .unwrap();
            assert_eq!(supervisor_connection.outbox.frames_pending(), 0);
            supervisor_connection.admission = Alloc::UNLIMITED;
            supervisor_connection
                .portal_prepare_using(&invalid, true, &direct)
                .expect("the invalid-name refusal was sent");
            let frame = supervisor_connection
                .outbox
                .take()
                .expect("a refusal was queued");
            assert_eq!(
                error_of(&frame.bytes).as_deref(),
                Some("td.Portal1.Error.Refused")
            );
        }

        supervisor_connection
            .portal_prepare_using(&message, true, &direct)
            .expect("the preparation was answered");
        let frame = supervisor_connection
            .outbox
            .take()
            .expect("an answer was queued");
        assert_eq!(error_of(&frame.bytes), None);
        let (answer, _) = message::decode(&frame.bytes, 0).expect("decode Prepare answer");
        let token = answer
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .expect("a token")
            .to_string();

        // A refused replacement must leave the first token usable.
        let replacement = portal_prepare(
            &[
                "org.freedesktop.portal.Settings",
                "org.freedesktop.impl.portal.Secret",
            ],
            7,
        );
        let (replacement, _) = message::decode(&replacement, 0).unwrap();
        for allowance in 0..3 {
            supervisor_connection.admission = Alloc::new(allowance);
            assert!(matches!(
                supervisor_connection.portal_prepare_using(&replacement, true, &direct),
                Err(Ended::NoGrantMemory)
            ));
            assert_eq!(supervisor_connection.outbox.frames_pending(), 0);
        }
        // Three reservations cover the names. Either reply allocation
        // can still fail before the replacement token is published.
        for allowance in 3..5 {
            supervisor_connection.admission = Alloc::new(allowance);
            assert!(matches!(
                supervisor_connection.portal_prepare_using(&replacement, true, &direct),
                Err(Ended::NoMemory)
            ));
            assert_eq!(supervisor_connection.outbox.frames_pending(), 0);
        }
        supervisor_connection.admission = Alloc::UNLIMITED;

        child_connection.credential.uid = 1000;
        let zeros = "0".repeat(GUID_LEN);
        let wrong_token = if token == zeros {
            "1".repeat(GUID_LEN)
        } else {
            zeros
        };
        let wrong = portal_activate(&wrong_token, 2);
        let (wrong, _) = message::decode(&wrong, 0).expect("decode Activate");
        child_connection
            .portal_activate_using(&wrong, true, &direct)
            .expect("the wrong-token refusal was sent");
        let frame = child_connection
            .outbox
            .take()
            .expect("a refusal was queued");
        assert_eq!(
            error_of(&frame.bytes).as_deref(),
            Some("td.Portal1.Error.Refused")
        );
        assert!(matches!(
            bus.request_portal_name(
                child,
                ":1.2",
                "org.freedesktop.portal.Desktop",
                crate::registry::NAME_FLAG_DO_NOT_QUEUE
            ),
            PortalRequested::Unauthorized
        ));

        let activate = portal_activate(&token, 3);
        let (activate, _) = message::decode(&activate, 0).expect("decode Activate");
        child_connection
            .portal_activate_using(&activate, true, &direct)
            .expect("the activation was answered");
        let frame = child_connection
            .outbox
            .take()
            .expect("an answer was queued");
        assert_eq!(error_of(&frame.bytes), None);
        assert!(matches!(
            bus.request_portal_name(
                child,
                ":1.2",
                "org.freedesktop.portal.Desktop",
                crate::registry::NAME_FLAG_DO_NOT_QUEUE
            ),
            PortalRequested::Requested(crate::registry::Requested::PrimaryOwner, Some(_))
        ));

        let reaped = PortalProcfs::new(supervisor, child, supervisor.pid);
        let other = portal_prepare(&["org.freedesktop.impl.portal.FileChooser"], 7);
        let (other, _) = message::decode(&other, 0).expect("decode Prepare");
        supervisor_connection
            .portal_prepare_using(&other, true, &reaped)
            .expect("the replacement preparation was answered");
        let frame = supervisor_connection
            .outbox
            .take()
            .expect("an answer was queued");
        let (answer, _) = message::decode(&frame.bytes, 0).expect("decode Prepare answer");
        let other_token = answer
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .expect("a token")
            .to_string();
        reaped.supervisor_alive.set(false);
        // A fresh Prepare observes a new peer descriptor.
        let gone = PortalProcfs::new(supervisor, child, supervisor.pid);
        gone.supervisor_alive.set(false);
        supervisor_connection.admission = Alloc::new(0);
        supervisor_connection
            .portal_prepare_using(&other, false, &gone)
            .unwrap();
        assert_eq!(supervisor_connection.outbox.frames_pending(), 0);
        supervisor_connection.admission = Alloc::UNLIMITED;
        let other = portal_activate(&other_token, 4);
        let (other, _) = message::decode(&other, 0).expect("decode Activate");
        child_connection
            .portal_activate_using(&other, true, &reaped)
            .expect("the reaped-supervisor refusal was sent");
        let frame = child_connection
            .outbox
            .take()
            .expect("a refusal was queued");
        assert_eq!(
            error_of(&frame.bytes).as_deref(),
            Some("td.Portal1.Error.Refused")
        );
        assert!(matches!(
            bus.request_portal_name(
                child,
                ":1.2",
                "org.freedesktop.impl.portal.FileChooser",
                crate::registry::NAME_FLAG_DO_NOT_QUEUE
            ),
            PortalRequested::Unauthorized
        ));

        let indirect = PortalProcfs::new(supervisor, child, 1);
        let last = portal_prepare(&["org.freedesktop.impl.portal.Secret"], 8);
        let (last, _) = message::decode(&last, 0).expect("decode Prepare");
        supervisor_connection
            .portal_prepare_using(&last, true, &indirect)
            .expect("the indirect preparation was answered");
        let frame = supervisor_connection
            .outbox
            .take()
            .expect("an answer was queued");
        let (answer, _) = message::decode(&frame.bytes, 0).expect("decode Prepare answer");
        let last_token = answer
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .expect("a token");
        let last = portal_activate(last_token, 5);
        let (last, _) = message::decode(&last, 0).expect("decode Activate");
        child_connection
            .portal_activate_using(&last, true, &indirect)
            .expect("the indirect-child refusal was sent");
        let frame = child_connection
            .outbox
            .take()
            .expect("a refusal was queued");
        assert_eq!(
            error_of(&frame.bytes).as_deref(),
            Some("td.Portal1.Error.Refused")
        );
        assert!(matches!(
            bus.request_portal_name(
                child,
                ":1.2",
                "org.freedesktop.impl.portal.Secret",
                crate::registry::NAME_FLAG_DO_NOT_QUEUE
            ),
            PortalRequested::Unauthorized
        ));
        drop(supervisor_client);
        drop(child_client);
    }

    /// Every state in which this seam must prove nothing, against a real
    /// socket whose peer is alive and whose sampled number is CORRECT.
    ///
    /// That last part is what makes the table sharp rather than decorative: a
    /// fallback to `self.credential.pid` would be right about the number in
    /// every row here, and still wrong, because a broker that cannot read its
    /// oracle has no business preferring the value the oracle exists to
    /// qualify.
    #[test]
    fn a_caller_the_broker_cannot_prove_is_not_a_caller() {
        if !pidfd_available() {
            return;
        }
        let (client, server) = UnixStream::pair().expect("socketpair");
        let guid = Guid::new(GUID).expect("guid");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        let me = i32::try_from(std::process::id()).expect("a pid fits");
        assert_eq!(
            connection.credential.pid, me,
            "the number a fallback would have used was not even wrong"
        );

        let cases: [(&str, Staged); 6] = [
            // The oracle cannot be read: EMFILE, or an `fdinfo` this broker
            // does not recognise.
            (
                "an unreadable pidfd",
                Staged::new(Named::Unreadable, a_stat(7)),
            ),
            // ...and it is refused even when the /proc read would succeed,
            // which is the case a fake answering `Unreadable` to BOTH
            // questions cannot distinguish. A mutation lived here.
            (
                "an unreadable pidfd over a readable entry",
                Staged::new(Named::Unreadable, a_stat(7)).then(Named::Pid(me)),
            ),
            // The peer is gone before the walk starts.
            ("a reaped pidfd", Staged::new(Named::Reaped, a_stat(7))),
            // The entry behind a named pid is not there.
            ("no /proc entry", Staged::new(Named::Pid(me), Reading::Gone)),
            (
                "an unreadable /proc entry",
                Staged::new(Named::Pid(me), Reading::Unreadable),
            ),
            // And the bracket's own case: the peer was named, its entry was
            // read, and by the second read it had been reaped -- so the entry
            // that was read may have been somebody else's.
            (
                "reaped during the lookup",
                Staged::new(Named::Pid(me), a_stat(7)).then(Named::Reaped),
            ),
        ];
        for (what, procfs) in cases {
            assert_eq!(connection.caller(&procfs), None, "{what} proved a caller");
        }

        // A pid that CHANGED between the two reads is the same refusal: the
        // number was free in between, so the entry read while it was free
        // describes nobody in particular.
        let moved = Staged::new(Named::Pid(me), a_stat(7)).then(Named::Pid(me + 1));
        assert_eq!(
            connection.caller(&moved),
            None,
            "the bracket accepted a new pid"
        );

        // The control: both reads agree and the entry is readable, so the
        // pair is proved and carries the start time that was read.
        let good = Staged::new(Named::Pid(me), a_stat(7)).then(Named::Pid(me));
        assert_eq!(
            connection.caller(&good),
            Some(Caller {
                pid: me,
                starttime: 7
            })
        );
        drop(client);
    }

    /// The seam against the LIVE kernel, which is the half no fake can prove.
    ///
    /// Every other test of `caller` drives an injected `/proc`, so together
    /// they establish that the code agrees with the fakes. This one
    /// establishes that the fakes are describing the kernel: a socketpair's
    /// peer is this process, so the pair that comes back is one the test can
    /// check rather than merely print.
    #[test]
    fn the_real_proc_path_proves_this_connections_own_peer() {
        if !pidfd_available() {
            return;
        }
        let (client, server) = UnixStream::pair().expect("socketpair");
        let guid = Guid::new(GUID).expect("guid");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        assert_eq!(
            connection.credential.pid,
            i32::try_from(std::process::id()).expect("a pid fits"),
            "the number the fallback would have used was not even the right one"
        );
        // Through the REAL /proc, on a socketpair whose peer is this process:
        // the pair proves out and names us. Every other test of this seam
        // drives an injected `/proc`, so without this one the whole seam could
        // agree with the fakes and disagree with the kernel.
        assert_eq!(
            connection.caller(&RealProcfs).map(|caller| caller.pid),
            Some(i32::try_from(std::process::id()).expect("a pid fits"))
        );
        drop(client);
    }

    /// A connection whose owner is gone COMPLETES nothing either.
    ///
    /// The twin of the test above, and it exists because two reviewers found
    /// the same hole independently: `Complete`'s guard had only a source-level
    /// pin, and a mutation that commented the guard out — or aliased the
    /// sampled credential past it — left all 236 tests passing. `Register`
    /// had the staged test; phase two, which is the call that actually binds
    /// a pid to an instance, had none.
    ///
    /// The token is a fabrication, and that is what makes the assertion
    /// sharp: if the guard is gone the registry answers "no registration is
    /// open under that token", and if it is there the call never reaches the
    /// registry at all.
    #[test]
    fn a_reaped_peer_completes_nothing() {
        let Some(stream) = a_reaped_peers_connection("reaped-complete") else {
            return;
        };
        let guid = Guid::new(GUID).expect("guid");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let mut connection =
            Connection::accept(stream, guid, &quota, &bus, &instances).expect("accept");
        assert!(connection.credential.pid > 0);
        assert_eq!(connection.caller(&RealProcfs), None);

        connection.unique = Some(":1.1".to_string());
        let token = "0123456789abcdef0123456789abcdef".to_string();
        let call = jail_call("Complete", 2, "su", move |writer| {
            writer.string(&token)?;
            writer.uint32(1);
            Ok(())
        });
        let (message, _) = message::decode(&call, 0).expect("decode a Complete");
        connection
            .jail_complete(&message, true)
            .expect("the arm ran");

        let frame = connection.outbox.take().expect("a refusal was queued");
        assert_eq!(
            error_of(&frame.bytes).as_deref(),
            Some("td.Jail1.Error.Refused"),
            "a completion was answered for a process that does not exist"
        );
        let (reply, _) = message::decode(&frame.bytes, 0).expect("decode the refusal");
        let why = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .unwrap_or("")
            .to_string();
        assert!(
            why.contains("could not be identified"),
            "the guard was skipped and the registry answered instead: {why}"
        );
    }

    /// Connect to the socket named in the environment, then exit. A helper
    /// process for the tests above and nothing else; without the variable it
    /// does nothing, so a plain `--ignored` run of the suite is harmless.
    #[test]
    #[ignore = "a helper process for the reaped-peer tests"]
    fn connects_to_the_socket_named_in_the_environment() {
        let Ok(path) = std::env::var(REAPED_SOCKET) else {
            return;
        };
        UnixStream::connect(path).expect("the helper could not connect");
    }

    /// `SO_PEERPIDFD` against the live kernel, which is the half no fixture
    /// can prove: that the option number is the right one, that the kernel
    /// installs a real descriptor for it, and that the descriptor's `fdinfo`
    /// names the process on the other end of the socket.
    ///
    /// A socketpair's peer is this process, so the pid it names is one this
    /// test can check rather than merely print.
    #[test]
    fn the_peers_pidfd_names_the_process_on_the_other_end() {
        if !pidfd_available() {
            return;
        }
        let (client, server) = UnixStream::pair().expect("socketpair");
        let pidfd = sys::peer_pidfd(&server).expect("the kernel gave a pidfd");
        let me = i32::try_from(std::process::id()).expect("a pid fits");
        assert_eq!(
            RealProcfs.named_by(pidfd.as_raw_fd()),
            crate::lineage::Named::Pid(me),
            "the peer's pidfd named some other process"
        );
        // And it agrees with the credential the same socket carries. That is
        // the only cross-check available while both ends are alive: the two
        // can differ ONLY once the peer has been reaped, which is precisely
        // the case the pidfd exists to catch and this test cannot stage.
        assert_eq!(sys::peer_credential(&server).expect("peercred").pid, me);
        drop(client);
    }

    #[test]
    fn a_connection_authenticates_by_the_kernels_uid() {
        let (mut client, hear) = serving();
        let hex: String = this_uid()
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        client
            .write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())
            .expect("write");
        let mut reply = [0u8; 64];
        let read = client.read(&mut reply).expect("read");
        let text = String::from_utf8_lossy(&reply[..read]).to_string();
        assert_eq!(text, format!("OK {GUID}\r\n"), "got {text:?}");
        drop(client);
        let outcome = ended(&hear);
        assert!(matches!(outcome.ended, Ended::PeerLeft), "{outcome:?}");
        // The kernel's answer, and what the connection is charged to.
        assert_eq!(outcome.credential.uid, this_uid());
        assert_eq!(outcome.credential.pid, std::process::id() as i32);
        assert_eq!(outcome.uid, Some(this_uid()));
    }

    /// The claim is checked against what the KERNEL says, not against what the
    /// peer would like to be. A peer on a socketpair is this process, so a
    /// claim of somebody else must be refused however plausible it looks.
    #[test]
    fn a_claim_the_kernel_does_not_support_is_rejected() {
        let (mut client, _hear) = serving();
        let other = this_uid().wrapping_add(1);
        let hex: String = other
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        client
            .write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())
            .expect("write");
        let mut reply = [0u8; 64];
        let read = client.read(&mut reply).expect("read");
        assert_eq!(
            String::from_utf8_lossy(&reply[..read]),
            "REJECTED EXTERNAL\r\n"
        );
    }

    #[test]
    fn a_probe_completes_the_handshake_against_a_real_socket() {
        let dir = scratch("probe");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        let listener = bound.listener().try_clone().expect("clone");
        let served = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let guid = Guid::new(GUID).expect("guid");
            let quota = Quota::new();
            let bus = Bus::new();
            let instances = Instances::new();
            let mut connection =
                Connection::accept(stream, guid, &quota, &bus, &instances).expect("connect");
            connection.serve()
        });
        let summary = probe(&path, this_uid()).expect("probe");
        assert!(summary.contains(GUID), "{summary}");
        let ended = served.join().expect("thread");
        assert!(matches!(ended, Ended::PeerLeft), "{ended:?}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_application_probe_uses_one_authenticated_exact_bus_exchange() {
        let dir = scratch("application-probe");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        let listener = bound.listener().try_clone().expect("clone");
        let served = thread::spawn(move || {
            use std::io::{Read, Write};

            fn line(stream: &mut UnixStream) -> Vec<u8> {
                let mut value = Vec::new();
                while !value.ends_with(b"\r\n") {
                    let mut byte = [0_u8; 1];
                    stream.read_exact(&mut byte).expect("read probe line");
                    value.push(byte[0]);
                    assert!(value.len() <= 128, "probe line exceeded its bound");
                }
                value
            }

            let (mut stream, _) = listener.accept().expect("accept");
            let authentication = line(&mut stream);
            assert_eq!(
                authentication,
                format!("\0AUTH EXTERNAL {}\r\n", uid_hex()).as_bytes()
            );
            stream
                .write_all(format!("OK {GUID}\r\n").as_bytes())
                .expect("answer authentication");
            assert_eq!(line(&mut stream), b"BEGIN\r\n");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let hello_frame = probe_frame(&mut stream, deadline).expect("read Hello");
            let (hello, used) = message::decode(&hello_frame, 0).expect("decode Hello");
            assert_eq!(used, hello_frame.len());
            assert_eq!(
                (
                    hello.kind,
                    hello.serial,
                    hello.fields.path,
                    hello.fields.interface,
                    hello.fields.member,
                    hello.fields.destination,
                ),
                (
                    message::MessageType::MethodCall,
                    1,
                    Some(BUS_PATH),
                    Some(BUS_NAME),
                    Some("Hello"),
                    Some(BUS_NAME),
                )
            );
            let probe_name = ":1.70";
            let reply = message::Builder::method_return(crate::wire::Endian::Little, 1)
                .sender(BUS_NAME)
                .destination(probe_name)
                .serial(1)
                .body("s", |writer| writer.string(probe_name))
                .expect("Hello body")
                .encode()
                .expect("Hello reply");
            stream.write_all(&reply).expect("answer Hello");
            let acquired = message::Builder::signal(
                crate::wire::Endian::Little,
                BUS_PATH,
                BUS_NAME,
                "NameAcquired",
            )
            .sender(BUS_NAME)
            .destination(probe_name)
            .serial(2)
            .body("s", |writer| writer.string(probe_name))
            .expect("NameAcquired body")
            .encode()
            .expect("NameAcquired");
            stream.write_all(&acquired).expect("announce probe name");

            let query_frame = probe_frame(&mut stream, deadline).expect("read ListNames");
            let (query, used) = message::decode(&query_frame, 0).expect("decode ListNames");
            assert_eq!(used, query_frame.len());
            assert_eq!(
                (
                    query.kind,
                    query.serial,
                    query.fields.path,
                    query.fields.interface,
                    query.fields.member,
                    query.fields.destination,
                ),
                (
                    message::MessageType::MethodCall,
                    2,
                    Some(BUS_PATH),
                    Some(BUS_NAME),
                    Some("ListNames"),
                    Some(BUS_NAME),
                )
            );
            assert!(query.args().is_empty());
            let firefox_name = ":1.42";
            let firefox_name_two = ":1.10";
            let answer = message::Builder::method_return(crate::wire::Endian::Little, 2)
                .sender(BUS_NAME)
                .destination(probe_name)
                .serial(3)
                .body("as", |writer| {
                    writer.array("s", |names| {
                        names.string(BUS_NAME)?;
                        // Firefox's real remote-control name has a suffix.
                        // Its broker-authenticated app id is the witness.
                        names.string("org.mozilla.firefox")?;
                        names.string(probe_name)?;
                        names.string(":1.41")?;
                        names.string(firefox_name)?;
                        names.string(firefox_name_two)
                    })
                })
                .expect("names body")
                .encode()
                .expect("ListNames reply");
            stream.write_all(&answer).expect("answer ListNames");

            for (serial, name, credentials, pid) in [
                (3, probe_name, Some(None), 4242),
                // A connection unrelated to Firefox may disappear after
                // ListNames. That race must not invalidate Firefox evidence.
                (4, ":1.41", None, 0),
                (5, firefox_name, Some(Some("firefox")), 4242),
                (6, firefox_name_two, Some(Some("firefox")), 4343),
            ] {
                let frame = probe_frame(&mut stream, deadline).expect("read credentials call");
                let (query, used) = message::decode(&frame, 0).expect("decode credentials call");
                assert_eq!(used, frame.len());
                assert_eq!(query.kind, message::MessageType::MethodCall);
                assert_eq!(query.serial, serial);
                assert_eq!(query.fields.path, Some(BUS_PATH));
                assert_eq!(query.fields.interface, Some(BUS_NAME));
                assert_eq!(query.fields.member, Some("GetConnectionCredentials"));
                assert_eq!(query.fields.destination, Some(BUS_NAME));
                assert_eq!(
                    query.args().first().and_then(crate::wire::Value::as_str),
                    Some(name)
                );
                let answer = match credentials {
                    None => message::Builder::error(
                        crate::wire::Endian::Little,
                        "org.freedesktop.DBus.Error.NameHasNoOwner",
                        serial,
                    )
                    .sender(BUS_NAME)
                    .destination(probe_name)
                    .serial(serial.saturating_add(1))
                    .body("s", |writer| {
                        writer.string("no such connection on this bus")
                    })
                    .expect("departure body")
                    .encode()
                    .expect("departure reply"),
                    Some(app_id) => {
                        message::Builder::method_return(crate::wire::Endian::Little, serial)
                            .sender(BUS_NAME)
                            .destination(probe_name)
                            .serial(serial.saturating_add(1))
                            .body("a{sv}", |writer| {
                                writer.array("{sv}", |entries| {
                                    entries.dict_entry(|entry| {
                                        entry.string("UnixUserID")?;
                                        entry.variant("u", |value| {
                                            value.uint32(if app_id == Some("firefox") {
                                                65536
                                            } else {
                                                this_uid()
                                            });
                                            Ok(())
                                        })
                                    })?;
                                    entries.dict_entry(|entry| {
                                        entry.string("ProcessID")?;
                                        entry.variant("u", |value| {
                                            value.uint32(pid);
                                            Ok(())
                                        })
                                    })?;
                                    if let Some(app_id) = app_id {
                                        entries.dict_entry(|entry| {
                                            entry.string("td.AppId")?;
                                            entry.variant("s", |value| value.string(app_id))
                                        })?;
                                    }
                                    Ok(())
                                })
                            })
                            .expect("credentials body")
                            .encode()
                            .expect("credentials reply")
                    }
                };
                stream.write_all(&answer).expect("answer credentials call");
            }
        });

        assert_eq!(
            probe_application_within(
                &path,
                this_uid(),
                65536,
                "firefox",
                std::time::Duration::from_secs(5),
            )
            .expect("application probe"),
            format!("guid={GUID} application=firefox connections=:1.10/4343,:1.42/4242")
        );
        served.join().expect("server thread");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_application_probe_separates_human_observer_from_assigned_subject() {
        let policy = crate::app_policy::Policy::from_tables(
            "td-bus-applications-v2\t1000\nfirefox\tservice\torg.mozilla.firefox\nmail\tservice\t\n",
            "td-accounts-v1\napplication\tfirefox\t65536\napplication\tmail\t65537\n",
        )
        .unwrap();
        assert_eq!(
            application_probe_subject(&policy, 1000, "firefox").unwrap(),
            65536
        );
        for observer in [0, 991, 1001, 65536, 65537] {
            assert!(application_probe_subject(&policy, observer, "firefox").is_err());
        }
        assert!(application_probe_subject(&policy, 1000, "missing").is_err());
        for uid in [0, 1000, 65537] {
            let credentials = ProbeCredentials {
                uid,
                pid: Some(42),
                app_id: Some("firefox"),
            };
            assert!(probe_application_connection(":1.42", &credentials, 65536, "firefox").is_err());
        }
        let credentials = ProbeCredentials {
            uid: 65536,
            pid: Some(42),
            app_id: Some("firefox"),
        };
        assert_eq!(
            probe_application_connection(":1.42", &credentials, 65536, "firefox").unwrap(),
            Some((":1.42".into(), 42))
        );
    }

    #[test]
    fn the_application_probe_refuses_ids_outside_the_td_grammar() {
        let error = probe_application_within(
            Path::new("/not/contacted"),
            this_uid(),
            65536,
            "-not-an-app",
            std::time::Duration::from_millis(1),
        )
        .expect_err("invalid application id was accepted");
        assert!(error.contains("valid td application id"), "{error}");
    }

    #[test]
    fn the_application_probe_bounds_and_validates_listed_names() {
        use std::io::Write;

        fn reply(names: &[String]) -> Vec<u8> {
            message::Builder::method_return(crate::wire::Endian::Little, 2)
                .sender(BUS_NAME)
                .destination(":1.70")
                .serial(3)
                .body("as", |writer| {
                    writer.array("s", |values| {
                        for name in names {
                            values.string(name)?;
                        }
                        Ok(())
                    })
                })
                .expect("names body")
                .encode()
                .expect("ListNames reply")
        }

        let names: Vec<String> = (0..MAX_PROBE_NAMES)
            .map(|index| {
                let prefix = format!(":1.{index}.");
                let fill = crate::name::MAX_NAME_LEN
                    .checked_sub(prefix.len())
                    .expect("the numeric prefix fits a bus name");
                format!("{prefix}{}", "a".repeat(fill))
            })
            .collect();
        let encoded = reply(&names);
        assert!(
            encoded.len() > 64 * 1024,
            "the boundary stayed under the old cap"
        );
        assert!(encoded.len() <= MAX_PROBE_FRAME);
        let (mut reader, mut writer) = UnixStream::pair().expect("socket pair");
        let served = thread::spawn(move || writer.write_all(&encoded));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let framed = probe_frame(&mut reader, deadline).expect("the maximum ListNames frame");
        served.join().expect("writer thread").expect("write reply");
        assert_eq!(
            probe_list_names_reply(&framed, 2, ":1.70").expect("the exact name ceiling"),
            names
        );

        let mut over = names;
        over.push(format!(":1.{MAX_PROBE_NAMES}"));
        let error = probe_list_names_reply(&reply(&over), 2, ":1.70")
            .expect_err("a name beyond the ceiling was admitted");
        assert!(error.contains("ListNames"), "{error}");

        let duplicate = vec![":1.1".to_string(), ":1.1".to_string()];
        let error = probe_list_names_reply(&reply(&duplicate), 2, ":1.70")
            .expect_err("a duplicate name was admitted");
        assert!(error.contains("duplicate bus name"), "{error}");

        let invalid = vec!["-not-a-name".to_string()];
        let error = probe_list_names_reply(&reply(&invalid), 2, ":1.70")
            .expect_err("an invalid name was admitted");
        assert!(error.contains("invalid bus name"), "{error}");
    }

    #[test]
    fn the_application_probe_requires_a_positive_kernel_pid_for_a_match() {
        fn reply(pid: Option<u32>) -> Vec<u8> {
            message::Builder::method_return(crate::wire::Endian::Little, 3)
                .sender(BUS_NAME)
                .destination(":1.70")
                .serial(4)
                .body("a{sv}", |writer| {
                    writer.array("{sv}", |entries| {
                        entries.dict_entry(|entry| {
                            entry.string("UnixUserID")?;
                            entry.variant("u", |value| {
                                value.uint32(this_uid());
                                Ok(())
                            })
                        })?;
                        if let Some(pid) = pid {
                            entries.dict_entry(|entry| {
                                entry.string("ProcessID")?;
                                entry.variant("u", |value| {
                                    value.uint32(pid);
                                    Ok(())
                                })
                            })?;
                        }
                        entries.dict_entry(|entry| {
                            entry.string("td.AppId")?;
                            entry.variant("s", |value| value.string("firefox"))
                        })
                    })
                })
                .expect("credentials body")
                .encode()
                .expect("credentials reply")
        }

        let error = probe_credentials_reply(&reply(Some(0)), 3, ":1.70")
            .expect_err("a zero process id was admitted");
        assert!(error.contains("zero ProcessID"), "{error}");

        let frame = reply(None);
        let credentials = probe_credentials_reply(&frame, 3, ":1.70")
            .expect("parse missing process id")
            .expect("connection is live");
        let error = probe_application_connection(":1.42", &credentials, this_uid(), "firefox")
            .expect_err("a matching application without a process id was admitted");
        assert!(error.contains("no kernel process id"), "{error}");
    }

    #[test]
    fn the_application_probe_frame_read_has_one_absolute_deadline() {
        use std::io::Write;

        let (mut reader, mut writer) = UnixStream::pair().expect("socket pair");
        let served = thread::spawn(move || {
            for byte in [0_u8; message::HEADER_LEN] {
                thread::sleep(std::time::Duration::from_millis(5));
                if writer.write_all(&[byte]).is_err() {
                    break;
                }
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
        let error = probe_frame(&mut reader, deadline).expect_err("dribble escaped deadline");
        assert!(
            error.contains("deadline") || error.contains("timed out"),
            "{error}"
        );
        served.join().expect("server thread");
    }

    #[test]
    fn the_application_probe_write_has_one_absolute_deadline() {
        use std::io::Write;

        let (mut writer, reader) = UnixStream::pair().expect("socket pair");
        writer.set_nonblocking(true).expect("nonblocking writer");
        let fill = [0_u8; 4_096];
        loop {
            match writer.write(&fill) {
                Ok(0) => panic!("socket stopped before its send buffer filled"),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill socket send buffer: {error}"),
            }
        }
        writer.set_nonblocking(false).expect("blocking writer");
        let (send, receive) = std::sync::mpsc::channel();
        let served = thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
            let result = probe_write_all(&mut writer, deadline, b"x", "stalled test write");
            let _ = send.send(result);
        });
        let outcome = receive.recv_timeout(std::time::Duration::from_millis(250));
        // A broken implementation might block without a socket timeout. Close
        // its peer before joining so the gate itself remains bounded and red.
        drop(reader);
        served.join().expect("write worker");
        let error = outcome
            .expect("stalled write did not observe its absolute deadline")
            .expect_err("stalled write escaped deadline");
        assert!(error.contains("deadline"), "{error}");
    }

    /// A probe against a bus that refuses it must FAIL, or `ready=` would pass
    /// for a bus nobody can use.
    #[test]
    fn a_probe_that_is_refused_reports_failure() {
        let dir = scratch("refused");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        let listener = bound.listener().try_clone().expect("clone");
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let guid = Guid::new(GUID).expect("guid");
            let quota = Quota::new();
            // Bound to a local rather than matched inline: the scrutinee's
            // `Result` temporary otherwise lives to the end of this block,
            // which is after `quota` is dropped.
            let bus = Bus::new();
            let instances = Instances::new();
            let accepted = Connection::accept(stream, guid, &quota, &bus, &instances);
            if let Ok(mut connection) = accepted {
                let _ = connection.serve();
            }
        });
        let refusal = probe(&path, this_uid().wrapping_add(1)).expect_err("probe passed");
        assert!(refusal.contains("refused this uid"), "{refusal}");
        fs::remove_dir_all(&dir).ok();
    }

    /// A message arriving after BEGIN is framed, decoded and answered, and the
    /// first one a connection is allowed to send is `Hello`. Its answer is the
    /// name every other peer on this bus will address it by, so the reply is
    /// checked field by field here rather than through the `Peer` helper the
    /// routing tests use: this is where the shape of it is pinned.
    #[test]
    fn a_message_after_begin_is_decoded_and_answered() {
        let (mut client, _hear) = serving();
        // The handshake and the first message in ONE write, which is what
        // libdbus does.
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&bus_call("Hello", 1));
        client.write_all(&opening).expect("write");

        let mut got = Vec::new();
        let mut chunk = [0u8; 512];
        // The OK line, then the reply; read until a whole frame is there.
        while message::frame_len(after_ok(&got)).ok().flatten().is_none() {
            let read = client.read(&mut chunk).expect("read");
            assert_ne!(read, 0, "the bus closed without answering");
            got.extend_from_slice(&chunk[..read]);
        }
        let body = after_ok(&got);
        let (reply, _) = message::decode(body, 0).expect("decode the reply");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(reply.fields.reply_serial, Some(1));
        // The broker says who it is. A reply with no SENDER would leave a
        // client unable to tell the bus's word from a peer's.
        assert_eq!(reply.fields.sender, Some(BUS_NAME));
        assert_eq!(reply.fields.signature, Some("s"));
        let name = reply
            .args()
            .first()
            .and_then(crate::wire::Value::as_str)
            .expect("Hello answers with a name");
        assert_eq!(name, ":1.1", "the first connection on a bus is :1.1");
        // And it is addressed to the name it just handed out.
        assert_eq!(reply.fields.destination, Some(":1.1"));
    }

    /// Split the OK line off the front of what the bus sent.
    fn after_ok(all: &[u8]) -> &[u8] {
        match all.windows(2).position(|pair| pair == b"\r\n") {
            Some(at) => all.get(at + 2..).unwrap_or(&[]),
            None => &[],
        }
    }

    /// The hex the EXTERNAL mechanism wants for this process's uid.
    fn uid_hex() -> String {
        this_uid()
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Descriptors that arrive and are never claimed are BOUNDED. A peer can
    /// attach descriptors to bytes that never complete a message, and each one
    /// costs the broker a slot in its own descriptor table — so a queue that
    /// grew without limit is an `EMFILE` on some unrelated later connection,
    /// reachable by a client that only has to keep sending.
    #[test]
    fn unclaimed_descriptors_do_not_queue_without_bound() {
        let (client, hear) = serving();
        let opening = format!(
            "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
            uid_hex()
        );
        sys::send(&client, opening.as_bytes(), &[]).expect("write the opening");
        // The server must have AGREED before a descriptor may be sent, and it
        // answers on the same socket; reading its OK/AGREE lines here also
        // orders this write after the handshake it depends on.
        let mut answer = [0u8; 128];
        let mut got = Vec::new();
        while !got.windows(13).any(|w| w == b"AGREE_UNIX_FD") {
            let read = (&client).read(&mut answer).expect("read the agreement");
            assert_ne!(read, 0, "the bus closed before agreeing");
            got.extend_from_slice(&answer[..read]);
        }
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        // One byte at a time so nothing ever frames a message that could claim
        // them, and more descriptors than the queue is allowed to hold.
        let batch = vec![spare.as_raw_fd(); 16];
        let mut sent = 0usize;
        while sent <= MAX_QUEUED_FDS {
            if sys::send(&client, b"l", &batch).is_err() {
                break;
            }
            sent += batch.len();
        }
        let outcome = ended(&hear);
        match outcome.ended {
            Ended::Refused(why) => assert!(
                why.to_string().contains("unclaimed"),
                "ended for the wrong reason: {why}"
            ),
            other => panic!("{sent} descriptors queued and got {other:?}"),
        }
    }

    /// A message may not claim descriptors that did not arrive with it. The
    /// count in `UNIX_FDS` is the peer's word about its own message; the queue
    /// is the kernel's account of what crossed. Where they disagree the peer
    /// is wrong, and the refusal comes from the message layer rather than from
    /// here — which is the point of checking it at the layer that owns it.
    #[test]
    fn a_message_claiming_descriptors_that_did_not_arrive_is_refused() {
        let (mut client, hear) = serving();
        let hello = message::Builder::method_call(
            crate::wire::Endian::Little,
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "Hello",
        )
        .destination("org.freedesktop.DBus")
        .unix_fds(3)
        .serial(1)
        .encode()
        .expect("encode");
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        opening.extend_from_slice(&hello);
        client.write_all(&opening).expect("write");
        let outcome = ended(&hear);
        match outcome.ended {
            Ended::Refused(why) => assert!(
                why.to_string().contains("UNIX_FDS disagrees"),
                "ended for the wrong reason: {why}"
            ),
            other => panic!("a claim of 3 against 0 gave {other:?}"),
        }
    }

    /// The bound that actually bounds the buffer: a message is refused on the
    /// length it DECLARES, before a byte of its body is buffered. A broker
    /// that waited to see whether the body arrived would have agreed to hold
    /// it, which is the whole attack — the declaration is free to make and
    /// the memory is not.
    #[test]
    fn a_message_declaring_more_than_the_cap_is_refused_before_it_arrives() {
        let (mut client, hear) = serving();
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        // A well-formed little-endian header whose body length is past the
        // cap, and nothing after it. Fields array empty, body enormous.
        let mut header = vec![b'l', 1, 0, 1];
        header.extend_from_slice(&(message::MAX_BODY_BYTES + 1).to_le_bytes());
        header.extend_from_slice(&1u32.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        opening.extend_from_slice(&header);
        client.write_all(&opening).expect("write");
        let outcome = ended(&hear);
        match outcome.ended {
            Ended::Refused(why) => assert!(
                why.to_string().contains("frame") && why.to_string().contains("ceiling"),
                "ended for the wrong reason: {why}"
            ),
            other => panic!("an oversized declaration gave {other:?}"),
        }
        // And the body was never buffered: the refusal came from the header.
        assert!(
            outcome.credential.uid == this_uid(),
            "the peer was misidentified"
        );
    }

    fn instance_key(name: impl AsRef<str>) -> AdmissionKey {
        AdmissionKey::Instance(InstanceName::copy(name.as_ref()).unwrap())
    }

    #[test]
    fn refused_admission_reuses_the_first_vacancy_and_trims_the_tail() {
        let quota = Arc::new(Quota::new());
        let first = quota.try_reserve(1).unwrap();
        let second = quota.try_reserve(2).unwrap();
        let third = quota.try_reserve(3).unwrap();
        drop((first, second));
        let next = quota.try_reserve(4).unwrap();
        drop(third);
        assert_eq!(quota.live.lock().unwrap().len(), 1);
        drop(next);
        assert!(quota.live.lock().unwrap().is_empty());
    }

    #[test]
    fn refused_admission_from_empty_tables_closes_only_that_socket() {
        let mut quota = Arc::new(Quota {
            storage: allocation::Budget::with_reservation_limit(usize::MAX, 0).unwrap(),
            ..Quota::new()
        });
        assert!(matches!(
            quota.try_reserve(1),
            Err(AdmissionError::NoMemory)
        ));
        assert!(quota.live.lock().unwrap().is_empty());
        let bus = Bus::new();
        let instances = Instances::new();
        let (mut client, server) = UnixStream::pair().unwrap();
        let identified = Connection::identify(&server, &instances).unwrap();
        let refused = Connection::accept_identified(
            server,
            Guid::new(GUID).unwrap(),
            &quota,
            &bus,
            &instances,
            identified,
        );
        assert!(matches!(refused, Err(ref e) if e.kind() == io::ErrorKind::OutOfMemory));
        drop(refused);
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        assert!(quota.shares.lock().unwrap().is_empty());

        // Only the live table can grow. Reuse its slot for a second
        // refusal and count the two failures together.
        Arc::get_mut(&mut quota).unwrap().storage =
            allocation::Budget::with_reservation_limit(usize::MAX, 1).unwrap();
        for expected in 1..=2 {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let identified = Connection::identify(&server, &instances).unwrap();
            let admitted = quota
                .try_reserve(identified.credential.pid)
                .unwrap()
                .admit(identified.admission_key())
                .unwrap();
            crate::serve_one(
                server,
                Guid::new(GUID).unwrap(),
                &admitted,
                &bus,
                &instances,
                identified,
            );
            drop(admitted);
            assert_eq!(client.read(&mut [0]).unwrap(), 0);
            assert_eq!(
                quota.refused.load(std::sync::atomic::Ordering::Relaxed),
                expected
            );
            assert!(quota.live.lock().unwrap().is_empty());
        }
        Arc::get_mut(&mut quota).unwrap().storage = allocation::Budget::new(usize::MAX).unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        let identified = Connection::identify(&server, &instances).unwrap();
        let admitted = quota
            .try_reserve(identified.credential.pid)
            .unwrap()
            .admit(identified.admission_key())
            .unwrap();
        drop(client);
        crate::serve_one(
            server,
            Guid::new(GUID).unwrap(),
            &admitted,
            &bus,
            &instances,
            identified,
        );
        assert_eq!(quota.refused.load(std::sync::atomic::Ordering::Relaxed), 0);
        drop(admitted);
        assert!(quota.live.lock().unwrap().is_empty());
    }

    #[test]
    fn counter_refusal_ends_only_the_new_connection() {
        assert!(allocation::Budget::root_in(&Alloc::new(0), usize::MAX, usize::MAX).is_err());
        let refused = allocation::Budget::with_reservation_limit(usize::MAX, 0).unwrap();
        assert!(matches!(
            Quota::start(refused),
            Err("no storage for the bus descriptor counter")
        ));
        let admitted = allocation::Budget::with_reservation_limit(usize::MAX, 1).unwrap();
        assert!(Quota::start(admitted).is_ok());
        let mut quota = Quota::new();
        let instances = Instances::new();
        let bus = Bus::new();
        let guid = Guid::new(GUID).unwrap();
        // Connection budget, table, first counter. Refuse its partner.
        quota.storage = allocation::Budget::with_reservation_limit(usize::MAX, 3).unwrap();
        let baseline = quota.storage.used();
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        assert!(matches!(
            Connection::accept(server, guid, &quota, &bus, &instances),
            Err(error) if error.kind() == io::ErrorKind::OutOfMemory
        ));
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        assert!(quota.shares.lock().unwrap().is_empty());
        assert!(quota.storage.is_spent());
        assert_eq!(quota.storage.used(), baseline);
        assert!(bus.names().is_empty());

        quota.storage = allocation::Budget::with_reservation_limit(usize::MAX, 3).unwrap();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut next = Connection::accept(server, guid, &quota, &bus, &instances).unwrap();
        next.dispatch(&bus_call("Hello", 1)).unwrap();
        assert_eq!(next.unique.as_deref(), Some(":1.1"));
        assert_eq!(next.outbox.frames_pending(), 2);
        assert!(quota.storage.is_spent());
    }

    #[test]
    fn a_counter_refusal_stops_descriptor_pressure_relief() {
        let (outcome, relieved) = charge_under_pressure(
            DescriptorRefusal::OverBus {
                wanted: MAX_QUEUED_FDS_TOTAL + 1,
            },
            || Err(DescriptorRefusal::NoMemory),
            || Some(()),
        );
        assert!(matches!(outcome, Err(DescriptorRefusal::NoMemory)));
        assert_eq!(relieved, 1);
    }

    #[test]
    fn refused_second_counter_preserves_existing_charges_and_retries() {
        use std::sync::atomic::Ordering;
        let mut quota = Quota::new();
        let first = AdmissionKey::Process(1);
        let next = AdmissionKey::Process(2);
        let held = quota.take_fds(&first, 1).unwrap();
        let shares = quota.try_share_of(&first).unwrap();
        let spare = quota.shares.lock().unwrap().capacity() - 1;
        // Admit a table resize if needed and just the freight counter.
        quota.storage =
            allocation::Budget::with_reservation_limit(usize::MAX, usize::from(spare == 0) + 1)
                .unwrap();
        let baseline = quota.storage.used();
        assert!(quota.try_share_of(&next).is_err());
        assert_eq!(quota.storage.used(), baseline);
        assert!(quota.storage.is_spent());
        assert_eq!(quota.shares.lock().unwrap().len(), 1);
        assert_eq!(quota.queued_fds.load(Ordering::Acquire), 1);
        let same = quota.try_share_of(&first).unwrap();
        assert_eq!(same.freight.load(Ordering::Acquire), 1);
        assert_eq!(same.queued.load(Ordering::Acquire), 0);
        drop(shares);
        drop(same);
        quota.storage = allocation::Budget::with_reservation_limit(usize::MAX, 2).unwrap();
        let retried = quota.try_share_of(&next).unwrap();
        assert_eq!(retried.freight.load(Ordering::Acquire), 0);
        assert_eq!(quota.shares.lock().unwrap().len(), 2);
        drop(held);
        let charge = quota.take_fds(&next, 1).unwrap();
        assert_eq!(quota.shares.lock().unwrap().len(), 1);
        assert_eq!(retried.freight.load(Ordering::Acquire), 1);
        drop(charge);
        assert_eq!(quota.queued_fds.load(Ordering::Acquire), 0);
    }

    #[test]
    fn refused_descriptor_share_growth_keeps_charges_and_reuses_a_slot() {
        let mut quota = Quota::new();
        let first = AdmissionKey::Process(1);
        let shares = quota.try_share_of(&first).unwrap();
        let charge = quota.charge_freight(&shares.freight, &first, 1).unwrap();
        let capacity = quota.shares.lock().unwrap().capacity();
        let mut held = Vec::new();
        for pid in 2..=capacity as i32 {
            held.push(quota.try_share_of(&AdmissionKey::Process(pid)).unwrap());
        }
        let next = AdmissionKey::Process(6001);
        quota.storage = allocation::Budget::with_reservation_limit(usize::MAX, 0).unwrap();
        assert!(quota.try_share_of(&next).is_err());
        assert_eq!(
            quota.queued_fds.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(DescriptorCounter::ptr_eq(
            &shares.freight,
            &quota.try_share_of(&first).unwrap().freight
        ));
        drop(held.pop());
        quota.storage = allocation::Budget::with_reservation_limit(usize::MAX, 2).unwrap();
        let resumed = quota.try_share_of(&next).unwrap();
        assert!(!DescriptorCounter::ptr_eq(
            &resumed.freight,
            &shares.freight
        ));
        drop(charge);
        assert_eq!(
            quota.queued_fds.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn refused_admission_growth_keeps_previous_places_and_reuses_a_vacancy() {
        let quota = Arc::new(Quota {
            storage: allocation::Budget::with_reservation_limit(usize::MAX, 1).unwrap(),
            ..Quota::new()
        });
        let mut places = vec![quota.try_reserve(5001).unwrap()];
        let capacity = quota.live.lock().unwrap().capacity();
        for pid in 5002..=5000 + capacity as i32 {
            places.push(quota.try_reserve(pid).unwrap());
        }
        assert!(matches!(
            quota.try_reserve(6001),
            Err(AdmissionError::NoMemory)
        ));
        assert_eq!(quota.live_count(), capacity);
        // Release a middle slot before converting an earlier reservation.
        drop(places.remove(1));
        let next = quota
            .try_reserve(6002)
            .unwrap()
            .admit(AdmissionKey::Process(6002))
            .unwrap();
        let first = places.remove(0).admit(AdmissionKey::Process(5001)).unwrap();
        assert_eq!(quota.live_count(), capacity);
        drop((first, next, places));
        assert!(quota.live.lock().unwrap().is_empty());
    }

    #[test]
    fn keys_keep_the_last_allowed_instance_byte() {
        let prefix = "x".repeat(MAX_INSTANCE_NAME - 1);
        let one = format!("{prefix}a");
        let two = format!("{prefix}b");
        assert_ne!(instance_key(&one), instance_key(&two));
        assert_eq!(instance_key(&one).to_string(), format!("instance {one}"));
        assert!(InstanceName::copy(&format!("{one}x")).is_none());
    }

    /// applications/bus.md's ceiling has two halves and the second is the one that matters:
    /// a global cap alone is the denial of service, because one app reaches
    /// it by opening every socket and every other application is then locked
    /// off the bus. Both halves are checked here, since a quota that enforced
    /// only the global one would pass a test that only counted.
    #[test]
    fn the_quota_holds_a_peer_to_its_share_and_the_bus_to_its_ceiling() {
        let quota = std::sync::Arc::new(Quota::new());
        let instance = |name: &str| instance_key(name);
        let process = AdmissionKey::Process;
        let admit = |pid, key| quota.try_reserve(pid).and_then(|place| place.admit(key));
        // One jail instance may take its share and no more, however many host
        // processes its connections came from.
        let mut mine = Vec::new();
        for which in 0..MAX_CONNECTIONS_PER_INSTANCE {
            let pid = i32::try_from(which).unwrap_or(0).saturating_add(1);
            match admit(pid, instance("one")) {
                Ok(place) => mine.push(place),
                Err(why) => panic!("instance one refused at {which}: {why}"),
            }
        }
        match admit(4000, instance("one")) {
            Ok(_) => panic!("instance one took more than its share"),
            Err(why) => assert!(why.to_string().contains("instance one"), "{why}"),
        }
        // And another instance is unaffected, which is the whole point.
        let other = admit(4001, instance("two")).expect("a different instance is refused");
        assert_eq!(quota.live_count(), MAX_CONNECTIONS_PER_INSTANCE + 1);

        // Filling the bus from enough distinct unconfined process keys reaches
        // the independent global cap.
        let mut rest = Vec::new();
        let mut pid = 9;
        while quota.live_count() < MAX_CONNECTIONS {
            match admit(pid, process(pid)) {
                Ok(place) => rest.push(place),
                Err(_) => pid += 1,
            }
        }
        match admit(4242, process(4242)) {
            Ok(_) => panic!("the bus went past its ceiling"),
            Err(why) => assert!(why.to_string().contains("already serving"), "{why}"),
        }

        // A place is given back when it is dropped, however it is dropped.
        drop(other);
        drop(mine.pop());
        assert_eq!(quota.live_count(), MAX_CONNECTIONS - 2);
        admit(4242, process(4242)).expect("room after two left");
    }

    /// A long session: a hundred programs of two connections each, and one
    /// application of many processes beside them.
    #[test]
    fn a_hundred_programs_and_a_large_one_fit() {
        let quota = std::sync::Arc::new(Quota::new());
        let mut held = Vec::new();
        for pid in 1..=100 {
            for _ in 0..2 {
                let place = quota.try_reserve(pid).unwrap();
                held.push(place.admit(AdmissionKey::Process(pid)).unwrap());
            }
        }
        for pid in 1000..1100 {
            let key = instance_key("large");
            held.push(quota.try_reserve(pid).unwrap().admit(key).unwrap());
        }
        assert_eq!(quota.live_count(), 300);
    }

    #[test]
    fn reservations_bound_lineage_workers_before_identification() {
        let quota = std::sync::Arc::new(Quota::new());
        let mut held = Vec::new();
        for pid in 1..=MAX_CONNECTIONS {
            let pid = i32::try_from(pid).unwrap_or(0);
            match quota.try_reserve(pid) {
                Ok(place) => held.push(place),
                Err(why) => panic!("reservation {pid} was refused early: {why}"),
            }
        }
        match quota.try_reserve(4242) {
            Ok(_) => panic!("an unbounded identification worker was admitted"),
            Err(why) => assert!(why.to_string().contains("already serving"), "{why}"),
        }
        drop(held.pop());
        quota
            .try_reserve(4242)
            .expect("a returned worker place stayed held");
    }

    #[test]
    fn distinct_processes_of_one_jail_share_one_admission_key() {
        let peer = |pid| IdentifiedPeer {
            authentication: PeerIdentity::unmapped(1000),
            credential: PeerCredential {
                pid,
                uid: this_uid(),
                gid: 0,
            },
            identity: Identity::Jailed {
                app_id: "demo".to_string(),
                instance: "same-instance".to_string(),
                owned: Vec::new(),
            },
        };
        assert_eq!(peer(7).admission_key(), peer(8).admission_key());
        assert_eq!(peer(7).admission_key(), instance_key("same-instance"));
    }

    #[test]
    fn unknown_processes_share_one_fail_closed_admission_key() {
        let peer = |pid| IdentifiedPeer {
            authentication: PeerIdentity::unmapped(1000),
            credential: PeerCredential {
                pid,
                uid: this_uid(),
                gid: 0,
            },
            identity: Identity::Unknown("the connecting process was reaped".into()),
        };
        assert_eq!(peer(7).admission_key(), AdmissionKey::Unknown);
        assert_eq!(peer(7).admission_key(), peer(8).admission_key());
        let quota = std::sync::Arc::new(Quota::new());
        let mut held = Vec::new();
        for pid in 1..=MAX_CONNECTIONS_PER_INSTANCE {
            let pid = i32::try_from(pid).unwrap_or(0);
            match quota
                .try_reserve(pid)
                .and_then(|place| place.admit(peer(pid).admission_key()))
            {
                Ok(place) => held.push(place),
                Err(why) => panic!("unknown pid {pid} was refused early: {why}"),
            }
        }
        match quota
            .try_reserve(4242)
            .and_then(|place| place.admit(peer(4242).admission_key()))
        {
            Ok(_) => panic!("rotating an unknown pid minted another share"),
            Err(why) => assert!(why.to_string().contains("unidentified peers"), "{why}"),
        }
    }

    /// The descriptor budget is the BUS's, not a connection's. A per-connection
    /// cap of 64 across 512 connections is far past a 1024
    /// `RLIMIT_NOFILE`, and so exactly the `EMFILE` the per-connection cap was
    /// added to prevent. Four keys at their shares fill it, and a fifth is
    /// refused by the bus with nothing charged to it.
    #[test]
    fn queued_descriptors_are_bounded_across_the_whole_bus() {
        let quota = Quota::new();
        let keys: Vec<AdmissionKey> = (0..MAX_QUEUED_FDS_TOTAL / MAX_QUEUED_FDS_PER_INSTANCE)
            .map(|which| instance_key(format!("instance-{which}")))
            .collect();
        let late = instance_key("instance-late");
        let mut charges = Vec::new();
        for key in &keys {
            match quota.take_fds(key, MAX_QUEUED_FDS_PER_INSTANCE) {
                Ok(charge) => charges.push(charge),
                Err(why) => panic!("{key} refused: {why}"),
            }
        }
        match quota.take_fds(&late, 1) {
            Ok(_) => panic!("the bus went past its descriptor budget"),
            Err(why) => assert!(why.to_string().contains("across the bus"), "{why}"),
        }
        // Ownership returning a batch returns exactly its charge, to the key
        // it came from.
        drop(charges.pop());
        let last = keys.last().expect("a key");
        charges.push(
            quota
                .take_fds(last, MAX_QUEUED_FDS_PER_INSTANCE)
                .expect("room after a claim"),
        );
        drop(charges);
        // The bus's refusal above charged nothing to the key that asked.
        let unmarked = quota
            .take_fds(&late, MAX_QUEUED_FDS_PER_INSTANCE)
            .expect("a key the bus refused was charged nothing");
        drop(unmarked);
        let mut whole = Vec::new();
        for key in &keys {
            whole.push(
                quota
                    .take_fds(key, MAX_QUEUED_FDS_PER_INSTANCE)
                    .expect("an emptied budget is the whole budget"),
            );
        }
        assert!(quota.take_fds(&late, 1).is_err(), "the budget wrapped");
        drop(whole);
    }

    /// One admission key may hold only its share of the bus's descriptor
    /// budget, however many connections it spreads them over; another key's
    /// share is its own, and a returned charge frees the share it was taken
    /// from. Keys nothing holds are forgotten.
    #[test]
    fn an_instance_is_held_to_its_descriptor_share() {
        let quota = Quota::new();
        let greedy = instance_key("greedy");
        let other = instance_key("other");
        let half = MAX_QUEUED_FDS_PER_INSTANCE / 2;
        let first = quota.take_fds(&greedy, half).expect("half a share");
        let second = quota
            .take_fds(&greedy, MAX_QUEUED_FDS_PER_INSTANCE - half)
            .expect("the rest of it");
        match quota.take_fds(&greedy, 1) {
            Ok(_) => panic!("an instance went past its share"),
            Err(DescriptorRefusal::OverShare { key, wanted }) => {
                assert_eq!(key, greedy);
                assert_eq!(wanted, MAX_QUEUED_FDS_PER_INSTANCE + 1);
            }
            Err(by_bus) => panic!("refused by the bus rather than the share: {by_bus}"),
        }
        let theirs = quota
            .take_fds(&other, MAX_QUEUED_FDS_PER_INSTANCE)
            .expect("another key's share is its own");
        drop(first);
        let again = quota
            .take_fds(&greedy, half)
            .expect("a returned charge frees the share it came from");
        drop((second, again, theirs));
        let kept = quota.try_share_of(&greedy).unwrap().freight;
        let shares = quota.shares.lock().expect("the share table");
        assert_eq!(shares.len(), 1, "keys nothing holds were kept");
        assert!(
            shares.iter().all(|entry| entry.key == greedy
                && DescriptorCounter::ptr_eq(&entry.shares.freight, &kept)),
            "the key still held is not the one the table kept"
        );
        assert_eq!(
            kept.load(std::sync::atomic::Ordering::Acquire),
            0,
            "a share with every charge returned still counts something"
        );
    }

    /// Outgoing writers now retain the broker's descriptor charge until the
    /// recipient has taken the message. When those writers fill the global
    /// budget, relief targets a recipient holding descriptors rather than the
    /// unrelated sender whose next `recvmsg` noticed the condition.
    #[test]
    fn a_full_descriptor_budget_relieves_a_descriptor_holder() {
        let quota = Quota::new();
        let bus = Bus::new();
        let mut clients = Vec::new();
        let batches = MAX_QUEUED_FDS_TOTAL / sys::MAX_FDS;
        let probe = instance_key("probe");
        for which in 0..batches {
            // One key per batch: the bus fills only when several instances
            // are at their shares, which is the case this relief is for.
            // The batch's bus charge comes from a sender key's freight and
            // its share half is given back at once, as dispatch does; each
            // recipient's key is charged as the copy is queued to it.
            let sender = instance_key(format!("sender-{which}"));
            let (charge, freight) = quota
                .take_fds(&sender, sys::MAX_FDS)
                .expect("take a batch")
                .into_halves();
            drop(freight);
            let mut fds = Vec::new();
            for _ in 0..sys::MAX_FDS {
                let file = fs::File::open("/dev/null").expect("/dev/null");
                let fd: OwnedFd = file.into();
                fds.push(fd);
            }
            let descriptors =
                Descriptors::new(&allocation::Budget::new(usize::MAX).unwrap(), fds, charge)
                    .expect("matching descriptor charge");
            let copies = [descriptors.try_clone().unwrap(), descriptors];
            for (copy, descriptors) in copies.into_iter().enumerate() {
                let (client, server) = UnixStream::pair().expect("socketpair");
                clients.push(client);
                let key = instance_key(format!("holder-{which}-{copy}"));
                let outbox = bus.outbox_for(server, quota.try_share_of(&key).unwrap().queued);
                let index = which.saturating_mul(2).saturating_add(copy);
                bus.join(
                    &outbox,
                    this_uid(),
                    7000 + i32::try_from(index).unwrap_or(0),
                )
                .expect("join descriptor holder");
                outbox
                    .push_frame(QueuedFrame::carrying(vec![0], descriptors))
                    .expect("queue descriptor frame");
            }
        }
        assert!(
            quota.take_fds(&probe, 1).is_err(),
            "the descriptor budget was not full"
        );
        // Every underlying batch is shared by two recipients. Relieving only
        // one largest queue drops one handle and returns no global charge;
        // the retry must continue until the sibling is gone too.
        let mut relieved = 0usize;
        while quota.take_fds(&probe, 1).is_err() {
            assert!(
                bus.relieve_largest_descriptors().is_some(),
                "no descriptor holder was relieved"
            );
            relieved = relieved.saturating_add(1);
            assert!(
                relieved <= MAX_CONNECTIONS,
                "descriptor relief did not converge"
            );
        }
        assert!(relieved >= 2, "shared ownership was not exercised");
        // The bus has room because one batch's last clone went; the two
        // recipient KEYS that held that batch have their shares back too, and
        // no other key does: a recipient's share is returned with its copy,
        // as the bus's count is with the last.
        let freed = (0..batches)
            .flat_map(|which| (0..2).map(move |copy| (which, copy)))
            .filter(|(which, copy)| {
                let key = instance_key(format!("holder-{which}-{copy}"));
                queued_share_is_free(&quota, &key)
            })
            .count();
        assert_eq!(
            freed, 2,
            "relief gave {freed} keys their share back rather than two"
        );
        let returned = quota
            .take_fds(&probe, sys::MAX_FDS)
            .expect("relieving one holder returned its descriptor batch");
        drop(returned);
        drop(clients);
    }

    /// A connection that ends returns whatever it was still holding. Without
    /// it the bus's budget only ever falls, and a broker that has served
    /// enough peers refuses descriptors it has the room for.
    #[test]
    fn a_connection_returns_its_freight_to_the_bus_when_it_ends() {
        let quota = Quota::new();
        let key = {
            let (_client, server) = UnixStream::pair().expect("socketpair");
            let guid = Guid::new(GUID).expect("guid");
            let bus = Bus::new();
            let instances = Instances::new();
            let accepted = Connection::accept(server, guid, &quota, &bus, &instances);
            let mut connection = accepted.expect("accept");
            let spare = fs::File::open("/dev/null").expect("/dev/null");
            let owned: OwnedFd = spare.into();
            let charge = quota
                .take_fds(&connection.key, 1)
                .expect("charge the freight");
            connection
                .freight_charge
                .absorb(charge)
                .expect("one quota supplies both charges");
            connection.freight.push(owned);
            connection.key
        };
        // The connection is gone; what it held is back, to its key's share
        // and to the bus: the key's whole share is free again, and four
        // shares fill the bus exactly.
        let mine = quota
            .take_fds(&key, MAX_QUEUED_FDS_PER_INSTANCE)
            .expect("the freight was returned to its share");
        let mut rest = Vec::new();
        for which in 1..MAX_QUEUED_FDS_TOTAL / MAX_QUEUED_FDS_PER_INSTANCE {
            let other = instance_key(format!("other-{which}"));
            rest.push(
                quota
                    .take_fds(&other, MAX_QUEUED_FDS_PER_INSTANCE)
                    .expect("the freight was returned to the bus"),
            );
        }
        drop((mine, rest));
    }

    /// Relief serves the bus's ceiling and nothing else. A retry that comes
    /// back OVER SHARE, because another connection of the same key filled the
    /// share between the relief and the retry, ends the loop at once with
    /// that refusal: it is one no relief can clear, and a loop that went on
    /// would evict holder after holder for pressure that is the sender's
    /// own. Scripted, since the race is between two connections of one key
    /// and a live bus cannot be made to lose it on cue.
    #[test]
    fn relief_stops_at_a_share_refusal_it_cannot_clear() {
        let key = instance_key("racing");
        let mut takes = 0usize;
        let mut reliefs = 0usize;
        let (outcome, relieved) = charge_under_pressure(
            DescriptorRefusal::OverBus {
                wanted: MAX_QUEUED_FDS_TOTAL.saturating_add(1),
            },
            || {
                takes = takes.saturating_add(1);
                Err(DescriptorRefusal::OverShare {
                    key,
                    wanted: MAX_QUEUED_FDS_PER_INSTANCE.saturating_add(1),
                })
            },
            || {
                reliefs = reliefs.saturating_add(1);
                Some(())
            },
        );
        assert!(
            matches!(outcome, Err(DescriptorRefusal::OverShare { .. })),
            "a share refusal met during relief was not the outcome"
        );
        assert_eq!(
            (relieved, reliefs, takes),
            (1, 1, 1),
            "relief went on past a share refusal it cannot clear"
        );
    }

    /// The same loop goes on while the BUS alone refuses, one relief per
    /// retry, and stops when either the charge is taken or nobody is left to
    /// relieve; the count it reports is the holders it cost.
    #[test]
    fn relief_goes_on_while_the_bus_alone_refuses() {
        let quota = Quota::new();
        let key = instance_key("patient");
        let over = || DescriptorRefusal::OverBus {
            wanted: MAX_QUEUED_FDS_TOTAL.saturating_add(1),
        };
        let mut attempts = vec![
            Err(over()),
            Ok(quota.take_fds(&key, 1).expect("a charge to hand back")),
        ]
        .into_iter();
        let (outcome, relieved) = charge_under_pressure(
            over(),
            || attempts.next().expect("the script ran out"),
            || Some(()),
        );
        assert!(
            outcome.is_ok(),
            "the bus made room and the charge was not taken"
        );
        assert_eq!(relieved, 2, "the reliefs reported are not the reliefs made");
        drop(outcome);

        let (outcome, relieved) = charge_under_pressure(over(), || Err(over()), || None);
        assert!(
            matches!(outcome, Err(DescriptorRefusal::OverBus { .. })),
            "an empty bus that still refuses was not reported as the bus refusing"
        );
        assert_eq!(
            relieved, 0,
            "a relief was counted where nobody was relieved"
        );
    }

    /// Whether `key`'s QUEUED share is wholly free: the count a holder's
    /// attachments are charged to, which `take_fds` does not touch.
    fn queued_share_is_free(quota: &Quota, key: &AdmissionKey) -> bool {
        DescriptorCharge::take(
            &quota.try_share_of(key).unwrap().queued,
            MAX_QUEUED_FDS_PER_INSTANCE,
            MAX_QUEUED_FDS_PER_INSTANCE,
        )
        .is_ok()
    }

    /// A peer on `bus` whose queue holds one frame carrying a message's worth
    /// of descriptors, held under `key`: the bus half of a freight charge
    /// travels with them and the key's share is charged as the frame is
    /// queued. Nothing drains the queue, so both stand until the outbox is
    /// closed or dropped.
    fn queued_holder(
        quota: &Quota,
        bus: &Bus,
        key: &AdmissionKey,
        pid: i32,
    ) -> (UnixStream, SharedOutbox) {
        let (charge, freight) = quota
            .take_fds(key, sys::MAX_FDS)
            .expect("charge a holder's batch")
            .into_halves();
        drop(freight);
        let mut fds = Vec::new();
        for _ in 0..sys::MAX_FDS {
            let file = fs::File::open("/dev/null").expect("/dev/null");
            let fd: OwnedFd = file.into();
            fds.push(fd);
        }
        let descriptors =
            Descriptors::new(&allocation::Budget::new(usize::MAX).unwrap(), fds, charge)
                .expect("matching descriptor charge");
        let (client, server) = UnixStream::pair().expect("socketpair");
        let outbox = bus.outbox_for(server, quota.try_share_of(key).unwrap().queued);
        bus.join(&outbox, this_uid(), pid).expect("join the holder");
        outbox
            .push_frame(QueuedFrame::carrying(vec![0], descriptors))
            .expect("queue the holder's frame");
        (client, outbox)
    }

    #[test]
    fn descriptor_pressure_keeps_the_reason_after_the_last_reservation() {
        use std::sync::atomic::Ordering;

        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).unwrap();
        let (_client, server) = UnixStream::pair().unwrap();
        let mut sender = Connection::accept(server, guid, &quota, &bus, &instances).unwrap();
        let key = sender.key;
        let share = sender.freight_share.try_clone().unwrap();
        let held = quota.take_fds(&key, MAX_QUEUED_FDS_PER_INSTANCE).unwrap();

        sender.admission = Alloc::new(0);
        assert!(matches!(
            sender.charge_arrivals(1),
            Err(Ended::NoInboxMemory)
        ));
        // The freight slot takes the last attempt. Reporting a full
        // sibling share must not copy the error into a new string.
        sender.admission = Alloc::new(1);
        let ended = sender.charge_arrivals(1).unwrap_err();
        assert!(sender.freight.is_empty());
        drop(sender);
        assert!(
            matches!(
                ended,
                Ended::Refused(Diagnostic::Descriptors(DescriptorRefusal::OverShare {
                    key: refused, wanted
                })) if refused == key && wanted == MAX_QUEUED_FDS_PER_INSTANCE + 1
            ),
            "{ended:?}"
        );
        assert_eq!(share.load(Ordering::Acquire), MAX_QUEUED_FDS_PER_INSTANCE);
        assert_eq!(
            quota.queued_fds.load(Ordering::Acquire),
            MAX_QUEUED_FDS_PER_INSTANCE
        );
        drop(held);

        let (mut client, server) = UnixStream::pair().unwrap();
        let mut next =
            Connection::accept(server, Guid::new(GUID).unwrap(), &quota, &bus, &instances).unwrap();
        begin_fd_handshake(&mut next, &mut client);
        next.dispatch(&bus_call("Hello", 1)).unwrap();
        next.charge_arrivals(1).unwrap();
        next.freight
            .push(fs::File::open("/dev/null").unwrap().into());
        assert_eq!(quota.queued_fds.load(Ordering::Acquire), 1);
        drop(next);
        assert_eq!(quota.queued_fds.load(Ordering::Acquire), 0);
    }

    /// A sender whose key is at its share of UNCLAIMED freight is refused,
    /// as one connection at its unclaimed bound is, and nobody else pays: a
    /// holder of another key's descriptors keeps every one of them queued,
    /// where the same descriptor arriving under bus pressure would have
    /// relieved it (the test after this one).
    #[test]
    fn a_sender_over_its_share_is_refused_and_relieves_nobody() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);
        // Bounded: a mutation that stopped the refusal under test would
        // otherwise leave the next pump in a read the peer never satisfies.
        connection
            .outbox
            .stream()
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("read timeout");
        // Said Hello first: a call before it ends the connection for that
        // reason, which says nothing about descriptors.
        client
            .write_all(&bus_call("Hello", 1))
            .expect("write Hello");
        while connection.unique.is_none() {
            assert!(
                connection.pump().expect("say Hello"),
                "the peer closed during Hello"
            );
        }
        let other = instance_key("other");
        let (_holder, holder_outbox) = queued_holder(&quota, &bus, &other, 7001);
        // The key's share, spent as unclaimed freight by its other
        // connections.
        let at_share = quota
            .take_fds(&connection.key, MAX_QUEUED_FDS_PER_INSTANCE)
            .expect("the sender's share, already spent");

        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let call = descriptor_call(":1.404", 7);
        let sent = sys::send(&client, &call, &[spare.as_raw_fd()]).expect("send the call");
        assert_eq!(sent, call.len());
        loop {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed before its descriptor was judged"),
                Err(Ended::Refused(why)) => {
                    assert!(why.to_string().contains("over its share"), "{why}");
                    break;
                }
                Err(other) => panic!("the descriptor ended the connection as {other:?}"),
            }
        }
        assert_eq!(
            holder_outbox.pending_descriptors(),
            sys::MAX_FDS,
            "a holder was relieved for another instance's pressure"
        );
        drop(at_share);
    }

    /// The same descriptor from a sender WITHIN its share, arriving when the
    /// bus's ceiling is full of other keys' descriptors, relieves the holder
    /// with the most queued and is then taken: the ceiling is the one
    /// condition relief serves.
    #[test]
    fn bus_pressure_relieves_a_holder_for_a_sender_within_its_share() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);
        // Bounded: a mutation that stopped the refusal under test would
        // otherwise leave the next pump in a read the peer never satisfies.
        connection
            .outbox
            .stream()
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("read timeout");
        let mut holders = Vec::new();
        for which in 0..MAX_QUEUED_FDS_TOTAL / sys::MAX_FDS {
            let key = instance_key(format!("holder-{which}"));
            holders.push(queued_holder(
                &quota,
                &bus,
                &key,
                7100 + i32::try_from(which).unwrap_or(0),
            ));
        }
        let probe = instance_key("probe");
        assert!(quota.take_fds(&probe, 1).is_err(), "the bus was not full");

        // Said Hello first: a call before it ends the connection for that
        // reason, which says nothing about descriptors.
        client
            .write_all(&bus_call("Hello", 1))
            .expect("write Hello");
        while connection.unique.is_none() {
            assert!(
                connection.pump().expect("say Hello"),
                "the peer closed during Hello"
            );
        }
        let answered = connection.outbox.pending();

        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let call = descriptor_call(":1.404", 7);
        let sent = sys::send(&client, &call, &[spare.as_raw_fd()]).expect("send the call");
        assert_eq!(sent, call.len());
        // Pumped until the call is answered, about its absent destination.
        // Each pump reads at most to the end of the frame in hand, so the
        // descriptor is charged on the read that carries it and the call is
        // dispatched on the read that completes it; the loop stops there
        // rather than on a further read the socket would block.
        let mut pumped = 0usize;
        while connection.outbox.pending() == answered {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed before its descriptor was judged"),
                Err(ended) => panic!("a sender within its share was ended: {ended:?}"),
            }
            pumped = pumped.saturating_add(1);
            assert!(pumped < 64, "the descriptor was never judged");
        }
        assert!(
            quota.take_fds(&probe, 1).is_ok(),
            "the bus was not relieved for a sender within its share"
        );
        // And the sender's share is whole again: its descriptor reached no
        // recipient, so the charge it carried was dropped with the call. A
        // `split` that gave the bus its count back and kept the share would
        // pass the probe above and fail here.
        assert!(
            quota
                .take_fds(&connection.key, MAX_QUEUED_FDS_PER_INSTANCE)
                .is_ok(),
            "the sender's share was not given back with its dropped descriptor"
        );
        let relieved = holders
            .iter()
            .filter(|(_, outbox)| outbox.pending_descriptors() == 0)
            .count();
        assert_eq!(
            relieved, 1,
            "bus pressure relieved {relieved} holders rather than one"
        );
        // The relieved holder's key has its share back with its queue, and
        // the others hold theirs.
        let freed = (0..MAX_QUEUED_FDS_TOTAL / sys::MAX_FDS)
            .filter(|which| {
                let key = instance_key(format!("holder-{which}"));
                queued_share_is_free(&quota, &key)
            })
            .count();
        assert_eq!(
            freed, 1,
            "relief gave {freed} holder keys their share back rather than one"
        );
    }

    /// The share is the HOLDER's. A recipient key at its share, across two
    /// connections that never read, costs the sender a `LimitsExceeded`
    /// reply and nothing else: the sender's connection goes on, its own
    /// share is untouched, and neither stalled recipient is relieved. A
    /// draft charged the sender's key for what its recipients held, and a
    /// recipient that stopped reading then ended an honest sender at
    /// sixty-four attachments.
    #[test]
    fn a_stalled_recipient_costs_its_sender_a_refusal_not_its_connection() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);
        connection
            .outbox
            .stream()
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("read timeout");
        client
            .write_all(&bus_call("Hello", 1))
            .expect("write Hello");
        while connection.unique.is_none() {
            assert!(
                connection.pump().expect("say Hello"),
                "the peer closed during Hello"
            );
        }

        // Two recipients of one key, neither of which will read.
        let stalled = instance_key("stalled");
        let mut recipients = Vec::new();
        for which in 0..2 {
            let (client, server) = UnixStream::pair().expect("socketpair");
            let outbox = bus.outbox_for(server, quota.try_share_of(&stalled).unwrap().queued);
            outbox.set_unix_fd(true);
            let name = bus
                .join(&outbox, this_uid(), 7200 + which)
                .expect("join a stalled recipient");
            recipients.push((client, outbox, name));
        }
        // The sender's own outbox holds the Hello reply and its name signal;
        // taken now, so what is queued next is what the calls below earn.
        while connection.outbox.frames_pending() > 0 {
            let _ = connection.outbox.take();
        }

        // Half the key's share to each, one attachment per call and none
        // of them wanting a reply, so nothing comes back to the sender.
        let mut serial = 2u32;
        let mut spares = Vec::new();
        for (which, (_, outbox, name)) in recipients.iter().enumerate() {
            for queued in 1..=MAX_QUEUED_FDS_PER_INSTANCE / 2 {
                let spare = fs::File::open("/dev/null").expect("/dev/null");
                let call = descriptor_call_flagged(name, serial, message::FLAG_NO_REPLY_EXPECTED);
                let sent = sys::send(&client, &call, &[spare.as_raw_fd()]).expect("send");
                assert_eq!(sent, call.len());
                spares.push(spare);
                serial = serial.saturating_add(1);
                let mut pumped = 0usize;
                while outbox.pending_descriptors() < queued {
                    match connection.pump() {
                        Ok(true) => {}
                        Ok(false) => panic!("the peer closed while filling recipient {which}"),
                        Err(ended) => panic!("the sender was ended while filling: {ended:?}"),
                    }
                    pumped = pumped.saturating_add(1);
                    assert!(
                        pumped < 64,
                        "attachment {queued} never reached recipient {which}"
                    );
                }
            }
        }
        assert!(
            DescriptorCharge::take(
                &quota.try_share_of(&stalled).unwrap().queued,
                1,
                MAX_QUEUED_FDS_PER_INSTANCE
            )
            .is_err(),
            "the stalled key's queued share was not full"
        );

        // One more to the first recipient, whose own queue has room: the
        // KEY refuses it, the sender is told, and the sender's next call
        // is answered.
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let (_, first_outbox, first_name) = recipients.first().expect("a recipient");
        let call = descriptor_call(first_name, serial);
        let sent = sys::send(&client, &call, &[spare.as_raw_fd()]).expect("send");
        assert_eq!(sent, call.len());
        let mut pumped = 0usize;
        while connection.outbox.frames_pending() == 0 {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed before the refusal"),
                Err(ended) => panic!("a stalled recipient ended its sender: {ended:?}"),
            }
            pumped = pumped.saturating_add(1);
            assert!(pumped < 64, "the sender was never told");
        }
        let refusal = connection.outbox.take().expect("the refusal was queued");
        assert_eq!(
            error_of(&refusal.bytes).as_deref(),
            Some("org.freedesktop.DBus.Error.LimitsExceeded"),
            "a recipient key at its share was not answered as a limit"
        );
        assert_eq!(
            first_outbox.pending_descriptors(),
            MAX_QUEUED_FDS_PER_INSTANCE / 2,
            "the refused attachment reached the recipient, or one was relieved"
        );
        assert!(
            quota
                .take_fds(&connection.key, MAX_QUEUED_FDS_PER_INSTANCE)
                .is_ok(),
            "what the recipients hold was charged to the sender"
        );
        client
            .write_all(&bus_call("GetId", serial.saturating_add(1)))
            .expect("write GetId");
        let mut pumped = 0usize;
        while connection.outbox.frames_pending() == 0 {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed after the refusal"),
                Err(ended) => panic!("the sender did not survive the refusal: {ended:?}"),
            }
            pumped = pumped.saturating_add(1);
            assert!(pumped < 64, "the sender's next call was not answered");
        }
        let answer = connection.outbox.take().expect("a reply");
        let (reply, _) = message::decode(&answer.bytes, 0).expect("decode GetId");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        drop(spares);
    }

    /// A key's two counts are two counters, so a stall on one of its
    /// connections, which fills the QUEUED count with what peers send it,
    /// does not refuse a sibling connection's next descriptor: that sending
    /// is charged to the FREIGHT count, which nothing but the key's own
    /// sending fills. A draft kept one count per key, and the sibling was
    /// disconnected for a stall that was not its sending.
    #[test]
    fn a_stalled_sibling_does_not_cost_a_key_its_next_descriptor() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);
        connection
            .outbox
            .stream()
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("read timeout");
        client
            .write_all(&bus_call("Hello", 1))
            .expect("write Hello");
        while connection.unique.is_none() {
            assert!(
                connection.pump().expect("say Hello"),
                "the peer closed during Hello"
            );
        }
        while connection.outbox.frames_pending() > 0 {
            let _ = connection.outbox.take();
        }
        let key = connection.key;
        let shares = quota.try_share_of(&key).unwrap();

        // A sibling under the sender's own key, holding one message's worth,
        // which is the key's whole queued share, and reading nothing.
        let sibling = queued_holder(&quota, &bus, &key, 7300);
        assert!(
            DescriptorCharge::take(&shares.queued, 1, MAX_QUEUED_FDS_PER_INSTANCE).is_err(),
            "the sibling did not fill the key's queued share"
        );

        // One descriptor to a recipient under another key: taken, and the
        // sender keeps its connection and its whole freight share.
        let other = instance_key("other");
        let (_reader, server) = UnixStream::pair().expect("socketpair");
        let outbox = bus.outbox_for(server, quota.try_share_of(&other).unwrap().queued);
        outbox.set_unix_fd(true);
        let name = bus
            .join(&outbox, this_uid(), 7400)
            .expect("join the recipient");
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let call = descriptor_call_flagged(&name, 2, message::FLAG_NO_REPLY_EXPECTED);
        let sent = sys::send(&client, &call, &[spare.as_raw_fd()]).expect("send");
        assert_eq!(sent, call.len());
        let mut pumped = 0usize;
        while outbox.pending_descriptors() == 0 {
            match connection.pump() {
                Ok(true) => {}
                Ok(false) => panic!("the peer closed while sending"),
                Err(ended) => panic!("a stalled sibling ended the sender: {ended:?}"),
            }
            pumped = pumped.saturating_add(1);
            assert!(pumped < 64, "the descriptor never reached the recipient");
        }
        assert_eq!(outbox.pending_descriptors(), 1);
        assert_eq!(
            shares.freight.load(std::sync::atomic::Ordering::Acquire),
            0,
            "the freight was not given back after the hand-off"
        );
        assert!(
            quota.take_fds(&key, MAX_QUEUED_FDS_PER_INSTANCE).is_ok(),
            "what the sibling holds was charged to the key's freight"
        );
        assert!(
            !DescriptorCounter::ptr_eq(&shares.freight, &shares.queued),
            "a key's two counts are one counter"
        );
        drop((sibling, spare));
    }

    /// The sender's freight charge is held until its recipient is charged,
    /// so a batch in dispatch is always in some key's count. Given back at
    /// the split, several connections of one key could each hold a batch in
    /// dispatch that no count saw, and the bus could fill with one key's
    /// traffic and relieve another key's holder for it. The recipient's
    /// queue lock, held from another thread, is the barrier that stops
    /// dispatch at the hand-off, where both counts are read.
    #[test]
    fn a_sender_holds_its_freight_share_until_its_recipient_is_charged() {
        let (mut client, server) = UnixStream::pair().expect("socketpair");
        let quota = Quota::new();
        let bus = Bus::new();
        let instances = Instances::new();
        let guid = Guid::new(GUID).expect("guid");
        let mut connection =
            Connection::accept(server, guid, &quota, &bus, &instances).expect("accept");
        begin_fd_handshake(&mut connection, &mut client);
        connection
            .outbox
            .stream()
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("read timeout");
        client
            .write_all(&bus_call("Hello", 1))
            .expect("write Hello");
        while connection.unique.is_none() {
            assert!(
                connection.pump().expect("say Hello"),
                "the peer closed during Hello"
            );
        }
        while connection.outbox.frames_pending() > 0 {
            let _ = connection.outbox.take();
        }
        let freight = quota.try_share_of(&connection.key).unwrap().freight;
        let other = instance_key("other");
        let queued = quota.try_share_of(&other).unwrap().queued;
        let (_reader, server) = UnixStream::pair().expect("socketpair");
        let outbox = bus.outbox_for(server, queued.try_clone().unwrap());
        outbox.set_unix_fd(true);
        let name = bus
            .join(&outbox, this_uid(), 7500)
            .expect("join the recipient");
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        let call = descriptor_call_flagged(&name, 2, message::FLAG_NO_REPLY_EXPECTED);

        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let outcome = std::thread::scope(|scope| {
            let barrier = scope.spawn(|| {
                let hold = outbox.hold_queue();
                held_tx
                    .send(())
                    .map_err(|_| "the test went away".to_string())?;
                // The descriptor arrives and is charged to the bus on the
                // sender's thread, which then runs into the held lock.
                let mut waited = 0u32;
                while quota.queued_fds.load(std::sync::atomic::Ordering::Acquire) == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    waited = waited.saturating_add(1);
                    if waited >= 10_000 {
                        return Err("the descriptor was never charged".to_string());
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
                let freight_held = freight.load(std::sync::atomic::Ordering::Acquire);
                let queued_held = queued.load(std::sync::atomic::Ordering::Acquire);
                drop(hold);
                if freight_held != 1 {
                    return Err(format!(
                        "the sender's freight share held {freight_held} mid-dispatch: \
                         given back before its recipient was charged"
                    ));
                }
                if queued_held != 0 {
                    return Err(format!(
                        "the recipient's key held {queued_held} before its queue took the frame"
                    ));
                }
                Ok(())
            });
            held_rx.recv().expect("the barrier is up");
            let sent = sys::send(&client, &call, &[spare.as_raw_fd()]).expect("send");
            assert_eq!(sent, call.len());
            // The descriptor arrives with the header's read, one pump before
            // the frame is complete and dispatched, so nothing between pumps
            // may touch the recipient's queue lock: the recipient's count,
            // charged under that lock, is the signal that dispatch is through.
            let mut pumped = 0usize;
            loop {
                match connection.pump() {
                    Ok(true) => {}
                    Ok(false) => panic!("the peer closed while sending"),
                    Err(ended) => panic!("the sender was ended at the hand-off: {ended:?}"),
                }
                if queued.load(std::sync::atomic::Ordering::Acquire) == 1 {
                    break;
                }
                pumped = pumped.saturating_add(1);
                assert!(pumped < 64, "the descriptor never reached the recipient");
            }
            barrier.join().expect("the barrier thread")
        });
        outcome.expect("the hand-off");
        assert_eq!(
            freight.load(std::sync::atomic::Ordering::Acquire),
            0,
            "the sender's share was not given back after the hand-off"
        );
        assert_eq!(queued.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(outbox.pending_descriptors(), 1);
        drop(spare);
    }

    /// Generic host/test sockets use 0600 and a new parent gets 0700. A bind
    /// creates the socket fresh and umask decides its mode, so under the 022
    /// umask `td-login` preserves it lands 0755 unless something says
    /// otherwise. The parent is the real boundary; this is the second lock,
    /// and a normative document that says 0600 against a broker that produces
    /// 0755 is a disagreement worth failing over.
    #[test]
    fn the_socket_itself_is_private_whatever_the_umask_is() {
        let dir = scratch("mode");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        let mode = fs::metadata(bound.path())
            .expect("socket")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "socket is {mode:o}");
        fs::remove_dir_all(&dir).ok();
    }

    /// A socket with a LIVE listener is not stolen. Removing it would leave
    /// the running broker alive and unreachable — its peers stranded on a
    /// socket with no name, every later client reaching the usurper — and
    /// nothing would report it, because both processes are working.
    #[test]
    fn a_bus_that_is_already_listening_is_not_displaced() {
        let dir = scratch("live");
        let path = dir.join("bus");
        let first = bind(&path).expect("the first bind");
        match bind(&path) {
            Ok(_) => panic!("the second bind displaced a live listener"),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::AddrInUse),
        }
        // And the original is still the one listening.
        drop(first);
        // With it gone the path is stale rather than live, and a bind may
        // take it — which is what a restart after an unclean exit needs.
        bind(&path).expect("rebinding a stale socket");
        fs::remove_dir_all(&dir).ok();
    }

    /// applications/bus.md: a client that skips `NEGOTIATE_UNIX_FD` is refused any message
    /// carrying a descriptor, per the specification. The negotiation exists so
    /// that a peer which cannot handle descriptors never receives one; a
    /// server that accepted them from a peer that never asked would be
    /// enforcing half of a two-sided agreement.
    #[test]
    fn descriptors_before_the_agreement_are_refused() {
        let (client, hear) = serving();
        // Authenticated and begun, but never negotiated.
        let opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex());
        sys::send(&client, opening.as_bytes(), &[]).expect("write the opening");
        let spare = fs::File::open("/dev/null").expect("/dev/null");
        // The send may fail if the server refuses and closes first; either way
        // the connection must end, and end as the PEER's fault.
        let _ = sys::send(&client, b"x", &[spare.as_raw_fd()]);
        let outcome = ended(&hear);
        match outcome.ended {
            Ended::Refused(why) => assert!(
                why.to_string().contains("AGREE_UNIX_FD"),
                "ended for the wrong reason: {why}"
            ),
            other => panic!("a descriptor without the agreement gave {other:?}"),
        }
    }

    /// Only a method call that wants a reply gets one. A reply to a signal is
    /// a protocol violation in its own right, a message type this version does
    /// not know must be ignored rather than answered, and `NO_REPLY_EXPECTED`
    /// withdraws the reply from a call that would take one.
    ///
    /// All three are sent in ONE write ahead of an ordinary call, so the test
    /// distinguishes "answered nothing" from "answered late": exactly one
    /// reply must come back, and it must name the ordinary call's serial.
    #[test]
    fn only_a_method_call_expecting_a_reply_is_answered() {
        let (client, _hear) = serving();
        let (mut peer, name) = Peer::arrive(client);
        assert_eq!(name, ":1.1");

        let signal = message::Builder::signal(
            crate::wire::Endian::Little,
            "/org/example",
            "org.example.Thing",
            "Happened",
        )
        .serial(2)
        .encode()
        .expect("encode the signal");
        let quiet = message::Builder::method_call(
            crate::wire::Endian::Little,
            BUS_PATH,
            Some(BUS_NAME),
            "GetId",
        )
        .destination(BUS_NAME)
        .flags(message::FLAG_NO_REPLY_EXPECTED)
        .serial(3)
        .encode()
        .expect("encode the quiet call");
        let asking = bus_call("GetId", 4);

        // All three in ONE write, so the test distinguishes "answered nothing"
        // from "answered late": exactly one reply must come back, and it must
        // name the ordinary call's serial.
        let mut together = signal;
        together.extend_from_slice(&quiet);
        together.extend_from_slice(&asking);
        peer.send(&together);

        let frame = peer.frame();
        let (reply, _) = message::decode(&frame, 0).expect("decode the reply");
        assert_eq!(reply.kind, message::MessageType::MethodReturn);
        assert_eq!(
            reply.fields.reply_serial,
            Some(4),
            "the answer belongs to the call that asked for one"
        );
        // And that is the ONLY answer: nothing follows it.
        peer.expect_silence();
    }

    /// A CONNECT that never returns is given up on, which is a different
    /// fault from the silent bus below and was not bounded at all before.
    ///
    /// `connect(2)` on a unix socket whose accept queue is full blocks against
    /// the connecting socket's `SO_SNDTIMEO`, and a timeout installed after
    /// `UnixStream::connect` has returned cannot bound a call that has not
    /// returned. `ready=` survived that because td-svc group-kills each probe
    /// attempt; `/etc/bootsuccess` calls the probe with no wrapper of its own,
    /// so an unbounded connect there hangs the health target until the HOST
    /// kills the VM — a bare timeout with no guest-side reason in it, which is
    /// the failure the whole boot budget exists to prevent.
    #[test]
    fn a_connect_that_never_returns_is_given_up_on() {
        let (tell, hear) = mpsc::channel();
        thread::spawn(move || {
            // Run it on its own thread so that a `connect_by` which does NOT
            // give up fails this test rather than hanging it.
            let outcome = bus_client::connect_by(
                std::time::Duration::from_millis(150),
                "td-busd-probe-connect",
                || {
                    thread::sleep(std::time::Duration::from_secs(30));
                    Err(io::Error::other(
                        "waited for a connect that should have been abandoned",
                    ))
                },
            )
            .map_err(|error| error.to_string());
            let _ = tell.send(outcome);
        });
        match hear.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(_)) => panic!("a connect that never returned produced a stream"),
            Ok(Err(why)) => assert!(
                why.contains("did not accept in time"),
                "gave up for another reason: {why}"
            ),
            Err(_) => panic!("the connect was never given up on"),
        }
    }

    /// A probe's wait in these tests. On a loaded machine a wait of 200 ms can
    /// be over before the probe has written its first line, and it then gives up
    /// for that reason and not for the silent bus.
    const SHORT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

    /// The probe's wait is ONE deadline over connect and answer together, not
    /// one each. Two deadlines would let a bus that is slow to accept AND slow
    /// to answer hold the probe for twice `PROBE_TIMEOUT`, and the boot budget
    /// is derived from the single figure.
    #[test]
    fn the_probes_deadline_covers_the_connect_and_the_answer_together() {
        let dir = scratch("one-deadline");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        // Accept, and then never answer: the connect is instant, so all of the
        // wait is spent on the read.
        let held = thread::spawn(move || bound.listener().accept().map(|(stream, _)| stream));

        let wait = SHORT_WAIT;
        let started = std::time::Instant::now();
        let outcome = probe_within(&path, this_uid(), wait);
        let spent = started.elapsed();
        assert!(outcome.is_err(), "a silent bus answered");
        assert!(
            spent < wait.saturating_mul(2),
            "the probe spent {spent:?} against a {wait:?} deadline, so the connect \
             and the answer are being given a deadline each"
        );
        drop(held.join());
        fs::remove_dir_all(&dir).ok();
    }

    /// A bus that accepts and then says nothing does not hold `probe` for
    /// ever. applications/architecture.md's `ready=` line calls this, so a probe that
    /// can hang is a readiness check that reports neither ready nor failed —
    /// the supervisor waits on it instead of restarting anything.
    ///
    /// The wait is a parameter so this costs less than the five
    /// seconds the shipped constant would.
    #[test]
    fn a_probe_against_a_silent_bus_gives_up_rather_than_hanging() {
        let dir = scratch("silent");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        // Accept, and then never answer.
        let held = thread::spawn(move || bound.listener().accept().map(|(stream, _)| stream));
        // Run the probe on its own thread so that a probe which does NOT
        // give up fails this test instead of hanging it. Asserting on elapsed
        // time cannot do that: the assertion is never reached.
        let (tell, hear) = mpsc::channel();
        let probing = path.clone();
        let uid = this_uid();
        thread::spawn(move || {
            let outcome = probe_within(&probing, uid, SHORT_WAIT);
            let _ = tell.send(outcome);
        });
        match hear.recv_timeout(std::time::Duration::from_secs(60)) {
            Ok(Ok(summary)) => panic!("a silent bus answered: {summary}"),
            Ok(Err(why)) => assert!(why.contains("read"), "gave up for another reason: {why}"),
            Err(_) => panic!("the probe never gave up"),
        }
        drop(held.join());
        fs::remove_dir_all(&dir).ok();
    }

    /// A sender's serials are unique per connection, per the specification. A
    /// broker answering every call with serial 1 tells a client that every
    /// reply it will ever receive is the same message — harmless while clients
    /// match on `reply_serial`, and a conformance gap in a commit whose
    /// subject is conformance.
    #[test]
    fn each_reply_carries_its_own_serial() {
        let (mut client, _hear) = serving();
        let mut opening = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", uid_hex()).into_bytes();
        // `Hello` once — a second one ends the connection — and then three
        // calls that can be repeated, which is what this is really about.
        opening.extend_from_slice(&bus_call("Hello", 1));
        for serial in 2..=4u32 {
            opening.extend_from_slice(&bus_call("GetId", serial));
        }
        client.write_all(&opening).expect("write");

        // Five frames, not four: the `NameAcquired` for the unique name is
        // one of the broker's messages too, and it has to carry a serial of
        // its own like any other. Counting it is the point rather than an
        // inconvenience — it comes from the same counter.
        let mut got = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut seen = Vec::new();
        while seen.len() < 5 {
            let read = client.read(&mut chunk).expect("read");
            assert_ne!(read, 0, "the bus closed after {} replies", seen.len());
            got.extend_from_slice(&chunk[..read]);
            let mut rest = after_ok(&got);
            seen.clear();
            while let Ok(Some(length)) = message::frame_len(rest) {
                if rest.len() < length {
                    break;
                }
                let (frame, tail) = rest.split_at(length);
                let (reply, _) = message::decode(frame, 0).expect("decode");
                seen.push((reply.serial, reply.fields.reply_serial));
                rest = tail;
            }
        }
        let serials: Vec<u32> = seen.iter().map(|(serial, _)| *serial).collect();
        let answered: Vec<Option<u32>> = seen.iter().map(|(_, to)| *to).collect();
        assert_eq!(
            answered,
            vec![Some(1), None, Some(2), Some(3), Some(4)],
            "wrong calls answered"
        );
        let mut unique = serials.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            serials.len(),
            "the bus reused a serial: {serials:?}"
        );
        assert!(!serials.contains(&0), "zero is not a legal serial");
    }

    /// The probe's wait is an OVERALL deadline, not a per-read one. A socket
    /// timeout is an inactivity timeout, so a bus that dribbles one byte just
    /// inside it holds `ready=` for `MAX_LINE` times the timeout — hours, on a
    /// check a supervisor is waiting for.
    #[test]
    fn a_probe_against_a_dribbling_bus_still_gives_up() {
        let dir = scratch("dribble");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        let dribbling = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stop = std::sync::Arc::clone(&dribbling);
        // A bus that answers, slowly, for ever — and never ends a line.
        let held = thread::spawn(move || {
            if let Ok((mut stream, _)) = bound.listener().accept() {
                while stop.load(std::sync::atomic::Ordering::Acquire) {
                    if stream.write_all(b"O").is_err() {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        });

        let (tell, hear) = mpsc::channel();
        let probing = path.clone();
        let uid = this_uid();
        thread::spawn(move || {
            // Each read finishes well inside this, so only an overall deadline
            // can end the exchange.
            let outcome = probe_within(&probing, uid, SHORT_WAIT);
            let _ = tell.send(outcome);
        });
        let outcome = hear.recv_timeout(std::time::Duration::from_secs(60));
        dribbling.store(false, std::sync::atomic::Ordering::Release);
        drop(held.join());
        match outcome {
            Ok(Ok(summary)) => panic!("a dribbling bus was accepted: {summary}"),
            Ok(Err(why)) => assert!(why.contains("read"), "gave up for another reason: {why}"),
            Err(_) => panic!("the probe never gave up on a dribbling bus"),
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// A parent this call did not create is left exactly as it was. `bind`
    /// takes its path from argv, so a broker that chmodded whatever it was
    /// handed would make `/tmp` private to one uid on `run --socket /tmp/bus`.
    #[test]
    fn an_existing_parent_directory_keeps_its_mode() {
        let dir = scratch("kept");
        fs::create_dir_all(&dir).expect("scratch");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
        let path = dir.join("bus");
        let bound = bind(&path).expect("bind");
        let mode = fs::metadata(&dir).expect("parent").permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "the parent was chmodded to {mode:o}");
        // The socket itself is still private, which is what defends it when
        // the parent belongs to somebody else.
        let socket = fs::metadata(bound.path())
            .expect("socket")
            .permissions()
            .mode();
        assert_eq!(socket & 0o777, 0o600, "socket is {socket:o}");
        fs::remove_dir_all(&dir).ok();
    }

    /// A peer that sends rubbish after BEGIN is disconnected rather than
    /// tolerated, and the refusal says what was wrong with it.
    #[test]
    fn a_malformed_message_ends_the_connection() {
        let (mut client, hear) = serving();
        let hex: String = this_uid()
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut opening = format!("\0AUTH EXTERNAL {hex}\r\nBEGIN\r\n").into_bytes();
        // A plausible header with an impossible endianness byte.
        opening.extend_from_slice(&[b'Q'; 16]);
        client.write_all(&opening).expect("write");
        let outcome = ended(&hear);
        match outcome.ended {
            Ended::Refused(why) => {
                assert!(
                    why.to_string().contains("frame") || why.to_string().contains("message"),
                    "{why}"
                )
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}
