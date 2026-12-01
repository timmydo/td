//! The server's log: lines to stderr, each formatted into a fixed
//! buffer and cut at 255 bytes, at most 32 a second; lines past that
//! are counted and the count reported with the next line let through.
//! Nothing is logged per request.

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::sync::Mutex;
use std::time::Instant;

const LINE: usize = 256;
const PER_SECOND: u32 = 32;

pub struct Log {
    start: Instant,
    window: Mutex<(u64, u32, u64)>,
}

struct Line {
    buf: [u8; LINE],
    len: usize,
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len + 1 >= LINE {
                break;
            }
            if let Some(d) = self.buf.get_mut(self.len) {
                *d = if b == b'\n' { b' ' } else { b };
                self.len += 1;
            }
        }
        Ok(())
    }
}

impl Default for Log {
    fn default() -> Self {
        Self::new()
    }
}

impl Log {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            window: Mutex::new((0, 0, 0)),
        }
    }

    pub fn line(&self, args: fmt::Arguments<'_>) {
        let second = self.start.elapsed().as_secs();
        let dropped = {
            let mut w = match self.window.lock() {
                Ok(w) => w,
                Err(p) => p.into_inner(),
            };
            if w.0 != second {
                *w = (second, 0, w.2);
            }
            if w.1 >= PER_SECOND {
                w.2 = w.2.saturating_add(1);
                return;
            }
            w.1 += 1;
            std::mem::take(&mut w.2)
        };
        let mut l = Line {
            buf: [0; LINE],
            len: 0,
        };
        let _ = l.write_str("td-db-server: ");
        let _ = l.write_fmt(args);
        if dropped > 0 {
            let _ = write!(l, " ({dropped} lines dropped)");
        }
        if let Some(d) = l.buf.get_mut(l.len) {
            *d = b'\n';
            l.len += 1;
        }
        let _ = std::io::stderr().write_all(l.buf.get(..l.len).unwrap_or_default());
    }
}
