//! Read a single backup from a pinned SSH alias into an unpublished stage.
use super::{digest_bytes, hex, join, File, Result, Stdio, IO};
use crate::admin;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

const MAGIC: &[u8] = b"td-forge backup 1\n";
const FAILED: &str = "failed to receive complete SSH backup, check origin, store and storage";
const LIMIT: u64 = 256 << 30;
const OBJECTS: u64 = 1 << 20;

fn field<const N: usize>(input: &mut dyn Read) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

fn file(input: &mut dyn Read, path: &str, left: &mut u64) -> io::Result<()> {
    let bytes = u64::from_be_bytes(field(input)?);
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

fn receive(
    input: &mut dyn Read,
    store: &str,
    metadata: &str,
    objects: &str,
) -> io::Result<[u8; 64]> {
    let bad = io::ErrorKind::InvalidData;
    if field::<{ MAGIC.len() }>(input)? != MAGIC || field::<32>(input)? != store.as_bytes() {
        return Err(bad.into());
    }
    let bytes = field::<64>(input)?;
    let digest = digest_bytes(std::str::from_utf8(&bytes).map_err(|_| bad)?).map_err(|_| bad)?;
    let mut left = LIMIT;
    file(input, metadata, &mut left)?;
    let count = u64::from_be_bytes(field(input)?);
    if count > OBJECTS {
        return Err(bad.into());
    }
    for _ in 0..count {
        let bytes = field::<64>(input)?;
        let name = std::str::from_utf8(&bytes).map_err(|_| bad)?;
        if !hex(name, 64) {
            return Err(bad.into());
        }
        let mut buf = [0; 4096];
        file(
            input,
            join(objects, name, &mut buf).map_err(|_| bad)?,
            &mut left,
        )?;
    }
    if &field::<5>(input)? != b"done\n" || input.read(&mut [0])? != 0 {
        return Err(bad.into());
    }
    Ok(digest)
}

pub(super) fn run(host: &str, store: &str, metadata: &str, objects: &str) -> Result<[u8; 64]> {
    td_fs::private_dir(Path::new(objects)).map_err(|_| IO)?;
    let (status, digest) = admin::streamed(
        admin::ssh(host, None, &["backup"]),
        Stdio::null(),
        Duration::from_secs(3600),
        |reader| receive(reader, store, metadata, objects),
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
                &id,
                dir.join("metadata").to_str().unwrap(),
                dir.to_str().unwrap(),
            )
        };
        assert_eq!(check(&data).unwrap(), [b'b'; 64]);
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
        let mut doubled = data[..data.len() - 5].to_vec();
        doubled[name - 1] = 2;
        doubled.extend_from_slice(&data[name..]);
        assert!(check(&doubled).is_err());
        data.push(0);
        assert!(check(&data).is_err());
    }
}
