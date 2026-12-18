//! The copy helper's request and reply, one definition for the helper that
//! reads them and the compositor that writes them (mounted there by path).
//!
//! A request is a fixed `REQUEST_BYTES` record sent with exactly two
//! descriptors: the client's dmabuf, then the compositor's destination
//! memfd. The reply is one byte indicating the successful path or a refusal.

/// Leads each CPU request, so a stray byte stream is refused at once.
pub const MAGIC: u32 = 0x7464_6331;
const GPU_MAGIC: u32 = 0x7464_6332;
const DIRECT_MAGIC: u32 = 0x7464_6333;
/// Rectangles one request copies: the compositor's damage roster.
pub const MAX_RECTS: usize = 16;
/// The record's size: six words, then the rectangles.
pub const REQUEST_BYTES: usize = 24 + MAX_RECTS * 16;
/// A copy that completed.
pub const REPLY_OK: u8 = 0;
pub const REPLY_GPU: u8 = 6;
/// Bytes per pixel of the two formats td composites, `XRGB8888` and
/// `ARGB8888`.
pub const BYTES_PER_PIXEL: usize = 4;

/// Why a copy was refused, as its reply byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// Geometry or rectangles that do not describe the buffer.
    Request = 1,
    /// The dmabuf or the destination is not the size the request needs.
    Size = 2,
    /// The dmabuf could not be mapped.
    Map = 3,
    /// `DMA_BUF_IOCTL_SYNC` refused, which a descriptor that is not a
    /// dma-buf does.
    Sync = 4,
    /// The destination could not be written.
    Write = 5,
    /// Discard this helper and retry through the CPU path.
    Gpu = 7,
    /// Never release a plane with a possible outstanding GPU read.
    Unretired = 8,
}

/// A half-open rectangle of buffer pixels, `x0..x1` by `y0..y1`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CopyRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

/// One copy: the dmabuf's linear layout (`offset` to its first row,
/// `stride` between rows) and the rectangles of it to copy into the
/// full-sized destination. CPU replies use frame coordinates. GPU replies
/// put one packed crop at offset zero or write it at frame coordinates
/// in a private GPU allocation when direct is set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub gpu: bool,
    pub direct: bool,
    pub width: u32,
    pub height: u32,
    pub offset: u32,
    pub stride: u32,
    pub count: u32,
    pub rects: [CopyRect; MAX_RECTS],
}

/// A single GPU read at the original stride, starting at the crop origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCrop {
    pub width: u16,
    pub height: u16,
    pub offset: u32,
}

impl Request {
    /// Page-rounded size and byte origin for the private GPU export.
    pub fn placement(&self) -> Option<(u64, u32)> {
        let [rect] = self.rects() else { return None };
        let size = u64::try_from(self.destination_bytes()?)
            .ok()?
            .checked_next_multiple_of(4096)?;
        let offset = rect
            .y0
            .checked_mul(self.width)?
            .checked_add(rect.x0)?
            .checked_mul(4)?;
        Some((size, offset))
    }

    pub fn gpu_crop(&self, plane_bytes: u64) -> Option<GpuCrop> {
        let [rect] = self.rects() else { return None };
        if self.width > 8192
            || self.height > 8192
            || !plane_bytes.is_multiple_of(4096)
            || plane_bytes > 32 * 1024 * 1024
            || !self.offset.is_multiple_of(4)
            || !self.stride.is_multiple_of(4)
        {
            return None;
        }
        let frame = self.destination_bytes()?;
        self.check(plane_bytes, u64::try_from(frame).ok()?).ok()?;
        let width = rect.x1.checked_sub(rect.x0)?;
        let height = rect.y1.checked_sub(rect.y0)?;
        // Keep 720p on the CPU, but include Firefox's 1325x745 video crop.
        if frame < 5 * 1024 * 1024 || width.checked_mul(height)? < 960_000 {
            return None;
        }
        let offset = self
            .offset
            .checked_add(rect.y0.checked_mul(self.stride)?)?
            .checked_add(rect.x0.checked_mul(4)?)?;
        Some(GpuCrop {
            width: u16::try_from(width).ok()?,
            height: u16::try_from(height).ok()?,
            offset,
        })
    }

