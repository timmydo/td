//! One bounded P6 capture per connection, including the terminating EOF.
use crate::{error, Result};
use std::{
    fs,
    io::{self, Read},
    os::unix::{fs::MetadataExt, net::UnixStream},
    sync::Mutex,
    time::{Duration, Instant},
};
use td_alloc::{Budget, BudgetShared, Buffer};
use td_fs::SocketPath;
use td_ui::wayland::Waker;

const PIXELS: usize = 1 << 20;
const HEADER: usize = 24;
const INTERVAL: Duration = Duration::from_millis(40);
const DEADLINE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Image {
    width: usize,
    height: usize,
    offset: usize,
}

fn parse(bytes: &[u8]) -> Option<Image> {
    let prefix = bytes
        .get(..bytes.len().min(HEADER))?
        .strip_prefix(b"P6\n")?;
    let end = prefix.iter().position(|&b| b == b'\n')?;
    let dims = std::str::from_utf8(prefix.get(..end)?).ok()?;
    let (w, h) = dims.split_once(' ')?;
    let number = |s: &str| {
        if s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse::<u16>().ok().map(usize::from)
    };
    let (width, height) = (number(w)?, number(h)?);
    let rgb = bytes.get(4 + end..)?.strip_prefix(b"255\n")?;
    (width <= 2048 && width * height <= PIXELS && rgb.len() == width * height * 3).then_some(
        Image {
            width,
            height,
            offset: bytes.len() - rgb.len(),
        },
    )
}

struct Frame {
    bytes: Buffer<u8>,
    used: usize,
    image: Option<Image>,
}

impl Frame {
    fn new(budget: &Budget) -> Result<Self> {
        Ok(Self {
            bytes: Buffer::filled(budget, PIXELS * 3 + HEADER + 1, 0).map_err(|_| String::new())?,
            used: 0,
            image: None,
        })
    }

