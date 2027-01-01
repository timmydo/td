//! Output pipes that say where the program writing to them ended. What a
//! program wrote before it exited is in its pipe then, but the thread that
//! reads the pipe may not have had its turn for a while on a busy machine,
//! and the pipe may never end: a process the program left behind can hold
//! it. So no time without output tells that the program's own was read.
//! Instead this process keeps a writing end, and once the program has
//! exited writes a mark into it, which comes after all the program wrote.
//! The reader takes the mark out again and says that it passed.

use std::hash::{BuildHasher, RandomState};
use std::io::{ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use td_alloc::{Budget, BudgetShared};

/// The mark's bytes: random, so no output holds them by chance, and few
/// enough (`PIPE_BUF`) that nothing is written between them.
const MARK: usize = 32;
/// How often a mark is tried again in a full pipe that a program made
/// non-blocking, which then does not hold the write until there is room.
const RETRY: Duration = Duration::from_millis(1);

/// The reading end.
pub(crate) struct Output {
    reader: PipeReader,
    mark: [u8; MARK],
    marked: BudgetShared<AtomicBool>,
    #[cfg(test)]
    late: Duration,
}

#[cfg(test)]
thread_local! {
    static HELD: std::cell::Cell<(Duration, bool)> =
        const { std::cell::Cell::new((Duration::ZERO, false)) };
}

/// While it lives, pipes made on this thread are as on a machine, or with a
/// descendant, that holds them up (`hold`).
#[cfg(test)]
pub(crate) struct Hold(());

/// Has the readers of pipes made on this thread wait `late` for their first
/// turn, and, if `stuck`, their marks find no room.
#[cfg(test)]
pub(crate) fn hold(late: Duration, stuck: bool) -> Hold {
    HELD.set((late, stuck));
    Hold(())
}

#[cfg(test)]
impl Drop for Hold {
    fn drop(&mut self) {
        HELD.set((Duration::ZERO, false));
    }
}

/// The writing end kept here. The pipe does not end before it is marked or
/// dropped.
pub(crate) struct End {
    writer: PipeWriter,
    mark: [u8; MARK],
    marked: BudgetShared<AtomicBool>,
    #[cfg(test)]
    stuck: bool,
}

/// A pipe for a program to write to, its reading end and its end's.
pub(crate) fn pipe() -> std::io::Result<(PipeWriter, Output, End)> {
    let (reader, writer) = std::io::pipe()?;
    let kept = writer.try_clone()?;
    let random = RandomState::new();
    let mut mark = [0; MARK];
    for (number, part) in mark.chunks_mut(8).enumerate() {
        part.copy_from_slice(&random.hash_one(number).to_ne_bytes());
    }
    let refused = |_| std::io::Error::from(ErrorKind::OutOfMemory);
    let marked = Budget::new(usize::MAX)
        .and_then(|budget| BudgetShared::new(&budget, AtomicBool::new(false)))
        .map_err(refused)?;
    let output = Output {
        reader,
        mark,
        marked: marked.try_clone().map_err(refused)?,
        #[cfg(test)]
        late: HELD.get().0,
    };
    let end = End {
        writer: kept,
        mark,
        marked,
        #[cfg(test)]
        stuck: HELD.get().1,
    };
    Ok((writer, output, end))
}

impl End {
    /// Marks the pipe, its program having exited, on a thread of its own: a
    /// full pipe takes the mark only once it is read. False when there is no
    /// such thread, and no mark will pass. In a pipe made non-blocking that a
    /// descendant keeps full the mark may never find room, so a caller bounds
    /// its wait for it.
    pub(crate) fn mark(self) -> bool {
        let Self {
            mut writer,
            mark,
            marked,
            #[cfg(test)]
            stuck,
        } = self;
        // Before the mark is in the pipe, so its reader looks for it.
        marked.store(true, Ordering::SeqCst);
        std::thread::Builder::new()
            .spawn(move || loop {
                #[cfg(test)]
                if stuck {
                    std::thread::sleep(Duration::from_secs(60));
                    return;
                }
                match writer.write(&mark) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(RETRY),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    // Written whole, or nobody reads any more.
                    _ => return,
                }
            })
            .is_ok()
    }
}

