//! File publication helpers shared by td-fs and the direct-rustc tar build.
#![deny(unsafe_code)]

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "entry.rs"]
mod entry;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use entry::{has_attributes, publish_unnamed, rename_entry, space, touch_path, Space};

#[path = "replace.rs"]
pub(crate) mod staging;
pub use staging::{replace, replace_with};

/// Stage a streamed Linux output beside a literal basename in a pinned
/// directory. Both paths delivered to the publication operation resolve
/// through that descriptor, including when the directory is moved.
#[cfg(target_os = "linux")]
pub fn replace_stream(
    directory: &std::fs::File,
    name: &std::ffi::OsStr,
    mode: u32,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    publish: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut buffer = [0; 4096];
    let path = destination(directory, name, &mut buffer)?;
    staging::stream_with_sync(
        directory,
        path,
        mode,
        write,
        |stage| publish(stage, path),
        |file, point| point.if_supported(file.sync_all()),
    )
}

/// Atomically replace a private, disposable cache entry in a pinned directory.
/// No sync calls. After a crash the name or data can be absent, stale or torn.
/// Readers must validate the entire entry and be able to reconstruct it.
#[cfg(target_os = "linux")]
pub fn replace_cache(
    directory: &std::fs::File,
    name: &std::ffi::OsStr,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    let mut buffer = [0; 4096];
    let path = destination(directory, name, &mut buffer)?;
    staging::stage_and_publish(
        path,
        0o600,
        |file| file.write_all(bytes),
        |stage| std::fs::rename(stage, path),
    )
}

/// Durations inside the two sync calls, excluding writes and publication.
#[cfg(target_os = "linux")]
#[derive(Default, Debug)]
pub struct SyncTimes {
    pub file: std::time::Duration,
    pub directory: std::time::Duration,
}

/// Like `replace_stream`, but require directory sync even on filesystems
/// reporting EINVAL. A directory error follows publication and must not
/// be interpreted as evidence that the old name survived.
#[cfg(target_os = "linux")]
pub fn replace_stream_strict(
    directory: &std::fs::File,
    name: &std::ffi::OsStr,
    mode: u32,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    publish: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> std::io::Result<SyncTimes> {
    let mut buffer = [0; 4096];
    let path = destination(directory, name, &mut buffer)?;
    let mut times = SyncTimes::default();
    staging::stream_with_sync(
        directory,
        path,
        mode,
        write,
        |stage| publish(stage, path),
        |file, point| {
            let start = std::time::Instant::now();
            file.sync_all()?;
            match point {
                staging::SyncPoint::File => times.file = start.elapsed(),
                staging::SyncPoint::Directory => times.directory = start.elapsed(),
            }
            Ok(())
        },
    )?;
    Ok(times)
}

#[cfg(target_os = "linux")]
fn destination<'a>(
    directory: &std::fs::File,
    name: &std::ffi::OsStr,
    buffer: &'a mut [u8; 4096],
) -> std::io::Result<&'a std::path::Path> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    if Path::new(name).file_name() != Some(name) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut out = std::io::Cursor::new(buffer.as_mut_slice());
    write!(out, "/proc/self/fd/{}/", directory.as_raw_fd())?;
    out.write_all(name.as_bytes())?;
    let len = out.position() as usize;
    let bytes = buffer.get(..len).ok_or(std::io::ErrorKind::InvalidInput)?;
    Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
}
