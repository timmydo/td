//! Direct and firmware framebuffers. Only visible RGB pixels leave the guest.
use crate::invalid;
use std::{
    fs::{self, File, Permissions},
    io::{self, Write},
    os::unix::{
        fs::{FileExt, PermissionsExt},
        net::UnixListener,
    },
    time::Duration,
};

pub(super) const WIDTH: usize = 1280;
pub(super) const HEIGHT: usize = 800;
pub(super) const RESERVATION: usize = 4 << 20;
const _: () = assert!(WIDTH * HEIGHT * 4 <= RESERVATION);

pub(super) fn base(memory: usize) -> io::Result<usize> {
    memory
        .checked_sub(RESERVATION)
        .ok_or_else(|| invalid("insufficient RAM for display"))
}

pub(super) type Mode = td_alloc::BudgetShared<std::sync::atomic::AtomicU32>;
pub(super) const MAX_WIDTH: usize = 2048;

pub(super) fn listen(
    endpoint: &crate::endpoint::Endpoint<'_>,
    ram: File,
    base: usize,
    mode: Option<Mode>,
) -> io::Result<()> {
    let path = endpoint.bind_path()?;
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    std::thread::Builder::new().spawn(move || {
        for client in listener.incoming() {
            match client {
                Ok(mut socket) => {
                    if socket
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .is_ok()
                    {
                        let (width, height) = mode.as_ref().map_or((WIDTH, HEIGHT), |state| {
                            let value = state.load(std::sync::atomic::Ordering::Acquire);
                            ((value >> 16) as usize, (value & 0xffff) as usize)
                        });
                        if width != 0 && height != 0 {
                            let _ = capture(&ram, base, width, height, &mut socket);
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })?;
    Ok(())
}

fn capture(
    ram: &File,
    base: usize,
    width: usize,
    height: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    if height == 0 || width == 0 || width > MAX_WIDTH || height > RESERVATION / 4 / width {
        return Err(invalid("display mode exceeds scanout"));
    }
    write!(out, "P6\n{width} {height}\n255\n")?;
    let mut source = [0; MAX_WIDTH * 4];
    let mut row = [0; MAX_WIDTH * 3];
    let source = source
        .get_mut(..width * 4)
        .ok_or_else(|| invalid("invalid display width"))?;
    let row = row
        .get_mut(..width * 3)
        .ok_or_else(|| invalid("invalid output width"))?;
    for y in 0..height {
        ram.read_exact_at(source, (base + y * width * 4) as u64)?;
        for ([blue, green, red, _], rgb) in source
            .as_chunks::<4>()
            .0
            .iter()
            .zip(row.as_chunks_mut::<3>().0)
        {
            *rgb = [*red, *green, *blue];
        }
        out.write_all(row)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ppm_contains_only_visible_rgb_in_scanline_order() -> io::Result<()> {
        let temp = td_fs::TempDir::new("td-vmm-screen")?;
        let file = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(temp.path().join("guest"))?;
        let start = 8192;
        let visible = WIDTH * HEIGHT * 4;
        file.set_len((start + RESERVATION) as u64)?;
        file.write_all_at(b"private", 0)?;
        file.write_all_at(&[3, 2, 1, 0xfe], start as u64)?;
        file.write_all_at(&[6, 5, 4, 0xfe], (start + visible - 4) as u64)?;
        file.write_all_at(b"padding", (start + visible) as u64)?;
        let mut out = Vec::new();
        capture(&file, start, WIDTH, HEIGHT, &mut out)?;
        let pixels = out
            .strip_prefix(b"P6\n1280 800\n255\n")
            .ok_or_else(|| invalid("missing PPM header"))?;
        assert_eq!(pixels.len(), WIDTH * HEIGHT * 3);
        assert!(pixels.starts_with(&[1, 2, 3]) && pixels.ends_with(&[4, 5, 6]));
        assert_eq!(pixels.iter().filter(|byte| **byte != 0).count(), 6);
        file.set_len((start + visible - 1) as u64)?;
        assert_eq!(
            capture(&file, start, WIDTH, HEIGHT, &mut io::sink())
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );
        Ok(())
    }
}
