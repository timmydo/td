//! The Wayland wire format the probe speaks: a message is the object id,
//! then its size in bytes and opcode in one word, then its arguments, each
//! a native 32-bit word or a length-prefixed string or array padded to a
//! word. Requests are built in a fixed buffer and events read from one.

/// A message header: the object id and the size-and-opcode word.
pub const HEADER: usize = 8;
/// The largest message libwayland sends or reads.
pub const MAX_MESSAGE: usize = 4096;
/// The largest request the probe builds: a bind's interface name is the
/// longest argument it sends.
const REQUEST_BYTES: usize = 256;

/// A word-aligned length.
fn padded(length: usize) -> Option<usize> {
    length.checked_add(3).map(|length| length & !3)
}

/// One request, built argument by argument. A request that would not fit
/// is remembered as overflowed and `finish` refuses it.
pub struct Request {
    bytes: [u8; REQUEST_BYTES],
    len: usize,
    overflowed: bool,
}

impl Request {
    pub fn new(object: u32, opcode: u16) -> Request {
        let mut request = Request {
            bytes: [0; REQUEST_BYTES],
            len: 0,
            overflowed: false,
        };
        request.put(&object.to_ne_bytes());
        request.put(&u32::from(opcode).to_ne_bytes());
        request
    }

    fn put(&mut self, data: &[u8]) {
        let Some(end) = self.len.checked_add(data.len()) else {
            self.overflowed = true;
            return;
        };
        match self.bytes.get_mut(self.len..end) {
            Some(slot) => {
                slot.copy_from_slice(data);
                self.len = end;
            }
            None => self.overflowed = true,
        }
    }

    pub fn uint(mut self, value: u32) -> Request {
        self.put(&value.to_ne_bytes());
        self
    }

    pub fn int(mut self, value: i32) -> Request {
        self.put(&value.to_ne_bytes());
        self
    }

    /// A string: its length counting the terminating NUL, its bytes, the
    /// NUL, and zero padding to a word.
    pub fn string(mut self, text: &str) -> Request {
        let Some(length) = text
            .len()
            .checked_add(1)
            .and_then(|length| u32::try_from(length).ok())
        else {
            self.overflowed = true;
            return self;
        };
        self.put(&length.to_ne_bytes());
        self.put(text.as_bytes());
        let pad = padded(text.len().saturating_add(1)).map_or(0, |all| all - text.len());
        for _ in 0..pad {
            self.put(&[0]);
        }
        self
    }

    /// The finished message, its size written into the header; `None` for
    /// one that overflowed.
    pub fn finish(&mut self) -> Option<&[u8]> {
        if self.overflowed {
            return None;
        }
        let size = u32::try_from(self.len).ok()?;
        let word = self.bytes.get(4..8)?.first_chunk::<4>()?;
        let opcode = u32::from_ne_bytes(*word) & 0xffff;
        self.bytes
            .get_mut(4..8)?
            .copy_from_slice(&((size << 16) | opcode).to_ne_bytes());
        self.bytes.get(..self.len)
    }
}

/// An event's header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub object: u32,
    pub opcode: u16,
    /// The whole message, header included.
    pub size: usize,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_ne_bytes(*bytes.get(at..end)?.first_chunk::<4>()?))
}

/// The header at the start of `bytes`, if a whole one is there and it
/// names a size a message can have: at least a header, a whole number of
/// words, and no more than libwayland's largest.
pub fn header(bytes: &[u8]) -> Option<Header> {
    let object = word(bytes, 0)?;
    let size_opcode = word(bytes, 4)?;
    let size = usize::try_from(size_opcode >> 16).ok()?;
    if size < HEADER || size % 4 != 0 || size > MAX_MESSAGE {
        return None;
    }
    Some(Header {
        object,
        opcode: (size_opcode & 0xffff) as u16,
        size,
    })
}

/// An event's arguments, read in order.
pub struct Args<'a> {
    body: &'a [u8],
}

impl<'a> Args<'a> {
    pub fn new(body: &'a [u8]) -> Args<'a> {
        Args { body }
    }

    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let body = self.body;
        let taken = body.get(..length)?;
        let skip = padded(length)?;
        self.body = body.get(skip..)?;
        Some(taken)
    }

    pub fn uint(&mut self) -> Option<u32> {
        Some(u32::from_ne_bytes(*self.take(4)?.first_chunk::<4>()?))
    }

