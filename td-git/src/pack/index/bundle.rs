//! An incremental bundle for a worker that already has the target.
use super::export::{Export, Landing};
use super::*;
use crate::object::Committer;
use td_inflate::deflate::{compress_into, DeflateError, SCRATCH_WORDS};

/// Format the candidate ref and its sole prerequisite for either pack encoding.
pub fn candidate_header(
    buf: &mut [u8],
    format: Format,
    target: Id,
    tip: Id,
) -> Result<&str, Error> {
    if target.as_bytes().len() != format.width() || tip.as_bytes().len() != format.width() {
        return Err(Error::Tip);
    }
    format_into(
        buf,
        format_args!(
            "# v3 git bundle\n@object-format={}\n-{target} target\n{tip} refs/heads/candidate\n\n",
            format.name()
        ),
    )
    .map_err(|_| Error::Limit)
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id + Copy> Reader<'_, A, H> {
    /// Materialize exactly the reviewed prefix. No later commits or
    /// unreachable objects from either input may travel with it.
    pub fn landing_bundle(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        who: Committer<'_>,
        expected: Id,
        output: &mut Vec<u8>,
    ) -> Result<(), ReplayError> {
        let start = output.len();
        let result = self.export(target, through, who, expected, output);
        if result.is_err() {
            output.truncate(start);
        }
        result
    }

    fn export(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        who: Committer<'_>,
        expected: Id,
        output: &mut Vec<u8>,
    ) -> Result<(), ReplayError> {
        let mut replay = self.replay(target, through, true)?;
        let trees = core::mem::take(&mut replay.trees);
        let mut roots = with_capacity_in(self.admission, replay.steps.len())?;
        for &(_, tree) in &replay.steps {
            push_in(self.admission, &mut roots, tree)?;
        }
        let mut commits = Vec::new();
        self.rewrite(replay, target.tip, who, &mut commits)?;
        if commits.last().map(|v| v.id) != Some(expected) {
            return Err(ReplayError::CandidateMismatch);
        }
        let (admission, format, hash) = (self.admission, self.format, self.hash);
        let writer = Writer::bundle(admission, format, target.tip, expected, output)?;
        let mut export = Export::new(admission, writer);
        let mut parent = target.root;
        let mut objects = Landing {
            topic: self,
            target,
            trees: &trees,
        };
        for (revision, tree) in commits.into_iter().zip(roots) {
            export.commit(&mut objects, revision.id, revision.body)?;
            export.root(&mut objects, tree, Some(parent))?;
            parent = tree;
        }
        Ok(export.finish(format, &hash)?)
    }
}

fn tag(kind: Kind) -> Result<u8, Error> {
    match kind {
        Kind::Commit => Ok(1),
        Kind::Tree => Ok(2),
        Kind::Blob => Ok(3),
        Kind::Tag => Err(Error::WrongKind),
    }
}

/// The level entries are compressed at: zlib's and Git's default.
const LEVEL: u8 = 6;
/// A zlib header naming a 32 KiB window and the default level.
const ZLIB: [u8; 2] = [0x78, 0x9c];

/// A pack written into caller storage: whole objects and delta programs
/// compressed with td-inflate's encoder, or entries copied from a
/// verified pack.
pub struct Writer<'a, A> {
    sink: Option<&'a mut EntrySink<'a>>,
    admission: &'a A,
    bytes: &'a mut Vec<u8>,
    start: usize,
    limit: usize,
    entries: u32,
    over: Bound,
    count: u32,
    // The encoder's tables, admitted with the first entry it writes.
    scratch: Vec<u32>,
}

type EntrySink<'a> = dyn FnMut(&[u8]) -> Result<(), Error> + 'a;

