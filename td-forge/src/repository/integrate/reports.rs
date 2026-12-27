//! Bounded, content-addressed bodies: check reports, agents' reviews and
//! what a standing approval approved.
use super::*;
use std::os::fd::AsRawFd;

fn leaf<'a>(buf: &'a mut [u8; 128], dir: &File, digest: &[u8; 32]) -> Result<&'a Path, Failure> {
    let path = format_into(
        buf,
        format_args!("/proc/self/fd/{}/{}", dir.as_raw_fd(), Id::Sha256(*digest)),
    )
    .map_err(|_| invalid())?;
    Ok(Path::new(path))
}

/// Whether the directory has this one.
pub(super) fn held(dir: &File, digest: &[u8; 32]) -> bool {
    leaf(&mut [0; 128], dir, digest).is_ok_and(|path| std::fs::symlink_metadata(path).is_ok())
}

pub(super) fn load(
    admission: &impl Reservations,
    dir: &File,
    digest: &[u8; 32],
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let mut buf = [0; 128];
    let path = leaf(&mut buf, dir, digest)?;
    let (mut file, meta) = td_fs::open_real_file(path, "report")?;
    if meta.len() > limit as u64 {
        return Err(invalid().into());
    }
    let mut data = td_alloc::filled_vec(admission, meta.len() as usize, 0)
        .map_err(|_| refs::Error::Allocation)?;
    file.read_exact(&mut data)?;
    crate::require_eof(file)?;
    if Sha256::digest(&data) != *digest {
        return Err(invalid().into());
    }
    Ok(data)
}

pub(super) fn retain(
    admission: &impl Reservations,
    dir: &File,
    data: &[u8],
) -> Result<[u8; 32], Failure> {
    let digest = Sha256::digest(data);
    let mut buf = [0; 64];
    let name = schedule::hex(&mut buf, Id::Sha256(digest))?;
    if objects::link_immutable(dir, name, |file| file.write_all(data), || Ok(()))?.is_none() {
        load(admission, dir, &digest, data.len())?;
        dir.sync_all()?;
    }
    Ok(digest)
}
