//! Complete a push that leans on objects other verified snapshots hold.
//!
//! A client omits every object reachable from any ref the server
//! advertised and may send deltas against them. A forge snapshot must
//! extend exactly one base, so the missing part is copied in from the
//! snapshots that hold it. Each entry keeps its compression: it is
//! copied as the push or its donor stored it, a delta by its base's ID,
//! unless that base does not travel in the completed pack or the chain
//! would pass the verifier's depth or size cap, and then the object
//! travels whole. The completion is therefore about as large as the
//! compressed push plus what it borrowed, and its deltas never reach
//! into the base, so no chain stored in the base grows. The result is
//! an ordinary pack the caller verifies again against that base:
//! nothing Thin reports, `reached` included, is a verdict on its own.
//!
//! Every object Thin keeps resident, sent, reconstructed or borrowed,
//! and every borrowed entry it copies, is charged against one budget
//! the size of the largest pack `finish` may write, so the closure a
//! push needs beyond its base is bounded by MAX_PACK uncompressed.
use super::*;
use crate::object::{tree, Commit, Link, Tag};

struct Held {
    id: Id,
    kind: Kind,
    data: Vec<u8>,
    start: usize,
    // Sent in the push itself, rather than borrowed from a snapshot.
    sent: bool,
    seen: bool,
    // The entry this copy came from.
    packed: Packed,
}

#[derive(Clone, Copy)]
enum Packed {
    // At this offset in the push, naming held object `base` if a delta.
    Sent {
        offset: usize,
        base: Option<usize>,
    },
    // A donor's entry, whose zlib stream is `copied[start..end]` and
    // inflates to `len` bytes, naming `base` if a delta.
    Borrowed {
        start: usize,
        end: usize,
        len: usize,
        base: Option<Id>,
    },
}

// How an object travels in the completed pack.
#[derive(Clone, Copy)]
enum Form {
    // Whole, compressed afresh by the writer.
    Fresh,
    // As its entry was: whole, or a delta at this depth and chain size
    // below a whole object of the completed pack.
    Copied { depth: u8, chain: usize },
    // Being decided further up the current walk.
    Pending,
}

impl Held {
    fn body(&self) -> Result<&[u8], Error> {
        self.data.get(self.start..).ok_or(Error::Index)
    }
}

const EMPTY: u32 = u32::MAX;

/// A set of object IDs numbered in insertion order, with constant-time
/// lookup by open addressing.
#[derive(Default)]
pub struct IdSet {
    ids: Vec<Id>,
    slots: Vec<u32>,
}

// IDs are digests, so any eight of their bytes spread evenly.
fn slot_of(id: Id, mask: usize) -> usize {
    let bytes = id.as_bytes();
    let mut word = [0; 8];
    for (dst, src) in word.iter_mut().zip(bytes) {
        *dst = *src;
    }
    (u64::from_le_bytes(word) as usize) & mask
}

fn place_slot(slots: &mut [u32], id: Id, i: usize) -> Result<(), Error> {
    let mask = slots.len().checked_sub(1).ok_or(Error::Index)?;
    let value = u32::try_from(i).map_err(|_| Error::Limit)?;
    let mut at = slot_of(id, mask);
    loop {
        let slot = slots.get_mut(at).ok_or(Error::Index)?;
        if *slot == EMPTY {
            *slot = value;
            return Ok(());
        }
        at = (at + 1) & mask;
    }
}

impl IdSet {
    /// The number this ID was inserted under.
    pub fn find(&self, id: Id) -> Option<usize> {
        let mask = self.slots.len().checked_sub(1)?;
        let mut at = slot_of(id, mask);
        loop {
            let i = *self.slots.get(at)?;
            if i == EMPTY {
                return None;
            }
            if self.ids.get(i as usize) == Some(&id) {
                return Some(i as usize);
            }
            at = (at + 1) & mask;
        }
    }

    /// Insert an ID, returning its number and whether it is new.
    pub fn add(&mut self, admission: &impl Reservations, id: Id) -> Result<(usize, bool), Error> {
        if let Some(i) = self.find(id) {
            return Ok((i, false));
        }
        let i = self.ids.len();
        // At most half full, so every probe ends.
        if (i + 1) * 2 > self.slots.len() {
            let size = self
                .slots
                .len()
                .max(32)
                .checked_mul(2)
                .ok_or(Error::Limit)?;
            let mut slots = td_alloc::filled_vec(admission, size, EMPTY)?;
            for (n, &id) in self.ids.iter().enumerate() {
                place_slot(&mut slots, id, n)?;
            }
            self.slots = slots;
        }
        place_slot(&mut self.slots, id, i)?;
        push_in(admission, &mut self.ids, id)?;
        Ok((i, true))
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// A received pack resolved in memory, extended with borrowed objects.
pub struct Thin<'a, A> {
    admission: &'a A,
    format: Format,
    tip: Id,
    incoming: &'a [u8],
    // Each sent entry's offset, ascending, and where the last one ends.
    offsets: Vec<usize>,
    end: usize,
    // The zlib streams of borrowed entries.
    copied: Vec<u8>,
    entries: Vec<Entry>,
    done: Vec<bool>,
    // `held[i]` is the object `index` numbers i.
    held: Vec<Held>,
    index: IdSet,
    remaining: usize,
    links: usize,
    prefixes: Vec<usize>,
}

type InBase<'b> = dyn FnMut(Id) -> Result<bool, Error> + 'b;

impl Tip<'_> {
    /// Resolve a possibly thin pack as far as its own entries allow.
    /// A pack may be empty: a client sends one for a tip the server
    /// already advertised.
    pub fn thin<'a, A: Reservations>(
        self,
        admission: &'a A,
        incoming: &'a [u8],
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Thin<'a, A>, Error> {
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        let empty = incoming.len() == 12 + self.format.width()
            && matches!(
                incoming.first_chunk::<12>(),
                Some([b'P', b'A', b'C', b'K', 0, 0, 0, 2 | 3, 0, 0, 0, 0])
            );
        let mut entries = if empty {
            self.check_trailer(incoming, hash)?;
            Vec::new()
        } else {
            let section = self.section(incoming, Most::sent(), hash)?.private();
            entries(
                admission,
                self.format,
                section,
                12,
                &mut Budget::bounded().inflation,
                true,
            )?
        };
        let mut offsets = with_capacity_in(admission, entries.len())?;
        for entry in &entries {
            push_in(admission, &mut offsets, entry.offset)?;
        }
        entries.sort_unstable_by_key(|entry| entry.base);
        let mut thin = Thin {
            admission,
            format: self.format,
            tip,
            incoming,
            offsets,
            end: incoming.len().saturating_sub(self.format.width()),
            copied: Vec::new(),
            done: td_alloc::filled_vec(admission, entries.len(), false)?,
            held: with_capacity_in(admission, entries.len())?,
            index: IdSet::default(),
            entries: Vec::new(),
            remaining: MAX_PACK,
            links: graph::MAX_LINKS,
            prefixes: Vec::new(),
        };
        for i in 0..entries.len() {
            if let Some(Base::Whole(kind)) = entries.get(i).map(|e| e.base) {
                thin.visit(&mut entries, i, kind, None, 0, hash)?;
            }
        }
        thin.entries = entries;
        Ok(thin)
    }
}

