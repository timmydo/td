//! Why the probe stopped: a fixed sentence and, when the system said why,
//! its error number. Nothing here allocates, so a failure can always be
//! reported.

use std::fmt;
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fail {
    what: &'static str,
    errno: Option<i32>,
    value: Option<u64>,
}

pub type Res<T> = Result<T, Fail>;

impl Fail {
    pub const fn new(what: &'static str) -> Fail {
        Fail {
            what,
            errno: None,
            value: None,
        }
    }

    pub fn io(what: &'static str, error: &io::Error) -> Fail {
        Fail {
            what,
            errno: error.raw_os_error(),
            value: None,
        }
    }

    /// Whether a write found the compositor had closed the connection
    /// (`EPIPE`, `ECONNRESET`): the answer a client it ended gets.
    pub fn is_closed(&self) -> bool {
        matches!(self.errno, Some(32 | 104))
    }

    /// The same, carrying the number that was wrong.
    pub const fn with(what: &'static str, value: u64) -> Fail {
        Fail {
            what,
            errno: None,
            value: Some(value),
        }
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.what)?;
        if let Some(value) = self.value {
            write!(out, " ({value})")?;
        }
        if let Some(errno) = self.errno {
            write!(out, " (errno {errno})")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_says_what_and_why() {
        assert_eq!(Fail::new("no vgem").to_string(), "no vgem");
        assert_eq!(Fail::with("held", 3).to_string(), "held (3)");
        let error = io::Error::from_raw_os_error(13);
        assert_eq!(
            Fail::io("open the render node", &error).to_string(),
            "open the render node (errno 13)"
        );
        // Only a closed connection's errors read as closed.
        for (errno, closed) in [(32, true), (104, true), (13, false), (11, false)] {
            let error = io::Error::from_raw_os_error(errno);
            assert_eq!(Fail::io("send", &error).is_closed(), closed, "{errno}");
        }
        assert!(!Fail::new("x").is_closed());
    }
}
