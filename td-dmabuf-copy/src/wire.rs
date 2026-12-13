//! The copy helper's request and reply, one definition for the helper that
//! reads them and the compositor that writes them (mounted there by path).
//!
//! A request is a fixed `REQUEST_BYTES` record sent with exactly two
//! descriptors: the client's dmabuf, then the compositor's destination
//! memfd. The reply is one byte, `REPLY_OK` or a `Refusal`.

/// Leads every request, so a stray byte stream is refused at once.
pub const MAGIC: u32 = 0x7464_6331;
/// Rectangles one request copies: the compositor's damage roster.
pub const MAX_RECTS: usize = 16;
/// The record's size: six words, then the rectangles.
pub const REQUEST_BYTES: usize = 24 + MAX_RECTS * 16;
/// A copy that completed.
pub const REPLY_OK: u8 = 0;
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
/// destination, which is packed `width * 4` bytes a row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub width: u32,
    pub height: u32,
    pub offset: u32,
    pub stride: u32,
    pub count: u32,
    pub rects: [CopyRect; MAX_RECTS],
}

impl Request {
    // The compositor's half: the helper only decodes.
    #[allow(dead_code)]
    pub fn encode(&self) -> [u8; REQUEST_BYTES] {
        let mut out = [0u8; REQUEST_BYTES];
        let words = [
            MAGIC,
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
    /// with `MAGIC` or names more rectangles than it holds.
    pub fn decode(bytes: &[u8; REQUEST_BYTES]) -> Option<Request> {
        let mut words = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word));
        if words.next()? != MAGIC {
            return None;
        }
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
