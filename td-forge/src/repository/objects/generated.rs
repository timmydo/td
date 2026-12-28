//! Fold checkpoints and repacks on disk. The digest that names the
//! result is available only after its last entry and trailer.
use super::sending::Trailer;
use super::*;
use std::cell::Cell;

pub(super) struct Generated {
    pub(super) pack: Pack,
    pub(super) prefix: [u8; 12],
    trailer: Id,
}

impl Generated {
    fn finish(file: &mut File, source: &mut File, format: Format) -> Result<Self, Failure> {
        let size = file
            .stream_position()?
            .checked_add(format.width() as u64)
            .filter(|&n| n <= pack::MAX_SNAPSHOT as u64)
            .ok_or(pack::Error::Exceeds(pack::Bound::Snapshot))?;
        let mut prefix = [0; 12];
        source.read_exact_at(&mut prefix, 0)?;
        let mut raw = Sha256::new();
        let mut git = Trailer::new(format);
        let mut buf = [0; 65536];
        loop {
            let n = source.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let part = buf.get(..n).ok_or_else(invalid)?;
            raw.update(part);
            git.update(part);
            crate::meter::hashed(n);
        }
        let trailer = git.finish();
        raw.update(trailer.as_bytes());
        file.write_all(trailer.as_bytes())?;
        Ok(Self {
            pack: Pack {
                digest: raw.finalize(),
                size,
                extension: None,
                segment: None,
            },
            prefix,
            trailer,
        })
    }

    pub(super) fn binding(&self, prev: &[u8; 32]) -> [u8; 32] {
        bind(
            prev,
            &self.pack.digest,
            self.pack.size,
            &self.prefix,
            self.trailer.as_bytes(),
        )
    }
}

impl Objects {
    // Use the same synced stage and exclusive hard link as link_immutable.
    // Keep domain errors across the I/O callbacks and never publish a
    // stage that failed verification.
    pub(super) fn generated<T>(
        &self,
        format: Format,
        write: impl FnOnce(&mut File) -> Result<(), Failure>,
        check: impl FnOnce(&File, &Generated) -> Result<T, Failure>,
    ) -> Result<(Generated, T), Failure> {
        let produce = |file: &mut File| -> Result<_, Failure> {
            write(file)?;
            let mut path = [0; 64];
            let mut source = File::open(
                format_into(
                    &mut path,
                    format_args!("/proc/self/fd/{}", file.as_raw_fd()),
                )
                .map_err(|_| invalid())?,
            )?;
            let result = Generated::finish(file, &mut source, format)?;
            let checked = check(&source, &result)?;
            Ok((result, checked))
        };
        let pack = Cell::new(None);
        let mut done = None;
        let placed = td_fs::replace_stream_strict(
            &self.packs,
            "pack".as_ref(),
            0o600,
            |file| {
                let result = produce(file);
                let success = result.is_ok();
                if let Ok((generated, _)) = &result {
                    pack.set(Some(generated.pack));
                }
                done = Some(result);
                success.then_some(()).ok_or_else(invalid)
            },
            |stage, _| {
                let pack = pack.get().ok_or_else(invalid)?;
                let mut buf = [0; 128];
                let dest = format_into(
                    &mut buf,
                    format_args!(
                        "/proc/self/fd/{}/{}",
                        self.packs.as_raw_fd(),
                        Hex(&pack.digest)
                    ),
                )
                .map_err(|_| invalid())?;
                match fs::hard_link(stage, dest) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        if !matches!(self.verified_size(&pack.digest), Ok(size) if size == pack.size)
                        {
                            return Err(invalid());
                        }
                    }
                    Err(e) => return Err(e),
                }
                fs::remove_file(stage)
            },
        );
        let result = done.transpose()?;
        placed?;
        Ok(result.ok_or_else(invalid)?)
    }
}