impl<'a, A: Reservations> Writer<'a, A> {
    pub(super) fn stream(
        admission: &'a A,
        bytes: &'a mut Vec<u8>,
        limit: usize,
        sink: &'a mut EntrySink<'a>,
    ) -> Self {
        Self {
            admission,
            bytes,
            limit,
            start: 0,
            entries: u32::MAX,
            over: Bound::Snapshot,
            count: 0,
            scratch: Vec::new(),
            sink: Some(sink),
        }
    }

    pub(super) fn flush_entries(&mut self) -> Result<(), Error> {
        if let Some(sink) = self.sink.as_mut() {
            sink(self.bytes)?;
            self.limit = self
                .limit
                .checked_sub(self.bytes.len())
                .ok_or(Error::Exceeds(self.over))?;
            self.bytes.clear();
        }
        Ok(())
    }

    fn bundle(
        admission: &'a A,
        format: Format,
        target: Id,
        tip: Id,
        bytes: &'a mut Vec<u8>,
    ) -> Result<Self, Error> {
        let mut buf = [0; 256];
        let header = candidate_header(&mut buf, format, target, tip)?;
        extend_from_slice_in(admission, bytes, header.as_bytes())?;
        Self::new(admission, bytes, MAX_PACK)
    }

    /// Start a pack of at most `limit` bytes after the end of `bytes`.
    pub fn new(admission: &'a A, bytes: &'a mut Vec<u8>, limit: usize) -> Result<Self, Error> {
        let start = bytes.len();
        extend_from_slice_in(admission, bytes, b"PACK\0\0\0\x02\0\0\0\0")?;
        Self::resume(admission, bytes, start, limit)
    }

    /// Continue the trailerless pack at `start` in `bytes`. The caller
    /// vouches for its entries: offsets stay local and REF bases are
    /// present in the pack or with its reader.
    pub fn resume(
        admission: &'a A,
        bytes: &'a mut Vec<u8>,
        start: usize,
        limit: usize,
    ) -> Result<Self, Error> {
        Self::within(
            admission,
            bytes,
            start,
            limit,
            MAX_ENTRIES as u32,
            Bound::Pack,
        )
    }

    /// Continue the trailerless pack that `bytes` is, which is to hold a
    /// whole snapshot: at most `limit` bytes, which bound its entries.
    pub fn snapshot(admission: &'a A, bytes: &'a mut Vec<u8>, limit: usize) -> Result<Self, Error> {
        Self::within(admission, bytes, 0, limit, u32::MAX, Bound::Snapshot)
    }

