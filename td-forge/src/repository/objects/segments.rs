//! A checkpoint reuses the seed pack. Carry the newest run of equally
//! sized groups as in binary addition, preserving physical entry order.
use super::*;

// The bits of the manifest's count of groups. Each set bit names one thin
// segment. A repack starts the count again.
const LEVELS: usize = u16::BITS as usize;
const MAGIC: &[u8; 6] = b"tdcp\0\x01";
const LIMIT: usize = 8 + (LEVELS + 1) * 32;

pub(super) struct Root {
    rounds: u16,
    files: [[u8; 32]; LEVELS + 1],
}

impl Root {
    pub(super) fn single(digest: [u8; 32]) -> Self {
        Self {
            rounds: 0,
            files: [digest; LEVELS + 1],
        }
    }

    pub(super) fn packs(&self) -> &[[u8; 32]] {
        self.files
            .get(..1 + self.rounds.count_ones() as usize)
            .unwrap_or_default()
    }

    pub(super) fn keep(&self) -> usize {
        self.packs().len() - self.rounds.trailing_ones() as usize
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut input = bytes.strip_prefix(MAGIC).ok_or_else(invalid)?;
        let mut word = [0; 2];
        input.read_exact(&mut word)?;
        let rounds = u16::from_be_bytes(word);
        if rounds == 0 {
            return Err(invalid());
        }
        let mut root = Self {
            rounds,
            files: [[0; 32]; LEVELS + 1],
        };
        for digest in root.files.iter_mut().take(1 + rounds.count_ones() as usize) {
            input.read_exact(digest)?;
        }
        crate::require_eof(input)?;
        Ok(root)
    }

    fn advance<'a>(&self, digest: &[u8; 32], buf: &'a mut [u8; LIMIT]) -> io::Result<&'a [u8]> {
        let rounds = self.rounds.checked_add(1).ok_or_else(invalid)?;
        let mut out = &mut buf[..];
        out.write_all(MAGIC)?;
        out.write_all(&rounds.to_be_bytes())?;
        for old in self.packs().iter().take(self.keep()) {
            out.write_all(old)?;
        }
        out.write_all(digest)?;
        let used = LIMIT - out.len();
        buf.get(..used).ok_or_else(invalid)
    }
}

impl Objects {
    pub(super) fn root_layout(
        &self,
        digest: &[u8; 32],
        file: &File,
        raw: u64,
    ) -> Result<Root, Failure> {
        let mut prefix = [0; 4];
        file.read_exact_at(&mut prefix, 0)?;
        if &prefix == b"PACK" {
            return Ok(Root::single(*digest));
        }
        let mut buf = [0; LIMIT];
        let bytes = buf.get_mut(..raw as usize).ok_or_else(invalid)?;
        file.read_exact_at(bytes, 0)?;
        if Sha256::digest(bytes) != *digest {
            return Err(pack::Error::Checksum.into());
        }
        Ok(Root::decode(bytes)?)
    }