// Iterate all of an object's typed links. Gitlinks name no object here.
fn links(
    admission: &impl Reservations,
    format: Format,
    prefixes: &mut Vec<usize>,
    kind: Kind,
    body: &[u8],
    out: &mut Vec<Link>,
) -> Result<(), Error> {
    match kind {
        Kind::Commit => {
            let commit = Commit::parse(format, body).ok_or(Error::Malformed(kind))?;
            push_in(
                admission,
                out,
                Link {
                    kind: Kind::Tree,
                    id: commit.tree,
                },
            )?;
            for id in commit.parents() {
                push_in(
                    admission,
                    out,
                    Link {
                        kind: Kind::Commit,
                        id,
                    },
                )?;
            }
        }
        Kind::Tree => tree(admission, prefixes, format, body, |entry| {
            if let Some(link) = entry.link() {
                push_in(admission, out, link)?;
            }
            Ok(())
        })?,
        Kind::Tag => push_in(
            admission,
            out,
            Tag::parse(format, body)
                .ok_or(Error::Malformed(kind))?
                .target,
        )?,
        Kind::Blob => {}
    }
    Ok(())
}

impl<A: Reservations> Thin<'_, A> {
    fn find(&self, id: Id) -> Option<usize> {
        self.index.find(id)
    }

    // Keep an object once. A copy of an object already held is dropped,
    // except that the push itself may not carry one object twice.
    fn hold(&mut self, item: Held) -> Result<(usize, bool), Error> {
        if let Some(i) = self.find(item.id) {
            let held = self.held.get_mut(i).ok_or(Error::Index)?;
            if held.kind != item.kind {
                return Err(Error::WrongKind);
            }
            if held.sent && item.sent {
                return Err(Error::Duplicate);
            }
            // The held copy stays, but the push has now sent its own.
            held.sent |= item.sent;
            return Ok((i, false));
        }
        td_alloc::reserve_vec(self.admission, &mut self.held, 1)?;
        let (i, _) = self.index.add(self.admission, item.id)?;
        push_in(self.admission, &mut self.held, item)?;
        Ok((i, true))
    }

    fn charge(&mut self, len: usize) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(len)
            .ok_or(Error::Exceeds(Bound::Memory))?;
        Ok(())
    }

    fn visit(
        &mut self,
        entries: &mut [Entry],
        i: usize,
        kind: Kind,
        parent: Option<(usize, usize)>,
        depth: u8,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        let done = self.done.get_mut(i).ok_or(Error::Index)?;
        if *done {
            return Err(Error::Duplicate);
        }
        *done = true;
        let item = entries.get_mut(i).ok_or(Error::Index)?;
        let offset = item.offset;
        let data = core::mem::take(&mut item.data);
        let (id, data, start, len) = if let Some((at, from)) = parent {
            let base = self
                .held
                .get(at)
                .and_then(|h| h.data.get(from..))
                .ok_or(Error::Index)?;
            let mut result = Vec::new();
            let start = reconstruct(
                self.admission,
                &data,
                base,
                self.remaining,
                Bound::Memory,
                kind,
                &mut result,
            )?;
            drop(data);
            let len = result.len() - start;
            ((hash)(self.format, &result), result, start, len)
        } else {
            let mut scratch = Vec::new();
            let id = identify(self.admission, &mut scratch, self.format, hash, kind, &data)?;
            let len = data.len();
            (id, data, 0, len)
        };
        self.charge(len)?;
        let (at, fresh) = self.hold(Held {
            id,
            kind,
            data,
            start,
            sent: true,
            seen: false,
            packed: Packed::Sent {
                offset,
                base: parent.map(|(at, _)| at),
            },
        })?;
        if !fresh {
            self.remaining += len;
        }
        self.children(entries, at, Base::Offset(offset), depth, hash)?;
        // A borrowed copy already resolved the deltas naming this ID.
        if fresh {
            self.children(entries, at, Base::Reference(id), depth, hash)?;
        }
        Ok(())
    }

    fn children(
        &mut self,
        entries: &mut [Entry],
        at: usize,
        key: Base,
        depth: u8,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        let first = entries.partition_point(|e| e.base < key);
        let count = entries
            .get(first..)
            .ok_or(Error::Delta)?
            .iter()
            .take_while(|e| e.base == key)
            .count();
        let (kind, start) = {
            let held = self.held.get(at).ok_or(Error::Index)?;
            (held.kind, held.start)
        };
        for child in first..first + count {
            if depth == MAX_DEPTH {
                return Err(Error::Exceeds(Bound::Depth));
            }
            self.visit(entries, child, kind, Some((at, start)), depth + 1, hash)?;
        }
        Ok(())
    }

    // Accept a whole object from a snapshot and resolve the deltas
    // waiting on it.
    fn supply<B: Reservations, H: Fn(Format, &[u8]) -> Id>(
        &mut self,
        donor: &mut Reader<'_, B, H>,
        id: Id,
        kind: Kind,
        data: Vec<u8>,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        if self.find(id).is_some() {
            return Ok(());
        }
        self.charge(data.len())?;
        let start = self.copied.len();
        let (base, len) = donor.stored(self.admission, id, self.remaining, &mut self.copied)?;
        let end = self.copied.len();
        self.charge(end.saturating_sub(start))?;
        let (at, _) = self.hold(Held {
            id,
            kind,
            data,
            start: 0,
            sent: false,
            seen: false,
            packed: Packed::Borrowed {
                start,
                end,
                len,
                base,
            },
        })?;
        let mut entries = core::mem::take(&mut self.entries);
        let result = self.children(&mut entries, at, Base::Reference(id), 0, hash);
        self.entries = entries;
        result
    }

    // Unresolved REF bases, sorted and distinct.
    fn needed(&mut self) -> Result<Vec<Id>, Error> {
        let mut ids = Vec::new();
        for (entry, done) in self.entries.iter().zip(&self.done) {
            if let (Base::Reference(id), false) = (entry.base, *done) {
                push_in(self.admission, &mut ids, id)?;
            }
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    /// Walk the tip's closure outside the base. Collect the links no
    /// input holds. Report whether the walk met `base_tip` and how many
    /// links it followed.
    fn walk(
        &mut self,
        in_base: &mut InBase<'_>,
        base_tip: Option<Id>,
        missing: &mut Vec<Link>,
    ) -> Result<(bool, usize), Error> {
        for held in &mut self.held {
            held.seen = false;
        }
        let mut stack = Vec::new();
        push_in(
            self.admission,
            &mut stack,
            Link {
                kind: Kind::Commit,
                id: self.tip,
            },
        )?;
        let mut reached = false;
        let mut budget = graph::MAX_LINKS;
        let mut next = Vec::new();
        while let Some(link) = stack.pop() {
            budget = budget.checked_sub(1).ok_or(Error::Exceeds(Bound::Links))?;
            reached |= Some(link.id) == base_tip;
            // A sent or borrowed copy of a base object must not travel.
            if in_base(link.id)? {
                continue;
            }
            let Some(i) = self.find(link.id) else {
                push_in(self.admission, missing, link)?;
                continue;
            };
            let held = self.held.get_mut(i).ok_or(Error::Index)?;
            if held.seen {
                continue;
            }
            if held.kind != link.kind {
                return Err(Error::WrongKind);
            }
            held.seen = true;
            let body = held.data.get(held.start..).ok_or(Error::Index)?;
            next.clear();
            links(
                self.admission,
                self.format,
                &mut self.prefixes,
                link.kind,
                body,
                &mut next,
            )?;
            for link in next.drain(..) {
                push_in(self.admission, &mut stack, link)?;
            }
        }
        missing.sort_unstable_by_key(|l| (l.id, l.kind));
        missing.dedup();
        Ok((reached, graph::MAX_LINKS.saturating_sub(budget)))
    }

    /// Count what the push still lacks beyond the base: unresolved
    /// deltas and missing objects. Also report whether the tip's
    /// closure reaches `base_tip`, as a fast-forward from it must. Only
    /// verifying the finished pack against that base settles either.
    pub fn lacks(
        &mut self,
        in_base: &mut InBase<'_>,
        base_tip: Option<Id>,
    ) -> Result<(usize, bool), Error> {
        let unresolved = self.done.iter().filter(|d| !**d).count();
        let mut missing = Vec::new();
        let (reached, _) = self.walk(in_base, base_tip, &mut missing)?;
        Ok((unresolved + missing.len(), reached))
    }

    /// The commits in the base that the tip's history reaches first,
    /// whether or not the push sent them too. Only commits are walked.
    pub fn frontier(&mut self, in_base: &mut InBase<'_>) -> Result<Vec<Id>, Error> {
        for held in &mut self.held {
            held.seen = false;
        }
        let mut stack = Vec::new();
        push_in(self.admission, &mut stack, self.tip)?;
        let mut found = IdSet::default();
        let mut budget = graph::MAX_LINKS;
        let mut next = Vec::new();
        while let Some(id) = stack.pop() {
            budget = budget.checked_sub(1).ok_or(Error::Exceeds(Bound::Links))?;
            if in_base(id)? {
                found.add(self.admission, id)?;
                continue;
            }
            // A commit neither held nor in the base: finish reports it.
            let Some(i) = self.find(id) else {
                continue;
            };
            let held = self.held.get_mut(i).ok_or(Error::Index)?;
            if held.seen {
                continue;
            }
            if held.kind != Kind::Commit {
                return Err(Error::WrongKind);
            }
            held.seen = true;
            let body = held.data.get(held.start..).ok_or(Error::Index)?;
            next.clear();
            links(
                self.admission,
                self.format,
                &mut self.prefixes,
                Kind::Commit,
                body,
                &mut next,
            )?;
            for link in next.drain(..) {
                if link.kind == Kind::Commit {
                    push_in(self.admission, &mut stack, link.id)?;
                }
            }
        }
        Ok(found.ids)
    }

    /// Take from one snapshot the delta bases it holds. Run it on the
    /// base snapshot too: a client may send deltas against base objects.
    pub fn resolve<B: Reservations, H: Fn(Format, &[u8]) -> Id>(
        &mut self,
        donor: &mut Reader<'_, B, H>,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        if donor.format.ne(&self.format) {
            return Err(Error::Tip);
        }
        loop {
            let mut progress = false;
            for id in self.needed()? {
                if self.find(id).is_none() && donor.contains(id)? {
                    let (kind, body) = donor.object(id)?;
                    self.supply(donor, id, kind, body, hash)?;
                    progress = true;
                }
            }
            if !progress {
                return Ok(());
            }
        }
    }

    /// Take from one donor snapshot the delta bases it holds, then each
    /// missing object it holds with the rest of its closure outside the
    /// base, until a walk finds nothing more it can give. Donors are
    /// snapshots the pusher may read: borrowing copies their objects.
    pub fn absorb<B: Reservations, H: Fn(Format, &[u8]) -> Id>(
        &mut self,
        donor: &mut Reader<'_, B, H>,
        in_base: &mut InBase<'_>,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        self.resolve(donor, hash)?;
        let mut next = Vec::new();
        loop {
            let mut work = Vec::new();
            let (_, steps) = self.walk(in_base, None, &mut work)?;
            self.links = self
                .links
                .checked_sub(steps)
                .ok_or(Error::Exceeds(Bound::Links))?;
            let mut progress = false;
            while let Some(link) = work.pop() {
                self.links = self
                    .links
                    .checked_sub(1)
                    .ok_or(Error::Exceeds(Bound::Links))?;
                if in_base(link.id)? {
                    continue;
                }
                // Descend through a held object this pass has not
                // visited, which only a borrowed one links to, so one
                // pass borrows a chain that alternates sent and donor
                // objects.
                if let Some(i) = self.find(link.id) {
                    let held = self.held.get_mut(i).ok_or(Error::Index)?;
                    if held.seen {
                        continue;
                    }
                    if held.kind != link.kind {
                        return Err(Error::WrongKind);
                    }
                    held.seen = true;
                    let body = held.data.get(held.start..).ok_or(Error::Index)?;
                    next.clear();
                    links(
                        self.admission,
                        self.format,
                        &mut self.prefixes,
                        link.kind,
                        body,
                        &mut next,
                    )?;
                    for link in next.drain(..) {
                        push_in(self.admission, &mut work, link)?;
                    }
                    continue;
                }
                if !donor.contains(link.id)? {
                    continue;
                }
                let data = donor.lookup(link.id, link.kind)?;
                next.clear();
                links(
                    self.admission,
                    self.format,
                    &mut self.prefixes,
                    link.kind,
                    &data,
                    &mut next,
                )?;
                for link in next.drain(..) {
                    push_in(self.admission, &mut work, link)?;
                }
                // Supplying may resolve deltas whose links a new walk follows.
                self.supply(donor, link.id, link.kind, data, hash)?;
                if let Some(i) = self.find(link.id) {
                    self.held.get_mut(i).ok_or(Error::Index)?.seen = true;
                }
                progress = true;
            }
            if !progress {
                return Ok(());
            }
        }
    }

    /// Write the tip's closure outside the base as one pack after the
    /// end of `out`: sent entries as sent, deltas by base ID while their
    /// base travels too, and every other object whole. Fails if
    /// anything is still missing or unresolved.
    pub fn finish(
        mut self,
        in_base: &mut InBase<'_>,
        hash: &impl Fn(Format, &[u8]) -> Id,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if self.done.iter().any(|d| !*d) {
            return Err(Error::Delta);
        }
        let mut missing = Vec::new();
        self.walk(in_base, None, &mut missing)?;
        if !missing.is_empty() {
            return Err(Error::Missing);
        }
        let format = self.format;
        let mut forms = td_alloc::filled_vec(self.admission, self.held.len(), None)?;
        let mut writer = Writer::new(self.admission, out, MAX_PACK)?;
        for (i, held) in self.held.iter().enumerate() {
            if !held.seen {
                continue;
            }
            let Form::Copied { .. } = self.form(i, &mut forms, 0)? else {
                writer.object(held.kind, held.body()?)?;
                continue;
            };
            let (base, len, stream) = match held.packed {
                Packed::Sent { offset, base } => {
                    let base = match base {
                        Some(b) => Some(self.held.get(b).ok_or(Error::Index)?.id),
                        None => None,
                    };
                    let (len, stream) = self.sent_entry(offset)?;
                    (base, len, stream)
                }
                Packed::Borrowed {
                    start,
                    end,
                    len,
                    base,
                } => (base, len, self.copied.get(start..end).ok_or(Error::Index)?),
            };
            match base {
                Some(base) => writer.copy_delta(base, len, stream)?,
                None => writer.copy_whole(held.kind, len, stream)?,
            }
        }
        writer.finish(format, hash)
    }

    // How held object `i` travels, deciding its delta base first. A
    // delta keeps its form only below a base that travels too, within
    // the depth and chain size the verifier allows. Two donors may store
    // a pair of objects as deltas of each other; a delta whose base is
    // still being decided travels whole, so no cycle is written. Past
    // MAX_DEPTH hops up a chain that mixes sent and borrowed entries the
    // object travels whole, which also bounds the recursion.
    fn form(&self, i: usize, forms: &mut [Option<Form>], hops: u8) -> Result<Form, Error> {
        if let Some(form) = *forms.get(i).ok_or(Error::Index)? {
            return Ok(form);
        }
        let held = self.held.get(i).ok_or(Error::Index)?;
        // Whether the entry is a delta, and the held object it names.
        let (delta, base) = match held.packed {
            Packed::Sent { base, .. } => (base.is_some(), base),
            Packed::Borrowed { base, .. } => (base.is_some(), base.and_then(|id| self.find(id))),
        };
        let form = match (delta, base) {
            (false, _) => Form::Copied { depth: 0, chain: 0 },
            (true, Some(b)) if hops < MAX_DEPTH && self.held.get(b).is_some_and(|h| h.seen) => {
                *forms.get_mut(i).ok_or(Error::Index)? = Some(Form::Pending);
                let (depth, chain) = match self.form(b, forms, hops + 1)? {
                    Form::Fresh => (0, Some(0)),
                    Form::Copied { depth, chain } => (depth, Some(chain)),
                    Form::Pending => (MAX_DEPTH, None),
                };
                match chain.and_then(|c| c.checked_add(held.body().ok()?.len())) {
                    Some(chain) if depth < MAX_DEPTH && chain <= MAX_CHAIN_BYTES => Form::Copied {
                        depth: depth + 1,
                        chain,
                    },
                    _ => Form::Fresh,
                }
            }
            _ => Form::Fresh,
        };
        *forms.get_mut(i).ok_or(Error::Index)? = Some(form);
        Ok(form)
    }

    // A sent entry's inflated length and zlib stream as received.
    fn sent_entry(&self, offset: usize) -> Result<(usize, &[u8]), Error> {
        let k = self
            .offsets
            .binary_search(&offset)
            .map_err(|_| Error::Index)?;
        let end = self.offsets.get(k + 1).copied().unwrap_or(self.end);
        let mut input = self.incoming.get(offset..end).ok_or(Error::Index)?;
        let (_, len) = entry_head(self.format, &mut input, offset)?;
        Ok((len, input))
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    /// Write each object reachable from this tip, at most once, unless
    /// `skip` holds it or `seen` (extended here) lists it.
    pub fn export_closure<W: Reservations>(
        &mut self,
        skip: &mut InBase<'_>,
        seen: &mut IdSet,
        out: &mut Writer<'_, W>,
    ) -> Result<(), Error> {
        let mut stack = Vec::new();
        push_in(
            self.admission,
            &mut stack,
            Link {
                kind: Kind::Commit,
                id: self.tip,
            },
        )?;
        let mut next = Vec::new();
        let mut budget = graph::MAX_LINKS;
        while let Some(link) = stack.pop() {
            budget = budget.checked_sub(1).ok_or(Error::Exceeds(Bound::Links))?;
            if seen.find(link.id).is_some() || skip(link.id)? {
                continue;
            }
            let body = self.lookup(link.id, link.kind)?;
            out.object(link.kind, &body)?;
            seen.add(self.admission, link.id)?;
            next.clear();
            links(
                self.admission,
                self.format,
                &mut self.prefixes,
                link.kind,
                &body,
                &mut next,
            )?;
            for link in next.drain(..) {
                push_in(self.admission, &mut stack, link)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::pack::tests::{pack, stream, whole};
    use td_alloc::Alloc;

    // Distinct content, distinct ID; every pack trailer is [9; 20].
    fn digest(_: Format, data: &[u8]) -> Id {
        if data.starts_with(b"PACK") {
            return Id::Sha1([9; 20]);
        }
        let mut out = [0; 20];
        for (seed, chunk) in out.chunks_mut(8).enumerate() {
            let mut h = 0xcbf2_9ce4_8422_2325u64 ^ seed as u64;
            for b in data {
                h = (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
            }
            let bytes = h.to_be_bytes();
            chunk.copy_from_slice(bytes.get(..chunk.len()).unwrap());
        }
        Id::Sha1(out)
    }

    fn id(kind: &str, body: &[u8]) -> Id {
        let mut data = format!("{kind} {}\0", body.len()).into_bytes();
        data.extend_from_slice(body);
        digest(Format::Sha1, &data)
    }

    fn tree(entries: &[(&str, Id)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, id) in entries {
            body.extend_from_slice(format!("100644 {name}\0").as_bytes());
            body.extend_from_slice(id.as_bytes());
        }
        body
    }

    fn commit(tree: Id, parent: Option<Id>) -> Vec<u8> {
        let parent = parent.map_or(String::new(), |p| format!("parent {p}\n"));
        format!("tree {tree}\n{parent}author T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n")
            .into_bytes()
    }

    struct Fixture {
        base: Vec<u8>,
        base_tip: Id,
        donor: Vec<u8>,
        donor_tip: Id,
        push: Vec<u8>,
        tip: Id,
    }

    // The base is one commit. The donor adds a blob on top of it. The
    // push rebases onto the base: it omits that blob and sends a new one
    // as a REF delta against it.
    fn fixture() -> Fixture {
        let b1 = b"first".as_slice();
        let b2 = b"hello".as_slice();
        let t1 = tree(&[("a", id("blob", b1))]);
        let c1 = commit(id("tree", &t1), None);
        let mut data = Vec::new();
        whole(&mut data, 1, &c1);
        whole(&mut data, 2, &t1);
        whole(&mut data, 3, b1);
        let base = pack(3, &data);
        let t2 = tree(&[("a", id("blob", b1)), ("b", id("blob", b2))]);
        let c2 = commit(id("tree", &t2), Some(id("commit", &c1)));
        whole(&mut data, 1, &c2);
        whole(&mut data, 2, &t2);
        whole(&mut data, 3, b2);
        let donor = pack(6, &data);
        let b3 = b"hello world".as_slice();
        let t3 = tree(&[("b", id("blob", b2)), ("c", id("blob", b3))]);
        let c3 = commit(id("tree", &t3), Some(id("commit", &c1)));
        let mut sent = Vec::new();
        whole(&mut sent, 1, &c3);
        whole(&mut sent, 2, &t3);
        sent.push(0x70 | 11);
        sent.extend_from_slice(id("blob", b2).as_bytes());
        sent.extend(stream(&[
            5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd',
        ]));
        Fixture {
            base,
            base_tip: id("commit", &c1),
            donor,
            donor_tip: id("commit", &c2),
            push: pack(3, &sent),
            tip: id("commit", &c3),
        }
    }

    fn tip(id: &str) -> Tip<'_> {
        Tip {
            format: Format::Sha1,
            id,
            reference: "refs/heads/work",
            allowance: Allowance::Bounded,
        }
    }

    #[test]
    fn borrow_the_omitted_closure_and_resolve_thin_deltas() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let (base_name, donor_name, name) = (
            f.base_tip.to_string(),
            f.donor_tip.to_string(),
            f.tip.to_string(),
        );
        let base = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut donor = tip(&donor_name).reader(&a, &f.donor, None, digest).unwrap();
        let mut in_base = |id| base.contains(id);
        let pushed = tip(&name);
        // The push alone extends neither snapshot.
        let body = f.base.get(..f.base.len() - 20).unwrap();
        let update = pushed.increment(&f.push, digest).unwrap();
        assert!(update.rebuild_index(&a, f.base_tip, body, digest).is_err());

        let mut thin = pushed.thin(&a, &f.push, &digest).unwrap();
        assert_eq!(
            thin.lacks(&mut in_base, Some(f.base_tip)).unwrap(),
            (3, true)
        );
        // Not a fast-forward from the donor's tip.
        assert!(!thin.lacks(&mut in_base, Some(f.donor_tip)).unwrap().1);
        thin.absorb(&mut donor, &mut in_base, &digest).unwrap();
        assert_eq!(thin.lacks(&mut in_base, None).unwrap().0, 0);
        let mut out = vec![42];
        thin.finish(&mut in_base, &digest, &mut out).unwrap();
        assert_eq!(out.first(), Some(&42));
        let completed = out.get(1..).unwrap();
        assert_eq!(completed.get(8..12), Some(&4u32.to_be_bytes()[..]));
        // The sent delta travels as sent, against the borrowed blob.
        let mut delta = id("blob", b"hello").as_bytes().to_vec();
        delta.extend(stream(&[
            5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd',
        ]));
        assert!(completed.windows(delta.len()).any(|w| w == delta));
        assert!(!completed.windows(11).any(|w| w == b"hello world"));
        let update = pushed.increment(completed, digest).unwrap();
        let index = update.rebuild_index(&a, f.base_tip, body, digest).unwrap();
        assert_eq!(index.tip, f.tip);
    }

    #[test]
    fn an_empty_pack_borrows_its_whole_tip() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let (base_name, donor_name) = (f.base_tip.to_string(), f.donor_tip.to_string());
        let base = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut donor = tip(&donor_name).reader(&a, &f.donor, None, digest).unwrap();
        let mut in_base = |id| base.contains(id);
        let empty = pack(0, &[]);
        let mut thin = tip(&donor_name).thin(&a, &empty, &digest).unwrap();
        assert_eq!(thin.lacks(&mut in_base, None).unwrap().0, 1);
        thin.absorb(&mut donor, &mut in_base, &digest).unwrap();
        let mut out = Vec::new();
        thin.finish(&mut in_base, &digest, &mut out).unwrap();
        assert_eq!(out.get(8..12), Some(&3u32.to_be_bytes()[..]));
        let mut torn = empty.clone();
        *torn.last_mut().unwrap() ^= 1;
        assert!(tip(&donor_name).thin(&a, &torn, &digest).is_err());
    }

    #[test]
    fn borrowed_deltas_keep_their_form_while_their_base_travels() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let base_name = f.base_tip.to_string();
        let base = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut in_base = |id| base.contains(id);
        // A donor stores "hello world" as an OFS delta against "hello".
        let (b2, b3) = (b"hello".as_slice(), b"hello world".as_slice());
        let t2 = tree(&[("b", id("blob", b2)), ("c", id("blob", b3))]);
        let c2 = commit(id("tree", &t2), Some(f.base_tip));
        let mut data = f.base.get(12..f.base.len() - 20).unwrap().to_vec();
        whole(&mut data, 1, &c2);
        whole(&mut data, 2, &t2);
        let at = data.len() + 12;
        whole(&mut data, 3, b2);
        let distance = data.len() + 12 - at;
        let instructions = [5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd'];
        data.extend([0x60 | 11, u8::try_from(distance).unwrap()]);
        data.extend(stream(&instructions));
        let donor_pack = pack(7, &data);
        let name = id("commit", &c2).to_string();
        let mut donor = tip(&name).reader(&a, &donor_pack, None, digest).unwrap();
        // The client held the tip already and sends an empty pack.
        let empty = pack(0, &[]);
        let mut thin = tip(&name).thin(&a, &empty, &digest).unwrap();
        thin.absorb(&mut donor, &mut in_base, &digest).unwrap();
        let mut out = Vec::new();
        thin.finish(&mut in_base, &digest, &mut out).unwrap();
        assert_eq!(out.get(8..12), Some(&4u32.to_be_bytes()[..]));
        // Copied as a REF delta naming its base, which travels too.
        let mut delta = vec![0x70 | 11];
        delta.extend_from_slice(id("blob", b2).as_bytes());
        delta.extend(stream(&instructions));
        assert!(out.windows(delta.len()).any(|w| w == delta));
        assert!(!out.windows(b3.len()).any(|w| w == b3));
        let pushed = tip(&name);
        let update = pushed.increment(&out, digest).unwrap();
        let body = f.base.get(..f.base.len() - 20).unwrap();
        let index = update.rebuild_index(&a, f.base_tip, body, digest).unwrap();
        assert_eq!(index.tip, id("commit", &c2));
    }

    #[test]
    fn a_delta_cycle_between_push_and_donor_travels_with_one_whole_end() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let base_name = f.base_tip.to_string();
        let base = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut in_base = |id| base.contains(id);
        // The donor stores "hello world" as a delta of "hello"; the push
        // sends "hello" as a delta of "hello world", which it omits.
        let (b2, b3) = (b"hello".as_slice(), b"hello world".as_slice());
        let t2 = tree(&[("b", id("blob", b2)), ("c", id("blob", b3))]);
        let c2 = commit(id("tree", &t2), Some(f.base_tip));
        let mut data = f.base.get(12..f.base.len() - 20).unwrap().to_vec();
        whole(&mut data, 1, &c2);
        whole(&mut data, 2, &t2);
        whole(&mut data, 3, b2);
        ref_delta(
            &mut data,
            id("blob", b2),
            &[5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd'],
        );
        let donor_pack = pack(7, &data);
        let donor_name = id("commit", &c2).to_string();
        let mut donor = tip(&donor_name)
            .reader(&a, &donor_pack, None, digest)
            .unwrap();
        let t3 = tree(&[("x", id("blob", b3)), ("y", id("blob", b2))]);
        let c3 = commit(id("tree", &t3), Some(f.base_tip));
        let mut sent = Vec::new();
        whole(&mut sent, 1, &c3);
        whole(&mut sent, 2, &t3);
        ref_delta(&mut sent, id("blob", b3), &[11, 5, 0x90, 5]);
        let name = id("commit", &c3).to_string();
        let packed = pack(3, &sent);
        let mut thin = tip(&name).thin(&a, &packed, &digest).unwrap();
        thin.resolve(&mut donor, &digest).unwrap();
        thin.absorb(&mut donor, &mut in_base, &digest).unwrap();
        let mut out = Vec::new();
        thin.finish(&mut in_base, &digest, &mut out).unwrap();
        assert_eq!(out.get(8..12), Some(&4u32.to_be_bytes()[..]));
        let pushed = tip(&name);
        let update = pushed.increment(&out, digest).unwrap();
        let body = f.base.get(..f.base.len() - 20).unwrap();
        let index = update.rebuild_index(&a, f.base_tip, body, digest).unwrap();
        assert_eq!(index.tip, id("commit", &c3));
    }

    #[test]
    fn an_unrelated_donor_leaves_the_push_incomplete() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let (base_name, name) = (f.base_tip.to_string(), f.tip.to_string());
        let base = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut other = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut in_base = |id| base.contains(id);
        let mut thin = tip(&name).thin(&a, &f.push, &digest).unwrap();
        thin.absorb(&mut other, &mut in_base, &digest).unwrap();
        assert_eq!(thin.lacks(&mut in_base, None).unwrap().0, 3);
        assert_eq!(
            thin.finish(&mut in_base, &digest, &mut Vec::new()),
            Err(Error::Delta)
        );
    }

    #[test]
    fn export_each_object_once_outside_the_skipped_closure() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let (base_name, donor_name) = (f.base_tip.to_string(), f.donor_tip.to_string());
        let base = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let mut donor = tip(&donor_name).reader(&a, &f.donor, None, digest).unwrap();
        let mut seen = IdSet::default();
        let mut out = Vec::new();
        let mut writer = Writer::new(&a, &mut out, MAX_PACK).unwrap();
        let mut skip = |id| base.contains(id);
        donor
            .export_closure(&mut skip, &mut seen, &mut writer)
            .unwrap();
        assert_eq!(writer.count(), 3);
        donor
            .export_closure(&mut skip, &mut seen, &mut writer)
            .unwrap();
        assert_eq!(writer.count(), 3);
        assert_eq!(seen.len(), 3);
        writer.finish(Format::Sha1, &digest).unwrap();
        // A finished pack without its trailer can grow again.
        let mut grown = out.get(..out.len() - 20).unwrap().to_vec();
        let mut writer = Writer::resume(&a, &mut grown, 0, MAX_PACK).unwrap();
        assert_eq!(writer.count(), 3);
        writer.object(Kind::Blob, b"more").unwrap();
        writer.finish(Format::Sha1, &digest).unwrap();
        assert_eq!(grown.get(8..12), Some(&4u32.to_be_bytes()[..]));
        let mut torn = out.get(..11).unwrap().to_vec();
        assert!(Writer::resume(&a, &mut torn, 0, MAX_PACK).is_err());
        // Together with the base the export is the donor's closure.
        let mut joined = f.base.get(..f.base.len() - 20).unwrap().to_vec();
        joined
            .get_mut(8..12)
            .unwrap()
            .copy_from_slice(&6u32.to_be_bytes());
        joined.extend_from_slice(out.get(12..out.len() - 20).unwrap());
        joined.extend([9; 20]);
        assert_eq!(
            tip(&donor_name)
                .verify_snapshot(&a, &joined, digest)
                .unwrap()
                .len(),
            6
        );
    }

    // A REF delta against "hello" whose result is `body`.
    fn ref_delta(out: &mut Vec<u8>, base: Id, instructions: &[u8]) {
        let n = u8::try_from(instructions.len()).unwrap();
        out.push(0x70 | n & 15 | if n >= 16 { 128 } else { 0 });
        if n >= 16 {
            out.push(n >> 4);
        }
        out.extend_from_slice(base.as_bytes());
        out.extend(stream(instructions));
    }

    // Two donors on one base: one holds "hello", the other "hello
    // world". The push sends the latter as a delta against the former.
    fn rival_donors() -> [(Vec<u8>, Id); 4] {
        let b1 = b"first".as_slice();
        let t1 = tree(&[("a", id("blob", b1))]);
        let c1 = commit(id("tree", &t1), None);
        let mut data = Vec::new();
        whole(&mut data, 1, &c1);
        whole(&mut data, 2, &t1);
        whole(&mut data, 3, b1);
        let base = pack(3, &data);
        let snapshot = |name: &str, blob: &[u8]| {
            let t = tree(&[("a", id("blob", b1)), (name, id("blob", blob))]);
            let c = commit(id("tree", &t), Some(id("commit", &c1)));
            let mut more = data.clone();
            whole(&mut more, 1, &c);
            whole(&mut more, 2, &t);
            whole(&mut more, 3, blob);
            (pack(6, &more), id("commit", &c))
        };
        let (holds_base, base_donor) = snapshot("y", b"hello");
        let (holds_result, result_donor) = snapshot("x", b"hello world");
        let t3 = tree(&[("x", id("blob", b"hello world"))]);
        let c3 = commit(id("tree", &t3), Some(id("commit", &c1)));
        let mut sent = Vec::new();
        whole(&mut sent, 1, &c3);
        whole(&mut sent, 2, &t3);
        ref_delta(
            &mut sent,
            id("blob", b"hello"),
            &[5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd'],
        );
        [
            (base, id("commit", &c1)),
            (holds_base, base_donor),
            (holds_result, result_donor),
            (pack(3, &sent), id("commit", &c3)),
        ]
    }

    #[test]
    fn a_delta_result_already_borrowed_is_dropped_in_either_donor_order() {
        let a = Alloc::UNLIMITED;
        let [(base, base_tip), (y, y_tip), (x, x_tip), (push, push_tip)] = rival_donors();
        let names = [base_tip, y_tip, x_tip, push_tip].map(|id| id.to_string());
        let body = base.get(..base.len() - 20).unwrap();
        for first_holds_result in [true, false] {
            let reader = tip(&names[0]).reader(&a, &base, None, digest).unwrap();
            let mut in_base = |id| reader.contains(id);
            let mut holds_y = tip(&names[1]).reader(&a, &y, None, digest).unwrap();
            let mut holds_x = tip(&names[2]).reader(&a, &x, None, digest).unwrap();
            let mut thin = tip(&names[3]).thin(&a, &push, &digest).unwrap();
            if first_holds_result {
                thin.absorb(&mut holds_x, &mut in_base, &digest).unwrap();
                thin.absorb(&mut holds_y, &mut in_base, &digest).unwrap();
            } else {
                thin.absorb(&mut holds_y, &mut in_base, &digest).unwrap();
                thin.absorb(&mut holds_x, &mut in_base, &digest).unwrap();
            }
            assert_eq!(thin.lacks(&mut in_base, Some(base_tip)).unwrap(), (0, true));
            let mut out = Vec::new();
            thin.finish(&mut in_base, &digest, &mut out).unwrap();
            assert_eq!(out.get(8..12), Some(&3u32.to_be_bytes()[..]));
            let pushed = tip(&names[3]);
            let update = pushed.increment(&out, digest).unwrap();
            let index = update.rebuild_index(&a, base_tip, body, digest).unwrap();
            assert_eq!(index.tip, push_tip);
        }
        // The push itself may still not carry one object twice.
        let mut twice = Vec::new();
        whole(&mut twice, 3, b"same");
        whole(&mut twice, 3, b"same");
        assert_eq!(
            tip(&names[3]).thin(&a, &pack(2, &twice), &digest).err(),
            Some(Error::Duplicate)
        );
    }

    #[test]
    fn deltas_against_base_objects_resolve_from_the_base() {
        let a = Alloc::UNLIMITED;
        let [_, (y, y_tip), _, (push, push_tip)] = rival_donors();
        let names = [y_tip.to_string(), push_tip.to_string()];
        // Here the snapshot holding "hello" is the base itself.
        let mut base = tip(&names[0]).reader(&a, &y, None, digest).unwrap();
        let mut thin = tip(&names[1]).thin(&a, &push, &digest).unwrap();
        let inside = tip(&names[0]).reader(&a, &y, None, digest).unwrap();
        let mut in_base = |id| inside.contains(id);
        assert_eq!(thin.lacks(&mut in_base, None).unwrap().0, 2);
        thin.resolve(&mut base, &digest).unwrap();
        assert_eq!(thin.lacks(&mut in_base, None).unwrap().0, 0);
        let frontier = thin.frontier(&mut in_base).unwrap();
        assert_eq!(frontier.len(), 1);
        let mut out = Vec::new();
        thin.finish(&mut in_base, &digest, &mut out).unwrap();
        assert_eq!(out.get(8..12), Some(&3u32.to_be_bytes()[..]));
        // Its base stays behind, so the delta's result travels whole and
        // the completion names nothing in the base.
        let mut input = out.get(12..out.len() - 20).unwrap();
        let mut whole = Vec::new();
        while !input.is_empty() {
            let offset = out.len() - 20 - input.len();
            let budget = &mut Budget::bounded().inflation;
            let (base, data) = entry(&a, Format::Sha1, &mut input, offset, budget).unwrap();
            if matches!(base, Base::Whole(Kind::Blob)) {
                whole.push(data);
            }
        }
        assert!(whole.iter().any(|w| w == b"hello world"), "{whole:?}");
        let base = id("blob", b"hello");
        assert!(!out.windows(20).any(|w| w == base.as_bytes()));
    }

    #[test]
    fn a_copy_of_a_base_object_stays_behind() {
        let a = Alloc::UNLIMITED;
        let [_, (y, y_tip), _, _] = rival_donors();
        let grow = [5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd'];
        let new_tree = tree(&[
            ("x", id("blob", b"hello world")),
            ("y", id("blob", b"hello")),
        ]);
        let new = commit(id("tree", &new_tree), Some(y_tip));
        let new_tip = id("commit", &new);
        let names = [y_tip.to_string(), new_tip.to_string()];
        // The base holds "hello", which the push sends again: whole, as
        // the base of a delta naming it by ID or by offset, or itself as
        // a delta of a new object.
        let sent = |form: u8| {
            let mut data = Vec::new();
            whole(&mut data, 1, &new);
            whole(&mut data, 2, &new_tree);
            let at = data.len();
            match form {
                0 | 1 => whole(&mut data, 3, b"hello"),
                2 => whole(&mut data, 3, b"hello world"),
                // Each a delta of the other: only the base ends the circle.
                _ => ref_delta(&mut data, id("blob", b"hello"), &grow),
            }
            match form {
                0 => ref_delta(&mut data, id("blob", b"hello"), &grow),
                1 => {
                    let distance = u8::try_from(data.len() - at).unwrap();
                    data.extend([0x60 | 11, distance]);
                    data.extend(stream(&grow));
                }
                _ => ref_delta(&mut data, id("blob", b"hello world"), &[11, 5, 0x90, 5]),
            }
            data
        };
        let body = y.get(..y.len() - 20).unwrap();
        for form in 0..4 {
            let push = pack(4, &sent(form));
            // A stored pack may not repeat an object, so the push alone
            // does not extend the base.
            let pushed = tip(&names[1]);
            let update = pushed.increment(&push, digest).unwrap();
            assert_eq!(
                update.rebuild_index(&a, y_tip, body, digest).err(),
                Some(Error::Duplicate)
            );
            let mut base = tip(&names[0]).reader(&a, &y, None, digest).unwrap();
            let mut thin = pushed.thin(&a, &push, &digest).unwrap();
            thin.resolve(&mut base, &digest).unwrap();
            let mut in_base = |id| base.contains(id);
            let mut out = Vec::new();
            thin.finish(&mut in_base, &digest, &mut out).unwrap();
            assert_eq!(out.get(8..12), Some(&3u32.to_be_bytes()[..]));
            let update = pushed.increment(&out, digest).unwrap();
            let index = update.rebuild_index(&a, y_tip, body, digest).unwrap();
            // The stored copy stays the one used.
            let mut stored = base.offset_of(id("blob", b"hello")).unwrap();
            assert_eq!(index.find(id("blob", b"hello")).unwrap().offset, stored);
            stored = index.find(id("blob", b"hello world")).unwrap().offset;
            assert!(stored >= body.len());
        }
        // A copy whose bytes differ is another object, reached by nothing
        // and never taken for the stored one.
        let mut wrong = Vec::new();
        whole(&mut wrong, 1, &new);
        whole(&mut wrong, 2, &new_tree);
        whole(&mut wrong, 3, b"hellO");
        ref_delta(&mut wrong, id("blob", b"hello"), &grow);
        let push = pack(4, &wrong);
        let mut base = tip(&names[0]).reader(&a, &y, None, digest).unwrap();
        let mut thin = tip(&names[1]).thin(&a, &push, &digest).unwrap();
        thin.resolve(&mut base, &digest).unwrap();
        let mut out = Vec::new();
        thin.finish(&mut |id| base.contains(id), &digest, &mut out)
            .unwrap();
        assert_eq!(out.get(8..12), Some(&3u32.to_be_bytes()[..]));
    }

    #[test]
    fn a_circle_of_new_deltas_is_refused() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let (x, y) = (b"other".as_slice(), b"other world".as_slice());
        let new_tree = tree(&[("x", id("blob", x)), ("y", id("blob", y))]);
        let new = commit(id("tree", &new_tree), Some(f.base_tip));
        let mut data = Vec::new();
        whole(&mut data, 1, &new);
        whole(&mut data, 2, &new_tree);
        let grow = [5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd'];
        ref_delta(&mut data, id("blob", x), &grow);
        ref_delta(&mut data, id("blob", y), &[11, 5, 0x90, 5]);
        let push = pack(4, &data);
        let names = [f.base_tip.to_string(), id("commit", &new).to_string()];
        let mut base = tip(&names[0]).reader(&a, &f.base, None, digest).unwrap();
        let pushed = tip(&names[1]);
        let update = pushed.increment(&push, digest).unwrap();
        let body = f.base.get(..f.base.len() - 20).unwrap();
        assert_eq!(
            update.rebuild_index(&a, f.base_tip, body, digest).err(),
            Some(Error::Delta)
        );
        let mut thin = pushed.thin(&a, &push, &digest).unwrap();
        thin.resolve(&mut base, &digest).unwrap();
        assert_eq!(
            thin.finish(&mut |id| base.contains(id), &digest, &mut Vec::new()),
            Err(Error::Delta)
        );
    }

    #[test]
    fn a_push_sends_an_object_once_whatever_was_borrowed_before() {
        let a = Alloc::UNLIMITED;
        let [_, (y, y_tip), (x, x_tip), (_, push_tip)] = rival_donors();
        let names = [y_tip, x_tip, push_tip].map(|id| id.to_string());
        // "hello world" twice, each a delta of "hello", and a delta of it
        // that has the first snapshot supply its own copy.
        let grow = [5, 11, 0x90, 5, 6, b' ', b'w', b'o', b'r', b'l', b'd'];
        let mut data = Vec::new();
        ref_delta(&mut data, id("blob", b"hello"), &grow);
        ref_delta(&mut data, id("blob", b"hello"), &grow);
        ref_delta(&mut data, id("blob", b"hello world"), &[11, 4, 0x90, 4]);
        let push = pack(3, &data);
        let mut holds_y = tip(&names[0]).reader(&a, &y, None, digest).unwrap();
        let mut holds_x = tip(&names[1]).reader(&a, &x, None, digest).unwrap();
        for borrow_first in [false, true] {
            let mut thin = tip(&names[2]).thin(&a, &push, &digest).unwrap();
            if borrow_first {
                thin.resolve(&mut holds_x, &digest).unwrap();
            }
            assert_eq!(
                thin.resolve(&mut holds_y, &digest),
                Err(Error::Duplicate),
                "{borrow_first}"
            );
        }
    }

    #[test]
    fn the_frontier_stops_at_base_commits_the_push_sent_too() {
        let a = Alloc::UNLIMITED;
        let f = fixture();
        let base_name = f.base_tip.to_string();
        let inside = tip(&base_name).reader(&a, &f.base, None, digest).unwrap();
        let t1 = tree(&[("a", id("blob", b"first"))]);
        let c1 = commit(id("tree", &t1), None);
        let c2 = commit(id("tree", &t1), Some(f.base_tip));
        let name = id("commit", &c2).to_string();
        // A client that knew no advertised tip sends the base history too.
        for whole_history in [false, true] {
            let mut sent = Vec::new();
            whole(&mut sent, 1, &c2);
            whole(&mut sent, 2, &t1);
            whole(&mut sent, 3, b"first");
            if whole_history {
                whole(&mut sent, 1, &c1);
            }
            let count = if whole_history { 4 } else { 3 };
            let packed = pack(count, &sent);
            let mut thin = tip(&name).thin(&a, &packed, &digest).unwrap();
            let frontier = thin.frontier(&mut |id| inside.contains(id)).unwrap();
            assert_eq!(frontier, [f.base_tip]);
        }
    }

    #[test]
    fn one_pass_borrows_a_chain_alternating_sent_and_donor_commits() {
        let a = Alloc::UNLIMITED;
        let b1 = b"first".as_slice();
        let t1 = tree(&[("a", id("blob", b1))]);
        let n = 40;
        let mut commits = vec![commit(id("tree", &t1), None)];
        for _ in 1..=n {
            let parent = id("commit", commits.last().unwrap());
            commits.push(commit(id("tree", &t1), Some(parent)));
        }
        let ids: Vec<Id> = commits.iter().map(|c| id("commit", c)).collect();
        let mut data = Vec::new();
        whole(&mut data, 1, commits.first().unwrap());
        whole(&mut data, 2, &t1);
        whole(&mut data, 3, b1);
        let base = pack(3, &data);
        // The donor holds every commit below the tip; the push sends
        // only the even ones, so sent and donor-only commits alternate.
        for c in commits.get(1..n).unwrap() {
            whole(&mut data, 1, c);
        }
        let donor = pack(u32::try_from(n + 2).unwrap(), &data);
        let mut sent = Vec::new();
        for c in commits.iter().skip(2).step_by(2) {
            whole(&mut sent, 1, c);
        }
        let names = [
            ids.first().unwrap().to_string(),
            ids.get(n - 1).unwrap().to_string(),
            ids.get(n).unwrap().to_string(),
        ];
        let inside = tip(&names[0]).reader(&a, &base, None, digest).unwrap();
        let mut in_base = |id| inside.contains(id);
        let mut donor = tip(&names[1]).reader(&a, &donor, None, digest).unwrap();
        let count = u32::try_from(n / 2).unwrap();
        let packed = pack(count, &sent);
        let mut thin = tip(&names[2]).thin(&a, &packed, &digest).unwrap();
        thin.absorb(&mut donor, &mut in_base, &digest).unwrap();
        assert_eq!(thin.lacks(&mut in_base, None).unwrap().0, 0);
        // Two walks and one pass of work, not a walk per borrowed commit.
        assert!(graph::MAX_LINKS - thin.links < 6 * n);
    }

    #[test]
    fn a_tiny_delta_cannot_pin_more_than_one_pack() {
        let a = Alloc::UNLIMITED;
        let [_, (y, y_tip), ..] = rival_donors();
        let names = [y_tip.to_string()];
        let mut donor = tip(&names[0]).reader(&a, &y, None, digest).unwrap();
        // Claims a result one byte longer than MAX_PACK.
        let mut sent = Vec::new();
        ref_delta(
            &mut sent,
            id("blob", b"hello"),
            &[5, 0x81, 0x80, 0x80, 0x80, 1],
        );
        let name = id("commit", b"none").to_string();
        let packed = pack(1, &sent);
        let mut thin = tip(&name).thin(&a, &packed, &digest).unwrap();
        assert_eq!(
            thin.resolve(&mut donor, &digest),
            Err(Error::Exceeds(Bound::Object))
        );
    }
}
