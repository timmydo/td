//! Immutable raw Git packs keyed by SHA-256 in both Git object formats.
use super::*;
use crate::{bundle, hash, serve};
use std::fs;
use std::io::{Read, Seek};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use td_git::pack;

struct Hex<'a>(&'a [u8]);

impl std::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

pub(super) struct Objects(File);

#[derive(Clone, Copy)]
pub(super) struct Pack {
    pub digest: [u8; 32],
    pub size: u64,
}

impl Objects {
    pub fn open(path: &Path, store: &[u8; 16], create: bool) -> io::Result<Self> {
        let mkdir = |p: &Path| fs::DirBuilder::new().mode(0o700).create(p);
        if create {
            let parent = directory(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?;
            mkdir(path)?;
            parent.sync_all()?;
        }
        let root = directory(path)?;
        let mut buf = [0; 128];
        let path = Path::new(
            format_into(
                &mut buf,
                format_args!("/proc/self/fd/{}/objects-{}", root.as_raw_fd(), Hex(store)),
            )
            .map_err(|_| invalid())?,
        );
        if create {
            mkdir(path)?;
            root.sync_all()?;
        }
        if !path.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
        Ok(Self(directory(path)?))
    }

    fn open_pack(&self, digest: &[u8; 32]) -> Result<(File, u64), Failure> {
        let mut name = [0; 128];
        let path = Path::new(
            format_into(
                &mut name,
                format_args!("/proc/self/fd/{}/{}", self.0.as_raw_fd(), Hex(digest)),
            )
            .map_err(|_| invalid())?,
        );
        let (file, meta) = td_fs::open_real_file(path, "pack")?;
        let size = meta.len();
        if size > pack::MAX_PACK as u64 {
            return Err(pack::Error::Limit.into());
        }
        Ok((file, size))
    }

    fn verified(&self, digest: &[u8; 32]) -> Result<(File, u64), Failure> {
        let (mut file, size) = self.open_pack(digest)?;
        let mut sha = Sha256::new();
        let mut buf = [0; 65536];
        let mut left = size as usize;
        while left > 0 {
            let n = left.min(buf.len());
            let bytes = buf.get_mut(..n).ok_or_else(invalid)?;
            file.read_exact(bytes)?;
            sha.update(bytes);
            left -= n;
        }
        crate::require_eof(&mut file)?;
        if sha.finalize() != *digest {
            return Err(pack::Error::Checksum.into());
        }
        file.rewind()?;
        Ok((file, size))
    }

    pub fn install(
        &self,
        admission: &impl Reservations,
        source: &Path,
        format: Format,
        name: &str,
    ) -> Result<(Id, Pack), Failure> {
        let (file, meta) = td_fs::open_real_file(source, "bundle")?;
        let mut buf = [0; 512];
        let (tip, bytes) = bundle(admission, file, meta.len(), &mut buf)?;
        if tip.format() != format || tip.reference() != name {
            return Err(pack::Error::Tip.into());
        }
        self.install_pack(admission, tip, &bytes)
    }

    pub fn install_pack(
        &self,
        admission: &impl Reservations,
        tip: td_git::Tip<'_>,
        bytes: &[u8],
    ) -> Result<(Id, Pack), Failure> {
        tip.verify_snapshot(admission, bytes, hash)?;
        self.store_verified(tip, bytes)
    }

    pub fn extend_pack(
        &self,
        admission: &impl Reservations,
        base: Head,
        tip: td_git::Tip<'_>,
        incoming: &[u8],
    ) -> Result<(Id, Pack), Failure> {
        let bytes = tip.extend_snapshot(
            admission,
            base.id,
            incoming,
            hash,
            |limit| -> Result<_, Failure> {
                let (mut file, size) = self.open_pack(&base.digest)?;
                if size as usize > limit {
                    return Err(pack::Error::Limit.into());
                }
                let mut snapshot =
                    td_alloc::filled_vec(admission, size as usize, 0).map_err(pack::Error::from)?;
                file.read_exact(&mut snapshot)?;
                crate::require_eof(file)?;
                if Sha256::digest(&snapshot) != base.digest {
                    return Err(pack::Error::Checksum.into());
                }
                Ok(snapshot)
            },
        )?;
        self.store_verified(tip, &bytes)
    }

    fn store_verified(&self, tip: td_git::Tip<'_>, bytes: &[u8]) -> Result<(Id, Pack), Failure> {
        let id = Id::from_hex(tip.format(), tip.id()).ok_or(pack::Error::Tip)?;
        let digest = Sha256::digest(bytes);
        let pack = Pack {
            digest,
            size: bytes.len() as u64,
        };
        match self.verified(&digest) {
            Ok((_, size)) if size == pack.size => {
                self.0.sync_all()?;
                return Ok((id, pack));
            }
            Ok(_) => return Err(invalid().into()),
            Err(Failure::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut buf = [0; 64];
        let leaf =
            format_into(&mut buf, format_args!("{}", Hex(&digest))).map_err(|_| invalid())?;
        let placed = td_fs::replace_stream(
            &self.0,
            leaf.as_ref(),
            0o600,
            |f| f.write_all(bytes),
            |stage, dest| {
                fs::hard_link(stage, dest)?;
                fs::remove_file(stage)
            },
        );
        match placed {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if self.verified(&digest)?.1 != bytes.len() as u64 {
                    return Err(invalid().into());
                }
            }
            other => other?,
        }
        self.0.sync_all()?;
        Ok((id, pack))
    }

    pub fn upload(
        &self,
        name: &str,
        format: Format,
        id: Id,
        digest: &[u8; 32],
        input: impl Read,
        out: impl Write,
    ) -> Result<(), Failure> {
        let (file, size) = self.verified(digest)?;
        let mut buf = [0; 512];
        let header = format_into(
            &mut buf,
            format_args!(
                "# v3 git bundle\n@object-format={}\n{id} {name}\n\n",
                format.name()
            ),
        )
        .map_err(|_| invalid())?;
        Ok(serve(
            header.as_bytes().chain(file),
            size + header.len() as u64,
            input,
            out,
        )?)
    }
}
