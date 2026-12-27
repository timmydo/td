//! `gzip`, `gunzip` and `zcat`. Compression is `deflate.rs` and always
//! writes the reproducible `-n` header; decompression is the engine's
//! inflater, the same one source preparation trusts. A FILE operand is
//! replaced by FILE.gz (or the reverse) unless `-c` or `-k` says otherwise.

use std::io::{Read, Seek, Write};

const USAGE: &str = "usage: gzip [-cdfkn1-9] [FILE...]";

#[derive(Clone, Copy)]
struct Opts {
    decompress: bool,
    stdout: bool,
    keep: bool,
    force: bool,
    level: u8,
}

pub fn gzip(args: &[String]) -> Result<u8, String> {
    main(args, false, false)
}

pub fn gunzip(args: &[String]) -> Result<u8, String> {
    main(args, true, false)
}

pub fn zcat(args: &[String]) -> Result<u8, String> {
    main(args, true, true)
}

fn main(args: &[String], decompress: bool, stdout: bool) -> Result<u8, String> {
    let mut o = Opts {
        decompress,
        stdout,
        keep: false,
        force: false,
        level: 6,
    };
    let mut files: Vec<&str> = Vec::new();
    let mut opts_done = false;
    for a in args {
        let s = a.as_str();
        if opts_done || !s.starts_with('-') || s == "-" {
            files.push(s);
            continue;
        }
        if s == "--" {
            opts_done = true;
            continue;
        }
        for c in s.chars().skip(1) {
            match c {
                'c' => o.stdout = true,
                'd' => o.decompress = true,
                'k' => o.keep = true,
                'f' => o.force = true,
                // The header never carries a name or time, so -n is the only mode.
                'n' => {}
                '1'..='9' => o.level = c as u8 - b'0',
                _ => return Err(format!("unrecognised option '-{c}'\n{USAGE}")),
            }
        }
    }
    if files.is_empty() {
        files.push("-");
    }
    let mut status = 0u8;
    for f in files {
        if let Err(e) = one(f, o) {
            crate::emit_err(&format!("gzip: {e}\n"));
            status = 1;
        }
    }
    Ok(status)
}

/// What `-z` and `gzip` compress at a time, all they hold of their input:
/// one within it gives the same bytes as if held whole.
const PART: usize = 16 << 20;
/// What is read and decoded at a time.
const INPUT: usize = 64 << 10;

/// Compresses what is written to it into one gzip member on `out`, whole
/// once `finish` returns.
pub struct Writer<W> {
    out: W,
    part: Vec<u8>,
    scratch: Vec<u32>,
    crc: crate::crc32::Crc32,
    size: u32,
    level: u8,
}

impl<W: Write> Writer<W> {
    pub fn new(mut out: W, level: u8) -> std::io::Result<Self> {
        out.write_all(&crate::deflate::gzip_header(level))?;
        Ok(Self {
            out,
            part: Vec::new(),
            scratch: vec![0; crate::deflate::SCRATCH_WORDS],
            crc: crate::crc32::Crc32::new(),
            size: 0,
            level,
        })
    }

