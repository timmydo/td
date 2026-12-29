//! Room on the worker's disk. A check that fills it could not tell a broken
//! branch from a full machine, so none starts without room, and what the
//! machine can build again goes first.
use super::*;
use std::process::{Command, Stdio};

/// What a check needs free before it starts.
pub(super) const NEEDED: u64 = 32 << 30;
/// The same of a check that builds nothing.
const LIGHT: u64 = 8 << 30;
/// With less than this left, a check that failed may have failed for it.
const SPENT: u64 = 2 << 30;

/// The bytes a file in `dir` could still take.
fn free(dir: &Path) -> io::Result<u64> {
    blocks(dir, "%a %S")
}

/// That, and the size of the whole disk.
pub(in crate::repository::integrate) fn disk(dir: &Path) -> io::Result<(u64, u64)> {
    Ok((free(dir)?, blocks(dir, "%b %S")?))
}

/// The bytes in a number of blocks, which `format` gives with their size.
fn blocks(dir: &Path, format: &str) -> io::Result<u64> {
    let mut child = Command::new("stat")
        .args(["-f", "-c", format, "--"])
        .arg(dir)
        .env_clear()
        .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut buf = [0; 64];
    let text = child
        .stdout
        .take()
        .ok_or_else(invalid)
        .and_then(|out| Ok(crate::memory::read_text(out, &mut buf)?.len()));
    if !child.wait()?.success() {
        return Err(io::Error::other("cannot tell the free disk space"));
    }
    let text = std::str::from_utf8(buf.get(..text?).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let (blocks, size) = text.trim_end().split_once(' ').ok_or_else(invalid)?;
    let number = |text: &str| text.parse::<u64>().map_err(|_| invalid());
    number(blocks)?
        .checked_mul(number(size)?)
        .ok_or_else(invalid)
}

/// btrfs counts what was removed as free only after its next commit.
fn commit(dir: &Path) -> io::Result<()> {
    let status = Command::new("sync")
        .args(["-f", "--"])
        .arg(dir)
        .env_clear()
        .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("cannot commit the freed disk space"));
    }
    Ok(())
}

/// Removes one thing after another until `free` finds `NEEDED`. `remove`
/// says whether there was one. The bytes free at the end, or those last
/// found free if a removal or a later look fails.
fn make(
    mut free: impl FnMut() -> io::Result<u64>,
    mut remove: impl FnMut() -> io::Result<bool>,
) -> io::Result<u64> {
    let mut now = free()?;
    while now < NEEDED {
        match remove().and_then(|any| any.then(&mut free).transpose()) {
            Ok(Some(left)) => now = left,
            Ok(None) => break,
            Err(e) => {
                let _ = writeln!(io::stderr().lock(), "td-forge: cannot make room: {e}");
                break;
            }
        }
    }
    Ok(now)
}

/// Whether there was a thing to remove. One that cannot go is logged and
/// leaves its turn to the next kind.
fn gone_or_noted(result: io::Result<bool>) -> bool {
    result.unwrap_or_else(|e| {
        let _ = writeln!(io::stderr().lock(), "td-forge: cannot make room: {e}");
        false
    })
}

/// A machine that cannot tell its free space takes no check either.
fn lacking(left: io::Result<u64>, needed: u64) -> bool {
    !left.is_ok_and(|left| left >= needed)
}

/// `result` of a check that ended with `left` bytes free. Without room, an
/// error or a `fail` says nothing of the branch: the transport ends, so the
/// forge takes the job back and gives it out again.
fn verdict(result: Result<Vec<u8>, Failure>, left: u64) -> Result<Vec<u8>, Failure> {
    let failed = match &result {
        Ok(report) => Record::parse(report)?.verdict == "fail",
        Err(Failure::CheckEnded(_)) => false,
        Err(_) => true,
    };
    if failed && left < SPENT {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the check filled this machine's disk and gave no verdict",
        )
        .into());
    }
    result
}

pub(super) fn settle(scratch: &Path, result: Result<Vec<u8>, Failure>) -> Result<Vec<u8>, Failure> {
    match free(scratch) {
        Ok(left) => verdict(result, left),
        Err(_) => result,
    }
}

impl Config {
    /// What a check of this slot needs free before it starts.
    pub(in crate::repository::integrate::jobs) fn needed(&self) -> u64 {
        if self.light {
            LIGHT
        } else {
            NEEDED
        }
    }