impl Output {
    /// Reads through `buffer`, which is longer than a mark, until the pipe
    /// ends or `each` is false, giving it each piece, and once None: what
    /// came before is all the program wrote.
    pub(crate) fn read(mut self, buffer: &mut [u8], mut each: impl FnMut(Option<&[u8]>) -> bool) {
        #[cfg(test)]
        std::thread::sleep(self.late);
        let mut passed = false;
        // Bytes at the buffer's start that may be the mark's first.
        let mut held = 0;
        loop {
            let read = match self.reader.read(buffer.get_mut(held..).unwrap_or_default()) {
                Ok(0) => break,
                Ok(read) => read,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let filled = held.saturating_add(read);
            held = 0;
            let bytes = buffer.get(..filled).unwrap_or_default();
            if passed || !self.marked.load(Ordering::SeqCst) {
                if !each(Some(bytes)) {
                    return;
                }
                continue;
            }
            if let Some(at) = bytes.windows(MARK).position(|part| part == self.mark) {
                passed = true;
                let before = bytes.get(..at).unwrap_or_default();
                let after = bytes.get(at.saturating_add(MARK)..).unwrap_or_default();
                if !(before.is_empty() || each(Some(before)))
                    || !each(None)
                    || !(after.is_empty() || each(Some(after)))
                {
                    return;
                }
                continue;
            }
            held = (1..MARK)
                .rev()
                .find(|&len| {
                    self.mark
                        .get(..len)
                        .is_some_and(|begun| bytes.ends_with(begun))
                })
                .unwrap_or(0);
            let sure = filled.saturating_sub(held);
            let whole = bytes.get(..sure).unwrap_or_default();
            if !(whole.is_empty() || each(Some(whole))) {
                return;
            }
            buffer.copy_within(sure..filled, 0);
        }
        let left = buffer.get(..held).unwrap_or_default();
        if !(left.is_empty() || each(Some(left))) {
            return;
        }
        if !passed {
            each(None);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// What `output` gives through a buffer of `size` bytes, before the
    /// mark and after it.
    fn read(output: Output, size: usize) -> (Vec<u8>, Vec<u8>) {
        let (mut before, mut after, mut passed) = (Vec::new(), Vec::new(), 0);
        output.read(&mut vec![0; size], |bytes| {
            match bytes {
                Some(bytes) if passed == 0 => before.extend_from_slice(bytes),
                Some(bytes) => after.extend_from_slice(bytes),
                None => passed += 1,
            }
            true
        });
        assert_eq!(passed, 1);
        (before, after)
    }

    /// The mark parts what came before it from what came after, wherever
    /// the reads cut it, and is never given as output.
    #[test]
    fn the_mark_parts_the_output_wherever_reads_cut_it() {
        for size in MARK + 1..3 * MARK {
            let (mut writer, output, end) = pipe().unwrap();
            let said: Vec<u8> = (0..100).collect();
            writer.write_all(&said).unwrap();
            // What looks like a mark's start is output all the same.
            writer.write_all(end.mark.get(..MARK / 2).unwrap()).unwrap();
            let mut own = said.clone();
            own.extend_from_slice(end.mark.get(..MARK / 2).unwrap());
            let mark = end.mark;
            end.marked.store(true, Ordering::SeqCst);
            writer.write_all(&mark).unwrap();
            writer.write_all(b"left behind").unwrap();
            writer.write_all(mark.get(..MARK / 2).unwrap()).unwrap();
            drop((writer, end));
            let mut late = b"left behind".to_vec();
            late.extend_from_slice(mark.get(..MARK / 2).unwrap());
            assert_eq!(read(output, size), (own, late), "{size}");
        }
    }

    /// A pipe that ends with no mark ends its program's output too, a
    /// mark's start at its end included.
    #[test]
    fn a_pipe_that_ends_unmarked_is_the_programs_to_its_end() {
        let (mut writer, output, end) = pipe().unwrap();
        end.marked.store(true, Ordering::SeqCst);
        let start = end.mark.get(..MARK / 2).unwrap().to_vec();
        writer.write_all(&start).unwrap();
        drop((writer, end));
        assert_eq!(read(output, 64), (start, Vec::new()));
    }

    /// The pipe is full and its other writer stays: the mark waits for
    /// room, and passes though the pipe does not end.
    #[test]
    fn a_full_pipe_held_open_is_marked_as_it_is_read() {
        let (mut writer, output, end) = pipe().unwrap();
        // A pipe's usual size; a smaller one is written as it is read.
        let said = vec![7; 64 * 1024];
        let other = writer.try_clone().unwrap();
        let wrote = said.clone();
        let writing = std::thread::spawn(move || {
            writer.write_all(&wrote).unwrap();
            assert!(end.mark());
        });
        let mut got = Vec::new();
        output.read(&mut [0; 4096], |bytes| match bytes {
            Some(bytes) => {
                got.extend_from_slice(bytes);
                true
            }
            None => false,
        });
        writing.join().unwrap();
        assert_eq!(got, said);
        drop(other);
    }
}