    fn within(
        admission: &'a A,
        bytes: &'a mut Vec<u8>,
        start: usize,
        limit: usize,
        entries: u32,
        over: Bound,
    ) -> Result<Self, Error> {
        let header = bytes
            .get(start..)
            .and_then(|b| b.first_chunk::<12>())
            .ok_or(Error::Framing)?;
        let (magic, count) = header.split_at(8);
        let count = u32::from_be_bytes(count.try_into().map_err(|_| Error::Framing)?);
        if magic != b"PACK\0\0\0\x02" {
            return Err(Error::Framing);
        }
        let limit = start.checked_add(limit).ok_or(Error::Exceeds(over))?;
        if count > entries {
            return Err(Error::Exceeds(Bound::Entries));
        }
        if bytes.len() > limit {
            return Err(Error::Exceeds(over));
        }
        Ok(Self {
            sink: None,
            admission,
            bytes,
            start,
            limit,
            entries,
            over,
            count,
            scratch: Vec::new(),
        })
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    fn emit(&mut self, part: &[u8]) -> Result<(), Error> {
        let limit = self.limit;
        let size = self
            .bytes
            .len()
            .checked_add(part.len())
            .ok_or(Error::Exceeds(self.over))?;
        if size > limit {
            return Err(Error::Exceeds(self.over));
        }
        if size >= 65536 && self.sink.is_some() {
            self.flush_entries()?;
            let sink = self.sink.as_mut().ok_or(Error::Index)?;
            sink(part)?;
            self.limit -= part.len();
            return Ok(());
        }
        if size > self.bytes.capacity() {
            let capacity = (self.bytes.capacity() * 2).max(size).min(limit);
            let additional = capacity - self.bytes.len();
            td_alloc::reserve_vec_exact(self.admission, self.bytes, additional)?;
        }
        Ok(extend_from_slice_in(self.admission, self.bytes, part)?)
    }

    // An entry's type and length: whole object kinds 1 to 3, or 7 for
    // a REF delta, whose base the caller writes next.
    fn entry_header(&mut self, tag: u8, len: usize) -> Result<(), Error> {
        if len > MAX_OBJECT {
            return Err(Error::Exceeds(Bound::Object));
        }
        if self.count >= self.entries {
            return Err(Error::Exceeds(Bound::Entries));
        }
        let mut value = (tag << 4) | (len as u8 & 15);
        let mut rest = len >> 4;
        while rest != 0 {
            self.emit(&[value | 128])?;
            value = (rest as u8) & 127;
            rest >>= 7;
        }
        self.emit(&[value])
    }

    fn header(&mut self, kind: Kind, len: usize) -> Result<(), Error> {
        self.entry_header(tag(kind)?, len)?;
        self.emit(&ZLIB)
    }

    /// Copy a whole object's zlib stream as a pack carried it, behind a
    /// fresh header. The caller has verified the stream inflates to
    /// `len` bytes of the object.
    pub fn copy_whole(&mut self, kind: Kind, len: usize, stream: &[u8]) -> Result<(), Error> {
        self.entry_header(tag(kind)?, len)?;
        self.emit(stream)?;
        self.count += 1;
        Ok(())
    }

    /// Copy a delta's zlib stream as a pack carried it, as a REF delta
    /// naming its base. The caller has verified the stream inflates to
    /// `len` bytes of instructions that apply to that base.
    pub fn copy_delta(&mut self, base: Id, len: usize, stream: &[u8]) -> Result<(), Error> {
        self.entry_header(7, len)?;
        self.emit(base.as_bytes())?;
        self.emit(stream)?;
        self.count += 1;
        Ok(())
    }

    pub fn object(&mut self, kind: Kind, body: &[u8]) -> Result<(), Error> {
        self.header(kind, body.len())?;
        self.deflate(body)
    }

    /// A REF delta naming `base`, its program compressed.
    pub(crate) fn delta(&mut self, base: Id, program: &[u8]) -> Result<(), Error> {
        self.entry_header(7, program.len())?;
        self.emit(base.as_bytes())?;
        self.emit(&ZLIB)?;
        self.deflate(program)
    }

    // The DEFLATE stream of `body` and its Adler-32 after the zlib
    // header, closing the entry. The pack limit holds for every run of
    // output as the encoder makes it.
    fn deflate(&mut self, body: &[u8]) -> Result<(), Error> {
        if self.scratch.len() < SCRATCH_WORDS {
            self.scratch = td_alloc::filled_vec(self.admission, SCRATCH_WORDS, 0)?;
        }
        let mut scratch = core::mem::take(&mut self.scratch);
        let written = compress_into(&mut scratch, LEVEL, body, &mut |part: &[u8]| {
            self.emit(part)
        });
        self.scratch = scratch;
        match written {
            Ok(()) => {}
            Err(DeflateError::Sink(e)) => return Err(e),
            Err(DeflateError::Scratch) => return Err(Error::Index),
        }
        self.emit(&crc32::adler32(body).to_be_bytes())?;
        self.count += 1;
        Ok(())
    }

    pub fn finish(
        mut self,
        format: Format,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        self.bytes
            .get_mut(self.start + 8..self.start + 12)
            .ok_or(Error::Index)?
            .copy_from_slice(&self.count.to_be_bytes());
        let trailer = hash(format, self.bytes.get(self.start..).ok_or(Error::Index)?);
        self.emit(trailer.as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn candidate_header_checks_storage_and_both_id_widths() {
        let mut buf = [0; 256];
        let tip = Id::Sha256([1; 32]);
        let target = Id::Sha256([2; 32]);
        let expected=format!("# v3 git bundle\n@object-format=sha256\n-{target} target\n{tip} refs/heads/candidate\n\n");
        assert_eq!(
            candidate_header(&mut buf, Format::Sha256, target, tip).unwrap(),
            expected
        );
        assert_eq!(
            candidate_header(&mut [], Format::Sha256, target, tip),
            Err(Error::Limit)
        );
        for (a, b) in [(target, id(1)), (id(2), tip)] {
            assert_eq!(
                candidate_header(&mut buf, Format::Sha256, a, b),
                Err(Error::Tip)
            );
        }
    }

    fn id(n: u8) -> Id {
        Id::Sha1([n; 20])
    }

    fn digest(format: Format, data: &[u8]) -> Id {
        if format == Format::Sha256 {
            return Id::Sha256([7; 32]);
        }
        if data.starts_with(b"PACK") {
            return id(9);
        }
        let n = *data.last().unwrap();
        if data.starts_with(b"tree ") {
            id(n - 1)
        } else {
            id(n)
        }
    }

    fn export(depth: u8, expected: Id, limit: &Alloc) -> Result<(), ReplayError> {
        use crate::pack::tests::{pack, whole, TIP};
        let a = Alloc::UNLIMITED;
        let who = Committer::parse(b"U <u> 1 +0000").unwrap();
        let mut data = Vec::new();
        let commit = |tree: u8, parent: &str, n: u8| {
            let mut body = format!(
                "tree {}\n{parent}author U <u> 1 +0000\ncommitter U <u> 1 +0000\n\n",
                id(tree)
            )
            .into_bytes();
            body.push(n);
            body
        };
        whole(&mut data, 1, &commit(4, "", 2));
        let mut shared = b"100644 old\0".to_vec();
        shared.extend([5; 20]);
        whole(&mut data, 2, &shared);
        whole(&mut data, 3, &[5]);
        let right = pack(3, &data);
        whole(
            &mut data,
            1,
            &commit(100 - depth, &format!("parent {}\n", id(2)), 1),
        );
        whole(&mut data, 3, &[100]);
        for i in 0..depth {
            let mut tree = Vec::new();
            if i == 0 {
                tree.extend_from_slice(b"160000 gitlink\0");
                tree.extend([111; 20]);
                tree.extend_from_slice(&shared);
                tree.extend_from_slice(b"100644 z\0");
            } else {
                tree.extend_from_slice(b"40000 z\0");
            }
            tree.extend([100 - i; 20]);
            whole(&mut data, 2, &tree);
        }
        let left = pack(5 + u32::from(depth), &data);
        let name = id(2).to_string();
        let mut topic = TIP.reader(&a, &left, None, digest).unwrap();
        let mut target = Tip { id: &name, ..TIP }
            .reader(&a, &right, None, digest)
            .unwrap();
        topic.admission = limit;
        target.admission = limit;
        let mut bytes = vec![42];
        let result = topic.landing_bundle(&mut target, id(1), who, expected, &mut bytes);
        if result.is_err() {
            assert_eq!(bytes, [42]);
        } else {
            assert_eq!(bytes.first(), Some(&42));
            let pos = bytes.windows(4).position(|s| s == b"PACK").unwrap();
            let count =
                u32::from_be_bytes(bytes.get(pos + 8..pos + 12).unwrap().try_into().unwrap());
            assert_eq!(count, u32::from(depth) + 2);
        }
        result
    }

    #[test]
    fn bundle_omits_shared_blobs_and_gitlinks_and_rolls_back() {
        let a = Alloc::UNLIMITED;
        export(64, id(1), &a).unwrap();
        assert!(matches!(
            export(65, id(1), &a),
            Err(ReplayError::Invalid(Error::Limit))
        ));
        assert!(matches!(
            export(2, id(2), &a),
            Err(ReplayError::CandidateMismatch)
        ));
        let first = (0..256).find(|&n| match export(2, id(1), &Alloc::new(n)) {
            Err(ReplayError::Invalid(Error::Allocation)) => false,
            result => {
                result.unwrap();
                true
            }
        });
        assert!(first.is_some_and(|n| n > 8));
    }

    #[test]
    fn compressed_objects_round_trip_header_and_block_boundaries() {
        let a = Alloc::UNLIMITED;
        let tip = Id::Sha1([1; 20]);
        let mut x = 0x1234_5678u32;
        let mut noise = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        };
        let sizes = [0, 1, 15, 16, 2047, 2048, 65534, 65535, 65536, 131070];
        for (n, flat) in sizes.into_iter().flat_map(|n| [(n, true), (n, false)]) {
            let mut bytes = Vec::new();
            let mut b = Writer::bundle(&a, Format::Sha1, tip, tip, &mut bytes).unwrap();
            // Runs compress; noise falls back to stored blocks.
            let body: Vec<u8> = (0..n).map(|_| if flat { 7 } else { noise() }).collect();
            let offset = b.bytes.len();
            b.object(Kind::Blob, &body).unwrap();
            let mut input = b.bytes.get(offset..).unwrap();
            let header = byte(&mut input).unwrap();
            assert_eq!((header >> 4) & 7, 3);
            let len = size(&mut input, header, 4).unwrap();
            assert_eq!(len, n);
            assert_eq!(
                inflate(&a, &mut input, len, &mut Budget::bounded().inflation).unwrap(),
                body
            );
            assert!(input.is_empty());
        }
    }

    #[test]
    fn include_the_pack_trailer_in_the_limit() {
        let a = Alloc::UNLIMITED;
        for room in [19, 20] {
            let mut bytes = vec![42];
            let mut b = Writer::bundle(&a, Format::Sha1, id(2), id(1), &mut bytes).unwrap();
            assert_eq!(b.limit, b.start + MAX_PACK);
            b.limit = b.bytes.len() + room;
            assert_eq!(
                b.finish(Format::Sha1, &digest),
                if room == 20 {
                    Ok(())
                } else {
                    Err(Error::Exceeds(Bound::Pack))
                }
            );
        }
    }

    #[test]
    fn the_pack_limit_stops_an_entry_midstream_and_keeps_the_scratch() {
        let a = Alloc::UNLIMITED;
        let mut x = 0x9e37_79b9u32;
        let body: Vec<u8> = (0..100_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let mut bytes = Vec::new();
        let mut b = Writer::bundle(&a, Format::Sha1, id(2), id(1), &mut bytes).unwrap();
        b.limit = b.bytes.len() + 50_000;
        let limit = b.limit;
        assert_eq!(
            b.object(Kind::Blob, &body),
            Err(Error::Exceeds(Bound::Pack))
        );
        assert!(b.bytes.len() <= limit);
        assert_eq!(b.scratch.len(), SCRATCH_WORDS);
        assert_eq!(b.count, 0);
    }

    #[test]
    fn refuse_excess_objects_and_growth() {
        let a = Alloc::UNLIMITED;
        let tip = Id::Sha1([1; 20]);
        let mut bytes = Vec::new();
        let mut b = Writer::bundle(&a, Format::Sha1, tip, tip, &mut bytes).unwrap();
        assert_eq!(
            b.header(Kind::Blob, MAX_OBJECT + 1),
            Err(Error::Exceeds(Bound::Object))
        );
        b.header(Kind::Blob, MAX_OBJECT).unwrap();
        b.count = MAX_ENTRIES as u32;
        assert_eq!(
            b.object(Kind::Tree, &[]),
            Err(Error::Exceeds(Bound::Entries))
        );
        let none = Alloc::new(0);
        let mut empty = Vec::new();
        assert!(matches!(
            Writer::bundle(&none, Format::Sha1, tip, tip, &mut empty),
            Err(Error::Allocation)
        ));
    }
}
