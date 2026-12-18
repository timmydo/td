//! td-dmabuf-copy: the compositor's copy helper.
//!
//! The compositor never maps client memory. It sends the client
//! plane and a private memfd to this process. A full snapshot can use
//! the worker's private render file. The CPU path brackets mapped reads
//! with `DMA_BUF_IOCTL_SYNC`. Both write only the requested pixels.
//! A fault on client memory or a sync that waits indefinitely for GPU
//! work ends or stalls this process, which the
//! compositor bounds, kills and respawns (td-dmabuf-copy/DESIGN.md).
//!
//! Its standard input is its socket to the compositor; it confines itself
//! with a seccomp allow-list before reading it.
#![deny(unsafe_code)]

mod filter;
mod sys;
mod wire;

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::process::ExitCode;
use td_gpu_linux::{LinearPlane, SnapshotError, Snapshotter};
use wire::{Refusal, Request, REPLY_GPU, REPLY_OK, REQUEST_BYTES};

/// Bytes copied per pass through the stack buffer: 4096 pixels.
const CHUNK_BYTES: usize = 16 * 1024;

fn main() -> ExitCode {
    let mut gpu = std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|path| path.to_str())
        .and_then(Snapshotter::open);
    let streaming = std::arch::is_x86_feature_detected!("sse4.1");
    let mut program = [sys::SockFilter {
        code: 0,
        jt: 0,
        jf: 0,
        k: 0,
    }; filter::MAX_INSTRUCTIONS];
    let Some(length) = filter::program(&mut program, gpu.as_ref().map(Snapshotter::render_fd))
    else {
        let _ = writeln!(
            std::io::stderr(),
            "td-dmabuf-copy: seccomp program does not fit"
        );
        return ExitCode::from(2);
    };
    if let Err(error) = sys::confine(program.get(..length).unwrap_or(&[])) {
        let _ = writeln!(std::io::stderr(), "td-dmabuf-copy: confine: {error}");
        return ExitCode::from(2);
    }
    let stdin = std::io::stdin();
    match serve(stdin.as_fd(), streaming, &mut gpu) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "td-dmabuf-copy: {error}");
            ExitCode::from(1)
        }
    }
}

/// Answer requests until the compositor closes its end.
fn serve(
    socket: BorrowedFd<'_>,
    streaming: bool,
    gpu: &mut Option<Snapshotter>,
) -> std::io::Result<()> {
    let mut record = [0u8; REQUEST_BYTES];
    let mut chunk = [0u8; CHUNK_BYTES];
    loop {
        let Some([dmabuf, destination]) = sys::receive(socket, &mut record)? else {
            return Ok(());
        };
        let outcome = match (Request::decode(&record), dmabuf, destination) {
            (Some(request), Some(dmabuf), Some(destination)) => copy(
                &request,
                &File::from(dmabuf),
                &File::from(destination),
                &mut chunk,
                streaming,
                gpu,
            ),
            _ => Err(Refusal::Request),
        };
        sys::reply(socket, outcome.unwrap_or_else(|refusal| refusal as u8))?;
        if matches!(outcome, Err(Refusal::Gpu | Refusal::Unretired)) {
            // The filter pins the render descriptor number. Never receive
            // another descriptor after closing the device on failure.
            return Ok(());
        }
    }
}

/// Check both descriptors before choosing a read path.
fn copy(
    request: &Request,
    dmabuf: &File,
    destination: &File,
    chunk: &mut [u8],
    streaming: bool,
    gpu: &mut Option<Snapshotter>,
) -> Result<u8, Refusal> {
    let mut measured = dmabuf;
    let dmabuf_bytes = measured.seek(SeekFrom::End(0)).map_err(|_| Refusal::Size)?;
    let mut measured = destination;
    let destination_bytes = measured.seek(SeekFrom::End(0)).map_err(|_| Refusal::Size)?;
    if !request.direct {
        request.check(dmabuf_bytes, destination_bytes)?;
    }
    if request.gpu {
        let crop = request.gpu_crop(dmabuf_bytes).ok_or(Refusal::Gpu)?;
        let placement = if request.direct {
            let (bytes, offset) = request.placement().ok_or(Refusal::Gpu)?;
            if destination_bytes != bytes {
                return Err(Refusal::Size);
            }
            Some(td_gpu_linux::Placement {
                pitch: request.width * 4,
                bytes,
                offset,
            })
        } else {
            None
        };
        let worker = gpu.take().ok_or(Refusal::Gpu)?;
        let plane = LinearPlane {
            width: crop.width,
            height: crop.height,
            pitch: request.stride,
            offset: crop.offset,
            bytes: dmabuf_bytes,
        };
        let result = match placement {
            Some(target) => worker.copy_into(dmabuf.as_fd(), plane, destination.as_fd(), target),
            None => worker.copy(dmabuf.as_fd(), plane, destination.as_fd()),
        };
        *gpu = Some(result.map_err(|failure| match failure {
            SnapshotError::Retry => Refusal::Gpu,
            SnapshotError::Unretired => Refusal::Unretired,
        })?);
        return Ok(REPLY_GPU);
    }
    let length = usize::try_from(dmabuf_bytes).map_err(|_| Refusal::Size)?;
    let mapping = sys::Mapping::read_only(dmabuf, length).map_err(|_| Refusal::Map)?;
    sys::dma_buf_sync(dmabuf, sys::SYNC_START_READ).map_err(|_| Refusal::Sync)?;
    let copied = copy_rects(request, &mapping, destination, chunk, streaming);
    let ended = sys::dma_buf_sync(dmabuf, sys::SYNC_END_READ).map_err(|_| Refusal::Sync);
    copied.and(ended).map(|()| REPLY_OK)
}

