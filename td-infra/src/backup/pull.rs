//! Read a single backup from a pinned SSH alias into an unpublished stage.
use super::{digest_bytes, hex, join, private_file, File, Result, IO};
use crate::admin;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

const MAGIC: &[u8] = b"td-forge backup 2\n";
const BATCH: usize = 256;
const FAILED: &str = "failed to receive complete SSH backup, check origin, store and storage";
const LIMIT: u64 = 256 << 30;
const OBJECTS: u64 = 1 << 20;

fn field<const N: usize>(input: &mut dyn Read) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

fn file(input: &mut dyn Read, path: &str, bytes: u64, left: &mut u64) -> io::Result<()> {
    *left = left.checked_sub(bytes).ok_or(io::ErrorKind::InvalidData)?;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if io::copy(&mut input.take(bytes), &mut file)? != bytes {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    file.sync_all()
}

#[derive(Default)]
pub(super) struct Transfer {
    pub received: u64,
    pub reused: u64,
}

fn receive(
    input: &mut dyn Read,
    mut requests: impl Write,
    store: &str,
    metadata: &str,
    objects: &str,
    prior: Option<&str>,
) -> io::Result<([u8; 64], Transfer)> {
    let bad = io::ErrorKind::InvalidData;
    if field::<{ MAGIC.len() }>(input)? != MAGIC || field::<32>(input)? != store.as_bytes() {
        return Err(bad.into());
    }
    let bytes = field::<64>(input)?;
    let digest = digest_bytes(std::str::from_utf8(&bytes).map_err(|_| bad)?).map_err(|_| bad)?;
    let mut left = LIMIT;
    let bytes = u64::from_be_bytes(field(input)?);
    file(input, metadata, bytes, &mut left)?;
    let mut count = u64::from_be_bytes(field(input)?);
    if count > OBJECTS {
        return Err(bad.into());
    }
    let mut stats = Transfer::default();
    let mut keys = [[0; 64]; BATCH];
    let mut flags = [0; BATCH];
    let mut src = [0; 4096];
    let mut dst = [0; 4096];
    while count > 0 {
        let n = count.min(BATCH as u64) as usize;
        let keys = keys.get_mut(..n).ok_or(bad)?;
        let flags = flags.get_mut(..n).ok_or(bad)?;
        input.read_exact(keys.as_flattened_mut())?;
        for (key, flag) in keys.iter().zip(flags.iter_mut()) {
            let name = std::str::from_utf8(key).map_err(|_| bad)?;
            if !hex(name, 64) {
                return Err(bad.into());
            }
            *flag = 1;
            if let Some(dir) = prior {
                let old = join(dir, name, &mut src).map_err(|_| bad)?;
                match std::fs::symlink_metadata(old) {
                    Ok(meta) => {
                        private_file(&meta).map_err(|_| bad)?;
                        *flag = 0;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        requests.write_all(flags)?;
        requests.flush()?;
        for (key, &flag) in keys.iter().zip(flags.iter()) {
            let name = std::str::from_utf8(key).map_err(|_| bad)?;
            let dest = join(objects, name, &mut dst).map_err(|_| bad)?;
            if flag == 0 {
                let path = join(prior.ok_or(bad)?, name, &mut src).map_err(|_| bad)?;
                let (mut old, meta) = td_fs::open_real_file(Path::new(path), "prior object")?;
                private_file(&meta).map_err(|_| bad)?;
                file(&mut old, dest, meta.len(), &mut left)?;
                stats.reused += meta.len();
            } else {
                let bytes = u64::from_be_bytes(field(input)?);
                file(input, dest, bytes, &mut left)?;
                stats.received += bytes;
            }
        }
        count -= n as u64;
    }
    drop(requests);
    if &field::<5>(input)? != b"done\n" || input.read(&mut [0])? != 0 {
        return Err(bad.into());
    }
    Ok((digest, stats))
}

pub(super) fn run(
    host: &str,
    store: &str,
    metadata: &str,
    objects: &str,
    prior: Option<&str>,
) -> Result<([u8; 64], Transfer)> {
    td_fs::private_dir(Path::new(objects)).map_err(|_| IO)?;
    let (status, digest) = admin::duplex(
        host,
        &["backup"],
        Duration::from_secs(3600),
        |reader, writer| receive(reader, writer, store, metadata, objects, prior),
    )
    .map_err(|_| FAILED)?;
    if !status.success() {
        return Err(FAILED);
    }
    File::open(objects)
        .and_then(|f| f.sync_all())
        .map_err(|_| IO)?;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn exact_stream_only() {
        let id = "a".repeat(32);
        let key = "c".repeat(64);
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(id.as_bytes());
        data.extend_from_slice(&[b'b'; 64]);
        data.extend_from_slice(&1u64.to_be_bytes());
        data.push(0);
        data.extend_from_slice(&1u64.to_be_bytes());
        let name = data.len();
        data.extend_from_slice(key.as_bytes());
        data.extend_from_slice(&1u64.to_be_bytes());
        data.push(1);
        data.extend_from_slice(b"done\n");
        let check = |mut bytes: &[u8]| {
            let dir = td_fs::TempDir::new("backup-stream").unwrap();
            receive(
                &mut bytes,
                io::sink(),
                &id,
                dir.join("metadata").to_str().unwrap(),
                dir.to_str().unwrap(),
                None,
            )
        };
        assert_eq!(check(&data).unwrap().0, [b'b'; 64]);
        for n in [
            0,
            MAGIC.len(),
            name - 1,
            name,
            name + 64,
            data.len() - 6,
            data.len() - 1,
        ] {
            assert!(check(&data[..n]).is_err());
        }
        for i in [
            0,
            MAGIC.len(),
            MAGIC.len() + 32,
            name - 17,
            name - 8,
            name,
            name + 64,
            data.len() - 1,
        ] {
            let mut bad = data.clone();
            bad[i] = 255;
            assert!(check(&bad).is_err());
        }
        let mut doubled = data[..name].to_vec();
        doubled[name - 1] = 2;
        doubled.extend_from_slice(key.repeat(2).as_bytes());
        doubled.extend_from_slice(&data[name + 64..data.len() - 5]);
        doubled.extend_from_slice(&data[name + 64..]);
        assert!(check(&doubled).is_err());
        data.push(0);
        assert!(check(&data).is_err());
    }

    #[test]
    fn requests_only_missing_objects_across_batches() -> io::Result<()> {
        let old = td_fs::TempDir::new("old-backup")?;
        let dest = td_fs::TempDir::new("new-backup")?;
        let mut input = MAGIC.to_vec();
        input.extend_from_slice(&[b'a'; 32]);
        input.extend_from_slice(&[b'b'; 64]);
        input.extend_from_slice(&0u64.to_be_bytes());
        input.extend_from_slice(&(BATCH as u64 + 1).to_be_bytes());
        for i in 0..BATCH {
            let name = format!("{i:064x}");
            input.extend_from_slice(name.as_bytes());
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(old.join(name))?
                .write_all(b"old")?;
        }
        input.extend_from_slice(&[b'f'; 64]);
        input.extend_from_slice(&3u64.to_be_bytes());
        input.extend_from_slice(b"newdone\n");
        let mut requests = Vec::new();
        let (_, stats) = receive(
            &mut input.as_slice(),
            &mut requests,
            &"a".repeat(32),
            dest.join("metadata").to_str().unwrap(),
            dest.to_str().unwrap(),
            Some(old.to_str().unwrap()),
        )?;
        assert_eq!(requests[..BATCH], [0; BATCH]);
        assert_eq!(requests[BATCH..], [1]);
        assert_eq!(stats.reused, 3 * BATCH as u64);
        assert_eq!(stats.received, 3);
        assert_eq!(std::fs::read(dest.join("f".repeat(64)))?, b"new");
        Ok(())
    }
}
