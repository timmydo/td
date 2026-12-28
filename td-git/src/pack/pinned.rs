//! Verify authenticated entries by offset with bounded read-ahead.
use super::*;

type Fetch<'a> = dyn Fn(usize, &mut [u8]) -> Result<(), Error> + Sync + 'a;

/// The caller authenticates the pinned pack files before the walk and
/// keeps them immutable through the last positional read.
#[derive(Clone, Copy)]
pub(super) struct Pinned<'a> {
    read: &'a Fetch<'a>,
    end: usize,
}

impl Pinned<'_> {
    pub(super) fn entry(
        self,
        admission: &impl Reservations,
        format: Format,
        at: usize,
        remaining: &mut Inflation,
    ) -> Result<(Base, Vec<u8>, usize), Error> {
        // At most five size bytes, a reference ID or offset and zlib's two.
        let mut head = [0; 40];
        let left = self.end.checked_sub(at).ok_or(Error::Framing)?;
        let n = head.len().min(left);
        let buf = head.get_mut(..n).ok_or(Error::Framing)?;
        (self.read)(at, buf)?;
        let mut input = &*buf;
        let (base, len) = entry_head(format, &mut input, at)?;
        zlib_header(&mut input, len, remaining)?;
        let start = at + (n - input.len());
        let mut pos = start;
        let end = self
            .end
            .min(start.saturating_add(td_inflate::MAX_GZIP_INPUT_BYTES as usize));
        let mut failed = None;
        let read = |dst: &mut [u8]| {
            let n = dst.len().min(end - pos);
            let dst = dst
                .get_mut(..n)
                .ok_or(td_inflate::RawError::Message("entry buffer"))?;
            if n != 0 {
                (self.read)(pos, dst).map_err(|e| {
                    failed = Some(e);
                    td_inflate::RawError::Message("pack read failed")
                })?;
                pos += n;
            }
            Ok(n)
        };
        let (data, used, blocks) = td_inflate::decompress_raw_prefix_from(
            admission,
            read,
            &mut [0; 4096],
            len,
            remaining.blocks,
        )
        .map_err(|e| failed.unwrap_or_else(|| inflate_error(e)))?;
        let at = start.checked_add(used).ok_or(Error::Framing)?;
        let mut trailer = [0; 4];
        if at + trailer.len() > self.end {
            return Err(Error::Framing);
        }
        (self.read)(at, &mut trailer)?;
        let data = checked_body(admission, data, len, blocks, remaining, trailer)?;
        Ok((base, data, at + trailer.len()))
    }

    pub(super) fn scan(
        self,
        admission: &impl Reservations,
        format: Format,
        count: usize,
        remaining: &mut Inflation,
    ) -> Result<Vec<Entry>, Error> {
        let mut entries = with_capacity_in(admission, count)?;
        let mut at = 12;
        for _ in 0..count {
            let (base, data, next) = self.entry(admission, format, at, remaining)?;
            if matches!(base, Base::Offset(offset) if offset < 12) {
                return Err(Error::Delta);
            }
            push_in(
                admission,
                &mut entries,
                Entry::new(at, base, data, 0, false),
            )?;
            at = next;
        }
        if at != self.end {
            return Err(Error::Framing);
        }
        Ok(entries)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Input<'a> {
    Bytes(Section<'a>),
    Files(Pinned<'a>, usize),
}

impl<'a> From<Section<'a>> for Input<'a> {
    fn from(section: Section<'a>) -> Self {
        Self::Bytes(section)
    }
}

impl Tip<'_> {
    /// Check the exact closure in previously authenticated, immutable
    /// files. The reader supplies the entries at absolute pack offsets.
    /// The caller checks the header, size and trailer against storage.
    pub fn snapshot_index_from(
        self,
        admission: &impl Reservations,
        header: (&[u8; 12], usize),
        read: &Fetch<'_>,
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        self.build_from(admission, tip, header, read, &hash)
    }

    fn build_from(
        self,
        admission: &impl Reservations,
        tip: Id,
        (prefix, size): (&[u8; 12], usize),
        read: &Fetch<'_>,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        let count = self.entry_count(prefix, size, Most::of(self.allowance))?;
        let pinned = Pinned {
            read,
            end: size - self.format.width(),
        };
        let budget = Budget::of(self.allowance);
        let mut graph = graph::Graph::new(0, budget.links);
        let (resolver, entries) = Resolver::prepare(
            admission,
            self.format,
            Input::Files(pinned, count),
            hash,
            Some(&mut graph),
            None,
            budget,
        )?;
        let objects = resolver.finish(&entries, None, false)?;
        drop(entries);
        let limits = Limits {
            links: graph.link_count(),
        };
        graph.check(admission, tip, None)?;
        Self::collect_index(admission, tip, limits, objects)
    }
}

impl Increment<'_> {
    /// Rebuild the authenticated base from disk, then charge only the
    /// incoming pack and the bases it reads against the push's budget.
    pub fn rebuild_index_from(
        &self,
        admission: &impl Reservations,
        old: Id,
        header: (&[u8; 12], usize),
        read: &Fetch<'_>,
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        if old.as_bytes().len() != self.tip.format.width() {
            return Err(Error::Tip);
        }
        if header.1 > self.base_limit() {
            return Err(Error::Exceeds(Bound::Snapshot));
        }
        let mut index = self.tip.build_from(admission, old, header, read, &hash)?;
        self.tip.verify_append(
            admission,
            &mut index,
            Prior {
                end: header.1 - self.tip.format.width(),
                read,
            },
            self.extra,
            &hash,
        )?;
        Ok(index)
    }
}