    fn read(&mut self, mut stream: UnixStream, end: Instant) -> io::Result<()> {
        let mut used = 0;
        loop {
            let remaining = end
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?;
            stream.set_read_timeout(Some(remaining))?;
            let tail = self
                .bytes
                .get_mut(used..)
                .filter(|b| !b.is_empty())
                .ok_or(io::ErrorKind::InvalidData)?;
            match stream.read(tail) {
                Ok(0) => break,
                Ok(n) => used += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.used = used;
        self.image = if used == 0 {
            // Firmware has not enabled a supported mode.
            None
        } else {
            Some(
                self.bytes
                    .get(..used)
                    .and_then(parse)
                    .ok_or(io::ErrorKind::InvalidData)?,
            )
        };
        Ok(())
    }
}

/// The same nearest-neighbour transform locates both pixels and clicks.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct View {
    image: Image,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

fn sample(at: usize, drawn: usize, source: usize) -> usize {
    if drawn == 1 {
        source / 2
    } else {
        (at * (source - 1) + (drawn - 1) / 2) / (drawn - 1)
    }
}

impl View {
    fn fit(image: Image, (w, h): (usize, usize)) -> Self {
        let width = w.min(h * image.width / image.height).max(1);
        let height = h.min(w * image.height / image.width).max(1);
        Self {
            image,
            left: (w - width) / 2,
            top: (h - height) / 2,
            width,
            height,
        }
    }

    pub fn point(self, (x, y): (i32, i32)) -> Option<[u16; 2]> {
        let axis = |fixed: i32, start, drawn, source| {
            let at = (usize::try_from(fixed).ok()? / 256).checked_sub(start)?;
            if at >= drawn {
                return None;
            }
            // td-compositor rounds normalized coordinates times the extent.
            let pixel = sample(at, drawn, source);
            u16::try_from((pixel * 32767 + source / 2) / source).ok()
        };
        Some([
            axis(x, self.left, self.width, self.image.width)?,
            axis(y, self.top, self.height, self.image.height)?,
        ])
    }

    fn paint(&self, rgb: &[u8], dst: &mut [u8], stride: usize) -> Result<()> {
        for (y, row) in dst
            .chunks_exact_mut(stride)
            .skip(self.top)
            .take(self.height)
            .enumerate()
        {
            let start = sample(y, self.height, self.image.height) * self.image.width * 3;
            let src = rgb
                .get(start..start + self.image.width * 3)
                .ok_or_else(String::new)?
                .as_chunks::<3>()
                .0;
            for (x, pixel) in row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .skip(self.left)
                .take(self.width)
                .enumerate()
            {
                let &[r, g, b] = src
                    .get(sample(x, self.width, self.image.width))
                    .ok_or_else(String::new)?;
                *pixel = [b, g, r, 0xff];
            }
        }
        Ok(())
    }
}

pub struct Screen {
    frame: Frame,
    pub dirty: bool,
    pub ended: Option<Result<()>>,
}

impl Screen {
    pub fn paint(&self, window: (usize, usize), pixels: &mut [u8]) -> Result<Option<View>> {
        pixels.fill(0);
        let Some(image) = self.frame.image else {
            return Ok(None);
        };
        let view = View::fit(image, window);
        view.paint(
            self.frame
                .bytes
                .get(image.offset..self.frame.used)
                .ok_or_else(String::new)?,
            pixels,
            window.0 * 4,
        )?;
        Ok(Some(view))
    }

    fn publish(&mut self, next: &mut Frame) -> bool {
        if self.frame.bytes.get(..self.frame.used) == next.bytes.get(..next.used) {
            return false;
        }
        std::mem::swap(&mut self.frame, next);
        self.dirty = true;
        true
    }
}

pub type Shared = BudgetShared<Mutex<Screen>>;

fn identity(path: SocketPath) -> io::Result<(u64, u64)> {
    td_fs::check_private_socket(path.as_path())?;
    let meta = fs::symlink_metadata(path.as_path())?;
    Ok((meta.dev(), meta.ino()))
}

pub fn start(budget: &Budget, path: SocketPath, wake: Waker) -> Result<Shared> {
    let expected = identity(path).map_err(|e| error("screen socket", e))?;
    let mut next = Frame::new(budget)?;
    let shared = BudgetShared::new(
        budget,
        Mutex::new(Screen {
            frame: Frame::new(budget)?,
            dirty: true,
            ended: None,
        }),
    )
    .map_err(|_| String::new())?;
    let output = shared.try_clone().map_err(|_| String::new())?;
    std::thread::Builder::new()
        .spawn(move || {
            let mut attached = false;
            let result = loop {
                let end = Instant::now() + DEADLINE;
                let connection = identity(path).and_then(|id| {
                    if id != expected {
                        return Err(io::ErrorKind::ConnectionRefused.into());
                    }
                    td_fs::unix_connect_until(path.as_path(), end)
                });
                let stream = match connection {
                    Ok(stream) => stream,
                    Err(e)
                        if attached
                            && matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                            ) =>
                    {
                        break Ok(())
                    }
                    Err(e) => break Err(error("connect screen", e)),
                };
                if let Err(e) = next.read(stream, end) {
                    break Err(error("read screen", e));
                }
                attached = true;
                let Ok(mut slot) = output.lock() else { return };
                let changed = slot.publish(&mut next);
                drop(slot);
                if changed && wake.wake().is_err() {
                    return;
                }
                std::thread::sleep(INTERVAL);
            };
            if let Ok(mut slot) = output.lock() {
                slot.ended = Some(result);
                let _ = wake.wake();
            }
        })
        .map_err(|e| error("start screen reader", e))?;
    Ok(shared)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn exact_capture_only() {
        let frame = b"P6\n1 1\n255\n\x00\n\xff";
        assert_eq!(
            parse(frame),
            Some(Image {
                width: 1,
                height: 1,
                offset: 11
            })
        );
        for cut in 0..frame.len() {
            assert_eq!(parse(&frame[..cut]), None);
        }
        for bad in [
            &b"P6\n1 1\n255\nabcd"[..],
            b"P6\n1 1\n254\nabc",
            b"P6\n0 1\n255\n",
            b"P6\n1 +1\n255\nabc",
            b"P6\n01 1\n255\nabc",
            b"P3\n1 1\n255\nabc",
        ] {
            assert_eq!(parse(bad), None);
        }
        for (w, h, ok) in [
            (2048, 512, true),
            (1024, 1024, true),
            (1280, 800, true),
            (2049, 1, false),
            (1024, 1025, false),
        ] {
            let mut data = format!("P6\n{w} {h}\n255\n").into_bytes();
            data.resize(data.len() + 3 * w * h, 0);
            assert_eq!(parse(&data).is_some(), ok);
        }
    }

    #[test]
    fn missing_mode_and_unchanged_frames_never_leave_stale_pixels() {
        let budget = Budget::new(7 << 20).unwrap();
        let mut next = Frame::new(&budget).unwrap();
        let mut screen = Screen {
            frame: Frame::new(&budget).unwrap(),
            dirty: false,
            ended: None,
        };
        let mut pixels = [0u8; 4 * 4 * 4];
        for (bytes, changed) in [
            (&b"P6\n2 1\n255\n\x01\x02\x03\x04\x05\x06"[..], true),
            (b"P6\n2 1\n255\n\x01\x02\x03\x04\x05\x06", false),
            (b"", true),
        ] {
            let (a, mut b) = UnixStream::pair().unwrap();
            b.write_all(bytes).unwrap();
            drop(b);
            next.read(a, Instant::now() + DEADLINE).unwrap();
            assert_eq!(screen.publish(&mut next), changed);
            assert_eq!(screen.dirty, changed);
            screen.dirty = false;
            let view = screen.paint((4, 4), &mut pixels).unwrap();
            if bytes.is_empty() {
                assert!(view.is_none());
                assert_eq!(pixels, [0; 64]);
            } else {
                let view = view.unwrap();
                assert_eq!(&pixels[..16], &[0; 16]);
                assert_eq!(&pixels[16..20], &[3, 2, 1, 255]);
                assert_eq!(&pixels[44..48], &[6, 5, 4, 255]);
                assert_eq!(view.point((0, 255)), None);
                assert_eq!(view.point((-1, 256)), None);
                assert_eq!(view.point((512, 256)), Some([16384, 0]));
                assert_eq!(view.point((1024, 256)), None);
            }
        }
    }

    #[test]
    fn scaled_clicks_recover_the_displayed_pixel_at_both_edges_and_between() {
        let image = Image {
            width: 1280,
            height: 800,
            offset: 0,
        };
        for window in [(799, 591), (1920, 1080), (1, 1), (1280, 800)] {
            let view = View::fit(image, window);
            for x in 0..view.width {
                let [raw, _] = view
                    .point((((x + view.left) * 256) as i32, (view.top * 256) as i32))
                    .unwrap();
                let pixel = (usize::from(raw) * 1280 + 16383) / 32767;
                assert_eq!(pixel, sample(x, view.width, 1280));
                if view.width > 1 && x + 1 == view.width {
                    assert_eq!(pixel, 1279);
                }
            }
        }
    }

    #[test]
    fn one_deadline_includes_eof_and_buffer_refusal_is_recoverable() {
        let budget = Budget::with_reservation_limit(7 << 20, 0).unwrap();
        assert!(Frame::new(&budget).is_err());
        let mut next = Frame::new(&Budget::new(7 << 20).unwrap()).unwrap();
        let (a, mut b) = UnixStream::pair().unwrap();
        b.write_all(b"P6\n1 1\n255\nabc").unwrap();
        let err = next
            .read(a, Instant::now() + Duration::from_millis(30))
            .unwrap_err();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    }
}