    // The compositor's half: the helper only decodes.
    #[allow(dead_code)]
    pub fn encode(&self) -> [u8; REQUEST_BYTES] {
        let mut out = [0u8; REQUEST_BYTES];
        let words = [
            if !self.gpu {
                MAGIC
            } else if self.direct {
                DIRECT_MAGIC
            } else {
                GPU_MAGIC
            },
            self.width,
            self.height,
            self.offset,
            self.stride,
            self.count,
        ]
        .into_iter()
        .chain(
            self.rects
                .iter()
                .flat_map(|rect| [rect.x0, rect.y0, rect.x1, rect.y1]),
        );
        for (slot, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        out
    }

    /// The request a record carries, or `None` for one that does not lead
    /// with a known magic or names more rectangles than it holds.
    pub fn decode(bytes: &[u8; REQUEST_BYTES]) -> Option<Request> {
        let mut words = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word));
        let (gpu, direct) = match words.next()? {
            MAGIC => (false, false),
            GPU_MAGIC => (true, false),
            DIRECT_MAGIC => (true, true),
            _ => return None,
        };
        let (width, height, offset, stride, count) = (
            words.next()?,
            words.next()?,
            words.next()?,
            words.next()?,
            words.next()?,
        );
        if usize::try_from(count).ok()? > MAX_RECTS {
            return None;
        }
        let mut rects = [CopyRect::default(); MAX_RECTS];
        for rect in &mut rects {
            *rect = CopyRect {
                x0: words.next()?,
                y0: words.next()?,
                x1: words.next()?,
                y1: words.next()?,
            };
        }
        Some(Request {
            gpu,
            direct,
            width,
            height,
            offset,
            stride,
            count,
            rects,
        })
    }

    /// The rectangles in use.
    pub fn rects(&self) -> &[CopyRect] {
        let count = usize::try_from(self.count).unwrap_or(0);
        self.rects.get(..count).unwrap_or(&[])
    }

    /// Bytes in a packed destination row.
    pub fn row_bytes(&self) -> Option<usize> {
        usize::try_from(self.width)
            .ok()?
            .checked_mul(BYTES_PER_PIXEL)
    }

    /// The destination's exact size.
    pub fn destination_bytes(&self) -> Option<usize> {
        self.row_bytes()?
            .checked_mul(usize::try_from(self.height).ok()?)
    }

    /// Whether the request describes a buffer inside a dmabuf of
    /// `dmabuf_bytes` and a destination of `destination_bytes`: a non-zero
    /// size, a stride no narrower than a row, every row inside the dmabuf,
    /// the destination exactly packed, and each rectangle non-empty and
    /// inside the image.
    pub fn check(&self, dmabuf_bytes: u64, destination_bytes: u64) -> Result<(), Refusal> {
        if self.width == 0 || self.height == 0 || self.count == 0 {
            return Err(Refusal::Request);
        }
        let row = u64::try_from(self.row_bytes().ok_or(Refusal::Request)?)
            .map_err(|_| Refusal::Request)?;
        let stride = u64::from(self.stride);
        if stride < row {
            return Err(Refusal::Request);
        }
        let end = stride
            .checked_mul(u64::from(self.height) - 1)
            .and_then(|rows| rows.checked_add(row))
            .and_then(|span| span.checked_add(u64::from(self.offset)))
            .ok_or(Refusal::Request)?;
        if end > dmabuf_bytes {
            return Err(Refusal::Size);
        }
        let packed = u64::try_from(self.destination_bytes().ok_or(Refusal::Request)?)
            .map_err(|_| Refusal::Request)?;
        if packed != destination_bytes {
            return Err(Refusal::Size);
        }
        for rect in self.rects() {
            if rect.x0 >= rect.x1
                || rect.y0 >= rect.y1
                || rect.x1 > self.width
                || rect.y1 > self.height
            {
                return Err(Refusal::Request);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
    use super::*;

    fn request(rects: &[CopyRect]) -> Request {
        let mut all = [CopyRect::default(); MAX_RECTS];
        for (slot, rect) in all.iter_mut().zip(rects) {
            *slot = *rect;
        }
        Request {
            gpu: false,
            direct: false,
            width: 4,
            height: 3,
            offset: 8,
            stride: 20,
            count: u32::try_from(rects.len()).unwrap(),
            rects: all,
        }
    }

    const WHOLE: CopyRect = CopyRect {
        x0: 0,
        y0: 0,
        x1: 4,
        y1: 3,
    };

    #[test]
    fn a_video_crop_in_a_padded_plane_can_use_compute() {
        let rect = CopyRect {
            x0: 17,
            y0: 153,
            x1: 1358,
            y1: 907,
        };
        let frame = Request {
            width: 1916,
            height: 1152,
            stride: 7680,
            offset: 4096,
            ..request(&[rect])
        };
        let bytes = 4096 + 7680 * 1152;
        let direct = Request {
            gpu: true,
            direct: true,
            ..frame
        };
        assert_eq!(Request::decode(&direct.encode()), Some(direct));
        assert_eq!(
            direct.placement(),
            Some((
                (1916u64 * 1152 * 4).next_multiple_of(4096),
                (153 * 1916 + 17) * 4
            ))
        );
        assert_eq!(
            frame.gpu_crop(bytes),
            Some(GpuCrop {
                width: 1341,
                height: 754,
                offset: 4096 + 153 * 7680 + 17 * 4
            })
        );
        for bad in [
            CopyRect { x1: 1917, ..rect },
            CopyRect { y1: 1153, ..rect },
            CopyRect { x0: 1359, ..rect },
            CopyRect { y1: 154, ..rect },
            CopyRect {
                x1: 17 + 1280,
                y1: 153 + 720,
                ..rect
            },
        ] {
            let mut invalid = frame;
            invalid.rects[0] = bad;
            assert_eq!(invalid.gpu_crop(bytes), None);
        }
        let mut multiple = Request { count: 2, ..frame };
        multiple.rects[1] = CopyRect {
            x1: 1916,
            y1: 100,
            ..CopyRect::default()
        };
        assert_eq!(multiple.check(bytes, 1916 * 1152 * 4), Ok(()));
        assert!(multiple.gpu_crop(bytes).is_none());
        let mut boundary = frame;
        boundary.rects[0].x1 = 17 + 1325;
        boundary.rects[0].y1 = 153 + 745;
        assert!(boundary.gpu_crop(bytes).is_some());
        boundary.rects[0].x1 = 17 + 1000;
        boundary.rects[0].y1 = 153 + 960 - 1;
        assert!(boundary.gpu_crop(bytes).is_none());
        boundary.rects[0].y0 -= 1;
        assert!(boundary.gpu_crop(bytes).is_some());
        assert!(Request {
            offset: u32::MAX - 3,
            ..frame
        }
        .gpu_crop(bytes)
        .is_none());
    }

    #[test]
    fn compute_requires_aligned_storage_and_a_large_frame() {
        let mut frame = request(&[CopyRect {
            x1: 1280,
            y1: 1024,
            ..WHOLE
        }]);
        frame.width = 1280;
        frame.height = 1024;
        frame.stride = 5120;
        frame.gpu = true;
        assert_eq!(Request::decode(&frame.encode()), Some(frame));
        assert!(frame.gpu_crop(40 * 1024 * 1024).is_none());
        assert!(frame.gpu_crop(6 * 1024 * 1024 - 1).is_none());
        assert!(frame.gpu_crop(6 * 1024 * 1024).is_some());
        assert!(Request { offset: 1, ..frame }
            .gpu_crop(6 * 1024 * 1024)
            .is_none());
        assert!(Request {
            stride: 5121,
            ..frame
        }
        .gpu_crop(6 * 1024 * 1024)
        .is_none());
        frame.rects[0].y1 -= 1;
        assert!(frame.gpu_crop(6 * 1024 * 1024).is_some());
        frame.height -= 1;
        assert!(frame.gpu_crop(6 * 1024 * 1024).is_none());
    }

    #[test]
    fn a_request_survives_its_own_encoding() {
        let sent = request(&[
            WHOLE,
            CopyRect {
                x0: 1,
                y0: 1,
                x1: 2,
                y1: 2,
            },
        ]);
        assert_eq!(Request::decode(&sent.encode()), Some(sent));
        assert_eq!(Request::decode(&sent.encode()).unwrap().rects().len(), 2);
    }

    #[test]
    fn a_record_without_magic_or_with_too_many_rects_is_refused() {
        let mut bytes = request(&[WHOLE]).encode();
        bytes[0] ^= 1;
        assert_eq!(Request::decode(&bytes), None);
        let mut bytes = request(&[WHOLE]).encode();
        bytes[20..24].copy_from_slice(&17u32.to_le_bytes());
        assert_eq!(Request::decode(&bytes), None);
    }

    #[test]
    fn a_request_must_lie_inside_its_dmabuf_and_destination() {
        // Rows end at 8 + 20 * 2 + 16 = 64; the destination is 48.
        let fits = request(&[WHOLE]);
        assert_eq!(fits.check(64, 48), Ok(()));
        assert_eq!(fits.check(63, 48), Err(Refusal::Size));
        assert_eq!(fits.check(64, 47), Err(Refusal::Size));
        assert_eq!(fits.check(64, 49), Err(Refusal::Size));
        let narrow = Request { stride: 15, ..fits };
        assert_eq!(narrow.check(64, 48), Err(Refusal::Request));
        let outside = request(&[CopyRect { x1: 5, ..WHOLE }]);
        assert_eq!(outside.check(64, 48), Err(Refusal::Request));
        let empty = request(&[CopyRect { y1: 0, ..WHOLE }]);
        assert_eq!(empty.check(64, 48), Err(Refusal::Request));
        assert_eq!(request(&[]).check(64, 48), Err(Refusal::Request));
        let huge = Request {
            offset: u32::MAX,
            ..fits
        };
        assert_eq!(huge.check(u64::MAX, 48), Ok(()));
        assert_eq!(huge.check(64, 48), Err(Refusal::Size));
    }
}