    /// A string, without its NUL; `None` for a missing NUL, invalid UTF-8
    /// or a body too short. A null string reads as empty.
    pub fn string(&mut self) -> Option<&'a str> {
        let length = usize::try_from(self.uint()?).ok()?;
        if length == 0 {
            return Some("");
        }
        let (text, nul) = self.take(length)?.split_last_chunk::<1>()?;
        if *nul != [0] {
            return None;
        }
        std::str::from_utf8(text).ok()
    }

    pub fn array(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.uint()?).ok()?;
        self.take(length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_its_header_and_word_aligned_arguments() {
        let mut bind = Request::new(2, 0)
            .uint(7)
            .string("wl_compositor")
            .uint(4)
            .uint(5);
        let bytes = bind.finish().unwrap();
        // header, name, string (length word + 14 bytes padded to 16),
        // version, new id.
        assert_eq!(bytes.len(), 8 + 4 + 4 + 16 + 4 + 4);
        assert_eq!(&bytes[..4], &2u32.to_ne_bytes());
        assert_eq!(&bytes[4..8], &(40u32 << 16).to_ne_bytes());
        assert_eq!(&bytes[12..16], &14u32.to_ne_bytes());
        assert_eq!(&bytes[16..30], b"wl_compositor\0");
        assert_eq!(&bytes[30..32], &[0, 0]);
        let parsed = header(bytes).unwrap();
        assert_eq!((parsed.object, parsed.opcode, parsed.size), (2, 0, 40));
        // A string whose NUL ends a word takes no padding.
        let mut three = Request::new(9, 3).string("abc");
        assert_eq!(three.finish().unwrap().len(), 8 + 4 + 4);
        // The opcode survives the size being written over it.
        let mut commit = Request::new(10, 6);
        let bytes = commit.finish().unwrap();
        assert_eq!(header(bytes).unwrap().opcode, 6);
    }

    #[test]
    fn an_oversized_request_is_refused_rather_than_cut() {
        let long = "x".repeat(REQUEST_BYTES);
        assert!(Request::new(1, 0).string(&long).finish().is_none());
        let mut many = Request::new(1, 0);
        for value in 0..64 {
            many = many.uint(value);
        }
        assert!(many.finish().is_none());
    }

    #[test]
    fn events_read_back_what_requests_write() {
        let mut global = Request::new(2, 0)
            .uint(12)
            .string("zwp_linux_dmabuf_v1")
            .uint(4);
        let bytes = global.finish().unwrap().to_vec();
        let parsed = header(&bytes).unwrap();
        let mut args = Args::new(&bytes[HEADER..parsed.size]);
        assert_eq!(args.uint(), Some(12));
        assert_eq!(args.string(), Some("zwp_linux_dmabuf_v1"));
        assert_eq!(args.uint(), Some(4));
        assert_eq!(args.uint(), None);
        // An array: its length, then its bytes padded to a word.
        let mut body = Vec::new();
        body.extend_from_slice(&5u32.to_ne_bytes());
        body.extend_from_slice(&[1, 2, 3, 4, 5, 0, 0, 0]);
        body.extend_from_slice(&(-3i32).to_ne_bytes());
        let mut args = Args::new(&body);
        assert_eq!(args.array(), Some(&[1u8, 2, 3, 4, 5][..]));
        assert_eq!(args.uint(), Some((-3i32) as u32));
    }

    #[test]
    fn malformed_events_are_refused() {
        // Too short for a header, a size below one, unaligned, oversized.
        assert_eq!(header(&[0; 7]), None);
        for size in [4u32, 10, 4100] {
            let mut bytes = 1u32.to_ne_bytes().to_vec();
            bytes.extend_from_slice(&(size << 16).to_ne_bytes());
            assert_eq!(header(&bytes), None, "{size}");
        }
        // A string without its NUL, one longer than the body, bad UTF-8.
        let mut body = 3u32.to_ne_bytes().to_vec();
        body.extend_from_slice(b"abc\0");
        assert_eq!(Args::new(&body).string(), None);
        let mut body = 9u32.to_ne_bytes().to_vec();
        body.extend_from_slice(b"abc\0");
        assert_eq!(Args::new(&body).string(), None);
        let mut body = 2u32.to_ne_bytes().to_vec();
        body.extend_from_slice(&[0xff, 0, 0, 0]);
        assert_eq!(Args::new(&body).string(), None);
        // A null string reads as empty.
        assert_eq!(Args::new(&0u32.to_ne_bytes()).string(), Some(""));
    }
}