    fn put(&mut self, last: bool) -> std::io::Result<()> {
        use crate::deflate::DeflateError;
        let out = &mut self.out;
        crate::deflate::compress_part_into(
            &mut self.scratch,
            self.level,
            &self.part,
            last,
            &mut |bytes: &[u8]| out.write_all(bytes),
        )
        .map_err(|error| match error {
            DeflateError::Sink(error) => error,
            DeflateError::Scratch => std::io::ErrorKind::OutOfMemory.into(),
        })?;
        self.part.clear();
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<W> {
        self.put(true)?;
        self.out.write_all(&self.crc.finalize().to_le_bytes())?;
        self.out.write_all(&self.size.to_le_bytes())?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        // A full part waits for what follows it, being the last if nothing.
        if self.part.len() == PART && !data.is_empty() {
            self.put(false)?;
        }
        let taken = data.len().min(PART - self.part.len());
        let taken = data.get(..taken).unwrap_or_default();
        self.crc.update(taken);
        self.size = self.size.wrapping_add(taken.len() as u32);
        self.part.extend_from_slice(taken);
        Ok(taken.len())
    }

    /// Only `finish` ends a part.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Decodes the gzip stream `input` into `out`, holding a window of it.
/// What `out` was given counts only once this returns.
fn expand(input: &mut dyn Read, out: &mut dyn Write) -> Result<(), String> {
    use crate::gzip::RawError;
    const STOPPED: RawError = RawError::Message("stopped");
    let failed = std::cell::RefCell::new(None);
    let stop = |error: std::io::Error| {
        failed.replace(Some(error));
        STOPPED
    };
    let decoded = crate::gzip::decompress_gzip_streaming(
        &crate::allocation::Alloc::UNLIMITED,
        |buffer| loop {
            match input.read(buffer) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                read => return read.map_err(stop),
            }
        },
        &mut vec![0; INPUT],
        &mut vec![0; crate::gzip::WINDOW_BYTES],
        |bytes| out.write_all(bytes).map_err(stop),
    );
    match (decoded, failed.into_inner()) {
        (_, Some(error)) => Err(error.to_string()),
        (Err(error), None) => Err(error.to_string()),
        (Ok(()), None) => Ok(()),
    }
}

/// The gzip file `path`, found whole: every member's checksum holds. The
/// file is opened once, so what was checked is what is read. A pipe, which
/// gives its bytes once, is not checked here.
pub fn verified(path: &str) -> Result<std::fs::File, String> {
    let mut file = open(path).map_err(|e| format!("read {path}: {e}"))?;
    verify(&mut file, path)?;
    Ok(file)
}

/// Checks `file` from where it stands, and leaves it there.
fn verify(file: &mut std::fs::File, path: &str) -> Result<(), String> {
    if let Ok(start) = file.stream_position() {
        expand(file, &mut std::io::sink()).map_err(|e| format!("decompress {path}: {e}"))?;
        file.seek(std::io::SeekFrom::Start(start))
            .map_err(|e| format!("read {path}: {e}"))?;
    }
    Ok(())
}

/// `path` for reading; a directory is refused here, not at its first read.
fn open(path: &str) -> std::io::Result<std::fs::File> {
    let file = std::fs::File::open(path)?;
    if file.metadata()?.is_dir() {
        return Err(std::io::ErrorKind::IsADirectory.into());
    }
    Ok(file)
}

/// What `take` makes of the decoded bytes of `file`, the gzip file `path`,
/// which a thread decodes while `take` reads them, a few windows ahead at most.
pub fn read_through<T>(
    mut file: std::fs::File,
    path: &str,
    take: impl FnOnce(&mut dyn Read) -> Result<T, String>,
) -> Result<T, String> {
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let decoder = std::thread::Builder::new()
            .name("gunzip".to_string())
            .spawn_scoped(scope, move || {
                let mut out = Sender(sender);
                expand(&mut file, &mut out)
            })
            .map_err(|e| format!("start the decoder of {path}: {e}"))?;
        let mut reader = Receiver {
            receiver,
            chunk: Vec::new(),
            at: 0,
        };
        let taken = take(&mut reader).and_then(|taken| {
            // To the stream's end, where its last checksum is.
            std::io::copy(&mut reader, &mut std::io::sink())
                .map(|_| taken)
                .map_err(|e| e.to_string())
        });
        // Lets a decoder that waits to be read end.
        drop(reader);
        match (taken, decoder.join()) {
            (_, Err(_)) => Err(format!("decompress {path}: the decoder failed")),
            // Bytes that ended early are the decoder's to explain.
            (_, Ok(Err(why))) if !why.contains(UNREAD) => Err(format!("decompress {path}: {why}")),
            (taken, _) => taken,
        }
    })
}

/// What a decoder says that nobody reads any more.
const UNREAD: &str = "nobody reads what is decoded";

struct Sender(std::sync::mpsc::SyncSender<Vec<u8>>);

