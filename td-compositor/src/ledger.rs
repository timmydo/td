//! The memory clients make td hold: the one place that counts it, and from
//! which each budget's room is answered (td-compositor/DESIGN.md, "Picture
//! budgets").
//!
//! What is counted is what is held. A picture keeps its `Room` and a copy
//! being written its own, wherever they go, and the bytes are counted until
//! that drops. A client GPU buffer has one `Lease`, whoever shows it.

use crate::allocation::{push_in, Alloc};
use crate::limits::SURE_CLIENTS;
use crate::scene::SurfaceKey;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// Buffers a surface redraws with on the room of the one it shows: one
/// awaiting its fence, one queued behind that, and one replaced and still on
/// the glass.
pub(crate) const MAX_REDRAWS: usize = 3;
/// Of the budget, what one client's buffers may hold beside the room they
/// have: redraws, one of which always may, and those held until copied.
const REDRAW_SHARE: usize = 4;
/// Of the budget, what each client is always given, whatever the others hold.
const FLOOR_SHARE: usize = 256;
/// Of the budget, how small what may pass a client's share is, a menu or a
/// dialog, while a quarter of what is shared stays free.
const SMALL_SHARE: usize = 64;

/// Bytes held now, counted in every sum above it as well.
struct Counter {
    above: Option<Arc<Counter>>,
    held: AtomicUsize,
    /// Set with every byte given back, in the topmost counter.
    freed: AtomicBool,
}

impl Counter {
    fn new(above: Option<&Arc<Counter>>) -> Arc<Counter> {
        Arc::new(Counter {
            above: above.map(Arc::clone),
            held: AtomicUsize::new(0),
            freed: AtomicBool::new(false),
        })
    }

    fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    fn add(&self, bytes: usize) {
        self.held.fetch_add(bytes, Ordering::Relaxed);
        if let Some(above) = &self.above {
            above.add(bytes);
        }
    }

    fn take(&self, bytes: usize) {
        self.held.fetch_sub(bytes, Ordering::Relaxed);
        match &self.above {
            Some(above) => above.take(bytes),
            None => self.freed.store(true, Ordering::Relaxed),
        }
    }
}

/// Bytes of td's own memory, counted until this drops.
pub(crate) struct Room {
    of: Arc<Counter>,
    bytes: usize,
}

