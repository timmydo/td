//! What the machine's processors did over a phase, from `/proc/stat`: idle
//! time there while commands wait to compile is room for more jobs.
use std::fmt;
use std::io::Read;

/// Milliseconds summed over every processor; `idle` includes waiting for
/// storage, when nothing could run either.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Processor {
    pub(super) idle: u64,
    pub(super) total: u64,
}

/// One count of `/proc/stat` in milliseconds: the kernel's `USER_HZ` is 100.
const TICK_MS: u64 = 10;

impl Processor {
    pub(super) fn read() -> Option<Self> {
        // The first line sums every processor's.
        let mut buf = [0; 512];
        let n = std::fs::File::open("/proc/stat")
            .ok()?
            .read(&mut buf)
            .ok()?;
        let text = buf.get(..n)?;
        let end = text.iter().position(|b| *b == b'\n')?;
        Self::parse(std::str::from_utf8(text.get(..end)?).ok()?)
    }

    /// user, nice, system, idle, iowait, irq, softirq and steal. The guest
    /// fields after them are counted in user and nice already.
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.strip_prefix("cpu ")?.split_ascii_whitespace();
        let (mut idle, mut total) = (0u64, 0u64);
        for at in 0..8 {
            let ms = fields.next()?.parse::<u64>().ok()?.checked_mul(TICK_MS)?;
            total = total.checked_add(ms)?;
            if matches!(at, 3 | 4) {
                idle = idle.checked_add(ms)?;
            }
        }
        Some(Self { idle, total })
    }

    pub(super) fn since(self, start: Self) -> Option<Self> {
        Some(Self {
            idle: self.idle.checked_sub(start.idle)?,
            total: self.total.checked_sub(start.total)?,
        })
    }
}

/// A phase's figure in the history, `null` where it was not measured.
pub(super) struct Json(pub(super) Option<Processor>);

impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(p) => write!(f, "{{\"idle_ms\":{},\"total_ms\":{}}}", p.idle, p.total),
            None => f.write_str("null"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_time_counts_storage_waits_and_no_guest_twice() {
        let start = Processor::parse("cpu  100 0 50 800 40 0 5 5 90 0").unwrap();
        assert_eq!(
            start,
            Processor {
                idle: 8400,
                total: 10_000
            }
        );
        let end = Processor::parse("cpu  300 0 50 900 40 0 5 5 290 0").unwrap();
        let span = end.since(start).unwrap();
        assert_eq!(
            Json(Some(span)).to_string(),
            r#"{"idle_ms":1000,"total_ms":3000}"#
        );
        assert_eq!(start.since(end), None, "a counter went back");
        assert_eq!(Json(None).to_string(), "null");
        for bad in [
            "",
            "cpu0 1 2 3 4 5 6 7 8",
            "cpu  1 2 3",
            "cpu  1 2 x 4 5 6 7 8",
        ] {
            assert_eq!(Processor::parse(bad), None, "{bad}");
        }
        assert!(Processor::read().is_some_and(|now| now.total >= now.idle && now.total > 0));
    }
}