impl Write for Sender {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        match self.0.send(data.to_vec()) {
            Ok(()) => Ok(data.len()),
            Err(_) => Err(std::io::Error::other(UNREAD)),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Receiver {
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for Receiver {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.at >= self.chunk.len() {
            let Ok(chunk) = self.receiver.recv() else {
                return Ok(0);
            };
            self.chunk = chunk;
            self.at = 0;
        }
        let read = self.chunk.get(self.at..).unwrap_or_default().read(buffer)?;
        self.at += read;
        Ok(read)
    }
}

/// Compresses or expands `input` into `out`.
fn transform(input: &mut dyn Read, out: &mut dyn Write, o: Opts) -> Result<(), String> {
    if !o.decompress {
        let mut writer = Writer::new(out, o.level).map_err(|e| e.to_string())?;
        std::io::copy(input, &mut writer).map_err(|e| e.to_string())?;
        return writer.finish().map(|_| ()).map_err(|e| e.to_string());
    }
    let mut magic = Vec::new();
    input
        .take(2)
        .read_to_end(&mut magic)
        .map_err(|e| e.to_string())?;
    if magic != [0x1f, 0x8b] {
        return Err("not in gzip format".to_string());
    }
    expand(&mut magic.as_slice().chain(input), out)
}

fn one(path: &str, o: Opts) -> Result<(), String> {
    if path == "-" {
        return to_stdout(&mut std::io::stdin().lock(), o).map_err(|e| format!("stdin: {e}"));
    }
    let named = |e: &dyn std::fmt::Display| format!("{path}: {e}");
    let mut input = open(path).map_err(|e| named(&e))?;
    if o.stdout {
        return to_stdout(&mut input, o).map_err(|e| named(&e));
    }
    let target = if o.decompress {
        if let Some(stem) = path.strip_suffix(".gz") {
            stem.to_string()
        } else if let Some(stem) = path.strip_suffix(".tgz") {
            format!("{stem}.tar")
        } else {
            return Err(format!("{path}: unknown suffix -- ignored"));
        }
    } else {
        if path.ends_with(".gz") && !o.force {
            return Err(format!("{path} already has .gz suffix -- unchanged"));
        }
        format!("{path}.gz")
    };
    // Published whole under its name, never written over: without -f an
    // existing name, a dangling link among them, is refused; with it the
    // old one gives way only to a finished output.
    if !o.force && std::fs::symlink_metadata(&target).is_ok() {
        return Err(format!("{target} already exists"));
    }
    let place = std::path::Path::new(&target);
    let failed = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("{target} already exists"),
        _ => format!("{target}: {e}"),
    };
    let name = place
        .file_name()
        .ok_or_else(|| failed(std::io::ErrorKind::InvalidInput.into()))?;
    let parent = place
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let directory = std::fs::File::open(parent).map_err(failed)?;
    let mut refused = None;
    // 0600 until the input's mode is copied, so nothing is readable early.
    let made = td_fs::replace_stream(
        &directory,
        name,
        0o600,
        |file| {
            if let Err(why) = transform(&mut input, file, o) {
                refused = Some(why);
                return Err(std::io::ErrorKind::Other.into());
            }
            // The input's mode and time carry over, as GNU's do; the header's
            // own mtime stays zero so the bytes depend only on the input.
            if let Ok(meta) = input.metadata() {
                let _ = file.set_permissions(meta.permissions());
                if let Ok(t) = meta.modified() {
                    let _ = file.set_modified(t);
                }
            }
            Ok(())
        },
        |staged, target| {
            if o.force {
                return std::fs::rename(staged, target);
            }
            let staged = staged.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
            td_fs::rename_entry(&directory, staged, &directory, name)
        },
    );
    match (made, refused) {
        (Err(_), Some(why)) => return Err(named(&why)),
        (Err(error), None) => return Err(failed(error)),
        (Ok(()), _) => {}
    }
    if !o.keep {
        std::fs::remove_file(path).map_err(|e| named(&e))?;
    }
    Ok(())
}

/// To standard output as it is made; a reader that has enough is no error.
fn to_stdout(input: &mut dyn Read, o: Opts) -> Result<(), String> {
    let mut out = Piped(std::io::stdout().lock(), false);
    match transform(input, &mut out, o) {
        Err(_) if out.1 => Ok(()),
        done => done.and_then(|()| out.flush().map_err(|e| e.to_string())),
    }
}

/// Standard output, and whether its reader has gone.
struct Piped<'a>(std::io::StdoutLock<'a>, bool);

impl Write for Piped<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let wrote = self.0.write(data);
        self.1 |= matches!(&wrote, Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe);
        wrote
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.0.flush() {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                self.1 = true;
                Ok(())
            }
            flushed => flushed,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn what_was_checked_is_what_is_read_when_the_name_is_taken_since() {
        let root = td_fs::TempDir::new("td-util-gz-opened-once").unwrap();
        let path = root.join("a.gz");
        let path = path.to_str().unwrap();
        std::fs::write(path, crate::deflate::gzip(b"checked", 6)).unwrap();
        let file = verified(path).unwrap();
        std::fs::write(root.join("b"), crate::deflate::gzip(b"another", 6)).unwrap();
        std::fs::rename(root.join("b"), path).unwrap();
        let mut read = Vec::new();
        read_through(file, path, |decoded| {
            decoded.read_to_end(&mut read).map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(read, b"checked");
    }

    #[test]
    fn a_file_is_read_from_where_its_check_began() {
        let root = td_fs::TempDir::new("td-util-gz-offset").unwrap();
        let path = root.join("a");
        let path = path.to_str().unwrap();
        let bytes = [b"before".to_vec(), crate::deflate::gzip(b"checked", 6)].concat();
        std::fs::write(path, bytes).unwrap();
        let mut file = open(path).unwrap();
        file.seek(std::io::SeekFrom::Start(6)).unwrap();
        verify(&mut file, path).unwrap();
        assert_eq!(file.stream_position().unwrap(), 6);
    }
}
