//! What failed, for the end of a failed check's output. A report keeps
//! only the last of a long output, and a command that failed early is
//! gone from it.
use super::*;

/// The longest line read for a failed test's name.
const LINE: usize = 256;
/// The bytes of names kept, each with a line break.
const NAMES: usize = 4096;
/// The longest summary.
pub(super) const SUMMARY: usize = 16 * 1024;

/// What stands before the names, each after two spaces.
pub(in crate::repository::integrate) const HEADING: &str = "Tests the output names as failed:";
pub(in crate::repository::integrate) const MORE: &str = "and more";

/// The failed tests an output names, each once, in the order they came.
pub(super) struct Failures {
    line: [u8; LINE],
    used: usize,
    names: [u8; NAMES],
    kept: usize,
    more: bool,
}

impl Failures {
    pub(super) const fn new() -> Self {
        Self {
            line: [0; LINE],
            used: 0,
            names: [0; NAMES],
            kept: 0,
            more: false,
        }
    }

    /// Read the next part of the output. Once a name found no room the
    /// rest is not read: the names stay the first ones, in order.
    pub(super) fn read(&mut self, part: &[u8]) {
        for &byte in part {
            if self.more {
                return;
            }
            if byte == b'\n' {
                self.end_line();
                self.used = 0;
                continue;
            }
            if let Some(slot) = self.line.get_mut(self.used) {
                *slot = byte;
            }
            self.used = self.used.saturating_add(1);
        }
    }

    fn end_line(&mut self) {
        // None for a line longer than the buffer.
        let Some(name) = self
            .line
            .get(..self.used)
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .and_then(|line| line.strip_prefix(b"test "))
            .and_then(|line| line.strip_suffix(b" ... FAILED"))
            .filter(|name| !name.is_empty())
        else {
            return;
        };
        if kept(&self.names, self.kept).any(|known| known == name) {
            return;
        }
        let end = self.kept + name.len();
        match self.names.get_mut(self.kept..=end) {
            Some(slot) => {
                if let Some((last, text)) = slot.split_last_mut() {
                    text.copy_from_slice(name);
                    *last = b'\n';
                }
                self.kept = end + 1;
            }
            None => self.more = true,
        }
    }

    /// The summary, in `buf`: each check the builder's manifest records as
    /// failed, then the tests. Cut where `buf` ends, and empty where there
    /// is neither.
    pub(super) fn summary<'a>(&self, manifest: &[u8], buf: &'a mut [u8]) -> &'a [u8] {
        let size = buf.len();
        let mut out = &mut *buf;
        // The only error is a full buffer.
        let _ = self.write(manifest, &mut out);
        let left = out.len();
        buf.get(..size - left).unwrap_or_default()
    }

    fn write(&self, manifest: &[u8], out: &mut impl Write) -> io::Result<()> {
        let failed = || manifest::entries(manifest).filter(|e| e.answer == "fail");
        let omitted = manifest::omitted(manifest);
        if self.kept == 0 && omitted == 0 && failed().next().is_none() {
            return Ok(());
        }
        writeln!(out, "\n================ What failed ================")?;
        if omitted > 0 {
            writeln!(
                out,
                "{omitted} answers are missing from the run's manifest. A step that failed can be one of them."
            )?;
        }
        for entry in failed() {
            writeln!(out, "{}: {}", entry.kind, entry.name)?;
        }
        if self.kept == 0 {
            return Ok(());
        }
        // A check's own fixtures can print such a line and pass.
        writeln!(out, "{HEADING}")?;
        for name in kept(&self.names, self.kept) {
            out.write_all(b"  ")?;
            out.write_all(name)?;
            out.write_all(b"\n")?;
        }
        if self.more {
            writeln!(out, "  {MORE}")?;
        }
        Ok(())
    }
}

fn kept(names: &[u8], used: usize) -> impl Iterator<Item = &[u8]> {
    names
        .get(..used)
        .unwrap_or_default()
        .split(|&b| b == b'\n')
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &[u8] = b"td-ready-manifest 1\ntree a\n\
preflight\tcargo-test\tfail\t-\t60000\t-\tthis\n\
cargo\tcargo test a\tpass\tk\t4\t-\tthis\n\
cargo\tcargo test --workspace\tfail\tk\t4\t-\tthis\nend 3 0\n";

    fn summary(output: &[u8], manifest: &[u8], size: usize) -> Vec<u8> {
        // One byte at a time and whole read the same.
        let mut bytes = Failures::new();
        output.chunks(1).for_each(|part| bytes.read(part));
        let mut whole = Failures::new();
        whole.read(output);
        let (mut a, mut b) = (vec![0; size], vec![0; size]);
        let text = bytes.summary(manifest, &mut a);
        assert_eq!(text, whole.summary(manifest, &mut b));
        text.to_vec()
    }

    #[test]
    fn a_failed_command_and_its_tests_are_named_once() {
        let mut output = b"test a::passes ... ok\ntest a::breaks ... FAILED\n".to_vec();
        output.extend_from_slice(b"test result: FAILED. 1 passed; 1 failed\n");
        output.extend_from_slice(b"test a::breaks ... FAILED\nsays test x ... FAILED\n");
        output.extend_from_slice(b"test  ... FAILED\ntest cut ... FAILED");
        assert_eq!(
            summary(&output, MANIFEST, SUMMARY),
            b"\n================ What failed ================\n\
              preflight: cargo-test\n\
              cargo: cargo test --workspace\n\
              Tests the output names as failed:\n  a::breaks\n"
        );
    }

    #[test]
    fn either_source_alone_makes_a_summary() {
        assert_eq!(
            summary(b"error: no\n", MANIFEST, SUMMARY),
            b"\n================ What failed ================\n\
              preflight: cargo-test\n\
              cargo: cargo test --workspace\n"
        );
        assert_eq!(
            summary(b"test a ... FAILED\r\n", b"", SUMMARY),
            b"\n================ What failed ================\n\
              Tests the output names as failed:\n  a\n"
        );
    }

    #[test]
    fn a_manifest_that_was_cut_says_so() {
        let cut = String::from_utf8_lossy(MANIFEST).replace("end 3 0", "end 3 31");
        let text = summary(b"", cut.as_bytes(), SUMMARY);
        let text = String::from_utf8_lossy(&text).into_owned();
        assert!(text.contains("\n31 answers are missing from"), "{text}");
        assert!(text.ends_with("cargo: cargo test --workspace\n"));
        assert!(!summary(b"", b"end 0 1\n", SUMMARY).is_empty());
    }

    #[test]
    fn a_failure_that_names_nothing_adds_nothing() {
        assert!(summary(b"error: no\n", b"", SUMMARY).is_empty());
    }

    #[test]
    fn long_lines_and_many_names_stay_in_their_bounds() {
        let mut output = b"test ".to_vec();
        output.resize(LINE, b'a');
        output.extend_from_slice(b" ... FAILED\n");
        for n in 0..1000 {
            output.extend_from_slice(format!("test many::{n} ... FAILED\n").as_bytes());
        }
        // The first name without room ends the list, though this one fits.
        output.extend_from_slice(b"test z ... FAILED\n");
        let text = summary(&output, MANIFEST, SUMMARY);
        assert!(!text.windows(4).any(|w| w == b"  z\n"));
        assert!(text.len() < SUMMARY && text.ends_with(b"\n  and more\n"));
        assert!(!text.windows(2).any(|w| w == b"aa"));
        // A smaller buffer cuts it.
        assert_eq!(
            Some(summary(&output, MANIFEST, 100).as_slice()),
            text.get(..100)
        );
    }
}