    /// The bytes free if they are too few for a check, after removing what
    /// this machine can make again, until `over`. The small slot leaves that
    /// to the others. A host sandbox has no such bound.
    pub(in crate::repository::integrate::jobs) fn short(
        &self,
        over: impl Fn() -> bool,
    ) -> io::Result<Option<u64>> {
        let Some((kit, _)) = &self.kvm else {
            return Ok(None);
        };
        let scratch = Path::new(&self.scratch);
        if self.light {
            let left = free(scratch)?;
            return Ok((left < LIGHT).then_some(left));
        }
        let mut clones = self.guest_slot.is_some();
        let left = make(
            || free(scratch),
            || {
                if std::mem::take(&mut clones) {
                    // First, as none of it helps a check to come.
                    if clones::make_room(Path::new(&self.builder), &over) {
                        commit(scratch)?;
                    }
                    return Ok(!over());
                }
                let removed = gone_or_noted(kvm::remove_unused_image(self, Path::new(kit)))
                    || gone_or_noted(pins::expire(scratch))
                    || gone_or_noted(landed::remove_one(scratch, self.mirror().ok()));
                if removed {
                    commit(scratch)?;
                }
                Ok(removed)
            },
        )?;
        Ok((left < NEEDED).then_some(left))
    }

    /// Whether an idle slot should stop asking for work.
    pub(in crate::repository::integrate::jobs) fn is_short(&self) -> bool {
        self.kvm.is_some() && lacking(free(Path::new(&self.scratch)), self.needed())
    }
}

/// Whole GiB, as the forge is told and shows them.
pub(in crate::repository::integrate::jobs) fn gib(bytes: u64) -> u16 {
    u16::try_from(bytes >> 30).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn only_as_much_goes_as_a_check_needs() -> io::Result<()> {
        for (free, things, each, left, gone) in [
            // Enough already, then two of three, then all and still too few.
            (NEEDED, 3, 1 << 30, NEEDED, 0),
            (NEEDED - (2 << 30), 3, 1 << 30, NEEDED, 2),
            (NEEDED - (9 << 30), 3, 1 << 30, NEEDED - (6 << 30), 3),
        ] {
            let now = Cell::new(free);
            let mut removed = 0;
            let found = make(
                || Ok(now.get()),
                || {
                    if removed == things {
                        return Ok(false);
                    }
                    removed += 1;
                    now.set(now.get() + each);
                    Ok(true)
                },
            )?;
            assert_eq!((found, removed), (left, gone));
        }
        Ok(())
    }

    #[test]
    fn a_failed_removal_leaves_the_machine_short() -> io::Result<()> {
        let full = || io::Error::from(io::ErrorKind::StorageFull);
        // The removal fails, then the look after one that did not.
        assert_eq!(make(|| Ok(7), || Err(full()))?, 7);
        let looks = Cell::new(0);
        let look = || {
            looks.set(looks.get() + 1);
            if looks.get() == 1 {
                Ok(7)
            } else {
                Err(full())
            }
        };
        assert_eq!(make(look, || Ok(true))?, 7);
        assert!(make(|| Err(full()), || Ok(false)).is_err());
        // One kind of thing that cannot go does not save the next.
        assert!(!gone_or_noted(Err(full())));
        assert!(gone_or_noted(Ok(true)) && !gone_or_noted(Ok(false)));
        Ok(())
    }

    #[test]
    fn an_idle_slot_that_cannot_look_stops_asking_for_work() {
        assert!(lacking(Err(invalid()), NEEDED) && lacking(Ok(NEEDED - 1), NEEDED));
        assert!(!lacking(Ok(NEEDED), NEEDED) && !lacking(Ok(NEEDED - 1), LIGHT));
    }

    #[test]
    fn the_free_space_is_that_of_the_directory() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-space")?;
        assert!(free(dir.path())? > 0);
        assert!(free(&dir.join("missing")).is_err());
        commit(dir.path())
    }

    #[test]
    fn a_full_disk_ends_a_check_without_a_verdict() {
        let id = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let report = |verdict: &str| {
            let output = Id::Sha256(Sha256::digest(b""));
            format!(
                "td-forge ready 1\n{id} full {id} refs/heads/work/test 1:{tip} {base} {tip} {base} {tip} {tip} split {id} {id} 1 0 -\n{verdict} {id} {id} {output} 0 1\n"
            )
            .into_bytes()
        };
        let lost =
            |result| matches!(result, Err(Failure::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe);
        let broken = || Err(io::Error::other("ready VM failed").into());
        assert!(lost(verdict(Ok(report("fail")), SPENT - 1)));
        assert!(lost(verdict(broken(), SPENT - 1)));
        // With room both stand, and a pass always does.
        assert!(verdict(Ok(report("fail")), SPENT).is_ok());
        assert!(!lost(verdict(broken(), SPENT)));
        assert!(verdict(Ok(report("pass")), 0).is_ok());
        let ended = Err(Failure::CheckEnded(Id::Sha256([7; 32])));
        assert!(matches!(verdict(ended, 0), Err(Failure::CheckEnded(_))));
    }
}
