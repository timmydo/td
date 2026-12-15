//! Bounded HTML for public browsing and private review.
use td_alloc::{format_into, Reservations};
use td_git::pack::Error;

pub(crate) const MAX_PAGE: usize = 2 << 20;

pub(crate) struct Page<'a, A> {
    pub(crate) admission: &'a A,
    pub(crate) body: Vec<u8>,
    pub(crate) tip: &'a str,
}

pub(crate) type Render = Result<(), Error>;

impl<A: Reservations> Page<'_, A> {
    pub(crate) fn add(&mut self, bytes: &[u8]) -> Render {
        if self.body.len().saturating_add(bytes.len()) > MAX_PAGE {
            return Err(Error::Limit);
        }
        td_alloc::extend_from_slice_in(self.admission, &mut self.body, bytes)?;
        Ok(())
    }

    pub(crate) fn text(&mut self, text: &str) -> Render {
        self.add(text.as_bytes())
    }

    pub(crate) fn escape(&mut self, bytes: &[u8], source: bool) -> Render {
        let utf8 = std::str::from_utf8(bytes).is_ok();
        let mut start = 0;
        for (i, &c) in bytes.iter().enumerate() {
            let mut buf = [0; 4];
            let entity = match c {
                b'<' => "&lt;",
                b'>' => "&gt;",
                b'&' => "&amp;",
                b'"' => "&quot;",
                b'\'' => "&#39;",
                b'\r' if source && bytes.get(i + 1) == Some(&b'\n') => "",
                b'\n' | b'\t' if source => continue,
                b'\\' if !source => "\\\\",
                _ if c.is_ascii_control() || (!utf8 && !c.is_ascii()) => {
                    format_into(&mut buf, format_args!("\\x{c:02x}")).map_err(|_| Error::Limit)?
                }
                _ => continue,
            };
            self.add(bytes.get(start..i).ok_or(Error::Limit)?)?;
            self.text(entity)?;
            start = i + 1;
        }
        self.add(bytes.get(start..).ok_or(Error::Limit)?)
    }

    pub(crate) fn markup(&mut self, args: std::fmt::Arguments<'_>) -> Render {
        let mut buf = [0; 1024];
        self.text(format_into(&mut buf, args).map_err(|_| Error::Limit)?)
    }
}