impl Room {
    fn new(of: &Arc<Counter>, bytes: usize) -> Room {
        of.add(bytes);
        Room {
            of: Arc::clone(of),
            bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Room in no budget.
    #[cfg(test)]
    pub(crate) fn for_test(bytes: usize) -> Room {
        Room::new(&Counter::new(None), bytes)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.of.take(self.bytes);
    }
}

/// Room for one GPU buffer, shared by those that redraw it: the largest of
/// them is counted, so it only shrinks.
struct Slot {
    of: Arc<Counter>,
    bytes: AtomicUsize,
}

impl Slot {
    fn new(of: &Arc<Counter>, bytes: usize) -> Arc<Slot> {
        of.add(bytes);
        Arc::new(Slot {
            of: Arc::clone(of),
            bytes: AtomicUsize::new(bytes),
        })
    }

    fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    fn shrink(&self, bytes: usize) {
        let before = self.bytes.fetch_min(bytes, Ordering::Relaxed);
        self.of.take(before.saturating_sub(bytes));
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.of.take(self.bytes());
    }
}

/// What holds a client's buffer for td. Every surface that shows the
/// buffer, and every commit step and copy that will, keeps a clone; the
/// lease ends once the last one is gone and the paint that stopped showing
/// it is on glass (`Ledger::end_leases`).
#[derive(Default)]
pub struct LeaseToken {
    /// A copy may outlive its client, whose leases go at once.
    _slot: Option<Arc<Slot>>,
    /// It is past the budget: a surface shows the copy, and lets it go.
    until_copied: bool,
}

impl LeaseToken {
    pub(crate) fn until_copied(&self) -> bool {
        self.until_copied
    }
}

/// One held client buffer: applications/hardware-rendering.md's lease.
struct Lease {
    object: u32,
    serial: u64,
    token: Weak<LeaseToken>,
    bytes: usize,
    /// None for one held until it is copied, and for an shm buffer, which has
    /// no bytes: it costs td its descriptor alone.
    slot: Option<Arc<Slot>>,
    /// The first paint without the buffer, once nothing holds it.
    due: Option<u64>,
}

impl Lease {
    fn until_copied(&self) -> bool {
        self.slot.is_none() && self.bytes > 0
    }
}

/// Whether two leases or a lease and a token stand in one room.
fn same(one: Option<&Arc<Slot>>, other: Option<&Arc<Slot>>) -> bool {
    one.zip(other).is_some_and(|(a, b)| Arc::ptr_eq(a, b))
}

/// One surface's pictures, and the bytes of the newest: another is there
/// only until the newest has replaced it.
struct Pictures {
    held: Arc<Counter>,
    newest: usize,
}

struct ClientCounters {
    pictures: Arc<Counter>,
    buffers: Arc<Counter>,
}

pub(crate) struct Ledger {
    /// Bytes each budget has, for every client together.
    budget: usize,
    pictures: Arc<Counter>,
    buffers: Arc<Counter>,
    copying: Arc<Counter>,
    clients: BTreeMap<u64, ClientCounters>,
    surfaces: BTreeMap<SurfaceKey, Pictures>,
    leases: BTreeMap<u64, Vec<Lease>>,
}

impl Ledger {
    pub(crate) fn new(budget: usize) -> Ledger {
        Ledger {
            budget,
            pictures: Counter::new(None),
            buffers: Counter::new(None),
            copying: Counter::new(None),
            clients: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            leases: BTreeMap::new(),
        }
    }

    pub(crate) fn budget(&self) -> usize {
        self.budget
    }

    pub(crate) fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
    }

    /// What each client is always given.
    fn floor(&self) -> usize {
        self.budget / FLOOR_SHARE
    }

    /// What is left of the picture budget beside the floors set aside,
    /// whether anyone has them or not, and past those of every client that
    /// has a picture.
    pub(crate) fn shared(&self) -> usize {
        self.beside_floors(self.holders(|client| &client.pictures))
            .unwrap_or(0)
    }

    /// The clients that hold any of one of the budgets. Each budget has its
    /// own: a client that holds none of one has no floor set aside there.
    fn holders(&self, counter: impl Fn(&ClientCounters) -> &Counter) -> usize {
        self.clients
            .values()
            .filter(|client| counter(client).held() > 0)
            .count()
    }

    /// What is left of a budget when `holders` have their floors in it, or
    /// none where it has not that many.
    fn beside_floors(&self, holders: usize) -> Option<usize> {
        let floors = holders.max(SURE_CLIENTS);
        self.budget.checked_sub(self.floor().checked_mul(floors)?)
    }

    /// Of `held` by every client together, what is held of the shared part.
    fn of_shared(&self, held: usize, counter: impl Fn(&ClientCounters) -> &Counter) -> usize {
        self.clients.values().fold(held, |held, client| {
            held.saturating_sub(counter(client).held().min(self.floor()))
        })
    }

    /// The rule both budgets follow. Its floor is a client's own. Above it
    /// `more` bytes fit one that holds `own` while it leaves free at least as
    /// much of the shared part, of which all hold `shared`, as it then holds:
    /// one alone has half, and after n that take all they may, the next still
    /// has its 1 in 2^(n+1). Something small needs only a quarter left free.
    ///
    /// Of `holders` clients that hold any of the budget, one past those whose
    /// floors are set aside takes its own out of the shared part with its
    /// first piece, so that must have it free.
    fn fits(&self, holders: usize, own: usize, shared: usize, more: usize) -> bool {
        let above = |held: usize| held.saturating_sub(self.floor());
        let after = above(own.saturating_add(more));
        let all = shared.saturating_add(after.saturating_sub(above(own)));
        let holders = holders.saturating_add(usize::from(own == 0));
        if after == 0 && (own > 0 || holders <= SURE_CLIENTS) {
            return true;
        }
        self.beside_floors(holders).is_some_and(|budget| {
            all.saturating_add(after) <= budget
                || (more <= self.budget / SMALL_SHARE && all <= budget - budget / 4)
        })
    }

    /// Whether room was given back since this was last asked.
    pub(crate) fn take_freed(&self) -> bool {
        let taken = |counter: &Counter| counter.freed.swap(false, Ordering::Relaxed);
        // Each is asked, so that each mark goes.
        taken(&self.pictures) | taken(&self.copying)
    }

    fn client(&mut self, client: u64) -> &ClientCounters {
        let (pictures, buffers) = (&self.pictures, &self.buffers);
        self.clients
            .entry(client)
            .or_insert_with(|| ClientCounters {
                pictures: Counter::new(Some(pictures)),
                buffers: Counter::new(Some(buffers)),
            })
    }

    /// What `client`'s pictures hold of td's own memory, and every client's.
    pub(crate) fn pictures(&self, client: u64) -> (usize, usize) {
        let own = self.clients.get(&client);
        (
            own.map_or(0, |own| own.pictures.held()),
            self.pictures.held(),
        )
    }

    /// The room of `client`'s GPU buffers, and of every client's.
    pub(crate) fn buffers(&self, client: u64) -> (usize, usize) {
        let own = self.clients.get(&client);
        (own.map_or(0, |own| own.buffers.held()), self.buffers.held())
    }

    /// What the picture of `key` holds.
    fn picture_of(&self, key: SurfaceKey) -> usize {
        self.surfaces
            .get(&key)
            .map_or(0, |of| of.newest.min(of.held.held()))
    }

    /// Whether `key` may hold `bytes` of picture. What it holds already stays
    /// its own, so a redraw at the same size or a smaller one never asks.
    pub(crate) fn has_room(&self, key: SurfaceKey, bytes: usize) -> bool {
        let more = bytes.saturating_sub(self.picture_of(key));
        let (own, shared) = (self.pictures(key.client).0, self.shared_in_use());
        let holders = self.holders(|client| &client.pictures);
        more == 0 || self.fits(holders, own, shared, more)
    }

    /// Room for a picture of `key` that replaces the one it has.
    pub(crate) fn picture(&mut self, key: SurfaceKey, bytes: usize) -> Option<Room> {
        if !self.has_room(key, bytes) {
            return None;
        }
        let of = Arc::clone(&self.client(key.client).pictures);
        let pictures = self.surfaces.entry(key).or_insert_with(|| Pictures {
            held: Counter::new(Some(&of)),
            newest: 0,
        });
        pictures.newest = bytes;
        Some(Room::new(&pictures.held, bytes))
    }

    /// Every picture and every copy being written, in bytes.
    pub(crate) fn in_use(&self) -> usize {
        self.pictures.held().saturating_add(self.copying.held())
    }

    /// The same, less what is within the clients' floors.
    pub(crate) fn shared_in_use(&self) -> usize {
        self.of_shared(self.in_use(), |client| &client.pictures)
    }

    /// Bytes of the copy destinations being written.
    #[cfg(test)]
    pub(crate) fn copying(&self) -> usize {
        self.copying.held()
    }

    pub(crate) fn copy(&self, bytes: usize) -> Room {
        Room::new(&self.copying, bytes)
    }

    /// Hold a client's GPU buffer of `bytes`, whoever shows it: one already
    /// held is held again, its lease no longer ending. `shown` holds the one
    /// the surface it is for shows now: a redraw stands in that one's room,
    /// `MAX_REDRAWS` of them. Any other asks for room, and without it one to
    /// be `placed` in the scene is held only until it is copied. Both kinds
    /// have the client's share for them; `None` is past that too, and for a
    /// buffer held until copied that nobody would copy here.
    pub(crate) fn lease(
        &mut self,
        client: u64,
        (object, serial): (u32, u64),
        bytes: usize,
        shown: Option<&LeaseToken>,
        placed: bool,
    ) -> Option<Arc<LeaseToken>> {
        if let Some(lease) = self.lease_of(client, serial) {
            // Decided first: a lease this refuses goes on ending when it was
            // to end.
            if !placed && lease.until_copied() {
                return None;
            }
            return self.lease_again(client, object, serial);
        }
        let (own, all) = self.buffers(client);
        let leases = self.leases.get(&client).map_or(&[][..], Vec::as_slice);
        let beside = leases
            .iter()
            .fold(0usize, |sum, lease| sum.saturating_add(lease.bytes))
            .saturating_sub(own);
        let within = beside.saturating_add(bytes) <= self.budget / REDRAW_SHARE;
        let shown = shown.and_then(|token| token._slot.as_ref()).filter(|slot| {
            let standing = leases
                .iter()
                .filter(|lease| same(lease.slot.as_ref(), Some(slot)))
                .count();
            bytes <= slot.bytes() && standing <= MAX_REDRAWS && (within || beside == 0)
        });
        let shared = self.of_shared(all, |client| &client.buffers);
        let holders = self.holders(|client| &client.buffers);
        let slot = match shown {
            Some(slot) => Some(Arc::clone(slot)),
            None if self.fits(holders, own, shared, bytes) => {
                Some(Slot::new(&self.client(client).buffers, bytes))
            }
            None if placed && within => None,
            None => return None,
        };
        self.start_lease(client, (object, serial), bytes, slot)
    }

    fn lease_of(&self, client: u64, serial: u64) -> Option<&Lease> {
        let mut leases = self.leases.get(&client)?.iter();
        leases.find(|lease| lease.serial == serial)
    }

    /// Whether a lease will give this buffer back.
    pub(crate) fn holds(&self, client: u64, serial: u64) -> bool {
        self.lease_of(client, serial).is_some()
    }

    /// Hold a client's shm buffer unread, costing td nothing but its
    /// descriptor.
    pub(crate) fn lease_shm(
        &mut self,
        client: u64,
        object: u32,
        serial: u64,
    ) -> Option<Arc<LeaseToken>> {
        self.lease_again(client, object, serial)
            .or_else(|| self.start_lease(client, (object, serial), 0, None))
    }

    fn lease_again(&mut self, client: u64, object: u32, serial: u64) -> Option<Arc<LeaseToken>> {
        let lease = self
            .leases
            .get_mut(&client)?
            .iter_mut()
            .find(|lease| lease.serial == serial)?;
        lease.due = None;
        lease.object = object;
        if let Some(token) = lease.token.upgrade() {
            return Some(token);
        }
        let token = Arc::new(LeaseToken {
            _slot: lease.slot.as_ref().map(Arc::clone),
            until_copied: lease.until_copied(),
        });
        lease.token = Arc::downgrade(&token);
        Some(token)
    }

    fn start_lease(
        &mut self,
        client: u64,
        (object, serial): (u32, u64),
        bytes: usize,
        slot: Option<Arc<Slot>>,
    ) -> Option<Arc<LeaseToken>> {
        let token = Arc::new(LeaseToken {
            _slot: slot.as_ref().map(Arc::clone),
            until_copied: slot.is_none() && bytes > 0,
        });
        push_in(
            &Alloc::UNLIMITED,
            self.leases.entry(client).or_default(),
            Lease {
                object,
                serial,
                token: Arc::downgrade(&token),
                bytes,
                slot,
                due: None,
            },
        )
        .ok()?;
        Some(token)
    }

    /// Notice every lease nothing holds any more, due at the paint `due`,
    /// and end those whose paint is `on_glass`: the first that rendered the
    /// scene without the buffer, so no frame in flight still shows it. Each
    /// ended one is told to `released`.
    pub(crate) fn end_leases(
        &mut self,
        due: u64,
        on_glass: u64,
        mut released: impl FnMut(u64, u32, u64),
    ) {
        for (client, leases) in &mut self.leases {
            let before = leases.len();
            leases.retain_mut(|lease| {
                if lease.token.strong_count() > 0 {
                    lease.due = None;
                    return true;
                }
                if *lease.due.get_or_insert(due) > on_glass {
                    return true;
                }
                released(*client, lease.object, lease.serial);
                false
            });
            if leases.len() == before {
                continue;
            }
            for slot in leases.iter().filter_map(|lease| lease.slot.as_ref()) {
                let largest = leases
                    .iter()
                    .filter(|lease| same(lease.slot.as_ref(), Some(slot)))
                    .map(|lease| lease.bytes)
                    .max();
                slot.shrink(largest.unwrap_or(0));
            }
        }
        self.leases.retain(|_, leases| !leases.is_empty());
    }

    /// The surface went; a picture of it still kept is counted till it goes.
    pub(crate) fn forget_surface(&mut self, key: SurfaceKey) {
        self.surfaces.remove(&key);
    }

    /// The client went, and is given nothing back. What a copy of its still
    /// holds is counted till that ends.
    pub(crate) fn forget_client(&mut self, client: u64) {
        self.leases.remove(&client);
        self.clients.remove(&client);
        self.surfaces.retain(|key, _| key.client != client);
    }

    /// Bytes of every buffer `client` has td hold, its redraws among them.
    #[cfg(test)]
    pub(crate) fn leased_bytes(&self, client: u64) -> usize {
        self.leases
            .get(&client)
            .map_or(0, |leases| leases.iter().map(|lease| lease.bytes).sum())
    }

    /// When each buffer of `client` that nothing holds any more goes back.
    #[cfg(test)]
    pub(crate) fn dues(&self, client: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let leases = self.leases.get(&client).into_iter().flatten();
        leases.filter_map(|lease| Some((lease.serial, lease.due?)))
    }

    /// How many buffers `client` has td hold or not yet given back.
    #[cfg(test)]
    pub(crate) fn leases(&self, client: u64) -> usize {
        self.leases.get(&client).map_or(0, Vec::len)
    }

    /// What holds each buffer `client` has td hold.
    #[cfg(test)]
    pub(crate) fn leased(&self, client: u64) -> impl Iterator<Item = *const LeaseToken> + '_ {
        self.leases
            .get(&client)
            .into_iter()
            .flatten()
            .filter(|lease| lease.token.strong_count() > 0)
            .map(|lease| lease.token.as_ptr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(client: usize, object: u32) -> SurfaceKey {
        SurfaceKey {
            client: client as u64,
            object,
        }
    }

    /// One alone has half of what is shared, and something small a little
    /// more. However many clients take all they may, of either budget, the
    /// last there may be has its floor, and the budget holds.
    #[test]
    fn every_client_has_its_floor_and_none_the_whole() {
        const BUDGET: usize = 256_000;
        let mut ledger = Ledger::new(BUDGET);
        assert_eq!((ledger.floor(), ledger.shared()), (1000, 224_000));
        let (mut rooms, mut tokens) = (Vec::new(), Vec::new());
        for client in 0..SURE_CLIENTS - 1 {
            // Large pieces as long as they fit, then small ones.
            for (kind, bytes) in [50_000, 5000, 1000, 10].into_iter().enumerate() {
                for object in 0.. {
                    let id = (kind * 100_000 + object) as u32;
                    let Some(room) = ledger.picture(key(client, id), bytes) else {
                        break;
                    };
                    rooms.push(room);
                }
                for object in 0.. {
                    let id = (kind * 100_000 + object) as u32;
                    let at = (id, (client * 1_000_000) as u64 + u64::from(id));
                    let Some(token) = ledger.lease(client as u64, at, bytes, None, false) else {
                        break;
                    };
                    tokens.push(token);
                }
                if client == 0 && kind == 0 {
                    assert_eq!(ledger.pictures(0).0, 100_000);
                }
            }
            let (own, all) = ledger.pictures(client as u64);
            assert!(own >= 1000 && all <= BUDGET, "{client}: {own} of {all}");
            assert_eq!(ledger.buffers(client as u64), (own, all));
        }
        let last = SURE_CLIENTS - 1;
        rooms.push(ledger.picture(key(last, 1), 1000).unwrap());
        assert!(ledger
            .lease(last as u64, (1, u64::MAX), 1000, None, false)
            .is_some());
        assert!(ledger.in_use() <= BUDGET);
        drop(rooms);
        assert_eq!(ledger.in_use(), 0);
    }

    /// Past the clients whose floors are set aside one more has its own while
    /// one is free, and the budget holds.
    #[test]
    fn a_client_past_the_sure_ones_has_a_floor_while_one_is_free() {
        const BUDGET: usize = 256_000;
        let mut ledger = Ledger::new(BUDGET);
        let mut rooms = Vec::new();
        for client in 0..60 {
            rooms.push(ledger.picture(key(client, 1), 1000).unwrap());
        }
        assert_eq!(ledger.shared(), BUDGET - 60_000);
        // Small pieces fill what is shared but a quarter, large ones no more.
        for client in 0..60 {
            for bytes in [50_000, 1000] {
                for object in 2.. {
                    let id = (bytes + object) as u32;
                    let Some(room) = ledger.picture(key(client, id), bytes) else {
                        break;
                    };
                    rooms.push(room);
                }
            }
        }
        for client in 60..300 {
            rooms.extend(ledger.picture(key(client, 1), 1000));
        }
        assert!(ledger.in_use() <= BUDGET, "{}", ledger.in_use());
        assert!(ledger.picture(key(300, 1), 1000).is_none());
        rooms.truncate(60);
        assert!(ledger.picture(key(300, 1), 1000).is_some());
    }

    /// Each budget keeps to itself with as many clients as there may be: one
    /// that has something of the one has nothing set aside in the other,
    /// and takes its floor there only while it is free.
    #[test]
    fn a_client_of_one_budget_has_no_floor_in_the_other() {
        const BUDGET: usize = 256_000;
        let mut ledger = Ledger::new(BUDGET);
        let (mut rooms, mut tokens) = (Vec::new(), Vec::new());
        for client in 0..SURE_CLIENTS {
            for bytes in [50_000, 1000, 10] {
                for object in 0..200 {
                    let id = (bytes * 1000 + object) as u32;
                    rooms.extend(ledger.picture(key(client, id), bytes));
                }
            }
        }
        // Every other client there may be holds a GPU buffer first.
        for client in SURE_CLIENTS..300 {
            let id = (1, client as u64);
            tokens.extend(ledger.lease(client as u64, id, 1, None, false));
            rooms.extend(ledger.picture(key(client, 1), 1000));
        }
        assert!(ledger.in_use() <= BUDGET, "{}", ledger.in_use());
        assert_eq!(tokens.len(), 256, "a floor each, no more");
    }

    /// What a refusal looks at it leaves as it was: a buffer nothing holds
    /// goes back when it was to.
    #[test]
    fn a_refused_lease_puts_off_no_release() {
        let mut ledger = Ledger::new(1000);
        let held = ledger.lease(1, (1, 1), 200, None, true).unwrap();
        let more = ledger.lease(1, (2, 2), 240, None, true).unwrap();
        let until = ledger.lease(1, (3, 3), 240, None, true).unwrap();
        assert!(!held.until_copied() && !more.until_copied() && until.until_copied());
        drop(until);
        ledger.end_leases(5, 4, |_, _, _| panic!("before its paint"));
        assert!(ledger.lease(1, (3, 3), 240, None, false).is_none());
        let mut gone = Vec::new();
        ledger.end_leases(9, 5, |_, object, _| gone.push(object));
        assert_eq!(gone, [3]);
    }
}