    pub(super) fn checkpoint(
        &self,
        admission: &impl Reservations,
        base: &Head,
        snapshot: &mut Snapshot,
        tip: td_git::Tip<'_>,
        incoming: &[u8],
    ) -> Result<((Id, Pack), [u8; 32]), Failure> {
        let root = &snapshot.root;
        let keep = root.keep();
        let width = snapshot.width;
        let files = snapshot.bodies.0.iter().rev().skip(keep);
        let digests = root.packs().iter().skip(keep).chain(&base.parts);
        if files.len() != root.packs().len() - keep + MAX_INCREMENTS
            || base.parts.len() != MAX_INCREMENTS
        {
            return Err(invalid().into());
        }
        let mut count = checkpoint::count(incoming)?;
        let mut size = incoming.len();
        for file in files {
            size = size
                .checked_add(file.limit() as usize)
                .filter(|&n| n <= pack::MAX_SNAPSHOT)
                .ok_or_else(invalid)?;
            count = count
                .checked_add(checkpoint::entries(file.get_ref())?)
                .ok_or_else(invalid)?;
        }
        let mut bytes = td_alloc::filled_vec(admission, size, 0).map_err(pack::Error::from)?;
        let mut out = bytes.as_mut_slice();
        out.write_all(b"PACK\0\0\0\x02")?;
        out.write_all(&count.to_be_bytes())?;
        for (file, digest) in snapshot.bodies.0.iter_mut().rev().skip(keep).zip(digests) {
            let n = file.limit() as usize;
            file.get_mut().rewind()?;
            Self::verify(file.get_mut(), digest, n, Some(width), &mut out)?;
        }
        let end = incoming.len().checked_sub(width).ok_or_else(invalid)?;
        out.write_all(incoming.get(12..end).ok_or_else(invalid)?)?;
        if out.len() != width {
            return Err(invalid().into());
        }
        let (body, trailer) = bytes
            .split_at_mut_checked(size - width)
            .ok_or_else(invalid)?;
        trailer.copy_from_slice(hash(tip.format(), body).as_bytes());
        let (_, segment) = self.store_verified(tip, &bytes)?;
        let binding = bind_pack(&snapshot.retained, &segment, &bytes, width)?;
        let mut buf = [0; LIMIT];
        let manifest = root.advance(&segment.digest, &mut buf)?;
        let mut stored = self.store_verified(tip, manifest)?;
        stored.1.segment = Some((segment.digest, segment.size));
        let _ = self.save_cuts(base, snapshot, &stored);
        Ok((stored, binding))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    use td_fs::TempDir;

    #[test]
    fn manifest_has_one_digest_per_set_bit_and_no_trailing_bytes() {
        let mut root = Root::single([0; 32]);
        let mut buf = [0; LIMIT];
        for round in 1..=u16::MAX {
            let next = Sha256::digest(&round.to_be_bytes());
            let bytes = root.advance(&next, &mut buf).unwrap();
            let layout = Root::decode(bytes).unwrap();
            assert_eq!(layout.rounds, round);
            let (last, old) = layout.packs().split_last().unwrap();
            assert_eq!(last, &next);
            assert_eq!(old, root.packs().get(..root.keep()).unwrap());
            assert_eq!(old.len(), round.count_ones() as usize);
            root = layout;
        }
        assert!(root.advance(&[1; 32], &mut buf).is_err());
        assert!(Root::decode(&buf).is_ok());
        assert!(Root::decode(buf.get(..LIMIT - 1).unwrap()).is_err());
        for bad in [0u16, 1] {
            buf.get_mut(6..8)
                .unwrap()
                .copy_from_slice(&bad.to_be_bytes());
            assert!(Root::decode(&buf).is_err());
        }
    }

    #[test]
    fn carried_entries_stay_in_order_and_bind_to_the_pinned_files() {
        let dir = TempDir::new("forge-carry").unwrap();
        let objects = Objects {
            packs: File::open(dir.path()).unwrap(),
            root: File::open(dir.path()).unwrap(),
        };
        let tip = td_git::Tip::from_ref(
            Format::Sha1,
            "0101010101010101010101010101010101010101",
            "refs/heads/topic",
        )
        .unwrap();
        let a = Alloc::UNLIMITED;
        // Exercise framing independently of object decoding.
        let pack = |entries: &[u8]| {
            let mut bytes = b"PACK\0\0\0\x02".to_vec();
            bytes.extend_from_slice(&(entries.len() as u32).to_be_bytes());
            bytes.extend_from_slice(entries);
            bytes.extend_from_slice(hash(Format::Sha1, &bytes).as_bytes());
            bytes
        };
        let save = |entry| {
            objects
                .store_verified(tip, &pack(&[entry]))
                .ok()
                .unwrap()
                .1
                .digest
        };
        let seed = save(0);
        let mut head = Head {
            integrated: None,
            id: Id::Sha1([1; 20]),
            digest: seed,
            series: 0,
            parts: Vec::new(),
            bases: Vec::new(),
            unlanded: false,
        };
        let mut expected = vec![0];
        for round in 1u8..=4 {
            head.parts = vec![save(round); MAX_INCREMENTS];
            head.bases = vec![head.id; MAX_INCREMENTS];
            let (mut pinned, _) = objects.pin(&a, &head, pack::MAX_SNAPSHOT).ok().unwrap();
            let incoming = pack(&[round + 10]);
            if round == 4 {
                let digest = pinned.root.packs().last().unwrap();
                let path = dir.join(format!("{}", Hex(digest)));
                let old = fs::read(&path).unwrap();
                let mut bad = old.clone();
                *bad.get_mut(12).unwrap() ^= 1;
                fs::write(&path, bad).unwrap();
                assert!(matches!(
                    objects.checkpoint(&a, &head, &mut pinned, tip, &incoming),
                    Err(Failure::Pack(pack::Error::Checksum))
                ));
                fs::write(&path, old).unwrap();
            }
            let ((_, manifest), binding) = objects
                .checkpoint(&a, &head, &mut pinned, tip, &incoming)
                .ok()
                .unwrap();
            head.digest = manifest.digest;
            head.parts.clear();
            head.bases.clear();
            let (mut pinned, _) = objects.pin(&a, &head, pack::MAX_SNAPSHOT).ok().unwrap();
            assert_eq!(pinned.binding, binding);
            assert_eq!(pinned.root.packs().first(), Some(&seed));
            let (newest, size) = manifest.segment.unwrap();
            assert_eq!(pinned.root.packs().last(), Some(&newest));
            assert_eq!(size, 32 + (65 << round.trailing_zeros()));
            let cuts = objects.read_cuts(&head, &pinned).unwrap();
            let mut entries = vec![round; MAX_INCREMENTS];
            entries.push(round + 10);
            expected.extend_from_slice(&entries);
            let mut suffix = Vec::new();
            pinned.verify_checkpoint(&head).ok().unwrap();
            pinned
                .send_entries(tip, cuts.cut(0), sending::EMPTY, &mut suffix)
                .ok()
                .unwrap();
            assert_eq!(suffix, pack(&entries));
            let full = objects
                .load_snapshot(&a, &head, pack::MAX_SNAPSHOT)
                .ok()
                .unwrap();
            assert_eq!(full, pack(&expected));
            // Sent from the files it is the same pack, also with the
            // entries of another after it.
            let send = |rest: &[u8], out: &mut Vec<u8>| {
                let (mut pinned, _) = objects.pin(&a, &head, pack::MAX_SNAPSHOT)?;
                pinned.send_whole(Format::Sha1, &head, rest, out)
            };
            let mut sent = Vec::new();
            send(sending::EMPTY, &mut sent).ok().unwrap();
            assert_eq!(sent, full);
            sent.clear();
            let rest = pack(&[91, 92]);
            send(rest.get(..14).unwrap(), &mut sent).ok().unwrap();
            assert_eq!(sent, pack(&[expected.as_slice(), &[91, 92]].concat()));
            // Damage ends the pack before its trailer.
            let path = dir.join(format!("{}", Hex(&newest)));
            let old = fs::read(&path).unwrap();
            let mut bad = old.clone();
            *bad.last_mut().unwrap() ^= 1;
            fs::write(&path, bad).unwrap();
            sent.clear();
            assert!(send(sending::EMPTY, &mut sent).is_err());
            assert!(sent.len() <= full.len() - 20);
            fs::write(&path, old).unwrap();
        }
        let path = dir.join(format!("{}", Hex(&head.digest)));
        let mut raw = fs::read(&path).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        fs::write(path, raw).unwrap();
        assert!(matches!(
            objects.pin(&a, &head, pack::MAX_SNAPSHOT),
            Err(Failure::Pack(pack::Error::Checksum))
        ));
    }
}