/// Each rectangle's rows from the mapping into the packed destination, in
/// `chunk`-sized passes. The request was checked, so every span is inside
/// both; a span that is not refuses rather than reads.
fn copy_rects(
    request: &Request,
    mapping: &sys::Mapping,
    destination: &File,
    chunk: &mut [u8],
    streaming: bool,
) -> Result<(), Refusal> {
    let to_usize = |value: u32| usize::try_from(value).map_err(|_| Refusal::Request);
    let row_bytes = request.row_bytes().ok_or(Refusal::Request)?;
    let (offset, stride) = (to_usize(request.offset)?, to_usize(request.stride)?);
    for rect in request.rects() {
        let left = to_usize(rect.x0)?.saturating_mul(wire::BYTES_PER_PIXEL);
        let width = rect.x1.checked_sub(rect.x0).ok_or(Refusal::Request)?;
        let span = to_usize(width)?.saturating_mul(wire::BYTES_PER_PIXEL);
        for y in to_usize(rect.y0)?..to_usize(rect.y1)? {
            let source = offset
                .checked_add(y.checked_mul(stride).ok_or(Refusal::Request)?)
                .and_then(|row| row.checked_add(left))
                .ok_or(Refusal::Request)?;
            let target = y
                .checked_mul(row_bytes)
                .and_then(|row| row.checked_add(left))
                .ok_or(Refusal::Request)?;
            let mut done = 0usize;
            while done < span {
                let take = (span - done).min(chunk.len());
                let buffer = chunk.get_mut(..take).ok_or(Refusal::Request)?;
                let from = source.checked_add(done).ok_or(Refusal::Request)?;
                if !mapping.read(from, buffer, streaming) {
                    return Err(Refusal::Request);
                }
                let to = target.checked_add(done).ok_or(Refusal::Request)?;
                let at = u64::try_from(to).map_err(|_| Refusal::Request)?;
                destination
                    .write_all_at(buffer, at)
                    .map_err(|_| Refusal::Write)?;
                done += take;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
    use super::*;
    use wire::{CopyRect, MAX_RECTS};

    /// A file standing in for a dmabuf's bytes: rows of `stride` bytes after
    /// `offset`, each pixel naming its own position.
    fn source(dir: &td_fs::TempDir, width: u32, height: u32, offset: u32, stride: u32) -> File {
        let mut bytes = vec![0xeeu8; (offset + stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let at = (offset + y * stride + x * 4) as usize;
                bytes[at..at + 4].copy_from_slice(&[x as u8, y as u8, 0x5a, 0xff]);
            }
        }
        let path = dir.path().join("source");
        File::create(&path).unwrap().write_all(&bytes).unwrap();
        File::open(&path).unwrap()
    }

    fn destination(dir: &td_fs::TempDir, bytes: usize) -> File {
        let path = dir.path().join("destination");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap();
        file.set_len(bytes as u64).unwrap();
        file
    }

    fn request(width: u32, height: u32, offset: u32, stride: u32, rects: &[CopyRect]) -> Request {
        let mut all = [CopyRect::default(); MAX_RECTS];
        all[..rects.len()].copy_from_slice(rects);
        Request {
            gpu: false,
            direct: false,
            width,
            height,
            offset,
            stride,
            count: rects.len() as u32,
            rects: all,
        }
    }

    /// The copy core over a mapping, streamed and not: only the requested
    /// rectangles reach the destination, at their packed positions, from an
    /// offset, padded stride whose rows start unaligned.
    #[test]
    fn rectangles_reach_the_destination_at_their_packed_positions() {
        let dir = td_fs::TempDir::new("td-dmabuf-copy-rects").unwrap();
        let (width, height, offset, stride) = (37u32, 9u32, 12u32, 37 * 4 + 20);
        let source = source(&dir, width, height, offset, stride);
        let length = source.metadata().unwrap().len() as usize;
        let mapping = sys::Mapping::read_only(&source, length).unwrap();
        let sse = std::arch::is_x86_feature_detected!("sse4.1");
        for (streaming, chunk_bytes) in [(false, 20), (sse, 20), (sse, CHUNK_BYTES)] {
            let destination = destination(&dir, (width * height * 4) as usize);
            let rects = [
                CopyRect {
                    x0: 3,
                    y0: 1,
                    x1: 30,
                    y1: 4,
                },
                CopyRect {
                    x0: 0,
                    y0: 8,
                    x1: 37,
                    y1: 9,
                },
            ];
            let mut chunk = vec![0u8; chunk_bytes];
            copy_rects(
                &request(width, height, offset, stride, &rects),
                &mapping,
                &destination,
                &mut chunk,
                streaming,
            )
            .unwrap();
            let mut copied = vec![0u8; (width * height * 4) as usize];
            destination.read_exact_at(&mut copied, 0).unwrap();
            for y in 0..height {
                for x in 0..width {
                    let inside = rects
                        .iter()
                        .any(|r| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1);
                    let at = ((y * width + x) * 4) as usize;
                    let expected = if inside {
                        [x as u8, y as u8, 0x5a, 0xff]
                    } else {
                        [0; 4]
                    };
                    assert_eq!(
                        copied[at..at + 4],
                        expected,
                        "{x},{y} streaming={streaming}"
                    );
                }
            }
        }
    }

    /// The source-level contract unsafe/td-dmabuf-copy.md records: `unsafe`
    /// only in `sys.rs`, one syscall instruction, the pinned calls and
    /// constants, one adoption site, one mapping construction, and no slice
    /// over the mapping.
    #[test]
    fn unsafe_stays_inside_the_recorded_boundary() {
        let sys = include_str!("sys.rs");
        let production = sys;
        for (name, source) in [
            ("main.rs", include_str!("main.rs")),
            ("filter.rs", include_str!("filter.rs")),
            ("wire.rs", include_str!("wire.rs")),
        ] {
            assert!(
                !source.contains(&["unsafe", " {"].concat())
                    && !source.contains(&["allow(unsafe", "_code)"].concat()),
                "{name} carries unsafe"
            );
        }
        assert_eq!(
            production
                .matches(["#![allow(unsafe", "_code)]"].concat().as_str())
                .count(),
            1
        );
        assert_eq!(production.matches("core::arch::asm!(").count(), 1);
        assert_eq!(production.matches("from_raw_fd(").count(), 1);
        assert_eq!(production.matches("from_raw_parts").count(), 0);
        assert_eq!(production.matches("\nconst SYS_").count(), 7, "seven calls");
        let block = ["unsafe", " {"].concat();
        assert_eq!(
            production.matches(block.as_str()).count(),
            8,
            "eight blocks"
        );
        assert_eq!(
            production
                .matches("syscall6(\n            SYS_MMAP,")
                .count(),
            1
        );
        for pinned in [
            "const SYS_WRITE: usize = 1;",
            "const SYS_MMAP: usize = 9;",
            "const SYS_MUNMAP: usize = 11;",
            "const SYS_IOCTL: usize = 16;",
            "const SYS_RECVMSG: usize = 47;",
            "const SYS_PRCTL: usize = 157;",
            "const SYS_SECCOMP: usize = 317;",
            "const PROT_READ: usize = 1;",
            "const MAP_SHARED: usize = 1;",
            "const DMA_BUF_IOCTL_SYNC: usize = 0x4008_6200;",
        ] {
            assert!(production.contains(pinned), "{pinned}");
        }
        assert_eq!(
            filter::DMA_BUF_IOCTL_SYNC as usize,
            0x4008_6200,
            "the filter admits the request sys.rs issues"
        );
        assert!(!production.contains("PROT_WRITE") && !production.contains("PROT_EXEC"));
    }

    #[test]
    fn a_read_outside_the_mapping_is_refused() {
        let dir = td_fs::TempDir::new("td-dmabuf-copy-bounds").unwrap();
        let source = source(&dir, 2, 2, 0, 8);
        let mapping = sys::Mapping::read_only(&source, 16).unwrap();
        let mut out = [0u8; 8];
        assert!(mapping.read(8, &mut out, false));
        assert!(!mapping.read(9, &mut out, false));
        assert!(!mapping.read(usize::MAX, &mut out, false));
    }
}
