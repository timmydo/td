//! Read a single backup from a pinned SSH alias into an unpublished stage.
use super::{digest_bytes, hex, join, private_file, File, Result, IO};
use crate::admin;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const MAGIC: &[u8] = b"td-forge backup 2\n";
const BATCH: usize = 256;
const FAILED: &str = "failed to receive complete SSH backup, check origin, store and storage";
const FULL: &str =
    "the vault has too little free space for this copy; free some and run again, earlier copies stay";
/// The least a file takes of the file system, which bounds their number.
const BLOCK: u64 = 4096;
/// How long neither side may move a byte: the server reads all it holds
/// before it sends, and the vault copies what it has between two requests.
const PAUSE: Duration = Duration::from_secs(3600);

fn field<const N: usize>(input: &mut dyn Read) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

/// What the vault's file system has to give a copy: all that is free but a
/// sixteenth, kept for whoever else uses it.
fn free(dir: &str) -> io::Result<u64> {
    let out = Command::new("df")
        .args(["-k", "--output=avail", dir])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    std::str::from_utf8(&out.stdout)
        .ok()
        .filter(|_| out.status.success())
        .and_then(space)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn space(df: &str) -> Option<u64> {
    let kib: i64 = df.lines().nth(1)?.trim().parse().ok()?;
    // Below nothing once the reserve for root is in use: full.
    let bytes = u64::try_from(kib).unwrap_or(0).saturating_mul(1024);
    Some(bytes - bytes / 16)
}

fn file(input: &mut dyn Read, path: &str, bytes: u64, left: &mut u64) -> io::Result<()> {
    *left = left
        .checked_sub(bytes.max(BLOCK))
        .ok_or(io::ErrorKind::StorageFull)?;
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
    mut left: u64,
) -> io::Result<([u8; 64], Transfer)> {
    let bad = io::ErrorKind::InvalidData;
    if field::<{ MAGIC.len() }>(input)? != MAGIC || field::<32>(input)? != store.as_bytes() {
        return Err(bad.into());
    }
    let bytes = field::<64>(input)?;
    let digest = digest_bytes(std::str::from_utf8(&bytes).map_err(|_| bad)?).map_err(|_| bad)?;
    let bytes = u64::from_be_bytes(field(input)?);
    file(input, metadata, bytes, &mut left)?;
    let mut count = u64::from_be_bytes(field(input)?);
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
    let left = free(objects).map_err(|_| "cannot read the vault's free space with df")?;
    let (status, digest) = admin::duplex(host, &["backup"], PAUSE, |reader, writer| {
        receive(reader, writer, store, metadata, objects, prior, left)
    })
    .map_err(|e| match e.kind() {
        io::ErrorKind::StorageFull => FULL,
        _ => FAILED,
    })?;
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
                u64::MAX,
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
            u64::MAX,
        )?;
        assert_eq!(requests[..BATCH], [0; BATCH]);
        assert_eq!(requests[BATCH..], [1]);
        assert_eq!(stats.reused, 3 * BATCH as u64);
        assert_eq!(stats.received, 3);
        assert_eq!(std::fs::read(dest.join("f".repeat(64)))?, b"new");
        Ok(())
    }

    #[test]
    fn a_copy_takes_what_the_vault_has_free_and_no_more() {
        assert_eq!(space("  Avail\n 16384\n"), Some(15 << 20));
        assert_eq!(space("  Avail\n    0\n"), Some(0));
        assert_eq!(space("  Avail\n -512\n"), Some(0));
        assert_eq!(space("  Avail\n"), None);
        assert!(free("/").is_ok());
        let id = "a".repeat(32);
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(id.as_bytes());
        data.extend_from_slice(&[b'b'; 64]);
        data.extend_from_slice(&5000u64.to_be_bytes());
        data.extend_from_slice(&[1; 5000]);
        data.extend_from_slice(&1u64.to_be_bytes());
        data.extend_from_slice(&[b'c'; 64]);
        data.extend_from_slice(&1u64.to_be_bytes());
        data.push(1);
        data.extend_from_slice(b"done\n");
        let check = |left| {
            let dir = td_fs::TempDir::new("backup-space").unwrap();
            receive(
                &mut data.as_slice(),
                io::sink(),
                &id,
                dir.join("metadata").to_str().unwrap(),
                dir.to_str().unwrap(),
                None,
                left,
            )
            .map(|_| ())
            .map_err(|e| e.kind())
        };
        assert_eq!(check(5000 + BLOCK), Ok(()));
        assert_eq!(check(5000 + BLOCK - 1), Err(io::ErrorKind::StorageFull));
    }
}
